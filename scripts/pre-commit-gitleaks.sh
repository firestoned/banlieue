#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# Pre-commit hook: refuse a commit whose staged changes hold a secret (gitleaks).
# It runs `make gitleaks-staged`, so the hook and CI use the same pinned gitleaks and the
# same .gitleaks.toml.
#
#   Install: make install-git-hooks
#   Bypass:  git commit --no-verify   (only for a false positive you have reviewed)
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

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
