# Changelog

Engineering log, newest entry first. Every entry carries `**Author:**`.

Rolled over every 50 entries (`make changelog-rollover`): older entries are
in [`changelog/`](changelog/), one file per rollover, named by the date it was
rolled. The last rollover moved 50 entries to
[`2027-01-01.md`](changelog/2027-01-01.md).

## [2027-01-02 12:30] - chore(release): re-cut v0.8.0

**Author:** Erick Bourgeois

### Changed
- `CHANGELOG.md` at the repository root removed. The generated release
  changelog now lives only in `docs/src/changelog.md`, the docs site's
  Changelog page, which used to include the root file:
  `make changelog` writes there (`RELEASE_CHANGELOG`), and the `Makefile`
  and `cliff.toml` comments say so. Regenerated with the pinned git-cliff
  and `TAG=v0.8.0` from `main` (the first v0.8.0 tag removed in the scratch
  clone), so the 0.8.0 section also lists #416, #417 and #418.
- `docs/src/guides/upgrading-to-0.8.md`: the developer section pins the
  `v0.8.0` tag instead of `v0.8.1`, and says the crates.io 0.8.0 was built
  from the first cut of the release, with the same types.

### Why
v0.8.0 is deleted and tagged again on `main` after this PR, so the release
carries the live Spread claim test (#416) and the end of crates.io
publishing (#417). Possible now that no release job uploads to crates.io,
where 0.8.0 already exists and cannot be replaced. The old images stay in
GHCR untagged, so the first cut's `install.yaml`, which pins digests, still
resolves; the `v0.8.0` image tags move to the new build.

### Threat model
No ADR implemented, no boundary changed: no pass.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2027-01-02 11:30] - docs: CHANGELOG.md through v0.8.0, and vim_rs 0.8 in roadmap 29

**Author:** Erick Bourgeois

### Changed
- `CHANGELOG.md`: regenerated with the pinned git-cliff 2.14.2
  (`make git-cliff-install`, `make changelog`) from a checkout of the v0.8.0
  tag. It had stopped at 0.7.4; it now has 0.7.5 to 0.8.0. The one existing
  line that moved is 0.7.4's date, 2026-12-08 to 2026-12-09: that tag was
  made at 23:34 EST, and git-cliff renders in UTC, as CI does.
- `.github/community/29-deferred-dependency-upgrades.md`: item B, vim_rs 0.7
  to 0.8 (released 2026-12-30). Not blocked; deferred from v0.8.0 release
  prep because a breaking bump gets its own PR. It records what the bump
  touches: the BYOC `reqwest::Client` moves from `ClientBuilder::new`'s
  second argument to `.http_client()` under vim_rs's `reqwest` feature; the
  `ureq` feature stays off (its own TLS stack, outside `banlieue-tls`); the
  error enum changes (`Transport`, `Http`, `#[non_exhaustive]`); the new
  `vc_core` crate and a `base64` 0.23 duplicate.
- `ROADMAPS.md`: row 29 names item B.

### Threat model
No ADR implemented, no boundary changed: no pass.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [x] Documentation only

## [2027-01-02 11:00] - build: stop publishing banlieue-api to crates.io (ADR-0198, supersedes ADR-0100)

**Author:** Erick Bourgeois

### Added
- `docs/adr/0198-banlieue-api-by-git-tag-not-crates-io.md`: no consumer took
  the crate from crates.io (mediatore pins it by git tag), and publishing cost
  a long-lived registry token, two CI jobs and an upload with no signature or
  provenance. Consumers take `banlieue-api` by release tag; versions up to
  0.8.0 stay on crates.io, none yanked; the token is deleted and revoked.

### Changed
- `docs/adr/0100-publish-banlieue-api-to-crates-io.md`: Superseded by
  ADR-0198.
- `.github/workflows/build.yaml`: the `publish-crate` release job and the
  `crate-package` pull request job removed; `required-checks` no longer
  needs `crate-package` (the ruleset requires only `required-checks`).
- `Makefile`: `crate-package`, `crate-published` and their variables
  removed; the stamp comment says the docs page carries a git tag.
- `crates/banlieue-api/Cargo.toml`: `publish = false`; the `documentation`,
  `keywords`, `categories` and docs.rs metadata removed. It still enables
  no k8s-openapi version feature (ADR-0100 Decision 3, kept).
- `crates/*/Cargo.toml` (27 crates): the "only banlieue-api is published"
  comment now says nothing is published (ADR-0198).
- `crates/banlieue-api/README.md`, `docs/src/developer/rust-api-crate.md`:
  the git dependency at a release tag. The page's last sentence about
  crates.io names no full version, so `make stamp-docs` leaves it alone.
- `docs/src/guides/upgrading-to-0.8.md`: 0.8.0 is the last crates.io
  version. `docs/src/concepts/architecture.md`, roadmap 12 and
  `ROADMAPS.md` row 12 say publishing stopped.
- `.claude/rules/release-prep.md`: the stamp table loses the crates.io row.
- CALM: `service-crates-io` and `rel-api-consumer-crates-io` removed, the
  Rust consumer actor and the `release-artifact-provenance` control
  rewritten, ADR-0198 listed; `make calm-validate` clean,
  `make calm-diagrams` regenerated `docs/src/architecture/system.md`.

### Threat model
Full pass; last full pass advanced to ADR-0198. Trigger questions: no new
binary, CRD, identity, namespace or external call; one credential removed;
one data flow changed (TB-6: consumers now build from a release tag, not a
registry upload). Sections changed:
- §3: A-21 (`CARGO_REGISTRY_TOKEN`) retired, the ID kept.
- §4: the Rust consumer takes the types by release tag and trusts this
  repository's tags.
- §5: the TB-6 diagram shows the tag, commit-pinned by the consumer's
  `Cargo.lock`, instead of crates.io.
- §6 TB-6: the three crate publication rows become one, "Crate source for
  Rust consumers".
- §7: hardening item 24 says to pin a tag and commit `Cargo.lock`.
- §8: the unsigned-upload and long-lived-token risks removed; new risk:
  release tags are not protected by a ruleset, so a maintainer can move one.
  Revisit when a tag ruleset protects `v*`.
§1, §2, §9 and §10: walked, nothing refers to crate publication.

### Tests
- `cargo fmt --check`, `cargo clippy --workspace --all-targets
  --all-features -D warnings` and `cargo test --workspace` pass on the
  build host (7437 passed, 0 failed). `cargo deny check`,
  `make set-version-test`, `make stamp-version-test`, `make calm-validate`,
  `actionlint` on `build.yaml` and `make check-infra-identifiers` pass.
  `cargo metadata` shows no publishable crate left.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2027-01-02 10:05] - test(pool): Spread claims run live across three hosts (ADR-0135, roadmap 17)

