<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0169: The Lambda MicroVM InfraMachine, its image and its pools

- **Status:** Accepted
- **Date:** 2026-12-05
- **Amended:** 2026-12-05 (Decision 1: the Lambda endpoint is `connection.endpoint`; Decision 2: no class lifetime field yet; Decision 7: image ARNs use `:` and the provider also gets `ListTags` and `GetMicrovmImageVersion`; Decision 3: idle auto-resume and a lost launch response; Decision 6: the quota code is configuration)
- **Deciders:** Erick Bourgeois
- **Related:** Implements [ADR-0168](0168-lambda-microvms-as-a-sandbox-pool-backend.md)
  (roadmap 25 phases A to F). Follows the cloud shape of
  [ADR-0158](0158-shape-of-a-cloud-provider-class.md) to
  [ADR-0163](0163-guestready-on-a-cloud.md) and the EC2 InfraMachine of
  [ADR-0174](0174-ec2-inframachine-and-a-first-party-aws-client.md);
  extends [ADR-0046](0046-virtualmachinepool.md) and
  [ADR-0047](0047-virtualmachineclaim.md) for members with a lifetime.

## Context

ADR-0168 decided that a `lambda-microvms` provider class runs sandbox pool
members as AWS Lambda MicroVMs, and answered how each difference from the
other backends is handled. This ADR fixes the types, the provider's
behaviour, what the class refuses, and the two changes pools need.

## Decision

### 1. The provider class and the `Provider` connection

The class is `lambda-microvms`, deployment `Managed` (ADR-0158 Decision 2).
`Provider.spec.connection.lambdaMicrovms` holds:

