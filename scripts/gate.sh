#!/usr/bin/env bash
# Local checks. Each step prints one line; a failing step prints its output and stops the run.
#
#   scripts/gate.sh            everything, on the dev build. Run it before opening a pull request.
#   scripts/gate.sh --fast     while editing: lints, then tests only for the crates that differ from
#                              the base branch and the crates that depend on them.
#   scripts/gate.sh --part <name>  one part of the tests: device, tools or rest. ci.yml runs each on a
#                              machine of its own, beside the lints.
#   scripts/gate.sh --release  everything, with the C interface and security checks run on the
#                              release build. Run it before publishing.
#
#   GATE_BASE=<ref>            compare --fast against this instead of origin/main
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

mode="${1:-}"
case "$mode" in
  "" | --fast | --release) part="" ;;
  --part) part="${2:-}" ;;
  -h | --help) awk 'NR > 1 { if (!sub(/^# ?/, "")) exit; print }' "$0"; exit 0 ;;
  *) echo "gate: unknown option $mode (try --help)" >&2; exit 2 ;;
esac

if [[ -n "${REPL_ID:-}" ]]; then
  # shellcheck disable=SC1091
  source scripts/replit-env.sh
fi
command -v cargo >/dev/null || export PATH="$PATH:$HOME/.cargo/bin"

cargo=(cargo)
if command -v cargo-gc >/dev/null; then cargo=(cargo gc); fi

logs="$(mktemp -d)"
trap 'rm -rf "$logs"' EXIT
started=$SECONDS

# step <name> <command...>
step() {
  local name="$1" from=$SECONDS
  shift
  printf '%-34s' "$name"
  if "$@" >"$logs/step" 2>&1; then
    echo "ok  $((SECONDS - from))s"
  else
    echo "FAILED"
    cat "$logs/step"
    exit 1
  fi
}

# Files that differ from the base branch: committed, uncommitted and untracked.
changed_files() {
  local base
  base="$(git merge-base "${GATE_BASE:-origin/main}" HEAD)" || {
    echo "gate: no base to compare with; fetch origin/main or set GATE_BASE" >&2
    return 1
  }
  git diff --name-only "$base"
  git ls-files --others --exclude-standard
}

# Crates in each part, chosen so that all three take about as long to compile. A new crate is in
# "rest" until someone moves it.
device="crates/skymux-client"
tools="crates/skymux-cli crates/skymux-eval crates/skymux-ffi crates/skymux-net" # Also builds what the C interface and the security checks need.
crates="$(ls -d crates/*)"
case "$part" in
  "") ;;
  device) crates="$(printf '%s\n' $device)" ;;
  tools) crates="$(printf '%s\n' $tools)" ;;
  rest) crates="$(printf '%s\n' $device $tools | grep -vxFf - <(echo "$crates"))" ;;
  *) echo "gate: unknown part $part" >&2; exit 2 ;;
esac
packages=(--workspace)
if [[ -n "$part" ]]; then
  packages=()
  for dir in $crates; do
    packages+=(-p "$(sed -n 's/^name = "\(.*\)"/\1/p' "$dir/Cargo.toml" | head -1)")
  done
fi

# Everything the checks run: test programs, the CLI and the C library. One command for all three,
# because a plain `cargo build` leaves out the features tests turn on in dependencies and compiles
# them, and the whole workspace, a second time.
build_all() {
  "${cargo[@]}" build --locked "${packages[@]}" --lib --bins --tests "$@"
}

