<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0180: A move's endpoint comes from the destination host's own Provider status

- **Status:** Accepted
- **Date:** 2026-12-03
- **Deciders:** Erick Bourgeois
- **Amends:** [ADR-0127](0127-move-a-cloud-hypervisor-vm-between-hosts-in-a-zone.md)
  Decision 10 (where the source learns where to connect), closing the check that amendment
  2026-12-03 left open. Roadmap 14.

## Context

In a move (ADR-0127) the controller copies each host's published certificate to the other side,
and the destination's endpoint to the source, from the two `CloudHypervisorMachine` statuses.
The source then connects to that endpoint and accepts only that certificate.

A host provider's token may patch any `CloudHypervisorMachine` in its namespace, status included:
machine names are unknowable when its Role is written (threat model TB-8, and §8's accepted risk
on another host's machines). So during a move a stolen host token can write a certificate and an
endpoint of its own onto the **destination** machine's `status.moveIn`. If the controller copies
that pair to the source before the real destination rewrites its report, the source connects to
the thief, pins the thief's certificate, and sends the guest's disk and memory there (A-37). The
pin protects the link; it does not help when the pin itself comes from a forged report.

A host's **`Provider` status** is different: the per-Provider Role scopes `providers/status` by
`resourceNames` to that one Provider (`workload.rs::external_rules`), so only that host (and the
operator, which writes `status.workload` only) can write it. It already carries facts the
controller trusts for a move: `raw.vmm` and `raw.cpuModel` on each failure domain, compared at
admission (ADR-0127 Decision 3).

## Decision

1. **The host publishes its move endpoint on its own failure domain.** The Cloud Hypervisor
   provider writes `attributes.raw.moveEndpoint` (`RAW_MOVE_ENDPOINT`) with its `[move] listen`,
   as `address:port`, on every failure domain that advertises `move`, and never on one that does
   not. A raw attribute, like `vmm` and `cpuModel`: no CRD change.

2. **The source's endpoint is that value, never the destination machine's report.** When the
   controller copies the peers it reads `moveEndpoint` from the destination `Provider`'s failure
   domain recorded on the move (`status.destinationPlacement`), and writes that to the source's
   `spec.moveOut.peer.endpoint`. `status.moveIn.endpoint` stays on the machine as the host's
   report for a person to read.

3. **A disagreement aborts the move.** If the destination machine reports an endpoint other than
   the one its host publishes, the report is forged or stale, and the move is aborted before
   anything is sent: `the destination reported endpoint X, its host publishes Y`. If the host
   publishes none, the controller does not peer: at admission such a host is not a candidate
   destination, as if it did not advertise `move` (`NoDestination` when no other host fits), and
   if the value disappears before `commit` the move aborts. After `commit` nothing aborts
   (ADR-0127 Decision 12), so a value withdrawn then changes nothing.

4. **The certificate still comes from the machine status.** It is per move, so it cannot be
   published ahead of time on the `Provider`. A forged destination certificate with the real
   endpoint is now only a denial: the source connects to the real host, whose listener hands the
   connection only to a handshake against the real destination's own key, and the pinned
   verification on the source fails against it. A forged **source** certificate lets the thief
   connect to the destination as the source and deliver a guest of its own, which the destination
   holds paused; the real source cannot connect, fails, and the controller aborts before `commit`,
   deleting the destination machine with the injected guest. Also a denial.

## Consequences

- ADR-0127's open item is closed, and with it the release block on Stage 1 for this reason
  (the two-host live tier remains).
- The threat model's §8 risk *a stolen host token can redirect a move* becomes a TB-26 control;
  the residual, a forged certificate on either side, is a denial of that move, which the token
  could already cause by deleting or corrupting the machine.
- Whoever can write a host's `Provider` status chooses where moves to that host connect: that
  host, and the operator. Both could already do worse (the host runs the guests; the operator
  holds the union of delegated permissions).
- A host whose `[move] listen` changes publishes the new value on its next status pass; a move
  admitted against the old one aborts at the peer step instead of connecting to a stale address.

### Alternatives considered

- **Check `moveIn.endpoint` against the Provider value but keep copying it.** Equivalent when they
  agree; taking the value from the `Provider` makes the machine report advisory and keeps one
  source of truth.
- **A new typed field on `FailureDomainAttributes`.** Clearer in the schema, but a CRD change for
  one string that the existing `raw` map already carries for the same class of host facts.
- **Have the controller sign or mint the per-move certificates.** Would put a CA in the controller
  and private keys in the cluster, which ADR-0127 Decision 10 rules out.
