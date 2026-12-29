# Release Prep: Dependency Updates, Version Bumps, VEX Statements and `deny.toml` Exceptions

> **When Erick says "prep a release", the version moves only for a minor or
> major release (CI stamps patch releases from the tag), and every curated VEX statement and every
> `deny.toml` exception is re-reviewed, and any that no longer earns its
> place is removed in the release-prep commit.** A suppression is a claim about one moment: the base
> image moves, Debian ships fixes, a crate drops out of `Cargo.lock`. A
> statement that outlives its reason hides nothing today, but it will hide
> the next finding that happens to share its id.
>
> **Release prep starts by finding out what needs updating, before any edit.**
> Crates, the fuzz lockfile, base image digests, actions and docs tooling are
> listed with what is current and what is available, Erick picks, and what he
> picks lands before the reviews below, which must see the final lockfile and
> images.

## First: what needs updating

Run every check in the table, change nothing yet, and hand Erick one table
(what, current, available, compatible or breaking, recommendation). Do this
even when Erick has already run `cargo update`: it shows what is left, such as
a semver-breaking bump or the fuzz lockfile, which the root `cargo update`
never touches.

| Surface | Check (read-only) |
|---|---|
| Crates, within current requirements | `cargo update --dry-run --verbose`: `Updating` lines are what a plain `cargo update` would take; `Unchanged x (available: y)` lines are semver-breaking bumps |
| Crates, requirements in `Cargo.toml` | `cargo upgrade --dry-run --incompatible --verbose` (cargo-edit): the requirement each breaking bump needs, per manifest |
| Fuzz lockfile | `cargo update --dry-run --verbose --manifest-path crates/banlieue-libvirt/fuzz/Cargo.toml` |
| Base images | each `pinned-base` digest in `Dockerfile`, `Dockerfile.chainguard` and `Dockerfile.prelay` against `crane digest <image>:<tag>` |
| Actions | `gh pr list --author app/dependabot \| tee` for the open bumps; the `firestoned/github-actions` SHA in `.github/workflows/` against `gh release list -R firestoned/github-actions --limit 1 \| tee` |
| Docs tooling | the open Dependabot `pip` PRs for `docs/`, or `poetry show --outdated` in `docs/` |
| Pinned upstreams | `VMM_VERSION` in `crates/banlieue-host/src/pins.rs` against `gh release view -R cloud-hypervisor/cloud-hypervisor --json tagName \| tee` |

What goes where once Erick has picked:

