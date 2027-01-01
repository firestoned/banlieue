<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0197: The enclave request travels in a banlieue user data envelope, the EIF is a one-file bundle image, and a stopped enclave is a console line

- **Status:** Accepted
- **Date:** 2026-12-20
- **Proposed:** 2026-12-20
- **Deciders:** Erick Bourgeois
- **Amended:** 2027-01-01 (Decision 3, point 1: the running line is repeated
  for the first five minutes of a boot)
- **Related:** Decides the three follow-ups
  [ADR-0187](0187-nitro-enclaves-on-ec2.md) (Nitro Enclaves on EC2) left
  open, and nothing else of it. Builds on
  [ADR-0175](0175-ec2-guest-layer.md) (the EC2 guest layer,
  `banlieue-ec2-guest`, user data from IMDSv2 copied to `COS_OEM`),
  [ADR-0174](0174-ec2-inframachine-and-a-first-party-aws-client.md) (the
  `EC2Machine`, IMDS turned off after `GuestReady`, the console as the report
  channel), [ADR-0162](0162-publishing-a-vmimage-into-a-cloud.md) and
  [ADR-0113](0113-pre-laid-images-for-fast-sealed-clones.md) (a built,
  pre-laid, digest-pinned image), [ADR-0163](0163-guestready-on-a-cloud.md)
  and [ADR-0043](0043-guestready-installed-guest-signal.md) (`GuestReady`,
  sticky), [ADR-0046](0046-virtualmachinepool.md) and
  [ADR-0169](0169-the-lambda-microvm-inframachine.md) Decision 2 (a pool
  reaps a member whose machine ended), [ADR-0129](0129-capi-inframachines-receive-the-machines-bootstrap-data.md)
  (bootstrap data applied byte for byte into `spec.userData`),
  [ADR-0142](0142-microvm-image-and-artifact-contract.md) (the single-file
  OCI artifact), [ADR-0186](0186-ec2-extra-tags-may-use-banlieue-keys-banlieue-does-not-set.md)
  (EC2 tag keys and tag policies), [ADR-0167](0167-nitrotpm-and-the-ek-public-key.md)
  (NitroTPM, the parallel capability) and
  [ADR-0186](0186-provider-class-graduation-criteria.md) (graduation).
  Bounded by [ADR-0097](0097-api-ends-at-virtualmachineclaim.md) (the API
  ends at `VirtualMachineClaim`) and
  [ADR-0181](0181-all-cryptography-is-post-quantum.md) (no new key or
  signature is introduced here).

Implemented (roadmap 27), run live on `amd64` 2026-12-28 and 2027-01-01; the
running line's repeat (Decision 3, amended) has not run live. Accepted as written
on 2026-12-20: the three points the Proposed text left for the maintainer's
confirmation (the EIF pull credentials, `Ready` left unchanged by a stopped
enclave, the detection cadence) are decided below as recommended, and the
one that offered a choice without a recommendation takes its leading option.

## Context

ADR-0187 decided that an enclave is a capability of the `ec2` class:
`VMClass.spec.nitroEnclave` (`cpus`, `memoryMiB`), `EC2Machine.spec` and
`status.enclaveEnabled`, `VMImage.spec.enclaveImage` (a digest-pinned OCI
reference holding one EIF) and `status.enclaveMeasurements`, carving and
starting by `banlieue-ec2-guest enclave` and `enclave-run`, and `GuestReady`
only once the enclave's heartbeat is echoed. It left three questions, each
of which constrains the API phase B writes:

1. how the class's enclave request reaches the guest;
2. the EIF's OCI shape, and how the image builder extracts and measures it;
3. how a stopped or crashed enclave after `GuestReady` reaches the provider.

What the tree already fixes, read 2026-12-20:

