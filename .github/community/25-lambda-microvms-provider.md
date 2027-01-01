# 25: AWS Lambda MicroVMs provider, a managed sandbox backend

> **Goal.** Decide whether AWS Lambda MicroVMs belong behind banlieue's
> `VirtualMachine`, pool and claim API as a managed sandbox backend, and if
> they do, build a `lambda-microvms` provider class whose members are
> Lambda MicroVMs launched from a `VMImage` banlieue published. Lambda
> MicroVMs are Firecracker microVMs that AWS runs: the same kind of
> sandbox roadmap 20 builds on hosts the operator owns, with nobody to
> patch and nothing to rack.
>
> **Stop condition (if phase 0 says go).** A `VMImage` of the MicroVM kind
> is published as a Lambda MicroVM image through roadmap 22's publish Job;
> a `VirtualMachine` on a `lambda-microvms` `Provider` becomes a running
> MicroVM whose run hook received its payload, reports its endpoint and
> `GuestReady`, suspends and resumes on `desiredPowerState`, and is
> terminated on delete or at its maximum lifetime, with the
> `VirtualMachine` saying which. A `VirtualMachinePool` of them warms,
> is claimed and refills, and its numbers sit beside Firecracker's and
> Cloud Hypervisor's in the provider comparison.
>
> **Stop condition (if phase 0 says no).** ADR-0168 records why, and this
> roadmap closes as decided rather than done.
>
> **Status (2026-12-05): phase 0 done, go.** [ADR-0168](../../docs/adr/0168-lambda-microvms-as-a-sandbox-pool-backend.md)
> accepts the class as a sandbox pool backend, scoped; [ADR-0169](../../docs/adr/0169-the-lambda-microvm-inframachine.md)
> designs the InfraMachine, the image and the pool changes. Measured in a real
> account (2026-11-25, rechecked 2026-12-05): build 169 s, `RUNNING` 1.2 to
> 2.0 s after the launch, suspend and resume about 1.1 s each, snapshot state
> shared (boot ID, build-time keys) with the kernel random source reseeded.
> Roadmap 22 phase C (the shared crate) is in. Phases A to G next.
>
> **First-class from the release after v0.7.9 (2026-12-31)**, by the
> amendment to [ADR-0186](../../docs/adr/0186-provider-class-graduation-criteria.md)
> (see [Exit from alpha](#exit-from-alpha-adr-0186) below). An audit against
> its C1 found two paths L1 to L4 had not asked for and that had never run
> live, adoption after a provider restart and the orphan sweep; both passed
> on 2026-12-31 (`make lambda-microvms-orphan-e2e`), as did every machine,
> pool and image path with a customer managed KMS key. Known limitations: OCI
> build contexts (refused as `OciContextUnsupported`), and the quota,
> capacity and throttling refusals, verified against the fake only.
>
> *Was (2026-12-29): L1 to L4 met, alpha. L2 passed on v0.7.8 and v0.7.9; the
> production-topology run of 2026-12-09/10 on v0.7.4 found four bugs and the
> v0.7.8 run one more, all fixed with tests first.*
>
> *Was (2026-12-09): both e2e suites and a publish passed live 2026-12-07
> against kind with local binaries and a hand-run publish; L1 partly done.*
>
> *Was (2026-11-19): not started. Depends on roadmap 22 phases 0 to C.*

Baseline when written: `dca5f45` (2026-11-19). This roadmap takes **ADR-0168
and ADR-0169** from the block roadmaps 22 to 25 reserve (0158 to 0169).

## What the service is, as far as it is known

Lambda MicroVMs launched on 2026-06-22. Everything below comes from
third-party write-ups (one of them hands-on); the AWS announcement and API
reference could not be read when this roadmap was written. **Phase 0's
first task is to read the API reference and correct this section.**

> **Corrected 2026-12-05** from the API reference, the developer guide and
> live runs (ADR-0168's Context has the full table): the payload limit is
> **4096 characters** (5000 refused live; the guide's 16 KB is wrong); disk
> is 10 to 128 GB by size class, not 32; **size is set on the image**
> (`minimumMemoryInMiB`), not at launch; outbound traffic can go through the
> account's subnets by a VPC egress connector, and PrivateLink covers both
> planes, though inbound stays the HTTPS proxy only; **MicroVMs cannot be
> tagged** and IAM has no MicroVM resource (actions authorize against the
> image ARN); base images expire about 90 days after a successor;
> `RunMicrovm` 5 per second; the Lambda endpoint negotiates X25519, not the
> post-quantum hybrid. The service is in `ca-central-1`.

- **Image.** Built by the service from a zip in S3 holding a Dockerfile
  (on a Lambda-managed base image, Amazon Linux 2023 minimal) and the
  content. The service runs the Dockerfile, starts the application, waits
  for an optional ready hook, and **takes a memory and disk snapshot**.
  Images are versioned; managed base images are deprecated, then expire.
- **MicroVM.** Launched from an image version by restoring that snapshot.
  One per tenant, session or job. Each has its own HTTPS endpoint; every
  request carries a short-lived token (`CreateMicrovmAuthToken`) in a
  header, and there is no unauthenticated mode. A shell token exists for an
  interactive terminal.
- **Lifecycle.** States reported as pending, running, suspending,
  suspended, terminating, terminated. Suspend and resume keep memory and
  disk (measured: about 2 s to resume). An idle policy can suspend and
  auto-resume on traffic. A hard **maximum lifetime of 8 hours**, suspended
  time included.
- **Per-launch input.** A run hook receives a JSON payload passed at launch
  (`runHookPayload`; the documented limit is 4 KiB or 16 KiB, sources
  disagree). No user-data in the cloud-init sense.
- **Sizes.** 0.5 to 8 GiB and 0.25 to 4 vCPU baseline, bursting to 4x; disk
  up to 32 GiB. Arm64 at launch; x86 support reported added in November
  2026.
- **No VPC subnet and no private IP reported**; no vTPM; no failure domains
  exposed; launch rate quota of a few per second per account.

## Why this is a fit question, not just another provider

Each row is a place where Lambda MicroVMs differ from every backend banlieue
has, and where ADR-0168 must decide before any code.

| Difference | What it collides with |
| --- | --- |
| **Every MicroVM restores the same snapshot.** | ADR-0052 rules out instant clones for vSphere, and roadmap 20 phase J gates Firecracker snapshot-restore behind ADR-0122, because a restored guest shares its parent's RNG state, identifiers and any secret in memory at snapshot time. Here the snapshot is the only way to launch. The ADR must scope ADR-0052 for this class: the image contract requires per-instance identity and entropy to be created in the run hook (ADR-0108: guest software is the consumer's image content), and banlieue states plainly that it cannot verify this. |
| **No vTPM.** | `tpmEnabled`, sealing (ADR-0088), EK publication (ADR-0045) and roadmap 18's isolation property do not apply. Refused at admission, as for Firecracker (roadmap 20). |
| **An endpoint, not an address.** | `VirtualMachine.status` and the InfraMachine contract's `addresses` carry IPs and DNS names; the endpoint is a DNS name, so it fits as `ExternalDNS`, but reaching it needs a token banlieue does not mint (below). |
| **Access needs a minted token.** | ADR-0097: banlieue's API ends at `VirtualMachineClaim`. Minting a per-request token for a claimant is a broker's job (mediatore), not banlieue's. banlieue publishes the MicroVM's identity on the claim; whoever brokers access calls `CreateMicrovmAuthToken`. |
| **8-hour maximum lifetime.** | A pool member that waits warm for hours expires. `VirtualMachinePool` must treat expiry as a member that was reaped, and the pool's warm strategy must budget for it; a claim on a member near expiry is a choice ADR-0135's strategies should see. |
| **Suspended is a real, cheap state.** | `PowerState::Suspended` exists but no backend uses it heavily. A pool whose warm members sit suspended (storage billed, compute not) and resume on claim may be the right model here; resume-on-traffic means a claimed member resumes on first use. |
| **No zones, no subnet.** | Placement is region only; spread across failure domains (ADR-0098) is meaningless on one `Provider`, and network classes do not apply. Egress control (ADR-0109) is whatever the service offers, which phase 0 must find out. |
| **The image is a Dockerfile, not a disk.** | `banlieue-imagebuilder` builds Kairos disks. A MicroVM `VMImage` is a build context; see "VMImage integration" below. |

The honest alternative ADR-0168 must weigh: this is an agent sandbox
service, and agent sandboxes moved to mediatore (ADR-0097, mediatore
ADR-0008). mediatore could call Lambda MicroVMs directly and skip banlieue.
The case for banlieue is one pool and claim model across on-premises
Firecracker, Cloud Hypervisor and a managed cloud backend, so a consumer
can burst from one to the other without changing how it claims.

## VMImage integration

Publishing is roadmap 22's ADR-0162; this roadmap adds the MicroVM kind:

- [x] A `VMImage` source kind for a MicroVM build context (a Dockerfile and
      content, by OCI digest or a URL with a digest), declared explicitly,
      with the managed base image named by ARN and pinned (a base that
      expires is surfaced as a condition before it breaks launches).
      *`BuildContext` with its `microvm` block (phase C); a URL with a
      `sha256:` checksum published live 2026-12-07; `BaseImageDeprecated`
      and `BaseImageUnavailable` on the row. An OCI digest passes admission
      but is not fetched yet (`OciContextUnsupported`), a known limitation.*
- [x] The publish Job zips the context, uploads it to an admin-named S3
      bucket (tagged, with a lifecycle rule), calls the image create API
      with a dedicated build role, waits for the build, and records the
      image ARN and version with the source digest on the `VMImage`'s
      per-Provider status. *Run live 2026-12-07: about 2 min per size,
      the staged context deleted after.*
- [x] A rebuilt context is a new image version, never an update in place;
      versions banlieue created are deleted when no member uses them.
      *New version live; prune and delete rewritten after the 2026-12-07
      run (wait between deletes, last version goes with the image, owner
      UID required). Delete ran live in-cluster 2026-12-10 (the image and
      both versions gone, the `VMImage` in 18 s). Prune did not run: a base
      pinned to a major (`4`, recorded `4.2`) never settled the row; fixed
      (`stale_sizes` uses `base_version_covers`), live re-run open.*
- [x] A hand-built MicroVM image by ARN works as `Template`. *Live, and
      never changed or deleted by banlieue (owner UID check, IAM); left
      untouched by a `VMImage` delete, live 2026-12-10.*
- [ ] Whether a Kairos-built root filesystem could be the Dockerfile's
      content (one image definition for roadmap 20 and this roadmap) is a
      question for an early experiment, expected to be no: the service owns the base.

## Phase 0 (gates everything)

- [x] Read the AWS API reference and developer guide; correct "What the
      service is" above; record exact operation names, limits, regions,
      architectures and whether the service is GA. *2026-12-05: 24
      operations, REST-JSON signed as `lambda`; launched 2026-06-22 with a
      99.5% SLA (no page says GA or preview); in `ca-central-1`.*
- [x] Rust access: is there an SDK crate for the service, or does it go
      through roadmap 22's first-party SigV4 client? *`aws-sdk-lambdamicrovms`
      exists; banlieue uses its own client (ADR-0168 Decision 12).*
- [x] Networking: is there any VPC attachment, egress control or private
      endpoint? What can a MicroVM reach by default? *Public internet by
      default; a VPC egress connector into a subnet without a route out
      leaves none (measured 2026-11-25); PrivateLink for both planes.*
- [x] Measure: image build time, launch to run-hook 200, suspend and
      resume, at the sizes a sandbox pool would use. *169 s; 1.2 to 2.0 s;
      about 1.1 s each (512 MiB, arm64).*
- [x] Prove the snapshot problem concretely: two MicroVMs from one image
      version, compare boot ID, machine ID, a key generated at build time
      and one generated in the run hook. *Same boot ID and build-time key,
      no machine ID; different run-hook key and `/dev/urandom` output.*
- [x] Write ADR-0168 (go or no-go, with the fit table above answered). If
      no-go, close this roadmap. *Go, scoped to sandbox pools (2026-12-05).*

## Phases (only if ADR-0168 says go)

| Phase | What | Status |
| --- | --- | --- |
| 0 | Above; ADR-0168 | ✅ 2026-12-05: go; ADR-0169 designs phases A to F |
| A | ADR-0169: the InfraMachine (kind name, `providerID` from the MicroVM ARN, endpoint as `ExternalDNS`, `GuestReady` from the service's running state after the run hook succeeds, `Suspended` mapped both ways, expiry as a terminal reason), with what the class refuses at admission (`tpmEnabled`, `trustedBoot`, `firstBootSealing`, disk images, network classes, a payload over the limit) | ✅ 2026-12-05: `LambdaMicrovmMachine` (`lmvm`) and its template, `terminationReason`, `expiresAt`, power states both ways; single-object refusals in three admission policies (`lambdamicrovmmachine-spec`, `provider-lambda-microvms-governance`, `vmimage-lambda-microvms`) with a CEL test (`make lambda-microvms-policy-test`). Cross-object refusals (a `VMClass` with `tpmEnabled` or extra disks, a class over its size's peak, a resolved `userData` over the limit, static addresses, a move, an architecture mismatch) are the controller's, phase D |
| B | Client behind a trait, with a fake that **rejects** what the service rejects (resume of a terminated MicroVM, launch from an expired base), per `rules/testing.md` rule 1; live protocol tier (`#[ignore]`, fails loudly without an account) | ✅ 2026-12-10 (🔶 from 2026-12-05): `LambdaMicrovmsApi` with 17 operations (wire shapes from the official SDK's model), `LambdaMicrovmsClient` sharing the EC2 signer and retry loop, the strict fake `FakeLambdaMicrovms`, live tier `tests/live_lambda_microvms.rs`. 2026-12-07: the reads and the quota ran live; `run_suspend_resume_terminate` now takes the site's egress connector (`BANLIEUE_LIVE_MICROVM_EGRESS_CONNECTOR_ARN`; without one a run passes `INTERNET_EGRESS`, which the provider is refused by design). The fake now refuses what the live run measured (the last version's delete, a delete or update while the image settles). ✅ 2026-12-10: `run_suspend_resume_terminate` and the other two live tests pass (3 of 3) as the provider role by web identity from the site egress with a connector (each transition about 1.07 s). The run found that the service accepts a resume of a `RUNNING` and a suspend of a `SUSPENDED` MicroVM as no-ops, and that `GetMicrovm` answers `null` for lists on a just-launched MicroVM: the fake now accepts the no-ops and the client reads `null` as empty |
| C | API, CRDs, `lambda-microvms` provider class, `spec.userData` carried as the run-hook payload, `regen-crds`, examples | ✅ 2026-12-05: `connection.lambdaMicrovms`, the `BuildContext` source and its `microvm` block, the per-size image entries on `VMImage`, `VirtualMachine.status.expiresAt`, `VirtualMachinePool.spec.minRemainingLifetimeSeconds`, CRDs and examples 38 to 40. the controller carries `spec.userData` as the run-hook payload (phase D) |
| D | Provider: launch, observe, suspend, resume, terminate, adopt by tag, orphan sweep (roadmap 22), launch-rate quota respected | ✅ 2026-12-07 (🔶 from 2026-12-05): `banlieue-provider-lambda-microvms` (launch with a client token from the machine UID, launch pacing, polling, suspend and resume, expiry and termination reasons, terminate on delete, the orphan sweep by own image, baseline-memory capacity on the region), the controller's dispatch, rendering, scheduler fit and refusals, `expiresAt` mirrored; operator, CLI, NetworkPolicy and RBAC wiring; IAM in `deploy/provider-lambda-microvms/iam/` with the token calls denied. ✅ 2026-12-07: `tests/e2e_machine.rs` passes live in `ca-central-1` (24.7 s: recorded 3 s, `GuestReady` 3 s, suspend and resume 6 s each, gone 6 s) through a site egress connector, under the shipped IAM. The run found that `PassNetworkConnector` is checked on the version-qualified connector ARN and that every run passes the managed `HTTP_INGRESS`: `provider-network.json` grants both. A base version listed as `4` and recorded as `4.2` is now one base. 2026-12-10, production topology on v0.7.4: `e2e_machine` passed once per power path (with `autoResume` 64.5 s, `PoweredOn` leaving a suspended MicroVM suspended through a 45 s hold; without it 24.7 s) |
| E | VMImage integration above | 🔶 2026-12-06: `banlieue provider lambda-microvms publish-image` (publish, prune, delete): fetches a pinned HTTPS context, verifies its sha256, stages it under the `Provider`'s prefix, builds one image per mapped size (a new digest is a new version), adopts its own builds after a restart, deletes only images tagged with its `Provider`. The provider's `VMImage` reconciler starts it per `Provider`, records the `lambdaMicrovms` row, sets `BaseImageDeprecated` and `BaseImageUnavailable`, prunes versions no machine runs and deletes the images behind the finalizer; `Template` images are recorded, never deleted. Publisher ServiceAccount, Job RBAC, admission, NetworkPolicy and publisher IAM. 2026-12-07: publish, reuse and a new version ran live (about 2 min each). The run found and fixed: tag-on-create is authorised on `"*"` (granted on `"*"` and no ARN, so the publisher cannot claim an existing image), builds pass the managed `INTERNET_EGRESS`, `"tags": null` while a version builds, prune and delete not waiting between deletes or deleting the last version, delete not checking the `VMImage` UID, an update refused while the image settles. 2026-12-10, in-cluster on v0.7.4: publish 2m7s, a new version 2m6s, delete removed the image and both versions (`VMImage` gone in 18 s) and left a `Template` image untouched; prune did not run (major-pinned base, fixed). The IAM `NotResource` `arn:*:*:*:*:*` shipped in v0.7.4 is refused at `CreatePolicy`: now `arn:PARTITION:lambda:*:*:*`, and the check refuses the wildcard. Open: prune live on the next release, and OCI build contexts (refused as `OciContextUnsupported`) |
| F | Pools: expiry treated as reaping, suspended warm members if ADR-0168 chose them, a claim's member identity published for the broker; e2e warm, claim, release, refill | ✅ 2026-12-07 (🔶 from 2026-12-06): an `Expired` member is reaped and refilled outside the failure path; an unclaimed member with less life left than `minRemainingLifetimeSeconds` is recycled replacement first, with a guard against endless churn; a claim binds only a member that outlives its TTL, else waits with `NoMemberAvailable`; suspended members with `GuestReady` count available; `banlieue_pool_member_removals_total{reason,cause}`; the claim carries the endpoint as `ExternalDNS` (the MicroVM ID is not mirrored). ✅ 2026-12-07: `tests/e2e_pool_claim.rs` passes live, both cases (160.6 s: warm in 9 s, a claim binds in 3 s, refill, recycle before expiry). 2026-12-10, production topology on v0.7.4: both cases again (826.8 s; claim: warm 9 s, `NoMemberAvailable` 3 s, bind 3 s, refill, warm 3 s, member gone 6 s; recycle 777 s, slowed by the decode bug, fixed). To re-run on the next release (L2) |
| G | Docs and threat model: guide, provider comparison column, threat-model full pass for ADR-0168 and ADR-0169 (shared snapshot state recorded as an accepted risk with its *Revisit when*, not as a control banlieue has) | ✅ 2026-12-06: provider guide, comparison column, pool lifetime section, CALM (`banlieue-cloud` used by this provider, the publisher's relationships), threat-model full pass for ADR-0168 and ADR-0169 (TB-28, A-40 to A-43, eight §8 risks including the shared snapshot state) |

## Exit from alpha (ADR-0186)

The class leaves alpha by an amendment to ADR-0186 once all of these hold:

- [x] **L1.** `iam/runtime/source-binding.json` and
      `iam/incident/revoke-sessions.json` exist and `make
      lambda-microvms-iam-check` (and its test) covers them in CI
      *(done 2026-12-09)*; they are applied to the live roles; a
      threat-model pass closes the §8 entry for A-40 and A-41 by citing
      them. *Done 2026-12-10: the source binding on the provider and
      publisher roles for every run (address condition only, no VPC
      endpoint at the site); revocation exercised on the provider role (the
      provider refused about 3 min, then re-assumed with no restart; a
      session issued 2 s before the cutoff refused within 16 s, one after
      it unaffected); off-site refusal by the IAM policy simulator; the
      threat-model pass of 2026-12-10 cites both.*
- [x] **L2.** `e2e_machine` and `e2e_pool_claim` pass with the `Provider`
      rendered by the operator (its own ServiceAccount, Role and the
      shipped `ClusterRole`), on v0.7.4 or later, and in the same run the
      provider's own publish Job publishes a `BuildContext` source, prunes a
      superseded version and, on `VMImage` delete, deletes the images it
      created while leaving a hand-built `Template` image untouched.
      *2026-12-10 on v0.7.4: both suites, publish, a new version and delete
      passed in this topology; prune did not run (fixed). Done 2026-12-27 on
      v0.7.8: `e2e_pool_claim` 2 of 2 in 167 s (827 s on v0.7.4),
      `e2e_machine` 1 of 1 in 25 s, a new version published, the prune Job
      deleted the superseded version only, and deleting the `VMImage`
      deleted its image and left the hand-built `Template` image and its
      `VMImage` as they were. The first publish failed: the `VMImage` had
      the name and context of one deleted on 2026-12-10, and the client
      token left out the owner's UID (fixed, with tests; the run went on
      under another name). Again 2026-12-29 on v0.7.9: `e2e_machine` once per
      power path (28 s, and 65 s with `autoResume`), `e2e_pool_claim` 2 of 2
      in 164 s, and the same name and context that v0.7.8 refused published
      in just over two minutes; a new version, prune of the superseded one
      only, and delete passed.*
- [x] **L3.** `live_lambda_microvms.rs` `run_suspend_resume_terminate`
      passes with a site egress connector. *Done 2026-12-10: 3 of 3, as the
      provider role by web identity from the site egress.*
- [x] **L4.** The comparison column carries the class's measured numbers
      and drops ⏳. *Done 2026-12-10: `make provider-bench`, no SSH, class
      `lmvm-small` (1 vCPU, 1 GiB, size 512, not the standard shape),
      4 of 5 runs: `GuestReady` 4.1 s, delete 5.8 s.*
- [x] **C1 audit.** Every documented lifecycle path has run live. *Done
      2026-12-31 on v0.7.9: `make lambda-microvms-orphan-e2e` 2 of 2 in
      1276 s (a restart mid-create adopts the same MicroVM by its client
      token; the sweep ends an orphan at 1247 s and leaves a recorded MicroVM
      alone).*
- [x] **`kmsKeyArn`.** *Done 2026-12-31 on v0.7.9, under only
      `bootstrap/provider-kms.json`, `bootstrap/publisher-kms.json` and
      `setup/kms-key-policy-lambda.json`: publish, `e2e_machine` (25 s),
      `e2e_pool_claim` 2 of 2 (165 s), a new version, prune of the
      superseded one, and delete; and one launch with a run payload by
      hand, which no suite sends. An OCI context was refused live with
      `OciContextUnsupported` and no Job (2026-12-30).*

## Out of scope

Minting access tokens for claimants (mediatore's broker); public access to
endpoints; any use of Lambda functions; running banlieue's own Firecracker
provider on AWS (roadmap 20 on a `.metal` instance is a separate idea).

## Read first

Roadmaps 20 and 22, ADR-0052, 0097, 0108, 0109, 0135 and 0137, and roadmap
20 phase J's questions for ADR-0122 (they are this roadmap's questions too).

## Definition of done

- [x] ADR-0168 accepted, either way. *Go, 2026-12-05.*
- [x] If go: stop condition above verified live (no account ID, ARN or
      endpoint committed); ADR-0169 accepted with its threat-model pass;
      `cargo deny` clean; provider comparison and `ROADMAPS.md` updated.
      *2026-12-26 audit: all of it holds except one part of the stop
      condition. ADR-0169 is Accepted with its pass (2026-12-06), `cargo
      deny` is clean, the comparison carries the class's numbers (L4), and
      publish, `GuestReady`, suspend and resume, delete and the pool ran live
      (2026-12-07, 2026-12-10). Not yet seen live: a MicroVM terminated at
      its maximum lifetime with the `VirtualMachine` saying so (the suites
      check `expiresAt`, not the expiry itself).*
      *2026-12-27: a MicroVM left to reach 8 hours on v0.7.8 was ended after
      five idle minutes instead: an unset `suspendedSeconds` was sent as 0,
      which the service reads as "end it when idle". Fixed in v0.7.9.*
      *2026-12-29 on v0.7.9: an idle MicroVM (`maxIdleSeconds: 300`, no
      `suspendedSeconds`) was suspended after five minutes. Without
      `autoResume` banlieue resumed it within about a minute, as ADR-0169
      Decision 3 says, and the cycle repeated; with `autoResume: true` it
      stayed suspended and `GuestReady`.*
      *2026-12-30: that MicroVM stayed suspended until its maximum lifetime
      and the service ended it. Within about a minute of `expiresAt` the
      `LambdaMicrovmMachine` had `terminationReason: Expired` and the
      `VirtualMachine` had `Ready=False`, reason `Expired`, "MicroVM exceeded
      maximum lifetime." It was not relaunched. The stop condition holds.*
