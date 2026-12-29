#!/usr/bin/env python3
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
"""Evaluate deploy/admission/vmimage-enclave-measurements.yaml offline.

A VMImage's status.enclaveMeasurements are the PCRs of the Nitro Enclave image
file its build carries (ADR-0187 Decision 4); a consumer writes KMS key
policies from them. Every provider can write vmimages/status, so the policy
lets only the image builder's ServiceAccount set, change or clear them.

Takes the matchConditions and validations out of the policy and runs them, as
CEL, over hand-written status writes. CEL is evaluated by cel-python, not by an
API server, so this proves the expressions, not the wiring; the wiring (the
status subresource, UPDATE, the binding) is checked structurally below and by
crates/banlieue-operator/tests/admission_policies.rs.

The fixtures are HAND-WRITTEN OBJECTS with placeholder digests.

    pip install cel-python pyyaml        (make enclave-measurements-policy-test)
    python3 scripts/test-vmimage-enclave-measurements-policy.py [--no-policy]

--no-policy evaluates with no policy at all (everything is admitted): the RED
run, which must fail every "rejected" case.
"""
import os
import sys

import celpy
import yaml

POLICY = os.path.join(os.path.dirname(__file__), "..",
                      "deploy/admission/vmimage-enclave-measurements.yaml")

EIF = "ghcr.io/firestoned/enclave-demo@sha256:" + "0" * 64
EIF_NEXT = "ghcr.io/firestoned/enclave-demo@sha256:" + "1" * 64

IMAGEBUILDER = "system:serviceaccount:banlieue-system:banlieue-imagebuilder"
IMAGEBUILDER_ELSEWHERE = "system:serviceaccount:platform:banlieue-imagebuilder"
CONTROLLER = "system:serviceaccount:banlieue-system:banlieue-controller"
OPERATOR = "system:serviceaccount:banlieue-system:banlieue-operator"
PROVIDER_EC2 = "system:serviceaccount:banlieue-system:banlieue-provider-ec2-ec2-cc"
PROVIDER_LIBVIRT = "system:serviceaccount:banlieue-system:banlieue-provider-libvirt-lab"
PUBLISHER = "system:serviceaccount:banlieue-imagebuild:banlieue-ec2-publisher"
LOOKALIKE = "system:serviceaccount:banlieue-system:banlieue-imagebuilder-x"
PREFIXED = "system:serviceaccount:banlieue-system:x-banlieue-imagebuilder"
ADMIN = "kubernetes-admin"


def measured(image=EIF, pcr0="a", pcr8=None, eif="0"):
    m = {"image": image, "pcr0": pcr0 * 96, "pcr1": "b" * 96, "pcr2": "c" * 96,
         "eifSha256": eif * 64}
    if pcr8 is not None:
        m["pcr8"] = pcr8 * 96
    return m


def vmimage(measurements=None, rows=0, status=True):
    obj = {"spec": {"enclaveImage": EIF}}
    if not status:
        return obj
    st = {"perProvider": [{"providerName": f"p{i}", "ready": True} for i in range(rows)]}
    if measurements is not None:
        st["enclaveMeasurements"] = measurements
    obj["status"] = st
    return obj


# (name, user, old, new, admitted?)
CASES = [
    ("the image builder records the measurements", IMAGEBUILDER, vmimage(), vmimage(measured()), True),
    ("the image builder records them on an image with no status yet", IMAGEBUILDER, vmimage(status=False), vmimage(measured()), True),
    ("the image builder installed elsewhere records them", IMAGEBUILDER_ELSEWHERE, vmimage(), vmimage(measured()), True),
    ("the image builder replaces them (a new EIF)", IMAGEBUILDER, vmimage(measured()), vmimage(measured(EIF_NEXT, "d")), True),
    ("the image builder clears them", IMAGEBUILDER, vmimage(measured()), vmimage(), True),
    ("the image builder records a new eifSha256", IMAGEBUILDER, vmimage(measured()), vmimage(measured(eif="1")), True),
    ("a provider writes its row and leaves them", PROVIDER_EC2, vmimage(measured()), vmimage(measured(), rows=1), True),
    ("a provider writes its row on an image with none", PROVIDER_LIBVIRT, vmimage(), vmimage(rows=1), True),
    ("the controller writes status with no status before", CONTROLLER, vmimage(status=False), vmimage(rows=1), True),
    ("the controller writes conditions and leaves them", CONTROLLER, vmimage(measured(pcr8="e")), vmimage(measured(pcr8="e"), rows=2), True),
    ("a provider sets them", PROVIDER_EC2, vmimage(), vmimage(measured()), False),
    ("a provider sets them on an image with no status yet", PROVIDER_EC2, vmimage(status=False), vmimage(measured()), False),
    ("a provider changes PCR0", PROVIDER_LIBVIRT, vmimage(measured()), vmimage(measured(pcr0="f")), False),
    ("a provider adds PCR8", PROVIDER_EC2, vmimage(measured()), vmimage(measured(pcr8="e")), False),
    ("a provider points them at another EIF", PROVIDER_EC2, vmimage(measured()), vmimage(measured(EIF_NEXT)), False),
    ("a provider changes only eifSha256", PROVIDER_EC2, vmimage(measured()), vmimage(measured(eif="1")), False),
    ("the controller changes only eifSha256", CONTROLLER, vmimage(measured()), vmimage(measured(eif="1")), False),
    ("a provider clears them", PROVIDER_EC2, vmimage(measured()), vmimage(), False),
    ("the controller sets them", CONTROLLER, vmimage(), vmimage(measured()), False),
    ("the operator sets them", OPERATOR, vmimage(), vmimage(measured()), False),
    ("a publisher Job sets them", PUBLISHER, vmimage(), vmimage(measured()), False),
    ("a lookalike ServiceAccount name sets them", LOOKALIKE, vmimage(), vmimage(measured()), False),
    ("a prefixed ServiceAccount name sets them", PREFIXED, vmimage(), vmimage(measured()), False),
    ("a cluster admin sets them", ADMIN, vmimage(), vmimage(measured()), False),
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
    assert rules[0]["apiGroups"] == ["banlieue.io"]
    assert rules[0]["resources"] == ["vmimages/status"], "the status subresource, where the measurements are written"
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
