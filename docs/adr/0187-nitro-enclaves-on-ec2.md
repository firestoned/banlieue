<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0187: Nitro Enclaves on EC2

- **Status:** Proposed
- **Date:** 2026-12-09
- **Deciders:** Erick Bourgeois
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
  ADR-0186 (what makes a provider class first-class).

Not implemented. Roadmap 27 implements it; its phase 0 answers the open
questions at the end before this ADR is Accepted.

## Context

banlieue's `ec2` class (roadmap 24) runs a `VirtualMachine` as a hardened EC2
instance booted from an AMI banlieue published, with NitroTPM for sealed
pools (ADR-0167). The maintainer wants **AWS Nitro Enclaves** to be a
first-class part of banlieue beside the `ec2` and `lambda-microvms` classes.
Nothing in the tree models them today: the only "Nitro" in banlieue is
NitroTPM, and roadmap 24 listed Nitro Enclaves as out of scope.

What AWS documents (see References; read 2026-12-09):

1. **An enclave is carved out of a parent EC2 instance.** It is a separate,
   hardened VM created by the Nitro hypervisor from vCPUs and memory the
   parent gives up. It has **no persistent storage, no interactive access
   and no external network**; its only channel is a **vsock** to its parent.
   Each enclave runs one enclave image file (EIF); a parent can run **up to
   four** enclaves, which cannot talk to each other. Enclaves end when the
   parent stops or terminates.
2. **The parent must be enabled for it.** `RunInstances` takes
   `EnclaveOptions.Enabled=true` (launch templates carry it too);
   `ModifyInstanceAttribute` can change it later, and whether that needs a
   stopped instance is not stated by AWS. `DescribeInstances` reports it as
   `enclaveOptions.enabled`. Enclaves and **hibernation cannot be enabled on
   the same instance**, and Outposts, Local Zones and Wavelength Zones do
   not support enclaves.
3. **Only some instance types support it.** Most Intel, AMD and Graviton
   Nitro types, by a published allow-list per family whose pattern is: the
   smallest size excluded (`.large` on Intel and AMD, so 4 vCPUs is the
   floor; `.medium` on Graviton, so 2 vCPUs is the floor), `.metal` excluded
   in most families, and no `t` (`t3`, `t3a`, `t4g`) or `a1` family at all.
   `DescribeInstanceTypes` reports it per type as `NitroEnclavesSupport`
   (`supported` or `unsupported`), beside `NitroTpmSupport` and
   `HibernationSupported`, so it can be read, not assumed.
4. **Resources are carved on the parent.** The allocator service
   (`nitro-enclaves-allocator.service`, configured by
   `/etc/nitro_enclaves/allocator.yaml`: `memory_mib`, `cpu_count`; default
   512 MiB and 2 vCPUs) pre-allocates CPUs and **hugepage-backed** memory
   away from the parent; an enclave may use at most what was pre-allocated.
   With multithreading on, enclave vCPUs come in whole cores (an even
   count) and the parent keeps at least one full core (2 vCPUs); a 2-vCPU
   Graviton parent gives its enclave 1. Four 4-vCPU enclaves need an
   18-vCPU parent.
5. **The tooling runs on the parent.** `nitro-cli build-enclave` turns a
   container image into an EIF on any Linux machine and prints PCR0 to
   PCR2 (and PCR8 when it signs the EIF, with an ECDSA key only);
   `nitro-cli describe-eif` prints an EIF's measurements;
   `nitro-cli run-enclave` starts it (`--cpu-count` or `--cpu-ids`,
   `--memory` of at least 64 MiB, `--eif-path`, `--enclave-cid` of 4 or
   more; the parent is CID 3), and `--debug-mode` or `--attach-console`
   give a console at the cost of all-zero measurements. AWS packages the
   CLI (`aws-nitro-enclaves-cli`) for Amazon Linux 2 and 2023 only, and
   points other distributions at its source.
