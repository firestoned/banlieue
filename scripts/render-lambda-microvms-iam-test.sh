#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# render-lambda-microvms-iam-test.sh: test scripts/render-lambda-microvms-iam.sh
# (`make lambda-microvms-iam-check-test`). Each case copies
# deploy/provider-lambda-microvms/iam/ into a temporary directory, breaks one
# thing, and expects `--check` to fail; the unbroken copy must pass. The last
# cases render the copy and check what rendering writes.

set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
readonly HERE
readonly RENDER="$HERE/render-lambda-microvms-iam.sh"
readonly SRC="$HERE/../deploy/provider-lambda-microvms/iam"
readonly IMAGES='arn:PARTITION:lambda:REGION:ACCOUNT_ID:microvm-image:*'

WORK="$(mktemp -d)"
readonly WORK
trap 'rm -rf "$WORK"' EXIT

failures=0

# fresh: a clean copy of the templates in $WORK/iam.
fresh() {
  rm -rf "$WORK/iam"
  cp -R "$SRC" "$WORK/iam"
}

# edit <file under iam/> <jq filter>: rewrite one template in the copy.
edit() {
  jq "$2" "$WORK/iam/$1" >"$WORK/tmp.json"
  mv "$WORK/tmp.json" "$WORK/iam/$1"
}

check() {
  LAMBDA_MICROVMS_IAM_DIR="$WORK/iam" "$RENDER" --check >/dev/null 2>&1
}

pass() {
  echo "ok: $1"
}

miss() {
  echo "FAIL: $1"
  failures=$((failures + 1))
}

expect_pass() {
  if check; then pass "$1"; else miss "$1 (expected pass)"; fi
}

expect_fail() {
  if check; then miss "$1 (expected failure)"; else pass "$1"; fi
}

# A statement on a resource of the given ARN, allowing one action.
allow() {
  printf '{"Sid":"%s","Effect":"Allow","Action":"%s","Resource":"%s"}' "$1" "$2" "$3"
}

fresh
expect_pass "the shipped templates"

# Runtime is what banlieue creates; a resource the site creates before
# banlieue starts belongs in bootstrap/.
for arn in \
  'arn:PARTITION:lambda:REGION:ACCOUNT_ID:network-connector:*' \
  'arn:PARTITION:s3:::STAGING_BUCKET/*' \
  'arn:PARTITION:iam::ACCOUNT_ID:role/BUILD_ROLE_NAME' \
  'arn:PARTITION:kms:REGION:ACCOUNT_ID:key/KMS_KEY_ID'; do
  fresh
  edit runtime/provider-microvms.json ".Statement += [$(allow X lambda:GetMicrovm "$arn")]"
  edit runtime-base.json ".Statement += [$(allow X lambda:GetMicrovm "$arn")]"
  expect_fail "a runtime file names a resource the site creates: $arn"
done

for arn in "$IMAGES" '*'; do
  fresh
  edit bootstrap/provider-network.json ".Statement += [$(allow X lambda:PassNetworkConnector "$arn")]"
  expect_fail "a bootstrap file names a resource banlieue creates: $arn"
done

fresh
edit runtime/provider-microvms.json ".Statement += [$(allow X lambda:UpdateMicrovmImageVersion "$IMAGES")]"
expect_fail "a runtime file allows an action runtime-base.json lacks"

fresh
edit bootstrap/publisher-s3.json ".Statement += [$(allow X s3:PutObjectAcl 'arn:PARTITION:s3:::STAGING_BUCKET/*')]"
expect_fail "a bootstrap file allows an action bootstrap-base.json lacks"

fresh
edit runtime/publisher-images.json '.Statement |= map(select(.Effect != "Deny"))'
expect_fail "a runtime file without the MicroVM token deny"

fresh
edit runtime-base.json '.Statement |= map(select(.Effect != "Deny"))'
expect_fail "runtime-base.json without the MicroVM token deny"

for action in lambda:CreateMicrovmAuthToken lambda:CreateMicrovmShellAuthToken 'lambda:*'; do
  fresh
  edit setup/admin-tag-images.json ".Statement += [$(allow X "$action" "$IMAGES")]"
  expect_fail "an Allow anywhere grants $action"
done

fresh
edit runtime/publisher-images.json '.Statement[0].Resource = "'"$IMAGES"'"'
edit runtime-base.json '.Statement[1].Resource = "'"$IMAGES"'"'
expect_fail "CreateMicrovmImage (no resource type) on an image ARN"

fresh
edit runtime/provider-microvms.json ".Statement += [$(allow X lambda:ListTags '*')]"
expect_fail "an action with a resource type granted on *"

fresh
edit runtime/provider-microvms.json '.Statement[4].Action += ["lambda:GetMicrovmImage"]'
expect_fail "one statement mixes actions with and without a resource type"

