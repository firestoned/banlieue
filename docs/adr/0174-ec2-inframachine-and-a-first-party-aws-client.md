<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# 0174: The EC2 InfraMachine and a first-party AWS client

- **Status:** Accepted
- **Date:** 2026-11-27
- **Proposed:** 2026-11-26
- **Notes:** Implemented (2026-11-30), and run live 2026-11-30 (all four e2e suites). Built: the `banlieue-aws` client (SigV4, STS, EC2 Query, Service Quotas over JSON 1.1, `FakeEc2`, live test; phase A); the `EC2Machine` and `EC2MachineTemplate` CRDs and the `ec2` connection on `Provider` (phase B); the `banlieue-provider-ec2` provider with its reconcilers and `banlieue provider ec2` subcommand, including the leftover-volume check, vCPU quota as capacity and the `Throttled` condition (phase C; the `DescribeVolumes`, `DeleteVolume` and `GetServiceQuota` grants the 2026-11-28 amendment withheld are back with the code that calls them); controller dispatch, scheduling and the operator's workload (phase E); the live e2e suites. The client's live tier ran once (2026-11-27); on 2026-11-30 the provider ran in the production topology against a real account, under the shipped roles and boundary: `make ec2-e2e`, `make ec2-orphan-e2e`, `make ec2-pool-e2e` and `make ec2-sealed-pool-e2e` passed, run one at a time. 2 of about 20 first boots of banlieue-published Kairos AMIs failed in the guest that day; the cause is under investigation (roadmap 24). Threat-model passes 2026-11-28 and 2026-11-30.
- **Deciders:** Erick Bourgeois
- **Amended:** 2026-11-28 (the shipped IAM of Decisions 3 and 6 is split into `deploy/provider-ec2/iam/setup/`, the account resources and trust a site's cloud team creates once, never held by banlieue, and `iam/runtime/`, each role's grant split by AWS resource (EC2, AMI, S3, IAM, KMS); runtime grants only what the code calls today, so `DescribeVolumes`, `DeleteVolume`, `GetServiceQuota` and `tag:GetResources` return with the code that calls them; the provider's launch-time `CreateTags` covers the network interface it tags, and KMS gains `DescribeKey` and re-encrypt per AWS's EBS encryption requirements)
- **Amended:** 2026-12-01 (Decision 5: the EC2 provider has no static access key mode; the experimental flags, the `credentialsRef` key path, the publish Job's Secret-sourced key and `banlieue-aws`'s `AssumeRole` are removed; see "Amendment 2026-12-01")
- **Amended:** 2026-12-08 (Decision 5: the 2026-12-01 removal of the static access key mode is reversed as a per-`Provider` fallback by ADR-0185; the binary still has no flag or environment variable for it)
- **Amended:** 2026-12-03 (Decision 3's shipped IAM is split by who owns the resource: `iam/bootstrap/` grants only on what the site creates before banlieue starts (subnets, security groups, the staging bucket, the VM Import role, the KMS key), `iam/runtime/` only on what banlieue creates; `bootstrap-base.json` beside `runtime-base.json`, rendered together as one `boundary.json`; the role names are placeholders, not fixed; see "Amendment 2026-12-03")
- **Amended:** 2027-01-01 (Decision 2, retries: an S3 part upload has its own 300 s limit and is also retried when it is lost)
- **Related:** Roadmap 24 (EC2 provider), which reserved ADR-0166 for this
  decision; that number went to
  [ADR-0166](0166-fleet-wide-unique-sandbox-addresses.md), so this ADR takes
  the next free one. Mirrors [ADR-0164](0164-azure-inframachine-and-a-first-party-arm-client.md)
  (the Azure InfraMachine and ARM client). Follows
  [ADR-0011](0011-libvirt-provider-own-client.md) (banlieue writes its own
  backend clients), [ADR-0133](0133-shared-provider-serves-tenant-namespaces.md)
  (shared-capable from the first commit) and
  [ADR-0170](0170-post-quantum-tls-with-aws-lc-rs.md) (aws-lc-rs, post-quantum
  first). Uses [ADR-0158](0158-shape-of-a-cloud-provider-class.md) to
  [ADR-0163](0163-guestready-on-a-cloud.md) and
  [ADR-0173](0173-an-allocation-failure-re-places-the-machine-in-another-zone.md).
  Companions: [ADR-0167](0167-nitrotpm-and-the-ek-public-key.md) (NitroTPM)
  and [ADR-0175](0175-ec2-guest-layer.md) (the guest layer).

## Context

Roadmap 24 adds EC2 instances as a backend. As for Azure, two choices come
before code: what the InfraMachine kind is called, and how banlieue talks to
AWS.

The phase 0 investigation (2026-11-24 to 2026-11-26, one account, `ca-central-1`)
drove EC2, STS, S3 and VM Import from scripts and recorded every request and
failure. What a client must handle, from that:

1. **Create is one idempotent call.** `RunInstances` with a `ClientToken`
   returns the same instance on a retry; the same token with different
   parameters fails with `IdempotentParameterMismatch` (confirmed both ways).
   `TagSpecifications` tag the instance and its volumes in that same call.
2. **Every AWS API banlieue needs negotiates X25519MLKEM768** (STS, EC2, S3,
   EBS) from rustls with aws-lc-rs, the provider ADR-0170 installed.
3. **The protocols are old and mixed.** EC2 and STS speak the Query protocol
   (form-encoded `POST`, XML responses, errors as `<Response><Errors>`), S3
   speaks REST with XML bodies, Service Quotas and the Resource Groups
   Tagging API speak JSON 1.1 (`X-Amz-Target`). Every signed request needs
   SigV4; `AssumeRoleWithWebIdentity` is the one unsigned call.
4. **Workload identity federation works.** A ServiceAccount token exchanged
   by `AssumeRoleWithWebIdentity` for a one-hour session; a token for the
   wrong subject or the wrong audience was refused (ADR-0159).
5. **IAM can bound the provider tightly, by condition keys.** A policy that
   allowed `RunInstances` only with `ec2:MetadataHttpTokens=required`, a hop
   limit of 1, encrypted volumes, no public IP, the ownership tag on the
   request, from the account's own tagged AMIs and in tagged security
   groups passed Access Analyzer with no findings and 60 of 60 simulated
   cases, and a live run allowed every intended call and refused each
   variant it should (IMDSv1, hop 2, untagged, public IP, another type).
6. **The console is the only read-only channel out of a guest.**
   `GetConsoleOutput` with `Latest` returns the serial console, refreshed
   roughly every 30 s; a line written to `/dev/kmsg` at error level reaches
   it even from a `quiet` boot (ADR-0175).
7. **IMDS can be turned off after boot.** `ModifyInstanceMetadataOptions
   --http-endpoint disabled` applied to a running instance at once.
8. **Zones are per-account names over global IDs** (`ca-central-1a` is
   `cac1-az1` in that account). Offered types come from
   `DescribeInstanceTypeOfferings` per zone ID; the vCPU quota from Service
   Quotas (`L-1216C47A`, default 5, raised to 16 in six minutes).
9. **Timing.** From `RunInstances` to the guest's ready line on the console:
   144 to 156 s for the first unsealed images, **413 s** for a raw sealed
   image that reset itself out of recovery on first boot, **49.9 s** for a
   pre-laid, sealed 8 GiB template on a 10 GiB volume (ADR-0175),
   and 40 s for a restart. First boots of three templates of the same design
   spread from 29 to 64 s of guest uptime, attributed to EBS fetching each
   block of a snapshot-restored volume on first read.
10. **Official Rust crates exist for every service** (`aws-sdk-ec2`,
    `aws-sdk-sts`, `aws-sdk-s3`, and the rest), unlike Azure's. They bring
    the smithy HTTP and runtime stack and a dependency tree several times
    banlieue's current one, with releases every week.

## Decision

### 1. Kind `EC2Machine` (and `EC2MachineTemplate`)

In `infrastructure.banlieue.io/v1alpha1`, short name `ec2m`. Cluster API's
AWS provider owns `AWSMachine`; `EC2Machine` cannot be confused with it and
names what it creates. It satisfies the CAPI v1beta2 InfraMachine contract:

- `spec.providerID`: `aws:///<zone-name>/<instance-id>`, the form the AWS
  cloud controller manager and CAPA use;
- `status.addresses`: the primary private IPv4 (`InternalIP`) and the
  instance's private DNS name (`InternalDNS`); no public or Elastic IP in v1;
- `spec.failureDomain`: the zone **name**, with the zone ID recorded in
  status so two accounts can be compared (ADR-0158 Decision 3);
- `status.initialization.provisioned`.

Its `providerRef` is a `ProviderReference`, and the provider serves tenant
namespaces through `ProviderScope` (ADR-0133).

### 2. A first-party crate, `banlieue-aws`

A small typed client, as `banlieue-azure`, `banlieue-proxmox` and
`banlieue-libvirt` are, rather than the official SDK (finding 10). It covers
only what banlieue calls:

- **one `reqwest` client**, rustls with aws-lc-rs, X25519MLKEM768 offered
  first (ADR-0170);
- **SigV4 written in the crate** on aws-lc-rs's HMAC-SHA-256, tested against
  AWS's published SigV4 test suite vectors, with unsigned-payload support
  for S3 part uploads;
- **a credential source from `AssumeRoleWithWebIdentity`** (ADR-0159): the
  projected token re-read on every exchange, the session refreshed five
  minutes before it expires, never logged or written anywhere;
- **typed requests** for EC2 (`RunInstances`, `DescribeInstances`,
  `StopInstances`, `StartInstances`, `TerminateInstances`,
  `GetConsoleOutput`, `GetInstanceTpmEkPub`,
  `ModifyInstanceMetadataOptions`, `DescribeInstanceTypeOfferings`,
  `DescribeInstanceTypes`, `DescribeAvailabilityZones`, `DescribeImages`,
  and for the publisher `ImportSnapshot`, `DescribeImportSnapshotTasks`,
  `RegisterImage`, `DeregisterImage`, `DeleteSnapshot`, `CreateTags`), S3
  multipart upload, Service Quotas `GetServiceQuota`, and the Tagging API's
  `GetResources`;
- **EC2's API version pinned** (`2016-11-15`, the Query API's only version)
  and each JSON target pinned, changed deliberately;