6. **Attestation is AWS's.** Inside the enclave, the Nitro Secure Module
   returns an **attestation document**: CBOR in a COSE_Sign1 envelope,
   signed **ECDSA P-384 with SHA-384**, chaining to the **AWS Nitro
   Enclaves root** certificate. It carries the platform configuration
   registers: PCR0 (the enclave image), PCR1 (the kernel and bootstrap),
   PCR2 (the application), PCR3 (the parent's IAM role), PCR4 (the parent's
   instance ID), PCR8 (the EIF's signing certificate), plus an optional
   public key, user data and nonce the enclave chooses. A debug-mode
   enclave's PCRs are all zeros.
7. **KMS is the usual relying party.** KMS `Decrypt`, `GenerateDataKey`,
   `GenerateDataKeyPair`, `GenerateRandom` and `DeriveSharedSecret` take a
   `Recipient` (the attestation document); KMS then returns the result
   encrypted to the public key in the document (`RSAES_OAEP_SHA_256`, an RSA
   key) instead of in plaintext, and a key policy can require
   `kms:RecipientAttestation:ImageSha384` or
   `kms:RecipientAttestation:PCR<n>` (PCR0 to PCR31; also
   `kms:RecipientAttestation:PCR8:ServiceName`) to equal known values.
   `RSAES_OAEP_SHA_256` is the only `KeyEncryptionAlgorithm`. The parent only
   relays the request through the vsock proxy that ships with the CLI
   (`nitro-enclaves-vsock-proxy.service`, allowlisted KMS endpoints) and
   never sees the plaintext. KMS accepts NitroTPM attestation the same way
   (`kms:RecipientAttestation:NitroTPMPCR<n>`).
8. **ACM for Nitro Enclaves** is an AWS-provided enclave application that
   holds an ACM certificate's private key (RSA certificates only) for NGINX
   or Apache on the parent, over PKCS#11 on vsock. It is one consumer of the
   capability, not the capability, and it is **not offered in `ca-west-1`**.
9. **Regions.** AWS states Nitro Enclaves is supported in all AWS Regions;
   neither Canadian region is named or excluded. banlieue's own live work
   runs in `ca-central-1` (and may use `ca-west-1`), per
   `.claude/rules/canada-only-regions.md`. Phase 0 confirms which supported
   types are offered there with `DescribeInstanceTypes`, launching nothing.
   On EKS, AWS's own answer is a device plugin
   (`aws-nitro-enclaves-k8s-device-plugin`) that advertises a node's enclave
   to pods; banlieue's question is different (it launches the parent).
10. **No additional charge**: the parent instance is billed as usual.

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
- **`tpmEnabled` is a `VMClass` capability** mapped by each backend to its
  own device (ADR-0039), and on `ec2` to NitroTPM on the `EC2Machine`.
- **The guest layer is banlieue's** (ADR-0175): a digest-pinned Rust helper
  bundle, `banlieue-ec2-guest`, gated on EC2's DMI identity, with
  `userdata`, `grow` and `ready` subcommands, and `GuestReady` reported on
  the console. In-guest tooling is Rust, never shell or Python.
- **Images are digest-pinned and published by banlieue** (ADR-0162): a
  `VMImage` with an `ec2` source is built with the layer, pre-laid and
  imported as an AMI, its source digest recorded on the row.
- **The API ends at `VirtualMachineClaim`** (ADR-0097): a feature that means
  something for a VM nobody has claimed may live here; one that only means
  something once a subject, token or agent is involved belongs to the
  consumer (mediatore).

## Decision

### 1. An enclave is a capability of the `ec2` class, declared on the `VMClass`

`VMClass.spec` gains an optional `enclave`:

```yaml
spec:
  enclave:
    cpus: 2          # whole cores' worth of vCPUs carved for the enclave
    memoryMiB: 2048  # carved for the enclave, hugepage-backed
```

It means: every VM of this class is a parent with one isolated enclave of
this size. AWS allows up to four per parent; banlieue offers one in this
decision (open question 4). Like `tpmEnabled`, it is a class-level capability, not a per-VM
override, and it is declared, never inferred (non-negotiable 4). The field
is backend-neutral in shape, but in this decision **only `ec2` realises
it** (as a Nitro Enclave). Every other class refuses a class that sets it,
in scheduling, as `EnclaveUnsupported`: a VM that asked for an isolated
enclave must never get a plain VM.

`EC2Machine.spec` gains `enclaveEnabled` (immutable, like `zone`), which the
provider sends as `RunInstances` `EnclaveOptions.Enabled`. Its status gains
`enclaveEnabled`, read back from `DescribeInstances`, mirrored to the
`VirtualMachine` and a bound `VirtualMachineClaim` (non-negotiable 6: status
mirrors infra, so a VM reports an enclave only when EC2 says the instance
has enclaves enabled).

### 2. Scheduling filters instance types, as for NitroTPM

The `ec2` provider publishes a fourth list per failure domain,
`enclaveVmClasses`: the classes whose mapped instance type reports
`NitroEnclavesSupport=supported` **and** leaves room for the class's
enclave, that is `enclave.cpus` is a whole number of cores and at most the
type's vCPUs less one full core (from `DescribeInstanceTypes`' vCPU and
threads-per-core info), `enclave.memoryMiB` is at least 64 and below the
type's memory less a parent floor, and the type does not require
hibernation (banlieue never enables it). Step 3d refuses a class with `enclave`
on a failure domain whose list omits it, as `NitroEnclavesUnsupported` when
that is the only cause. As with `tpmVmClasses`, **an unpublished list
refuses**: an enclave is never assumed.

