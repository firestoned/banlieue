#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# Cancel the still-running workflow runs of a pull request that has just been
# merged. Once the PR is merged, the push to main runs the same workflows on
# the merged tree, so the PR's own runs only spend runner time and can no
# longer gate anything.
#
# Cancels every run that is:
#   - a `pull_request` run on the PR's head branch, from the PR's head
#     repository (a fork's branch of the same name is left alone);
#   - not completed (queued, waiting, pending, requested or in progress);
#   - not this workflow's own run.
#
# A fork's PR is skipped: its `pull_request` token is read-only and cannot
# cancel anything.
#
# Environment:
#   GITHUB_REPOSITORY  owner/repo (set by Actions)
#   HEAD_REF           the PR's head branch
#   HEAD_REPO          the PR's head repository, owner/repo
#   SELF_RUN_ID        this run's id, never cancelled (GITHUB_RUN_ID)
#   GH                 gh binary (default `gh`; the test supplies a fake)
#   GH_TOKEN           a token with `actions: write`
#
# Usage: scripts/cancel-merged-pr-runs.sh
set -euo pipefail

GH="${GH:-gh}"
EXIT_USAGE=2
RUNS_PER_PAGE=100

for var in GITHUB_REPOSITORY HEAD_REF HEAD_REPO SELF_RUN_ID; do
  if [ -z "${!var:-}" ]; then
    echo "cancel-merged-pr-runs: $var is not set" >&2
    exit "$EXIT_USAGE"
  fi
done

if [ "$HEAD_REPO" != "$GITHUB_REPOSITORY" ]; then
  echo "PR from fork $HEAD_REPO: its token cannot cancel runs, nothing to do"
  exit 0
fi

branch="$(jq -rn --arg b "$HEAD_REF" '$b | @uri')"
runs="$("$GH" api --paginate \
  "repos/$GITHUB_REPOSITORY/actions/runs?event=pull_request&branch=$branch&per_page=$RUNS_PER_PAGE" |
  jq -r --arg ref "$HEAD_REF" --arg repo "$HEAD_REPO" --argjson self "$SELF_RUN_ID" '
    .workflow_runs[]
    | select(.event == "pull_request"
             and .head_branch == $ref
             and .head_repository.full_name == $repo
             and .status != "completed"
             and .id != $self)
    | "\(.id)\t\(.name)\t\(.status)"')"

if [ -z "$runs" ]; then
  echo "No unfinished pull_request runs on $HEAD_REF"
  exit 0
fi

while IFS=$'\t' read -r id name status; do
  # A run can finish between the listing and the cancel (HTTP 409): that is
  # the outcome we wanted, so it is reported, not failed on.
  if "$GH" api -X POST "repos/$GITHUB_REPOSITORY/actions/runs/$id/cancel" >/dev/null; then
    echo "Cancelled $name (run $id, was $status)"
  else
    echo "Could not cancel $name (run $id, was $status); it has probably just finished"
  fi
done <<<"$runs"