- **The guest reads only two things from EC2 before its first `GuestReady`:
  user data and the instance ID, over IMDSv2** (`banlieue-guest-ec2`,
  `userdata.rs`). User data is accepted only as a single `#cloud-config`
  document of at most 16,384 bytes, written to
  `/oem/91_ec2_userdata.yaml`, and is the user's opaque payload: the
  controller renders it from the `VirtualMachine` (placeholders substituted)
  or ADR-0129 applies CAPI bootstrap data byte for byte, and it may be
  absent. `EC2MachineSpec::validate` refuses more than 16,384 bytes.
- **IMDS is off on every boot after the first `GuestReady`**
  (`ec2machine.rs`, `disable_instance_metadata`; ADR-0174 Decision 3), so
  anything the guest needs on a later boot must already be on `COS_OEM`.
  ADR-0175 keeps user data and a state record there for that reason.
- **An instance has no other launch-time channel.** `RunInstances` carries
  user data and tags; an instance profile (the way to reach S3 or SSM) is
  refused by the provider's own IAM (`provider-ec2.json`, the deny on
  `ec2:InstanceProfile`). The parent has network egress only if the user's
  network class gives it.
- **Instance tags are tightly governed.** The provider may tag only as part
  of `RunInstances`, and only with five keys (`aws:TagKeys` in
  `deploy/provider-ec2/iam/runtime/provider-ec2.json`,
  `TagOnlyAsPartOfRunInstances`). ADR-0186 records an account whose tag
  policy lists only banlieue's ownership keys and `Name`, where any other
  key fails the create. IMDS exposes tags only with
  `MetadataOptions.InstanceMetadataTags=enabled`, which shows the guest
  **every** instance tag, and AWS then refuses to launch an instance whose
  tag keys contain a space or `/` (AWS, *View tags for your EC2 instances
  using instance metadata*, read 2026-12-20). `Provider.spec.connection.ec2.tags`
  allows both (`banlieue-aws`, `ALLOWED_TAG_PUNCTUATION`), and both are
  common in configured tags (`kubernetes.io/...`).
- **Files reach a built image through kairos-operator bundles.** The guest
  helper is a `FROM scratch` image with one file at `/usr/bin`, pinned by
  digest and unpacked onto the build's root filesystem through
  `spec.artifacts.bundles` (`Dockerfile.ec2-guest`,
  `imagebuilder/src/reconciler/vmimage.rs`, `build_bundles`). Kairos's
  `/usr` is read-only at run time, and the published AMI is the pre-laid
  disk of that build.
- **`banlieue-oci` pulls one shape only**: an OCI artifact with the empty
  config and exactly one layer of media type
  `application/vnd.banlieue.disk.v1+gzip`, carrying its decompressed size in
  the `io.banlieue.disk.size` annotation (`manifest.rs`, `single_layer`;
  `client.rs`, `pull_file`). Its `artifactType` is not checked on pull.
- **EIF measurement needs only the file.** Phase 0's reader
  (`eif-pcr.md`) computes PCR0 to PCR2 (and PCR8) with SHA-384 over the
  sections in file order (kernel, cmdline, metadata, ramdisks, signature),
  so one pass over the bytes is enough. The header's flags carry the
  architecture (`0x1` is `aarch64`).
- **`GuestReady` is read from the console, and only until it is seen.**
  `read_guest` runs while `status.guestInstalled` is false; after that the
  machine is requeued every `STEADY_REQUEUE` (300 s) and the console is not
  read again. `GetConsoleOutput` (with `Latest`) returns the recent tail of
  the serial console, refreshed about every 30 s, and is already in the
  provider's IAM. Any root process in the guest can write the console.
- **A pool reaps a member whose machine ended for good, but only by one
  signal.** `member_view` classifies an unclaimed member as `Expired` when
  its `Ready` is `False` with the Lambda MicroVM termination reason
  (`pool.rs`, `machine_expired`); a claimed member is never deleted by the
  pool (`pool_plan.rs`, invariant 1). Only `ProvisioningTimeout` counts as a
  failure today.

## Decision 1: the enclave request reaches the guest in a banlieue user data envelope

### Alternatives considered

