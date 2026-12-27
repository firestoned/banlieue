# OpenWolf

This project uses OpenWolf for context management. The always-on rules live in `.claude/rules/openwolf.md`; the hooks handle bookkeeping (anatomy index, memory log, read tracking) automatically.

For the full operating protocol (session handoff, memory discipline, bug logging), load the `openwolf` skill, or read `.wolf/OPENWOLF.md`. Regenerate the session handoff with `/handoff`.


@.claude/SKILL.md

# Project Instructions for Claude Code

> banlieue — a Kubernetes-native abstract virtualization API.
> Users create `VirtualMachine` CRs; banlieue's controllers schedule them onto a backend (vSphere, Proxmox, libvirt) via provider-specific infrastructure CRDs that satisfy the **CAPI v1beta2 InfraMachine contract**.
> Communication between main controller and providers is **CRD-only** — no gRPC, no REST.

**Source of truth:** `crates/banlieue-api` is the authoritative type system. CRD YAMLs in `deploy/crds/` (once generated) are produced from it via the `crdgen` binary.

## 🏛️ GOVERNING METHODOLOGY: Architecture Driven Development (ADD)

**banlieue is built ADR-first. Architecture is decided, recorded, and visualized BEFORE code.** For any architecturally significant change, follow this order — full details in `rules/architecture-driven-development.md`:

```
ADR  →  CALM  →  TDD  →  implement  →  docs  →  threat model
```

1. **ADR** — record the decision in `docs/adr/NNNN-title.md`: metadata
   bullets (`- **Status:**`, `- **Date:**`, …) then Context / Decision /
   Consequences.
2. **CALM** — model it in `docs/architecture/calm/architecture.json`; `make calm-validate` + `make calm-diagrams`.
3. **TDD** — only then write failing tests, then the minimum implementation.
4. **Threat model**: after implementing, make a **full pass** over `docs/src/security/threat-model.md` and bump its `Last full pass` header line (date + ADR range), never adding a narrative to the header. See `rules/threat-modeling.md`. **An ADR is not implemented until this pass is done.**

ADRs, CALM diagrams, and the threat model are **first-class deliverables, equal to code and tests.** Applies to new CRDs/controllers/providers/binaries, contract changes, deploy/GitOps topology, and any decision worth a "why A over B." Trivial changes (typos, isolated bugfixes) are TDD-only — but **when unsure whether a change is architectural, write the ADR.**

## 🚨 NEVER commit real infrastructure identifiers

This is a **public OSS repo**. Never write a real hostname, IP, username, or
account identifier from the maintainer's environment into any tracked file —
code, tests, docs, ADRs, examples, scripts, comments, changelog. A later commit
removing it does not un-publish it.

Use placeholders: **`bar.foo.io`** style names, RFC 5737 IPs (`192.0.2.x`,
`198.51.100.x`, `203.0.113.x`). Take real values from the environment at runtime
instead. Full rule + placeholder table: `rules/no-real-infrastructure.md`.

---

**CRITICAL Coding Patterns** (full details in `rules/`):
- **No real infra identifiers**: public repo — `rules/no-real-infrastructure.md`
- **ADD**: ADR → CALM → TDD, in that order — `rules/architecture-driven-development.md`
- **Threat model**: full pass after implementing ANY ADR — `rules/threat-modeling.md`
- **Post-quantum crypto**: aws-lc-rs only, `X25519MLKEM768` on every link, ML-DSA where banlieue verifies, P-384 floor otherwise: `rules/post-quantum-crypto.md` (roadmap 26)
- **Canada only**: every VM our work creates (tests, scripts, Providers) is in a Canadian region, never the US; if Canada cannot do it, stop and ask: `rules/canada-only-regions.md`
- **Release prep**: "prep a release" first lists what needs updating (crates, fuzz lockfile, base image digests, actions, docs, VMM pin) for Erick to pick, before any edit; it bumps `Cargo.toml` (to `X.Y.0`) only for a minor or major release, since CI stamps a patch tag's version into binaries, manifests and docs; it also re-reviews every `.vex/` statement and `deny.toml` exception, and removes the ones that no longer apply: `rules/release-prep.md`
- **TDD**: Write tests FIRST — `rules/testing.md` + `tdd-workflow` skill
- **After ANY Rust change**: run `cargo-quality` skill (NON-NEGOTIABLE)
- **Early returns / magic numbers / style**: `rules/rust-style.md`
- **Event-Driven controllers**: use watch API, never polling (kube-runtime `Controller::new(...)`)