# Crate directories whose tests a change can affect, one per line. Fails rather than list too few.
affected_crates() {
  local dirs dir package tree
  if grep -qE '^(Cargo\.(toml|lock)|rust-toolchain\.toml|\.cargo/)' <<<"$1"; then
    ls -d crates/*
    return
  fi
  dirs="$(sed -nE 's|^(crates/[^/]+)/.*|\1|p' <<<"$1" | sort -u)"
  for dir in $dirs; do
    [[ -f "$dir/Cargo.toml" ]] || continue
    package="$(sed -n 's/^name = "\(.*\)"/\1/p' "$dir/Cargo.toml" | head -1)"
    # The inverted tree lists the crate and everything in the workspace that uses it.
    tree="$(cargo tree --locked --workspace --edges all --prefix none --invert "$package")" || exit 1
    grep -o 'crates/[^)]*' <<<"$tree" || exit 1
    # Its tests start the skymux program, which Cargo can't express as a dependency.
    if grep -q crates/skymux-cli <<<"$tree"; then echo crates/skymux-eval; fi
  done | sort -u
}

# Build, then run the affected crates' test programs side by side. The build covers the whole
# workspace because `-p` also picks different dependency features and compiles them again.
test_crates() {
  local crates="$1" dir binary pids=() names=() failed=0 i
  # The JSON is for this script; the compiler's own messages go to stderr.
  build_all --message-format=json-render-diagnostics >"$logs/json" || return 1
  while read -r dir binary; do
    grep -qx "$dir" <<<"$crates" || continue
    (cd "$dir" && exec "$binary" --quiet) >"$logs/test-${#pids[@]}" 2>&1 &
    pids+=("$!")
    names+=("$binary")
  done < <(sed -nE '/"test":true\},"features"/s|.*"manifest_path":"[^"]*/(crates/[^/"]+)/Cargo.toml".*"executable":"([^"]+)".*|\1 \2|p' "$logs/json")
  [[ ${#pids[@]} -gt 0 ]] || { echo "no test programs found for: $crates"; return 1; }
  for i in "${!pids[@]}"; do
    wait "${pids[$i]}" || { failed=1; echo "--- ${names[$i]}"; cat "$logs/test-$i"; }
  done
  return "$failed"
}

# <profile directory>
c_interface() {
  local out="$PWD/target/$1"
  "${CC:-cc}" -O2 eval/test_ffi.c -I crates/skymux-ffi/include -L "$out" "-Wl,-rpath,$out" \
    -lskymux_ffi -o "$out/skymux_test_ffi" &&
    "$out/skymux-dev" ffi-check --harness "$out/skymux_test_ffi"
}

# Fails if a request does. How long they take isn't checked: machines in CI are too busy for that.
satellite_link() {
  ./target/debug/skymux-dev eval-geo --out "$logs/geo.json" &&
    jq -e '[.[] | objects | select(has("ok")) | .ok | split("/")] | length > 0 and all(.[0] == .[1])' "$logs/geo.json"
}

finish() {
  echo "All checks passed in $((SECONDS - started))s."
  exit 0
}

if [[ "$mode" == --fast ]]; then
  changed="$(changed_files)"
  if ! grep . <<<"$changed" | grep -qvE '\.(md|txt)$'; then
    echo "Nothing to check: no code differs from the base branch."
    exit 0
  fi
  crates="$(affected_crates "$changed")"
  if [[ -n "$crates" ]]; then
    step "Format" cargo fmt --all --check
    step "Clippy" "${cargo[@]}" clippy --locked --workspace --all-targets -- -D warnings
    step "Tests ($(wc -w <<<"$crates" | tr -d ' ') of $(ls -d crates/* | wc -l | tr -d ' ') crates)" test_crates "$crates"
  fi
  # The security checks also read the phone apps and the deploy files.
  [[ -n "$crates" ]] || step "Build" build_all
  if grep -qx crates/skymux-ffi <<<"$crates" || grep -qx eval/test_ffi.c <<<"$changed"; then
    step "C interface" c_interface debug
  fi
  step "Security checks" ./target/debug/skymux-dev security-check
  finish
fi

if [[ -z "$part" ]]; then
  step "Format" cargo fmt --all --check
  step "Clippy" "${cargo[@]}" clippy --locked --workspace --all-targets -- -D warnings
fi
step "Build" build_all
if [[ "$part" == tools ]]; then
  # Mostly waits, so the tests run meanwhile.
  satellite_link >"$logs/satellite" 2>&1 &
  link=$!
fi
step "Tests" test_crates "$crates"
[[ "$part" != tools ]] || step "Requests over a satellite link" eval 'wait "$link" || { cat "$logs/satellite"; false; }'
step "Tests in documentation" "${cargo[@]}" test --locked "${packages[@]}" --doc
[[ -z "$part" || "$part" == tools ]] || finish
profile=debug
if [[ "$mode" == --release ]]; then
  profile=release
  step "Release build" "${cargo[@]}" build --locked --release --workspace
fi
step "C interface" c_interface "$profile"
step "Security checks" "./target/$profile/skymux-dev" security-check
finish