| Carrier | Who can write it | Size | No user data | Kairos and generic images | Verdict |
| --- | --- | --- | --- | --- | --- |
| **A. An instance tag** (`banlieue-enclave=cpus=2,memoryMiB=2048`) read over IMDS | the provider at `RunInstances`; any account principal with `ec2:CreateTags` on the instance, at any time | 256 characters, ample | works | works where the helper runs | rejected |
| **B. A `# banlieue-enclave: cpus=N memory_mib=M` line** in user data | whoever writes `spec.userData`: the `VirtualMachine`'s author, or CAPI bootstrap data | shares the 16 KiB | the provider must invent user data | a comment line inside the user's document | rejected |
| **C. An appended banlieue cloud-config document** merged into the user's | as B | shares the 16 KiB | as B | Kairos would apply banlieue's keys as configuration | rejected |
| **D. A MIME multipart envelope** the provider wraps around the user's payload at `RunInstances`, from a structured `EC2Machine.spec` field | the controller (the spec field, immutable) and the provider; an account principal with `ModifyInstanceAttribute` on a **stopped** instance | shares the 16 KiB, a few hundred bytes of overhead | works: the envelope holds banlieue's part only | MIME multipart is cloud-init's native user data format | **chosen** |

**A** looked cleanest, since it leaves user data alone, but it fails on what
the tree already records. A sixth tag key needs an IAM change in every
account (the provider's `aws:TagKeys` allow-list) and is refused outright
where a tag policy lists only banlieue's keys (ADR-0186's account). Turning
on `InstanceMetadataTags` shows the guest every tag the `Provider`
configured, and makes AWS refuse the launch whenever one of those keys holds
`/` or a space, which banlieue allows and accounts commonly use: an enclave
class would start failing for a reason in an unrelated field. Tags are also
writable on a running instance by any principal with `ec2:CreateTags`, and
IMDS reflects the change live.

**B** and **C** put banlieue's request inside the user's document. Whoever
writes `VirtualMachine.spec.userData` could then write or override it,
moving a class-level decision (ADR-0187 Decision 1) to the VM author; they
break ADR-0129's "byte for byte"; and C would make Kairos apply banlieue's
request as cloud-config.

An `EC2Machine.spec` field on its own is not a carrier: EC2 has nothing but
user data and tags to put it in. It is the right **source** for D.

### Decision

1. **The request is a frozen copy on the `EC2Machine`.** `build_ec2_machine`
   copies the class's `nitroEnclave` (frozen at build with
   `enclaveEnabled`, ADR-0187 Decision 1) into
   `EC2Machine.spec.nitroEnclave`: `cpus`, `memoryMiB`, and
   `imageSha256` when the `VMImage` declares an EIF (Decision 2, point 5).
   The field is immutable through a spec-level CEL rule, as
   `enclaveEnabled` is, and present exactly when `enclaveEnabled` is true.
   `spec.userData` stays the user's bytes, unchanged.
2. **The provider wraps, at `RunInstances` only, and only for an enclave
   machine.** The user data it sends is a `multipart/mixed` document:
   - first part, `Content-Type: application/vnd.banlieue.enclave-request.v1`,
     a strict body of `key=value` lines (`cpus`, `memoryMiB`, and
     `imageSha256` when set), nothing else;
   - second part, when `spec.userData` is set, the user's bytes unchanged,
     labelled by their first line as cloud-init labels a document
     (`#cloud-config`, `#!` and so on), so a generic image's cloud-init
     handles the user's part as before and skips banlieue's, whose type it
     does not know.

   The boundary is derived from the user data's SHA-256 and checked not to
   occur in it, so the bytes sent are a pure function of the spec (a retry
   with the same client token sends the same request). A machine without an
   enclave gets the user's bytes exactly as today, so nothing changes for
   any other image or helper.
3. **The limit is checked where the spec is built.**
   `EC2MachineSpec::validate` refuses, for an enclave machine, user data
   whose envelope would exceed EC2's 16,384 bytes; the envelope's overhead
   is bounded by a named constant. The controller reports it as it reports
   oversized user data today (`InvalidSpec`).
