#!/usr/bin/env bash
# Says whether CI has to run the Rust checks: prints "yes", or "no" and why. It says yes whenever it
# isn't sure. Which tests a change can break is not worth guessing here, because all of them take
# about ten seconds.
#
#   scripts/ci-needed.sh   in GitHub Actions, with GH_TOKEN set and at least two commits checked out
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

needed() { echo "yes"; exit 0; }

case "$GITHUB_EVENT_NAME $GITHUB_REF" in
  "pull_request "* | "push refs/heads/main") ;;
  *) needed ;; # A release or a run by hand.
esac
changed="$(git diff --name-only HEAD^1 HEAD)" || needed
[[ -n "$changed" ]] || needed

# No test reads a Markdown file.
if ! grep -qvE '\.md$' <<<"$changed"; then
  echo "no: only documentation changed"
  exit 0
fi

# Main: skip what its pull request tested, file for file. That is the case when the pull request
# already had everything on main. Main writes the caches, so it runs when their contents change.
[[ "$GITHUB_EVENT_NAME" == push ]] || needed
if grep -qE '^(Cargo\.(toml|lock)|crates/[^/]+/Cargo\.toml|rust-toolchain\.toml|\.github/)' <<<"$changed"; then
  needed
fi
api="repos/$GITHUB_REPOSITORY"
head="$(gh api "$api/commits/$GITHUB_SHA/pulls" \
  --jq "map(select(.merge_commit_sha == \"$GITHUB_SHA\" and .base.ref == \"main\")) | .[0].head.sha // empty")" || needed
[[ -n "$head" ]] || needed
tree="$(gh api "$api/git/commits/$head" --jq .tree.sha)" || needed
[[ "$tree" == "$(git rev-parse 'HEAD^{tree}')" ]] || needed
passed="$(gh api "$api/actions/workflows/ci.yml/runs?head_sha=$head&event=pull_request&status=success&per_page=1" \
  --jq .total_count)" || needed
[[ "$passed" -gt 0 ]] || needed
echo "no: the pull request tested exactly these files at $head"
