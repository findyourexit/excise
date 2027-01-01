//! Running one scenario under one profile.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    headless::suite::MEMORY_BUDGET_BYTES,
    metrics::milliseconds,
    pty::{PtySession, SpawnSpec},
    report::{FixtureIdentity, Rusage, TimingWarning, Verdict},
    safety::{FixtureRoot, FixtureSnapshot, ProfileSettings, Scratch, cgroup, isolated_env},
    scenario::{Budget, Expect, Profile, Scenario},
};

use super::{
    budget::{LatencyScale, limit_for},
    bundle::{self, Bundle, Invocation},
    exec::Executor,
    live::Drive,
    outcome::{RunError, StepFailure, Stop},
    plan::prepare,
    verdict::{Outcome, verdict},
    work::record_dir,
};

/// How long the output of a killed program is read for the failure bundle.
const POST_MORTEM_QUIET: Duration = Duration::from_millis(20);
const POST_MORTEM_LIMIT: Duration = Duration::from_millis(500);

/// What one run needs.
#[derive(Debug, Clone, Copy)]
pub struct RunRequest<'a> {
    /// The scenario. The runner validates it before doing anything else.
    pub scenario: &'a Scenario,
    /// The profile to run it under.
    pub profile: Profile,
    /// The `excise` binary under test.
    pub binary: &'a Path,
    /// An already-materialized fixture root. The runner refuses a root without the ownership
    /// marker.
    pub fixture_root: &'a Path,
    /// The existing directory the scratch area is created in, and the event file and the recording
    /// too where they are not kept in memory (`record_dir`).
    pub work_dir: &'a Path,
    /// Overrides `EXCISE_SCAN_STORE_DIR` to a path outside the scratch area, for a scenario
    /// that points the scan store at an attached volume. The runner creates the directory before
    /// it takes the fixture's baseline snapshot. `None` uses the scratch area's own `store`
    /// directory.
    pub scan_store_dir: Option<&'a Path>,
    /// Where to write a failure bundle if the scenario fails. `None` writes none.
    pub bundle_dir: Option<&'a Path>,
    /// The command that reruns this scenario, for the failure document.
    pub repro_command: &'a str,
    /// The seed the fixture was generated from, for the failure document.
    pub fixture_seed: u64,
    /// Keeps the scratch area on disk instead of deleting it, with the event file and the
    /// recording in it.
    pub keep_scratch: bool,
    /// The factor the scenario's latency budgets are multiplied by: a run on a loaded or hosted
    /// machine can hold them to twice their strict value, and a run anywhere else holds them to
    /// [`LatencyScale::STRICT`]. A scenario that is expected to fail on this platform keeps its
    /// strict budgets whatever the request says: the defect it documents is measured against
    /// them, and a looser limit that the defect stays within would read as a fixed defect
    /// (`xpass`).
    pub latency_scale: LatencyScale,
    /// Whether a latency budget that the scenario misses is reported as a warning, in
    /// [`RunReport::timing_warnings`], and does not fail the run: for a hosted machine whose speed
    /// the budgets were not set on. A scenario that is expected to fail on this platform keeps its
    /// strict verdict whatever the request says, for the reason given for `latency_scale`. Every
    /// other check of the scenario still fails it.
    pub timing_informational: bool,
}

/// What a run produced.
#[derive(Debug)]
pub struct RunReport {
    /// The scenario name.
    pub scenario: String,
    /// The profile it ran under.
    pub profile: Profile,
    /// The verdict, with strict xfail applied.
    pub verdict: Verdict,
    /// Wall time from the start of the run to the end of the cleanup.
    pub duration: Duration,
    /// The named measurements. Every value is finite.
    pub metrics: BTreeMap<String, f64>,
    /// The failed step, when the scenario failed.
    pub failure: Option<StepFailure>,
    /// Why the harness could not run the scenario, when it could not.
    pub error: Option<String>,
    /// The failure bundle directory, when one was written.
    pub bundle: Option<PathBuf>,
    /// The kept scratch area, when the request asked for it.
    pub kept_scratch: Option<PathBuf>,
    /// The digest of the fixture the run started from.
    pub fixture_digest: String,
    /// The latency budgets the scenario missed without failing for it, because the request held
    /// timing informational, in step order.
    pub timing_warnings: Vec<TimingWarning>,
}

