# 27: AWS Nitro Enclaves on EC2

> **Goal.** A `VirtualMachine` (and a `VirtualMachinePool` member) on an
> `ec2` `Provider` can be an EC2 instance with a Nitro Enclave: launched with
> `EnclaveOptions.Enabled`, on an instance type that supports enclaves, with
> the class's CPUs and memory carved out of the parent by the guest layer,
> and, when the `VMImage` declares one, a digest-pinned enclave image (EIF)
> started on the parent and its build-time measurements (PCR0, PCR1, PCR2)
> published on the `VMImage`, so a consumer can write a KMS key policy
> before any instance exists. Enclaves are a capability of the `ec2` class
> (ADR-0187), the way NitroTPM is (ADR-0167), not a new provider class.
>
> **Stop condition.** A `VirtualMachine` whose `VMClass` asks for an enclave
> and whose `VMImage` declares an EIF, scheduled onto an `ec2` `Provider` in
> `ca-central-1`, becomes an instance with enclaves enabled on a type the
> provider published as enclave-capable; the guest layer carves the class's
> CPUs and memory, starts the EIF in production mode (never `--debug-mode`),
> and reports `GuestReady` only once the enclave runs. An attestation
> document requested inside that enclave verifies against the AWS Nitro
> Attestation PKI root and carries the PCR0 to PCR2 that banlieue published
> on the `VMImage`; a KMS key whose policy names that PCR0 decrypts for the
> enclave and refuses the parent. A class asking for an enclave on a type
> without support is refused in scheduling with a named reason. A pool of
> such members warms across two zones and refills. Live tests run only in
> Canadian regions.
>
> **Status (2026-12-09): not started.** ADR-0187 is Proposed, with open
> questions for the maintainer. Depends on roadmap 24 (done).

Baseline when written: `b8e937b5` (2026-12-09). This roadmap reserves
**ADR-0187**. A further decision it needs (for example, the enclave image
source if phase 0 rejects the `VMImage` block) takes the next free number
when it is written.

## Why this is a capability, not a provider

A Nitro Enclave is not a machine banlieue can place: it has no network, no
disk, no address and no lifecycle of its own outside its parent instance,
which must be launched with enclaves enabled from the start. Everything
banlieue decides about it (which instance types, which zone, how much of the
parent to carve, which image) is decided when the parent is placed and
launched. So it lives on the `ec2` class beside `tpmEnabled`, and the
scheduler filters instance types the way it does for NitroTPM
(`tpmVmClasses`, `NitroTpmUnsupported`). ADR-0187 argues the alternatives (a
new provider class, a new CRD per enclave, leaving it to the consumer).

## How Nitro Enclaves map onto banlieue

| banlieue | AWS |
| --- | --- |
| `VMClass.spec.enclave` (`cpus`, `memoryMiB`) | `RunInstances` `EnclaveOptions.Enabled=true`, and the parent's allocator (`cpu_count`, `memory_mib`) |
| `EC2Machine.spec.enclaveEnabled` (immutable) | `EnclaveOptions.Enabled` at launch (never with hibernation) |
| failure-domain list `enclaveVmClasses` | `DescribeInstanceTypes` `NitroEnclavesSupport=supported` (no `t` or `a1` family, not the smallest size, rarely `.metal`), and the type has room for the class's enclave after the parent keeps a full core |
| scheduling reason `NitroEnclavesUnsupported` | no enclave-capable type for the class in any zone |
| `VMImage.spec.enclaveImage` (digest-pinned OCI artifact holding one EIF) | `nitro-cli run-enclave --eif-path` on the parent |
| `VMImage.status.enclaveMeasurements` (PCR0, PCR1, PCR2, SHA-384) | what `nitro-cli describe-eif` reports; what `kms:RecipientAttestation:ImageSha384` and `kms:RecipientAttestation:PCR<n>` compare |
| `EC2Machine.status.enclaveEnabled` mirrored to `VirtualMachine` and a bound claim | `DescribeInstances` `EnclaveOptions.Enabled` |
| `GuestReady` | the guest helper's console line, written only once the enclave is running |

## Decisions (one ADR)

### ADR-0187: Nitro Enclaves on EC2

Written 2026-12-09 as
[ADR-0187](../../docs/adr/0187-nitro-enclaves-on-ec2.md), Proposed. It
decides the capability's shape (a class field, not a provider), the
scheduler's filter, how the enclave image is delivered and measured, what is
mirrored, that debug mode is never offered, and that the attestation and KMS
path is the consumer's (ADR-0097), with AWS's ECDSA P-384 attestation
signature and KMS's RSA recipient key recorded as third-party exceptions to
the post-quantum rule (ADR-0181).

## Phase 0 investigation (gates the rest)

Run in `ca-central-1` only; if anything below is not available there,
stop and ask, per `.claude/rules/canada-only-regions.md`.

- [ ] Read the instance types offered in `ca-central-1` and `ca-west-1` with
      `DescribeInstanceTypes` and record which report
      `NitroEnclavesSupport=supported`, on `x86_64` and `arm64`, and their
      vCPU counts and threads per core (no instance is launched for this).
- [ ] Does a Kairos kernel carry `CONFIG_NITRO_ENCLAVES` (the mainline
      `nitro_enclaves` driver)? If not, what the image must add.
- [ ] Can the allocator's work (offline a full core, reserve hugepages,
      write `ne_cpus`) be done by a Rust subcommand of `banlieue-ec2-guest`
      instead of AWS's shell allocator service, on an immutable Kairos
      image? Measure how long it takes at boot for the smallest useful
      enclave.
