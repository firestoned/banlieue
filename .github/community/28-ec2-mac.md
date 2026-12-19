# 28: macOS on EC2 Mac instances

> **Goal.** A `VirtualMachine` on an `ec2` `Provider` can be a macOS
> instance: an EC2 Mac instance on an EC2 Dedicated Host, booted from an AWS
> macOS AMI, configured by its user data and reported `GuestReady` like any
> other guest. Mac is a capability of the `ec2` class, not a new provider
> class.
>
> **Stop condition.** In `ca-central-1`, a `VirtualMachine` whose `VMClass`
> maps to `mac2-m2.metal` and whose `VMImage` names a macOS AMI is launched
> on an allocated Dedicated Host, applies its user data, reaches
> `GuestReady` and accepts SSH. With no free host it stays unscheduled with
> a reason that says so. Deleting it leaves the host in place, reported as
> scrubbing and counted as no capacity until AWS returns it to `available`,
> after which a second machine lands on it. The instance builds and signs a
> sample iOS app. No VM is created outside Canada.
>
> **Status (2026-12-19): not started.** Feasible on AWS, not on Azure (next
> section). Depends on roadmap 24 (done).

Baseline when written: `3c1b148a` (2026-12-19). This roadmap reserves
**ADR-0194**, written in phase 0.

## Use case

One or more **individual, long-lived** macOS instances that build, test and
sign an iOS app. Each is its own `VirtualMachine` on its own Dedicated Host,
kept for weeks or months, not a warm pool member that is claimed and thrown
away. That shapes three things:

- **The image is a site AMI**, with macOS, Xcode and the build agent baked
  in outside banlieue, named as a `Template`. AWS's AMIs do not carry Xcode.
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
| A host is allocated for at least 24 hours and is what AWS bills | Creating and deleting a VM does not start or stop the cost; host allocation is a separate decision |
| After stop or terminate, AWS scrubs the host: up to 4.5 hours on Apple silicon, unbilled, host `pending` | A replacement VM needs another free host, or waits for the scrub |
| `stopping` alone takes about 15 minutes; launch takes about 6 to 20 | Timeouts need Mac values; `PoweredOff` saves no money while the host stays allocated, and starting again waits for the scrub |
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

## Decisions (one ADR)

### ADR-0194: Mac instances on EC2 Dedicated Hosts

To be written in phase 0. It must settle these, with the proposed answers:

1. **Capability or class?** Proposed: a capability of `ec2`, as NitroTPM
   (ADR-0167) and Nitro Enclaves (ADR-0187) are. The API, credentials,
   volumes and network are the same; only placement and the guest differ.
2. **Who allocates hosts?** Proposed: **the operator does**, outside
   banlieue, and the `Provider` selects them by tag. A bug in a
   reconciler that can call `AllocateHosts` costs at least 24 hours of
   billing per mistake, and the runtime role stays smaller. Allocation by
   banlieue, with a hard host limit and release after 24 hours, is left to
   a later ADR if static hosts prove too limiting.
3. **What is capacity?** Proposed: selected hosts in state `available` with
   no instance, per zone and type. A `pending` host is reported as
   scrubbing, not as an error.
4. **What does `PoweredOff` do?** Proposed: refused for Macs, because it
   saves nothing and makes the host unusable for hours.
5. **What reports `GuestReady`?** Phase 0 finds out. Proposed order: a
   console line if `GetConsoleOutput` works on a Mac, which keeps ADR-0163's
   contract; otherwise the EC2 reachability check, recorded as weaker since
   it does not prove that user data ran.

## Phase 0 investigation (gates the rest)

`ca-central-1` only. The live items share **one** 24-hour host allocation.

- [ ] Maintainer: accept the cost, and have the `L-B90B5B66` quota raised
      to the number of build Macs wanted at once (1 is enough for phase 0).
- [ ] Maintainer: read the licence for the macOS version used, and AWS's
      terms, and confirm that building and signing an iOS app is allowed.
