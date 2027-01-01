<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0186: What makes a provider class first-class instead of alpha

- **Status:** Accepted
- **Date:** 2026-12-09
- **Deciders:** Erick Bourgeois
- **Amended:** 2026-12-10 (Decision 6: the `lambda-microvms` row and L1
  to L4 after the production-topology run of 2026-12-09/10; L1 and L3 met,
  L4 measured, L2 open until a release carries the run's fixes; the class
  stays alpha); 2026-12-27 (Decision 6: L2 met on v0.7.8; the label moves
  when the maintainer decides; the static access key fallback's exit met);
  2026-12-31 (Decision 6: `lambda-microvms` graduates; a C1 audit found two
  paths L1 to L4 had not asked for, adoption after a restart and the orphan
  sweep, and both ran live first; `kmsKeyArn` ran live and joins Decision 4)
- **Related:** Applies to the cloud classes of roadmaps 22 to 25
  ([ADR-0158](0158-shape-of-a-cloud-provider-class.md),
  [ADR-0164](0164-azure-inframachine-and-a-first-party-arm-client.md),
  [ADR-0168](0168-lambda-microvms-as-a-sandbox-pool-backend.md),
  [ADR-0169](0169-the-lambda-microvm-inframachine.md),
  [ADR-0174](0174-ec2-inframachine-and-a-first-party-aws-client.md),
  [ADR-0175](0175-ec2-guest-layer.md),
  [ADR-0185](0185-ec2-static-access-key-fallback-where-federation-is-unworkable.md))
  and to every class added after it (roadmap 20's `firecracker` first).
  Unrelated to the "first-class" in the title of
  [ADR-0060](0060-cloud-hypervisor-first-class-provider-topology.md), which
  is about where the Cloud Hypervisor provider runs, not its maturity.

## Context

Three provider classes carry the label **alpha**: `azure` (roadmap 23),
`ec2` (roadmap 24) and `lambda-microvms` (roadmap 25). The label lives only
in the documentation: a warning box at the top of each guide, a column
heading in `docs/src/providers/comparison.md`, the status column of
`docs/src/providers/index.md` and the mkdocs navigation. There is no feature
gate, no flag on the binary and no separate API version: every banlieue CRD,
alpha class or not, is `v1alpha1`, and the operator renders an alpha class's
provider exactly as it renders any other.

Because nothing defines the label, nothing defines how a class loses it.
Roadmap 24 closed (every phase done, its stop condition met live on
2026-11-30, Graviton on 2026-12-03) and the EC2 guide still said alpha;
roadmap 25's guide said alpha while its machines, pools and publishing had
run live; and threat model §8 already carries a *Revisit when* that reads
"before the class leaves alpha" (the Lambda MicroVMs roles' missing source
binding and session-revocation documents, A-40 and A-41) with no rule
saying what leaving alpha requires. The older host and hypervisor classes
(Cloud Hypervisor, vSphere, libvirt, Proxmox) were never labelled alpha and
are described as "Implemented"; they predate the question.

The maintainer wants `ec2` and `lambda-microvms` promoted, and wants Azure
and later classes judged against the same bar rather than by feel. The
project already has most of the pieces of such a bar, scattered:

- `.claude/rules/testing.md` defines four test tiers and three rules,
  including rule 3: a live test with more privilege than production hides
  bugs, so a live run uses the topology and identities production uses (one
  process per `Provider`, each on its own ServiceAccount with the Role the
  operator renders).
- Each cloud class ships its cloud permissions as files under
  `deploy/provider-<class>/iam/` (or `deploy/provider-azure/`), checked by a
  `make` target in CI (`.github/workflows/build.yaml`: `ec2-iam-check`,
  `lambda-microvms-iam-check`).
- `.claude/rules/threat-modeling.md` requires a full pass after each
  implemented ADR and puts every uncontrolled threat in §8 with a
  *Revisit when*.
- Each class has a guide, a column in the comparison and nodes in the CALM
  model.

What is missing is one statement of which of these a class must have, what
"first-class" then promises a user, and which gaps a first-class class may
still have.

## Decision

### 1. Two maturity levels, a documentation and support property

A provider class is either **alpha** or **first-class**. The level is a
statement about evidence and about the promise banlieue makes to a user of
that class; it is **not** a feature gate, a flag or an API version. It
changes no code path. Every CRD stays `v1alpha1` until a separate decision
moves the API as a whole; a class's maturity does not move it.

The level of each class is recorded in the table of Decision 5 of this ADR,
amended when a class graduates, and is repeated (never contradicted) by the
class's guide, `docs/src/providers/index.md`, the comparison column, the
mkdocs navigation, the class's CALM nodes and its `ROADMAPS.md` row. The
host and hypervisor classes that predate this ADR (Cloud Hypervisor,
vSphere, libvirt, Proxmox) are not re-labelled by it. Every class added
after it starts alpha.

### 2. The criteria: a class is first-class when all of these hold

**C1. Every lifecycle path the guide documents has passed an e2e suite live,
in the production topology.** The paths are those the class supports among:
create, boot to `GuestReady`, the power states it offers, delete with
nothing left in the account, adoption after a provider restart (no
duplicate), the orphan sweep, a pool's warm, claim, release and refill,
image publishing **and image deletion** (or the `Template` path, if the
class does not publish), and sealing with its isolation test where the
class offers `firstBootSealing`. "Production topology" is
`.claude/rules/testing.md` rule 3 applied to a cloud class: the `Provider`
rendered by the operator, its workload on its own ServiceAccount with the
operator-rendered Role and the shipped `ClusterRole`, the cloud identity
reached the way the guide tells a site to reach it (federation, unless the
guide says otherwise), the shipped cloud permissions and nothing wider, and
a publish run as the operator-rendered Job, not as its command run by hand.
A run against a kind cluster with the controller and provider as local
binaries is a valid e2e (testing.md says so) and finds real bugs, but it
does not meet C1 when the binaries run with an administrator kubeconfig or
the publish runs outside its Job. The run is on a released build, or on the
tree the next release is cut from, and is recorded with its date in the
roadmap detail doc.

**C2. Fakes refuse what the service refused, and the paths the cloud cannot
be made to take are recorded.** Every behaviour a live run found is in the
class's fake in the same change (testing.md rule 1). A path the cloud cannot
be made to exercise on demand (an allocation refused for capacity, a
service-side throttle storm) may be verified against that strict fake only,
if the guide's known limitations and threat model §8 both say so.

**C3. Least privilege is shipped and checked.** The class's cloud
permissions are files in `deploy/provider-<class>/`, split by owner (what
the site pre-creates against what banlieue creates), covered by a
permissions boundary or its cloud's equivalent where one exists, with a
source binding and an incident document to end every session of a role
where the cloud offers them, and checked by a `make` target that runs in
`.github/workflows/build.yaml`. The live run of C1 used exactly those
files (the live grants and the files are in sync). The Kubernetes side is
the operator-rendered per-`Provider` Role plus the shipped `ClusterRole`;
neither reads a `Secret` the class does not need.

**C4. The threat model has nothing left that waits on graduation.** A full
pass has been made after the class's last implemented ADR. No §8 entry
about the class has a *Revisit when* that names leaving alpha, graduating or
the class becoming first-class: such an entry is closed (its control built
and cited) before the class graduates. Every other §8 entry about the class
names its own *Revisit when*. Post-quantum exceptions for the class's peers
(`.claude/rules/post-quantum-crypto.md`) are measured and recorded there.

**C5. The documentation and the model are complete.** The guide covers
every documented path with a working example and carries a **Known
limitations** list (Decision 3); the comparison column has every
capability row filled and a performance entry measured through banlieue's
own API (the harness, or for a class the harness cannot drive, the e2e
suites' timings with what is not measured named); the class's CALM nodes
say what ran live and what did not; the roadmap detail doc's stop condition
is met and `ROADMAPS.md` says so.

**C6. The class's API is under the stability promise (Decision 4).** From
the release that first labels a class first-class, its API surface changes
only as Decision 4 allows.

### 3. What a first-class class may still leave unproven

A first-class class may keep **known limitations**: things documented but
not yet run live, or not supported. Each is allowed only if all of these
hold:

- **It is off the default path.** A site following the guide's main path
  (federation, the default image flow, no optional field set) never meets
  it. A path every user meets sooner or later, such as deleting an image
  or a machine, is never a known limitation: it is C1.
- **It is refused or clearly marked.** Either admission or the provider
  refuses it with a named reason (for example `OciContextUnsupported`), or
  the guide's Known limitations list names it, says what did and did not
  run live, and the field or mode's own section links there.
- **It is recorded.** §8 carries it, with a *Revisit when* that is a live
  run or a decision, not the class's graduation.

A mode or field that is a known limitation because it has **not run live
through a `Provider` at all** is outside the stability promise of Decision 4
until it has: it may still change without a deprecation, and the upgrading
guide says so when it does. This keeps an untested fallback from being
promoted with the class around it.

### 4. The stability promise of a first-class class

For a first-class class, within `v1alpha1`, the class's API surface is: its
InfraMachine and InfraMachineTemplate CRDs (for example `EC2Machine`,
`LambdaMicrovmMachine`), its block of `Provider.spec.connection` (for
example `connection.ec2`), its entries in `VMImage` sources and
`status.perProvider`, and the condition reasons it documents. On that
surface:

- **Additive changes** (a new optional field, a new reason) may ship in any
  release.
- **A field is deprecated before it is removed or its meaning changes.** The
  deprecation is stated in the field's rustdoc (so in the CRD description
  and `docs/src/reference/api.md`) and in that release's upgrading guide
  (`docs/src/guides/upgrading-to-X.Y.md`); the field keeps working for at
  least one further minor release, and its removal is in a later upgrading
  guide.
- **Admission that refuses what it used to accept is a breaking change** and
  follows the same rule, except a security fix, which may tighten admission
  at once and is called out in that release's upgrading guide.
- **Status fields a consumer reads** (addresses, `providerID`, EK public
  keys, `expiresAt`, `terminationReason`) keep their meaning under the same
  rule.

### 5. What alpha continues to mean, and how a class moves

An **alpha** class may change any of its API surface in any release, with a
note in that release's upgrading guide and no deprecation period. Its guide
opens with a warning box that says it is alpha and lists what has and has
not run live. It is shipped, rendered and supported by the operator like any
other class; alpha is a statement about evidence, not about whether it is
installed.

A class **graduates** by an amendment to this ADR that adds or updates its
row below with evidence for C1 to C6, in the same change as the relabelling
of the documents listed in Decision 1, the roadmap row, the CALM nodes and
a threat-model pass. A first-class class that stops meeting a criterion (a
regression found live and not fixed in the next release, a new §8 entry that
must close before it can be relied on) is either fixed or returned to alpha
by an amendment here; it is never left first-class by silence.

### 6. Applied on 2026-12-09

| Class | C1 live, production topology | C2 fakes | C3 least privilege | C4 threat model | C5 docs and model | Verdict |
| --- | --- | --- | --- | --- | --- | --- |
| `ec2` | Met. 2026-11-30: an operator-rendered `Provider` Ready through web identity under the `runtime-base.json` boundary; `make ec2-e2e` (232 s), `ec2-orphan-e2e` (137 s; it then proved only that a restarted provider finishes its create, not adoption by tag or the sweep: both met 2027-01-01 on v0.7.9, 3 of 3 in 1592 s, a live machine untouched while an orphan was ended at 1315 s), `ec2-pool-e2e` (332 s), `ec2-sealed-pool-e2e` (319 s, a distinct NitroTPM EK per member); an in-cluster publish Job registered AMIs. Re-run on pre-laid images 2026-12-01 (20 of 20 first boots). 2026-12-02: sealing isolation (`e2e_sealing_isolation.rs`), a customer managed KMS key, both NetworkPolicies. 2026-12-05: the image deletion lifecycle (`ROADMAPS.md` row 22). Roadmap 24 row: ✅, "Open: nothing" | Met. `FakeEc2` refuses capacity per zone as EC2 does; the zone retry is fake-only and recorded (§8, guide) | Met. `deploy/provider-ec2/iam/` split into `setup/`, `bootstrap/`, `runtime/` (with `source-binding.json`), `incident/revoke-sessions.json`, one `runtime-base.json` boundary; `make ec2-iam-check` and `ec2-iam-check-test` in `build.yaml`; split applied live 2026-12-03 | Met. Last full pass 2026-12-08 to ADR-0185; no EC2 §8 entry waits on graduation | Met. `docs/src/providers/ec2.md` with Known limitations; comparison column ✅ (control plane and `GuestReady`, no guest rows without SSH, named); CALM nodes updated by this ADR | **First-class** from the next release, with the known limitations below |
| `lambda-microvms` | **Met.** 2026-12-31, v0.7.9: `make lambda-microvms-orphan-e2e` (1276 s: a provider killed mid-create, its record of the MicroVM removed, adopted the same MicroVM and launched no second one; the sweep ended an orphan at age 1247 s, past the 900 s grace, and left a recorded MicroVM running); with a customer managed key on the `Provider`, publish, `e2e_machine` (25 s, the MicroVM's key checked in the account), `e2e_pool_claim` both cases (165 s), a new version, prune and delete. 2026-12-30: a MicroVM reached its 8-hour lifetime and the `VirtualMachine` reported `Expired`. Before that (2026-12-27, v0.7.8, same topology: `e2e_machine` 24.7 s, `e2e_pool_claim` both cases 167 s, a new version, prune of the superseded version only, delete leaving a hand-built image untouched; all of it again on v0.7.9, 2026-12-29, `e2e_pool_claim` 164 s). Before that, 2026-12-09/10 in `ca-central-1`, production topology on v0.7.4 images: an operator-rendered `Provider` on its own ServiceAccount, the IAM rendered from the shipped documents, each role assumed by web identity, publish and delete as the provider's in-cluster Jobs. `e2e_machine` passed once per power path (with `autoResume`, 64.5 s, `PoweredOn` leaving a suspended MicroVM suspended and `GuestReady` through a 45 s hold; without it, 24.7 s). `e2e_pool_claim` passed both cases (826.8 s; the recycle case slowed by a client decode bug, fixed). Publish 2m7s, a new version 2m6s; deleting the `VMImage` removed its image with both versions in 18 s and left a hand-built `Template` image untouched. Prune did not run then (a pinned major base never settled the row, fixed), so L2 waited for a release with the fixes. Earlier: 2026-12-07 against kind with local binaries | Met. `FakeLambdaMicrovms` refuses the last version's delete, an update or delete while the image settles, and lists the base by major (fixed 2026-12-08, `107f9f4d`); since 2026-12-10 it accepts a resume of a `RUNNING` and a suspend of a `SUSPENDED` MicroVM as no-ops, as the service does. `QuotaExceeded`, `InsufficientCapacity` and sustained throttling are fake-only and recorded (§8, guide) | **Met** (2026-12-10; the key documents 2026-12-31). `iam/runtime/source-binding.json` attached to the provider and publisher roles for every run above (the address condition only: the site uses no VPC endpoint); `iam/incident/revoke-sessions.json` exercised on the provider role (pre-cutoff sessions refused, the provider re-assumed with no restart, a post-cutoff session unaffected). Off-site refusal shown with the IAM policy simulator (no off-site vantage). The run found `NotResource: arn:*:*:*:*:*` refused at `CreatePolicy`; now `arn:PARTITION:lambda:*:*:*`, the check refuses the wildcard | **Met** (2026-12-10). The pass of that date closes the A-40 and A-41 entry by citing both documents. The pass of 2026-12-31 closes the customer managed key entry and adds the fake-only refusals; no entry about the class waits on graduation | **Met** (2026-12-10). Guide and CALM updated; the comparison column carries the harness's numbers (`make provider-bench`, no SSH, 1 vCPU and 1 GiB, 4 of 5 runs) | **First-class** from the release after v0.7.9 (2026-12-31), with the known limitations below |

**`ec2`: known limitations at graduation** (each off the default path,
marked in `docs/src/providers/ec2.md` and recorded in §8):

- **The static access key fallback (ADR-0185) is outside the graduated
  surface.** Its AWS calls ran live from the client's test tier on
  2026-12-08 (`crates/banlieue-aws/tests/live_ec2.rs`
  `assume_role_with_a_static_key` passed with a key assuming the project's
  role; with the key signing directly, two read tests passed and the quota
  read was refused by that key's own policy). No `Provider` has run in
  either static-key mode: the provider's path that reads the `Secret` is
  unit tested only, no e2e suite has run against a static-key `Provider`,
  and the mode is not in a release (it merged after v0.7.4). It is off the
  default path (only `spec.connection.credentialsRef` selects it) and
  publishes only on a per-Job `AssumeRole` session (ADR-0192, unit tested only). Until `make ec2-e2e` and
  `make ec2-orphan-e2e` pass against an operator-rendered static-key
  `Provider` (the assumed-role mode at least), `credentialsRef` on an `ec2`
  `Provider` and the fields `roleSessionName`, `externalId` and
  `sessionDurationSeconds` are not under Decision 4.
  **Exit met 2026-12-27** on v0.7.8 with an operator-rendered `Provider`:
  `make ec2-e2e` in both key modes, `make ec2-orphan-e2e` in the
  assumed-role mode, and a publish and a delete on minted sessions. From
  the next release the mode and these fields are under Decision 4.
- **The zone retry on `InsufficientInstanceCapacity`** is verified against
  `FakeEc2` only (C2): EC2 cannot be made to refuse capacity on demand.
- **Graviton (`arm64`)** passed `make ec2-e2e` (623 s) and
  `make ec2-sealed-pool-e2e` (745 s) on `t4g.small` on 2026-12-03, run by
  hand with the cluster's own steps, not by an operator-rendered workload.
  It is off the default path (a site maps a Graviton instance type and
  publishes an `arm64` image). Its exit is the same two suites in-cluster
  on a release that ships the `aarch64` guest bundle.

**`lambda-microvms`: conditions for graduation.** The class graduates by an
amendment to this ADR once all of these hold:

- **L1 (C3, C4).** `deploy/provider-lambda-microvms/iam/runtime/source-binding.json`
  and `deploy/provider-lambda-microvms/iam/incident/revoke-sessions.json`
  exist, `make lambda-microvms-iam-check` (and its test) covers them in CI,
  they are applied to the live roles, and a threat-model pass closes the
  §8 entry for A-40 and A-41 by citing them. **Met 2026-12-10:** both
  roles carried the source binding through every run of that date;
  revocation was exercised on the provider role (the running provider's
  pre-cutoff session refused for about 3 minutes, then re-assumed by itself
  with no restart; a CLI session issued 2 s before the cutoff refused within
  16 s, one issued after it unaffected; the document detached once every
  pre-cutoff session had expired); off-site refusal shown by the IAM policy
  simulator (both roles `explicitDeny` from a non-site address, allowed with
  `aws:ViaAWSService=true`); the threat-model pass of that date cites them.
- **L2 (C1).** `e2e_machine` and `e2e_pool_claim` pass with the
  `lambda-microvms` `Provider` rendered by the operator (its own
  ServiceAccount, Role and the shipped `ClusterRole`), on a release that
  carries the 2026-12-08 fixes (v0.7.4 or later), and in the same run the
  provider's own publish Job publishes a `BuildContext` source, prunes a
  superseded version and, when the `VMImage` is deleted, deletes the images
  it created while leaving a hand-built `Template` image untouched. Prune
  and delete are on the default path, so they are conditions here, not
  known limitations. **Open after 2026-12-10:** on v0.7.4 both suites,
  publish, a new version and delete passed in this topology, but prune never
  ran (the row never settled with a base pinned to a major version) and a
  just-launched MicroVM's `null` fields failed the client's decode, which
  slowed the pool suite's recycle case. Both are fixed on the branch with
  tests first. L2 is met when `e2e_pool_claim` and publish, a new version,
  prune and delete pass on the release that carries the fixes. **Met
  2026-12-27** on v0.7.8: all of them passed in one run. Its first publish
  failed, because a `VMImage` made again with the name and context of a
  deleted one reused that one's client token with other tags; the token now
  covers the owner's UID, the `Provider` and the extra tags (tests first,
  in the release after v0.7.8).
- **L3 (C1, live protocol tier).** `crates/banlieue-aws/tests/live_lambda_microvms.rs`
  `run_suspend_resume_terminate` passes with a site egress connector
  (`BANLIEUE_LIVE_MICROVM_EGRESS_CONNECTOR_ARN`). **Met 2026-12-10:** 3 of
  3 tests pass as the provider role by web identity from the site egress
  (`RUNNING`, `SUSPENDED`, `RUNNING`, `TERMINATED`, about 1.07 s each; the
  same client token returns the same MicroVM, other parameters are refused
  with `ValidationException`).
- **L4 (C5).** The comparison column carries the class's measured numbers
  (the e2e timings, or the harness) and drops ⏳. **Measured 2026-12-10:**
  `make provider-bench` with `BANLIEUE_BENCH_GUEST=none`, class
  `lmvm-small` (1 vCPU, 1 GiB, size 512: not the standard 2 vCPU, 4 GiB
  shape, and the column says so), 4 of 5 runs (the first timed out on the
  decode bug): `GuestReady` 4.1 s (1.6 to 4.6), delete to gone 5.8 s.

**`lambda-microvms`: known limitations it may keep after graduation**
(each off the default path, marked in its guide and recorded in §8):

- **A `Provider` with `kmsKeyArn`: exit met 2026-12-31**, so it is no longer
  a limitation and `kmsKeyArn` is under Decision 4. On v0.7.9 with a customer
  managed key, publish, both e2e suites, a new version, prune and delete
  passed under only the shipped key documents, with the source binding
  attached, and so did a launch with a run payload.
- **`QuotaExceeded`, `InsufficientCapacity` and sustained throttling** are
  verified against `FakeLambdaMicrovms` only (C2): the service cannot be made
  to refuse for them on demand.
- **An OCI build context** is accepted by admission and refused by the
  provider with `OciContextUnsupported`, with no Job started; `https://`
  contexts with a checksum are the supported source.

**`azure`** stays alpha. It is not assessed in full here; at this date its
roadmap 23 row leaves open the sealed pool and its isolation test (blocked
on a signed base image), the zone move seen live and the policy-governed
live run, which at least C1 needs.

## Consequences

- "Alpha" and "first-class" now mean something a reader can check: C1 to C6
  and the known-limitations rule. A class graduates by evidence recorded in
  one place (Decision 6), and the docs repeat that place.
- A user of a first-class class gets a deprecation period on its API surface
  within `v1alpha1`, which banlieue did not promise before. Breaking an
  `EC2Machine` field now costs a release of overlap and an upgrading-guide
  entry.
- A mode that has not run through a `Provider` cannot ride along with its
  class: ADR-0185's static key fallback ships with `ec2` but is not promised
  stable until it runs live, and the guide says so.
- C1 makes the production-topology run the gate, not the first passing run.
  The Lambda MicroVMs class has passed both its e2e suites against real AWS
  and still waits on that run, because the 2026-12-07 run used local
  binaries and a hand-run publish, and because its delete path was rewritten
  after it. This is deliberate: testing.md rule 3 exists because a v0.4.9
  check passed a run with an administrator kubeconfig and broke within a
  minute in the cluster. *Amended 2026-12-10:* the production-topology run
  happened on v0.7.4 and found four bugs the earlier run did not (the
  IAM `NotResource` refused at `CreatePolicy`, the client's decode of a
  just-launched MicroVM, prune with a major-pinned base, the `Provider`
  reconciler looping while its role was refused), which is the rule
  working as intended.
- Documentation work: the guides, `docs/src/providers/index.md`, the
  comparison, the mkdocs navigation, roadmaps 24 and 25 and `ROADMAPS.md`
  are relabelled to match Decision 6; the EC2 and Lambda MicroVMs CALM
  nodes are corrected to what ran live. The threat model's EC2 entry for
  the zone retry still says Graviton has not run; the next pass corrects it.
- No code changes. A future decision may expose a class's maturity in
  `ProviderClass.status` so `kubectl` shows it; this ADR does not.
