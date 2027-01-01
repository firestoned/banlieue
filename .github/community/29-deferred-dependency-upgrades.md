# 29: Deferred dependency upgrades

> **Goal.** A semver-breaking dependency bump that release prep could not
> take, because it waits on an upstream release or needs its own change, is
> recorded here with what it waits on, so it is picked up as soon as it can
> be rather than rediscovered at the next release.
>
> **Stop condition, per item.** The bump has landed in its own PR with the
> quality gate green (`cargo fmt`, `cargo clippy -D warnings`, `cargo test`,
> `cargo deny check`), and the duplicate crate it left in `Cargo.lock`, if
> any, is gone.
>
> **Status (2027-01-01): one item, jiff 1.x, blocked upstream.**

Baseline when written: `87a28853` (2027-01-01), during v0.8.0 release prep.
Release prep (`.claude/rules/release-prep.md`) keeps semver-breaking bumps
out of the release-prep commit; this roadmap is where the ones that cannot
land right away wait.

## How an item gets here and leaves

- Release prep's what-needs-updating check lists a breaking bump
  (`cargo update --dry-run --verbose` shows `Unchanged x (available: y)`),
  and it cannot land in its own PR before the release.
- The item names what it waits on (an upstream release, a design question)
  and the check that tells us it is unblocked.
- At each release prep, re-run that check. When it passes, do the upgrade in
  its own PR, then tick the item and update `ROADMAPS.md`.

## A: jiff 0.2 to 1.x

**Blocked on:** a k8s-openapi release on jiff 1, and a kube release that
accepts that k8s-openapi.

- [ ] k8s-openapi releases a version on `jiff = "1"` (0.30 or later)
- [ ] kube releases a version that accepts it
- [ ] `jiff`, `k8s-openapi` and `kube` bumped together in one PR
- [ ] `jiff@0.2` gone from `Cargo.lock`

**Why it cannot move alone.** The workspace pins `jiff = "0.2"` (root
`Cargo.toml`) on purpose: it is the same crate k8s-openapi 0.29 uses for
`Time`. The code mixes the two freely. It wraps `jiff::Timestamp` in
`Time(...)` and passes it to functions that take
`k8s_openapi::jiff::Timestamp` (the `publish_job::job_state` functions in
the ec2, azure and lambda-microvms providers, among others), across about
150 call sites in 20 crates. Bumping only the workspace pin would make those
two different `Timestamp` types, break every place they meet, and keep the
duplicate crate.

**State on 2027-01-01.**

- k8s-openapi 0.29.0 (the latest release) depends on jiff 0.2.46. Its
  master branch has moved to `jiff = "1"` (upstream issue
  Arnavion/k8s-openapi#180, closed) but is unreleased.
- kube 5.3.0 requires `k8s-openapi = "0.29.0"`.
- jiff 1.1.1 is already in `Cargo.lock`, pulled by `env_logger` through
  `vim_rs`, so today the tree carries both.

**Check for unblocked.**

```sh
cargo search k8s-openapi --limit 1
gh api repos/kube-rs/kube/contents/Cargo.toml --jq .content | base64 -d | rg 'k8s-openapi' | tee
```

**The work, once unblocked.** Mostly mechanical: bump the three together,
then fix what jiff 1.0 renamed or removed from the surface the workspace
uses (`Timestamp`, `SignedDuration`, `strftime`, `to_zoned`, `as_second`)
and whatever the kube release changed. The vSphere `created_at_value`
format (`crates/banlieue-provider-vsphere/src/reconciler/vspheremachine.rs`)
must keep writing the same string, since a fleet already carries it; its
test pins that.
