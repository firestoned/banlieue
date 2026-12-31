<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# AWS Lambda MicroVMs Provider

!!! info "Status: first-class from the release after 0.7.9, verified live"
    The `lambda-microvms` provider class (roadmap 25) is first-class from
    the release after 0.7.9: from then on its API is stable within
    `v1alpha1`, so a field is deprecated before it is removed (more details
    [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0186-provider-class-graduation-criteria.md)).
    What has run live in `ca-central-1`, in the production topology (a
    `Provider` rendered by the operator on its own ServiceAccount, publish
    and delete as the provider's own Jobs, each role assumed by web identity
    under the IAM documents below, the source binding attached to both):

    - a machine's launch, suspend, resume and delete, once with the
      `idlePolicy`'s `autoResume` and once without
      (`make lambda-microvms-e2e`);
    - a sandbox pool's warm, claim, refill and recycle
      (`make lambda-microvms-pool-e2e`);
    - a provider restarted in the middle of a create, which found its
      MicroVM again and launched no second one, and the orphan sweep, which
      ended a MicroVM no machine records and left the others alone
      (`make lambda-microvms-orphan-e2e`, 2026-12-31);
    - publishing a `BuildContext` image, publishing a new version, pruning
      the superseded one, and deleting the images it created with their
      `VMImage` while a hand-built `Template` image stayed;
    - a MicroVM reaching its 8-hour maximum lifetime, reported as `Expired`
      (2026-12-30);
    - all of the machine, pool and image paths again with a customer managed
      KMS key (`kmsKeyArn`), under only the shipped key documents
      (2026-12-31);
    - revoking the provider role's sessions with the incident document
      (section 2): the provider was refused for a few minutes, then assumed
      the role again by itself.

    **Known limitations:**

    - A `BuildContext` pinned as an OCI artifact is refused with
      `OciContextUnsupported` and no Job is started: the publish Job fetches
      `https://` contexts only.
    - `QuotaExceeded`, `InsufficientCapacity` and sustained throttling are
      verified against banlieue's strict test double only: AWS cannot be
      made to refuse for them on demand.

    Current state:
    [`ROADMAPS.md`](https://github.com/firestoned/banlieue/blob/main/ROADMAPS.md),
    row 25.

The `lambda-microvms` class runs a `VirtualMachine` as an
[AWS Lambda MicroVM](https://docs.aws.amazon.com/lambda/): a Firecracker
microVM that AWS operates, restored from a snapshot of an image the service
built from a Dockerfile, reached over HTTPS through an AWS proxy. It is a
**sandbox pool backend**: a consumer claims a sandbox from a
`VirtualMachinePool` the same way whether the member runs on an operator's
own Cloud Hypervisor or Firecracker host or here, so a pool can burst into
AWS without the consumer changing. It is not a general-purpose VM backend:
Kubernetes nodes, Cluster API machines and anything that needs a disk
image, a vTPM, a static address or inbound TCP belong on the other classes.

As with [EC2](ec2.md), **there is no credential to store**: the provider
authenticates with its own projected ServiceAccount token, which STS
exchanges for a fifteen-minute role session by `AssumeRoleWithWebIdentity`.
No access key, no `Secret`, and admission refuses a `credentialsRef`.

!!! danger "Every MicroVM of an image version starts from the same memory"
    The service builds an image by starting your application, waiting for
    its `/ready` hook and **snapshotting memory and disk**. Every MicroVM is
    that snapshot restored. Measured: two MicroVMs from one image version
    have the same boot ID, the same uptime and **the same key if it was
    generated before the snapshot**; the kernel's random source is reseeded
    on restore, so `/dev/urandom` and a key made in `/run` differ.

    So: **create per-instance identity, keys and entropy in the `/run`
    hook, never at build time and never in the Dockerfile.** banlieue cannot
    check this for you. An image that makes its key at build time gives
    every sandbox launched from it the same key.

The IAM reference (every policy file, the placeholders, what each grants)
is
[`deploy/provider-lambda-microvms/README.md`](https://github.com/firestoned/banlieue/blob/main/deploy/provider-lambda-microvms/README.md):
this page links to it rather than repeating it.

## How Lambda MicroVMs map onto banlieue

| banlieue | Lambda MicroVMs |
| --- | --- |
| `Provider` | One account, one region and one architecture (`arm64` or `amd64`); the role it assumes names the account |
| Failure domain | The region itself. The service has no zones, so a `Provider` publishes exactly one failure domain, named after the region |
| `VMClass` | A MicroVM **size**: baseline memory in MiB, one of `512`, `1024`, `2048`, `4096` or `8192`, mapped per `Provider` in `capabilities.instanceSizes`. vCPU follows memory (half a vCPU per GiB) and both burst to four times the baseline. The class's `cpus` and `memoryMiB` must fit the size's peak |
| Network class | A VPC egress network connector, by ARN (`target.networkConnectorArn`). **Required**: the provider may not pass the service's default internet egress, so a machine whose class names no network class is refused at launch |
| `VMImage` | One MicroVM image **per size**: built by the service from a `BuildContext` source (a zip with a `Dockerfile`), or an existing image named by ARN (`Template`) |
| `spec.userData` | The `/run` hook's payload (`runHookPayload`), at most 4096 characters once resolved |
| `desiredPowerState: Suspended` | `SuspendMicrovm`: memory and disk are kept, storage is billed, compute is not. `PoweredOff` does not exist here |
| Address | One `ExternalDNS` address: the MicroVM's HTTPS endpoint host. Reaching it needs a token banlieue never mints |
| `GuestReady` | The service's `RUNNING` state, which a MicroVM reaches only after its `/run` hook answered 200 |
| Lifetime | At most 8 hours (28800 s), suspended time included; reported as `status.expiresAt` |
| Infrastructure CR | `LambdaMicrovmMachine` (short name `lmvm`) in `infrastructure.banlieue.io`, and `LambdaMicrovmMachineTemplate`. Its `providerID` is `lambda-microvms:///<region>/<microvm id>` |

## 1. Prerequisites in AWS

banlieue runs, suspends, resumes and terminates MicroVMs and (to publish)
creates MicroVM images. It never creates a role, a bucket, a network
connector, a key or an OIDC provider. Have these first (placeholders
throughout; `111122223333` stands for your account):

- **An account and a region** where the service runs and lists the
  `al2023-1` managed base image (`ca-central-1` does).
- **Baseline-memory quota** for the architecture you will run. Note the
  quota's **code**: AWS does not publish it, and the provider needs it to
  report capacity (see [Capacity](#capacity)):
  `aws service-quotas list-service-quotas --service-code lambda --region ca-central-1`.
- **The cluster's ServiceAccount issuer, registered in IAM** as an OIDC
  identity provider with audience `sts.amazonaws.com`, exactly as for EC2
  ([Register the cluster's ServiceAccount issuer with IAM](ec2.md#2-register-the-clusters-serviceaccount-issuer-with-iam)).
- **To publish images from a build context:** a staging bucket in the
  region, a build role and a publisher role (section 2).
- **For an isolated sandbox network:** a VPC egress network connector into
  a subnet with no route out except your egress proxy (section 4).

## 2. Three roles, and what each may do

banlieue acts as **two** roles, and the service builds images as a **third**
that banlieue only passes. Their names are yours, or your cloud team's;
banlieue reads only their ARNs from the `Provider`:

| Role | Assumed by | ARN on the `Provider` | May |
| --- | --- | --- | --- |
| provider role | the provider workload (`banlieue provider lambda-microvms`), trusting `system:serviceaccount:<provider namespace>:banlieue-provider-lambda-microvms-<provider name>` | `connection.lambdaMicrovms.roleArn` | run, read, suspend, resume and terminate MicroVMs **only of images tagged** `banlieue-provider=<namespace>.<name>`; read image tags and versions; list MicroVMs and images; read the Lambda quotas |
| publisher role | the image publish Job (roadmap 25 phase E), trusting `system:serviceaccount:banlieue-imagebuild:banlieue-lambda-microvms-publisher` | `connection.lambdaMicrovms.publisher.roleArn` | create, update and delete MicroVM images and versions tagged for its `Provider`; read and write objects under the `Provider`'s prefix of the staging bucket; pass the build role to `lambda.amazonaws.com` |
| build role | the Lambda service, while it builds an image | `connection.lambdaMicrovms.publisher.buildRoleArn` | read the staging bucket and write its own build logs under `/aws/lambda-microvms/`; nothing else |

Admission refuses a `Provider` whose publisher and build roles are the same
role, or either of them the provider's own role.

**No role banlieue runs may mint a MicroVM token.** Both
`lambda:CreateMicrovmAuthToken` and `lambda:CreateMicrovmShellAuthToken`
are denied explicitly in every runtime policy and in the permissions
boundary, so no policy a role gains later can grant them. banlieue can
launch a sandbox but never reach into it: whoever brokers access to the
endpoint (mediatore, for example) mints its own tokens under its own
identity.

The files, from
[`deploy/provider-lambda-microvms/iam/`](https://github.com/firestoned/banlieue/tree/main/deploy/provider-lambda-microvms/iam):

- **setup** (what the cloud team creates once): `iam-role-trust.json` for
  each of banlieue's two roles, `build-role-trust.json` (trusted by
  `lambda.amazonaws.com` from this account only) and
  `build-role-policy.json`, the staging bucket's
  `s3-staging-bucket-policy.json` (TLS only; only the publisher writes, only
  the publisher and the build role read) and
  `s3-staging-bucket-lifecycle.json` (objects and incomplete uploads expire
  after a day), the optional `execution-role-trust.json`,
  `kms-key-policy-lambda.json` (only with a customer managed key), and
  `admin-tag-images.json` for a person tagging a hand-built image;
- **bootstrap** (banlieue's grants on what the site created):
  `provider-network.json` (pass the mapped egress connectors and the
  service's managed HTTPS ingress only),
  `provider-iam.json` (only with an execution role), `publisher-s3.json`
  (objects under `<bucket>/<provider name>/` only), `publisher-iam.json`,
  and `provider-kms.json` and `publisher-kms.json` (only with a customer
  managed key);
- **runtime** (banlieue's grants on what it creates and operates):
  `provider-microvms.json` and `publisher-images.json`, and
  `source-binding.json` for both roles (below);
- **incident**: `revoke-sessions.json`, attached only to end a role's
  sessions (below);
- **the boundary**: `runtime-base.json` and `bootstrap-base.json`, meant to
  be attached together as the permissions boundary of both roles.

Render them with your values into a directory **outside** the repository
with `make lambda-microvms-iam-render` (`LAMBDA_MICROVMS_IAM_OUT` names the
directory; rendering both bases also writes them as one `boundary.json`),
validate each with `aws accessanalyzer validate-policy`, then create the
roles. The README lists every placeholder, and what a live run measured
about how IAM checks these actions.

!!! note "If you rendered the v0.7.4 files"
    `runtime-base.json` and `runtime/publisher-images.json` as shipped in
    v0.7.4 carry `NotResource: arn:*:*:*:*:*`. `validate-policy` passes it,
    but IAM refuses it when the policy is created ("Resource vendor must be
    fully qualified"). The next release grants `arn:<partition>:lambda:*:*:*`
    instead, and `make lambda-microvms-iam-check` refuses the wildcard form.
    Render both files again from that release and create or update the
    policies with them.

**Bind both roles to your site.** `runtime/source-binding.json`, attached to
the provider role and the publisher role, refuses any request that comes
neither from your egress addresses (`SITE_EGRESS_CIDR`) nor through your VPC
endpoint (`SITE_VPCE_ID`), so a copied session is useless anywhere else. It
exempts the calls Lambda makes to KMS on the role's behalf with a customer
managed key (`aws:ViaAWSService`), which carry no VPC endpoint. Delete the
endpoint condition if you use no VPC endpoint, or the address condition if
you reach every service through one: the provider calls Lambda, STS and
Service Quotas (`connection.endpoint`, `stsEndpoint`,
`serviceQuotasEndpoint`), the publish Job Lambda, STS and S3. Never attach
it to the build role or the execution role: the service assumes those and
calls from AWS's network. A site that cannot name its egress leaves it off
and records why.

**Revoke in an incident.** An STS session cannot be revoked on its own.
Render `incident/revoke-sessions.json` with `REVOKE_BEFORE` set to the
current UTC time and attach it to the role: every session issued before
that moment is refused, and banlieue simply assumes the role again. Run it
once more after the stolen ServiceAccount token would have expired (ten
minutes for the provider's, an hour for the publish Job's), or rotate the
cluster's signing key. The README has the commands and the details of
both documents.

**Tag hand-built images.** The provider role may act only on MicroVMs of
images tagged `banlieue-provider` with the `Provider`'s
`<namespace>.<name>`. Images banlieue publishes carry the tag; an image you
built yourself for a `Template` source needs it, for example
`banlieue-provider=banlieue-system.lambda-cc` on
`arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-microvm-1024`.
`setup/admin-tag-images.json` is the policy for the person who adds it: that
one tag key, and no other.

## 3. The `Provider`

[`examples/38-virtualmachine-lambda-microvms.yaml`](https://github.com/firestoned/banlieue/blob/main/examples/38-virtualmachine-lambda-microvms.yaml)
is a complete set (`Provider`, `VMImage`, `VMClass`, run-payload
`ConfigMap` and `VirtualMachine`). The `Provider`:

```yaml
apiVersion: banlieue.io/v1alpha1
kind: Provider
metadata:
  name: lambda-cc
  namespace: banlieue-system
  labels:
    env: aws-microvms
spec:
  providerClassRef:
    name: lambda-microvms
  connection:
    # The region's Lambda endpoint, or an interface VPC endpoint for Lambda in the region.
    endpoint: https://lambda.ca-central-1.amazonaws.com
    lambdaMicrovms:
      region: ca-central-1
      roleArn: arn:aws:iam::111122223333:role/banlieue-provider-lambda
      architecture: arm64
      # executionRoleArn: arn:aws:iam::111122223333:role/banlieue-microvm-guest
      # kmsKeyArn: arn:aws:kms:ca-central-1:111122223333:key/1234abcd-12ab-34cd-56ef-1234567890ab
      idlePolicy:
        maxIdleSeconds: 300
        autoResume: true
      extraTags:
        cost-centre: "1234"
      publisher:
        roleArn: arn:aws:iam::111122223333:role/banlieue-lambda-publisher
        stagingBucket: banlieue-microvm-staging
        buildRoleArn: arn:aws:iam::111122223333:role/banlieue-microvm-build
    # No credentialsRef: admission refuses one on a lambda-microvms Provider.
  capabilities:
    networkClasses:
      - name: isolated-egress
        target:
          networkConnectorArn: arn:aws:lambda:ca-central-1:111122223333:network-connector:isolated-egress
    instanceSizes:
      - vmClass: microvm-small
        size: "1024"
```

### `connection.lambdaMicrovms`

| Field | Required | What it is |
| --- | --- | --- |
| `region` | yes | The region, the `Provider`'s only failure domain. Only the `aws`, `aws-cn` and `aws-us-gov` partitions |
| `roleArn` | yes | The provider role |
| `architecture` | yes | `arm64` or `amd64`: every image this `Provider` publishes and every MicroVM it runs. A `VMImage` of the other architecture is refused for it |
| `stsEndpoint` | no | Where the ServiceAccount token is exchanged. Unset: `https://sts.<region>.amazonaws.com`. Set only to an STS interface VPC endpoint in the same region |
| `serviceQuotasEndpoint` | no | Where the baseline-memory quota is read. Unset: `https://servicequotas.<region>.amazonaws.com`. Pinned like `stsEndpoint` |
| `executionRoleArn` | no | A role passed to each MicroVM. Unset (the default): the guest has **no AWS credentials at all**. Needs `bootstrap/provider-iam.json` |
| `kmsKeyArn` | no | A customer managed key for this `Provider`'s images and run payloads. Unset: the service's own key. Needs `bootstrap/provider-kms.json`, `bootstrap/publisher-kms.json` and the key policy statements in `setup/kms-key-policy-lambda.json` |
| `idlePolicy` | no | `maxIdleSeconds` (at least 60): suspend a MicroVM after that long without traffic; `autoResume`: resume it on its next request, and let it sleep until then (without it, banlieue resumes a `PoweredOn` machine within about a minute); `suspendedSeconds`: terminate one suspended that long (unset: it may stay suspended until its maximum duration; on v0.7.8 and earlier set it yourself, see Troubleshooting). Without an `idlePolicy` a MicroVM never suspends on its own |
| `extraTags` | no | Tags added to every image the publisher creates, for accounts whose tag or service control policies require them. MicroVMs cannot be tagged |
| `publisher` | no | `roleArn`, `stagingBucket` (a name in the `Provider`'s region; no dots) and `buildRoleArn`. Unset: a `BuildContext` source is not published to this `Provider` |

Admission (`deploy/admission/provider-connection.yaml`) refuses a
`lambda-microvms` `Provider` without `connection.lambdaMicrovms`, with a
`credentialsRef`, or whose `endpoint`, `stsEndpoint` or
`serviceQuotasEndpoint` is not the region's own AWS name or an interface VPC
endpoint in that region: these hosts receive the token and the session, so
none is free text. `deploy/admission/provider-lambda-microvms-governance.yaml`
checks the rest: `maxIdleSeconds` at least 60; at most 44 `extraTags`, none
starting with `banlieue-` or `aws:` in any case, no `Name`, and EC2's tag
characters; separate publisher and build roles; a size of `512`, `1024`,
`2048`, `4096` or `8192` with no `perZone`; every network class naming a
connector ARN. The provider checks the connection again and sets
`Ready=False`, reason `ConnectionInvalid`, if a rule is broken.

### Capacity

The provider publishes the region's baseline-memory headroom as the
failure domain's `capacity.memoryAvailableMiB`: the quota for its
architecture, less the baseline memory of every MicroVM in the account and
region that is not terminated, banlieue's or not (a MicroVM whose size
cannot be read counts as the largest size). The quota's code is not
published by AWS, so it is provider configuration:

| Flag | Environment | Default |
| --- | --- | --- |
| `--arm64-memory-quota-code` | `BANLIEUE_LAMBDA_MICROVMS_ARM64_MEMORY_QUOTA_CODE` | unset |
| `--amd64-memory-quota-code` | `BANLIEUE_LAMBDA_MICROVMS_AMD64_MEMORY_QUOTA_CODE` | unset |
| `--quota-unit-mib` | | `1024` (the quota is in GB) |
| `--launches-per-second` | | `5`, the account's `RunMicrovm` rate. Lower it when several `Provider`s share one account and region |

Without a quota code the `Provider` publishes no capacity (the scheduler
treats it as unbounded) and says why in its `ProviderReachable` message.
The service still refuses a launch over quota (`QuotaExceeded`, below).

For a `Provider` the operator renders, give the codes to the **operator**,
which forwards them to every `lambda-microvms` provider workload it renders
as `--arm64-memory-quota-code` and `--amd64-memory-quota-code` (a blank
code is not forwarded):

| Operator flag | Environment |
| --- | --- |
| `--lambda-microvms-arm64-memory-quota-code` | `BANLIEUE_LAMBDA_MICROVMS_ARM64_MEMORY_QUOTA_CODE` |
| `--lambda-microvms-amd64-memory-quota-code` | `BANLIEUE_LAMBDA_MICROVMS_AMD64_MEMORY_QUOTA_CODE` |

## 4. Networks

Ingress is the service's HTTPS proxy only: a MicroVM has no address of its
own to reach and accepts no inbound TCP.

The service's own default egress is the public internet, and banlieue's
provider role is **not** allowed to pass it: every MicroVM leaves through a
VPC egress network connector you create and map. For an isolated sandbox
network, put the connector into a subnet with no route out except your
egress proxy (measured: such a connector leaves the MicroVM no internet),
map it as a network class, and name that class on the `VMClass`'s
interface:

```yaml
capabilities:
  networkClasses:
    - name: isolated-egress
      target:
        networkConnectorArn: arn:aws:lambda:ca-central-1:111122223333:network-connector:isolated-egress
```

The provider role may pass only the connectors listed in
`bootstrap/provider-network.json`, so add each mapped connector there too
(the template grants it by ARN and by version, which is what IAM checks).
A `VirtualMachine` whose class names no network class is refused by IAM at
launch (`CreateRefused`).

## 5. The image

A Lambda MicroVM image is a **build context**, not a disk: a zip with a
`Dockerfile` at its root and its content, built by the service on a managed
base (`al2023-1`). banlieue's Kairos builds, pre-laying, guest layers and
sealing do not apply. The guest serves its runtime hooks on one `port`,
each called as a `POST` to `/aws/lambda-microvms/runtime/v1/<hook>`:

- `/ready`: answered during the build; the snapshot is taken after it;
- `/run`: called once per MicroVM with the `VirtualMachine`'s `userData`
  as its payload. **Make per-instance identity, keys and entropy here.**
  The MicroVM is `RUNNING`, and so `GuestReady`, only after it answers 200;
- `/suspend`, `/resume`, `/terminate`: optional, around those transitions.

The hook port is not where requests to the MicroVM's endpoint go: the
service's proxy sends those to port 8080 unless a request names another
with the `X-aws-proxy-port` header. Keep the hooks on a port of their own.

**A sample to start from:**
[`examples/lambda-microvms-context/`](https://github.com/firestoned/banlieue/tree/main/examples/lambda-microvms-context)
is a `Dockerfile` and a Python standard-library server (the application on
8080, the hooks on 9000) that answers `/run` with 200 for any payload.
`make lambda-microvms-context-zip` zips it reproducibly and prints the
`sha256` for the `checksum` below; its README says how to host it.

Since the size is fixed when the image is built, banlieue publishes **one
image per `VMImage` and mapped size**. Each is billed for storage with a
one-week minimum, so map only the sizes you use.

### `VMImage` with a `BuildContext` source

The context is pinned: an `https://` URL with its `checksum`, or an OCI
artifact by digest. Tags are refused. The publish Job fetches the URL with
a plain `GET` and no credentials of its own, follows redirects only to
`https://`, and takes at most 512 MiB. It fetches `https://` contexts only
for now: an OCI context is accepted by admission and then reported as
`OciContextUnsupported`, with no Job started.

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VMImage
metadata:
  name: sandbox-microvm
spec:
  osFamily: linux
  osDistribution: al2023
  osVersion: "2023"
  architecture: arm64            # must match the Provider's
  guestAgent: none
  sources:
    - providerClass: lambda-microvms
      kind: BuildContext
      ref: https://artifacts.example.com/banlieue/lambda-microvms-context.zip
      checksum: sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
      # or, not fetched yet (OciContextUnsupported):
      # ref: registry.internal:5000/sandbox/context@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
      microvm:
        baseImage: al2023-1
        baseImageVersion: "4"   # a major version the region lists; never latest
        port: 9000                      # the hooks; the application is on 8080
        hooks:
          run: true
          suspend: true
          resume: true
        readyTimeoutSeconds: 120
```

| `microvm` field | Required | What it is |
| --- | --- | --- |
| `baseImage` | yes | The managed base image name, such as `al2023-1` |
| `baseImageVersion` | yes | The base image version, pinned: a major version the region lists for the base (`ListManagedMicrovmImageVersions`, for example `4`). The row records the full version the image was built on (`4.2`). A value must carry a digit, so `latest` is refused |
| `port` | yes | The port the hooks listen on (1 to 65535) |
| `hooks` | no | Which of `run`, `suspend`, `resume`, `terminate` the guest serves |
| `readyTimeoutSeconds` | no | How long the build waits for `/ready`. Unset: the service's default |

**What publishing does** (roadmap 25 phase E). For every
`lambda-microvms` `Provider` with a `publisher` that serves the `VMImage`,
the provider starts a publish Job in the build namespace, under the
publisher role. The Job fetches the context, **checks its digest before any
upload**, stages it at `s3://<stagingBucket>/<provider>/sha256-<hex>.zip`,
and for each mapped size creates one MicroVM image (named from the
`Provider`, the `VMImage` and the size, tagged with banlieue's ownership
tags, `banlieue-source-sha256` and `banlieue-size`) built by the service as
the build role. It waits for the version to be `SUCCESSFUL`, and the
`VMImage`'s row for the `Provider` records, per size, the image ARN, the
version, the source digest and the base version:

```yaml
status:
  perProvider:
    - providerName: lambda-cc
      providerNamespace: banlieue-system
      ready: true
      lambdaMicrovms:
        images:
          - size: 1024
            imageArn: arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-microvm-1024
            version: "1"
            sourceDigest: sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
            baseVersion: "4.2"
```

A rebuilt context (a new digest) becomes a **new version** of the same
image, never an overwrite; superseded versions banlieue created are deleted
once no machine runs them, and the images themselves when the `VMImage` is
deleted (finalizer `banlieue.io/vmimage-lambda-microvms`). A prune or delete
touches only images tagged with this `Provider` **and** this `VMImage`'s
UID, and waits for the image between version deletes (the service keeps it
`UPDATING` for a few seconds after each). Builds run with the service's
default internet egress: the publisher may pass that one managed
connector, and nothing else.

**What publishing needs.** On the `Provider`, a `publisher` block. On the
provider, a publish image: `--publish-image` (`BANLIEUE_PUBLISH_IMAGE`;
`--import-image` is accepted for it, which is how the operator passes the
image it runs), and the Jobs' namespace and identity, `--build-namespace`
(default `banlieue-imagebuild`) and `--publisher-service-account` (default
`banlieue-lambda-microvms-publisher`), which must exist there and which the
publisher role's trust names. The operator gives the provider a `Role` in the
build namespace for its Jobs. The Job holds no Kubernetes token, mounts no
build volume (it fetches the context itself) and runs as a restricted pod.

The `VMImage` row's reason says where it stands:

| Reason | Meaning |
| --- | --- |
| `Reconciled` | Every mapped size has its image recorded; the row is ready |
| `Publishing` | A publish Job is building, or about to build, the images |
| `PublishNotEnabled` | The provider was started without a publish image |
| `PublisherNotConfigured` | The `Provider` has no `connection.lambdaMicrovms.publisher` |
| `NoSizesMapped` | The `Provider` maps no `VMClass` to a size |
| `ArchitectureMismatch` | The `VMImage`'s architecture is not the `Provider`'s, or a `Template` image was not built for it |
| `InvalidSource`, `UnsupportedSourceKind` | An unpinned context or a `ref` that is not an image ARN; a source kind other than `BuildContext` or `Template` |
| `BaseImageUnavailable` | The pinned base version is recalled, gone, or not built for the architecture |
| A Job error code: `SourceFetchFailed`, `ChecksumMismatch`, `StagingFailed`, `AccessDenied`, `QuotaExceeded`, `BuildFailed`, `BuildTimedOut`, `NotOwned`, `ApiError`, `InvalidArgument` | The publish Job failed that way; the message carries its text. `PublishFailed` when no code could be read |
| `ImageNotFound`, `ImageNotBuilt`, `ImageNotRunnable`, `ImageSizeUnknown`, `SizeNotMapped` | A `Template` image the role cannot see, with no built version, whose version is not `SUCCESSFUL` and `ACTIVE`, that reports no size, or whose size the `Provider` does not map |
| `LookupFailed` | The service could not be asked (throttled, unreachable) |

**Base images expire.** AWS moves managed base versions to `DEPRECATED`,
then `EXPIRING`, then `EXPIRED` (which cannot run), about 90 days after a
successor. A pinned base that is deprecated sets `BaseImageDeprecated` on
the `VMImage` (reason `BaseImageVersionDeprecated`); one recalled or gone
sets `BaseImageUnavailable` (reason `BaseImageVersionUnavailable`) and the
row stops being ready. Plan to rebuild a MicroVM image about every 90 days.

### `VMImage` with a `Template` source

An image you built yourself, by its unqualified ARN. banlieue never deletes,
updates or retags it: the publisher acts only on images carrying a
`banlieue-owner-uid` tag, which a hand-built image does not have. It must carry the `banlieue-provider` tag (section 2), or every launch
is refused by IAM.

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VMImage
metadata:
  name: sandbox-microvm-handbuilt
spec:
  osFamily: linux
  osDistribution: al2023
  osVersion: "2023"
  architecture: arm64
  guestAgent: none
  sources:
    - providerClass: lambda-microvms
      kind: Template
      ref: arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-microvm-1024
```

`deploy/admission/vmimage-lambda-microvms.yaml` refuses, on a `VMImage`
with a `lambda-microvms` source: any other source kind, a `Template` `ref`
that is not a MicroVM image ARN, a `BuildContext` `ref` that is not pinned
(OCI by digest, or `https://` with `checksum: sha256:<hex>`), `importFrom`
on a `BuildContext`, and `trustedBoot` or `firstBootSealing` (a MicroVM has
no vTPM).

## 6. The class and a first `VirtualMachine`

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VMClass
metadata:
  name: microvm-small
spec:
  hardware:
    cpus: 2            # size 1024 peaks at 2 vCPUs and 4096 MiB
    memoryMiB: 2048
    disks:
      - name: os       # at most one disk: the size's own
        sizeGiB: 1
        storageClass: microvm
  network:
    interfaces:
      - name: eth0
        networkClass: isolated-egress
        ipam: {}       # no static or pool addressing
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: microvm-01-run-payload
  namespace: banlieue-system
data:
  user-data: |
    {"task": "build", "repository": "https://git.example.com/app.git"}
---
apiVersion: banlieue.io/v1alpha1
kind: VirtualMachine
metadata:
  name: microvm-01
  namespace: banlieue-system
spec:
  classRef:
    name: microvm-small
  imageRef:
    name: sandbox-microvm
  placement:
    providerSelector:
      matchLabels:
        env: aws-microvms
  userData:
    configMapRef:
      name: microvm-01-run-payload
  desiredPowerState: PoweredOn
  migrationPolicy: never
```

The class's `storageClass` is not looked up on this class: a MicroVM has no
disk of its own beyond its size's.

### What happens when you apply it

1. `banlieue-controller` schedules the VM onto a `lambda-microvms`
   `Provider` whose mapped size fits the class, and applies a
   `LambdaMicrovmMachine` naming the region, the size, the `VMImage` row's
   image ARN and version for that size, the rendered `userData` as
   `runHookPayload`, `maximumDurationSeconds: 28800` and the egress
   connectors. With no ready image for that size, the VM waits.
2. The provider calls `RunMicrovm` with a client token derived from the
   machine's UID (a retried launch returns the same MicroVM, never a
   second one) and the `Provider`'s execution role, key and idle policy,
   and records the MicroVM ID at once. Launches are paced to
   `--launches-per-second`.
3. The service restores the snapshot and calls `/run` with the payload. The
   MicroVM goes `PENDING` to `RUNNING` (measured: 1.2 to 2.0 s); the
   machine reports `GuestReady=True`, its endpoint host as an `ExternalDNS`
   address, `startedAt` and `expiresAt`, and the `VirtualMachine` mirrors
   them.
4. The service has no watch, so the provider reads the MicroVM again every
   few seconds while it is in transition and every minute while steady.

[`examples/40-lambdamicrovmmachine.yaml`](https://github.com/firestoned/banlieue/blob/main/examples/40-lambdamicrovmmachine.yaml)
shows the machine banlieue writes, with its status.

### Suspend and resume

`desiredPowerState: Suspended` on a running MicroVM calls `SuspendMicrovm`,
and `PoweredOn` on a suspended one calls `ResumeMicrovm` (about 1.1 s
each, measured; memory is kept). A suspended member stays `GuestReady`: it
is ready, not broken. Suspended time still counts toward the 8 hours.

With an `idlePolicy`, the service suspends an idle MicroVM itself. With
`autoResume: true` it also resumes it on the next request (the service holds
the request through the resume), and banlieue leaves such a MicroVM alone:
a MicroVM the idle policy suspended counts as `PoweredOn`. Without
`autoResume`, banlieue resumes it, within about a minute, and the service
suspends it again after the next `maxIdleSeconds`: an `idlePolicy` without
`autoResume` saves almost nothing for a machine that is `PoweredOn`.

So with `autoResume: true`, **`PoweredOn` does not wake a suspended
MicroVM**: it stays suspended, and `GuestReady`, until its first request
reaches it. Without `autoResume`, `PoweredOn` calls `ResumeMicrovm`. Both
paths ran live (`e2e_machine`, one run each).

### Delete

Deleting the `VirtualMachine` deletes the machine; its finalizer calls
`TerminateMicrovm` and comes off once the MicroVM is `TERMINATED` or gone.

## 7. Lifetimes

A MicroVM lives at most its `maximumDurationSeconds` (1 to 28800; the
controller always writes 28800 today, since `VMClass` has no lifetime field
yet), suspended time included. Its end is a reason, never a failure in
place:

- `LambdaMicrovmMachine.status.expiresAt` is `startedAt` plus the maximum
  duration, and `VirtualMachine.status.expiresAt` mirrors it (it is empty
  on every other class).
- When the MicroVM ends, `status.terminationReason` says why: `Expired`
  (it reached its maximum duration), `Deleted` (banlieue terminated it),
  `RunHookFailed` (it never reached `RUNNING`) or `Failed` (anything else,
  with the service's reason in the message). The `VirtualMachine` reports
  that reason on `InfrastructureReady`, `GuestReady` and `Ready`, all
  `False`. **A terminated machine is never relaunched in place**: its
  owner, a pool or a person, decides what next.

A MicroVM banlieue loses track of costs at most its lifetime: every launch
sets the maximum duration.

## 8. A pool

[`examples/39-virtualmachinepool-lambda-microvms.yaml`](https://github.com/firestoned/banlieue/blob/main/examples/39-virtualmachinepool-lambda-microvms.yaml):

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VirtualMachinePool
metadata:
  name: microvm-sandboxes
  namespace: banlieue-system
spec:
  warmReplicas: 4
  maxReplicas: 16
  maxSurge: 4
  readiness: GuestReady
  provisioningTimeoutSeconds: 300
  # Recycle an unclaimed member with under two hours of life left.
  minRemainingLifetimeSeconds: 7200
  template:
    spec:
      classRef:
        name: microvm-small
      imageRef:
        name: sandbox-microvm
      placement:
        providerSelector:
          matchLabels:
            env: aws-microvms
      desiredPowerState: PoweredOn
      migrationPolicy: never
```

A pool of MicroVMs churns every few hours by design (roadmap 25 phase F,
being built):

- a member whose machine ended with `Expired` is treated like a reaped
  member, and the pool refills;
- an unclaimed member whose remaining life (`expiresAt` less now) is under
  `minRemainingLifetimeSeconds` is recycled. Unset, it is 3600 for members
  with a lifetime, and ignored on classes without one;
- a claim is bound only to a member whose `expiresAt` is at least the
  claim's `ttlSeconds` away; with none, the claim waits, as when the pool is
  empty. Keep `minRemainingLifetimeSeconds` at or above the longest
  `ttlSeconds` your consumers ask for.

**Warm members can sleep.** There is no pool field for it: set the
`Provider`'s `idlePolicy` with `autoResume: true`, and a warm member
suspends itself after `maxIdleSeconds` (storage billed, compute not) and
the broker's first request resumes it. Without `autoResume`, banlieue wakes
each member again soon after it suspends. It stays `GuestReady`, so the pool
counts it as available.

The claim publishes the member's endpoint (the `ExternalDNS` address);
whoever brokers access mints the token for it.

## 9. What the class refuses

Each refusal names the object, the field and the class:

| Refused | Where |
| --- | --- |
| A `VMClass` with `tpmEnabled`, PCI `hardware.devices`, more than one disk, or an interface with static or pool addressing | the scheduler (`Scheduled=False`, `LambdaMicrovmsRefused`) |
| A class whose `cpus` or `memoryMiB` exceed the mapped size's peak | the `Provider` (`Ready=False`, `CapabilitiesIncomplete`, and the class is not offered) and the scheduler |
| A `VMImage` with `trustedBoot` or `firstBootSealing`, a source other than `BuildContext` or `Template`, or an architecture other than the `Provider`'s | admission (`vmimage-lambda-microvms.yaml`) and the scheduler |
| A `VirtualMachine` with `networkOverrides` (static addresses), a vCPU or memory `hardwareOverride`, or `desiredPowerState: PoweredOff` | the scheduler |
| A resolved `userData` over 4096 characters | the controller, when it builds the machine |
| A `VirtualMachineMove` of a MicroVM | move admission (a MicroVM cannot be moved) |
| On a `LambdaMicrovmMachine` itself: a payload over 4096 characters, a duration outside 1 to 28800, a size not in the list, `PoweredOff`, more than one default-route connector | admission (`lambdamicrovmmachine-spec.yaml`) and the provider (`InvalidSpec`) |

## Status, conditions and reasons

### Failure domain

One, named after the region, with `attributes.raw`: `region`, `endpoint`,
`architecture`, `vmClasses` (the mapped classes that fit their size), and
`amd64VmClasses` or `arm64VmClasses` (the same list under the `Provider`'s
architecture). It lists the network classes that name a connector and no
storage class. Its `capacity` carries `memoryAvailableMiB` only, never
`cpus`.

### `Provider`

| `Ready` | Reason | Meaning |
| --- | --- | --- |
| `True` | `Reconciled` | Every mapping is usable |
| `False` | `CapabilitiesIncomplete` | A size mapping a class does not fit, a mapped class that does not exist, or a network class with no connector. The message lists each |
| `False` | `Throttled` | The service throttled a read; the last failure domain is kept |
| `False` | `Unauthorized` | STS refused the token exchange, or the service refused an action |
| `False` | `ConnectFailed` | STS, Lambda or Service Quotas could not be reached, or answered with an error |
| `False` | `ConnectionInvalid` | `connection.lambdaMicrovms` breaks a rule in section 3, or a `credentialsRef` is set |

Sustained throttling also sets the `Throttled` condition (reason
`SustainedThrottling`), as on EC2.

### `LambdaMicrovmMachine`

- **`Ready`**: `True` (`MicrovmReady`) once the MicroVM is at its desired
  power state. Otherwise `False` with `Creating` (`RunMicrovm` returned,
  a read does not show it yet), `AwaitingLaunchSlot`, `MicrovmPending`,
  `AwaitingPowerState`, `MicrovmTerminated`, `Throttled`, `AwsError`,
  `UnknownState`, `InvalidSpec`, `WrongProviderClass`, or a launch failure
  reason below.
- **`GuestReady`**: `True` (`RunHookSucceeded`) once the MicroVM reached
  `RUNNING`, and through a suspend; `False` with `AwaitingRunHook` before
  that, or `MicrovmTerminated` once it ended.
- **`VMCreated`**: `True` (`MicrovmExists`) once a MicroVM ID is recorded.
  `False` after a refused launch, with `QuotaExceeded` (the baseline-memory
  quota), `InsufficientCapacity` (the service has none now) or
  `CreateRefused` (the service or the role's policy refused it).

A refused launch waits the shared back-off (5 minutes, doubling to at most
an hour) before it is retried in place. There is no zone to move to, so
`InsufficientCapacity` is not re-placed the way EC2's `ZoneUnavailable` is:
the machine waits. Throttling waits the service's own `retryAfterSeconds`.

### `VirtualMachine`

| Reason | Meaning |
| --- | --- |
| `Scheduled=False`, `LambdaMicrovmsRefused` | Every candidate was a `lambda-microvms` `Provider` and the class refuses the VM (section 9); the message names the field |
| `Scheduled=False`, `InstanceSizeUnmapped` | The `VMClass` has no `instanceSizes` entry on any candidate `Provider` |
| `InfraBuildFailed` naming "no ready lambdaMicrovms image of size N MiB" | The `VMImage` has no ready row, or no image of that size, for the chosen `Provider` yet. The VM waits for the publisher |
| `InfrastructureReady`, `GuestReady`, `Ready` all `False` with `Expired`, `Deleted`, `RunHookFailed` or `Failed` | The MicroVM ended (section 7) |

## Troubleshooting

| Symptom | Cause |
| --- | --- |
| `Provider` `Ready=False`, `Unauthorized` on `AssumeRoleWithWebIdentity` | The role's trust does not match the token: the subject is not the provider's ServiceAccount (`kubectl -n banlieue-system get sa -l banlieue.io/provider=lambda-cc`), the audience is not `sts.amazonaws.com`, or the IAM OIDC provider is not the token's issuer |
| `Provider` `Ready=False`, `Unauthorized` naming a Lambda action | The provider role lacks the grant (`runtime/provider-microvms.json`), or the permissions boundary is missing it |
| `Provider` `Ready=True`, but `ProviderReachable` says no capacity was published, and machines do not progress | The provider role is being refused (`AccessDeniedException` in the provider's log) (a source binding that does not match the provider's egress, a revocation document still attached, a missing grant). `Ready` reports the `Provider`'s mappings, not its role, so read `ProviderReachable` and the machines' conditions; the role works again as soon as the refusal is lifted, with no restart |
| `CreatePolicy` refuses `runtime-base.json` or `publisher-images.json` with "Resource vendor must be fully qualified" | The files were rendered from v0.7.4; render them from a later release (section 2) |
| `Provider` publishes no capacity | No quota code for its architecture (`--arm64-memory-quota-code` / `--amd64-memory-quota-code` on the provider, or `--lambda-microvms-arm64-memory-quota-code` / `--lambda-microvms-amd64-memory-quota-code` on the operator that renders it), or the quota read failed; `ProviderReachable`'s message says which |
| `Provider` `Ready=False`, `CapabilitiesIncomplete` | A mapped class's `cpus` or `memoryMiB` exceed its size's peak (map a larger size), a mapped `VMClass` does not exist, or a network class names no `networkConnectorArn` |
| Admission refuses the `Provider` | A `credentialsRef`, an endpoint that is not the region's own, `maxIdleSeconds` under 60, a reserved or invalid extra tag, the same role used twice, or a size not in the list |
| `Scheduled=False`, `LambdaMicrovmsRefused` | Read the message: it names the field (section 9) |
| `VMImage` row `ApiError`, "The provided clientToken was used with different request parameters" | v0.7.8 and earlier: the `VMImage` was deleted and made again with the same name and context, and AWS still remembers the first one's token. Upgrade, or give the new `VMImage` another name |
| The VM waits with "no ready lambdaMicrovms image" | No image of the class's size is recorded on the `VMImage` row yet: the publish is running, failed, or the size was mapped after the last publish |
| `VMCreated=False`, `CreateRefused` | IAM refused the launch: the image is not tagged `banlieue-provider=<namespace>.<name>`, a connector is not in `provider-network.json`, the machine's class names no network class (the default internet egress is refused), an execution role is set without `provider-iam.json`, or a key without `provider-kms.json` and its key policy |
| `VMCreated=False`, `QuotaExceeded` | The account's baseline-memory quota for the architecture. Raise it in Service Quotas, or delete machines |
| `terminationReason: RunHookFailed` | The `/run` hook did not answer 200: read your guest's logs. A payload the hook cannot parse is the usual cause |
| `terminationReason: Failed`, "MicroVM exceeded maximum lifetime.", long before `expiresAt` | The service uses this message for an idle MicroVM it ended, too. On v0.7.8 and earlier, an `idlePolicy` without `suspendedSeconds` ends a MicroVM at its first idle instead of suspending it: set `suspendedSeconds: 28800`, or upgrade. Otherwise the MicroVM stayed suspended for `suspendedSeconds` |
| `terminationReason: Expired` on a pool member | Normal: the member reached 8 hours. The pool refills |
| A `VirtualMachine` outside a pool is `Ready=False`, reason `Expired` | Normal: its MicroVM reached 8 hours. banlieue never relaunches it; delete the `VirtualMachine` and create a new one |
| `VMImage` `BaseImageDeprecated` or `BaseImageUnavailable` | The pinned base is being retired. Bump `baseImageVersion` and let the image rebuild |
| `VMImage` `BaseImageUnavailable` on a new image | `baseImageVersion` is not a version the region lists for the base; pin a listed major, such as `4` |

## Security notes

- **Shared snapshot state** is the class's defining risk (see the warning
  at the top). banlieue cannot check an image for it.
- The STS session lasts 900 s and the ServiceAccount token 600 s, both in
  memory only. The provider role can act only on MicroVMs of this
  `Provider`'s images and **cannot mint an access token**; neither can the
  publisher role.
- A MicroVM cannot be tagged. Ownership is the image's tag plus the MicroVM
  ID the machine recorded; the orphan sweep terminates a MicroVM of this
  `Provider`'s own images that no machine records, at least 15 minutes after
  it started. If the provider stops before it records a MicroVM it launched,
  the restarted provider gets the same MicroVM back, because it repeats the
  launch with the same token. Only when the machine is deleted too is the
  MicroVM left to the sweep, and every MicroVM ends at its maximum duration
  anyway.
- Every MicroVM's egress is a connector you map; the service's default
  internet egress is refused (section 4). Image builds do have internet
  egress.
- The provider offers the post-quantum hybrid X25519MLKEM768 first; STS
  negotiates it, but the Lambda endpoint answered with classical X25519
  when measured, so the Lambda calls are not post-quantum today.
- The full analysis is in the [Threat Model](../security/threat-model.md).

## How it performs

Through banlieue's harness (`make provider-bench`, 2026-12-10, a 1 vCPU,
1 GiB class on size 512, no SSH), a `VirtualMachine` reached `GuestReady`
in a median 4.1 s and was gone 5.8 s after its delete; the
[comparison](comparison.md) has every row. Measured by hand against the
service in `ca-central-1` before banlieue drove it (512 MiB, `arm64`):

| Step | Time |
| --- | --- |
| Image build, create to `CREATED` | 169 s |
| `RunMicrovm` to `RUNNING` | 1.2 to 2.0 s (the call returns `PENDING` in about 0.4 s) |
| First authenticated request | 1.9 s cold, then 0.8 s and 0.13 s |
| Suspend, resume | about 1.1 s each, memory kept |

Why it is built this way: the [decision records](https://github.com/firestoned/banlieue/tree/main/docs/adr/).
