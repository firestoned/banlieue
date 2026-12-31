<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# Lambda MicroVMs provider: IAM policies, setup, bootstrap and runtime

The IAM for a `lambda-microvms` `Provider` follows the EC2 provider's split
by **who owns the resource** ([`../provider-ec2/README.md`](../provider-ec2/README.md)),
so a cloud team (a CCoE) can review, approve and attach each part on its own:

- **Setup** (`iam/setup/`): what someone with authority over the account
  creates **once**: the cluster's OIDC provider, banlieue's two roles and
  their trust, the build role the service builds images as, the optional
  execution role MicroVMs run as, the staging bucket, and the
  `banlieue-provider` tag on any hand-published (`Template`) image.
  banlieue never needs, and never holds, a permission to create a role, a
  bucket, a network connector or an OIDC provider.
- **Bootstrap** (`iam/bootstrap/`): banlieue's grants **on** those
  resources: passing the mapped VPC egress network connectors, passing the
  execution role and the build role (to `lambda.amazonaws.com` only),
  reading and writing the staging bucket, using the KMS key through Lambda.
- **Runtime** (`iam/runtime/`): banlieue's grants on what it **creates and
  operates**: MicroVMs, and MicroVM images and their versions, plus the
  source-binding deny.

`iam/incident/` holds the one policy attached only during an incident.

Bootstrap and runtime are attached to banlieue's two roles: the
**provider** role (`banlieue provider lambda-microvms`, its ARN is
`Provider.spec.connection.lambdaMicrovms.roleArn`) and the **publisher**
role (the publish Job, `...lambdaMicrovms.publisher.roleArn`),
separate per ADR-0159 Decision 3. Their names are the cloud team's choice.