`tpmEnabled` and `enclave` on one class are allowed only if phase 0 shows
EC2 accepts both on one launch (open question 6); until then the class is
refused at scheduling with a named reason rather than failing at
`RunInstances`.

The sizing check lives in the provider's published list, not in admission,
because the instance type is a per-`Provider` mapping (ADR-0160): the same
class can fit one `Provider`'s type and not another's.

### 3. The guest layer carves the resources, in Rust

Carving is done in the guest, by a new `banlieue-ec2-guest enclave`
subcommand run in the `boot` stage of ADR-0175's layer, **only when the
instance has enclaves enabled** (read from IMDS before IMDS is turned off,
and recorded on `COS_OEM` for later boots like the instance ID). It sets up
what AWS's allocator service does, from the class's sizes, which the
controller renders into the machine's user data under a banlieue-owned key:
the CPU pool for the `nitro_enclaves` driver (whole cores, never core 0)
and the hugepages for the memory. It is idempotent and does nothing off EC2
or on an instance without enclaves. If phase 0 shows the work cannot be done
without AWS's allocator (open question 2), the layer runs AWS's packaged
allocator instead and this decision is amended; it never runs shell steps
of banlieue's own.

### 4. The enclave image is a digest-pinned part of the `VMImage`

`VMImage.spec` gains an optional `enclaveImage`: a
`<repository>@sha256:<digest>` OCI reference to a one-file artifact holding
an EIF, the same delivery as the guest helper's bundle (ADR-0175 Decision
3) and Firecracker's `OciArtifact` (ADR-0142). The image builder pulls it
by digest into the build as a bundle at a fixed path; the digest is the
integrity, nothing is fetched at boot, and the EIF is covered by the AMI's
own source digest.

The image builder records the EIF's **measurements** on the `VMImage`
status, `status.enclaveMeasurements` (`pcr0`, `pcr1`, `pcr2`, and `pcr8`
when the EIF is signed, SHA-384 hex), computed from the EIF itself at build
time. This is the part a consumer cannot get elsewhere before any instance
exists: it is what a KMS key policy names
(`kms:RecipientAttestation:ImageSha384` is PCR0). banlieue **publishes**
them; it never vouches for them (ADR-0045's rule), and the consumer's
verifier still checks the attestation document, which carries the
enclave's live PCRs, against AWS's root.

A `VMImage` with `enclaveImage` used by a class without `enclave` is refused
in scheduling; a class with `enclave` on an image without `enclaveImage` is
allowed (the guest image or the consumer starts its own enclave).

### 5. banlieue starts the declared enclave; readiness waits for it

When the image declares an EIF, `banlieue-ec2-guest enclave` starts it after
carving, with the class's CPUs and memory, in **production mode only**:
`--debug-mode` is never offered, because a debug enclave's PCRs are zeros
and its console is readable from the parent, which would let a consumer
believe it has an isolated enclave when it has neither measurement nor
isolation. `ready` writes `GuestReady` only once the enclave is running, so a
pool's warm member is warm with its enclave. The enclave's CID is fixed by
the helper and recorded in the guest only.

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
AWS root.

The provider's IAM gains nothing for this: `RunInstances` with enclaves
needs no new action, and no banlieue identity holds a KMS grant for an
enclave key.

### 7. The post-quantum rule: two recorded third-party exceptions

ADR-0181 requires every key banlieue chooses to be post-quantum, and a
classical one only where a verifier banlieue does not control forces it,
recorded in threat model §8. Nitro Enclaves bring two such primitives,
neither chosen by banlieue:

- **The attestation document's signature is ECDSA P-384** (COSE `ES384`),
  by AWS's Nitro Attestation PKI (a 30-year root). banlieue neither signs nor verifies it. It is the class
  of key ADR-0181 and `.claude/rules/post-quantum-crypto.md` section 3 put
  out of scope ("hardware keys banlieue does not choose"); it meets the
  P-384 floor. Recorded in §8 with *Revisit when* AWS offers an ML-DSA or
  composite attestation signature.
- **KMS's recipient encryption is RSA** (`RSAES_OAEP_SHA_256` to the
  enclave's RSA public key). A `CiphertextForRecipient` relayed through the
  parent is classical public-key encryption, exposed to "harvest now,
  decrypt later" by anyone who records it (the parent, or a host that
  copied its memory). It is the consumer's call, not banlieue's, but the
  guide says so plainly and §8 records it, with *Revisit when* KMS offers an
  ML-KEM recipient.

banlieue does not sign EIFs (PCR8). If a later decision has it sign them,
the key is ECDSA P-384 at least, since AWS accepts only ECDSA there, and the
verifier (the Nitro platform and KMS) is recorded in §8 the same way.

