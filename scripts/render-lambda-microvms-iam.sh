#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# render-lambda-microvms-iam.sh: fill the placeholders in
# deploy/provider-lambda-microvms/iam/ with a site's real values, into a
# directory outside the repository, so the checked-in templates never hold an
# account ID, a bucket or a role name. The Lambda MicroVMs twin of
# scripts/render-ec2-iam.sh.
#
#   ACCOUNT_ID=111122223333 REGION=ca-central-1 PROVIDER_TAG_VALUE=... \
#     scripts/render-lambda-microvms-iam.sh <out-dir> [<file under iam/> ...]
#     scripts/render-lambda-microvms-iam.sh --check
#
# With file arguments (e.g. runtime/provider-microvms.json), only those are
# rendered: a site without a customer managed key leaves out
# bootstrap/provider-kms.json, bootstrap/publisher-kms.json and
# setup/kms-key-policy-lambda.json. When runtime-base.json and
# bootstrap-base.json are both rendered, boundary.json is written beside
# them: their statements in one policy, since a role's permissions boundary
# is a single managed policy. PARTITION defaults to `aws`. Without
# EXECUTION_ROLE_NAME (no execution role: a MicroVM then holds no AWS
# credentials), its entry is dropped from bootstrap-base.json's PassRole.
# EXTRA_TAG_KEYS (comma-separated, empty by default) lists the tag keys the
# Provider's `connection.lambdaMicrovms.extraTags` sets: they are added to
# every `aws:TagKeys` list of the runtime files, beside banlieue's own keys,
# or the publisher's create and retag would be refused.
#
# Only the placeholders a file uses must be set: a value left unset leaves
# that placeholder in place, and the script fails when any rendered file
# still holds one, naming the file and the placeholder. Every rendered JSON
# file must still parse. --check renders into a temporary directory with
# dummy values and exits (`make lambda-microvms-iam-check`): every template
# parses and uses only the placeholders listed below; runtime/ and
# runtime-base.json grant only on what banlieue creates or reads (MicroVM
# images, the managed base image, quotas), bootstrap/ and bootstrap-base.json
# only on what the site creates first (network connectors, the staging
# bucket, the execution and build roles, the KMS key); each file is covered
# by its base; every runtime file denies both MicroVM token actions and no
# Allow anywhere grants one; an action IAM defines with no resource type
# (CreateMicrovmImage, the account-wide lists) is granted on "*" only and
# every other Lambda action on an ARN; the only managed network connectors
# granted are HTTP_INGRESS and INTERNET_EGRESS (the latter never to the
# provider); the only NotResource is the tag-on-create grant (TagResource on
# "arn:PARTITION:lambda:*:*:*", so on "*" and no existing ARN); runtime/source-binding.json
# is a Deny of every action off the site's egress and VPC endpoint that
# exempts calls an AWS service makes on the role's behalf
# (aws:ViaAWSService), and incident/revoke-sessions.json a Deny of every
# action by a session issued before REVOKE_BEFORE, neither allowing anything;
# no template names a role except through a placeholder.
# LAMBDA_MICROVMS_IAM_DIR points it at another copy of the templates
# (`make lambda-microvms-iam-check-test`).
#
# The output is real infrastructure: keep it out of the repository
# (rules/no-real-infrastructure.md).

set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")/.." && pwd -P)"
readonly REPO_DIR
IAM_DIR="${LAMBDA_MICROVMS_IAM_DIR:-$REPO_DIR/deploy/provider-lambda-microvms/iam}"
readonly IAM_DIR

# IAM's limit on a customer managed policy, whitespace not counted.
readonly MANAGED_POLICY_MAX_CHARS=6144

# Upper-case words that are AWS's own names, not placeholders: the managed
# network connectors a role may pass.
readonly AWS_LITERALS='HTTP_INGRESS|INTERNET_EGRESS'

