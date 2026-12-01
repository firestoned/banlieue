#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# check-azure-roles-test.sh: test scripts/check-azure-roles.sh
# (`make azure-roles-check-test`). Each case copies deploy/provider-azure/'s
# roles into a temporary directory, breaks one thing, and expects the check
# to fail; the unbroken copy must pass.

set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
readonly HERE
readonly CHECK="$HERE/check-azure-roles.sh"
readonly SRC="$HERE/../deploy/provider-azure"

WORK="$(mktemp -d)"
readonly WORK
trap 'rm -rf "$WORK"' EXIT

failures=0

# fresh: a clean copy of the roles in $WORK/roles.
fresh() {
  rm -rf "$WORK/roles"
  mkdir "$WORK/roles"
  cp "$SRC"/*.json "$WORK/roles/"
}

# edit <file> <jq filter>: rewrite one role in the copy.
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
edit base-role-definition.json '.Actions += ["Microsoft.Compute/virtualMachines/restart/action"]'
expect_fail "base holds an action no assigned role needs"

fresh
edit role-definition.json '.Actions += ["Microsoft.Compute/virtualMachines/restart/action"]'
expect_fail "an assigned role holds an action the base does not name"

fresh
edit base-role-definition.json '.Actions += [.Actions[0]]'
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
  edit base-role-definition.json ".Actions += [\"$action\"]"
  edit role-definition.json ".Actions += [\"$action\"]"
  expect_fail "forbidden action $action"
done

fresh
edit base-role-definition.json '.Actions += ["Microsoft.Compute/*"]'
edit role-definition.json '.Actions += ["Microsoft.Compute/*"]'
expect_fail "wildcard action"

fresh
edit publisher-role-definition.json '.DataActions = ["Microsoft.Storage/storageAccounts/blobServices/containers/blobs/write"]'
expect_fail "a data action"

fresh
edit role-definition.json '.AssignableScopes = ["/subscriptions/11111111-2222-3333-4444-555555555555/resourceGroups/rg"]'
expect_fail "a scope outside the placeholder subscription"

fresh
rm "$WORK/roles/publisher-role-definition.json"
expect_fail "an assigned role is missing"

fresh
echo '{' >"$WORK/roles/role-definition.json"
expect_fail "a role that does not parse"

if [[ "$failures" -ne 0 ]]; then
  echo "check-azure-roles-test: $failures case(s) failed" >&2
  exit 1
fi
echo "check-azure-roles-test: all cases passed"