4. **The guest takes each part on its own.** `banlieue-ec2-guest userdata`
   recognises banlieue's envelope (the outer `multipart/mixed` whose first
   part has banlieue's media type) and only that: it writes the request to
   `/oem/.banlieue-enclave-request` (a dot file, never applied by Kairos)
   through the same temporary file, `fsync` and `rename`, and applies its
   existing rules to the user's part alone (a refused user part never drops
   the request). Later boots, with IMDS off, read the request from
   `COS_OEM`, as ADR-0175 does for user data. A document that is not
   banlieue's envelope is handled exactly as today. `enclave` and
   `enclave-run` run only when that request file exists.
5. **Nothing else carries it.** No tag, no `InstanceMetadataTags`, no
   change to the provider's IAM or to `BANLIEUE_SET_TAG_KEYS`.

The request is not secret, and it is visible to whoever can read the
instance's user data, as user data is today.

## Decision 2: the EIF is a one-file `FROM scratch` image, unpacked as a bundle and measured by banlieue

### Alternatives considered

- **Extend the single-file artifact path (ADR-0142, `pull_file`) with an EIF
  artifact type.** The pull, digest check and size bound exist. Rejected
  because the image builder would then still need a way to put the file
  into the Kairos build: the build takes files from bundle images or from
  cloud-config, and an EIF (about 10 MiB for phase 0's smallest, kernel plus
  ramdisks) is far past what an inline cloud-config `Secret` holds. It would
  mean repacking the pulled file into a bundle image and pushing that to a
  registry the image builder writes, and producers would need banlieue's
  gzip layer with its size annotation, which no standard tool writes.
- **A `FROM scratch` image with the EIF at a fixed path.** Any container
  build pushes it (`COPY enclave.eif /usr/share/banlieue/enclave/enclave.eif`),
  and kairos-operator already unpacks exactly this shape into the build
  (the guest helper). **Chosen.**
- **Measure inside the pre-lay Job,** from the built disk. It measures the
  very file that ships, but needs a banlieue measuring binary in the pre-lay
  image, the image's root filesystem opened from the disk, and a way back to
  the image builder for the result. Kept as the fallback if the two pulls of
  point 3 ever disagree in practice (they are content addressed).
- **Fetch the EIF at boot** from the registry or from S3. Rejected, as
  ADR-0187 Decision 4 already said ("nothing is fetched at boot"): the
  parent has egress only if the user gives it, holds no registry
  credentials, and is refused an instance profile, and the EIF would no
  longer be covered by the AMI's source digest. ADR-0162 pre-lays images
  precisely so a boot depends on nothing outside the AMI.

### Decision

1. **Shape.** `VMImage.spec.enclaveImage` is `<repository>@sha256:<digest>`
   naming a **single-architecture image manifest** (an index is refused, as
   ADR-0175's Graviton amendment refused one for the helper: which platform
   a build pulls must not rest on a guess). The image has exactly one layer
   (`tar` or `tar+gzip`, OCI or Docker media types) holding exactly one
   regular file, `usr/share/banlieue/enclave/enclave.eif`, plus at most the
   directory entries of its parents. Anything else in the layer (another
   file, a symlink, a hard link, a device, a whiteout) is refused, so the
   field can never be a way to change the OS image it is unpacked into.
2. **Delivery.** The image builder adds the reference to the build's
   `spec.artifacts.bundles` after the guest helper, only for a `VMImage`
   with an `ec2` source that it builds. An `enclaveImage` on a `VMImage`
   with no `ec2` source is refused at admission, by a CEL rule over
   `spec.sources`, so it never reaches the image builder. The EIF lands in the image's
   read-only `/usr`, is pre-laid with it and published inside the AMI. The
   guest opens it from that path; nothing is fetched at boot.