**Author:** Erick Bourgeois

### Added
- `crates/banlieue-provider-cloud-hypervisor/tests/e2e_pool_spread.rs`:
  `spread_claims_from_one_subject_take_one_member_per_host_first`. A pool with
  two warm members per host; one subject makes one `Spread` claim per host,
  with the pool refilled between claims so every host offers the same number
  of Ready members. Each claim must bind on a host the subject does not hold
  yet, with a `Bound` message naming the strategy and the domain; the claim
  after that must double up and its message must say the subject already
  holds one there. Claims are created as `BANLIEUE_E2E_CLAIM_AS` when set, as
  in `e2e_pool_claim.rs`, and released first in teardown (a claimed member
  outlives its pool). `make_pool` takes `maxReplicas` explicitly.

### Changed
- `Makefile`: `ch-pool-spread-e2e` help names the claim case.
- `.github/community/17-ephemeral-vm-pools.md`, `ROADMAPS.md`: the multi-host
  `Spread` run is done; the pool spread report (ADR-0182) and scale-down
  (ADR-0046 Decisions 12 and 13) were run live on 2026-12-19, which the
  roadmap still called "not yet run live". New open item for the finding
  below.

### Tests
- Three Cloud Hypervisor hosts, one Provider each (kind, controller and
  operator as local binaries on their own ServiceAccounts, the admission
  policies applied, each host provider under its operator-rendered Role and
  production's systemd sandbox): all four cases passed in 112 s; the claim
  case passed twice more. No guest, run directory or tap was left on a host.
- The same claim case with `LongestReady` failed both runs, doubling up at
  the second and third claim, so the test tells the strategies apart.
- `cargo clippy -p banlieue-provider-cloud-hypervisor --tests -- -D warnings`
  and `cargo fmt --check` clean.

### Found
- One pool in seven (six members created together, no member replaced)
  landed 3/2/1 across the three hosts; the other six were 2/2/2. ADR-0098
  records a best-effort fallback when two listings see different capacity,
  and that run began while the previous run's guests were being torn down.
  Likely, not proven; recorded as an open roadmap 17 item.

### Threat model
- No ADR implemented, no boundary touched: a test and docs only. No pass.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2027-01-02 09:00] - chore(release): v0.8.0