The TLS from the parent's vsock proxy to KMS is a TLS link banlieue does
not own at both ends; it is measured with the PQ probe in phase 0 and
recorded like the other AWS endpoints (ADR-0170). Any test code that checks
an attestation document's signature uses aws-lc-rs (ECDSA P-384 and
SHA-384 are there), never `ring` or a RustCrypto curve crate.

### 8. Live tests run in Canada

Every instance a test launches for this is in `ca-central-1` (or
`ca-west-1`). If an enclave-capable type, size or quota is not available
there, the run stops and asks; it never falls back to a US region
(`.claude/rules/canada-only-regions.md`).

### 9. What "first-class" means here

The capability is first-class when it meets ADR-0186's graduation criteria
for the `ec2` class it extends. For this ADR that requires at least:

- the unit tier, with `FakeEc2` **refusing** what EC2 refuses (enclaves on an
  unsupported type or one below the vCPU floor, with hibernation), per
  `rules/testing.md` rule 1;
- a live e2e in `ca-central-1`, in the production topology and identities
  (rule 3), that launches an enclave machine to `GuestReady`, verifies an
  attestation document from inside the enclave against the AWS root and
  checks its PCR0 to PCR2 equal the ones banlieue published, and shows a
  KMS key whose policy names that PCR0 decrypting for the enclave and
  refusing the parent;
- a pool e2e (warm across two zones, claim, refill) and a refusal case
  (a class on a type without support is `NitroEnclavesUnsupported`);
- the guide section, the comparison row, CALM, and a threat-model full pass
  with the two §8 entries above.

## Consequences

- One field on `VMClass`, two on `EC2Machine`, two on `VMImage` and one
  mirrored on `VirtualMachine` and `VirtualMachineClaim`; a fourth published
  list and one scheduling reason. No new CRD, controller, provider class or
  IAM grant.
- The guest helper grows a subcommand and the image a kernel driver and a
  bundle. Images that do not use enclaves build byte for byte as before.
- A pool of enclave members is meaningful on its own (a warm parent with its
  enclave running), so pools need no change; what a claim does with the
  enclave is the consumer's.
- The published PCRs make KMS policies writable before any instance exists,
  which is the main thing a consumer cannot do without banlieue's help, since
  banlieue built the EIF into the image.
- An enclave carved from the parent shrinks the parent: a class with an
  enclave on a 4-vCPU Intel type leaves the parent 2 vCPUs. The guide shows
  the arithmetic; the class's `hardware.cpus` and `memoryMiB` stay the
  instance type's, as today (ADR-0160).
- banlieue now ships two classical primitives in a path it provisions, both
  AWS's and recorded in §8. Nothing banlieue signs or verifies is classical.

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
  ever needed, that is the decision to revisit (open question 4).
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

## Open questions for the maintainer

1. **Field placement.** Is `VMClass.spec.enclave` (backend-neutral shape,
   only `ec2` realises it) right, or should it be explicitly AWS-named
   (`nitroEnclave`) so a future SEV-SNP or TDX whole-VM confidential class
   does not read it as theirs?
2. **Allocator.** Rust in `banlieue-ec2-guest` (driver sysfs and hugepages,
   no AWS allocator) or AWS's packaged allocator inside the image? The first
   matches the "guest tooling is Rust" preference; the second tracks AWS's
   behaviour for free.
3. **`nitro-cli` or ioctls.** Bundle AWS's `nitro-cli` (Rust, Apache-2.0)
   as a second digest-pinned bundle, or start the EIF directly through the
   driver's ioctls from `banlieue-ec2-guest`?
4. **One enclave per parent.** AWS allows up to four. Is one enclave,
   started from the image, the whole need, or does a consumer (mediatore) need to start, stop or replace
   enclaves on a claimed member (which would be its own code on the parent,
   not banlieue's)?
5. **Measurement source.** Compute PCR0 to PCR2 in the image builder from
   the EIF (needs an EIF parser in Rust), or require the EIF artifact to
   carry them as OCI annotations and only check them at build?
6. **NitroTPM with enclaves.** If phase 0 shows EC2 accepts both, may a
   sealed pool's members also carry an enclave, and does anything depend on
   the TPM and the enclave being bound together?
7. **Parent floor.** What memory must the parent keep for Kairos and the
   helper (proposal: 1 GiB) before a class's enclave is accepted on a type?
8. **ACM for Nitro Enclaves.** Out of scope (a consumer choice), or a
   documented recipe in the guide? It is RSA certificates only and not
   offered in `ca-west-1`.
9. **`ca-west-1`.** Should the live suites also run in `ca-west-1`, or is
   `ca-central-1` enough for graduation?
10. **Changing the option on a stopped VM.** `ModifyInstanceAttribute` can
   toggle enclaves; banlieue proposes to keep `enclaveEnabled` immutable and
   recreate instead (a class change already recreates). Agreed?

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
