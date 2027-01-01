# Changelog

Engineering log, newest entry first. Every entry carries `**Author:**`.

Rolled over every 50 entries (`make changelog-rollover`): older entries are
in [`changelog/`](changelog/), one file per rollover, named by the date it was
rolled. The last rollover moved 634 entries to
[`2026-12-16.md`](changelog/2026-12-16.md).

## [2027-01-01 19:30] - fix(imagebuilder): image build Jobs request the memory they use (ADR-0113 amended)

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-imagebuilder/src/reconciler/prelay.rs`: the pre-lay Job
  requests 4608 MiB, its 4 GiB build VM and 512 MiB for QEMU and tools. A unit
  test reads `scripts/prelay-kairos-raw.sh` and keeps the two in step.
- `crates/banlieue-provider-{ec2,azure}/src/reconciler/publish_job.rs`: the
  publish Jobs request 512 and 640 MiB. No Job has a limit.
- ADR-0113 amended; `docs/src/guides/using-banlieue-imagebuilder.md` says how
  to tell a build that is waiting for memory.

### Why
Three images applied together put three build VMs on one 10 GiB node. One
build was killed for memory and four other controllers on the node restarted.

Threat model pass: no boundary changes. The requests narrow the
noisy-neighbour risk a build poses to its node; they do not remove it.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (a cluster with no node that can spare
  4608 MiB can no longer pre-lay an image)
- [ ] Config change only
- [ ] Documentation only

## [2027-01-01 19:20] - fix(aws): a slow or dropped S3 part upload no longer fails the publish (ADR-0174 amended)

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-aws/src/s3.rs`: `upload_part` has its own 300 s limit per
  attempt (was the client's 60 s) and sends the part again after a transport
  error, a throttle, a 5xx or S3's `RequestTimeout`, within the client's
  attempt budget. Each attempt is signed afresh.
- `crates/banlieue-aws/Cargo.toml`: `bytes` (already in the lockfile, reqwest's
  body type), so a part is sent again without copying its 64 MiB.
- ADR-0174 Decision 2 amended; `docs/src/providers/ec2.md` troubleshooting.

### Why
Found by the two-cloud run of 2027-01-01 (roadmap 22): while Azure was
receiving the same image over the same uplink, the EC2 publish Job failed
twice in two minutes, waited its 10 minutes and then passed alone. A 64 MiB
part in 60 s needs over 1 MiB/s, and nothing retried it. The failed pods were
gone before their logs were read, so the cause is inferred from the timing
and the code; the same error had been logged on an earlier run with two
uploads at once.

Threat model pass: no boundary, credential or call changes.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2027-01-01 19:00] - fix(ec2): the enclave's running line is repeated; EC2 recovery paths run live (roadmaps 24 and 27)

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-guest-ec2/src/{launch,nitro}.rs`: `enclave-run` repeats
  `EnclaveRunning` every 30 s for the first five minutes of a boot;
  `wait_exit` takes a limit.
- `crates/banlieue-provider-ec2/tests/`: `e2e_enclave_stopped.rs`,
  `e2e_enclave_lifecycle.rs`, `common/enclave.rs`, `e2e_support.rs` (new);
  `e2e_orphan.rs` proves adoption by tag and the sweep, each by the
  provider's own log line. `Makefile`: `ec2-enclave-stopped-e2e`,
  `ec2-enclave-lifecycle-e2e`, `ec2-adoption-e2e`.
- ADR-0197 amended (Decision 3, point 1). ADR-0186, ADR-0187, roadmaps 24 and
  27, `ROADMAPS.md`, the EC2 guide, the threat model and CALM say what ran,
  and no longer say enclaves are not implemented or never ran.

### Why
Live in `ca-central-1` on v0.7.9 (2027-01-01): stopped enclave 2 of 2,
adoption and sweep 3 of 3, enclave parent adopted after a provider restart,
carve-only class passed. The power cycle failed: the enclave ran, but EC2's
console keeps nothing from about the first 15 s of a restart, and the line
was written once at 14 s. With the line printed again later the test passed.

Threat model pass: no boundary changes; the §8 enclave entry now waits on
the power cycle rerun and a Graviton parent.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (new `ec2-guest` images; enclave images are
  rebuilt to get the fix)
- [ ] Config change only
- [ ] Documentation only

## [2027-01-01 16:45] - build(deps): dependency updates before v0.8.0 (roadmap 29)

**Author:** Erick Bourgeois

### Changed
- `Cargo.lock`: `cargo update` within current requirements, 27 packages
  (reqwest 0.13.6, thiserror 2.0.31, syn 3.0.15, serde_json 1.0.158,
  anyhow 1.0.106, uuid 1.30.1, hyper-util 0.1.23, wasm-bindgen 0.2.132 and
  their companions). reqwest 0.13.6 drops tower-http 0.6.11, one duplicate
  fewer.
- `crates/banlieue-libvirt/fuzz/Cargo.lock`: cc 1.17.0, find-msvc-tools
  0.1.19, syn 3.0.15, thiserror 2.0.31.
- `Dockerfile.chainguard`: `glibc-dynamic:latest` pinned to its current
  digest. The distroless and `debian:13-slim` pins were already current.
- `docs/poetry.lock`: 14 minor updates (babel, certifi, charset-normalizer,
  click, idna, markdown, markupsafe, mkdocs-git-revision-date-localized-plugin,
  packaging, platformdirs, pygments, pyyaml, urllib3, bracex), locked with
  Poetry 2.5.1.
- `.github/community/29-deferred-dependency-upgrades.md` (new),
  `ROADMAPS.md`, `.github/community/README.md`: roadmap 29 tracks
  semver-breaking bumps that wait on upstream; item A is jiff 1.x.

### Why
Release prep for v0.8.0 takes the within-requirement updates first, so the
VEX and `deny.toml` reviews see the lockfile and images that will ship.

Deferred, not in v0.8.0:
- **jiff 0.2 to 1.x**: the workspace pin must be the jiff k8s-openapi uses
  for `Time`, and k8s-openapi 0.29.0 is still on 0.2 (master has moved to
  jiff 1, unreleased; kube 5.3.0 requires k8s-openapi 0.29). Roadmap 29 A.
- **vim_rs 0.8, quick-xml 0.43**: semver-breaking, each to its own PR.
- **Docs majors** (pymdown-extensions 14, python-dateutil 4, backrefs 8,
  watchdog 7): need a `make docs` check of their own.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2027-01-01 16:30] - fix(ec2): a host refusal never buys a second Mac host, and the macOS guide (ADR-0196 amended, roadmap 28)

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-provider-ec2/src/reconciler/{mac_machine,hosts,ec2machine}.rs`: a Mac's Dedicated Host that refuses a launch or a start is given up only when `DescribeHosts` shows why (taken, scrubbed, released, of another type or zone). Otherwise it is kept and tried again every 15 s (`after_refusal`). A free host of another Mac type is no longer assigned.
- `crates/banlieue-aws/src/error.rs`: `UnavailableHostRequirements`, `UnsupportedInstanceTypeOnHost` and `ZonesMismatched` are host refusals, not permanent ones; the fake answers the last two as AWS documents them.
- `crates/banlieue-provider-ec2/tests/e2e_mac.rs`, `Makefile`: `BANLIEUE_E2E_MAC_ONE_HOST=yes` runs `make ec2-mac-e2e` on one host, waiting for its scrub.
- `docs/src/providers/ec2.md` section 11, `comparison.md`: the macOS guide (cost, setup, an Xcode AMI, user data, signing keys, power, deletion, troubleshooting, limitations).
- `docs/src/guides/upgrading-to-0.7.md`: a section for sites that run Macs.
- `examples/flux/`: a Flux `ResourceSet` that renders one Mac per input, with health checks that wait for the guest. Its RBAC outlives the `ResourceSet`, so deleting both cannot orphan a billing Mac through deletion order.
- Statements that no Mac had run live are corrected (README of the provider, example 42, threat model).

### Tests
Unit tests first: a refused new host that turns `pending` allocated a second one on the old code. fmt, clippy `-D warnings` and the tests of `banlieue-aws` and `banlieue-provider-ec2` pass; `make docs`, `ec2-iam-check` and `check-infra-identifiers` pass. The Flux health checks were run offline with Flux's own libraries. Not run live.

### Threat model
Full pass: no new boundary or actor; the Mac billing row cites `after_refusal`, and whoever merges in Git is named as a user who can cause the cost.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (the EC2 provider, where Macs are used)
- [ ] Config change only
- [ ] Documentation only

## [2026-12-31 17:45] - fix(deps): zbus 6.12.0 for RUSTSEC-2026-0740

**Author:** Erick Bourgeois

### Changed
- `Cargo.lock`: zbus 6.9.0 to 6.12.0 (with `zbus_macros`, `zbus_utils`, `zocket` and `zruntime`). No `Cargo.toml` change; the fuzz lockfile has no zbus.

### Tests
`cargo deny check`: advisories failed before, all four checks pass after. Clippy `-D warnings` and the tests of the two crates that build it, `banlieue-provider-cloud-hypervisor` and `banlieue-host`, pass.

### Why
RUSTSEC-2026-0740: one message from a peer on the bus could cut a program off from D-Bus or use up its memory. The Cloud Hypervisor provider is a client of systemd on the host's bus. The new advisory also failed `cargo-deny` on every pull request.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (Cloud Hypervisor hosts, with the next release)
- [ ] Config change only
- [ ] Documentation only

## [2026-12-31 11:50] - feat(lambda-microvms): the class is first-class (ADR-0186 amended, roadmap 25)

**Author:** Erick Bourgeois

### Added
- `crates/banlieue-provider-lambda-microvms/tests/e2e_orphan.rs` and `make lambda-microvms-orphan-e2e`: a provider restarted mid-create adopts its MicroVM, and the orphan sweep ends only a MicroVM no machine records.

### Changed
- `tests/e2e_machine.rs`: checks that the MicroVM's KMS key is the `Provider`'s `kmsKeyArn`, or none.
- ADR-0186, the Lambda MicroVMs guide, provider index, comparison, upgrading guide, README, mkdocs navigation, CALM, roadmap 25 and `ROADMAPS.md`: `lambda-microvms` is first-class from the release after v0.7.9, `kmsKeyArn` included. OCI build contexts stay refused; the quota, capacity and throttling refusals are recorded as verified against the fake only.
- Threat model full pass: the customer managed key entry is closed and the source binding's KMS exemption is recorded as measured; one new accepted risk (the fake-only refusals). No new component, actor or boundary.

### Tests
Live on v0.7.9 in the production topology, 2026-12-31: `lambda-microvms-orphan-e2e` 2 of 2 (1276 s); with a customer managed key, publish, `lambda-microvms-e2e` (25 s), `lambda-microvms-pool-e2e` 2 of 2 (165 s), a new version, prune and delete, and one launch with a run payload by hand. 175 unit tests, clippy and fmt clean.

### Why
An audit against ADR-0186 C1 found that adoption after a restart and the orphan sweep had never run live for this class, though the listed conditions were all met.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Tests and documentation only

## [2026-12-30 01:20] - docs: live results on v0.7.9 (roadmaps 25, 27)

**Author:** Erick Bourgeois

### Changed
- `docs/src/providers/lambda-microvms.md`, `docs/src/guides/upgrading-to-0.7.md`: an idle MicroVM stays suspended only with `autoResume: true`; without it banlieue resumes a `PoweredOn` machine within about a minute.
- Roadmap 27 and `ROADMAPS.md`: `make ec2-enclave-refusal-e2e` passed on v0.7.9 (Hadron and Debian 13, 2 of 2 each); the stop condition is ticked. Open: a stopped enclave, `arm64`, the graduation checklist.
- Roadmap 25, `ROADMAPS.md` and ADR-0186's evidence row: both Lambda MicroVMs suites, publish, a new version, prune and delete passed again on v0.7.9, and a MicroVM left to its 8-hour maximum lifetime ended with the `VirtualMachine` reporting `Expired`. That ticks roadmap 25's last definition-of-done box.
- `docs/src/providers/lambda-microvms.md`: a troubleshooting row for an expired `VirtualMachine` outside a pool.

### Why
The v0.7.9 live runs. The idle check showed that the v0.7.9 fix alone does not keep an idle MicroVM asleep.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-29 22:30] - build(deps): flate2 1.2.0

**Author:** Erick Bourgeois

### Changed
- `Cargo.lock`: flate2 1.1.11 to 1.2.0 (published by the rust-lang owner through trusted publishing). The lockfile also gains `sirocco` 0.4.3 and `adler32furious` 0.1.2, a new pure-Rust DEFLATE backend that flate2 1.2.0 offers behind its optional `sirocco` feature. Nothing in the workspace turns that feature on: the lockfile lists them only because flate2's `runtime_detection` feature names `sirocco?/std`, and Cargo records a weak dependency's target in the lockfile without building it. `cargo tree --workspace --target all -e normal,build -i sirocco` prints nothing, and flate2 still builds with `miniz_oxide`. The fuzz lockfile has no flate2. Held back from the v0.7.9 release prep for this review.

### Tests
`cargo test` for the four crates that use flate2 (banlieue-diskformat, banlieue-oci, banlieue-provider-cloud-hypervisor, banlieue-imagebuilder): 1,164 passed, 0 failed. `cargo deny check`: advisories, bans, licenses and sources ok.

