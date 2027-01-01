<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0187: Nitro Enclaves on EC2

- **Status:** Accepted
- **Date:** 2026-12-19
- **Proposed:** 2026-12-09
- **Deciders:** Erick Bourgeois
- **Amended:** 2026-12-29 (Decision 2: what counts as the only cause of a
  scheduling refusal)
- **Related:** Roadmap 27 (Nitro Enclaves). Extends
  [ADR-0174](0174-ec2-inframachine-and-a-first-party-aws-client.md) (the
  `EC2Machine` and `banlieue-aws`), [ADR-0175](0175-ec2-guest-layer.md) (the
  EC2 guest layer and `banlieue-ec2-guest`) and
  [ADR-0162](0162-publishing-a-vmimage-into-a-cloud.md) (publishing a
  `VMImage` into a cloud). Parallels
  [ADR-0167](0167-nitrotpm-and-the-ek-public-key.md) (NitroTPM, the other
  Nitro capability of the class). Bounded by
  [ADR-0097](0097-api-ends-at-virtualmachineclaim.md) (the API ends at
  `VirtualMachineClaim`) and
  [ADR-0181](0181-all-cryptography-is-post-quantum.md) (all cryptography is
  post-quantum, with recorded third-party exceptions). Graduates under
  [ADR-0186](0186-provider-class-graduation-criteria.md) (what makes a
  provider class first-class). The three follow-ups named below (the
  enclave request's carrier, the EIF's OCI shape, a stopped enclave's
  report) are decided by
  [ADR-0197](0197-enclave-request-eif-shape-and-stopped-enclave-report.md)
  (Accepted 2026-12-20).

Implemented (roadmap 27), run live on `amd64` 2026-12-28 and 2027-01-01; an
`arm64` parent has not run through a `Provider`. Its phase 0 answered the open
questions of the Proposed text (see Resolved questions), offline and by two
live trials in `ca-central-1` on 2026-12-19 and 2026-12-20 (Amazon Linux
2023, Kairos Hadron v0.6.3 and Debian 13 parents, on `c6g.large` and
`c6a.xlarge`). Its phase A (the `banlieue-aws` client and `FakeEc2`) is done.

## Context

banlieue's `ec2` class (roadmap 24) runs a `VirtualMachine` as a hardened EC2
instance booted from an AMI banlieue published, with NitroTPM for sealed
pools (ADR-0167). The maintainer wants **AWS Nitro Enclaves** to be a
first-class part of banlieue beside the `ec2` and `lambda-microvms` classes.
Nothing in the tree models them today: the only "Nitro" in banlieue is
NitroTPM, and roadmap 24 listed Nitro Enclaves as out of scope.

What AWS documents (see References; read 2026-12-09), corrected where phase
0 measured otherwise:

1. **An enclave is carved out of a parent EC2 instance.** It is a separate,
   hardened VM created by the Nitro hypervisor from vCPUs and memory the
   parent gives up. It has **no persistent storage, no interactive access
   and no external network**; its only channel is a **vsock** to its parent.
   Each enclave runs one enclave image file (EIF); a parent can run **up to
   four** enclaves, which cannot talk to each other. Enclaves end when the
   parent stops or terminates.
2. **The parent must be enabled for it.** `RunInstances` takes
   `EnclaveOptions.Enabled=true` (launch templates carry it too);
   `DescribeInstances` reports it as `enclaveOptions.enabled`.
   `ModifyInstanceAttribute` can change it later, **on a stopped instance
   only** (measured: a running instance is refused with
   `IncorrectInstanceState`). Enclaves and **hibernation cannot be enabled
   on the same instance** (`InvalidParameterCombination`), and Outposts,
   Local Zones and Wavelength Zones do not support enclaves. IMDS exposes
   no enclave key; the guest sees the option as the presence of the
   `/dev/nitro_enclaves` device (PCI `1d0f:e4c1`), which is absent after the
   option is turned off (measured).
3. **Only some instance types support it.** `DescribeInstanceTypes` reports
   it per type as `NitroEnclavesSupport` (`supported` or `unsupported`),
   beside `NitroTpmSupport` and `HibernationSupported`, so it can be read,
   not assumed. Measured in `ca-central-1` on 2026-12-18: 571 of 835 types
   are supported (391 `x86_64`, 180 `arm64`). No single-core size is
   supported: the first supported size is the first with two physical cores
   (`.xlarge` on SMT x86, `.large` on Graviton, and `.large` on non-SMT x86
   such as `r8a.large`). No `.metal`, no `t*` and no `-flex` type is
   supported, and `a1` is not offered in the region. EC2 refuses an enclave
   on an unsupported type with `InvalidParameterValue`.
4. **Resources are carved on the parent.** AWS's allocator service
   (`nitro-enclaves-allocator.service`, configured by
   `/etc/nitro_enclaves/allocator.yaml`) pre-allocates CPUs and
   **hugepage-backed** memory away from the parent; an enclave may use at
   most what was pre-allocated. The mainline `nitro_enclaves` driver takes
   the CPU pool as one parameter, `ne_cpus`, and offlines the pool's CPUs
   itself; the pool must exclude CPU 0 and its siblings, contain whole
   cores and sit on one NUMA node, and it cannot change while any enclave
   exists (`EPERM`). With multithreading on, enclave vCPUs come in whole
   cores (an even count) and the parent keeps at least one full core; a
   2-vCPU Graviton parent gives its enclave 1. Enabling enclaves carves no
   parent memory by itself (measured: `MemTotal` is the same with the option
   on and off). Amazon Linux 2023's 6.18 kernel carries a newer driver
   whose `ne_cpus` defaults to `dynamic` (CPUs found without offlining
   them) and which donates PCIe slot memory lazily; Kairos Hadron v0.6.3
   (kernel 7.3) and Debian 13 (6.12) carry the mainline driver, with
   `ne_cpus` empty at boot and no dynamic mode (measured on both
   architectures).