- [ ] Does `GetConsoleOutput` return anything from a Mac, and can a process
      in the guest write to it?
- [ ] Does `ec2-macos-init` read user data with IMDSv2 required and a hop
      limit of 1? Does the Mac restart cleanly with IMDS turned off, as
      banlieue does after `GuestReady` (ADR-0174 Decision 3)?
- [ ] Does `RunInstances` with `Tenancy=host` accept what banlieue always
      sends (client token, tags, encrypted root, no public IP)?
- [ ] Boot an AMI with Xcode baked in, on a root volume larger than the
      AMI's. AWS documents that the APFS container must then be grown with
      `diskutil` (no restart when sized at launch): confirm it works from
      user data. Build and sign a sample iOS app over SSH.
- [ ] Measure: launch to SSH, `stopping` to `stopped`, terminate to host
      `available`.
- [ ] Which IAM actions and condition keys limit the runtime role to
      launching on hosts carrying the `Provider`'s tag?
- [ ] Release the host at the end and confirm that nothing is left billing.
- [ ] Write ADR-0194, update CALM, and move the ADR to Accepted.

## Phases

| Phase | What | Status |
| --- | --- | --- |
| 0 | Investigation above; ADR-0194 Accepted | ⛔ |
| A | Client: `banlieue-aws` gains `DescribeHosts`, host placement in `RunInstances`, and `arm64_mac`; `FakeEc2` **refuses** what EC2 refuses (a Mac without a host, a second instance on a host, a launch onto a `pending` host) | ⛔ |
| B | API: `OsFamily` `macos`; a host selector on the `Provider`'s `ec2` connection; the host ID in `EC2Machine.status`; admission refuses `tpmEnabled` and `PoweredOff` for a Mac; `regen-crds`, examples, API reference | ⛔ |
| C | Provider: free and scrubbing hosts as capacity per zone; launch onto a chosen host, safe when two machines race for one; Mac timeouts; a macOS AMI made ready as a `Template`; IAM in `deploy/provider-ec2/iam/runtime/` | ⛔ |
| D | Scheduler and controller: a macOS image lands only on a Mac type and a Linux image never does; a named reason for no free host | ⛔ |
| E | Guest: user data through `ec2-macos-init`; the root volume grown to its full size; `GuestReady` by the path ADR-0194 chose. If a helper is needed it is a Rust build for `aarch64-apple-darwin`, which the current build hosts cannot produce as is | ⛔ |
| F | Live e2e in `ca-central-1`: `make ec2-mac-e2e` (launch, user data, `GuestReady`, SSH, delete, scrub, relaunch). Run by hand, never nightly, because each run costs a 24-hour minimum per newly allocated host | ⛔ |
| G | Docs and threat model: a macOS section in `docs/src/providers/ec2.md` (allocating and releasing hosts, cost, baking an Xcode AMI, user data, keeping signing keys out of banlieue), the comparison row, a full threat-model pass, ADR-0186's graduation checklist | ⛔ |

Phases A to D need no Mac and no quota: they are unit tested against the
fake. Phase E onward needs phase 0's live results.

## Out of scope

`VirtualMachinePool` on Macs (a different use case); running the build agent
or handling signing keys; Azure (above); Mac types outside Canadian regions;
allocating or releasing hosts from banlieue (ADR-0194 decision 2); building
macOS images or installing Xcode (bake an AMI outside banlieue and name it
as a `Template`); changing System Integrity Protection; MDM enrolment; TPM
sealing and attestation; Nitro Enclaves on a Mac (unsupported); macOS guests
under Apple's Virtualization framework on a Mac, on EC2 or on premises,
which would be a host-resident provider and its own roadmap.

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
- [ ] ADR-0194 Accepted and implemented, with its threat-model pass.
- [ ] ADR-0186's graduation criteria met for the Mac capability.
- [ ] Provider guide, comparison and `ROADMAPS.md` updated.
