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
> **Status (2027-01-01): in progress.** Phases 0, A, B, C, D and E are
> done; F (live e2e) passed for single machines and pools on 2026-12-28
> (v0.7.8, `amd64`) and for the refusal suite on 2026-12-29 (v0.7.9); a stopped
> enclave passed on 2027-01-01 (v0.7.9), and a power cycle found a reporting
> bug, fixed but waiting for a release to rerun. An `arm64` parent has not
> run and is a recorded limitation. G (docs and the threat-model pass) is
> done in part: CALM and the threat-model pass of 2026-12-22.
> Phase B (the API, with ADR-0197's fields) shipped together with phase D
> (scheduling, build, mirror and pool reaping), so a `nitroEnclave` class
> is never placed as a plain VM. Phases C and E shipped together: the
> provider publishes the enclave facts and launches enclave parents with
> the request envelope, the guest helper carves and starts the EIF, and the
> image builder measures it. Both ran live on 2026-12-28 (phase F).
> Phase 0 was answered offline and by two live trials in `ca-central-1`
> (Amazon Linux 2023, Kairos Hadron and Debian 13 parents on both
> architectures): an EIF booted without `nitro-cli`, its attestation
> verified with matching PCRs, a PCR0-bound KMS key decrypted for the
> enclave and refused the parent, and NitroTPM and an enclave ran on one
> instance. ADR-0187 is Accepted (2026-12-19) with its ten questions
> resolved; the names below are the Accepted ADR's. Phase A: `banlieue-aws`
> reads the enclave facts of an instance type, sends and reads the launch
> option, and `FakeEc2` refuses what EC2 refuses. ADR-0197 is Accepted
> (2026-12-20, as written): the enclave request reaches the guest in a MIME multipart
> user data envelope built from a new `EC2Machine.spec.nitroEnclave`; the
> EIF is a one-file `FROM scratch` image; a stopped enclave is reported by
> an `EnclaveRunning` condition read from the console. Enclave nodes, flows
> and controls are modelled in CALM, updated for ADR-0197. Next: the
> power cycle rerun, then the graduation checklist. Depends on roadmap 24 (done).

Baseline when written: `b8e937b5` (2026-12-09). This roadmap reserves
**ADR-0187**. The follow-up decisions ADR-0187 names (the enclave
request's carrier, the EIF's OCI shape, how a stopped enclave reaches the
provider) are decided by **ADR-0197** (Accepted 2026-12-20).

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
| `VMClass.spec.nitroEnclave` (`cpus`, `memoryMiB`) | `RunInstances` `EnclaveOptions.Enabled=true`, and the parent's allocator (`cpu_count`, `memory_mib`) |
| `EC2Machine.spec.enclaveEnabled` (immutable) | `EnclaveOptions.Enabled` at launch (never with hibernation) |
| failure-domain list `enclaveVmClasses`, plus the mapped types' cores, threads per core and MiB | `DescribeInstanceTypes` `NitroEnclavesSupport=supported` (no `t` family, no single-core size, and no `.metal` in `ca-central-1`); the scheduler checks the type has room for the class's enclave after the parent keeps a full core and 1 GiB |
| scheduling reasons `NitroEnclavesUnsupported`, `EnclaveUnsupported` (non-`ec2`), `EnclaveImageWithoutEnclave` | no enclave-capable type with room for the class in any zone |
| `VMImage.spec.enclaveImage` (digest-pinned OCI reference holding one EIF) | started on the parent through the driver's five ioctls (what `nitro-cli run-enclave` does), production mode only |
| `VMImage.status.enclaveMeasurements` (PCR0, PCR1, PCR2, SHA-384, and the EIF digest) | what `nitro-cli describe-eif` reports; what `kms:RecipientAttestation:ImageSha384` and `kms:RecipientAttestation:PCR<n>` compare |
| `EC2Machine.status.enclaveEnabled` mirrored to `VirtualMachine` and a bound claim | `DescribeInstances` `EnclaveOptions.Enabled` |
| `GuestReady` | the guest helper's console line, written only once the enclave is running |

## Decisions (one ADR)

### ADR-0187: Nitro Enclaves on EC2

Written 2026-12-09 as
[ADR-0187](../../docs/adr/0187-nitro-enclaves-on-ec2.md), Proposed;
Accepted 2026-12-19 with its ten open questions resolved from phase 0's
evidence and amended by the live trials. It
decides the capability's shape (a class field, not a provider), the
scheduler's filter, how the enclave image is delivered and measured, what is
mirrored, that debug mode is never offered, and that the attestation and KMS
path is the consumer's (ADR-0097), with AWS's ECDSA P-384 attestation
signature, KMS's RSA recipient key and the enclave-to-KMS TLS group recorded
as third-party exceptions to the post-quantum rule (ADR-0181).

## Phase 0 investigation (gates the rest)

Run in `ca-central-1` only; if anything below is not available there,
stop and ask, per `.claude/rules/canada-only-regions.md`.

- [x] Read the instance types offered in `ca-central-1` and `ca-west-1` with
      `DescribeInstanceTypes` and record which report
      `NitroEnclavesSupport=supported`, on `x86_64` and `arm64`, and their
      vCPU counts and threads per core (no instance is launched for this).
      Found: 571 of 835 types in `ca-central-1` (391 `x86_64`, 180 `arm64`);
      no single-core size, `.metal`, `t*` or `-flex` type; the first
      supported size has two physical cores (`.xlarge` on SMT x86, `.large`
      on Graviton and non-SMT x86 such as `r8a.large`). `ca-west-1` is
      refused, even read-only, by the test account's organisation policy.
- [x] Does a Kairos kernel carry `CONFIG_NITRO_ENCLAVES` (the mainline
      `nitro_enclaves` driver)? If not, what the image must add.
      Found: yes. Hadron v0.6.3 (kernel 7.3) builds `nitro_enclaves` and
      vsock as modules on both architectures, autoloaded by PCI id; the image
      adds nothing. (`arm64` modules are unsigned; lockdown is off.)
- [x] Can the allocator's work (offline a full core, reserve hugepages,
      write `ne_cpus`) be done by a Rust subcommand of `banlieue-ec2-guest`
      instead of AWS's shell allocator service, on an immutable Kairos
      image? Measure how long it takes at boot for the smallest useful
      enclave.
      Found: yes; sysfs reads, per-node hugepage writes and one `ne_cpus`
      write, no shell. Measured on Nitro on Amazon Linux 2023, Hadron and
      Debian 13 parents: 104 to 279 ms, a re-run under 0.4 ms. Hadron and
      Debian carry the mainline static-pool driver (`ne_cpus` empty at
      boot); Amazon Linux 2023's newer driver defaults to `dynamic`, which
      the allocator treats as "no pool to set up". The allocator and the
      launcher must share one list of hugepage sizes (2 MiB and 1 GiB):
      32 MiB pages on arm64 broke the trial's launcher.
