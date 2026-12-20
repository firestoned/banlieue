# Changelog

Engineering log, newest entry first. Every entry carries `**Author:**`.

Rolled over every 50 entries (`make changelog-rollover`): older entries are
in [`changelog/`](changelog/), one file per rollover, named by the date it was
rolled. The last rollover moved 634 entries to
[`2026-12-16.md`](changelog/2026-12-16.md).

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
