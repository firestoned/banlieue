# Every VM Is Created in Canada, Never the US

> **Never create a VM in a US region. Every VM this project's work creates
> runs in a Canadian region.** No exception for a quick test, a cheaper
> price, a missing quota or a size that only a US region offers.

## The rule

Anything that starts a guest in a public cloud, whether by hand, from a live
or e2e test, from a script or through a banlieue `Provider`, uses a Canadian
region:

| Cloud | Use | Never |
| --- | --- | --- |
| AWS (EC2, Lambda MicroVMs) | `ca-central-1`, `ca-west-1` | `us-east-1`, `us-east-2`, `us-west-1`, `us-west-2`, any `us-*` or `us-gov-*` |
| Azure | `canadacentral`, `canadaeast` | `eastus`, `eastus2`, `westus*`, `centralus`, any other US location |

This covers what a test makes on the way to a VM too: an image-build VM, an
imported or copied AMI, a gallery image version and its replicas, a staging
bucket or storage account. They go in the same Canadian region as the VM.

## When Canada cannot do it

If a service, VM size, quota or feature is not offered in a Canadian region,
**stop and ask**. Do not fall back to a US region, and do not create the VM
there "just to check". Record what is missing in the run log, with the region
and the error, and leave the choice to the maintainer.

## What this does not cover

- **Offline data.** Unit-test fixtures, recorded API responses and signing
  test vectors (the SigV4 suite is published with `us-east-1` in it) create
  nothing, so they may keep a US region. New fixtures prefer a Canadian one.
- **Admission tests** that need "another region" to prove a refusal may name
  a US region as that other region, since nothing is created.
- **banlieue's behaviour for its users.** This rule is about the VMs our own
  work creates. banlieue itself does not refuse a user's US region.

## Docs and copy-paste commands

A command someone is likely to paste (a live-test recipe in a doc comment, a
`Provider` in `docs/src/`, an example) names a Canadian region, so following
the docs never creates a US VM.

## Checks before finishing

```sh
rg -n --glob '!target/**' -i '\b(eastus2?|westus[23]?|centralus|us-(east|west)-[12])\b' \
  crates/*/tests/live_*.rs crates/*/tests/e2e_*.rs scripts Makefile docs/src examples deploy
```

Any hit is an offline fixture or an admission "other region" case, or it
changes to a Canadian region.