5. **The tooling runs on the parent.** `nitro-cli build-enclave` turns a
   container image into an EIF on any Linux machine and prints PCR0 to
   PCR2 (and PCR8 when it signs the EIF, with an ECDSA key only);
   `nitro-cli describe-eif` prints an EIF's measurements;
   `nitro-cli run-enclave` starts it, and `--debug-mode` or
   `--attach-console` give a console at the cost of all-zero measurements.
   AWS packages the CLI (`aws-nitro-enclaves-cli`) for Amazon Linux 2 and
   2023 only. Underneath, starting an EIF is **five ioctls on
   `/dev/nitro_enclaves`** (`NE_CREATE_VM` to `NE_START_ENCLAVE`), with the
   EIF copied raw into hugepage memory; there is no terminate ioctl, and
   closing the enclave file descriptor stops the enclave. The driver
   refuses less than 64 MiB (`NE_ERR_ENCLAVE_MEM_MIN_SIZE`), an odd vCPU
   count on SMT x86 (`NE_ERR_FULL_CORES_NOT_USED`) and CIDs 1 to 3 (the
   parent is CID 3); 0 means "the hypervisor picks".
6. **Attestation is AWS's.** Inside the enclave, the Nitro Secure Module
   returns an **attestation document**: CBOR in a COSE_Sign1 envelope,
   signed **ECDSA P-384 with SHA-384** (`ES384`), chaining to the **AWS
   Nitro Enclaves root** certificate (a P-384 key valid 2019-10-28 to
   2049-10-28; AWS says to validate with CRL checks off). It carries the
   platform configuration registers: PCR0 (the enclave image), PCR1 (the
   kernel and bootstrap), PCR2 (the application), PCR3 (the parent's IAM
   role), PCR4 (the parent's instance ID), PCR8 (the EIF's signing
   certificate), plus an optional public key, user data and nonce the
   enclave chooses. A debug-mode enclave's PCRs are all zeros. PCR0 to PCR2
   are reproducible from the EIF file alone, but they depend on the build
   toolchain as well as on the container image (measured: the same image
   reaching the builder through a container engine's socket or a registry
   pull gives different ramdisks), so they must be measured from the EIF,
   never predicted from a container digest.
7. **KMS is the usual relying party.** KMS `Decrypt`, `GenerateDataKey`,
   `GenerateDataKeyPair`, `GenerateRandom` and `DeriveSharedSecret` take a
   `Recipient` (the attestation document); KMS then returns the result
   encrypted to the public key in the document (`RSAES_OAEP_SHA_256`, an RSA
   key, the only `KeyEncryptionAlgorithm`; content as CMS EnvelopedData with
   AES-256-CBC) instead of in plaintext, and a key policy can require
   `kms:RecipientAttestation:ImageSha384` or
   `kms:RecipientAttestation:PCR<n>` to equal known values. The enclave's
   own TLS client talks to KMS; the parent's vsock proxy relays TCP and
   does not terminate TLS, so **the enclave picks the key exchange**. KMS in
   both Canadian regions, standard and FIPS endpoints, offers and prefers
   `X25519MLKEM768` and also accepts classical groups; its server
   certificate is RSA-2048. KMS accepts NitroTPM attestation the same way
   (`kms:RecipientAttestation:NitroTPMPCR<n>`), under separate condition
   keys.
8. **ACM for Nitro Enclaves** is an AWS-provided enclave application that
   holds an ACM certificate's private key (RSA certificates only) for NGINX
   or Apache on the parent, over PKCS#11 on vsock. It is one consumer of the
   capability, not the capability, and it is **not offered in `ca-west-1`**.
9. **Regions.** AWS states Nitro Enclaves is supported in all AWS Regions.
   banlieue's own live work runs in `ca-central-1`, per
   `.claude/rules/canada-only-regions.md`; on banlieue's test account,
   `ca-west-1` is refused by an organisation policy even for read-only EC2
   calls (2026-12-18). On EKS, AWS's own answer is a device plugin
   (`aws-nitro-enclaves-k8s-device-plugin`) that advertises a node's enclave
   to pods; banlieue's question is different (it launches the parent).
10. **No additional charge**: the parent instance is billed as usual. The
    entry types in `ca-central-1` are `c6g.large` (arm64, USD 0.0744/h) and
    `c6a.xlarge` (x86, USD 0.1674/h).

What phase 0 measured on real instances in `ca-central-1a` (two trials,
2026-12-19 and 2026-12-20; every parent launched with enclaves enabled):

- An EIF built without `nitro-cli` booted through the five ioctls in
  production mode on both architectures, on Amazon Linux 2023, Hadron and
  Debian 13. Its attestation document verified against the pinned AWS root
  and carried the PCR0 to PCR2 computed offline from the EIF. A KMS key
  whose policy named that PCR0 decrypted for the enclave (HTTP 200 in 64 to
  95 ms, over `X25519MLKEM768`), refused the parent with an explicit deny,
  and refused the enclave once the policy named a PCR0 one digit off.
