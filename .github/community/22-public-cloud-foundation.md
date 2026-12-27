# 22: Public-cloud providers, the shared foundation and cloud images

> **Goal.** banlieue can place a `VirtualMachine` (and a `VirtualMachinePool`
> member) in a public cloud as well as on a host it runs. Three providers
> build on this roadmap: Azure virtual machines (roadmap 23), Amazon EC2
> instances (roadmap 24) and AWS Lambda MicroVMs (roadmap 25). This roadmap
> holds what they share, decided once: how a cloud `Provider` is shaped, how
> it authenticates without a long-lived key, how a `VMClass` becomes an
> instance size, what capacity means when the hardware is not ours, how
> banlieue tags and finds what it created, and, above all, **how a
> `VMImage` is published into each cloud** so a `VirtualMachine` can boot
> from it.
>
> **Stop condition.** One `VMImage` built by `banlieue-imagebuilder` is
> published, without a hand step, as an AMI in an AWS account, as an image
> version in an Azure Compute Gallery, and (for an image of that kind) as a
> Lambda MicroVM image; each publication appears on the `VMImage`'s
> per-Provider status with the cloud's own identifier and the source digest
> it came from; deleting the `VMImage` removes every published copy that
> banlieue created and nothing else. Both cloud providers authenticate by
> workload identity federation from their own ServiceAccount, with no cloud
> key stored in the cluster.
>
> **Status (2026-12-05): phases A to G are in the tree; what is left is live
> proof.** Phase C landed as the shared crate `banlieue-cloud` (ADR-0158
> Decision 7): ownership tags, the orphan sweep, quota as capacity and the
> create back-off with the zone skip, one copy for both providers, which also
> made an empty owner UID never ours on Azure and wired EC2's zone skips
> (ADR-0178). Phase G is decided and built (ADR-0184): one `VMImage` naming
> EC2 and Azure builds and pre-lays once, the Azure helper grows a pre-laid
> disk through the grow code both helpers now share (`banlieue-guest-disk`).
> The cost guard is a harness (ADR-0158 Decision 8): every EC2 and Azure
> live or e2e suite fails on what an earlier run left. The EC2 image deletion
> lifecycle ran live on 2026-12-05 (both AMIs and snapshots deleted by the
> publisher role, nothing else). Still open: a live run of one `VMImage`
> published to both clouds, and Azure's image deletion lifecycle live. *The
> stop condition's Lambda MicroVM publication ran live in-cluster with
> roadmap 25 (publish 2026-12-07, delete 2026-12-10).*
>
> **Status (2026-11-30): both halves of phases A to F are in the tree; the
> Azure half is live-verified, the AWS half ran live on 2026-11-30.** Phase 0 is
> closed (below). The AWS half landed with roadmap 24: an `ec2` `Provider`
> connection, quota as capacity, least-privilege IAM documents per role with
> one permissions boundary (`deploy/provider-ec2/iam/`), the operator's
> projected `sts.amazonaws.com` token, a publish Job through VM Import
> (ADR-0162 Decision 9, which replaced the EBS direct APIs below) and the EC2
> guest helper (ADR-0175). On 2026-11-30 it ran live in the production
> topology against a real account: the operator-rendered `ec2` `Provider`
> Ready through web identity under the permissions boundary, the in-cluster
> publish Job publishing AMIs (after the VM Import role gained
> `iam-vmimport-ec2.json`, found missing by that run), the guest helper
> booting, and all four of roadmap 24's e2e suites (machine, orphan, pool,
> sealed pool) passing. Open on AWS: 2 of about 20 first boots of published
> Kairos AMIs failed in the guest (roadmap 24, root cause under investigation). Phase C (a shared cloud
> crate) and G are not started. The paragraph that follows is the status of
> 2026-11-24, kept for its record of the Azure trial.
>
> **Status (2026-11-24): phase 0 half done (the Azure half); ADR-0158 to
> ADR-0163 Accepted.** Roadmap 23's live trial answered the Azure side of
> every phase 0 question and the ADRs record it: one `Provider` per
> subscription and region with zones as the subscription sees them,
> `banlieue-*` ownership tags (Azure rejects `/`) and an orphan sweep
> (ADR-0158); workload identity federation **verified end to end** from a
> cluster whose issuer was published as two static files (ADR-0159); a
> first-party ARM client, since the official Rust crates are at 0.0.1
> (ADR-0164); a gallery image published by direct upload with NVMe declared
> on both the definition and the snapshot (ADR-0162); `GuestReady` from
> Azure's own ready handshake (ADR-0163). Still open: everything AWS (the SDK
> and the EC2/STS/EBS post-quantum measurements; the TLS provider was decided
> for the whole workspace by ADR-0170 on 2026-11-26: aws-lc-rs, X25519MLKEM768
> offered first, `ring` banned), and the
> live-test cost guard as a harness rather than a habit. Roadmap 23 phase A
> has started the Azure client (`crates/banlieue-azure`); the table below
> records what of phases A to F is in the tree (2026-11-27 audit).