The Kubernetes side, `rbac/clusterrole.yaml`, reads `Provider`s and owns
their status, reads `VMClass`es by name (to refuse a size mapping whose
class does not fit), reads `VMImage`s and patches their status (its own
row of `status.perProvider` and the base image conditions) and its own
finalizer (`banlieue.io/vmimage-lambda-microvms`), realises
`LambdaMicrovmMachine`s (no create or delete), lists namespaces for a
shared provider's selector and emits Events. It grants no Secret and no
Job: the publish, prune and delete Jobs are granted by a Role in the build
namespace only, `rbac/build-role.yaml` (`jobs`, and `list` on `pods` to read
a finished Job's termination message), the same rules the operator renders
for a `lambda-microvms` `Provider`. The Jobs run as
`banlieue-lambda-microvms-publisher`, which holds no RBAC and mounts no API
server token.

## What is different from EC2

- **A MicroVM cannot be tagged and has no ARN.** Every MicroVM action
  (`RunMicrovm`, `GetMicrovm`, `SuspendMicrovm`, `ResumeMicrovm`,
  `TerminateMicrovm`) is authorised against the **image** ARN, so the
  provider role may act only on MicroVMs of images tagged
  `banlieue-provider` = its own `Provider` (`aws:ResourceTag`). A
  hand-published image a `Template` `VMImage` names must carry that tag
  (`setup/admin-tag-images.json`), as a hand-published AMI must on EC2.
  Reading a `Template` image needs no more than the provider role holds:
  `ListMicrovmImages` (no resource type), `GetMicrovmImageVersion` on any
  image of the account and `ListManagedMicrovmImageVersions` on the
  managed base; but an untagged or foreign-tagged image can be read and
  never run.
- **No token, ever.** No role banlieue runs may call
  `lambda:CreateMicrovmAuthToken` or `lambda:CreateMicrovmShellAuthToken`:
  every runtime file and the base deny both explicitly (ADR-0168 Decision 3,
  ADR-0169 Decision 7). A broker that reaches a MicroVM's endpoint mints its
  own tokens under its own identity.
- **No zones, no subnets, no security groups.** Egress goes through VPC
  egress network connectors the site creates; the provider may pass only
  the ones its network classes map (`bootstrap/provider-network.json`).
  A run with no ingress list passes the AWS-managed `HTTP_INGRESS`
  connector, so the provider may pass that one too, and nothing else AWS
  manages: never `INTERNET_EGRESS` and never `SHELL_INGRESS`.

## The base policies

`iam/runtime-base.json` and `iam/bootstrap-base.json` are the whole grant
of both roles, one document per owner, meant to be the **permissions
boundary** of both, as on EC2: `make lambda-microvms-iam-render` writes
them as one `boundary.json` when both are rendered. Each mutating action
needs the `banlieue-provider` tag (any value) on the image it acts on, or
on the request that creates one; the per-role files narrow it to **its
own** `Provider`'s value. Changing or deleting an image also needs the
`banlieue-owner-uid` tag on it, which only a published image carries: a
hand-built `Template` image can be run and read, never changed, retagged
or deleted by banlieue. The runtime base explicitly denies both MicroVM
token actions, so no inline policy a role later gains can grant them. They
grant no IAM beyond `iam:PassRole` of the execution and build roles to
`lambda.amazonaws.com`, no STS (`AssumeRoleWithWebIdentity` needs none), no
network connector create, change or delete, no bucket management, no KMS
key management and no Service Quotas increase.

## Files

### The provider role

| File | Grants |
| --- | --- |
| `iam/runtime/provider-microvms.json` | Run, get, suspend, resume and terminate MicroVMs of images tagged as this `Provider`'s; read those images and list their versions; `ListTags` and `GetMicrovmImageVersion` on every image of the account (to find its own images by tag for the orphan sweep, and to size every live MicroVM for the capacity count); `ListManagedMicrovmImageVersions` on the managed base images; `ListMicrovms` and `ListMicrovmImages` (no resource type); `servicequotas:GetServiceQuota` on Lambda's quotas. Denies both token actions. |
| `iam/runtime/source-binding.json` | Refuses any request not from the site's egress or the site's VPC endpoint ([below](#source-binding-on-by-default)). On by default. Denies both token actions too. |
| `iam/bootstrap/provider-network.json` | `lambda:PassNetworkConnector` on the mapped VPC egress connectors only, by ARN and by version (`nc-<id>` and `nc-<id>:*`: IAM checks the version-qualified ARN the provider passes). One pair of `Resource` entries per connector a network class maps. Also the AWS-managed `HTTP_INGRESS`, which every run passes implicitly. |
| `iam/bootstrap/provider-iam.json` | Only when `executionRoleArn` is set: `iam:PassRole` of that role, to `lambda.amazonaws.com` only. Leave it out otherwise: a MicroVM then has no AWS credentials at all. |
| `iam/bootstrap/provider-kms.json` | Only with `kmsKeyArn`: what `RunMicrovm` needs of the key to encrypt the run hook payload (`DescribeKey`; `GenerateDataKeyWithoutPlaintext`, `ReEncryptFrom`, `ReEncryptTo`, `Decrypt` for this account's images only), through Lambda only. |

### The publisher role (the publish Job)

| File | Grants |
| --- | --- |
| `iam/runtime/publisher-images.json` | `CreateMicrovmImage` only with this `Provider`'s tags on the request and only banlieue's tag keys; the `TagResource` a create with tags is authorised as, on `"*"` only (`NotResource` `arn:PARTITION:lambda:*:*:*`), so it can never tag an image or anything else that exists; `TagResource` and `UntagResource` of the digest and size tags only on its own published images (never the ownership tags); update, delete, and read versions of images tagged as this `Provider`'s **and** carrying a `banlieue-owner-uid`; `PassNetworkConnector` of the AWS-managed `INTERNET_EGRESS` only, which every build passes implicitly; `GetMicrovmImage` and `ListTags` on every image of the account, so the Job tells an absent image from a foreign one and refuses the foreign one (`NotOwned`) instead of failing on `AccessDenied`; `ListManagedMicrovmImageVersions` on the managed base images; `ListMicrovmImages`. Denies both token actions. |
| `iam/runtime/source-binding.json` | The same document as the provider role's: refuses any request not from the site's egress or the site's VPC endpoint. On by default. |
| `iam/bootstrap/publisher-s3.json` | Under `STAGING_BUCKET/PROVIDER_NAME/` only: `GetObject` (also what `HeadObject` needs), `PutObject` (every multipart step but the abort), `AbortMultipartUpload`, and `DeleteObject` (the Job deletes the staged context once the build is done, so nothing stays in the bucket after a publish); on the bucket, `ListBucket` (so a missing context reads as 404, not 403) and `ListBucketMultipartUploads` (to adopt an upload a restarted Job left). Only in this account (`s3:ResourceAccount`). The bucket's one-day lifecycle is the backstop for a context a failed Job left. |
| `iam/bootstrap/publisher-iam.json` | `iam:PassRole` of the build role, to `lambda.amazonaws.com` only. `CreateMicrovmImage` and `UpdateMicrovmImage` both pass it. |
| `iam/bootstrap/publisher-kms.json` | Only with `kmsKeyArn`: what creating and updating an image needs of the key (`DescribeKey`; `GenerateDataKey`, `Decrypt` for this account's images only), through Lambda only. |

The Job names no network connector at build time, so the build gets the
service's default egress: the AWS-managed `INTERNET_EGRESS`, which the
create or update passes implicitly and IAM checks. That is the only
connector the publisher may pass. The context is pulled from the staging
bucket and the base image from AWS, so a site that wants builds without
internet egress has no way to ask for one yet.

The publisher may set only banlieue's own tag keys (`banlieue-owner-uid`,
`banlieue-owner-kind`, `banlieue-owner-namespace`, `banlieue-provider`,
`banlieue-source-sha256`, `banlieue-size`) plus the keys the site lists in
`EXTRA_TAG_KEYS` when rendering (comma-separated, empty by default, e.g.
`EXTRA_TAG_KEYS=CostCenter,Owner`). The render adds them to every
`aws:TagKeys` list of the runtime files (the create, the tag on create and
the retag). **They must be exactly the keys of the `Provider`'s
`connection.lambdaMicrovms.extraTags`**: a key set there and not rendered
here makes every create and retag fail with `AccessDenied`. A key AWS
reserves (`aws:`), one of banlieue's (`banlieue-`) or one with a wildcard is
refused by the render.

Attach `source-binding.json` to the provider and publisher roles only,
**never** to the build role or the execution role: the Lambda service
assumes those and calls AWS from its own network, so the binding would
refuse every build and every workload call.

### Incident

| File | What it is |
| --- | --- |
| `iam/incident/revoke-sessions.json` | Ends every session of a role issued before a given moment ([below](#revocation-incident-step)). |

### Setup: what the cloud team creates

| File | What it is |
| --- | --- |
| `iam/setup/iam-role-trust.json` | Trust policy of each of banlieue's two roles: one ServiceAccount of one cluster, by web identity, audience `sts.amazonaws.com`. Render once per role: for the provider role with `SERVICEACCOUNT_NAMESPACE=banlieue-system` and `SERVICEACCOUNT_NAME=banlieue-provider-lambda-microvms-<Provider name>` (the operator's per-`Provider` ServiceAccount, in the `Provider`'s namespace); for the publisher role with `SERVICEACCOUNT_NAMESPACE=banlieue-imagebuild` and `SERVICEACCOUNT_NAME=banlieue-lambda-microvms-publisher` (`deploy/imagebuilder/rbac/serviceaccount-lambda-microvms-publisher.yaml`; the Job runs in the build namespace), so the subject is exactly `system:serviceaccount:banlieue-imagebuild:banlieue-lambda-microvms-publisher`. |
| `iam/setup/build-role-trust.json` | Trust policy of the build role: `lambda.amazonaws.com`, from this account only (`aws:SourceAccount`). |
| `iam/setup/build-role-policy.json` | The build role's permissions: read the staging bucket, write its own build logs under `/aws/lambda-microvms/` (the service writes them to `/aws/lambda-microvms/<image-name>`). Nothing else. |
| `iam/setup/execution-role-trust.json` | Optional: trust policy of the execution role passed to MicroVMs. Its permissions are the workload's, not banlieue's. |
| `iam/setup/s3-staging-bucket-policy.json` | Bucket policy for the staging bucket: TLS only; only the publisher role may write objects; only the publisher and the build role may read them. |
| `iam/setup/s3-staging-bucket-lifecycle.json` | Lifecycle configuration: staged contexts expire after one day, incomplete multipart uploads abort after one day. |
| `iam/setup/kms-key-policy-lambda.json` | Only with a customer managed key: the statements to **add** to its key policy so the Lambda service principal can build and launch this account's images (`aws:SourceAccount`, `aws:SourceArn` and the encryption context bind it to them). The roles' own use comes from their `*-kms.json` files when the key policy keeps the default statement that delegates to IAM. |
| `iam/setup/admin-tag-images.json` | For a person tagging a hand-published image for a `Template` `VMImage`: add `banlieue-provider` = `PROVIDER_TAG_VALUE`, and no other tag. |

## Placeholders

The files carry placeholders, never real values:

| Placeholder | Replace with |
| --- | --- |
| `PARTITION` | `aws` (the default when rendering). |
| `ACCOUNT_ID` | The 12-digit account the `Provider` runs in (the docs use `111122223333`). |
| `REGION` | The `Provider`'s region, e.g. `ca-central-1`. Also inside `lambda.REGION.amazonaws.com`. |
| `PROVIDER_TAG_VALUE` | The `Provider`'s `banlieue-provider` tag value, `<namespace>.<name>`, e.g. `banlieue-system.lambda-cc`. |
| `PROVIDER_NAME` | The `Provider`'s name: the Job stages under `<bucket>/<name>/`. |
| `NETWORK_CONNECTOR_ID` | Each mapped VPC egress connector's ID (one `Resource` entry each). |
| `EXECUTION_ROLE_NAME` | The execution role's name, with its path if any. Unset, rendering drops it from `bootstrap-base.json`. |
| `BUILD_ROLE_NAME` | The build role's name, with its path if any. |
| `PUBLISHER_ROLE_NAME` | The publisher role's name (the bucket policy names it). |
| `STAGING_BUCKET` | The publisher's staging bucket. |
| `KMS_KEY_ID` | Only with a customer managed key: its key ID. Otherwise leave out both `*-kms.json` files and `setup/kms-key-policy-lambda.json`. |
| `ISSUER_HOST_PATH` | The cluster's ServiceAccount issuer URL without `https://`. |
| `SITE_EGRESS_CIDR` | The site's public egress address(es), as CIDRs (the docs use `203.0.113.0/24`). Add entries to the list for more than one. |
| `SITE_VPCE_ID` | The site's VPC endpoint ID (`vpce-...`), when calls go through one. Add an entry per endpoint (Lambda, STS, Service Quotas, S3). |
| `REVOKE_BEFORE` | ISO 8601 UTC time of revocation, e.g. `2026-12-09T12:00:00Z`. Only for `incident/revoke-sessions.json`. |
| `EXTRA_TAG_KEYS` | Not a placeholder but a render parameter: the `Provider`'s `extraTags` keys, comma-separated (see the publisher role above). |
| `SERVICEACCOUNT_NAMESPACE`, `SERVICEACCOUNT_NAME` | The ServiceAccount a role trusts: `banlieue-system` / `banlieue-provider-lambda-microvms-<Provider name>` for the provider role, `banlieue-imagebuild` / `banlieue-lambda-microvms-publisher` for the publisher role. |

Render them with the site's values into a directory **outside** the
repository, then validate each with `aws accessanalyzer validate-policy`
(`--policy-type RESOURCE_POLICY --validate-policy-resource-type
AWS::S3::Bucket` for the bucket policy) before creating anything:

```sh
PARTITION=aws ACCOUNT_ID=111122223333 REGION=ca-central-1 \
PROVIDER_NAME=lambda-cc PROVIDER_TAG_VALUE=banlieue-system.lambda-cc \
STAGING_BUCKET=banlieue-microvm-staging BUILD_ROLE_NAME=banlieue-microvm-build \
PUBLISHER_ROLE_NAME=banlieue-lambda-publisher NETWORK_CONNECTOR_ID=... \
ISSUER_HOST_PATH=bar.foo.io SERVICEACCOUNT_NAMESPACE=banlieue-system SERVICEACCOUNT_NAME=... \
SITE_EGRESS_CIDR=203.0.113.0/24 SITE_VPCE_ID=vpce-0123456789abcdef0 \
  make lambda-microvms-iam-render LAMBDA_MICROVMS_IAM_OUT=/tmp/banlieue-lmvm-iam
```

Rendering every file needs every placeholder, `REVOKE_BEFORE` included; at
setup, name the files instead and leave `incident/revoke-sessions.json` for
an incident ([below](#revocation-incident-step)).

`LAMBDA_MICROVMS_IAM_FILES` renders only the files named (paths under
`iam/`). `make lambda-microvms-iam-check` proves every template parses, uses
only these placeholders, takes `EXTRA_TAG_KEYS` into every runtime
`aws:TagKeys` list and nowhere else, keeps runtime and bootstrap split by owner and
inside their bases, never grants a MicroVM token, uses the resource
shapes IAM defines (below), and keeps `runtime/source-binding.json` and
`incident/revoke-sessions.json` in the shape described below (deny only, the
`aws:ViaAWSService` exemption in place); `make lambda-microvms-iam-check-test` tests
that check against broken copies.

## Source binding (on by default)

`runtime/source-binding.json` has EC2's shape
([`../provider-ec2/README.md`](../provider-ec2/README.md#source-binding-on-by-default)):
one `Deny` of every action whose three conditions are ANDed, so a request
is refused only when all three hold:

1. `NotIpAddress aws:SourceIp SITE_EGRESS_CIDR`: the caller's address is
   not the site's egress. `aws:SourceIp` is absent on a request made through
   a VPC endpoint, and a negated operator over an absent key is true, so
   this alone would refuse every endpoint request.
2. `StringNotEqualsIfExists aws:SourceVpce SITE_VPCE_ID`: the request did
   not come through the site's VPC endpoint. On an internet request the key
   is absent and `IfExists` makes this true, leaving condition 1 to decide.
3. `Bool aws:ViaAWSService false`: the role itself made the request, not an
   AWS service on its behalf. With a customer managed key, Lambda calls KMS
   with the role's identity when it creates or updates an image
   (`GenerateDataKey`, `Decrypt`) and when it runs a MicroVM with an
   encrypted run hook payload (`GenerateDataKeyWithoutPlaintext`,
   `ReEncrypt*`, `Decrypt`): the `kms:ViaService` grants of the `*-kms.json`
   files. Such a forwarded call carries no `aws:SourceVpce`, so without this
   exemption a site on a VPC endpoint would have every create and every
   encrypted run refused.

So a call from the site's egress passes, a call through the site's endpoint
passes, and anything else, including a copied session used from anywhere
else, is denied, since an explicit deny overrides every allow. The passes
`RunMicrovm`, `CreateMicrovmImage` and `UpdateMicrovmImage` authorise
(`iam:PassRole`, `lambda:PassNetworkConnector`, the tag on create) are
checked in the context of that same request, so they are bound with it.

The document also carries the `NeverMintAMicrovmToken` deny, as every
runtime file does: `make lambda-microvms-iam-check` requires it, and it
costs nothing here.

What each role calls, and where to bind it:

| Role | Calls | With a VPC endpoint |
| --- | --- | --- |
| provider | STS (`AssumeRoleWithWebIdentity`, governed by the trust policy, not the binding), Lambda, Service Quotas | `connection.endpoint`, `stsEndpoint` and `serviceQuotasEndpoint` name the endpoints; list the Lambda and Service Quotas endpoint IDs in `aws:SourceVpce` |
| publisher (the publish Job) | STS, Lambda, S3 (the staging bucket) | the Job is given only `stsEndpoint`; it reaches Lambda and S3 at their regional names, which go through an endpoint only when the VPC routes them there (private DNS on a Lambda interface endpoint, an S3 gateway endpoint on the route table). List those endpoint IDs too, or reach the services from the egress |

Both workloads run in the cluster, so their requests leave from the same
egress (or endpoints) as the EC2 provider's. Variants, by deletion, as on
EC2:

- **Egress addresses only** (no VPC endpoint): delete the
  `StringNotEqualsIfExists` block. Every endpoint request is then refused.
- **VPC endpoint only**: delete the `NotIpAddress` block. Every internet
  request is then refused, so every service the role calls (above) must be
  reached through an endpoint listed in `aws:SourceVpce`.

**Never attach it to the build role or the execution role.** The service
assumes them and calls S3, CloudWatch Logs and the workload's own services
from AWS's network, not the site's.

**Removing it** is a deliberate act: a site that cannot name its egress
(dynamic addresses, a shared NAT it does not control) leaves
`source-binding.json` off both roles and records why, with the date, in its
own change record. A copied session is then usable from anywhere for up to
fifteen minutes.

## Revocation (incident step)

An STS session cannot be revoked on its own. To end every session of a role
issued before now, set `REVOKE_BEFORE` to the current UTC time and attach
`iam/incident/revoke-sessions.json` to the role (a `Deny` of every action
for a session whose `aws:TokenIssueTime` is earlier), as the console's
"Revoke active sessions" does:

```sh
REVOKE_BEFORE="$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  scripts/render-lambda-microvms-iam.sh /tmp/banlieue-lmvm-iam incident/revoke-sessions.json
ROLE_NAME=banlieue-provider-lambda   # the provider role's name, without its path
aws iam put-role-policy --role-name "$ROLE_NAME" \
  --policy-name revoke-older-sessions \
  --policy-document file:///tmp/banlieue-lmvm-iam/incident/revoke-sessions.json
```

Do the same for the publisher role when its session may be the one stolen. Every session issued before that moment is refused
from then on. The provider assumes the role again on its next call, and a
running publish Job on its next refresh; only stolen sessions stay dead. A
publish Job refused mid-publish fails, and the provider recreates it ten
minutes later. A stolen ServiceAccount token can still mint sessions until it
expires (ten minutes for the provider's, an hour for the publish Job's):
once that has passed, run it again with the new time, which ends any
session such a token minted in between, or rotate the cluster's
ServiceAccount signing key. Leave the policy attached: a later revocation
just moves the date.

The build role needs no revocation of its own: only the Lambda service can
assume it (`setup/build-role-trust.json`), and nothing banlieue holds is a
session of it.

## What IAM defines, and what a live run measured

From the [Service Authorization Reference for AWS Lambda](https://docs.aws.amazon.com/service-authorization/latest/reference/list_awslambda.html)
(the MicroVM actions are in Lambda's `lambda:` namespace) and the Lambda
MicroVMs developer guide's [encryption](https://docs.aws.amazon.com/lambda/latest/dg/microvms-encryption.html)
and [security](https://docs.aws.amazon.com/lambda/latest/dg/microvms-security.html) pages:

- **One resource type, the image:** `microvmImage`,
  `arn:${Partition}:lambda:${Region}:${Account}:microvm-image:${MicrovmImageName}`,
  condition key `aws:ResourceTag/${TagKey}`. Every MicroVM action
  (`RunMicrovm`, `GetMicrovm`, `SuspendMicrovm`, `ResumeMicrovm`,
  `TerminateMicrovm`, both token actions) and every image action but the
  create and the lists names it as required.
- **No resource type** (so `"Resource": "*"`): `CreateMicrovmImage`
  (condition keys `aws:RequestTag/${TagKey}`, `aws:TagKeys`),
  `ListMicrovms`, `ListMicrovmImages`, `ListManagedMicrovmImages`.
  `CreateMicrovmImage` also authorises `lambda:TagResource` when it carries
  tags, `iam:PassRole` of the build role (`iam:PassedToService` =
  `lambda.amazonaws.com`) and `lambda:PassNetworkConnector`;
  `UpdateMicrovmImage` the same pass of the role and connectors;
  `RunMicrovm` `PassNetworkConnector` and `iam:PassRole` of the execution
  role. The reference lists `PassNetworkConnector` with no resource type,
  but IAM checks it on the connector ARN (measured, below).
- **`ListManagedMicrovmImageVersions`** requires `microvmImage`: the
  managed base, whose ARN carries `aws` as its account
  (`arn:aws:lambda:<region>:aws:microvm-image:al2023-1`), so it is granted
  on `arn:PARTITION:lambda:REGION:aws:microvm-image:*`. Neither role reads
  the base image any other way.
- **`TagResource`** on an image takes `aws:RequestTag/${TagKey}`,
  `aws:ResourceTag/${TagKey}` and `aws:TagKeys`; **`UntagResource`**
  `aws:ResourceTag/${TagKey}` and `aws:TagKeys`; **`ListTags`**
  `aws:ResourceTag/${TagKey}`. There is no Lambda MicroVMs specific
  condition key.
- **KMS:** Lambda MicroVMs uses no grants. The principal that creates or
  updates an image needs `kms:DescribeKey`, `kms:GenerateDataKey` and
  `kms:Decrypt`; the one that runs a MicroVM with `kmsKeyIdentifier`,
  `kms:DescribeKey`, `kms:GenerateDataKeyWithoutPlaintext`,
  `kms:ReEncryptFrom`, `kms:ReEncryptTo` and `kms:Decrypt`; never
  `kms:Encrypt`. Every call but `DescribeKey` carries the encryption context
  `aws:lambda:MicrovmImageArn`, which the files bind to this account's
  images. The key policy must also let `lambda.amazonaws.com` use the key
  (`setup/kms-key-policy-lambda.json`).
- **Service Quotas:** `quota`,
  `arn:${Partition}:servicequotas:${Region}:${Account}:${ServiceCode}/${QuotaCode}`,
  so `arn:PARTITION:servicequotas:REGION:ACCOUNT_ID:lambda/*`.
- **`lambda:ConnectMicrovm`** (a connection to a MicroVM's endpoint through
  an interface endpoint) is valid only in a VPC endpoint policy, never in an
  identity policy, so no file names it.

**Measured on the first live run** (December 2026, `ca-central-1`, every
call as the provider or publisher role under these files):

1. **`PassNetworkConnector` is checked on the connector ARN**, despite the
   reference's empty resource column: on the version-qualified ARN the run
   names (`nc-<id>:1`), hence the `nc-<id>:*` entry. A run with no ingress
   list passes the AWS-managed `HTTP_INGRESS` and needs a grant for it; a
   run, create or update with no egress list passes the managed
   `INTERNET_EGRESS`. The provider is refused `INTERNET_EGRESS` by design
   (a launch names a site connector or fails), the publisher is granted it
   for builds.
2. **A create with tags is authorised as `TagResource` on `"*"`**, not on
   the image's ARN. The grant matches `"*"` and no Lambda ARN (`NotResource`
   `arn:PARTITION:lambda:*:*:*`; IAM refuses a wildcard service there at
   `CreatePolicy`), so it cannot be used to tag an image that exists, an
   untagged one included.
3. **The build role's trust** with `aws:SourceAccount`: yes, builds reach
   `SUCCESSFUL`.
4. **`HeadObject` of a missing context** is a 404 with `s3:ListBucket`:
   yes.
5. **`ListManagedMicrovmImageVersions` on the `aws` account ARN**: yes, as
   the provider role.
6. **KMS** with a customer managed key: yes, measured 2026-12-31 through a
   `Provider` with `kmsKeyArn`, under only these files and with the source
   binding attached. A publish, a new version, launches with and without a
   run payload, suspend, resume, prune and delete all passed, and the
   service reported the key on the image version and on each MicroVM read.

Also measured, and handled by the Job rather than IAM: a version delete
leaves the image `UPDATING` for some seconds and the service refuses
another delete or an update meanwhile; the last version of an image cannot
be deleted (the image delete takes it); and `RunMicrovm`, `SuspendMicrovm`,
`ResumeMicrovm`, `TerminateMicrovm` and `TagResource` are **not** CloudTrail
management events, so a MicroVM's lifecycle is audited through the
provider's own logs, Events and `LambdaMicrovmMachine` objects, not the
account's trail. Image create, update and delete calls are in the trail.

## Credential

As on EC2: a projected ServiceAccount token, audience `sts.amazonaws.com`,
exchanged with `AssumeRoleWithWebIdentity` for a fifteen-minute session of
the provider role, refreshed at ten minutes, held in memory only. A
`lambda-microvms` `Provider` sets no `credentialsRef`; admission refuses
one, and so does the provider.

## Configuration the provider cannot discover

AWS does not publish the Service Quotas code of the baseline-memory quota.
Give it to the provider per architecture
(`--arm64-memory-quota-code` / `--amd64-memory-quota-code`, or
`BANLIEUE_LAMBDA_MICROVMS_ARM64_MEMORY_QUOTA_CODE` /
`BANLIEUE_LAMBDA_MICROVMS_AMD64_MEMORY_QUOTA_CODE`), read once with
`aws service-quotas list-service-quotas --service-code lambda`. Without it
the `Provider` publishes no capacity (the scheduler treats it as
unbounded) and says so in `ProviderReachable`. The quota is taken to be in
GB (`--quota-unit-mib`, default 1024). For a `Provider` the operator
renders, give the codes to the operator instead
(`--lambda-microvms-arm64-memory-quota-code` /
`--lambda-microvms-amd64-memory-quota-code`, same environment variables):
it forwards them to every `lambda-microvms` provider workload it renders.

`--launches-per-second` (default 5, the account's `RunMicrovm` rate) paces
this process's launches; lower it when several `Provider`s share one
account and region.