- **NitroTPM and enclaves on one instance work.** A TPM v2.0 UEFI AMI with
  enclaves enabled was accepted on `c6g.large` and `c6a.xlarge`;
  `/dev/tpm0`, `/dev/tpmrm0`, `/dev/nitro_enclaves` and `/dev/vsock` were
  all present from boot; the TPM answered while an enclave ran; and Hadron's
  first-boot sealing of `COS_PERSISTENT` to the NitroTPM unlocked again
  after a reboot with enclaves enabled.
- The driver module loaded by udev from the PCI alias with no
  configuration, 18.3 s after kernel start on Hadron (after switch-root) and
  12.9 s on Debian arm64.
- Carving in Rust (sysfs reads, per-node hugepage writes, one `ne_cpus`
  write) took 104 to 279 ms the first time and under 0.4 ms on a re-run.
  Runtime 1 GiB hugepages were reservable on Amazon Linux 2023 (both
  architectures), Hadron arm64 and Debian amd64, but not on Debian arm64
  `c6g.large`. On a 4 KiB-page
  arm64 kernel the hugepage sizes offered are 64 KiB, 2 MiB, 32 MiB and
  1 GiB; a launcher that maps only 2 MiB and 1 GiB pages failed when the
  carving step had reserved 32 MiB pages.
- `NE_CREATE_VM` to the enclave's first heartbeat: 0.43 to 0.48 s on
  Graviton (1 vCPU, 512 MiB; 2.14 s on the first run on Debian arm64) and
  1.33 s on AMD (2 vCPU, 512 MiB). `RunInstances` to a usable parent:
  about 32 s for Hadron (pre-laid, `GuestReady`) and 46 to 51 s for Debian
  (cloud-init).
- On a 4 GiB `c6g.large` the kernel sees about 3,790 MiB (about 300 MiB
  under nominal); on an 8 GiB `c6a.xlarge`, about 7,740 MiB.
- On Hadron the kernel command line ends in `console=tty1`, so
  `/dev/console` is not the serial port; and the early-boot clock is the
  systemd build epoch until time sync, about two months behind.

What banlieue already has that this touches:

- **The `ec2` class filters instance types by capability.** The provider
  reads `DescribeInstanceTypes` and publishes per failure domain which
  `VMClass`es map to a type that is offered (`vmClasses`), runs each
  architecture (`amd64VmClasses`, `arm64VmClasses`) and has NitroTPM
  (`tpmVmClasses`). Scheduling step 3d refuses a class on a type without
  NitroTPM as `NitroTpmUnsupported`, and an unpublished `tpmVmClasses`
  refuses rather than assumes
  (`crates/banlieue-controller/src/reconciler/scheduler.rs`, `ec2_reject`;
  `scheduler_tests.rs`, `ec2_tpm_class_on_a_nitro_tpm_type_needs_no_vtpm_feature`).
  The provider never reads `VMClass` and has no RBAC for it.
- **`tpmEnabled` is a `VMClass` capability** mapped by each backend to its
  own device (ADR-0039), and on `ec2` to NitroTPM on the `EC2Machine`.
- **Class-derived immutable fields are frozen at build**
  (`class_for_build`, `keep_devices`): a class edit applies to new VMs and
  pool members, not to a machine that exists.
- **The guest layer is banlieue's** (ADR-0175): a digest-pinned Rust helper
  bundle, `banlieue-ec2-guest`, gated on EC2's DMI identity, with
  `userdata`, `grow` and `ready` subcommands (one word each, no flags), and
  `GuestReady` written to the serial console. In-guest tooling is Rust,
  never shell or Python. User data is the user's opaque payload, absent when
  the VM sets none, limited to 16,384 bytes.
- **Images are digest-pinned and published by banlieue** (ADR-0162): a
  `VMImage` with an `ec2` source is built with the layer, pre-laid and
  imported as an AMI, its source digest recorded on the row.
- **The API ends at `VirtualMachineClaim`** (ADR-0097): a feature that means
  something for a VM nobody has claimed may live here; one that only means
  something once a subject, token or agent is involved belongs to the
  consumer (mediatore).

## Decision

### 1. An enclave is a capability of the `ec2` class, declared on the `VMClass`

`VMClass.spec` gains an optional `nitroEnclave` (`NitroEnclaveSpec`):

```yaml
spec:
  nitroEnclave:
    cpus: 2          # whole cores' worth of vCPUs carved for the enclave
    memoryMiB: 2048  # carved for the enclave, hugepage-backed
```

