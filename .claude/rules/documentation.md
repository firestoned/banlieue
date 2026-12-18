# Documentation Standards

## Before Marking Any Task Complete

ALWAYS ask: "Does documentation need to be updated?"

Applies to: code changes, CRD changes, API changes, configuration changes, architecture changes.

---

## Roadmap Document Naming (hard rule)

Roadmap docs live in `.github/community/`, indexed by `ROADMAPS.md` at the
repo root. Their filenames obey three rules, with no exceptions:

1. **Lowercase, hyphens only.** `14-live-migration.md` — never
   `14-LIVE-MIGRATION.md`, never `14_live_migration.md`. Same rule as
   `docs/adr/NNNN-title.md`. `README.md` in that directory is the sole
   uppercase name.
2. **Zero-padded two-digit prefix, contiguous from `00`.** No gaps, no decade
   grouping — `00` through `NN` in one run. A number is a position in the
   reading order, not a category.
3. **Renumbering is a whole-repo edit.** Inserting or retiring a roadmap
   renumbers the run after it, so the same commit must also fix:
   - `ROADMAPS.md` rows (label **and** link target) and
     `.github/community/README.md` (reading-order table, first column
     included, plus the phase-dependency graph);
   - the numbered `# NN: Title` H1 inside any doc that carries one;
   - cross-links between roadmap docs;
   - every `roadmap NN` prose reference — these reach well outside the docs,
     into `docs/adr/`, `docs/src/`, `examples/`, `Cargo.toml` and Rust doc
     comments. A doc comment under `crates/banlieue-api/src/` also lands in
     `deploy/crds/*.yaml`, so run the `regen-crds` skill afterwards.

Refer to a roadmap in prose by its padded number — "roadmap 07", not
"roadmap 7" — so the reference greps against the filename.

Verify with one command; it should return nothing outside the range:

```sh
rg -ioN 'roadmaps? \[?[0-9]{2}' --glob '!target/**' . | sort -u
ls .github/community/ | rg -v '^README\.md$'   # must be 00..NN, all lowercase
```

Past entries in `.claude/CHANGELOG.md` and its archives in
`.claude/changelog/` keep the numbers that were true when
they were written — they are a historical record, not an index. A renumbering
commit records the old → new mapping there instead.

## User-facing docs do not cite ADRs (hard rule)

User-facing pages (`README.md`, everything under `docs/src/` except the
threat model and the generated pages) are read by operators and users, not by
the people who made the decisions. They say **what is true and how to use
it**; the *why* lives in the ADR.

