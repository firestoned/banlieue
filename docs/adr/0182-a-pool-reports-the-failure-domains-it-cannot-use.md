<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0182: A pool reports the failure domains its placement allows but cannot use

- **Status:** Accepted
- **Date:** 2026-12-04
- **Deciders:** Erick Bourgeois
- **Related:** Extends [ADR-0046](0046-virtualmachinepool.md) (the pool's
  status) with what [ADR-0098](0098-spread-placement-across-failure-domains.md)
  (spread) and [ADR-0128](0128-every-provider-publishes-measured-capacity.md)
  (measured capacity) decide per member; same spirit as ADR-0046 Decision 3
  (a pool that cannot do what it was asked says why). Roadmap 17.

## Context

A pool's template carries a `placement`: a `providerSelector` and a
`failureDomainSelector`. An operator writes one that selects three hosts and
reads it as "the warm set is spread over three hosts". The spread (ADR-0098)
only orders what the scheduler's filters let through, so when one host fails a
filter, every new member goes to the other two, and nothing on the pool says
so.

Found live on a three-host Cloud Hypervisor pool: one host's `standard` store
had 45 GiB free of 432 GiB, the default 10 % reserve (ADR-0128) took 43 GiB of
it, and a 10 GiB member disk did not fit (`insufficient capacity: storage
class 'standard': 10 GiB > 2 GiB (45 free less 43 reserve and 0 in flight)`).
The pool reported `Warm=True` and `Capacity=True`, and its six members sat on
two hosts. Only a second pool pinned to the excluded host, whose member then
failed to schedule, showed the reason. A pool that has silently lost a third
of its failure domains has lost a third of the availability it was built for
(D-023), and an operator cannot act on what is not shown.

What already exists:

- `schedule()` is a pure function over `(vm, class, image, providers,
  existing VMs, classes)`, and every filter it applies to a
  `(provider, failure domain)` pair yields a short reason string
  (`<provider>/<domain>: <reason>`).
- A member that fails to schedule carries that reason on its own `Scheduled`
  condition, but only when **every** candidate failed. A member placed
  elsewhere records nothing about the domains it did not get.
- The pool reconciler already reads the pool's `VMImage` and lists its
  members; it does not read `Provider`s or `VMClass`es.

## Decision

1. **The pool evaluates its own template against every failure domain its
   placement selects, at each reconcile.** The domains are the
   `(provider, failure domain)` pairs whose `Provider` matches the template's
   `providerSelector` and whose failure domain matches its
   `failureDomainSelector`, among the `Provider`s a member in the pool's
   namespace would be scheduled onto (its own namespace, or the provider
   namespace, as for a `VirtualMachine`: ADR-0133). For each, the reconciler
   asks the scheduler, restricted to that one domain, whether a new member
   built from the template would be placed there now. It is the same
   `schedule()` the `VirtualMachine` reconciler runs, over the same inputs,
   so the answer cannot drift from what placement actually does. A pure
   function (`scheduler::domain_verdicts`), unit tested without a cluster.

2. **`status.failureDomains` lists each selected domain** with its
   `provider`, its `name`, how many of the pool's members are placed there
   (`members`, members being deleted not counted), `schedulable`, and, when a
   new member could not be placed there, a `message` with the scheduler's
   reason for that domain, with the `<provider>/<domain>: ` prefix dropped
   since the entry already names both. The list is sorted by provider, then
   name, and capped at 64 entries so a large topology cannot push the status
   past etcd's object size (the same concern as the scheduler's ten reject
   reasons, SEC-015).

3. **A `Spread` condition summarizes it.** `True`, reason
   `AllDomainsSchedulable`, when every selected domain could take a new
   member; `False`, reason `DomainsExcluded`, when at least one could not,
   with a message naming up to five excluded domains and their reasons (the
   rest counted); `False`, reason `NoDomainSelected`, when the placement
   selects no domain at all; `Unknown`, reason `NotEvaluated`, when the
   inputs could not be read (a missing `VMClass`, an API error). `Spread` is
   separate from `Warm` and `Capacity` on purpose: a pool can be warm on two
   domains of three, and `Warm` answers "can a claim bind now", which is
   still yes.

4. **Informational only.** Nothing is decided from it: the pool creates the
   same members, the scheduler places them the same way, and no member is
   moved. A domain that comes back (space freed, a cordon lifted) is
   reported schedulable on the next reconcile and new members go there by
   the spread; existing members stay where they are (ADR-0125).

5. **Fail soft.** Reading `Provider`s, `VMClass`es and the namespace's
   `VirtualMachine`s for the verdicts is done after the pool's own creates and
   deletes. An error there sets `Spread=Unknown` and is logged; it never
   stops the pool from creating or deleting members.

## Consequences

- An operator sees an excluded domain and the reason on the pool itself
  (`kubectl get vmpool -o yaml`, or the `Spread` condition), without creating
  a probe pool pinned to the domain.
- The verdict is a snapshot of "a new member, now". A domain that just took a
  member may read as excluded until that member's infrastructure is
  provisioned, since in-flight VMs count against measured capacity
  (ADR-0128). It refreshes on every pool reconcile: member events, and at
  least every five minutes (the long requeue).
- Preferred anti-affinity and ADR-0173's per-VM and ADR-0178's per-size
  exclusions are preferences, not filters, and are not reported as
  exclusions. A required anti-affinity rule is a filter and is.
- Each pool reconcile now lists the candidate `Provider`s, every `VMClass`,
  and the `VirtualMachine`s the scheduler counts (the namespace's, or every
  served namespace's for a shared provider namespace), which is what one
  `VirtualMachine` reconcile already lists. Pools are few and reconcile on
  member events, so this is the same order of load as one member's
  scheduling pass. No new RBAC: the controller already reads all three.
- No new trust boundary: the pool's status is written by the same controller
  identity, and the messages are the scheduler's own, which carry Provider
  and failure-domain names and capacity figures already published on
  `Provider.status`, never a credential.
- `status.failureDomains` is a field the CRD must declare before the
  controller writes it. The controller applies the pool's status with
  server-side apply, and an API server whose CRD predates this decision
  refuses the whole patch (`.status.failureDomains: field not declared in
  schema`), so a controller upgraded ahead of its CRDs stops every pool's
  status update while its creates and deletes, which come first, go on.
  Upgrade the CRDs with or before the controller, as the release's
  `install.yaml` and `banlieue bootstrap` do. Found by
  `crates/banlieue-controller/tests/live_pool_scale.rs` against the
  previous CRD.
