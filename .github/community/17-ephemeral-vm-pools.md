# 17: Ephemeral, single-use VM pools (AI agent sandboxes)

> **Goal.** A consumer asks for a VM for one identity and gets one in seconds:
> already installed, disk sealed to its own vTPM, never used by anyone else,
> destroyed when the identity is done with it. On vSphere first, with nothing
> in the design that blocks libvirt or Proxmox.
>
> **Stop condition.** `kubectl apply` of a `VirtualMachineClaim` against a warm
> `VirtualMachinePool` binds in under 5 seconds to a member that (a) reports
> `GuestReady`, (b) has no install media attached, (c) publishes its vTPM EK
> certificate, and (d) is gone from vCenter within one reconcile of the claim
> being deleted or expiring. A nightly `VMImage` rebuild rolls the warm set
> without `status.available` dropping below `warmReplicas`.

Baseline when written: `badc698` (2026-09). Re-based onto `8360e19`
(2026-09-18) when it landed in the repo; the deltas from that re-base are in
[Repo reality](#repo-reality-at-8360e19) below, and they change the running
order.

## Repo reality at `8360e19`

Three things differ from what the phase bodies below assume. They are
recorded here rather than edited into each section, so the original reasoning
stays readable.

1. **First live target is libvirt, not vSphere.** Maintainer decision
   (2026-09-18). Every phase below that says "vCenter" has a libvirt
   equivalent called out in phase D; the pool and claim layers (B1, B2) are
   backend-neutral and unchanged.
2. **The libvirt machine path is half-built.** As written, there was neither
   a `LibvirtMachine` CRD nor any domain procedure —
   `crates/banlieue-libvirt/src/procs.rs` had connect, network listing and
   storage volumes only. **Updated 2026-09-19:**
   [ADR-0050](../../docs/adr/0050-libvirtmachine-domain-lifecycle.md)
   (Accepted 2026-09-19) brought the domain lifecycle (lookup, define, create, shutdown, destroy, undefine
   — always `MANAGED_SAVE|NVRAM|TPM` — get_state, interface_addresses, with a
   live lifecycle test), and the `LibvirtMachine`/`LibvirtMachineTemplate`
   CRDs now exist and generate.
   **What phase D still needs is `reconciler/libvirt_machine.rs`** — plus
   the NoCloud cloud-init ISO and the deletion finalizer. The CRD, the
   `xml/` domain builder and the wire procedures are all in place; nothing
   drives them from a CR yet.
   **Phase D remains a prerequisite of live-testing anything here**: a pool
   whose members cannot be realised on the backend tests nothing.
3. **ADR numbering (resolved 2026-09-19).** `0041` and `0042` had each been
   used twice. The collisions are gone: the earlier-dated Accepted file kept
   each number, and the two this roadmap cites were renumbered —
   trusted-boot/UKI is now **ADR-0051**, Instant Clone is now **ADR-0052**.
   Every reference in this document has been updated accordingly.

   **Numbers 0043–0049 remain reserved by this roadmap** (phase table below)
   and are still free in `docs/adr/`. With 0050–0052 taken, an ADR *unrelated
   to this roadmap* starts at **0053**.

## Fixed constraints (not up for re-litigation here)

| Constraint | Source |
|---|---|
| One VM per identity. No multiplexing identities behind a shared guest kernel. | design decision |
| TPM-sealed Kairos partitions are mandatory, so `installMode: Deferred` is mandatory. Encryption is install-phase-only in Kairos; an `Immediate` template clone can never be encrypted per-VM. ADR-0088 (implemented 2026-10-22, Accepted 2026-10-26 once Kairos v4.4.0 shipped first-boot sealing and its fixes) lifts this for an `Immediate` image that declares `firstBootSealing`; it is on by default, `--enable-first-boot-sealing=false` turns it off, and Cloud Hypervisor joined on 2026-10-28 (ADR-0112: a sealed `GuestReady` pool warmed in 125 s, refill 110 s, against 341 s for one `Deferred` install). On libvirt a sealed `GuestReady` pool warmed in 125 s, refill 126 s (2026-10-26), against 158 s `Deferred`. | ADR-0040, ADR-0088 |
| No Instant Clone. Incompatible with a vTPM on the fork source. | ADR-0052 |
| Trusted Boot/UKI is experimental on vSphere: about 3 minutes of silent stalls per boot. Sandboxes use the classic GRUB image until section 0 says otherwise. | ADR-0051 |
| CR-to-CR only. Pools create `VirtualMachine`s; they never talk to a provider. | 01-DECISIONS |
| No nested virtualization. | environment |

Consequence: the only way to get low claim latency is to pay the Deferred
install ahead of demand. That is what a pool is.

---

## 0. Deferred: test a super-slim Kairos image

> **Status: deferred, 2026-09-18; still not run as of 2026-10-13.** The
> blocker named below is gone (swtpm has been set up on the libvirt hosts
> since 2026-09-23, phase A5), so this is now only waiting for a day of
> work. As written at the time: Not being run now. The libvirt hosts this
> roadmap is first being tested against have no vTPM (swtpm) configured yet,
> and the experiment's two rows that matter (UKI boot stall, Deferred install
> time) are both measured on a TPM-enabled, Trusted Boot guest. Revisit once
> swtpm is set up per phase D, or once there is vSphere time to spare — it is
> a day of work and it is independent of every phase below.
>
> **What deferring costs.** Sandboxes stay on the classic GRUB image, which
> was already the plan (ADR-0051). The sizing in phase B keeps using measured
> install time rather than a slimmed one, so `warmReplicas` is sized
> pessimistically. Nothing below is blocked.

The experiment, for when it is picked back up: it changes two numbers the rest
of this roadmap is sized around — the UKI boot stall and the Deferred install
time.

### 0.1 Can Kairos build a UKI that does *not* embed the whole rootfs?

No. There is no flag for it, and it is not an oversight.

`auroraboot build-uki` unpacks the source image, copies the kernel out, and
then builds the initramfs **from the entire remaining rootfs**
(`createInitramfs(sourceDir, ...)` in the build-uki action). `--output-type`
(`iso`, `container`, `uki`) only changes the wrapper around the same `.efi`.
`--overlay-rootfs` adds to the rootfs, `--overlay-iso` adds to the ISO
filesystem, `--single-efi-cmdline` / `--extend-cmdline` change cmdlines. None
of them changes what goes in the initrd. In Kairos Trusted Boot the signed,
measured unit *is* the operating system, which then runs from RAM.

What upstream offers instead:

1. **A smaller rootfs.** Kairos's own `-uki` artifacts drop kernel modules and
   firmware to land around 200 to 300 MB, because many EFI firmwares refuse
   files over 300 to 400 MB, and the project has seen hard limits around
   800 MB to 1 GB.
2. **Signed sysexts.** Anything that is not needed to reach the real system
   goes in a `*.sysext.raw`, signed with the same db key as the UKI, verified
   under Trusted Boot, and overlaid on `/usr` after boot. This is the only
   supported way to ship bulk *outside* the UKI while keeping it verified.
3. **Hadron**, Kairos's own minimal base, built for exactly this.

The model you are describing (small UKI with kernel plus a normal initrd, and
a dm-verity rootfs partition whose root hash is on the signed cmdline) is
systemd's reference design and what `ukify` plus `mkosi` produce. It is not
something Kairos builds today. Adopting it means leaving `kairos-agent
install`, upgrades, and `kcrypt` behind, so it is out of scope here.

### 0.2 Why size is the prime suspect for the 3 minute stall

ADR-0051 recorded multi-minute silence at shim → systemd-boot → UKI with no
vTPM traffic and no disk I/O in `vmware.log`. That is what firmware-side
hashing looks like: under Secure Boot the firmware Authenticode-hashes the
whole PE image before running it, then the stub measures its sections into
PCR 11, all at EFI speed, all in guest memory after the file has already been
read. Time should scale with UKI bytes. This test confirms or kills that
hypothesis with two data points.

### 0.3 Baseline: measure what you have

```bash
# UKI size inside the current ISO
mkdir -p /tmp/iso && sudo mount -o loop,ro current-uki.iso /tmp/iso
sudo mount -o loop,ro /tmp/iso/efiboot.img /tmp/esp 2>/dev/null || true
find /tmp/iso /tmp/esp -iname '*.efi' -size +20M -exec ls -lh {} \;
```