---

## 🚨 CRITICAL: CRD Schema is Code-First

`crates/banlieue-api/src/banlieue/` and `crates/banlieue-api/src/infrastructure/` are the source of truth for all CRD shapes. **Never hand-edit generated CRD YAMLs.**

Regenerate after any type change with the `regen-crds` skill:

```sh
cargo run -p banlieue-api --bin crdgen --features crdgen
```

Schema mismatches between Rust types and deployed CRDs cause silent failures — patches succeed (HTTP 200) but fields don't persist.

**When to check:** reconciliation loops, "field not appearing in kubectl output", after edits to any file under `crates/banlieue-api/src/`, when status patches don't persist.

---

## 🚨 The Non-Negotiables

These are locked. If a tradeoff seems to argue against one, find a different tradeoff — don't relax the principle. (Rationale is in the maintainer's private roadmap, kept outside this repo.)

1. **No RPC between main controller and providers.** CRDs + K8s API only. If you want HTTP/gRPC, you're solving the wrong problem.
2. **Provider infra CRDs satisfy CAPI v1beta2 InfraMachine contract.** This is what makes them reusable as CAPI infra providers and gives a battle-tested status model.
3. **`VirtualMachine` is independent of CAPI.** It is NOT `clusterv1.Machine`. It can coexist with CAPI but does not depend on it.
4. **Explicit over implicit.** Capabilities, image sources, credentials — declared. Auto-discovery is a status-time concern, not spec-time.
5. **Idempotent reconciliation.** Patch status, never replace. Use server-side apply for owned objects.
6. **Status mirrors infra.** A `VirtualMachine` is `provisioned=true` only when its infra ref says so.

---

## 🚨 CRITICAL: Always Review Official Documentation

When unsure of a decision, ALWAYS read official docs (kube-rs, k8s API, CAPI contract, provider SDKs) before implementing. Never take shortcuts based on assumptions. Research first, implement second.

---

## 🔍 MANDATORY: Use ripgrep

ALWAYS use `rg` for code search. NEVER use `grep`, `find`, or `lsof`.

- Rust files: `rg -trs "pattern" . -g '!target/'`

---

## 🚫 Cluster Operations Restrictions

**Allowed kubectl:** `get`, `describe`, `logs`, `annotate` (read-only + annotations only)

**FORBIDDEN:** `kubectl apply`, `kubectl patch`, `kubectl rollout restart`, `kubectl delete pods` (unless explicitly requested).

**NEVER build or push container images.** The user manages all image operations.

After code changes: run `cargo fmt`, `cargo clippy`, `cargo test`, then inform the user changes are ready to build and deploy.

---

## 🚨 Roadmaps live in `.github/community/`, indexed by `ROADMAPS.md`

Reversal of an earlier policy (roadmaps used to live outside the repo,
in a private directory) — **roadmaps are now checked in.** `ROADMAPS.md`
at the repo root is the high-level index: one row per roadmap/phase, with
a completion status (✅ done / 🔶 in progress / ⛔ not started / 📄
reference doc) and a link to the detail doc. The detail docs themselves
live in `.github/community/`, following the existing numeric-prefix style
(`NN-title.md`, `NN-phase-N{letter}-name.md`) — **lowercase with hyphens**,
matching `docs/adr/NNNN-title.md`. (`README.md` in that directory keeps its
conventional uppercase name.)

