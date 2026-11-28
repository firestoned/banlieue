#!/usr/bin/env python3
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
"""Evaluate deploy/admission/ec2machine-attestation-keys.yaml offline.

An EC2Machine's status.tpmEndorsementPublicKeys are the NitroTPM EK public
keys a verifier trusts as the machine's anchor (ADR-0167 Decision 1). NitroTPM
has no EK certificate, so no CA bounds what a status writer puts there: the
policy lets only an EC2 provider identity set, change or clear them.

Takes the matchConditions and validations out of the policy and runs them, as
CEL, over hand-written status writes. CEL is evaluated by cel-python, not by an
API server, so this proves the expressions, not the wiring; the wiring (the
status subresource, UPDATE, the binding) is checked structurally below and by
crates/banlieue-operator/tests/admission_policies.rs.

The fixtures are HAND-WRITTEN OBJECTS with placeholder keys.

    pip install cel-python pyyaml        (make ec2-attestation-keys-policy-test)
    python3 scripts/test-ec2machine-attestation-keys-policy.py [--no-policy]

--no-policy evaluates with no policy at all (everything is admitted): the RED
run, which must fail every "rejected" case.
"""
import os
import sys

import celpy
import yaml

POLICY = os.path.join(os.path.dirname(__file__), "..",
                      "deploy/admission/ec2machine-attestation-keys.yaml")

KEY_A = "-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----\n"
KEY_B = "-----BEGIN PUBLIC KEY-----\nBBBB\n-----END PUBLIC KEY-----\n"

PROVIDER = "system:serviceaccount:banlieue-system:banlieue-provider-ec2-ec2-cc"
PROVIDER_TRUNCATED = "system:serviceaccount:tenants:banlieue-provider-ec2-a-very-long-provider-na-1a2b3c4d"
PROVIDER_STATIC = "system:serviceaccount:banlieue-system:banlieue-provider-ec2"
CONTROLLER = "system:serviceaccount:banlieue-system:banlieue-controller"
OPERATOR = "system:serviceaccount:banlieue-system:banlieue-operator"
CAPI = "system:serviceaccount:capi-system:capi-manager"
AZURE = "system:serviceaccount:banlieue-system:banlieue-provider-azure-az-cc"
LOOKALIKE = "system:serviceaccount:banlieue-system:banlieue-provider-ec2x"
ADMIN = "kubernetes-admin"


def machine(keys=None, ready=False):
    status = {"ready": ready}
    if keys is not None:
        status["tpmEndorsementPublicKeys"] = keys
    return {"spec": {"instanceType": "t3.small"}, "status": status}


# (name, user, old, new, admitted?)
CASES = [
    ("the provider records the keys", PROVIDER, machine(), machine([KEY_A, KEY_B]), True),
    ("a truncated per-Provider name records them", PROVIDER_TRUNCATED, machine(), machine([KEY_A]), True),
    ("a static install records them", PROVIDER_STATIC, machine(), machine([KEY_A]), True),
    ("the provider replaces them (a new instance)", PROVIDER, machine([KEY_A]), machine([KEY_B]), True),
    ("the provider clears them", PROVIDER, machine([KEY_A]), machine(), True),
    ("the controller writes other status", CONTROLLER, machine([KEY_A]), machine([KEY_A], ready=True), True),
    ("the controller writes status with no keys anywhere", CONTROLLER, machine(), machine(ready=True), True),
    ("CAPI writes other status", CAPI, machine([KEY_A]), machine([KEY_A], ready=True), True),
    ("an empty list stays empty", CAPI, machine([]), machine([], ready=True), True),
    ("absent and empty are the same", CAPI, machine(), machine([]), True),
    ("the controller sets keys", CONTROLLER, machine(), machine([KEY_A]), False),
    ("the operator sets keys", OPERATOR, machine(), machine([KEY_A]), False),
    ("CAPI's manager replaces a key", CAPI, machine([KEY_A]), machine([KEY_B]), False),
    ("CAPI's manager adds a key", CAPI, machine([KEY_A]), machine([KEY_A, KEY_B]), False),
    ("CAPI's manager clears the keys", CAPI, machine([KEY_A]), machine(), False),
    ("another backend's provider sets keys", AZURE, machine(), machine([KEY_A]), False),
    ("a lookalike ServiceAccount name sets keys", LOOKALIKE, machine(), machine([KEY_A]), False),
    ("a cluster admin sets keys", ADMIN, machine(), machine([KEY_A]), False),
]


def evaluate(expr, activation):
    env = celpy.Environment()
    return env.program(env.compile(expr)).evaluate(activation)


def admitted(policy, user, old, new):
    if policy is None:
        return True
    activation = {
        "object": celpy.json_to_cel(new),
        "oldObject": celpy.json_to_cel(old),
        "request": celpy.json_to_cel({"operation": "UPDATE", "userInfo": {"username": user}}),
    }
    try:
        for mc in policy["spec"].get("matchConditions", []):
            if not bool(evaluate(mc["expression"], activation)):
                return True  # policy does not apply
        return all(bool(evaluate(v["expression"], activation)) for v in policy["spec"]["validations"])
    except Exception:
        return False  # failurePolicy: Fail denies on an evaluation error


def structural(docs):
    pol = [d for d in docs if d["kind"] == "ValidatingAdmissionPolicy"]
    bind = [d for d in docs if d["kind"] == "ValidatingAdmissionPolicyBinding"]
    assert len(pol) == 1 and len(bind) == 1, "one policy, one binding"
    assert bind[0]["spec"]["policyName"] == pol[0]["metadata"]["name"]
    assert bind[0]["spec"]["validationActions"] == ["Deny"]
    assert pol[0]["spec"]["failurePolicy"] == "Fail"
    rules = pol[0]["spec"]["matchConstraints"]["resourceRules"]
    assert len(rules) == 1, "one rule"
    assert rules[0]["apiGroups"] == ["infrastructure.banlieue.io"]
    assert rules[0]["resources"] == ["ec2machines/status"], "the status subresource, where the keys are written"
    assert rules[0]["operations"] == ["UPDATE"], "status is never created; it is updated or patched"
    return pol[0]


def main():
    no_policy = "--no-policy" in sys.argv
    with open(POLICY) as f:
        policy = structural(list(yaml.safe_load_all(f)))
    policy = None if no_policy else policy
    bad = 0
    for name, user, old, new, want in CASES:
        got = admitted(policy, user, old, new)
        ok = got == want
        bad += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {'admit ' if want else 'reject'} {name}")
    print(f"{len(CASES) - bad}/{len(CASES)} passed" + (" (no policy)" if no_policy else ""))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
