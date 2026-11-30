#!/usr/bin/env bash
# Fail unless tests.yml and ci.yml finished green on <sha>.
#
# Usage: GH_TOKEN=... GITHUB_REPOSITORY=owner/repo require-green-workflows.sh <sha>
# Waits for runs still in progress. WAIT_TIMEOUT_SECONDS (default 1800) bounds
# the wait per workflow and POLL_SECONDS (default 30) the poll interval.
set -euo pipefail

SHA="${1:?usage: $0 <sha>}"
: "${GITHUB_REPOSITORY:?}"
TIMEOUT="${WAIT_TIMEOUT_SECONDS:-1800}"
POLL="${POLL_SECONDS:-30}"

# Newest push or workflow_dispatch run for the exact SHA, as `status conclusion run_url`.
latest_run() {
  gh api "repos/$GITHUB_REPOSITORY/actions/workflows/$1/runs?head_sha=$SHA&per_page=20" \
    --jq '[.workflow_runs[] | select(.head_sha == "'"$SHA"'" and (.event == "push" or .event == "workflow_dispatch"))]
          | sort_by(.created_at, .run_attempt) | last
          | if . == null then "" else "\(.status) \(.conclusion // "none") \(.html_url)" end'
}

check() {
  local wf="$1" end line status conclusion url
  end=$((SECONDS + TIMEOUT))
  while :; do
    line="$(latest_run "$wf")"
    if [ -z "$line" ]; then
      status=missing
    else
      read -r status conclusion url <<<"$line"
    fi
    if [ "$status" = completed ]; then
      case "$conclusion" in
        success)
          echo "$wf is green on $SHA: $url"
          return 0
          ;;
        cancelled)
          echo "::error::$wf was cancelled on $SHA ($url). Push-group concurrency cancels a run when a newer push lands; rerun the workflow for this SHA, then rerun this job."
          return 1
          ;;
        *)
          echo "::error::$wf concluded '$conclusion' on $SHA ($url). Fix it before releasing."
          return 1
          ;;
      esac
    fi
    if [ "$SECONDS" -ge "$end" ]; then
      if [ "$status" = missing ]; then
        echo "::error::No $wf run found for $SHA (push or workflow_dispatch). Run it on this commit, then rerun this job."
      else
        echo "::error::$wf is still $status on $SHA after ${TIMEOUT}s ($url)."
      fi
      return 1
    fi
    echo "Waiting for $wf on $SHA (status: $status)"
    sleep "$POLL"
  done
}

rc=0
for wf in tests.yml ci.yml; do
  check "$wf" || rc=1
done
exit "$rc"