Numbers are **contiguous from `00`, two digits, no gaps and no decade
grouping** — the prefix is a position in the reading order, not a category.
Inserting or retiring a roadmap renumbers the run and fixes every reference in
the same commit, including `roadmap NN` prose in ADRs, `docs/src/`, examples
and Rust doc comments (which regenerate into `deploy/crds/`). Full rule:
`rules/documentation.md` → *Roadmap Document Naming*.

Update `ROADMAPS.md`'s status row in the same PR/commit that changes a
roadmap item's state — it's a status board, not a description of intent.
Task-level detail stays inside the individual roadmap doc; `ROADMAPS.md`
only tracks phase-level state.

ADRs are different — those *do* belong in the repo, at `docs/adr/NNNN-title.md` (lowercase-hyphen).

---

## 🔧 GitHub Workflows & CI/CD

See `rules/github-workflows.md` for full standards. Key rules:

- All workflows MUST delegate logic to Makefile targets (no inline bash scripts)
- New workflows MUST support `workflow_call` for reusability
- Prefer composite actions / reusable workflows over duplicated YAML

---

## 📝 Documentation Requirements

See `rules/documentation.md` for full workflow.

- Ask "Does documentation need to be updated?" before marking ANY task complete
- Update `.claude/CHANGELOG.md` with `**Author:**` on EVERY code change (MANDATORY — no exceptions)
- For ADRs: create `/docs/adr/NNNN-title.md` with metadata bullets
  (`- **Status:**`, `- **Date:**`) then Context / Decision / Consequences

---

## 🦀 Rust Workflow

Full style guide: `rules/rust-style.md`. Full testing standards: `rules/testing.md`.

This is a **Cargo workspace** (`crates/banlieue-api`, future `banlieue-controller`, `banlieue-provider-sdk`, `banlieue-provider-{vsphere,proxmox,libvirt}`). Use `-p <crate>` to scope commands. The workspace pins shared deps in the root `Cargo.toml` `[workspace.dependencies]` table — prefer `<dep>.workspace = true` in member crates over re-pinning versions.

**After ANY `.rs` change:** run `cargo-quality` skill (`cargo fmt` + `cargo clippy` + `cargo test`). Task is NOT complete until all three pass.

### TDD (mandatory)

Write failing tests FIRST, then implement minimum code to pass. See `tdd-workflow` skill.

Test file pattern: `src/foo.rs` → `#[cfg(test)] mod foo_tests;` at bottom → `src/foo_tests.rs` (separate file, not embedded `#[cfg(test)] mod tests`).

### Dependency Management

Before adding deps: verify actively maintained (commits in last 6 months), prefer well-known crates, pin in `[workspace.dependencies]` if used by more than one crate, document reason in CHANGELOG.

---

## ☸️ Kubernetes Operator Patterns

### CRD Development — Rust as Source of Truth

`crates/banlieue-api/src/banlieue/` and `crates/banlieue-api/src/infrastructure/` are the source of truth. Generated YAML lives in `deploy/crds/` and is never edited directly.

> CRD changes: `regen-crds` skill → update `examples/` → `validate-examples` skill → `regen-api-docs` skill (LAST).

Adding a new CRD: follow `add-new-crd` skill.

### CRD Documentation Examples

ALWAYS read `deploy/crds/*.yaml` or the Rust source under `crates/banlieue-api/src/` before writing any YAML examples. Never guess field names.

### Controllers: Event-Driven (Watch, Not Poll)

Use `Controller::new()` from kube-runtime. Never poll in a loop.

```rust
// ✅ CORRECT
Controller::new(api, Config::default())
    .run(reconcile, error_policy, context)
    .for_each(|_| futures::future::ready(()))
    .await;
```

**Best practices:** set `ownerReferences`, use finalizers, exponential backoff, log reconciliation start/end, server-side apply for owned objects.

### Status Conditions

```rust
Condition {
    type_: "Ready".to_string(),
    status: "True".to_string(),
    reason: "ReconcileSucceeded".to_string(),
    message: "VirtualMachine provisioned".to_string(),
    last_transition_time: Some(Time(Utc::now())),
    observed_generation: Some(vm.metadata.generation.unwrap_or(0)),
}
```