It means: every VM of this class is a parent with one isolated enclave of
this size. The schema requires `cpus >= 1` and `memoryMiB >= 64` and a
multiple of 2. The name is AWS's on purpose: every rule the field carries
(whole cores excluding CPU 0's, hugepage-backed memory, an EIF, PCR0 to PCR2)
is Nitro's, and a future SEV-SNP or TDX confidential class shares none of
them. Like `tpmEnabled`, it is a class-level capability, not a per-VM
override, and it is declared, never inferred (non-negotiable 4). **Only
`ec2` realises it.** Every other class refuses a class that sets it, in
scheduling, as `EnclaveUnsupported`: a VM that asked for an isolated enclave
must never get a plain VM.

`EC2Machine.spec` gains `enclaveEnabled`, which the provider sends as
`RunInstances` `EnclaveOptions.Enabled`. It is immutable through a
**spec-level** CEL rule: a field-level transition rule is skipped when the
old object omits a `false` bool, which would admit `false` to `true`. Its
status gains `enclaveEnabled`, read back from `DescribeInstances`, mirrored
to the `VirtualMachine` and a bound `VirtualMachineClaim` (non-negotiable 6:
status mirrors infra, so a VM reports an enclave only when EC2 says the
instance has enclaves enabled).

A class edit does not change an existing machine's enclave. The class's
`nitroEnclave` is frozen at build, as devices are (`class_for_build`, a
`keep_enclave` beside `keep_devices` copying the live
`spec.enclaveEnabled`), and applies to new VMs and pool members. banlieue
never calls `ModifyInstanceAttribute` for enclaves.

### 2. Scheduling filters instance types, as for NitroTPM

The `ec2` provider publishes a fourth list per failure domain,
`enclaveVmClasses`: the classes whose mapped instance type reports
`NitroEnclavesSupport=supported`. Beside it the provider publishes the
mapped types' sizing facts it already reads (`DefaultVCpus`,
`DefaultThreadsPerCore`, `MemoryInfo.SizeInMiB`), and **the scheduler** does
the arithmetic, since it already joins the class to the published lists and
the provider keeps its RBAC unchanged (it never reads `VMClass`). A class
fits a type when `cpus` is a multiple of `DefaultThreadsPerCore` and at most
`DefaultVCpus - DefaultThreadsPerCore` (x86 does not imply SMT: `r8a` and
`g7` have one thread per core), and `memoryMiB` is at most `SizeInMiB` less
the parent floor (Decision 3). Step 3d refuses a class with `nitroEnclave` on
a failure domain whose list omits it, or whose type it does not fit, as
`NitroEnclavesUnsupported` when that is the only cause. As with
`tpmVmClasses`, **an unpublished list refuses**: an enclave is never
assumed.

*Amended 2026-12-29, from the first live run.* "The only cause" is judged
over the failure domains the VM's selectors allow. A domain the VM's own
`failureDomainSelector` leaves out was never a candidate: the message still
names it, but it no longer turns the reason into `NoFailureDomainMatched`.
The same holds for every reason that needs a single cause
(`EnclaveImageWithoutEnclave`, `EnclaveUnsupported`, `MacHostLimitReached`
and the instance size, EC2 and Lambda MicroVM reasons).

banlieue never sends `HibernationOptions`. EC2 refuses enclaves with
hibernation (`InvalidParameterCombination`) before it checks type support,
and refuses an unsupported type with `InvalidParameterValue`, which
`banlieue-aws` classifies as a refusal, not `NotOffered`: the create path
does not move to another zone, so the scheduler's filter is the only guard.
A `RunInstances` `DryRun` success is not a placement check either: it skips
zone offering and EBS rules.

`tpmEnabled` and `nitroEnclave` on one class are **allowed**, with no binding
between them: the class must appear in both `tpmVmClasses` and
`enclaveVmClasses` (`i4g` supports enclaves but not NitroTPM, and EC2
refuses that pair with `UnsupportedOperation`). Phase 0 booted both on one
instance on both architectures. The TPM's EK path is ADR-0167's and the
enclave's attestation is AWS's, under distinct KMS condition keys; nothing
in banlieue relies on them being bound.

A `VMImage` that declares an EIF (Decision 4) on a class without
`nitroEnclave` is refused in scheduling as `EnclaveImageWithoutEnclave`; a
class with `nitroEnclave` on an image without `enclaveImage` is allowed (the
guest image or the consumer starts its own enclave, and the carving still
happens).

### 3. The guest layer carves the resources, in Rust

Carving is done in the guest by `banlieue-ec2-guest`, not by AWS's
allocator, whose script needs bash, `lscpu`, `file(1)` and a writable
directory, silently skips its release step on a read-only root and counts
arm64 64 KiB hugepages the driver refuses. Two subcommands, one word each
(ADR-0175 Decision 5):

- **`enclave`**, a oneshot run as early as possible (fragmentation grows
  with uptime), once the driver's device exists: udev loads the module by
  PCI alias with no configuration, so it is ordered on the device, not on
  `systemd-modules-load.service`. It validates the request, reserves the
  hugepages on the planned NUMA node through the per-node `nr_hugepages`
  files, then writes `ne_cpus` (whole cores, never CPU 0's core), and rolls
  the hugepages back if the pool write fails. It never touches the pool
  while an enclave runs, and it is idempotent: a re-run with the pool in
  place does nothing.
- **`enclave-run`**, a long-lived service that starts the EIF (Decision 5)
  and holds the enclave's file descriptor.

It runs **only when banlieue's enclave request is present**, and fails with
a named reason (never `GuestReady`) when the request is present but
`/dev/nitro_enclaves` is not. The device node is the guest's evidence that
the instance has enclaves enabled; IMDS carries no enclave key. Off EC2 or
without a request it does nothing.

**Page sizes.** The carving step and the launcher share one list of
hugepage sizes: **2 MiB and 1 GiB**. 64 KiB is below the driver's 2 MiB
region alignment, and 32 MiB pages (offered on 4 KiB-page arm64 kernels) are
not used: the trial's launcher could not map them, and they were not tested
as enclave regions. 1 GiB pages are taken when the kernel can reserve them
at run time and 2 MiB pages make up the rest, since run-time 1 GiB
reservation failed on one of the images measured. A 1 GiB reservation
on the kernel command line (one extra reboot) is a later decision, once
`max_mem_regions` is known (the mainline driver does not print it).

**Parent floor.** The parent keeps at least **1 GiB** of the memory its
kernel sees. The scheduler can only see nominal MiB, which overstates
`MemTotal` (by about 300 MiB on a 4 GiB type and 450 MiB on an 8 GiB type,
measured), so the scheduler checks `SizeInMiB - 1024` as an upper bound and
the `enclave` step refuses, with a named reason and no `GuestReady`, a
request that would leave less than 1 GiB of `MemTotal` to the parent. A
scheduler-side deduction for the nominal gap, measured across sizes, is a
phase C task.

**Drivers.** banlieue's images carry the mainline driver (Hadron v0.6.3,
kernel 7.3), which has a static pool only; that is what this decision
targets. A newer driver that reports `ne_cpus` as `dynamic` (Amazon Linux
2023) is treated as "no pool to set up": the step writes no CPU list and
still reserves the hugepages. Hadron's arm64 modules are unsigned (the
kernel is tainted 8192), so enabling `module.sig_enforce` or lockdown on
Graviton would need Hadron to sign them or build the driver in.

