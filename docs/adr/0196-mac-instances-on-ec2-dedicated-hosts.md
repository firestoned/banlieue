<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0196: Mac instances on EC2 Dedicated Hosts

- **Status:** Proposed
- **Date:** 2026-12-19
- **Deciders:** Erick Bourgeois
- **Amended:** 2026-12-26 (Decisions 1, 3 and 5: the recorded AMI
  architecture, the `osFamily` check, waiting for a new host, and the
  scheduling reasons, as built); 2026-12-28 (Decisions 7 and 8, from the
  first live run: `GuestReady` is the instance status check, and IMDS stays
  on); 2026-12-29 (Decision 5: when the reason is `MacHostLimitReached`);
  2027-01-01 (Decision 3: an error code never gives a host up)
- **Related:** Roadmap 28 (macOS on EC2 Mac instances), which first reserved
  ADR-0194 for this decision. Extends
  [ADR-0174](0174-ec2-inframachine-and-a-first-party-aws-client.md) (the
  `EC2Machine`, its lifecycle and `banlieue-aws`),
  [ADR-0161](0161-capacity-on-a-cloud-is-quota.md) (capacity on a cloud is
  quota) and [ADR-0163](0163-guestready-on-a-cloud.md) (`GuestReady` on a
  cloud). Applies [ADR-0158](0158-shape-of-a-cloud-provider-class.md)
  (ownership tags), [ADR-0160](0160-a-vmclass-becomes-an-instance-size-by-explicit-mapping.md)
  (size mapping) and
  [ADR-0173](0173-an-allocation-failure-re-places-the-machine-in-another-zone.md)
  (re-placement). Parallels [ADR-0167](0167-nitrotpm-and-the-ek-public-key.md)
  and [ADR-0187](0187-nitro-enclaves-on-ec2.md), the class's other optional
  capabilities.

Implemented in part by roadmap 28: phases A to E are written and unit tested.
Its phase 0 answers the questions at the end, on live hosts, before this ADR
is Accepted; it started on 2026-12-28 and is under way.

## Context

Users need individual macOS machines that build and sign an iOS app. Each is
one `VirtualMachine`, applied from Git, kept for months or made for a day.
AWS offers Macs as EC2 instances, so the `ec2` class is the place for them,
but a Mac breaks an assumption that class is built on: that an instance is
the thing that costs money, and that banlieue controls its whole life.

What AWS documents, and what read-only queries showed (2026-12-19):

1. **A Mac runs only on a Dedicated Host, one instance per host.** The host
   is allocated and released by separate calls (`AllocateHosts`,
   `ReleaseHosts`).
2. **The host is what AWS bills**, per second, from allocation to release,
   and it cannot be released in its first 24 hours. In `ca-central-1` an
   On-Demand `mac2-m2` host is US$0.979 an hour: about US$23.50 at least, and
   about US$715 for a 730-hour month.
3. **Stopping or terminating a Mac scrubs its host**: up to 4.5 hours on
   Apple silicon. The host is `pending` and unbilled meanwhile, and nothing
   can start on it.
4. **`ca-central-1` offers one Mac type, `mac2-m2.metal`**, in two zones. It
   reports architecture `arm64_mac` and has no NitroTPM.
5. **The number of hosts is an account quota** (`L-B90B5B66`, 0 by default),
   separate from the On-Demand vCPU quota that ADR-0161 publishes.
6. **IAM can tie `AllocateHosts` to a type, a quantity and tags, but cannot
   limit how many hosts exist.** `RunInstances` has no Dedicated Host
   resource, so IAM cannot restrict which host a launch lands on either.

What banlieue does today that this touches:

- The launch's client token is derived from the machine's UID and the zone
  (`client_token_for`), and EC2 refuses a reused token with different
  parameters.
- The orphan sweep and the finalizer find what they own by tag; a status
  field is never evidence of ownership.
- When a `Provider` is deleted, the operator deletes its provider Deployment
  at once (`cleanup` in `crates/banlieue-operator/src/reconciler/provider.rs`).
  Nothing is left running that could release a host later.
- A cloud `Provider`'s `capacity.cpus` is vCPU quota headroom, and the
  scheduler charges every VM's vCPUs to it.

## Decision

### 1. A Mac is a capability of the `ec2` class

No new provider class, controller or CRD. A `VMClass` becomes a Mac when the
`Provider` maps it to a Mac instance type (ADR-0160), and the machine is an
ordinary `EC2Machine`.

- `VMImage.spec.osFamily` gains `macos`. A macOS image is a `Template`: an
  AMI made outside banlieue. Its `arm64_mac` architecture is recorded as
  such and never treated as Linux `arm64`.
