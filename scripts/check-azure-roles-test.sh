#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# check-azure-roles-test.sh: test scripts/check-azure-roles.sh
# (`make azure-roles-check-test`). Each case copies deploy/provider-azure/'s
# runtime/ and setup/ roles into a temporary directory, breaks one thing, and
# expects the check to fail; the unbroken copy must pass.

set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
readonly HERE
readonly CHECK="$HERE/check-azure-roles.sh"
readonly SRC="$HERE/../deploy/provider-azure"

WORK="$(mktemp -d)"
readonly WORK
trap 'rm -rf "$WORK"' EXIT

failures=0

# fresh: a clean copy of the roles in $WORK/roles/{runtime,setup}.
fresh() {
  rm -rf "$WORK/roles"
  mkdir -p "$WORK/roles/runtime" "$WORK/roles/setup"
  cp "$SRC"/runtime/*.json "$WORK/roles/runtime/"
  cp "$SRC"/setup/*.json "$WORK/roles/setup/"
}

# edit <runtime/... or setup/...> <jq filter>: rewrite one role in the copy.
edit() {
  jq "$2" "$WORK/roles/$1" >"$WORK/tmp.json"
  mv "$WORK/tmp.json" "$WORK/roles/$1"
}

expect_pass() {
  if ! "$CHECK" "$WORK/roles" >/dev/null 2>&1; then
    echo "FAIL (expected pass): $1"
    failures=$((failures + 1))
    return
  fi
  echo "ok: $1"
}

expect_fail() {
  if "$CHECK" "$WORK/roles" >/dev/null 2>&1; then
    echo "FAIL (expected failure): $1"
    failures=$((failures + 1))
    return
  fi
  echo "ok: $1"
}

fresh
expect_pass "the shipped roles"

fresh
edit runtime/base-role-definition.json '.Actions += ["Microsoft.Compute/virtualMachines/restart/action"]'
expect_fail "base holds an action no assigned role needs"

fresh
edit runtime/provider-role-definition.json '.Actions += ["Microsoft.Compute/virtualMachines/restart/action"]'
expect_fail "an assigned role holds an action the base does not name"

fresh
edit runtime/base-role-definition.json '.Actions += [.Actions[0]]'
expect_fail "base lists an action twice"

for action in \
  'Microsoft.Authorization/roleAssignments/write' \
  'Microsoft.ManagedIdentity/userAssignedIdentities/federatedIdentityCredentials/write' \
  'Microsoft.KeyVault/vaults/write' \
  'Microsoft.Storage/storageAccounts/write' \
  'Microsoft.Resources/subscriptions/resourceGroups/write' \
  'Microsoft.Compute/galleries/write' \
  'Microsoft.Network/virtualNetworks/subnets/write' \
  'Microsoft.Network/publicIPAddresses/write' \
  'Microsoft.Features/providers/features/register/action'; do
  fresh
  edit runtime/base-role-definition.json ".Actions += [\"$action\"]"
  edit runtime/provider-role-definition.json ".Actions += [\"$action\"]"
  expect_fail "forbidden action $action"
done

fresh
edit runtime/base-role-definition.json '.Actions += ["Microsoft.Compute/*"]'
edit runtime/provider-role-definition.json '.Actions += ["Microsoft.Compute/*"]'
expect_fail "wildcard action"

fresh
edit runtime/publisher-role-definition.json '.DataActions = ["Microsoft.Storage/storageAccounts/blobServices/containers/blobs/write"]'
expect_fail "a data action"

fresh
edit runtime/provider-role-definition.json '.AssignableScopes = ["/subscriptions/11111111-2222-3333-4444-555555555555/resourceGroups/rg"]'
expect_fail "a scope outside the placeholder subscription"

fresh
rm "$WORK/roles/runtime/publisher-role-definition.json"
expect_fail "an assigned role is missing"

fresh
echo '{' >"$WORK/roles/runtime/provider-role-definition.json"
expect_fail "a role that does not parse"

# Setup roles (ADR-0159 Decision 3, amended 2026-12-03): what a cloud team's
# pipeline holds to create what banlieue assumes exists.
fresh
rm "$WORK/roles/setup/admin-network-role-definition.json"
expect_fail "a setup role is missing"

fresh
echo '{' >"$WORK/roles/setup/admin-identity-role-definition.json"
expect_fail "a setup role that does not parse"

fresh
edit setup/admin-compute-role-definition.json '.Actions += ["Microsoft.Compute/virtualMachines/write"]'
expect_fail "a setup role holds a runtime write"

fresh
edit setup/admin-compute-role-definition.json '.Actions += ["Microsoft.Compute/virtualMachines/read"]'
expect_pass "a setup role may read what the runtime reads"

fresh
edit setup/admin-network-role-definition.json '.Actions += ["Microsoft.Network/*"]'
expect_fail "a setup role holds a wildcard"

fresh
edit setup/admin-keyvault-role-definition.json '.DataActions += ["Microsoft.KeyVault/vaults/secrets/getSecret/action"]'
expect_fail "a setup role holds a data action outside the Key Vault key allowlist"

fresh
edit setup/admin-identity-role-definition.json '.AssignableScopes = ["/subscriptions/11111111-2222-3333-4444-555555555555"]'
expect_fail "a setup scope outside the placeholder subscription"

fresh
edit setup/admin-foundation-role-definition.json '.NotActions = ["Microsoft.Resources/subscriptions/resourceGroups/delete"]'
expect_fail "a setup role with NotActions"

if [[ "$failures" -ne 0 ]]; then
  echo "check-azure-roles-test: $failures case(s) failed" >&2
  exit 1
fi
echo "check-azure-roles-test: all cases passed"
