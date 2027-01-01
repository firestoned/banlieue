# 28: macOS on EC2 Mac instances

> **Goal.** A `VirtualMachine` on an `ec2` `Provider` can be a macOS
> instance: an EC2 Mac instance on an EC2 Dedicated Host, booted from an AWS
> macOS AMI, configured by its user data and reported `GuestReady` like any
> other guest. Mac is a capability of the `ec2` class, not a new provider
> class.
>
> **Stop condition.** In `ca-central-1`, a `VirtualMachine` whose `VMClass`
> maps to `mac2-m2.metal` and whose `VMImage` names a macOS AMI is launched
> on a Dedicated Host that banlieue allocated for it, applies its user data,
> reaches `GuestReady`, accepts SSH, and builds and signs a sample iOS app.
> Applying that one `VirtualMachine` from Git is all a user does. At the
> `Provider`'s host limit, the next machine stays unscheduled with a reason
> that says so. Deleting a machine leaves its host reported as scrubbing and
> counted as no capacity until AWS returns it to `available`; a new machine
> then lands on it, or banlieue releases it once its 24 hours are over. No
> host is left billing with no machine, and no VM is created outside Canada.
>
> **Status (2026-12-26): ADR-0196 Proposed; phases A to E (the client and
> its fake, the API, host lifecycle, the machine, scheduling) written and
> unit tested; the host quota is raised to 2; nothing run live. With
> `maxHosts` above 0 and `provider-mac.json` attached, a `VirtualMachine` of
> a Mac class now allocates a host that bills.**
> Feasible on AWS, not on Azure (next section). Depends on roadmap 24 (done).

Baseline when written: `3c1b148a` (2026-12-19). The decision is
[ADR-0196](../../docs/adr/0196-mac-instances-on-ec2-dedicated-hosts.md),
Proposed until phase 0's live answers are in. (This roadmap first reserved
ADR-0194, which another decision took.)

## Use case

One or more **individual** macOS instances that build, test and sign an iOS
app. Each is its own `VirtualMachine` on its own Dedicated Host, not a warm
pool member. A user asks for one through a self-service tool:

```
self-service CLI -> Git -> FluxCD ResourceSet -> VirtualMachine (Mac VMClass)
                                                       |
              EC2Machine (EC2 controller) -> Dedicated Host -> Mac instance
```

The `VirtualMachine` is the whole interface: its `VMClass` maps to
`mac2-m2.metal` and its `VMImage` names the macOS AMI. Nobody allocates a
host by hand or with another tool: the **existing EC2 controller**
(`banlieue-provider-ec2`) allocates the host, launches the Mac through the
same `EC2Machine` as any other instance, and releases the host. There is no
new provider, controller or CRD. A standing Mac and an on-demand one are the
same object, kept for months, deleted after a day, or parked with
`PoweredOff` between bursts of work:

| Lifetime of the `VirtualMachine` | Cost per Mac, before EBS |
| --- | --- |
| A build or a working day | About US$23.50 for the first 24 hours, then US$0.979 an hour until the host is released |
| Kept all month | About US$715 |
| Kept but `PoweredOff` | Nothing once the host is released |

Several builds in one day should share one instance: a delete starts the
scrub, which can make the host unusable for up to 4.5 hours.

Being applied by Flux adds four requirements:

- **Slow is not failed.** A launch takes 6 to 20 minutes plus the host
  allocation, and longer behind a scrub, so conditions must show progress
  and a Flux health check needs a longer timeout than for other guests.
- **banlieue never writes a field Flux owns**, or the two undo each other.
- **Power is changed in Git too.** The self-service tool sets the
  `VirtualMachine`'s power state through the `ResourceSet`; a change made
  straight on the cluster is undone at the next Flux reconcile.
- **A prune or a forced recreate is a real delete**: the machine's disk is
  gone and the host is scrubbed. The guide says so beside the example.

The workload itself shapes three more things:

- **The image is a site AMI**, with macOS, Xcode and the build agent baked
  in outside banlieue, named as a `Template`. AWS's AMIs do not carry Xcode,
  and the runtime policy only launches AMIs the account owns and tagged.
- **The root volume is sized for Xcode, simulators and build caches**, from
  the `VMClass` and storage class. AWS recommends 10,000 IOPS and 400 MiB/s.
- **Signing keys never pass through banlieue.** The signing certificate and
  its private key are not put in user data or the AMI; the build system
  delivers them to the instance.

## Is it possible?

