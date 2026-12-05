#!/usr/bin/env python3
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
"""Evaluate the lambda-microvms admission policies offline (ADR-0169).

Runs the matchConditions, variables and validations of

    deploy/admission/provider-lambda-microvms-governance.yaml
    deploy/admission/lambdamicrovmmachine-spec.yaml
    deploy/admission/vmimage-lambda-microvms.yaml

as CEL (cel-python) over hand-written fixtures. It proves the expressions,
not the API server wiring; each file's binding is checked structurally below,
and crates/banlieue-operator/tests/admission_policies.rs checks the rules'
structure. An evaluation error counts as a denial, as failurePolicy: Fail
makes it.

The same rules are the Rust checks LambdaMicrovmsConnection::validate,
ProviderCapabilities::validate_lambda_microvms,
LambdaMicrovmMachineSpec::validate and ImageSource::validate in
crates/banlieue-api.

The fixtures are HAND-WRITTEN OBJECTS with a placeholder account.

    pip install cel-python pyyaml        (make lambda-microvms-policy-test)
    python3 scripts/test-lambda-microvms-policies.py [--no-policy]

--no-policy evaluates with no policy at all (everything is admitted): the
RED run, which must fail every "rejected" case.
"""
import copy
import os
import sys

import celpy
import celpy.celtypes as celtypes
import yaml

HERE = os.path.dirname(__file__)
ADMISSION = os.path.join(HERE, "..", "deploy", "admission")

ACCOUNT = "111122223333"
ROLE = f"arn:aws:iam::{ACCOUNT}:role/banlieue-provider-lambda"
PUBLISHER = f"arn:aws:iam::{ACCOUNT}:role/banlieue-lambda-publisher"
BUILD = f"arn:aws:iam::{ACCOUNT}:role/banlieue-microvm-build"
IMAGE = f"arn:aws:lambda:ca-central-1:{ACCOUNT}:microvm-image:sandbox-1024"
CONNECTOR = f"arn:aws:lambda:ca-central-1:{ACCOUNT}:network-connector:isolated-egress"
DIGEST = "sha256:" + "0123456789abcdef" * 4


# ---- fixtures -------------------------------------------------------------

def provider(**block):
    lmvm = {"region": "ca-central-1", "roleArn": ROLE, "architecture": "arm64"}
    caps = block.pop("capabilities", None)
    lmvm.update(block)
    spec = {"providerClassRef": {"name": "lambda-microvms"},
            "connection": {"endpoint": "https://lambda.ca-central-1.amazonaws.com",
                           "lambdaMicrovms": lmvm}}
    if caps is not None:
        spec["capabilities"] = caps
    return {"kind": "Provider", "metadata": {}, "spec": spec}


def ec2_provider():
    return {"kind": "Provider", "metadata": {}, "spec": {
        "providerClassRef": {"name": "ec2"},
        "connection": {"endpoint": "https://ec2.ca-central-1.amazonaws.com",
                       "ec2": {"region": "ca-central-1", "roleArn": ROLE}},
        "capabilities": {"instanceSizes": [{"vmClass": "small", "size": "m7i.large"}]}}}


def sizes(*values, per_zone=False):
    out = []
    for i, v in enumerate(values):
        m = {"vmClass": f"c{i}", "size": v}
        if per_zone:
            m["perZone"] = [{"zone": "ca-central-1a", "size": "2048"}]
        out.append(m)
    return {"instanceSizes": out}


def machine(template=False, **fields):
    spec = {"providerRef": {"name": "lambda-cc"}, "imageArn": IMAGE,
            "imageVersion": "1", "size": 1024}
    spec.update(fields)
    if template:
        return {"kind": "LambdaMicrovmMachineTemplate", "metadata": {},
                "spec": {"template": {"spec": spec}}}
    return {"kind": "LambdaMicrovmMachine", "metadata": {}, "spec": spec}


def connector(default_route=False):
    c = {"arn": CONNECTOR}
    if default_route:
        c["defaultRoute"] = True
    return c


MICROVM = {"baseImage": "al2023-1", "baseImageVersion": "2026.11.0", "port": 8080}


def vmimage(*sources, **spec_fields):
    spec = {"osFamily": "linux", "osDistribution": "al2023", "osVersion": "2023",
            "architecture": "arm64", "sources": list(sources)}
    spec.update(spec_fields)
    return {"kind": "VMImage", "metadata": {}, "spec": spec}


def build_context(ref, checksum=None, import_from=None, cls="lambda-microvms"):
    s = {"providerClass": cls, "kind": "BuildContext", "ref": ref,
         "microvm": copy.deepcopy(MICROVM)}
    if checksum is not None:
        s["checksum"] = checksum
    if import_from is not None:
        s["importFrom"] = import_from
    return s