- [ ] Can an EIF be started on the parent without `nitro-cli` (the
      `NE_CREATE_VM` ioctls from Rust), or must `nitro-cli` be bundled?
      Record which, with its licence.
- [ ] Build one EIF from a pinned container image twice and confirm PCR0,
      PCR1 and PCR2 are reproducible; confirm they can be computed by the
      image builder without running an enclave.
- [ ] On one instance: the enclave starts, its attestation document verifies
      against the AWS Nitro Attestation PKI root, and its PCR0 equals the
      build's. Record time from `RunInstances` to the enclave running.
- [ ] NitroTPM and enclaves on one instance: does `RunInstances` accept both?
      AWS lists no conflict but does not say so. (`tpmEnabled` and
      `enclave` on one class depend on it.)
- [ ] Measure the key exchange of the parent's vsock-proxy to KMS
      (`openssl s_client -groups X25519MLKEM768` or the PQ probe), and record
      the KMS recipient key algorithm (RSA) for threat model §8.
- [ ] Answer ADR-0187's open questions with the maintainer, and move it to
      Accepted.

## Phases

| Phase | What | Status |
| --- | --- | --- |
| 0 | Investigation above; ADR-0187 Accepted with its open questions answered | ⛔ |
| A | Client: `banlieue-aws` reads `NitroEnclavesSupport` from `DescribeInstanceTypes` and sends `EnclaveOptions.Enabled` in `RunInstances`; `FakeEc2` **refuses** what EC2 refuses (enclaves on an unsupported type, on a type below the vCPU floor, with hibernation), per `rules/testing.md` rule 1; the live tier reads a real type's support (`#[ignore]`, fails loudly without an account) | ⛔ |
| B | API: `VMClass.spec.enclave` (`cpus`, `memoryMiB`), `EC2Machine.spec.enclaveEnabled` (immutable) and `status.enclaveEnabled`, `VMImage.spec.enclaveImage` and `status.enclaveMeasurements`, the mirror fields on `VirtualMachine` and `VirtualMachineClaim`; admission: an `enclave` class refused on every non-`ec2` image source's class at scheduling, `enclaveImage` must be `<repository>@sha256:<digest>`, `debugMode` does not exist; `regen-crds`, examples, API reference | ⛔ |
| C | Provider: `enclaveVmClasses` per failure domain (supported and room for the class's enclave after the parent keeps a full core); `RunInstances` with enclaves enabled; `status.enclaveEnabled` from `DescribeInstances`; IAM unchanged or the one condition key it needs, in `deploy/provider-ec2/iam/runtime/` | ⛔ |
| D | Scheduler and controller: step 3d gains `NitroEnclavesUnsupported` (unpublished list refuses, like `tpmVmClasses`: an enclave is never assumed); `build_ec2_machine` maps the class; the status mirror carries `enclaveEnabled`; the other classes refuse an `enclave` class with `EnclaveUnsupported` | ⛔ |
| E | Images and guest layer: the image builder pulls the digest-pinned EIF as a bundle, computes PCR0 to PCR2 and records them on `VMImage.status`; `banlieue-ec2-guest enclave` carves CPUs and memory and starts the EIF from the class's sizes (production mode only), and `ready` waits for it; `arm64` and `x86_64` | ⛔ |
| F | Live e2e in `ca-central-1`: `make ec2-enclave-e2e` (an enclave machine reaches `GuestReady`; an in-enclave attestation document verifies against the AWS root and carries the published PCRs; a KMS key with a PCR0 condition decrypts for the enclave and refuses the parent; delete leaves nothing), `make ec2-enclave-pool-e2e` (warm across two zones, claim, refill), and a refusal suite (unsupported type) | ⛔ |
| G | Docs and threat model: a Nitro Enclaves section in `docs/src/providers/ec2.md` (class, image, writing a KMS key policy from the published PCRs, verifying an attestation document), the comparison row, CALM, threat-model full pass for ADR-0187 (§8 entries for AWS's P-384 attestation signature and KMS's RSA recipient key), and the graduation checklist of ADR-0186 | ⛔ |

## Out of scope

Running attestation, KMS calls or a broker on the consumer's behalf
(ADR-0097: that is the consumer's, for example mediatore); ACM for Nitro
Enclaves (a parent-side TLS integration with its own AWS-managed EIF, a
consumer choice, RSA certificates only, and not offered in `ca-west-1`);
more than one enclave per instance (AWS allows four; ADR-0187 open question
4); debug-mode enclaves; enclaves on Azure or any non-`ec2` class; toggling
an instance's enclave option after launch (`ModifyInstanceAttribute` can;
banlieue recreates instead); AWS's EKS device plugin.

## Read first

Roadmap 24 and ADR-0174, 0175, 0167 and 0162, then ADR-0097, ADR-0181 and
`.claude/rules/post-quantum-crypto.md`, and ADR-0186 (what "first-class"
requires).

## Definition of done

- [ ] Stop condition above verified live in `ca-central-1` (no account ID,
      ARN, key ID or resource ID committed).
- [ ] ADR-0187 Accepted, implemented, with its threat-model pass.
- [ ] ADR-0186's graduation criteria met for the enclave capability.
- [ ] `cargo deny` clean; `cargo tree -i ring` stays empty (any
      attestation verification code in tests uses aws-lc-rs).
- [ ] Provider guide, comparison and `ROADMAPS.md` updated.