### Why
Stay on the current flate2. The two new crates are first published in October 2026 by one author; they are recorded in the lockfile but not compiled, so they add no code to any binary. If a later change turns on flate2's `sirocco` feature, review them then.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2026-12-29 22:00] - test(cloud-hypervisor): the move tests pass from a checkout with a long path

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-provider-cloud-hypervisor/src/moving_tests.rs`: `sides()` puts the two migration sockets in a system temp directory instead of beside the disks. The disks stay in the tree, the filesystem reflink is tried on. A Unix socket path is capped at `SUN_LEN` (108 bytes on Linux), and from a checkout whose crate directory is longer than about 80 characters three tests failed with "the migration socket: path must be shorter than SUN_LEN".

### Tests
From a checkout with a 122-character crate path: 3 of 21 `moving_tests` failed before the change, 21 of 21 pass after. fmt and clippy `-D warnings` on the crate are clean.

### Why
The failures came from the test fixture, not from the code under test, and showed up on any build tree with a long path.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2026-12-29 19:30] - docs: the 0.7.9 upgrade section covers #398 and #399

**Author:** Erick Bourgeois

### Changed
- `docs/src/guides/upgrading-to-0.7.md`: the 0.7.8 to 0.7.9 section gains two bullets for changes that merged after the release-prep commit and shipped in the v0.7.9 tag: a scheduling refusal now names its real reason (`NitroEnclavesUnsupported`, `MacHostLimitReached`) instead of `NoFailureDomainMatched` when a VM's selectors leave zones out; and `scripts/bootstrap-k0s-cluster.sh` gives management node VMM and vTPM units `OOMScoreAdjust` (default `-900`), with a link to the host bootstrap guide. The intro now says "mostly" EC2 and Lambda fixes.

### Why
v0.7.9 was tagged at main's tip, which includes both PRs, so the upgrade notes left out two shipped changes.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-29 14:30] - docs(security): threat model pass after ADR-0106's OOM amendment

**Author:** Erick Bourgeois

### Changed
- `docs/src/security/threat-model.md`: full pass over the three changes since the 2026-12-28 pass (#397 release prep, #398 refusal reasons, #399 node `OOMScoreAdjust`). Last full pass advanced to 2026-12-29, still against ADR-0001 to ADR-0197 (no new ADR).
  - §2: the management-node row says its VMM and vTPM carry `OOMScoreAdjust=-900` by default.
  - §6 TB-9 (management nodes): new row. An escaped node VMM that grows is now protected from the host OOM killer, so guests, builds and host services go first. Bounded only by an operator `MemoryMax` on `banlieue-nodes.slice` or `banlieue.slice`; the VMM can raise but not lower its own adjustment; the live write in `ensure_ch_oom` takes only a digit `MainPID` from systemd and a bounded value.
  - §7.26: cap `banlieue-nodes.slice` (or the parent) where guests of another trust share the host.
  - §8: accepted risk for the same, revisit when the script writes a node or slice `MemoryMax`, or nodes share a host with guests of another trust.

### Why
Trigger questions: no new binary, CRD, credential, identity, namespace, external call, shared-storage write or boot-path dependency; no boundary moved, so the §5 diagram stands. #398 changes only which reason a refusal names: the message still names the excluded domains, so the TB-1 disclosure row and the EC2 enclave and Mac refusal rows hold. #399 weakens one thing: the OOM killer no longer stops a runaway node VMM first, recorded in TB-9 and §8. §7 and §9 assumptions unchanged.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-29 09:40] - fix(controller): zones the selector left out no longer hide why a VM was refused

**Author:** Erick Bourgeois

### Fixed
- `crates/banlieue-controller/src/reconciler/scheduler.rs`: a named refusal reason (`NitroEnclavesUnsupported`, `EnclaveImageWithoutEnclave`, `EnclaveUnsupported`, `MacHostLimitReached`, and the instance size, EC2 and Lambda MicroVM reasons) is given when it refused every failure domain the VM's selectors allow. Domains its own `failureDomainSelector` left out were counted too, so any cluster with other zones reported `NoFailureDomainMatched`. The message still names them.

### Added
- Six tests, written first: four reasons beside an unselected domain, a real mix, and a selector that matches nothing.

### Changed
- ADR-0187 Decision 2 and ADR-0196 Decision 5 amended; EC2 guide reasons table; roadmap 27 and `ROADMAPS.md`.

### Why
The live refusal suite (roadmap 27 phase F) refused the machine but with the generic reason. Placement does not change: only the reason of a refusal does. No new input, identity or boundary, so no threat-model pass.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only
- An alert or script that matches `NoFailureDomainMatched` may now see the named reason.

## [2026-12-28 21:45] - test(ec2): the enclave suites pass live; two bugs in the suite

**Author:** Erick Bourgeois

### Fixed
- `crates/banlieue-provider-ec2/tests/common/nitro.rs`: the CBOR reader accepts arrays and maps of indefinite length. AWS now sends the attestation payload as one, so the suite refused every document. Unclosed, half-paired and stray ends, and strings of indefinite length, are still refused.
- The same file: a successful KMS answer with an empty body (`CreateAlias`) is a success.

### Added
- Tests, written first, in `enclave_attestation.rs`.

### Changed
- The EC2 guide, comparison, upgrading guide, example 41, threat model §8, roadmap 27 and `ROADMAPS.md`: Nitro Enclaves have run live through a `Provider` (v0.7.8, `amd64`, Hadron and Debian 13; machine and pool suites). The guide says that a document's payload may have an indefinite length.
- Roadmap 28 phase 0: banlieue released both live Mac hosts itself, 61 seconds after their 24 hours; nothing of that run is left billing.

### Why
First live run of roadmap 27 phase F. The refusal suite failed on the scheduler's reason, fixed in the entry above. No code outside the tests changes, so no threat-model pass; one accepted risk is narrowed to what has not run.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-28 12:00] - Release prep: v0.7.9

**Author:** Erick Bourgeois

### Changed
- `Cargo.lock`, `crates/banlieue-libvirt/fuzz/Cargo.lock`: tokio 1.55.0 to 1.55.1, proc-macro2 1.0.112 to 1.0.113, syn 3.0.10 to 3.0.12. flate2 stays at 1.1.11: 1.2.0 was published the day of this review and adds two crates first published two months earlier (`sirocco`, published the same day, and `adler32furious`) to the lockfile; it gets its own PR once it has been out for a while. jiff 1.x and quick-xml 0.43 are semver-breaking and get their own PRs; not in v0.7.9.
- `docs/src/guides/upgrading-to-0.7.md`: a 0.7.8 to 0.7.9 section. Image bump only: no RBAC or admission change, CRDs changed in field descriptions only, nothing on Cloud Hypervisor hosts. It covers the Lambda MicroVMs idle fix (with the `suspendedSeconds` workaround for v0.7.8 and earlier) and the re-created `VMImage` fix, the EC2 static key session reuse, the loop while IAM refuses, the permissions boundary size, Mac `GuestReady` (re-attach `provider-mac.json` and render the boundary again), and the `banlieue-api` crate matching its tag again.
- Workspace version stays 0.7.4: patch releases are a tag, and release CI stamps the tag.
- Nothing else needed updating: the three base image digests, `firestoned/github-actions` (v1.4.1), and the VMM pin (v55.0) are current, and no Dependabot PR is open. The docs toolchain is behind but ships nothing, and is left for its own PR.

### Review
- **VEX review:** all 7 statements still apply. Scanned `ghcr.io/firestoned/banlieue:v0.7.8`, `:v0.7.8-distroless` and `banlieue-prelay:v0.7.8` (linux/amd64) without `--vex` (Grype 0.115.0, database built 2026-12-27). The default image has no finding. Each of the 7 glibc ids (CVE-2010-4756, CVE-2018-20796, CVE-2019-1010022 to 1010025, CVE-2019-9192) is still reported against `libc6` in the distroless variant, and none states an exit condition. The statements that argue from what the binary does not call were checked against the released `banlieue-linux-amd64`: it imports none of `regcomp`, `regexec`, `glob` or `pthread_mutex_timedlock`. It imports `setuid()`; CVE-2019-1010024 concerns setuid-bit programs, of which the image has none. The pre-lay image has no fixed finding, so its gate passes; `.vex/prelay/` has no statements and `.vex/.affected-functions.json` maps no CVE.
- **deny.toml review:** no change. No `ignore` entries; `cargo deny check advisories bans` reports no `advisory-not-detected` or `unmatched-skip`. The one `skip`, `hashbrown@0.16`, is still needed (without it the duplicate warning returns: 0.16.1 via kube-runtime 5.3.0, 0.17.2 via indexmap 2.15.0) and its comment is still true. `skip-tree` is empty.
- Quality gate on the release tree (main at #396 plus this commit): `cargo fmt --check`, `make lint`, `cargo test --workspace --all-features` (7,397 passed, 0 failed, 154 ignored), `cargo deny check`, `cargo tree -i ring` empty, `make check-infra-identifiers` (with the local denylist), and the libvirt fuzz build (`cargo fuzz build -O`) all pass.

### Why
Cut v0.7.9 with the five AWS fixes and the Mac `GuestReady` fix the v0.7.8 live runs found, on the same base images. The v0.7.9 candidate was also tested live before the AWS fixes: every Cloud Hypervisor host e2e, the live API-server suites, the libvirt protocol and pool tiers, and the EC2 and Lambda MicroVMs e2e suites passed on v0.7.8. The fixes themselves were proven live by hand, apart from the Lambda idle fix, which is unit-tested with the service's behaviour measured, and Mac `GuestReady`, which has not run live.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only
- Lockfile patch updates, release metadata and docs; no code change.

## [2026-12-28 01:00] - fix(ec2): a Mac reports GuestReady, and keeps its metadata endpoint

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-aws`: `DescribeInstanceStatus` (`Ec2Api::instance_reachable`). `FakeEc2` gives a Mac no console output, as EC2 does.
- `crates/banlieue-provider-ec2/src/reconciler/ec2machine.rs`: a Mac's `GuestReady` comes from the instance status check, reason `InstanceReachable`; IMDS is never turned off on a Mac.
- `deploy/provider-ec2/iam/runtime/provider-mac.json`, `runtime-base.json`: `ec2:DescribeInstanceStatus`, region-wide read.
- `crates/banlieue-provider-ec2/tests/e2e_mac.rs`, `Makefile`: `make ec2-mac-e2e`, the live Mac suite. It refuses to start without `BANLIEUE_E2E_MAC_ACCEPT_COST=yes`. Written, not yet run live.
- ADR-0196 (Decisions 7 and 8, phase 0 answers and timings), ADR-0174, the EC2 guide (scrub time, the reason shown at the host limit), CRD field docs, CALM, roadmap 28.

### Why
The first live Mac (roadmap 28 phase 0) showed that EC2 returns no console output for a Mac, whatever the guest writes, so its `GuestReady` could never turn `True`. With IMDS off, `ec2-macos-init` waits for it on every boot, gives up after ten minutes and starts over, so it never applies its per-boot SSH and network settings.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only
- A site that runs Macs re-attaches `provider-mac.json` and re-renders its boundary.
- Threat model: full pass; two STRIDE rows and one accepted risk added (user data stays readable on a Mac; the weaker ready signal), the Mac live-run risk updated.