def source(kind, ref, cls="lambda-microvms"):
    return {"providerClass": cls, "kind": kind, "ref": ref}


OCI = f"registry.internal:5000/sandbox/context@{DIGEST}"
URL = "https://artifacts.example.com/sandbox/context.zip"

# (file, name, object, admitted?)
CASES = [
    # ---- provider-lambda-microvms-governance.yaml
    ("provider", "minimal lambda-microvms Provider", provider(), True),
    ("provider", "an ec2 Provider (policy does not apply)", ec2_provider(), True),
    ("provider", "idle policy of a minute", provider(idlePolicy={"maxIdleSeconds": 60, "autoResume": True}), True),
    ("provider", "idle policy under a minute", provider(idlePolicy={"maxIdleSeconds": 59}), False),
    ("provider", "suspendedSeconds of one", provider(idlePolicy={"maxIdleSeconds": 300, "suspendedSeconds": 1}), True),
    ("provider", "suspendedSeconds of zero", provider(idlePolicy={"maxIdleSeconds": 300, "suspendedSeconds": 0}), False),
    ("provider", "extra tags", provider(extraTags={"cost-centre": "1234"}), True),
    ("provider", "45 extra tags", provider(extraTags={f"t{i}": "x" for i in range(45)}), False),
    ("provider", "an ownership tag", provider(extraTags={"Banlieue-Provider": "x"}), False),
    ("provider", "an aws: tag", provider(extraTags={"aws:x": "x"}), False),
    ("provider", "Name", provider(extraTags={"Name": "x"}), False),
    ("provider", "a comma in a value", provider(extraTags={"k": "a,b"}), False),
    ("provider", "a separate publisher", provider(publisher={"roleArn": PUBLISHER, "stagingBucket": "b-staging", "buildRoleArn": BUILD}), True),
    ("provider", "the publisher as the provider's role", provider(publisher={"roleArn": ROLE, "stagingBucket": "b-staging", "buildRoleArn": BUILD}), False),
    ("provider", "the build role as the publisher's", provider(publisher={"roleArn": PUBLISHER, "stagingBucket": "b-staging", "buildRoleArn": PUBLISHER}), False),
    ("provider", "the build role as the provider's", provider(publisher={"roleArn": PUBLISHER, "stagingBucket": "b-staging", "buildRoleArn": ROLE}), False),
    ("provider", "every MicroVM size", provider(capabilities=sizes("512", "1024", "2048", "4096", "8192")), True),
    ("provider", "a size that is not a baseline", provider(capabilities=sizes("1024", "768")), False),
    ("provider", "an instance type as a size", provider(capabilities=sizes("m7i.large")), False),
    ("provider", "a per-zone size", provider(capabilities=sizes("1024", per_zone=True)), False),
    ("provider", "a network class with a connector", provider(capabilities={"networkClasses": [{"name": "isolated", "target": {"networkConnectorArn": CONNECTOR}}]}), True),
    ("provider", "a network class with a subnet", provider(capabilities={"networkClasses": [{"name": "isolated", "target": {"subnetId": "subnet-0123456789abcdef0"}}]}), False),
    ("provider", "a network class with no target", provider(capabilities={"networkClasses": [{"name": "isolated"}]}), False),
    ("provider", "a connector that is not an ARN", provider(capabilities={"networkClasses": [{"name": "isolated", "target": {"networkConnectorArn": "egress-1"}}]}), False),
    # ---- lambdamicrovmmachine-spec.yaml
    ("machine", "minimal machine", machine(), True),
    ("machine", "minimal template", machine(template=True), True),
    ("machine", "a 4096-character payload", machine(runHookPayload="x" * 4096), True),
    ("machine", "a 4097-character payload", machine(runHookPayload="x" * 4097), False),
    ("machine", "a 4097-character payload in a template", machine(template=True, runHookPayload="x" * 4097), False),
    ("machine", "4096 multi-byte characters", machine(runHookPayload="é" * 4096), True),
    ("machine", "one second", machine(maximumDurationSeconds=1), True),
    ("machine", "eight hours", machine(maximumDurationSeconds=28800), True),
    ("machine", "zero seconds", machine(maximumDurationSeconds=0), False),
    ("machine", "over eight hours", machine(maximumDurationSeconds=28801), False),
    ("machine", "a size that is not a baseline", machine(size=768), False),
    ("machine", "a size that is not a baseline in a template", machine(template=True, size=16384), False),
    ("machine", "Suspended", machine(desiredPowerState="Suspended"), True),
    ("machine", "PoweredOff", machine(desiredPowerState="PoweredOff"), False),
    ("machine", "one default route", machine(egressNetworkConnectors=[connector(True), connector()]), True),
    ("machine", "two default routes", machine(egressNetworkConnectors=[connector(True), connector(True)]), False),
    # ---- vmimage-lambda-microvms.yaml
    ("vmimage", "a vsphere image (policy does not apply)", vmimage(source("Template", "ubuntu", cls="vsphere"), trustedBoot={"secretRef": {"name": "k"}}), True),
    ("vmimage", "a build context by OCI digest", vmimage(build_context(OCI)), True),
    ("vmimage", "a build context by URL with a checksum", vmimage(build_context(URL, checksum=DIGEST)), True),
    ("vmimage", "a build context by tag", vmimage(build_context("registry.internal:5000/sandbox/context:v1")), False),
    ("vmimage", "a build context with a short digest", vmimage(build_context("registry.internal:5000/sandbox/context@sha256:abc")), False),
    ("vmimage", "a build context by URL without a checksum", vmimage(build_context(URL)), False),
    ("vmimage", "a build context by URL with a sha1 checksum", vmimage(build_context(URL, checksum="sha1:" + "0" * 40)), False),
    ("vmimage", "a build context by plain http", vmimage(build_context("http://artifacts.example.com/c.zip", checksum=DIGEST)), False),
    ("vmimage", "a build context with a scheme and a digest", vmimage(build_context(f"oci://registry.internal/c@{DIGEST}")), False),
    ("vmimage", "a build context with importFrom", vmimage(build_context(OCI, import_from=f"quay.io/x/y@{DIGEST}")), False),
    ("vmimage", "a build context on another class is still pinned", vmimage(build_context("quay.io/x/y:latest", cls="vsphere")), False),
    ("vmimage", "a Template by ARN", vmimage(source("Template", IMAGE)), True),
    ("vmimage", "a Template by AMI", vmimage(source("Template", "ami-0123456789abcdef0")), False),
    ("vmimage", "a Template by slash-form ARN", vmimage(source("Template", IMAGE.replace("microvm-image:", "microvm-image/"))), False),
    ("vmimage", "a Url source", vmimage(source("Url", "unused")), False),
    ("vmimage", "an OciArtifact source", vmimage(source("OciArtifact", OCI)), False),
    ("vmimage", "beside a firecracker source", vmimage(build_context(OCI), source("OciArtifact", OCI, cls="firecracker")), True),
    ("vmimage", "with trustedBoot", vmimage(build_context(OCI), trustedBoot={"secretRef": {"name": "k"}}), False),
    ("vmimage", "with firstBootSealing", vmimage(build_context(OCI), firstBootSealing={"partitions": ["COS_PERSISTENT"]}), False),
]