- The provider publishes `macVmClasses` per failure domain, beside
  `tpmVmClasses`. A macOS image is placed only on a class in that list, and
  any other image never is. An unpublished list refuses a macOS image, as an
  unpublished `tpmVmClasses` refuses a TPM.
- A `tpmEnabled` class on a Mac type is already refused in scheduling,
  because the type is absent from `tpmVmClasses`. Admission cannot make this
  check: the type is a per-`Provider` mapping.
- *Amended 2026-12-26.* The AMI's `arm64_mac` is recorded in its own type,
  `Ec2ImageArchitecture`, so `VMImage.spec.architecture` stays `amd64` or
  `arm64`. An Intel macOS AMI (`x86_64_mac`) is refused: `ca-central-1` offers
  Apple silicon only, and one `macVmClasses` list cannot tell the two apart.
  An image whose `osFamily` and AMI disagree is refused as
  `AmiOsFamilyMismatch`, before it can cost a host. The scheduling reasons
  are `MacTypeRequired` (a macOS image on another type) and
  `MacImageRequired` (another image on a Mac).

### 2. banlieue owns the hosts, and the `Provider` caps them

The EC2 provider allocates and releases hosts. No operator, pipeline or
second tool is involved.

- **`spec.connection.ec2.maxHosts`** is the most hosts this `Provider` may
  hold at once, in any state, scrubbing included. Unset or 0 means no Macs.
  It has no default, since each allocation costs at least 24 hours.
- **A host belongs to the `Provider`, not to the machine it was allocated
  for**, because it outlives that machine and may serve another. It carries
  the four ownership tags, with owner kind `Provider` and the `Provider`'s
  UID. The instance sweep judges only `EC2Machine` owners, so it never
  touches one.
- **The settings are fixed**: quantity 1, auto-placement off (an instance
  that names no host can never land on ours), host recovery off, and host
  maintenance off, since either of the last two lets AWS move a Mac to a
  replacement host that banlieue did not choose. IAM has no condition key for
  host maintenance, so only the client enforces that one.
- **A host without this `Provider`'s tags is never used or released**,
  whatever a status says.
- Lowering `maxHosts` stops new allocations. It never evicts a machine.

### 3. Allocate, assign, launch: safe against races and restarts

`EC2Machine.status` gains `hostID`, the host assigned to the machine. A
machine that needs a host goes through these steps:

1. Take the `Provider`'s host lock, held in the leader process. Steps 2 and
   3 happen under it, so two machines cannot take one host and the count
   cannot overshoot.
2. Read the hosts with `DescribeHosts`, which filters on a tag's key only, so
   the client compares the value. A host is **free** when it is ours,
   `available`, carries no instance, and no live `EC2Machine` names it.
3. Assign a free host in the machine's zone. If there is none and the
   `Provider` holds fewer than `maxHosts`, allocate one. Write `hostID` to
   status before going on.
4. Launch onto that host by ID, with the existing hardening unchanged.

A scrubbing host does not delay a machine while there is room for another.
At the limit, the machine waits. Of several free hosts, the most recently
allocated is used, so the older ones stay empty and reach their release
sooner.

Two gaps close under the same lock. EC2 lists a new host a moment after
`AllocateHosts` returns, so the lock remembers the hosts it allocated until
`DescribeHosts` lists them, in any state, and counts them as held. A machine
writes `hostID` a moment after it is given a host, so the lock also counts a
host it handed out as assigned for ten minutes, or until a machine's status
names it. Without the first a second machine could pass `maxHosts`; without
the second a release pass could take the host in between.

*Amended 2026-12-26.* A machine launches only on a host `DescribeHosts` shows
`available`. One allocated under 30 minutes ago that is not listed yet, or is
still `pending`, is waited for: giving it up would allocate, and bill, a second
host for one machine. An older `pending` host is being scrubbed and is given up
as above. Phase 0 measures how long a new host takes.

*Amended 2027-01-01.* **An error code never gives a host up.** When EC2
refuses a launch or a start because of the host named
(`InsufficientCapacityOnHost`, `IncompatibleHostRequirements`,
`UnavailableHostRequirements`, `UnsupportedInstanceTypeOnHost`,
`ZonesMismatched`, `InvalidHostState`), the provider reads `DescribeHosts`
again and gives the host up only if that shows why: an instance other than
the machine's on it, a scrub, a release, or another type or zone. Otherwise
it keeps the host and tries again. Before, the code alone cleared `hostID`; a
new host that refused and then showed `pending` was replaced, and billed, by
a second. AWS documents each code in one sentence and two of them do not say
whether waiting would do. A free host of another Mac type is no longer
assigned: EC2 would refuse it every time.

