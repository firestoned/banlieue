#!/usr/bin/env bash
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
#
# render-ec2-iam-test.sh: test scripts/render-ec2-iam.sh (`make
# ec2-iam-check-test`). Each case copies deploy/provider-ec2/iam/ into a
# temporary directory, breaks one thing, and expects `--check` to fail; the
# unbroken copy must pass. The last cases render the copy and check the
# boundary it writes.

set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
readonly HERE
readonly RENDER="$HERE/render-ec2-iam.sh"
readonly SRC="$HERE/../deploy/provider-ec2/iam"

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
  EC2_IAM_DIR="$WORK/iam" "$RENDER" --check >/dev/null 2>&1
}

expect_pass() {
  if ! check; then
    echo "FAIL (expected pass): $1"
    failures=$((failures + 1))
    return
  fi
  echo "ok: $1"
}

expect_fail() {
  if check; then
    echo "FAIL (expected failure): $1"
    failures=$((failures + 1))
    return
  fi
  echo "ok: $1"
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
  'arn:aws:ec2:REGION:ACCOUNT_ID:subnet/*' \
  'arn:aws:ec2:REGION:ACCOUNT_ID:security-group/*' \
  'arn:aws:s3:::STAGING_BUCKET/*' \
  'arn:aws:iam::ACCOUNT_ID:role/VMIMPORT_ROLE_NAME' \
  'arn:aws:kms:REGION:ACCOUNT_ID:key/KMS_KEY_ID'; do
  fresh
  edit runtime/provider-ec2.json ".Statement += [$(allow X ec2:RunInstances "$arn")]"
  edit runtime-base.json ".Statement += [$(allow X ec2:RunInstances "$arn")]"
  expect_fail "a runtime file names a resource the site creates: $arn"
done

fresh
edit runtime-base.json ".Statement += [$(allow X kms:Decrypt 'arn:aws:kms:REGION:ACCOUNT_ID:key/*')]"
expect_fail "runtime-base.json names a resource the site creates"

for arn in \
  'arn:aws:ec2:REGION:ACCOUNT_ID:instance/*' \
  'arn:aws:ec2:REGION::image/*' \
  '*'; do
  fresh
  edit bootstrap/provider-network.json ".Statement += [$(allow X ec2:RunInstances "$arn")]"
  expect_fail "a bootstrap file names a resource banlieue creates: $arn"
done

fresh
edit runtime/provider-ec2.json ".Statement += [$(allow X ec2:RebootInstances 'arn:aws:ec2:REGION:ACCOUNT_ID:instance/*')]"
expect_fail "a runtime file allows an action runtime-base.json lacks"

fresh
edit bootstrap/publisher-s3.json ".Statement += [$(allow X s3:GetObject 'arn:aws:s3:::STAGING_BUCKET/*')]"
expect_fail "a bootstrap file allows an action bootstrap-base.json lacks"

fresh
edit bootstrap-base.json '.Statement += [.Statement[0]]'
expect_fail "the two bases share a statement ID (the boundary merges them)"

fresh
edit runtime-base.json ".Statement += [$(allow Pad ec2:DescribeInstances "$(printf 'P%.0s' $(seq 1 6200))")]"
expect_fail "the boundary outgrows a managed policy"

fresh
edit setup/s3-staging-bucket-policy.json '(.. | strings) |= sub("PUBLISHER_ROLE_NAME"; "banlieue-publisher")'
expect_fail "a template names a role instead of a role placeholder"

fresh
edit runtime/provider-ami.json '.Statement[0].Resource = "arn:aws:ec2:REGION::image/NOT_A_PLACEHOLDER"'
expect_fail "a template uses a placeholder the script does not fill"

# Rendering writes boundary.json, the two bases' statements in one policy.
fresh
out="$WORK/out"
rm -rf "$out"
if ACCOUNT_ID=111122223333 REGION=ca-central-1 STAGING_BUCKET=bucket VMIMPORT_ROLE_NAME=vmimport \
  EC2_IAM_DIR="$WORK/iam" "$RENDER" "$out" runtime-base.json bootstrap-base.json >/dev/null 2>&1 &&
  [[ "$(jq '.Statement | length' "$out/boundary.json")" == \
    "$(jq -s '[.[].Statement[]] | length' "$out/runtime-base.json" "$out/bootstrap-base.json")" ]]; then
  echo "ok: rendering both bases writes boundary.json with every statement of both"
else
  echo "FAIL: rendering both bases writes boundary.json with every statement of both"
  failures=$((failures + 1))
fi

# IAM refuses a managed policy over 6,144 characters, whitespace not counted,
# and counts the site's values, not the placeholders.
size_of() { tr -d '[:space:]' <"$1" | wc -c | tr -d ' '; }
readonly LONGEST_REGION=ap-southeast-1
LONGEST_BUCKET="$(printf 'b%.0s' {1..63})"
LONGEST_ROLE="$(printf 'r%.0s' {1..64})"
rm -rf "$out"
if ACCOUNT_ID=111122223333 REGION="$LONGEST_REGION" STAGING_BUCKET="$LONGEST_BUCKET" VMIMPORT_ROLE_NAME="$LONGEST_ROLE" \
  EC2_IAM_DIR="$WORK/iam" "$RENDER" "$out" runtime-base.json bootstrap-base.json >/dev/null 2>&1 &&
  [[ "$(size_of "$out/boundary.json")" -le 6144 ]]; then
  echo "ok: the boundary fits a managed policy with the longest names a site may use"
else
  echo "FAIL: the boundary fits a managed policy with the longest names a site may use ($(size_of "$out/boundary.json") characters)"
  failures=$((failures + 1))
fi

# The merged boundary grants exactly what the bases grant.
if [[ "$(jq -S -c '[.Statement[] | del(.Sid)]' "$out/boundary.json")" == \
  "$(jq -S -c -s '[.[].Statement[] | del(.Sid)]' "$out/runtime-base.json" "$out/bootstrap-base.json")" ]]; then
  echo "ok: the boundary's statements are the bases', statement IDs aside"
else
  echo "FAIL: the boundary's statements are the bases', statement IDs aside"
  failures=$((failures + 1))
fi

# A base that fits only while its placeholders are unfilled fails the check.
fresh
edit runtime-base.json '.Statement += [range(6) | {Sid: "Pad\(.)", Effect: "Allow", Action: "ec2:DescribeHosts", Resource: "arn:aws:ec2:REGION:ACCOUNT_ID:dedicated-host/*"}]'
expect_fail "the boundary outgrows a managed policy once the site's values are filled in"

rm -rf "$out"
if ACCOUNT_ID=111122223333 REGION=ca-central-1 PROVIDER_TAG_VALUE=ns.name \
  EC2_IAM_DIR="$WORK/iam" "$RENDER" "$out" runtime/provider-ec2.json >/dev/null 2>&1 &&
  [[ ! -e "$out/boundary.json" ]]; then
  echo "ok: no boundary.json without both bases"
else
  echo "FAIL: no boundary.json without both bases"
  failures=$((failures + 1))
fi

if [[ "$failures" -gt 0 ]]; then
  echo "$failures case(s) failed"
  exit 1
fi
echo "render-ec2-iam.sh: every case passed"