3. **Measurement, before the build.** The image builder pulls the same
   digest itself (manifest digest, layer digest and a size bound named as a
   constant, all checked), walks the layer under the rules of point 1, and
   streams the EIF once through banlieue's own section reader (SHA-384 from
   `sha2` or aws-lc-rs, header-flag fold into PCR0), producing `pcr0`,
   `pcr1`, `pcr2`, `pcr8` when signed, and the file's SHA-256. It refuses an
   EIF whose architecture flag differs from `spec.architecture`. Only an EIF
   that passed is added to the build. The measurements are recorded on
   `status.enclaveMeasurements` with `image` (the `enclaveImage` digest) and
   `eifSha256`, for the build they belong to, so a machine never pairs one
   build's AMI with another build's measurements.
4. **Pinning.** The digest is the only integrity. kairos-operator and the
   image builder pull the same content-addressed bytes, so the file measured
   is the file built in; the AMI's source digest (ADR-0162) covers it from
   then on. OCI annotations are not read (ADR-0187 Decision 4).
5. **The guest checks it starts what was measured.** When the request
   carries `imageSha256`, `enclave-run` refuses, with a named reason and no
   `GuestReady`, an EIF missing from the fixed path or hashing differently.
   A request without it carves only and never starts a file it finds there.
   This closes the case of a VM that asked for an EIF and would otherwise
   report ready with none.

The image builder pulls the EIF's repository with the build's own bundle
credentials, the ones kairos-operator uses for the same reference, so the
measuring pull and the building pull read the same repository as the same
identity; a public repository needs none. The Proposed text offered this or
anonymous access without a recommendation; the decision takes the leading
option, and phase E wires it.

## Decision 3: a stopped enclave is a console line, reported as a condition, and a pool reaps the unclaimed member

### Alternatives considered

- **Nothing.** The consumer finds out when vsock stops answering. Rejected
  for pools: a warm member whose enclave died would be handed out as warm,
  which ADR-0187 Decision 5 says it must not be.
- **The guest powers off.** With the default shutdown behaviour the
  provider, whose desired power is on, starts the instance again and the
  boot restarts the enclave, which is the restart behind the consumer's
  back ADR-0187 rules out; with `terminate`, a claimed VM loses its disk
  and whatever the consumer kept on it. Rejected.
- **A channel from the guest to banlieue** (an agent, an HTTP report).
  Rejected: EC2 gives banlieue none, and opening one is a new boundary for a
  one-bit signal the console already carries.
- **Restart the enclave in the guest.** Rejected by ADR-0187 Decision 5.
- **A console line, read by the provider, reported as a condition.**
  **Chosen.**

### Decision

1. **The guest writes it.** `enclave-run` writes, to `ttyS0` at the same
   level as the ready line,
   `banlieue-ec2-guest: EnclaveRunning instance=<id> boot=<boot-id>` once the
   heartbeat is echoed, and
   `banlieue-ec2-guest: EnclaveStopped instance=<id> boot=<boot-id> reason=<word>`
   when the enclave's descriptor closes or the enclave exits, before or after
   `GuestReady`. It repeats the running line every 30 s for the first five
   minutes (amended 2027-01-01: EC2's console misses the first seconds of an
   instance that is stopped and started, so a line written once 14 s into the
   second boot never appeared, and `EnclaveRunning` stayed absent for an
   enclave that ran). It repeats the stopped line on a fixed interval while it
   stays stopped, so the line stays inside the console tail the provider
   reads. It never restarts the enclave.
