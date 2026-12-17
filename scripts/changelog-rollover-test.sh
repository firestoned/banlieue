#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# Tests for scripts/changelog-rollover.sh in a throwaway directory: below the
# limit nothing moves; at the limit the log moves unchanged to a dated archive
# and a new log points at it; a second rollover on the same day never
# overwrites the first; bad input is refused.
#
# Usage: scripts/changelog-rollover-test.sh
set -euo pipefail

SCRIPT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/changelog-rollover.sh"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cd "$WORK"

export CHANGELOG_FILE="$WORK/CHANGELOG.md"
export CHANGELOG_ARCHIVE_DIR="$WORK/changelog"
export CHANGELOG_ROLLOVER_ENTRIES=3
export CHANGELOG_ROLLOVER_DATE=2026-01-02

failures=0
ok() { echo "ok   $1"; }
fail() { echo "FAIL $1"; failures=$((failures + 1)); }

write_log() { # number of entries
  {
    echo "# Changelog"
    for ((i = $1; i > 0; i--)); do
      printf '\n## [2026-01-%02d 10:00] - entry %d\n\n**Author:** Test\n' "$i" "$i"
    done
  } >"$CHANGELOG_FILE"
}

reset() { rm -rf "$CHANGELOG_FILE" "$CHANGELOG_ARCHIVE_DIR"; }

# Below the limit: nothing moves.
reset; write_log 2
before=$(cat "$CHANGELOG_FILE")
bash "$SCRIPT" >/dev/null
if [[ "$(cat "$CHANGELOG_FILE")" == "$before" && ! -e "$CHANGELOG_ARCHIVE_DIR" ]]; then
  ok "below the limit leaves the log alone"
else
  fail "below the limit leaves the log alone"
fi

# At the limit: archived unchanged, new log empty of entries and pointing at it.
reset; write_log 3
before=$(cat "$CHANGELOG_FILE")
bash "$SCRIPT" >/dev/null
archive="$CHANGELOG_ARCHIVE_DIR/2026-01-02.md"
if [[ -f "$archive" && "$(cat "$archive")" == "$before" ]]; then
  ok "at the limit the log moves unchanged to the dated archive"
else
  fail "at the limit the log moves unchanged to the dated archive"
fi
if ! grep -qE '^## \[' "$CHANGELOG_FILE" && grep -q 'changelog/2026-01-02.md' "$CHANGELOG_FILE" \
  && grep -q 'moved 3 entries' "$CHANGELOG_FILE"; then
  ok "the new log has no entries and names the archive"
else
  fail "the new log has no entries and names the archive"
fi

# Second rollover the same day: a suffixed archive, the first untouched.
first=$(cat "$archive")
write_log 3
bash "$SCRIPT" >/dev/null
if [[ -f "$CHANGELOG_ARCHIVE_DIR/2026-01-02-2.md" && "$(cat "$archive")" == "$first" ]]; then
  ok "a same-day rollover never overwrites the earlier archive"
else
  fail "a same-day rollover never overwrites the earlier archive"
fi

# --force rolls over below the limit; an empty log is never archived.
reset; write_log 1
bash "$SCRIPT" --force >/dev/null
if [[ -f "$CHANGELOG_ARCHIVE_DIR/2026-01-02.md" ]]; then ok "--force rolls over below the limit"; else fail "--force rolls over below the limit"; fi
bash "$SCRIPT" --force >/dev/null
if [[ ! -e "$CHANGELOG_ARCHIVE_DIR/2026-01-02-2.md" ]]; then ok "a log with no entries is not archived"; else fail "a log with no entries is not archived"; fi

# Bad input is refused and moves nothing.
reset; write_log 3
expect_refused() { # case name, then env assignments / args
  local name="$1"; shift
  local status=0
  env "$@" bash "$SCRIPT" ${ARG:+"$ARG"} >/dev/null 2>&1 || status=$?
  if (( status != 0 )) && [[ ! -e "$CHANGELOG_ARCHIVE_DIR" ]]; then ok "$name"; else fail "$name (exit $status)"; fi
}
expect_refused "a non-numeric limit is refused" CHANGELOG_ROLLOVER_ENTRIES=many
expect_refused "a zero limit is refused" CHANGELOG_ROLLOVER_ENTRIES=0
expect_refused "a malformed date is refused" CHANGELOG_ROLLOVER_DATE='2026-01-02/../../x'
ARG=--bogus expect_refused "an unknown flag is refused"
expect_refused "a missing log is refused" CHANGELOG_FILE="$WORK/missing.md"

if (( failures > 0 )); then
  echo "$failures failure(s)"
  exit 1
fi
echo "✓ all changelog-rollover cases pass"