| Cloud | Answer | Evidence (read 2026-12-19) |
| --- | --- | --- |
| AWS `ca-central-1` | **Yes**, one type: `mac2-m2.metal` (Apple M2, 8 CPU cores, 24 GiB) | `DescribeInstanceTypeOfferings` lists it in `ca-central-1a` and `ca-central-1b`, and no other `mac*` type |
| AWS `ca-west-1` | **Not known** | The test account is not allowed to read that region |
| Azure, any region | **No** | Azure Virtual Machines offers no macOS image or Mac size; Microsoft's Macs are hosted agents for Azure Pipelines, which have no VM API for banlieue to drive |

M1, M2 Pro, M4 and Intel Macs are not offered in `ca-central-1`. Using one
would mean a region outside Canada, which
`.claude/rules/canada-only-regions.md` forbids for our own work.

Azure is closed here, not deferred. Revisit only if Microsoft ships a Mac
VM size in `canadacentral` or `canadaeast`.

## What makes a Mac different

Each of these breaks something the `ec2` class assumes today.

| Fact | Consequence for banlieue |
| --- | --- |
| Runs only on a Dedicated Host, one instance per host | Capacity is **free hosts**, not vCPU quota headroom (ADR-0161) |
| A host is allocated for at least 24 hours and is what AWS bills | Creating and deleting a VM does not start or stop the cost; banlieue must manage the host's lifetime too |
| After stop or terminate, AWS scrubs the host: up to 4.5 hours on Apple silicon, unbilled, host `pending` | A replacement VM needs another free host, or waits for the scrub |
| `stopping` alone takes about 15 minutes; launch takes about 6 to 20 | Timeouts need Mac values; stopping saves nothing until the host is released, and starting on the same host waits for the scrub |
| The AMI and type report architecture `arm64_mac` | Today an AMI that is neither `x86_64` nor `arm64` is never made ready |
| `OsFamily` has no `macos` value, and a unit test asserts it is refused | API change |
| macOS AMIs are AWS's (macOS 15, 26 and 27 today), root `/dev/sda1`, 100 GiB | `Template` source only: no Kairos, no image builder, no publish Job |
| User data is run by AWS's `ec2-macos-init`, not cloud-init | Different user-data contract; our Linux `banlieue-ec2-guest` does not run there |
| `mac2-m2.metal` reports `NitroTpmSupport=unsupported` | No vTPM, so no sealing and no TPM attestation: refuse `tpmEnabled` |
| FileVault stops the host from booting | Encryption at rest is EBS encryption, which banlieue already requires |

**Cost.** AWS's price list gives **US$0.979 per host-hour** On-Demand in
`ca-central-1`: about US$23.50 for the 24-hour minimum and about US$715 for
a 730-hour month, per host, before EBS.

**Quota.** `Running Dedicated mac2-m2 Hosts` (`L-B90B5B66`) is **0** on the
test account and adjustable. Nothing live can run until it is raised.

## Decisions

[ADR-0196](../../docs/adr/0196-mac-instances-on-ec2-dedicated-hosts.md)
holds them and their reasons. In short:

1. A Mac is a capability of the `ec2` class: no new class, controller or CRD.
2. banlieue owns the hosts, tagged as the `Provider`'s, up to a required
   `maxHosts`.
3. Hosts are assigned under one lock and recorded in status before a launch;
   the launch token also covers the host.
4. Empty hosts are released once 24 hours old. A `Provider` that holds hosts
   cannot finish being deleted until they are released.
5. Capacity is hosts, and Macs are left out of the vCPU quota arithmetic.
6. `PoweredOff` parks the Mac and frees its host; `PoweredOn` finds a host in
   the same zone or waits, and never re-creates the machine.
7. `GuestReady` is the console line if a Mac has one, otherwise a weaker,
   separately named signal.
8. Host permissions live in their own IAM policy (next section).

## IAM: the least the controller needs

One extra runtime policy, `deploy/provider-ec2/iam/runtime/provider-mac.json`,
attached only where Macs are used. Getting it approved and attached is the
site's job. Condition keys below are from AWS's service reference.

| Action | Allowed only when |
| --- | --- |
| `ec2:AllocateHosts` | type is `mac2-m2.metal`, quantity is 1, auto-placement and host recovery are off, the `Provider`'s tag is set and no unexpected tag key is |
| `ec2:CreateTags` on a host | part of that `AllocateHosts` call |
| `ec2:ReleaseHosts` | the host carries the `Provider`'s tag |
| `ec2:ModifyInstancePlacement` | both the instance and the host carry the `Provider`'s tag |
| `ec2:DescribeHosts` | in the `Provider`'s region (AWS allows no narrower scope) |

