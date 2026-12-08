#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# Pre-commit hook: refuse a commit whose staged changes hold a secret (gitleaks).
# It runs `make gitleaks-staged`, so the hook and CI use the same pinned gitleaks and the
# same .gitleaks.toml. A branch without that target, or a gitleaks that will not install,
# is refused with its own message: neither is a found secret.
#
#   Install: make install-git-hooks
#   Bypass:  git commit --no-verify   (only for a false positive you have reviewed)
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

# The hook is shared by every worktree (it lives in the common git directory), so it also
# runs on branches cut before the gitleaks targets existed. Say so, rather than report a
# secret that was never scanned for.
if ! make --no-print-directory -n gitleaks-staged >/dev/null 2>&1; then
  cat >&2 <<'EOF'

pre-commit: this branch's Makefile has no gitleaks-staged target, so the staged changes
were not scanned for secrets and the commit was not made. The branch predates the
gitleaks gate; bring it in, then commit again:

  git fetch origin && git merge --ff-only origin/main   (or: git merge origin/main)
EOF
  exit 1
fi

if ! make --no-print-directory gitleaks-install; then
  cat >&2 <<'EOF'

pre-commit: could not install gitleaks (network, or a checksum that does not match), so the
staged changes were not scanned for secrets and the commit was not made. Fix the install
(make gitleaks-install), then commit again.
EOF
  exit 1
fi

if make --no-print-directory gitleaks-staged; then
  exit 0
fi

cat >&2 <<'EOF'

gitleaks found a secret in the staged changes; the commit was not made.

  1. Remove it from the change. If it was ever real, rotate it: assume it is exposed.
  2. Load credentials from the environment or a Kubernetes Secret instead.
  3. A false positive: allowlist it in .gitleaks.toml (a pattern), or add the
     finding's fingerprint to .gitleaksignore (one occurrence).
EOF
exit 1
