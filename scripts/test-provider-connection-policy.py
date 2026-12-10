#!/usr/bin/env python3
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
"""Evaluate deploy/admission/provider-connection.yaml offline.

Runs the policy's variables and validations as CEL (cel-python) over
hand-written Provider fixtures, for the classes whose rules are about where a
token may go: ec2 (ADR-0159, ADR-0174 Decisions 5 and 6), lambda-microvms
(ADR-0169 Decision 1) and, as a regression, azure. It proves the expressions, not the API server wiring; the
binding is checked structurally, and crates/banlieue-operator/tests/
admission_policies.rs checks the rules' structure.

`isURL` is a Kubernetes CEL library function that cel-python does not have;
it is stubbed with Python's URL parser (absolute, with a scheme and a host),
which is enough for the fixtures below. An evaluation error counts as a
denial, as failurePolicy: Fail makes it.

The fixtures are HAND-WRITTEN OBJECTS with placeholder IDs.

    pip install cel-python pyyaml        (make provider-connection-policy-test)
    python3 scripts/test-provider-connection-policy.py [--no-policy]

--no-policy evaluates with no policy at all (everything is admitted): the
RED run, which must fail every "rejected" case.
"""
import os
import sys
from urllib.parse import urlparse

import celpy
import celpy.celtypes as celtypes
import yaml

POLICY = os.path.join(os.path.dirname(__file__), "..", "deploy/admission/provider-connection.yaml")

ROLE = "arn:aws:iam::111122223333:role/banlieue-provider"
EC2 = "https://ec2.ca-central-1.amazonaws.com"
VPCE = "vpce-0123456789abcdef0-abcd1234"
ZERO = "00000000-0000-0000-0000-000000000000"


def ec2(endpoint=EC2, region="ca-central-1", sts=None, block=True, creds=False, cls="ec2", quotas=None,
        role=True, publisher=False, session=None):
    conn = {"endpoint": endpoint}
    if block:
        conn["ec2"] = {"region": region}
        if role:
            conn["ec2"]["roleArn"] = ROLE
        if publisher:
            conn["ec2"]["publisher"] = {
                "roleArn": "arn:aws:iam::111122223333:role/banlieue-publisher",
                "stagingBucket": "banlieue-image-staging",
                "vmImportRoleName": "vmimport",
            }
        if session is not None:
            conn["ec2"].update(session)
        if sts is not None:
            conn["ec2"]["stsEndpoint"] = sts
        if quotas is not None:
            conn["ec2"]["serviceQuotasEndpoint"] = quotas
    if creds:
        conn["credentialsRef"] = {"name": "aws-keys"}
    return {"metadata": {}, "spec": {"providerClassRef": {"name": cls}, "connection": conn}}


LAMBDA = "https://lambda.ca-central-1.amazonaws.com"


def lmvm(endpoint=LAMBDA, region="ca-central-1", block=True, creds=False, cls="lambda-microvms",
         sts=None, quotas=None):
    conn = {"endpoint": endpoint}
    if block:
        conn["lambdaMicrovms"] = {"region": region, "roleArn": ROLE, "architecture": "arm64"}
        for key, value in (("stsEndpoint", sts),
                           ("serviceQuotasEndpoint", quotas)):
            if value is not None:
                conn["lambdaMicrovms"][key] = value
    if creds:
        conn["credentialsRef"] = {"name": "aws-keys"}
    return {"metadata": {}, "spec": {"providerClassRef": {"name": cls}, "connection": conn}}


def azure(endpoint="https://management.azure.com", authority=None):
    block = {"tenantId": ZERO, "clientId": ZERO, "subscriptionId": ZERO,
             "location": "canadacentral", "resourceGroup": "rg"}
    if authority is not None:
        block["authorityHost"] = authority
    return {"metadata": {}, "spec": {"providerClassRef": {"name": "azure"},
                                     "connection": {"endpoint": endpoint, "azure": block}}}


def vsphere(ec2_block=False):
    conn = {"endpoint": "https://vcenter.example.com/sdk", "credentialsRef": {"name": "vc"}}
    if ec2_block:
        conn["ec2"] = {"region": "ca-central-1", "roleArn": ROLE}
    return {"metadata": {}, "spec": {"providerClassRef": {"name": "vsphere"}, "connection": conn}}