The machine's `HostAssigned` condition says where it is: `AllocatingHost`,
`HostScrubbing` (at the limit, with a host in the zone being scrubbed),
`AwaitingHost` (at the limit, every host in use) or `True`. The launch itself
stays on `VMCreated`, as for every other instance.

- **The launch token covers the UID, the zone and the host.** With today's
  token, a second try on another host would be refused as a mismatch. The
  lookup by ownership tag still runs first, so a lost response is adopted
  and never launched twice.
- **The allocation token covers the machine's UID, the zone and an attempt
  number** written to status before the call. A retry after a lost response
  repeats the token; a new allocation months later does not.
- **If two leaders overlap briefly**, the worst case is hosts above
  `maxHosts`, bounded by the AWS quota. They carry our tags, so they are
  counted, reused and released like any other.
- **A zone with no Macs to give** is reported as `ZoneUnavailable`, and the
  controller re-places the machine (ADR-0173). An exhausted host quota is
  `QuotaExceeded`.

### 4. Empty hosts are released as soon as AWS allows

The `Provider` reconcile releases a host when it is ours, `available`,
empty, unassigned, and at least 24 hours past the allocation time AWS
reports. It schedules itself for that moment instead of waiting for a slow
poll, and works from `DescribeHosts` alone, so a restart loses nothing.
Until then an empty host may take another machine. No host is kept warm on
purpose. `ReleaseHosts` answers HTTP 200 for a host it did not release and
gives the reason in the body, so only an answer that lists the host as
released counts.

**A `Provider` that holds hosts cannot finish being deleted.** The EC2
provider puts its own finalizer, `banlieue.io/ec2-hosts`, on the `Provider`
before its first allocation and removes it once no host is left. The
operator keeps the provider's workload running while that finalizer is
present. Deleting a `Provider` can therefore take more than a day, and a
condition says which hosts it is waiting for and until when. Without this, a
host would bill with nothing left to release it.

A machine's own deletion does not wait for its host. Its finalizer ends when
the instance and volumes are gone, as today.

Adding the finalizer needs `patch` on `providers`, and the EC2 provider's
ClusterRole is bound cluster-wide. An admission policy,
`deploy/admission/provider-ec2-hosts-finalizer.yaml`, therefore lets a
provider's ServiceAccount change nothing on a `Provider` but this one
finalizer. The finalizer is added from a fresh read before each allocation,
and removed from a fresh read once no host is held, so a stale copy can
neither skip it nor put back a finalizer another component removed. A pass
that cannot list the `EC2Machine`s releases nothing, since every assignment
missing from the list would read as free.

### 5. Capacity is hosts, not vCPUs

- Each failure domain that offers a Mac type publishes, in its `capacity`,
  `macHosts.free`, the free hosts in that zone, and `macHosts.allocatable`,
  how many more may be allocated: the smaller of the room under `maxHosts` and the room under the
  AWS quota. The second figure is shared by all zones and counted once.
  The room under the quota subtracts only this `Provider`'s hosts:
  `DescribeHosts` is read by tag, so hosts others hold in the account are
  not seen, and an allocation AWS then refuses is reported as
  `QuotaExceeded` on the machine.
- A Mac zone whose hosts are not read (`maxHosts` 0, or the read failed)
  publishes `macHosts` 0 and 0, never nothing, so it is never read as
  unbounded.
- **Macs are left out of the vCPU arithmetic on both sides**: the provider
  does not count Mac instances against the On-Demand quota, and the
  scheduler does not charge a Mac VM's vCPUs to `capacity.cpus`. Otherwise
  each Mac would take 8 vCPUs from Linux machines that never compete with it.
- **A zone with a free host is preferred over spreading.** Spreading would
  allocate a second host while a paid one sits empty.
- With neither free nor allocatable hosts, a new VM stays unscheduled with
  reason `MacHostLimitReached`. The message counts the hosts in use and
  scrubbing. The `Provider` stays Ready, as with any used-up quota.
  *Amended 2026-12-29:* zones the VM's own selector leaves out do not hide
  this reason (ADR-0187 Decision 2).
- *Amended 2026-12-26.* The scheduler subtracts Macs it has placed that are
  not provisioned yet, first from their zone's free hosts, then from the
  shared `allocatable`. A Mac that already has its host can be counted twice
  until it is provisioned, so a VM may wait a little longer than it must;
  the limit is never passed.

### 6. `PoweredOff` parks the Mac; `PoweredOn` finds it a host