## [2026-12-27 22:00] - test: three live and e2e fixtures caught up with the code

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-controller/tests/live_provider_ref_policy.rs`: the `VSphereMachine` fixture gets one disk and one network interface, which the CRD has required (`minItems: 1`) for months, so the API server stopped rejecting it before the policies under test ran. A new `ensure_tenant_namespace` is called by both tests, since the test runner orders them by name and the selector test ran first, in a namespace only the other test created.
- `crates/banlieue-controller/tests/live_move.rs`: the stand-in host reports the guest's running VMM (`vmmVersion`), as a real host does. Without it the move is refused with `GuestVmmDiffers`, the check added with the move VMM gate.
- `crates/banlieue-provider-libvirt/tests/e2e_pool_claim.rs`: the image-roll test waits for the scratch image to be ready on the Provider under test (`status.perProvider`), not for its top-level Ready, which needs every Provider of the class and stays False while any unrelated one is down.

### Why
Found running the full live and e2e tiers for the v0.7.9 candidate: all three failed on stale fixtures, not on the product. With the fixes, `make provider-ref-policy-live-test` passes 2/2, `make move-live-test` 3/3 (both on a scratch kind cluster with each suite's documented setup), and `bumping_the_image_rolls_the_pool_without_dropping_below_warm` passes against a live libvirt Provider while another Provider of its class is down. `cargo fmt --check` and `cargo clippy -D warnings` pass on both crates.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only
- Tests only.

## [2026-12-27 16:50] - fix(lambda-microvms): an idle MicroVM sleeps instead of ending

**Author:** Erick Bourgeois

### Fixed
- `crates/banlieue-provider-lambda-microvms/src/reconciler/machine.rs`: an `idlePolicy` without `suspendedSeconds` sends the machine's maximum duration as `suspendedDurationSeconds`. It sent 0, taken to mean "no limit"; the service ends an idle MicroVM at once with it. So the documented warm-pool setup (`maxIdleSeconds` with `autoResume`) lost every idle member, reported as `Failed`, "MicroVM exceeded maximum lifetime.".
- `crates/banlieue-aws/src/fake_lambda_microvms.rs`: the fake had the same wrong rule. With 0 it now ends an idle MicroVM, with the service's own message.

### Added
- Tests, written first: the fake's rule, the value sent, and the two existing idle-suspend tests, which fail against the old value once the fake is right.

### Changed
- The Lambda MicroVMs guide (`idlePolicy`, troubleshooting with the v0.7.8 workaround), ADR-0169 Decision 1, roadmap 25, `ROADMAPS.md`.

### Why
Found by leaving a MicroVM to reach its 8-hour limit: it ended after five minutes. Measured with two MicroVMs that differed only in this field (0 ended, 1200 suspended), and again with the values now sent (equal to the maximum duration, 1800 and 28800: both suspended). No new boundary, identity or credential path.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2026-12-27 14:35] - fix(ec2, aws): one STS session per key, and no hot loop while IAM refuses

**Author:** Erick Bourgeois

### Fixed
- `crates/banlieue-aws/src/error.rs`: `status_message` leaves out IAM's console link and authorization ID (and the older encoded failure message), not only the request ID. They are new on every call, so each status write differed and woke the reconciler: an EC2 `Provider` missing one permission was probed 973 times in about four minutes. It is now retried every 5 s, the error interval. The Lambda MicroVMs provider uses the same message. Logs keep the IDs.
- `crates/banlieue-provider-ec2/src/client.rs`: a static key `Provider` (ADR-0185) keeps its client, and so its assumed session, while the key and the connection are unchanged. It built a client and called `sts:AssumeRole` on every reconcile. The Secret is still read every time: a rotated key replaces the client, and an unreadable Secret drops it. The key is compared by SHA-256, so no second copy is held.

### Added
- Tests, written first: three in `error_tests.rs` (the live message, one cut inside the ID, the encoded form) and four in `client_tests.rs` (reuse, rotation, another connection or `Provider`, an unreadable Secret).
- `docs/src/providers/ec2.md`: a troubleshooting row and the rotation text. ADR-0185 Decision 4: a note.

### Changed
- Roadmap 24, `ROADMAPS.md`, the EC2 guide, the comparison and threat model §8: the static access key mode has run live (`ec2-e2e` in both modes, `ec2-orphan-e2e`, publish and delete, v0.7.8), so it is no longer a known limitation. Roadmap 25 and the same pages: L2 met; the §8 entry for Lambda's prune path removed.

### Why
Both found on the first live run of a static key `Provider` (roadmap 24), and both proven fixed on it: one `AssumeRole` for the whole machine suite, against over 100 before. No new boundary, identity or credential path.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2026-12-27 13:55] - fix(ec2): the rendered permissions boundary fits IAM's limit again

**Author:** Erick Bourgeois

### Fixed
- `scripts/render-ec2-iam.sh`: `boundary.json` leaves out the statements' `Sid`s, which grant nothing. Since the Mac host actions (#377) the rendered policy was over IAM's 6,144 characters (6,248 with ordinary names), so `CreatePolicy` refused it with `LimitExceeded`; it is now about 5,450, and 5,632 with the longest names a site may use. IAM accepted it live.
- The same script's check measured the policy with its placeholders unfilled and passed. It now fills in the longest value AWS allows for each, and fails for a placeholder with no known length.

### Added
- `scripts/render-ec2-iam-test.sh`: the boundary fits with the longest names, its statements are the bases' apart from the IDs, and a base that fits only while unfilled is refused. The older size case pads a resource rather than a `Sid`.

### Changed
- `deploy/provider-ec2/README.md`: says the merged policy has no `Sid`s, and why.
- `docs/src/providers/ec2.md`: `publisher` with `credentialsRef` needs `roleArn`; one sentence still said it is refused.

### Why
Found while making the roles for the static access key live run. The boundary grants exactly what it did, so no threat-model change. A site that attached a boundary before Mac support keeps a working one; it needs the new one only for Mac hosts.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [x] Config change only
- [ ] Documentation only

## [2026-12-27 13:12] - fix(lambda-microvms): a re-created VMImage publishes again

**Author:** Erick Bourgeois

### Fixed
- `crates/banlieue-provider-lambda-microvms/src/publish.rs`: the client token of `CreateMicrovmImage` is derived from the owner's UID, the `Provider` and the extra tags too. The request sends them as tags, but the token left them out, and the service remembers a token after its image is deleted (17 days, measured). A `VMImage` deleted and made again with the same name and context failed on every retry with `ValidationException: The provided clientToken was used with different request parameters`.

### Added
- Tests: `a_vmimage_made_again_with_the_same_name_and_context_publishes` (fails with AWS's error without the fix; the fake already refused a reused token) and the owner and tag cases in `the_client_token_changes_with_the_inputs_and_the_salt`.
- `docs/src/providers/lambda-microvms.md`: a troubleshooting row, with the workaround for v0.7.8 and earlier.

### Why
Found on the live run of roadmap 25 L2 on v0.7.8. A bug fix with no boundary change, so no threat-model pass.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2026-12-27 12:54] - docs(ec2): the Nitro Enclaves guide section (roadmap 27 G)

**Author:** Erick Bourgeois

### Added
- `docs/src/providers/ec2.md`, section 10: the enclave class and image, what a machine reports, a KMS key policy from the published PCRs, verifying an attestation document, and waiting for time sync on Hadron. Reasons, troubleshooting rows and a known limitation: not yet run live through a `Provider`. The `enclaveImage` repository must be readable anonymously, which no user-facing page said.
- `docs/src/providers/comparison.md`: a confidential enclave row.

### Changed
- `examples/41-vmclass-ec2-nitro-enclave.yaml`: the comment no longer says the API is not honoured; it is since v0.7.8.
- `.github/community/27-nitro-enclaves.md`, `ROADMAPS.md`: phase G has only the graduation checklist left (needs phase F); the `cargo deny` and docs boxes ticked.

### Why
Phase G's documentation was open while the code shipped in v0.7.8. No behaviour or boundary changes, so no threat-model pass.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-27 14:00] - fix(host, operator): the three v0.7.8 upgrade bugs

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-host/src/render.rs`, `stages.rs`: `with_managed` takes the vTPM uid base and adds `guests.tpm_uid_base` to a kept host config that has none, never changing one that is there; `refresh_managed_sections` passes the settings' base and its note names it. A host upgraded to v0.7.8 kept a config without the key, and its provider refused every vTPM with "re-run install" for ever (ADR-0195).
- `crates/banlieue-host/src/settings.rs`, `render.rs`, `stages.rs`: a kept `[attestation.openbao]` (ADR-0193) is no longer read as an opt-in to a local CA. `Settings.openbao_signer` carries the section; the attestation plan is empty; every host-CA flag (`--attestation`, `--attestation-ca-name`, `--attestation-certificate-ttl`, `--rotate-attestation-ca`, `--attestation-ca-csr`, `--attestation-ca-import`, `--attestation-ca-openbao-*`) is refused naming the flag and the section; `--force` keeps the section; the attestation stage and `status` name the OpenBao address. In v0.7.8 a plain re-run or `--only host` would have made a host CA and replaced the section.
- `crates/banlieue-operator/src/bootstrap.rs`: `bootstrap imagebuilder` installs the operator's Role and RoleBinding `banlieue-operator-artifact-fetch` in the build namespace (`build_operator_artifact_role`, `build_operator_artifact_role_binding`), equal to `deploy/operator/rbac/build-role.yaml` apart from the CLI's managed-by label. No rendered install carried it, so on an upgraded cluster the operator could not grant External Cloud Hypervisor hosts their artifact Role (ADR-0190 Decision 5). Not in `install.yaml`, which is also the clusterctl components file and is applied where no build namespace exists.
- Tests (written first by the banlieue-aws session, made to compile and pass here): `with_managed_adds_a_missing_tpm_uid_base_and_keeps_a_present_one`; `an_openbao_signer_plans_no_local_ca_and_is_kept`, `a_ca_flag_on_an_openbao_signed_host_is_refused`, `a_local_ca_host_has_no_openbao_signer`; `a_rerun_adds_the_vtpm_range_and_keeps_the_openbao_signer`, `force_keeps_the_openbao_signer_and_makes_no_ca`, `status_names_the_openbao_signer`; `an_imagebuilder_install_ships_the_operators_artifact_role_as_the_manifest_declares`, `an_operator_install_puts_nothing_in_the_build_namespace`, `the_operators_artifact_binding_follows_the_install_namespace`. Each bug's tests fail with its fix reverted.
- Docs: `docs/src/guides/upgrading-to-0.7.md` (0.7.7 to 0.7.8: re-run `bootstrap imagebuilder` or apply `build-role.yaml`; `install` adds `tpm_uid_base`; OpenBao hosts keep their section), `docs/src/providers/cloud-hypervisor.md` (re-running `install` on an OpenBao-signed host, where the operator's artifact Role comes from, two troubleshooting rows), `docs/src/providers/cloud-hypervisor-host-systemd.md`.
- `docs/src/security/threat-model.md`: TB-29 gains a row for an installer re-run replacing the OpenBao signer with a host CA, with its control and tests; the artifact Role row cites the bootstrap renderer as well as the manifest. Bug fixes under ADR-0190, ADR-0193 and ADR-0195, so no full pass; the `Last full pass` line is unchanged.

### Why
Found rolling v0.7.8 to the lab (worked around by hand there). v0.7.8 is re-created from main once this merges.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2026-12-26 23:55] - feat(ec2): Mac machines and scheduling (roadmap 28 D, E), enclave e2e suites (roadmap 27 F), AWS roadmap audit

**Author:** Erick Bourgeois

### Added
- `crates/banlieue-provider-ec2/src/reconciler/mac_machine.rs`: an `EC2Machine` of a Mac type takes a Dedicated Host, launches on it, gives it back on `PoweredOff` and finds another in its zone on `PoweredOn` (ADR-0196 Decisions 3 and 6). A new host EC2 has not made `available` yet is waited for, so one machine never allocates two.
- `crates/banlieue-controller/src/reconciler/scheduler.rs`: `MacTypeRequired`, `MacImageRequired` and `MacHostLimitReached`; Macs are counted in hosts, never vCPUs; a zone with a free host is preferred (Decisions 1 and 5).
- `crates/banlieue-api/src/banlieue/vmimage.rs`: `Ec2ImageArchitecture` (`amd64`, `arm64`, `arm64_mac`) for `status.perProvider[].ec2.architecture`, so a macOS `Template` AMI becomes ready. CRDs and API reference regenerated.
- `crates/banlieue-provider-ec2/src/reconciler/image.rs`: `AmiOsFamilyMismatch` when `osFamily` and the AMI disagree. Intel macOS AMIs stay refused.
- `crates/banlieue-provider-ec2/tests/e2e_enclave{,_pool,_refusal}.rs`, `tests/common/nitro.rs`, `tests/enclave_attestation.rs`: the Nitro Enclaves live suites and an attestation verifier on aws-lc-rs, tested offline. `make ec2-enclave-e2e`, `ec2-enclave-pool-e2e`, `ec2-enclave-refusal-e2e`. **None has run live.**
- `deploy/provider-ec2/iam/e2e/enclave-kms-actor.json`: the test actor's policy; it grants nothing on an existing KMS key.

### Changed
- `crates/banlieue-api/src/common.rs`: `condition_types::DEDICATED_HOSTS`, shared by the EC2 provider and the scheduler.
- `crates/banlieue-aws/src/fake_hosts.rs`: a new host can start `pending` (`set_new_host_pending_describes`).
- `crates/banlieue-provider-ec2/Cargo.toml`: dev-dependencies `aws-lc-rs`, `x509-parser` (`verify-aws`), `rcgen` (`aws_lc_rs`, no default features), `base64` and `reqwest`, all already in the lockfile, for the attestation verifier and the KMS calls in the enclave suites.
- Roadmaps 22, 24, 25, 27 and 28 audited against the tree: 22 phase F, 25 phases D and F and three definition-of-done items ticked; `ROADMAPS.md` updated.
- ADR-0196 amended (Decisions 1, 3 and 5), still Proposed; CALM, the EC2 guide and example 42 updated.
- Threat model pass: a user who can create a `VirtualMachine` of a Mac class can now cause spending, up to `maxHosts` (two new rows, one new accepted risk); last full pass advanced to 2026-12-26, against ADR-0001 to ADR-0197.

### Why
The open AWS roadmap items that need no AWS account. The live runs wait for v0.7.8.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

With `maxHosts` above 0 and `provider-mac.json` attached, creating a `VirtualMachine` of a Mac class now allocates a host that bills for at least 24 hours. Both are off by default.

## [2026-12-26 23:00] - build(deps): cargo update and the fuzz lockfile before v0.7.8

**Author:** Erick Bourgeois

### Changed
- `Cargo.toml`: `serde-saphyr` requirement 3.1 to 3.2.
- `Cargo.lock`: `cargo update` within the current requirements, about 45 crates, among them `thiserror` 2.0.24, `uuid` 1.30, `indexmap` 2.15, `hyper-rustls` 0.27.11, `zbus` 6.9, `proc-macro2` 1.0.112, `libc` 0.2.192; `combine`, `walkdir`, `same-file` and `winapi-util` drop out of the tree.
- `crates/banlieue-libvirt/fuzz/Cargo.lock`: brought up to date (the root `cargo update` does not touch it), among them `aws-lc-rs` 1.20, `rustls` 0.23.49, `rustls-webpki` 0.103.17, `tokio` 1.55, `arbitrary` 1.5.
- `deny.toml`: the `hashbrown@0.16` skip comment names `indexmap` 2.15; the duplicate (0.16 via `kube-runtime` 5.3, 0.17 via `indexmap`) is still there, so the skip stays.

### Review
- Left for later, on purpose: `jiff` 0.2 to 1.1 and `quick-xml` 0.42 to 0.43, both semver-breaking; each gets its own PR.
- Base image digests (chainguard, distroless, debian-slim), `firestoned/github-actions` v1.4.1 and the Cloud Hypervisor pin v55.0 are already the latest; no Dependabot PRs open.

### Why
The first run of the release-prep update check: v0.7.8 ships the current lockfiles.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2026-12-26 21:00] - Release prep starts with what needs updating

**Author:** Erick Bourgeois

### Changed
- `.claude/rules/release-prep.md`: a new first section, "First: what needs updating". Before any edit, release prep runs read-only checks over the crates (`cargo update --dry-run --verbose`, `cargo upgrade --dry-run --incompatible`), the libvirt fuzz lockfile, the three pinned base image digests, the open Dependabot PRs and the `firestoned/github-actions` SHA, the docs tooling and the Cloud Hypervisor pin, and hands Erick one table to pick from. Picked updates land before the VEX and `deny.toml` reviews; semver-breaking bumps get their own PR; the VMM pin is reported, never bumped as part of release prep. The checklist gains two lines.
- `.claude/CLAUDE.md`: the release-prep summary line says the update check comes first.

### Why
For v0.7.8 the dependency update was run by hand after the release-prep PR had merged. Checking first means the reviews see the lockfile and images that ship, and nothing is left behind silently: on 2026-12-26, after a root `cargo update`, `jiff` 0.2 to 1.1 and `quick-xml` 0.42 to 0.43 were still pending, and the fuzz lockfile was 27 crates behind.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-26 17:00] - build(deps): the open Dependabot PRs for v0.7.8, Clippy 1.101 fixed

**Author:** Erick Bourgeois