| Field | Meaning |
| --- | --- |
| `region` | The region; the `Provider`'s only failure domain |
| `roleArn` | The provider's role, assumed by web identity (ADR-0159) |
| `architecture` | `arm64` or `amd64`: every image this `Provider` publishes and every MicroVM it runs |
| `stsEndpoint`, `serviceQuotasEndpoint` | Optional, pinned to the region (as `connection.ec2`); the Lambda endpoint is `connection.endpoint`, as the EC2 endpoint is for `ec2` |
| `executionRoleArn` | Optional role passed to each MicroVM; absent means the guest has no AWS credentials (the default) |
| `kmsKeyArn` | Optional customer-managed key for images and run payloads |
| `idlePolicy` | Optional: `maxIdleSeconds` (at least 60), `autoResume` and `suspendedSeconds` (unset: the machine's maximum duration is sent, since the service ends an idle MicroVM at once when sent 0, measured 2026-12-27); absent means a MicroVM never suspends on its own |
| `extraTags` | Tags added to every image (ADR-0158 Decision 4 keys reserved) |
| `publisher` | `roleArn`, `stagingBucket` and `buildRoleArn` for the publish Job (ADR-0162 Decision 1) |

`spec.capabilities.instanceSizes` maps a `VMClass` to a **size**, the
baseline memory in MiB: `512`, `1024`, `2048`, `4096` or `8192` (vCPU follows
memory, half a vCPU per GiB, bursting to four times both). The class's
`cpus` and `memoryMiB` must fit the size's peak; a mapping that does not fit
is refused on the `Provider`. `networkClasses` map a network class to a VPC
egress network connector ARN (`target`); a `VirtualMachine` with no network
class gets the service's default (internet egress).

### 2. The InfraMachine: `LambdaMicrovmMachine`

`LambdaMicrovmMachine` (short name `lmvm`) and
`LambdaMicrovmMachineTemplate`, in `infrastructure.banlieue.io/v1alpha1`,
satisfying the CAPI v1beta2 InfraMachine contract (non-negotiable 2).

**Spec**, written by the controller from the `VirtualMachine`, the class and
the image's row for this `Provider`:

| Field | Source |
| --- | --- |
| `providerRef`, `failureDomain` | Placement (the region) |
| `providerID` | Set once by the provider: `lambda-microvms:///<region>/<microvmId>` |
| `imageArn`, `imageVersion` | The `VMImage` row's entry for the class's size |
| `size` | The mapped size (MiB) |
| `runHookPayload` | `VirtualMachine.spec.userData`, at most 4096 characters |
| `maximumDurationSeconds` | 1 to 28800, default 28800; `VMClass` has no lifetime field yet, so the controller writes the default until one is decided |
| `egressNetworkConnectors` | From the network class mapping, at most one default route |
| `desiredPowerState` | `PoweredOn` or `Suspended` |

**Status**: `initialization.provisioned`, `addresses` (one `ExternalDNS`, the
endpoint host), `microvmId`, `state` (the service's, as last read),
`stateReason`, `startedAt`, `expiresAt` (`startedAt` plus the maximum
duration), `terminationReason`, `observedPowerState`, `createFailures`,
`conditions`, `observedGeneration`.

`terminationReason` is `Expired` (the maximum duration was reached),
`Deleted` (banlieue terminated it), `RunHookFailed` (it went from `PENDING`
to terminating without reaching `RUNNING`) or `Failed` (anything else, with
the service's `stateReason` in the condition message). A terminated machine
is never relaunched in place: the `VirtualMachine` reports the reason and its
owner (a pool, or a person) decides.

### 3. Lifecycle

- **Launch:** `RunMicrovm` with `clientToken` = a hash of the machine's UID
  (so a retry is the same MicroVM, ADR-0168 Decision 5), the spec's fields,
  the `Provider`'s execution role, key and idle policy. The returned ID is
  recorded at once. A launch is paced to the account's rate (5 per second by
  default) per provider process.
- **Observe:** `GetMicrovm` by recorded ID: every few seconds while
  `PENDING`, `SUSPENDING` or `TERMINATING`, every minute while steady. A
  `ResourceNotFound` for a recorded ID means terminated and gone.
- **`GuestReady`:** `True` when the state is `RUNNING` (it follows a
  successful `/run`), and stays true across a suspend: a suspended member is
  ready, not broken. `observedPowerState` is `PoweredOn` or `Suspended`.
- **Power:** a `desiredPowerState` of `Suspended` on a `RUNNING` MicroVM calls
  `SuspendMicrovm`; `PoweredOn` on a `SUSPENDED` one calls `ResumeMicrovm`.
  A MicroVM resumed by its idle policy (traffic) is simply observed. With
  `autoResume` on, a MicroVM the idle policy suspended counts as
  `PoweredOn` and banlieue does not resume it, or every idle suspend would
  be undone; without `autoResume`, banlieue resumes it.
- **Delete:** `TerminateMicrovm` (idempotent), then the finalizer comes off
  when the state is `TERMINATED` or the ID is gone. A launch whose response
  was lost before the ID was recorded is left to the sweep: the MicroVM has
  no tags to find it by, and launching again to learn the ID could start
  one.
- **Errors:** `ServiceQuotaExceeded` and `InsufficientCapacity` are recorded
  as create failures with the shared back-off (ADR-0158 Decision 7); there is
  no zone to skip, so the `VirtualMachine` reports the capacity condition and
  waits. Throttling honours the service's `retryAfterSeconds`.

### 4. What the class refuses

At admission (a `ValidatingAdmissionPolicy` on the controller's resolved
inputs, and again by the provider): a `VMClass` with `tpmEnabled`, a
`VMImage` with `trustedBoot` or `firstBootSealing`, any image source other
than a MicroVM build context or a `Template`, a `userData` over 4096
characters, disks beyond the size's own, static addresses, and a
`VirtualMachineMove`. Each refusal names the field and the class.

### 5. The MicroVM image

`ImageSourceKind` gains **`BuildContext`**: `ref` is the context, a zip with a
`Dockerfile` at its root, either an OCI artifact by digest or an HTTPS URL with
`checksum` (both pinned, never a tag). The source carries `microvm`:
`baseImage` (the managed image name, such as `al2023-1`) and
`baseImageVersion` (pinned), the hook `port`, the runtime hooks it enables
(`run`, `suspend`, `resume`, `terminate`) and `readyTimeoutSeconds`.

The `lambda-microvms` provider's `VMImage` reconciler starts a publish Job per
`Provider` (ADR-0162 Decision 1, a third target): it fetches the context,
verifies its digest, uploads it to `stagingBucket` under its digest, and for
each size the `Provider` maps creates (or, on a new digest, updates) one
MicroVM image named from the `VMImage` and the size, tagged with the ownership
tags and `banlieue-source-sha256`. It waits for the version to be
`SUCCESSFUL` and records, on the `VMImage`'s row, one entry per size: image
ARN, version, source digest, base version. A rebuilt context is a new
**version** of the same image, never an overwrite; superseded versions are
deleted when no machine runs them, and the image itself when the `VMImage`
goes (finalizer `banlieue.io/vmimage-lambda-microvms`). A `Template` source
names an existing image by ARN and is never deleted.

The reconciler also reads the base image's versions: a pinned base that is
`DEPRECATED` sets the condition `BaseImageDeprecated` on the `VMImage`, one
that is `RECALLED` or gone sets `BaseImageUnavailable` and the row stops
being ready.

### 6. Ownership, sweep and capacity

As ADR-0168 Decision 5: images carry the tags; MicroVMs are found by the
recorded ID; the sweep, from `banlieue-cloud`, lists MicroVMs by each of the
`Provider`'s own images and terminates those no live machine records, past
the grace period. Capacity is published on the region's failure domain: the
baseline-memory quota for the architecture (Service Quotas) less the baseline
memory of every MicroVM not terminated in the account, read by `ListMicrovms`.
The quota's code is not documented, so it is provider configuration, one
per architecture; with none set, no capacity is published and the
`Provider` says why.

### 7. IAM, least privilege

- **Provider:** `RunMicrovm`, `GetMicrovm`, `SuspendMicrovm`,
  `ResumeMicrovm`, `TerminateMicrovm` on `microvm-image:*` with
  `aws:ResourceTag/banlieue-provider` equal to its own `Provider`;
  `ListTags` and `GetMicrovmImageVersion` on the same images (to find its
  own images by tag and size what runs); `ListMicrovms`,
  `ListMicrovmImages`, `ListManagedMicrovmImageVersions` (no resource); `PassNetworkConnector` on the mapped connectors only;
  `iam:PassRole` for the execution role only when one is set; the quota read.
  **Never** `CreateMicrovmAuthToken` or `CreateMicrovmShellAuthToken`.
- **Publisher:** create, update and delete images and versions with
  `aws:RequestTag`/`aws:ResourceTag` on its `Provider`; read and write its
  staging prefix; `iam:PassRole` for the build role to
  `lambda.amazonaws.com`.
- **Build role:** trusted by `lambda.amazonaws.com`, may read the staging
  prefix and write its own build logs.

The documents live in `deploy/provider-lambda-microvms/iam/`, split into
setup and runtime with one permissions boundary, as for EC2.

### 8. Pools: lifetime and suspended warm members

Two additions to `VirtualMachinePool` and `VirtualMachineClaim`, general but
used first here:

- **A member with a lifetime.** `VirtualMachine.status.expiresAt` mirrors the
  infrastructure's (empty on classes without one). A pool treats a member
  whose machine is terminated with `Expired` like a reaped member and
  refills. A pool recycles an unclaimed member when its remaining life is
  under `spec.minRemainingLifetimeSeconds` (default 3600 when members have a
  lifetime). A claim is bound only to a member whose `expiresAt` is at least
  its TTL away; with none, it waits, as for no member.
- **Suspended warm members.** No new pool field: with the `Provider`'s
  `idlePolicy` set and `autoResume` on, a warm member suspends itself after
  `maxIdleSeconds` and the broker's first request resumes it (the service
  holds the request through the resume). Its `GuestReady` stays true, so the
  pool counts it as available.

## Consequences

- One new InfraMachine kind and template, one connection block, one source
  kind and its attributes, one row block on `VMImage`, two status fields
  (`expiresAt` on the machine and the `VirtualMachine`), one pool field:
  `regen-crds` and examples.
- The AWS client gains a REST-JSON surface beside its EC2 Query one, sharing
  signing, credentials and TLS (ADR-0170, ADR-0174).
- A pool of MicroVMs churns every few hours by design; its metrics should
  show recycled and expired members apart from failures.
- Threat model: a new provider identity and a publisher, a new external API
  (classical key exchange), an untaggable resource class, the snapshot risk,
  and the absence of a token grant: walked in its pass.

## Alternatives considered

- **Size on the machine, one image for all sizes.** Not possible: the launch
  takes no size (ADR-0168 Decision 8).
- **A pool field for "warm members suspended".** Rejected: the service's idle
  policy already does it, and resumes on the broker's first request without
  banlieue in the path.
- **Relaunch an expired machine in place.** Rejected: a sandbox is used once
  (ADR-0046); a new member is the pool's job.
