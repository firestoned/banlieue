<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# vTPM per Provider

The guarantee: every `tpmEnabled` VM gets a **new** vTPM of its own, with
its own endorsement key, and installs (and seals its disk to that vTPM) at
its own first boot. No vTPM state, identity or disk-encryption material is
copied from a template or from another VM (more details
[here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0081-kubernetes-orchestrates-vms-run-agents.md)).

This page says how each provider does that today, and marks what is
verified by an automated live test, by a recorded manual run, by unit tests
only, or not at all.

## The controller gate (all providers)

`tpmEnabled: true` on a `VMClass` requires a `VMImage` whose install mode is
not `Immediate`, unless the image declares first-boot sealing (a plain
`Immediate` image is still refused). An `Immediate` image is installed once
into a template, so without first-boot sealing every clone would share one
sealed disk.

- Enforced in `crates/banlieue-controller/src/reconciler/virtualmachine.rs`
  (`image_class_mismatch`), before scheduling. An image with no install
  template (a `Template` or `BackingFile` source) counts as `Immediate` and
  is rejected.
- `Manual` is accepted. It is an operator's assertion that the image
  installs per VM, and banlieue cannot check it.
- No admission policy enforces this. Admission cannot see the `VMClass` and
  the `VMImage` together, so the check is in the controller. **Unit tests
  only** (`virtualmachine_tests.rs`).
- **First-boot sealing (on unless the controller runs with
  `--enable-first-boot-sealing=false`; more details
  [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0088-first-boot-sealing-for-immediate-images.md)).** An
  `Immediate` image that declares
  `spec.firstBootSealing` is accepted: its template carries the sealing
  policy and no key material, and each clone seals the listed partitions to
  its own vTPM on its first boot (Kairos `encrypt-pending`). The guarantee
  above still holds, because nothing sealed is ever copied; only the install
  is shared. `firstBootSealing` without `tpmEnabled` is refused, and with the
  flag off any VM of such an image is refused with
  `FirstBootSealingDisabled`. Each clone's `GuestReady` waits for the guest
  to report every listed partition sealed. Needs Kairos v4.4.0 or later in
  the image. **Verified live** on vSphere end to end (2026-10-22, an `iso`
  build), and for the raw `cloudImage` that libvirt uses at the image level:
  clones of one raw image, each with its own swtpm, sealed on first boot,
  unlocked on reboot and, with no TPM, halted fail closed (2026-10-26),
  then through banlieue on libvirt the
  same day: a `GuestReady` pool of `tpmEnabled` members whose
  `LibvirtMachine`s recorded `sealedPartitions: [COS_PERSISTENT]` and an EK
  certificate, warm in 125 s.

With `installMode: Deferred`, the image is never installed into a shared
template. Each VM boots the installer on an empty OS disk, and the installer
encrypts that disk to the VM's own vTPM.

## vSphere

| Step | What the code does | Verified by |
| --- | --- | --- |
| Create | Every VM is a clone of a template, cloned **powered off** (`client/vim.rs`, `clone_vm`) | Unit tests against the fake client |
| vTPM | After the clone and before first power-on, `add_tpm_device` reconfigures the VM with a **new** `VirtualTpm` device; vCenter generates its EK certificate (`vspheremachine.rs`, `ensure_vm`) | Unit tests (`vspheremachine_ensure_tests.rs`: attach before power-on) |
| Template | Templates banlieue builds carry no vTPM: the only `VirtualTpm` constructor is the per-clone add | Code reading |
| Deferred | For a non-`Immediate` image, the template is left uninstalled with the installer attached; each clone installs at first boot | One manual live run, one VM, 2026-09-04. Not automated |
| EK certificate | Read host-side from the `VirtualTpm` device and published on the infra CR; read from the raw `config` document, since the typed decode fails on a VM carrying a vTPM | One live run, three VMs, 2026-10-22 |
| First-boot sealing | For an `Immediate` image with `firstBootSealing`, the clone gets its vTPM before first power-on as above; the guest seals on first boot and reports `guestinfo.banlieue.sealed`, which gates `GuestReady` | Unit tests; one live run end to end, 2026-10-22 (an `iso` build) |

!!! warning "Hand-built templates"
    vSphere's default clone behaviour **copies** a source VM's vTPM,
    including its secrets. banlieue sets no TPM provision policy
    on the clone and does not check whether a template already has a vTPM.
    A template built outside banlieue that carries a vTPM would pass its
    vTPM to every clone, including clones with `tpmEnabled: false`. Use only
    templates banlieue built, or confirm the template has no vTPM device.
    What vCenter does when `add_tpm_device` runs on a clone that already has
    one is **unverified**.