**Author:** Erick Bourgeois

### Changed
- `Cargo.toml`, `Cargo.lock`: workspace version 0.7.4 to 0.8.0
  (`make set-version`); `crates/banlieue-libvirt/fuzz/Cargo.lock` follows
  (`banlieue-libvirt`, `banlieue-tls`).
- `deploy/`: every banlieue image tag at `v0.8.0` (`make stamp-manifests`,
  5 lines).
- `docs/src/developer/rust-api-crate.md`: `make stamp-docs`, and the prose
  brought back in step with the tree: `banlieue-api` has required kube
  `~5.3` since #339, not `~5.2`; the minimum Rust is still 1.95.
- `examples/10-providerclass-vsphere.yaml`,
  `examples/11-providerclass-libvirt.yaml`: tags `v0.8.0`, the canary
  `v0.8.1`.
- `config/clusterctl/metadata.yaml`: a `0.8` release series (`v1beta2`).
- `docs/src/guides/upgrading-to-0.8.md` (new): 0.7.9 to 0.8.0. No CRD,
  RBAC, admission or host unit change since v0.7.9; an image bump, plus
  guest image rebuilds for the EC2 enclave report after a power cycle
  (#411) and the libvirt P-384 EK certificate (#413). Covers the Lambda
  MicroVMs graduation (#404), the Mac host fix (#406), the build Job
  memory requests and S3 part retries (#412) and zbus for
  RUSTSEC-2026-0740 (#405).
- `docs/src/guides/upgrading-to-0.7.md`: the two "After 0.7.9" sections
  moved to the 0.8 guide, leaving a pointer; `docs/mkdocs.yml` and
  `docs/src/guides/index.md` list the new guide.
- `README.md`, `docs/src/providers/index.md`,
  `docs/src/providers/lambda-microvms.md`: "first-class from the release
  after 0.7.9" now says 0.8.0.

### Dependencies (what needs updating, checked first)
- Crates: nothing within current requirements (#407 took them). jiff 1.x
  stays blocked (roadmap 29). vim_rs 0.8 is semver-breaking and waits for
  its own PR after this release.
- Fuzz lockfile, base images (`Dockerfile`, `Dockerfile.chainguard`,
  `Dockerfile.prelay`), `firestoned/github-actions` (v1.4.1) and the Cloud
  Hypervisor pin (v55.0): current. No open Dependabot PR.
- The ClusterFuzzLite base moved again after #414; left for Dependabot.
- Docs: nothing within constraints; mkdocs-material 9.8 and
  pymdown-extensions 14 need the `<13` pin lifted (deferred docs majors).

### Reviews
- **VEX review:** all 7 statements still apply. Scanned
  `ghcr.io/firestoned/banlieue:v0.7.9`, `:v0.7.9-distroless` and
  `banlieue-prelay:v0.7.9` (linux/amd64) without `--vex` (Grype 0.115.0,
  database built 2027-01-02). The default image has no finding. Each of the
  7 glibc ids (CVE-2010-4756, CVE-2018-20796, CVE-2019-1010022 to 1010025,
  CVE-2019-9192) is still reported against `libc6` 2.41-12+deb13u6 in the
  distroless variant, not fixed, and none states an exit condition. The
  absence arguments were re-checked: the released v0.7.9
  `banlieue-linux-amd64` imports none of `glob`, `regcomp`, `regexec` or
  `pthread_mutex_timedlock` (204 undefined symbols; it imports `setuid`)
  and links only libc, libm, libgcc_s and the loader; the distroless image
  has no setuid or setgid file and no `ldd`. No image has a fixed finding,
  so the gate passes. `.vex/prelay/` has no statements and
  `.vex/.affected-functions.json` maps no CVE. `make vex-validate` passes.
- **deny.toml review:** no change. `ignore` is empty; cargo-deny reports no
  `advisory-not-detected` or `unmatched-skip`. Without the one `skip`
  (`hashbrown@0.16`) the duplicate comes back, and its comment is still
  true (0.16 via kube-runtime 5.3, 0.17.2 via indexmap 2.15 under h2 and
  hyper). `cargo deny check` passes.

### Tests
- `cargo fmt --check`, `cargo clippy --workspace --all-targets
  --all-features -D warnings` and `cargo test --workspace` pass on the
  build host (7437 passed, 0 failed, 162 ignored). `make set-version-test`
  and `make stamp-version-test` pass. `make check-infra-identifiers` clean.

### Threat model
No ADR implemented, no boundary changed: no pass.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only

## [2027-01-01 21:30] - fix(libvirt): publish swtpm's ECC P-384 EK certificate as well as RSA (ADR-0045 amended)

**Author:** Erick Bourgeois

### Changed
- `crates/banlieue-provider-sdk/src/ek.rs`: `parse_ek_pems_str` keeps every
  `CERTIFICATE` block in a guest's EK report that parses as X.509, re-encoded
  from its DER, once each, at most `EK_CERTS_MAX` (2), looking at no more than
  eight blocks; more than two publishes nothing. `parse_ek_pem_str` (first
  block only) stays for the Cloud Hypervisor host's EK CA file.
- `crates/banlieue-provider-libvirt/src/guest.rs`: `EkProbe::Published` holds
  a list; `ek_probe_from_certificates` publishes it only when every
  certificate carries the domain's CN, so one foreign certificate makes the
  whole report a mismatch. The fake client applies the same gate.
- `crates/banlieue-provider-libvirt/src/reconciler/libvirtmachine.rs`: every
  published certificate is added to `tpmEndorsementCertificates`, once.
- `examples/21-cloud-config-guest-ek-certificate.yaml`: the guest exports NV
  `0x01c00002` (RSA-2048) and, when present, `0x01c00016` (ECC P-384) into
  `ek.pem`, renamed into place in one step, because the read stops once a
  certificate is recorded.
- `crates/banlieue-provider-libvirt/tests/live_ek.rs`: the seed exports both
  indices and the test requires two distinct certificates.
- ADR-0045 Decision 1 amended (the ECC index is `0x01c00016`, P-384, not
  `0x01c0000a`); ADR-0065's follow-up marked done; CALM flow
  `flow-publish-vtpm-ek-certificate` and `docs/src/architecture/flows.md`;
  roadmap 17 (A5 row and phase D note).

### Why
swtpm issues two EK certificates, but example 21 exported only the RSA index
and the reader parsed only the first PEM block, so on libvirt the list only
ever held RSA. Found in roadmap 09's phase 0 spike (2026-09-25); the fix then
sat on an unpushed branch and was redone on current main. Cloud Hypervisor
already read both host-side.

### Tests
- Unit: real `swtpm_localca` RSA and ECC P-384 fixtures (pair published in
  order, a repeat published once, three rejected, a foreign ECC certificate
  makes the report a mismatch); `build_status` publishes both once.
- Live: `live_ek.rs` against a libvirt host with swtpm 0.7.1 and a Debian 13
  guest: 1 passed (108 s), two certificates published, CN
  `<domain-name>:<domain-uuid>` on both, domain and volume removed.
  Example 21's optional ECC branch (a TPM without `0x01c00016`) is covered
  by reading, not by a live run.

### Threat model
Full pass, no boundary changes: the certificates cross the same guest to
provider boundary as before. A-6a names both indices; the substitution row
now requires every CN to match (`ek_probe_from_certificates`); the malformed
report row names `parse_ek_pems_str`, its count and block caps; the §8
guest-reported row adds that a guest may export RSA alone; §7 names example
21. Last full pass stays 2027-01-01 against ADR-0001 to ADR-0197 (no new ADR).

### Impact
- [ ] Breaking change
- [x] Requires cluster rollout (libvirt provider), and a rebuild of
  `tpmEnabled` images with the new example 21 layer; a member that recorded
  RSA alone keeps just that
- [ ] Config change only
- [ ] Documentation only