On a VM booted from it, let systemd split the time for you. With systemd-boot
on EFI this reports firmware and loader separately from kernel and initrd:

```bash
systemd-analyze
# Startup finished in 1min 52s (firmware) + 48s (loader) + 3.1s (kernel) + ...
systemd-analyze blame | head -20
sudo tpm2_eventlog /sys/kernel/security/tpm0/binary_bios_measurements | grep -c EventNum
```

`firmware` + `loader` is the number to beat. If it is most of the 3 minutes,
the guest kernel is not the problem and no amount of serial-console reading
will find it.

For wall-clock confirmation from outside the guest, add the file-backed serial
port ADR-0051 already planned, before first power-on:

```bash
govc device.serial.add -vm "$VM"
govc device.serial.connect -vm "$VM" -          # "-" = file-backed, in the VM's log dir
govc vm.power -on "$VM"
govc datastore.tail -f "$VM/serialport-9000.log" | ts '%H:%M:%.S'
```

Record: power-on to first kernel line, first kernel line to login.

### 0.4 Build the slim image

Two variants. Build both; the comparison is the experiment.

**Variant A, Hadron core.** Note ADR-0051: a Hadron image failed to boot
cleanly once on this vCenter and was not diagnosed. Treat a repeat as a
finding, capture serial, move on to variant B.

```dockerfile
# Dockerfile.hadron-slim   (pin all three tags to current releases)
FROM quay.io/kairos/kairos-init:v0.6.8 AS kairos-init
FROM ghcr.io/kairos-io/hadron-trusted:v0.0.1-beta2 AS base
ARG VERSION
# No --provider: a sandbox needs no k3s/k0s in the measured image.
RUN --mount=type=bind,from=kairos-init,src=/kairos-init,dst=/kairos-init \
    eval /kairos-init -l debug -s install --trusted true --version \"${VERSION}\" && \
    eval /kairos-init -l debug -s init    --trusted true --version \"${VERSION}\"
```

**Variant B, your current Debian base, stripped.** Same `vm-build` Dockerfile,
plus a final layer:

```dockerfile
# after kairos-init has run
RUN apt-get remove -y --purge 'linux-firmware*' 'firmware-*' || true && \
    apt-get autoremove -y --purge && \
    rm -rf /usr/share/doc /usr/share/man /usr/share/locale /usr/share/info \
           /var/lib/apt/lists/* /var/cache/* /usr/lib/x86_64-linux-gnu/dri && \
    KVER="$(ls /lib/modules | head -1)" && cd "/lib/modules/${KVER}/kernel" && \
    rm -rf sound drivers/gpu drivers/media drivers/net/wireless drivers/bluetooth \
           drivers/infiniband drivers/staging drivers/isdn drivers/usb/gadget \
           drivers/net/ethernet/{mellanox,intel,broadcom,chelsio,qlogic,netronome} \
           net/mac80211 net/wireless net/bluetooth fs/{btrfs,xfs,ocfs2,gfs2,ceph,nfs,nfsd,cifs,smb} && \
    depmod -a "${KVER}"
```

Do **not** strip these. The first four are how a Deferred install finds its
own ISO; losing them produces an installer that boots and then cannot see its
source:

| Keep | Why |
|---|---|
| `sr_mod`, `cdrom`, `isofs` | the install ISO is a CD-ROM |
| `ahci`, `ata_piix`, `libata` | the controller that CD-ROM hangs off |
| `vmw_pvscsi`, `sd_mod`, `nvme` | the target disk |
| `vmxnet3`, `vmw_vmci`, `vmw_vsock_vmci_transport`, `vmw_balloon` | vSphere guest basics, guestinfo |
| `dm_mod`, `dm_crypt`, `tpm_crb`, `tpm_tis`, `efivarfs` | `kcrypt` and the vTPM |
| `loop`, `squashfs`, `overlay`, `ext4`, `vfat`, `nls_*` | Kairos boot and install |
| `virtio_*`, `virtio_scsi`, `virtio_net` | keep now, so the same image serves libvirt/Proxmox in phases D/E |

Build, then look at the number that matters before going anywhere near
vCenter:

```bash
docker build -f Dockerfile.hadron-slim -t sandbox-slim:0.1.0 --build-arg VERSION=0.1.0 .
docker run --rm sandbox-slim:0.1.0 du -xsh / 2>/dev/null     # rootfs ~ UKI initrd before compression

docker run -v /var/run/docker.sock:/var/run/docker.sock \
  -v "$PWD/build":/output -v "$PWD/keys":/keys \
  quay.io/kairos/auroraboot:v0.27.0 build-uki \
  --output-dir /output/ --public-keys /keys \
  --tpm-pcr-private-key /keys/tpm2-pcr-private.pem \
  --sb-key /keys/db.key --sb-cert /keys/db.pem \
  --output-type uki sandbox-slim:0.1.0                         # bare .efi: fastest way to read the size
ls -lh build/*.efi
```

Target: **under 300 MB**. Then rebuild with `--output-type iso` for the boot
test. Build the classic (non-UKI) ISO from the same slim rootfs too
(`kairos-init ... --trusted false`, `auroraboot build-iso`): that one is what
phases A to C actually run on, and its install time is the pool's refill time.

### 0.5 Test matrix

Same VMClass, same datastore, same host, `tpmEnabled: true`, three runs each.

| # | Image | Measure |
|---|---|---|
| 1 | current UKI (baseline) | `systemd-analyze` firmware + loader; wall clock to login |
| 2 | slim UKI | same |
| 3 | current classic ISO, Deferred install | power-on → `guestinfo.banlieue.phase=installed` |
| 4 | slim classic ISO, Deferred install | same |

Through banlieue this is two extra `VMImage` objects (copy example 14 for UKI,
example 13 for classic, point `source.url` at the slim OCI ref) and four
`VirtualMachine`s.

### 0.6 Reading the result

- **Row 2 much faster than row 1, roughly in proportion to size.** Firmware
  hashing confirmed. The slim UKI is the fix; move anything else you need
  into signed sysexts. Trusted Boot comes back on the table for sandboxes,
  and with it measured boot for attestation (phase F gets stronger).
- **Row 2 about the same as row 1.** Size is not it. The serial log from 0.3
  now says which stage owns the time; file upstream with that log. Sandboxes
  stay on classic GRUB.
- **Row 4 vs row 3.** Whatever this ratio is, it multiplies straight into
  `warmReplicas` (see sizing in phase B). Install time is dominated by copying
  the image into active, passive and recovery, so expect it to track rootfs
  size closely.

---

## Phases

