#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# check-azure-roles.sh: prove the Azure custom roles in deploy/provider-azure/
# hold what ADR-0159 Decision 3 says they hold (`make azure-roles-check`).
#
#   scripts/check-azure-roles.sh [<role directory>]
#
# 1. Every *.json role definition parses and carries the placeholder
#    subscription only (rules/no-real-infrastructure.md).
# 2. No role holds a wildcard, a NotAction or a data action.
# 3. No role holds an action a cloud team keeps for itself (FORBIDDEN below):
#    resource groups, galleries, networks, storage, Key Vault, identities,
#    role assignments, policy, deployments, feature registration.
# 4. base-role-definition.json is exactly the union of the roles that are
#    assigned (ASSIGNED below): nothing in the base that no assigned role
#    needs, and nothing assigned that the base, which a cloud team approves,
#    does not name.
#
# The directory argument exists for scripts/check-azure-roles-test.sh.

set -euo pipefail

ROLE_DIR="${1:-$(cd "$(dirname "$0")/.." && pwd)/deploy/provider-azure}"
readonly ROLE_DIR
readonly BASE="base-role-definition.json"
readonly ASSIGNED=(
  role-definition.json
  publisher-role-definition.json
  disk-encryption-set-reader-role-definition.json
)
readonly PLACEHOLDER_SUBSCRIPTION="/subscriptions/00000000-0000-0000-0000-000000000000/"

# Extended regular expressions, matched case-insensitively against each
# action. Each names something the cloud team creates or controls; banlieue
# only ever uses what already exists.
readonly FORBIDDEN=(
  '^Microsoft\.Authorization/'
  '^Microsoft\.ManagedIdentity/'
  '^Microsoft\.KeyVault/'
  '^Microsoft\.Storage/'
  '^Microsoft\.Features/'
  '^Microsoft\.PolicyInsights/'
  '^Microsoft\.Resources/deployments/'
  '^Microsoft\.Resources/tags/'
  '^Microsoft\.Resources/subscriptions/resourceGroups/(write|delete)$'
  '^Microsoft\.Resources/subscriptions/resourceGroups/moveResources/'
  '^Microsoft\.Compute/galleries/(write|delete|share/action)$'
  '^Microsoft\.Compute/diskEncryptionSets/(write|delete)$'
  '^Microsoft\.Network/virtualNetworks/(write|delete)$'
  '^Microsoft\.Network/virtualNetworks/subnets/(write|delete)$'
  '^Microsoft\.Network/networkSecurityGroups/(write|delete)'
  '^Microsoft\.Network/publicIPAddresses/'
  '^Microsoft\.Network/loadBalancers/'
  '^Microsoft\.Network/routeTables/'
)

fail=0
err() {
  echo "check-azure-roles: $*" >&2
  fail=1
}

# actions <file>: the role's Actions, one per line, sorted and unique.
actions() {
  jq -r '.Actions[]' "$1" | sort -u
}

check_role() {
  local f="$1" name a re
  name="$(basename "$f")"
  if ! jq -e . "$f" >/dev/null 2>&1; then
    err "$name: not valid JSON"
    return
  fi
  if [[ "$(jq -r '.IsCustom' "$f")" != "true" ]]; then
    err "$name: IsCustom must be true"
  fi
  if [[ "$(jq '[.NotActions, .DataActions, .NotDataActions] | map(length) | add' "$f")" != "0" ]]; then
    err "$name: NotActions, DataActions and NotDataActions must be empty"
  fi
  while IFS= read -r a; do
    if [[ "$a" != "$PLACEHOLDER_SUBSCRIPTION"* ]]; then
      err "$name: AssignableScopes entry is not under the placeholder subscription: $a"
    fi
  done < <(jq -r '.AssignableScopes[]' "$f")
  while IFS= read -r a; do
    if [[ "$a" == *"*"* ]]; then
      err "$name: wildcard action: $a"
    fi
    for re in "${FORBIDDEN[@]}"; do
      if echo "$a" | grep -Eqi "$re"; then
        err "$name: action a cloud team controls: $a"
      fi
    done
  done < <(actions "$f")
}

main() {
  local f union base extra missing
  for f in "$BASE" "${ASSIGNED[@]}"; do
    if [[ ! -f "$ROLE_DIR/$f" ]]; then
      err "missing $f in $ROLE_DIR"
    fi
  done
  [[ "$fail" -eq 0 ]] || exit 1

  for f in "$ROLE_DIR"/*.json; do
    check_role "$f"
  done
  [[ "$fail" -eq 0 ]] || exit 1

  union="$(for f in "${ASSIGNED[@]}"; do actions "$ROLE_DIR/$f"; done | sort -u)"
  base="$(actions "$ROLE_DIR/$BASE")"
  extra="$(comm -23 <(echo "$base") <(echo "$union"))"
  missing="$(comm -13 <(echo "$base") <(echo "$union"))"
  if [[ -n "$extra" ]]; then
    err "$BASE holds actions no assigned role needs:"$'\n'"$extra"
  fi
  if [[ -n "$missing" ]]; then
    err "assigned roles hold actions $BASE does not name:"$'\n'"$missing"
  fi
  if [[ "$(jq -r '.Actions | length' "$ROLE_DIR/$BASE")" != "$(echo "$base" | wc -l | tr -d ' ')" ]]; then
    err "$BASE lists an action twice"
  fi
  [[ "$fail" -eq 0 ]] || exit 1
  echo "check-azure-roles: ok ($(echo "$base" | wc -l | tr -d ' ') actions in $BASE, the union of ${#ASSIGNED[@]} assigned roles)"
}

main