- [x] Can an EIF be started on the parent without `nitro-cli` (the
      `NE_CREATE_VM` ioctls from Rust), or must `nitro-cli` be bundled?
      Record which, with its licence.
      Found: ioctls. Five on `/dev/nitro_enclaves` booted an EIF on both
      architectures and three distributions, production mode, create to
      heartbeat in 0.43 to 0.48 s (Graviton) and 1.33 s (x86). `nitro-cli` (Apache-2.0) pulls
      `openssl-sys` and links glibc, so it is not bundled.
- [x] Build one EIF from a pinned container image twice and confirm PCR0,
      PCR1 and PCR2 are reproducible; confirm they can be computed by the
      image builder without running an enclave.
      Found: reproducible across two builds, and computable from the EIF by
      a small sha2-only reader (matches AWS's library on 7 EIFs). PCRs depend
      on the build toolchain, so the builder measures the EIF, never the
      container digest.
- [x] On one instance: the enclave starts, its attestation document verifies
      against the AWS Nitro Attestation PKI root, and its PCR0 equals the
      build's. Record time from `RunInstances` to the enclave running.
      Found: on `c6g.large` and `c6a.xlarge`, the COSE_Sign1 (ES384)
      document verified against the pinned root and PCR0 to PCR2 matched the
      build, on Amazon Linux 2023, Hadron and Debian 13. `RunInstances` to a
      running enclave with no human in the loop: about 15 s on Amazon Linux
      2023, about 33 s on Hadron (ready parent at about 32 s), about 48 to
      52 s on Debian (cloud-init).
- [x] NitroTPM and enclaves on one instance: does `RunInstances` accept both?
      AWS lists no conflict but does not say so. (`tpmEnabled` and
      `enclave` on one class depend on it.) Found: yes. A TPM v2.0 UEFI AMI
      with enclaves enabled launched on `c6g.large` and `c6a.xlarge`
      (Hadron arm64, Debian 13 arm64 and amd64); `/dev/tpmrm0` and
      `/dev/nitro_enclaves` both present from boot; the TPM answered while
      an enclave ran; Hadron's TPM sealing unlocked again after a reboot
      with enclaves enabled. ADR-0187 allows both on one class, unbound.
- [x] Measure the key exchange of the parent's vsock-proxy to KMS
      (`openssl s_client -groups X25519MLKEM768` or the PQ probe), and record
      the KMS recipient key algorithm (RSA) for threat model §8.
      Found: the parent's proxy only relays TCP; the enclave's own TLS client
      negotiated `X25519MLKEM768` with KMS (measured from inside the
      enclave), and KMS also accepts classical groups. Recipient:
      `RSAES_OAEP_SHA_256` to an RSA key the enclave picks. A PCR0-bound key
      decrypted for the enclave and refused the parent.
- [x] Answer ADR-0187's open questions with the maintainer, and move it to
      Accepted. Done 2026-12-19: all ten resolved as recommended (field
      `nitroEnclave`, Rust allocator, ioctls, one enclave, PCRs computed
      from the EIF, NitroTPM allowed with an enclave, 1 GiB parent floor,
      ACM out of scope, `ca-central-1` enough, `enclaveEnabled` immutable
      and frozen at build). Three new questions went to ADR-0197,
      Accepted as written 2026-12-20.

## Phases

| Phase | What | Status |
| --- | --- | --- |
| 0 | Investigation above; ADR-0187 Accepted with its open questions answered | ✅ 2026-12-19: every item answered, two live trials in `ca-central-1` (the second 2026-12-20 UTC), ADR-0187 Accepted |
| A | Client: `banlieue-aws` reads `NitroEnclavesSupport` from `DescribeInstanceTypes` and sends `EnclaveOptions.Enabled` in `RunInstances`; `FakeEc2` **refuses** what EC2 refuses (enclaves on an unsupported type, on a type below the vCPU floor, with hibernation), per `rules/testing.md` rule 1; the live tier reads a real type's support (`#[ignore]`, fails loudly without an account) | ✅ 2026-12-19: also reads `defaultCores`, `defaultThreadsPerCore`, `sizeInMiB` and `DescribeInstances` `enclaveOptions.enabled`; the fake refuses hibernation first (`InvalidParameterCombination`), then an unsupported type (`InvalidParameterValue`); the vCPU floor needs no check of its own, EC2 folds it into the type flag; fixture corrected (`m6i.large` unsupported, `m6i.xlarge` added); live test passed in `ca-central-1` |
| B | API: `VMClass.spec.nitroEnclave` (`cpus`, `memoryMiB`), `EC2Machine.spec.enclaveEnabled` (immutable by a spec-level CEL rule) and `status.enclaveEnabled`, `VMImage.spec.enclaveImage` and `status.enclaveMeasurements` (with the EIF digest; written only by the image builder, by admission policy), the mirror fields on `VirtualMachine` and `VirtualMachineClaim`; admission: a `nitroEnclave` class refused on every non-`ec2` image source's class at scheduling, `enclaveImage` must be `<repository>@sha256:<digest>`, `debugMode` does not exist; `regen-crds`, examples, API reference | ✅ 2026-12-20: every field ADR-0187 and ADR-0197 name is in `banlieue-api`, tests first: `nitroEnclave` (`cpus` at least 1, `memoryMiB` at least 64 and even), `enclaveEnabled` immutable by a spec-level CEL rule on `EC2Machine` and `EC2MachineTemplate` (absent reads as false), `EC2Machine.spec.nitroEnclave` (`cpus`, `memoryMiB`, optional `imageSha256`; present exactly when `enclaveEnabled`, immutable, on the template too), an enclave machine's user data limited to 15,800 bytes (16,384 less the worst-case envelope, `ENCLAVE_ENVELOPE_OVERHEAD_BYTES`), `enclaveImage` digest-pinned (pattern, 512 characters, no scheme) and refused by a CEL rule over `spec.sources` on a `VMImage` with no `ec2` source, `enclaveMeasurements` (`image`, `pcr0` to `pcr2`, optional `pcr8`, SHA-384 hex, and the required `eifSha256`), the `EnclaveRunning` condition type and `EnclaveStopped` reason, the raw failure-domain keys `enclaveVmClasses` and `enclaveVmClassSizes` with a strict shared codec, the mirror fields; `deploy/admission/vmimage-enclave-measurements.yaml` lets only `banlieue-imagebuilder` write the measurements (24 offline CEL cases, `make enclave-measurements-policy-test`); no `debugMode` in any CRD; CRDs, API reference and example 41 regenerated or added; the rules checked with the API server's own validators (90 cases). The non-`ec2` refusal lives in the scheduler (phase D, `EnclaveUnsupported`) |
| C | Provider: `enclaveVmClasses` per failure domain and the mapped types' cores, threads per core and MiB (the provider does not read `VMClass`); `RunInstances` with enclaves enabled; `status.enclaveEnabled` from `DescribeInstances`; IAM unchanged or the one condition key it needs, in `deploy/provider-ec2/iam/runtime/` | ✅ 2026-12-21, with E: every failure domain publishes `enclaveVmClasses` (a mapped class whose described type reports enclave support) and `enclaveVmClassSizes` (the type's default vCPUs, threads per core and MiB), possibly empty, whenever types were described; the provider stays class-blind. `run_request` sends `EnclaveOptions.Enabled` and wraps the user data in ADR-0197's envelope (`enclave_envelope.rs`: boundary from the user bytes' SHA-256, checked absent; the user part labelled as cloud-init labels it; byte-exact with the API's worst case); a plain machine's bytes are unchanged. `status.enclaveEnabled` comes from every `DescribeInstances`; an instance found by tag with the other enclave option is not adopted (`EnclaveMismatch`). `EnclaveRunning` is read from the console on every pass of an enclave machine (`True`, reason `EnclaveRunning`; `False`, `EnclaveStopped`, with the guest's word after a charset and length filter), absent until the guest first reports and cleared while the instance is not running, so a pool never reaps a booting or powered-off member. IAM unchanged (`EnclaveOptions` has no condition key; `GetConsoleOutput` was already granted). `tests/enclave_contract.rs` checks the envelope and console lines against the guest helper's own parser and writer |
| D | Scheduler and controller: step 3d gains `NitroEnclavesUnsupported` (supported and room for the enclave after a full core and 1 GiB; unpublished list refuses, like `tpmVmClasses`: an enclave is never assumed) and `EnclaveImageWithoutEnclave`; `nitroEnclave` frozen at build like devices; `build_ec2_machine` maps the class; the status mirror carries `enclaveEnabled`; the other classes refuse a `nitroEnclave` class with `EnclaveUnsupported` | ✅ 2026-12-20, with phase B: step 3d places a `nitroEnclave` class only where `enclaveVmClasses` lists it and `enclaveVmClassSizes` fits it (whole cores, a full core and `ENCLAVE_PARENT_FLOOR_MIB` left to the parent; unpublished or malformed refuses), and refuses an `enclaveImage` on an `ec2` class without `nitroEnclave` (`EnclaveImageWithoutEnclave`); step 3g refuses a `nitroEnclave` class on every other class (`EnclaveUnsupported`), new placements only; `build_ec2_machine` maps the class into `enclaveEnabled` and `spec.nitroEnclave` with `imageSha256` from the measured `eifSha256` (an unmeasured or mismatched EIF waits, `MissingEnclaveMeasurements`), frozen once the machine exists (`keep_enclave`, and `builds_frozen` only from a machine actually read); the other builders and the Lambda MicroVM fit refuse it too; the mirror carries `status.enclaveEnabled` and `EnclaveRunning` to the VM and a bound claim (`Ready` unchanged); a pool reaps an unclaimed member whose enclave stopped (`DeleteReason::EnclaveStopped`, a failure) |
| E | Images and guest layer (per ADR-0197): the image builder pulls the digest-pinned EIF, computes PCR0 to PCR2 with banlieue's own reader and records them on `VMImage.status`; `banlieue-ec2-guest enclave` carves CPUs and memory (2 MiB and 1 GiB pages, 1 GiB parent floor) and `enclave-run` starts the EIF through the ioctls from the class's sizes (production mode only, `flags=0`), and `ready` waits for its heartbeat; `arm64` and `x86_64` | ✅ 2026-12-21, with C, run live 2026-12-28 (phase F). **Guest helper:** `userdata` recognises the envelope (strict, CRLF) and writes the request to `/oem/.banlieue-enclave-request` before checking the user part; `enclave` waits for the driver's device, plans whole cores per NUMA node (never CPU 0's core, 1024 MiB left to the parent), reserves 1 GiB then 2 MiB pages only, writes `ne_cpus` last with rollback, and is idempotent; `enclave-run` checks the EIF's SHA-256, starts it through the five ioctls with flags 0 (no debug constant in the source), accepts the 0xB7 heartbeat on vsock port 9000, writes the `EnclaveRunning` line and, when the enclave stops, repeats `EnclaveStopped` every 60 s without restarting; a request without `imageSha256` carves only; if `enclave-run` itself dies with the system up (OOM, a signal), `enclave-stopped` (the unit's `ExecStopPost=`) writes the stopped line, never during a shutdown, and a restart never starts a second enclave; `ready` waits for this boot's running (or, carve only, carved) marker and never reports after a refusal; all `unsafe` in `nitro.rs`; x86_64 and aarch64 musl. **Image builder:** `banlieue-oci` pulls a single-architecture, single-layer image by digest and accepts exactly one regular file at the EIF path (links, devices, whiteouts, extra files, traversal, setuid bits and PAX extras refused); `eif.rs` streams the EIF once for PCR0, PCR1, PCR2, PCR8 when signed and the SHA-256, matching `nitro-cli describe-eif` on all 12 phase 0 EIFs, and refuses another architecture; the reconciler measures before the build, adds the bundle after the helper only when it passed, and writes `status.enclaveMeasurements` with the build (`EnclaveImageRefused`, `EnclaveImageUnavailable`); the `ec2` layer installs the `enclave` and `enclave-run` units only when the request file exists |
| F | Live e2e in `ca-central-1`: `make ec2-enclave-e2e` (an enclave machine reaches `GuestReady`; an in-enclave attestation document verifies against the AWS root and carries the published PCRs; a KMS key with a PCR0 condition decrypts for the enclave and refuses the parent; delete leaves nothing), `make ec2-enclave-pool-e2e` (warm across two zones, claim, refill), and a refusal suite (unsupported type) | 🔶 **2026-12-28 on v0.7.8, `amd64`, Hadron and Debian 13: `ec2-enclave-e2e` passed on both (169 s and 216 s; `GuestReady` 70 s and 115 s after the instance; attestation verified against the AWS root with the published PCRs; KMS decrypted for the enclave and refused the same role without it and another PCR0) and `ec2-enclave-pool-e2e` on both (two members warm across two zones in 80 s and 85 s, refill in 85 s and 80 s).** The first runs failed in the suite, not in banlieue: its CBOR reader refused the indefinite-length map AWS now sends, and its KMS client the empty answer of `CreateAlias`; both fixed, tests first. **`ec2-enclave-refusal-e2e` failed on v0.7.8:** nothing was placed and the message named the cause, but the reason was `NoFailureDomainMatched`, because the scheduler counted the zones the VM's own selector excluded as refusals. Fixed 2026-12-29, tests first (ADR-0187 Decision 2, amended), and **passed live the same day on v0.7.9, 2 of 2 on Hadron and on Debian 13 (262 s each): `NitroEnclavesUnsupported` and `EnclaveImageWithoutEnclave` within 5 s, held for 120 s, nothing created.** **2027-01-01 on v0.7.9, `amd64`, Hadron:** `make ec2-enclave-stopped-e2e` passed 2 of 2 (1635 s): an EIF that exits gives `EnclaveRunning=False` with `Ready` unchanged and no restart, and a pool replaces the unclaimed member and keeps the claimed one; `make ec2-adoption-e2e` adopted an enclave parent by its tag after a provider restart; `make ec2-enclave-lifecycle-e2e` passed the class without an EIF (carve only) and **failed the power cycle**: the enclave ran again 14 s into the second boot, but EC2's console keeps nothing from the first seconds of a restart, and the guest wrote the running line once. Fixed the same day, tests first (ADR-0197 Decision 3, amended): the line repeats for five minutes. Open: that suite again on a release with the fix; an `arm64` parent. History: 2026-12-26: the three suites are written and compile, none run live: `make ec2-enclave-e2e`, `ec2-enclave-pool-e2e` and `ec2-enclave-refusal-e2e`, with the attestation verifier tested offline (`tests/enclave_attestation.rs`) and the test actor's policy in `iam/e2e/enclave-kms-actor.json`. Open: a release with phases C and E; a test EIF and a parent-side relay that prints its attestation documents (the contract is in `tests/e2e_enclave.rs`); ADR-0197's stopped-enclave cases, which need an EIF that exits; the live runs. The KMS check shows KMS accepting the enclave's attestation, not the enclave unwrapping the key |
| G | Docs and threat model: a Nitro Enclaves section in `docs/src/providers/ec2.md` (class, image, writing a KMS key policy from the published PCRs, verifying an attestation document against the pinned root, waiting for time sync on Hadron), the comparison row, CALM, threat-model full pass for ADR-0187 (§8 entries for AWS's P-384 attestation signature, KMS's RSA recipient key and the enclave-to-KMS TLS group), and the graduation checklist of ADR-0186 | 🔶 2026-12-26 audit: CALM models the enclave nodes, flows and controls (with ADR-0197), and the threat model's full pass of 2026-12-22 covers ADR-0187 and ADR-0197 (A-44, the enclave in §2 and the §5 diagram, AWS's P-384 attestation signature in §8; KMS's RSA recipient key and the enclave-to-KMS TLS group are the image owner's, §9). 2026-12-27: the Nitro Enclaves section of `docs/src/providers/ec2.md` (section 10: class, image, key policy from the published PCRs, verifying a document, waiting for time sync), its reasons and troubleshooting rows, and the comparison row are written. Open: the graduation checklist (needs phase F) |

