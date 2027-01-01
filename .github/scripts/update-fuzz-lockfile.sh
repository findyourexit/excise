#!/usr/bin/env bash
# Brings `fuzz/Cargo.lock` in line with the root `Cargo.lock`. Run it from the repository root
# after a change to the root's dependencies:
#
#   bash .github/scripts/update-fuzz-lockfile.sh
#
# The `fuzz` package is outside the workspace, so it has a lockfile of its own, and it depends on
# `excise` by path: a new requirement in the root `Cargo.toml` makes that lockfile stale, and
# everything that builds the fuzz targets with `--locked` fails. Renovate updates only the root.
#
# Cargo on its own would take the newest release that meets the new requirement, which can be one
# that is younger than the release age `.github/renovate.json5` asks for. So the versions come
# from the root lockfile instead: Cargo is given all of the root's entries, and those of the fuzz
# lockfile that the root has no compatible version of, and keeps the ones it needs. A version that
# neither lockfile had is refused, and `fuzz/Cargo.lock` is then left as it was.

set -euo pipefail
export LC_ALL=C

readonly ROOT='Cargo.lock'
readonly FUZZ='fuzz/Cargo.lock'

fail() {
  echo "update-fuzz-lockfile: $1" >&2
  exit 1
}

[[ -f "$ROOT" && -f "$FUZZ" ]] || fail "run it from the repository root: $ROOT and $FUZZ are not both here"

scratch="$(mktemp -d)"
cp "$FUZZ" "$scratch/before"
finish() {
  [[ -e "$scratch/updated" ]] || cp "$scratch/before" "$FUZZ"
  rm -rf "$scratch"
}
trap finish EXIT

# A lockfile is paragraphs, one for each package. `value` reads a field of the current one.
# shellcheck disable=SC2016 # awk reads the dollars, not the shell
readonly VALUE='
  function value(name,   text) {
    if (!match($0, "\n" name " = \"[^\"]*\"")) return ""
    text = substr($0, RSTART, RLENGTH)
    gsub(/^[^"]*"|"$/, "", text)
    return text
  }
'

# The packages that come from a registry, one line each: name, version, checksum.
registry_packages() {
  awk "$VALUE"'
    BEGIN { RS = "" }
    /^\[\[package\]\]/ && value("source") != "" {
      print value("name"), value("version"), value("checksum")
    }' "$@" | sort -u
}

# Two versions are compatible when their first number that is not zero is the same one.
awk "$VALUE"'
  function series(   part) {
    split(value("version"), part, /[.+-]/)
    if (part[1] != 0) return value("name") " " part[1]
    if (part[2] != 0) return value("name") " 0." part[2]
    return value("name") " 0.0." part[3]
  }
  BEGIN { RS = ""; ORS = "\n\n" }
  FNR == NR { print; if (/^\[\[package\]\]/) root[series()]; next }
  /^\[\[package\]\]/ && !(series() in root)
' "$ROOT" "$scratch/before" > "$FUZZ"

cargo update --quiet --workspace --manifest-path fuzz/Cargo.toml

unknown="$(comm -13 <(registry_packages "$ROOT" "$scratch/before") <(registry_packages "$FUZZ"))"
[[ -z "$unknown" ]] || fail "Cargo chose versions that neither lockfile had:"$'\n'"$unknown"
touch "$scratch/updated"

echo "$FUZZ now has, from $ROOT:"
comm -13 <(registry_packages "$scratch/before") <(registry_packages "$FUZZ")