# (name, object, admitted?)
CASES = [
    # ---- ec2: class requirements
    ("ec2, regional endpoint", ec2(), True),
    ("ec2, regional endpoint with a trailing slash", ec2(endpoint=EC2 + "/"), True),
    ("ec2 without its block", ec2(block=False), False),
    ("ec2 AssumeRole: credentialsRef and roleArn", ec2(creds=True), True),
    ("ec2 AssumeRole with every option",
     ec2(creds=True, sts="https://sts.ca-central-1.amazonaws.com",
         session={"roleSessionName": "ns.provider", "externalId": "org:ext-1", "sessionDurationSeconds": 3600}), True),
    ("ec2 AssumeRole: stsEndpoint is still pinned", ec2(creds=True, sts="https://sts.bar.foo.io"), False),
    ("ec2 AssumeRole: STS VPC endpoint", ec2(creds=True, sts=f"https://{VPCE}.sts.ca-central-1.vpce.amazonaws.com"), True),
    ("ec2 AssumeRole with a publisher", ec2(creds=True, publisher=True), False),
    ("ec2 AssumeRole: duration at the floor", ec2(creds=True, session={"sessionDurationSeconds": 900}), True),
    ("ec2 AssumeRole: duration at the ceiling", ec2(creds=True, session={"sessionDurationSeconds": 43200}), True),
    ("ec2 AssumeRole: duration below the floor", ec2(creds=True, session={"sessionDurationSeconds": 899}), False),
    ("ec2 AssumeRole: duration above the ceiling", ec2(creds=True, session={"sessionDurationSeconds": 43201}), False),
    ("ec2 AssumeRole: session name too short", ec2(creds=True, session={"roleSessionName": "a"}), False),
    ("ec2 AssumeRole: session name too long", ec2(creds=True, session={"roleSessionName": "a" * 65}), False),
    ("ec2 AssumeRole: session name with a space", ec2(creds=True, session={"roleSessionName": "a b"}), False),
    ("ec2 AssumeRole: external id too short", ec2(creds=True, session={"externalId": "a"}), False),
    ("ec2 AssumeRole: external id at the limit", ec2(creds=True, session={"externalId": "a" * 1224}), True),
    ("ec2 AssumeRole: external id too long", ec2(creds=True, session={"externalId": "a" * 1225}), False),
    ("ec2 AssumeRole: external id with a space", ec2(creds=True, session={"externalId": "a b"}), False),
    ("ec2 web identity with a roleSessionName", ec2(session={"roleSessionName": "ab"}), False),
    ("ec2 web identity with an externalId", ec2(session={"externalId": "ab"}), False),
    ("ec2 web identity with a sessionDurationSeconds", ec2(session={"sessionDurationSeconds": 900}), False),
    ("ec2 static key with a roleSessionName", ec2(role=False, creds=True, session={"roleSessionName": "ab"}), False),
    ("ec2 static key with an externalId", ec2(role=False, creds=True, session={"externalId": "ab"}), False),
    ("ec2 static key with a sessionDurationSeconds", ec2(role=False, creds=True, session={"sessionDurationSeconds": 900}), False),
    ("ec2 with neither roleArn nor a credentialsRef", ec2(role=False), False),
    ("ec2 static key: credentialsRef and no roleArn", ec2(role=False, creds=True), True),
    ("ec2 static key: regional endpoint is still pinned", ec2(role=False, creds=True, endpoint="https://ec2.bar.foo.io"), False),
    ("ec2 static key: quotas endpoint is still pinned", ec2(role=False, creds=True, quotas="https://servicequotas.bar.foo.io"), False),
    ("ec2 static key with an stsEndpoint", ec2(role=False, creds=True, sts="https://sts.ca-central-1.amazonaws.com"), False),
    ("ec2 static key with a publisher", ec2(role=False, creds=True, publisher=True), False),
    ("ec2 federated with a publisher", ec2(publisher=True), True),
    ("ec2 static key without its block", ec2(block=False, creds=True), False),
    ("an ec2 block on vsphere", vsphere(ec2_block=True), False),
    ("vsphere without an ec2 block", vsphere(), True),
    # ---- ec2: the session token's destination
    ("ec2, VPC endpoint", ec2(endpoint=f"https://{VPCE}.ec2.ca-central-1.vpce.amazonaws.com"), True),
    ("ec2, VPC endpoint with a trailing slash", ec2(endpoint=f"https://{VPCE}.ec2.ca-central-1.vpce.amazonaws.com/"), True),
    ("ec2, plain http", ec2(endpoint="http://ec2.ca-central-1.amazonaws.com"), False),
    ("ec2, another region's endpoint", ec2(endpoint="https://ec2.us-east-1.amazonaws.com"), False),
    ("ec2, the global name", ec2(endpoint="https://ec2.amazonaws.com"), False),
    ("ec2, a look-alike suffix", ec2(endpoint="https://ec2.ca-central-1.amazonaws.com.example.com"), False),
    ("ec2, an attacker host", ec2(endpoint="https://ec2.bar.foo.io"), False),
    ("ec2, a path", ec2(endpoint=EC2 + "/x"), False),
    ("ec2, two trailing slashes", ec2(endpoint=EC2 + "//"), False),
    ("ec2, a dot in the region is not a wildcard", ec2(endpoint="https://ec2xca-central-1.amazonaws.com"), False),
    ("ec2, userinfo", ec2(endpoint="https://u@ec2.ca-central-1.amazonaws.com"), False),
    ("ec2, an STS VPC endpoint as the EC2 endpoint", ec2(endpoint=f"https://{VPCE}.sts.ca-central-1.vpce.amazonaws.com"), False),
    ("ec2, a VPC endpoint of another region", ec2(endpoint=f"https://{VPCE}.ec2.us-east-1.vpce.amazonaws.com"), False),
    ("ec2, a short VPC endpoint ID", ec2(endpoint="https://vpce-0123-abcd1234.ec2.ca-central-1.vpce.amazonaws.com"), False),
    ("ec2 in China", ec2(endpoint="https://ec2.cn-north-1.amazonaws.com.cn", region="cn-north-1"), True),
    ("ec2 in China without .cn", ec2(endpoint="https://ec2.cn-north-1.amazonaws.com", region="cn-north-1"), False),
    ("ec2 in GovCloud", ec2(endpoint="https://ec2.us-gov-west-1.amazonaws.com", region="us-gov-west-1"), True),
    # ---- ec2: the ServiceAccount token's destination
    ("ec2, regional STS", ec2(sts="https://sts.ca-central-1.amazonaws.com"), True),
    ("ec2, regional STS with a trailing slash", ec2(sts="https://sts.ca-central-1.amazonaws.com/"), True),
    ("ec2, STS VPC endpoint", ec2(sts=f"https://{VPCE}.sts.ca-central-1.vpce.amazonaws.com"), True),
    ("ec2, global STS", ec2(sts="https://sts.amazonaws.com"), False),
    ("ec2, another region's STS", ec2(sts="https://sts.us-east-1.amazonaws.com"), False),
    ("ec2, an attacker STS", ec2(sts="https://sts.bar.foo.io"), False),
    ("ec2, the EC2 endpoint as STS", ec2(sts=EC2), False),
    ("ec2, plain http STS", ec2(sts="http://sts.ca-central-1.amazonaws.com"), False),
    # ---- ec2: the session token's other destination, Service Quotas
    ("ec2, regional Service Quotas", ec2(quotas="https://servicequotas.ca-central-1.amazonaws.com"), True),
    ("ec2, regional Service Quotas with a trailing slash", ec2(quotas="https://servicequotas.ca-central-1.amazonaws.com/"), True),
    ("ec2, Service Quotas VPC endpoint", ec2(quotas=f"https://{VPCE}.servicequotas.ca-central-1.vpce.amazonaws.com"), True),
    ("ec2, Service Quotas in China", ec2(endpoint="https://ec2.cn-north-1.amazonaws.com.cn", region="cn-north-1", quotas="https://servicequotas.cn-north-1.amazonaws.com.cn"), True),
    ("ec2, another region's Service Quotas", ec2(quotas="https://servicequotas.us-east-1.amazonaws.com"), False),
    ("ec2, an attacker Service Quotas", ec2(quotas="https://servicequotas.bar.foo.io"), False),
    ("ec2, STS as Service Quotas", ec2(quotas="https://sts.ca-central-1.amazonaws.com"), False),
    ("ec2, an STS VPC endpoint as Service Quotas", ec2(quotas=f"https://{VPCE}.sts.ca-central-1.vpce.amazonaws.com"), False),
    ("ec2, plain http Service Quotas", ec2(quotas="http://servicequotas.ca-central-1.amazonaws.com"), False),
    # ---- lambda-microvms: class requirements
    ("lambda-microvms, regional endpoint", lmvm(), True),
    ("lambda-microvms, regional endpoint with a trailing slash", lmvm(endpoint=LAMBDA + "/"), True),
    ("lambda-microvms without its block", lmvm(block=False), False),
    ("lambda-microvms with a credentialsRef", lmvm(creds=True), False),
    ("a lambdaMicrovms block on ec2", lmvm(endpoint=EC2, cls="ec2"), False),
    ("lambda-microvms with an ec2 block", ec2(endpoint=LAMBDA, cls="lambda-microvms"), False),
    # ---- lambda-microvms: the session token's destinations
    ("lambda-microvms, VPC endpoint", lmvm(endpoint=f"https://{VPCE}.lambda.ca-central-1.vpce.amazonaws.com"), True),
    ("lambda-microvms, plain http", lmvm(endpoint="http://lambda.ca-central-1.amazonaws.com"), False),
    ("lambda-microvms, the EC2 endpoint", lmvm(endpoint=EC2), False),
    ("lambda-microvms, another region's endpoint", lmvm(endpoint="https://lambda.us-east-1.amazonaws.com"), False),
    ("lambda-microvms, an attacker host", lmvm(endpoint="https://lambda.bar.foo.io"), False),
    ("lambda-microvms in China", lmvm(endpoint="https://lambda.cn-north-1.amazonaws.com.cn", region="cn-north-1"), True),
    ("lambda-microvms, regional Service Quotas", lmvm(quotas="https://servicequotas.ca-central-1.amazonaws.com"), True),
    ("lambda-microvms, an attacker Service Quotas", lmvm(quotas="https://servicequotas.bar.foo.io"), False),
    # ---- lambda-microvms: the ServiceAccount token's destination
    ("lambda-microvms, regional STS", lmvm(sts="https://sts.ca-central-1.amazonaws.com"), True),
    ("lambda-microvms, STS VPC endpoint", lmvm(sts=f"https://{VPCE}.sts.ca-central-1.vpce.amazonaws.com"), True),
    ("lambda-microvms, global STS", lmvm(sts="https://sts.amazonaws.com"), False),
    ("lambda-microvms, the Lambda endpoint as STS", lmvm(sts=LAMBDA), False),
    # ---- zonal VPC endpoint names: the Provider's own region plus one lowercase letter
    ("ec2, zonal VPC endpoint", ec2(endpoint=f"https://{VPCE}-ca-central-1a.ec2.ca-central-1.vpce.amazonaws.com"), True),
    ("ec2, zonal VPC endpoint with a trailing slash", ec2(endpoint=f"https://{VPCE}-ca-central-1b.ec2.ca-central-1.vpce.amazonaws.com/"), True),
    ("ec2, zonal STS VPC endpoint", ec2(creds=True, sts=f"https://{VPCE}-ca-central-1a.sts.ca-central-1.vpce.amazonaws.com"), True),
    ("ec2, zonal Service Quotas VPC endpoint", ec2(quotas=f"https://{VPCE}-ca-central-1d.servicequotas.ca-central-1.vpce.amazonaws.com"), True),
    ("ec2, zone of another region", ec2(endpoint=f"https://{VPCE}-us-east-1a.ec2.ca-central-1.vpce.amazonaws.com"), False),
    ("ec2, zone with a digit", ec2(endpoint=f"https://{VPCE}-ca-central-11.ec2.ca-central-1.vpce.amazonaws.com"), False),
    ("ec2, zone with two letters", ec2(endpoint=f"https://{VPCE}-ca-central-1ab.ec2.ca-central-1.vpce.amazonaws.com"), False),
    ("ec2, zone in uppercase", ec2(endpoint=f"https://{VPCE}-ca-central-1A.ec2.ca-central-1.vpce.amazonaws.com"), False),
    ("ec2, region without a zone letter", ec2(endpoint=f"https://{VPCE}-ca-central-1.ec2.ca-central-1.vpce.amazonaws.com"), False),
    ("ec2, extra label after the zone", ec2(endpoint=f"https://{VPCE}-ca-central-1a-x.ec2.ca-central-1.vpce.amazonaws.com"), False),
    ("ec2, zonal name of another service", ec2(endpoint=f"https://{VPCE}-ca-central-1a.sts.ca-central-1.vpce.amazonaws.com"), False),
    ("lambda-microvms, zonal VPC endpoint", lmvm(endpoint=f"https://{VPCE}-ca-central-1a.lambda.ca-central-1.vpce.amazonaws.com"), True),
    ("lambda-microvms, zonal STS VPC endpoint", lmvm(sts=f"https://{VPCE}-ca-central-1a.sts.ca-central-1.vpce.amazonaws.com"), True),
    ("lambda-microvms, zone of another region", lmvm(endpoint=f"https://{VPCE}-us-east-1a.lambda.ca-central-1.vpce.amazonaws.com"), False),
    # ---- azure: unchanged
    ("azure, public cloud", azure(), True),
    ("azure, its own authority", azure(authority="https://login.microsoftonline.com/"), True),
    ("azure, an unknown endpoint", azure(endpoint="https://management.bar.foo.io"), False),
    ("azure, an unpaired authority", azure(authority="https://login.microsoftonline.us"), False),
]


