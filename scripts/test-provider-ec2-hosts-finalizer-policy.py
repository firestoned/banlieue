#!/usr/bin/env python3
# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
"""Evaluate deploy/admission/provider-ec2-hosts-finalizer.yaml offline.

The EC2 provider holds the finalizer banlieue.io/ec2-hosts on its own Provider
while it holds a Mac Dedicated Host (ADR-0196 Decision 4), so its ClusterRole,
bound cluster-wide, grants `patch` on providers. The policy confines a
provider ServiceAccount's Provider updates to adding or removing that one
finalizer: spec, labels, annotations, ownerReferences and every other
finalizer must stay as they were.

Takes the matchConditions and validations out of the policy and runs them, as
CEL, over hand-written updates. CEL is evaluated by cel-python, not by an API
server, so this proves the expressions, not the wiring; the wiring (the main
resource, UPDATE, the binding) is checked structurally below and by
crates/banlieue-operator/tests/admission_policies.rs.

The fixtures are HAND-WRITTEN OBJECTS with placeholder values.

    pip install cel-python pyyaml        (make ec2-hosts-finalizer-policy-test)
    python3 scripts/test-provider-ec2-hosts-finalizer-policy.py [--no-policy]

--no-policy evaluates with no policy at all (everything is admitted): the RED
run, which must fail every "rejected" case.
"""
import os
import sys

import celpy
import yaml

POLICY = os.path.join(os.path.dirname(__file__), "..",
                      "deploy/admission/provider-ec2-hosts-finalizer.yaml")

HOSTS = "banlieue.io/ec2-hosts"
WORKLOAD = "banlieue.io/provider-workload"

PROVIDER_EC2 = "system:serviceaccount:banlieue-system:banlieue-provider-ec2-ec2-cc"
PROVIDER_EC2_STATIC = "system:serviceaccount:banlieue-system:banlieue-provider-ec2"
PROVIDER_EC2_ELSEWHERE = "system:serviceaccount:team-a:banlieue-provider-ec2-mac-fleet"
# workload_name("ec2", "x" * 200): cut to 54 characters, then "-" and an FNV hash.
PROVIDER_EC2_TRUNCATED = ("system:serviceaccount:banlieue-system:"
                          + ("banlieue-provider-ec2-" + "x" * 200)[:54] + "-0a1b2c3d")
# An ec2 backend under a ProviderClass the install named "aws".
PROVIDER_EC2_OTHER_CLASS = "system:serviceaccount:banlieue-system:banlieue-provider-aws-mac-fleet"
PROVIDER_LIBVIRT = "system:serviceaccount:banlieue-system:banlieue-provider-libvirt-lab"
OPERATOR = "system:serviceaccount:banlieue-system:banlieue-operator"
CONTROLLER = "system:serviceaccount:banlieue-system:banlieue-controller"
LOOKALIKE = "system:serviceaccount:banlieue-system:x-banlieue-provider-ec2"
ADMIN = "kubernetes-admin"


def provider(finalizers=(WORKLOAD,), max_hosts=2, labels=None, annotations=None,
             deleting=False, owners=None,
             role_arn="arn:aws:iam::000000000000:role/banlieue-provider"):
    meta = {"name": "mac-fleet", "namespace": "banlieue-system"}
    if finalizers is not None:
        meta["finalizers"] = list(finalizers)
    if labels is not None:
        meta["labels"] = labels
    if annotations is not None:
        meta["annotations"] = annotations
    if owners is not None:
        meta["ownerReferences"] = owners
    if deleting:
        meta["deletionTimestamp"] = "2026-12-20T00:00:00Z"
    return {
        "apiVersion": "banlieue.io/v1alpha1",
        "kind": "Provider",
        "metadata": meta,
        "spec": {
            "providerClassRef": {"name": "ec2"},
            "connection": {"ec2": {"region": "ca-central-1", "roleArn": role_arn}},
            "failureDomains": [{"name": "ca-central-1a", "maxHosts": max_hosts}],
        },
        "status": {"conditions": [{"type": "Ready", "status": "True"}]},
    }


OWNER = [{"apiVersion": "v1", "kind": "ConfigMap", "name": "x", "uid": "00000000-0000-0000-0000-000000000000"}]

