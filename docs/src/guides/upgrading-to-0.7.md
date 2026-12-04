<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# Upgrading from 0.6.1 to 0.7.0

This guide takes a running banlieue from **v0.6.1** to **v0.7.0**. The
release adds the EC2 provider, so most of it is new objects. For a cluster
that uses neither Azure nor EC2, it is the usual CRDs, RBAC, admission and
image bump, plus one Cloud Hypervisor host change
([`CAP_NET_RAW`](#cloud-hypervisor-hosts-hear-a-guests-own-arp)). Azure users
should read [the Azure changes](#azure) before upgrading. Coming from 0.6.0,
follow [Upgrading from 0.6.0 to 0.6.1](upgrading-to-0.6.1.md) first. For 0.7.1, see
[0.7.0 to 0.7.1](#070-to-071).

## At a glance

- **No stored object needs editing.** The API groups stay at `v1alpha1`. No
  CRD or enum value was removed or renamed; every new field is optional.
  `AzureVirtualMachine.status.osDiskTagged` is deprecated: still in the
  schema, no longer written.
- **CRDs go first.** The v0.7.0 controller and providers write new status
  fields (`Provider.status` zone skips, `VMImage` EC2 attributes, the TPM
  endorsement public keys on `VirtualMachine` and `VirtualMachineClaim`);
  against v0.6.1 CRDs the write succeeds and the field is silently dropped.
- **Two new CRDs**, `EC2Machine` and `EC2MachineTemplate`, and the `ec2`
  provider class ([EC2 provider](../providers/ec2.md)).
- **Changed CRDs:** `Provider` (`spec.connection.ec2`,
  `spec.connection.azure.openbao`, the zone skips in status), `VMImage`
  (ec2 sources and attributes), `VirtualMachine` and `VirtualMachineClaim`
  (`tpmEndorsementPublicKeys`), `AzureVirtualMachine` and its template
  (`failureDomain` and `zone` immutable, the 65,535-byte user data limit).
- **Admission:** three new policies, three changed.
- **A new release asset:** a glibc 2.28 build of the binary,
  `banlieue-linux-amd64-el8`, for RHEL 8 hosts.

## Behaviour changes

### Azure

- **The provider role changed.** It lost `Microsoft.Resources/tags/write`:
  Azure creates the OS disk with the VM's tags in the same write, so the
  provider no longer tags it afterwards, and `status.osDiskTagged` is no
  longer written. It gained `Microsoft.Compute/galleries/images/read`, for
  the security type check below. A role created from v0.6.1's file keeps
  working, without that check; update it.
- **The role files moved.** `deploy/provider-azure/` now has two halves:
  `runtime/` holds the roles banlieue's identities are assigned
  (`role-definition.json` is now `runtime/provider-role-definition.json`;
  the publisher, disk encryption set reader and base roles moved unchanged),
  and `setup/` holds the roles your cloud team uses once to create what
  banlieue assumes exists. banlieue never holds a `setup/` role. Update any
  script or pipeline that names the old paths; the
  [README](https://github.com/firestoned/banlieue/blob/main/deploy/provider-azure/README.md)
  lists every prerequisite with its Terraform type.
- **The image definition's security type is checked before the create.** A
  Trusted Launch VM on a definition that cannot boot it (or a Standard VM on
  a `TrustedLaunch` one) now reports `VMCreated=False`,
  reason `ImageSecurityTypeMismatch`, before any NIC is made. Previously ARM
  refused it after the NIC existed.
- **User data over 65,535 bytes is refused at admission**
  (`azurevirtualmachine-custom-data.yaml`). ARM never accepted a larger
  payload, so no working machine is affected.
- **A zone that refuses a size is skipped** for every placement of that size
  on the `Provider`, with a back-off from 5 minutes to an hour, and listed in
  `Provider.status`.
- **A republished image no longer marks running VMs failed.** The image is
  used only at create, so a provisioned VM stays Ready while its `VMImage`
  republishes.
- **Secure Boot needs a signed boot chain.** A `tpmEnabled` VM always runs
  with Secure Boot, and Kairos Hadron is not signed under the Microsoft UEFI
  CA. A sealed image for Azure needs a Debian or Ubuntu base with kairos-init
  v4.4.0 or later.
- **Clusters without a public ServiceAccount issuer** can federate through
  OpenBao, which signs the assertion (`spec.connection.azure.openbao`). The
  provider then also needs to reach OpenBao; see the note in
  `deploy/network-policies/provider-azure.yaml`.

### Cloud Hypervisor hosts hear a guest's own ARP

The provider learns a bridged guest's address from the ARP the guest sends on
its own tap, so a class bridged onto the LAN (whose guests never talk to the
host) reports addresses. This needs `CAP_NET_RAW`, which the v0.7.0 unit
grants. A host whose unit predates it logs
`cannot read guests' ARP on their taps without CAP_NET_RAW` once and falls
back to the neighbour table, as before. Re-running `install`
([step 5](#5-cloud-hypervisor-hosts)) updates the unit.

### The operator no longer holds `vmimages/finalizers`

No provider needs it, so the operator ClusterRole drops it. Nothing to do
beyond applying the RBAC.

### Nested virtualization for pre-laid builds (k0s bootstrap)

`scripts/bootstrap-k0s-cluster.sh` takes `NESTED_VIRT` (`K0S_NESTED_VIRT`
through the Makefile): the Cloud Hypervisor nodes it names get
`--cpus nested=on` and the `banlieue.io/kvm=true` label, and every other node
an explicit `nested=off`. The default is the image build node. An existing
node's unit is corrected in place and takes effect at its next restart, which
the script never triggers.

## Order of operations

```sh
export BANLIEUE_VERSION=v0.7.0
git clone --branch "$BANLIEUE_VERSION" --depth 1 https://github.com/firestoned/banlieue
cd banlieue
DIGEST=$(crane digest ghcr.io/firestoned/banlieue:"$BANLIEUE_VERSION")
```

Then, as for every release: CRDs and RBAC, admission policies, the platform
Deployments, the in-cluster providers, the Cloud Hypervisor hosts.

### 1. CRDs and RBAC

**With `banlieue bootstrap operator`**, run the v0.7.0 binary with the flags
you installed with, after reviewing the diff:

```sh
banlieue bootstrap operator --version "$BANLIEUE_VERSION" --image-digest "$DIGEST" --dry-run \
  | kubectl diff --server-side -f -
banlieue bootstrap operator --version "$BANLIEUE_VERSION" --image-digest "$DIGEST"
```

**From the manifests:**

```sh
kubectl apply --server-side -f deploy/crds/
kubectl wait --for=condition=Established --timeout=60s -f deploy/crds/
kubectl apply -R -f deploy/controller/rbac/
kubectl apply -R -f deploy/operator/rbac/
kubectl apply -R -f deploy/imagebuilder/rbac/
```

| File | Change |
| --- | --- |
| `deploy/controller/rbac/clusterrole.yaml` | `ec2machines`, its `/status`, `/finalizers`, `ec2machinetemplates` |
| `deploy/operator/rbac/clusterrole.yaml` | the EC2 machine kinds; `vmimages/finalizers` removed |
| `deploy/imagebuilder/rbac/serviceaccount-ec2-publisher.yaml` (new) | `banlieue-ec2-publisher`, the AMI publish Job's identity; no RBAC |
| `deploy/provider-ec2/rbac/` (new) | the EC2 provider's ClusterRole and its build-namespace Role |
| `deploy/capi/clusterrole-aggregate.yaml` | the EC2 machine kinds, for Cluster API users |

**Verify:**

```sh
kubectl get crd ec2machines.infrastructure.banlieue.io
kubectl explain virtualmachine.status.tpmEndorsementPublicKeys
```

### 2. Admission policies

Apply after the CRDs, since they name the new fields:

| File | Change |
| --- | --- |
| `azurevirtualmachine-custom-data.yaml` (new) | user data at most 65,535 bytes on an `AzureVirtualMachine` or its template |
| `ec2machine-attestation-keys.yaml` (new) | only the EC2 provider's identity writes an `EC2Machine`'s endorsement public keys |
| `provider-ec2-governance.yaml` (new) | an `ec2` Provider's extra tags |
| `provider-connection.yaml` | the `ec2` connection and endpoints; `azure.openbao` |
| `provider-jobs.yaml` | admits `banlieue-ec2-publisher` |
| `vmimage-cloud-install-mode.yaml` | no `installMode: deferred` with an ec2 source; no `trustedBoot` with an ec2 source |
| `machine-provider-ref.yaml` | covers `EC2Machine` and its template |
| `provider-attestation-ektrustbundle.yaml` | refuses an `ekTrustBundle` on an `ec2` Provider |

```sh
kubectl apply -f deploy/admission/provider-connection.yaml
kubectl apply -f deploy/admission/provider-jobs.yaml
kubectl apply -f deploy/admission/machine-provider-ref.yaml
kubectl apply -f deploy/admission/provider-attestation-ektrustbundle.yaml
kubectl apply -f deploy/admission/vmimage-cloud-install-mode.yaml
# only if you serve Azure:
kubectl apply -f deploy/admission/azurevirtualmachine-custom-data.yaml
# only if you will serve EC2:
kubectl apply -f deploy/admission/provider-ec2-governance.yaml
kubectl apply -f deploy/admission/ec2machine-attestation-keys.yaml
```

### 3. Controller, operator and image builder

Covered by `bootstrap operator` above. From the manifests, set the image of
`deploy/controller/`, `deploy/operator/` and `deploy/imagebuilder/` to
`ghcr.io/firestoned/banlieue:v0.7.0@$DIGEST`, and make sure the image
builder's `--push-image` names the same image.

The image builder takes each cloud's guest helper by digest, which the
release publishes (`azure-guest-image.txt` and `ec2-guest-image.txt` in the
release assets, and in the release notes). Pass the ones you use:

```sh
assets=https://github.com/firestoned/banlieue/releases/download/$BANLIEUE_VERSION
banlieue bootstrap imagebuilder --version "$BANLIEUE_VERSION" --image-digest "$DIGEST" \
  --azure-guest-image "$(curl -fsSL "$assets/azure-guest-image.txt")" \
  --ec2-guest-image "$(curl -fsSL "$assets/ec2-guest-image.txt")"
```

### 4. In-cluster providers

The seeded `ProviderClass`es move to v0.7.0 with `bootstrap operator`. If you
manage your classes, set `spec.image.tag: v0.7.0` on each, as in
`examples/10-providerclass-vsphere.yaml`.

Azure: update the provider's custom role from
`deploy/provider-azure/runtime/provider-role-definition.json` (it drops
`Microsoft.Resources/tags/write` and adds
`Microsoft.Compute/galleries/images/read`). The publisher and disk
encryption set reader roles are unchanged.

### 5. Cloud Hypervisor hosts

Upgrade each host's provider as in
[the 0.6.0 guide](upgrading-to-0.6.md#5-cloud-hypervisor-hosts), with
`BANLIEUE_VERSION=v0.7.0`. Re-running `install` also adds `CAP_NET_RAW` to
the provider unit. On a RHEL 8 host, use the `banlieue-linux-amd64-el8`
asset.

### Rolling back

v0.6.1 binaries run against v0.7.0 CRDs: the new fields are optional and
v0.6.1 ignores them. Roll back the Deployments and `ProviderClass` tags, and
keep the CRDs and admission policies. An Azure provider rolled back to
v0.6.1 merges tags onto the OS disk again and needs
`Microsoft.Resources/tags/write` back in its role. Remove `CAP_NET_RAW` from a Cloud Hypervisor
unit only if you want to; v0.6.1 does not use it.

## New: the EC2 provider

Opt-in and alpha. A cluster anywhere runs VMs in an AWS account through web
identity: no Secret holds an AWS credential. Start with the
[EC2 provider guide](../providers/ec2.md): the IAM roles and policies in
`deploy/provider-ec2/iam/` (`setup/` and `bootstrap/` for your cloud team,
`runtime/` for banlieue), publishing a `Url` `VMImage` as an AMI, and a first
VM. Every EC2 image is pre-laid, so the image build node needs `/dev/kvm`
(see [nested virtualization](#nested-virtualization-for-pre-laid-builds-k0s-bootstrap)
on Cloud Hypervisor nodes).

## 0.7.0 to 0.7.1

A patch release: Cloud Hypervisor guests without a vTPM can move between hosts of a zone.
Nothing changes for a cluster that does not use moves, and
a move happens only when someone creates a `VirtualMachineMove`.

- **CRDs:** `VirtualMachineMove` gains `status.destinationPlacement`; `CloudHypervisorMachine`
  and its template gain `spec.moveIn.hostUid`. Apply `crds.yaml` first, as always.
- **RBAC:** the controller's `ClusterRole` gains `virtualmachinemoves` (and their status and
  finalizers) and `get` on the move-fields admission policy and binding by name. `install.yaml`
  carries it.
- **Admission:** a move is admitted only while
  `deploy/admission/cloudhypervisormachine-move-fields.yaml` is applied with its binding in
  `Deny`; without it every move is `Rejected` with `MoveFieldsUnguarded`.
- **Cloud Hypervisor hosts:** opt in per host with
  `banlieue host cloud-hypervisor install --move-listen <address>:<port>` (port 1024 or above,
  on the zone network), open that TCP port between the zone's hosts, and add `move` to the
  `Provider`'s `spec.capabilities.features`. A host advertises `move` only with `[move]` and
  storage that reflinks, and publishes its endpoint as `raw.moveEndpoint`. A host left at an
  earlier release keeps running guests and takes no part in moves.
  See [Moving guests between hosts](../providers/cloud-hypervisor.md#moving-guests-between-hosts).

## For developers

`banlieue-api` 0.7.0 adds the EC2 types and the fields above, and makes two
Azure fields immutable; nothing was removed or retyped. Pin
`banlieue-api = "=0.7.0"` ([Rust API crate](../developer/rust-api-crate.md)).
