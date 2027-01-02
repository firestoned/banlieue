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
> **Status (2027-01-02): two items. A, jiff 1.x, is blocked upstream. B,
> vim_rs 0.8, is unblocked and waits for its own PR.**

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

## B: vim_rs 0.7 to 0.8

**Not blocked.** vim_rs 0.8.0 (2026-12-30) is a breaking minor release.
It was deferred from v0.8.0 release prep because a breaking bump gets its
own PR, not because anything upstream is missing.

- [ ] `vim_rs` bumped to 0.8 in its own PR, with the `reqwest` feature
- [ ] The BYOC client still built by banlieue and handed to vim_rs
- [ ] `ureq` absent from `Cargo.lock`; `cargo tree -i ring` still empty
- [ ] The vSphere live test passes against a real vCenter, not only vcsim

**What 0.8 changes for us** (upstream migration guide
`docs/MIGRATION_0.7_TO_0.8.md` at the `v0.8.0` tag):

- **The BYOC client.** `ClientBuilder::new` takes only the server;
  `crates/banlieue-provider-vsphere/src/client/vim.rs` (`VimClientFactory::build`)
  passes banlieue's `reqwest::Client` as its second argument today, and must
  call `.http_client(client)` instead. That setter exists only with vim_rs's
  `reqwest` feature, which `default-features = false` plus `defaults` no
  longer turns on, so the workspace dependency in the root `Cargo.toml` adds
  `reqwest`. It must **not** use `default-client`, which brings
  `reqwest/default`, the reason the current setup exists (ADR-0008, ADR-0009).
- **Never the `ureq` feature.** vim_rs 0.8 and its new `vc_core` crate offer
  `ureq` as a blocking client; `vc_core`'s `ureq` enables `ureq/rustls`
  (aws-lc-rs and webpki roots in ureq 3.6), a TLS stack of its own. Every
  TLS config must come from `banlieue-tls` (post-quantum rule), and the
  vSphere provider's CA trust is banlieue's client (ADR-0008), so keep the
  feature off.
- **Errors.** `client::Error::ReqwestError` becomes `Transport`, the enum is
  `#[non_exhaustive]`, and a proxy's plain HTTP error is `Error::Http`
  instead of `ParseError`. The provider only formats errors
  (`Error::Vsphere(format!(...))`), so the compile errors should be few;
  anything that classifies a vCenter error as retryable must be checked
  against the new variants.
- **Behaviour.** HTTP redirects are no longer followed by vim_rs's own
  client, but banlieue's client keeps its policy; messages default to
  `en_US` without a locale; the `xml` feature (through `vcsim_compat`) no
  longer enables reqwest's `cookies`, because SOAP no longer needs a cookie
  store. The bindings move to the vSphere API 9.1.2.0, with new optional
  fields filled by `..Default::default()` under `defaults`.
- **New crates in `Cargo.lock`:** `vc_core` (same author), and `base64`
  0.23 beside 0.22, a new duplicate for `deny.toml` to accept or avoid.

**Check for unblocked.** Nothing to wait for; take it after v0.8.1.