- **XML parsed with `quick-xml`** (serde feature), the one new dependency,
  maintained and already common in the Rust AWS ecosystem;
- **errors typed by AWS's error code** (`InsufficientInstanceCapacity`,
  `IdempotentParameterMismatch`, `RequestLimitExceeded`,
  `InvalidInstanceID.NotFound`, `Unsupported`, `UnauthorizedOperation`), so
  the provider can tell "no capacity in this zone" from "bad request" from
  "throttled" from "the role does not allow it";
- **retries**: throttling (`RequestLimitExceeded`, `Throttling`, HTTP 503)
  retried with capped exponential back-off and full jitter, the same budget
  for every verb; sustained throttling is reported to the caller so the
  provider can set a condition on the `Provider`; nothing else is retried
  inside the client;
  **Amended 2027-01-01:** one exception. An S3 `UploadPart` carries 64 MiB
  over the operator's uplink, so each attempt gets 300 s instead of the 60 s
  of the other calls, and a part that is lost (a transport error, a 5xx, S3's
  `RequestTimeout`) is sent again within the same budget. Sending a part twice
  is safe: the same number replaces it. Found live: two attempts at a publish
  failed while the same image was being uploaded to Azure over the same
  uplink, and the third, alone, passed.
- **eventual consistency handled where AWS documents it**: an instance ID
  just returned by `RunInstances` may answer `InvalidInstanceID.NotFound`
  for a few seconds, which the observe path treats as "not visible yet",
  never as "gone".

