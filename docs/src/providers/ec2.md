<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# Amazon EC2 Provider

!!! info "Status: first-class from the release after 0.7.4, verified live"
    The `ec2` provider class (roadmap 24) is first-class from the release
    after 0.7.4: from then on its API is stable within `v1alpha1`, so a
    field is deprecated before it is removed (more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0186-provider-class-graduation-criteria.md)).
    What has run against a real account, in the production topology (an
    operator-rendered `Provider` and an in-cluster publish Job, each on its
    own ServiceAccount under the shipped roles, policies and permissions
    boundary):

    - the `Provider` becoming Ready through web identity, with its zones,
      instance-type offerings, vCPU headroom and TPM classes (2026-11-30);
    - publishing a `Url` `VMImage` as an AMI in-cluster (see
      [Publishing an AMI](#7-publishing-an-ami-from-a-url-source)),
      including a `TpmSupport=v2.0` AMI for a `firstBootSealing` image
      (2026-11-30);
    - the instance lifecycle through `banlieue provider ec2` and
      `banlieue-controller` (`make ec2-e2e`: create, user data, `GuestReady`,
      private address, IMDS off, stop, start, delete with nothing left), and
      a provider restarted right after its first launch, which finished the
      create with the same instance and no duplicate (2026-11-30);
    - recovery (`make ec2-orphan-e2e`, v0.7.9): an instance whose ID the
      provider never recorded was adopted by its tag after a restart, and the
      [orphan sweep](#delete) terminated an instance whose machine was gone,
      after its grace period, and left a live machine alone (2027-01-01);
    - warm pools (`make ec2-pool-e2e`: two members across two zones, claim,
      refill, release) and sealed pools on NitroTPM
      (`make ec2-sealed-pool-e2e`: a distinct EK per member) (2026-11-30);
    - the sealing isolation test (a sealed member's volume, copied into an
      instance with another NitroTPM, does not unlock: section 8), a
      customer managed KMS key on every volume and on the imported snapshot
      (section 5), and both NetworkPolicies on a cluster that enforces them
      (2026-12-02).

    banlieue publishes EC2 images pre-laid only (`spec.prelay` is required,
    section 7). Before that change, 2 of about 20 first boots of
    banlieue-published Kairos AMIs failed in the guest on an upstream udev
    race in Kairos's first-boot layout step (kairos-io/kairos#6239,
    mudler/yip#364; not released in Kairos v4.8.0). A pre-laid image never
    runs that step: since the change all four suites passed again and 20 of
    20 first boots reached `GuestReady`, faster than before (pool warm-up 50
    to 110 s, refill 35 to 80 s).

    **Known limitations:**

    - Graviton (`arm64`): `make ec2-e2e` and `make ec2-sealed-pool-e2e`
      passed on `t4g.small` with `arm64` images (2026-12-03), run by hand
      with the cluster's own steps rather than by an operator-rendered
      `Provider` and publish Job; the in-cluster run waits for a release
      that ships the `aarch64` guest bundle. It is off the default path: a
      site maps a Graviton instance type and publishes an `arm64` image.
    - The zone retry on `InsufficientInstanceCapacity` is verified against
      banlieue's EC2 fake only: EC2 cannot be made to refuse capacity on
      demand.
    - [Nitro Enclaves](#10-nitro-enclaves) ran live through a `Provider` on
      `amd64` only (2026-12-28, v0.7.8, single machines and pools, Hadron
      and Debian 13; 2027-01-01, v0.7.9, Hadron: an enclave that stops, in a
      machine and in a pool, and a provider restart). Graviton parents were
      measured by hand only. After a power off and on, the enclave runs but
      v0.7.9 does not report it
      ([section 10](#what-the-machine-reports)).
    - [macOS on EC2 Mac instances](#11-macos-on-ec2-mac-instances) is an
      **alpha** capability, outside the promise above: it ran live by hand
      only (2026-12-28 and 29), and its end-to-end suite has not run.

    Not supported: public or Elastic IPs, Spot, Auto Scaling groups, instance
    profiles, data disks, a second network interface, `installMode: Deferred`
    and `trustedBoot`. Current state:
    [`ROADMAPS.md`](https://github.com/firestoned/banlieue/blob/main/ROADMAPS.md),
    row 24.

The `ec2` class runs a `VirtualMachine` as an Amazon EC2 instance. As with
[Azure](azure.md), **there is no credential to store**: the provider
authenticates with its own projected Kubernetes ServiceAccount token, which
STS exchanges for a fifteen-minute role session by
`AssumeRoleWithWebIdentity`
(more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0159-cloud-credentials-by-workload-identity-federation.md)).
In that default mode there is no access key and no `Secret` read. A cluster
whose ServiceAccount issuer is not public cannot federate yet; an assertion
signed by OpenBao (more details
[here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0176-openbao-signs-the-federation-assertion-for-clusters-without-a-public-issuer.md))
is the intended answer, built for Azure only so far. Until then such a cluster
can use a static access key instead, optionally assuming a role, as a fallback: see
[When federation is not possible](#when-federation-is-not-possible).

This page is the operator's guide. The IAM reference (every policy file,
the placeholders, the source binding and the incident step) is
[`deploy/provider-ec2/README.md`](https://github.com/firestoned/banlieue/blob/main/deploy/provider-ec2/README.md):
this page links to it rather than repeating it.

## How EC2 maps onto banlieue

| banlieue | EC2 |
| --- | --- |
| `Provider` | One account and one region; the role it assumes names the account |
| Failure domain | An availability zone of the region that offers at least one mapped instance type, named `<provider>-<zone name>` (for example `ec2-cc-ca-central-1a`). Zone **names** are mapped per account, so the provider also publishes each zone's ID (`cac1-az1`) to compare two accounts |
| `VMClass` | An instance type (`m7i.large`, `m8g.large`), mapped explicitly per `Provider` in `capabilities.instanceSizes`. Its architecture must match the image's (`amd64`, `arm64`) |
| Storage class | An EBS volume type and, optionally, its IOPS and throughput: `target: {volumeType: gp3}` |
| Network class | A subnet ID and the security group IDs, per zone: `perZone[].target: {subnetId, securityGroupIds}` |
| `VMImage` | A hand-published AMI by ID (`kind: Template`), or an AMI banlieue publishes from a `Url` source through VM Import |
| `spec.userData` | Instance user data, at most 16,384 bytes |
| `tpmEnabled` | NitroTPM 2.0: an AMI registered with `BootMode=uefi` and `TpmSupport=v2.0`, on an instance type that supports it (more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0167-nitrotpm-and-the-ek-public-key.md)) |
| `nitroEnclave` | `EnclaveOptions.Enabled` at launch, on an instance type that supports it, with CPUs and memory carved for one enclave ([section 10](#10-nitro-enclaves)) |
| `desiredPowerState: PoweredOff` | `StopInstances`: compute billing stops, the EBS volume is still billed |
| Address | The primary private IPv4 and the private DNS name; no public or Elastic IP |
| Infrastructure CR | `EC2Machine` (short name `ec2m`) in `infrastructure.banlieue.io`, deliberately not `AWSMachine`, which Cluster API's AWS provider (CAPA) owns. Its `providerID` is `aws:///<zone>/<instance-id>` |

## 1. Prerequisites in AWS

banlieue launches, stops, starts and terminates instances, and (only to
publish) imports snapshots and registers AMIs. It never creates a VPC,
subnet, security group, bucket, role or key. Have these first (placeholders
throughout; `111122223333` stands for your account):

- **An account and a region** with availability zones.
- **A subnet per zone** you want to use, with auto-assign public IP **off**,
  and whatever route and egress you want for the instances.
- **Security groups** for the instances' interface.
- **An AMI** to boot, or a staging bucket and a VM Import role to have
  banlieue publish one (section 7).
- **vCPU quota** for the instance types you map. The provider publishes
  the On-Demand vCPU headroom it reads from Service Quotas as capacity (see
  [Failure domains](#failure-domains)); a create EC2 still refuses over
  quota is reported on the machine as `QuotaExceeded`.
- **Mac host quota**, only to run macOS: raise `L-B90B5B66` ("Running
  Dedicated mac2-m2 Hosts", 0 by default) in the region to at least the
  `Provider`'s `maxHosts`. banlieue allocates and releases the Dedicated
  Hosts itself and tags them as it allocates them; the quota is the only
  Mac prerequisite, and the hard cap on how many hosts it can hold
  ([section 11](#11-macos-on-ec2-mac-instances)).

Check what a type offers where:

```sh
aws ec2 describe-instance-type-offerings --region ca-central-1 \
  --location-type availability-zone --filters Name=instance-type,Values=m7i.large
aws ec2 describe-instance-types --region ca-central-1 --instance-types m7i.large \
  --query 'InstanceTypes[].[InstanceType,ProcessorInfo.SupportedArchitectures,NitroTpmSupport,SupportedBootModes]'
```

## 2. Register the cluster's ServiceAccount issuer with IAM

STS must be able to fetch your cluster's OIDC discovery document and JWKS
over HTTPS, from the URL in the tokens' `iss` claim. **banlieue does not
publish the issuer**: it is a cluster-level decision
every federated workload shares. The recipe (API server flags, uploading the
two documents, republishing the JWKS after a key rotation) is the same as
for Azure:
[Publish the cluster's ServiceAccount issuer](azure.md#2-publish-the-clusters-serviceaccount-issuer).

Then register the issuer once per account as an IAM OIDC identity provider,
with audience `sts.amazonaws.com`:

```sh
aws iam create-open-id-connect-provider \
  --url https://oidc.example.com/clusters/prod --client-id-list sts.amazonaws.com
```

In a regulated organisation this is the cloud team's step, through its own
pipeline; banlieue never holds a permission to create an OIDC provider.

## 3. Two IAM roles, and the boundary a cloud team attaches

banlieue acts as **two roles**, split so the identity that launches
instances cannot publish images and the reverse. Their names are yours, or
your cloud team's (a CCoE that provides roles names them by its own
convention, with a path if it uses one); banlieue only reads their ARNs
from the `Provider`:

| Role | Assumed by | Trusts the ServiceAccount | ARN on the `Provider` |
| --- | --- | --- | --- |
| provider role | the provider workload (`banlieue provider ec2`) | `system:serviceaccount:<provider namespace>:banlieue-provider-ec2-<provider name>` | `spec.connection.ec2.roleArn` |
| publisher role | the publish Job (only to publish `Url` images) | `system:serviceaccount:banlieue-imagebuild:banlieue-ec2-publisher` | `spec.connection.ec2.publisher.roleArn` |

The examples on this page call them `banlieue-provider` and
`banlieue-publisher`. A site that publishes no AMIs (only `Template`
images) needs no publisher role.

The provider's ServiceAccount is created by the operator when you apply the
`Provider`, named after the class and the `Provider`: for a `Provider`
`ec2-cc` in `banlieue-system`,
`system:serviceaccount:banlieue-system:banlieue-provider-ec2-ec2-cc`. A
name longer than 63 characters is cut with a hash suffix, and a
`ProviderClass` with `workloadNamespace` set puts it there, so read it from
the cluster once the `Provider` exists:
`kubectl -n banlieue-system get sa -l banlieue.io/provider=ec2-cc`.

Each role's trust policy is
[`iam/setup/iam-role-trust.json`](https://github.com/firestoned/banlieue/blob/main/deploy/provider-ec2/iam/setup/iam-role-trust.json),
rendered once per role: one ServiceAccount of one cluster, audience
`sts.amazonaws.com`. `AssumeRoleWithWebIdentity` needs no permission on the
role; only that trust policy governs it.

**Bootstrap and runtime.** Each role's grant comes in two halves, split by
who owns the resource, so a cloud team can review and attach each on its
own:

- **bootstrap** (`deploy/provider-ec2/iam/bootstrap/`): grants on what
  exists before banlieue starts, created by the cloud team or its pipeline
  (Terraform): launching into the site's subnets and tagged security groups
  (`provider-network.json`), writing to the staging bucket
  (`publisher-s3.json`), passing the VM Import role (`publisher-iam.json`)
  and, optionally, using a customer managed EBS key (`kms.json`, on both
  roles or neither);
- **runtime** (`deploy/provider-ec2/iam/runtime/`): grants on what banlieue
  creates and operates: instances, volumes and network interfaces
  (`provider-ec2.json`), images (`provider-ami.json`, `publisher-ami.json`),
  Mac Dedicated Hosts (`provider-mac.json`, attached only where Macs are
  used; the host count is capped by `maxHosts` and the AWS quota, not IAM),
  and `source-binding.json` (on by default: a session works only from the
  site's egress or VPC endpoint).

The provider role holds `provider-*` from both halves, the publisher role
`publisher-*`; so the provider role grants no publish action and the
publisher role no instance action. Each narrows to its `Provider`'s tag
value.

**The permissions boundary.** `runtime-base.json` and `bootstrap-base.json`
hold every action banlieue takes, one document per owner, and nothing a
cloud team controls: no bucket create or configuration, no IAM beyond
`iam:PassRole` of the one VM Import role (to `vmie.amazonaws.com` only), no
STS, no secrets, no KMS administration, and no network create. Rendered
together they give `boundary.json`, one managed policy to attach to
**both** roles as their permissions boundary: whatever inline policy a role
later carries, it can never do more than that. A cloud team with its own
boundary uses the two bases to review against it. A boundary rendered before Mac
support lacks the Dedicated Host actions and refuses them even with
`provider-mac.json` attached: re-render it before running Macs.

Render, validate and attach them as
[`deploy/provider-ec2/README.md`](https://github.com/firestoned/banlieue/blob/main/deploy/provider-ec2/README.md)
describes (`make ec2-iam-render`, `aws accessanalyzer validate-policy`, then
`create-role`, `put-role-policy` and `put-role-permissions-boundary`);
a cloud team's own pipeline attaches the same documents its own way. That
README is also the reference for the extra-tag keys a site must append to
the launch policy, the source binding's variants and the session revocation
step.

## 4. Tag what the provider may use

`RunInstances` is allowed only into security groups, and only from AMIs the
account owns, that carry the tag `banlieue-provider` with the `Provider`'s
`<namespace>.<name>` as its value. Tag every security group the `Provider`'s
network classes name, and every hand-published AMI a `Template` `VMImage`
names (AMIs banlieue publishes carry the tag already):

```sh
aws ec2 create-tags --resources sg-0123456789abcdef0 ami-0123456789abcdef0 \
  --tags Key=banlieue-provider,Value=banlieue-system.ec2-cc
```

An untagged security group or AMI is refused by IAM at launch
(`VMCreated=False`, reason `CreateRefused`, `UnauthorizedOperation`).

## 5. The `Provider`

[`examples/33-virtualmachine-ec2.yaml`](https://github.com/firestoned/banlieue/blob/main/examples/33-virtualmachine-ec2.yaml)
is a complete set (`Provider`, `VMImage`, `VMClass`, user-data `ConfigMap`
and `VirtualMachine`) with every placeholder explained. The `Provider`:

```yaml
apiVersion: banlieue.io/v1alpha1
kind: Provider
metadata:
  name: ec2-cc
  namespace: banlieue-system
  labels:
    env: aws
spec:
  providerClassRef:
    name: ec2
  connection:
    endpoint: https://ec2.ca-central-1.amazonaws.com   # or an EC2 interface VPC endpoint in the region
    ec2:
      region: ca-central-1
      roleArn: arn:aws:iam::111122223333:role/banlieue-provider
      # stsEndpoint: https://vpce-0123456789abcdef0-abcd1234.sts.ca-central-1.vpce.amazonaws.com
      #   (or a zonal name: https://vpce-0123456789abcdef0-abcd1234-ca-central-1a.sts.ca-central-1.vpce.amazonaws.com)
      # kmsKeyId: arn:aws:kms:ca-central-1:111122223333:alias/banlieue-ebs
      # tags:
      #   cost-centre: "1234"
      # publisher:                               # only to publish Url images (section 7)
      #   roleArn: arn:aws:iam::111122223333:role/banlieue-publisher
      #   stagingBucket: banlieue-image-staging
      #   vmImportRoleName: vmimport
      #   kmsKeyId: alias/banlieue-snapshots
    # Federation sets roleArn and no credentialsRef. The static key fallback
    # sets credentialsRef, with or without roleArn: see "When federation is not possible".
  capabilities:
    storageClasses:
      - name: ssd
        target:
          volumeType: gp3
          # iops: "3000"
          # throughput: "125"
      - name: fast
        target:
          volumeType: io2
          iops: "10000"
    networkClasses:
      - name: lan
        perZone:                                 # a subnet is zonal: one entry per zone
          - zone: ca-central-1a
            target:
              subnetId: subnet-0123456789abcdef0
              securityGroupIds: sg-0123456789abcdef0          # comma-separated for several
          - zone: ca-central-1b
            target:
              subnetId: subnet-0fedcba9876543210
              securityGroupIds: sg-0123456789abcdef0
    instanceSizes:
      - vmClass: ec2-small
        size: m7i.large
        # perZone:                               # a zone that does not offer the type
        #   - zone: ca-central-1d
        #     size: m6i.large
      - vmClass: ec2-small-arm
        size: m8g.large                          # Graviton: boots only arm64 images
```

### `connection.ec2`

| Field | Required | What it is |
| --- | --- | --- |
| `region` | yes | The region; its availability zones are the failure domains. Only the `aws`, `aws-cn` and `aws-us-gov` partitions |
| `roleArn` | yes, unless `credentialsRef` is set | The `banlieue-provider` role, in the region's partition. With `connection.credentialsRef` it is optional: unset, the key signs directly; set, the key assumes it (see [When federation is not possible](#when-federation-is-not-possible)) |
| `stsEndpoint` | no | Where the ServiceAccount token is exchanged (or, with `credentialsRef` and `roleArn`, where `AssumeRole` is called). Unset: `https://sts.<region>.amazonaws.com`. Set only to an STS interface VPC endpoint in the same region. Refused with `credentialsRef` and no `roleArn` |
| `roleSessionName`, `externalId`, `sessionDurationSeconds` | no | Only with `credentialsRef` and `roleArn`; see [When federation is not possible](#when-federation-is-not-possible) |
| `kmsKeyId` | no | Key ID, key ARN, alias name or alias ARN that encrypts every root volume. Unset: the account's default EBS key. Volumes are encrypted either way. A customer managed key needs `bootstrap/kms.json` on both roles and `setup/iam-vmimport-kms.json` on the VM Import role, and its key policy must let IAM grant it (the default key policy does) |
| `tags` | no | Extra tags on everything this `Provider` and its publisher create, for accounts whose tag or service control policies require them, or whose IAM policies condition on a tag (a key starting `banlieue-` is allowed unless banlieue sets it, see below) |
| `tagSourceDigest` | no | Default `false`. When `true` the publisher also sets the tag `banlieue-source-sha256` (the disk's SHA-256) on the import task, snapshot and AMI. The digest is in the AMI's description either way |
| `maxHosts` | no | The most Dedicated Hosts for macOS (EC2 Mac) instances this `Provider` may hold at once, scrubbing ones included; AWS bills each for at least 24 hours. Unset or 0: none. Above 0, the provider reads its hosts on each pass, releases an empty one once 24 hours old, and reports them in the `DedicatedHosts` condition; it needs `iam/runtime/provider-mac.json`. **Set it only if you accept the bill**: creating a `VirtualMachine` of a Mac class can then allocate a host, and deleting the machine does not end that host's 24 hours. See [macOS on EC2 Mac instances](#11-macos-on-ec2-mac-instances) |
| `publisher` | no | `roleArn` (the `banlieue-publisher` role, same account), `stagingBucket`, `vmImportRoleName` (a name, not an ARN), an optional `kmsKeyId` for the imported snapshot and, with `credentialsRef` and `roleArn`, an optional `sessionDurationSeconds` (900 to 43200, default 3600) for the session each publish Job runs on. Unset: `Url` sources report `PublisherNotConfigured` |

Admission (`deploy/admission/provider-connection.yaml`) refuses an `ec2`
`Provider` without `connection.ec2`, that sets neither `roleArn` nor
`credentialsRef`, that sets `publisher` with `credentialsRef` and no
`roleArn`, that sets `stsEndpoint` with `credentialsRef` and no `roleArn`, that sets
`roleSessionName`, `externalId` or `sessionDurationSeconds` without both
`credentialsRef` and `roleArn`, or whose `endpoint` is not `https://ec2.<region>.amazonaws.com` (`.amazonaws.com.cn`
in China) or an EC2 interface VPC endpoint in that region, and pins
`stsEndpoint` the same way (a VPC endpoint is accepted by its regional name,
`vpce-<id>-<suffix>.<service>.<region>.vpce.amazonaws.com`, or its zonal name,
`vpce-<id>-<suffix>-<region><letter>.<service>.<region>.vpce.amazonaws.com`, for
example `...-ca-central-1a.sts.ca-central-1.vpce.amazonaws.com`; the zone must
be the Provider's own region): these hosts receive the session, the
ServiceAccount token or a request signed with the access key, so none is free
text. It refuses `connection.ec2`
on any other class, and `spec.attestation.ekTrustBundle` on an `ec2`
`Provider` (`provider-attestation-ektrustbundle.yaml`; NitroTPM has no EK
certificate to chain). The provider checks the same
rules again and sets `Ready=False`,
reason `ConnectionInvalid`, if one is broken.

`deploy/admission/provider-ec2-governance.yaml` checks `tags`: at most 44
(EC2 allows 50 per resource); none of the five keys banlieue sets
(`banlieue-owner-uid`, `banlieue-owner-kind`, `banlieue-owner-namespace`,
`banlieue-provider`, `banlieue-source-sha256`) and no key starting with `aws:`,
in any case, and no `Name` (banlieue sets it to the machine's name); any other
`banlieue-` key, such as `banlieue-purpose`, is allowed; keys of 1
to 128 and values of at most 256 characters of ASCII letters, digits, space
and `+ - = . _ : / @`. banlieue's own tags always win. Each extra tag's key
must also be appended to the launch policy's allowed tag keys, or every
launch is refused (`deploy/provider-ec2/README.md`, *Extra tags on the
`Provider`*).

Set a tag with a `banlieue-` key when the cloud team's role policy allows
actions only on requests that carry it (for example
`aws:RequestTag/banlieue-purpose`): it is then on every instance, volume,
import task, snapshot and AMI from the create call. It is only a label;
banlieue never reads it. Set `tagSourceDigest: true` only when the account's
tag policy lists `banlieue-source-sha256` (the shipped `publisher-ami.json`
does): otherwise leave it off, or the publish fails with
`UnauthorizedOperation` on `CreateTags`. Changing it never re-publishes an
image. More details
[here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0186-ec2-extra-tags-may-use-banlieue-keys-banlieue-does-not-set.md).

### Network classes, storage classes, instance types

- **Network.** Each zone the `Provider` should use needs a `perZone` entry
  with `subnetId` and `securityGroupIds` (comma-separated). A zone with no
  entry places nothing there; a class with no usable target in any zone
  sets `Ready=False`, reason `CapabilitiesIncomplete`. One network
  interface per instance.
- **Storage.** `volumeType` is one of `gp3`, `gp2`, `io1` or `io2`; `iops`
  and `throughput` are optional and passed to EBS as given. The class's OS
  disk becomes the root volume, encrypted and deleted with the instance.
  Data disks are refused.
- **Instance types.** A `VMClass` with no `instanceSizes` entry is not
  schedulable on this `Provider` (`InstanceSizeUnmapped`). The instance type
  fixes vCPUs and memory; keep the class's `cpus` and `memoryMiB` in step
  with it, and per-VM `hardwareOverride` of either is refused.
- **Architecture.** The provider reads each mapped type with
  `DescribeInstanceTypes` and publishes which classes run `x86_64` and which
  `arm64`. The scheduler refuses a class whose type does not run the
  image's architecture (`ArchitectureMismatch`); the image's architecture is
  the AMI's recorded one, else `VMImage.spec.architecture`.
- **NitroTPM.** A `tpmEnabled` class schedules only into zones where its
  type supports NitroTPM 2.0 and UEFI boot (`NitroTpmUnsupported`
  otherwise). No `features: [vtpm]` assertion is needed on `ec2`.

## 6. The image, the class and a first instance

### `VMImage` with a `Template` source

A `Template` source names an AMI you registered, by ID:

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VMImage
metadata:
  name: kairos-ec2
spec:
  osFamily: linux
  osDistribution: kairos
  osVersion: "3"
  architecture: amd64
  guestAgent: cloud-init
  sources:
    - providerClass: ec2
      kind: Template
      ref: ami-0123456789abcdef0
```

The AMI must be EBS-backed, owned by the account and tagged for the
`Provider` (section 4). For a `tpmEnabled` class it must be registered with
`BootMode=uefi` and `TpmSupport=v2.0`. For each `ec2` `Provider` the provider
reads it with `DescribeImages` and writes a row in the image's
`status.perProvider` with `ready`, `resolvedRef` (the AMI ID),
`minOsDiskSizeGiB` (from the root snapshot) and `ec2`: `architecture`,
`rootDeviceName`, `bootMode`, `tpmSupport` and `enaSupport`. The scheduler and
the `EC2Machine` use those: the root volume maps the AMI's own root device,
and a `tpmEnabled` class on an AMI without NitroTPM support is refused
(`AmiTpmUnsupported`). banlieue never modifies or deregisters a `Template`
AMI. The row's reasons are in [`VMImage` reasons](#vmimage).

Admission (`deploy/admission/vmimage-cloud-install-mode.yaml`) refuses an
image with an `ec2` source and `spec.template.installMode: deferred` (a cloud
VM has no install media) or `spec.trustedBoot` (UEFI Secure Boot on EC2
needs the AMI's own UEFI variable store, which banlieue does not write).

### What the image must do

On EC2, `GuestReady` is a line on the instance's serial console
(more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0175-ec2-guest-layer.md)):
the guest writes

```text
banlieue-ec2-guest: GuestReady instance=<instance-id>
```

to `/dev/kmsg` at level 3 once its user data has applied, and the provider
reads it with `GetConsoleOutput` (the console refreshes about every 30 s).
A line naming another instance is never taken (`ReadyLineMismatch`). The
image must also read its user data over IMDSv2 itself: Kairos's datasource
does not, and instances are IMDSv2-only.

banlieue builds this into every image it builds for an `ec2` source (more
details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0175-ec2-guest-layer.md)):
the `banlieue-ec2-guest` helper and a layer that reads user data once over
IMDSv2 into `/oem`, grows `COS_PERSISTENT` to the volume, and writes the
ready line (section 7). A hand-published AMI (a `Template` source) must do
the same itself; the simplest way is to publish it with banlieue. Without
the line, the instance runs but `GuestReady` stays `False`
(`AwaitingGuest`), IMDS is never turned off, and a pool with
`readiness: GuestReady` never fills.

A **Mac** is different, because EC2 gives it no console output: its
`GuestReady` comes from EC2's instance status check (`InstanceReachable`).
That shows the Mac booted and answers on the network, not that its user data
finished. Its metadata endpoint also stays on, so **any process on the Mac can
read the user data at any time**. See
[section 11](#what-guestready-means-on-a-mac).

### The class and the `VirtualMachine`

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VMClass
metadata:
  name: ec2-small
spec:
  hardware:
    cpus: 2                   # m7i.large: keep in step with the type
    memoryMiB: 8192
    disks:
      - name: os              # the root volume, at this size
        sizeGiB: 10
        storageClass: ssd
  network:
    interfaces:
      - name: eth0
        networkClass: lan
        ipam: {}
  # tpmEnabled: true          # NitroTPM: a NitroTPM type and a TpmSupport=v2.0 AMI
---
apiVersion: banlieue.io/v1alpha1
kind: VirtualMachine
metadata:
  name: ec2-01
  namespace: banlieue-system
spec:
  classRef:
    name: ec2-small
  imageRef:
    name: kairos-ec2
  placement:
    providerSelector:
      matchLabels:
        env: aws
  userData:
    configMapRef:
      name: ec2-01-cloud-config
  desiredPowerState: PoweredOn
  migrationPolicy: never
```

The user data, once rendered, must fit EC2's 16,384 bytes: the
`EC2Machine` schema and `banlieue-controller` both refuse more. A per-VM
static address, a second interface and `firmware: efi-secure` are refused.

### What happens when you apply it

1. The operator starts one provider pod for the `Provider`, with its own
   ServiceAccount and Role, and a projected token (audience
   `sts.amazonaws.com`, ten minutes) at
   `/var/run/secrets/aws/tokens/aws-identity-token`, named by
   `AWS_WEB_IDENTITY_TOKEN_FILE`. No Secret (federation; the static key fallback reads one, see [When federation is not possible](#when-federation-is-not-possible)).
2. The provider exchanges the token at STS for a 900 s session, refreshed at
   ten minutes and held in memory only. It reads the region's zones, where
   each mapped type is offered and what each type supports (again every 10
   minutes), and publishes one failure domain per usable zone.
3. `banlieue-controller` schedules the `VirtualMachine` onto a zone and
   creates an `EC2Machine` beside it with the zone, instance type, AMI, root
   device and volume size, volume type, subnet, security groups, KMS key,
   `tpmEnabled` and user data all resolved.
4. The provider adds the finalizer `banlieue.io/ec2machine`, looks for an
   instance already tagged with the machine's UID (and adopts it), and
   otherwise calls `RunInstances` once, with a client token derived from the
   UID and the zone so a retry returns the same instance. Every launch is
   hardened, not configurable down: IMDSv2 required with hop limit 1, the
   root volume encrypted and deleted on termination, no public IP, no
   instance profile. The IAM policy requires each of these by condition key
   as well.
5. The instance, its volume and its interface are tagged in the same call:
   `Name` (the machine's name), `banlieue-owner-uid`, `banlieue-owner-kind`
   (`EC2Machine`), `banlieue-provider` (`<namespace>.<name>`) and
   `banlieue-owner-namespace`, plus the `Provider`'s extra tags.
6. The provider observes the instance (2 s, then 30 s after the first three
   minutes, never blocking a worker), records its private address, zone ID,
   `providerID` and power state, and sets `GuestReady` from the console line.
7. Once `GuestReady`, it turns the instance's metadata endpoint **off**
   (`status.imdsDisabled`), so the user data is no longer readable from inside
   the guest; it is never turned back on. With `tpmEnabled`, it reads the
   NitroTPM's RSA-2048 and ECC P-384 endorsement public keys with
   `GetInstanceTpmEkPub` and publishes them as PEM in
   `status.tpmEndorsementPublicKeys`, mirrored to the `VirtualMachine` and a
   bound claim.

```sh
kubectl get virtualmachine,ec2m -n banlieue-system
kubectl get ec2m -n banlieue-system -o wide          # adds the providerID
```

**Measured by banlieue's harness (2026-12-02, three runs, a pre-laid image
on `t3.small`):** from creating the `VirtualMachine`, `Ready` and the private
address in 7.2 s, `GuestReady` in 42.8 s (41.8 to 79.6 s), and deletion in
24 s; the other providers' numbers are in the
[provider comparison](comparison.md#performance-through-banlieue).

### Power off, power on

`desiredPowerState: PoweredOff` stops the instance (`StopInstances`): compute
billing stops, the EBS volume is kept and billed. It is `PoweredOff` only
once EC2 reports `stopped`. `PoweredOn` starts it again (`StartInstances`).
An instance in transition (`pending`, `stopping`) is left to finish first.
`Suspended` is refused by the `EC2Machine` (`Ready=False`, reason
`InvalidSpec`).

### Delete

Deleting the `VirtualMachine` terminates every instance tagged with the
machine's UID (an instance already gone is success); the root volume goes
with it by `DeleteOnTermination`. The finalizer is then removed. An instance
not tagged as the machine's is never terminated. An instance terminated
outside banlieue is reported (`Ready=False`, reason `InstanceTerminated`)
and not replaced; delete the `VirtualMachine` to recover.

Before the finalizer is removed the provider also looks for volumes tagged
with the machine's UID and deletes any that is left and detached.

**The orphan sweep** runs from the `Provider` reconcile every 10 minutes. It
terminates an instance only when all of these hold: it is tagged for this
`Provider`; its `banlieue-owner-kind` is `EC2Machine`; its
`banlieue-owner-uid` matches no `EC2Machine` the provider can see (and, for a
provider serving only its home namespace, its `banlieue-owner-namespace` is
that namespace); it is not already terminating; and it was launched or last
started at least 15 minutes ago. At most 3 per pass; a throttled pass stops,
and a failed listing skips the pass. Two counters on the provider's
`/metrics`, labelled with the `Provider`:

| Metric | `result` |
| --- | --- |
| `banlieue_ec2_orphan_sweeps_total` | `completed`, `throttled`, `skipped` |
| `banlieue_ec2_orphan_sweep_resources_total` | `found`, `deleted`, `failed`, `deferred` |

## 7. Publishing an AMI from a `Url` source

A `VMImage` can ask banlieue to build the image and publish it as an AMI
through VM Import (more details
[here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0162-publishing-a-vmimage-into-a-cloud.md)). VM Import is used, not the EBS
direct APIs, because governed accounts commonly withhold the `ebs:` actions.

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VMImage
metadata:
  name: kairos-hadron-ec2
spec:
  osFamily: linux
  osDistribution: hadron
  osVersion: "0.6.3"
  architecture: amd64
  guestAgent: cloud-init
  sources:
    - providerClass: ec2
      kind: Url
      ref: unused-for-url-sources
      importFrom: ghcr.io/example/kairos-hadron:v0.6.3-ec2@sha256:<digest>
  cloudConfigs:
    - secretRef:
        name: kairos-ec2-cloud-config
        key: cloud-config.yaml
  prelay:
    diskSizeGiB: 10
  firstBootSealing: {}
```

This is
[`examples/32-vmimage-kairos-ec2.yaml`](https://github.com/firestoned/banlieue/blob/main/examples/32-vmimage-kairos-ec2.yaml),
which also holds the site's cloud-config the `cloudConfigs` entry names (a
user; the EC2 guest layer is banlieue's own and added to every build).

`spec.prelay` is required for an `ec2` source: the image builder refuses
the build without it (`Ec2NeedsPrelay`). A pre-laid image is installed once
at build time and every instance boots straight into the installed system,
instead of laying out its partitions in a recovery boot first, a step an
upstream Kairos race can break (see *Open* at the top). `diskSizeGiB` sizes
the upload, not the instance: keep it small and give the class's root
volume at least that size; the helper grows `COS_PERSISTENT` to fill the
volume on first boot.

**The same image on Azure too.** Add an `azure` `Url` source to the same
`VMImage` and it is built and pre-laid once and published to both clouds
(`examples/37-vmimage-kairos-ec2-and-azure.yaml`); each cloud's helper acts
only on its own cloud, and both grow the persistent partition on first boot.

**For Graviton**, set `architecture: arm64` and build from an `arm64`
Kairos image (Kairos publishes generic ones, such as
`quay.io/kairos/hadron:<version>-standard-arm64-generic-<kairos>-<k8s>`).
Three things differ from an `amd64` image:

- the image builder needs the `aarch64` guest helper,
  `--ec2-guest-image-arm64`, beside `--ec2-guest-image`; without it the
  build is refused (`Ec2GuestImageUnset`, naming that flag);
- pre-laying runs under emulation on the same `x86_64` build nodes and
  takes several times longer (once per build);
- the AMI is registered as `arm64`, so only a class whose instance type runs
  `arm64` (`m7g`, `m8g`, `c7g`, `t4g`, ...) schedules it
  (`ArchitectureMismatch` otherwise). NitroTPM, and so a `tpmEnabled` class,
  is offered on Graviton types as on Intel and AMD ones.

### What it needs

1. **`connection.ec2.publisher`** on the `Provider`: the `banlieue-publisher`
   role, the staging bucket and the VM Import role's name (section 5).
2. **The account resources**, created once by the cloud team from
   `deploy/provider-ec2/iam/setup/`: the staging bucket (block public
   access, bucket-owner-enforced, a one-day lifecycle, and a policy that
   lets only the publisher write and only the VM Import role read), the VM
   Import service role (trusted by `vmie.amazonaws.com` with
   `sts:ExternalId=vmimport`, reading only that bucket, and allowed only
   `ec2:CopySnapshot` in the region and `ec2:DescribeSnapshots`, which VM
   Import needs to write the encrypted snapshot), and the publisher
   role with its trust and runtime policies. Step 4 of
   [`deploy/provider-ec2/README.md`](https://github.com/firestoned/banlieue/blob/main/deploy/provider-ec2/README.md)
   is the procedure.
3. **The `banlieue-ec2-publisher` ServiceAccount** in `banlieue-imagebuild`.
   It holds no Kubernetes RBAC. `deploy/admission/provider-jobs.yaml`
   admits a provider's Job only in that namespace, only as that
   ServiceAccount (or `banlieue-import`, `banlieue-azure-publisher`), and
   only with a restricted pod.
4. **The provider started with a publish image** (`--publish-image`,
   `BANLIEUE_PUBLISH_IMAGE`: banlieue's own image, which the Job runs) and
   the Job grants of `deploy/provider-ec2/rbac/build-role.yaml` bound to its
   identity in `banlieue-imagebuild`. Without a publish image, `Url` sources
   report `PublishNotEnabled`; `Template` sources work either way.
5. **A build node with `/dev/kvm`** for the pre-lay Job, chosen
   with `banlieue bootstrap imagebuilder --build-node-selector`. On a
   management cluster whose nodes are VMs, the hypervisor must expose
   nested virtualization to that node; `scripts/bootstrap-k0s-cluster.sh`
   does it for the nodes `NESTED_VIRT` names and labels them
   `banlieue.io/kvm=true`, so the selector is
   `--build-node-selector banlieue.io/kvm=true`.

The install wires items 3 and 4: the operator renders an `ec2` workload with
banlieue's own image as its publish image and a Job `Role` in the build
namespace, and `banlieue bootstrap imagebuilder` ships the
`banlieue-ec2-publisher` ServiceAccount
(`deploy/imagebuilder/rbac/serviceaccount-ec2-publisher.yaml`). This path ran
live in-cluster on 2026-11-30 with the account's default EBS key, and on
2026-12-02 with a customer managed key (the imported snapshot encrypted with
it) under the publish Job's NetworkPolicy, publish and delete both.

### What happens

For every `ec2` `Provider` that serves the `VMImage`, with a `Url` source:

1. The image builder builds the source as a raw cloud image. An ISO build
   (a shared build listing a `vsphere` `Url` source first) is
   `BuildKindUnsupported`.
2. The provider looks for an AMI named exactly like the `VMImage`. If none
   exists for the current build's digest, it creates a publish Job in
   `banlieue-imagebuild`, labelled `app.kubernetes.io/component=ec2-publish`,
   running `banlieue provider ec2 image-publish` as
   `banlieue-ec2-publisher`.
3. The Job runs as `banlieue-publisher` (it assumes the role by web identity,
   or, with a static access key, runs on a session the provider minted for it),
   verifies the disk's SHA-256 against
   the build's digest **before** uploading, streams it as a stream-optimized
   VMDK into the staging bucket by multipart upload, imports it with
   `ImportSnapshot` (encrypted, through the VM Import role), tags the
   snapshot, and registers the AMI with `BootMode=uefi`, `EnaSupport=true`,
   and `TpmSupport=v2.0` when the image declares `tpmEnabled` or
   `firstBootSealing`. The digest is carried in the AMI's description (and as the
   `banlieue-source-sha256` tag when the `Provider` sets `tagSourceDigest`), the
   ownership tags (with `banlieue-provider`) on the AMI and snapshot. The
   staging object is deleted once the AMI is registered (kept after a
   failure, so a retry does not upload again). Every step is
   adopted by a restarted Job rather than repeated. In the trial, the upload
   took about 400 s and the import about 680 s for an 8 GiB disk; one Job is
   stopped after four hours, and the next adopts what is in flight.
4. Once the AMI is `available`, the row is ready: `resolvedRef` is the AMI
   ID, `sourceDigest` the digest, plus the same `ec2` attributes a
   `Template` row has. The controller boots a `Url` source only from a row
   whose digest is the current build's.

A rebuild (a new digest) publishes again; the older AMI of the same name
keeps launching until the very last step, where it is deregistered and its
snapshot deleted just before the new one is registered (EC2 names are
unique). An AMI of that name that banlieue did not publish is used as it is
and never claimed or deleted (`ExistingName`).

**Deletion.** A `VMImage` with an `ec2` `Url` source carries the finalizer
`banlieue.io/vmimage-ec2`. On delete, a delete-mode Job deregisters the AMI
and deletes its snapshot and any staging leftovers, each only when tagged as
this image's; then the finalizer comes off. A source switched away from
`Url` releases the finalizer and leaves the AMI in EC2 with its tags.

```sh
kubectl -n banlieue-imagebuild get jobs -l app.kubernetes.io/component=ec2-publish
kubectl -n banlieue-imagebuild logs job/<job>
```

## 8. A first pool

!!! note "Verified live"
    Pools on EC2 ran live on 2026-11-30 (roadmap 24 phase F): a
    `GuestReady` pool warmed two members across two zones in 140 s, bound a
    claim in 5 s and refilled in 135 s; a sealed pool warmed in 145 s with a
    distinct NitroTPM EK per member and refilled in 115 s. Members created
    together land in different zones while one is free.

    **Sealing isolation, run live 2026-12-02** (`make
    ec2-sealing-isolation-e2e`): a sealed member unlocked its persistent
    partition; its stopped root volume was copied by snapshot into a new
    NitroTPM AMI, and an instance of that copy, under its own NitroTPM,
    never unlocked it (it rebooted in a loop and never reported
    `GuestReady`); the original unlocked again on its next boot. A sealed
    member's data is bound to its own NitroTPM: a copy of its volume is
    useless elsewhere. The copy is made by a test-only role
    ([`iam/e2e/`](https://github.com/firestoned/banlieue/blob/main/deploy/provider-ec2/README.md#test-only-the-sealing-isolation-e2e)):
    no banlieue role can snapshot a volume.

A pool is a set of `VirtualMachine`s built from one template; the scheduler
spreads its members across the `Provider`'s zones. The general
guide is [VirtualMachine Pools](../guides/virtualmachine-pools.md). On EC2:

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VirtualMachinePool
metadata:
  name: ec2-pool
  namespace: banlieue-system
spec:
  warmReplicas: 2
  maxReplicas: 4
  maxSurge: 2
  readiness: GuestReady          # needs the console ready line (section 6)
  provisioningTimeoutSeconds: 1800
  template:
    spec:
      classRef:
        name: ec2-small
      imageRef:
        name: kairos-ec2
      placement:
        providerSelector:
          matchLabels:
            env: aws
      desiredPowerState: PoweredOn
      migrationPolicy: never
```

- `readiness: GuestReady` is the right choice: `InfrastructureReady` fires
  when EC2 reports the instance running, long before user data has
  applied.
- Leave `addressing` unset: EC2 assigns the private address, and a static
  address override is refused.
- The scheduler places members only within the published vCPU headroom,
  which counts every On-Demand instance in the region, banlieue's or not; a
  member EC2 still refuses over quota is `QuotaExceeded`.

## 9. Attesting a node with its EK public key

NitroTPM has no EK certificate, so there is no CA to trust and
`spec.attestation.ekTrustBundle` is refused on an `ec2` `Provider`. What
banlieue publishes instead is each instance's EK public keys, read by the
provider from the EC2 API (`GetInstanceTpmEkPub`), never from the guest:
`status.tpmEndorsementPublicKeys` on the `EC2Machine`, mirrored to the
`VirtualMachine` and a bound `VirtualMachineClaim`. There are two, RSA-2048
and ECC P-384, each a PEM `SubjectPublicKeyInfo`. Only an EC2 provider
identity may write them (`deploy/admission/ec2machine-attestation-keys.yaml`).

banlieue does not attest nodes; a verifier does, and on EC2 an
**allowlist of EK public-key hashes** is sound, because the hash comes from
the cloud's API through banlieue and not from the machine that is asking to
be trusted. A verifier that wants proof the guest holds the key can also
encrypt a challenge to the published EK (`TPM2_ActivateCredential`).

The SPIRE TPM node attestor (`NodeAttestor "tpm"`, from
[`bloomberg/spire-tpm-plugin`](https://github.com/bloomberg/spire-tpm-plugin))
takes such an allowlist as `hash_path`: a directory holding one empty file
per trusted EK, named by the lowercase hex SHA-256 of the key's DER
`SubjectPublicKeyInfo`. That is exactly the PEM banlieue publishes, so the
hash is one pipe away:

```sh
kubectl -n banlieue-system get virtualmachine ec2-vm-1 \
  -o jsonpath='{range .status.tpmEndorsementPublicKeys[*]}{@}{"\n"}{end}' \
  | awk '/BEGIN/{f="ek-" ++n ".pem"} {print > f}'
for pem in ek-*.pem; do
  openssl pkey -pubin -in "$pem" -outform DER | sha256sum | cut -d' ' -f1
done
# on the SPIRE server, for each hash printed:
touch /opt/spire/.data/hashes/<hash>
```

- **Allow both keys.** The plugin's agent attests with whichever EK the TPM
  lists first, so put both hashes in `hash_path`.
- **Add the hashes when a member is claimed, remove them when it is
  released.** A released member's instance is terminated and its NitroTPM
  is gone, so a stale hash names nothing, but an allowlist that only grows
  stops saying who is trusted. The agent's SPIFFE ID is
  `spiffe://<trust domain>/spire/agent/tpm/<hash>`, with selector
  `tpm:pub_hash:<hash>`.
- The plugin repository was archived in 2025; test it against your SPIRE
  version. The hash rule above is not the plugin's alone: any verifier that
  pins a TPM by its public key can use the same DER and the same digest.

More details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0167-nitrotpm-and-the-ek-public-key.md).

## 10. Nitro Enclaves

!!! note "Verify the attestation document"
    `status.enclaveEnabled` and the `EnclaveRunning` condition say what
    banlieue saw. The attestation document is the only proof that your
    enclave runs.

A [Nitro Enclave](https://docs.aws.amazon.com/enclaves/latest/user/nitro-enclave.html)
is a second, isolated VM carved out of an instance's own CPUs and memory. It
has no disk, no network and no login; it talks only to its parent, over
vsock. banlieue launches the parent, carves the resources, builds the enclave
image file (EIF) into the AMI, starts it and reports whether it runs. What the
enclave is **for** (attestation, KMS, a broker) is yours: banlieue never calls
KMS and never judges an attestation document. More details
[here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0187-nitro-enclaves-on-ec2.md).

### The class

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VMClass
metadata:
  name: ec2-enclave
spec:
  hardware:
    cpus: 4                   # c6a.xlarge: the enclave is carved out of these
    memoryMiB: 8192
    disks:
      - name: os
        sizeGiB: 10
        storageClass: ssd
  network:
    interfaces:
      - name: eth0
        networkClass: lan
        ipam: {}
  nitroEnclave:
    cpus: 2                   # whole cores: 2 vCPUs is one core on c6a
    memoryMiB: 2048
```

Map the class to a type in `capabilities.instanceSizes`, as for any class.
The type must:

- **support enclaves.** `c6g.large` (arm64) and `c6a.xlarge` (amd64) are small
  ones that do. No `t*`, `.metal`, `-flex` or single-core type does. Read it
  with `aws ec2 describe-instance-types --region ca-central-1
  --instance-types c6a.xlarge --query 'InstanceTypes[].NitroEnclavesSupport'`;
- **leave the parent room.** `cpus` is a multiple of the type's threads per
  core and leaves at least one full core; `memoryMiB` leaves at least 1 GiB.
  A kernel sees less than the nominal memory (about 300 MiB less on a 4 GiB
  type), so a request that only just fits is placed and then refused in the
  guest (`ParentMemoryFloor`).

Each machine keeps the enclave it was built with: a later edit of the class
applies to new machines only. User data on an enclave machine is limited to
15,800 bytes, because banlieue sends the enclave request beside it. A class
may set `tpmEnabled` too, on a type that supports both.

### The image

`enclaveImage` names a container image, pinned by digest, that holds the EIF
and nothing else. Build the EIF on any Linux machine with AWS's `nitro-cli`,
then wrap it:

```dockerfile
FROM scratch
COPY enclave.eif /usr/share/banlieue/enclave/enclave.eif
```

Push it for **one** architecture and use the digest of that manifest. An
image index, a second layer or a second file is refused, and so is an EIF of
another architecture or one over 2 GiB. If your build tool pushes an index
(BuildKit does when it attaches provenance), turn attestations off with
`--provenance=false --sbom=false`. The repository must be readable without
credentials from the cluster: both the measuring pull and the build pull it
anonymously. Keep secrets out of an EIF; release them to the running enclave
instead (below).

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VMImage
metadata:
  name: kairos-hadron-ec2-enclave
spec:
  osFamily: linux
  osDistribution: hadron
  osVersion: "0.6.3"
  architecture: amd64
  guestAgent: cloud-init
  sources:
    - providerClass: ec2
      kind: Url
      ref: unused-for-url-sources
      importFrom: <registry>/<os image>@sha256:<digest>
  prelay:
    diskSizeGiB: 10
  enclaveImage: <registry>/<enclave image>@sha256:<digest>
```

The rest of the image is as in [section 7](#7-publishing-an-ami-from-a-url-source),
and a complete file is
[`examples/41-vmclass-ec2-nitro-enclave.yaml`](https://github.com/firestoned/banlieue/blob/main/examples/41-vmclass-ec2-nitro-enclave.yaml).
The image builder measures the EIF itself before it builds, and publishes the
result:

```sh
kubectl get vmimage kairos-hadron-ec2-enclave \
  -o jsonpath='{.status.enclaveMeasurements}'
```

`pcr0`, `pcr1` and `pcr2` are the values the enclave's attestation document
carries (`pcr8` too, when the EIF is signed). Always take them from here: the
same application built with another toolchain gives other values. Leave
`enclaveImage` out if the guest starts an enclave of its own; banlieue then
only carves the resources.

The enclave always starts in production mode, with vsock CID 16, and needs
`memoryMiB` of at least four times the EIF's size. There is no debug mode,
because a debug enclave's measurements are all zero.

### What the machine reports

| Field or condition | Meaning |
| --- | --- |
| `status.enclaveEnabled` | EC2 says the instance has enclaves enabled |
| `EnclaveRunning=True` | The guest started the EIF and its boot heartbeat was answered |
| `EnclaveRunning=False`, `EnclaveStopped` | It ran and has stopped; the message carries the guest's reason |

Both are mirrored to the `VirtualMachine` and a bound
`VirtualMachineClaim`. `GuestReady` waits for the enclave: with an
`enclaveImage`, a guest that cannot start it on its first boot never reports
ready. `GuestReady` then stays `True` for the life of the machine, so watch
`EnclaveRunning` after a power cycle.

banlieue never restarts a stopped enclave. A pool deletes and replaces an
unclaimed member whose enclave stopped; a claimed member or a single machine
is left alone for its owner to decide, and a reboot starts the enclave again.
The provider reads the console every five minutes once a machine is ready, so
a stop takes about that long to show. The condition is the guest's own word:
use it for housekeeping, never as proof.

Powering a machine off removes `EnclaveRunning`; powering it on starts the
enclave again, and the condition returns within about five minutes. Images
built with v0.7.9 or earlier start the enclave but never report it after a
power cycle, because EC2's console misses the first seconds of a restart.
Rebuild the image with a later release to get the condition back.

### Releasing a secret only to the enclave

AWS KMS can decrypt for one enclave image and nobody else. Start from
[`kms-enclave-key-policy.json`](https://github.com/firestoned/banlieue/blob/main/deploy/provider-ec2/iam/setup/kms-enclave-key-policy.json)
and fill it with the published PCR0:

```sh
PCR0=$(kubectl get vmimage kairos-hadron-ec2-enclave \
  -o jsonpath='{.status.enclaveMeasurements.pcr0}')
sed -e "s/ACCOUNT_ID/111122223333/g" \
    -e "s/ENCLAVE_CONSUMER_ROLE_NAME/my-enclave-consumer/g" \
    -e "s/ENCLAVE_PCR0/$PCR0/g" \
    deploy/provider-ec2/iam/setup/kms-enclave-key-policy.json > key-policy.json
aws kms create-key --region ca-central-1 --policy file://key-policy.json
```

The enclave sends its attestation document as the `Recipient` of `Decrypt`,
and KMS answers with data only that enclave can open. The same role is refused
outside the enclave. When you ship a new EIF, list both PCR0 values in both
statements, and remove the old one once no machine runs it. Whoever may change
the key's policy can undo all of this, so keep that right narrow.

banlieue gives the parent no instance profile, so your software brings its
own credentials.

!!! note "Wait for the clock"
    On Kairos Hadron the clock can be months behind until the first time
    sync. A signed AWS request made before that is refused, and a certificate
    or an attestation document can look not yet valid. Order the parent's
    unit after time sync (`After=time-sync.target` with a unit that really
    waits for it, such as `systemd-time-wait-sync.service`), or retry.

### Verifying an attestation document yourself

A verifier other than KMS must check all of these:

1. The document is a COSE_Sign1 message signed with `ES384`, and the signature
   verifies with the key of the `certificate` inside it.
   The payload may be a CBOR map of definite or of indefinite length: AWS
   sends both, so your CBOR reader must accept both.
2. That certificate chains through `cabundle` to the AWS Nitro Enclaves root,
   whose DER SHA-256 is
   `641a0321a3e244efe456463195d606317ed7cdcc3c1756e09893f3c68f79bb5b`. Pin
   that value; never trust the root the document brings because it is there.
   Every certificate is valid at the document's time.
3. PCR0, PCR1 and PCR2 equal `status.enclaveMeasurements`, and none is all
   zeros (a debug enclave's are).
4. The `nonce` is the one you sent, so an old document cannot be replayed.
5. If you will encrypt to the enclave, use the `public_key` in the document
   and no other.

AWS describes the format in
[Verifying the root of trust](https://docs.aws.amazon.com/enclaves/latest/user/verify-root.html).
The signature is ECDSA P-384, chosen by AWS, and is not post-quantum.

## 11. macOS on EC2 Mac instances

!!! warning "Alpha: macOS is newer than the rest of this class"
    The Mac capability may still change in any release, with a note in that
    release's upgrading guide. What ran against AWS, by hand with v0.7.8 in
    `ca-central-1` on 2026-12-28 and 29: launching a Mac on a host banlieue
    allocated, user data, an AMI with Xcode baked in that built and signed
    (ad hoc) a sample app, power off, power on onto a different host, a
    launch on a scrubbed host, the refusal at `maxHosts`, deletion, and the
    release of both hosts after 24 hours. What has not is under
    [Known limitations](#mac-known-limitations).

A `VirtualMachine` whose `VMClass` maps to `mac2-m2.metal` and whose
`VMImage` is a macOS AMI runs macOS. Such a Mac runs alone on a **Dedicated
Host**, which banlieue allocates, reuses and releases: nobody allocates one by
hand. It suits individual machines that build, test and sign an app
(more details [here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0196-mac-instances-on-ec2-dedicated-hosts.md)).
The complete set of objects is
[`examples/42-virtualmachine-ec2-mac.yaml`](https://github.com/firestoned/banlieue/blob/main/examples/42-virtualmachine-ec2-mac.yaml).

### What a Mac costs

**AWS bills the host, not the instance, and for at least 24 hours from its
allocation.** Creating a `VirtualMachine` can start that bill. Deleting it a
minute later does not end it.

On-Demand, `mac2-m2` in `ca-central-1` was US$0.979 an hour when this was
written (2026-12); check AWS's current price. Before EBS:

| The `VirtualMachine` is | Each Mac costs about |
| --- | --- |
| Deleted within a day | US$23.50, the 24-hour minimum |
| Kept running all month | US$715 |
| `PoweredOff` | Nothing, once its host is released |

- **Prefer one long-lived Mac to one per build.** Every stop, power off and
  delete makes AWS wipe ("scrub") the host: 1 h 39 min and 1 h 43 min in our
  runs, up to 4.5 hours by AWS's documentation. The host is not billed
  meanwhile, but nothing can start on it. A delete followed by a create
  therefore uses a second host, with its own 24-hour minimum, or waits at
  `maxHosts`.
- **`PoweredOff` saves nothing in a host's first 24 hours.**
- **A `VirtualMachine` created as `PoweredOff` is still launched once**, then
  stopped, so it costs a host too.

### Set it up (operator)

1. **Decide how many hosts you will pay for.** That number is
   `spec.connection.ec2.maxHosts` on the `Provider`, and nothing is allocated
   while it is unset or 0. It counts every host the `Provider` holds, in use,
   empty or being scrubbed. It is one limit for the whole `Provider`, not per
   user: anyone who can create a `VirtualMachine` of a Mac class there can use
   all of it. With 1, a Mac that is stopped and started, or replaced, waits
   for the scrub; with 2, it usually does not.
2. **Raise the AWS quota `L-B90B5B66`** ("Running Dedicated mac2-m2 Hosts",
   0 by default) in the region to the same number, and no higher. `maxHosts`
   is enforced by banlieue; the quota is the limit AWS enforces.
3. **Attach the IAM policy** `iam/runtime/provider-mac.json` to the provider
   role, and render the permissions boundary again if it predates Mac support
   ([Mac Dedicated Hosts](https://github.com/firestoned/banlieue/blob/main/deploy/provider-ec2/README.md#mac-dedicated-hosts-setup-and-runtime)).
   It allows one `mac2-m2.metal` host per call, tagged as this `Provider`'s,
   and releasing only those.
4. **Map a class** and give each Mac zone a network target. `ca-central-1`
   offers the type in `ca-central-1a` and `ca-central-1b` only.

    ```yaml
    spec:
      connection:
        endpoint: https://ec2.ca-central-1.amazonaws.com
        ec2:
          region: ca-central-1
          roleArn: arn:aws:iam::111122223333:role/banlieue-provider
          maxHosts: 2
      capabilities:
        instanceSizes:
          - vmClass: mac-m2
            size: mac2-m2.metal
        storageClasses:
          - name: mac-ssd
            target:
              volumeType: gp3
              iops: "10000"       # what AWS recommends for a Mac
              throughput: "400"   # MiB/s
    ```

5. **Watch what is held.** The `Provider`'s `DedicatedHosts` condition counts
   the hosts and names the next release; the gauge
   `banlieue_ec2_dedicated_hosts` has them by `state` (`in_use`, `empty`,
   `scrubbing`, `other`, `unseen`).

    ```sh
    kubectl get provider ec2-mac -n banlieue-system \
      -o jsonpath='{.status.conditions[?(@.type=="DedicatedHosts")].message}'
    ```

An empty host is released by itself one minute after its 24 hours, with no
machine or person involved. Until then a new Mac in the same zone reuses it.

### Bake an AMI with Xcode

AWS's macOS AMIs have no Xcode, and banlieue neither builds nor publishes
macOS images. Make the AMI with your own credentials, never with banlieue's
role:

1. **Copy AWS's macOS AMI into your account and tag it** for the `Provider`.
   The launch policy refuses an AMI the account does not own or tag
   ([section 4](#4-tag-what-the-provider-may-use)).

    ```sh
    aws ec2 copy-image --region ca-central-1 --source-region ca-central-1 \
      --source-image-id ami-0123456789abcdef0 --name macos-base --encrypted \
      --tag-specifications \
      'ResourceType=image,Tags=[{Key=banlieue-provider,Value=banlieue-system.ec2-mac}]'
    ```

2. **Boot it** as an ordinary `VirtualMachine` with a class disk large enough
   for Xcode, the simulators and build caches (our runs used 200 GiB).
3. **Install** Xcode and your build agent over SSH, then accept the licence
   and finish the first launch, so that no later Mac has to:

    ```sh
    sudo xcodebuild -license accept
    sudo xcodebuild -runFirstLaunch
    ```

4. **Remove what must not be in an image**: signing certificates and keys,
   Apple account sessions, agent registration tokens.
5. **Create the AMI before deleting the machine**, and keep it private.

    ```sh
    aws ec2 create-image --region ca-central-1 \
      --instance-id i-0123456789abcdef0 --name macos-xcode \
      --tag-specifications \
      'ResourceType=image,Tags=[{Key=banlieue-provider,Value=banlieue-system.ec2-mac}]'
    ```

Name the result as a `Template`, with `osFamily: macos`:

```yaml
apiVersion: banlieue.io/v1alpha1
kind: VMImage
metadata:
  name: macos-xcode
spec:
  osFamily: macos
  osDistribution: macos
  osVersion: "26"
  architecture: arm64
  guestAgent: none
  sources:
    - providerClass: ec2
      kind: Template
      ref: ami-0123456789abcdef0
```

Two things are yours to check: that Apple's licence terms allow your use, and
that the AMI's macOS is new enough for the Xcode version.

### User data

AWS's `ec2-macos-init` runs the user data, not cloud-init: send a script that
starts with `#!`, not a `#cloud-config` document. It runs as root, once per
instance; a run that never finishes is repeated at the next boot. banlieue
sets no EC2 key pair, so put the SSH key in the AMI or here:

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: ios-build-01
  namespace: banlieue-system
data:
  user-data: |
    #!/bin/bash
    set -eu
    install -d -m 700 -o ec2-user -g staff /Users/ec2-user/.ssh
    echo 'ecdsa-sha2-nistp384 REPLACE-WITH-YOUR-PUBLIC-KEY' \
      >> /Users/ec2-user/.ssh/authorized_keys
    chown ec2-user:staff /Users/ec2-user/.ssh/authorized_keys
    chmod 600 /Users/ec2-user/.ssh/authorized_keys
```

Name it in the `VirtualMachine`'s `spec.userData.configMapRef`. The root
volume needs nothing here: AWS's AMI grew it from 100 to 200 GiB by itself
before the user data ran. Growing past the size of an AMI you baked has not
been tried.

**Never write to `/dev/cu.debug-console`**: the write blocks for good, and the
rest of the script with it.

### Keep signing keys out of banlieue

Every process on the Mac can read its user data for as long as the instance
exists, because its metadata endpoint stays on. An AMI is readable by everyone
who may launch it. So put no signing certificate, private key, provisioning
secret or Apple account credential in user data, in a `Secret` a
`VirtualMachine` names, or in the AMI. Let the build system deliver them to
the running Mac for the length of a build, into a keychain it deletes
afterwards.

### What `GuestReady` means on a Mac

`GuestReady=True` has the reason `InstanceReachable`: EC2's instance status
check passed, so macOS booted and answers on the network. It **does not** show
that the user data ran or that the build agent started, because EC2 returns no
console output for a Mac. Check those over SSH or in the build system.

- It is sticky. After a power off and on it is still `True` from the first
  boot, while macOS is still starting.
- The metadata endpoint stays on, unlike on every other instance.
  `ec2-macos-init` waits for it on each boot, up to ten minutes at a time,
  before it hardens SSH and sets up the network. IMDSv2 and a hop limit of 1
  still apply.

**How long it takes.** Measured on 2026-12-28 on `mac2-m2.metal`, macOS 26:

| Step | Time |
| --- | --- |
| Host allocated to launch | 1 s |
| Launch to SSH | 5 min 44 s on the plain AMI, 6 min 52 s with Xcode baked in |
| Launch to user data starting | 6 min 48 s on a first boot |
| `PoweredOff` to stopped | 9 min 20 s |
| `PoweredOn` to SSH, on another host | 5 min 33 s |
| Delete to terminated | about 9 min 30 s |
| Scrub, before the host can be used again | 1 h 39 min and 1 h 43 min |

The time to `GuestReady` has not been measured. Allow 20 minutes, AWS's upper
figure for a launch.

### Power off, power on and delete a Mac

- **`PoweredOff`** stops the Mac, keeps its disk, which is still billed, and
  gives its host back. The host is then scrubbed and released once it is 24
  hours old, if no other Mac takes it.
- **`PoweredOn`** needs a host in the Mac's **own zone**, since its disk
  cannot leave it: a free one, or a new one below `maxHosts`. Otherwise it
  waits as `AwaitingHost`. It is never made again in another zone.
- **Deleting the `VirtualMachine`** deletes the Mac and its disk. The host
  stays with the `Provider` until it can be released.
- **Set `migrationPolicy: never`**, so that a changed placement never
  re-creates a Mac without its disk.

### Delete a `Provider` that holds hosts

Delete its Mac `VirtualMachine`s first. The `Provider` then stays in
`Terminating`, possibly for more than a day, until its last host is released:
the finalizer `banlieue.io/ec2-hosts` keeps it, and the operator keeps its
provider running to do the release. `DedicatedHosts` (`AwaitingHostRelease`)
names the hosts and the next release.

**Never remove that finalizer by hand.** The hosts would go on billing with
nothing left to release them.

### Macs from Git with Flux

[`examples/flux/ec2-mac-resourceset.yaml`](https://github.com/firestoned/banlieue/blob/main/examples/flux/ec2-mac-resourceset.yaml)
is a `ResourceSet` for the [Flux Operator](https://fluxoperator.dev/) that
renders one Mac `VirtualMachine` per input:

```yaml
spec:
  inputs:
    - name: ios-build-01
      power: PoweredOn
  resources:
    - apiVersion: banlieue.io/v1alpha1
      kind: VirtualMachine
      metadata:
        name: << inputs.name >>
        namespace: banlieue-system
      spec:
        classRef: { name: mac-m2 }
        imageRef: { name: macos-xcode }
        placement:
          providerSelector:
            matchLabels: { env: aws-mac }
        desiredPowerState: << inputs.power >>
        migrationPolicy: never
```

- **Change power in Git too.** A change made on the cluster is undone at the
  next reconcile. banlieue itself writes only the status and a finalizer, so
  it never fights Flux over the spec.
- **Removing an input deletes that Mac and its disk**, and so does deleting
  the `ResourceSet`. To protect one, set the annotation
  `fluxcd.controlplane.io/prune: disabled` on the `VirtualMachine`.
- **Keep the `ResourceSet`'s ServiceAccount, Role and RoleBinding until its
  Macs are gone.** They are in a file of their own,
  [`examples/flux/ec2-mac-rbac.yaml`](https://github.com/firestoned/banlieue/blob/main/examples/flux/ec2-mac-rbac.yaml),
  marked so that a Flux `Kustomization` never prunes them.
- **Do not set `fluxcd.controlplane.io/force`.** `classRef` and `imageRef`
  are immutable, and with `force` Flux answers a change to either by deleting
  the Mac and creating another.
- **If the `VirtualMachine` names user data**, the `ResourceSet`'s
  ServiceAccount must be allowed to `get` that `Secret` or `ConfigMap`, or
  admission refuses the machine.

!!! warning "After deleting a `ResourceSet`, check that its Macs are gone"
    If Flux cannot delete a `VirtualMachine` at that moment, for example
    because the ServiceAccount or its Role went first, it only logs the error
    and removes the `ResourceSet` anyway. The Mac then runs on, and bills,
    with nothing managing it. This must end up listing nothing:

    ```sh
    kubectl get virtualmachines -n banlieue-system \
      -l resourceset.fluxcd.controlplane.io/name=mac-builders
    ```

    Delete what is left by hand, then check the `Provider`'s `DedicatedHosts`
    condition: an empty host still bills until its 24 hours are over.

**Flux's built-in health check is not enough for a Mac.** It reads only
`Ready`, `status.observedGeneration` and deletion. A machine banlieue has not
reported on yet counts as healthy, `Ready` means the instance runs and not
that macOS answers, and no failure is ever reported as one: a wait just times
out.

| Phase of the `VirtualMachine` | Built-in check | With the expressions below |
| --- | --- | --- |
| Applied, no status yet | **Ready** | In progress |
| Not scheduled: `MacHostLimitReached` | In progress | In progress |
| Finding, allocating or waiting for a host | In progress | In progress |
| Instance created, `pending` | In progress | In progress |
| Instance running, macOS booting (minutes) | **Ready** | In progress |
| `GuestReady` | Ready | Ready |
| `PoweredOff` asked for, stopping | In progress | In progress |
| Stopped, as asked | Ready | Ready |
| `PoweredOn` again, waiting for a host | In progress | In progress |
| `PoweredOn` again, macOS booting | Ready | **Ready** (`GuestReady` is sticky) |
| Refused, may pass: `ZoneUnavailable`, `QuotaExceeded` | In progress | In progress |
| Refused, needs a person: `CreateRefused`, `InvalidSpec`, `InstanceTerminated`, `MacTypeRequired` | In progress | Failed |

A `ResourceSet` has no field for custom health checks, only `wait`, which uses
the built-in one: leave `wait` unset. Wait in the Flux `Kustomization` that
applies the `ResourceSet` instead. It names each `VirtualMachine` under
`healthChecks` and carries the expressions
([`examples/flux/ec2-mac-kustomization.yaml`](https://github.com/firestoned/banlieue/blob/main/examples/flux/ec2-mac-kustomization.yaml)):

```yaml
spec:
  timeout: 45m          # 5h if it may have to wait for a scrub
  healthCheckExprs:
    - apiVersion: banlieue.io/v1alpha1
      kind: VirtualMachine
      failed: >-
        status.conditions.exists(c, c.status == 'False' && (
          (c.type == 'InfrastructureReady' &&
            c.reason in ['InstanceTerminated', 'InvalidSpec', 'CreateRefused']) ||
          (c.type == 'Scheduled' &&
            c.reason in ['InstanceSizeUnmapped', 'MacTypeRequired', 'MacImageRequired'])))
      current: >-
        status.conditions.exists(c, c.type == 'Ready' && c.status == 'True') &&
        (spec.desiredPowerState == 'PoweredOff' ||
          status.conditions.exists(c, c.type == 'GuestReady' && c.status == 'True'))
```

Flux's default timeout is too short for a Mac. A wait that times out changes
nothing on the Mac: its launch goes on, and Flux checks again. Give Macs a
`Kustomization` of their own, since it applies nothing else while it waits.
The table was checked offline with the health-check libraries of Flux
Operator v0.66.0; no Mac has been launched through Flux yet.

### Mac troubleshooting

| Where | Reason | What to do |
| --- | --- | --- |
| `VMImage` row | `AmiOsFamilyMismatch` | The AMI is macOS and `osFamily` is not `macos`, or the reverse |
| `VMImage` row | `AmiArchitectureUnsupported` | An Intel macOS AMI. Use an Apple silicon one |
| `VirtualMachine` `Scheduled` | `MacTypeRequired` | Map the class to `mac2-m2.metal` in `instanceSizes`, and give a zone that offers it a network target |
| `VirtualMachine` `Scheduled` | `MacImageRequired` | The class is a Mac and the image is not macOS. This is refused before it costs a host |
| `VirtualMachine` `Scheduled` | `MacHostLimitReached`, or `NoFailureDomainMatched` with "no Dedicated Host for a Mac" | Every allowed host is in use or being scrubbed. It goes on by itself when one is free. Otherwise power off or delete a Mac, or raise `maxHosts` and the quota |
| `VirtualMachine` `Scheduled` | `NitroTpmUnsupported` | A Mac has no NitroTPM: drop `tpmEnabled` from the class |
| `VirtualMachine` `Scheduled` | `InfraBuildFailed` | Often the user data: its `Secret` or `ConfigMap` is missing, or its key is not `user-data` and `key` is not set. The message says which |
| `EC2Machine` `HostAssigned` | `AllocatingHost` | Normal, for seconds |
| `EC2Machine` `HostAssigned` | `HostScrubbing` | At `maxHosts`, and a host in the zone is being wiped. Wait up to 4.5 hours, or raise `maxHosts` |
| `EC2Machine` `HostAssigned` | `AwaitingHost` | At `maxHosts` with every host in use, `maxHosts` is unset or 0, the `Provider` is being deleted, or EC2 refused a host. The message says which |
| `EC2Machine` `VMCreated` | `QuotaExceeded` | The host quota `L-B90B5B66` is below `maxHosts`, or something else in the account holds hosts: banlieue sees only its own |
| `EC2Machine` `VMCreated` | `ZoneUnavailable` | AWS has no Mac to give in that zone. banlieue tries the other zone if the placement allows it |
| `EC2Machine` `VMCreated` | `CreateRefused` | Often IAM: `provider-mac.json` is not attached, the boundary is older than it, or the AMI or security group is not tagged |
| `VirtualMachine` `GuestReady` | `AwaitingGuest` after 20 minutes | Read the message. If it says the status check could not be read, `ec2:DescribeInstanceStatus` is missing: attach the current `provider-mac.json` and render the boundary again. Versions up to v0.7.8 never report a Mac ready |
| `EC2Machine` `Ready` | `InstanceTerminated` | The Mac was terminated outside banlieue. Delete the `VirtualMachine` |
| `Provider` `DedicatedHosts` | `HostsUnreadable` | No host is released while this lasts. The message has the error: often `ec2:DescribeHosts` |
| `Provider` `DedicatedHosts` | `HostsHeld` with "release failed" | EC2 refused the release. banlieue tries again on each pass; the message has EC2's reason |
| `Provider` `DedicatedHosts` | `HostsHeld` with "gave no allocation time" | banlieue never releases a host whose age it does not know. Release it in the AWS console |

The console commands of the other instances do not help: EC2 returns no
console output or screenshot for a Mac. Use SSH.

### Mac: known limitations { #mac-known-limitations }

- **Not yet run against AWS:** the end-to-end suite (`make ec2-mac-e2e`),
  `GuestReady` turning `True` through banlieue, a launch through Flux, signing
  with a real Apple certificate, and AWS's own refusals (no Mac in a zone, the
  host quota reached).
- **One type, `mac2-m2.metal`.** `provider-mac.json` and the boundary allow no
  other, and it is the only one `ca-central-1` offered in December 2026.
- **No TPM**, so no sealing and no attestation, and no Nitro Enclave.
- **FileVault must stay off**: it stops the instance from booting. The root
  volume is encrypted by EBS instead.
- **No warm pools.** A `VirtualMachinePool` of Macs is untested and each member
  would hold a host.
- **One `maxHosts` per `Provider`**, with no limit per user or namespace. Give
  a team its own `Provider` to give it its own limit.
- **Hosts allocated outside banlieue are never used**, counted or released.

## When federation is not possible

Federation (sections 2 to 5) is the way to run this provider, and the one the
rest of this page describes. Use the static key fallback only where it cannot
work for your cluster: no public ServiceAccount issuer, and an AWS account
whose organisation issues IAM access keys instead of letting you register an
IAM OIDC provider or a role that trusts the cluster (more details
[here](https://github.com/firestoned/banlieue/blob/main/docs/adr/0185-ec2-static-access-key-fallback-where-federation-is-unworkable.md)).

A long-lived key is a weaker credential than a fifteen-minute session. It does
not expire and it sits in a Kubernetes `Secret`. banlieue cannot narrow what it
may do, except that naming a role makes the key a means to assume that one
role. Move to federation as soon as the cluster can.

### The `Provider`

`connection.credentialsRef` names a `Secret` in the `Provider`'s namespace and
is what selects this fallback. Whether `ec2.roleArn` is also set picks one of
three modes:

| Mode | `credentialsRef` | `ec2.roleArn` | What happens |
| --- | --- | --- | --- |
| Web identity (federation) | unset | required | The projected ServiceAccount token is exchanged for a session of the role |
| Key signs directly | set | unset | The key's own identity signs EC2 and Service Quotas requests; no STS call |
| Key assumes a role | set | set | The key calls `sts:AssumeRole` on `roleArn`; the session signs requests and is refreshed before it ends |

Neither `credentialsRef` nor `roleArn` is refused at admission and is
`ConnectionInvalid` if it gets past it. Nothing else selects the mode: there is
no flag and no environment variable. `publisher` with
`credentialsRef` needs `roleArn` too. The request endpoints are pinned to the region's own AWS
names (or its VPC endpoints) exactly as in federation, so a signed request goes
only to AWS.

A key that signs directly:

```yaml
apiVersion: banlieue.io/v1alpha1
kind: Provider
metadata:
  name: ec2-cc
  namespace: banlieue-system
spec:
  providerClassRef:
    name: ec2
  connection:
    endpoint: https://ec2.ca-central-1.amazonaws.com
    credentialsRef:
      name: ec2-cc-access-key
    ec2:
      region: ca-central-1
      # No roleArn: the key signs directly. stsEndpoint and the session fields are refused.
  # capabilities: as in section 5
```

A key that assumes the project's role (the shape for an account whose cloud
team issues a user key that may only assume a role):

```yaml
apiVersion: banlieue.io/v1alpha1
kind: Provider
metadata:
  name: ec2-cc
  namespace: banlieue-system
spec:
  providerClassRef:
    name: ec2
  connection:
    endpoint: https://ec2.ca-central-1.amazonaws.com
    credentialsRef:
      name: ec2-cc-access-key
    ec2:
      region: ca-central-1
      roleArn: arn:aws:iam::111122223333:role/banlieue-provider
      roleSessionName: banlieue-ec2-cc          # optional; default <namespace>.<name>
      externalId: banlieue-project-token        # optional; only if the role's trust policy requires it
      sessionDurationSeconds: 900               # optional; 900 to 43200, default 900
      # stsEndpoint: https://sts.ca-central-1.amazonaws.com   # optional; pinned like the EC2 endpoint
  # capabilities: as in section 5
```

For the assumed-role mode:

- **Trust policy.** The role's trust policy must name the key's IAM user as
  `Principal` for `sts:AssumeRole`. Without that, AWS refuses the call.
- **`externalId`.** Set it only if the role's trust policy has an
  `sts:ExternalId` condition, and then it must match that value. Omit it
  otherwise. It is not a secret.
- **`roleSessionName`.** CloudTrail records it as who acted. Unset, the
  provider uses `<namespace>.<name>` of the `Provider`. It takes 2 to 64
  characters of letters, digits and `_ + = , . @ -`.
- **`sessionDurationSeconds`.** 900 to 43200. The role's own maximum session
  duration applies as well; a value above it is refused by AWS.
- **`stsEndpoint`.** The region's STS name or a VPC endpoint of it, as for
  federation. Admission pins it, because the signed call goes there.
- `roleSessionName`, `externalId` and `sessionDurationSeconds` are refused
  unless `credentialsRef` and `roleArn` are both set.

A bad or revoked key, or an `AssumeRole` that AWS refuses (for example the
trust policy does not name the key's user, or `externalId` does not match),
makes the `Provider` `Ready=False` with reason `Unauthorized` and the AWS error
code. A session name or `externalId` that breaks STS's rules is
`ConnectionInvalid`.

### The Secret

The `Secret` carries these keys:

| Key | Required | What it is |
| --- | --- | --- |
| `accessKeyId` | yes | The access key ID |
| `secretAccessKey` | yes | The secret access key |
| `sessionToken` | no | Only for a key the cloud team issues as a temporary session |

Create it without putting the key in a file, in your shell history or on a
command line. Read each value from the terminal with `read -s`, which neither
echoes nor records it, and hand it to `kubectl` through process substitution:

```sh
read -rs -p 'access key ID: ' AWS_KEY_ID; echo
read -rs -p 'secret access key: ' AWS_KEY_SECRET; echo
kubectl -n banlieue-system create secret generic ec2-cc-access-key \
  --from-file=accessKeyId=<(printf '%s' "$AWS_KEY_ID") \
  --from-file=secretAccessKey=<(printf '%s' "$AWS_KEY_SECRET")
unset AWS_KEY_ID AWS_KEY_SECRET
```

Never commit the `Secret`, and never put it in a GitOps repository. If the site
runs an external secrets operator, let it create the `Secret` from the secret
store instead. Turn on etcd encryption at rest for the cluster, and keep the
`Secret` out of unencrypted backups.

Whoever sets `credentialsRef` must be allowed to `get` that `Secret`
(`deploy/admission/provider-credentialsref-authorization.yaml`). The operator
renders a `Role` for the provider that reads only that one `Secret`; the shared
provider `ClusterRole` still grants no `Secret` access.

### Rotation and revocation

The provider reads the `Secret` again on every reconcile and keeps its session
only while the key is unchanged, so a rotated key takes effect without a
restart: write the new values into the same `Secret`. (Up to v0.7.8 it asked
STS for a new session on every reconcile, about 5 to 50 times a minute.) Rotate on the cloud team's schedule. The message never carries the
key. To end a key's use, the cloud team deactivates it in IAM; the key itself
has no expiry. With `roleArn`, a session already issued lasts until it ends
(900 s by default).

### What the identity needs

The key is an IAM identity of the cloud team's, and its policy is the one
banlieue has no say over. Without `roleArn`, give it the runtime policy in
[`deploy/provider-ec2/iam/runtime`](https://github.com/firestoned/banlieue/tree/main/deploy/provider-ec2/iam/runtime)
(and the bootstrap files for the resources the site creates), and nothing more.
The permissions boundary and source binding of section 3 apply only if the
cloud team attaches them to that identity. With `roleArn`, the runtime policy
goes on the role, the key's user needs only `sts:AssumeRole` on it, and the
role's boundary and source binding apply to the session as in federation.

### What changes

- **Publishing needs `roleArn`.** A `Url` `VMImage` publishes as in
  federation (section 7) when the `Provider` sets `credentialsRef`, `roleArn`
  and `publisher`. The key never reaches the publish Job: for each Job the
  provider calls `sts:AssumeRole` on `publisher.roleArn` with the key, with an
  inline session policy that allows only the staging bucket, VM Import, image
  registration and deregistration, tagging, and (with a `kmsKeyId`) the key
  grants. The Job receives that session as environment variables, lasting
  `publisher.sessionDurationSeconds` (default one hour; it cannot refresh, so
  it must outlast the upload and import). The publisher role's trust policy
  must let the key's IAM user assume it (and carry the `externalId` condition
  when the `Provider` sets one), instead of trusting the Job's ServiceAccount.
  Anyone who can read Jobs or Pods in `banlieue-imagebuild` can read a live
  session; it expires and is narrower than the role. With a key and no
  `roleArn`, `publisher` is refused: publish by other means and use a
  `Template` source (section 6).
- **The class must be managed.** The operator renders the provider's `Role`
  only for a `ProviderClass` whose `deployment` is not `External`; an `ec2`
  class declared `External` runs no pod and has no `Role`, so it cannot read
  the `Secret`.
- Everything else (failure domains, instances, power, delete, pools) behaves as
  in federation.

## Status, conditions and reasons

### Failure domains

Each failure domain the `Provider` publishes has `name`
`<provider>-<zone name>` (cut to 63 characters with a hash suffix), the
labels `name` and `zone` beside the `Provider`'s own, the storage classes
whose target names a `volumeType` and the network classes whose target
names a `subnetId` and `securityGroupIds`, and `attributes.raw`:

| Key | Value |
| --- | --- |
| `zone` | The account's zone **name**, copied into `EC2Machine.spec.zone` |
| `zoneId` | The zone ID, the same in every account |
| `region`, `endpoint` | From the `Provider` |
| `vmClasses` | The `VMClass`es whose mapped type is offered in the zone |
| `tpmVmClasses` | Those whose type supports NitroTPM 2.0 and UEFI boot |
| `amd64VmClasses`, `arm64VmClasses` | Those whose type runs `x86_64` or `arm64` |
| `macVmClasses` | Those whose type is a Mac. Only a macOS image is placed on them |

A zone EC2 reports `unavailable` or `impaired` publishes no failure domain.
**`capacity.cpus`** is the On-Demand vCPU **headroom**: for each mapped type
offered in the zone, its family's quota from Service Quotas
(`GetServiceQuota`) less the vCPUs of every On-Demand instance in the region
counted against it (banlieue's or not); the smallest across the zone's
types. Quotas are regional, so every zone repeats the figure and the
scheduler counts it once per `Provider`. A zone whose types have no known
quota code publishes no `capacity` (unbounded to the scheduler), a quota read
that fails publishes none and says why, and EC2's own refusal
(`QuotaExceeded`) is still reported on the machine.

### `Provider`

| `Ready` | Reason | Meaning |
| --- | --- | --- |
| `True` | `Reconciled` | Every mapped type and declared class is usable in some zone |
| `False` | `CapabilitiesIncomplete` | A mapped type is offered in no zone, or a storage or network class has no usable target in any zone. The message lists each |
| `False` | `Throttled` | EC2 throttled the read; the last failure domains are kept |
| `False` | `Unauthorized` | STS refused the token exchange or the key's `AssumeRole`, the key itself was refused, or EC2 refused the action. The message carries the AWS error code |
| `False` | `ConnectFailed` | EC2 or STS could not be reached, or answered with an error. No failure domains are published |
| `False` | `ConnectionInvalid` | `spec.connection.ec2` is missing or breaks a rule in section 5, or it sets neither `roleArn` nor `credentialsRef`, or it sets `roleSessionName` or `externalId` without both `credentialsRef` and `roleArn`, or the session name or external ID breaks STS's rules, or the Secret `credentialsRef` names is missing a key. No failure domains are published |

### `VMImage`

A `Template` source's row:

| Reason | Meaning |
| --- | --- |
| `Reconciled` | The AMI was read and recorded; the row is ready |
| `InvalidRef` | `ref` is not an AMI ID (`ami-` and 8 or 17 hex digits) |
| `UnsupportedSourceKind` | A source kind other than `Template` or `Url` |
| `AmiNotFound` | EC2 does not know the AMI, or the provider role may not see it |
| `AmiNotAvailable` | The AMI's state is not `available` (`pending`, `failed`, `deregistered`) |
| `AmiNotEbsBacked` | Instance-store backed; banlieue launches EBS only |
| `AmiArchitectureUnsupported` | Not `x86_64`, `arm64` or `arm64_mac` (macOS on Apple silicon). Intel macOS AMIs are refused |
| `AmiOsFamilyMismatch` | The AMI is macOS and `spec.osFamily` is not `macos`, or the reverse |
| `AmiRootDeviceInvalid` | The root device name is not a `/dev/` name |
| `AmiDescribeFailed` | EC2 refused `DescribeImages` (policy, credentials, a malformed ID) |
| `AmiUnverified` | The AMI could not be read yet (throttled, EC2 or the network failing) and no earlier reading exists. A row already ready stays ready through such failures |

A `Url` source's row:

| Reason | Meaning |
| --- | --- |
| `Reconciled` | The AMI for the current build exists, is `available` and is banlieue's |
| `PublisherNotConfigured` | The `Provider` declares no `connection.ec2.publisher` |
| `PublishNotEnabled` | The provider was started without a publish image |
| `BuildPending` / `BuildFailed` | The image builder has not built the source yet, or failed |
| `BuildKindUnsupported` | The shared build is an ISO |
| `LookupFailed` | The AMI could not be looked up |
| `ExistingName` | An AMI of this name exists that banlieue did not publish; it is used as it is |
| `ImagePending` | The AMI exists and is not `available` yet |
| `Publishing` | A publish Job is making the AMI (during a rebuild, the old AMI's row stays ready) |
| `PublishFailed` | The publish Job failed; it is retried 10 minutes after the failure. The message carries its last error. In v0.7.9 and earlier a slow uplink is a common cause: a 64 MiB part that took over 60 s was not retried. Publish one image at a time there |

### `EC2Machine`

Three conditions:

- **`Ready`**: `True` (`InstanceReady`) once the instance exists, has run,
  and is at its desired power state. Otherwise `False` with `Creating`
  (`RunInstances` returned, the instance is not visible yet),
  `InstancePending`, `AwaitingPowerState`, `InstanceTerminated`,
  `Throttled`, `AwsError`, `InvalidSpec`, or a create failure reason below.
- **`GuestReady`**: `True` (`GuestReportedReady`) once the console carries
  this instance's ready line; `False` with `AwaitingGuest` before that, or
  `ReadyLineMismatch` when a ready line names another instance. On a Mac,
  `True` (`InstanceReachable`) once the instance status check passes. Sticky
  once `True` (`status.guestInstalled`).
- **`VMCreated`**: `True` (`InstanceExists`) once `RunInstances` returned or
  an instance was adopted. `False` after a refused create, with
  `ZoneUnavailable` (`InsufficientInstanceCapacity`, or the type not offered
  in the zone), `QuotaExceeded`, `CreateRefused` (anything else EC2 or the
  role's policy refused) or `ForeignResource` (the stored instance ID names
  an instance not tagged as this machine's; it is never touched).

An enclave machine also has **`EnclaveRunning`**
([section 10](#what-the-machine-reports)).

A Mac also has **`HostAssigned`**: `True` once a Dedicated Host is recorded in
`status.hostID`, otherwise `False` with `AllocatingHost`, `HostScrubbing` (at
`maxHosts`, and a host in the zone is being scrubbed: about 1 h 40 min each
time on `mac2-m2.metal` in our runs, up to 4.5 hours by AWS's documentation) or
`AwaitingHost` (at `maxHosts`, and no host for it is free). A host that refuses
the launch or the start stays assigned, with `Ready=False`, `AwaitingHost` and
EC2's words, and is tried again every 15 seconds. It is given up only when
EC2's list of hosts shows why (taken, being scrubbed, released, or of another
type or zone), so a passing refusal never buys a second host. `PoweredOff` keeps the disk
and gives the host back; `PoweredOn` waits for any free host in the same zone.
Every stop, power off or delete scrubs the host, so a new Mac needs another
host, or that wait ([What a Mac costs](#what-a-mac-costs)).

A refused create waits 5 minutes before it is retried in place, doubling
with each consecutive failure (`status.createFailures`) to at most an hour.
A change to the `EC2Machine`'s spec retries at once. Throttling and
transient AWS errors are retried after 30 s.

### A zone that refuses the instance

`ZoneUnavailable` is re-placed by `banlieue-controller`, exactly as on Azure
(see [A zone that refuses the VM](azure.md#a-zone-that-refuses-the-vm)): the
zone is recorded in the `VirtualMachine`'s `status.placementFailures` and
excluded for 5 minutes (doubling, at most an hour), the machine is scheduled
again without it, and if another placement fits the `EC2Machine` is deleted
and recreated there (`PlacementValid=False`, reason `ZoneUnavailable`;
`Ready=False`, reason `ReplacingAfterAllocationFailure`). The new zone means
a new client token, so EC2 does not answer with the refused request. A
machine that has provisioned is never moved this way.

The refusal also counts for every other VM of that instance type: the
provider adds the zone and type to its `Provider`'s `status.zoneSkips`, and
new placements of any `VMClass` mapped to that type avoid the zone while the
skip lasts (5 minutes, growing to an hour on repeated refusals), exactly as
on Azure (see [The refusal is news for every VM of that size](azure.md#a-zone-that-refuses-the-vm)).
It is a preference: with no other zone that fits, the scheduler still places
there. The provider writes only that field, under its own field manager
(`banlieue.io/provider-ec2-zone-skips`).

**A machine's zone is immutable.** `EC2Machine.spec.zone` and
`spec.failureDomain` carry `self == oldSelf` rules, so the API server refuses
a change to an existing machine: a machine is placed once, and every move
deletes it and creates a new one. The controller also keeps an existing
machine's `Provider` and failure domain while the `VirtualMachine`'s own
placement is not yet readable.

### Scheduling reasons on the `VirtualMachine`

`Scheduled=False` names the reason when it is the only cause:

| Reason | Meaning |
| --- | --- |
| `InstanceSizeUnmapped` | The `VMClass` has no `instanceSizes` entry on any candidate `Provider` |
| `InstanceTypeNotOffered` | The class's instance type is offered in no candidate zone (`vmClasses`) |
| `ArchitectureMismatch` | The class's instance type does not run the image's architecture (`amd64VmClasses`, `arm64VmClasses` against the AMI's recorded architecture, else `VMImage.spec.architecture`) |
| `NitroTpmUnsupported` | A `tpmEnabled` class on an instance type without NitroTPM (`tpmVmClasses`) |
| `AmiTpmUnsupported` | A `tpmEnabled` class on an AMI recorded without `TpmSupport=v2.0` and `BootMode=uefi` |
| `NitroEnclavesUnsupported` | A `nitroEnclave` class on a type without Nitro Enclaves (`enclaveVmClasses`), or on one the enclave does not fit beside its parent. When a zone the machine's selectors allow refuses it for another reason, the reason is `NoFailureDomainMatched` and the message names each cause |
| `EnclaveImageWithoutEnclave` | The image has an `enclaveImage` and the class has no `nitroEnclave`, so the EIF would never start. `NoFailureDomainMatched` in the same case as above |
| `TrustedBootUnsupported` | The image sets `trustedBoot` |
| `MacTypeRequired` | The image is macOS and the class's type is not a Mac in any candidate zone (`macVmClasses`) |
| `MacImageRequired` | The class's type is a Mac and the image is not macOS |
| `MacHostLimitReached` | No Mac host is free and no more may be allocated (`maxHosts` or the AWS host quota). The message counts the hosts held. When a zone the machine's selectors allow refuses it for another reason, the reason is `NoFailureDomainMatched` and the message says "no Dedicated Host for a Mac" |
| `ImageNotReady` | The image's row is not ready on any candidate `Provider` (see the row's reason) |

## Troubleshooting

`GetConsoleOutput` is the first place to look when an instance boots but
never reports: `aws ec2 get-console-output --region <region> --instance-id <id> --latest --output text`.

| Symptom | Cause |
| --- | --- |
| `Provider` `Ready=False`, `Unauthorized`; STS answers `InvalidIdentityToken` or `AccessDenied` on `AssumeRoleWithWebIdentity` | The role's trust policy does not match the token: the subject is not the provider's ServiceAccount (compare with `kubectl get sa -l banlieue.io/provider=<name>`), the audience is not `sts.amazonaws.com`, or the IAM OIDC provider's URL is not the token's issuer. STS cannot fetch the issuer's documents, or the published JWKS is stale after a key rotation: republish it |
| `Provider` `Ready=False`, `Unauthorized` naming an EC2 action | The `banlieue-provider` role lacks the grant, the permissions boundary is missing an action, or the source binding refuses the call because it came from neither the site's egress nor its VPC endpoint |
| `Provider` `Ready=False`, `CapabilitiesIncomplete` | A mapped type is offered in no zone of the region, or a storage or network class names no `volumeType`, `subnetId` or `securityGroupIds` in any usable zone. The message lists each |
| Admission refuses the `Provider` | `connection.ec2` missing, neither `roleArn` nor `credentialsRef`, `publisher` with a `credentialsRef`, `stsEndpoint` with a `credentialsRef` and no `roleArn`, `roleSessionName`, `externalId` or `sessionDurationSeconds` without both, a `sessionDurationSeconds` outside 900 to 43200, an `endpoint` or `stsEndpoint` that is not the region's own AWS name or VPC endpoint, an `ekTrustBundle`, or a governance rule on `tags` (section 5) |
| `Scheduled=False`, `InstanceSizeUnmapped` | Map the class in `capabilities.instanceSizes` |
| `Scheduled=False`, `InstanceTypeNotOffered` | The type is not offered in any zone the placement allows. Map another type, or another type per zone with `instanceSizes[].perZone` |
| `Scheduled=False`, `ArchitectureMismatch` | An `arm64` type for an `amd64` image, or the reverse. Map a type of the image's architecture, or use an image of the type's |
| `Scheduled=False`, `NitroTpmUnsupported` | A `tpmEnabled` class on a type without NitroTPM. Map a type that supports it (`NitroTpmSupport` in `describe-instance-types`) |
| `Scheduled=False`, `AmiTpmUnsupported` | A `tpmEnabled` class on an AMI registered without `TpmSupport=v2.0` and `BootMode=uefi`. These are fixed at registration: register a new AMI, or publish from a `Url` source with `tpmEnabled` or `firstBootSealing` |
| `Scheduled=False`, `TrustedBootUnsupported`, or admission refuses the `VMImage` naming `trustedBoot` | UEFI Secure Boot is not offered on EC2 in v1. Drop `trustedBoot` from the image |
| `Scheduled=False`, `NitroEnclavesUnsupported` | Map the class to a type that supports enclaves, and leave the parent one full core and 1 GiB ([section 10](#the-class)) |
| `VMImage` build refused, `EnclaveImageRefused` | The `enclaveImage` is an index, holds anything but the one EIF file, or is for another architecture. The message says which |
| `VMImage` build waiting, `EnclaveImageUnavailable` | The `enclaveImage` could not be pulled: wrong digest, a repository that cannot be read anonymously, or the registry failing. It is retried |
| `GuestReady=False`, `AwaitingGuest`, on an enclave machine | The guest refused the enclave; the console names the reason. `ParentMemoryFloor`, `NotEnoughCores` and `NotWholeCores`: the class asks too much of the type. `EifTooLarge`: give the enclave four times the EIF's size. `HeartbeatTimeout`: the EIF did not boot |
| `EnclaveRunning=False`, `EnclaveStopped` | The enclave ended; the message carries the guest's word (`EnclaveExited`: the application returned or crashed; `OomKill`: the parent ran out of memory). Reboot or replace the machine |
| `VMImage` row `AmiNotFound` | Wrong AMI ID or region, or the provider role cannot see it (an AMI shared from another account is refused by the launch policy anyway: the account must own it) |
| `VMImage` row `AmiNotAvailable`, `AmiNotEbsBacked`, `AmiArchitectureUnsupported`, `AmiRootDeviceInvalid` | The AMI itself is unusable: still `pending` or deregistered, instance-store backed, or of an unsupported architecture or root device |
| `VMImage` row `AmiDescribeFailed` | `DescribeImages` refused: the provider role lacks it, or the source binding refused the call |
| `VMImage` row `PublisherNotConfigured` or `PublishNotEnabled` | No `connection.ec2.publisher` on the `Provider`, or the provider has no publish image (see [What it needs](#what-it-needs)) |
| `VMImage` row `PublishFailed` | The publish Job failed; its log and the row's message carry the error. Common causes: the staging bucket policy or the VM Import role's trust, a missing `iam:PassRole`, an extra tag key not in the publisher's allowed list |
| `Ready=False`, `Unauthorized`, naming an `ec2:` action IAM refuses | The role (or the key's user) lacks that action, or its policy has just changed and IAM has not caught up: wait a minute or two. The message leaves out IAM's console link and authorization ID, which change on every call; the provider's log has them. Up to v0.7.8 they were in the message, and the provider retried about 200 times a minute until the refusal ended |
| `VMCreated=False`, `CreateRefused`, `UnauthorizedOperation` | The launch policy refused it: the security group or AMI is not tagged `banlieue-provider=<namespace>.<name>`, the subnet is in another account, an extra tag key is not in the policy's allowed list, or a KMS key the role may not use |
| `VMCreated=False`, `ZoneUnavailable` | No capacity for the type in that zone, or the type is not offered there. The controller moves the machine to another zone when its placement allows; otherwise it retries in place with the back-off |
| New VMs of one instance type avoid a zone that has capacity again | The zone is in the `Provider`'s `status.zoneSkips` for that type: it refused a create in the last few minutes (at most an hour). It is a preference and expires on its own; nothing needs doing |
| `VMCreated=False`, `QuotaExceeded` | The account's vCPU or instance quota. Raise it in Service Quotas, or delete machines |
| `VMCreated=False`, `ForeignResource` | The stored instance ID names an instance not tagged as this machine's. It is never stopped or terminated; check who changed its tags |
| `Ready=False`, `InstanceTerminated` | The instance was terminated outside banlieue. Delete the `VirtualMachine` (or let the pool replace the member) |
| `GuestReady=False`, `AwaitingGuest`, for minutes | The image writes no ready line (no guest layer, see [What the image must do](#what-the-image-must-do)), the console log level hides it (`kairos-splash.service` not masked), `console=ttyS0` is missing, or first boot is slow. Read the console output |
| A Mac is not scheduled, waits for a host, or never turns `GuestReady` | See [Mac troubleshooting](#mac-troubleshooting) |
| `GuestReady=False`, `ReadyLineMismatch` | The console carries a ready line for another instance (a disk cloned from another instance). It is never taken; rebuild the image from source |
| The instance boots but ignores its user data | The image does not read user data over IMDSv2, reads it after it reports ready, or the user data is not a `#cloud-config` document. IMDS is turned off after `GuestReady`, so a later read fails by design |
| `Ready=False`, `Throttled` | EC2 throttles per account and API. The client retries with jittered back-off; the next pass waits 30 s. Spread bursts |
| `Ready=False`, `InvalidSpec` | The `EC2Machine` spec broke a rule (`Suspended`, an identifier of the wrong shape, user data over 16,384 bytes) |

## Security notes

- With the static key fallback the key is long-lived, held in memory after
  one `Secret` read, and a stolen copy works until the cloud team deactivates
  it. Without `roleArn` it can do whatever its own policy allows. With
  `roleArn` it can only call `sts:AssumeRole` on that one role, so the role's
  trust policy, policy, maximum session duration and `externalId` bound what a
  thief can do; the session the provider holds lasts 900 s by default.
  Federation does not have the long-lived exposure.
- The STS session the provider obtains lasts 900 s and the ServiceAccount
  token that buys it 600 s; both are held in memory only. A copied session
  is useful for at most fifteen minutes, and with the default source
  binding only from the site's own egress or VPC endpoint. The incident
  step that ends every session of a role is in
  [`deploy/provider-ec2/README.md`](https://github.com/firestoned/banlieue/blob/main/deploy/provider-ec2/README.md).
- IMDS is turned off once the guest is ready, so a process in the guest
  cannot read the user data (which may carry a join secret) afterwards. A Mac
  is the exception: its metadata endpoint stays on, so keep secrets out of its
  user data.
- The EK public keys come from the EC2 API, host-side, never from the guest.
  On EC2 there is no EK certificate: the key itself is the anchor, and only
  an EC2 provider identity may set or change it
  (`deploy/admission/ec2machine-attestation-keys.yaml`).
- The provider offers the post-quantum hybrid X25519MLKEM768 first; STS, EC2,
  EBS and S3 negotiated it in the roadmap 24 investigation.
- The full analysis is in the [Threat Model](../security/threat-model.md).