impl RunReport {
    /// What happened, without the strict-xfail interpretation.
    #[must_use]
    pub const fn outcome(&self) -> Outcome {
        if self.error.is_some() {
            Outcome::Errored
        } else if self.failure.is_some() {
            Outcome::Failed
        } else {
            Outcome::Passed
        }
    }
}

/// Runs `request.scenario` under `request.profile` in a pseudo-terminal.
///
/// The program is spawned with an isolated environment against the fixture root, driven through
/// the scenario's steps, and always ended before this function returns: the whole process group is
/// killed on any failure or timeout. The scratch area and the recording are deleted unless the
/// request keeps them.
///
/// This function never panics on a scenario or harness problem. A run that could not happen has the
/// verdict `error` and the reason in [`RunReport::error`].
#[must_use]
pub fn run_scenario(request: &RunRequest<'_>) -> RunReport {
    let started = Instant::now();
    let mut report = RunReport {
        scenario: request.scenario.name.clone(),
        profile: request.profile,
        verdict: Verdict::Error,
        duration: Duration::ZERO,
        metrics: BTreeMap::new(),
        failure: None,
        error: None,
        bundle: None,
        kept_scratch: None,
        fixture_digest: String::new(),
        timing_warnings: Vec::new(),
    };
    if let Err(error) = execute(request, &mut report) {
        report.error = Some(error.to_string());
    }
    report.verdict = verdict(
        request.scenario.expect_on(std::env::consts::OS),
        report.outcome(),
    );
    report.duration = started.elapsed();
    report
}

fn execute(request: &RunRequest<'_>, report: &mut RunReport) -> Result<(), RunError> {
    let scenario = request.scenario;
    scenario.validate().map_err(RunError::InvalidScenario)?;
    let prepared = prepare(scenario)?;
    let fixture = FixtureRoot::open(request.fixture_root)?;
    let binary = resolve_binary(request.binary)?;
    // A scan store moved onto the fixture's volume lives inside the fixture tree. Creating its
    // directory before the baseline keeps the directory itself out of the fixture diff, which then
    // reports anything the program leaves in it: the residue check for that store.
    if let Some(store) = request.scan_store_dir {
        fs::create_dir_all(store).map_err(|source| RunError::Io {
            context: "cannot create the scan-store directory",
            source,
        })?;
    }
    let baseline = FixtureSnapshot::take(fixture.path())?;
    report.fixture_digest = baseline.digest();

    let mut scratch = Scratch::create(request.work_dir)?;
    let records = record_dir(request.work_dir).map_err(|source| RunError::Io {
        context: "cannot create the directory of the records",
        source,
    })?;
    scratch.put_events_in(records.path());
    let recording = records.path().join("session.cast");

    let settings = ProfileSettings::for_profile(request.profile);
    let mut spec = SpawnSpec {
        program: binary,
        args: program_arguments(scenario, fixture.path()),
        env: isolated_env(&scratch, request.profile, true, request.scan_store_dir),
        cwd: scratch.cwd(),
        cols: settings.cols.unwrap_or(scenario.terminal.cols),
        rows: scenario.terminal.rows,
        drain_bytes_per_sec: scenario.terminal.drain_bytes_per_sec,
        recording: Some(recording.clone()),
        title: Some(format!("{} ({})", scenario.name, request.profile)),
    };
    let cgroup_wrapped = apply_cgroup_wrap(scenario, request.profile, &mut spec)?;
    let mut session = PtySession::spawn(&spec)?;
    if cgroup_wrapped {
        session.mark_cgroup_wrapped();
    }
    let store_dir = request
        .scan_store_dir
        .map_or_else(|| scratch.store(), Path::to_path_buf);
    let mut executor = Executor::new(
        scenario, &prepared, &fixture, &scratch, &baseline, store_dir, session,
    );
    // A scenario that is expected to fail on this platform documents a defect measured against the
    // strict budgets: a limit it stays within, or a miss that is only a warning, would turn it
    // into `xpass`, the signal that the defect is fixed.
    if scenario.expect_on(std::env::consts::OS) == Expect::Pass {
        executor.latency_scale = request.latency_scale;
        executor.timing_informational = request.timing_informational;
    }

    let result = executor.run();
    // A budget missed under informational timing was measured, so the report keeps it on every
    // path, including a harness error or a failure bundle that cannot be written.
    report.timing_warnings = std::mem::take(&mut executor.timing_warnings);
    match result {
        Ok(()) => {
            report.metrics = executor.metrics();
            executor.live.session.kill();
        }
        Err(Stop::Error(error)) => {
            executor.live.session.kill();
            return Err(error);
        }
        Err(Stop::Fail(failure)) => {
            // Kill the whole process group first, then collect the evidence.
            executor.live.session.kill();
            let _ = executor
                .live
                .session
                .drain(POST_MORTEM_QUIET, POST_MORTEM_LIMIT);
            let _ = executor.pump();
            report.metrics = executor.metrics();
            if let Some(dir) = request.bundle_dir {
                write_bundle(
                    dir,
                    request,
                    &spec,
                    &mut executor,
                    &failure,
                    &recording,
                    &scratch,
                    &baseline,
                )?;
                report.bundle = Some(dir.to_path_buf());
            }
            report.failure = Some(*failure);
        }
    }
    drop(executor);
    if request.keep_scratch {
        let kept = scratch.keep();
        for record in [&scratch.events(), &recording] {
            if let Some(name) = record.file_name() {
                // A program that never started wrote no events.
                let _ = fs::copy(record, kept.join(name));
            }
        }
        report.kept_scratch = Some(kept);
    }
    Ok(())
}

