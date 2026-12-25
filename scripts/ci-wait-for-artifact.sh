#!/usr/bin/env bash
# Waits until another job of the same GitHub Actions run has uploaded an artifact, and stops if that
# job fails first. It lets a job prepare its machine while another one builds what it needs;
# with `needs:` it would start only after the build.
#
#   scripts/ci-wait-for-artifact.sh <artifact> <name of the job>   with GH_TOKEN set
set -euo pipefail
artifact="$1" job="$2"
run="repos/$GITHUB_REPOSITORY/actions/runs/$GITHUB_RUN_ID"

# GitHub allows all jobs of a repository together only so many questions an hour. When they ran out, builds
# that were ready went unnoticed. So this asks every ten seconds, and about the other job once a minute.
for round in {1..90}; do
  # GitHub's API fails now and then. The next round asks again.
  found="$(gh api "$run/artifacts?name=$artifact&per_page=1" --jq .total_count)" || found=0
  [[ "$found" == 0 ]] || exit 0
  if ((round % 6 == 0)); then
    failed="$(gh api "$run/attempts/$GITHUB_RUN_ATTEMPT/jobs?per_page=100" \
      | jq -r --arg job "$job" '.jobs[] | select(.name | endswith($job)) | select(.conclusion == "failure" or .conclusion == "cancelled") | .name')" || failed=""
    if [[ -n "$failed" ]]; then
      echo "::error::$artifact won't come, because this job ended early: $failed"
      exit 1
    fi
  fi
  sleep 10
done
echo "::error::$artifact did not come in 15 minutes"
exit 1
