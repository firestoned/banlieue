#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# Tests for scripts/pre-commit-gitleaks.sh. Each case is a throwaway git
# repository with a stub Makefile, so no gitleaks is downloaded or run: the
# point is that the hook tells a found secret apart from a hook that could not
# scan at all.
#
# Usage: scripts/pre-commit-gitleaks-test.sh
set -euo pipefail

HOOK="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/pre-commit-gitleaks.sh"
FOUND_A_SECRET="found a secret"

PASS=0
FAIL=0
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

repo() { # repo <name> <Makefile body>: a git repository holding that Makefile
  local dir="$WORK/$1"
  mkdir -p "$dir"
  git -C "$dir" init -q
  printf '%b' "$2" >"$dir/Makefile"
  echo "$dir"
}

indent() { # indent <text>: the hook's output under a failing case
  local line
  while IFS= read -r line; do echo "     $line"; done <<<"$1"
}

expect() { # expect <name> <repo> <0|fail> <needle> [<absent needle>]
  local name="$1" dir="$2" want="$3" needle="$4" absent="${5:-}"
  local out status=0
  out="$(cd "$dir" && "$HOOK" 2>&1)" || status=$?
  if [ "$want" = 0 ] && [ "$status" -ne 0 ]; then
    FAIL=$((FAIL + 1)); echo "FAIL $name (exit $status, wanted 0)"; return
  fi
  if [ "$want" = fail ] && [ "$status" -eq 0 ]; then
    FAIL=$((FAIL + 1)); echo "FAIL $name (exit 0, wanted a refusal)"; return
  fi
  if [ -n "$needle" ] && ! grep -qF -- "$needle" <<<"$out"; then
    FAIL=$((FAIL + 1)); echo "FAIL $name (output lacks \"$needle\")"; indent "$out"; return
  fi
  if [ -n "$absent" ] && grep -qF -- "$absent" <<<"$out"; then
    FAIL=$((FAIL + 1)); echo "FAIL $name (output says \"$absent\")"; indent "$out"; return
  fi
  PASS=$((PASS + 1)); echo "ok   $name"
}

clean="$(repo clean 'gitleaks-install:\n\t@true\ngitleaks-staged: gitleaks-install\n\t@true\n')"
expect "a clean scan lets the commit through" "$clean" 0 ""

leak="$(repo leak 'gitleaks-install:\n\t@true\ngitleaks-staged: gitleaks-install\n\t@exit 1\n')"
expect "a finding blocks the commit and says a secret was found" "$leak" fail "$FOUND_A_SECRET"

old="$(repo old 'build:\n\t@true\n')"
expect "a branch without the target is refused, naming the target" "$old" fail "gitleaks-staged"
expect "a branch without the target says how to get it" "$old" fail "origin/main"
expect "a branch without the target does not claim a secret" "$old" fail "" "$FOUND_A_SECRET"

offline="$(repo offline 'gitleaks-install:\n\t@exit 1\ngitleaks-staged: gitleaks-install\n\t@true\n')"
expect "a failed install is refused as an install failure" "$offline" fail "could not install gitleaks"
expect "a failed install does not claim a secret" "$offline" fail "" "$FOUND_A_SECRET"

echo
echo "$PASS passed, $FAIL failed"
[ "$FAIL" -eq 0 ]