/// The arguments `excise` starts with: the fixture root, which the runner has already checked it
/// owns, preceded by the only flag a scenario can ask for, `disable_delete_confirmation`. A
/// scenario has no way to add another argument, so it cannot point the program at a root of its
/// own.
fn program_arguments(scenario: &Scenario, root: &Path) -> Vec<OsString> {
    let mut arguments = Vec::with_capacity(2);
    if scenario.disable_delete_confirmation {
        arguments.push(OsString::from("--disable-delete-confirmation"));
    }
    arguments.push(root.as_os_str().to_owned());
    arguments
}

/// Rewrites `spec` to run under the Linux cgroup memory cap, if `scenario.cgroup_memory_cap` asks
/// for it, and returns whether it did.
///
/// `select` (`runner::e2e`) already skips a scenario that asks for it without the opt-in, or on a
/// host that cannot do it, even when the scenario is named; reaching this with the field set and
/// no cgroup support is therefore a harness bug, not a scenario failure, and is reported as a
/// harness error rather than run unwrapped. A memory-contract scenario that silently stopped
/// enforcing its cap would be worse than one that refuses to run.
fn apply_cgroup_wrap(
    scenario: &Scenario,
    profile: Profile,
    spec: &mut SpawnSpec,
) -> Result<bool, RunError> {
    if !scenario.cgroup_memory_cap {
        return Ok(false);
    }
    cgroup::CgroupOptIn::from_env()
        .ok_or_else(|| RunError::CgroupUnavailable(format!("needs `{}=1`", cgroup::OPT_IN_ENV)))?;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a peak_rss_bytes budget is a small positive number of bytes, far below u64::MAX"
    )]
    let limit_bytes = limit_for(scenario, Budget::PeakRssBytes, LatencyScale::STRICT)
        .map_or(MEMORY_BUDGET_BYTES, |limit| limit.round() as u64);
    let unit = cgroup::unit_name(&format!("{}-{profile}", scenario.name));
    let (program, args, extra_env) = cgroup::wrap(&unit, limit_bytes, &spec.program, &spec.args)
        .map_err(|reason| RunError::CgroupUnavailable(reason.to_string()))?;
    spec.program = program;
    spec.args = args;
    spec.env.extend(extra_env);
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn write_bundle(
    dir: &Path,
    request: &RunRequest<'_>,
    spec: &SpawnSpec,
    executor: &mut Executor<'_>,
    failure: &StepFailure,
    recording: &Path,
    scratch: &Scratch,
    baseline: &FixtureSnapshot,
) -> Result<(), RunError> {
    executor
        .live
        .session
        .finish_recording()
        .map_err(RunError::Pty)?;
    let screen = executor.live.session.screen();
    let cpu = executor.live.session.cpu_time().unwrap_or_default();
    let invocation = Invocation {
        program: spec.program.clone(),
        args: spec
            .args
            .iter()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect(),
        env: spec.env.iter().map(lossy_pair).collect(),
        cwd: spec.cwd.clone(),
    };
    let (rows, cols) = screen.size();
    bundle::write(
        dir,
        &Bundle {
            scenario: &request.scenario.name,
            profile: request.profile,
            failure,
            screen_text: &screen.text(),
            screen_size: (rows, cols),
            cursor: screen.cursor(),
            modes: executor.live.session.modes(),
            recording,
            events: &scratch.events(),
            rusage: Rusage {
                max_rss_bytes: executor
                    .live
                    .session
                    .sampler()
                    .peak_memory_bytes()
                    .unwrap_or(0),
                user_ms: whole_milliseconds(cpu.user),
                sys_ms: whole_milliseconds(cpu.system),
            },
            fixture: FixtureIdentity {
                hash: baseline.digest(),
                seed: request.fixture_seed,
            },
            repro_command: request.repro_command,
            invocation: &invocation,
        },
    )
    .map_err(|source| RunError::Io {
        context: "cannot write the failure bundle",
        source,
    })
}