- **Never write `ADR-NNNN`** (or `ADR NNNN`, `ADR-NNNN Decision 4`, "per the
  ADR") in a user-facing page. Drop a bare parenthetical citation, and
  rewrite prose that leans on an ADR as a noun to name the thing itself
  ("first-boot sealing", not "ADR-0088's sealing").
- Where the record genuinely gives the reader more depth, link it as
  `(more details [here](URL))`, at most once per feature per page. The ADRs
  are not part of the mkdocs site, so the URL is always absolute:
  `https://github.com/firestoned/banlieue/blob/main/docs/adr/NNNN-slug.md`.
- A "Read next" list of ADRs becomes one line: `Why it is built this way:
  the [decision records](https://github.com/firestoned/banlieue/tree/main/docs/adr/).`
- **Exempt:** `docs/adr/`, `docs/src/security/threat-model.md` (whose
  controls and risks cite decisions by design), `.github/community/`
  roadmaps, `ROADMAPS.md`, `.claude/CHANGELOG.md`, `docs/src/changelog.md`,
  CALM, the generated `docs/src/architecture/{flows,system}.md` and
  `docs/src/reference/api.md`, and verbatim log, error or condition text the
  software emits.

Check with:

```sh
rg -n 'ADR[- ]?[0-9]{3,4}' README.md docs/src \
  -g '!**/security/threat-model.md' -g '!**/reference/api.md' -g '!**/changelog.md' \
  -g '!**/architecture/flows.md' -g '!**/architecture/system.md'
```

## Documentation Update Workflow

1. **Analyze the change**: user-facing impact? architectural implications? new APIs/config?
2. **Update in this order:**
   - `.claude/CHANGELOG.md` (see `update-changelog` skill — `**Author:**` is MANDATORY)
   - `docs/src/` — affected user guides, quickstart, config references, troubleshooting
   - `examples/*.yaml` — update to match new schema/behavior
   - Architecture diagrams (Mermaid in `docs/src/architecture/`) if structure changed
   - API docs if CRDs changed: run `regen-api-docs` skill (LAST)
   - `README.md` if getting-started or features changed
3. **Verify:** read docs as a new user, validate all YAML examples, run `build-docs` skill

---

## What to Update by Change Type

**Controller/reconciler changes** (`src/reconcilers/`):
- Update reconciliation flow diagrams
- Document new behaviors in user guides
- Update troubleshooting guides

**CRD changes** (`src/crd.rs`):
- Run `regen-crds` skill → update `examples/` → run `regen-api-docs` skill (LAST)
- Update ALL examples that use the changed CRD
- Update quickstart guides and configuration reference

**Core logic changes** (`src/bind9.rs`, etc.):
- Update architecture docs
- Add examples for new public functions
- Update troubleshooting guides

**New features:**
- Add to `docs/src/features/`, update `README.md`, add examples, add troubleshooting

**Bug fixes:**
- Update troubleshooting guides with the fix

---

## Documentation Examples Must Reference CRDs

ALWAYS verify field names against `deploy/crds/*.crd.yaml` or `src/crd.rs` before writing examples. NEVER guess field names.

```yaml
# ❌ WRONG - guessed field name
spec:
  config:
    recursion: true

# ✅ CORRECT - verified against CRD
spec:
  global:
    recursion: true
```

If CRDs change: search all docs for examples using the changed CRD:
```bash
grep -r "kind: <CRDName>" docs/src/
```

---

## Building Documentation

**ALWAYS use `make docs`, never `mdbook build` directly.**

> Run the `build-docs` skill.

---

## Changelog Requirements

Every entry in `.claude/CHANGELOG.md` MUST have `**Author:**` — no exceptions.

**The log rolls over every 50 entries.** Run `make changelog-rollover` before
adding an entry: at 50 entries it moves `.claude/CHANGELOG.md`, unchanged, to
`.claude/changelog/<YYYY-MM-DD>.md` (the day of the rollover, `-2` and up on a
second rollover that day) and starts a new log that links to it. Below 50 it
does nothing. Archives are never edited, merged or deleted afterwards; search
the whole history with `rg <pattern> .claude/CHANGELOG.md .claude/changelog/`.

Format:
```markdown
## [YYYY-MM-DD HH:MM] - Brief Title

**Author:** <Name of requester or approver>

### Changed
- `path/to/file.rs`: Description of the change

### Why
Brief explanation.

### Impact
- [ ] Breaking change
- [ ] Requires cluster rollout
- [ ] Config change only
- [ ] Documentation only
```

---

## Code Comments

All public functions and types MUST have rustdoc comments:

```rust
/// Reconciles the BindZone custom resource.
///
/// # Arguments
/// * `zone` - The BindZone CR to reconcile
/// * `ctx` - Controller context with client and state
///
/// # Errors
/// Returns `ReconcileError` if DNS zone update fails or API is unreachable.
pub async fn reconcile(zone: Arc<BindZone>, ctx: Arc<Context>) -> Result<Action, ReconcileError> {
```

---

## Validation Checklist

- [ ] `.claude/CHANGELOG.md` updated with `**Author:**`
- [ ] All affected `docs/src/` pages updated
- [ ] All YAML examples validate: `kubectl apply --dry-run=client -f examples/`
- [ ] API docs regenerated if CRDs changed
- [ ] Architecture diagrams updated if structure changed
- [ ] `make docs` succeeds