`VirtualMachine` status MUST be derived from the infrastructure ref's status — never set `provisioned=true` independently.

---

## 🧪 Testing

See `rules/testing.md` for full standards.

- Every public function MUST have unit tests
- Tests in separate `_tests.rs` files (never embedded in source)
- Integration / e2e tests in `e2e/` (Phase 4)
- Run: `cargo-quality` skill. Specific module: `cargo test -p banlieue-api --lib <module>`. Verbose: `cargo test -- --nocapture`

---

## 📁 Target File Organization

```
banlieue/
├── Cargo.toml                       # workspace
├── crates/
│   ├── banlieue-api/                # ✅ Phase 0
│   │   └── src/
│   │       ├── lib.rs
│   │       ├── common.rs
│   │       ├── banlieue/            # banlieue.io/v1alpha1
│   │       └── infrastructure/      # infrastructure.banlieue.io/v1alpha1
│   ├── banlieue-controller/         # Phase 1A
│   ├── banlieue-provider-sdk/       # Phase 1A
│   └── banlieue-provider-{vsphere,proxmox,libvirt}/  # 1B / 1C / 1D
├── deploy/
│   ├── crds/                        # generated via crdgen
│   ├── kustomize/
│   └── helm/                        # Phase 4
├── docs/
│   ├── adr/                         # ADRs (lowercase-hyphen, NNNN-title.md)
│   ├── design/                      # contract docs
│   └── user/                        # Phase 4
├── examples/
└── e2e/                             # Phase 4
```

Phase plans / roadmap docs live in `.github/community/`, indexed by `ROADMAPS.md` at the repo root.

---

## 🚫 Things to Avoid

- `unwrap()` in production — use `?` or explicit error handling
- Hardcoded namespaces — make them configurable
- `sleep()` for synchronization — use k8s watch/informers
- Ignoring errors in finalizers — blocks resource deletion
- State outside Kubernetes — controllers must be stateless
- Inventing CRD fields on the fly — edit `banlieue-api` first, then regenerate

---

## 💡 Helpful Commands

```bash
# Workspace-wide checks
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all

# Generate CRDs from Rust types
cargo run -p banlieue-api --bin crdgen --features crdgen > /tmp/banlieue-crds.yaml

# Validate examples and generated CRDs
kubectl apply --dry-run=client -f /tmp/banlieue-crds.yaml
kubectl apply --dry-run=client -f examples/
```

Skills: `regen-crds`, `regen-api-docs`, `validate-examples`, `cargo-quality`, `verify-crd-sync`, `tdd-workflow`, `pre-commit-checklist`, `update-changelog`, `update-docs`, `add-new-crd`.

---

## 📋 PR/Commit Checklist

**Run `pre-commit-checklist` skill before EVERY commit. A task is NOT complete until it passes.**

**Every commit is signed off AND signed: `git commit -s -S`.** No exceptions —
this includes amends (`git commit --amend -s -S`), squashes, and rebases
(`git rebase --signoff` with `commit.gpgsign=true`). Any commit command written
for the user must show both flags. CI verifies signatures
(`firestoned/github-actions/security/verify-signed-commits`).

**Never add an AI co-author.** No `Co-Authored-By: Claude …` trailer and no
"Generated with Claude Code" line in commits or PR descriptions.

Documentation is NOT optional — it is a critical requirement equal in importance to the code.

---

## 🔗 Project References

- [kube-rs documentation](https://kube.rs/)
- [Kubernetes API conventions](https://github.com/kubernetes/community/blob/master/contributors/devel/sig-architecture/api-conventions.md)
- [Cluster API v1beta2 contracts](https://cluster-api.sigs.k8s.io/developer/providers/contracts/)
- [Operator pattern](https://kubernetes.io/docs/concepts/extend-kubernetes/operator/)
- Phase plans: [`ROADMAPS.md`](../ROADMAPS.md) at the repo root, detail docs in [`.github/community/`](../.github/community/)
