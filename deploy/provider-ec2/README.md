<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# EC2 provider: IAM policies, setup, bootstrap and runtime

The IAM for an `ec2` `Provider` is split by **who owns the resource**, so a
cloud team (a CCoE) that provides the roles and creates shared resources
with its own pipeline (Terraform, CloudFormation) can review, approve and
attach each part on its own:

- **Setup** (`iam/setup/`): the documents **of** what someone with
  authority over the account creates **once**: the staging bucket's policy
  and lifecycle, the VM Import service role, the cluster's OIDC provider,
  banlieue's two roles and their trust, and the `banlieue-provider` tag on
  the security groups and hand-published AMIs the provider may use, and,
  where Macs are used, the Mac Dedicated Host quota. In a
  regulated organisation this is the cloud team's work: banlieue never
  needs, and never holds, a permission to create a bucket, a role or an
  OIDC provider. The `admin-*.json` policies are only for a site where the
  banlieue administrator is allowed to do the setup themselves.
- **Bootstrap** (`iam/bootstrap/`): banlieue's grants **on** those
  resources, which exist before banlieue starts and which banlieue never
  creates: launching into the site's subnets and tagged security groups,
  writing to the staging bucket, passing the VM Import role, using the KMS
  key. A cloud team can ship this half with the resources its pipeline
  creates.
- **Runtime** (`iam/runtime/`): banlieue's grants on what it **creates and
  operates** itself: instances, volumes, network interfaces, import tasks,
  snapshots and images, Mac Dedicated Hosts where Macs are used, plus the
  source-binding deny.

Bootstrap and runtime are attached to banlieue's two roles: the
**provider** role (the `banlieue provider ec2` workload) and the
**publisher** role (the publish Job, [ADR-0162](../../docs/adr/0162-publishing-a-vmimage-into-a-cloud.md)
Decision 9, on a separate role per [ADR-0159](../../docs/adr/0159-cloud-credentials-by-workload-identity-federation.md)
Decision 3). The roles' names are the cloud team's choice
(`PROVIDER_ROLE_NAME`, `PUBLISHER_ROLE_NAME`, with a path if it uses one):
banlieue only reads their ARNs from the `Provider`
(`spec.connection.ec2.roleArn`, `spec.connection.ec2.publisher.roleArn`).
`make ec2-iam-check` (run in CI) fails when a runtime grant names a subnet,
security group, bucket, role or key, when a bootstrap grant names anything
else, and when a template names a role other than through a placeholder
([ADR-0174](../../docs/adr/0174-ec2-inframachine-and-a-first-party-aws-client.md),
amendment 2026-12-03).

`iam/incident/` holds the one policy attached only during an incident.