def is_url(value):
    parsed = urlparse(str(value))
    return celtypes.BoolType(bool(parsed.scheme) and bool(parsed.netloc))


def evaluate(expr, activation):
    env = celpy.Environment()
    program = env.program(env.compile(expr), functions={"isURL": is_url})
    return program.evaluate(activation)


def admitted(policy, obj):
    if policy is None:
        return True
    try:
        activation = {"object": celpy.json_to_cel(obj)}
        variables = {}
        for var in policy["spec"].get("variables", []):
            activation["variables"] = celtypes.MapType(variables)
            variables[celtypes.StringType(var["name"])] = evaluate(var["expression"], activation)
        activation["variables"] = celtypes.MapType(variables)
        return all(bool(evaluate(v["expression"], activation)) for v in policy["spec"]["validations"])
    except Exception as exc:  # failurePolicy: Fail denies on an evaluation error
        if "--debug" in sys.argv:
            print(f"     evaluation error: {exc}")
        return False


def structural(docs):
    pol = [d for d in docs if d["kind"] == "ValidatingAdmissionPolicy"]
    bind = [d for d in docs if d["kind"] == "ValidatingAdmissionPolicyBinding"]
    assert len(pol) == 1 and len(bind) == 1, "one policy, one binding"
    assert bind[0]["spec"]["policyName"] == pol[0]["metadata"]["name"]
    assert bind[0]["spec"]["validationActions"] == ["Deny"]
    assert pol[0]["spec"]["failurePolicy"] == "Fail"
    rule = pol[0]["spec"]["matchConstraints"]["resourceRules"][0]
    assert rule["resources"] == ["providers"] and rule["operations"] == ["CREATE", "UPDATE"]
    return pol[0]


def main():
    no_policy = "--no-policy" in sys.argv
    with open(POLICY) as f:
        policy = structural(list(yaml.safe_load_all(f)))
    policy = None if no_policy else policy
    bad = 0
    for name, obj, want in CASES:
        got = admitted(policy, obj)
        ok = got == want
        bad += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {'admit ' if want else 'reject'} {name}")
    print(f"{len(CASES) - bad}/{len(CASES)} passed" + (" (no policy)" if no_policy else ""))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