### 3. The provider's lifecycle

- **Create.** One `RunInstances` with `ClientToken` derived from the
  `EC2Machine`'s UID **and the zone** (finding 1): a retry in the same zone
  returns the same instance, and a re-placement in another zone (ADR-0173)
  is a new request with a new token, since the same token with different
  parameters is refused; `TagSpecifications` for the instance, its volumes
  and its network interface carrying ADR-0158's ownership tags; the `Name` tag set to the
  machine's name. Before any create, look up by `banlieue-owner-uid` and
  adopt what exists (ADR-0158 Decision 4).
- **Hardening on every instance, not configurable down.** IMDSv2 required
  (`HttpTokens=required`), hop limit 1; EBS encryption on and
  `DeleteOnTermination` on every volume; no public IP; no instance profile
  (a later ADR may add one, explicitly). The IAM policy shipped in
  `deploy/provider-ec2/` requires each of these by condition key, so a
  provider bug cannot launch an instance without them (finding 5).
- **IMDS off after `GuestReady`.** Once the guest reports ready, the
  provider sets the instance's metadata endpoint to `disabled` (finding 7).
  User data, which may carry a join secret, is then unreadable from inside
  the guest by any process; the guest layer keeps its own copy for later
  boots (ADR-0175). Re-enabling IMDS is never automatic. *Exception,
  2026-12-28:* never on a Mac, whose startup agent needs IMDS on every boot
  ([ADR-0196](0196-mac-instances-on-ec2-dedicated-hosts.md) Decision 7).
