<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# Upgrading from 0.7.9 to 0.8.0

This guide takes a running banlieue from **v0.7.9** to **v0.8.0**. The
minor version moves because the `lambda-microvms` provider class is now
first-class: its API is stable within `v1alpha1`. Nothing in a running
cluster has to change. The upgrade is an image bump, plus a rebuild of
guest images for sites that run EC2 Nitro Enclaves or libvirt guests that
publish their TPM endorsement key. Coming from an earlier 0.7 release,
follow [Upgrading from 0.6.1 to 0.7.0](upgrading-to-0.7.md) and its patch
sections up to 0.7.9 first.

## At a glance

- **No stored object needs editing.** The API groups stay at `v1alpha1`,
  and the CRDs are the same as v0.7.9's, descriptions included: re-applying
  `crds.yaml` is optional.
- **No RBAC or admission policy change.**
- **Nothing to change on Cloud Hypervisor hosts** other than the provider
  binary. The host units are unchanged and the Cloud Hypervisor VMM pin
  stays at v55.0.
- **Bump the images** to `v0.8.0`: controller, operator, image builder and
  each `ProviderClass`. The operator rolls the providers. No guest is
  restarted.

## Behaviour changes

### Lambda MicroVMs is first-class

The `lambda-microvms` provider class is no longer alpha. Nothing changes
in a running cluster, and no step is required. What changes is the
promise: its fields stay within `v1alpha1`, and a field of the class,
`kmsKeyArn` included, is deprecated, and said so in the release notes and
in the upgrading guide, before a later release removes or retypes it. The
[guide](../providers/lambda-microvms.md) lists its known limitations: OCI
build contexts are refused, and the quota, capacity and throttling
refusals are verified against a test double only. A customer managed KMS
key (`kmsKeyArn`) has now been run live under the shipped IAM documents.

The `azure` class stays alpha.

### EC2 Mac hosts: a refused launch no longer buys a second host

Only for sites that set `maxHosts` above 0. Up to 0.7.9, a new Mac host
that refused a launch could be replaced by a second one, which AWS bills
for at least 24 hours, when `maxHosts` allowed it. v0.8.0 keeps the first
host and tries again. On v0.7.9, `maxHosts: 1` rules it out. No step is
required. The EC2 guide has a new
[macOS section](../providers/ec2.md#11-macos-on-ec2-mac-instances).

### EC2 Nitro Enclaves: `EnclaveRunning` comes back after a power cycle

Powering a machine off removes `EnclaveRunning`; powering it on starts the
enclave again. In v0.7.9 the enclave ran after the restart, but the
condition never came back: EC2's console keeps nothing from the first
seconds of a restarted instance, and the guest reported the enclave only
once. v0.8.0 guests repeat the report for five minutes after each boot, so
the condition returns within about five minutes.

**Rebuild the guest and enclave images with v0.8.0** to get this. Images
built with v0.7.9 or earlier keep working and still report the enclave on
a machine's first boot; only the report after a power cycle is missing
([what the machine reports](../providers/ec2.md#what-the-machine-reports)).

### Image builds request the memory they use

The pre-lay Job requests 4608 MiB of memory (the 4 GiB VM it boots, and
QEMU), the EC2 publish Job 512 MiB and the Azure publish Job 640 MiB. In
v0.7.9 no build Job requested memory, so several pre-lay builds could be
placed on one small node and run it out of memory. A build that does not
fit now waits `Pending`, with its image `Prelaying`, until a node has
room; `kubectl describe pod` says `Insufficient memory` when no node is
large enough
([image builds](using-banlieue-imagebuilder.md)). There are no limits, and
no step is required unless every node has less than about 4.5 GiB free for
a build.

### EC2 image publishing survives a slow uplink

A 64 MiB part of an AMI upload now gets 300 s per attempt, and is sent
again after a transport error, a throttle, a server error or S3's
`RequestTimeout`. In v0.7.9 a part had 60 s and no retry, so two uploads
sharing an uplink could fail the publish Job with `PublishFailed`. No
action.

### libvirt: both TPM endorsement key certificates are published

swtpm gives a guest two endorsement key certificates: RSA-2048 and ECC
P-384. The provider now publishes every certificate the guest exports (at
most two), RSA first, so a `LibvirtMachine`'s
`status.tpmEndorsementCertificates` carries two entries instead of one.
To publish the P-384 one, the guest has to export it: update the
cloud-config you took from
`examples/21-cloud-config-guest-ek-certificate.yaml`, which now writes both
certificates to `/run/banlieue/ek.pem` and renames the file into place in
one step. A guest on the old cloud-config keeps publishing its RSA
certificate alone. Anything that reads the list by position keeps finding
the RSA certificate at index 0.

### Dependencies

The Cloud Hypervisor provider takes zbus 6.12.0, the fix for
RUSTSEC-2026-0740 (a peer on the D-Bus system bus could cut the provider
off from systemd or exhaust its memory). It takes effect when the host's
provider binary is upgraded.

## Order of operations

```sh
export BANLIEUE_VERSION=v0.8.0
git clone --branch "$BANLIEUE_VERSION" --depth 1 https://github.com/firestoned/banlieue
cd banlieue
DIGEST=$(crane digest ghcr.io/firestoned/banlieue:"$BANLIEUE_VERSION")
```

CRDs, RBAC and admission policies are unchanged, so the order is the
platform Deployments, the in-cluster providers, then the Cloud Hypervisor
hosts.

1. **Controller, operator and image builder.** With
   `banlieue bootstrap operator`, run the v0.8.0 binary with the flags you
   installed with, after reviewing the diff. From the manifests, set the
   image of `deploy/controller/`, `deploy/operator/` and
   `deploy/imagebuilder/` to `ghcr.io/firestoned/banlieue:v0.8.0@$DIGEST`,
   and make sure the image builder's `--push-image` names the same image.
   Pass the guest helper digests from the release assets, as in
   [the 0.7.0 guide](upgrading-to-0.7.md#3-controller-operator-and-image-builder).
2. **In-cluster providers.** The seeded `ProviderClass`es move to v0.8.0
   with `bootstrap operator`. If you manage your classes, set
   `spec.image.tag: v0.8.0` on each, as in
   `examples/10-providerclass-vsphere.yaml`.
3. **Cloud Hypervisor hosts.** Upgrade each host's provider as in
   [the 0.6.0 guide](upgrading-to-0.6.md#5-cloud-hypervisor-hosts), with
   `BANLIEUE_VERSION=v0.8.0`. On a RHEL 8 host, use the
   `banlieue-linux-amd64-el8` asset.
4. **Guest images**, where they apply: rebuild EC2 guest and enclave images
   for machines that run Nitro Enclaves, and update the libvirt
   endorsement key cloud-config, as described above.

### Rolling back

Roll back the Deployments, the `ProviderClass` tags and the host provider
binaries to v0.7.9. No stored object changed, so nothing else is needed.
Guest images rebuilt with v0.8.0 keep working under a v0.7.9 provider, and
a libvirt member that published two endorsement key certificates keeps
them in its status.

## For developers

`banlieue-api` 0.8.0 has the same types as 0.7.9; nothing was added,
removed or retyped. Take it by git tag,
`banlieue-api = { git = "https://github.com/firestoned/banlieue", tag = "v0.8.0" }`
([Rust API crate](../developer/rust-api-crate.md)): banlieue no longer
publishes to crates.io. The `banlieue-api` 0.8.0 already there was built
from the first cut of this release, with the same types, and is the last
version on crates.io. A consumer already on `=0.8.0` from crates.io can stay
there until it needs a later release.