fresh
edit bootstrap-base.json '.Statement += [.Statement[0]]'
expect_fail "the two bases share a statement ID (the boundary merges them)"

fresh
edit runtime-base.json ".Statement += [$(allow "$(printf 'P%.0s' $(seq 1 6200))" lambda:ListMicrovms '*')]"
expect_fail "the boundary outgrows a managed policy"

fresh
edit setup/s3-staging-bucket-policy.json '(.. | strings) |= sub("PUBLISHER_ROLE_NAME"; "banlieue-publisher")'
expect_fail "a template names a role instead of a role placeholder"

fresh
edit runtime/provider-microvms.json '.Statement[0].Resource = "arn:PARTITION:lambda:REGION:ACCOUNT_ID:microvm-image:NOT_A_PLACEHOLDER"'
expect_fail "a template uses a placeholder the script does not fill"

readonly MANAGED='arn:PARTITION:lambda:REGION:aws:network-connector:aws-network-connector'

fresh
edit bootstrap/provider-network.json ".Statement += [$(allow X lambda:PassNetworkConnector "$MANAGED:SHELL_INGRESS")]"
expect_fail "a role may pass the managed SHELL_INGRESS"

fresh
edit bootstrap/provider-network.json ".Statement += [$(allow X lambda:PassNetworkConnector "$MANAGED:*")]"
expect_fail "a wildcard over the managed connectors"

fresh
edit bootstrap/provider-network.json ".Statement += [$(allow X lambda:PassNetworkConnector "$MANAGED:INTERNET_EGRESS")]"
expect_fail "the provider may pass the managed INTERNET_EGRESS"

fresh
edit runtime/publisher-images.json '(.Statement[] | select(.Sid == "TagOnlyOnCreate") | .NotResource) = "arn:PARTITION:lambda:REGION:ACCOUNT_ID:function:*"'
expect_fail "a NotResource other than the tag-on-create one"

fresh
edit runtime/publisher-images.json '(.Statement[] | select(.Sid == "TagOnlyOnCreate") | .NotResource) = "arn:*:*:*:*:*"'
expect_fail "a NotResource with a wildcard service, which IAM refuses at CreatePolicy"

fresh
edit runtime-base.json '(.Statement[] | select(.Sid == "TagBanlieueImagesOnCreate") | .NotResource) = "arn:*:*:*:*:*"'
expect_fail "the boundary's tag-on-create with a wildcard service, which IAM refuses at CreatePolicy"

fresh
edit runtime/publisher-images.json '(.Statement[] | select(.Sid == "TagOnlyOnCreate") | .Action) = ["lambda:TagResource", "lambda:UntagResource"]'
expect_fail "a NotResource statement allowing more than TagResource"

fresh
edit runtime/publisher-images.json '(.Statement[] | select(.Sid == "TagOnlyOnCreate") | .Condition) |= del(.StringEquals)'
expect_fail "tag-on-create without the banlieue-provider request tag"

readonly BINDING='runtime/source-binding.json'
readonly BOUND='.Statement[] | select(.Sid == "DenyUnlessFromTheSiteEgressOrTheSiteVpcEndpoint")'
readonly REVOKE='incident/revoke-sessions.json'

fresh
rm "$WORK/iam/$BINDING"
expect_fail "no source binding"

fresh
edit "$BINDING" "($BOUND | .Condition) |= del(.Bool)"
expect_fail "a source binding that refuses calls an AWS service makes for the role (no aws:ViaAWSService)"

fresh
edit "$BINDING" "($BOUND | .Condition) |= del(.StringNotEqualsIfExists)"
expect_fail "a source binding without the VPC endpoint condition"

fresh
edit "$BINDING" "($BOUND | .Condition) |= del(.NotIpAddress)"
expect_fail "a source binding without the egress condition"

fresh
edit "$BINDING" "($BOUND | .Action) = \"lambda:*\""
expect_fail "a source binding over Lambda only, not every action"

fresh
edit "$BINDING" '.Statement |= map(select(.Sid != "NeverMintAMicrovmToken"))'
expect_fail "a source binding without the MicroVM token deny"

fresh
edit "$BINDING" ".Statement += [$(allow X lambda:ListMicrovms '*')]"
expect_fail "a source binding that allows something"

fresh
rm "$WORK/iam/$REVOKE"
expect_fail "no session-revocation document"

fresh
edit "$REVOKE" '.Statement[0].Condition = {"DateGreaterThan": {"aws:TokenIssueTime": "REVOKE_BEFORE"}}'
expect_fail "a revocation that refuses sessions issued after the incident"

fresh
edit "$REVOKE" '.Statement[0].Effect = "Allow"'
expect_fail "a revocation that allows instead of denying"

fresh
printf '{"Version": ' >"$WORK/iam/runtime/broken.json"
expect_fail "a template that does not parse"