- **`PoweredOff`** stops the instance and keeps its disk. Once it is
  `stopped`, `hostID` is cleared and Decision 4 applies to the host. After
  the release only EBS is billed.
- **`PoweredOn`** assigns a host as in Decision 3, but **only in the
  machine's own zone**, because the disk cannot leave it. It then points the
  instance at the host with `ModifyInstancePlacement` and starts it.
- **If no host can be had, the machine waits**, with `Ready=False` and
  reason `AwaitingHost`. It is never re-created elsewhere, which would lose
  the disk. ADR-0173 already guarantees this: a machine that was once
  provisioned is not re-placed.
- A parked Mac holds no host and does not count against `maxHosts`, so a
  `PoweredOn` may have to wait behind other machines. This is the price of
  not paying for it while it is off.

Parking saves nothing in a host's first 24 hours, and a Mac started again
soon after a stop usually needs a different host, since its old one is being
scrubbed.

### 7. `GuestReady`: the console line if a Mac has one

The signal stays ADR-0175's ready line on the console, if phase 0 shows that
a process in macOS can write to what `GetConsoleOutput` returns.

If it cannot, then **for macOS images only** `GuestReady=True` comes from
EC2's instance status check, with its own reason, `InstanceReachable`. This
is a weaker promise, and an exception to ADR-0163 Decision 2: it shows that
the system booted and answers on the network, not that user data ran. The
guide says so, and this ADR is amended with the result.

User data is run by AWS's `ec2-macos-init`, not cloud-init. Turning IMDS off
after `GuestReady` (ADR-0174 Decision 3) applies to a Mac unless phase 0
shows that it stops one from booting again. Under the weaker signal, IMDS
could be turned off before user data has been read, so that combination is
not allowed until phase 0 shows it is safe.

*Amended 2026-12-28, from the first live run* (macOS 26.7.4 on
`mac2-m2.metal`, `ca-central-1`): **the fallback applies, and IMDS is never
turned off on a Mac.**

- `GetConsoleOutput` stayed empty after a root process wrote to
  `/dev/console`, to each of the eight PCI serial ports and to the system
  log, and `GetConsoleScreenshot` refuses the instance type. A write to
  `/dev/cu.debug-console` blocks for good and stalls user data.
- So `GuestReady=True` on a Mac has reason `InstanceReachable` and comes from
  the *instance* status check of `DescribeInstanceStatus` being `ok`. It is
  sticky, like the ready line. The console is not read.
- `ec2-macos-init` read user data with IMDSv2 required and a hop limit of 1.
- With IMDS off, a restarted Mac booted and answered SSH, but
  `ec2-macos-init` waited for its instance ID from IMDS, retrying for up to
  600 seconds, before the modules it runs on every boot (SSH hardening and
  the network set-up among them). When it gave up, it started again and
  waited again. The status check turned `ok` all the same. The provider therefore leaves IMDS on: ADR-0174 Decision 3's "IMDS off
  after `GuestReady`" does not apply to a Mac. IMDSv2 and the hop limit of 1
  still do.
- The cost: any process on the Mac can read the user data for the life of
  the instance. A Mac's user data must carry no long-lived secret, signing
  keys above all.

### 8. A separate, minimal IAM policy

`deploy/provider-ec2/iam/runtime/provider-mac.json` is attached only where
Macs are used. `provider-ec2.json` does not change.

| Action | Allowed only when |
| --- | --- |
| `ec2:AllocateHosts` | type `mac2-m2.metal`, quantity 1, auto-placement and host recovery off, the `Provider`'s tag set, no unexpected tag key |
| `ec2:CreateTags` on a host | part of that `AllocateHosts` call |
| `ec2:ReleaseHosts` | the host carries the `Provider`'s tag |
| `ec2:ModifyInstancePlacement` | the instance and the host both carry the `Provider`'s tag |
| `ec2:DescribeHosts`, `ec2:DescribeInstanceStatus` | in the `Provider`'s region; AWS allows no narrower scope (the second added 2026-12-28, for Decision 7) |

`ec2:ModifyHosts` is not granted. The number of hosts is limited by
`maxHosts` in the controller and by the AWS quota behind it. Sites should
raise the quota no further than they are willing to pay for.

## Consequences

- One `VirtualMachine` in Git is enough to get a Mac. The same object
  covers a standing machine, an on-demand one and a parked one.
- **Creating a `VirtualMachine` can now spend at least US$23.50**, and
  deleting it does not stop the spending at once. Anyone who can create a VM
  of a Mac class can cause this, up to `maxHosts`. The threat model gains
  that row.