Order is the critical path. A2 gates B; nothing else gates anything —
*for correctness*. For **live testing**, phase D also gates everything,
because until `LibvirtMachine` exists a pool member is a `VirtualMachine` no
provider can realise (see [Repo reality](#repo-reality-at-8360e19)).

| Phase | What | ADR | Status |
|---|---|---|---|
| 0 | Slim image experiment | none (no code) | ⏸️ deferred, not run. The original reason (no vTPM on the libvirt hosts) is gone: swtpm has worked there since A5 (2026-09-23), so only the day of work is missing |
| A2 | `GuestReady`: the installed guest reports in | 0043 | ✅ **Closed on every backend** (Cloud Hypervisor 2026-09-27, below in G; libvirt 2026-10-12). **vSphere closed end-to-end 2026-09-23**: a real `Deferred`, `tpmEnabled` VM ran `vmware-rpctool info-set guestinfo.banlieue.phase installed` at boot, `guest_info` read it back, and `GuestReady=True reason=GuestAnnounced` showed up correctly mirrored onto `VirtualMachine`. Getting there found and fixed three code bugs (tokio runtime flavor, `vim_rs`'s `VimAny` decode, a `_value` wrapper-field mismatch) plus one deployment gap (the live `VSphereMachine` CRD was never regenerated for the new `guestInstalled` field, so status patches 500'd — fixed with `make crds` + `kubectl apply`). **libvirt closed end-to-end 2026-10-12**: a Kairos Debian `Deferred`, `tpmEnabled` member installed, booted the installed disk, wrote the marker, had its installer ejected and its EK certificate published, and reached `GuestReady` in 158 s; the pool e2e passed with `GuestReady`. Getting there found and fixed a libvirt boot-order deadlock (installer before disk; ADR-0044 amended) |
| A4 | Detach install media once installed | 0044 | ✅ landed 2026-09-23 (libvirt) — `virDomainUpdateDeviceFlags` (proc 174) ejects the cdrom when `guestInstalled` flips, **before** `GuestReady` is published, so a pool can never bind a member with media attached. Sticky `installMediaDetached`; the ISO is also suppressed from the redefined domain XML. vSphere half deferred for want of a vCenter *(2026-11-27, against the tree: the code exists, `VSphereClient::eject_install_media` in `crates/banlieue-provider-vsphere/src/client/mod.rs` and the sticky `install_media_detached` in `reconciler/vspheremachine.rs`; a live vCenter run of the eject is not recorded here)*. **Verified live against a real libvirtd 2026-09-23** — a CONFIG-only eject of a real cdrom was accepted *and applied* |
| A5 | vTPM EK certificate in machine status | 0045 | ✅ landed 2026-09-23 (libvirt; vSphere code-only) — published on the infra CR, mirrored through `VirtualMachine` onto a bound claim. **The design in phase D below was wrong**: swtpm persists no host-side copy of the certificate, so on libvirt the guest exports it to `/run/banlieue/ek.pem` and banlieue reads it with ADR-0043's read-only path (never `guest-exec`). Subject CN is checked against `<domain-name>:<domain-uuid>`, and for a `tpmEnabled` machine publication **gates `GuestReady`**, the same ordering ADR-0044 uses. The *mechanism* is verified against a real host — certificate read out of NV `0x01c00002` of a live domain, CN confirmed as `<name>:<uuid>` — and `tests/live_ek.rs` exercises the shipped path. **2027-01-01:** swtpm's ECC P-384 certificate (NV `0x01c00016`) is exported beside the RSA one and both are published; `live_ek.rs` now requires both and passed against a real swtpm. **Unblocks F** |
| A3 | `tpmEnabled` requires `installMode: Deferred` | 0048 | ✅ landed 2026-09-23 — pure check in `banlieue-controller`, rejected before scheduling so no infra CR is created; `Manual` passes, and an image with **no `template`** is rejected too (a pre-built disk is a pre-laid one) |
| B1 | `VirtualMachinePool` | 0046 | ✅ landed and validated e2e against a real libvirt host — fills, self-heals, rolls, cascades on delete. **Also validated live against a real vSphere-backed pool (2026-09-23)**: a 2-member `GuestReady`-gated `sandbox-pool` (`debian-dev-v0.4.0`, `Deferred`, `tpmEnabled`, `small-dev` class) went apply→`Warm=True` in **130.3s**, both members within 29ms of each other — ~9.6s clone+vTPM+power-on, ~120.7s guest boot/install/announce, bounded by the 30s `NotAnnounced` poll cadence (ADR-0043 Decision 8) then correctly switching to the 300s interval once `GuestReady`. This is the first live confirmation that a `VirtualMachinePool` set to `readiness: GuestReady` actually reaches `Warm` on vSphere, not just that the signal decodes |
| B2 | `VirtualMachineClaim` | 0047, 0132 | ✅ landed: bind/hold/release, TTL expiry, finalizer, nonce (retired 2026-11-05, ADR-0049 amended); a pool is now consumable. A claim may select its pool by label (`spec.poolSelector`, ADR-0132, 2026-11-16), and chooses its member by strategy and host health (`spec.selection.strategy`, ADR-0135, 2026-11-17) |
| C | In-guest agent (separate repo) | own repo | ➡️ moved to [mediatore](https://github.com/firestoned/mediatore) (`mediatore-guest`), with `AgentSandbox` (ADR-0097, mediatore ADR-0008, 2026-10-12) |
| D | libvirt provider: `LibvirtMachine` reconciler | 07 + 0050 + 0054 | ✅ complete — CRD, domain XML, reconciler, NoCloud user-data; roadmap 07 closed |
| E | Proxmox provider, same | amend 06 | ⛔ pool work not started. The provider itself now exists (roadmap 06, ADR-0074/0075, template clone only); the TPM-class create-from-ISO path, `GuestReady`, media detach and EK read below are all open |
| F | Attestation trust anchors, threat model | 0049 | ✅ **banlieue's side complete 2026-09-27** — ADR-0049 Accepted with Decision 10: `Provider.spec.attestation.ekTrustBundle` (a `CABundleSource`, admin-supplied, never discovered; per-backend — vCenter's CA on vSphere, per-host `swtpm_localca` issuer on libvirt), shape-validated at admission (`deploy/admission/provider-attestation-ektrustbundle.yaml`), documented in the claims guide, examples annotated. Threat-model full pass done same day: A-15 (the bundle — zero confidentiality, high integrity), the sandbox workload named as an actor, TB-1 rows for bundle tampering and stale-image members, §7.14 (bundle custody) and §7.15 (vSphere VM Encryption on sandbox storage classes), §8 residues updated. What remains of ADR-0049 — the in-guest agent (Decision 9) and the broker — is deliberately **not banlieue code**: phase C / ADR-0055 |
| G | Cloud Hypervisor backend, same | 09 + 0060–0065 | 🔶 **Prerequisites landed and verified live 2026-09-27** (roadmap 09): A2's `GuestReady` over vsock (the installed system runs `systemd-notify`, no extra package), A4's eject (`vm.remove-device`, and a per-machine installer copy deleted after it), A5's EK certificate read host-side where it was minted, A3 unchanged (controller-side), all through `make ch-deferred-e2e`. **Pool verified live 2026-10-09** on two hosts at once: `GuestReady` pool `Warm` in 90 s, refills in 80 s and 100 s (vSphere: 130.3 s); claim, release and replacement pass. Re-verified 2026-10-12 with the reviewed vTPM fix: `Warm` in 115 s and 110 s, all ten installs reported. Spreading members across hosts is **done** (ADR-0098, 2026-10-13, released in v0.4.3). **Open:** the vTPM response-timeout fix landing upstream (cloud-hypervisor issue 9053, PR 9054), or a published patched VMM; stock v53.0 fails about 1 install in 6 |

Per `rules/architecture-driven-development.md` each ADR lands before its
code. Skeleton decisions are below so the ADRs are an hour each, not a day.

### A2: `GuestReady` (ADR-0043)

**Problem.** `provisioned=true` fires when `CloneVM_Task` + power-on succeed.
For a Deferred image that is the moment the install *starts* (ADR-0040
Decision 4 documents the gap and defers it). A pool that trusted it would
hand out VMs mid-install.

**Why not VMware Tools heartbeat.** The live installer environment can run
Tools too. A heartbeat proves a guest is up, not that it is the installed one.
The same objection sinks a `qemu-guest-agent` ping, a DHCP lease and an open
SSH port: all are satisfied by the installer while it is still overwriting
the disk.

**Landed 2026-09-20, libvirt only.** `common::condition_types::GUEST_READY`,
`LibvirtMachineStatus.guestInstalled` (sticky), the marker read in
`crates/banlieue-provider-libvirt/src/guest.rs`, and conditional mirroring in
`status_mirror.rs`. The libvirt transport needed a **second RPC program** —
`virDomainQemuAgentCommand` lives in `0x2000_8087`, not the remote program —
verified against a real libvirtd in
`crates/banlieue-libvirt/tests/live_libvirtd.rs`
(`qemu_agent_program_is_understood_by_real_libvirtd`), which asserts libvirtd
returns a *semantic* error rather than a protocol one.

Two things beyond the skeleton: the mirror publishes `GuestReady` **only when
the provider does**, because `readiness_signal_absent` decides by condition
type and a blanket `False` would turn "this will never warm" into "wait
longer"; and `examples/16-cloud-config-guest-phase.yaml` keeps the vSphere
stanza commented out so nobody announces into a channel nothing reads.

**Still open:**

1. ~~**The read path is unverified against a real guest agent.**~~
   **Closed 2026-09-21.** `tests/live_guest.rs` passes against a real
   host: agent ping, `guest-file-open`/`read`/`close`, and both halves of
   the tri-state (`NotAnnounced` with the marker absent, `Installed` once
   it is written through the agent).

   The unlock was to stop waiting for an image that ships
   `qemu-guest-agent` — neither the Kairos build nor Debian's
   `genericcloud` does — and have the test **install it at boot through
   the NoCloud seed** (ADR-0054). Any cloud-init image that can reach a
   package mirror now works.

   The first green run cost two real bugs, neither of which any offline
   test could have found:

   - **Overlays declared `raw` over a `.qcow2` backing image.**
     `ensure_disks` passed the constant instead of calling
     `backing_format()` — a function that existed, was documented and was
     unit-tested, but was never called. libvirt does not probe a backing
     file, so it accepted the lie and every guest read a qcow2 header as
     its partition table. Nothing booted, and nothing said so: the
     pool/claim e2e uses `InfrastructureReady`, which fires when the
     *domain* runs, not when the *guest* boots.
   - **`probe_guest` conflated "no marker" with "no agent."** libvirtd
     turns an agent-level error into an RPC fault rather than an `Ok`
     carrying JSON, so a marker that did not exist yet read as
     `AgentUnreachable` — inverting the requeue cadence Decision 8 rests
     on, for the entire install window of every Deferred member. It now
     pings to classify the failure.

   ~~What this still does **not** prove: that a real Kairos/immucore
   `Deferred` install writes the marker at the right *moment* — that its
   `/run/cos/active_mode` guard keeps it out of the live installer. That
   needs an image built with the phase layer and is a separate gap.~~
   **Closed 2026-10-12.** A Kairos installer on Debian 13
   (`scripts/build-kairos-debian-iso.sh` with
   `EXTRA_PACKAGES="tpm2-tools openssl"`, so `qemu-guest-agent` plus the
   EK tools), `installMode: deferred`, a `tpmEnabled` class, and the
   install, phase and EK stages as user-data. The first run found a real
   bug: the domain booted the installer before the disk, so after a
   completed install (2.78 GiB on the disk) the guest came back up in the
   live installer (`cdroot`, `/run/cos/live_mode`) and never wrote the
   marker. Every earlier libvirt pool run used images that install
   nothing, so none could see it. Fixed by booting the disk first, the
   installer only while the disk is empty (ADR-0044, amended 2026-10-12;
   `xml/domain.rs`). With the fix, a member reached `GuestReady` 158 s
   after creation with `guestInstalled` and `installMediaDetached` set and
   its EK certificate (`CN=<domain>:<uuid>`, issuer `swtpm-localca`)
   published and mirrored onto the `VirtualMachine`; the pool e2e's
   claim/release and pool-deletion tests passed with `GuestReady`
   (`BANLIEUE_E2E_READINESS`/`BANLIEUE_E2E_USER_DATA`, added to the libvirt
   suite for this).
2. ~~**The vSphere half** (`guestinfo.banlieue.phase` read from
   `config.extraConfig`), deferred for want of a vCenter to verify
   against.~~ **Implemented and verified live 2026-09-22:**
   `VSphereClient::guest_info`, `VSphereMachineStatus.guestInstalled`, and
   `GuestReady` publication from `refresh_power_state`
   (`crates/banlieue-provider-vsphere/src/guest.rs` and
   `reconciler/vspheremachine.rs`). The first live run against a real
   vCenter found three real bugs, all fixed:
   - Every `live_vcenter.rs` test panicked on teardown
     ("can call blocking only when running on the multi-threaded
     runtime") — plain `#[tokio::test]`'s single-threaded runtime vs.
     `vim_rs`'s teardown needing multi-threaded. `#[tokio::test(flavor =
     "multi_thread")]` on all three tests.
   - `guest_info`'s first cut broke every subsequent reconcile of an
     already-provisioned `VSphereMachine`: fetching the whole `config`
     property and decoding it as the typed `VirtualMachineConfigInfo`
     failed, because `vim_rs`'s `VimAny` deserializer only handles the
     polymorphic `{"_typeName": ...}` shape and a real vCenter sends a
     bare-string `OptionValue.value` for some entries. Fixed by parsing
     the raw JSON by hand instead of through `vim_rs`'s typed decode
     (`extra_config_value_from_raw_json` in `client/vim.rs`).
   - A key known to be set (`guestinfo.network.hostname`) still read back
     `None` after that fix: the real wrapper is `{"_typeName": "string",
     "_value": "..."}` — underscore-prefixed `_value`, not the bare
     `value` first assumed.

   `guest_info_reads_extra_config_against_real_vcenter` in
   `tests/live_vcenter.rs` now asserts both — that reading succeeds, and
   that a known-set key actually round-trips non-empty.

   **Closed end-to-end 2026-09-23.** Rebuilt `debian-tpm-dev-v0.4.0` with
   the vSphere stanza of `examples/16-cloud-config-guest-phase.yaml`
   uncommented, recreated the VM, and confirmed live: the guest ran
   `vmware-rpctool info-set guestinfo.banlieue.phase installed` at boot,
   `guest_info` read it back, and `VSphereMachine.status` showed
   `guestInstalled: true` / `GuestReady=True reason=GuestAnnounced`,
   correctly mirrored onto `VirtualMachine`. One more bug on the way: the
   live cluster's `VSphereMachine` CRD had never been regenerated for the
   new `guestInstalled` field, so every status patch 500'd with
   `.status.guestInstalled: field not declared in schema` — a deployment
   gap (binary shipped, CRD didn't), not a code defect. Fixed with
   `make crds` + a dry-run-verified `kubectl apply` of the regenerated
   CRD (one additive optional field).

Side finding, which retires an earlier suspicion: a qcow2 overlay over a
**raw** backing volume *does* boot. The guest reached the network in
`live_guest.rs`, so the "BackingFile does not boot" note recorded earlier
was an artefact of that test's upload path, not of the shipped one.

**Decision.**
1. The installed system writes `guestinfo.banlieue.phase=installed` on every
   boot, from a cloud-config `boot` stage guarded on immucore's
   `/run/cos/active_mode` / `passive_mode` sentinels (so it never runs in the
   live installer or recovery). See `examples/16-cloud-config-guest-phase.yaml`.
2. New `VSphereClient::guest_info(vm, key)`; reads `config.extraConfig`.
3. `VSphereMachineStatus.guestInstalled: Option<bool>`, sticky once true
   (the runtime guestinfo value does not survive a power cycle, and a stopped
   VM has not become uninstalled).
4. New shared condition type `GuestReady` in `common::condition_types`,
   mirrored to `VirtualMachine` by `status_mirror.rs`. `Ready` does **not**
   start depending on it: that would change the meaning of `Ready` for every
   existing `Immediate`-mode VM whose image has no phase stage.
5. While `guestInstalled != true`, requeue at `REQUEUE_DEFAULT_SECS`, not
   `REQUEUE_LONG_SECS`.

This is a liveness signal from a fresh, unclaimed guest. It is not an
integrity signal and must never be read as one. Backend-neutral by design:
libvirt and Proxmox will satisfy the same condition from `qemu-guest-agent`
(`guest-exec` of a marker check, or simply `guest-ping` plus a marker file
read), with no change to anything above the provider.

Code: `crates/banlieue-provider-vsphere/src/guest_state_additions.rs`
sections 1 to 4, including the tested `next_guest_step` ordering function.

### A4: Detach install media (ADR-0044)

A Deferred clone keeps the ISO attached forever today (`clone_vm` carries the
template's CD-ROM over; only the `Immediate` template build strips it). That
ISO carries the baked cloud-config overlay. A sandbox workload should not be
able to read it.

**Decision.** `VSphereClient::detach_install_media`, called when
`guestInstalled` flips true, recorded as `status.installMediaDetached`.
`GuestReady=True` is set only **after** the detach (`next_guest_step`
enforces this), so a pool can never bind a member with media attached.
Refactor `import_iso_template`'s inline remove-CD-ROM block onto the same
`build_remove_cdroms_reconfigure_spec` helper.

Verify live that removing a SATA CD-ROM from a running VM is accepted on your
hardware version. If vCenter insists on powered-off, fall back to disconnect
(`connectable.connected=false`, `startConnected=false`) plus clearing the ISO
backing, which is always hot-safe, and do the real remove at next power-off.

### A5: vTPM EK certificate in status (ADR-0045)

> **Landed 2026-09-23, and the design below is only half right.** The vSphere
> paragraph stands. The libvirt path does **not** exist as this section
> assumed: swtpm persists no host-side copy of the certificate, so the guest
> exports it to `/run/banlieue/ek.pem`
> (`examples/20-cloud-config-guest-ek-certificate.yaml`) and banlieue reads
> it with ADR-0043's read-only `guest-file-open` path — never `guest-exec`,
> which would be host-to-guest RCE acquired to fetch a public key. The
> subject CN is checked against `<domain-name>:<domain-uuid>`, and for a
> `tpmEnabled` machine publication gates `GuestReady`. Verified live:
> `make libvirt-ek-live-test`. Full reasoning in
> [ADR-0045](../../docs/adr/0045-vtpm-endorsement-key-certificate.md).


vCenter issues an endorsement key certificate for each vTPM. vim_rs 0.6
exposes it as `VirtualTpm.endorsement_key_certificate: Option<Vec<Vec<u8>>>`
(DER). Publish it, PEM-encoded, as
`VSphereMachineStatus.tpmEndorsementCertificates`, mirror through
`VirtualMachineStatus`, and from there onto a bound claim.

Recorded **before** the install is even finished (first step in
`next_guest_step`), so the cert-to-VM binding is established while the VM is
still something only banlieue has touched. A verifier then checks: the quote
is signed by an AK certified under this EK; this EK belongs to the VM the
claim is bound to; banlieue created that VM from a known image revision.
Provenance by construction, which is what you have without measured boot.

Public material. No RBAC change beyond what already reads machine status.

### A3: `tpmEnabled` requires `Deferred` (ADR-0048)

ADR-0040 Decision 5 left this open: `tpmEnabled: true` + `Immediate` clones
fine, attaches a vTPM, and silently encrypts nothing. With sandboxes that
silence is a security defect, not a papercut.

**Decision.** In `banlieue-controller`'s `VirtualMachine` reconcile, after
class and image are resolved and before scheduling (the only place both are
known), a pure check:

```rust
/// `Some(message)` when this class/image pairing would attach a vTPM that
/// nothing ever seals to (ADR-0048).
#[must_use]
pub fn image_class_mismatch(tpm_enabled: bool, mode: InstallMode) -> Option<&'static str> {
    (tpm_enabled && mode == InstallMode::Immediate).then_some(
        "VMClass.tpmEnabled requires a VMImage with installMode: Deferred; \
         an Immediate (pre-installed) template cannot be encrypted per VM (ADR-0040)",
    )
}
```

On `Some`, publish `Ready=False`, reason `ImageClassMismatch`, do **not**
create the infra CR, requeue long (the existing VMImage/VMClass watches
re-trigger on fix). `Manual` passes: it is the documented escape hatch.

### B1: `VirtualMachinePool` (ADR-0046)

**Why in banlieue and not a sister project.** It creates nothing but
`VirtualMachine`s and needs nothing but their conditions and labels, so it is
a consumer of the public API either way. It lives in `banlieue-controller`
because pooling a slow-to-provision VM is a generic need (CI runners, VDI,
these sandboxes) and because the image-rollout logic wants the `VMImage`
watch the controller already has. The identity, attestation and agent logic
in phase C is the part that is sandbox-specific, and that stays out.

**Why there is no `VSpherePool`.** Nothing about pooling is provider-specific.
Members are ordinary `VirtualMachine`s; the scheduler and providers do not
know pools exist. A per-provider pool kind would be three reconcilers for zero
behavior, and would be the first place the abstraction leaked. (If what you
want later is the CAPI `MachinePool` infra contract for worker nodes, that is
a different thing with a different name, `VSphereMachinePool`, and a
different roadmap.)

**Decisions.**
- Sizing knobs: `warmReplicas`, `maxReplicas`, `maxSurge`.
- Hygiene: `provisioningTimeoutSeconds` (poisoned members are deleted, never
  repaired), `maxIdleSeconds`, `recycleOnImageChange`.
- Rollout is surge-style: stale warm members are retired only as fresh ones
  become Ready. Image revision = `status.buildArtifact.osArtifactUid`, falling
  back to `metadata.generation`.
- Inline IPv4 range addressing, because ADR-0033 IPAM is deferred and members
  need static addresses now. Gains a `poolRef` alternative when 50 lands.
- `readiness: GuestReady` by default. `InfrastructureReady` exists for
  `Immediate` images and is documented as wrong for Deferred ones.
- Members get `generateName`, not an index. Cattle.
- `.owns(VirtualMachine)` plus a `VMImage` watch mapped to pools by
  `template.spec.imageRef.name`, same shape as the existing VM controller's
  watches. Periodic requeue covers the time-based rules no event announces.

**Sizing.** `warmReplicas ≥ peak claims/min × install minutes`.
`maxReplicas ≥ warmReplicas + peak concurrent claims + maxSurge`. Without that
last term a rollout has to trade warm capacity for replacements; the planner
handles it, but `available` dips. `maxSurge` is a host-protection knob: each
provisioning member is a full OS install's worth of datastore and CPU load on
hosts that are also running claimed sandboxes.

Code:
- `crates/banlieue-api/src/banlieue/virtualmachinepool.rs` (+ tests): both CRDs.
- `crates/banlieue-controller/src/reconciler/pool_plan.rs` (+ 15 tests,
  **compiled and passing**): every decision, no I/O. Six invariants in the
  module doc; the sweep test checks the three that matter most across about
  2,600 combinations.
- `crates/banlieue-controller/src/reconciler/pool.rs`: gather, plan, apply,
  publish.
- `examples/15-virtualmachinepool-sandbox.yaml`. (Landed as
  `examples/18-virtualmachinepool.yaml`, with the claim in
  `examples/19-virtualmachineclaim.yaml`.)

Wiring left to do: `pub mod pool; pub mod pool_plan; pub mod claim;` in
`reconciler/mod.rs`; re-exports in `banlieue-api/src/banlieue/mod.rs`; two
`Controller::new` blocks in `app.rs` following the `VSphereCluster` one;
`crdgen`; RBAC for the two kinds plus `create/delete/patch` on
`virtualmachines`; `getrandom` in `[workspace.dependencies]`; CALM update.

### B2: `VirtualMachineClaim` (ADR-0047)

**The rule.** A member is bound at most once in its life. Release is always
deletion. There is no unbind and no "return to pool".

**Decisions.**
- Bind = JSON merge patch on the member carrying its `resourceVersion`:
  claim label, subject annotations, and `ownerReferences` re-parented from
  pool to claim. Two claims racing for one member get one success and one
  409; the loser picks again. No locks, no leader-only assumptions.
- Pick order: fresh image revision first, then longest-Ready, then name. A
  stale-revision member is still bound if nothing fresh is Ready; its life is
  bounded by the TTL.
- `ttlSeconds` is mandatory. Expiry deletes the member, then the claim.
- Claim finalizer holds until the member is actually gone from the API
  server, which (through ADR-0026's machine finalizer) means gone from
  vCenter. "Claim deleted" must mean "sandbox destroyed".
- A bound member that vanishes makes the claim `Failed`, terminally. A claim
  is never silently rebound to a different VM.
- `status.nonce`: 128 random bits, not secret, for the consumer's attestation
  exchange to echo so quotes cannot be replayed across claims. *Retired
  2026-11-05: never minted since v0.4.14 (ADR-0049, amended), because the
  consumer attests with SPIRE's TPM node attestation instead.*
- The claim carries `subject.issuer` + `subject.id` for audit. It never
  carries a token. `guestinfo` is readable by anyone with vCenter read access
  and by processes in the guest; credentials travel only over the phase C
  attested channel.
- Who may create claims is a Kubernetes RBAC question; a
  `ValidatingAdmissionPolicy` alongside ADR-0007's pins `subject` to the
  authenticated caller for callers that are not the broker service account.

**Landed 2026-09-20.** `crates/banlieue-api/src/banlieue/virtualmachineclaim.rs`
(CRD), `crates/banlieue-controller/src/reconciler/claim_plan.rs` (every
decision, pure) and `claim.rs` (the reconciler: gather, apply, report).
Guide: `docs/src/guides/virtualmachine-claims.md`; example
`examples/20-virtualmachineclaim.yaml` (the pool it claims from is
`examples/19-virtualmachinepool.yaml`).

Two things landed beyond the skeleton above:

- **`Releasing` is a real phase.** The skeleton let expiry jump straight to
  deletion, which left the variant dead and gave a consumer no way to tell
  "being torn down" from "gone". Release now publishes `Releasing` with
  `Released` or `Expired` as the reason, so those three endings are
  distinguishable — they differ in *who* ended the hold.
- **A waiting claim repeats the pool's own diagnosis.** Decision 11 asked
  for "no capacity" and "pool misconfigured" to be distinguishable without
  reading two objects, so `Pending` carries `PoolNotFound`, or
  `NoMemberAvailable` with the pool's `Warm` reason inlined — which is what
  makes a pool stuck on `ReadinessSignalAbsent` visible from the claim.

~~Still open: nothing yet pins `subject` to the authenticated caller.~~
**Closed.** `deploy/admission/virtualmachineclaim-subject-authorization.yaml`
implements Decision 10: `spec.subject.id` is checked against
`request.userInfo.username` (once the cluster's username prefix is applied),
`spec.subject.issuer` against an operator-supplied allowlist in ConfigMap
`banlieue-claim-subject-policy`, with a broker service account exempt from the
id check because handing sandboxes out on behalf of other people is its job.

Note what the split buys and what it does not: the API server vouches for the
username, so the `id` check is a real binding, but nothing can verify which
issuer minted the caller's token — the `issuer` allowlist only stops a claim
naming an issuer the site does not use. That asymmetry is now modelled as
**TB-7** in the threat model, with the `usernamePrefix` operator obligation
recorded alongside it.

**Pool by label, 2026-11-16 (ADR-0132).** `spec.poolRef` is optional beside
`spec.poolSelector`, exactly one of the two (CEL on the CRD); `poolSelector:
{}` is any pool in the claim's namespace, and omitting both is refused rather
than read as "any". The pick ranks the members of every matching pool as one
set, with "current revision" judged against each member's own pool, and
`status.poolRef` records the pool the member came from (the `Pool` column
reads it). A selector that matches nothing waits with `NoPoolMatches`. Example
`examples/27-virtualmachineclaim-pool-selector.yaml`. Verified against a real
API server (kind): `live_claim.rs` (selector bind, no-match reason) and
`live_claim_subject_policy.rs` (a selector claim can be updated but not
retargeted). That run also found a latent bind race, now fixed: the
`resourceVersion` precondition was taken from a fresh GET instead of from the
list the member was picked from, so a second claim could overwrite the first
one's label.

**Member by strategy, 2026-11-17 (ADR-0135).** `spec.selection.strategy` is
`LongestReady` (the default, the order above), `MostAvailable` (the failure
domain with the most Ready members) or `Spread` (the domain where the claim's
subject, issuer and id together, holds fewest, then `MostAvailable`). A
failure domain is `(providerName, failureDomain)` from `status.scheduled`.
Under every strategy a member on a cordoned, `Stale` or unknown host ranks
last; current revision still ranks first, and nothing ever leaves a claim
`Pending` while a member is Ready. The `Bound` message names the strategy and
the domain. Immutable by the claim policy. Example
`examples/29-virtualmachineclaim-spread.yaml`. Unit-tested
(`claim_plan_tests.rs`, `admission_policies.rs`), and verified against a real
API server (kind, 2026-11-17): `live_claim.rs` 11/11 and
`live_claim_subject_policy.rs` 6/6, including the new case that refuses
setting `selection` after creation. Run live across three Cloud Hypervisor
hosts 2027-01-01 (`e2e_pool_spread.rs`, `make ch-pool-spread-e2e`): three
`Spread` claims from one subject took one member on each host, and a fourth
doubled up and said so in its `Bound` message; the same case with
`LongestReady` doubled up at the second or third claim.

### C: In-guest agent (separate repo under `firestoned`)

> **Moved 2026-10-12.** This phase is mediatore's: the in-guest agent is
> `mediatore-guest`, the broker is mediatore, and the `AgentSandbox` request
> object above the claim is a mediatore CRD
> ([ADR-0097](../../docs/adr/0097-api-ends-at-virtualmachineclaim.md),
> mediatore ADR-0008). mediatore's roadmaps track it; the design notes below
> are kept as written. mediatore replaced the nonce-and-quote handshake in
> step 2 with SPIRE's TPM node attestation (mediatore ADR-0018), and banlieue
> retired `status.nonce` to match (ADR-0049, amended 2026-11-05).

Out of banlieue. Baked into the sandbox image via `vm-build` and one
`cloudConfigs` layer. Starts only from the installed system.

1. Boot: generate a keypair and a TPM AK. Never in the image, never before
   install.
2. Listen on mTLS. On connect from the broker: receive `{claim, nonce, JWT}`,
   return a TPM quote over the nonce. Broker verifies against the EK
   certificate in the claim's status (A5).
3. Validate the JWT itself: issuer, audience, expiry, and that `oid` matches
   the claim's `subject.id`.
4. Run the AI agent as a per-lease uid inside nsjail or bubblewrap. Here a
   jail is the right tool: same identity on both sides, so an escape crosses
   no trust boundary. Workspace on the sealed `COS_PERSISTENT`. Egress through
   an allowlist proxy only.
5. On release or TTL: power off. The claim controller deletes the VM.

### D: libvirt (amend roadmap 07)

State at `badc698`: `Provider` and `VMImage` reconcilers and an own-protocol
client exist; there is no `LibvirtMachine` CRD, and `banlieue-libvirt/procs.rs`
has connect and storage procedures but no domain procedures.

Deferred mode makes this provider *simpler* than roadmap 07 assumes: there is
no backing-file template clone at all for TPM classes. Create an empty volume,
attach the ISO the `VMImage` reconciler already uploads, add the TPM, boot.

Add to roadmap 07's task list:
- ~~Domain procedures: define XML, create, destroy, undefine **with
  `VIR_DOMAIN_UNDEFINE_NVRAM | VIR_DOMAIN_UNDEFINE_TPM`** (otherwise swtpm
  state and the vars file leak per deleted sandbox), get state, interface
  addresses.~~ **Done 2026-09-18** (ADR-0050) — `domain_undefine` takes no
  flags parameter and unconditionally passes `MANAGED_SAVE|NVRAM|TPM`, so the
  swtpm/vars leak is closed by construction.
- ~~The `LibvirtMachine` CRD itself (`banlieue-api`).~~ **Done** — both
  `LibvirtMachine` and `LibvirtMachineTemplate` exist and generate.
- ~~The `LibvirtMachine` reconciler in `banlieue-provider-libvirt`
  (`xml/domain.rs`, NoCloud ISO, deletion finalizer).~~ **Done** (ADR-0050,
  ADR-0054); roadmap 07 is closed and the pool e2e runs against it.
- `<tpm model='tpm-crb'><backend type='emulator' version='2.0'/></tpm>`;
  advertise `FEATURE_VTPM`. swtpm state is keyed by domain UUID, so a new
  domain is a new TPM.
- OVMF with a vars template that has no enrolled keys, only if section 0 brings
  UKI back.
- `GuestReady` from `qemu-guest-agent`; `detach_install_media` =
  `virDomainUpdateDeviceFlags` ejecting the cdrom.
- ~~EK certificates: read from swtpm's `swtpm_localca`-issued cert~~ —
  **wrong, corrected 2026-09-23 (ADR-0045).** There is no host-side read.
  libvirt does pass `--createek --create-ek-cert --vmid` to `swtpm_setup`, so
  the certificate is issued; but `swtpm_localca` writes it to a temp directory
  which `swtpm_setup` loads into the vTPM's NVRAM and then deletes.
  `/var/lib/swtpm-localca/` keeps the *issuer* key and a serial counter, not
  the certificates it issued, and no libvirt RPC exposes it. The only readable
  copies are inside the guest, at NV index `0x01c00002` (RSA-2048) and
  `0x01c00016` (ECC P-384, exported too since 2027-01-01), so the guest
  exports them to `/run/banlieue/ek.pem` and banlieue reads that file. The trust anchor is
  still per host (phase F) — it is the `swtpm_localca` issuer certificate.

### E: Proxmox (amend roadmap 06)

**Updated 2026-10-13:** the crate exists (`banlieue-provider-proxmox`,
ADR-0074/0075, roadmap 06) and does template clone only; nothing below is
built. Roadmap 06 assumes template clone; for TPM classes replace that
with create-from-ISO. Rule to write down: **never clone a VM that has a
`tpmstate0` volume**, a full clone copies it, which is ADR-0040's shared-vTPM
problem again. `tpmstate0` v2.0 is added at create. `efidisk0` with
`pre-enrolled-keys=0` only if UKI returns. `GuestReady` from the agent API;
media detach is `ide2: none`; destroy with purge.

### G: Cloud Hypervisor (amend roadmap 09)

The host-resident provider (ADR-0060) realises a pool member as a
`CloudHypervisorMachine`. What phases A and D needed from a backend, it
has, each verified on a host on 2026-09-27:

- **A2 `GuestReady`:** the installed system reports `phase=installed` over
  vsock (ADR-0065 Decision 5); example 16's `boot` stage sends it with
  `systemd-notify` on systemd 256 or later, and `socat` otherwise.
  Published only for `Deferred` machines or a guest that reported, so an
  `Immediate` image with no sender leaves the signal absent (ADR-0046
  Decision 3) rather than holding a pool forever.
- **A4 eject:** `vm.remove-device install` in the same pass as the report,
  sticky `installMediaDetached`, every later start without it; the
  machine's own installer copy is deleted after.
- **A5 EK certificate:** read host-side from what `swtpm_setup` wrote,
  never reported by the guest; its CA is on
  `Provider.status.ekCaCertificates`, which is what phase F's
  `ekTrustBundle` would carry for this class.
- **No shared-vTPM problem:** every machine installs `Deferred` from an
  empty disk and gets its own swtpm, manufactured once.

To finish G:

- [x] A `VirtualMachinePool` of a `tpmEnabled`, `Deferred` class on a
      Cloud Hypervisor `Provider`, `readiness: GuestReady`, reaches `Warm`;
      claim, release and replacement work. *2026-10-09, on two hosts at
      once, each with its own Provider, against one management cluster
      (v0.4.0):* `make ch-pool-claim-e2e` passed both tests on one host;
      on the other it passed claim/release/replacement and failed only the
      pool-deletion test, on the open vTPM I/O error below. The run found
      and fixed three bugs: the vTPM adopted mid-manufacture
      (`machine.rs::ensure_tpm`), bootstrap omitting the controller's
      user-data Role, and the controller ClusterRole lacking `patch` on
      claims (CHANGELOG 2026-10-09).
- [x] Record the warm-up time next to vSphere's 130.3 s. *2026-10-09:* a
      2-member pool `Warm` in **90 s**, and a one-member refill in **80 s**
      and **100 s** on the two hosts: an encrypted Kairos Hadron v0.4.0
      install to a vTPM-sealed `COS_PERSISTENT`, reported over vsock. Faster
      than vSphere's 130.3 s with no split-image work (roadmap 18).
- [ ] **A guest's vTPM fails mid-install** (`tpm_recv: error -5`, then
      `/dev/tpmrm0` "State not recoverable"; the member is reaped at
      `provisioningTimeoutSeconds`). Seen in 5 of 28 installs on stock
      Cloud Hypervisor v53.0. *Root-caused 2026-10-11*: Cloud Hypervisor
      reads each swtpm response once, with a 100 ms receive timeout, so a
      slow command (key generation) is reported to the guest as a fatal TPM
      error. Proved deterministic by throttling swtpm to 3 % CPU, and fixed
      in a patched VMM (read the full response, 120 s deadline): the same
      throttle then installs normally, and 10 of 10 installs pass. Details:
      `docs/src/reference/cloud-hypervisor-pool-timings.md`. Reported upstream
      as https://github.com/cloud-hypervisor/cloud-hypervisor/issues/9053.
      *2026-10-12, two hosts:* a revision of the fix that set the socket
      timeout inside the read loop (the vCPU thread, whose seccomp filter
      forbids `setsockopt`) killed every guest's VMM with `SIGSYS`. The
      reviewed fix (PR 9054 at `3d6f462cf`: 120 s timeout set once in
      `prepare_data_fd`, then `read_exact` of header and body) passed
      `make ch-pool-claim-e2e` on both hosts with `GuestReady`: warm-up
      115 s and 110 s, refill 110 s and 100 s; all ten installs reported,
      no VMM crash. **Open:** the upstream fix, and a published static
      VMM for hosts to install with `--vmm-url`/`--vmm-sha256` until a
      release has it.
- [x] Spread pool members across hosts. (Released in v0.4.3.) Every member of a pool with no
      placement pin landed on one host: the scheduler's tie-break was the
      alphabetical `(provider, failure domain)` order
      (`reconciler/scheduler.rs`), not the even spread D-023 and roadmap 03
      require. *Done 2026-10-13* (ADR-0098): eligible domains are ordered by
      the pool's own load, then total load, then a rendezvous hash, so
      members spread and refills go where the pool is short. Unit-tested in
      `scheduler_tests.rs`.
- [x] A pool says when the spread uses fewer failure domains than its
      placement selects. Found live 2026-12-04: one of three hosts was under
      its measured-disk reserve, every member went to the other two, and the
      pool reported `Warm=True`. *Done 2026-12-04* (ADR-0182; run live on
      three Cloud Hypervisor hosts 2026-12-19 and again 2027-01-01,
      `e2e_pool_spread.rs`): `status.failureDomains` and the `Spread` condition
      name each excluded domain with the scheduler's reason
      (`scheduler.rs::domain_verdicts`, `pool.rs::spread_condition`).
- [x] Scaling a pool down. Found live 2026-12-04: `kubectl scale vmpool`
      failed with NotFound, and with `warmReplicas` and `maxReplicas` at 0 a
      member that could not be scheduled stayed until
      `provisioningTimeoutSeconds` (1800 s). *Done 2026-12-04* (ADR-0046
      Decisions 12 and 13; run live on three hosts 2026-12-19 and
      2027-01-01, `e2e_pool_spread.rs`): a scale subresource
      on `warmReplicas`, and surplus provisioning members deleted at once,
      unplaced first (`pool_plan.rs` pass 3b).
- [ ] Six members created together on three hosts sometimes land 3/2/1.
      Found live 2027-01-01: one pool in seven (six members, `maxSurge` 6,
      no member replaced) put three on one host and one on another; the
      other six were 2/2/2. ADR-0098 Decision 5 admits a best-effort
      fallback when two listings see different capacity, and that run
      started while the previous run's guests were being torn down, so
      capacity was moving; that cause is likely, not proven. Reproduce with
      a pool created during a teardown, and decide whether the simulation
      should tolerate a changing capacity view.

### F: Attestation anchors and threat model (ADR-0049)

- ~~EK trust roots differ by backend: vCenter-issued on vSphere, per-host
  `swtpm_localca` on libvirt and Proxmox. Add
  `Provider.spec.attestation.ekTrustBundle` (a `CABundleSource`, same shape as
  `connection.caBundle`). Explicit, admin-supplied, not discovered.~~
  **Done 2026-09-27** (ADR-0049 Decision 10) —
  `crates/banlieue-api/src/banlieue/provider.rs` (`ProviderAttestation`),
  exactly-one-source invariant enforced at admission
  (`deploy/admission/provider-attestation-ektrustbundle.yaml`; banlieue never
  resolves the bundle itself, so admission is the only banlieue-side check it
  meets). Documented in `docs/src/guides/virtualmachine-claims.md` and both
  provider examples.
- ~~Extend the threat model (#39) with: prompt-injected agent as the adversary
  inside the guest; credential theft via guestinfo (mitigated: never there);
  pool poisoning via a member that lies about `installed` (bounded: it is
  pre-claim, and attestation does not depend on that signal); stale-image
  members (bounded by `maxIdleSeconds` and rollout); claim subject spoofing
  (admission policy).~~ **Done 2026-09-27** — the middle three were already
  covered (A-9 / no-credential-at-rest; the TB-4 `GuestReady` liveness rows;
  TB-1's subject-authorization row). This pass added what was missing: the
  sandbox workload as a named §4 actor (hostile by design, prompt injection
  included) and the stale-image-member row in TB-1 (bounded by pick order,
  `maxIdleSeconds`, the mandatory claim TTL, and rollout).
- ~~vSphere VM Encryption on the sandbox storage class so that deleting the VM
  is a cryptographic erase at the datastore layer as well.~~ **Recorded
  2026-09-27** as threat-model hardening requirement §7.15 — it is a property
  of the storage policy the platform admin maps the class to, not something
  banlieue configures.

## Definition of done

> **These are written against vSphere** (`govc`, "removes the VM from
> vCenter"), and that is deliberate — vSphere is the backend the sandbox
> fleet targets. Audited 2026-09-24, none of them ticks yet, but the
> equivalents that *are* green elsewhere are worth naming so the unticked
> boxes are not read as "untested":
>
> - **Pool reaches `Warm=True`, a claim binds, release destroys the member**
>   — green on libvirt (`make pool-claim-e2e`), and **now fully green on
>   vSphere too (2026-10-15)**: `make vsphere-pool-claim-e2e`
>   (`a_claimed_member_is_destroyed_on_vcenter_when_the_claim_is_released`,
>   `e2e_pool_claim.rs`) ran against a real `sandbox-pool`, 51.69 s end to
>   end, with vCenter itself confirmed to have destroyed the released VM.
>   The pool-only half was already green (2-member `GuestReady`-gated pool,
>   apply → `Warm=True` in 130.3 s, 2026-09-23).
> - **Concurrent claims do not collide; a claim outlives its own deletion
>   until the member is gone** — green against a real apiserver in
>   `banlieue-controller/tests/live_claim.rs`
>   (`two_claims_cannot_bind_the_same_member`,
>   `a_claim_survives_its_own_deletion_until_the_member_is_gone`,
>   `a_claimed_member_is_never_offered_to_a_second_claim`). Claim mechanics
>   never touch a provider, so this is backend-neutral.
> - **EK certificate parses** — green on libvirt (`make libvirt-ek-live-test`);
>   the vSphere read path is code and unit tests only.
> - **`tpmEnabled` + `Immediate` → `ImageClassMismatch`** — unit-tested per
>   ADR-0048, never run live.
>
> ~~Genuinely untested on **either** backend: the image-bump rollout holding
> `available ≥ warmReplicas`, and the sabotaged-install member being deleted
> at `provisioningTimeoutSeconds` and replaced.~~ **Both green on libvirt
> 2026-09-28** (`e2e_pool_claim.rs`, against a real host and cluster):
>
> - **Image-bump rollout** — `bumping_the_image_rolls_the_pool_without_dropping_below_warm`:
>   both members replaced with the new revision, `available ≥ warmReplicas`
>   asserted at every poll throughout (32.8s end to end on a `BackingFile`
>   image).
> - **Sabotaged member reaped and replaced** —
>   `a_sabotaged_member_is_reaped_at_provisioning_timeout_and_replaced`:
>   the first member to boot has its NIC forced link-down (via the new
>   `domain_get_xml_desc`, since MACs are auto-assigned) before apt can
>   install the seed-delivered guest agent, never announces, is deleted at
>   `provisioningTimeoutSeconds=300` and the pool warms on its replacement
>   without it (353s). On libvirt's no-install `BackingFile` images the
>   "detach the ISO mid-install" phrasing maps to severing the agent
>   install, the same category of injury with a far wider race window.
>
> The first sabotage run failed productively: it exposed that ADR-0043
> Decision 8's back-off on `AgentUnreachable` gave a seed-installed agent
> exactly one probe before the pool's reaper won the race — every member
> churned, eight generations in 17 minutes. Fixed with the
> `AGENT_BOOTSTRAP_GRACE_SECS` amendment (Decision 8, amended 2026-09-28);
> the vSphere-phrased checkboxes below stay unticked until run against a
> vCenter.

- [ ] Section 0 matrix filled in and linked from ADR-0051.
- [x] ADRs 0043 to 0048 accepted; CALM updated. **Done 2026-09-23** — 0045 was the last one outstanding; every one of the six is `Accepted` and registered in `docs/architecture/calm/architecture.json`.
- [ ] `examples/18` and `examples/19` (planned as `examples/15`) applied live: pool reaches `Warm=True`; a claim binds in
      under 5 s; `govc device.ls` on the bound member shows no CD-ROM;
      `status.tpmEndorsementCertificates` parses with `openssl x509`.
- [x] Two claims created in the same second bind two different members.
      *Closed 2026-11-27 against the tree:* backend-neutral claim mechanics;
      `two_claims_cannot_bind_the_same_member` in
      `crates/banlieue-controller/tests/live_claim.rs`, recorded green
      against a real apiserver (kind, 2026-11-17, 11/11), see the note above.
- [x] Deleting a claim removes the VM from vCenter before the claim object
      disappears. **Done 2026-10-15** —
      `a_claimed_member_is_destroyed_on_vcenter_when_the_claim_is_released`
      (`e2e_pool_claim.rs`), green against a real vCenter in 51.69 s.
- [ ] Bumping the `VMImage` rolls the pool with `available ≥ warmReplicas`
      throughout (given the `maxReplicas` headroom above). **Attempted
      2026-10-15, found a test bug, not yet re-run**: `debian-dev-v0.4.0` is
      a managed-build (`Url`-source) image, whose revision is the imported
      `OSArtifact`'s own UID, not `metadata.generation` — bumping
      `spec.osVersion` alone never changes it, so the pool correctly never
      rolled and the wait timed out at 900s (confirmed via
      `banlieue-imagebuilder` logs: periodic no-op reconciles, no new
      `OSArtifact`). `e2e_pool_claim.rs` now supports
      `BANLIEUE_E2E_IMAGE_BUMP_SOURCE` to bump `importFrom` instead.
      **Re-run 2026-10-15 with a real second tag** (`debian13:v2026.10.16`):
      timed out twice, the second after 2400 s, without ever tripping the
      availability assertion (the old members stayed `available`). The image
      never became `Ready` after the bump. `banlieue-imagebuilder` deletes
      the stale `OSArtifact` (SEC-005, `reconciler/vmimage.rs`) and recreates
      one of the same name in the same second; the build-artifacts PVC is
      owned by the `OSArtifact` by UID, and run 1's import pods were
      `FailedScheduling: persistentvolumeclaim "<image>-build-artifacts" not
      found`. Working diagnosis, not yet fixed: a delete/recreate race with
      the terminating PVC and build pod. Does not affect a new `VMImage` per
      version. **Fixed in code 2026-10-16** (foreground delete, then wait for
      the old `OSArtifact` and its PVC to be gone before recreating;
      `artifact_gate` in `reconciler/vmimage.rs`, plus a read-only PVC `get`
      in the imagebuilder Role). The box stays open until the imagebuilder
      image is rebuilt and deployed and the live rollout test passes.
- [ ] A member whose install is sabotaged (detach the ISO mid-install) is
      deleted at `provisioningTimeoutSeconds` and replaced.
- [ ] `tpmEnabled` class + `Immediate` image yields `ImageClassMismatch` and no
      infra CR.
- [x] `ROADMAPS.md` rows for 06, 07 and 17 reflect reality. Audited
      against the tree 2026-10-14; keep them current as phases land.

## Gotchas

- Address ranges need spares beyond `maxReplicas`: an address is held until a
  deleted member's backend VM is really gone, not until its delete is issued.
- `guestinfo` values set from inside the guest are runtime-only. The phase
  stage must run every boot, and `guestInstalled` must be sticky.
- Do not make `Ready` depend on `GuestReady`. Existing `Immediate` VMs have no
  phase stage and would all go unready.
- Re-parenting `ownerReferences` at bind is what lets a pool be deleted
  without killing sandboxes that are in use. Test it explicitly.
- `maxSurge` protects hosts running claimed sandboxes from refill storms after
  a claim burst. Raising it to refill faster is usually the wrong fix; raise
  `warmReplicas` or shorten the install (section 0) instead.
