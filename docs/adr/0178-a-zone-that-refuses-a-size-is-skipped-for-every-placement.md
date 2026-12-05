<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0178: A zone that refuses a size is skipped for every placement

- **Status:** Accepted
- **Date:** 2026-11-30
- **Deciders:** Erick Bourgeois
- **Related:** Completes [ADR-0173](0173-an-allocation-failure-re-places-the-machine-in-another-zone.md)
  Decision 6 (the `Provider`-wide, per-size skip it left open) and so
  [ADR-0161](0161-capacity-on-a-cloud-is-quota.md) Decision 2 ("the zone is
  skipped for that size"). Reads what [ADR-0160](0160-a-vmclass-becomes-an-instance-size-by-explicit-mapping.md)
  Decision 2 publishes (the classes whose size is usable per zone). Extends
  [ADR-0023](0023-explicit-failure-domain-name-override.md) (failure domain
  name overrides) to cloud zones, keyed as [ADR-0158](0158-shape-of-a-cloud-provider-class.md)
  Decision 3 keys per-zone targets. Roadmap 23 phases C and E.

## Context

Three gaps remain between what a cloud provider knows about its zones and
what the scheduler acts on.

1. **A refusal is remembered per machine only.** ADR-0173 moves a machine
   that a zone refused and keeps the zone on that `VirtualMachine`'s
   `status.placementFailures`. Every other machine of the same size still
   lands in the zone, is refused, and only then moves. A pool of ten members
   created together pays ten failed creates for one piece of news, and a
   pool member reaped and recreated starts with no history at all.
   ADR-0173 Decision 6 left the fleet-wide skip open because it "needs the
   evidence aggregated across machines and a writer for it".
2. **The usable sizes a provider publishes are not read.** The Azure
   provider publishes, on every failure domain, `raw.vmClasses`: the
   `VMClass`es whose mapped size this subscription may use in that zone
   (offered there and not restricted, read from resource SKUs). The
   scheduler reads the same key on `ec2` but not on `azure`, so it places a
   class in a zone the provider already knows refuses its size, and the
   machine fails with `ZoneUnavailable` on its first create.
3. **Cloud zones cannot be renamed.** `spec.failureDomainNameOverrides` is
   keyed by `(datacenter, cluster)`, a vSphere identity. An `azure`
   `Provider` names its failure domains `<provider>-<zone>` and ignores
   overrides, so an operator cannot give zone `1` the name the rest of the
   estate uses for it.

The three meet in one place: the failure domain the scheduler chooses, and
the zone and size it stands for. A failure domain's name must not become
the source of its zone once it can be overridden, and a skip must be keyed
by something an override does not change.

## Decision

### 1. A cloud zone takes a name override keyed by `zone`

`FailureDomainNameOverride` gains `zone`, the availability zone name as the
cloud reports it (`1`, `2`), the same key `ScopedTarget` uses on a cloud
`Provider` (ADR-0158 Decision 3). `datacenter`, `cluster` and `zone` all
default to `""` and are together the list's map keys
(`x-kubernetes-list-map-keys: [datacenter, cluster, zone]`), so the API
server still refuses two overrides for one zone, and an existing vSphere
entry (no `zone`) keeps its identity. A cloud entry sets `zone` and leaves
`datacenter` and `cluster` empty; a vSphere entry sets those two and leaves
`zone` empty. Each provider applies only the entries of its own shape.

The Azure provider names a zone's failure domain from a matching override,
through the same `collision_safe_name` path vSphere uses, and falls back to
`<provider>-<zone>`. Two zones resolving to one name is refused, as on
vSphere (ADR-0023 Decision 2): the provider publishes no failure domains and
sets `Ready=False` with reason `FailureDomainNameConflict` naming the duplicate.

The zone is never parsed out of the name. Every failure domain carries
`raw.zone` (and the label `zone`), and `build_azure_virtual_machine` copies
that into `AzureVirtualMachine.spec.zone`, as it already did; an override
changes the name only.

### 2. The provider publishes a `Provider`-wide skip per zone and size

`Provider.status.zoneSkips` is a list of `{zone, size, reason, failures,
lastFailureTime}`: this `Provider` refused `size` in `zone` lately. It is
keyed by zone and size, not by failure domain name or `VMClass`: a size is
what a zone refuses (ADR-0161), two classes mapped to one size share the
skip, and an override does not move it.

**Evidence.** A machine's create refused for a zone-specific reason, the
same `VMCreated=False`/`ZoneUnavailable` the provider already records
(ARM's `SkuNotAvailable`, `NotAvailableForSubscription`,
`ZonalAllocationFailed`, `AllocationFailed`, the `Overconstrained...` codes)
on a machine that never provisioned. Quota is not evidence: it is regional,
published as capacity, and not a zone's fault (ADR-0161 Decision 3).

**Writer.** The provider, which owns `Provider.status` and is the only
component that sees the refusal first-hand. The `AzureVirtualMachine`
reconciler writes the entry in the same pass that records the refusal,
before the controller can delete the machine to re-place it, so the
evidence never depends on the machine still existing. It writes only
`status.zoneSkips`, by a JSON merge patch carrying the `Provider`'s
`resourceVersion` under its own field manager
(`banlieue.io/provider-azure-zone-skips`), and re-reads and retries on a
conflict, at most three attempts. The `Provider` reconciler's server-side
apply never names the field, so the two writers of one status never remove
each other's fields, as the operator's `status.workload` already works
(ADR-0012). A write that still fails is logged and dropped: the machine's
own re-placement (ADR-0173) does not depend on it.

**Duration.** ADR-0173's back-off, so a zone is never avoided longer
fleet-wide than for one machine: a skip lasts `min(5 min * 2^(failures -
1), 1 h)` from `lastFailureTime`. A refusal inside an active skip is the
same episode and changes nothing (a pool's ten simultaneous refusals are
one failure, not ten). A refusal after the skip ended counts up, so a zone
that keeps refusing is avoided for 10, 20, 40 then 60 minutes. An entry
whose skip ended more than an hour ago is dropped on the next write, and a
refusal after that starts again at 5 minutes. The list keeps at most
`MAX_ZONE_SKIPS` (16) entries, the oldest dropped first.

**Consumption.** The controller turns every active skip into an exclusion
of the failure domain whose `raw.zone` is the skip's zone, for a `VMClass`
whose mapped size there (`instanceSizes`, `perZone` included) is the skip's
size, compared without case as Azure compares size names. It is passed to
the scheduler beside the VM's own `placementFailures` and is a preference
in exactly the same way: `schedule_excluding` falls back to the unexcluded
answer when the exclusions leave nothing (ADR-0173 Decision 4). A skip
never excludes the VM's own recorded placement in an ordinary pass: whether
that placement still works is decided by its infra CR (ADR-0173), and
excluding it would read as drift. When re-placing a refused machine, the
skips are added to the replacement exclusions.

### 3. The scheduler reads the usable sizes per zone

On an `azure` `Provider`, a failure domain whose published `raw.vmClasses`
omits the VM's class takes no new placement: the size is not offered to
the subscription in that zone. This is a filter, not a preference: it
comes from the SKU catalogue, which changes when the subscription's
restrictions do, not from a passing capacity shortage. A placed VM keeps its
placement (ADR-0125), as with step 3c. A list the provider did not publish
filters nothing, as on `ec2`. When this is the only reason every candidate
was rejected, the error is `InstanceSizeNotUsable` naming the class, so the
`VirtualMachine`'s `Scheduled=False` says which mapping to change.

Usable sizes (Decision 3) and refusals (Decision 2) are deliberately two
structures. The first is the catalogue, rebuilt by the `Provider`
reconciler on its slow cadence from ARM and published inside
`failureDomains`; the second is recent history, written at the moment of a
refusal by another reconciler. One list per writer keeps server-side
apply's ownership clean.

## Consequences

- A refusal now costs the fleet one failed create per episode instead of
  one per machine. A pool created into a full zone sends its first member
  there, and the rest go elsewhere as soon as the refusal is recorded.
- The skip is a preference: a `Provider` with one usable zone, or a
  `failureDomainSelector` that allows only the skipped zone, still places
  there and the provider retries in place with its own back-off.
- `Provider.status.zoneSkips` is a new status field and
  `FailureDomainNameOverride.zone` a new spec field whose list map keys
  change; the CRDs are regenerated and must be re-applied before the new
  binaries run. The new keys default to `""`, so stored vSphere overrides
  keep their identity and server-side apply finds the defaulted keys.
- Renaming a zone that already holds placed VMs changes the failure domain
  name they are recorded against, which the scheduler reads as drift and
  `migrationPolicy` answers, exactly as an ADR-0023 rename does on vSphere.
  Overrides are meant to be set before the first VM.
- A second writer of `Provider.status` in the provider process, under its
  own field manager. Anyone holding `providers/status` can write
  `zoneSkips` too and so steer placements away from a zone for at most an
  hour per entry; that is the same grant that can already rewrite
  `failureDomains`, so the threat model records it beside it.
- The Azure provider's `throttled_status`, which republishes the last
  status, drops `zoneSkips` from what it applies, so the `Provider`
  reconciler never takes ownership of the field.
- `ec2` can adopt Decision 2 unchanged by recording the same condition and
  writing the same field; it is not wired here. *Wired 2026-12-05* (ADR-0158
  Decision 7): both providers record and publish the skip through
  `banlieue-cloud`'s `create_retry`, the EC2 provider under its own field
  manager `banlieue.io/provider-ec2-zone-skips`.

## Alternatives considered

- **The `Provider` reconciler aggregates the machines' conditions.**
  Rejected: the controller deletes a refused machine in the same pass that
  sees the refusal (ADR-0173 Decision 2), so a `Provider` pass on a slow
  cadence would usually find nothing to aggregate.
- **The controller aggregates `VirtualMachine.status.placementFailures`.**
  Rejected: those entries carry no size, the controller is not the
  component that saw the refusal, and the result would have to live
  somewhere the controller owns, which `Provider.status` is not.
- **Drop the class from `vmClasses` for the skip's duration.** Rejected:
  `vmClasses` is a hard filter, and a skip must stay a preference (ADR-0173
  Decision 4); it would also make one reconciler rewrite the other's
  failure domains.
- **Key the override by failure domain name, or parse the zone from the
  name.** Rejected: an override is a name change, and a key or a zone
  derived from the name would move with it.
- **A separate `zoneNameOverrides` field.** Rejected: one field per
  concept, keyed the way per-zone targets already are, is what operators
  already know from `perZone`.