How the request reaches the guest is a **follow-up for ADR-0197**. The
Proposed text said "under a banlieue-owned key in the user data", but user
data is the user's opaque payload and may be absent. The candidates are an
appended banlieue cloud-config document, an `EC2Machine.spec` value
delivered as an instance tag over IMDS, or a strict
`# banlieue-enclave: cpus=N memory_mib=M` line; whichever is chosen, the
helper copies it to `COS_OEM` for later boots, as `userdata` does.

### 4. The enclave image is a digest-pinned part of the `VMImage`

`VMImage.spec` gains an optional `enclaveImage`: a
`<repository>@sha256:<digest>` OCI reference holding one EIF. The image
builder pulls it by digest into the build at a fixed path; the digest is the
integrity, nothing is fetched at boot, and the EIF is covered by the AMI's
own source digest. Its exact OCI shape is a **follow-up for ADR-0197**: the
candidates are the `OciArtifact` single-file path (ADR-0142) extended with
an EIF media type (`banlieue_oci::Client::pull_file` accepts only banlieue's
disk media type today), or a `FROM scratch` image with the EIF at
`/usr/share/banlieue/enclave/enclave.eif`. Either way the image builder
extracts the file and measures it.

The image builder records the EIF's **measurements** on the `VMImage`
status, `status.enclaveMeasurements`: `pcr0`, `pcr1`, `pcr2`, and `pcr8`
when the EIF is signed (SHA-384 hex), plus `image`, the `enclaveImage`
digest they came from. They are computed from the EIF itself at build time
by banlieue's own EIF section reader on SHA-384 (sha2 or aws-lc-rs),
applying the header-flag fold into PCR0; phase 0's reader of about 100
lines matches AWS's library on 7 EIFs (x86, arm64, PCIe flags, signed).
`aws-nitro-enclaves-image-format` is not used: it pulls OpenSSL even
without default features. A producer's OCI annotations may be compared as a
cross-check, never trusted: PCR0 and PCR2 depend on the build toolchain as
well as on the image digest, so banlieue measures the EIF, never predicts
it.

This is the part a consumer cannot get elsewhere before any instance
exists: it is what a KMS key policy names
(`kms:RecipientAttestation:ImageSha384` is PCR0). banlieue **publishes**
them; it never vouches for them (ADR-0045's rule), and the consumer's
verifier still checks the attestation document, which carries the
enclave's live PCRs, against AWS's root. Every provider can patch
`vmimages/status`, so a ValidatingAdmissionPolicy lets only the image
builder's ServiceAccount write `status.enclaveMeasurements`.

The guide says two more things. PCR1 is fixed by AWS's kernel and bootstrap
blobs, so a policy pinning PCR1 alone breaks when AWS updates them: pin
PCR0, or PCR1 and PCR2 together. And `nitro-cli build-enclave` embeds the
builder's full `docker inspect` output (home path, user name) in the EIF's
metadata section; build with `eif_build` (no Docker info, an explicit build
time, no kernel config) or strip it.

### 5. banlieue starts the declared enclave; readiness waits for it

When the image declares an EIF, `enclave-run` starts it after carving, with
the class's CPUs and memory, through the driver's ioctls from
`banlieue-ec2-guest` (no `nitro-cli`), in **production mode only**: the start
ioctl is always called with `flags=0` and the debug constant is never
defined (unit-tested), because a debug enclave's PCRs are zeros and its
console is readable from the parent, which would let a consumer believe it
has an isolated enclave when it has neither measurement nor isolation.

The enclave's CID is fixed by the helper at a value of 4 or more, never
`U32_MAX`, and recorded in the guest only. The boot timeout follows
`nitro-cli`'s formula (90 s per started 6 GiB of EIF plus 90 s per started
100 GiB of memory, at least 180 s). `ready` writes `GuestReady` only once
the enclave's heartbeat (vsock CID 3, port 9000, byte `0xB7`) has been
echoed, so a pool's warm member is warm with its enclave. The helper's
console lines go to `ttyS0` directly, as `GuestReady` already does, never
to `/dev/console`, which is `tty1` on Hadron.

The enclave's lifetime is `enclave-run`'s: if it exits, the enclave has
stopped, and it is not restarted behind the consumer's back. A pool member
whose enclave stopped is failed so the pool replaces it; how that reaches
the provider after `GuestReady` is part of the ADR-0197 follow-up.

What runs **inside** the enclave, and everything it talks to over vsock
(a KMS proxy, an application protocol), is the image owner's: banlieue
starts the EIF and does not run, configure or proxy for the application.

### 6. Attestation, KMS and ACM stay with the consumer (ADR-0097)

banlieue does not request, verify or relay attestation documents, does not
call KMS with a recipient, does not write KMS key policies and does not
install ACM for Nitro Enclaves. Each of those means something only once a
subject or a key owner is involved, which is ADR-0097 Decision 5's test for
"belongs to the consumer". banlieue's part ends at: the parent was launched
with enclaves enabled (mirrored), the enclave was carved and started from a
digest-pinned EIF (`GuestReady`), and the EIF's build-time measurements are
published (`VMImage.status`). The provider guide shows a consumer how to
write a KMS key policy from them and how to verify a document against the
AWS root, and warns that a verifier running early in a Hadron boot must
wait for time sync, since the early clock is months behind and certificate
validity would be judged against it.