### Changed
- `.github/workflows/{build,codeql,docs,sast,scorecard}.yaml`: codeql-action 4.39.6 to 4.39.7 (init, analyze, upload-sarif), action-gh-release 3.0.5 to 3.0.6, upload-pages-artifact 5.0.0 to 5.0.1 (was #386).
- `Dockerfile.prelay`, `.clusterfuzzlite/Dockerfile`: the debian and oss-fuzz base-builder-rust digests re-pinned (was #384; its glibc-dynamic re-pin is already in the release prep entry below).
- `Cargo.toml`, `Cargo.lock`: serde-saphyr 2.2 to 3.1, tokio, tracing, tracing-subscriber, x509-cert, rustls, aws-lc-rs and zbus patch and minor bumps (was #385). **jiff stays 0.2**: #385 moved it to 1.1, which gives two `jiff::Timestamp` types beside the one k8s-openapi 0.29 re-exports in `Time`, and the build failed in `banlieue-cloud`. The lockfile is Dependabot's own apart from the workspace crates pointing back at jiff 0.2.46.
- `.github/dependabot.yml`: ignores jiff semver-major updates until a k8s-openapi release depends on the next jiff major, so the cargo group stops proposing a bump that cannot build.
- `crates/banlieue-provider-ec2/src/publish.rs`: `RawDisk::len` for `Vec<u8>` calls `Vec::len(self)` instead of `self.as_slice().len()`; Clippy 1.101 (`unnecessary_as_slice`) failed all three Dependabot PRs on this one line.

### Checks
- On Rust 1.101.0 (the stable CI uses): `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-features` (7304 passed, 0 failed), `cargo deny check` (advisories, bans, licenses, sources ok), `cargo tree -i ring` empty.

### Why
Ship v0.7.8 with current dependencies and a green Clippy, in one PR instead of three red ones.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only
- Dependency, CI action and base-image bumps; one line of code.

## [2026-12-25 12:00] - Release prep: v0.7.8

**Author:** Erick Bourgeois

### Changed
- `Dockerfile.chainguard`: the `glibc-dynamic` base re-pinned from `sha256:1b4cf2ab…` to `sha256:8d154854…`. The v0.7.7 default image carries glibc `2.44-r32`, with fixed findings (CVE-2026-136270, CVE-2026-146837 and CVE-2026-146838 High, CVE-2026-145112 Low, four GHSA ids; fixed in `2.44-r34` to `r38`); the new base scans with no finding.
- `deny.toml`: the `hashbrown@0.16` skip comment names kube-runtime 5.3 (was 5.2).
- `docs/src/guides/upgrading-to-0.7.md`: a 0.7.7 to 0.7.8 section (CRDs, `install.yaml`, the two new admission policies, the image base, pools, Nitro Enclaves and Mac notes, and the Cloud Hypervisor host steps, host before provider), which absorbs the "Cloud Hypervisor hosts in the next release" notes.
- Workspace version stays 0.7.4: patch releases are a tag, and release CI stamps the tag into the manifests and docs (#376).

### Review
- **VEX review:** all 7 statements still apply. Scanned `ghcr.io/firestoned/banlieue:v0.7.7`, `:v0.7.7-distroless` and `banlieue-prelay:v0.7.7` (linux/amd64) without `--vex` after `grype db update`. Each of the 7 glibc ids (CVE-2010-4756, CVE-2018-20796, CVE-2019-1010022 to 1010025, CVE-2019-9192) is still reported against `libc6` in the distroless variant; none states an exit condition; none argues from absence of a crate. `.vex/prelay/` has no statements and `.vex/.affected-functions.json` maps no CVE, so neither has anything to review. New, unfixed Debian findings in the distroless base (gcc-14, libssl3t64, libc6) are not suppressed; the gate fails only on fixed findings.
- **deny.toml review:** no `ignore` entries; `cargo deny check advisories bans` reports no `advisory-not-detected` or `unmatched-skip`. The one `skip`, `hashbrown@0.16`, is still needed (removing it brings the duplicate warning back: 0.16.1 via kube-runtime 5.3.0, 0.17.2 via indexmap 2.14.2); its comment is updated. `skip-tree` is empty.
- Not done here: `CHANGELOG.md` (git-cliff) has not been regenerated since 0.7.4; release CI renders each release's notes.

### Why
Cut v0.7.8 with the Cloud Hypervisor host hardening (F1, F9 and the vTPM's own uid), Nitro Enclaves phases A to E and the Mac host lifecycle, from a base without fixed findings.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only
- Release metadata, a base-image pin and docs; no code change.

## [2026-12-22 13:25] - docs(security): threat model pass for Mac hosts and Nitro Enclaves phases C and E (ADR-0196, ADR-0197)

**Author:** Erick Bourgeois

### Changed
- `docs/src/security/threat-model.md`: a full pass over all ten sections for #377 (Mac Dedicated Host lifecycle, roadmap 28 phase C, ADR-0196, still Proposed) and #379 (Nitro Enclaves provider, guest helper and EIF measurement, roadmap 27 phases C and E, ADR-0187 and ADR-0197). `Last full pass` advanced to 2026-12-22; the range stays ADR-0001 to ADR-0197, the newest ADR in `docs/adr/`.
  - §1: the enclave paragraph no longer says the envelope, console line and measurement are not built; it says what each does, that none has run on EC2, that no key, signature or credential is added, and where each of ADR-0187 Decision 7's three classical primitives is recorded. A new Mac paragraph models the host code as built but unproven live, names the billing-abuse surface (24-hour minimum per host) and says where each limit is enforced: `maxHosts` in the provider's process (`reconciler/hosts.rs`), the IAM conditions in `iam/runtime/provider-mac.json`, and the hard cap, the AWS host quota `L-B90B5B66`. The memory-safety paragraph counts the thirteen `unsafe` blocks in `crates/banlieue-guest-ec2/src/nitro.rs` and the `systemctl is-system-running` subprocess in `stopped.rs`.
  - §2: the EC2 provider row (enclave launch, envelope, `EnclaveMismatch`, console read, enclave lists; host release rules, quota read, acquire not called), the image builder row (anonymous digest-pinned EIF pull, layer rules, measurement) and the EC2 guest helper row (envelope, `enclave`, `enclave-run`, `enclave-stopped`, vsock heartbeat).
  - §3: A-2 (the enclave request in user data and on `COS_OEM`), A-16 (hosts owned by the `Provider`), A-19 (the `provider` label on the cloud sweep counters and the new host gauge, which the old text said no metric carried), A-44 (now written by the image builder), new A-45 (Mac Dedicated Hosts).
  - §4: new actor for the `VMImage` author and publisher of an enclave image; the AWS control-plane actor gains Dedicated Hosts and the Nitro hypervisor and attestation PKI.
  - §5: the EC2 diagram shows the enclave launch, the host read and release, the hosts finalizer and the in-guest enclave path; a new TB-6 block shows the enclave image pull; the TB-6 summary row names the new crossing.
  - §6: TB-1 rows for the hosts finalizer (residual pointed to §8) and for the enclave image reference; TB-4 EC2 intro paragraphs for enclaves and Mac hosts; three enclave rows updated (launch, published lists, `EnclaveRunning`); new rows for the envelope, a direct writer's enclave request, debug mode and CID, the enclave-to-helper vsock channel, a stopped enclave, Mac host billing abuse, host release, deletion while hosts bill, forged host status and capacity, and the region-wide `DescribeHosts`; a TB-6 row for the EIF bundle.
  - §7.38: items (p) Mac hosts and (q) Nitro Enclaves.
  - §8: new entries for a stolen session allocating hosts up to the quota, the hosts finalizer on any `Provider`, the Mac lifecycle not run live, Nitro phases C and E not run on EC2, the classical attestation signature, and the image builder's pull to any HTTPS host; the classical-key-exchange row names enclave image registries.
  - §9: the AWS bullet's Nitro sentence covers what is now built, and records KMS's RSA recipient encryption and the enclave-to-KMS TLS as the image owner's, with the condition that would bring them into §8.
- Trigger questions, #377: new binary or controller, no (new reconciler code in the EC2 provider: §2); new CRD field, no (`maxHosts` came with phase B; this PR adds the finalizer constant: A-45); new credential, no; new identity or RBAC grant, yes (`patch` on `providers`, already in TB-1 and TB-2, residual added to §8); new admission policy, yes (`provider-ec2-hosts-finalizer.yaml`, TB-1, TB-2); new namespace or PSA change, no; new external call, yes (`DescribeHosts`, `ReleaseHosts`, the host quota read; `AllocateHosts` granted but not called: TB-4); shared storage, no; boot-path dependency, no; new boundary, no (same EC2 endpoint, a new resource type); accepted risks, yes (three new §8 entries); §7 or §9 assumptions, no.
- Trigger questions, #379: new binary or crate, no (new modules in the provider, guest helper, image builder and `banlieue-oci`); new field carrying user data, yes (the enclave request inside EC2 user data, A-2); new credential, no; new identity, RBAC grant or admission policy, no; namespace or PSA, no; new external call, yes (the image builder pulls from any registry an enclave image names: TB-6, §8); shared storage, no; new boot-path dependency, yes (the EIF bundle: TB-6); new boundary, yes (enclave to parent helper over vsock, inside the guest: §5, TB-4); accepted risks, yes (three new §8 entries, one widened); §7 or §9 assumptions, yes (§9 now names the two KMS primitives as the image owner's).
- Post-quantum: no new key, signature or TLS server; one new TLS client link (image builder to the enclave image's registry, through `banlieue-tls`, recorded in §8). `cargo tree --workspace --target all -e normal,build -i ring` prints nothing.

- `docs/src/security/threat-model.md` §7.38 (q) and §9: cite the enclave KMS key policy template (`iam/setup/kms-enclave-key-policy.json`) and the test-only consumer policy (`iam/e2e/enclave-kms-consumer.json`) that #381 added; banlieue's own roles still hold no KMS grant for an enclave key.

### Why
The previous pass (#374) modelled roadmap 27 phases A, B and D only and said the envelope, console line and measurement were not built, which #379 made false; #377 changed four lines of the threat model for a grant that can spend money. `.claude/rules/threat-modeling.md` requires a full pass after each implemented decision.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-21 14:00] - docs(ec2): the Mac Dedicated Host setup and runtime IAM (ADR-0196, roadmap 28)

**Author:** Erick Bourgeois

### Changed
- `deploy/provider-ec2/README.md`: a "Mac Dedicated Hosts: setup and runtime" section. Setup is the `L-B90B5B66` host quota (the hard cap, since IAM cannot count hosts), a permissions boundary rendered from the current `runtime-base.json`, and nothing else: no new resource, no hand tagging, no new `admin-*.json` (`admin-iam.json` already covers `PutRolePolicy`). Runtime is `runtime/provider-mac.json`, with its conditions, placeholders and what is never granted. The overview, the base-policy paragraph and setup step 2 name the Mac parts; the verification status says the Mac policies have not run live.
- `docs/src/providers/ec2.md`: the Mac host quota as a prerequisite, and a boundary rendered before Mac support must be re-rendered.

### Why
#377 shipped `provider-mac.json` and the host statements in `runtime-base.json` with a single row in the provider-role table, so the site's half (the quota and the boundary) was nowhere a cloud team would read it. A live check found the account's boundary still without the host actions, as expected before the Mac run: it is applied as the first step of roadmap 28 phase 0, not before.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-21 12:00] - feat(ec2,guest,imagebuilder): Nitro Enclaves provider, guest helper and EIF measurement (roadmap 27 phases C and E)

**Author:** Erick Bourgeois

### Added
- `crates/banlieue-provider-ec2/src/enclave_envelope.rs`: ADR-0197 Decision 1's user data envelope, a pure function of the spec. The boundary is `banlieue-enclave-` plus 48 hex digits of the user bytes' SHA-256, checked absent from them (a counter-salted fallback otherwise). The user part is labelled from its first line as cloud-init labels a document (`text/plain` for an unknown first line, which cloud-init re-detects). The worst case matches the API's `ENCLAVE_ENVELOPE_OVERHEAD_BYTES` byte for byte.
- `crates/banlieue-provider-ec2/src/enclave_console.rs`: reads the guest's `EnclaveRunning` and `EnclaveStopped` lines. The latest line naming this instance wins; a word reaches a condition message only if it is 1 to 64 characters of `[A-Za-z0-9._-]`, otherwise `unspecified`.
- `crates/banlieue-provider-ec2/tests/enclave_contract.rs`: the provider's envelope parsed by the guest helper's own parser, and the guest's console lines read by the provider's reader, so a drift between the two crates fails a test.
- `crates/banlieue-guest-ec2`: `request.rs` and `envelope.rs` (strict request and envelope parsers), `carve.rs` (the `enclave` command), `nitro.rs` (the driver's uapi, its traits and the device; every `unsafe` block is here, each with a SAFETY comment), `launch.rs` (the `enclave-run` command), `markers.rs` (`/run/banlieue-ec2-guest/enclave-carved`, `enclave-running`, `enclave-refused`, `enclave-stopped`).
- `crates/banlieue-oci/src/layer_tar.rs`, `image_file.rs`, `test_registry.rs`: `Client::pull_image_file` pulls a single-architecture image by digest (an index is refused), exactly one tar or tar+gzip layer, digests and a size bound checked while the tar is walked in a stream; it accepts exactly one regular file plus its parent directories and refuses links, devices, whiteouts, other files, traversal, setuid, setgid and sticky bits, non-root or group-writable directories, PAX keys beyond path, size, times and ownership, and trailing data. The loopback fake registry moved out of `microvm_tests.rs` to be shared.
- `crates/banlieue-imagebuilder/src/eif.rs`: streams an EIF once for PCR0, PCR1, PCR2, PCR8 when signed, its SHA-256 and its architecture; stricter than AWS's reader about section layout. Synthetic vectors computed independently, plus a real 1,802-byte signature section signed by a throwaway certificate; checked against `nitro-cli describe-eif` on all 12 phase 0 EIFs (not committed).
- `crates/banlieue-imagebuilder/src/enclave_image.rs`: the EIF pull and measurement for a `VMImage` with an `ec2` source and `spec.enclaveImage`, and a test that its in-image path is the one the guest opens.
- `crates/banlieue-api/src/common.rs`: condition reason `EnclaveRunning`.
- `deploy/provider-ec2/iam/setup/kms-enclave-key-policy.json`: the key policy a consumer of Nitro Enclaves starts from: its role may `kms:Decrypt` only with the published PCR0 in `kms:RecipientAttestation:ImageSha384`, and every principal is denied `kms:Decrypt` and `kms:ReEncryptFrom` otherwise. `deploy/provider-ec2/iam/e2e/enclave-kms-consumer.json`: the test-only consumer role for phase F's e2e, `kms:Decrypt` on the one test key under the same condition. `scripts/render-ec2-iam.sh` knows the placeholders `ENCLAVE_CONSUMER_ROLE_NAME`, `ENCLAVE_PCR0` and `ENCLAVE_KMS_KEY_ID`. `deploy/provider-ec2/README.md` gains a Nitro Enclaves section: banlieue's `runtime/` and `bootstrap/` need no new grant (`EnclaveOptions` has no IAM condition key, `GetConsoleOutput` was already granted, nothing is pre-created); the key and the consumer role are the consumer's (ADR-0097).
- `crates/banlieue-guest-ec2/src/stopped.rs`: the `enclave-stopped` word, run as the enclave-run unit's `ExecStopPost=`: when `enclave-run` died with the system still up it writes `EnclaveStopped` once, with a reason word from `$SERVICE_RESULT` (`OomKill`, `Signal`, `CoreDump`, `ServiceStopped` and so on), records the stop in `/run/banlieue-ec2-guest/enclave-stopped` and removes the running marker; during a shutdown or reboot (`systemctl is-system-running` says `stopping`) it writes nothing, so a pool does not reap a member mid-reboot.

### Changed
- `crates/banlieue-provider-ec2/src/reconciler/provider.rs`: every failure domain publishes `enclaveVmClasses` and `enclaveVmClassSizes`, possibly empty, whenever types were described. A supported type with a zero figure is listed without sizes, so the scheduler refuses that class alone.
- `crates/banlieue-provider-ec2/src/reconciler/ec2machine.rs`: phase B's interim refusal of `enclaveEnabled` is gone. `run_request` sends `EnclaveOptions.Enabled` and the envelope; `status.enclaveEnabled` comes from every `DescribeInstances`; an instance found by tag with the other enclave option is not adopted (`VMCreated=False`, reason `EnclaveMismatch`, backed off like `ForeignResource`). `EnclaveRunning` is read from the console on every pass of an enclave machine, including after `GuestReady`, at `STEADY_REQUEUE`; it is absent until the guest first reports and cleared while the instance is not running, so a pool never reaps a booting or powered-off member.
- `crates/banlieue-guest-ec2/src/userdata.rs`: recognises the envelope and writes the request to `/oem/.banlieue-enclave-request` (0600, temporary file, `fsync`, `rename`) before the user part is checked; anything else takes the old path.
- `crates/banlieue-guest-ec2/src/ready.rs`: with a request, `GuestReady` waits (bounded by the enclave's boot timeout plus 120 s) for this boot's running marker, or the carved marker when the request has no `imageSha256`, and is never written after a refusal.
- `crates/banlieue-guest-ec2/src/cli.rs`: the words `enclave` and `enclave-run`, no flags.
- `crates/banlieue-imagebuilder/src/reconciler/vmimage.rs`: measures before any build, reuses measurements already in status for the same reference, adds the EIF bundle after the helper only once it passed, and writes `status.enclaveMeasurements` with the build; failures are `EnclaveImageRefused` (phase `Failed`) or `EnclaveImageUnavailable` (phase `Pending`). An image without `enclaveImage` keeps its bundles.
- `crates/banlieue-imagebuilder/src/ec2_guest.rs` and its snapshot: `banlieue-ec2-enclave.service` (oneshot, ordered on the driver's device through a udev tag) and `banlieue-ec2-enclave-run.service` (`Type=simple`, `Restart=no`), both before the ready unit and installed only when the request file exists, so an `ec2` machine without an enclave boots as before. The enclave-run unit has `Restart=on-abnormal`, `OOMScoreAdjust=-1000` and `ExecStopPost=` `enclave-stopped`; a restarted `enclave-run` never starts a second enclave on a boot with a recorded stop or a leftover running marker (`EnclaveRunLost`), it only repeats the stopped line.
- `crates/banlieue-provider-ec2/Cargo.toml`, `crates/banlieue-imagebuilder/Cargo.toml`: `banlieue-guest-ec2` as a dev-dependency for the contract tests. `crates/banlieue-guest-ec2/Cargo.toml`: `sha2` (already a workspace dependency, hash only). `crates/banlieue-imagebuilder/Cargo.toml`: `base64` (workspace) for the PCR8 certificate. `crates/banlieue-oci/Cargo.toml`: tokio's `sync` feature.
- `.github/community/27-nitro-enclaves.md`, `ROADMAPS.md` row 27: phases C and E done, not yet run live.

### Review
An independent review of the diff found, and this change fixes, with tests written first:
- The EIF layer was decompressed with a single-member gzip reader while kairos-operator's unpacker reads every member, so a second gzip member could have carried any file onto the OS image unexamined (confirmed by a test). The walk now reads every member (`MultiGzDecoder`) and refuses an archive without its end-of-archive marker.
- A parent directory of any mode was accepted, and the EIF's owner and mode were not checked: directories must now be `0:0` and exactly `0755`, the EIF `0:0`, owner-readable, with no group or other write and no execute bit.
- PCR8 hashed the PEM payload as-is where AWS re-encodes the certificate: a certificate whose outer DER is not minimal or has trailing bytes, or a first PEM block that is not a plain `CERTIFICATE`, is now refused instead of measured differently.
- An `enclave-run` that died other than by the enclave stopping (OOM, a signal, a panic) left `EnclaveRunning` as the last console line for good; now covered by `enclave-stopped` above.
- A refused `ne_cpus` write zeroed the node's hugepages instead of restoring the counts it found.
Not changed: the provider does not compare a line's boot ID with the current boot, so after a reboot an earlier `EnclaveStopped` line can keep the condition `False` until the new boot's running line; a deliberate runtime `systemctl stop` writes the stopped line once, not repeated. Both are noted for phase F.

### Why
Roadmap 27: with phases B and D the API and scheduler were in place but every enclave class was refused, because no provider published the facts and the provider refused to launch an enclave parent. Phases C and E land together so an enclave machine is launched only by a guest that can carve and start what it was given.

### Checks
fmt, clippy (`-D warnings`, all features), `cargo test --workspace`, `cargo deny check`, a second `make crds` identical, `cargo tree -i ring` empty, `make check-infra-identifiers`; the guest helper also checked and linted for `aarch64-unknown-linux-musl`. Nothing here has run on EC2 yet: the unit ordering, the udev tag, the carve and the ioctl launch from banlieue's own units are phase F's to prove.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (roll out the EC2 provider and the image builder; rebuild `ec2` images for the new guest helper and units)
- [ ] Config change only
- [ ] Documentation only

## [2026-12-20 23:30] - feat(ec2): Mac Dedicated Host lifecycle on the Provider (ADR-0196, roadmap 28 phase C)

**Author:** Erick Bourgeois

### Added
- `crates/banlieue-provider-ec2/src/reconciler/hosts.rs`: a host is the `Provider`'s only when its `banlieue-provider`, `banlieue-owner-kind` (`Provider`) and `banlieue-owner-uid` tags all match. `HostView` (held, free, scrubbing, releasable, `macHosts` capacity), `plan` (a free host first, the youngest, so older empty hosts reach their release; allocate under `maxHosts`; else `AwaitScrub` or `AwaitHost`), `acquire` under a per-`Provider` lock (`HostLocks`), which adds `banlieue.io/ec2-hosts` from a fresh read before any `AllocateHosts` and refuses a deleting `Provider`, and `release_due`. The lock's `HostLedger` counts an allocation EC2 does not list yet as held, and a host just handed out as assigned for `PROMISE_TTL` (10 minutes) or until a machine's `status.hostID` names it. Nothing calls `acquire` yet (phase D).
- `crates/banlieue-provider-ec2/src/reconciler/provider.rs`: every failure domain publishes `macVmClasses`; a Mac zone publishes `capacity.macHosts` (0 and 0 when hosts are not read). With `maxHosts` above 0, or the finalizer present, each pass lists the `EC2Machine`s, reads the hosts under the lock, releases empty unassigned hosts 24 hours plus a minute after allocation, requeues for the next such moment, removes the finalizer from a fresh read once none is held, and sets the `DedicatedHosts` condition (`HostsHeld`, `NoHostsHeld`, `AwaitingHostRelease`, `HostsUnreadable`). A pass that cannot list the machines releases nothing.
- `crates/banlieue-provider-ec2/src/metrics.rs`: gauge `banlieue_ec2_dedicated_hosts{provider,state}`.
- `crates/banlieue-api`: `EC2_HOSTS_FINALIZER` (`banlieue.io/ec2-hosts`). No CRD change.
- `deploy/provider-ec2/iam/runtime/provider-mac.json`: `AllocateHosts` (type `mac2-m2.metal`, quantity 1, auto-placement and host recovery off, the `Provider`'s tag, banlieue's tag keys only), `CreateTags` only within `AllocateHosts`, `ReleaseHosts` and `ModifyInstancePlacement` on tagged resources, `DescribeHosts` in the region. No `ModifyHosts`. `runtime-base.json` gains the same actions (6011 of 6144 characters).
- `deploy/admission/provider-ec2-hosts-finalizer.yaml`: a provider ServiceAccount may change nothing on a `Provider` but the `banlieue.io/ec2-hosts` finalizer. Offline test `scripts/test-provider-ec2-hosts-finalizer-policy.py` (`make ec2-hosts-finalizer-policy-test`, 33 cases); structural tests in `crates/banlieue-operator/tests/admission_policies.rs`.

### Changed
- `deploy/provider-ec2/rbac/clusterrole.yaml`: `patch` on `providers`, for the finalizer only (the admission policy above).
- `crates/banlieue-operator/src/reconciler/provider.rs`: a deleting `Provider` that still carries `banlieue.io/ec2-hosts` keeps its workload (`waits_for_hosts`, requeue 300 s).
- `examples/41-virtualmachine-ec2-mac.yaml` renamed to `examples/42-virtualmachine-ec2-mac.yaml`: two PRs had both taken 41.
- Docs: ADR-0196 (the ledger, the RBAC grant and its policy, the quota part of `allocatable`, consequences), CALM (`service-provider-ec2`, `data-asset-provider-cr`), threat model (the EC2 provider's identity row, a control row and a threat row for `patch` on `providers`), `docs/src/providers/ec2.md` (`maxHosts`, the IAM file), `deploy/provider-ec2/README.md`, `deploy/admission/README.md`, `docs/src/guides/core-controller.md`, roadmap 28 (phase C, quota raised to 2), `ROADMAPS.md`.

### Why
ADR-0196 Decisions 3 to 5: hosts belong to the `Provider`, are released as soon as AWS allows, and a `Provider` that holds one cannot finish being deleted, so no host bills with nothing left to release it. The finalizer needs a write on `providers`, which the cluster-wide ClusterRole would otherwise grant on every `Provider`; the admission policy narrows it to one finalizer.

### Checks
See the PR: fmt, clippy (`-D warnings`, all features), `cargo test --workspace`, `make ec2-iam-check` and `ec2-iam-check-test`, the admission policy test (33 of 33; 18 of 33 with no policy), `make calm-validate`. The new tests were seen failing against deliberately broken code (9 failures) before being trusted.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (roll out the EC2 provider and the operator, re-apply `deploy/provider-ec2/rbac/clusterrole.yaml` and apply `deploy/admission/provider-ec2-hosts-finalizer.yaml`; attach `provider-mac.json` only where Macs are used)
- [ ] Config change only
- [ ] Documentation only

## [2026-12-20 22:40] - ci: firestoned/github-actions v1.4.0 to v1.4.1

**Author:** Erick Bourgeois

### Changed
- `.github/workflows/build.yaml`, `.github/workflows/e2e.yaml`: all 25 `firestoned/github-actions` pins move from `f52366c4` (v1.4.0) to `a85380ca` (v1.4.1), still pinned by commit.

### Why
v1.4.1 makes `verify-signed-commits` verify a force push instead of failing with an invalid revision range (which skipped every job behind it), and makes the library's `extract-version` take its inputs through `env:`. banlieue uses its own `.github/actions/extract-version`, which already does.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2026-12-20 22:30] - docs(security): threat model pass for ADR-0197 (Nitro Enclaves)

**Author:** Erick Bourgeois

### Changed
- `docs/src/security/threat-model.md`: full pass against ADR-0187 and ADR-0197 as implemented by roadmap 27 phases A, B and D (API, scheduling, mirror, pool reaping, the measurements admission policy; the provider refuses enclave machines). `Last full pass` now runs to ADR-0197. §1 says what of Nitro Enclaves is built and what is not (guest carving and launch, the user data envelope, the image builder's EIF pull and measurement, the console read of `EnclaveRunning`: phases C and E). §2: the controller's enclave placement and build, the EC2 provider's refusal of `enclaveEnabled`, and the image builder as the only writer of `status.enclaveMeasurements`. §3: new A-44 (published enclave measurements); A-17 gains the kine co-location sentence. §5: the EC2 diagram shows an `enclaveEnabled` machine refused before `RunInstances`. §6 TB-1: two rows (digest-pinned `enclaveImage` refused without an `ec2` source; the measurements policy, with the controller matching measurements to the current `enclaveImage`). §6 TB-4 EC2: a paragraph on what is built and four rows (no plain launch for an enclave VM, frozen and immutable enclave fields, forged enclave lists on `Provider` status, forged `EnclaveRunning`). §6 TB-9: a row for an escaped VMM on a host that also runs kine. §7.18: run kine off hosts with sandbox or untrusted guests. §7.38 (i): apply `vmimage-enclave-measurements.yaml`. §8: the kine co-location risk with its *Revisit when*. §9: Nitro Enclaves isolation, its attestation PKI and KMS's recipient checks are AWS's; banlieue's share named.
- `.github/community/20-firecracker-provider.md`: phase G gains an open item: the Firecracker guest unit template carries ADR-0194's network restriction (`RestrictAddressFamilies=AF_UNIX`, `AF_VSOCK` only if the signer path needs it, `IPAddressDeny=any`) from day one, with `PrivatePIDs=yes` considered for ADR-0140 Decision 2's no-pid-namespace gap, render and hardening tests, and an ADR-0140 amendment naming ADR-0194. No state change, so `ROADMAPS.md` is unchanged.

### Why
ADR-0197 and ADR-0187 reached implementation in #371, and an ADR is not implemented until the threat model pass is done. Trigger questions: new binary, controller or Job: no (§2 rows extended only). New CRD fields with user-controlled data: yes (`VMClass.spec.nitroEnclave`, `EC2Machine.spec.{enclaveEnabled,nitroEnclave}`, `VMImage.spec.enclaveImage`, `status.enclaveMeasurements`; §3, §6). New credential or Secret read: no (the EIF pull credentials are phase E, not built). New identity or RBAC grant: no grant; one new admission policy narrowing `vmimages/status` (§6 TB-1, §7.38). New namespace or PSA change: no. New call out to AWS: no (the client can send `EnclaveOptions`, the provider never does yet). Shared storage writes: no. New boot-path dependency: no (the EIF is not pulled yet). New boundary or crossing: no; the enclave request in user data and the console line are not built. Accepted risks weakened or invalidated: none; ADR-0187 Decision 7's three classical primitives (attestation P-384, KMS RSA recipient, enclave-to-KMS TLS) are in no path banlieue provisions until phase C, so they are not yet in §8 and are named in §1 as due in that pass. Assumptions in §7 or §9: §9 extended. ADR-0196 (Mac instances) is Proposed: its fields (#369) and `banlieue-aws`'s Dedicated Host calls exist, but no controller or provider reads or calls them, so the Scope line keeps it out. The kine row was added at the coordinator's request: A-17 is Critical and lives on the hypervisor host with kine, and no row tied the VMM escape boundary to it.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-20 22:00] - feat(api,controller): Nitro Enclaves API and scheduling, ADR-0197 Accepted (roadmap 27 phases B and D)

**Author:** Erick Bourgeois

### Added
- `docs/adr/0197-enclave-request-eif-shape-and-stopped-enclave-report.md`: Proposed and Accepted 2026-12-20, as written. It settles the three follow-ups ADR-0187 left open. (1) The class's enclave request is frozen on `EC2Machine.spec.nitroEnclave` and sent to the guest as the first part of a MIME multipart user data envelope the provider builds at `RunInstances`, for enclave machines only; the user's bytes go unchanged as the second part, and the guest helper saves the request to `COS_OEM` for later boots. (2) `VMImage.spec.enclaveImage` names a single-architecture `FROM scratch` image with exactly one file at `/usr/share/banlieue/enclave/enclave.eif`; the image builder measures it from a digest-pinned pull (`eifSha256`, PCR0 to PCR2) before adding it to the build's kairos-operator bundles, and the guest checks the file's SHA-256 before starting it. (3) The guest writes `EnclaveRunning` and `EnclaveStopped` lines to the serial console; the provider keeps reading the console after `GuestReady` and sets an `EnclaveRunning` condition, mirrored to the VM and claim. The points marked for the maintainer are decided: the EIF is pulled with the build's own bundle credentials (the ADR's leading option, since it gave no recommendation), the aggregate `Ready` does not change when an enclave stops, and the console cadence is `STEADY_REQUEUE`. An `enclaveImage` on a `VMImage` with no `ec2` source is refused at admission by a CEL rule over `spec.sources`.
- `docs/architecture/calm/architecture.json`: Nitro Enclaves on EC2 modelled per ADR-0187 and ADR-0197. Six nodes (system-ec2-nitro-enclave, service-ec2-guest-enclave-carve, service-ec2-guest-enclave-run, data-asset-enclave-image-eif, external-aws-nitro-attestation-pki, network-aws-kms, the last two external and consumer-owned under ADR-0097); twelve relationships (the enclave in its EC2 parent, scheduling against `enclaveVmClasses`, `RunInstances` with `EnclaveOptions`, the image builder pulling and measuring the EIF, carving, production-mode start, the vsock heartbeat, the attestation document, the consumer's KMS call and PCR key policy); eight controls (nitro-enclave-declared-never-assumed, enclave-image-digest-pinned, enclave-measurements-from-the-eif, enclave-measurements-single-writer, nitro-enclave-production-mode-only, nitro-enclave-pcr-policy, ec2-enclave-stop-reported-never-restarted, enclave-image-one-file-layer); one flow, flow-start-nitro-enclave-ec2. The VMClass, VMImage, EC2Machine, ec2 provider, image builder and EC2 guest descriptions say what each decision adds, marked designed and not implemented where phases C and E have not landed. ADR-0197 added to `adrs`.
- `crates/banlieue-api/src/banlieue/vmclass.rs`: `VMClass.spec.nitroEnclave` (`NitroEnclaveSpec { cpus, memoryMiB }`), `cpus` at least 1, `memoryMiB` at least 64 and a multiple of 2.
- `crates/banlieue-api/src/infrastructure/ec2_machine.rs`: `EC2Machine.spec.enclaveEnabled`, immutable by a spec-level CEL rule that reads an absent field as false on both sides, and `status.enclaveEnabled`. `spec.nitroEnclave` (`Ec2NitroEnclave`: `cpus`, `memoryMiB`, optional `imageSha256`), with the class's floors; two more spec-level CEL rules make it present exactly when `enclaveEnabled` is true and immutable. `EC2MachineTemplate` carries all three rules. `validate` refuses a mismatched or malformed request and limits an enclave machine's user data to 15,800 bytes: EC2's 16,384 less `ENCLAVE_ENVELOPE_OVERHEAD_BYTES` (584), derived from the worst-case envelope (70-character boundary, CRLF, `text/cloud-config-archive` label), with a test that renders that envelope and checks the constant. Adds `PROVIDER_CLASS`, the enclave request media type and line keys, and `Ec2NitroEnclave::from_class`.
- `crates/banlieue-api/src/banlieue/vmimage.rs`: `VMImage.spec.enclaveImage`, pinned by digest (`OCI_DIGEST_REFERENCE_PATTERN`, at most 512 characters, CEL refuses a scheme), refused without an `ec2` source (`ENCLAVE_IMAGE_NEEDS_EC2_SOURCE_RULE`, `validate_enclave_image`); `status.enclaveMeasurements` (`image`, `eifSha256` required as 64 lowercase hex, `pcr0` to `pcr2`, optional `pcr8` as SHA-384 hex; `EnclaveMeasurements::validate`); `SHA256_HEX_PATTERN` and `is_sha256_hex`.
- `crates/banlieue-api/src/common.rs`: condition type `EnclaveRunning`, reason `EnclaveStopped`.
- `crates/banlieue-api/src/banlieue/provider.rs`: raw failure-domain keys `enclaveVmClasses` and `enclaveVmClassSizes` (`<class>=<DefaultVCpus>/<DefaultThreadsPerCore>/<SizeInMiB>`), with a strict codec the provider and scheduler share (`EnclaveTypeSizing`, `format_enclave_class_sizes`, `parse_enclave_class_sizes`: any malformed entry is an error, never a partial map). The Provider CRD schema is unchanged.
- `crates/banlieue-api/src/banlieue/virtualmachine.rs`, `virtualmachineclaim.rs`: the mirror field `status.enclaveEnabled`. `banlieue::mod.rs` re-exports `NitroEnclaveSpec` and `EnclaveMeasurements`.
- `crates/banlieue-controller/src/reconciler/scheduler.rs`: step 3d places a `nitroEnclave` class only where `enclaveVmClasses` lists it and `enclaveVmClassSizes` fits it: `cpus` whole cores, leaving the parent a full core, and `memoryMiB` at most `SizeInMiB` less `ENCLAVE_PARENT_FLOOR_MIB` (1024). An unpublished or malformed list refuses (`NitroEnclavesUnsupported`), as `tpmVmClasses` does; a TPM and enclave class needs both lists. An image with `enclaveImage` on an `ec2` class without `nitroEnclave` is refused (`EnclaveImageWithoutEnclave`). New step 3g refuses a `nitroEnclave` class on every other provider class (`EnclaveUnsupported`). All apply to new placements only.
- `crates/banlieue-controller/src/reconciler/infra.rs`, `virtualmachine.rs`: `build_ec2_machine` sets `enclaveEnabled` and `spec.nitroEnclave` from the class, with `imageSha256` from the image's measured `eifSha256`. An EIF not measured yet, or measured for another reference, waits (`MissingEnclaveMeasurements`, reported like a missing published image; a provisioned machine is left running). `class_for_build`, the new `keep_enclave` and `builds_frozen` freeze an existing machine's enclave, only from a machine actually read back, so a machine deleted between the existence check and the read is built fresh from the class rather than as a plain machine. The vsphere, libvirt, cloud-hypervisor, proxmox and azure builders and the Lambda MicroVM fit refuse a `nitroEnclave` class.
- `crates/banlieue-controller/src/reconciler/status_mirror.rs`: `EC2Machine.status.enclaveEnabled` mirrored to the VM; `EnclaveRunning` mirrored verbatim, and removed when the machine reports none, so a stale `False` cannot reap a fresh member; `Ready` unchanged by it.
- `crates/banlieue-controller/src/reconciler/claim.rs`, `claim_plan.rs`: a bound claim gets `enclaveEnabled`, written explicitly true or false, and the member's `EnclaveRunning` beside `Bound` (`hold_status_body`).
- `crates/banlieue-controller/src/reconciler/pool.rs`, `pool_plan.rs`, `metrics.rs`: an unclaimed member whose `EnclaveRunning` is `False` is reaped at once under `DeleteReason::EnclaveStopped` (a failure, `removal_cause` `Failure`). Claimed members and single VMs are reported, never deleted.
- `crates/banlieue-provider-ec2/src/reconciler/ec2machine.rs`: `run_request` refuses an `EC2Machine` with `enclaveEnabled` (`CreateRefused`) before any AWS call, so neither banlieue nor Cluster API gets a plain instance in place of an enclave parent. Phase C replaces this guard with `EnclaveOptions` and the envelope.
- `deploy/admission/vmimage-enclave-measurements.yaml`: only the `banlieue-imagebuilder` ServiceAccount may set, change or clear `VMImage.status.enclaveMeasurements` (including `eifSha256`), on the status subresource; fails closed. Tested offline as CEL (`scripts/test-vmimage-enclave-measurements-policy.py`, `make enclave-measurements-policy-test`, 24 cases) and structurally (`crates/banlieue-operator/tests/admission_policies.rs`); listed in `deploy/admission/README.md` and the policy table in `docs/src/guides/core-controller.md`.
- `examples/41-vmclass-ec2-nitro-enclave.yaml`: an enclave class and a `VMImage` with a digest-pinned EIF and an `ec2` source; `examples/33-virtualmachine-ec2.yaml` maps `ec2-enclave` to `c6a.xlarge`; `crates/banlieue-api/tests/examples.rs` checks example 41.

### Changed
- `docs/adr/0187-nitro-enclaves-on-ec2.md`: the Related line and Consequences say ADR-0197 (Accepted) decides the three follow-ups; no decision changed.
- `deploy/crds/` (vmclasses, vmimages, virtualmachines, virtualmachineclaims, ec2machines, ec2machinetemplates), `docs/src/reference/api.md`, `docs/src/architecture/system.md` and `flows.md`: regenerated (`make crds`, `make calm-diagrams`). The diagrams also pick up an existing ADR-0193 edge that had not been rendered before.
- Code that builds these structs in the controller, provider-sdk, provider-ec2, provider-vsphere and provider-libvirt sets the new fields to their defaults.
- `.github/community/27-nitro-enclaves.md`, `ROADMAPS.md` row 27: ADR-0197 Accepted; phases B and D done together; phase C notes the provider's interim refusal.

### Review
- Adversarial review of phases B and D against ADR-0187 and ADR-0197, with the API server's own validation code (k8s.io/apiextensions-apiserver OpenAPI and CEL, including transition rules): 90 of 90 checks, among them the tie and immutability rules on `EC2Machine` and `EC2MachineTemplate` in every direction, the floors and digest shapes, and the `ec2`-source rule (case-sensitive, lookalikes and updates); the six CRDs pass create validation including CEL cost; examples 32, 33, 37 and 41 are admitted. Two defects found and fixed, each with a test seen failing first: the enclave freeze race (`builds_frozen`) and the provider launching an `enclaveEnabled` machine without its enclave.

### Why
Roadmap 27: the class declares the enclave, the machine carries the launch flag and the frozen request, the image carries the EIF and its build-time measurements, and only the image builder may publish those measurements, since every provider can write `vmimages/status` and a consumer writes KMS key policies from them. There is no `debugMode` field anywhere. The maintainer accepted ADR-0197 as written on 2026-12-20 and decided that phase B ships with phase D, so a `nitroEnclave` class is never placed as a plain VM. Until phase C publishes the enclave facts, every enclave class is refused on `ec2` by design: an enclave is never assumed.

### Checks
fmt, clippy (`-D warnings`, all features) and `cargo test --workspace` pass; a second `make crds` gives identical output; `make calm-validate` passes; offline admission policy test 24 of 24 (10 of 24 with no policy).

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (re-apply the six changed CRDs and the new admission policy, and roll out the controller)
- [ ] Config change only
- [ ] Documentation only

## [2026-12-20 20:30] - docs(adr): ADR-0193's OpenBao signer proven against a real OpenBao

**Author:** Erick Bourgeois

### Changed
- ADR-0193's consequences: the three lines "not proven against a real OpenBao" (the templated `allowed_uri_sans` on Kubernetes auth alias metadata, the `audience` pin, the reply shape of `sign/<role>`) are now recorded as proven on 2026-12-19 against OpenBao 2.7.1 and 2.7.4, with the live run on three Cloud Hypervisor hosts (banlieue v0.7.7: twelve pool guests and three gateway VMs with no vTPM attested with certificates the signer obtained).

### Why
The live proof ran; the ADR said these were assumptions.

### Impact
- Docs only; no code or contract changes.

## [2026-12-20 18:30] - feat(host): a Cloud Hypervisor guest's vTPM runs under its own uid (ADR-0195)

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-provider-cloud-hypervisor/src/host_config.rs`: `GuestsSection::tpm_uid_base` (optional, so an older host config loads), `tpm_uid(g)`, and validation that the vTPM range does not include root, overflow or overlap the guests.
- `crates/banlieue-host/src/settings.rs`: `--tpm-uid-base` (`BANLIEUE_HOST_TPM_UID_BASE`, default `2100000`), kept once written, contradicting flag refused, overlap refused (`check_tpm_range`).
- `crates/banlieue-host/src/accounts.rs`, `stages.rs`, `render.rs`, `paths.rs`: a `banlieue-t<g>` account per guest uid, as userdb records or files-database accounts (`host_accounts`, `account_records`); preflight refuses a foreign account or group in the vTPM range; install verifies the first and last vTPM accounts resolve; the host config records `tpm_uid_base`.
- `deploy/provider-cloud-hypervisor/host/banlieue-swtpm@.service`: `User=`/`Group=banlieue-t%i`, `UMask=0007`, the control socket at `@RUN_ROOT@/tpm/%i/swtpm.sock`. `banlieue-cloud-hypervisor.tmpfiles.conf`: `d @RUN_ROOT@/tpm 0711 banlieue banlieue`. `hardening.rs`: `UMask` joins the baseline.
- `crates/banlieue-provider-cloud-hypervisor/src/plan.rs`: `TpmPlan { uid, socket_dir, guest_gid, legacy_socket }`, the socket under `<run root>/tpm/<g>/`.
- `hostfs.rs`: `prepare_tpm` creates the socket directory `2751 banlieue-t<g>:banlieue-g<g>` through an `O_PATH` handle (mode first, then owner, so the setgid bit survives); `adopt_tpm_state` hands the state to the vTPM uid and refuses without one; `tpm_legacy_socket_present`; `remove_machine` reclaims the socket directory before removing it.
- `machine.rs::ensure_tpm`: refuses a vTPM when the host config has no vTPM range; a swtpm from before the upgrade is kept while its VMM runs, otherwise stopped, re-adopted and restarted as the vTPM uid. `host.rs`, `fake.rs`: the new host operation; the fake refuses a VM create against a legacy swtpm.
- Docs: ADR-0195 Accepted with *Amendment 2026-12-20: as implemented*; ADR-0063 and ADR-0065 "Amended by"; CALM swtpm node; `cloud-hypervisor-host-systemd.md` (the vTPM layout and accounts), `cloud-hypervisor.md` (flag, troubleshooting), `cloud-hypervisor-automation.md`, `upgrading-to-0.7.md`.

### Why
swtpm ran as the guest's uid, so a guest that escaped into its VMM could copy its vTPM's EK private key, seeds and sealed NV from the state files or swtpm's memory and attest as that node from anywhere. Under its own uid the key material stays closed to the VMM.

### Verified
- Tests written first and seen failing: host config, settings, accounts, stages, render, template, plan, hostfs and machine tests (installer 326, provider library 639 at the time).
- Measured on systemd 257 (swtpm 0.7.1) with transient units and unused accounts. A process holding only the provider's `CAP_CHOWN CAP_FOWNER` created the socket directory `2751` in the vTPM uid and guest group (a chown-then-chmod order measured `0751`: the setgid bit is lost, hence mode first), left it alone on a second pass, and repaired it after a mode change while swtpm ran. swtpm as the vTPM uid created its socket `0770` in the guest's group. The guest uid connected (`swtpm_ioctl -g`) but could not list the state or read swtpm's `/proc/<pid>`; another guest could neither connect nor list. Removal failed with `EACCES` without the reclaim and succeeded with it. The live check found that the provider cannot open the `2751` directory for reading, so it is handled through `O_PATH`.
- Not yet run: ADR-0195 step 7, `tests/e2e_vtpm.rs` on a host and an upgrade of a host with a running `tpmEnabled` guest. Installing on the hosts is the maintainer's step.
- Threat model pass: new identities (a vTPM account per guest uid) and a new run directory; §2 swtpm and compromised-VMM rows, §3 A-6, TB-9's EK row (now a control, with its tests and measurement) and the other-guest row, the §5 diagram line, and §8 (the copied-EK risk replaced by the residual: oracle use of a guest's own vTPM while an escape lasts). No new boundary or external call. Last full pass stays 2026-12-20 against ADR-0001 to ADR-0195.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

Hosts need `banlieue host cloud-hypervisor install` re-run before the new provider runs a vTPM; running guests keep their vTPM until their next start.

## [2026-12-20 10:00] - docs(adr): accept ADR-0187, Nitro Enclaves on EC2 (roadmap 27 phase 0)

**Author:** Erick Bourgeois

### Changed
- `docs/adr/0187-nitro-enclaves-on-ec2.md`: Proposed (2026-12-09) to Accepted (2026-12-19). The maintainer accepted phase 0's answers to all ten open questions, now a "Resolved questions" section: the class field is `nitroEnclave` (Nitro-specific rules, not a neutral confidential-VM shape); the allocator and the EIF launcher are Rust in `banlieue-ec2-guest`, through the driver's sysfs and five ioctls, with no AWS allocator and no `nitro-cli` bundle; production mode holds by construction (start flags 0); one enclave per parent; PCR0 to PCR2 are computed by banlieue from the EIF, never taken from annotations; NitroTPM and an enclave may share a class (the class must be in both `tpmVmClasses` and `enclaveVmClasses`); parent floor 1 GiB of MemTotal, with the scheduler doing the sizing from per-type facts the provider publishes (no new provider RBAC); ACM for Nitro Enclaves out of scope; `ca-central-1` is enough for graduation; `enclaveEnabled` is immutable (a spec-level CEL rule) and frozen at build on a class edit. Context and decisions corrected by the measurements below. Three follow-ups take ADR-0197 before phase E: how the enclave request reaches the guest, the EIF's OCI shape, and how a stopped enclave is reported after `GuestReady`.
- `.github/community/27-nitro-enclaves.md`: every phase 0 item ticked with what was found; phase 0 done, phase A done; mapping table and phase rows use the accepted names.
- `ROADMAPS.md`: row 27 updated (in progress overall).
- `docs/architecture/calm/architecture.json`: ADR-0187 added to the `adrs` list, as ADR-0033 (Accepted, not implemented) is; enclave nodes and relationships are modelled before the phase C and E code. `make calm-validate` passes.

### Phase 0, second live trial (`ca-central-1`)
- NitroTPM and an enclave on one instance: `RunInstances` accepted the pair on `c6g.large` and `c6a.xlarge`; `/dev/tpmrm0` and `/dev/nitro_enclaves` both present from boot, and the TPM answered while an enclave ran, on Kairos Hadron arm64 and Debian 13 arm64 and amd64. Hadron's first-boot sealing to the NitroTPM unlocked again after a reboot with enclaves enabled.
- Hadron 7.3 and Debian 6.12 carry the mainline static-pool driver (no `dynamic` CPU pool default, which Amazon Linux 2023's newer driver has); udev autoloads it on both. The allocator therefore writes the pool; `dynamic` reads as "no pool to set up".
- Same EIFs, same PCR0 to PCR2 on all three; KMS decrypt with a recipient inside the enclave over `X25519MLKEM768`, parent refused. Enclave create to heartbeat 0.43 s (Hadron arm64), 0.44 s (Debian arm64), 1.33 s (Debian amd64); a Hadron parent is ready about 32 s after `RunInstances`, Debian (cloud-init) about 46 to 51 s.
- Found: on arm64 the allocator reserved 32 MiB hugepages the launcher does not map; the ADR now limits both to 2 MiB and 1 GiB pages (code in phase E).
- Every resource of the trial, including its test AMIs and snapshots, was torn down and verified gone by an independent sweep.

### Why
ADD: the decision is recorded and Accepted, with its open questions answered by measurement, before the API (phase B) is designed.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-19 20:30] - feat(aws): Nitro Enclaves in the EC2 client and fake (roadmap 27 phase A)

**Author:** Erick Bourgeois

### Added
- `crates/banlieue-aws/src/types.rs`: `InstanceTypeInfo` reads `nitroEnclavesSupport` (`nitro_enclaves_supported`; only `supported` counts, anything else is no support), `vCpuInfo/defaultCores`, `vCpuInfo/defaultThreadsPerCore` and `memoryInfo/sizeInMiB` (`default_cores`, `default_threads_per_core`, `memory_mib`; absent reads as 0) from `DescribeInstanceTypes`. `Instance` reads `enclaveOptions/enabled` from `DescribeInstances` (`enclave_enabled`; absent is false, a value that is not a boolean is a decode error).
- `crates/banlieue-aws/src/instance.rs`: `RunInstancesRequest::enclave_enabled` sends `EnclaveOptions.Enabled=true`. When false no `EnclaveOptions` parameter is sent, so an existing machine's parameters and client token are unchanged. The request never sends `HibernationOptions`.
- `crates/banlieue-aws/src/fake.rs`: `FakeEc2` refuses what EC2 refused at `RunInstances --dry-run` in `ca-central-1`: enclaves with hibernation (`InvalidParameterCombination`, checked first, so it wins even on an unsupported type), then enclaves on a type that does not report support (`InvalidParameterValue`, EC2's message). A launched instance keeps the option across stop and start, and describes show it; `peek_enclave_enabled` reads it without a describe. The `ca_central_1` preset's types report no enclave support (as EC2 does) and now carry cores, threads per core and memory.
- `crates/banlieue-aws/tests/live_ec2.rs`: `#[ignore]` `reads_nitro_enclaves_support`, read only: a supported type (`AWS_ENCLAVE_INSTANCE_TYPE`, default `m7i.xlarge`) must read `supported` and an unsupported one (`AWS_NO_ENCLAVE_INSTANCE_TYPE`, default `t3.small`) must not. It fails loudly without credentials. Passed against real EC2 in `ca-central-1`.
- Tests (written first): `client_tests.rs` (the parameter on the wire), `instance_tests.rs`, `types_tests.rs`, `fake_tests.rs`. `banlieue-aws` 545 passed (20 new), `banlieue-provider-ec2` 239 passed.

### Changed
- `crates/banlieue-aws/tests/fixtures/ec2/describe-instance-types.xml`, its `README.md`: the fixture marked `m6i.large` as enclave-capable, which EC2 does not (testing rule 1: a fake must not be more permissive than the real thing). `m6i.large` is now `unsupported`, and `m6i.xlarge` (4 vCPUs, 2 cores, 2 threads per core, 16384 MiB, `supported`) is added, with the values EC2 reported on 2026-12-18.
- `crates/banlieue-provider-ec2/src/reconciler/ec2machine.rs`, `test_support.rs`, `instances_tests.rs`, `provider_tests.rs`: the new fields in struct literals; `enclave_enabled` is false until phase C maps the class.

### Phase 0 investigation (offline, and a first live trial in `ca-central-1`)
- Instance types: 571 of 835 types in `ca-central-1` report Nitro Enclaves (391 `x86_64`, 180 `arm64`). No single-core size, no `.metal`, no `t*` and no `-flex` type does: the first supported size is the first with two physical cores (`.xlarge` on SMT x86, `.large` on Graviton and on non-SMT x86 such as `r8a.large`). EC2 folds the parent's floor into the type flag, so the fake needs no separate vCPU check. `ca-west-1` could not be read: the test account's organisation policy refuses even read-only EC2 there.
- Kairos Hadron v0.6.3 (kernel 7.3) ships `CONFIG_NITRO_ENCLAVES=m` and vsock as modules on both architectures, autoloaded by PCI id; the image needs nothing added.
- An EIF boots from Rust through five ioctls on `/dev/nitro_enclaves`, with no `nitro-cli` (which pulls `openssl-sys` and links glibc dynamically), on both architectures: create to heartbeat in about 0.46 s (1 vCPU, 512 MiB, Graviton) and 1.3 s (2 vCPUs, x86); `RunInstances` to a running enclave about 15 s without a human in the loop. The allocator's work in a static Rust binary took 114 to 188 ms, and a re-run under 1 ms. Closing the enclave fd stops the enclave; the CPU pool cannot change while an enclave runs (EPERM). These timings are from an Amazon Linux 2023 parent; the Hadron driver is not yet run on Nitro.
- PCR0 to PCR2 are reproducible across two builds of one digest-pinned image, computable from the EIF alone by a small sha2-only reader, and matched the attestation documents on real hardware on both architectures. They depend on the build toolchain, so banlieue measures the EIF rather than predicting it from the container digest.
- Attestation documents (COSE_Sign1, ES384) verified against the pinned AWS Nitro root. A KMS key whose policy names the EIF's PCR0 decrypted for the enclave (RSAES_OAEP_SHA_256 recipient, RSA-4096 key) and refused the parent with the same role; one changed PCR0 digit refused the enclave too. The enclave's TLS to KMS through the parent's vsock relay negotiated `X25519MLKEM768` (measured from inside the enclave).
- Every live resource was tagged, torn down and verified gone. NitroTPM together with an enclave is accepted by `RunInstances --dry-run` but not yet booted.

### Why
Phase A gives the provider (phase C) and the scheduler (phase D) the per-type facts they filter on and the launch parameter they send, with a fake that refuses what EC2 refuses. Phase 0 answered most of ADR-0187's questions with measurements before any API is designed.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2026-12-20 15:23] - feat(api): fields for Mac instances and their hosts (ADR-0196, roadmap 28 phase B)

**Author:** Erick Bourgeois

### Added
- `VMImage.spec.osFamily: macos`; `Provider.spec.connection.ec2.maxHosts` (no default, unset is 0); `capacity.macHosts` (`free`, `allocatable`) on a failure domain; the `macVmClasses` raw key, defined once for the provider and the scheduler.
- `EC2Machine.status.hostID` and `hostAllocationAttempt`, a `Host` column in wide output, and the `HostAssigned` condition's type and reasons.
- `examples/41-virtualmachine-ec2-mac.yaml`, marked not usable yet.

### Changed
- ADR-0196 names the `HostAssigned` condition and its reasons. CALM's `EC2Machine` entry notes the proposed fields. CRDs and the API reference are regenerated.

### Why
The host lifecycle (phase C), the machine (phase D) and the scheduler (phase E) all need these fields to be stored before they can be built.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (re-apply the `providers`, `vmimages` and `ec2machines` CRDs)
- [ ] Config change only
- [ ] Documentation only

No behaviour change: no controller reads or writes the new fields yet, so setting `maxHosts` allocates nothing.

## [2026-12-20 05:30] - fix(host): the VFIO grant unit's /dev, /sys and /proc are read-only (ADR-0136)

**Author:** Erick Bourgeois

### Changed
- `deploy/provider-cloud-hypervisor/host/banlieue-vfio@.service`: drops `ProtectKernelTunables=yes` and `ProtectControlGroups=yes` and sets `ReadOnlyPaths=/dev /sys /proc` (was `/dev`), with `ReadWritePaths=/dev/vfio` unchanged. A comment in the unit says why.
- `crates/banlieue-host/src/render_tests.rs`: `the_guest_units_set_nothing_that_undoes_the_read_only_dev` now covers `banlieue-vfio@.service` (and accepts a `ReadOnlyPaths=` line naming more than `/dev`); `the_vfio_grant_unit_is_root_hardened_and_takes_no_environment` expects `ReadOnlyPaths=/dev /sys /proc` and no longer the two directives. Written first and seen failing (`banlieue-vfio@.service sets ProtectKernelTunables`).
- `crates/banlieue-host/src/hardening.rs`: `ProtectControlGroups` and `ProtectKernelTunables` leave `BASELINE_DIRECTIVES` (44 to 42), since no unit uses them any more.
- `docs/adr/0136-...`: Decision 5's hardening list updated, *Amendment 2026-12-20* added.
- `docs/src/providers/cloud-hypervisor-host-systemd.md`: the "never set" row covers the grant unit.

### Why
Both directives imply `MountAPIVFS=yes`, which mounts `/dev` afresh over `ReadOnlyPaths=/dev`. The grant is root with `CAP_CHOWN` and `CAP_FOWNER`, so its `/dev` and `/dev/shm` were writable and it could re-own any node there, not only under `/dev/vfio`. ADR-0194 already left both out of the guest VMM and vTPM units for the same reason. Dropping `ProtectKernelTunables=` alone would have made `/sys` and `/proc/sys` writable to root, so they become read-only mounts as in the provider unit.

### Verified
- Measured on systemd 257 in a transient root unit with the unit's properties. Old set: `/dev` mounted read-write, files created in `/dev` and `/dev/shm`. `ReadOnlyPaths=/dev` alone: `/dev` read-only but `/sys` and `/proc/sys` writable. New set: `/dev`, `/dev/shm`, `/sys` and `/proc/sys` all refuse writes; `/sys/kernel/iommu_groups` readable; the grant's chmod through `/proc/self/fd` and `fchownat(AT_EMPTY_PATH)` on an `O_PATH` handle to a scratch file under `/dev/vfio` still work. Nothing left behind on the host.
- Threat model pass: no new component, identity, credential or boundary; TB-27 gains a row for the grant writing outside `/dev/vfio` (control: the read-only mounts, pinned by the two tests above), the §2 actor row and the §7 drop-in guidance name the grant unit; §8 unchanged. Last full pass advanced to 2026-12-20, still against ADR-0001 to ADR-0195 (ADR-0196 is Proposed).

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

Hosts pick up the unit on the next `banlieue host cloud-hypervisor install`.

## [2026-12-20 04:35] - feat(aws): Dedicated Host calls for Mac instances (ADR-0196, roadmap 28 phase A)

**Author:** Erick Bourgeois

### Added
- `banlieue-aws` `host.rs`: `AllocateHosts` (always one host, auto-placement, recovery and maintenance off, refused without the `banlieue-provider` tag), `DescribeHosts` by tag, `ReleaseHosts` (a refusal inside an HTTP 200 is an error), `ModifyInstancePlacement`, allocation tokens per attempt, host quota codes. Four new `Ec2Api` methods.
- `RunInstancesRequest.host_id` and `Instance.host_id`; `client_token_for_host`; a Mac type without a host is refused before anything is sent; `arm64_mac` and `x86_64_mac` recognized.
- `FakeEc2::ca_central_1_with_macs`: hosts with a quota, scrubbing, the 24-hour minimum and one instance each. It refuses what AWS documents as refused; assumed refusals are listed in `fake.rs`.

### Changed
- `error.rs`: the Dedicated Host codes are classified. `HostLimitExceeded` is a quota, `InsufficientHostCapacity` and `UnsupportedHostConfiguration` are zone failures, and a host that cannot take an instance is the new `HostUnavailable`, a transient create failure. A `Client.` or `Server.` prefix no longer hides a code.
- ADR-0196: host maintenance off, how `DescribeHosts` filters, how `ReleaseHosts` reports a refusal, and the documented error codes under question 5.

### Why
The host is what AWS bills, so the client and the fake have to be right about allocation and release before a controller drives them.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

No behaviour change: nothing calls the host methods yet, and nothing has run against AWS.

## [2026-12-19 21:45] - test(pool): three-host Cloud Hypervisor e2e of spread, scale and the spread report (ADR-0046, ADR-0182)

**Author:** Erick Bourgeois

### Added
- `crates/banlieue-provider-cloud-hypervisor/tests/e2e_pool_spread.rs`: a pool across several Cloud Hypervisor hosts, end to end. One warm member per host lands one on each host, with every host in `status.failureDomains` and `Spread=True AllDomainsSchedulable`; the scale subresource reads `.status.available` and writes `.spec.warmReplicas`, and the shrink removes real guests; a scale-down while members are still provisioning (a `GuestReady` pool on a stock cloud image, every guest already running on its host) deletes the surplus at once and the half-built guests leave their hosts; a cordoned host is reported (`Spread=False DomainsExcluded`, the scheduler's reason on its entry) and takes no member, and is uncordoned in teardown even after a failure. Runs from anywhere with a kubeconfig: every assertion is on API objects, and a machine is gone only once its provider removed the guest.
- `Makefile`: `ch-pool-spread-e2e`.

### Verified
- Three hosts, one Provider each (kind cluster, controller and operator as local binaries on their own ServiceAccounts, the admission policies applied, each host provider under the operator-rendered Role with production's systemd sandbox, a guest uid range disjoint from the production provider beside it): 3 passed in 57 s. No unit, run directory or tap was left on any host.
- Against the controller from before ADR-0046 Decision 12 and ADR-0182 (3c1b148a), the same suite fails all three: the surplus is still there after 60 s, `status.failureDomains` is empty, and `Spread` never appears.
- The first version of the scale-down case passed against that old controller too: on `InfrastructureReady` the members were ready about 5 s after placement, so the surplus was ready, and ready surplus was always removed. It now waits on `GuestReady`, which a stock image never reports.

### Why
The live API-server test proves the decisions with hand-written Provider status and nothing behind it. This proves them where the findings came from: measured capacity, real guests, and deletion that waits for the host.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2026-12-19 20:41] - ADR-0196 (Proposed): Mac instances on EC2 Dedicated Hosts

**Author:** Erick Bourgeois

### Added
- `docs/adr/0196-mac-instances-on-ec2-dedicated-hosts.md` (Proposed, not implemented): the EC2 provider allocates and releases the hosts up to `maxHosts`; assignment, launch and allocation that survive races and restarts; hosts as capacity; `PoweredOff` parks a Mac; the `GuestReady` fallback; a separate IAM policy; the eight questions phase 0 must answer before it is Accepted.

### Changed
- `.github/community/28-ec2-mac.md`, `ROADMAPS.md`: the decision is ADR-0196 (the reserved ADR-0194 was taken by the Cloud Hypervisor host network decision); the proposals now live in the ADR. Phase C gains a `Provider` finalizer, because the operator deletes the provider's workload as soon as a `Provider` is deleted, which would leave a host billing. `tpmEnabled` on a Mac is refused by scheduling, not admission, which cannot see the type mapping.

### Why
A Mac's cost follows its host, not its instance, so who allocates, caps and releases hosts has to be decided before any code.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-19 06:00] - fix(cloud-hypervisor): the guest VMM and its vTPM have no host network (ADR-0194, ADR-0195)

**Author:** Erick Bourgeois

### Added
- `docs/adr/0194-cloud-hypervisor-guest-vmm-has-no-host-network.md` (Accepted): an escaped VMM had unfiltered sockets on the host's addresses, around sandbox port isolation and the egress gateways. The VMM may now create only `AF_UNIX` sockets and no IP packet passes its unit; swtpm likewise, plus `PrivateNetwork=yes`.
- `docs/adr/0195-the-vtpm-runs-under-its-own-uid-not-the-guests.md` (Proposed): swtpm under a parallel per-guest uid `banlieue-t<uid>`, state closed to the guest uid, socket in a setgid directory of the guest's group, with the upgrade path for running guests and a step-by-step implementation plan. Not implemented.
- `crates/banlieue-host/src/render_tests.rs`: `the_guest_vmm_opens_unix_sockets_only`, `the_guest_vmm_keeps_the_host_network_namespace_and_its_devices`, `the_vtpm_opens_unix_sockets_only`, `the_guest_units_set_nothing_that_undoes_the_read_only_dev`.
- CALM: control `ch-vmm-no-host-network` on the provider to VMM relationship; the VMM and swtpm node descriptions name the new sandbox and ADR-0195 as proposed.

### Changed
- `deploy/provider-cloud-hypervisor/host/banlieue-ch@.service`: `RestrictAddressFamilies=AF_UNIX`, `IPAddressDeny=any`, an empty `CapabilityBoundingSet=`, `RestrictNamespaces=yes`, `ProtectKernelModules=yes`, `LockPersonality=yes`, `RestrictRealtime=yes`, `MemoryDenyWriteExecute=yes`, `SystemCallArchitectures=native`.
- `deploy/provider-cloud-hypervisor/host/banlieue-swtpm@.service`: the same, plus `PrivateNetwork=yes`.
- `crates/banlieue-host/src/hardening.rs`: `IPAddressDeny`, `RestrictNamespaces` and `RestrictRealtime` join the systemd 239 baseline (checked against v239's unit-file parser); no new versioned directive, so no new `--accept-reduced-hardening` name.
- `docs/src/providers/cloud-hypervisor-host-systemd.md`, `docs/src/guides/upgrading-to-0.7.md`: the new settings, what is deliberately left out and why, and the host upgrade note.
- `docs/src/security/threat-model.md`: full pass, last full pass advanced to ADR-0195. TB-9 gains the host-network row (controlled) and the vTPM-secrets row (not controlled, §8); the kernel-surface options join the "writes anywhere else" row; TB-19 gains the escaped-VMM-skips-the-segment row; the Compromised VMM actor and A-6 (corrected path: `<state root>/tpm/<uid>/`) say what the VMM can and cannot reach; §7.11 asks operators not to widen the guest templates in a drop-in; §8 records the vTPM-secrets risk until ADR-0195 is built. No new component, boundary or diagram change. `docs/src/architecture/system.md` regenerated (it also picks up an attestation-signer edge an earlier change left out).

### Why
Cloud Hypervisor's own seccomp and Landlock were the only things between an escaped VMM and ordinary sockets on the host. Measured on systemd 257 with transient units and a throwaway uid: a guest with a tap, vsock and vTPM boots and keeps its network under the new set, a unix-socket migration between two such VMMs completes, and TCP, UDP, `AF_INET6`, `AF_NETLINK`, `AF_PACKET` and `AF_VSOCK` are refused from the same sandbox (allowed before). `ProtectKernelTunables=` and `ProtectControlGroups=` were tried and dropped: each remounts `/dev` writable over `ReadOnlyPaths=/dev`. VFIO and hugepages were not run live.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (re-run `banlieue host cloud-hypervisor install` on each Cloud Hypervisor host; running guests take the new sandbox at their next start)
- [ ] Config change only
- [ ] Documentation only

## [2026-12-19 00:30] - Pools: live test of scale-down, the scale subresource and the spread report; threat model pass (ADR-0182)

**Author:** Erick Bourgeois

### Added
- `crates/banlieue-controller/tests/live_pool_scale.rs`, `make pool-scale-live-test`: three tests against a real
  API server with the CRDs and no controller, driving `pool::reconcile` and `virtualmachine::reconcile` over
  three single-domain `Provider`s with hand-written status. The scale subresource reads `spec.warmReplicas` and
  `status.available` and writes only `spec.warmReplicas`; a scale-down deletes the two unplaced provisioning
  members in one pass and keeps the placed one, and scaled to zero deletes it too, with nothing re-created; a
  host under its measured disk reserve (432 GiB total, 45 GiB free, a 10 GiB disk) takes no member, is listed in
  `status.failureDomains` as unschedulable with the store named, and gives `Spread=False` `DomainsExcluded`; a
  cordon is reported the same way; freeing both gives `Spread=True` `AllDomainsSchedulable`.

### Found
- A controller newer than its CRDs stops every pool's status: server-side apply refuses the whole status patch
  (`.status.failureDomains: field not declared in schema`, HTTP 500), after the reconcile's creates and deletes.
  Recorded as an ADR-0182 consequence, a pools guide troubleshooting row and a threat model §7 hardening
  requirement (item 25: upgrade the CRDs with or before the controller). `install.yaml` and `banlieue bootstrap`
  already apply both together.

### Changed
- `docs/src/security/threat-model.md`: full pass; last full pass advanced to 2026-12-19 (ADR-0001 to ADR-0193).
  Trigger questions against ADR-0182 as merged with ADR-0169's lifetime reaping: no new binary, credential,
  identity, namespace, external call or shared-storage write; no new boundary, §5 diagram unchanged; no accepted
  risk changed. The controller holds no `virtualmachinepools/scale` grant and none is shipped
  (`deploy/controller/rbac/clusterrole.yaml`), so the TB-1 scale row stands; a `ScaleDown` removal is not a
  failure, beside `Expired` and `LifetimeExhausted`. §7 item 25 gains the CRD-first upgrade order.
- `docs/adr/0182-a-pool-reports-the-failure-domains-it-cannot-use.md`, `docs/src/guides/virtualmachine-pools.md`:
  the upgrade-order consequence and troubleshooting row.

### Tests
- `make pool-scale-live-test` on a kind cluster: 3 passed. Each test was shown to fail on the defect it guards:
  with the scale-down pass disabled the scale-down test fails (all three members kept); against the previous
  pool CRD all three fail.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only (plus a live test and a Makefile target)

## [2026-12-19 00:14] - Roadmap 28: individual build Macs, not pools

**Author:** Erick Bourgeois

### Changed
- `.github/community/28-ec2-mac.md`, `ROADMAPS.md`, `.github/community/README.md`: macOS on EC2 Mac instances
  covers single `VirtualMachine`s only. The pool phase, pool e2e, member recycling decision and second test host
  are removed. Adds the use case: instances that build and sign iOS apps from a site AMI with Xcode, each a
  `VirtualMachine` applied by a Flux `ResourceSet`, signing keys kept out of banlieue. banlieue allocates and
  releases the Dedicated Hosts, capped by `maxHosts`. `PoweredOff` keeps the disk and releases the host. Lists the
  least-privilege IAM policy the controller needs.

### Why
The Macs are individual iOS build machines, a different use case from warm pools.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-19 00:06] - Roadmap 28: macOS on EC2 Mac instances

**Author:** Erick Bourgeois

### Added
- `.github/community/28-ec2-mac.md`: a roadmap for macOS guests on the `ec2` class, with its rows in
  `ROADMAPS.md` and `.github/community/README.md`. Reserves ADR-0194.

### Changed
- `.github/community/24-ec2-provider.md`: the Dedicated Hosts exclusion points at roadmap 28.

### Why
AWS offers `mac2-m2.metal` in `ca-central-1`; Azure offers no macOS VM. Dedicated Hosts change capacity, power
and pool refill enough to need a decision before code.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2026-12-18 23:45] - Pools: prompt scale-down, a scale subresource, excluded failure domains reported (ADR-0182, ADR-0046 amended)

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-controller/src/reconciler/pool_plan.rs`: a provisioning member is kept only while
  `warmReplicas` (beside the fresh Ready members) and `maxReplicas` (beside the claimed and fresh Ready
  members) still need it; the surplus is deleted with reason `ScaleDown` in the same pass, unplaced members
  first, then the youngest (invariant 8, ADR-0046 Decision 12). Composed with the lifetime reaping
  main gained meanwhile (invariant 7, ADR-0169 Decision 8): `Expired` members are reaped first and never
  count as provisioning. `MemberView` gains `placed`
  (`status.scheduled` set), filled by `pool.rs::member_view`.
- `crates/banlieue-api/src/banlieue/virtualmachinepool.rs`: a `scale` subresource
  (`specReplicasPath: .spec.warmReplicas`, `statusReplicasPath: .status.available`, no label selector;
  ADR-0046 Decision 13); `status.failureDomains` (`PoolFailureDomain`: provider, name, members,
  schedulable, message; at most `MAX_POOL_FAILURE_DOMAINS` = 64) and the `Spread` condition with reasons
  `AllDomainsSchedulable`, `DomainsExcluded`, `NoDomainSelected`, `NotEvaluated` (ADR-0182).
- `crates/banlieue-controller/src/reconciler/scheduler.rs`: `domain_verdicts`, which runs `schedule()`
  once per `(provider, failure domain)` the placement selects, narrowed to that domain, and counts the
  pool's live members there.
- `crates/banlieue-controller/src/reconciler/pool.rs`: after its creates and deletes, each reconcile reads
  the template's `VMClass`, every `VMClass`, the candidate `Provider`s and the placement peers, publishes
  the verdicts and the `Spread` condition; an error gives `Spread=Unknown` and never stops the pool.
- `deploy/crds/banlieue.io_virtualmachinepools.yaml`, `docs/src/reference/api.md`: regenerated.
- `docs/adr/0182-a-pool-reports-the-failure-domains-it-cannot-use.md` (new, Accepted);
  `docs/adr/0046-virtualmachinepool.md` amended (Decisions 12 and 13); CALM pool node and ADR list.
- `docs/src/guides/virtualmachine-pools.md`: scaling, the spread report, status and condition tables,
  troubleshooting rows.
- `.github/community/17-ephemeral-vm-pools.md`, `ROADMAPS.md` row 17.
- `docs/src/security/threat-model.md`: full pass, rows for ADR-0182. §2 controller row
  (the pool loop's scale subresource, prompt scale-down and the read-only verdict inputs); TB-1 three
  rows (a pool silently losing failure domains, D; the status disclosing shared hosts' names and free
  disk, I, bounded by what a member's `Scheduled` condition already carries; `virtualmachinepools/scale`
  emptying or inflating a pool, T/D). Trigger questions: no new binary, credential, identity, namespace,
  external call or shared-storage write; no new boundary, §5 diagram unchanged; no accepted risk
  changed. The `Last full pass` line keeps main's 2026-12-16 pass (ADR-0001 to ADR-0193), whose
  range covers ADR-0182.

### Why
Three findings from live tests on a three-host Cloud Hypervisor pool (2026-12-04): a pool scaled to zero
kept an unschedulable member for 1800 s; `kubectl scale vmpool` failed with NotFound; one host under its
measured-disk reserve was silently left out of the spread while the pool reported `Warm=True`.

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (the CRD must be re-applied for the scale subresource and the new status
      fields, and the controller upgraded)
- [ ] Config change only
- [ ] Documentation only

## [2026-12-16 20:45] - chore(changelog): roll the engineering log over every 50 entries

**Author:** Erick Bourgeois

### Added
- `scripts/changelog-rollover.sh`, `make changelog-rollover`: once `.claude/CHANGELOG.md` holds 50 entries (`CHANGELOG_ROLLOVER_ENTRIES`), it moves, unchanged, to `.claude/changelog/<YYYY-MM-DD>.md`, named by the day of the rollover (`-2` and up for a second one that day, never overwriting), and a new log starts with a link to it. Below the limit it does nothing; `--force` rolls over at any count; a log with no entries is never archived.
- `scripts/changelog-rollover-test.sh`, `make changelog-rollover-test`: 11 cases in a throwaway directory (below and at the limit, archive byte-identical, same-day suffix, `--force`, empty log, refused limit, date, flag and missing file).
- `.claude/changelog/2026-12-16.md`: the first rollover, all 634 entries from 2026-05-24 to 2026-12-16 (27,106 lines), byte-identical to the log on main at `d5fc049a`.

### Changed
- `.claude/rules/documentation.md`, `.claude/SKILL.md` (`update-changelog`): run `make changelog-rollover` before adding an entry; archives are never edited afterwards; past roadmap numbers stay as written in the archives too.

### Why
The log had reached 27,106 lines (1.5 MB), too large to open or read in one pass. Rolling over every 50 entries keeps the current log short, and dated archives keep every entry.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only (plus a script and two Makefile targets)