Baseline when written: `dca5f45` (2026-11-19). ADRs 0001 to 0144 exist or are
reserved. **Roadmaps 22 to 25 together reserve ADR-0158 to ADR-0169**; this
one takes ADR-0158 to ADR-0163. Renumber at landing if anything else claims
them first. *Renumbered 2026-11-19:* the block was ADR-0145 to ADR-0156, until
ADR-0145 (the controller progress audit) and ADR-0157 (credential references)
landed first; every number in roadmaps 22 to 25 moved up by 13.

## Why public clouds, and why in banlieue

banlieue's value is one `VirtualMachine` API and one pool and claim model
over unlike backends. Until now every backend has been something the
operator runs. A cloud backend adds burst capacity, regions the operator
has no hardware in, and, for sandboxes, a backend nobody has to patch.

What banlieue is **not** doing here: replacing Cluster API's own cloud
providers. A Cluster API cluster on AWS or Azure should use CAPA or CAPZ,
which manage the VPC or VNet, load balancers and control plane around the
machines. banlieue's cloud providers create machines inside networks an
admin already has, exactly as its vSphere provider creates VMs on port
groups an admin already has (non-negotiable 4: explicit over implicit).
They still satisfy the InfraMachine contract (non-negotiable 2), so a
`MachineDeployment` can use them, but they ship no InfraCluster that builds
cloud networking.

## Decisions this roadmap makes (one ADR each)

### ADR-0158: shape of a cloud provider class

- **Deployment `Managed`**, in the cluster, like vSphere and Proxmox
  (ADR-0003, ADR-0012): one provider workload per `Provider`, its own
  ServiceAccount and Role. Not host-resident: there is no host.
- **One `Provider` is one account (or subscription) in one region.** Images,
  quotas and networks are regional in both clouds, so a region is the
  natural unit. Two regions are two `Provider`s, scheduled across like two
  vCenters.
- **Failure domains are the region's availability zones**, published on
  `Provider.status` the way vSphere publishes failure domains (ADR-0002,
  ADR-0023, ADR-0030). `ScopedTarget` is keyed by `(datacenter, cluster)`
  today; the ADR decides whether a zone fills one of those slots or the
  type gains a zone key. Placement across zones reuses ADR-0098 unchanged.
- **Ownership marker on every cloud resource**: a tag carrying the owning
  object's UID and the `Provider`'s name, the cloud equivalent of
  ADR-0101's vSphere marker. banlieue deletes only what carries its marker,
  and adopts a tagged resource instead of creating a second one (a create
  that times out on the client may have succeeded on the server).
- **Orphan sweep.** A resource that bills by the second and outlives its
  object is a cost, not just litter. The provider lists its own tagged
  resources on a slow cadence and deletes any whose owner no longer exists,
  after a grace period, logging each deletion. This is a reconcile over a
  listed snapshot, not a poll in the reconcile path.

### ADR-0159: credentials by workload identity federation