The provider's IAM gains nothing for this: `RunInstances` with enclaves
needs no new action, and no banlieue identity holds a KMS grant for an
enclave key.

### 7. The post-quantum rule: three recorded third-party exceptions

ADR-0181 requires every key banlieue chooses to be post-quantum, and a
classical one only where a verifier banlieue does not control forces it,
recorded in threat model §8. Nitro Enclaves bring three such primitives,
none chosen by banlieue:

- **The attestation document's signature is ECDSA P-384** (COSE `ES384`),
  by AWS's Nitro Attestation PKI (a 30-year root, SHA-256 fingerprint
  `64:1A:03:21:A3:E2:44:EF:E4:56:46:31:95:D6:06:31:7E:D7:CD:CC:3C:17:56:E0:98:93:F3:C6:8F:79:BB:5B`,
  pinned in the guide and in the phase F test). banlieue neither signs nor
  verifies it in the product. It is the class of key ADR-0181 and
  `.claude/rules/post-quantum-crypto.md` section 3 put out of scope
  ("hardware keys banlieue does not choose"); it meets the P-384 floor.
  Recorded in §8 with *Revisit when* AWS offers an ML-DSA or composite
  attestation signature.
- **KMS's recipient encryption is RSA** (`RSAES_OAEP_SHA_256` to the
  enclave's RSA public key; the AWS SDK defaults to RSA-2048; content
  encrypted with AES-256-CBC in CMS). A `CiphertextForRecipient` relayed
  through the parent is classical public-key encryption, exposed to
  "harvest now, decrypt later" by anyone who records it (the parent, or a
  host that copied its memory). It is the consumer's call, not banlieue's,
  but the guide says so plainly and recommends RSA-4096 where the consumer
  chooses the key (it fits the attestation document's 1024-byte
  `public_key`; phase 0 used it), and §8 records it, with *Revisit when*
  KMS offers an ML-KEM recipient.
- **The enclave-to-KMS TLS** is negotiated by the consumer's enclave image
  and relayed by the parent. KMS offers and prefers `X25519MLKEM768`
  (measured 2026-12-18 from outside, both Canadian regions, standard and
  FIPS endpoints, and 2026-12-19 and 2026-12-20 from inside an enclave with
  a rustls and aws-lc-rs client) but accepts classical groups, and its
  server authentication is RSA-2048, so banlieue cannot guarantee the
  group. AWS's reference `kmstool` pins TLS libraries whose default policy
  is classical (not measured). §8 records it with *Revisit when* KMS refuses
  classical groups.

banlieue does not sign EIFs (PCR8). If a later decision has it sign them,
the key is ECDSA P-384 at least, since AWS accepts only ECDSA there, and the
verifier (the Nitro platform and KMS) is recorded in §8 the same way. Any
test code that checks an attestation document's signature uses aws-lc-rs
(ECDSA P-384 and SHA-384 are there), never `ring` or a RustCrypto curve
crate.

### 8. Live tests run in Canada

Every instance a test launches for this is in `ca-central-1`; `ca-west-1`
only once the organisation policy on the test account allows it. If an
enclave-capable type, size or quota is not available, the run stops and
asks; it never falls back to a US region
(`.claude/rules/canada-only-regions.md`).

### 9. What "first-class" means here

The capability is first-class when it meets ADR-0186's graduation criteria
for the `ec2` class it extends. For this ADR that requires at least:

- the unit tier, with `FakeEc2` **refusing** what EC2 refuses (enclaves with
  hibernation, `InvalidParameterCombination`, checked first; enclaves on an
  unsupported type, `InvalidParameterValue`, with EC2's text), per
  `rules/testing.md` rule 1. There is no separate vCPU-floor check: EC2
  folds the floor into the type's flag. A fake `/dev/nitro_enclaves` refuses
  what the driver refuses (below 64 MiB, partial cores, CIDs 1 to 3, a pool
  change while an enclave runs);
- a live e2e in `ca-central-1`, in the production topology and identities
  (rule 3), that launches an enclave machine to `GuestReady`, verifies an
  attestation document from inside the enclave against the AWS root and
  checks its PCR0 to PCR2 equal the ones banlieue published, and shows a
  KMS key whose policy names that PCR0 decrypting for the enclave and
  refusing the parent;
- a pool e2e (warm across two zones, claim, refill) and a refusal case
  (a class on a type without support is `NitroEnclavesUnsupported`);
- the guide section, the comparison row, CALM, and a threat-model full pass
  with the three §8 entries above.

## Consequences

- One field on `VMClass`, two on `EC2Machine`, two on `VMImage` (with
  `enclaveMeasurements.image`) and one mirrored on `VirtualMachine` and
  `VirtualMachineClaim`; a fourth published list and the published sizing
  facts; three scheduling reasons (`NitroEnclavesUnsupported`,
  `EnclaveUnsupported`, `EnclaveImageWithoutEnclave`); one admission policy
  on `vmimages/status`. No new CRD, controller, provider class or IAM grant.
- No kernel change: Hadron v0.6.3 ships the driver and udev loads it. The
  guest helper grows two subcommands, and every `ec2` guest layer gains the
  enclave steps, which are no-ops without an enclave request.
- A pool of enclave members is meaningful on its own (a warm parent with its
  enclave running), so pools need no change; what a claim does with the
  enclave is the consumer's.
- The published PCRs make KMS policies writable before any instance exists,
  which is the main thing a consumer cannot do without banlieue's help, since
  banlieue built the EIF into the image.
- An enclave carved from the parent shrinks the parent: on `c6g.large` an
  enclave leaves the parent 1 vCPU, on `c6a.xlarge` 2 vCPUs, and the parent
  keeps at least 1 GiB of the memory its kernel sees. The guide shows the
  arithmetic; the class's `hardware.cpus` and `memoryMiB` stay the instance
  type's, as today (ADR-0160).
- Measured cost of the enclave on the boot path: carving well under 0.3 s
  and the enclave's start 0.43 s (Graviton) to 1.33 s (AMD), against about
  32 s from `RunInstances` to a ready Hadron parent.
- A class can be sealed (NitroTPM) and carry an enclave; the two stay
  separate trust paths.
- banlieue now ships three classical primitives in a path it provisions, all
  AWS's or the consumer's and recorded in §8. Nothing banlieue signs or
  verifies is classical.
- ADR-0197 (Accepted 2026-12-20) decides the three follow-ups before
  phase E: the enclave request's carrier to the guest (a banlieue user data
  envelope), the enclave image's OCI shape (a one-file `FROM scratch`
  image), and how a stopped enclave reaches the provider after `GuestReady`
  (an `EnclaveRunning` condition read from the console).