FILES = {
    "provider": ("provider-lambda-microvms-governance.yaml", ["providers"], "banlieue.io"),
    "machine": ("lambdamicrovmmachine-spec.yaml",
                ["lambdamicrovmmachines", "lambdamicrovmmachinetemplates"],
                "infrastructure.banlieue.io"),
    "vmimage": ("vmimage-lambda-microvms.yaml", ["vmimages"], "banlieue.io"),
}


def evaluate(expr, activation):
    env = celpy.Environment()
    return env.program(env.compile(expr)).evaluate(activation)


def admitted(policy, obj):
    if policy is None:
        return True
    try:
        activation = {"object": celpy.json_to_cel(obj)}
        for mc in policy["spec"].get("matchConditions", []):
            if not bool(evaluate(mc["expression"], activation)):
                return True  # policy does not apply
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


def structural(path, resources, group):
    with open(path) as f:
        docs = list(yaml.safe_load_all(f))
    pol = [d for d in docs if d["kind"] == "ValidatingAdmissionPolicy"]
    bind = [d for d in docs if d["kind"] == "ValidatingAdmissionPolicyBinding"]
    assert len(pol) == 1 and len(bind) == 1, f"{path}: one policy, one binding"
    assert bind[0]["spec"]["policyName"] == pol[0]["metadata"]["name"], path
    assert bind[0]["spec"]["validationActions"] == ["Deny"], path
    assert pol[0]["spec"]["failurePolicy"] == "Fail", path
    rule = pol[0]["spec"]["matchConstraints"]["resourceRules"][0]
    assert rule["apiGroups"] == [group], path
    assert rule["resources"] == resources, path
    assert rule["operations"] == ["CREATE", "UPDATE"], path
    return pol[0]


def main():
    no_policy = "--no-policy" in sys.argv
    policies = {}
    for key, (name, resources, group) in FILES.items():
        policy = structural(os.path.join(ADMISSION, name), resources, group)
        policies[key] = None if no_policy else policy
    bad = 0
    for key, name, obj, want in CASES:
        got = admitted(policies[key], obj)
        ok = got == want
        bad += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {'admit ' if want else 'reject'} [{key}] {name}")
    print(f"{len(CASES) - bad}/{len(CASES)} passed" + (" (no policy)" if no_policy else ""))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
