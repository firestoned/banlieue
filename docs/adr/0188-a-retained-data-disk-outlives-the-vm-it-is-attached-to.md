<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0188: A retained data disk is its own object, outlives the VM it is attached to, and decides where that VM is placed

- **Status:** Proposed
- **Date:** 2026-12-08
- **Deciders:** pending maintainer review
- **Related:** [ADR-0026](0026-vspheremachine-deletion-lifecycle.md) (deleting a machine destroys
  the VM), [ADR-0062](0062-cloudhypervisormachine-inframachine-contract.md) (the Cloud Hypervisor
  machine and its files), [ADR-0030](0030-per-zone-capability-targets.md) (storage is per zone),
  [ADR-0098](0098-spread-placement-across-failure-domains.md) (placement),
  [ADR-0101](0101-vspheremachine-ownership-marker-and-adoption.md) (ownership markers),
  [ADR-0046](0046-virtualmachinepool.md) (pools), [ADR-0127](0127-move-a-cloud-hypervisor-vm-between-hosts-in-a-zone.md)
  (moving a VM), [ADR-0007](0007-admission-policies.md) (admission policies),
  [ADR-0049](0049-attestation-trust-anchors.md) (the guest proves itself, banlieue never holds the
  token), [ADR-0176](0176-openbao-signs-the-federation-assertion-for-clusters-without-a-public-issuer.md)
  (banlieue's existing trust in OpenBao).
- **Accept when:** Decisions 1 to 5 stand on their own. Decision 6 (encryption) is accepted only
  once the identity OpenBao matches is shown end to end on one hypervisor, a guest component that
  fetches the key and opens the volume has rebuilt a VM onto the same data in a live test, and the
  post-quantum group to OpenBao is measured or recorded as a risk. Otherwise Decision 6 is withdrawn
  and the rest is unaffected.

## Context

A `VirtualMachine`'s disks live and die with it. Deleting the machine destroys the VM on vSphere,
and a destroyed VM takes every attached disk with it; on Cloud Hypervisor the provider removes the
machine's files. That is right for cattle and wrong for anything that keeps data: a consumer that
rebuilds VMs on a schedule, or on every configuration change, needs the replacement to come back
**with the old VM's data**.

Checked against `origin/main` (v0.7.5, 2026-12-09), no provider has a disk that outlives its VM, and
a second `VMClass` disk is handled differently by each:

| Provider | A `VMClass` disk after the first |
| --- | --- |
| vSphere | Accepted and **silently ignored** (the provider reads only `spec.disks.first()`) |
| Cloud Hypervisor, EC2 | Refused |
| libvirt, Proxmox | A blank disk that belongs to the VM and is deleted with it |

There is no retain or reclaim setting for VM disks. The only one, `VMImage.spec.template.retainOnDelete`
(ADR-0028), keeps an image template and is unrelated. So on vSphere, attaching any data disk at all
is new provider code, not only retaining one.

Kubernetes solved this for pods with `PersistentVolumeClaim`s: storage is its own object, a pod
refers to it, and the scheduler places the pod where the volume is. banlieue needs the same shape,
with one difference: a disk belongs to one zone (roadmap 03), and on a host-resident backend to one
host.

## Decision

### 1. A `VirtualMachineDisk` object, referred to by name

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VirtualMachineDisk
metadata: { name: data-0, namespace: team-a }
spec:
  sizeGiB: 100
  storageClass: gold              # abstract class the Provider maps to a datastore, as VMClass disks are
  provisioning: thin              # thin | thick | eagerZeroed
  reclaimPolicy: Delete           # required, no default: Delete | Retain (backend fate on object delete)
  placement:                      # optional; omitted, the disk is placed with the first VM that uses it
    providerSelector: { matchLabels: { env: dev } }
  adopt:                          # optional; how a leftover Retain backend is picked up (Decision 5)
    mode: Auto                    # Auto (default) | Never: insist on a fresh backend
    backendId: "[datastore-01] banlieue-disks/team-a/data-0.vmdk"   # choose one backend explicitly
status:
  phase: Bound                    # Pending | Available | Bound | Releasing | Lost
  provider: vcenter-dc1
  failureDomain: cluster-01
  host: ""                        # set by host-resident providers (Cloud Hypervisor)
  backendId: "[datastore-01] banlieue-disks/team-a/data-0.vmdk"
  attachedTo: { name: app-0, uid: 00000000-0000-0000-0000-000000000000 }
```

```yaml
kind: VirtualMachine
spec:
  attachedDisks:
    - { name: data, diskRef: { name: data-0 } }   # same namespace as the VM
```

**Deleting a `VirtualMachine` never deletes a disk it refers to.** Only deleting the
`VirtualMachineDisk` does, and `reclaimPolicy` decides whether the backend goes with it (`Delete`) or
is kept with an ownership marker (ADR-0101) (`Retain`). `reclaimPolicy` has no default: neither choice
is safe to make silently (`Delete` can destroy data, `Retain` leaves backends behind), so the author
states it. The marker records the disk's **namespace and name**, not only the owner UID, which is gone
once the object is, and a state: `current` or `superseded`. A namespace and name have at most one
`current` backend, which is what lets a leftover be found without guessing (Decision 5). `placement` stays optional: the result is written to `status` when the first VM
binds the disk, so a consumer need not know the topology and spread placement (ADR-0098) still
applies. `VMClass` disks keep today's meaning: they
belong to the VM and go with it. Whoever owns the `VirtualMachineDisk` decides the data's fate, so a
consumer that gives it an `ownerReference` to a parent object loses the object (and, with `Retain`,
leaves the backend behind) when the parent is deleted. A consumer that rebuilds VMs names its disks
deterministically (for example `<owner>-<ordinal>-<disk>`) so a rebuilt VM finds the same disk.

### 2. The disk decides where the VM goes, and one VM at a time

- **Placement.** A disk with no `placement` is placed when the first VM that refers to it is
  scheduled; from then on a VM with `attachedDisks` is placed only in the disk's Provider and failure
  domain (and host). A VM whose disks disagree is refused (`Scheduled=False`, `AttachedDisksDisagree`).
  This is a filter in the existing scheduler, applied before spread (ADR-0098).
- **One attachment.** A disk is attached to at most one VM (`status.attachedTo`). A second VM that
  refers to it waits with `DiskInUse`, so a replacement never overlaps its predecessor.
- **Capability.** A Provider declares `retainedDisks` in `spec.capabilities.features`; the
  scheduler never places a disk or a VM with `attachedDisks` on one that does not. The first
  implementations are vSphere, then Cloud Hypervisor.

### 3. Disks travel over the CRD bus and detach before the VM is destroyed

The controller creates a backend disk object per `VirtualMachineDisk` once it is placed
(`VSphereDisk`, `CloudHypervisorDisk`, one per backend later) and copies the bound disks'
`backendId`s into the machine object's `attachedDisks`. No RPC is added. A provider that supports
retained disks detaches them before it removes the machine:

| Provider | Attach | On machine delete |
| --- | --- | --- |
| vSphere | Reconfigure the VM to add a disk device backed by the existing VMDK, kept in a banlieue-owned folder | Remove the device **without** a file operation, then destroy the VM |
| Cloud Hypervisor | Pass the file to the VMM as an extra disk, from the Provider's disk root | Remove the machine's files, never the disk root's |

A provider that cannot detach first does not declare the capability.

- **`attachedDisks` can change only while the VM is powered off.** On a running VM it is immutable:
  hot-adding or removing a device is out of scope, because banlieue cannot tell whether the guest has
  unmounted a disk and removing a mounted one corrupts it. A stopped guest has nothing mounted, so
  with `desiredPowerState: PoweredOff` an edit is allowed and the provider reconfigures the VM
  offline. That covers moving a disk to a replacement while the old VM stays around for debugging,
  without a handshake with the guest. A disk returns to `Available` only after the provider confirms
  the detach (`Releasing` until then), never because a field was edited. An added disk must still
  agree with the VM's location (Decision 2), or the edit is refused. Detaching from a running VM
  would need a handshake with the guest and is a later decision.
- **Cloud Hypervisor keeps retained disks apart from the machine.** A machine's files live in one
  directory that is removed with it, so retained disks live under a per-Provider disk root
  (`<diskRoot>/<namespace>/<disk>.raw`) that machine deletion never touches. That root is the path
  an operator must keep through a host reinstall (Decision 5).
- **vSphere also attaches the extra `VMClass` disks.** Today the provider reads only
  `spec.disks.first()` and drops the rest (Context). With the attach code in place, a class disk after
  the first becomes a blank, VM-owned disk, deleted with the VM, as on libvirt and Proxmox. Refusing
  it, as Cloud Hypervisor and EC2 do, would break every existing class with two or more disks that
  schedules on vSphere, and implementing it changes no schema. The effect is that such a VM now comes
  up with the disks its class always declared, and uses the datastore capacity for them. It applies
  when a VM is created: a VM that already exists keeps the one disk it has. This goes in the CHANGELOG
  and the upgrade notes.

### 4. Rules enforced at admission, and a lost disk is only replaced on purpose

- `sizeGiB` may grow, never shrink; `storageClass`, `provisioning` and `placement` are immutable once
  `Bound`.
- A disk cannot be deleted while attached (a finalizer holds it).
- `attachedDisks` is not allowed in a `VirtualMachinePool` template (members are single-use,
  ADR-0046), and a `VirtualMachineMove` is refused for a VM with attached disks. `attachedDisks` is
  immutable on a running VM and editable only while it is powered off (Decision 3).
- `Lost` means the backend is **definitely absent**: the provider reached the datastore or host and
  the disk is not there. A datastore that cannot be reached is not `Lost`; the disk reports
  `BackendUnreachable` and its VMs wait. A `Lost` disk is still checked on every reconcile, and if its
  backend reappears it returns to `Bound` by itself, so a false alarm needs no operator action.
- If a bound disk's backend disappears, the disk goes `Lost` and its VMs wait with
  `AttachedDiskLost`. banlieue never creates an empty disk in its place: an empty disk where data was
  expected is the one failure a consumer must see.
- **A lost disk is replaced only by an operator, on purpose.** For a replicated store the right
  recovery is often a node with a blank disk that the cluster rebalances onto. The operator sets the
  annotation `banlieue.io/replace-lost-disk` on a `Lost` disk, with the lost `backendId` as its value,
  so a stale or mistaken annotation does nothing. Admission refuses it on a disk in any other phase,
  and an admission policy can limit who may set it (ADR-0007). The controller first checks the backend
  once more and refuses if it has reappeared. Otherwise it marks the old backend `superseded`
  (before creating anything, so a crash leaves no `current` backend, never two), provisions an empty
  backend in the same placement, returns the disk to `Available`, records the replaced `backendId` in status and an
  event, and clears the annotation. banlieue never does this on its own.

### 5. A replacement finds its disk by the recorded binding; protection ends at banlieue's API

- **Rebuild.** The consumer deletes the VM; banlieue detaches, then destroys it. The consumer creates
  a VM with the same `attachedDisks`; the scheduler restricts it to the disk's location and the
  provider attaches the existing file. Nothing expires: the binding lives in the
  `VirtualMachineDisk`'s status, so the VM can be recreated after seconds or days. A zone that is down
  holds its VM waiting rather than moving it.
- **Losing a host depends on the backend.** On vSphere the VMDK is on a datastore shared by the
  cluster (the failure domain), so reinstalling or replacing an ESXi host leaves it alone and the VM
  is recreated on another host in the cluster. On Cloud Hypervisor the disk is a file on one host:
  reinstalling that host destroys it unless the disk root is on a volume the reinstall keeps, and
  while the host is down the VM waits. A missing file is reported as `Lost`. So on a host-resident
  backend a retained disk gives a **fast restart, not durability**: durability comes from the
  application's own replication.
- **Only banlieue's own deletion path is protected.** Destroying a VM outside banlieue, such as
  "Delete from Disk" in vCenter or removing a Cloud Hypervisor machine's files by hand, loses the
  disk. banlieue can only report it afterwards (`Lost`). Prevention is operational: restrict who may
  delete VMs and datastore files, and take snapshots (roadmap 10, not built). "Retained" does not
  mean "backed up".
- **The guest side is the consumer's job.** banlieue attaches a block device and does not format,
  label or mount it. A device's position (`/dev/sdb`) is not a stable identifier, so a consumer
  identifies its disk by filesystem label or UUID and checks a marker it wrote before starting
  anything that depends on the data, treating a blank disk that should hold data as a failure. A
  consumer that keeps state keyed to a node identity (an in-memory data grid with native persistence
  is one) keeps that identity stable alongside the disk name, and sets any membership or rebalance
  timeout above the worst-case rebuild time. Otherwise the cluster drops the node and moves its data
  elsewhere, and the returning node finds data the cluster no longer counts as its own.
- **A leftover `Retain` backend is picked up again by the same manifest.** When its object is gone (a
  prune, a deleted namespace, a mistake), recreating a `VirtualMachineDisk` with the same namespace and
  name finds it, with no field to know about. With `adopt.mode: Auto` (the default) a new disk adopts a
  backend only if **exactly one** unclaimed `current` backend carries that namespace and name and the
  spec fits it (size not smaller, same `storageClass` and `placement`). It reports `AdoptedLeftover`
  and an event naming the old `backendId`. With no such backend it provisions a new one. `Never`
  insists on a fresh backend and marks any existing `current` leftover `superseded`.
- **It never guesses.** Because replacing or starting fresh marks the old backend `superseded`, a
  namespace and name normally has at most one `current` backend. If more than one is found (a provider
  fault, or files copied by hand), or the spec does not fit, nothing binds: the disk stays `Pending`
  and its condition lists the candidates. An operator then names one in `spec.adopt.backendId`, which
  is also the only way to take back a `superseded` backend.
- **Never across namespaces.** A disk is never adopted, copied or moved into another namespace, because
  the data may be sensitive to the one that wrote it; the marker's namespace check enforces it, and
  `backendId` does not override it. Anyone who can edit the marker in the hypervisor can defeat it,
  which is the same out-of-band limit as above. A provider lists unclaimed `Retain` backends in its
  status so operators can find them.

### 6. Optional encryption: a key held in OpenBao

A retained disk is not encrypted by banlieue unless it asks. The mode is hypervisor independent,
which is why it is the one modelled: disk encryption through a KMS differs per backend (a KMS key
on an EBS volume, a disk encryption set on Azure, a vSphere key provider) and does not exist on
Cloud Hypervisor, libvirt or Proxmox. Backend-native modes may be added later. The key is not sealed
to a VM's vTPM, because a vTPM does not survive its VM (threat model A-6).

- **Opt in.** `spec.encryption.mode` is `None` (default) or `KeyEscrow`, immutable once `Bound`. An
  admission policy can require it. A Provider declares `diskKeyEscrow` before such a disk may be
  placed on it. A `None` disk reports `KeyEscrowed=False`.
- **The key lives in OpenBao.** OpenBao generates it at `<mount>/disks/<namespace>/<disk>`; banlieue
  never holds it (ADR-0049). The address, namespace and mount are set on the `Provider`.
- **The guest fetches it after attesting.** It proves its identity with what banlieue already
  publishes (the vTPM endorsement certificate or public key, or `attestationSubject`), and OpenBao
  releases the key only to an identity authorized for that disk. The guest opens the volume itself
  (LUKS2, AES-256-XTS). banlieue ships no guest component.
- **Authorization follows the attachment.** The controller authorizes the VM's identity when the disk
  attaches and revokes it on detach. Authorizations are short-lived and renewed while attached, so a
  failed revocation expires by itself and never blocks the next VM. If OpenBao is unreachable when a
  VM needs authorizing, it waits with `KeyEscrowUnavailable`.
- **The key follows `reclaimPolicy`.** Kept with a `Retain` backend (a disk with no key is
  unrecoverable), deleted with a `Delete` backend (which makes the data unreadable). A disk replaced
  after being lost (Decision 4) gets a new key, because the old one protected data that is gone.
- **The controller's credential is the weak point.** It cannot read a key, but authorizing an
  identity is the same as giving it the key. It is bounded by one OpenBao namespace per tenant, a
  policy that limits it to that tenant's `disks/` entries, and an audit device.
- **What it does and does not protect.** It protects a stolen datastore, backups or decommissioned
  media, and a VM that gets the disk attached without authorization. It does not protect against a
  compromised controller or OpenBao, memory access to a running guest, or a former VM that held the
  key (a new keyslot at each rebuild does not change the volume key).
- `KeyEscrowed=True` means the key exists and the attached VM is authorized, not that the data is
  encrypted: only the guest can tell. The guest link uses TLS 1.3 with `X25519MLKEM768`, and no
  post-quantum claim is made until it is measured.

## Consequences

- A consumer rebuilds a VM by deleting and recreating it with the same `attachedDisks`; the data
  survives and the VM returns to the same zone or host. A consumer that runs several VMs gives each
  its own disk, as a StatefulSet gives each pod its own volume claim.
- The scheduler gains a hard constraint, and a disk pins its VMs: a zone or host that is full or down
  blocks the VM rather than moving it, because moving would lose the data.
- New API: one namespaced kind, one field on `VirtualMachineSpec`, two capabilities, and a backend
  disk kind per provider; regenerated CRDs and admission policies.
- **Compatibility.** The API change is additive: a new kind, optional fields (`attachedDisks`, the
  `Provider` encryption settings) and capability strings in `spec.capabilities.features`, which is a
  free list of strings. No existing object becomes invalid, so no conversion is needed. `attachedDisks`
  must stay optional with a serde default, or every existing VM would fail validation. The one change
  existing users can see is the vSphere second class disk (Decision 3). A CRD that lacks a field drops
  it silently, so the upgrade notes apply the CRDs first, then the providers, then the controller; the
  `retainedDisks` capability also keeps a VM with `attachedDisks` off a provider that is not ready.
- Two providers change their deletion path. A regression there deletes data, so each needs a live
  test that deletes a VM and checks the disk file is still there. On vSphere the attach is new
  provider code, and it also stops the silent drop of a second class disk (Decision 3): a VM created
  from a class with two or more disks now gets them, which is a visible change, so it is recorded in
  the CHANGELOG and the upgrade notes.
- Cloud backends sweep resources carrying `banlieue-owner-uid` that no live object owns (ADR-0158
  Decision 5). A retained cloud disk must be exempt, or the sweep deletes the data the policy
  keeps. This binds the later cloud ADRs.
- A provider must be able to write the ownership marker's state (a custom attribute on vSphere, a
  small file next to the disk on Cloud Hypervisor), and must write `superseded` before it creates a
  replacement backend.
- Threat model: data left on a `Retain` backend after its object is gone; stale data adopted into a
  disk meant to be new (guarded by one `current` candidate, a fitting spec, a visible condition, and
  `Never`); a disk reattached across tenants (namespace scoping and the ownership marker, whose
  integrity is the hypervisor's); out-of-band destruction of a VM (accepted
  risk, snapshots as the revisit trigger); a `None` disk is as protected as its backend; with
  `KeyEscrow`, OpenBao becomes critical to the data (its backup is part of the disk's backup), the
  controller's OpenBao credential is a new high-value boundary, and anyone who may create a VM
  that refers to the disk is authorized for its key once it attaches.
- Not in this ADR: backend-native disk encryption, the guest component that opens the volume,
  re-encrypting a volume, key rotation, a backend KMS mode, snapshots (roadmap 10), moving a disk
  with its VM, shared disks, hot-adding or removing a disk on a running VM, and the libvirt, Proxmox
  and cloud implementations. Formatting the volume and writing its LUKS header belong to the guest.

## Open questions

- **Detaching from a running VM.** Needs a handshake with the guest (Decision 3) before banlieue can
  do it; until then a disk moves only while its VM is powered off.
