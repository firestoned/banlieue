# 24: Amazon EC2 provider

> **Goal.** A `VirtualMachine` (and a `VirtualMachinePool` member) can run
> as an EC2 instance, through a new InfraMachine CRD and `Provider`s of
> class `ec2`, booting an AMI that roadmap 22 published from a `VMImage`.
> NitroTPM gives the guest a TPM 2.0, so sealed pools (ADR-0088) can run
> here too.
>
> **Stop condition.** A `VirtualMachine` with `spec.userData`, scheduled onto
> an `ec2` `Provider`, becomes an instance in the zone banlieue chose,
> booted from an AMI banlieue published, in a subnet and security groups
> the admin mapped, with IMDSv2 required; the guest consumes its
> user-data, reports its private address and `GuestReady`. Deleting it
> terminates the instance and removes its volumes, and nothing banlieue did
> not create. A `GuestReady`, `tpmEnabled` pool warms across two zones and
> refills, and its numbers sit in the provider comparison. The provider
> authenticates by `AssumeRoleWithWebIdentity` with no access key in the
> cluster. (2026-12-08: a `Provider` may instead name a static access key
> Secret where federation is unworkable, ADR-0185, signing directly or
> assuming a configured role; federation stays the default.)
>
> **Status (2026-11-30): every phase is written and unit tested, and the
> provider ran live in the production topology for the first time.** On
> 2026-11-30, against a real account in one region and a k0s cluster running
> banlieue built from the tree, with the IAM set up from
> `deploy/provider-ec2/iam/` (both roles under the `runtime-base.json`
> boundary, egress-only source binding): the operator-rendered `ec2`
> `Provider` became Ready on its first reconcile through web identity; the
> in-cluster publish Job published AMIs as `banlieue-ec2-publisher` (once the
> VM Import role gained `iam/setup/iam-vmimport-ec2.json`, found missing by
> that run); the ADR-0175 guest helper booted; `make ec2-e2e` passed (232 s)
> and `make ec2-orphan-e2e` passed (137 s). The run also found two controller
> bugs, fixed the same day (placement drift after launch, ADR-0125 amended;
> pool members placed together in one zone, ADR-0098 amended). On that build
> `make ec2-pool-e2e` (332 s) and `make ec2-sealed-pool-e2e` (319 s) passed
> too, so all four suites of `make ec2-e2e-all` have passed live, one at a
> time. 2 of about 20 first boots of banlieue-published Kairos AMIs failed in
> the guest that day, on an upstream udev race in Kairos's first-boot layout
> step (kairos-io/kairos#6239); **fixed 2026-12-01** by publishing EC2 images
> pre-laid only (ADR-0175 and ADR-0113 amended): all four suites passed again
> and 20 of 20 first boots reached `GuestReady`. **Closed 2026-12-02:** the
> sealing isolation test on EC2 (written and passed live), a customer managed
> KMS key live, both NetworkPolicies on a cluster that enforces them, the
> guest bundle's release job, ADR-0167 Decision 3's attestation guide, the
> harness column and a live read of a real AMI; the zone retry on
> `InsufficientInstanceCapacity` is closed as verified against the fake
> (EC2 cannot be made to refuse capacity on demand). **Graviton closed
> 2026-12-03** (ADR-0175 amended): one guest helper bundle per architecture,
> `arm64` images pre-laid under emulation on the `x86_64` build nodes, and
> `ImportSnapshot` takes an `arm64` disk; run live by hand with the
> cluster's own steps, `make ec2-e2e` (623 s) and `make ec2-sealed-pool-e2e`
> (745 s, distinct NitroTPM EKs) passed on `t4g.small`. Phase 0 and A done (the client's live tier ran
> against a real account on 2026-11-27); phase B done; phases C, D and E
> implemented and run live through the machine e2e; phase F's orphan, pool
> and sealed-pool suites passed live; phase G's guide, comparison column and
> threat-model passes done (including one after the live run).
> ADR-0174 and ADR-0167 are implemented and run live; ADR-0175 is
> implemented, `aarch64` included; ADR-0162 Decision 9's publish Job is in the
> tree and ran in-cluster. The trial ran in one account (2026-11-24 to 2026-11-26); its results
> are in ADR-0174 (the `EC2Machine` and a first-party AWS client), ADR-0167
> (NitroTPM and the EK public key), ADR-0175 (the EC2 guest layer) and
> ADR-0162's EC2 amendment (publishing through VM Import). The publish
> workflow ran once against a real account (2026-11-28, `5855f29`), from a
> local runner with an operator's session, and in-cluster on 2026-11-30.
> **Open:** nothing in the tree. The in-cluster `arm64` build waits on a
> release that publishes the `aarch64` bundle and the pre-lay image with
> `qemu-system-aarch64`; the 2026-12-03 run used the same steps by hand.
>
> **First-class from the release after v0.7.4** (ADR-0186, decided
> 2026-12-09): the `ec2` class meets the graduation criteria and the docs
> no longer label it alpha; from that release its fields are deprecated
> before removal within `v1alpha1`. Known limitation, off the default path
> and listed in `docs/src/providers/ec2.md`: Graviton ran live by hand with
> the cluster's steps, not in-cluster.
>
> **The static access key fallback (ADR-0185) ran live through an
> operator-rendered `Provider` on 2026-12-27, v0.7.8:** `ec2-e2e` with the
> key assuming a role (158 s) and signing directly (153 s),
> `ec2-orphan-e2e` (68 s), and an image published and deleted with sessions
> minted from the key. It found an `AssumeRole` on every reconcile, a hot
> loop while IAM refuses the caller, and a rendered `boundary.json` over
> IAM's size limit; all fixed in the tree, the first two proven on the same
> `Provider`.
>
> **Build it shared-capable from the first commit** (ADR-0133): the
> InfraMachine's `providerRef` is a `ProviderReference`, and the provider
> serves tenant namespaces through `ProviderScope`.

Baseline when written: `dca5f45` (2026-11-19). This roadmap reserved
**ADR-0166 and ADR-0167** from the block roadmaps 22 to 25 reserve (0158 to
0169). ADR-0166 was used for another decision first, so the InfraMachine
decision is **ADR-0174**; ADR-0167 is as reserved, and the guest layer is
**ADR-0175**.

**Sequencing.** Azure (roadmap 23) was built first after all, and EC2
follows its shape: a first-party client crate (ADR-0174, as ADR-0164 for
ARM), a guest helper delivered as a bundle (ADR-0175, as ADR-0171), and a
publish Job (ADR-0162). Publishing goes through VM Import, not the EBS
direct APIs, because governed accounts commonly withhold the `ebs:`
actions (ADR-0162 Decision 9).

## How EC2 maps onto banlieue

| banlieue | EC2 |
| --- | --- |
| `Provider` | one account, one region (the role to assume names the account) |
| failure domain | an availability zone. Zone **names** are mapped per account; the provider publishes zone IDs (`use1-az1`) beside names so two accounts can be compared |
| `VMClass` | an instance type (`m7i.xlarge`, `m8g.xlarge`), mapped per `Provider` (ADR-0160). The type's architecture must match the `VMImage`'s (`Amd64`, `Arm64`): checked in scheduling (`ArchitectureMismatch`), against the instance types per architecture the provider publishes; no admission policy checks it, since the AMI's architecture is known only once it is read |
| storage class | an EBS volume type and its IOPS and throughput (`gp3`, `io2`) |
| network class | a subnet ID and security group IDs, per zone |
| `VMImage` | an AMI published by roadmap 22 (a pre-laid disk as a stream-optimized VMDK, staged in S3, `ImportSnapshot`, `RegisterImage`; ADR-0162 Decision 9), or a hand-published AMI by ID (`Template`) |
| `spec.userData` | instance user data (16 KiB limit checked at admission) |
| `tpmEnabled` | NitroTPM: the AMI is registered with `BootMode=uefi` and `TpmSupport=v2.0`, on an instance type that supports it |
| `desiredPowerState: PoweredOff` | `StopInstances` (compute stops billing, volumes do not) |
| address | the primary private IP; no public IP or Elastic IP in v1 |

## Decisions (one ADR each)

### ADR-0174: the EC2 InfraMachine (reserved as ADR-0166)

Written 2026-11-26 as
[ADR-0174](../../docs/adr/0174-ec2-inframachine-and-a-first-party-aws-client.md),
Accepted; implemented and unit tested by 2026-11-30, and run live that day
through all four e2e suites (machine, orphan, pool, sealed pool). What follows is the
plan it answered.

- **Kind name.** CAPA owns `AWSMachine`; `EC2Machine` does not collide and
  says what it is. The CRD satisfies the CAPI v1beta2 InfraMachine
  contract (`providerID` as `aws:///<zone>/<instance-id>`, the form the
  AWS cloud controller manager expects, `addresses`, `failureDomain`,
  `initialization.provisioned`).
- **Idempotent create.** `RunInstances` takes a `ClientToken` derived from
  the owning object's UID, so a retried create returns the same instance;
  `TagSpecifications` tag the instance and its volumes in the same call, so
  nothing exists untagged even for an instant.
- **Hardening on every instance**, not configurable down: IMDSv2 required
  (`HttpTokens=required`), hop limit 1, no instance profile unless a later
  ADR adds one, EBS encryption on, `DeleteOnTermination` on every volume
  banlieue creates.
- **Observation.** State comes from `DescribeInstances` filtered by
  banlieue's tag; the provider requeues a booting instance on the same 2 s
  then back-off cadence ADR-0043 Decision 8 uses, and never blocks a worker.
- **Rate limits.** EC2 throttles per account and API. The client uses the
  SDK's adaptive retry (or the first-party client's equivalent), and
  sustained throttling is a `Provider` condition.

