#!/usr/bin/env bash
# Downloads Chrome's headless shell on a GitHub machine and sets SHELL_PATH for the job's next steps.
set -euo pipefail
version="$(curl -fsSL https://googlechromelabs.github.io/chrome-for-testing/LATEST_RELEASE_STABLE)"
curl -fsSL -o "$RUNNER_TEMP/shell.zip" "https://storage.googleapis.com/chrome-for-testing-public/$version/linux64/chrome-headless-shell-linux64.zip"
unzip -q "$RUNNER_TEMP/shell.zip" -d "$RUNNER_TEMP"
shell="$RUNNER_TEMP/chrome-headless-shell-linux64/chrome-headless-shell"
"$shell" --version
echo "SHELL_PATH=$shell" >> "$GITHUB_ENV"
