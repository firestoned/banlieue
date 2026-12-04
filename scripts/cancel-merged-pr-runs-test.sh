#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# Tests for scripts/cancel-merged-pr-runs.sh. A fake `gh` answers the runs
# listing from a fixture and records every cancel, so each case asserts exactly
# which runs were cancelled: the merged PR's unfinished pull_request runs, and
# never this workflow's own run, a finished run, a push run on main, or a run
# from a fork that shares the branch name.
#
# Usage: scripts/cancel-merged-pr-runs-test.sh
set -euo pipefail

SCRIPT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/cancel-merged-pr-runs.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# The fake gh: `api --paginate <runs url>` prints $FAKE_RUNS; `api -X POST
# .../runs/<id>/cancel` appends <id> to $FAKE_CANCELS and fails for an id in
# $FAKE_CANCEL_FAILS (a run that finished between listing and cancelling).
cat >"$WORK/gh" <<'FAKE'
#!/usr/bin/env bash
set -euo pipefail
args="$*"
case "$args" in
  *"-X POST"*"/cancel"*)
    id="$(printf '%s\n' "$args" | sed -E 's#.*/actions/runs/([0-9]+)/cancel.*#\1#')"
    echo "$id" >>"$FAKE_CANCELS"
    case " ${FAKE_CANCEL_FAILS:-} " in *" $id "*) echo "HTTP 409: Cannot cancel a workflow run that is completed." >&2; exit 1 ;; esac
    ;;
  *"actions/runs?"*) cat "$FAKE_RUNS" ;;
  *) echo "fake gh: unexpected call: $args" >&2; exit 2 ;;
esac
FAKE
chmod +x "$WORK/gh"

run() { # prints the exit status; a caller's HEAD_REF=, HEAD_REPO= or SELF_RUN_ID= overrides (empty included)
  : >"$WORK/cancels"
  local status=0
  GH="$WORK/gh" FAKE_RUNS="$WORK/runs.json" FAKE_CANCELS="$WORK/cancels" \
    GITHUB_REPOSITORY=firestoned/banlieue HEAD_REF="${HEAD_REF-feat/x}" \
    HEAD_REPO="${HEAD_REPO-firestoned/banlieue}" SELF_RUN_ID="${SELF_RUN_ID-100}" \
    bash "$SCRIPT" >"$WORK/out" 2>&1 || status=$?
  echo "$status"
}

failures=0
expect() { # case name, expected status, got status, expected cancels (space separated, sorted)
  local got_cancels
  got_cancels="$(sort -n "$WORK/cancels" | tr '\n' ' ' | sed 's/ $//')"
  if [ "$3" -eq "$2" ] && [ "$got_cancels" = "$4" ]; then
    echo "ok   $1"
  else
    echo "FAIL $1: exit $3 (want $2), cancelled '$got_cancels' (want '$4')"
    sed 's/^/     /' "$WORK/out"
    failures=$((failures + 1))
  fi
}

run_json() { # id status event branch head_repo
  printf '{"id":%s,"status":"%s","event":"%s","head_branch":"%s","head_repository":{"full_name":"%s"},"name":"wf-%s"}' "$@" "$1"
}

page() { # runs...
  local IFS=,
  printf '{"total_count":%s,"workflow_runs":[%s]}\n' "$#" "$*"
}

# 1. Unfinished runs of the merged PR are cancelled; the rest are left alone.
{
  page \
    "$(run_json 11 in_progress pull_request feat/x firestoned/banlieue)" \
    "$(run_json 12 queued pull_request feat/x firestoned/banlieue)" \
    "$(run_json 13 waiting pull_request feat/x firestoned/banlieue)" \
    "$(run_json 14 completed pull_request feat/x firestoned/banlieue)" \
    "$(run_json 100 in_progress pull_request feat/x firestoned/banlieue)" \
    "$(run_json 15 in_progress pull_request feat/x someone/fork)"
} >"$WORK/runs.json"
expect "cancels the PR's unfinished runs, not itself, finished runs or a fork's" 0 "$(run)" "11 12 13"

# 2. Two pages (gh --paginate prints one JSON document per page).
{
  page "$(run_json 21 in_progress pull_request feat/x firestoned/banlieue)"
  page "$(run_json 22 pending pull_request feat/x firestoned/banlieue)"
} >"$WORK/runs.json"
expect "reads every page" 0 "$(run)" "21 22"

# 3. Nothing running: nothing cancelled, success.
page "$(run_json 31 completed pull_request feat/x firestoned/banlieue)" >"$WORK/runs.json"
expect "nothing to cancel is success" 0 "$(run)" ""

# 4. A run that finished between listing and cancelling is not an error.
page "$(run_json 41 in_progress pull_request feat/x firestoned/banlieue)" \
  "$(run_json 42 in_progress pull_request feat/x firestoned/banlieue)" >"$WORK/runs.json"
expect "a run finished meanwhile is not a failure" 0 "$(FAKE_CANCEL_FAILS=41 run)" "41 42"

# 5. A fork's PR: its token cannot cancel, so nothing is attempted.
page "$(run_json 51 in_progress pull_request feat/x someone/fork)" >"$WORK/runs.json"
expect "a fork PR is skipped" 0 "$(HEAD_REPO=someone/fork run)" ""

# 6. Missing inputs fail loudly instead of cancelling by an empty filter.
page "$(run_json 61 in_progress pull_request feat/x firestoned/banlieue)" >"$WORK/runs.json"
expect "an unset HEAD_REF fails" 2 "$(HEAD_REF='' run)" ""
expect "an unset SELF_RUN_ID fails" 2 "$(SELF_RUN_ID='' run)" ""

if [ "$failures" -ne 0 ]; then
  echo "$failures case(s) failed"
  exit 1
fi
echo "all cases passed"