# Rendering writes boundary.json, the two bases' statements in one policy,
# with PARTITION defaulted and the absent execution role dropped.
fresh
out="$WORK/out"
rm -rf "$out"
if ACCOUNT_ID=111122223333 REGION=ca-central-1 STAGING_BUCKET=bucket BUILD_ROLE_NAME=build \
  LAMBDA_MICROVMS_IAM_DIR="$WORK/iam" "$RENDER" "$out" runtime-base.json bootstrap-base.json >/dev/null 2>&1 &&
  [[ "$(jq '.Statement | length' "$out/boundary.json")" == \
    "$(jq -s '[.[].Statement[]] | length' "$out/runtime-base.json" "$out/bootstrap-base.json")" ]]; then
  pass "rendering both bases writes boundary.json with every statement of both"
else
  miss "rendering both bases writes boundary.json with every statement of both"
fi

if [[ -f "$out/boundary.json" ]] && ! grep -q 'role/EXECUTION_ROLE_NAME' "$out/boundary.json" &&
  grep -q 'arn:aws:iam::111122223333:role/build' "$out/boundary.json"; then
  pass "without EXECUTION_ROLE_NAME only the build role is passable, partition aws"
else
  miss "without EXECUTION_ROLE_NAME only the build role is passable, partition aws"
fi

rm -rf "$out"
if ACCOUNT_ID=111122223333 REGION=ca-central-1 STAGING_BUCKET=bucket BUILD_ROLE_NAME=build \
  EXECUTION_ROLE_NAME=exec LAMBDA_MICROVMS_IAM_DIR="$WORK/iam" "$RENDER" "$out" bootstrap-base.json >/dev/null 2>&1 &&
  grep -q 'role/exec' "$out/bootstrap-base.json" && [[ ! -e "$out/boundary.json" ]]; then
  pass "with EXECUTION_ROLE_NAME it stays; no boundary.json without both bases"
else
  miss "with EXECUTION_ROLE_NAME it stays; no boundary.json without both bases"
fi

rm -rf "$out"
if ACCOUNT_ID=111122223333 REGION=ca-central-1 \
  LAMBDA_MICROVMS_IAM_DIR="$WORK/iam" "$RENDER" "$out" runtime/provider-microvms.json >/dev/null 2>&1; then
  miss "an unfilled placeholder (PROVIDER_TAG_VALUE) fails the render"
else
  pass "an unfilled placeholder (PROVIDER_TAG_VALUE) fails the render"
fi

rm -rf "$out"
if ACCOUNT_ID=111122223333 REGION=ca-central-1 PROVIDER_TAG_VALUE=ns.name EXTRA_TAG_KEYS='CostCenter, Owner' \
  LAMBDA_MICROVMS_IAM_DIR="$WORK/iam" "$RENDER" "$out" runtime/publisher-images.json >/dev/null 2>&1 &&
  [[ "$(jq '[.Statement[].Condition // {} | to_entries[] | select(.key | startswith("ForAllValues:")) | .value["aws:TagKeys"] // empty
           | (index("CostCenter") != null and index("Owner") != null)] | all' "$out/runtime/publisher-images.json")" == true ]] &&
  [[ "$(jq '[.Statement[].Condition // {} | to_entries[] | select(.key | startswith("ForAllValues:"))] | length' \
    "$out/runtime/publisher-images.json")" -ge 3 ]]; then
  pass "EXTRA_TAG_KEYS lands in every aws:TagKeys list of the publisher (create, tag on create, retag)"
else
  miss "EXTRA_TAG_KEYS lands in every aws:TagKeys list of the publisher (create, tag on create, retag)"
fi

for bad in banlieue-owner-uid aws:cloudformation:stack-name 'Cost*' 'a,b"c'; do
  rm -rf "$out"
  if ACCOUNT_ID=111122223333 REGION=ca-central-1 PROVIDER_TAG_VALUE=ns.name EXTRA_TAG_KEYS="$bad" \
    LAMBDA_MICROVMS_IAM_DIR="$WORK/iam" "$RENDER" "$out" runtime/publisher-images.json >/dev/null 2>&1; then
    miss "EXTRA_TAG_KEYS=$bad is refused"
  else
    pass "EXTRA_TAG_KEYS=$bad is refused"
  fi
done

if LAMBDA_MICROVMS_IAM_DIR="$WORK/iam" "$RENDER" "$HERE/../no-such-dir/lmvm-iam-render" >/dev/null 2>&1; then
  rm -rf "$HERE/../no-such-dir"
  miss "rendering inside the repository is refused"
else
  pass "rendering inside the repository is refused"
fi

if [[ "$failures" -gt 0 ]]; then
  echo "$failures case(s) failed"
  exit 1
fi
echo "render-lambda-microvms-iam.sh: every case passed"