The provider's ServiceAccount token is the only credential. AWS trusts it
through an IAM OIDC identity provider and `AssumeRoleWithWebIdentity`;
Azure through a federated identity credential on a user-assigned managed
identity or app registration. No access key, client secret or certificate
is stored in a `Secret`, which removes a rotation problem (ADR-0095) and a
Secret read from the provider's Role.

- Each `Provider` names its role or identity in spec; the operator renders
  a projected token with that cloud's audience into the provider's pod.
- **Prerequisite the ADR must state plainly:** the cluster's service account
  issuer must be published where the cloud can fetch its OIDC discovery
  document and keys. A cluster whose issuer is not reachable cannot use
  these providers without that step. The guide documents it; banlieue does
  not publish the issuer for you.
- Least privilege per class: the ADR lists the exact actions each provider
  needs (and the image publisher, separately), as a policy document in
  `deploy/`, scoped by tag condition where the cloud supports it.
- Static keys from a `Secret` are a documented fallback only if federation
  proves unworkable somewhere specific; the default and the examples use
  federation. EC2 ships no fallback at all (ADR-0174 as amended
  2026-12-01).

### ADR-0160: a `VMClass` becomes an instance size by explicit mapping

A cloud does not take "4 vCPU, 16 GiB"; it takes `m7i.xlarge` or
`Standard_D4s_v5`. The admin maps each `VMClass` to an instance size per
`Provider` (a new capability list beside `storageClasses` and
`networkClasses`), and the provider reports which mapped sizes are offered
in which zone. No best-fit guessing: a class with no mapping is not
schedulable on that `Provider`, and the scheduler says so. Storage classes
map to disk SKUs (`gp3`, `io2`; `Premium_LRS`, `PremiumV2_LRS`); network
classes map to subnet and security group (or NSG) identifiers per zone.

### ADR-0161: capacity on a cloud is quota, not measured hardware

ADR-0128 has every provider publish measured capacity. A cloud has no host
to measure. The provider publishes **quota headroom** (vCPU quota per
instance family in the region, from Service Quotas or the Compute usage
API) and the scheduler treats it as ADR-0107 treats capacity. The ADR must
also cover the failure quota cannot predict: the cloud has no capacity for
that size in that zone right now (`InsufficientInstanceCapacity`,
`ZonalAllocationFailed`). That is a placement failure on one zone, retried
in another zone of the same `Provider` with back-off, and surfaced as a
condition, never a silent spin.

### ADR-0162: publishing a `VMImage` into a cloud

This is the centre of the roadmap. Today `banlieue-imagebuilder` produces a
raw disk (ADR-0010) and an OCI artifact for host-resident providers
(ADR-0064); each provider imports from there. A cloud image is a different
kind of thing: a registered, regional, billable object in the cloud's own
catalogue. The ADR decides:

1. **Who publishes.** A publish Job in the imagebuild namespace (ADR-0016)
   with its own federated identity, separate from the provider's, because
   publishing (create snapshot, register image) needs rights the runtime
   provider should not hold. The provider only reads that a published image
   exists and boots it.
2. **What is published, per cloud.**

   | Cloud | Artifact uploaded | Registered as | First-party path |
   | --- | --- | --- | --- |
   | EC2 | raw disk | EBS snapshot, then AMI (`RegisterImage`, `BootMode=uefi`, `TpmSupport=v2.0` when the class needs a vTPM) | EBS direct APIs (`StartSnapshot`, `PutSnapshotBlock`, `CompleteSnapshot`): no S3 bucket, no `vmimport` service role. `ImportSnapshot` from S3 is the fallback the ADR weighs |
   | Azure | fixed VHD (raw plus a 512-byte footer; banlieue writes it, no `qemu-img`) | managed disk by direct upload, then an image version in an Azure Compute Gallery image definition (`SecurityType=TrustedLaunch` when the class needs a vTPM) | direct upload to a managed disk through a short-lived write SAS; page blob as the fallback |
   | Lambda MicroVMs | build context (Dockerfile plus content) as a zip in S3 | MicroVM image from a managed base image | the service builds it; banlieue uploads and calls the create API (roadmap 25) |

