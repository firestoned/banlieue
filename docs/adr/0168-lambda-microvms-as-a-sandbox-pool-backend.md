<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0168: AWS Lambda MicroVMs as a sandbox pool backend

- **Status:** Accepted
- **Date:** 2026-12-05
- **Deciders:** Erick Bourgeois
- **Related:** Roadmap 25 phase 0, whose investigation this records
  (2026-11-25 and 2026-12-05, against the service in a real account).
  Scopes [ADR-0052](0052-instant-clone-vmfork-not-supported.md) for one
  provider class. Builds on
  [ADR-0158](0158-shape-of-a-cloud-provider-class.md) to
  [ADR-0163](0163-guestready-on-a-cloud.md) (the cloud foundation),
  [ADR-0097](0097-api-ends-at-virtualmachineclaim.md) (the API ends at the
  claim), [ADR-0108](0108-sandbox-guest-software-is-consumer-image-content.md)
  (guest software is the consumer's image content),
  [ADR-0109](0109-isolated-sandbox-network-with-proxy-egress.md) (sandbox
  egress), [ADR-0137](0137-firecracker-provider-class.md) (the on-premises
  sandbox backend) and
  [ADR-0174](0174-ec2-inframachine-and-a-first-party-aws-client.md) (the
  first-party AWS client). ADR-0169 designs the InfraMachine this decision
  allows.

## Context

AWS Lambda MicroVMs (launched 2026-06-22, API version `2025-09-09`) runs
Firecracker microVMs that AWS operates. An image is built by the service from
a zip in S3 holding a Dockerfile and its content, on an AWS-managed base
(`al2023-1`); the service starts the application, waits for a `/ready` hook
and **snapshots memory and disk**. Every MicroVM restores that snapshot, runs
a `/run` hook with a payload passed at launch, and serves HTTP through an AWS
proxy at its own HTTPS endpoint, reachable only with a short-lived token.
MicroVMs suspend and resume, and live at most 8 hours.

Roadmap 25 asked whether this belongs behind banlieue's `VirtualMachine`,
pool and claim API, beside the Firecracker and Cloud Hypervisor backends an
operator runs, or whether a consumer such as mediatore should call it
directly. Phase 0 read the API reference and the developer guide end to end
and measured the service in `ca-central-1`:

| Measured | Result |
| --- | --- |
| Region | Available (`al2023-1` base listed) |
| Image build (512 MiB, arm64) | 169 s from create to `CREATED` |
| `RunMicrovm` to `RUNNING` | 1.2 to 2.0 s (the call returns `PENDING` in about 0.4 s) |
| First authenticated request | 1.9 s cold, then 0.8 s and 0.13 s |
| Suspend, resume | `SUSPENDED` and `RUNNING` each at the first poll, about 1.1 s; memory kept |
| Same `clientToken`, same parameters | the same MicroVM; different parameters: `ValidationException` |
| `runHookPayload` | 4096 characters accepted and delivered intact, 5000 refused |
| Two MicroVMs from one image version | same `boot_id`, same uptime, same key generated before the snapshot; different `/dev/urandom` output and a different key generated in `/run` |
| Tagging a MicroVM | refused: no MicroVM ARN exists |
| Default egress | public internet; a VPC egress connector into an isolated subnet removes it |
| vTPM | none |
| TLS to `lambda.<region>.amazonaws.com` | X25519 only, not `X25519MLKEM768` (STS and EC2 negotiate the hybrid) |

And from the documentation: no MicroVM resource in IAM (run, get, suspend,
resume, terminate and token creation all authorize against the **image**
ARN, which carries tags and `aws:ResourceTag` conditions); size is a
property of the image (`resources.minimumMemoryInMiB`, 0.5 to 8 GB baseline,
bursting to four times that), not of the launch; no zones; no watch or event
stream; base images move to `DEPRECATED`, `EXPIRING` and `EXPIRED` (cannot
run) on a schedule; `RunMicrovm` is limited to 5 per second per account and
region.

## Decision

**Go**, scoped: banlieue gains a `lambda-microvms` provider class whose
machines are Lambda MicroVMs, as a **sandbox pool backend** beside
Firecracker. Its reason to exist is that a consumer claims a sandbox the same
way whether the member runs on an operator's host or in AWS, so a pool can
burst from one to the other without the consumer changing. It is not a
general-purpose VM backend: Kubernetes nodes, CAPI clusters and anything that
needs a disk image, a vTPM or inbound TCP stay on the other classes.

Each difference from the other backends is answered here; ADR-0169 turns the
answers into types.

1. **Every member restores one snapshot (ADR-0052 scoped).** ADR-0052 rules
   instant clones out on vSphere because a restored guest shares its
   parent's memory, identifiers and secrets. Here restoring is the only way
   to launch, so for this class banlieue accepts it, and the image contract
   carries the obligation: **per-instance identity, keys and entropy are
   created in the `/run` hook, never at build time.** This is ADR-0108's
   rule (guest software is the consumer's content) with a sharper edge.
   banlieue states plainly that it cannot verify it; the threat model
   records it as an accepted risk, with what was measured (the kernel random
   source is reseeded on restore; `boot_id`, uptime and anything made before
   the snapshot are shared).

2. **No vTPM.** `tpmEnabled`, `trustedBoot` and `firstBootSealing` are
   refused for this class at admission, as for Firecracker (ADR-0137). No EK
   is published; roadmap 18's isolation property does not apply.

3. **An endpoint, not an address; banlieue mints no access token.** The
   MicroVM's endpoint host name is published as an `ExternalDNS` address on
   the machine, the `VirtualMachine` and the claim. Reaching it needs a
   token from `CreateMicrovmAuthToken`, which is a broker's call (ADR-0097:
   mediatore), never banlieue's: the provider's role is not granted it.

4. **`GuestReady` is the service's `RUNNING` state.** A MicroVM reaches
   `RUNNING` only after its `/run` hook answered 200, so `RUNNING` already
   means "the guest accepted its payload and is ready" (ADR-0163's rule: a
   cloud's own ready handshake, no channel into the guest). banlieue does not
   probe the endpoint, which would need a token.

5. **Ownership without tags.** MicroVMs cannot be tagged, so ADR-0158
   Decision 4 applies to the **image**, not the MicroVM:
   - every MicroVM image banlieue publishes carries the ownership tags, and
     the provider's IAM grants run, get, suspend, resume and terminate only
     on images tagged for its own `Provider` (`aws:ResourceTag`);
   - each launch passes a `clientToken` derived from the machine's UID, so a
     retried launch returns the same MicroVM (measured), and the machine
     records the MicroVM ID it got;
   - every launch sets `maximumDurationInSeconds`, so a MicroVM banlieue lost
     track of costs at most its lifetime;
   - the orphan sweep (ADR-0158 Decision 5, from `banlieue-cloud`) lists the
     MicroVMs of the `Provider`'s own images and terminates any not yet
     `TERMINATED`, past the grace period, whose ID no live machine records.

6. **The 8-hour lifetime is a terminal reason, and pools budget for it.** A
   MicroVM that reaches its maximum duration is terminated by the service;
   the machine reports it with the reason `Expired`, never as a failure, and
   is not recreated in place. A `VirtualMachinePool` treats an expired
   member like a reaped one and refills; a warm member is recycled before it
   is too old to be useful, and a claim is never bound to a member with less
   life left than the claim's TTL.

7. **Suspended is a real, cheap state.** `desiredPowerState: Suspended` maps
   to `SuspendMicrovm` and back to `ResumeMicrovm` (about 1.1 s each,
   measured; suspended time costs snapshot storage, not compute, but still
   counts toward the 8 hours). A pool may keep its warm members suspended;
   ADR-0169 decides how a claim resumes one.

8. **Size lives on the image.** ADR-0160's mapping applies with a twist: a
   `VMClass` maps to a MicroVM size (baseline memory), and since the size is
   fixed when the image is built, banlieue publishes **one MicroVM image per
   `VMImage` and size** the `Provider` maps. A class with no mapping is not
   schedulable there, as on every cloud.

9. **A MicroVM `VMImage` is a build context, not a disk.** The guest is a
   container image built by the service on its managed base; banlieue's
   Kairos build, pre-lay, guest layers and sealing do not apply. The
   `VMImage` gains an explicit source for a build context (a Dockerfile and
   its content, pinned by digest) and the managed base image it builds on;
   roadmap 22's publish Job uploads the context and creates the image
   (ADR-0162, a third target). A base image that is deprecated or expiring is
   surfaced as a condition on the `VMImage` before it stops launches.

10. **Placement and capacity.** No zones: the `Provider` publishes one failure
    domain, the region. Capacity is the region's baseline-memory quota for
    the architecture (ADR-0161), less what running and suspended MicroVMs
    hold. Launches respect the account's `RunMicrovm` rate.

11. **Network.** Ingress is the service's HTTPS proxy only. Egress is the
    public internet unless the `Provider` maps a network class to a VPC
    egress connector, which is how ADR-0109's isolated sandbox network with
    proxy egress is built on this backend (measured: a connector into a
    subnet with no route out leaves the MicroVM no internet).

12. **Client and identity.** The Lambda MicroVMs API is REST-JSON signed as
    `lambda`; banlieue calls it through its first-party AWS client
    (ADR-0174), not the AWS SDK, and authenticates by workload identity
    federation (ADR-0159). Its key exchange is X25519 today, not the hybrid
    post-quantum group the rest of AWS offers: recorded as an accepted risk
    on a peer banlieue does not control (ADR-0181), revisited when the
    endpoint offers `X25519MLKEM768`.

13. **No watch.** The service has no event stream and `GetMicrovm` is
    eventually consistent, so the provider observes by bounded polling, as
    the EC2 provider does: a short requeue while a MicroVM is in a transient
    state, a long one when it is steady.

## Consequences

- A sandbox consumer gets a pool backend with nothing to rack or patch,
  members ready in about two seconds, and suspension at the cost of storage.
- The snapshot obligation moves to the image author, and banlieue can only
  document it. A careless image shares a key across every member: the
  accepted risk says so in the threat model, with a *Revisit when* (the
  service exposes a per-restore identity banlieue could check, or a
  generation counter the guest can read).
- Ownership is weaker than on EC2 or Azure: a MicroVM is found by image and
  recorded ID, not by its own tag. The bound on a lost MicroVM is its
  lifetime, never more than 8 hours.
- Images multiply by size, and each is billed for storage with a one-week
  minimum; a `Provider` should map only the sizes it needs.
- Base images expire on AWS's schedule, so a MicroVM `VMImage` needs a
  rebuild about every 90 days; the condition makes that visible.
- A second provider (after Firecracker) has no vTPM; `tpmEnabled` remains a
  property of the other classes.
- Roadmap 25's phases A to G proceed: ADR-0169 next.

## Alternatives considered

- **No-go: mediatore calls Lambda MicroVMs directly.** Simpler for this one
  backend, and possible, since the token is mediatore's anyway. Rejected
  because a consumer would then claim cloud sandboxes and on-premises
  sandboxes through two different models, and lose the pool's warm,
  claimed-once, released-by-deletion guarantees (ADR-0046, ADR-0047) on one
  of them.
- **Probe the endpoint for `GuestReady`.** Rejected: it needs a token
  banlieue should not mint, and `RUNNING` already follows the `/run` hook.
- **Track MicroVMs by a name or by CloudTrail.** Rejected: no name field
  exists, and CloudTrail records MicroVM operations only as opt-in data
  events.
- **One image for every size, resized at launch.** Not possible: the launch
  takes no size.