**Start with `iam/runtime-base.json` and `iam/bootstrap-base.json`**
([below](#the-base-policies)): the whole grant of both roles, one document
per owner, for a cloud team to review and to attach as a permissions
boundary.

The Kubernetes side, `rbac/clusterrole.yaml`, is unchanged by any of this:
the provider's ClusterRole reads `Provider`s and owns their status, realises
`EC2Machine`s (no create or delete), lists namespaces for a shared
provider's selector, emits Events, reads `VMImage`s and writes their status
rows. It grants no Secret and no Job. (A `Provider` that uses the static key
fallback, [below](#when-federation-is-not-possible-a-static-access-key),
reads its one Secret through a per-`Provider` `Role` the operator renders, not
through this ClusterRole.) The publish Job's ServiceAccount, in
`banlieue-imagebuild`, holds no Kubernetes RBAC and mounts no API server
token.

## The base policies

`iam/runtime-base.json` is every action banlieue takes at run time on what
it creates: launching, starting, stopping and terminating instances,
reading their console and NitroTPM endorsement key, turning IMDS off,
importing a disk and registering, deregistering and deleting AMIs and their
snapshots, allocating, placing on and releasing its own Mac Dedicated
Hosts, and the region's reads. `iam/bootstrap-base.json` is every action
on what the site created first: a launch's subnet (no public IP) and
banlieue-tagged security group, `iam:PassRole` of the VM Import role,
object writes to the staging bucket, and use of an EBS key through EC2.
Together they are the document to hand a cloud team for review, and they
are meant to be the **permissions boundary** of **both** of banlieue's
roles: whatever inline policy a role later carries, it can never do more
than this.

A boundary is one managed policy, so `make ec2-iam-render` writes
`boundary.json` beside the two bases whenever both are rendered: their
statements in one policy, without their `Sid`s, which grant nothing and
would put it over IAM's 6,144 characters. A site whose cloud team sets its own boundary
uses the two bases as review documents instead.

They are deliberately free of everything a cloud team owns. They grant **no**:

- bucket create, configure, policy or delete (only object writes, into the
  one staging bucket, in the one account, and no object read);
- IAM, except `iam:PassRole` of the one VM Import role the cloud team
  created, to `vmie.amazonaws.com` only (VM Import refuses an import without
  it); no role, policy, user, access key or OIDC provider action;
- STS: `AssumeRoleWithWebIdentity` needs no permission (the role's trust
  policy governs it), so the bases do not mention STS;
- secrets (Secrets Manager, SSM Parameter Store) of any kind;
- KMS key create, policy, rotation or delete (only use of a key, only
  through EC2, grants only to AWS resources);
- VPC, subnet, security group, route, gateway, Elastic IP or load balancer
  create, change or delete;
- image or snapshot sharing (`ModifyImageAttribute`,
  `ModifySnapshotAttribute`), instance profiles (refused by an explicit
  deny), public IPs, unencrypted volumes, IMDSv1, or re-enabling IMDS;
- Service Quotas increases (only the read of the EC2 quotas);
- anything outside `REGION` and `ACCOUNT_ID`.

Each mutating action is limited to resources carrying the
`banlieue-provider` tag (any value), and each create must put that tag on
what it creates. So one boundary serves every `ec2` `Provider` in the
account; the per-resource files below narrow each role to **its own**
`Provider`'s tag value and its own exact tag keys. Two roles, one boundary:
the provider role's own policies grant no publish action and the publisher
role's grant no instance action, so the boundary's union is never what
either role can do.

Every action in the bases is a call banlieue makes. `make ec2-iam-check`
fails when any action a `runtime/` file allows is missing from
`runtime-base.json`, or a `bootstrap/` file's from `bootstrap-base.json`,
since a boundary silently refuses what it lacks, and when the boundary
outgrows a managed policy's 6,144 characters.

Their placeholders are `REGION`, `ACCOUNT_ID`, `STAGING_BUCKET` and
`VMIMPORT_ROLE_NAME`. A site that publishes no AMIs sets the last two to a
name that does not exist (`none`): the statements naming them then match
nothing. Attach the boundary:

```sh
make ec2-iam-render EC2_IAM_OUT=/tmp/banlieue-ec2-iam \
  EC2_IAM_FILES="runtime-base.json bootstrap-base.json"
aws iam create-policy --policy-name banlieue-ec2-runtime-base \
  --policy-document file:///tmp/banlieue-ec2-iam/boundary.json
for r in "$PROVIDER_ROLE_NAME" "$PUBLISHER_ROLE_NAME"; do
  aws iam put-role-permissions-boundary --role-name "${r##*/}" \
    --permissions-boundary "arn:aws:iam::$ACCOUNT_ID:policy/banlieue-ec2-runtime-base"
done
```

A site that prefers one role per `Provider` with no separate publisher may
attach `boundary.json` as that role's identity policy instead: it keeps every
hardening condition (IMDSv2 with hop limit 1, encrypted volumes, no public
IP, no instance profile, tags on create), but scopes to banlieue's tag
rather than one `Provider`'s, and it gives up ADR-0159 Decision 3's split
between launching instances and publishing images.

## Files

### The provider role

Attach all of these to the provider role (`PROVIDER_ROLE_NAME`); its ARN is
`Provider.spec.connection.ec2.roleArn`. A launch needs the runtime and the
bootstrap file both: `RunInstances` is authorised on every resource it
touches, the instance and the subnet alike.

| File | Resource | Grants |
| --- | --- | --- |
| `iam/runtime/provider-ec2.json` | EC2 instances, volumes, network interfaces | `RunInstances` with every hardening rule required by a condition key (IMDSv2, hop limit 1, encrypted volumes, no public IP, no instance profile, ownership tags on the request); `CreateTags` only as part of `RunInstances`; stop, start, terminate, console output, NitroTPM EK read and IMDS disable on instances tagged as this `Provider`'s; the region's instance, zone and instance-type reads. |
| `iam/runtime/provider-ami.json` | AMIs | `RunInstances` only from an AMI the account owns **and** tagged as this `Provider`'s; `DescribeImages` in the region (a `Template` `VMImage`'s hand-published AMI). |
| `iam/runtime/provider-mac.json` | Mac Dedicated Hosts (only where Macs are used) | `AllocateHosts` of one `mac2-m2.metal` host with auto-placement and host recovery off and this `Provider`'s tags (the host is tagged only in that call); `ReleaseHosts` and `ModifyInstancePlacement` only on hosts and instances tagged as this `Provider`'s; `DescribeHosts` in the region; never `ModifyHosts`. The host count is capped by `spec.connection.ec2.maxHosts` and the AWS quota `L-B90B5B66`, not by IAM (ADR-0196). |
| `iam/runtime/source-binding.json` | every action (deny) | Refuses any request not from the site's egress or the site's VPC endpoint ([below](#source-binding-on-by-default)). On by default. |
| `iam/bootstrap/provider-network.json` | subnets, security groups | `RunInstances` into a security group tagged as this `Provider`'s, and into a subnet without a public IP. |
| `iam/bootstrap/kms.json` | KMS (optional) | Only with a customer managed EBS key: that key, only through EC2 (`kms:ViaService`), grants only for AWS resources. Attach to both roles, or to neither. |

### The publisher role

Attach these to the publisher role (`PUBLISHER_ROLE_NAME`; its ARN is
`Provider.spec.connection.ec2.publisher.roleArn`), plus
`bootstrap/kms.json` when a key is used and `runtime/source-binding.json`.
The publish Job (roadmap 24 phase D) makes these calls; a site that
publishes no AMIs (only `Template` images) does not need the publisher role
at all.

| File | Resource | Grants |
| --- | --- | --- |
| `iam/runtime/publisher-ami.json` | import tasks, snapshots, AMIs | `ImportSnapshot` with the task tagged at creation; `CreateTags` on the imported snapshot; `RegisterImage` tagged at creation from a snapshot tagged as this `Provider`'s; deregister and delete only images and snapshots tagged as this `Provider`'s; the region's import-task, snapshot and image reads. No sharing (`ModifyImageAttribute`, `ModifySnapshotAttribute`). |
| `iam/bootstrap/publisher-s3.json` | the staging bucket | Write, multipart, abort and delete objects, list in-flight uploads (to adopt one a restarted Job left). **No read.** Only when the bucket is in `ACCOUNT_ID` (`s3:ResourceAccount`). |
| `iam/bootstrap/publisher-iam.json` | the VM Import role | `iam:PassRole` on `VMIMPORT_ROLE_NAME` only, only to `vmie.amazonaws.com`. |

### Setup: resources the cloud team creates

| File | What it is |
| --- | --- |
| `iam/setup/iam-role-trust.json` | Trust policy for each of banlieue's two roles: one ServiceAccount of one cluster, by web identity. Fill it once per role. |
| `iam/setup/s3-staging-bucket-policy.json` | Bucket policy for the staging bucket: TLS only; only the publisher role may write objects; only the VM Import role may read them. |
| `iam/setup/s3-staging-bucket-lifecycle.json` | Lifecycle configuration: objects expire after one day, incomplete multipart uploads abort after one day. |
| `iam/setup/iam-vmimport-trust.json` | Trust policy of the VM Import service role: `vmie.amazonaws.com`, `sts:ExternalId` = `vmimport`. |
| `iam/setup/iam-vmimport-s3.json` | The VM Import role's S3 permissions: read the staging bucket only. |
| `iam/setup/iam-vmimport-ec2.json` | The VM Import role's EC2 permissions: `CopySnapshot` in the region and `DescribeSnapshots`, nothing else. |
| `iam/setup/iam-vmimport-kms.json` | Optional: the VM Import role's use of the customer managed key, on that key only. No `kms:ViaService` condition: VM Import refuses a role whose key grant carries one. |
| `iam/setup/kms-enclave-key-policy.json` | Only for a consumer of Nitro Enclaves ([below](#nitro-enclaves)): the key policy of a KMS key only an attested enclave can decrypt. The consumer role (`ENCLAVE_CONSUMER_ROLE_NAME`) may `kms:Decrypt` only when the request carries an attestation document whose `ImageSha384` (PCR0) is the published one; every principal, the account's administrators included, is denied `kms:Decrypt` and `kms:ReEncryptFrom` otherwise (they keep the right to change the key policy, as any key's administrators do, so who may administer the key is part of the trust). The key and the role are the consumer's, not banlieue's. |

### Setup: if the banlieue administrator does it

Least-privilege policies for a person (or pipeline) doing the setup above.
Not attached to anything banlieue runs.

| File | Resource | Grants |
| --- | --- | --- |
| `iam/setup/admin-s3.json` | the staging bucket | Create it and set its policy, lifecycle, public access block, encryption, ownership controls and tags. That bucket only. |
| `iam/setup/admin-iam.json` | OIDC provider, three roles | Register the cluster's issuer; create the provider, publisher and VM Import roles (`PROVIDER_ROLE_NAME`, `PUBLISHER_ROLE_NAME`, `VMIMPORT_ROLE_NAME`) and manage their inline policies and trust. Those three roles only; no `PassRole`, no managed-policy attach. |
| `iam/setup/admin-ec2.json` | security groups, AMIs | Add the `banlieue-provider` = `PROVIDER_TAG_VALUE` tag (and no other) to security groups and AMIs; find them in the region. |

### Mac Dedicated Hosts: setup and runtime

Only for a `Provider` that runs macOS (`osFamily: macos`). A Mac instance
runs only on a Dedicated Host, which banlieue allocates, places its
instances on and releases itself, so the host is a runtime resource like an
instance. The site's part is a quota, not a resource.

**Setup** (the account owner or the cloud team, once per region):

| What | How |
| --- | --- |
| The host quota | Raise `L-B90B5B66` ("Running Dedicated mac2-m2 Hosts", default 0) in the `Provider`'s region to at least `spec.connection.ec2.maxHosts`, through Service Quotas. It is the hard cap on how many hosts banlieue can hold, since IAM cannot count hosts. banlieue reads the quota and never requests a change. |
| The permissions boundary | Use the current `runtime-base.json` (or the rendered `boundary.json`): it carries the host actions. A boundary rendered before Mac support refuses them even when `provider-mac.json` is attached. |
| Nothing else | No subnet, security group, bucket, role or key is added, and nothing is tagged by hand: banlieue tags each host in the `AllocateHosts` call itself. `admin-iam.json` already covers attaching `provider-mac.json` (`iam:PutRolePolicy` on the provider role), so there is no new `admin-*.json`. |

**Runtime** (attach to the provider role, beside `provider-ec2.json`):

| File | Grants |
| --- | --- |
| `iam/runtime/provider-mac.json` | `AllocateHosts` of exactly one `mac2-m2.metal` host per call, auto-placement and host recovery off, tagged `banlieue-provider` = `PROVIDER_TAG_VALUE` with an owner uid, and only banlieue's own tag keys; `CreateTags` only as part of that call; `ReleaseHosts` only on hosts tagged as this `Provider`'s; `ModifyInstancePlacement` only on instances tagged as this `Provider`'s; `DescribeHosts` and `DescribeInstanceStatus` (a Mac's ready signal) in `REGION`. Placeholders: `ACCOUNT_ID`, `REGION`, `PROVIDER_TAG_VALUE`. |

Never granted: `ModifyHosts` (auto-placement and recovery stay off),
releasing or placing on a host another `Provider` or a person allocated,
and anything on a host type other than `mac2-m2.metal`. The publisher role
needs nothing for Macs.

### Incident

| File | What it is |
| --- | --- |
| `iam/incident/revoke-sessions.json` | Ends every session of a role issued before a given moment ([below](#revocation-incident-step)). |

### Test only: the sealing isolation e2e

Never attached to anything banlieue runs, and not needed to run banlieue.

| File | What it is |
| --- | --- |
| `iam/e2e/sealing-isolation-actor.json` | The inline policy of a test-only role that `make ec2-sealing-isolation-e2e` assumes (`BANLIEUE_E2E_ACTOR_ROLE_ARN`) to copy a sealed member's stopped root volume into a new NitroTPM AMI, which no banlieue role can do: `ec2:CreateSnapshot` of a volume tagged with the `Provider` and `owner-kind=EC2Machine`, `ec2:RegisterImage` from a snapshot carrying the run's `banlieue-e2e-run` tag, tags only at creation and only `Name`, `banlieue-provider` and `banlieue-e2e-run`, and `ec2:DeregisterImage`/`ec2:DeleteSnapshot` only on what carries the run tag. Give the role its own trust (`iam-role-trust.json` rendered for the test's ServiceAccount), never the provider's or the publisher's. |

### Test only: the Nitro Enclaves e2e

Never attached to anything banlieue runs, and not needed to run banlieue.

| File | What it is |
| --- | --- |
| `iam/e2e/enclave-kms-actor.json` | The inline policy of the test-only role `make ec2-enclave-e2e` assumes (`BANLIEUE_E2E_ACTOR_ROLE_ARN`): `kms:CreateKey` and `kms:TagResource` with the `banlieue-e2e-run` tag only, `kms:CreateAlias` under `alias/e2e-ec2-enclave-`, and `kms:ListAliases`. It grants nothing on an existing key: the suite creates a key per run, and that key's own policy (`setup/kms-enclave-key-policy.json` plus one statement) lets the actor encrypt, change the policy and schedule its deletion, never decrypt outside the enclave. |
| `iam/e2e/enclave-kms-consumer.json` | Only for trying the flow by hand with a key made beforehand; the e2e suite does not need it, because its key's policy names the consumer role directly. The inline policy of a test-only consumer role: `kms:Decrypt` on the one test key (`ENCLAVE_KMS_KEY_ID`), only with the published PCR0 in the attestation, nothing else. Its key carries `setup/kms-enclave-key-policy.json` rendered for this role. The enclave then decrypts and the parent, with the same credentials, is refused. |

### Nitro Enclaves

An enclave parent needs **no new grant** for banlieue's roles, so nothing
in `runtime/`, `bootstrap/` or the bases changes:

- `RunInstances` with `EnclaveOptions.Enabled` is allowed by the same
  statement as any launch in `runtime/provider-ec2.json`. EC2 has no IAM
  condition key for the enclave option, so it cannot be narrowed, nor
  forbidden, by policy; banlieue fixes it at launch from the class and never
  calls `ModifyInstanceAttribute`, which no banlieue role holds.
- The `EnclaveRunning` condition comes from `ec2:GetConsoleOutput`, already
  granted on the `Provider`'s instances for `GuestReady`.
- Nothing is created before banlieue starts, so there is no bootstrap part.

What an enclave is **for** (attestation, KMS, a broker) is the consumer's,
not banlieue's: banlieue publishes the PCRs on `VMImage.status` and never
calls KMS. A consumer that releases a secret to the enclave creates its own
key and role; `setup/kms-enclave-key-policy.json` is the key policy to start
from, with PCR0 taken from `status.enclaveMeasurements.pcr0`. During an EIF
rollout list both PCR0 values in both statements, and remove the old one
once no instance runs it. The parent has no instance profile (banlieue
refuses one), so the consumer hands its software credentials its own way.

## Placeholders

The files carry placeholders, never real values. `scripts/render-ec2-iam.sh`
fills them from the environment into a directory **outside** the
repository, and fails if a rendered file still holds a placeholder or no
longer parses:

| Placeholder | Replace with |
| --- | --- |
| `ACCOUNT_ID` | The 12-digit account the `Provider` runs in. |
| `REGION` | The `Provider`'s region, e.g. `ca-central-1`. Also inside `ec2.REGION.amazonaws.com`. |
| `PROVIDER_TAG_VALUE` | The `Provider`'s `banlieue-provider` tag value, `<namespace>.<name>` ([ADR-0158](../../docs/adr/0158-shape-of-a-cloud-provider-class.md) Decision 4), e.g. `banlieue-system.ec2-cc`. |
| `PROVIDER_ROLE_NAME`, `PUBLISHER_ROLE_NAME` | The names the cloud team gave banlieue's two roles, with the path when it uses one (`ccoe/app-provider`): the part of the role ARN after `role/`. |
| `VMIMPORT_ROLE_NAME` | The VM Import service role's name, with its path if any. |
| `STAGING_BUCKET` | The staging bucket named on the `Provider`. |
| `KMS_KEY_ID` | Only with a customer managed key: its key ID. Otherwise leave out `bootstrap/kms.json` and `setup/iam-vmimport-kms.json`. |
| `SITE_EGRESS_CIDR` | The site's public egress address(es), as CIDRs. Add entries to the list for more than one. |
| `SITE_VPCE_ID` | The site's VPC endpoint ID (`vpce-...`), when calls go through one. |
| `ISSUER_HOST_PATH` | The cluster's ServiceAccount issuer URL without `https://`, e.g. `oidc.example.com/cluster`. |
| `SERVICEACCOUNT_NAMESPACE`, `SERVICEACCOUNT_NAME` | The ServiceAccount a role trusts ([below](#credential)). Differs per role, so render `iam-role-trust.json` once per role. |
| `REVOKE_BEFORE` | ISO 8601 UTC time of revocation, e.g. `2026-11-26T12:00:00Z`. |
| `ENCLAVE_CONSUMER_ROLE_NAME` | Nitro Enclaves only: the name (with path) of the consumer's role that decrypts in the enclave. |
| `ENCLAVE_PCR0` | Nitro Enclaves only: the EIF's PCR0, 96 hex digits, from `VMImage.status.enclaveMeasurements.pcr0`. Add entries for a rollout. |
| `ENCLAVE_KMS_KEY_ID` | Nitro Enclaves e2e only: the test key's ID. |

Render the provider role's runtime policies:

```sh
export ACCOUNT_ID=111122223333 REGION=ca-central-1 \
  PROVIDER_TAG_VALUE=banlieue-system.ec2-cc \
  SITE_EGRESS_CIDR=203.0.113.0/24 SITE_VPCE_ID=vpce-0123456789abcdef0
make ec2-iam-render EC2_IAM_OUT=/tmp/banlieue-ec2-iam \
  EC2_IAM_FILES="runtime/provider-ec2.json runtime/provider-ami.json runtime/source-binding.json bootstrap/provider-network.json"
```

With no `EC2_IAM_FILES` every file is rendered, so every placeholder must
be set. `make ec2-iam-check` (run in CI) proves every template parses and
uses only the placeholders above. Validate before creating anything:

```sh
for f in /tmp/banlieue-ec2-iam/runtime/*.json /tmp/banlieue-ec2-iam/bootstrap/*.json; do
  aws accessanalyzer validate-policy --policy-type IDENTITY_POLICY \
    --policy-document "file://$f"
done
aws accessanalyzer validate-policy --policy-type RESOURCE_POLICY \
  --validate-policy-resource-type AWS::IAM::AssumeRolePolicyDocument \
  --policy-document file:///tmp/banlieue-ec2-iam/setup/iam-role-trust.json
aws accessanalyzer validate-policy --policy-type RESOURCE_POLICY \
  --validate-policy-resource-type AWS::S3::Bucket \
  --policy-document file:///tmp/banlieue-ec2-iam/setup/s3-staging-bucket-policy.json
```

The trust policy reports one `SUGGESTION`, `CONFIRM_AUDIENCE_CLAIM_TYPE`:
it asks you to confirm that the single-valued `aud` claim is matched
without a `ForAnyValue`/`ForAllValues` qualifier, which it is. AWS's own
EKS trust policy shape returns the same suggestion.

### Extra tags on the `Provider`

`Provider.spec.connection.ec2.tags` are added to every resource the
provider creates. `provider-ec2.json` allows only banlieue's own tag keys
on a launch (`aws:TagKeys`), so **append each extra tag's key** to the
`aws:TagKeys` list of the three statements that carry one
(`RunInstancesTaggedImdsV2Instance`, `RunInstancesTaggedEncryptedVolume`,
`TagOnlyAsPartOfRunInstances`), and of `publisher-ami.json`'s when the
publisher lands. Without that, every launch is refused with
`UnauthorizedOperation`.

A key starting `banlieue-` is allowed as an extra tag unless banlieue sets
it (`banlieue-owner-uid`, `banlieue-owner-kind`, `banlieue-owner-namespace`,
`banlieue-provider`, `banlieue-source-sha256`). Use that when the cloud team
bounds the role with its own tag, for example a `banlieue-purpose` key that
`aws:RequestTag/banlieue-purpose` matches in the role's conditions: configure
it in `tags` and it is on every create call. Extra tags still need their keys
in `aws:TagKeys`.

`Provider.spec.connection.ec2.tagSourceDigest` (default `false`) also sets
`banlieue-source-sha256` on the publisher's import task, snapshot and AMI.
`publisher-ami.json` allows that key. For an account whose tag policy lists
only the ownership keys and `Name`, leave it off: the digest is in the
description either way, and adoption reads the description. More details
[here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0186-ec2-extra-tags-may-use-banlieue-keys-banlieue-does-not-set.md).

## Setup, step by step

Each step names the file the cloud team needs. The commands are one way to
do it; a site's own pipeline (Terraform, CloudFormation) works the same
from the same documents.

1. **Register the cluster's issuer** (once per account). The cluster's
   ServiceAccount issuer must be public (its discovery document and JWKS
   reachable by STS), as for Azure (ADR-0159):

   ```sh
   aws iam create-open-id-connect-provider \
     --url "https://$ISSUER_HOST_PATH" --client-id-list sts.amazonaws.com
   ```

2. **The provider role**, trusting the provider's ServiceAccount, with its
   runtime and bootstrap policies (a cloud team that provides the role
   attaches the same documents its own way):

   ```sh
   aws iam create-role --role-name "${PROVIDER_ROLE_NAME##*/}" \
     --assume-role-policy-document file:///tmp/banlieue-ec2-iam/trust-provider.json
   for p in runtime/provider-ec2 runtime/provider-ami runtime/source-binding \
            bootstrap/provider-network; do
     aws iam put-role-policy --role-name "${PROVIDER_ROLE_NAME##*/}" --policy-name "${p#*/}" \
       --policy-document "file:///tmp/banlieue-ec2-iam/$p.json"
   done
   ```

   Add `bootstrap/kms.json` the same way when a customer managed key is used,
   and `runtime/provider-mac.json` only where Macs are used, after the
   host quota is raised ([Mac Dedicated Hosts](#mac-dedicated-hosts-setup-and-runtime)).

3. **Tag what the provider may use.** `RunInstances` is allowed only in a
   security group tagged `banlieue-provider` = `PROVIDER_TAG_VALUE`, and only
   from an AMI the account owns carrying the same tag. Tag each security
   group the `Provider`'s network classes name, and each hand-published AMI
   a `Template` `VMImage` names (images banlieue publishes carry the tag
   already):

   ```sh
   aws ec2 create-tags --resources sg-0123456789abcdef0 ami-0123456789abcdef0 \
     --tags "Key=banlieue-provider,Value=$PROVIDER_TAG_VALUE"
   ```

   Subnets are scoped to the account: a subnet shared from another account
   (AWS RAM) has that account's ARN, so widen the `subnet` resource of
   `RunInstancesIntoSubnetWithoutPublicIp` (`bootstrap/provider-network.json`)
   to its owner when you use one. Keep
   auto-assign public IP off on the subnets.

4. **Only to publish AMIs** (roadmap 24 phase D): the staging bucket, the VM
   Import role and the publisher role.

   ```sh
   aws s3api create-bucket --bucket "$STAGING_BUCKET" \
     --create-bucket-configuration "LocationConstraint=$REGION"
   aws s3api put-public-access-block --bucket "$STAGING_BUCKET" \
     --public-access-block-configuration \
     BlockPublicAcls=true,IgnorePublicAcls=true,BlockPublicPolicy=true,RestrictPublicBuckets=true
   aws s3api put-bucket-ownership-controls --bucket "$STAGING_BUCKET" \
     --ownership-controls 'Rules=[{ObjectOwnership=BucketOwnerEnforced}]'
   aws s3api put-bucket-lifecycle-configuration --bucket "$STAGING_BUCKET" \
     --lifecycle-configuration file:///tmp/banlieue-ec2-iam/setup/s3-staging-bucket-lifecycle.json

   aws iam create-role --role-name "${VMIMPORT_ROLE_NAME##*/}" \
     --assume-role-policy-document file:///tmp/banlieue-ec2-iam/setup/iam-vmimport-trust.json
   for p in s3 ec2; do
     aws iam put-role-policy --role-name "${VMIMPORT_ROLE_NAME##*/}" --policy-name "$p" \
       --policy-document "file:///tmp/banlieue-ec2-iam/setup/iam-vmimport-$p.json"
   done

   aws iam create-role --role-name "${PUBLISHER_ROLE_NAME##*/}" \
     --assume-role-policy-document file:///tmp/banlieue-ec2-iam/trust-publisher.json
   for p in runtime/publisher-ami runtime/source-binding \
            bootstrap/publisher-s3 bootstrap/publisher-iam; do
     aws iam put-role-policy --role-name "${PUBLISHER_ROLE_NAME##*/}" --policy-name "${p#*/}" \
       --policy-document "file:///tmp/banlieue-ec2-iam/$p.json"
   done

   # Last: the bucket policy names both roles, which must exist first.
   aws s3api put-bucket-policy --bucket "$STAGING_BUCKET" \
     --policy file:///tmp/banlieue-ec2-iam/setup/s3-staging-bucket-policy.json
   ```

   With a customer managed key, also `iam-vmimport-kms.json` on the VM
   Import role, `bootstrap/kms.json` on the publisher role, and the key's own policy
   must allow both roles. `iam-vmimport-kms.json` names the key and carries
   no `kms:ViaService` condition: found live, VM Import's role check refuses
   `ImportSnapshot` ("does not exist or does not have sufficient
   permissions") when the role's key grant is conditioned on it. The role
   stays assumable only by VM Import, with the external ID. The VM Import role is narrower than AWS's
   sample `vmimport` role: banlieue uses `ImportSnapshot` and registers the
   image itself, so the role needs no `RegisterImage`, no
   `ModifySnapshotAttribute` and no `ec2:Describe*` beyond snapshots. Found
   live, one grant at a time: with S3 read only, `ImportSnapshot` refuses
   the role ("does not exist or does not have sufficient permissions");
   `ec2:CopySnapshot` is what that check wants (VM Import writes the final
   encrypted snapshot by copying), and the import then fails without
   `ec2:DescribeSnapshots`. With both it completes. The account's default
   EBS key needs no KMS grant on the role.

`trust-provider.json` and `trust-publisher.json` above are
`iam-role-trust.json` rendered with each role's ServiceAccount. `create-role`
takes the name without its path (pass `--path` for one); `put-role-policy`
and the commands above take the bare name. Each policy also fits a customer managed policy (6,144
characters) if you prefer `create-policy` and `attach-role-policy`; a
role's inline policies together may not exceed 10,240 characters, and the
provider role's come to under half of that.

## Credential

When it federates, the provider's only cloud credential is a projected ServiceAccount token,
audience `sts.amazonaws.com`, `expirationSeconds: 600` (Kubernetes' floor;
the kubelet refreshes it at 80 %), re-read on every exchange. The provider
exchanges it with `AssumeRoleWithWebIdentity` for a session of
`DurationSeconds=900` (STS's floor) as the role in
`Provider.spec.connection.ec2`, and refreshes the session at ten minutes.
Token and session live in memory only: never logged, never written to a
file, an environment variable or a Kubernetes object. An `ec2` `Provider`
sets no `credentialsRef` when it federates, and no Secret is read. The
static access key fallback, for a cluster where federation is unworkable, is a
separate mode chosen by the `Provider` alone, described
[below](#when-federation-is-not-possible-a-static-access-key); the binary has no
flag or environment variable that turns it on. The publish Job never reads a Secret: with web identity it has its own projected token,
exchanged for the publisher role; with a static key (ADR-0192) it has a
short-lived session the provider minted for it, and never the key. Run by hand,
`banlieue provider ec2 image-publish` either assumes `--role-arn` with the
token `AWS_WEB_IDENTITY_TOKEN_FILE` names, or, without `--role-arn`, uses the
operator's own session from the environment as it is.
`AssumeRoleWithWebIdentity` needs no permission on the role: only its
trust policy governs it.

The operator renders that token for every `ec2` `Provider` it serves, and
`banlieue bootstrap provider ec2` does the same for a static install: a
projected volume mounted read-only at `/var/run/secrets/aws/tokens`, so the
file is `/var/run/secrets/aws/tokens/aws-identity-token`, named to the
provider by `AWS_WEB_IDENTITY_TOKEN_FILE` (the file `banlieue provider ec2`
reads by default).

The role's `MaxSessionDuration` can stay at its default (one hour): the
provider asks for 900 seconds, and a session is never longer than asked.

The provider role trusts the provider pod's ServiceAccount:

```text
system:serviceaccount:<provider namespace>:banlieue-provider-<providerClassRef.name>-<provider name>
```

for example `system:serviceaccount:banlieue-system:banlieue-provider-ec2-ec2-cc`
for a `Provider` named `ec2-cc` of class `ec2` in `banlieue-system`. The name
is cut to 63 characters with a hash suffix when longer; read it from the
cluster (`kubectl -n <ns> get sa -l banlieue.io/provider=<name>`) rather
than deriving it by hand. A class with `workloadNamespace` set puts the
ServiceAccount there instead. A statically installed provider runs as
`banlieue-provider-<class>` in the install namespace.

The publisher role trusts the publish Job's ServiceAccount in the
imagebuild namespace (`banlieue-imagebuild`); with a static access key it
trusts the key's IAM user instead (below).

## When federation is not possible: a static access key

Federation (above) is the way to run this provider. Where it cannot work (no
public ServiceAccount issuer, and an organisation that issues IAM access keys
instead of allowing an OIDC provider or a trusting role), a `Provider` may use
a static access key instead (more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0185-ec2-static-access-key-fallback-where-federation-is-unworkable.md)).

- **Provider shape.** Set `spec.connection.credentialsRef` to a Secret in the
  `Provider`'s namespace. Three modes, picked by `credentialsRef` and
  `spec.connection.ec2.roleArn`:

  | Mode | `credentialsRef` | `roleArn` | What happens |
  | --- | --- | --- | --- |
  | Web identity | unset | required | The projected token is exchanged for a session of the role |
  | Key signs directly | set | unset | The key's identity signs requests; no STS call |
  | Key assumes a role | set | set | The key calls `sts:AssumeRole` on `roleArn`; the session signs requests |

  Neither set is refused at admission
  (`deploy/admission/provider-connection.yaml`) and is `ConnectionInvalid`.
  `publisher` is refused with `credentialsRef` and no `roleArn`.
- **Assuming a role.** With `credentialsRef` and `roleArn`, these optional
  `spec.connection.ec2` fields apply, and are refused otherwise:
  `roleSessionName` (default `<namespace>.<name>` of the Provider; CloudTrail
  records it), `externalId` (only if the role's trust policy has an
  `sts:ExternalId` condition, and it must match; omit it otherwise),
  `sessionDurationSeconds` (900 to 43200, default 900; the role's maximum
  session duration applies too) and `stsEndpoint` (the region's STS name or a
  VPC endpoint of it, pinned at admission). The role's trust policy must name
  the key's IAM user as `Principal` for `sts:AssumeRole`.

  ```yaml
  connection:
    credentialsRef:
      name: ec2-access-key
    ec2:
      region: ca-central-1
      roleArn: arn:aws:iam::111122223333:role/banlieue-provider
      roleSessionName: banlieue-ec2-cc
      externalId: banlieue-project-token
      sessionDurationSeconds: 900
  ```
- **Secret keys.** `accessKeyId` and `secretAccessKey`, and an optional
  `sessionToken` for a key issued as a session. Without `roleArn` the key
  signs requests directly: no STS call.
- **Create it without leaving the key behind.** Read each value with
  `read -s` and pass it through process substitution, so it is never in a
  file, in shell history or on a command line:

  ```sh
  read -rs -p 'access key ID: ' AWS_KEY_ID; echo
  read -rs -p 'secret access key: ' AWS_KEY_SECRET; echo
  kubectl -n banlieue-system create secret generic ec2-access-key \
    --from-file=accessKeyId=<(printf '%s' "$AWS_KEY_ID") \
    --from-file=secretAccessKey=<(printf '%s' "$AWS_KEY_SECRET")
  unset AWS_KEY_ID AWS_KEY_SECRET
  ```

  Never commit it or put it in a GitOps repository; an external secrets
  operator may create it instead. Enable etcd encryption at rest.
- **Policy.** Without `roleArn` the key is the identity the cloud team issued,
  and banlieue cannot narrow it. Its policy is the runtime policy in
  `iam/runtime/` (and the bootstrap files for the site's resources), nothing
  more. The permissions boundary and source binding apply only if the cloud
  team attaches them to that identity. With `roleArn`, the runtime policy,
  boundary and source binding go on the role, and the key's user needs only
  `sts:AssumeRole` on it.
- **Rotation.** The provider re-reads the Secret whenever it builds a client:
  write the new key into the same Secret, no restart. A bad or revoked key is
  `Unauthorized` with the AWS error code and no key material; so is an
  `AssumeRole` AWS refuses (a trust policy that does not name the key's user,
  an `externalId` that does not match). A session name or `externalId` that
  breaks STS's rules is `ConnectionInvalid`. Revocation is deactivating the key
  in IAM; the key has no expiry, and an assumed-role session lasts until it
  ends (900 s by default).
- **RBAC.** The operator renders a `Role` that reads only that one Secret
  (`resourceNames`), so the `ec2` `ProviderClass` must not be
  `deployment: External`. Setting `credentialsRef` needs `get` on the Secret
  (`deploy/admission/provider-credentialsref-authorization.yaml`).
- **Publishing** (more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0192-ec2-image-publish-under-a-static-access-key.md)).
  A `Url` `VMImage` publishes when the `Provider` sets `credentialsRef`,
  `roleArn` and `publisher`. For each publish or delete Job the provider calls
  `sts:AssumeRole` on `publisher.roleArn` with the key and an inline session
  policy (the staging bucket, VM Import, image registration, tagging, the
  `PassRole` of the VM Import role, KMS grants when `kmsKeyId` is set), for
  `publisher.sessionDurationSeconds` (default 3600), and puts the session in
  the Job's environment. The publisher role's trust policy names the key's IAM
  user (and its `ExternalId` when set), not the Job's ServiceAccount, and its
  maximum session duration must cover `sessionDurationSeconds`. A session in a
  Job spec is readable by whoever can read Jobs or Pods in the imagebuild
  namespace until it expires. With a key and no `roleArn`, `publisher` is
  refused.
- **Limits.** The endpoint pins apply unchanged, so a signed request goes only
  to AWS.

## Source binding (on by default)

`source-binding.json` is one `Deny` of every action whose conditions are
ANDed, so a request is refused only when **all three** hold:

1. `NotIpAddress aws:SourceIp SITE_EGRESS_CIDR`: the caller's address is
   not the site's egress. `aws:SourceIp` is absent on a request made
   through a VPC endpoint, and a negated operator over an absent key
   evaluates to true, so this condition alone would refuse every VPC
   endpoint request.
2. `StringNotEqualsIfExists aws:SourceVpce SITE_VPCE_ID`: the request did
   not come through the site's VPC endpoint. On an internet request the key
   is absent and `IfExists` makes this true, leaving condition 1 to decide.
3. `Bool aws:ViaAWSService false`: the request was made by the principal
   itself, not by an AWS service on its behalf (a forward access session,
   e.g. EC2 calling KMS for an encrypted volume during `RunInstances`).
   AWS preserves the original source IP on such calls, but not the source
   VPC endpoint, and documents that a `aws:SourceVpce` condition must exempt
   them with `aws:ViaAWSService`.

So a call from the site's egress passes (1 is false), a call through the
site's endpoint passes (2 is false), and everything else, including a
copied session used from anywhere else, is denied, since an explicit deny
overrides every allow.

References: [AWS: Denies access to AWS based on the source IP](https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_policies_examples_aws_deny-ip.html),
and `aws:SourceIp`, `aws:SourceVpce` and `aws:ViaAWSService` in
[AWS global condition context keys](https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_policies_condition-keys.html)
("If the request comes from a host that uses an Amazon VPC endpoint, then
the `aws:SourceIp` key is not available").

Variants, by deletion:

- **Egress addresses only** (no VPC endpoint): delete the
  `StringNotEqualsIfExists` block. Every endpoint request is then refused,
  which is right when the site uses none.
- **VPC endpoint only**: delete the `NotIpAddress` block. Every internet
  request is then refused. Every AWS service a role calls (EC2, and S3 for
  the publisher) must then be reached through an endpoint in that VPC; list
  each endpoint's ID in the `aws:SourceVpce` array.

The binding governs what a session may do; it does not govern
`AssumeRoleWithWebIdentity` itself, which only the trust policy does.

**Removing it** is a deliberate act: a site that cannot name its egress
(dynamic addresses, a shared NAT it does not control) does not attach
`source-binding.json` to either role, and records why, with the date, in
its own change record. A copied session is then usable from anywhere for up
to fifteen minutes; ADR-0174 Decision 6 states that bound.

## Revocation (incident step)

An STS session cannot be revoked on its own. To end every session of a role
issued before now, set `REVOKE_BEFORE` to the current UTC time and attach
`iam/incident/revoke-sessions.json` to the role, as the console's "Revoke
active sessions" does:

```sh
REVOKE_BEFORE="$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  scripts/render-ec2-iam.sh /tmp/banlieue-ec2-iam incident/revoke-sessions.json
aws iam put-role-policy --role-name banlieue-provider \
  --policy-name revoke-older-sessions \
  --policy-document file:///tmp/banlieue-ec2-iam/incident/revoke-sessions.json
```

Every session issued before that moment is refused from then on. The
provider simply assumes the role again on its next call; only stolen
sessions stay dead. A stolen ServiceAccount token can still mint sessions
until it expires (at most ten minutes): ten minutes after the first step,
run it again with the new time, which ends any session such a token minted
in between (the provider re-assumes once more), or rotate the cluster's
ServiceAccount signing key. Leave the policy attached: a later revocation
just moves the date.

## What these policies do not grant

- **Nothing the code does not call.** Each runtime grant is a call
  `banlieue-aws` makes today. `ec2:DescribeVolumes` and the tag-scoped
  `ec2:DeleteVolume` serve the leftover-volume check after terminate, and
  `servicequotas:GetServiceQuota` (EC2 quotas only) the vCPU headroom the
  `Provider` publishes as capacity (roadmap 24 phase C). `tag:GetResources`
  is not granted: the orphan sweep lists instances with `DescribeInstances`
  and a tag filter. The change that adds a call adds its grant in the same
  commit.
- **No instance profile.** No `iam:PassRole` for the provider role, and an
  explicit deny on `RunInstances` naming any instance profile. A later ADR
  may add one, explicitly.
- **No public IP.** `RunInstances` on a network interface or subnet is
  allowed only when `ec2:AssociatePublicIpAddress` is false. The provider
  always sends `AssociatePublicIpAddress=false`; keep auto-assign public IP
  off on the subnets too, since a request that omits the parameter is not
  refused by the policy.
- **No IMDSv1.** `RunInstances` requires `HttpTokens=required` and a hop
  limit of 1; the provider turns IMDS off after `GuestReady`, except on a Mac,
  whose startup agent needs it on every boot.
- **IMDS can only be turned off, never back on.** `ModifyInstanceMetadataOptions`
  is allowed only when the request sets `HttpEndpoint=disabled` and changes
  nothing else. The condition is on `ec2:Attribute/HttpEndpoint`, the value in
  the request: `ec2:MetadataHttpEndpoint` carries the instance's *current*
  setting, so a rule on it would allow re-enabling a disabled endpoint and
  refuse the disable. Each other option the call can change is refused by a
  `Null` condition: `ec2:Attribute` is single-valued (EC2 authorizes the call
  one attribute at a time), so without them a rider on the disable request
  goes through. Verified live: enable
  refused with IMDS on and off; a disable carrying `HttpTokens=optional`, a
  hop limit or instance tags refused; a plain disable allowed.
- **No unencrypted volume.** Every volume of a launch must be encrypted.
- **No tags outside a launch.** The provider role may tag an instance, a
  volume or a network interface only as part of the `RunInstances` that
  creates it (`ec2:CreateAction`), never afterwards.
- **No S3 read for the publisher**, and no S3 at all for the provider role.
- **No image or snapshot write for the provider role**, and no instance
  operation for the publisher role.
- **No image or snapshot sharing.** No `ModifyImageAttribute` or
  `ModifySnapshotAttribute`.
- **Nothing outside `REGION`** for the describe reads; every other grant
  names `REGION` in its resource ARN.
- **No KMS** unless a customer managed key is used, and then only through
  EC2 (`kms:ViaService`), on that key, with grants only for AWS resources
  (`kms:GrantIsForAWSResource`).
- **No create of anything outside a launch or a publish.** No bucket, role,
  OIDC provider, security group or subnet: those are setup, never runtime.

## Verification status

The shape of the runtime and publisher policies (one statement per
`RunInstances` resource type, tags required on the request, IMDSv2 and hop
limit, encrypted volumes, no public IP, tagged images and security groups)
was tested in a real account during the roadmap 24 investigation: Access Analyzer
clean, 60 of 60 simulated cases, and a live run of the trial's equivalent
policy that allowed every intended call and refused IMDSv1, a hop limit of
2, an untagged launch and a public IP. The IMDS-disable condition was
verified live on its own.

**Run live as shipped on 2026-11-30**, in a real account, with the files
rendered by `scripts/render-ec2-iam.sh`: the OIDC provider for the cluster's
public ServiceAccount issuer; `runtime-base.json` as a managed policy
attached as the permissions boundary of both roles; `banlieue-provider` and
`banlieue-publisher` with their runtime inline policies and
`source-binding.json` (the egress-only variant); the staging bucket; the VM
Import role. Access Analyzer reported no finding on any identity policy, the
bucket policy or the VM Import trust, and only the expected
`CONFIRM_AUDIENCE_CLAIM_TYPE` suggestion on the two role trusts. Under them:

- the operator-rendered `ec2` `Provider` became Ready on its first
  reconcile through web identity (zones, instance-type offerings, vCPU
  headroom from `servicequotas:GetServiceQuota`, TPM classes);
- `make ec2-e2e` launched a hardened instance whose launch tags, the
  network interface's included, passed the policy: the `CreateTags` grant on
  `network-interface`, which the trial never exercised, is verified; IMDS was
  disabled, the instance stopped, started and terminated, and nothing was
  left in the account; `make ec2-orphan-e2e` passed too;
- the publish Job, as `banlieue-publisher`, staged a disk through a
  multipart upload with no S3 read (its object-size probe was refused by the
  no-read policy and handled as designed), and an import with the VM Import
  role holding exactly `iam-vmimport-s3.json` and `iam-vmimport-ec2.json`
  completed. With `iam-vmimport-s3.json` alone, VM Import refuses the role.

**A customer managed key, run live 2026-12-02**: a symmetric key whose
key policy defers to IAM, `kms.json` on both roles and
`iam-vmimport-kms.json` on the VM Import role, all Access Analyzer clean,
with `connection.ec2.kmsKeyId` and `connection.ec2.publisher.kmsKeyId` set
to the key's ARN. `make ec2-e2e` passed with every volume encrypted with that
key (the test checks each volume's `KmsKeyId`), and the publish Job imported and registered an image whose root snapshot is
encrypted with that key. That run found that VM Import refuses the role when
`iam-vmimport-kms.json` carries a `kms:ViaService` condition; the shipped file
has none and names only the key.

**The NetworkPolicies, run live 2026-12-02** on a cluster whose CNI
enforces them (kube-router with its firewall on):
`deploy/network-policies/provider-ec2.yaml` in the provider's namespace and
`ec2-publish.yaml` in the build namespace. The `Provider` stayed Ready and
`make ec2-e2e` passed under the first; a `VMImage` published under the
second (the provider's automatic retry after the import failure above), and
its delete Job removed the AMI and the snapshot.

**The bootstrap and runtime split, run live 2026-12-03**: the provider
role's `provider-ec2` policy replaced by the trimmed `runtime/provider-ec2.json`
plus a new `provider-network` policy from `bootstrap/provider-network.json`,
and the boundary replaced by the rendered `boundary.json`, all Access
Analyzer clean. `make ec2-e2e` passed (148 s): a launch is authorised
across the two files. The publisher role's documents only moved directory;
their content is unchanged.

The pool and sealed-pool e2e suites passed under the same files on
2026-11-30, so all four suites of `make ec2-e2e-all` have passed live.

**Mac Dedicated Hosts: not yet run live.** `provider-mac.json` and the
host statements in `runtime-base.json` pass `make ec2-iam-check` and match
the calls the `banlieue-aws` client makes against its fake, but no host has
been allocated under them. The quota has been raised in a real account and
nothing else. Running them live, from a boundary that carries them, is the
first step of the Mac phase 0 run (roadmap 28).