- **Observe.** `DescribeInstances` by instance ID for state and address,
  filtered by the ownership tag; `GuestReady` from the console line
  ADR-0175 defines, read with `GetConsoleOutput` `Latest` (finding 6). A
  booting instance is requeued on ADR-0043 Decision 8's cadence (2 s, then
  back-off), never blocking a worker. This is EC2's `GuestReady` transport,
  the choice ADR-0163 left to roadmap 24.
- **Power.** `desiredPowerState: PoweredOff` is `StopInstances` (compute
  stops billing; volumes do not). `On` is `StartInstances`.
- **Delete.** `TerminateInstances`, then confirm by tag that no volume of
  the instance remains, deleting any left (ADR-0158 Decision 6).
- **Capacity.** `InsufficientInstanceCapacity` and `Unsupported` (a type
  not offered in a zone) re-place the machine in another zone under
  ADR-0173, unchanged.
- **Provider status.** Zones (name and ID) that offer at least one mapped
  instance type, offered types per zone, and vCPU quota headroom per
  family, on ADR-0160 and ADR-0161's slow cadence.

### 4. A fake that rejects what EC2 rejects

Unit tests run against an in-process fake that **rejects** what the trial
saw AWS reject (`rules/testing.md` rule 1): a reused client token with
different parameters (`IdempotentParameterMismatch`); an instance type not
offered in the zone; user data over 16,384 bytes before encoding; a launch
without `HttpTokens=required`, with a hop limit above 1, with an
unencrypted volume or a public IP, or without the ownership tag (the
policy's denials); `InvalidInstanceID.NotFound` for a fresh instance ID on
its first describe; throttling with `RequestLimitExceeded`. A live tier
(`#[ignore]`) runs against a real account named by the environment and
fails loudly without one.

### 5. Provider class `ec2`

`Provider.spec.connection.ec2` carries the region and the role ARN to
assume (ADR-0159); `credentialsRef` is refused for it at admission, as for
`azure`, and by the provider itself (amended 2026-12-01: there is no static
access key mode). One `Provider` per account and region (ADR-0158
Decision 1).

### 6. A stolen credential is short-lived, bound to the site, and revocable

An STS role session cannot be revoked on its own, and deleting the provider
pod does not end one it holds. Neither is accepted as a gap; each is
bounded:

- **Sessions at the minimum.** `AssumeRoleWithWebIdentity` is called with
  `DurationSeconds=900`, STS's floor, and the session is refreshed at ten
  minutes. A copied session is good for at most fifteen minutes.
- **The token that mints sessions at the minimum too.** STS checks only the
  ServiceAccount token's signature and expiry, not whether its pod still
  exists, so a stolen token mints sessions until it expires. The operator
  projects it with `expirationSeconds: 600`, Kubernetes' floor (the kubelet
  refreshes it at 80 %), audience `sts.amazonaws.com`.
- **Bound to the site by default.** The shipped policies in
  `deploy/provider-ec2/` (runtime and publisher) deny every action unless
  `aws:SourceIp` is one of the site's egress addresses, or `aws:SourceVpce`
  is the site's VPC endpoint when calls go through one. A copied credential
  is useless from anywhere else. The guide makes this the default; a site
  that cannot name its egress removes the statement deliberately and
  records why.
- **Revocable as a whole.** The incident step is AWS's role-wide
  revocation: a deny on `aws:TokenIssueTime` before the moment of
  revocation, which ends every session issued until then (the console's
  "Revoke active sessions"). The provider simply assumes the role again;
  only stolen sessions stay dead.
- **Never at rest.** Token and session live in memory only, are never
  logged, and are never written to a file, an environment variable or a
  Kubernetes object (ADR-0159).

What remains, with source binding on, is misuse from inside the site's own
network for at most fifteen minutes.


## Amendment 2026-12-01: no static access key mode

