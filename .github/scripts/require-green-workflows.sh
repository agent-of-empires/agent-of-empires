#!/usr/bin/env bash
# Fail unless tests.yml and ci.yml finished green on <sha>.
#
# Usage: GH_TOKEN=... GITHUB_REPOSITORY=owner/repo require-green-workflows.sh <sha>
# Waits for runs still in progress. WAIT_TIMEOUT_SECONDS (default 1800) bounds
# the wait and POLL_SECONDS (default 30) the poll interval. A missing or
# cancelled run is fixed with `gh workflow run <wf> --ref <tag or branch at SHA>`;
# the workflow file at that ref needs the workflow_dispatch trigger.
set -euo pipefail

SHA="${1:?usage: $0 <sha>}"
: "${GITHUB_REPOSITORY:?}"
TIMEOUT="${WAIT_TIMEOUT_SECONDS:-1800}"
POLL="${POLL_SECONDS:-30}"

# Judge the newest run per workflow for the exact SHA as `state [detail] url`.
# Only push and workflow_dispatch runs count; merge_group runs are ignored because
# tests.yml may skip jobs there. Cancelled runs count: a cancelled newest run blocks.
# Newest run (created_at, run_attempt) decides: running while unfinished, else its
# conclusion; no run at all gives missing.
# Retries so a transient API error does not fail the gate.
latest_run() {
  for _ in 1 2 3; do
    # shellcheck disable=SC2016 # jq program, not shell
    gh api "repos/$GITHUB_REPOSITORY/actions/workflows/$1/runs?head_sha=$SHA&per_page=50" \
      --jq '[.workflow_runs[] | select(.head_sha == "'"$SHA"'" and (.event | IN("push", "workflow_dispatch")))] | sort_by(.created_at, .run_attempt) as $r
            | if ($r | length) == 0 then "missing"
              else ($r | last) as $n
                | if $n.status != "completed" then "running \($n.status) \($n.html_url)"
                  else "\($n.conclusion // "none") \($n.html_url)" end end' && return 0
    sleep 5
  done
  return 1
}

# The conclusion of the macOS job in run $1.
macos_result() {
  for _ in 1 2 3; do
    gh api "repos/$GITHUB_REPOSITORY/actions/runs/$1/jobs?per_page=100" \
      --jq '.jobs[] | select(.name == "Cargo Test (macos)") | .conclusion' && return 0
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
    success)
      [ "$wf" = tests.yml ] || return 0
      # A push run is also green when a newer commit took its macOS turn (macos-turn.cjs).
      if ! line="$(macos_result "${url##*/}")"; then
        echo "::error::Could not read the jobs of $url (GitHub API error)."
        return 1
      fi
      [ "$line" = skipped ] || return 0
      echo "::error::$wf skipped macOS on $SHA ($url), because a newer commit took its place. Run 'gh workflow run $wf --ref <tag or branch at $SHA>', then rerun this job."
      return 1
      ;;
    cancelled)
      echo "::error::$wf was cancelled on $SHA ($url). Run 'gh workflow run $wf --ref <tag or branch at $SHA>' (the workflow file at that ref needs the workflow_dispatch trigger), then rerun this job. For a nightly, main has usually moved past $SHA and no ref names it, so the next nightly is the recovery."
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
hinted=""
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
          # A missing run never appears by itself; say how to create one while the gate still waits.
          case " $hinted " in
            *" $wf "*) ;;
            *)
              hinted="$hinted $wf"
              echo "::warning::No $wf run for $SHA yet. Start one now with 'gh workflow run $wf --ref <tag or branch at $SHA>'; this job keeps waiting and picks it up."
              ;;
          esac
          timeouts+=("::error::No $wf run found for $SHA (push or workflow_dispatch; merge_group runs do not count). Run 'gh workflow run $wf --ref <tag or branch at $SHA>' (the workflow file at that ref needs the workflow_dispatch trigger), then rerun this job. For a nightly, main has usually moved past $SHA and no ref names it, so the next nightly is the recovery.")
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