## Out of scope

Running attestation, KMS calls or a broker on the consumer's behalf
(ADR-0097: that is the consumer's, for example mediatore); ACM for Nitro
Enclaves (a parent-side TLS integration with its own AWS-managed EIF, a
consumer choice, RSA certificates only, and not offered in `ca-west-1`);
more than one enclave per instance (AWS allows four; ADR-0187 resolved
question 4); debug-mode enclaves; enclaves on Azure or any non-`ec2` class; toggling
an instance's enclave option after launch (`ModifyInstanceAttribute` can,
on a stopped instance; banlieue freezes the class's enclave at build
instead); AWS's EKS device plugin.

## Read first

Roadmap 24 and ADR-0174, 0175, 0167 and 0162, then ADR-0097, ADR-0181 and
`.claude/rules/post-quantum-crypto.md`, and ADR-0186 (what "first-class"
requires).

## Definition of done

- [x] Stop condition above verified live in `ca-central-1` (no account ID,
      ARN, key ID or resource ID committed).
      *Done 2026-12-29. 2026-12-28: every part but one. A class on a type without support is
      refused, on v0.7.8 with the cause in the message but not in the reason;
      fixed 2026-12-29; the suite passed on v0.7.9 the same day.*
- [x] ADR-0187 Accepted, implemented, with its threat-model pass.
      *Accepted 2026-12-19; implemented by phases A to E (2026-12-21); the
      full pass of 2026-12-22 covers it and ADR-0197. Running it live is the
      first box, phase F.*
- [ ] ADR-0186's graduation criteria met for the enclave capability.
- [x] `cargo deny` clean; `cargo tree -i ring` stays empty (any
      attestation verification code in tests uses aws-lc-rs).
      *Checked 2026-12-27: both hold, and the suites' verifier
      (`tests/common/nitro.rs`) runs on aws-lc-rs.*
- [x] Provider guide, comparison and `ROADMAPS.md` updated.
      *2026-12-27; updated 2026-12-28 with the phase F results.*