### ADR-0167: NitroTPM and the endorsement key

Written 2026-11-26 as
[ADR-0167](../../docs/adr/0167-nitrotpm-and-the-ek-public-key.md), Accepted, implemented
(Decisions 1, 2 and 5 by 2026-11-28; Decision 3's attestation guide and
Decision 4's sealing isolation run on 2026-12-02):
the EK public key from `GetInstanceTpmEkPub` is published as
`status.tpmEndorsementPublicKeys`; `ekTrustBundle` is refused on EC2.

NitroTPM gives `tpmEnabled` a real TPM 2.0, so first-boot sealing
(ADR-0088) can apply. The difference from every other backend: EC2 exposes
the EK as a **public key** (`GetInstanceTpmEkPub`), host-side, over an
authenticated AWS API, rather than as a certificate chained to a vendor
root. The ADR decides:

- whether an EK public key obtained from the cloud API, bound to the
  instance ID, satisfies what ADR-0045 publishes and ADR-0049 Decision 10
  verifies, or whether `ekTrustBundle` gains a second trust mode ("trust
  the backend's API for this key") that must be declared, never inferred;
- whether it is published on the InfraMachine status the way vSphere's
  host-side read is (ADR-0045);
- that a sealed volume attached to another instance does not unlock
  (roadmap 18's invariant 2, run on EC2).

## Phase 0 investigation (gates the rest)

- [x] A Kairos image registered as a UEFI, `TpmSupport=v2.0` AMI boots and
      applies user data, on `x86_64`: through the EBS direct APIs first,
      then through VM Import (the path chosen, ADR-0162 Decision 9). Kairos's
      datasource does not read IMDSv2; a baked reader does (ADR-0175).
      **Graviton 2026-12-03:** an `arm64` Hadron AMI, pre-laid under
      emulation and published through `ImportSnapshot`, booted on
      `t4g.small` and passed the machine and sealed-pool suites.
- [x] `GuestReady` transport: a level-3 `/dev/kmsg` line read with
      `GetConsoleOutput` `Latest`, refreshed about every 30 s (ADR-0174,
      ADR-0175).
- [x] `GetInstanceTpmEkPub` (RSA-2048 and ECC P-384) matches the guest's TPM
      byte for byte, stable across stop and start (ADR-0167).
- [x] Time from `RunInstances` to `GuestReady`: 144 to 156 s for the first
      unsealed images; sealed, 413 s from a raw image that reset out of
      recovery, **49.9 s** from a pre-laid 8 GiB template that grows on first
      boot, 40 s for a restart. First boots spread 29 to 64 s of guest
      uptime across three AMIs (likely EBS lazy loading; Fast Snapshot
      Restore untested).
- [x] Post-quantum key exchange: STS, EC2, EBS and S3 negotiate
      X25519MLKEM768 from rustls with aws-lc-rs (ADR-0170).
- [x] Two instances from one AMI have distinct EKs: the sealed-pool suite
      checks it on every run (`e2e_pool.rs`, passed live 2026-11-30).
      Sealing isolation passed live 2026-12-02 (phase F). The zone retry on
      `InsufficientInstanceCapacity` is verified against `FakeEc2` only, which
      refuses capacity per zone as EC2 does: EC2 cannot be made to refuse
      capacity on demand, so a live run would be luck, not a test. Closed as
      unit tested.

## Phases

| Phase | What | Status |
| --- | --- | --- |
| 0 | Investigation above; ADR-0174, ADR-0167, ADR-0175 and ADR-0162's amendment written with its results | ✅ ADRs written and Accepted (2026-11-27); two instances from one AMI live (2026-11-30); the capacity retry closed as unit tested (2026-12-02); Graviton run live (2026-12-03) |
| A | Client: the first-party `banlieue-aws` crate (ADR-0174: SigV4, STS web identity, EC2 Query, S3 multipart, VM Import), behind a trait; a fake that **rejects** what EC2 rejects (an instance type not offered in the zone, a second create with the same client token but different parameters, `IdempotentParameterMismatch`), per `rules/testing.md` rule 1; a live protocol tier (`#[ignore]`, fails loudly without an account) | ✅ 2026-11-27: `banlieue-aws` (errors, SigV4 against AWS's vectors, Query, tags, retry, hardened `RunInstances`, XML types, console, `Ec2Api`, a refusing `FakeEc2`, STS web identity at 900 s, `Ec2Client`); live tier green against a real account, including a ServiceAccount token exchanged at STS and an instance run, observed, EK read, IMDS off, terminated. S3 multipart and VM Import (the publisher's calls) landed with phase D (`5855f29`: `crates/banlieue-aws/src/{s3,publish}.rs` and their fakes); Service Quotas over JSON 1.1 and `DescribeVolumes`/`DeleteVolume` with phase C (2026-11-30: `quotas.rs`, `volume.rs`) |
| B | API: `EC2Machine` and `EC2MachineTemplate`, `ec2` provider class, admission for what the class refuses (`installMode: Deferred`, ISO images, user data over 16 KiB, an architecture mismatch, `tpmEnabled` on an AMI without TPM support), `regen-crds`, examples. **Landed (2026-11-27):** `EC2Machine` (`ec2m`) and `EC2MachineTemplate` (`ec2mt`) with `providerID` `aws:///<zone>/<instance-id>` and its parser, `status.zoneId`, `imdsDisabled` and `tpmEndorsementPublicKeys` (ADR-0167 Decision 1); `Provider.spec.connection.ec2` (region, role ARN, optional STS VPC endpoint, KMS key, extra tags, publisher role, staging bucket and VM Import role); identifier shapes in `crates/banlieue-api/src/aws.rs`, enforced both as CRD patterns and in Rust; user data over 16,384 bytes refused by the `EC2Machine` schema and `validate()`; admission: ec2 in `provider-connection.yaml` (endpoint and STS pinned to the region's AWS names), the new `provider-ec2-governance.yaml` (tags), `vmimage-cloud-install-mode.yaml` (Deferred; no ISO source kind exists), `machine-provider-ref.yaml`, `provider-jobs.yaml` (`banlieue-ec2-publisher`) and `ekTrustBundle` refused on ec2 (ADR-0167 Decision 2), each evaluated offline as CEL; CRDs and API reference regenerated; `examples/33-virtualmachine-ec2.yaml`. **Closed in phase E (2026-11-27):** `trustedBoot` refused on an image with an `ec2` source at admission (`vmimage-cloud-install-mode.yaml`) and again in scheduling (`TrustedBootUnsupported`); the class's instance type against the image's architecture (`ArchitectureMismatch`, from the provider's `amd64VmClasses`/`arm64VmClasses`); `tpmEnabled` on a type without NitroTPM (`NitroTpmUnsupported`); `tpmEndorsementPublicKeys` mirrored to the `VirtualMachine` and a bound claim. Also closed in phase E: a hand-published `Template` AMI's own architecture and `TpmSupport=v2.0`/`BootMode=uefi`, read with `DescribeImages` and recorded on the image's row (`ArchitectureMismatch` on the AMI's architecture, `AmiTpmUnsupported`). **Closed 2026-11-30:** a published AMI's attributes (a `Url` source's AMI is read with `DescribeImages` like a `Template` one and recorded on its row, `crates/banlieue-provider-ec2/src/reconciler/image.rs`); `Provider.spec.connection.ec2.serviceQuotasEndpoint` for phase C, pinned to the region at admission (`provider-connection.yaml`) and in `Ec2Connection::validate`, CRDs and API reference regenerated | ✅ 2026-11-30, unit tested |
| C | Provider: create, observe, stop, start, terminate, adopt by tag, zone retry on `InsufficientInstanceCapacity`, quota and offered types per zone on `Provider.status`. **Landed (2026-11-27), unit tested against `FakeEc2`, not run live:** `crates/banlieue-provider-ec2` and `banlieue provider ec2`. `EC2Machine`: finalizer, adoption by the ownership tag, `RunInstances` with the UID-and-zone client token (never awaited; a fresh ID not yet visible is not gone), state, addresses, zone ID and `providerID`, `GuestReady` from this instance's console line, IMDS off after it, both EK public keys (not found right at `running` retried), stop and start, terminate on delete (any instance tagged with the UID, already gone is success), `ZoneUnavailable` for no capacity or a type not offered (ADR-0173) with the exponential create back-off, throttling requeued. `Provider`: one failure domain per zone offering a mapped type (name and zone ID, `vmClasses`, `tpmVmClasses`), storage and network classes, the orphan sweep (home-namespace-only for a home-only provider) and its metrics. Credentials per ADR-0174 Decision 6 (`WebIdentitySource`, 900 s sessions, STS VPC endpoint honoured), extra tags merged under banlieue's own. `deploy/provider-ec2/rbac/` and `deploy/network-policies/provider-ec2.yaml`. `FakeEc2` now refuses an EK read on a `pending` instance and can answer not found right after `running`. **Landed 2026-11-30, unit tested:** the leftover-volume check (once every instance is gone, `available` volumes carrying the machine's UID, kind and `Provider` tags are deleted and in-use ones waited on, `reconciler/ec2machine.rs`; `DescribeVolumes` and a tag-scoped `DeleteVolume`); On-Demand vCPU quota headroom as `capacity.cpus` (`GetServiceQuota` less the region's active On-Demand instances, `reconciler/provider.rs`); the `Throttled` condition (`SustainedThrottling`, `NotThrottled`); the grants in `deploy/provider-ec2/iam/runtime/provider-ec2.json` and the `runtime-base.json` boundary; the unused `vmimages/finalizers` grant dropped from the ClusterRole. **Run live 2026-11-30:** `make ec2-e2e` (`tests/e2e_machine.rs`) passed in 232 s: one hardened instance whose launch tags, the network interface's included, passed the policy, one tagged volume, `GuestReady`, provisioned and `InternalIP` 145 s after scheduling, IMDS off, the user-data marker on the console, `PoweredOff` in 10 s, `PoweredOn` in 5 s, delete in 65 s, and nothing left in the account; the operator-rendered `Provider` was Ready on its first reconcile (three zones, offerings, vCPU headroom from `GetServiceQuota`, TPM classes, `Throttled` False). The zone retry on `InsufficientInstanceCapacity` is closed as verified against `FakeEc2` (2026-12-02): EC2 cannot be made to refuse capacity on demand. **Run live 2026-12-02 with a customer managed key** (`connection.ec2.kmsKeyId`) and `deploy/network-policies/provider-ec2.yaml` enforced: `make ec2-e2e` passed in 148 s with every volume encrypted with that key (`tests/e2e_machine.rs` checks each volume's key when the connection sets one). The operator's `ec2` workload landed with phase E. Phase E also publishes `amd64VmClasses` and `arm64VmClasses` per failure domain **IAM split by owner 2026-12-03** (ADR-0174 amended): `deploy/provider-ec2/iam/bootstrap/` for grants on what the site creates before banlieue starts (subnets, security groups, staging bucket, VM Import role, KMS key; a CCoE or Terraform provides them), `iam/runtime/` for what banlieue creates, `bootstrap-base.json` beside `runtime-base.json` rendered as one `boundary.json`, role names as placeholders; `make ec2-iam-check` enforces the split and `make ec2-iam-check-test` tests it; applied live and `make ec2-e2e` passed under it. | ✅ 2026-12-02 |
| D | Images: the publish Job for EC2 (ADR-0162 Decision 9: stream-optimized VMDK writer in `banlieue-diskformat`, S3 multipart staging, `ImportSnapshot`, `RegisterImage`, adoption by tag), AMIs consumed by digest; `Template` for hand-published AMIs; the guest layer and `banlieue-guest-ec2` helper (ADR-0175). **`Template` landed early, with phase E (2026-11-27):** the provider's `VMImage` reconciler reads a `Template` AMI with `DescribeImages` (new in `banlieue-aws`: `Ec2Api::describe_image`, `FakeEc2::add_image`, a live test) and writes a regional row per `ec2` `Provider`: ready with `status.perProvider[].ec2` (architecture, root device name, boot mode, TPM support, ENA) and `minOsDiskSizeGiB` from the root snapshot, or not ready as `InvalidRef`, `AmiNotFound`, `AmiNotAvailable`, `AmiNotEbsBacked`, `AmiArchitectureUnsupported`, `AmiRootDeviceInvalid` or `AmiDescribeFailed`; throttling and EC2 or network failures keep the row as it was (`AmiUnverified` when there is none). `Url` and other kinds are `UnsupportedSourceKind`; its ClusterRole gained `vmimages` read and `vmimages/status` write. The controller boots a `Url` source from the provider's ready row's `resolvedRef`. **Publish Job landed (`5855f29`, 2026-11-28; operator wiring 2026-11-30), unit tested:** the stream-optimized VMDK writer (`crates/banlieue-diskformat/src/vmdk.rs`), S3 multipart staging and VM Import calls (`crates/banlieue-aws/src/{s3,publish}.rs`), `banlieue provider ec2 image-publish` (`crates/banlieue-provider-ec2/src/{image_publish,publish}.rs`: SHA-256 checked before any upload, adoption by owner tag, the source digest in the description because an account's tag policy may cap the keys), and the provider's `Url` orchestration (`reconciler/{image,ami,publish_job}.rs`, finalizer `banlieue.io/vmimage-ec2`). Since 2026-11-30 an operator-managed provider starts (`--import-image`, `--build-toleration`) and gets a Job `Role` in the build namespace (`job_rules`), `banlieue bootstrap imagebuilder` ships `banlieue-ec2-publisher` (no RBAC, no API token), and the two IAM roles have fixed names, `banlieue-provider` and `banlieue-publisher`, under the `deploy/provider-ec2/iam/runtime-base.json` boundary. **Guest layer landed (2026-11-30, ADR-0175), unit tested:** `crates/banlieue-guest-ec2` (`userdata`, `grow`, `ready`), the layer in `crates/banlieue-imagebuilder/src/ec2_guest.rs` (`--ec2-guest-image`, refused builds as `Ec2GuestImageUnset`), `Dockerfile.ec2-guest`, `make ec2-guest-binary`, `ec2-guest-image`, `ec2-guest-release-ref`. **Run live 2026-11-30:** the in-cluster Job, as `banlieue-ec2-publisher` under `banlieue-publisher` and the boundary, staged a 1.2 GB raw disk as a 242 MB stream-optimized VMDK by multipart upload with no S3 read (its object-size probe refused by the no-read policy, handled as designed) and registered a UEFI, ENA AMI tagged to its `Provider` and `VMImage`, the source digest in its description; the row's `sourceDigest` equalled the build's checksum and the staged object was deleted; a second, `firstBootSealing` image registered with `TpmSupport` v2.0. The run found that VM Import refuses a role holding only `iam-vmimport-s3.json`: the new `deploy/provider-ec2/iam/setup/iam-vmimport-ec2.json` (`ec2:CopySnapshot`, `ec2:DescribeSnapshots`) is the minimum it needs. The guest layer booted on EC2: recovery boot, Kairos reset, user data applied on the active boot and `GuestReady` 20 s into it. The publish Job's NetworkPolicy is in the tree (`deploy/network-policies/ec2-publish.yaml`), not exercised live. **Found live 2026-11-30, fixed 2026-12-01:** across that day's runs, 2 of about 20 instance boots of banlieue-published Kairos AMIs failed in the guest's first boot. Cause found (upstream, not banlieue code): on the recovery first boot of an AuroraBoot raw image, Kairos's yip layout step adds `COS_STATE` and `COS_PERSISTENT`, and systemd-udevd (259 or later) removes them from the kernel before `mkfs` runs, so both are left unformatted (kairos-io/kairos#6239, mudler/yip#363; the fixes are open and unreleased in Kairos v4.8.0). Without encrypt-on-boot the node idles in recovery; with it, encrypt-on-boot refuses the unformatted partition on every boot. 17 further boots were clean (2 of 26 in all). It affects every backend that boots a raw image, not only EC2. A plain-image instance stayed in the recovery system and its self-reset never completed (no `GuestReady`); a sealed-image instance stopped with Kairos's "Encrypt on boot: configured partition not found ... the filesystem on partition COS_PERSISTENT could not be determined" and rebooted in a loop. The pool's provisioning timeout replaced both members, so no pool stayed degraded, but a `VirtualMachine` outside a pool stays not ready. **Fixed 2026-12-01 by pre-laying** (ADR-0175 and ADR-0113 amended): the image builder refuses an `ec2` image without `spec.prelay` (`Ec2NeedsPrelay`), so no instance runs the layout step, and the pre-lay script lays both partitions out on the host, so the build boot does not either. Rebuilt pre-laid in-cluster on a node with nested KVM, all four suites passed again (machine 158 s, orphan 116 s, pool 237 s, sealed pool 269 s) and the two pool suites twice more: 20 of 20 first boots reached `GuestReady`, pool warm-up 50 to 110 s, refill 35 to 80 s. **Closed 2026-12-02:** the release job (`docker-ec2-guest` in `.github/workflows/build.yaml` builds, signs and publishes `ghcr.io/firestoned/banlieue-ec2-guest`, and each release names its digest in `ec2-guest-image.txt`); a publish and delete under `ec2-publish.yaml` with a customer managed key on the imported snapshot (VM Import refuses a `kms:ViaService` condition on its key grant, so `iam-vmimport-kms.json` names the key only). **`aarch64` (2026-12-03):** `--ec2-guest-image-arm64`, the bundle chosen by `spec.architecture`, both bundles from one CI push (`ec2-guest-image-arm64.txt`), `arm64` pre-laying under emulation; published and booted on Graviton. | ✅ |
| E | Controller dispatch and scheduling; `VirtualMachine` status mirrors the infra CR (non-negotiable 6) | ✅ 2026-11-30 (unit tested 2026-11-27): `InfraKind::Ec2` and `build_ec2_machine` (zone from the failure domain; instance type from `instanceSizes`; AMI from the `ec2` `Template` source, or a `Url` source's published row; root volume size from the class, `volumeType`/`iops`/`throughput` from the storage class target; `subnetId` and comma-separated `securityGroupIds` from the network class target; `kmsKeyId` from the connection; `tpmEnabled` from the class; user data as rendered, refused over 16,384 bytes; deferred install, `trustedBoot`, `efi-secure`, data disks, a second NIC and per-VM CPU, memory or address overrides refused); the controller watches, applies, mirrors and finalizes `EC2Machine`s (`deploy/controller/rbac/clusterrole.yaml`); the status mirror carries provisioned, addresses, conditions (`GuestReady` included), power state and `tpmEndorsementPublicKeys` (new on `VirtualMachine.status` and `VirtualMachineClaim.status`), and `ZoneUnavailable` reaches ADR-0173's re-placement through the same accessor. Scheduling: `ec2` is a cloud class (`InstanceSizeUnmapped`), and step 3d refuses, each as a named reason when it is the only cause, `TrustedBootUnsupported`, `InstanceTypeNotOffered` (`vmClasses`), `ArchitectureMismatch` (`amd64VmClasses`/`arm64VmClasses`, now published by the provider, against the AMI's recorded architecture, else the `VMImage`'s), `AmiTpmUnsupported` (a `tpmEnabled` class on an AMI recorded without `TpmSupport=v2.0` and `BootMode=uefi`) and `NitroTpmUnsupported` (`tpmVmClasses`, replacing the `vtpm` feature on ec2). The `EC2Machine`'s `rootDeviceName` is the AMI's recorded one (`/dev/xvda` when none is recorded). Operator: `ec2` renders a `Managed` workload with a projected ServiceAccount token (audience `sts.amazonaws.com`, 600 s) at `/var/run/secrets/aws/tokens/aws-identity-token` and `AWS_WEB_IDENTITY_TOKEN_FILE`, no Secret; `ec2` joins `COMPILED_BACKENDS` and `SHARED_PROVIDER_BACKENDS`. **Run live 2026-11-30** through `make ec2-e2e` and `make ec2-orphan-e2e`; the run found a placement drift (a VM re-scheduled from a stale read re-applied its `EC2Machine` with another zone after launch), fixed the same day: an existing machine pins its Provider and failure domain (`crates/banlieue-controller/src/reconciler/virtualmachine.rs`, ADR-0125 amended) and `spec.zone` and `spec.failureDomain` are immutable on `EC2Machine` and `AzureVirtualMachine`. Pools ran live too (phase F). **Run live 2026-12-02:** `describe_image_reads_a_real_ami` (`crates/banlieue-aws/tests/live_ec2.rs`) as the provider's own role, through its ServiceAccount token, against a banlieue-published AMI (available, `x86_64`, `/dev/xvda`, 10 GiB EBS root, UEFI, ENA); the run found that EC2 calls a real ID with one digit changed `Malformed`, so the not-found half now takes a deregistered AMI (`BANLIEUE_LIVE_GONE_AMI_ID`), which answers an empty set |
| F | Pools: a `GuestReady` pool warms, is claimed, releases and refills across two zones; sealed pool on NitroTPM; sealing isolation test | ✅ 2026-12-02 (sealing isolation; the rest 2026-11-30), written and run live: `crates/banlieue-provider-ec2/tests/e2e_pool.rs` (a `GuestReady` pool across two zones, claim, a refill that waits on the replacement existing, release; a `tpmEnabled` variant that checks every member's NitroTPM EK public keys against `GetInstanceTpmEkPub` and that no two members share one), `examples/34-virtualmachinepool-ec2-sealed.yaml`, `make ec2-pool-e2e`, `ec2-sealed-pool-e2e`; and the orphan check (`tests/e2e_orphan.rs`, `scripts/ec2-e2e-provider.sh`, `make ec2-orphan-e2e`). **Orphan check passed live 2026-11-30** (137 s: the provider stopped right after the first instance was tagged and restarted, one instance across the restart, adopted with no duplicate, `GuestReady`, nothing left after delete). The run also found pool members created together landing in one zone, fixed the same day (`crates/banlieue-controller/src/reconciler/scheduler.rs`, ADR-0098 amended). **Pool and sealed-pool suites passed live 2026-11-30**, on the build with both controller fixes: `make ec2-pool-e2e` in 332 s (two members warm across two zones in 140 s, a claim bound in 5 s, the replacement `GuestReady` in 135 s, the released member's instance terminated and its volumes gone, nothing left; `readiness=GuestReady sealed=false warm-up(2 members, 2 zones)=140s refill(1 member)=135s`) and `make ec2-sealed-pool-e2e` in 319 s (two members from one AMI each with its own NitroTPM EK, warm across two zones in 145 s, the replacement `GuestReady` in 115 s with its own EK, nothing left; `sealed=true warm-up=145s refill=115s`). **Sealing isolation passed live 2026-12-02** (`tests/e2e_sealing_isolation.rs`, `make ec2-sealing-isolation-e2e`, 966 s): a sealed member unlocked `COS_PERSISTENT` through the device mapper and reported `GuestReady` in 75 s; once stopped, its root volume was copied by snapshot into a new NitroTPM AMI (46 s) by a test-only role (`deploy/provider-ec2/iam/e2e/sealing-isolation-actor.json`, `BANLIEUE_E2E_ACTOR_ROLE_ARN`; no banlieue role holds `ec2:CreateSnapshot`); an instance of the copy, under its own NitroTPM, never ran the boot-stage probe and never reported `GuestReady` (the kernel restarted twice in 480 s; Kairos boots `quiet`, so the unlock failure is on the screen, not the serial console); the original unlocked again in a new boot, and nothing tagged with the run was left. The first three runs found and fixed test bugs (the copy `VMImage` lacked `firstBootSealing`; an EK read right at `running`; the boot loop as evidence) |
| G | Docs and threat model: guide (OIDC provider and role, subnet and security group mapping, first instance, first pool), provider comparison column, threat-model full pass for ADR-0174, ADR-0167 and ADR-0175 | ✅ 2026-12-02: the guide `docs/src/providers/ec2.md` (IAM OIDC provider, the two roles and their boundary, tagging, `Provider`, network, storage and instance-type mapping, `Template` and `Url` images, first instance, publishing, first pool, conditions, troubleshooting); the Amazon EC2 column in `docs/src/providers/comparison.md`, its boot timings labelled as the trial's; the threat-model full pass of 2026-11-30 for ADR-0174, ADR-0167, ADR-0175 and ADR-0162 Decision 9 as in the tree (TB-4 EC2 and the new TB-25). A threat-model pass after the live run (2026-11-30, evening: the §8 live-verification row rewritten, TB-25's VM Import role, immutable cloud-machine placement). **Closed 2026-12-02:** ADR-0167 Decision 3's attestation section (`docs/src/providers/ec2.md` section 9: the SPIRE `tpm` attestor's `hash_path` allowlist from the published EK public keys); the harness column (`BANLIEUE_BENCH_GUEST=none` in `crates/banlieue-controller/tests/bench_provider.rs`: the control-plane rows and `GuestReady`, for a backend whose guests the runner cannot reach; run on EC2 2026-12-02, three runs on `t3.small` from a pre-laid image: `Ready` and the address 7.2 s, `GuestReady` 42.8 s (41.8 to 79.6 s), delete 24 s, in `docs/src/providers/comparison.md`; the run also pinned runs to the Provider's published failure domains, since a cloud Provider's are per zone); a threat-model full pass for the closing work. The pool numbers from phase F's run are in the comparison (2026-11-30) |

## Out of scope

Creating VPCs, subnets, security groups or load balancers; public and
Elastic IPs; Spot instances and Auto Scaling groups; instance profiles;
Dedicated Hosts (for Mac instances, now roadmap 28); Nitro Enclaves (now
roadmap 27); `.metal` instance types as hosts for
banlieue's own host-resident providers (a different idea: a later roadmap
could run Cloud Hypervisor or Firecracker on a bare-metal instance).

## Read first

Roadmap 22 and its ADRs, then ADR-0043, 0045, 0049, 0088, 0101 and 0133.

## Definition of done

- [x] Stop condition above, verified live against a real account (no
      account ID, ARN or resource ID committed). *2026-11-30: `make ec2-e2e`
      (user data, `GuestReady`, private address, IMDS off, delete with
      nothing left, web identity with no access key) and `make
      ec2-sealed-pool-e2e` (a `GuestReady`, `tpmEnabled` pool warmed across
      two zones in 145 s and refilled in 115 s, booted from AMIs banlieue
      published); the pool numbers are in the provider comparison. The 2 of
      about 20 first boots that failed that day are fixed by pre-laying
      (2026-12-01, phase D): 20 of 20 since.*
- [x] ADR-0174, ADR-0167 and ADR-0175 accepted, each with its threat-model
      pass. *All three Accepted; the passes of 2026-11-28 and 2026-11-30
      cover what is in the tree, and a pass after the live run of
      2026-11-30. 2026-12-01: ADR-0174 amended (no static access key
      mode; the experimental key path and its flags removed), with its
      pass. 2026-12-08: ADR-0185 reverses that for a per-`Provider`
      fallback where federation is unworkable (the key signs or
      assumes a configured role; federation stays the default), with its pass. 2026-12-02: ADR-0167 Decisions 3 and 4 and ADR-0175's release
      job built, with a pass. 2026-12-03: ADR-0175 amended for Graviton
      (the `aarch64` bundle, `arm64` pre-laying), with its pass.*
- [x] Orphan sweep verified: kill the provider mid-create, restart it, and
      nothing is left behind or duplicated. *`make ec2-orphan-e2e`
      (`crates/banlieue-provider-ec2/tests/e2e_orphan.rs`) passed live
      2026-11-30: one instance across the restart, nothing left. That run
      proved neither adoption of an unrecorded instance nor the sweep; both
      passed live 2027-01-01 on v0.7.9 (3 of 3, 1592 s): adopted by its tag,
      and an orphan left alone at 92 s, terminated at 1315 s, with a live
      machine untouched.*
- [x] `cargo deny` clean. *`make cargo-deny` passes in CI on `main`.*
- [x] Provider comparison and `ROADMAPS.md` updated. *Both updated
      (2026-11-30); the comparison carries phase F's pool numbers beside the
      trial timings.*
