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
[0.7.0 to 0.7.1](#070-to-071); for 0.7.2, [0.7.1 to 0.7.2](#071-to-072); for 0.7.3,
[0.7.2 to 0.7.3](#072-to-073); for 0.7.4, [0.7.3 to 0.7.4](#073-to-074).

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

## 0.7.1 to 0.7.2

A patch release that gives Cloud Hypervisor guests whole PCI devices
([PCI passthrough](../providers/cloud-hypervisor.md#pci-passthrough-vfio-a-whole-gpu-for-a-guest)),
and fixes `install --move-listen` on a host with a kept config and a move
abort that could be written twice. **Every Cloud Hypervisor host needs
Cloud Hypervisor v55.0, and every guest on it restarts once.** Nothing else
changes for a cluster that uses no Cloud Hypervisor host.

- **CRDs:** `Provider`, `VMClass`, `CloudHypervisorMachine` and its template
  gain the optional device fields. Apply `crds.yaml` first, as always.
- **Controller, operator, image builder and in-cluster providers:** the usual
  image bump to `v0.7.2`.
- **Cloud Hypervisor hosts:** the provider drives Cloud Hypervisor v55.0 or
  later only. A host still on an earlier VMM keeps its guests running, but
  each of its machines reports `VmmVersionUnsupported` and is not `Ready`
  until its guest runs on v55.0. Upgrade one host at a time:

    ```sh
    # Repeat the slice flags the host was installed with, as in the 0.6.0 guide.
    sudo banlieue host cloud-hypervisor install --only vmm
    sudo banlieue host cloud-hypervisor install --only polkit
    sudo banlieue host cloud-hypervisor install --only provider \
      --provider-binary ./banlieue --guest-memory-max 20G
    sudo banlieue host cloud-hypervisor install --only selftest
    ```

    `--only vmm` downloads and links v55.0; the release it replaces stays
    under `/opt/banlieue/cloud-hypervisor/` for a rollback. `--only polkit`
    lets the provider manage the new `banlieue-vfio@` units; without it,
    plain guests work but a device guest cannot start.

- **Restart each guest on the new VMM,** one at a time. Shut the guest down
  from inside, or press its power button, then stop its VMM unit; the
  provider starts a new one on v55.0 and boots the guest:

    ```sh
    sudo curl -s --unix-socket /run/banlieue/ch/<uid>/api.sock \
      -X PUT http://localhost/api/v1/vm.power-button
    sudo systemctl stop banlieue-ch@<uid>.service
    ```

    A guest whose OS ignores the power button (most minimal images do) is
    powered off by the stop, as if its power was cut: shut it down from
    inside first if that matters. Its machine is `Ready` again once it
    reports `vmm.ping` version 55.

- **One failed boot per guest:** the first boot on a new VMM can fail once
  with `Cannot create virtio-vsock backend ... Address in use`, because the
  stopped VMM left its vsock socket behind. The provider retries and the
  guest boots on the next attempt; the error is harmless. Releases after
  0.7.2 remove the leftover socket before booting.
- **Rolling back a host:** run the 0.7.1 binary's `install --only vmm` (it
  links the release 0.7.1 pins) and `install --only provider`, then restart
  the guests again.
- **For developers:** `banlieue-api` 0.7.2 adds the device fields; nothing
  was removed or retyped. Pin `banlieue-api = "=0.7.2"`.

## 0.7.2 to 0.7.3

A patch release. No guest restarts and no new Cloud Hypervisor release: the
VMM pin stays at v55.0.

- **CRDs:** new `LambdaMicrovmMachine` and `LambdaMicrovmMachineTemplate`;
  `Provider` gains `spec.connection.lambdaMicrovms`, `VMImage` the
  `BuildContext` source, `VirtualMachine` `status.expiresAt`,
  `VirtualMachinePool` `spec.minRemainingLifetimeSeconds`, and
  `CloudHypervisorMachine` `status.vmmVersion`. All optional. Apply
  `crds.yaml` first, as always.
- **RBAC:** the controller's and operator's `ClusterRole`s gain the two
  Lambda MicroVM kinds; the operator also gains `get` on `vmclasses`.
  `install.yaml` carries both.
- **Admission:** re-apply the policies. `provider-connection.yaml` and
  `machine-provider-ref.yaml` changed; `lambdamicrovmmachine-spec.yaml`,
  `provider-lambda-microvms-governance.yaml` and
  `vmimage-lambda-microvms.yaml` are new.
- **Controller, operator, image builder and in-cluster providers:** the usual
  image bump to `v0.7.3`.
- **Images for EC2 and Azure:**
    - A `VMImage` with an `ec2` or `azure` source is rebuilt whenever the
      guest helper image it carries changes. Each release publishes new
      helpers, so pointing the image builder at the 0.7.3 helpers rebuilds
      every such image once.
    - The Azure helper now grows the persistent partition on first boot.
    - A cloud source and a source that builds an ISO (`vsphere`, or
      `libvirt` or `cloud-hypervisor` with `installMode: Deferred`) can no
      longer share a `VMImage`. Such an image fails with `MixedBuildKinds`;
      move the ISO source to its own `VMImage` before upgrading.
    - One `VMImage` can now carry both an `ec2` and an `azure` source and is
      built once for both. See
      [One image for every cloud](using-banlieue-imagebuilder.md#one-image-for-every-cloud).
- **Cloud Hypervisor hosts:** only the provider stage changed. Upgrade each
  host's provider as for 0.6.0 (`install --only provider`, repeating the
  slice flags). The `vmm`, `polkit` and `host` stages are unchanged from
  0.7.2. Running guests are adopted, not restarted. A guest's restart no
  longer fails its first boot on a leftover vsock socket. Learning a DHCP
  guest's address from its own ARP, which heard nothing on a bridged tap in
  0.7.0 to 0.7.2, now works.
- **Lambda MicroVMs:** the CRDs, admission policies, IAM policies
  (`deploy/provider-lambda-microvms/`) and a first provider are in, but
  publishing images and pools are not yet, so it is not usable end to end.
  Nothing runs unless you create a `lambda-microvms` `Provider`.
- **For developers:** `banlieue-api` 0.7.3 adds the types and fields above;
  nothing was removed or retyped. Pin `banlieue-api = "=0.7.3"`.

## 0.7.3 to 0.7.4

A patch release. No CRD changed, no guest restarts, and the Cloud Hypervisor
VMM pin stays at v55.0.

- **CRDs and the controller's and operator's RBAC:** unchanged. Re-applying
  `crds.yaml` and `install.yaml` is harmless.
- **Admission:** re-apply `provider-jobs.yaml`. It now lets a provider's Job
  run as `banlieue-lambda-microvms-publisher`, the image publish Job's
  identity. Nothing else changed.
- **Controller, operator, image builder and in-cluster providers:** the usual
  image bump to `v0.7.4`. The distroless variant is rebuilt on a newer
  `cc-debian13` base, which carries the current Debian OpenSSL fixes.
- **Cloud Hypervisor hosts:** only the provider stage changed. Upgrade each
  host's provider as for 0.7.3 (`install --only provider`, repeating the
  slice flags). A guest-initiated reboot (the Kairos installer reboots every
  new `Deferred` guest once) no longer kills the VMM with `Address in use`:
  the guest's vsock socket moves to a `vsock/` directory under its run
  directory, which the VMM's Landlock rules let it replace. A guest created
  by 0.7.3 keeps its old socket path until it is next created; the provider
  follows whichever path the VMM reports, so running guests are adopted, not
  restarted.
- **Lambda MicroVMs** (alpha; see [Lambda MicroVMs](../providers/lambda-microvms.md)):
    - The provider now publishes `VMImage`s with a `BuildContext` source.
      Apply the new `deploy/imagebuilder/rbac/serviceaccount-lambda-microvms-publisher.yaml`,
      `deploy/network-policies/lambda-microvms-publish.yaml` and
      `deploy/provider-lambda-microvms/rbac/build-role.yaml`, and re-apply the
      provider's `clusterrole.yaml`.
    - The IAM documents under `deploy/provider-lambda-microvms/iam/` changed
      after the first live run. Re-render them with
      `scripts/render-lambda-microvms-iam.sh <out-dir>` and re-attach every
      one.
    - A machine whose `VMClass` names no network class is now refused at
      launch rather than given the service's default internet egress. Map a
      network class on the `Provider` and name it on every `VMClass` that
      targets a `lambda-microvms` Provider.
    - Prune and delete act only on images carrying both the `Provider`'s tag
      and the owning `VMImage`'s UID.
- **For developers:** `banlieue-api` 0.7.4 is the same API as 0.7.3. Pin
  `banlieue-api = "=0.7.4"`.

## 0.7.7 to 0.7.8

A patch release. Several CRDs gain fields, two admission policies are new,
and Cloud Hypervisor hosts need `install` re-run, host before provider.
No guest is restarted, and the Cloud Hypervisor VMM pin stays at v55.0.

- **CRDs:** re-apply `crds.yaml` with `--server-side`. Fields are added,
  none removed or retyped: Nitro Enclaves (`VMClass` `nitroEnclave`,
  `VMImage` `enclaveImage` and `status.enclaveMeasurements`, the
  `EC2Machine` enclave fields), Mac instances (`Provider` `maxHosts` and
  `macHosts`, `VMImage` `osFamily: macos`, `EC2Machine` `hostID`), and the
  `VirtualMachinePool` scale subresource and the failure domains it cannot
  use.
- **Controller, operator and RBAC:** re-apply `install.yaml`. The operator
  renders the `ec2` provider's ClusterRole, which gains `patch` on
  `providers` for the Mac host finalizer.
- **Image builder:** re-run `banlieue bootstrap imagebuilder` with your usual
  flags (or, for a GitOps install, apply `deploy/operator/rbac/build-role.yaml`).
  It now also installs the operator's Role and RoleBinding
  `banlieue-operator-artifact-fetch` in the build namespace. The operator
  grants every External Cloud Hypervisor host a port-forward to the artifact
  store's pod and must hold that grant itself, so without the Role such a
  `Provider` cannot be reconciled. `install.yaml` does not carry it: it is
  also the clusterctl components file, applied where no build namespace
  exists.
- **Admission:** apply the two new policies from `admission-policies.yaml`
  (they are in `deploy/admission/`):
    - `provider-ec2-hosts-finalizer.yaml`, with any `ec2` `Provider`: it
      confines a provider's new `patch` on `Provider`s to adding or removing
      the `banlieue.io/ec2-hosts` finalizer. Apply it before or with the new
      operator.
    - `vmimage-enclave-measurements.yaml`, wherever an `enclaveImage` is
      set: only the image builder may write a `VMImage`'s enclave
      measurements.
- **Images:** the usual bump to `v0.7.8`. The default image is rebuilt on a
  newer Chainguard `glibc-dynamic` base, which carries the current glibc
  fixes.
- **Pools:** no action. A pool scaled down removes its surplus members
  promptly instead of keeping an unschedulable one for half an hour,
  `kubectl scale` works on a `VirtualMachinePool` through its scale
  subresource (it reads and writes `warmReplicas`), and the status names
  the failure domains a pool cannot use.
- **EC2: Nitro Enclaves** (a capability of the `ec2` class, run live on
  v0.7.8): no IAM change for banlieue's roles. A consumer that releases a KMS
  key to an enclave writes its key policy from
  `deploy/provider-ec2/iam/setup/kms-enclave-key-policy.json`
  ([guide](../providers/ec2.md)).
- **EC2: Mac instances** (not yet run live; nothing allocates a host yet):
  no action unless you plan to run macOS. Then raise the `L-B90B5B66`
  quota, re-render the permissions boundary from the current
  `runtime-base.json` and attach `runtime/provider-mac.json`
  ([details](https://github.com/firestoned/banlieue/blob/main/deploy/provider-ec2/README.md#mac-dedicated-hosts-setup-and-runtime)).
- **Cloud Hypervisor hosts:**
    - **Re-run `banlieue host cloud-hypervisor install` on each host** with the
      new binary. It rewrites the `banlieue-ch@` and `banlieue-swtpm@` templates:
      a guest's VMM may now create only unix sockets and sends no IP traffic
      (`RestrictAddressFamilies=AF_UNIX`, `IPAddressDeny=any`), its vTPM has no
      network at all, and both lose kernel surface they never use
      ([details](../providers/cloud-hypervisor-host-systemd.md#the-guest-unit)).
    - **Running guests are not restarted.** Each VMM and swtpm keeps the sandbox
      it started with and takes the new one at its next start (a power cycle, a
      restart, a move). Nothing is needed from tenants.
    - On a host with a v1 cgroup hierarchy `IPAddressDeny=` is not enforced;
      the address-family restriction still applies there.
    - **Each guest's vTPM moves to its own account.** `install` registers a
      `banlieue-t<uid>` account per guest uid, from a second range
      (`--tpm-uid-base`, default `2100000`; it must be clear of the guest range
      and of other accounts, and is kept once written), adds the
      `/run/banlieue/ch/tpm` directory and rewrites the `banlieue-swtpm@`
      template to run as that account. A guest whose VMM is running keeps its
      vTPM as it is; at its next start the provider stops the old swtpm, hands
      the TPM state to the new account and starts swtpm under it. The state
      files are the same ones, re-owned, not a new TPM
      ([details](../providers/cloud-hypervisor-host-systemd.md)).
    - **Upgrade the host before the provider.** A provider whose host config
      has no `tpm_uid_base` refuses to start a vTPM; `install` adds the key
      to a kept host config and writes the accounts.
    - **A host whose certificates OpenBao signs** (`[attestation.openbao]`)
      keeps that section through `install`, and no CA is made on it. Flags
      about a host CA are refused there.
    - The `banlieue-vfio@` grant unit now sees `/dev`, `/sys` and `/proc`
      read-only; `install` rewrites it with the others.

## 0.7.8 to 0.7.9

A patch release, mostly fixes for the EC2 and Lambda MicroVMs providers. No RBAC
or admission policy changes, the CRDs change only in field descriptions
(re-applying `crds.yaml` is optional), and nothing to do on Cloud Hypervisor
hosts: bump the images to `v0.7.9` (controller, operator, image builder and
each `ProviderClass`) and the operator rolls the providers. No guest is
restarted, and the Cloud Hypervisor VMM pin stays at v55.0.

- **Lambda MicroVMs: an idle MicroVM now suspends.** On v0.7.8 and earlier,
  an `idlePolicy` without `suspendedSeconds` ended a MicroVM at its first
  idle instead of suspending it, so a warm pool lost every idle member,
  reported as `Failed`, "MicroVM exceeded maximum lifetime.". On v0.7.9
  the service suspends it instead. **Set `autoResume: true` as well** if an
  idle MicroVM is to stay suspended until its next request or its maximum
  duration: without it, `desiredPowerState: PoweredOn` makes banlieue
  resume the MicroVM within about a minute of each idle suspend. A
  `suspendedSeconds` set
  as a workaround (`28800` for the full lifetime) keeps working and can
  stay.
- **Lambda MicroVMs: a re-created `VMImage` publishes again.** A `VMImage`
  deleted and made again with the same name and context no longer fails with
  "The provided clientToken was used with different request parameters".
  AWS keeps a deleted image for about a minute while it finishes deleting
  it; a `VMImage` re-created in that window can be refused with `NotOwned`
  until the old image is gone.
- **EC2: a static access key `Provider`** assumes its role once per key
  instead of on every reconcile, and starts a new session when the key in
  its Secret changes. No action.
- **EC2 and Lambda MicroVMs: a `Provider` that IAM refuses** is retried
  every few seconds instead of in a tight loop. No action.
- **EC2: the permissions boundary fits IAM's size limit again.** Since the
  Mac host actions in 0.7.8, the boundary rendered by
  `scripts/render-ec2-iam.sh` was over IAM's 6,144 characters and
  `CreatePolicy` refused it. A boundary attached before 0.7.8 keeps working;
  render it again with the 0.7.9 script only when you add Mac hosts
  ([details](https://github.com/firestoned/banlieue/blob/main/deploy/provider-ec2/README.md)).
- **EC2: Mac instances report `GuestReady`.** EC2 returns no console
  output for a Mac, so a Mac's `GuestReady` now comes from the instance
  status check (reason `InstanceReachable`), and the metadata endpoint stays
  on for a Mac so `ec2-macos-init` applies its settings at every boot. A
  site that runs Macs re-attaches `runtime/provider-mac.json` and renders
  its permissions boundary again, for the new `ec2:DescribeInstanceStatus`.
  A Mac's `GuestReady` has not been run live yet
  ([guide](../providers/ec2.md)).
- **Scheduling: a refusal names its real reason when a selector leaves
  zones out.** When every failure domain a VM's selectors allow refuses it
  for the same reason (`NitroEnclavesUnsupported` or `MacHostLimitReached`,
  for example), that reason is now given. Before, the zones the VM's own
  selectors excluded were counted as refusals too, so the reason was the
  generic `NoFailureDomainMatched`. Placement does not change. Anything
  that matches on `NoFailureDomainMatched` for such a VM sees the named
  reason instead.
- **Cluster bootstrap: management nodes are the last the OOM killer
  picks.** `scripts/bootstrap-k0s-cluster.sh` gives each node's VMM and
  vTPM unit `OOMScoreAdjust`, `-900` by default (`CH_OOM_SCORE_ADJUST`).
  Nodes built by an earlier script are covered by running its `vms` step
  again, which adds a drop-in and sets the value on the running processes
  without restarting a node. This changes nothing in banlieue's own
  workloads or in Cloud Hypervisor hosts
  ([guide](host-bootstrap.md#keep-the-nodes-alive-when-the-host-runs-out-of-memory)).
- **Rust API crate:** `banlieue-api` 0.7.9 on crates.io matches the tagged
  source. The 0.7.8 crate was published from the first build of that
  release, which differs from the v0.7.8 tag in a few files.

## After 0.7.9: Lambda MicroVMs is first-class

From the release after 0.7.9, the `lambda-microvms` provider class is no
longer alpha. Nothing changes in a running cluster, and no step is required.
What changes is the promise: its fields stay within `v1alpha1`, and a field
of the class, `kmsKeyArn` included, is deprecated, and said so in the release
notes and in this guide, before a later release removes or retypes it. The
[guide](../providers/lambda-microvms.md) lists its known limitations: OCI
build contexts are refused, and the quota, capacity and throttling refusals
are verified against a test double only.

## After 0.7.9: EC2 Mac hosts

Only for sites that set `maxHosts` above 0. Up to 0.7.9, a new Mac host that
refused a launch could be replaced by a second one, which AWS bills for at
least 24 hours, when `maxHosts` allowed it. The release after 0.7.9 keeps the
first host and tries again. Until you upgrade, `maxHosts: 1` rules it out. No
step is required. The guide has a new
[macOS section](../providers/ec2.md#11-macos-on-ec2-mac-instances).

## After 0.7.4: EC2 is first-class

From the release after 0.7.4, the `ec2` provider class is no longer alpha.
Nothing changes in a running cluster, and no step is required. What
changes is the promise: its fields stay within `v1alpha1`, and a field of
the class is deprecated, and said so in the release notes and in this
guide, before a later release removes or retypes it. The
[guide](../providers/ec2.md) lists its known limitations: the static
access key fallback has not yet run live through a `Provider` (federation
stays the default), and Graviton has run live only by hand with the
cluster's steps.

The `azure` class stays alpha, and so did `lambda-microvms` until
[the release after 0.7.9](#after-079-lambda-microvms-is-first-class). The
Lambda MicroVMs IAM documents now include a source binding
(`iam/runtime/source-binding.json`) and a session-revocation document
(`iam/incident/revoke-sessions.json`) under
`deploy/provider-lambda-microvms/`, as the EC2 provider's do. Attaching the
source binding to the provider and publisher roles is recommended; the
guide's IAM section says how, and how to use the revocation document in an
incident.

### Lambda MicroVMs in the release after 0.7.4

- **Re-render and re-apply the Lambda MicroVMs IAM.** In 0.7.4,
  `deploy/provider-lambda-microvms/iam/runtime-base.json` and
  `iam/runtime/publisher-images.json` grant tag-on-create with
  `NotResource: arn:*:*:*:*:*`. `aws accessanalyzer validate-policy` passes
  it, but IAM refuses it when the policy is created ("Resource vendor must
  be fully qualified"). The new files use `arn:<partition>:lambda:*:*:*`,
  and `make lambda-microvms-iam-check` refuses the wildcard form. Render
  both files again with `make lambda-microvms-iam-render` and create or
  update the publisher role's policy and the permissions boundary with
  them. Nothing else in the Lambda MicroVMs IAM changed.
- **Pin a base version the region lists.** `baseImageVersion` takes a
  major version the service lists for the base, such as `"4"`; the
  `VMImage` row records the full version it was built on (`4.2`). A value
  the region does not list sets `BaseImageUnavailable`. The example in
  `examples/38-virtualmachine-lambda-microvms.yaml` now uses `"4"`.
- **No action** for the other fixes: the provider now reads a
  just-launched MicroVM whose status still has empty fields (it retried
  for about ten minutes before), prunes superseded image versions when the
  base is pinned to a major version (it never did), and a `Provider`
  whose role is refused no longer reconciles in a tight loop. They take
  effect when the provider image is upgraded.

## For developers

`banlieue-api` 0.7.0 adds the EC2 types and the fields above, and makes two
Azure fields immutable; nothing was removed or retyped. Pin
`banlieue-api = "=0.7.0"` ([Rust API crate](../developer/rust-api-crate.md)).
