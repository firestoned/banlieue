#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# Rolls the engineering log over once it holds CHANGELOG_ROLLOVER_ENTRIES
# entries: .claude/CHANGELOG.md moves, unchanged, to
# .claude/changelog/<date>.md (the date of the rollover) and a new, empty log
# takes its place. Run before prepending an entry; below the limit it does
# nothing.
#
# Usage: scripts/changelog-rollover.sh [--force]
#   --force  roll over whatever the entry count
#
# Environment (defaults in brackets):
#   CHANGELOG_FILE              [.claude/CHANGELOG.md]
#   CHANGELOG_ARCHIVE_DIR       [.claude/changelog]
#   CHANGELOG_ROLLOVER_ENTRIES  [50]
#   CHANGELOG_ROLLOVER_DATE     [today, YYYY-MM-DD]
set -euo pipefail

readonly DEFAULT_ROLLOVER_ENTRIES=50
readonly ENTRY_HEADING_RE='^## \['

changelog="${CHANGELOG_FILE:-.claude/CHANGELOG.md}"
archive_dir="${CHANGELOG_ARCHIVE_DIR:-.claude/changelog}"
limit="${CHANGELOG_ROLLOVER_ENTRIES:-$DEFAULT_ROLLOVER_ENTRIES}"
date="${CHANGELOG_ROLLOVER_DATE:-$(date +%F)}"

force=0
case "${1:-}" in
  "") ;;
  --force) force=1 ;;
  *) echo "usage: $0 [--force]" >&2; exit 2 ;;
esac

[[ "$limit" =~ ^[1-9][0-9]*$ ]] || { echo "CHANGELOG_ROLLOVER_ENTRIES must be a positive integer: $limit" >&2; exit 2; }
[[ "$date" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || { echo "CHANGELOG_ROLLOVER_DATE must be YYYY-MM-DD: $date" >&2; exit 2; }
[[ -f "$changelog" ]] || { echo "no changelog at $changelog" >&2; exit 1; }

entries=$(grep -cE "$ENTRY_HEADING_RE" "$changelog" || true)

if (( ! force && entries < limit )); then
  echo "✓ $changelog holds $entries of $limit entries; no rollover"
  exit 0
fi
if (( entries == 0 )); then
  echo "✓ $changelog holds no entries; nothing to roll over"
  exit 0
fi

mkdir -p "$archive_dir"
archive="$archive_dir/$date.md"
suffix=1
while [[ -e "$archive" ]]; do
  suffix=$((suffix + 1))
  archive="$archive_dir/$date-$suffix.md"
done

mv "$changelog" "$archive"
cat >"$changelog" <<EOF
# Changelog

Engineering log, newest entry first. Every entry carries \`**Author:**\`.

Rolled over every $limit entries (\`make changelog-rollover\`): older entries are
in [\`changelog/\`](changelog/), one file per rollover, named by the date it was
rolled. The last rollover moved $entries entries to
[\`$(basename "$archive")\`](changelog/$(basename "$archive")).
EOF

echo "✓ rolled $entries entries over to $archive; $changelog starts empty"
