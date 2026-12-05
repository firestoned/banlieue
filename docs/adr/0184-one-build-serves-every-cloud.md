<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0184: One build serves every cloud a `VMImage` names

- **Status:** Accepted
- **Date:** 2026-12-05
- **Deciders:** Erick Bourgeois
- **Related:** Roadmap 22 phase G. Builds on
  [ADR-0010](0010-vmimage-build-pipeline-imagebuilder.md) (one build per
  `VMImage`), [ADR-0113](0113-pre-laid-images-for-fast-sealed-clones.md) (pre-laid images),
  [ADR-0162](0162-publishing-a-vmimage-into-a-cloud.md) Decision 4 (a `Url`
  source builds the image or reuses the disk already built for it),
  [ADR-0171](0171-azure-guest-layer.md) and
  [ADR-0175](0175-ec2-guest-layer.md) (the per-cloud guest layers, each inert
  off its own cloud).

## Context

A site that runs the same OS on EC2 and Azure today writes two `VMImage`s,
one per cloud, and the imagebuilder builds and stores the same disk twice:
the same Kairos digest, the same site cloud-configs, the same sealing layer,
two OSArtifacts, two volumes and two pre-lays (about three minutes each under
KVM, twelve under emulation). Roadmap 22 phase G asked whether that can be
one build.

Reading the tree answered most of it:

- The API already allows it. `VMImage.spec.sources` is keyed by
  `providerClass`, so one `VMImage` can carry an `ec2` `Url` source and an
  `azure` `Url` source; `status.buildArtifact` is documented as one artifact
  per `VMImage` whatever the number of sources; each cloud provider keeps its
  own row in `status.perProvider` and its own finalizer.
- The guest layers already compose. The imagebuilder turns on the Azure layer
  and the EC2 layer independently, and every step of each is guarded by the
  firmware's identity (`sys_vendor`/`board_vendor` `Amazon EC2`, the Azure
  chassis asset tag), so a disk carrying both does the right thing on each
  cloud and nothing on the other (ADR-0171, ADR-0175 Decision 1).

Three things stop one build from serving both today:

1. **Pre-lay without a grow on Azure.** An `ec2` source requires a pre-laid
   disk (ADR-0175), laid out for `prelay.diskSizeGiB` with `COS_PERSISTENT`
   sized to it. Only the EC2 layer grows `COS_PERSISTENT` to fill a larger
   volume. On Azure the same disk would boot with its persistent partition
   stuck at the pre-lay size, however large the OS disk.
2. **The output kind comes from the first `Url` source.** A `VMImage` whose
   first `Url` source is an ISO-built class (vSphere, or a `Deferred`
   libvirt or Cloud Hypervisor install) builds an ISO, and every cloud row
   then waits forever on a disk that never comes.
3. **One Azure helper, for amd64 only.** The EC2 helper has a bundle per
   architecture (ADR-0175, amended 2026-12-03); the Azure helper has one, so
   an `arm64` image with an `azure` source would carry an `amd64` binary that
   cannot run.

The other option weighed, a content-addressed build shared across separate
`VMImage`s (named by a hash of the digest, the resolved overlays, the
bundles, the output kind, sealing and pre-lay, and reference-counted instead
of owned), dedupes more, but replaces the ownership model (a build owned by
one `VMImage` is garbage-collected with it) and the naming every Job uses
(ADR-0027), for a saving the first option already gives the common case.

## Decision

1. **One `VMImage` per OS and architecture serves every cloud it names.** A
   site publishes the same image to EC2 and Azure by listing both `Url`
   sources on one `VMImage`. The imagebuilder builds once; the EC2 and Azure
   publish Jobs read the same disk from the same volume, and each records its
   own row. Writing one `VMImage` per cloud remains valid; it just builds
   twice.

2. **The Azure layer grows `COS_PERSISTENT` too.** The grow the EC2 helper
   does (extend the partition to the end of the disk, written in Rust with no
   `growpart` or `parted`, then open the LUKS mapping if sealed and run the
   image's own `resize2fs` on the ext4 filesystem) moves out of
   `banlieue-guest-ec2` into a library crate both helpers link,
   **`banlieue-guest-disk`**. `banlieue-azure-guest grow` runs it, in a
   `boot` stage of the Azure layer guarded by the Azure chassis tag, exactly
   as `banlieue-ec2-guest grow` runs in the EC2 layer. On a disk that was not
   pre-laid the partition already fills the disk and the step changes
   nothing. The partition-table code stays in Rust (guest tooling is Rust,
   ADR-0171); the disk is found by its `COS_PERSISTENT` label and its sysfs
   parent, never by device name, so it is the same on SCSI and NVMe disks.

3. **Cloud sources and ISO-built sources do not share a `VMImage`.** When a
   `VMImage` has a `Url` source for a cloud class and its build would be an
   ISO (any source whose class builds an ISO), the imagebuilder refuses the
   build with the condition reason `MixedBuildKinds`, naming the sources. The
   output kind is never decided by the order of the list. An ISO image and a
   cloud image are different artifacts (ADR-0162 Decision 4) and belong to
   two `VMImage`s.

4. **An `arm64` image with an `azure` source is refused** with
   `AzureGuestImageUnset`, naming the architecture, until an `aarch64` Azure
   helper is published, as an `arm64` EC2 image is refused without its
   bundle (ADR-0175, amended 2026-12-03). No build ever carries a helper for
   another architecture.

5. **A content-addressed build across `VMImage`s is not adopted.** Revisit
   when sites run several `VMImage`s that differ only in which clouds they
   name, or when the build's inputs (including the merged cloud-config's
   content, which today does not trigger a rebuild) are hashed for another
   reason.

## Consequences

- A site with EC2 and Azure builds and pre-lays each image once. Adding an
  `azure` source to a live EC2 `VMImage` changes the build's bundles, so it
  rebuilds once and its digest changes: the EC2 row goes stale until the
  next publish, as for any rebuild.
- A pre-laid disk on Azure now fills its OS disk on first boot, so a
  pre-laid Azure image (with or without an `ec2` source) behaves like one
  laid out by the recovery reset.
- `banlieue-guest-disk` holds GPT, ext4 superblock and CRC-32 code that one
  helper had; its tests move with it. Both helpers stay static musl binaries
  with no new dependency.
- The imagebuilder gains one refusal (`MixedBuildKinds`) and widens another
  (`AzureGuestImageUnset` for `arm64`); both are conditions on the
  `VMImage`, before any build starts.
- The roadmap's interim ("an Azure `VMImage` is a copy of the EC2 one")
  ends; the example shows one `VMImage` with both sources.
- Threat model: no new component, identity or boundary. The Azure layer
  gains a step that writes the guest's own partition table, as the EC2
  layer's does, inside the guest; the build carries both helper bundles,
  each digest-pinned (ADR-0171, ADR-0175).

## Alternatives considered

- **A content-addressed build shared across `VMImage`s.** Deferred
  (Decision 5): it replaces ownership with reference counting and renames
  every build object, for a saving Decision 1 already gives the common case.
- **Accept a fixed persistent partition on Azure.** Rejected: the OS disk
  size an admin chose would silently not be usable, which is the failure
  ADR-0175 fixed on EC2.
- **Copy the grow code into the Azure helper.** Rejected: two copies of
  partition-table code drift, and the next cloud would make three.
- **Pick the first cloud source's kind and ignore the rest.** Rejected:
  order-dependent output is implicit (non-negotiable 4), and it leaves the
  ISO source's rows waiting forever instead of saying why.
