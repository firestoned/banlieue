<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0198: banlieue-api by git tag, not crates.io

- **Status:** Accepted
- **Date:** 2027-01-02
- **Deciders:** Erick Bourgeois
- **Supersedes:** [ADR-0100](0100-publish-banlieue-api-to-crates-io.md)
- **Related:** [ADR-0006](0006-release-and-supply-chain-pipeline.md) (the
  release pipeline); [ADR-0097](0097-api-ends-at-virtualmachineclaim.md)
  (the API surface the crate carries)

## Context

ADR-0100 published `banlieue-api` to crates.io from every release run, so
that a Rust consumer could depend on a version instead of a git reference.
Eleven weeks and many releases later:

- **No consumer takes it from crates.io.** The one known Rust consumer,
  mediatore, depends on it by git tag
  (`banlieue-api = { git = "https://github.com/firestoned/banlieue", tag = "v0.7.7" }`),
  and moves that tag by hand when it takes a new banlieue release. A semver
  range would not help it: the CRD groups are `v1alpha1`, and ADR-0100
  Decision 2 already told consumers to pin the exact version.
- **Publishing costs a credential and a job.** `CARGO_REGISTRY_TOKEN` (threat
  model A-21) is a long-lived secret whose holder can publish any version
  that every range-resolving consumer would take; ADR-0100 Decision 6's move
  to Trusted Publishing never happened. The upload carries no Sigstore
  signature or SLSA provenance, unlike every other release artifact (§8).
  Every pull request also pays for `crate-package`, an isolated build of the
  crate against crates.io dependencies, and every release for
  `publish-crate`.
- **A version on crates.io can never be reused.** When v0.8.0 had to be
  followed by a release carrying more work, the crate was the one artifact
  that could not be withdrawn and rebuilt under the same number.

What crates.io gives that a git tag does not is a version range Cargo
resolves on its own, docs on docs.rs, a download of the crate alone rather
than a clone of the repository, and the one hard limit: a crate published to
crates.io cannot depend on a git dependency. None of these is needed by a
consumer banlieue has, and the last only matters once someone wants to
publish a crate built on banlieue's types.

## Decision

1. **`banlieue-api` is not published.** Its manifest says `publish = false`,
   like every other crate in the workspace. The `publish-crate` release job
   and the `crate-package` pull request job are removed, with the Makefile's
   `crate-package` and `crate-published` targets.
2. **Rust consumers take the crate by release tag:**
   `banlieue-api = { git = "https://github.com/firestoned/banlieue", tag = "vX.Y.Z" }`.
   The tag holds exactly the types behind that release's CRDs, as the
   published version did. `docs/src/developer/rust-api-crate.md` shows this
   form, and the release docs build stamps the tag into it
   (`make stamp-docs`).
3. **ADR-0100 Decision 3 stays:** the crate enables no Kubernetes version
   feature, because k8s-openapi requires that of any library, whether it is
   taken from crates.io or from git.
4. **What is on crates.io stays.** Versions up to 0.8.0 are immutable and
   remain available; none is yanked, since each still matches its release.
   No later version is uploaded.
5. **The token goes.** The `CARGO_REGISTRY_TOKEN` repository secret is
   deleted and the token revoked on crates.io, so the ownership of the name
   no longer rests on a secret in CI.

## Consequences

- One fewer long-lived secret in CI, one fewer release job and one fewer
  pull request job. Threat model asset A-21, the crate publication rows on
  TB-6 and the two crate entries in §8 go.
- A consumer moves its tag by hand for each release, as mediatore already
  does, and its build clones the banlieue repository to build one crate.
- Nothing checks any more that the crate builds alone against crates.io
  dependencies. A consumer taking it by git builds it against its own
  lockfile, so a break of that kind shows up there, not here.
- Reversing this later means a new version on crates.io above 0.8.0 and
  the token or Trusted Publishing again; nothing here prevents it.
- A crate someone wants to publish on top of banlieue's types cannot do so
  until `banlieue-api` is published again. Revisit when that happens.