**Amended 2026-12-08:** [ADR-0185](0185-ec2-static-access-key-fallback-where-federation-is-unworkable.md) reverses this amendment for one case: a `Provider` whose cluster cannot federate may name a `credentialsRef`, read through the per-`Provider` Role, with no flag or environment variable. What follows is kept as decided on 2026-12-01.

Decided by the maintainer's delegate, recorded as such.

**Context.** The binary carried an access key path marked "EXPERIMENTAL, ADR
pending": a hidden `--access-key-secret` flag (and a `credentialsRef`, had
admission let one through) made the provider read an IAM user's key from a
Secret and sign `sts:AssumeRole` with it; `--publish-credentials-secret` gave
the publish Job the same key through `secretKeyRef`; and `image-publish`
assumed `--role-arn` with any access key in its environment when no projected
token was mounted. None of it was in the CRD, the operator never rendered the
flags, and the shipped controls already made it unusable: the provider's
`ClusterRole` grants no Secret read, admission refuses `credentialsRef` on an
`ec2` `Provider`, and a provider's Job that takes a Secret by `secretKeyRef`
is refused. ADR-0159 Decision 4 admits a static key only "where federation
is shown to be unworkable for a specific deployment". No deployment has shown
that: all four EC2 live e2e suites passed on web identity (2026-11-30).

**Decision.** The EC2 provider has no static access key mode. It
authenticates only by web identity: its projected ServiceAccount token,
exchanged at STS by `AssumeRoleWithWebIdentity` (ADR-0159, Decision 6 above),
and so does the publish Job. Removed: both flags and their environment
variables; `SecretRef`, `key_secret_ref`, `access_key_from_secret`,
`assume_role_config` and the factory's Secret read
(`crates/banlieue-provider-ec2/src/client.rs`); `JobCredentials` and the
Job's Secret-sourced environment (`reconciler/publish_job.rs`); the
`AssumeRole` credential mode of `image-publish`, which now refuses a
`--role-arn` without `AWS_WEB_IDENTITY_TOKEN_FILE`; and `AssumeRole`,
`AssumeRoleConfig`, `AssumeRoleSource` and the `ExternalId` checks from
`banlieue-aws`. The provider now refuses a `credentialsRef` itself, in its
connection check, so a `Provider` that slipped past admission reports
`ConnectionInvalid` instead of selecting a mode. `StaticSource` stays, for an
operator's own short-lived session in the live tier, the local e2e harness
and `image-publish` run by hand without a role.

A cluster whose ServiceAccount issuer is not public has one answer, and it
is not a stored key: [ADR-0176](0176-openbao-signs-the-federation-assertion-for-clusters-without-a-public-issuer.md)'s
pattern, OpenBao signing the federation assertion, once extended to AWS. It
is built for Azure only today; nothing for AWS exists, and an EC2 provider on
such a cluster cannot run until it does.

**Consequences.** Dead privileged code paths are gone: the provider binary
can no longer be pointed at a Secret, and the threat model no longer carries
an "experimental access-key path" that the controls had to neutralise. A
deployment that one day shows federation unworkable needs a new ADR, not a
flag. `--access-key-secret` and `--publish-credentials-secret` are now
unknown flags, so a hand-written manifest that still passes them fails at
start-up, loudly.

## Amendment 2026-12-03: bootstrap and runtime IAM split by owner

**Context.** In a regulated organisation, banlieue does not create its own
AWS identities or shared resources. A cloud team (a CCoE) provides the IAM
roles, which banlieue assumes, under names and often a permissions boundary
of the team's choosing, and its own pipeline (Terraform) creates resources
such as the staging bucket before banlieue starts. The 2026-11-28 amendment
already kept those resources' own documents in `iam/setup/`, but the grants
**on** them sat in `iam/runtime/` beside the grants on what banlieue creates:
a launch's subnet and security group in `provider-ec2.json`, the staging
bucket in `publisher-s3.json`, `PassRole` of the VM Import role, the KMS key.
A cloud team that provisions a bucket with its access cannot hand that access
over as one document, and a reviewer cannot see at a glance which grants
reach resources banlieue never made. And the role names were fixed
(`banlieue-provider`, `banlieue-publisher`), in the bucket policy, the
administrator's policy and the documentation, which a CCoE's naming cannot
follow.

**Decision.**