fn lossy_pair((name, value): &(OsString, OsString)) -> (String, String) {
    (
        name.to_string_lossy().into_owned(),
        value.to_string_lossy().into_owned(),
    )
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn whole_milliseconds(duration: Duration) -> u64 {
    milliseconds(duration).round() as u64
}

/// The absolute path of the binary, which must be an executable file. A cleared environment has no
/// `PATH`, so the pseudo-terminal library needs the absolute path.
pub(crate) fn resolve_binary(path: &Path) -> Result<PathBuf, RunError> {
    let binary_error = |reason: String| RunError::Binary {
        path: path.to_path_buf(),
        reason,
    };
    let absolute =
        fs::canonicalize(path).map_err(|error: io::Error| binary_error(error.to_string()))?;
    let metadata = fs::metadata(&absolute).map_err(|error| binary_error(error.to_string()))?;
    if !metadata.is_file() {
        return Err(binary_error("it is not a file".to_owned()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(binary_error("it is not executable".to_owned()));
        }
    }
    Ok(absolute)
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, path::Path};

    use super::program_arguments;
    use crate::scenario::Scenario;

    fn scenario(top_level: &str) -> Scenario {
        let scenario = Scenario::from_toml_str(&format!(
            r#"
schema_version = 1
name = "arguments"
description = "d"
fixture = "f"
sentinels = ["keep"]
profiles = ["default"]
{top_level}
[[steps]]
step = "settle"
"#
        ))
        .expect("a scenario");
        scenario.validate().expect("a valid scenario");
        scenario
    }

    #[test]
    fn the_fixture_root_is_the_only_argument_unless_the_scenario_reduces_the_confirmation() {
        let root = Path::new("/tmp/xh-1/fx");

        assert_eq!(
            program_arguments(&scenario(""), root),
            [OsString::from("/tmp/xh-1/fx")]
        );
        // The flag comes first, and the root, which the runner has checked it owns, stays last.
        assert_eq!(
            program_arguments(&scenario("disable_delete_confirmation = true"), root),
            [
                OsString::from("--disable-delete-confirmation"),
                OsString::from("/tmp/xh-1/fx")
            ]
        );
    }
}