# (name, user, old, new, admitted?)
CASES = [
    ("the EC2 provider adds the finalizer", PROVIDER_EC2, provider(), provider((WORKLOAD, HOSTS)), True),
    ("the EC2 provider adds it to a Provider with no finalizers", PROVIDER_EC2, provider(None), provider((HOSTS,)), True),
    ("the EC2 provider adds it ahead of the operator's", PROVIDER_EC2, provider(), provider((HOSTS, WORKLOAD)), True),
    ("the EC2 provider removes the finalizer", PROVIDER_EC2, provider((WORKLOAD, HOSTS)), provider((WORKLOAD,)), True),
    ("the EC2 provider removes the last finalizer", PROVIDER_EC2, provider((HOSTS,)), provider(None), True),
    ("the EC2 provider removes it while the Provider is deleting", PROVIDER_EC2,
     provider((WORKLOAD, HOSTS), deleting=True), provider((WORKLOAD,), deleting=True), True),
    ("the statically installed EC2 provider adds it", PROVIDER_EC2_STATIC, provider(), provider((WORKLOAD, HOSTS)), True),
    ("an EC2 provider in another namespace adds it", PROVIDER_EC2_ELSEWHERE, provider(), provider((WORKLOAD, HOSTS)), True),
    ("a truncated EC2 provider name adds it", PROVIDER_EC2_TRUNCATED, provider(), provider((WORKLOAD, HOSTS)), True),
    ("the EC2 provider changes nothing", PROVIDER_EC2, provider(labels={"a": "b"}), provider(labels={"a": "b"}), True),
    ("the operator changes spec (not matched)", OPERATOR, provider(), provider(max_hosts=9), True),
    ("the operator removes its own finalizer (not matched)", OPERATOR, provider(), provider(None), True),
    ("the controller changes a label (not matched)", CONTROLLER, provider(), provider(labels={"x": "y"}), True),
    ("a cluster admin changes spec (not matched)", ADMIN, provider(), provider(max_hosts=9), True),
    ("a lookalike ServiceAccount changes spec (not matched)", LOOKALIKE, provider(), provider(max_hosts=9), True),
    ("the EC2 provider changes maxHosts", PROVIDER_EC2, provider(), provider(max_hosts=9), False),
    ("the EC2 provider changes the role ARN", PROVIDER_EC2, provider(),
     provider(role_arn="arn:aws:iam::111111111111:role/other"), False),
    ("the EC2 provider adds a label", PROVIDER_EC2, provider(), provider(labels={"x": "y"}), False),
    ("the EC2 provider changes a label", PROVIDER_EC2, provider(labels={"x": "y"}), provider(labels={"x": "z"}), False),
    ("the EC2 provider removes the labels", PROVIDER_EC2, provider(labels={"x": "y"}), provider(), False),
    ("the EC2 provider adds an annotation", PROVIDER_EC2, provider(),
     provider(annotations={"banlieue.io/allow-insecure-skip-tls-verify": "true"}), False),
    ("the EC2 provider adds an ownerReference", PROVIDER_EC2, provider(), provider(owners=OWNER), False),
    ("the EC2 provider adds another finalizer", PROVIDER_EC2, provider(), provider((WORKLOAD, "example.com/other")), False),
    ("the EC2 provider removes the operator's finalizer", PROVIDER_EC2, provider(), provider(None), False),
    ("the EC2 provider swaps the operator's finalizer for its own", PROVIDER_EC2, provider(), provider((HOSTS,)), False),
    ("the EC2 provider removes the operator's finalizer while deleting", PROVIDER_EC2,
     provider((WORKLOAD, HOSTS), deleting=True), provider((HOSTS,), deleting=True), False),
    ("the EC2 provider adds the finalizer and changes spec", PROVIDER_EC2, provider(), provider((WORKLOAD, HOSTS), max_hosts=9), False),
    ("the EC2 provider removes the finalizer and changes a label", PROVIDER_EC2,
     provider((WORKLOAD, HOSTS)), provider((WORKLOAD,), labels={"x": "y"}), False),
    ("the static EC2 provider changes spec", PROVIDER_EC2_STATIC, provider(), provider(max_hosts=9), False),
    ("an EC2 provider in another namespace changes spec", PROVIDER_EC2_ELSEWHERE, provider(), provider(max_hosts=9), False),
    ("a truncated EC2 provider name changes spec", PROVIDER_EC2_TRUNCATED, provider(), provider(max_hosts=9), False),
    ("an ec2 backend under another class name changes spec", PROVIDER_EC2_OTHER_CLASS, provider(), provider(max_hosts=9), False),
    ("a libvirt provider changes spec (matched; it has no write on providers anyway)", PROVIDER_LIBVIRT,
     provider(), provider(max_hosts=9), False),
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
    assert rules[0]["resources"] == ["providers"], "the main resource, where metadata.finalizers is patched"
    assert rules[0]["operations"] == ["UPDATE"], "a finalizer is added or removed by an update or patch"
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