## libvirt

| Step | What the code does | Verified by |
| --- | --- | --- |
| Create | No clone operation. `Deferred`: a new **empty** qcow2 OS disk. `Immediate`: a qcow2 overlay on the imported image (`libvirtmachine.rs`, `ensure_disks`) | Unit tests |
| vTPM | `<tpm model='tpm-crb'><backend type='emulator' version='2.0'/></tpm>` with no carried state (`xml/domain.rs`, `render_tpm`). libvirt generates a new domain UUID on first define, and swtpm keys its state by that UUID | Unit tests. The swtpm-by-UUID state path is from libvirt behaviour, **not independently verified here** |
| Delete | Undefine always passes `VIR_DOMAIN_UNDEFINE_TPM`, so the swtpm state is removed with the domain (`banlieue-libvirt/src/procs.rs`) | Unit tests |
| EK certificate | Read out of the guest with `guest-file-read`, and rejected unless its subject CN is `<domain-name>:<domain-uuid>` (`guest.rs`, `ek_cn_matches` in `banlieue-provider-sdk/src/ek.rs`) | Live, **one domain**: `make libvirt-ek-live-test` (`tests/live_ek.rs`) |
| Deferred sealing | Installer on an empty disk | Live, a pool: a `Deferred`, `tpmEnabled` member installed, reported, had its installer ejected and its EK published, `GuestReady` in 158 s (2026-10-12, roadmap 17) |
| Cross-member isolation | A sealed disk opens only with its own vTPM | Live: `make libvirt-sealing-isolation-e2e` (`tests/e2e_sealing_isolation.rs`, roadmap 18 phase B), green 2026-11-04 |

## Cloud Hypervisor

| Step | What the code does | Verified by |
| --- | --- | --- |
| Create | `Deferred`: an empty OS disk with the installer attached as a second disk (`plan.rs`) | Unit tests |
| vTPM | swtpm state in `state_root/tpm/<host uid>`, **wiped before manufacture** because host uids are reused (`hostfs.rs`, `reset_tpm_state`), then manufactured once per machine with a VMID of `<machine-name>:<uid>` (`plan.rs`, `machine.rs`) | Unit tests; live, **one machine**: `make ch-vtpm-e2e` (`tests/e2e_vtpm.rs`) |
| EK certificate | Written by host-side manufacture and published from the host files, not reported by the guest | Same live test, asserts `ek_cn_matches` |
| Deferred sealing | The guest installs and encrypts at first boot | Live, one machine: `make ch-deferred-e2e` (`tests/e2e_deferred.rs`, checks for LUKS on the disk). Both recorded passing 2026-09-27 |
| First-boot sealing | An `Immediate` image with `firstBootSealing`: the guest's own reflinked or copied `os.raw` and a fresh swtpm; the guest seals on first boot and reports `sealed=` over vsock, which gates `GuestReady` | Live, a pool: `make ch-pool-claim-e2e` with `GuestReady`, every member `sealedPartitions: [COS_PERSISTENT]`, warm in 125 s; a machine with no vTPM reported `FirstBootSealingTimeout` (2026-10-28) |
| Cross-member isolation | A sealed disk opens only with its own vTPM: each clone's key is sealed to its own swtpm, though every clone of one image has the same LUKS header UUID | Live: `make ch-sealing-isolation-e2e` (`tests/e2e_sealing_isolation.rs`, roadmap 18 phase B). A sealed member's disk, copied to a machine with a fresh vTPM, never unlocked and timed out; the original unlocked again under its own (2026-10-31) |
| Host uid uniqueness | How a host uid is allocated uniquely per machine | **Not verified** in this review |

## Proxmox

| Step | What the code does | Verified by |
| --- | --- | --- |
| Create | A full clone of a template. There is no `Deferred` path: the provider has no create-from-ISO | Unit tests against the fake client |
| vTPM | With `tpmEnabled`, the provider adds a new `tpmstate0` disk to the clone, but only when the clone has none (`banlieue-provider-proxmox/src/config.rs`) | Unit tests |

!!! warning "Templates with a `tpmstate0`"
    A template that already carries a `tpmstate0` disk passes it to every
    full clone, and the provider then adds none. Use templates with no
    vTPM state.

## What no test proves yet

No test on any provider creates **two** VMs from the same template or image
and asserts that their EK certificates differ. The per-VM CN check (libvirt,
Cloud Hypervisor) makes a copied certificate fail for the second VM, which
is strong evidence, but it is not the two-VM test the guarantee calls for. That
test is a candidate change in the alignment report.
