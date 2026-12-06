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
  operates**: MicroVMs, and MicroVM images and their versions.

Bootstrap and runtime are attached to banlieue's two roles: the
**provider** role (`banlieue provider lambda-microvms`, its ARN is
`Provider.spec.connection.lambdaMicrovms.roleArn`) and the **publisher**
role (the publish Job, roadmap 25 phase E, `...lambdaMicrovms.publisher.roleArn`),
separate per ADR-0159 Decision 3. Their names are the cloud team's choice.

The Kubernetes side, `rbac/clusterrole.yaml`, reads `Provider`s and owns
their status, reads `VMClass`es by name (to refuse a size mapping whose
class does not fit), realises `LambdaMicrovmMachine`s (no create or
delete), lists namespaces for a shared provider's selector and emits
Events. It grants no Secret, no Job and no `VMImage` access yet (publishing
is phase E).

## What is different from EC2

- **A MicroVM cannot be tagged and has no ARN.** Every MicroVM action
  (`RunMicrovm`, `GetMicrovm`, `SuspendMicrovm`, `ResumeMicrovm`,
  `TerminateMicrovm`) is authorised against the **image** ARN, so the
  provider role may act only on MicroVMs of images tagged
  `banlieue-provider` = its own `Provider` (`aws:ResourceTag`). A
  hand-published image a `Template` `VMImage` names must carry that tag
  (`setup/admin-tag-images.json`), as a hand-published AMI must on EC2.
- **No token, ever.** No role banlieue runs may call
  `lambda:CreateMicrovmAuthToken` or `lambda:CreateMicrovmShellAuthToken`:
  every runtime file and the base deny both explicitly (ADR-0168 Decision 3,
  ADR-0169 Decision 7). A broker that reaches a MicroVM's endpoint mints its
  own tokens under its own identity.
- **No zones, no subnets, no security groups.** Egress goes through VPC
  egress network connectors the site creates; the provider may pass only
  the ones its network classes map (`bootstrap/provider-network.json`).

## The base policies

`iam/runtime-base.json` and `iam/bootstrap-base.json` are the whole grant
of both roles, one document per owner, meant to be the **permissions
boundary** of both, as on EC2 (concatenate their statements into one
managed policy). Each mutating action needs the `banlieue-provider` tag
(any value) on the image it acts on, or on the request that creates one;
the per-role files narrow it to **its own** `Provider`'s value. The
runtime base explicitly denies both MicroVM token actions, so no inline
policy a role later gains can grant them. They grant no IAM beyond
`iam:PassRole` of the execution and build roles to `lambda.amazonaws.com`,
no STS (`AssumeRoleWithWebIdentity` needs none), no network connector
create, change or delete, no bucket management, no KMS key management and
no Service Quotas increase.

## Files

### The provider role

| File | Grants |
| --- | --- |
| `iam/runtime/provider-microvms.json` | Run, get, suspend, resume and terminate MicroVMs of images tagged as this `Provider`'s; `ListTags` and `GetMicrovmImageVersion` on images (to find its own images by tag for the orphan sweep, and to size every live MicroVM for the capacity count); `ListMicrovms`, `ListMicrovmImages`, `ListManagedMicrovmImageVersions` (no resource); `servicequotas:GetServiceQuota` on Lambda's quotas. Denies both token actions. |
| `iam/bootstrap/provider-network.json` | `lambda:PassNetworkConnector` on the mapped VPC egress connectors only. One `Resource` entry per connector a network class maps. |
| `iam/bootstrap/provider-iam.json` | Only when `executionRoleArn` is set: `iam:PassRole` of that role, to `lambda.amazonaws.com` only. Leave it out otherwise: a MicroVM then has no AWS credentials at all. |
| `iam/bootstrap/kms.json` | Only with `kmsKeyArn`: that key, through Lambda only (`kms:ViaService`). |

### The publisher role (roadmap 25 phase E)

| File | Grants |
| --- | --- |
| `iam/runtime/publisher-images.json` | `CreateMicrovmImage` (and `TagResource`) only with this `Provider`'s tags on the request and only banlieue's tag keys; update, delete, and read images, versions and builds tagged as this `Provider`'s; read the managed base image; the lists. Denies both token actions. |
| `iam/bootstrap/publisher-s3.json` | Read and write objects in the staging bucket in this account; list in-flight uploads. |
| `iam/bootstrap/publisher-iam.json` | `iam:PassRole` of the build role, to `lambda.amazonaws.com` only. |
| `iam/bootstrap/kms.json` | As for the provider, with a customer-managed key. |

### Setup: what the cloud team creates

| File | What it is |
| --- | --- |
| `iam/setup/iam-role-trust.json` | Trust policy of each of banlieue's two roles: one ServiceAccount of one cluster, by web identity. Render once per role. |
| `iam/setup/build-role-trust.json` | Trust policy of the build role: `lambda.amazonaws.com`, from this account only (`aws:SourceAccount`). |
| `iam/setup/build-role-policy.json` | The build role's permissions: read the staging bucket, write its own build logs under `/aws/lambda-microvms/`. Nothing else. |
| `iam/setup/execution-role-trust.json` | Optional: trust policy of the execution role passed to MicroVMs. Its permissions are the workload's, not banlieue's. |
| `iam/setup/admin-tag-images.json` | For a person tagging a hand-published image for a `Template` `VMImage`: add `banlieue-provider` = `PROVIDER_TAG_VALUE`, and no other tag. |

## Placeholders

The files carry placeholders, never real values, in the EC2 templates'
style:

| Placeholder | Replace with |
| --- | --- |
| `ACCOUNT_ID` | The 12-digit account the `Provider` runs in (the docs use `111122223333`). |
| `REGION` | The `Provider`'s region, e.g. `ca-central-1`. Also inside `lambda.REGION.amazonaws.com`. |
| `PROVIDER_TAG_VALUE` | The `Provider`'s `banlieue-provider` tag value, `<namespace>.<name>`, e.g. `banlieue-system.lmvm-cc`. |
| `NETWORK_CONNECTOR_ID` | Each mapped VPC egress connector's ID (one `Resource` entry each). |
| `EXECUTION_ROLE_NAME` | The execution role's name, with its path if any (only when one is set). |
| `BUILD_ROLE_NAME` | The build role's name, with its path if any. |
| `STAGING_BUCKET` | The publisher's staging bucket. |
| `KMS_KEY_ID` | Only with a customer-managed key: its key ID. |
| `ISSUER_HOST_PATH` | The cluster's ServiceAccount issuer URL without `https://`. |
| `SERVICEACCOUNT_NAMESPACE`, `SERVICEACCOUNT_NAME` | The ServiceAccount a role trusts. |

`scripts/render-ec2-iam.sh` and `make ec2-iam-check` cover
`deploy/provider-ec2/iam/` only; until they are generalised, render these
by hand (`sed`) into a directory **outside** the repository, and validate
each with `aws accessanalyzer validate-policy` before creating anything.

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
GB (`--quota-unit-mib`, default 1024).

`--launches-per-second` (default 5, the account's `RunMicrovm` rate) paces
this process's launches; lower it when several `Provider`s share one
account and region.
