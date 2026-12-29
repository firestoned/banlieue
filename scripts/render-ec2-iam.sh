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
# only those are rendered: a site without a KMS key leaves out
# bootstrap/kms.json. When runtime-base.json and bootstrap-base.json are both
# rendered, boundary.json is written beside them: their statements in one
# policy, since a role's permissions boundary is a single managed policy.
#
# Only the placeholders a file uses must be set: a value left unset leaves
# that placeholder in place, and the script fails when any rendered file
# still holds one, naming the file and the placeholder. Every rendered JSON
# file must still parse. --check renders into a temporary directory with
# dummy values and exits: it proves every template parses and uses only the
# placeholders listed below (`make ec2-iam-check`), and checks the split by
# owner: runtime/ and runtime-base.json grant only on what banlieue creates
# (instances, volumes, network interfaces, import tasks, snapshots, images);
# bootstrap/ and bootstrap-base.json only on what the site creates before
# banlieue starts (subnets, security groups, the staging bucket, the VM Import
# role, the KMS key); each file is covered by its base; no template names a
# role except through a placeholder. EC2_IAM_DIR points it at another copy of
# the templates (`make ec2-iam-check-test`).
#
# The output is real infrastructure: keep it out of the repository
# (rules/no-real-infrastructure.md).

set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")/.." && pwd)"
readonly REPO_DIR
IAM_DIR="${EC2_IAM_DIR:-$REPO_DIR/deploy/provider-ec2/iam}"
readonly IAM_DIR

# IAM's limit on a customer managed policy, whitespace not counted.
readonly MANAGED_POLICY_MAX_CHARS=6144

# The longest value AWS allows for each placeholder the bases use, as
# NAME=length: IAM counts the filled-in policy, so the check measures that. A
# region name is at most 14 characters today (ap-southeast-1), a bucket 63, a
# role name 64.
readonly LONGEST_VALUES="ACCOUNT_ID=12 REGION=14 STAGING_BUCKET=63 VMIMPORT_ROLE_NAME=64"

# Longest first, so a name that contains another (SERVICEACCOUNT_NAMESPACE,
# SERVICEACCOUNT_NAME) is replaced before any shorter one could match inside it.
readonly PLACEHOLDERS=(
  ENCLAVE_CONSUMER_ROLE_NAME
  SERVICEACCOUNT_NAMESPACE
  SERVICEACCOUNT_NAME
  PUBLISHER_ROLE_NAME
  PROVIDER_ROLE_NAME
  PROVIDER_TAG_VALUE
  VMIMPORT_ROLE_NAME
  ISSUER_HOST_PATH
  SITE_EGRESS_CIDR
  STAGING_BUCKET
  REVOKE_BEFORE
  SITE_VPCE_ID
  ENCLAVE_KMS_KEY_ID
  ACCOUNT_ID
  ENCLAVE_PCR0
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
  check_layout
  echo "ec2 IAM templates: all parse, every placeholder known, runtime and bootstrap split by owner, each covered by its base"
}

