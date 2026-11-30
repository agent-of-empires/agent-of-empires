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

# Summarize the runs for the exact SHA as `state [detail] url`: success if any run
# succeeded, running while one is unfinished, else the newest conclusion, else missing.
# Events: push, workflow_dispatch, and merge_group (the queue commit lands on main).
# Retries so a transient API error does not fail the gate.
latest_run() {
  for _ in 1 2 3; do
    # shellcheck disable=SC2016 # jq program, not shell
    gh api "repos/$GITHUB_REPOSITORY/actions/workflows/$1/runs?head_sha=$SHA&per_page=50" \
      --jq '[.workflow_runs[] | select(.head_sha == "'"$SHA"'" and (.event | IN("push", "workflow_dispatch", "merge_group")))]
            | sort_by(.created_at, .run_attempt) as $r
            | if ($r | length) == 0 then "missing"
              elif any($r[]; .conclusion == "success") then "success \(first($r[] | select(.conclusion == "success")).html_url)"
              elif any($r[]; .status != "completed") then "running \(first($r[] | select(.status != "completed")).status) \(first($r[] | select(.status != "completed")).html_url)"
              else "\($r | last | .conclusion // "none") \($r | last | .html_url)" end' && return 0
    sleep 5
  done
  return 1
}

check() {
  local wf="$1" end line state detail url
  end=$((SECONDS + TIMEOUT))
  while :; do
    if ! line="$(latest_run "$wf")"; then
      echo "::error::Could not query $wf runs for $SHA (GitHub API error)."
      return 1
    fi
    case "$line" in
      missing) state=missing detail=missing url="" ;;
      running\ *) read -r state detail url <<<"$line" ;;
      *) read -r state url <<<"$line"; detail="" ;;
    esac
    case "$state" in
      success)
        echo "$wf is green on $SHA: $url"
        return 0
        ;;
      cancelled)
        echo "::error::$wf was cancelled on $SHA ($url). Push-group concurrency cancels a run when a newer push lands; rerun the workflow for this SHA, then rerun this job."
        return 1
        ;;
      running | missing) ;;
      *)
        echo "::error::$wf concluded '$state' on $SHA ($url). Fix it before releasing."
        return 1
        ;;
    esac
    if [ "$SECONDS" -ge "$end" ]; then
      if [ "$state" = missing ]; then
        echo "::error::No $wf run found for $SHA (push, workflow_dispatch or merge_group). Run it on this commit, then rerun this job."
      else
        echo "::error::$wf is still $detail on $SHA after ${TIMEOUT}s ($url)."
      fi
      return 1
    fi
    echo "Waiting for $wf on $SHA (status: $detail)"
    sleep "$POLL"
  done
}

rc=0
for wf in tests.yml ci.yml; do
  check "$wf" || rc=1
done
exit "$rc"
