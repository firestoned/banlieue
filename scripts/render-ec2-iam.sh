#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# render-ec2-iam.sh: fill the placeholders in deploy/provider-ec2/iam/ with a
# site's real values, into a directory outside the repository, so the
# checked-in templates never hold an account ID, a bucket or a role name.
#
#   ACCOUNT_ID=111122223333 REGION=ca-central-1 ... \
#     scripts/render-ec2-iam.sh <out-dir> [<file under iam/> ...]
#     scripts/render-ec2-iam.sh --check
#
# With file arguments (e.g. runtime/provider-ec2.json runtime/provider-ami.json),
# only those are rendered: a site without a KMS key leaves out kms.json.
#
# Only the placeholders a file uses must be set: a value left unset leaves
# that placeholder in place, and the script fails when any rendered file
# still holds one, naming the file and the placeholder. Every rendered JSON
# file must still parse. --check renders into a temporary directory with
# dummy values and exits: it proves every template parses and uses only the
# placeholders listed below (`make ec2-iam-check`).
#
# The output is real infrastructure: keep it out of the repository
# (rules/no-real-infrastructure.md).

set -euo pipefail

IAM_DIR="$(cd "$(dirname "$0")/.." && pwd)/deploy/provider-ec2/iam"
readonly IAM_DIR

# Longest first, so a name that contains another (PROVIDER_TAG_VALUE,
# PROVIDER_ROLE_NAME) is replaced before any shorter one could match inside it.
readonly PLACEHOLDERS=(
  SERVICEACCOUNT_NAMESPACE
  SERVICEACCOUNT_NAME
  PROVIDER_TAG_VALUE
  PROVIDER_ROLE_NAME
  PUBLISHER_ROLE_NAME
  VMIMPORT_ROLE_NAME
  ISSUER_HOST_PATH
  SITE_EGRESS_CIDR
  STAGING_BUCKET
  REVOKE_BEFORE
  SITE_VPCE_ID
  ACCOUNT_ID
  KMS_KEY_ID
  REGION
)

usage() {
  echo "usage: $0 <out-dir> [<file under iam/> ...] | --check" >&2
  exit 2
}

# templates [<file> ...]: the named templates under IAM_DIR, or all of them.
templates() {
  local f
  if [[ $# -eq 0 ]]; then
    find "$IAM_DIR" -name '*.json' -type f | sort
    return
  fi
  for f in "$@"; do
    echo "$IAM_DIR/$f"
  done
}

# render <out-dir> [<file> ...]: copy the templates into <out-dir>, keeping
# each relative path, with each set placeholder replaced.
render() {
  local out="$1" src rel dst name value
  shift
  while IFS= read -r src; do
    rel="${src#"$IAM_DIR"/}"
    dst="$out/$rel"
    mkdir -p "$(dirname "$dst")"
    cp "$src" "$dst"
    for name in "${PLACEHOLDERS[@]}"; do
      value="${!name:-}"
      [[ -z "$value" ]] && continue
      # '#' as the delimiter: CIDRs and issuer paths carry '/'.
      sed -i.bak "s#${name}#${value}#g" "$dst"
      rm -f "$dst.bak"
    done
  done < <(templates "$@")
}

# verify <out-dir>: every file parses, and none still holds a placeholder.
verify() {
  local out="$1" f name failed=0
  while IFS= read -r f; do
    if ! python3 -I -c 'import json,sys; json.load(open(sys.argv[1]))' "$f" 2>/dev/null; then
      echo "not valid JSON: ${f#"$out"/}" >&2
      failed=1
    fi
    for name in "${PLACEHOLDERS[@]}"; do
      if grep -q "$name" "$f"; then
        echo "unfilled placeholder $name in ${f#"$out"/}" >&2
        failed=1
      fi
    done
  done < <(find "$out" -name '*.json' -type f | sort)
  return "$failed"
}

# check: render with a dummy for every placeholder; anything left over is a
# placeholder this script does not know, and fails as an upper-case word.
check() {
  local name
  CHECK_TMP="$(mktemp -d)"
  trap 'rm -rf "$CHECK_TMP"' EXIT
  local tmp="$CHECK_TMP"
  for name in "${PLACEHOLDERS[@]}"; do
    export "$name=dummy-$(echo "$name" | tr '[:upper:]_' '[:lower:]-')"
  done
  render "$tmp"
  verify "$tmp"
  if grep -rnoE '\b[A-Z][A-Z0-9]*(_[A-Z0-9]+)+\b' "$tmp"; then
    echo "a template uses a placeholder this script does not list" >&2
    return 1
  fi
  echo "ec2 IAM templates: all parse, every placeholder known"
}

[[ $# -ge 1 ]] || usage
if [[ "$1" == "--check" ]]; then
  [[ $# -eq 1 ]] || usage
  check
  exit
fi
out="$1"
shift
# Checked here, not in templates(): that runs in a process substitution,
# where an exit would not stop the script.
for f in "$@"; do
  [[ -f "$IAM_DIR/$f" ]] || { echo "no template $f under deploy/provider-ec2/iam/" >&2; exit 2; }
done
case "$(cd "$(dirname "$out")" 2>/dev/null && pwd)/" in
  "$(cd "$IAM_DIR/../../.." && pwd)/"*)
    echo "refusing to render inside the repository: $out" >&2
    exit 1
    ;;
esac
mkdir -p "$out"
render "$out" "$@"
verify "$out"
echo "rendered into $out"