3. **How the `VMImage` asks for it.** Explicitly (non-negotiable 4): either a
   per-Provider publish target on the `VMImage`, or a publish policy on the
   cloud `Provider` that names which images it carries. Status gains one
   entry per Provider with the cloud identifier (AMI ID, gallery image
   version ID, MicroVM image ARN), the region, and **the source digest it
   was published from**, so a rebuilt image is a new publication, never an
   overwrite in place. `ImageSourceKind::Template` keeps working for an
   image an admin published by hand (an existing AMI or gallery version),
   for brownfield.
4. **Lifetime.** A publication banlieue created carries the ownership tag
   and is deleted when its `VMImage` is deleted or rebuilt and no machine
   still references it; a hand-published `Template` image is never touched
   (ADR-0028's template deletion lifecycle, applied to clouds).
5. **Integrity.** The publish Job verifies the source digest before upload
   and records what it registered; a provider boots only an image whose
   recorded digest matches the `VMImage` it was asked for.
6. **Pre-laid and sealed images.** ADR-0113's pre-lay runs before publish,
   so a cloud image is already pre-laid. First-boot sealing (ADR-0088) is
   valid only where the instance gets a vTPM (Azure Trusted Launch, EC2
   NitroTPM); the ADR states which `VMImage` flags each target accepts.

`BuildArtifactKind` grows a VHD (or the publish Job converts on the fly);
whichever, roadmap 15's first-party VMDK writer and this VHD writer should
share one disk-format module rather than grow two.

### ADR-0163: `GuestReady` on a cloud

ADR-0043 gives `GuestReady` one condition and a per-backend transport
(guestinfo on vSphere, the guest agent on libvirt, vsock on Cloud
Hypervisor). A cloud instance has no host channel banlieue controls. The
candidate transports, for the ADR to choose between with measurements:

- the **serial console**, read by API (EC2 `GetConsoleOutput` with
  `Latest`; Azure boot diagnostics with managed storage). Read-only, no
  agent, no credential in the guest; the question is latency and rate
  limits;
- a **cloud guest agent** (SSM on EC2, the Azure guest agent): needs an
  agent and, on EC2, an instance role. Weighed against the read-only rule
  ADR-0043 and ADR-0045 hold to;
- a guest that **calls out** to an endpoint: rejected unless the others fail,
  because it puts a credential in the guest.

## Questions for phase 0 (no code until answered)

- **SDK and TLS stack.** *TLS half answered 2026-11-26 by ADR-0170: the
  workspace's rustls runs on `aws-lc-rs` with X25519MLKEM768 first, and
  `ring` is banned by `deny.toml`. The SDK half was answered by ADR-0174 (a first-party SigV4 client, `crates/banlieue-aws`).* Originally: the workspace's rustls ran on `ring`. The AWS SDK
  for Rust defaults to `aws-lc-rs`, a native dependency, and post-quantum
  key exchange (X25519MLKEM768) needs `aws-lc-rs` anyway. Decide once for
  the workspace: move the process provider to `aws-lc-rs` (and accept its C
  build), or call AWS through a first-party SigV4 client on the existing
  `reqwest`. For Azure there is no maintained official Rust crate for the
  Compute management plane, so a first-party ARM client (as
  `banlieue-proxmox` and `banlieue-libvirt` are first-party) is the
  expected answer; confirm it.
- **Post-quantum per link.** Measure which cloud endpoints (STS, EC2, EBS
  direct, ARM, Entra ID token endpoint, Lambda) negotiate X25519MLKEM768
  today, and record the ones that do not.
- **Cost guard for live tests.** Every live and e2e test creates billable
  resources. The harness tags them, deletes them in a drop guard and on
  the next run, and fails loudly if a previous run left anything. Account,
  subscription and region come from the environment, never the repo
  (`rules/no-real-infrastructure.md`).

## Phases

| Phase | What | Status |
| --- | --- | --- |
| 0 | The phase 0 questions above, answered in ADR-0158 and ADR-0159 | ✅ *Closed 2026-11-27 against the tree:* Azure half by roadmap 23's investigation; ADR-0158 to ADR-0163 Accepted (2026-11-24); AWS SDK and TLS decided by ADR-0174 and ADR-0170 (first-party client on aws-lc-rs), post-quantum links measured (roadmap 24 investigation). The cost guard is not yet a harness for EC2 (`crates/banlieue-aws/tests/live_ec2.rs` has no leftover check; the Azure lifecycle test fails on leftovers). *2026-12-05: the cost guard is a harness (ADR-0158 Decision 8): every EC2 e2e suite (`Fixture::refuse_leftovers`, `crates/banlieue-provider-ec2/tests/common/mod.rs`), `live_ec2`'s launch test and both Azure e2e suites list what an earlier run of the same suite left, by the suite's own marker, and fail naming each resource without deleting it (`crates/banlieue-cloud/src/leftovers.rs`)* |
| A | API: cloud `Provider` connection (account or subscription, region, identity), instance-size mapping, zone failure domains, quota on status; `VMImage` publish targets and per-Provider publication status; `regen-crds`, examples | ✅ 2026-11-30 (the EC2 half run live 2026-11-30). Azure half (2026-11-26): `Provider.spec.connection.azure` (subscription, region, identity), `instanceSizes`, zone failure domains, quota as capacity; `imageGallery` and `publisher` for publishing, and `ImagePerProviderStatus` `sourceDigest`, `minOsDiskSizeGiB`, `supersededRefs`, CRDs regenerated. Publish targets are the `VMImage`'s cloud `Url` source entry (ADR-0162 Decision 4, amended), not a separate list. **EC2 half (roadmap 24, 2026-11-27 to 2026-11-30), unit tested and run live 2026-11-30 (the `Provider` Ready with zones, offerings and vCPU headroom):** `Provider.spec.connection.ec2` (region, role ARN, STS, EC2 and Service Quotas endpoints pinned to the region, KMS key, extra tags, `publisher` with its role, staging bucket and VM Import role), `instanceSizes`, zone failure domains with zone IDs, On-Demand vCPU quota headroom as capacity, and the `ec2` attributes on the per-Provider row |
| B | Operator renders the projected token with the cloud audience; federation guide; least-privilege policy documents in `deploy/` for each provider and for the publisher | ✅ 2026-11-30 (the AWS half run live 2026-11-30). Azure half (2026-11-27 audit): the operator renders the Azure token volume (`crates/banlieue-operator/src/workload.rs`), roles in `deploy/provider-azure/` (`role-definition.json`, `publisher-role-definition.json`), federation guide in `docs/src/providers/azure.md`. **AWS half (2026-11-30), unit tested and run live 2026-11-30 (Access Analyzer: no finding on any identity policy, the bucket policy or the VM Import trust; no customer managed key used, so `kms.json` is not verified live):** the operator renders the provider's projected token (audience `sts.amazonaws.com`, 600 s; `crates/banlieue-operator/src/workload.rs`), and the publish Job carries its own (3600 s) as `banlieue-ec2-publisher`, which holds no RBAC (`deploy/imagebuilder/rbac/serviceaccount-ec2-publisher.yaml`); least-privilege policy documents in `deploy/provider-ec2/iam/`: `setup/` (what the site's cloud team creates once: OIDC provider, role trust, staging bucket and its policy, VM Import role, whose `iam-vmimport-ec2.json` the live run added), `runtime/` per role and per AWS resource (`provider-ec2.json`, `provider-ami.json` for `banlieue-provider`; `publisher-ami.json`, `publisher-s3.json`, `publisher-iam.json` for `banlieue-publisher`; `kms.json`, `source-binding.json` for both), `runtime-base.json` as both roles' permissions boundary (`make ec2-iam-check` keeps every runtime grant inside it), and `incident/revoke-sessions.json`; federation guide in `docs/src/providers/ec2.md` |
| C | Shared cloud crate (name decided in ADR-0158): ownership tags, adopt-or-create, orphan sweep, quota-to-capacity, zone retry on capacity errors | ✅ 2026-12-05: `crates/banlieue-cloud` (ADR-0158 Decision 7), depending on neither cloud client (its default features are std only, which the clients use; `provider` adds the Kubernetes parts the providers use). Modules `tags` (keys, `OwnershipTags`, `owned_by`, the ours/foreign/absent verdict), `sweep` (cadence, grace, cap, candidates over a `Tagged` view, pacing, clock, metrics), `capacity` (headroom, zone capacity), `create_retry` (back-off, failure classes, the zone refusal and its `zoneSkips` write), `leftovers` (the cost guard's pure half). Both providers use it; metric names, reasons and messages unchanged. Settled on the stricter side: an empty owner UID is never ours (Azure matched it before), a throttled sweep carries the retry hint on both. EC2 now records and publishes zone skips (ADR-0178, field manager `banlieue.io/provider-ec2-zone-skips`) |
| D | Image publish Job: EC2 (EBS direct, AMI), Azure (VHD writer, direct upload, gallery version), digest recorded, deletion lifecycle; Lambda MicroVM publish lands in roadmap 25 | 🔶 Azure orchestration written and unit tested (2026-11-26), and **verified live the same day** (roadmap 23 phase D: a `Url` source built, measured, published into a gallery by the Job, and booted to `GuestReady` in about 61 s; deletion lifecycle not yet exercised live): the Azure provider's `VMImage` reconciler reads the version for the build's digest by name and keeps the gallery to the declared state (publish Job when missing or deleted by hand, retry after failure, delete-mode Jobs for superseded versions and on `VMImage` deletion once no machine references them, finalizer `banlieue.io/vmimage-azure`); the controller boots the published version. Publish Jobs run as `banlieue-azure-publisher` with the publisher's own role (`deploy/provider-azure/publisher-role-definition.json`). The publisher itself (VHD writer, direct upload, gallery version) is the `image-publish` command. **EC2 (roadmap 24, unit tested; ran from a local runner 2026-11-28, and as the in-cluster Job 2026-11-30: a UEFI, ENA AMI whose row's digest equalled the build's, and a `TpmSupport` v2.0 one):** through VM Import, not the EBS direct APIs (ADR-0162 Decision 9, so this row's "EBS direct" is superseded): a stream-optimized VMDK (`crates/banlieue-diskformat/src/vmdk.rs`) staged in the site's S3 bucket, `ImportSnapshot`, `RegisterImage`; the digest checked before upload and recorded in the AMI's description; the EC2 provider's `Url` orchestration with publish and delete Jobs as `banlieue-ec2-publisher` and the finalizer `banlieue.io/vmimage-ec2` (`crates/banlieue-provider-ec2/src/{image_publish,publish}.rs`, `reconciler/{image,ami,publish_job}.rs`). Deletion lifecycle written, not run live. *Run live 2026-12-05 (EC2):* deleting core's two EC2 `VMImage`s ran one delete Job each as `banlieue-ec2-publisher`; CloudTrail shows `DeregisterImage` and `DeleteSnapshot` twice each by the publisher role two seconds later, the finalizers came off in under 17 s, and the account held no other AMI or snapshot before or after. Azure's deletion lifecycle is still not run live |
| E | `GuestReady` transport chosen and implemented (ADR-0163), used by roadmaps 23 and 24 | ✅ 2026-11-30, both live. Azure done (ADR-0163 Accepted; provisioning-state read and `banlieue-guest-azure`, live-verified in roadmap 23). EC2: the console-output reader is in `crates/banlieue-aws/src/console.rs`, and since 2026-11-30 the guest helper `banlieue-ec2-guest` and its layer (ADR-0175: `crates/banlieue-guest-ec2`, `crates/banlieue-imagebuilder/src/ec2_guest.rs`), unit tested, and booted on EC2 2026-11-30 (`GuestReady` 20 s into the active boot) |
| F | Docs: provider comparison gains cloud columns; threat-model full pass for ADR-0158 to ADR-0163 | ✅ 2026-12-26 audit: all three cloud columns are in `docs/src/providers/comparison.md` (Azure, Amazon EC2, AWS Lambda MicroVMs) and the threat model's full passes cover ADR-0158 to ADR-0163 (the last against ADR-0001 to ADR-0197, 2026-12-22). Azure column in `docs/src/providers/comparison.md`; threat-model stamp (2026-11-27) covers ADR-0157 to ADR-0165 (0160, 0162 and 0165 in part). Since 2026-11-30 the Amazon EC2 column (trial timings, labelled as such) and the threat-model pass of 2026-11-30, which covers ADR-0162 Decision 9 and roadmap 24's ADRs as in the tree. 2026-12-05: the pass against ADR-0184 (the shared sweep and ownership rule, EC2's second `Provider.status` writer, the Azure helper's `grow`, the two new image refusals) |
| G | Centralize the image build across providers: today each `VMImage` builds its own OSArtifact and PVC (`<name>-build`), so the same digest and overlays built for EC2 and Azure are built and stored twice. Investigate (1) one `VMImage` carrying several cloud `Url` sources that share one build, the per-platform overlays guarded by DMI checks as `kairos-ec2-cloud-config` already is; (2) a content-addressed build (name from the digest, resolved overlay contents, output kind and sealing, reference-counted), which dedupes across separate `VMImage`s. vSphere's ISO is a different output kind and stays separate. ADR first | ✅ 2026-12-05, decided and built ([ADR-0184](../../docs/adr/0184-one-build-serves-every-cloud.md)): option (1). One `VMImage` with an `ec2` and an `azure` `Url` source builds and pre-lays once and both publish Jobs read the same disk (the API and the layers already allowed it). Built: the Azure helper's `grow` (a `boot` step guarded by Azure's asset tag) on the grow code moved out of the EC2 helper into `crates/banlieue-guest-disk`; `MixedBuildKinds` refuses a cloud source beside an ISO-built one; `AzureGuestImageUnset` refuses an `arm64` image with an `azure` source (no `aarch64` Azure helper); `examples/37-vmimage-kairos-ec2-and-azure.yaml`. Option (2), a content-addressed build across `VMImage`s, is deferred with a *Revisit when*. Not yet run live (one image published to both clouds) |

## Threat model, in advance

New actors and boundaries the passes will have to cover: the cloud control
plane as a trust boundary (TB-4 class, but across the internet); the
federated token (who can mint it, its audience, its lifetime); the publish
identity's write rights in the cloud account; a published image readable by
anyone in the account; instance metadata services reachable from the guest
(IMDSv2 required on EC2, hop limit 1); cost exhaustion as a denial of
service. Not recorded here as findings: these are the sections to walk.

## Out of scope

Creating VPCs, VNets, subnets, load balancers or DNS (use CAPA, CAPZ or the
admin's own tooling); spot or preemptible instances (a later ADR: they need
an eviction path through `VirtualMachine` status); GCP and other clouds
(the foundation should make each a provider roadmap, not a new foundation);
cross-cloud migration (roadmap 14 rules out cross-class migration).

## Read first

ADR-0002, 0003, 0010, 0012, 0016, 0028, 0043, 0064, 0095, 0098, 0101, 0107,
0113 and 0128; then roadmap 15 (the disk-format writer this roadmap should
share).

## Definition of done

- [ ] Stop condition above, verified live against a real AWS account and a
      real Azure subscription.
- [x] ADR-0158 to ADR-0163 accepted, each with its threat-model pass.
      *All six Accepted (2026-11-24); covered by the passes of 2026-11-27,
      2026-11-30 and 2026-12-05, and every full pass since.*
- [x] No cloud key in any `Secret` in the shipped manifests or examples.
      *Checked 2026-11-30: `deploy/` and `examples/` hold none. 2026-12-01:
      the EC2 binary's experimental access-key flags and key path are
      removed, not merely refused (ADR-0174 as amended 2026-12-01).*
- [x] `cargo deny` clean with whatever the phase 0 SDK decision added.
      *The first-party clients (ADR-0164, ADR-0174) added no SDK; `make
      cargo-deny` passes in CI on `main`.*
- [ ] `ROADMAPS.md` updated.