# check_layout: the split by owner, and the bases. A boundary that lacks an
# action silently refuses it, so every action a file allows must be in its
# base; the boundary (both bases in one policy) must fit a managed policy.
check_layout() {
  python3 -I - "$IAM_DIR" "$MANAGED_POLICY_MAX_CHARS" "$LONGEST_VALUES" "${PLACEHOLDERS[@]}" <<'PY'
import glob, json, re, sys

iam_dir, limit, placeholders = sys.argv[1], int(sys.argv[2]), set(sys.argv[4:])
longest = {n: int(v) for n, v in (p.split("=") for p in sys.argv[3].split())}
# Resources the site creates before banlieue starts (CCoE, Terraform): only
# bootstrap/ and bootstrap-base.json may grant on them.
SITE_OWNED = re.compile(
    r"^arn:aws:ec2:[^:]*:[^:]*:(subnet|security-group)/"
    r"|^arn:aws:s3:::"
    r"|^arn:aws:iam::[^:]*:role/"
    r"|^arn:aws:kms:"
)
failed = False


def fail(msg):
    global failed
    print(msg, file=sys.stderr)
    failed = True


def load(path):
    return json.load(open(path))


def listed(v):
    return [v] if isinstance(v, str) else list(v)


def allows(doc):
    return [s for s in doc["Statement"] if s["Effect"] == "Allow"]


def actions(doc):
    return {a for s in allows(doc) for a in listed(s["Action"])}


def check_owner(rel, doc, site_owned):
    for s in allows(doc):
        for r in listed(s.get("Resource", [])):
            if bool(SITE_OWNED.search(r)) != site_owned:
                where = "bootstrap" if not site_owned else "runtime"
                fail(f"{rel}: {s.get('Sid')} grants on {r}, which belongs in {where}")


bases = {}
for kind, site_owned in (("runtime", False), ("bootstrap", True)):
    base_rel = f"{kind}-base.json"
    base = load(f"{iam_dir}/{base_rel}")
    bases[kind] = base
    check_owner(base_rel, base, site_owned)
    for path in sorted(glob.glob(f"{iam_dir}/{kind}/*.json")):
        rel = path[len(iam_dir) + 1:]
        doc = load(path)
        if kind == "runtime" and all(s["Effect"] == "Deny" for s in doc["Statement"]):
            continue
        check_owner(rel, doc, site_owned)
        missing = actions(doc) - actions(base)
        if missing:
            fail(f"{base_rel} lacks {sorted(missing)}, allowed by {rel}")

sids = [s.get("Sid") for b in bases.values() for s in b["Statement"]]
dups = sorted({x for x in sids if sids.count(x) > 1})
if dups:
    fail(f"runtime-base.json and bootstrap-base.json share statement IDs {dups}; boundary.json merges them")
# As boundary() writes it (no statement IDs), with the longest values filled in.
statements = [{k: v for k, v in s.items() if k != "Sid"} for b in bases.values() for s in b["Statement"]]
text = re.sub(r"\s", "", json.dumps({"Version": "2012-10-17", "Statement": statements}))
for name in sorted(placeholders, key=len, reverse=True):
    if name in text and name not in longest:
        fail(f"the bases use {name}, which has no length in LONGEST_VALUES")
        continue
    text = text.replace(name, "x" * longest.get(name, 0))
if len(text) > limit:
    fail(f"the boundary (both bases) is up to {len(text)} characters filled in; a managed policy allows {limit}")

for path in sorted(glob.glob(f"{iam_dir}/**/*.json", recursive=True)):
    for role in re.findall(r":role/([^\"]+)", open(path).read()):
        if role not in placeholders:
            fail(f"{path[len(iam_dir) + 1:]} names role {role}; use a role placeholder")
sys.exit(1 if failed else 0)
PY
}

# boundary <out-dir>: when both bases were rendered, write boundary.json,
# their statements in one policy. Statement IDs are left out: they grant
# nothing, and with them the policy is over IAM's limit.
boundary() {
  local out="$1"
  [[ -f "$out/runtime-base.json" && -f "$out/bootstrap-base.json" ]] || return 0
  python3 -I - "$out" <<'PY'
import json, sys

out = sys.argv[1]
docs = [json.load(open(f"{out}/{n}-base.json")) for n in ("runtime", "bootstrap")]
merged = {"Version": "2012-10-17", "Statement": [{k: v for k, v in s.items() if k != "Sid"} for d in docs for s in d["Statement"]]}
open(f"{out}/boundary.json", "w").write(json.dumps(merged, indent=2) + "\n")
PY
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
  "$REPO_DIR/"*)
    echo "refusing to render inside the repository: $out" >&2
    exit 1
    ;;
esac
mkdir -p "$out"
render "$out" "$@"
verify "$out"
boundary "$out"
echo "rendered into $out"