## Alternatives considered

- **A new provider class (`nitro-enclaves`) with its own InfraMachine.**
  Rejected: an enclave has no address, disk, network or lifecycle of its own,
  and ends with its parent; a separate class would have to
  launch and own an EC2 instance anyway, duplicating the whole `ec2` provider
  (placement, quota, tags, orphan sweep, AMIs, IMDS hardening) to add one
  launch flag. It would also break non-negotiable 6 in spirit: the
  infrastructure that exists is an EC2 instance.
- **A new CRD per enclave (`NitroEnclave` pointing at a `VirtualMachine`).**
  Rejected for now: one enclave per parent is the only shape banlieue
  offers, and the enclave is started from the image, so a second object
  would only mirror the parent's. If the up to four enclaves AWS allows per
  parent, or enclaves whose image changes without replacing the VM, are
  ever needed, that is the decision to revisit.
- **A backend-neutral `VMClass.spec.enclave`.** Rejected: nothing it carries
  would mean the same on a SEV-SNP or TDX class, and a neutral name invites
  reuse with different semantics.
- **AWS's EKS device plugin model** (a node advertises its enclave and a
  pod asks for it). Not applicable: it assumes the parent is a Kubernetes
  node running the workload, while a banlieue VM is the workload's whole
  machine; a consumer that wants it can still run it inside a guest.
- **An `ec2`-only field on `EC2Machine` or the `Provider`'s size mapping,
  with nothing on `VMClass`.** Rejected: the class is what a user picks, and
  the scheduler must be able to refuse a placement that cannot carry an
  enclave; a capability the user cannot ask for would be inferred from the
  type mapping, which non-negotiable 4 forbids.
- **Use `VMClass.spec.features` (`nitro-enclaves`).** Rejected: features are
  booleans the scheduler matches against `Provider` features, and on `ec2`
  the answer depends on the mapped type per zone, as `vtpm` did before
  ADR-0167 replaced it with `tpmVmClasses`. An enclave also needs a size.
- **AWS's packaged allocator in the image.** Rejected: it is a bash script
  that needs `lscpu`, `file(1)` and a writable directory, skips its release
  step silently on a read-only root, counts hugepage sizes the driver
  refuses, and changes upstream without notice; the Rust step does the same
  work with sysfs writes and was measured on the real driver.
- **Bundle `nitro-cli`.** Rejected: it pulls `openssl-sys` (refused by the
  post-quantum rule), links glibc and system OpenSSL dynamically (26.8 MB),
  so it cannot be a static bundle (ADR-0175), and it keeps "never debug" a
  promise rather than a property. It stays useful as an oracle in live
  tests.
- **The provider reads `VMClass` to check sizing.** Rejected: it would need
  new RBAC on `vmclasses`, while publishing the type facts it already reads
  lets the scheduler do the arithmetic it is placed to do.
- **Trust PCRs from OCI annotations.** Rejected: PCRs depend on the
  toolchain, so a producer's claim cannot be tied to the container digest;
  the file is the only source.
- **Leave the EIF to the consumer entirely** (it ships the EIF in user data
  or its own image, and banlieue only flips `EnclaveOptions`). Kept as the
  allowed case without `enclaveImage`, rejected as the only case: banlieue
  builds the image, so it is the one party that can publish the EIF's
  measurements before launch, which is what makes KMS policies writable for
  a pool.
