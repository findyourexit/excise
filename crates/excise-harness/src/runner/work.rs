//! Where a run puts its fixture, its scratch area, and its records.

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::{
    io,
    path::{Path, PathBuf},
};

use tempfile::TempDir;

#[cfg(target_os = "linux")]
use crate::safety::available_bytes;

/// The file system of a Linux host that is kept in memory and that every user can write to.
#[cfg(target_os = "linux")]
const MEMORY: &str = "/dev/shm";

/// The least free space in which records are kept in memory. The recording of the longest
/// scenarios is some tens of megabytes, and a container's `/dev/shm` holds 64 MiB by default.
#[cfg(target_os = "linux")]
const MEMORY_ROOM: u64 = 1024 * 1024 * 1024;

/// The directory that fixtures and scratch areas are built in by default.
///
/// It is `$EXCISE_E2E_TMPDIR` when that is set. Otherwise it is `/tmp` on Unix, where a short path
/// keeps the deletion dialog readable (the system temporary directory on macOS is over fifty
/// characters long), and the system temporary directory elsewhere. The dialog is at most 78
/// columns wide, and the Windows temporary directory is too long for it, so set the variable to a
/// short directory there.
#[must_use]
pub fn work_base() -> PathBuf {
    if let Some(dir) = std::env::var_os("EXCISE_E2E_TMPDIR").filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    #[cfg(unix)]
    {
        let tmp = PathBuf::from("/tmp");
        if tmp.is_dir() {
            return tmp;
        }
    }
    std::env::temp_dir()
}

/// Creates the directory, private to its owner, that a run's records are written in while it is
/// timed: the event file, which the program writes from the loop that draws frames, and the
/// recording, which the harness writes from the loop that reads them.
///
/// On Linux it is in memory when there is room. On a disk, a write of a few bytes waits for the
/// file system's journal when that is full, and generating and deleting fixtures of tens of
/// thousands of files fills it: for up to 350 ms on a hosted runner. Either loop then stands still,
/// and the run measures a stall the program does not have without its event file. Elsewhere, and
/// where there is no such room, it is in `work_dir`.
pub(super) fn record_dir(work_dir: &Path) -> io::Result<TempDir> {
    #[cfg(target_os = "linux")]
    {
        let memory = Path::new(MEMORY);
        if is_in_memory(memory)
            && available_bytes(memory).is_some_and(|free| free >= MEMORY_ROOM)
            && let Ok(dir) = private_dir(memory)
        {
            return Ok(dir);
        }
    }
    private_dir(work_dir)
}

fn private_dir(parent: &Path) -> io::Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("xh-records-");
    #[cfg(unix)]
    builder.permissions(std::fs::Permissions::from_mode(0o700));
    builder.tempdir_in(parent)
}

#[cfg(target_os = "linux")]
fn is_in_memory(directory: &Path) -> bool {
    const TMPFS_MAGIC: u64 = 0x0102_1994;
    rustix::fs::statfs(directory)
        .is_ok_and(|file_system| u64::try_from(file_system.f_type) == Ok(TMPFS_MAGIC))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_in_memory_where_there_is_room_and_in_the_work_directory_elsewhere() {
        let work = tempfile::tempdir().expect("a work directory");

        let records = record_dir(work.path()).expect("a directory for the records");

        #[cfg(target_os = "linux")]
        let parent = if is_in_memory(Path::new(MEMORY))
            && available_bytes(Path::new(MEMORY)).is_some_and(|free| free >= MEMORY_ROOM)
        {
            Path::new(MEMORY)
        } else {
            work.path()
        };
        #[cfg(not(target_os = "linux"))]
        let parent = work.path();
        assert_eq!(records.path().parent(), Some(parent));
        #[cfg(unix)]
        {
            let mode = records
                .path()
                .metadata()
                .expect("its metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "nobody else may read the records");
        }
    }
}