`ec2:ModifyHosts` is never granted. Launch, stop, start and terminate stay
under the existing `provider-ec2.json`, unchanged.

What IAM cannot do, and what covers it instead:

- **Cap the number of hosts.** `maxHosts` does, in the controller; the AWS
  quota `L-B90B5B66` is the hard limit behind it, so set it no higher than
  the site is willing to pay for.
- **Choose the host a launch lands on**: `RunInstances` has no host resource.
  The controller names a host it tagged, and auto-placement off keeps
  instances that name no host off banlieue's.

## Phase 0 investigation (gates the rest)

`ca-central-1` only. The live items share one 24-hour host allocation,
except the restart on a different host, which needs a second.

- [x] Maintainer: accept the cost, and have the `L-B90B5B66` quota raised
      to the number of build Macs wanted at once (phase 0 needs 2). The
      quota was raised to 2 on 2026-12-20; the cost was accepted
      2026-12-27.
- [x] Maintainer: read the licence for the macOS version used, and AWS's
      terms, and confirm that building and signing an iOS app is allowed
      (confirmed 2026-12-27).
- [x] Does `GetConsoleOutput` return anything from a Mac, and can a process
      in the guest write to it? **No to both** (2026-12-28).
- [x] Does `ec2-macos-init` read user data with IMDSv2 required and a hop
      limit of 1? Does the Mac restart cleanly with IMDS turned off, as
      banlieue does after `GuestReady` (ADR-0174 Decision 3)? **It reads it.
      With IMDS off it waits on every boot, over and over, so IMDS stays
      on** (2026-12-28).
- [x] Does `RunInstances` with `Tenancy=host` accept what banlieue always
      sends (client token, tags, encrypted root, no public IP)? **Yes**
      (2026-12-28).
- [x] Boot an AMI with Xcode baked in, on a root volume larger than the
      AMI's. AWS documents that the APFS container must then be grown with
      `diskutil` (no restart when sized at launch): confirm it works from
      user data. Build and sign a sample iOS app over SSH. **Works**
      (2026-12-28): an AMI made from a Mac with Xcode 27.3 booted on another
      host and built and signed the sample (ad hoc) in 10 s. The root grows
      from 100 to 200 GiB by itself, by AWS's own boot module, so user data
      does nothing for it. Not covered: a larger root than the baked AMI's,
      and a real Apple signing certificate.
- [x] Measure: launch to SSH, `stopping` to `stopped`, terminate to host
      `available`. **5 m 44 s and 6 m 52 s to SSH; 9 m 20 s to stop; about
      9 m 30 s to terminate, then a scrub of 1 h 43 m (1 h 39 m after a
      stop)** (2026-12-28, `mac2-m2.metal`).
- [ ] Run everything here under the IAM policy above, never as an
      administrator, and confirm each condition refuses what it should
      (another type, quantity 2, an untagged host, another tag's host).
      *Partly, 2026-12-28:* the provider ran under the policy, and IAM's
      policy simulator refused every wrong variant. No refusal was tried
      against EC2 itself.
- [x] Stop a Mac, then start it on a **different** host: does it boot with
      its disk, users and Xcode intact? **Yes for the disk and users**
      (2026-12-28: 9 m 20 s to stop, SSH back 5 m 33 s after `PoweredOn`).
      Xcode was not installed yet at that point.
- [ ] Does `AllocateHosts` with a client token return the same host when
      retried? Can a host be released while it is being scrubbed, or only
      once `available`? What error does a zone without free Macs give?
- [x] Which `VirtualMachine` conditions does Flux's health check read as in
      progress, ready and failed during a 20-minute launch? **Answered
      offline 2027-01-01 with Flux's own libraries:** in progress until the
      instance runs, then ready before macOS answers; ready too before
      banlieue writes the first status; never failed. A Flux
      `Kustomization` with `healthCheckExprs` fixes all three
      (`examples/flux/`); a `ResourceSet` has no such field.
- [x] Release the host at the end and confirm that nothing is left billing.
      *2026-12-29: banlieue released both empty hosts itself, each 61 seconds
      after its 24 hours were over, with its own role. No host, instance,
      image or snapshot of the Mac run is left.*
- [x] What state does a new Mac host report right after `AllocateHosts`, and
      for how long before it takes a launch? banlieue waits up to 30 minutes
      for `available`. **`available` at once; the launch followed one
      second after the allocation** (2026-12-28).
- [ ] Does a Mac instance count against the On-Demand vCPU quota? *No: the
      quota's usage metric did not move while Macs ran on 2026-12-28 (read
      2027-01-01).* Still open: which error
      codes mean no Macs in the zone, host quota reached, and host taken?
