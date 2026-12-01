#!/usr/bin/env bash
# Fail unless tests.yml and ci.yml finished green on <sha>.
#
# Usage: GH_TOKEN=... GITHUB_REPOSITORY=owner/repo require-green-workflows.sh <sha>
# Waits for runs still in progress. WAIT_TIMEOUT_SECONDS (default 1800) bounds
# the wait and POLL_SECONDS (default 30) the poll interval.
set -euo pipefail

SHA="${1:?usage: $0 <sha>}"
: "${GITHUB_REPOSITORY:?}"
TIMEOUT="${WAIT_TIMEOUT_SECONDS:-1800}"
POLL="${POLL_SECONDS:-30}"

# Judge the runs for the exact SHA per workflow as `state [detail] url`. Cancelled
# runs are ignored; the newest other run decides: running while unfinished, else its
# conclusion. Only cancelled runs give cancelled, none at all gives missing.
# Events: push, workflow_dispatch, and merge_group (the queue commit lands on main).
# Retries so a transient API error does not fail the gate.
latest_run() {
  for _ in 1 2 3; do
    # shellcheck disable=SC2016 # jq program, not shell
    gh api "repos/$GITHUB_REPOSITORY/actions/workflows/$1/runs?head_sha=$SHA&per_page=50" \
      --jq '[.workflow_runs[] | select(.head_sha == "'"$SHA"'" and (.event | IN("push", "workflow_dispatch", "merge_group")))] as $all
            | ($all | map(select(.conclusion != "cancelled")) | sort_by(.created_at, .run_attempt)) as $r
            | if ($all | length) == 0 then "missing"
              elif ($r | length) == 0 then "cancelled \($all | last | .html_url)"
              else ($r | last) as $n
                | if $n.status != "completed" then "running \($n.status) \($n.html_url)"
                  else "\($n.conclusion // "none") \($n.html_url)" end end' && return 0
    sleep 5
  done
  return 1
}

# Sets state, detail and url for $1. Returns 0 green, 1 terminal failure, 2 pending.
judge() {
  local wf="$1" line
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
    success) return 0 ;;
    cancelled)
      echo "::error::$wf was cancelled on $SHA ($url). Push-group concurrency cancels a run when a newer push lands; rerun the workflow for this SHA, then rerun this job."
      return 1
      ;;
    running | missing) return 2 ;;
    *)
      echo "::error::$wf concluded '$state' on $SHA ($url). Fix it before releasing."
      return 1
      ;;
  esac
}

# Both workflows are judged in every poll, so a rerun during the wait is seen.
end=$((SECONDS + TIMEOUT))
while :; do
  failed=0 pending=0 greens=() waiting=() timeouts=()
  for wf in tests.yml ci.yml; do
    rc=0
    judge "$wf" || rc=$?
    case "$rc" in
      0) greens+=("$wf is green on $SHA: $url") ;;
      2)
        pending=1
        waiting+=("Waiting for $wf on $SHA (status: $detail)")
        if [ "$state" = missing ]; then
          timeouts+=("::error::No $wf run found for $SHA (push, workflow_dispatch or merge_group). Run it on this commit, then rerun this job.")
        else
          timeouts+=("::error::$wf is still $detail on $SHA after ${TIMEOUT}s ($url).")
        fi
        ;;
      *) failed=1 ;;
    esac
  done
  [ "$failed" = 0 ] || exit 1
  if [ "$pending" = 0 ]; then
    printf '%s\n' "${greens[@]}"
    exit 0
  fi
  if [ "$SECONDS" -ge "$end" ]; then
    printf '%s\n' "${timeouts[@]}"
    exit 1
  fi
  printf '%s\n' "${waiting[@]}"
  sleep "$POLL"
done