- banlieue manages something that outlives the object that caused it, which
  no cloud provider here does today for a billed resource. Decision 4's
  finalizer is the part that must not be wrong.
- The operator learns to wait for another component's finalizer. This
  changes `Provider` deletion for `ec2` `Provider`s that hold hosts, and for
  no others.
- A delete followed by a create normally uses two hosts, so two 24-hour
  minimums, unless `maxHosts` makes the second machine wait up to 4.5 hours.
  The guide recommends one longer-lived Mac over one per build.
- Additions: `osFamily: macos`, `maxHosts`, `macHosts` and `macVmClasses` on
  the failure domain, `hostID` and the attempt number in `EC2Machine.status`,
  the `HostAssigned` condition, the reasons `MacHostLimitReached` and
  `InstanceReachable`, one finalizer, one IAM policy, the `DedicatedHosts`
  condition and `banlieue_ec2_dedicated_hosts` gauge on the `Provider`, and
  `patch` on `providers` for the EC2 provider, confined by an admission
  policy to that finalizer.
- The live suite is run by hand: each newly allocated host costs a day.

## Alternatives considered

- **A new provider class for Macs.** Rejected: credentials, network,
  volumes, tags and the instance API are the same. Only placement and the
  guest differ.
- **Hosts allocated by an operator or a pipeline, and named to banlieue.**
  Rejected by the maintainer: an on-demand Mac must need nothing but the
  `VirtualMachine`.
- **A `DedicatedHost` CRD.** Rejected for now: nobody would create or edit
  one, and it would copy what AWS and the tags already say. Revisit if hosts
  are ever shared between `Provider`s or reserved by name.
- **The machine owns its host and its finalizer releases it.** Rejected:
  deletion would hang for up to a day, and no other machine could use the
  hours already paid for.
- **Leave hosts for an administrator to release.** Rejected: one forgotten
  host costs about US$715 a month.
- **Refuse `PoweredOff`.** Rejected: releasing the host while the disk is
  kept is the only way to keep a configured Mac without paying for it.
- **Keep the host while `PoweredOff`**, for a faster start. Rejected: it
  saves nothing, and the start still waits for the scrub.
- **AWS host resource groups** (License Manager), which allocate and release
  hosts themselves. Not chosen: they bring another service and its
  permissions, and move the spending limit out of the `Provider`. Not
  evaluated further.
- **Auto-placement on**, letting EC2 choose the host. Rejected: any Mac
  launch in the account could take a host banlieue is paying for, and IAM
  cannot prevent it.

## What phase 0 must answer before this is Accepted

Each item names the decision it can change.

1. Does a stopped Mac start on a **different** host with its disk and users
   intact? If not, Decision 6 falls and `PoweredOff` is refused for a Mac.
   **Yes, 2026-12-28.** Stopping took 9 m 20 s, and SSH answered 5 m 33 s
   after `PoweredOn`. The first host was scrubbed for 1 h 39 m, the second,
   after a delete, for 1 h 43 m; a Mac then launched on a scrubbed host.
2. Can a macOS process write to the console output? (Decision 7) **No,
   2026-12-28.**
3. Does `ec2-macos-init` read user data with IMDSv2 required and a hop limit
   of 1, and does a Mac restart cleanly with IMDS off? (Decision 7) **It
   reads it; it does not restart cleanly, 2026-12-28.**
4. Does `AllocateHosts` return the same host for a repeated client token,
   and for how long? (Decision 3)
5. Which error codes mean "no Macs in this zone", "host quota reached" and
   "host already taken"? `banlieue-aws` now maps the documented ones
   (`InsufficientHostCapacity`, `HostLimitExceeded` and Decision 3's six
   codes about one host), which a live run must confirm. AWS documents no code for a release before 24 hours or for a Mac
   launched without a host. (Decision 3)
6. Can a host be released while it is being scrubbed? If so, Decision 4
   need not wait for `available`.
7. Does a Mac instance count against the On-Demand vCPU quota? Decision 5
   assumes it does not.
8. Does every condition in Decision 8 refuse what it should? The run uses
   this policy, never an administrator's. **In IAM's policy simulator, yes,
   2026-12-28**; no refusal has been tried against EC2 itself.

## References

Read 2026-12-19:

- [Amazon EC2 Mac instances](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ec2-mac-instances.html)
- [Stop or terminate your Amazon EC2 Mac instance](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/mac-instance-stop.html)
- [Amazon EC2 Dedicated Hosts](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/dedicated-hosts-overview.html)
- [ec2-macos-init](https://github.com/aws/ec2-macos-init)