- [x] Write ADR-0196 (Proposed, 2026-12-19).
- [ ] Amend ADR-0196 with the answers, update CALM, and move it to Accepted.

## Phases

| Phase | What | Status |
| --- | --- | --- |
| 0 | Investigation above; ADR-0196 Accepted | 🔶 ADR Proposed; live run started 2026-12-28 |
| A | Client: `banlieue-aws` gains `AllocateHosts`, `DescribeHosts`, `ReleaseHosts`, `ModifyInstancePlacement`, host placement in `RunInstances`, and `arm64_mac`; `FakeEc2` **refuses** what EC2 refuses (a Mac without a host, a second instance on a host, a launch onto a `pending` host, a release before 24 hours or with a running instance on it, a start in another zone) | 🔶 Written and unit tested 2026-12-20, from AWS's API reference. The codes the fake assumes are listed in `fake.rs` and wait for phase 0. *2027-01-01:* three more documented host codes are mapped, and no error code alone gives a host up, which could buy a second one (ADR-0196 Decision 3, amended) |
| B | API: `OsFamily` `macos`; `maxHosts` on the `Provider`'s `ec2` connection; `macHosts` and `macVmClasses` on the failure domain; `hostID` and the allocation attempt in `EC2Machine.status`; conditions for allocating, launching and scrubbing; `regen-crds`, examples, API reference | ✅ Done 2026-12-20: the fields, the `HostAssigned` condition and its reasons, `examples/42-virtualmachine-ec2-mac.yaml`, CRDs and API reference. `macVmClasses` is a key of `attributes.raw`, `macHosts` a typed part of `capacity`. Nothing reads or writes them until phases C to E |
| C | Host lifecycle, in `banlieue-provider-ec2`: allocate when none is free, up to `maxHosts`; try the other zone when one has no Macs; reuse a free host; release empty hosts past 24 hours, also after a controller restart; a `Provider` finalizer while hosts are held, which the operator waits for before removing the workload; a metric and condition for hosts held; `provider-mac.json` as above, covered by `make ec2-iam-check` | ✅ Done 2026-12-20, unit tested against the fake: `reconciler/hosts.rs` (ownership by the three tags; free, held and releasable hosts; `acquire` under a per-`Provider` lock, which adds the finalizer from a fresh read before an allocation, uses the youngest free host, and remembers unseen allocations and just-assigned hosts so neither `maxHosts` nor a release can race it) and the `Provider` pass (`macVmClasses`, `capacity.macHosts`, releases at 24 hours with a requeue for the next one, finalizer removal, the `DedicatedHosts` condition, the `banlieue_ec2_dedicated_hosts` gauge). No Macs in a zone comes back as `InsufficientCapacity`, for phase D to re-place on (ADR-0173). The operator keeps a deleting `Provider`'s workload while `banlieue.io/ec2-hosts` is on it. `patch` on `providers` confined by `deploy/admission/provider-ec2-hosts-finalizer.yaml`; `provider-mac.json` passes `make ec2-iam-check`. Not yet: a caller of `acquire` (phase D), and `allocatable` subtracts only this `Provider`'s hosts from the quota |
| D | Machine, in the existing `EC2Machine` reconciler: launch onto a chosen host, safe when two machines race for one; `PoweredOff` and `PoweredOn` as decision 4; Mac timeouts; a macOS AMI made ready as a `Template` | ✅ 2026-12-26, unit tested against the fake, not run live: `reconciler/mac_machine.rs` takes a host under the per-`Provider` lock, one status write per step (`hostAllocationAttempt`, then `hostID`, then the launch), and launches only on a host a fresh read shows is this `Provider`'s; two machines racing get different hosts or one waits. `PoweredOff` keeps the disk and clears `hostID` once stopped; `PoweredOn` moves the instance to a host in its own zone, or waits as `AwaitingHost`. The poll is 15 s for a Mac's first 20 minutes and 60 s while waiting for a host. A macOS `Template` is ready with its architecture recorded as `arm64_mac`; `osFamily` must agree with the AMI (`AmiOsFamilyMismatch`). Decision 7's console line stays; its fallback waits for phase 0 |
| E | Scheduler and controller: capacity as decision 3; Macs left out of the vCPU arithmetic; a zone with a free host preferred over spreading; a macOS image lands only on a Mac type and a Linux image never does; a test that a `tpmEnabled` class is refused on a Mac type (`tpmVmClasses` already does it); a named reason at the host limit | ✅ 2026-12-26, unit tested, the limit seen live 2026-12-28 (a third Mac was refused and no host allocated; in a cluster with other Providers the reason is `NoFailureDomainMatched`, with the host limit in the message): `MacTypeRequired`, `MacImageRequired` and `MacHostLimitReached` in the scheduler; Macs fit by free or allocatable hosts, with Macs in flight counted and `allocatable` shared across zones; no vCPU charge either way; a zone with a free host wins over spreading. A `tpmEnabled` class on a Mac type is `NitroTpmUnsupported` |
| F | Guest: user data through `ec2-macos-init`; the root volume grown to its full size; `GuestReady` by the path ADR-0196 chose. If a helper is needed it is a Rust build for `aarch64-apple-darwin`, which the current build hosts cannot produce as is | 🔶 2026-12-28: `GuestReady` from the instance status check (`InstanceReachable`) and IMDS kept on, written and unit tested, not yet run live. User data runs and the root volume grows by itself (AWS's `GrowRootAPFSVolume` module), seen live. No guest helper is needed |
| G | Live e2e in `ca-central-1`: `make ec2-mac-e2e` (`crates/banlieue-provider-ec2/tests/e2e_mac.rs`: a host, one hardened instance, `GuestReady`, IMDS left on, power off and the host given up, power on, delete), **written 2026-12-28, not yet run live**. Seen live by hand the same day, outside the suite: user data ran (over SSH), and a relaunch on a scrubbed host. Open: the suite's run, the release at 24 hours, and one run applied by a Flux `ResourceSet`. *2027-01-01:* the release at 24 hours was seen by hand on 2026-12-29; the suite has a one-host mode (`BANLIEUE_E2E_MAC_ONE_HOST=yes`, `maxHosts` 1, about US$23.50, 2 h 20 m to 5 h 20 m). Run by hand, never nightly, because each newly allocated host bills at least 24 hours (`BANLIEUE_E2E_MAC_ACCEPT_COST=yes`) | 🔶 |
| H | Docs and threat model: a macOS section in `docs/src/providers/ec2.md` (cost and `maxHosts`, baking an Xcode AMI, user data, keeping signing keys out of banlieue) with a Flux `ResourceSet` example, the comparison row, a full threat-model pass (a user who can create a `VirtualMachine` can now cause at least 24 hours of billing), ADR-0186's graduation checklist | 🔶 2027-01-01: the guide's section 11, `examples/flux/`, the comparison and the threat model's Mac text and pass are written. Open: ADR-0186's checklist, which needs phase G |

Phases A to E need no Mac and no quota: they are unit tested against the
fake. Phases F and G need phase 0's live results.

## Out of scope

`VirtualMachinePool` on Macs (a different use case); running the build agent
or handling signing keys; the self-service tool itself; hosts allocated
outside banlieue or shared from another account; Azure (above); Mac types
outside Canadian regions; building macOS images or installing Xcode (bake an
AMI outside banlieue and name it as a `Template`); changing System Integrity
Protection; MDM enrolment; TPM sealing and attestation; Nitro Enclaves on a
Mac (unsupported); macOS guests under Apple's Virtualization framework on a
Mac, on EC2 or on premises, which would be a host-resident provider and its
own roadmap.

## Read first

Roadmap 24 with ADR-0174 and 0175, then ADR-0160 and 0161 (sizes and
capacity), 0163 (`GuestReady`), 0173 and 0178 (placement failures) and 0186
(what "first-class" requires).

AWS: [EC2 Mac instances](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ec2-mac-instances.html),
[stopping and scrubbing](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/mac-instance-stop.html),
[ec2-macos-init](https://github.com/aws/ec2-macos-init).
Azure: [Microsoft Q&A, macOS on Azure](https://learn.microsoft.com/en-us/answers/questions/931810/azure-portal-support-macos)
(a forum answer; Microsoft publishes no formal statement that we found).

## Definition of done

- [ ] Stop condition verified live in `ca-central-1` (no account, host or
      resource ID committed), and every test host released.
- [ ] ADR-0196 Accepted and implemented, with its threat-model pass.
- [ ] ADR-0186's graduation criteria met for the Mac capability.
- [ ] Provider guide, comparison and `ROADMAPS.md` updated.
