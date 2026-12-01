#!/usr/bin/env python3
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
"""Evaluate deploy/admission/azurevirtualmachine-custom-data.yaml offline.

Takes the validations out of the policy and runs them, as CEL, over
hand-written AzureVirtualMachine and AzureVirtualMachineTemplate fixtures
(ADR-0164 Decision 5). CEL is evaluated by cel-python, not by an API server,
so this proves the expressions, not the wiring; the wiring (binding,
matchConstraints) is checked structurally below.

ARM refuses osProfile.customData longer than 87,380 base64 characters, which
is 65,535 bytes before encoding; spec.userData is the text before encoding,
so the policy counts its UTF-8 bytes, not its characters.

SCOPE. A VirtualMachine's userData is not checked here: it may be a
configMapRef or secretRef, its placeholders are substituted later, and its
backend is chosen by scheduling. The controller sizes it once resolved
(AzureVirtualMachineSpec::validate).

    pip install cel-python pyyaml        (make azure-custom-data-policy-test)
    python3 scripts/test-azurevirtualmachine-custom-data-policy.py [--no-policy]

--no-policy evaluates with no policy at all (everything is admitted): the
RED run, which must fail every "rejected" case.
"""
import os
import sys

import celpy
import yaml

POLICY = os.path.join(os.path.dirname(__file__), "..", "deploy/admission/azurevirtualmachine-custom-data.yaml")

LIMIT = 65_535
# Two bytes in UTF-8, one character.
TWO_BYTE = "é"


def spec(user_data=None):
    s = {
        "providerRef": {"name": "azure-east"},
        "zone": "1",
        "size": "Standard_D2s_v5",
        "imageVersionId": "/subscriptions/00000000-0000-0000-0000-000000000000/resourceGroups/img/providers/Microsoft.Compute/galleries/g/images/i/versions/1.0.0",
        "osDiskSizeGiB": 30,
        "osDiskSku": "StandardSSD_LRS",
        "subnetId": "/subscriptions/00000000-0000-0000-0000-000000000000/resourceGroups/net/providers/Microsoft.Network/virtualNetworks/v/subnets/s",
    }
    if user_data is not None:
        s["userData"] = user_data
    return s


def machine(user_data=None):
    return {"kind": "AzureVirtualMachine", "spec": spec(user_data)}


def template(user_data=None):
    return {"kind": "AzureVirtualMachineTemplate", "spec": {"template": {"spec": spec(user_data)}}}


# (name, object, admitted?)
CASES = [
    ("a machine without userData", machine(), True),
    ("a machine with an empty userData", machine(""), True),
    ("a machine with a small cloud-config", machine("#cloud-config\n"), True),
    ("a machine at exactly 65,535 bytes", machine("x" * LIMIT), True),
    ("a machine at 65,536 bytes", machine("x" * (LIMIT + 1)), False),
    ("a machine at 64 MiB-ish", machine("x" * (LIMIT * 4)), False),
    ("multi-byte: 32,767 two-byte characters (65,534 bytes)", machine(TWO_BYTE * (LIMIT // 2)), True),
    ("multi-byte: 32,768 two-byte characters (65,536 bytes, fewer characters than the limit)",
     machine(TWO_BYTE * (LIMIT // 2 + 1)), False),
    ("a template without userData", template(), True),
    ("a template at exactly 65,535 bytes", template("x" * LIMIT), True),
    ("a template at 65,536 bytes", template("x" * (LIMIT + 1)), False),
    ("a template with multi-byte userData over the limit", template(TWO_BYTE * (LIMIT // 2 + 1)), False),
]


def evaluate(expr, obj):
    env = celpy.Environment()
    return env.program(env.compile(expr)).evaluate({"object": celpy.json_to_cel(obj)})


def admitted(policy, obj):
    if policy is None:
        return True
    for mc in policy["spec"].get("matchConditions", []):
        if not bool(evaluate(mc["expression"], obj)):
            return True  # policy does not apply
    return all(bool(evaluate(v["expression"], obj)) for v in policy["spec"]["validations"])


def structural(docs):
    pol = [d for d in docs if d["kind"] == "ValidatingAdmissionPolicy"]
    bind = [d for d in docs if d["kind"] == "ValidatingAdmissionPolicyBinding"]
    assert len(pol) == 1 and len(bind) == 1, "one policy, one binding"
    assert bind[0]["spec"]["policyName"] == pol[0]["metadata"]["name"]
    assert bind[0]["spec"]["validationActions"] == ["Deny"]
    assert pol[0]["spec"]["failurePolicy"] == "Fail"
    rule = pol[0]["spec"]["matchConstraints"]["resourceRules"][0]
    assert rule["apiGroups"] == ["infrastructure.banlieue.io"]
    assert sorted(rule["resources"]) == ["azurevirtualmachines", "azurevirtualmachinetemplates"]
    assert rule["operations"] == ["CREATE", "UPDATE"]
    for v in pol[0]["spec"]["validations"]:
        assert str(LIMIT) in v["expression"], "the limit is 65535 bytes"
        assert "bytes(" in v["expression"], "counted in bytes, not characters"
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
