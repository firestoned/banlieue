<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0175: The EC2 guest layer and its Rust helper

- **Status:** Accepted
- **Date:** 2026-11-27
- **Proposed:** 2026-11-26
- **Notes:** Implemented (2026-11-30), and booted live on EC2 2026-11-30 (Consequences). Built:
  the host side, the `GuestReady` console-line matcher in `banlieue-aws`
  (`console.rs`), which `banlieue-provider-ec2` uses to publish
  `GuestReady`; the helper, `crates/banlieue-guest-ec2` (Decision 5:
  `userdata`, `grow` with GPT and CRC-32 in Rust and the kernel told by
  `BLKPG_RESIZE_PARTITION`, `ready`; IMDS, block devices, programs and time
  behind traits, unit tested offline; a test in `banlieue-aws` checks the
  helper's ready record against the matcher byte for byte); its bundle,
  `Dockerfile.ec2-guest` and `make ec2-guest-binary`, `ec2-guest-image`,
  `ec2-guest-release-ref` (Decision 3); the layer,
  `crates/banlieue-imagebuilder/src/ec2_guest.rs`, merged after the sealing
  and Azure layers for every `VMImage` with an `ec2` source, with the bundle
  in `spec.artifacts.bundles` and the build refused (`Ec2GuestImageUnset`)
  without `--ec2-guest-image` (Decisions 1 and 4); the flag on `banlieue
  bootstrap imagebuilder`. Decision 6's "after user data applied" is two
  checks: the unit's ordering, and a record `userdata` leaves on `COS_OEM`
  (`/oem/.banlieue-ec2-guest.state`: the instance ID and the boot ID on
  which user data was applied), which `ready` requires to name the current
  boot; the instance ID is kept there because IMDS is off on later boots
  (a Nitro instance's DMI `board_asset_tag` is the fallback). After the
  first boot, an IMDS that does not answer at all is treated as turned off.
  Decision 2 is the existing `spec.prelay` (ADR-0113) with a small
  `diskSizeGiB`, which the site sets; since 2026-12-01 the image builder
  refuses an `ec2` source without it (`Ec2NeedsPrelay`, see *Amendment:
  pre-laying is required*). Decision 7 is documentation
  (`docs/src/guides/using-banlieue-imagebuilder.md`); nothing checks a base
  image for it. Since 2026-12-01 CI publishes the bundle (Decision 3): the
  `docker-ec2-guest` job pushes `ghcr.io/firestoned/banlieue-ec2-guest`,
  Cosign-signed with provenance and an SBOM, and a release names its digest
  in `ec2-guest-image.txt` (`make ec2-guest-release-ref`). Since 2026-12-03
  the `aarch64` build too, one bundle per architecture, run live on
  Graviton (*Amendment: Graviton*).
- **Deciders:** Erick Bourgeois
- **Amended:** 2026-12-01 (Decision 2 is enforced: the image builder
  refuses an `ec2` build without `spec.prelay`; see *Amendment: pre-laying
  is required*); 2026-12-03 (Decision 3 for `aarch64`: one bundle per
  architecture, and pre-laying an `arm64` image under emulation; see
  *Amendment: Graviton*)
- **Related:** Implements [ADR-0163](0163-guestready-on-a-cloud.md) for EC2,
  with the transport [ADR-0174](0174-ec2-inframachine-and-a-first-party-aws-client.md)
  Decision 3 chose. Mirrors [ADR-0171](0171-azure-guest-layer.md) (the Azure
  guest layer and its helper) in shape and delivery. Uses
  [ADR-0113](0113-pre-laid-images-for-fast-sealed-clones.md) (pre-laid images),
  [ADR-0088](0088-first-boot-sealing-for-immediate-images.md) (first-boot
  sealing) and [ADR-0162](0162-publishing-a-vmimage-into-a-cloud.md)
  (publishing).

## Context

A Kairos image does not know EC2. The roadmap 24 investigation (2026-11-24 to
2026-11-26) made one boot, seal and report on EC2 with a cloud-config layer
of shell steps; what it took:

1. **User data is behind IMDSv2.** Kairos's datasources do not read EC2's
   metadata service with a session token, and banlieue requires IMDSv2 on
   every instance (ADR-0174). A small reader did: `PUT /latest/api/token`,
   then `GET /latest/user-data` with the token.
2. **Fetching in the `network` stage is one boot too late.** The trial's
   reader ran in `network`, wrote the document to `/oem`, and Kairos applied
   it on the **next** boot: user data had not run when the first boot
   reported ready, which ADR-0163 Decision 2 forbids.
3. **The console is the report channel.** A line written to `/dev/kmsg` at
   error level (`<3>`) reached `GetConsoleOutput` even though Kairos v4 boots
   `quiet`; at the default level it was invisible.
4. **The first boot must not be a recovery boot.** A raw image that reset
   itself out of recovery on first boot took 413 s to report; a template
   installed once at build time, carrying the first-boot sealing policy,
   sealed on its first active boot and reported **49.9 s** after
   `RunInstances` (restart 40 s). The template was 8 GiB, so it stayed small
   to upload, and grew on first boot.
5. **Growing a sealed partition works online.** Moving the backup GPT to the
   end of the volume, growing partition 5 (`COS_PERSISTENT`), then
   `cryptsetup resize` on the open mapping (the volume key is in the
   kernel keyring, no passphrase) and an online `resize2fs` took 1.28 s
   for 2 GB to 3.9 GB, and was a no-op on restart. The disk had to be
   found from the partition's sysfs parent: `lsblk`'s `PKNAME` named the
   partition itself on NVMe.
6. **`systemd-networkd-wait-online` waits on EC2.** On a Kairos v4 image
   the ENA interface (`ens5`) was reported unmanaged and wait-online held
   the boot until its timeout; masking it removed the wait.

## Decision

### 1. Every build of a `VMImage` with an `ec2` source carries the layer

As ADR-0171 Decision 1, for `providerClass: ec2`: the image builder adds the
helper and the layer, with no new API field, the build is shared with the
image's other sources, and every step is gated, in the layer and again in
the helper, on EC2's DMI identity (`/sys/class/dmi/id/sys_vendor` and
`board_vendor` equal to `Amazon EC2`). Off EC2 nothing runs. An image
without an `ec2` source builds byte for byte as before.

### 2. The published disk is pre-laid, small, and grows

The publisher (ADR-0162, amended) publishes the **pre-laid** disk
(ADR-0113): installed once at build time, never a raw image that boots into
recovery (finding 4). Its persistent partition is laid out small, so the
upload carries little more than the image (8 GiB in the trial); the
`EC2Machine`'s volume is sized by the storage class (ADR-0160) and the
layer grows `COS_PERSISTENT` to fill it on first boot. A sealed image's
policy (`kcrypt.encrypt_on_boot`, ADR-0088) is the image's own layer,
unchanged.

### 3. The helper is delivered as a digest-pinned bundle

`banlieue-ec2-guest`, a static musl binary built with the `guest` profile,
published as a one-file OCI image and listed in the `OSArtifact`'s bundles,
exactly as ADR-0171 Decision 2 delivers `banlieue-azure-guest` (digest
pinned, `--ec2-guest-image`, the build refused with a reason when unset,
installed at `/usr/bin`). x86_64 first; an `aarch64` build for Graviton
when roadmap 24 runs there.

### 4. The layer

| Stage | Step | Why |
| --- | --- | --- |
| `initramfs` | `systemctl mask --runtime systemd-networkd-wait-online.service` | finding 6 |
| `initramfs` | `banlieue-ec2-guest userdata` | Decision 5; early enough that `boot` and `network` apply it (finding 2) |
| `boot` | `banlieue-ec2-guest grow` | Decision 5 |
| `initramfs` | write and enable `banlieue-ec2-ready.service` | Decision 6 |

The layer sets no top-level key but `stages`: users, `install` and `kcrypt`
stay the site's.

### 5. The helper

One crate, `crates/banlieue-guest-ec2`, three subcommands and no flags.
Dependencies as `banlieue-guest-azure`'s (`libc`, `thiserror`), no async
runtime, no TLS (IMDS is plain HTTP on a link-local address).

- **`userdata`.** On an active or passive boot: IMDSv2 token (`PUT`, TTL
  60 s, hop limit 1 is the instance's), then `GET /latest/user-data`
  within 16 KiB, which must be a `#cloud-config` document (UTF-8, no NUL) or
  nothing is written. Written to `/oem/91_ec2_userdata.yaml`, mode 0600,
  through a temporary file, `fsync` and `rename`; the same bytes again
  change nothing. It waits up to 60 s for a route to `169.254.169.254`.
  **IMDS turned off** (ADR-0174 Decision 3, every boot after the first
  ready) is not an error: the file already on `COS_OEM` is the copy Kairos
  applies, so later boots never need IMDS. User data is never logged. It
  also records the instance ID for `ready`.
- **`grow`.** On an active or passive boot: finds the persistent partition
  by label, its disk from the sysfs parent (finding 5), and when the GPT's
  last usable sector is short of the disk's end, rewrites the backup GPT at
  the end and extends partition `COS_PERSISTENT` to it (GPT and CRC32 in the
  helper, no `growpart` or shell); then `cryptsetup resize` on its open
  mapping when the partition is LUKS, and `resize2fs` on the filesystem,
  both executed directly, never through a shell. A disk already filled is a
  no-op (finding 5).
- **`ready`.** Only on an active or passive boot, after user data applied:
  writes one line to `/dev/kmsg` at level 3 (finding 3):
  `banlieue-ec2-guest: GuestReady instance=<instance-id>`. The provider
  accepts the line only with its own instance's ID. It is written on every
  boot; `GuestReady` is sticky (ADR-0043 Decision 5), so a later line only
  confirms.
- All three exit 0 and do nothing off EC2, and log to `/dev/kmsg` with a
  `banlieue-ec2-guest:` prefix.

### 6. Ordering: user data applies before the report

`userdata` runs in `initramfs`, after the initramfs's networkd holds a
lease, so the `boot`, `network` and `network.after` stages of the **same
boot** apply it. `ready` is a oneshot ordered `After=cos-setup-network.service`
(every stage of the image and of user data has run), refusing recovery as
ADR-0171 Decision 5 does. A sealing image seals in immucore before any of
this (ADR-0088).

### 7. What a site's base image must not do

ADR-0171 Decision 6's list, for EC2: run another IMDS consumer that reports
or applies user data (cloud-init's EC2 datasource), ship its own
`/usr/bin/banlieue-ec2-guest` or mask its unit, mount `COS_OEM` read-only,
or drop `console=ttyS0` from the kernel command line (the report would
not reach the console).

## Consequences

- The `GuestReady` line is written by the guest and read through the
  console, which any process in the guest that can write `/dev/kmsg` (root)
  can also write. That is the same trust as Azure's ready report (the guest
  says so), and it gates readiness, not identity: identity is the EK
  (ADR-0167).
- User data persists on `COS_OEM`, which is not part of the sealed
  partition. It is protected at rest by EBS encryption (ADR-0174), and in
  the guest by mode 0600. A join secret in it should be single-use.
- **Booted live 2026-11-30, in part verified.** On EC2 the helper ran from
  its unpacked bundle: on the recovery boot `userdata` logged that it had
  nothing to do, Kairos reset and rebooted, and on the active boot user data
  was applied (read from IMDS in the `initramfs` stage) and the `GuestReady`
  line appeared 20 s into the boot; the provider then turned IMDS off. That
  the Rust `grow` matches finding 5 is not recorded by that run.

## Alternatives considered

- **Kairos's own datasource for EC2.** It does not use an IMDSv2 token; a
  patch upstream would be the better end state, and the helper's
  `userdata` can go when it lands.
- **Fetch user data in `network` and reboot once.** Costs a whole boot on
  every first boot (finding 4's numbers), to work around ordering.
- **`growpart` from `cloud-guest-utils`.** It worked in the trial, but it is
  a shell script, and in-guest helpers are Rust.
- **A larger template instead of growing.** Uploads and imports scale with
  the template's size; growing costs about a second (finding 5).

## Amendment: pre-laying is required (2026-12-01)

Decision 2 said the published disk is pre-laid, but nothing enforced it,
and the first live runs (2026-11-30) published raw images. Each instance
then laid out `COS_STATE` and `COS_PERSISTENT` in its recovery boot, and 2
of 26 first boots failed there: an upstream race in which systemd-udevd
takes a partition yip has just added away before `mkfs` runs
(kairos-io/kairos#6239, mudler/yip#364; unreleased in Kairos v4.8.0, the
latest release). One instance stayed in recovery; a sealed one looped on
"Encrypt on boot: configured partition not found". Neither reports
`GuestReady`, so a pool replaced them after its provisioning timeout and a
single `VirtualMachine` stayed not ready.

**Decision.** The image builder refuses a `VMImage` with an `ec2` source and
no `spec.prelay` before any `OSArtifact` exists: `buildArtifact` `Failed`,
reason `Ec2NeedsPrelay`, naming the field
(`ec2_build_needs_prelay`, `crates/banlieue-imagebuilder/src/reconciler/vmimage.rs`).
A pre-laid image boots straight into the installed system, so no instance
runs the layout step at all, whatever Kairos release it carries. The
build-time boot that pre-lays the image no longer runs it either: the
pre-lay script lays both partitions out on the host first (ADR-0113,
*Amendment: the build boot adds no partition*).

**Consequences.**

- An `ec2` image build needs a build node with `/dev/kvm`
  (`--build-node-selector`), as every pre-laid build already did. A
  management cluster without one cannot build EC2 images; it can still run
  hand-published AMIs (`Template` sources), which are not built.
- A `VMImage` that built before this amendment without `spec.prelay` is
  refused on its next reconcile. Its AMIs already published stay where they
  are; add `spec.prelay` to rebuild.
- `diskSizeGiB` sizes the upload, not the instance: the helper's `grow`
  (Decision 5) fills the EBS volume, so a small value (10 GiB) is right.
- Revisit when a Kairos release carries the yip fix: pre-laying stays the
  rule for its own sake (about 50 s to `GuestReady` against minutes), but
  the refusal's message would no longer need to name the race.

## Amendment: Graviton (2026-12-03)

Decision 3 shipped `x86_64` first. Roadmap 24 now runs on Graviton, and an
`arm64` image for EC2 needs three things the `x86_64` path did not:

1. **An `aarch64` helper.** `banlieue-ec2-guest` is a static musl binary
   with no C dependency, so it cross-compiles for
   `aarch64-unknown-linux-musl` on an `x86_64` host with Rust's own linker
   (`rust-lld`): no cross toolchain.
2. **A way to choose the bundle.** The image builder had one
   `--ec2-guest-image`, unpacked into every `ec2` build whatever its
   `spec.architecture`.
3. **A pre-lay of an `arm64` image.** Pre-laying is required for `ec2`
   (the 2026-12-01 amendment) and boots the image once in
   `qemu-system-x86_64` with KVM. No build node is `arm64`, and only bare
   metal Graviton instances expose KVM.

The control plane already handled `arm64`: `VMImage.spec.architecture`, the
publish Job's `--arch` into `RegisterImage`, the instance types per
architecture on `Provider.status` (from `DescribeInstanceTypes`) and the
scheduler's `ArchitectureMismatch`. NitroTPM is offered on Graviton
(M7g, M8g, C7g, T4g and others), and Graviton boots UEFI, as every AMI
banlieue publishes does.

**Decision.**

- **One bundle per architecture, each pinned by digest.**
  `--ec2-guest-image` stays the `amd64` bundle; `--ec2-guest-image-arm64`
  (`BANLIEUE_EC2_GUEST_IMAGE_ARM64`) is the `arm64` one, on the image
  builder and on `banlieue bootstrap imagebuilder`. An `ec2` build takes the
  bundle of its `spec.architecture` and is refused (`Ec2GuestImageUnset`,
  naming the flag of that architecture) when that one is unset. A
  multi-architecture reference was not chosen: which platform kairos-operator
  pulls would then rest on the build honouring the target architecture
  rather than its node's, and a wrong guess puts an `x86_64` helper in an
  `arm64` image that never reports `GuestReady`.
- **CI publishes both.** `docker-ec2-guest` builds both binaries and pushes
  one image for `linux/amd64` and `linux/arm64`. Each platform manifest in
  that index is a single-architecture image with its own digest, and that
  digest is the architecture's reference (`make ec2-guest-platform-refs`).
  Cosign signs the index and each platform manifest (`--recursive`), so
  either reference verifies on its own; a release names them in
  `ec2-guest-image.txt` and `ec2-guest-image-arm64.txt`.
- **An `arm64` image is pre-laid under emulation.** The pre-lay script takes
  `PRELAY_ARCH` (`amd64` by default, or `arm64`); the image builder's pre-lay
  Job sets it from `spec.architecture`. For `arm64` the build boot is
  `qemu-system-aarch64 -machine virt -cpu max` under TCG with the AAVMF
  firmware, on the same `x86_64` build nodes, with a longer default timeout;
  `/dev/kvm` is not required for it. The pre-lay image carries both QEMU
  systems and both firmwares. Everything else the script does (the host
  layout, the checks, the image's own configs restored) is the same for both.
- **Import.** VM Import documents `ARM64` VMs as unsupported, but banlieue
  imports a disk with `ImportSnapshot` and registers the AMI itself, which
  the documentation does not restrict by architecture. The live run settled
  it: `ImportSnapshot` takes an `arm64` disk, so no fallback is needed (the
  EBS direct APIs, which phase 0 of roadmap 24 booted a Kairos AMI through,
  stay the answer if that ever changes).

**Consequences.**

- The pre-lay boot of an `arm64` image is slower: one boot under
  emulation, once per image build, never per instance.
- A site that builds only `amd64` images changes nothing: the new flag is
  empty by default and only an `arm64` `ec2` build needs it.
- The pre-lay image grows by `qemu-system-arm` and `qemu-efi-aarch64`, and
  its Grype gate covers them.
- **Run live 2026-12-03**, by hand with the same steps the cluster runs (the
  build as kairos-operator v0.2.2 makes it, `auroraboot unpack --arch arm64`
  of the source and then of the helper, Hadron v0.6.3 with Kairos v4.8.0;
  the pre-lay script; the publish Job's command as the publisher role under
  its boundary). Pre-lay under emulation: about 700 s per image (190 s for
  `amd64` under KVM), every check passing. Publish: upload 4 min,
  `ImportSnapshot` 13 min, an `arm64`, UEFI, ENA, IMDSv2 AMI, and with
  `TpmSupport` for the sealed image. On `t4g.small`: the machine suite
  (`GuestReady` with an address in 105 s, user data applied, IMDS off,
  power off and on, nothing left) and the sealed pool suite (warm across two
  zones in 120 s, two members from one AMI with distinct NitroTPM EKs, a
  replacement `GuestReady` in 85 s with its own EK) both passed. The kernel
  console of an `arm64` guest reaches the serial log under emulation, so the
  script's boot-failure check works for it too.