- **Publish runtime PCRs read from each instance.** Rejected: the only
  source is the enclave or the parent, and a guest-reported measurement is
  exactly what a verifier must not trust (ADR-0167's argument for the EK).
  The attestation document is the runtime proof, and it goes to the
  consumer's verifier directly.
- **Offer debug mode for development.** Rejected: its PCRs are zeros, so a
  KMS policy that works in debug cannot be the one used in production, and a
  debug enclave's console is the parent's to read.
- **Toggle enclaves on a stopped VM with `ModifyInstanceAttribute`.**
  Rejected: it needs the instance stopped, and a class edit freezes rather
  than rewrites existing machines; a different enclave setting is a new VM.

## Resolved questions

Answered by the maintainer on 2026-12-19, from phase 0's evidence.

1. **Field placement.** `VMClass.spec.nitroEnclave` (`NitroEnclaveSpec`),
   AWS-named, because every rule it carries is Nitro's; other classes refuse
   it as `EnclaveUnsupported` (Decision 1).
2. **Allocator.** Rust in `banlieue-ec2-guest`, with no fallback to AWS's
   allocator, which misbehaves on a read-only root; measured at 104 to
   279 ms on the real driver (Decision 3).
3. **`nitro-cli` or ioctls.** Ioctls from `banlieue-ec2-guest`; nothing is
   bundled. Five ioctls booted the EIF on both architectures and three
   distributions (Decision 5).
4. **One enclave per parent.** One. A separate CRD is the decision to revisit
   if a consumer ever needs to start, stop or replace enclaves; the driver's
   single CPU pool, frozen while any enclave runs, would make that its own
   code on the parent.
5. **Measurement source.** The image builder computes PCR0 to PCR2 from the
   EIF with banlieue's own reader and records the EIF's digest beside them;
   annotations are a cross-check at most (Decision 4).
6. **NitroTPM with enclaves.** Allowed on one class, with no binding between
   the two; the scheduler intersects `tpmVmClasses` and `enclaveVmClasses`.
   Phase 0 booted both together, and Hadron's TPM sealing survived a reboot
   with enclaves enabled (Decision 2).
7. **Parent floor.** 1 GiB of the memory the parent's kernel sees, checked
   by the guest; the scheduler checks nominal `SizeInMiB - 1024` as an upper
   bound until phase C measures the nominal gap across sizes (Decision 3).
8. **ACM for Nitro Enclaves.** Out of scope: a consumer choice, RSA
   certificates only, not offered in `ca-west-1`. The guide points to AWS's
   documentation in one line.
9. **`ca-west-1`.** `ca-central-1` is enough for graduation; `ca-west-1`
   runs once the test account's organisation policy allows it (Decision 8).
10. **Changing the option on a stopped VM.** `enclaveEnabled` is immutable
    (a spec-level CEL rule) and frozen at build like devices, so a class
    edit applies to new VMs and pool members only; banlieue never calls
    `ModifyInstanceAttribute` for it (Decision 1).

## References

- AWS Nitro Enclaves User Guide, What is Nitro Enclaves (requirements, supported types, regions, pricing):
  <https://docs.aws.amazon.com/enclaves/latest/user/nitro-enclave.html>
- Nitro Enclaves concepts (parent, vsock, no storage or network):
  <https://docs.aws.amazon.com/enclaves/latest/user/nitro-enclave-concepts.html>
- Installing the CLI and the allocator:
  <https://docs.aws.amazon.com/enclaves/latest/user/nitro-enclave-cli-install.html>
- `nitro-cli run-enclave`:
  <https://docs.aws.amazon.com/enclaves/latest/user/cmd-nitro-run-enclave.html>
- Cryptographic attestation (attestation document, PCRs):
  <https://docs.aws.amazon.com/enclaves/latest/user/set-up-attestation.html>
- Verifying the root of trust (COSE_Sign1, ECDSA P-384, the AWS root):
  <https://docs.aws.amazon.com/enclaves/latest/user/verify-root.html>
- AWS KMS cryptographic attestation (operations taking `Recipient`):
  <https://docs.aws.amazon.com/kms/latest/developerguide/cryptographic-attestation.html>
- KMS `RecipientInfo` (`RSAES_OAEP_SHA_256` only):
  <https://docs.aws.amazon.com/kms/latest/APIReference/API_RecipientInfo.html>
- KMS condition keys (`kms:RecipientAttestation:*`):
  <https://docs.aws.amazon.com/service-authorization/latest/reference/list_awskeymanagementservice.html>
- Using KMS from an enclave (the vsock proxy, a sample key policy):
  <https://docs.aws.amazon.com/enclaves/latest/user/kms.html>,
  <https://docs.aws.amazon.com/enclaves/latest/user/connect-enclave-kms.html>
- `nitro-cli build-enclave` and `describe-eif`:
  <https://docs.aws.amazon.com/enclaves/latest/user/cmd-nitro-build-enclave.html>,
  <https://docs.aws.amazon.com/enclaves/latest/user/cmd-nitro-describe-eif.html>
- Multiple enclaves per parent:
  <https://docs.aws.amazon.com/enclaves/latest/user/multiple-enclaves.html>
- Nitro Enclaves on EKS (the device plugin):
  <https://docs.aws.amazon.com/enclaves/latest/user/kubernetes.html>
- EC2 API, `RunInstances` (no enclaves with hibernation) and
  `ModifyInstanceAttribute` (`enclaveOptions`):
  <https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_RunInstances.html>,
  <https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_ModifyInstanceAttribute.html>
- NitroTPM prerequisites:
  <https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/enable-nitrotpm-prerequisites.html>
- ACM for Nitro Enclaves:
  <https://docs.aws.amazon.com/enclaves/latest/user/nitro-enclave-refapp.html>
- EC2 API, `EnclaveOptionsRequest`:
  <https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_EnclaveOptionsRequest.html>
- EC2 API, `InstanceTypeInfo` (`NitroEnclavesSupport`):
  <https://docs.aws.amazon.com/AWSEC2/latest/APIReference/API_InstanceTypeInfo.html>
- Nitro Enclaves FAQs:
  <https://aws.amazon.com/ec2/nitro/nitro-enclaves/faqs/>
- The Linux `nitro_enclaves` driver (ioctls, `ne_cpus`):
  <https://docs.kernel.org/virt/ne_overview.html>