2. **The provider reads it.** For an `EC2Machine` with `enclaveEnabled`, the
   console is read on every pass, including after `GuestReady`, at
   `STEADY_REQUEUE`; the latest enclave line naming this instance wins, and
   a line naming another instance is ignored, as for `GuestReady`. It sets a
   new condition, `EnclaveRunning` (`True`, or `False` with reason
   `EnclaveStopped` and the guest's word in the message). `GuestReady` stays
   sticky (ADR-0043 Decision 5); the enclave has its own condition. A later
   boot's running line turns it back to `True`, since a reboot is the
   consumer's act, not banlieue's.
3. **The status mirror carries it** to the `VirtualMachine` and a bound
   `VirtualMachineClaim`, beside `enclaveEnabled`. The aggregate `Ready`
   does not change: the parent still runs, and the enclave's state is
   `EnclaveRunning`'s alone.
4. **Pools.** `member_view` classifies an **unclaimed** member whose
   `EnclaveRunning` is `False` as failed, reaped and refilled at once like
   `Expired`, under a new `DeleteReason::EnclaveStopped` that counts as a
   failure. A **claimed** member is never deleted (invariant 1): the claim
   shows the condition and the consumer decides. A single `VirtualMachine`
   is reported the same way and left alone.
5. **Trust.** The line is the guest's word, like `GuestReady`. A forged
   stopped line can only get its own VM reaped, which guest root can do
   anyway; a hidden stop is in the hands of guest root, which owns the
   enclave. It gates pool hygiene, not identity: the consumer's proof that
   an enclave runs is still the attestation document.

Detection takes up to `STEADY_REQUEUE` plus the console's refresh. One
`GetConsoleOutput` per enclave machine per pass is the cost; the action is
already granted. The cadence is `STEADY_REQUEUE`, with no shorter requeue of
its own for enclave machines.

## Consequences

- **API for phase B.** `EC2Machine.spec.nitroEnclave` (`cpus`, `memoryMiB`,
  optional `imageSha256`), immutable and present exactly when
  `enclaveEnabled` is true; `VMImage.status.enclaveMeasurements` gains
  `eifSha256` beside `image`; a condition type `EnclaveRunning` with reason
  `EnclaveStopped`. No EIF path, URL or location field anywhere (the path is
  fixed), no `debugMode`, no CID, no restart policy, no tag key and no
  `InstanceMetadataTags` setting.
- **User data budget.** An enclave machine's user data is a few hundred
  bytes short of 16,384; the refusal names the reason.
- **Helper.** `userdata` learns one envelope and keeps every rule it has
  for the user's part. A hand-published AMI with an older helper, used with
  an enclave class, would refuse the envelope and drop the user's data; it
  would not carve either way. The guide says an enclave class needs a
  helper of this release or later, and banlieue-built images always carry
  one.
- **Image builder.** It gains an OCI image pull of one file from one layer
  (a tar reader, chosen in phase E under the dependency rules), the EIF
  measurement, three refusals (an index, a layer with anything else, an
  architecture mismatch), and needs pull access to the EIF's repository.
  Every other source of the same `VMImage` carries the EIF too, since the
  build is shared; it is inert there.
- **Provider and pools.** The provider reads the console after `GuestReady`
  for enclave machines only, and the pool learns one more reason to reap an
  unclaimed member. IAM is unchanged.
- **Graduation (ADR-0186).** Phase F adds two cases: a warm member whose
  enclave is stopped from inside the guest is reaped and replaced, and a
  single VM in the same state reports `EnclaveRunning=False` and is left
  running. `FakeEc2` needs nothing new; the console fake carries the lines.
- **Threat model.** User data now carries a banlieue part on enclave
  machines (no secret); the EIF bundle adds a pulled input to the build,
  confined to one file by point 1 of Decision 2; the console carries one
  more guest-written signal. The full pass after implementation records
  them.

## References

- AWS, *View tags for your EC2 instances using instance metadata* (tag key
  restrictions with `InstanceMetadataTags`):
  <https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/work-with-tags-in-IMDS.html>
- AWS, *Run commands when you launch an EC2 instance with user data input*
  (the 16 KB limit):
  <https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/user-data.html>
- cloud-init, *User data formats* (MIME multi-part archives):
  <https://cloudinit.readthedocs.io/en/latest/explanation/format.html>
- RFC 2046, section 5.1 (`multipart/mixed`, boundaries):
  <https://www.rfc-editor.org/rfc/rfc2046#section-5.1>
- OCI Image Manifest and Layer specifications:
  <https://github.com/opencontainers/image-spec/blob/main/manifest.md>,
  <https://github.com/opencontainers/image-spec/blob/main/layer.md>