- **Within-requirement crate updates, the fuzz lockfile, base image digests
  and open Dependabot PRs** land before the release-prep commit, in it or in
  a dependencies PR merged first (as #387 did). Then the full quality gate
  runs again on the build host (`cargo fmt`, `cargo clippy`, `cargo test`).
- **A semver-breaking bump** (a new major, or a new `0.x` minor) gets its own
  PR with its own tests, never folded into the release-prep commit. If it
  waits for a later release, the CHANGELOG entry says so.
- **A VMM or firmware pin** changes what every guest runs on: report it, do
  not bump it as part of release prep.
- **`rust-version`** moves only when a dependency or a feature needs it.

The VEX and `deny.toml` reviews below come after this, because the scan and
`cargo deny` must see the lockfile and base images that will ship.

## Version bumps: minor and major only

**The workspace version in `Cargo.toml` moves only when a release changes the
minor or major version.** A patch release (v0.7.4 to v0.7.5) is a tag alone:
the release job stamps the tag's version into everything it ships, so the
release-prep commit leaves every version string alone.

What the release job stamps from the tag (`.github/workflows/build.yaml`,
`docs.yaml`):

| What ships | Stamped by |
|---|---|
| Every binary and image (`banlieue --version`, `CARGO_PKG_VERSION` defaults such as the operator's image tag) | `make set-version` in each job that compiles |
| `install.yaml`, `crds.yaml` and the clusterctl files | `--version $(RELEASE_TAG)`, rendered by a CLI built after `make set-version` |
| `banlieue-api` on crates.io | `make set-version` in `publish-crate` |
| `deploy-manifests.tar.gz` (image tags under `deploy/`) | `make stamp-manifests` |
| The docs site's pinned crate version (`docs/src/developer/rust-api-crate.md`) | `make stamp-docs` |

`make stamp-version-test` and `make set-version-test` prove the stamps in CI.

So, when Erick says "prep a release", first decide which kind it is against
the latest tag (`git tag --sort=-v:refname | head -1`):

- **Patch** (same major and minor as the latest tag): no edit to
  `Cargo.toml`, `Cargo.lock`, the fuzz lockfile, `deploy/`, `examples/` or
  the version in `docs/src/developer/rust-api-crate.md`. They stay at
  `X.Y.0` (or wherever the last minor left them) on purpose. Do the
  CHANGELOG, the upgrading guide section and the reviews below.
- **Minor or major**: bump to `X.Y.0` in the release-prep commit:
  - `make set-version VERSION=X.Y.0` (Cargo.toml and Cargo.lock), then
    refresh `crates/banlieue-libvirt/fuzz/Cargo.lock`;
  - `make stamp-manifests VERSION=X.Y.0` for the `deploy/` image tags;
  - `make stamp-docs VERSION=X.Y.0`, then re-read that page's prose (kube
    and Rust minimums) against the new release;
  - `examples/` ProviderClass tags (the canary example names the next
    patch, `X.Y.1`);
  - a `releaseSeries` entry for `X.Y` in `config/clusterctl/metadata.yaml`;
  - a new `docs/src/guides/upgrading-to-X.Y.md`.

`stamp-docs` replaces the workspace version, so it fails if that page has
drifted from `Cargo.toml`; bring the page back in step rather than editing
the target.

## Why the VEX and `deny.toml` review

`.vex/*.json` statements are merged, attested to every image digest and fed
to Grype as `--vex`, so whatever they say is published as banlieue's
position. Several are written with an exit condition in them
(`CVE-2026-27171.json`: "drop this statement once the base image ships zlib
1.3.2+"), and nothing else in the pipeline checks whether that condition has
come true. Release prep is the one recurring moment that looks at the whole
supply-chain surface, so the review lives there.

## Scope

- `.vex/*.json`: statements for `pkg:oci/banlieue`.
- `.vex/prelay/*.json`: statements for `pkg:oci/banlieue-prelay`.
- `.vex/.affected-functions.json`: the CVE to entry-point map the
  `auto-vex-reachability` tool reads. Not a VEX document, but its entries go
  stale the same way.
- `deny.toml`: `[advisories] ignore` and `[bans] skip` / `skip-tree`. The
  crates in `[bans] deny` are policy (the `ring` ban), not exceptions, and
  stay.

## The review, per statement

Answer each question in order. The first one that says "remove" settles it.

1. **Is the finding still reported?** Scan the most recent published image
   (the release candidate, or the previous release if there is no candidate)
   **without** `--vex`, after `grype db update`:

   ```sh
   grype ghcr.io/firestoned/banlieue:<tag> -o json > /tmp/grype-novex.json
   jq -r '.matches[].vulnerability.id' /tmp/grype-novex.json | sort -u
   ```

   Do the same for the pre-lay image against `.vex/prelay/`. A statement
   whose id no longer appears suppresses nothing: **remove it.** Never build
   or push an image for this; scan one that already exists.

2. **Has its own exit condition come true?** Read the `impact_statement`.
   If it names a fixed version, a base-image change, or "drop once ...",
   check that condition against the image's package list (`grype` /
   `syft` output) and the upstream tracker (Debian security tracker for
   distro packages, the GHSA / RUSTSEC page for crates). If it has come
   true, **remove it.**

3. **Is the justification still true of the tree?** A statement that argues
   from absence ("no `libz-sys` or `openssl-sys` in `Cargo.lock`", "the
   binary does not link symbol X") is re-checked now:
   `cargo tree --workspace --target all -i <crate>`,
   `nm -D --undefined-only <release binary>`. If it has become false, the
   statement is **wrong**, not stale: remove it and treat the finding as
   real (fix it, or stop the release and ask Erick). Never re-word a
   justification to keep a suppression alive.

4. **Could it be derived instead of asserted?** If the argument is "this
   symbol is not linked", move the CVE into `.affected-functions.json` and
   delete the hand-written statement (per `.vex/README.md`), so the claim
   is re-checked against every build.

5. **Otherwise keep it**, unchanged. Do not bump its `timestamp` or
   `version` just because it was reviewed: those fields date the claim, not
   the review.

For `.affected-functions.json`, apply question 1 to each key: an entry whose
CVE no longer appears in the scan is removed.

## The review, per `deny.toml` exception

Same idea, checked with cargo-deny instead of Grype:

1. **Does cargo-deny still need it?** Run `cargo deny check advisories bans`
   and read the warnings first: `advisory-not-detected` names an `ignore`
   entry that matches nothing in `Cargo.lock`, and `unmatched-skip` names a
   `skip` entry no duplicate needs. Each of those is **removed**.
2. **Is the advisory fixed upstream?** For an `ignore` entry that still
   matches, check the RUSTSEC / GHSA page and the crate's releases. If a
   fixed version exists, take it (`cargo update -p <crate>`, or bump the
   crate that pins it), then remove the entry. If the bump is not possible
   in this release, keep the entry and say why in its comment.
3. **Is the duplicate still accepted?** For a `skip` entry, remove it and
   rerun `cargo deny check bans`. If the duplicate warning does not come
   back, leave it out. If it does, keep the entry with its comment updated
   to the chain that pulls in each version today.
4. **Keep each comment true.** The comment above `ignore` and each `skip`
   entry's comment describe the current tree; fix any that name a crate or
   version that has moved.

## After the review

- `make vex-validate` passes. If the review removes every `.vex/*.json`,
  keep `.vex/.gitkeep`: CI then emits a valid empty OpenVEX document, but
  `vex-validate` has nothing to merge, so say so in the CHANGELOG instead.
- `cargo deny check` passes.
- The release-prep entry in `.claude/CHANGELOG.md` has a **VEX review**
  line listing each statement removed and why, or "VEX review: all N
  statements still apply" naming the scan's image tag, and a **deny.toml
  review** line in the same form. "No change" is a
  valid outcome, but it is recorded, not skipped.
- If a removal changes a claim in `docs/src/security/threat-model.md` or
  `SECURITY.md`, update that text in the same commit.

## Checklist

- [ ] What needs updating checked first (crates, fuzz lockfile, base images, actions, docs, VMM pin) and the table handed to Erick before any edit
- [ ] Picked updates landed and the quality gate rerun; breaking bumps in their own PR
- [ ] Patch or minor/major decided against the latest tag; version strings bumped to `X.Y.0` only for minor/major
- [ ] `grype db update`, then both images scanned without `--vex`
- [ ] Every `.vex/*.json` and `.vex/prelay/*.json` walked through questions 1 to 4
- [ ] Every `.vex/.affected-functions.json` key checked against the scan
- [ ] Stale statements removed; any statement found to be wrong escalated, not re-worded
- [ ] `make vex-validate` passes
- [ ] Every `deny.toml` `ignore`, `skip` and `skip-tree` entry walked through its four questions; `cargo deny check` passes
- [ ] Release-prep CHANGELOG entry carries the VEX and `deny.toml` review outcomes