1. The IAM in `deploy/provider-ec2/iam/` is split by **who owns the
   resource**. `iam/bootstrap/` holds every grant on a resource the site
   creates before banlieue starts: `provider-network.json` (a launch into a
   tagged security group and a subnet, without a public IP), `publisher-s3.json`
   (the staging bucket), `publisher-iam.json` (`PassRole` of the VM Import
   role) and `kms.json` (the EBS key). `iam/runtime/` holds only grants on
   what banlieue creates and operates: instances, volumes, network
   interfaces, import tasks, snapshots and images (`provider-ec2.json`,
   `provider-ami.json`, `publisher-ami.json`), plus the source-binding deny.
   No grant changes: statements move, and the subnet half of the no-public-IP
   statement becomes its own statement with the same condition. A launch
   needs both files of the provider role, since `RunInstances` is authorised
   on every resource it touches.
2. `runtime-base.json` keeps the runtime half of the review document, and
   `bootstrap-base.json` takes the bootstrap half. A permissions boundary is
   one managed policy, so `scripts/render-ec2-iam.sh` writes `boundary.json`,
   both bases' statements in one policy, whenever both are rendered; a site
   whose CCoE sets its own boundary uses the two bases as review documents.
3. Role names are placeholders, `PROVIDER_ROLE_NAME` and
   `PUBLISHER_ROLE_NAME` (with a path, when the CCoE uses one), like
   `VMIMPORT_ROLE_NAME` already was. Nothing in the code named them: both
   ARNs were already fields of the `Provider` (`roleArn`,
   `publisher.roleArn`).
4. `make ec2-iam-check` enforces the split: a runtime file or
   `runtime-base.json` that grants on a subnet, a security group, an S3
   bucket, an IAM role or a KMS key fails, as does a bootstrap file that
   grants on anything else; each file must be covered by its own base; the
   bases must not share a statement ID; the boundary must fit a managed
   policy; and no template may name a role other than through a placeholder.
   `make ec2-iam-check-test` runs the check against broken copies (CI runs
   both).

**Consequences.** A CCoE reviews and attaches two documents per role, each
with one owner, and can ship the bootstrap half with the resources its
pipeline creates. Image launches stay under `runtime/` even for a
hand-published `Template` AMI, which the site tags: the grant is on the
`banlieue-provider` tag, not on who registered the image. A site already
running the 2026-11-28 layout changes no permission: it moves the
subnet and security-group statements into a `provider-network` policy and
replaces its boundary with the rendered `boundary.json`.

## Consequences

- A second first-party cloud client, larger in protocol count than ARM
  (Query, REST, JSON 1.1, SigV4) but small in calls. SigV4 is the riskiest
  piece and is pinned by AWS's own test vectors plus the live tier.
- `quick-xml` joins the workspace; `cargo deny` must stay clean.
- One STS call per provider every ten minutes (Decision 6), and a site must
  know its egress addresses to keep source binding on. The operator's token
  projection for `ec2` differs from `azure`'s in expiry only.
- IMDS is off for the life of a ready instance: any guest software that
  expects IMDS after boot (the SSM agent, cloud-init modules) will not
  work, by design. An image that needs IMDS is a later, explicit choice.
- The kind name differs from CAPA's on purpose; documentation calls it out.
- Moving to the official crates later is a client-internal change behind
  the same trait.

## Alternatives considered

- **The official `aws-sdk-*` crates.** Least code, and AWS maintains them.
  Rejected for now: the smithy runtime is a large tree moving weekly, and
  ADR-0011's reason applies: a typed client over the few calls banlieue makes
  is easier to audit, fake and pin. Revisit if the call surface grows past
  what one crate can keep correct.
- **The `aws-sigv4` crate alone, with a first-party client.** Smaller than
  the full SDK, but still pulls the smithy runtime API crates for one
  function that AWS specifies completely with test vectors.
- **`AWSMachine` in banlieue's group.** Rejected: ambiguous `kubectl get`
  beside CAPA.
- **The default one-hour session, recorded as an accepted gap.** Rejected
  (Decision 6): every part of it can be bounded at little cost.
- **IMDS left on, or user data in IMDS for the life of the instance.**
  Rejected: any process in the guest, including a sandbox workload, could
  read the join secret at any time (finding 7 makes turning it off cheap).
- **`GuestReady` from EC2 status checks.** They report the hypervisor and
  the network stack, not that the image applied user data and its own
  readiness (ADR-0163 Decision 2).