# Longest first, so a name that contains another (SERVICEACCOUNT_NAMESPACE,
# SERVICEACCOUNT_NAME) is replaced before any shorter one could match inside it.
readonly PLACEHOLDERS=(
  SERVICEACCOUNT_NAMESPACE
  SERVICEACCOUNT_NAME
  NETWORK_CONNECTOR_ID
  EXECUTION_ROLE_NAME
  PUBLISHER_ROLE_NAME
  PROVIDER_TAG_VALUE
  SITE_EGRESS_CIDR
  ISSUER_HOST_PATH
  BUILD_ROLE_NAME
  STAGING_BUCKET
  REVOKE_BEFORE
  PROVIDER_NAME
  SITE_VPCE_ID
  ACCOUNT_ID
  KMS_KEY_ID
  PARTITION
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

# drop_optional <file>: without EXECUTION_ROLE_NAME, remove the execution
# role's ARN from a Resource list (bootstrap-base.json's PassRole), so a
# site with no execution role can still render the boundary.
drop_optional() {
  [[ -z "${EXECUTION_ROLE_NAME:-}" ]] || return 0
  python3 -I - "$1" <<'PY'
import json, sys

path = sys.argv[1]
doc = json.load(open(path))
for s in doc["Statement"]:
    r = s.get("Resource")
    if isinstance(r, list):
        s["Resource"] = [x for x in r if "EXECUTION_ROLE_NAME" not in x]
open(path, "w").write(json.dumps(doc, indent=2) + "\n")
PY
}

# check_extra_tag_keys: EXTRA_TAG_KEYS, a comma-separated list of the tag
# keys a Provider's `extraTags` sets, must be keys AWS accepts, matched
# exactly (no wildcard), and neither AWS's (`aws:`) nor banlieue's own
# (`banlieue-`), which the templates already list.
check_extra_tag_keys() {
  python3 -I - "${EXTRA_TAG_KEYS:-}" <<'PY'
import re, sys

TAG_KEY_MAX = 128
ok = re.compile(r"^[A-Za-z0-9 _.:/=+@-]+$")
for key in [k.strip() for k in sys.argv[1].split(",") if k.strip()]:
    if len(key) > TAG_KEY_MAX or not ok.match(key):
        sys.exit(f"EXTRA_TAG_KEYS: {key!r} is not a tag key AWS accepts")
    if key.lower().startswith("aws:") or key.startswith("banlieue-"):
        sys.exit(f"EXTRA_TAG_KEYS: {key!r} is reserved (aws: or banlieue-)")
PY
}

# add_extra_tag_keys <file>: append EXTRA_TAG_KEYS to every `aws:TagKeys`
# list of a runtime file (the publisher's create, tag-on-create and retag
# statements), so the Provider's `extraTags` are not refused.
add_extra_tag_keys() {
  [[ -n "${EXTRA_TAG_KEYS:-}" ]] || return 0
  python3 -I - "$1" "$EXTRA_TAG_KEYS" <<'PY'
import json, sys

path, extra = sys.argv[1], [k.strip() for k in sys.argv[2].split(",") if k.strip()]
doc = json.load(open(path))
for s in doc["Statement"]:
    for op, keys in s.get("Condition", {}).items():
        if op.startswith("ForAllValues:") and "aws:TagKeys" in keys:
            keys["aws:TagKeys"] += [k for k in extra if k not in keys["aws:TagKeys"]]
open(path, "w").write(json.dumps(doc, indent=2) + "\n")
PY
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
    [[ "$rel" == "bootstrap-base.json" ]] && drop_optional "$dst"
    [[ "$rel" == runtime/* ]] && add_extra_tag_keys "$dst"
    for name in "${PLACEHOLDERS[@]}"; do
      value="${!name:-}"
      [[ -z "$value" ]] && continue
      # '#' as the delimiter: issuer paths carry '/'.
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
  if grep -rnoE '\b[A-Z][A-Z0-9]*(_[A-Z0-9]+)+\b' "$tmp" | grep -vE ":($AWS_LITERALS)\$"; then
    echo "a template uses a placeholder this script does not list" >&2
    return 1
  fi
  check_layout
  check_extra_render
  echo "lambda-microvms IAM templates: all parse, every placeholder known, runtime and bootstrap split by owner, each covered by its base, no MicroVM token granted, source binding and revocation in shape"
}

# check_extra_render: rendering with EXTRA_TAG_KEYS adds each key to every
# `aws:TagKeys` list of the runtime files and to nothing else, and the
# result still parses; a reserved key is refused.
check_extra_render() {
  local extra="$CHECK_TMP/extra"
  EXTRA_TAG_KEYS="CostCenter,Owner" render "$extra"
  verify "$extra"
  python3 -I - "$extra" <<'PY' || return 1
import glob, json, sys

out = sys.argv[1]
EXTRA = ["CostCenter", "Owner"]
lists = 0
for path in sorted(glob.glob(f"{out}/**/*.json", recursive=True)):
    rel = path[len(out) + 1:]
    for s in json.load(open(path)).get("Statement", []):
        for op, keys in s.get("Condition", {}).items():
            if not op.startswith("ForAllValues:") or "aws:TagKeys" not in keys:
                continue
            runtime = rel.startswith("runtime/")
            if runtime and not all(k in keys["aws:TagKeys"] for k in EXTRA):
                sys.exit(f"EXTRA_TAG_KEYS missing from {rel} {s.get('Sid')}")
            if not runtime and any(k in keys["aws:TagKeys"] for k in EXTRA):
                sys.exit(f"EXTRA_TAG_KEYS leaked into {rel} {s.get('Sid')}")
            lists += runtime
if lists == 0:
    sys.exit("no runtime aws:TagKeys list took EXTRA_TAG_KEYS")
PY
  if EXTRA_TAG_KEYS="banlieue-owner-uid" check_extra_tag_keys 2>/dev/null; then
    echo "EXTRA_TAG_KEYS accepted a banlieue- key" >&2
    return 1
  fi
}

# check_layout: the split by owner, the bases, the token deny and the
# resource shapes IAM defines for Lambda MicroVMs actions.
check_layout() {
  python3 -I - "$IAM_DIR" "$MANAGED_POLICY_MAX_CHARS" "${PLACEHOLDERS[@]}" <<'PY'
import glob, json, re, sys

iam_dir, limit, placeholders = sys.argv[1], int(sys.argv[2]), set(sys.argv[3:])
# Resources the site creates before banlieue starts (CCoE, Terraform): only
# bootstrap/ and bootstrap-base.json may grant on them.
SITE_OWNED = re.compile(
    r"^arn:[^:]+:lambda:[^:]*:[^:]*:network-connector:"
    r"|^arn:[^:]+:s3:::"
    r"|^arn:[^:]+:iam::[^:]*:role/"
    r"|^arn:[^:]+:kms:"
)
# No role banlieue runs may ever mint a MicroVM token (ADR-0168 Decision 3).
TOKEN_ACTIONS = {"lambda:CreateMicrovmAuthToken", "lambda:CreateMicrovmShellAuthToken"}
# Actions the Service Authorization Reference lists with no resource type:
# IAM matches them only against "*".
RESOURCELESS = {
    "lambda:CreateMicrovmImage",
    "lambda:ListMicrovms",
    "lambda:ListMicrovmImages",
    "lambda:ListManagedMicrovmImages",
}
# Listed with no resource type, but measured live: IAM matches it on the
# connector ARN as passed (version-qualified for a site connector, the
# managed ARN for one the service passes implicitly).
SCOPED_ON_PURPOSE = {"lambda:PassNetworkConnector"}
# The managed connectors a role may pass: HTTP_INGRESS (a run with no
# ingress list passes it) and INTERNET_EGRESS (a build with no egress list
# passes it). Never SHELL_INGRESS, never a wildcard over them.
MANAGED_CONNECTOR = re.compile(r"^arn:[^:]+:lambda:[^:]*:aws:network-connector:")
PASSABLE_MANAGED = re.compile(
    r"^arn:[^:]+:lambda:[^:]*:aws:network-connector:aws-network-connector:(HTTP_INGRESS|INTERNET_EGRESS)$"
)
# Measured live: a create with tags is authorized as TagResource on "*".
# The only NotResource allowed is this one, which matches "*" and no Lambda
# ARN, so the grant cannot tag an image (or anything else) that exists.
# lambda:TagResource acts on Lambda ARNs only, so naming the service loses
# nothing; IAM refuses "arn:*:*:*:*:*" at CreatePolicy ("Resource vendor must
# be fully qualified"), measured 2026-12-09, though validate-policy passes it.
TAG_ON_CREATE_NOT_RESOURCE = "arn:PARTITION:lambda:*:*:*"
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
            if MANAGED_CONNECTOR.search(r):
                continue
            if bool(SITE_OWNED.search(r)) != site_owned:
                where = "bootstrap" if not site_owned else "runtime"
                fail(f"{rel}: {s.get('Sid')} grants on {r}, which belongs in {where}")


def check_managed(rel, doc):
    for s in allows(doc):
        for r in listed(s.get("Resource", [])):
            if MANAGED_CONNECTOR.search(r) and not PASSABLE_MANAGED.search(r):
                fail(f"{rel}: {s.get('Sid')} grants on {r}; only HTTP_INGRESS and INTERNET_EGRESS may be passed")
            if r.endswith(":INTERNET_EGRESS") and rel.split("/")[-1].startswith("provider-"):
                fail(f"{rel}: {s.get('Sid')} lets the provider pass INTERNET_EGRESS")


def check_not_resource(rel, s):
    acts = listed(s["Action"])
    keys = {k for cond in s.get("Condition", {}).values() for k in cond}
    if (
        acts != ["lambda:TagResource"]
        or s["NotResource"] != TAG_ON_CREATE_NOT_RESOURCE
        or "Resource" in s
        or "aws:RequestTag/banlieue-provider" not in keys
    ):
        fail(
            f"{rel}: {s.get('Sid')} uses NotResource; only lambda:TagResource on "
            f"NotResource {TAG_ON_CREATE_NOT_RESOURCE} with a banlieue-provider request tag may"
        )


def check_shapes(rel, doc):
    check_managed(rel, doc)
    for s in allows(doc):
        acts = set(listed(s["Action"]))
        if "NotResource" in s:
            check_not_resource(rel, s)
            continue
        res = listed(s.get("Resource", []))
        for a in acts:
            if a in TOKEN_ACTIONS or a in ("*", "lambda:*") or a.endswith("AuthToken"):
                fail(f"{rel}: {s.get('Sid')} allows {a}")
        lam = {a for a in acts if a.startswith("lambda:")} - SCOPED_ON_PURPOSE
        if lam & RESOURCELESS and lam - RESOURCELESS:
            fail(f"{rel}: {s.get('Sid')} mixes actions with and without a resource type")
        if lam & RESOURCELESS and res != ["*"]:
            fail(f"{rel}: {s.get('Sid')} names {res} for {sorted(lam & RESOURCELESS)}, which IAM matches only on *")
        if lam - RESOURCELESS and "*" in res:
            fail(f"{rel}: {s.get('Sid')} grants {sorted(lam - RESOURCELESS)} on *; name the ARN")


def denies_tokens(doc):
    denied = {a for s in doc["Statement"] if s["Effect"] == "Deny" for a in listed(s["Action"])}
    return TOKEN_ACTIONS <= denied


bases = {}
for kind, site_owned in (("runtime", False), ("bootstrap", True)):
    base_rel = f"{kind}-base.json"
    base = load(f"{iam_dir}/{base_rel}")
    bases[kind] = base
    check_owner(base_rel, base, site_owned)
    if kind == "runtime" and not denies_tokens(base):
        fail(f"{base_rel} does not deny both MicroVM token actions")
    for path in sorted(glob.glob(f"{iam_dir}/{kind}/*.json")):
        rel = path[len(iam_dir) + 1:]
        doc = load(path)
        if kind == "runtime" and not denies_tokens(doc):
            fail(f"{rel} does not deny both MicroVM token actions")
        check_owner(rel, doc, site_owned)
        missing = actions(doc) - actions(base)
        if missing:
            fail(f"{base_rel} lacks {sorted(missing)}, allowed by {rel}")

for path in sorted(glob.glob(f"{iam_dir}/**/*.json", recursive=True)):
    doc = load(path)
    if "Statement" in doc:
        check_shapes(path[len(iam_dir) + 1:], doc)


def deny_all(doc, sid):
    """The statement `sid` if it is a Deny of every action on every resource."""
    for s in doc["Statement"]:
        if s.get("Sid") == sid and s["Effect"] == "Deny" and s.get("Action") == "*" and s.get("Resource") == "*":
            return s
    return None


# The source binding: refuse a request unless it comes from the site's
# egress or through the site's VPC endpoint, but never one an AWS service
# makes on the role's behalf (the KMS calls Lambda makes for an image or a
# run hook payload with a customer managed key): without the
# aws:ViaAWSService exemption those carry no aws:SourceVpce and are refused.
# The incident step: refuse every session issued before REVOKE_BEFORE.
BINDINGS = {
    "runtime/source-binding.json": (
        "DenyUnlessFromTheSiteEgressOrTheSiteVpcEndpoint",
        {
            ("NotIpAddress", "aws:SourceIp"): ["SITE_EGRESS_CIDR"],
            ("StringNotEqualsIfExists", "aws:SourceVpce"): ["SITE_VPCE_ID"],
            ("Bool", "aws:ViaAWSService"): "false",
        },
    ),
    "incident/revoke-sessions.json": (
        "RevokeEverySessionIssuedBeforeTheIncident",
        {("DateLessThan", "aws:TokenIssueTime"): "REVOKE_BEFORE"},
    ),
}
for rel, (sid, want) in BINDINGS.items():
    try:
        doc = load(f"{iam_dir}/{rel}")
    except FileNotFoundError:
        fail(f"{rel} is missing")
        continue
    if allows(doc):
        fail(f"{rel} allows something; it may only deny")
    s = deny_all(doc, sid)
    if s is None:
        fail(f"{rel}: no {sid} Deny of every action on every resource")
        continue
    got = {(op, k): v for op, kv in s.get("Condition", {}).items() for k, v in kv.items()}
    if got != want:
        fail(f"{rel}: {sid} conditions are {sorted(got)}, expected exactly {sorted(want)}")

sids = [s.get("Sid") for b in bases.values() for s in b["Statement"]]
dups = sorted({x for x in sids if sids.count(x) > 1})
if dups:
    fail(f"runtime-base.json and bootstrap-base.json share statement IDs {dups}; boundary.json merges them")
boundary = {"Version": "2012-10-17", "Statement": [s for b in bases.values() for s in b["Statement"]]}
size = len(re.sub(r"\s", "", json.dumps(boundary)))
if size > limit:
    fail(f"the boundary (both bases) is {size} characters; a managed policy allows {limit}")

for path in sorted(glob.glob(f"{iam_dir}/**/*.json", recursive=True)):
    for role in re.findall(r":role/([^\"]+)", open(path).read()):
        if role not in placeholders:
            fail(f"{path[len(iam_dir) + 1:]} names role {role}; use a role placeholder")
sys.exit(1 if failed else 0)
PY
}

# boundary <out-dir>: when both bases were rendered, write boundary.json,
# their statements in one policy.
boundary() {
  local out="$1"
  [[ -f "$out/runtime-base.json" && -f "$out/bootstrap-base.json" ]] || return 0
  python3 -I - "$out" <<'PY'
import json, sys

out = sys.argv[1]
docs = [json.load(open(f"{out}/{n}-base.json")) for n in ("runtime", "bootstrap")]
merged = {"Version": "2012-10-17", "Statement": [s for d in docs for s in d["Statement"]]}
open(f"{out}/boundary.json", "w").write(json.dumps(merged, indent=2) + "\n")
PY
}

[[ $# -ge 1 ]] || usage
if [[ "$1" == "--check" ]]; then
  [[ $# -eq 1 ]] || usage
  check_extra_tag_keys
  check
  exit
fi
out="$1"
shift
# Checked here, not in templates(): that runs in a process substitution,
# where an exit would not stop the script.
for f in "$@"; do
  [[ -f "$IAM_DIR/$f" ]] || { echo "no template $f under deploy/provider-lambda-microvms/iam/" >&2; exit 2; }
done
# The nearest existing ancestor decides, so a not-yet-created
# <repo>/a/b/out is refused too.
probe="$out"
until [[ -d "$probe" ]]; do probe="$(dirname "$probe")"; done
case "$(cd "$probe" && pwd -P)/" in
  "$REPO_DIR/"*)
    echo "refusing to render inside the repository: $out" >&2
    exit 1
    ;;
esac
check_extra_tag_keys || exit 2
: "${PARTITION:=aws}"
export PARTITION
mkdir -p "$out"
render "$out" "$@"
verify "$out"
boundary "$out"
echo "rendered into $out"
