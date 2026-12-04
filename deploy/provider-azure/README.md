<!--
Copyright (c) 2026 Erick Bourgeois, banlieue
SPDX-License-Identifier: Apache-2.0
-->
# Azure provider: Kubernetes RBAC and Azure roles, setup and runtime

The Azure roles for an `azure` `Provider` come in two halves, held by
different people, as for EC2 (`deploy/provider-ec2/iam/setup/` and
`iam/runtime/`):

- **Setup** (`setup/`): what a cloud team (a CCoE) creates **once**, through
  its own pipeline (Terraform, say), and banlieue assumes already exists: the
  resource groups, the network, the Compute Gallery, the identities and their
  federated credentials, the runtime role definitions and their assignments,
  and, for customer-managed keys, the Key Vault, its key and the disk
  encryption set. banlieue never holds, and never needs, a permission to
  create any of them. The `admin-*` roles are what that pipeline's identity
  needs, one file per area, so each can be reviewed and granted on its own;
  [Setup: what banlieue assumes exists](#setup-what-banlieue-assumes-exists)
  lists each resource with its Terraform type.
- **Runtime** (`runtime/`): what banlieue's own identities hold every day,
  against those resources only.

| File | What it is |
| --- | --- |
| `runtime/base-role-definition.json` | **The one runtime role to approve.** Every action banlieue calls at runtime, for VMs and for publishing images, and nothing a cloud team keeps for itself. A ceiling, never assigned: the three roles below are, and together they are exactly this one ([below](#the-base-role-what-a-cloud-team-approves)). |
| `runtime/provider-role-definition.json` | An Azure custom role with exactly the actions the runtime provider calls ([ADR-0159](../../docs/adr/0159-cloud-credentials-by-workload-identity-federation.md) Decision 3, [ADR-0164](../../docs/adr/0164-azure-inframachine-and-a-first-party-arm-client.md)). |
| `runtime/publisher-role-definition.json` | The image publisher's own Azure custom role, for the publish Job ([ADR-0162](../../docs/adr/0162-publishing-a-vmimage-into-a-cloud.md) Decision 1). Assigned to a **separate** identity at the gallery's resource group. |
| `runtime/disk-encryption-set-reader-role-definition.json` | Only when the `Provider` names a disk encryption set (customer-managed keys, [ADR-0172](../../docs/adr/0172-azure-policy-governed-subscriptions.md) Decision 6): `Microsoft.Compute/diskEncryptionSets/read`, assigned **on the set** to both identities. |
| `setup/admin-foundation-role-definition.json` | Setup: create the resource groups; register `Microsoft.Compute/EncryptionAtHost` and the `Microsoft.Compute` resource provider. Subscription scope. |
| `setup/admin-network-role-definition.json` | Setup: the virtual network, the subnet the NICs join, its network security group. |
| `setup/admin-compute-role-definition.json` | Setup: the Compute Gallery and, for customer-managed keys, the disk encryption set. |
| `setup/admin-identity-role-definition.json` | Setup: the two user-assigned managed identities and their federated credentials, the runtime role definitions, and the role assignments (the runtime roles, and the disk encryption set's access to the key). |
| `setup/admin-keyvault-role-definition.json` | Setup, customer-managed keys only: the Key Vault and its key (the only data actions in any role here). |
| `rbac/clusterrole.yaml` | The provider's shared ClusterRole. `banlieue bootstrap operator` installs it; the operator binds it to each azure `Provider`'s ServiceAccount. It grants **no** Secret or ConfigMap access ([ADR-0159](../../docs/adr/0159-cloud-credentials-by-workload-identity-federation.md) Decision 1). |

`make azure-roles-check` (in CI) checks both halves: the runtime rules
[below](#the-base-role-what-a-cloud-team-approves), and that no setup role
holds a wildcard, a data action other than the Key Vault key ones, or any
runtime action but a read. Setting up never runs a VM or publishes an image.

## Setup: what banlieue assumes exists

Create these before the first `Provider`; banlieue finds them by the IDs and
names in `spec.connection.azure` and the `ProviderClass`, and creates,
changes or deletes none of them.

| Resource | Needed when | Terraform (`azurerm`) | Setup role |
| --- | --- | --- | --- |
| Resource groups: VMs (`spec.connection.azure.resourceGroup`), network, images (the gallery's), keys, identities | always (keys: customer-managed keys only) | `azurerm_resource_group` | `admin-foundation` |
| Feature `Microsoft.Compute/EncryptionAtHost`, then the `Microsoft.Compute` provider registered again | `encryptionAtHost: true` | `azurerm_resource_provider_registration` (with its `feature` block) | `admin-foundation` |
| Virtual network and the subnet the NICs join (`capabilities.networkClasses[].target.subnetId`), with its network security group | always | `azurerm_virtual_network`, `azurerm_subnet`, `azurerm_network_security_group`, `azurerm_subnet_network_security_group_association` | `admin-network` |
| Compute Gallery (`spec.connection.azure.imageGallery`) | publishing images; a `Template` source needs only an existing version | `azurerm_shared_image_gallery` | `admin-compute` |
| User-assigned managed identities, provider and publisher, each with a federated credential (issuer, subject, audience `api://AzureADTokenExchange`) | always (publisher: publishing images) | `azurerm_user_assigned_identity`, `azurerm_federated_identity_credential` | `admin-identity` |
| The runtime role definitions, `runtime/*.json` with `AssignableScopes` edited, and their assignments | always | `azurerm_role_definition`, `azurerm_role_assignment` | `admin-identity` |
| Key Vault (purge protection on) and its key | customer-managed keys | `azurerm_key_vault`, `azurerm_key_vault_key` | `admin-keyvault` |
| Disk encryption set (`spec.connection.azure.diskEncryptionSetId`), and its identity's role on the vault (`Key Vault Crypto Service Encryption User`) | customer-managed keys | `azurerm_disk_encryption_set`, `azurerm_role_assignment` | `admin-compute`, `admin-identity` |

`admin-identity` can assign roles, so grant it with a condition that limits
which role definitions it may assign (Azure's delegated role assignment
conditions): the runtime roles and `Key Vault Crypto Service Encryption
User`, nothing else. Edit every setup role's `AssignableScopes` to your
subscription and resource groups first; the files carry placeholders.

The cluster's ServiceAccount issuer, published where Entra ID can fetch it,
is a cluster prerequisite, not part of this list
([ADR-0159](../../docs/adr/0159-cloud-credentials-by-workload-identity-federation.md)).
Azure Policy assignments are the cloud team's own; banlieue's `Provider`
settings for them are in [A policy-governed subscription](#a-policy-governed-subscription-adr-0172).

## The base role: what a cloud team approves

`runtime/base-role-definition.json` is the union of the three assigned roles: 36
actions, all on resources banlieue creates or reads at runtime.

| Area | Actions |
| --- | --- |
| VMs | read, write, delete, `start`, `deallocate`, instance view |
| NICs | read, write, delete, join; join a subnet |
| Disks | read, write, delete; `beginGetAccess` and `endGetAccess` (a write SAS for the publish Job's upload) |
| Images | snapshots read, write, delete; in an existing gallery: read it, and read, write and delete image definitions and versions |
| Reads | quota (`locations/usages`), SKUs, long-running operations, the resource group and its resources, a disk encryption set |

What it **never** holds, because a cloud team (a CCoE) creates or controls
it, and banlieue only uses what already exists:

- resource groups (create, delete, move), deployments, tags as their own
  resource;
- the Compute Gallery itself (create, delete, share);
- virtual networks, subnets, NSGs, route tables, public IPs, load balancers;
- storage accounts and anything in them (the upload goes through a disk's
  write SAS, so there is no data action);
- Key Vault, keys, and disk encryption sets beyond reading one;
- managed identities, federated credentials, role definitions and
  assignments (`Microsoft.Authorization/*`);
- policy, feature registration (encryption at host is registered once by a
  subscription owner, [below](#a-policy-governed-subscription-adr-0172)).

Approve the base role; **assign the narrower roles**, never the base: it
would give the runtime provider the publisher's image writes, which
[ADR-0159](../../docs/adr/0159-cloud-credentials-by-workload-identity-federation.md)
Decision 3 keeps on a separate identity. `make azure-roles-check` (in CI)
fails when an assigned role holds an action the base does not, when the base
holds one no assigned role needs, or when any role holds a wildcard, a data
action or an action from the list above. A change to banlieue that needs a
new Azure action therefore changes this file, and that diff is what the
cloud team reviews.

The base role does not call `powerOff` or `restart`: `desiredPowerState:
PoweredOff` deallocates (stops compute billing), and banlieue never restarts
a VM in place.

## Credential

The provider's only cloud credential is a projected ServiceAccount token
(audience `api://AzureADTokenExchange`, one hour, refreshed by the kubelet),
mounted at `/var/run/secrets/azure/tokens/azure-identity-token` and named by
`AZURE_FEDERATED_TOKEN_FILE` (the provider's `--federated-token-file` flag,
which defaults to that path). The provider re-reads the file on every
exchange. It is exchanged with Entra ID for an ARM token as
the identity in `Provider.spec.connection.azure` (`tenantId`, `clientId`). An
azure `Provider` sets no `credentialsRef`; admission refuses one
(`deploy/admission/provider-connection.yaml`).

The Entra federated credential's subject is the provider pod's
ServiceAccount:

```text
system:serviceaccount:<provider namespace>:banlieue-provider-<providerClassRef.name>-<provider name>
```

for example `system:serviceaccount:banlieue-system:banlieue-provider-azure-az-cc`
for a `Provider` named `az-cc` of class `azure` in `banlieue-system`. The name
is cut to 63 characters with a hash suffix when longer; read it from the
cluster (`kubectl -n <ns> get sa -l banlieue.io/provider=<name>`) rather than
deriving it by hand. A class with `workloadNamespace` set puts the
ServiceAccount there instead. A statically installed provider
(`banlieue bootstrap provider azure`) runs as `banlieue-provider-azure` in the
install namespace.

## Assigning the role

Edit `AssignableScopes` to your subscription and resource group (the file
carries a placeholder), create the role, and assign it to the identity at the
Provider's resource group (`spec.connection.azure.resourceGroup`):

```sh
az role definition create --role-definition deploy/provider-azure/runtime/provider-role-definition.json
az role assignment create --assignee <clientId> \
  --role "banlieue Azure provider" \
  --scope /subscriptions/<subscriptionId>/resourceGroups/<resourceGroup>
```

Two resources usually live **outside** that resource group, and need their own,
narrower assignments there:

- **The subnet** (`capabilities.networkClasses[].target.subnetId`): the
  identity needs `Microsoft.Network/virtualNetworks/subnets/join/action` on
  the subnet or its virtual network's resource group.
- **The image gallery** (a `VMImage` `Template` source): the identity needs
  `Microsoft.Compute/galleries/images/versions/read` and
  `Microsoft.Compute/galleries/images/read` on the gallery. The second reads
  the image definition, so a `tpmEnabled` class against a definition without
  Trusted Launch (or the reverse) is refused before anything is created
  ([ADR-0165](../../docs/adr/0165-trusted-launch-vtpm-identity-on-azure.md)
  Decision 5); without it the provider logs why and leaves the refusal to
  ARM.

Add those scopes to `AssignableScopes`, or create a second, single-action role
for each.

`Microsoft.Compute/locations/usages/read` and `Microsoft.Compute/skus/read`
(quota and SKU availability, ADR-0161) are calls on subscription-scoped URLs
(`/subscriptions/<id>/providers/Microsoft.Compute/...`). In banlieue's live
test (roadmap 23, phase A) both reads succeeded for an identity whose only
role was assigned at resource-group scope; no subscription-scoped assignment
was needed. That is an observation, not a documented Azure guarantee. If your
tenant refuses them (`AuthorizationFailed` naming one of those actions, and
the `Provider` reporting `Ready=False`, reason `Unauthorized`), the fallback
is a second, read-only role holding just those two actions, assigned at the
subscription.

## The image publisher

A `VMImage` with an `azure` `Url` source is published into the Compute Gallery
the `Provider` names in `spec.connection.azure.imageGallery` by a Job in the
imagebuild namespace (`banlieue-imagebuild`), not by the provider
([ADR-0162](../../docs/adr/0162-publishing-a-vmimage-into-a-cloud.md)
Decisions 1 and 8). The Job runs as the ServiceAccount
`banlieue-azure-publisher` (`deploy/imagebuilder/rbac/serviceaccount-azure-publisher.yaml`),
which holds no Kubernetes RBAC and mounts no API server token. Its projected
token is exchanged with Entra ID for the identity in
`spec.connection.azure.publisher.clientId`, whose federated credential
trusts:

```text
system:serviceaccount:banlieue-imagebuild:banlieue-azure-publisher
```

Give that identity `runtime/publisher-role-definition.json` at the gallery's resource
group, and nothing else:

```sh
az role definition create --role-definition deploy/provider-azure/runtime/publisher-role-definition.json
az role assignment create --assignee <publisher clientId> \
  --role "banlieue Azure image publisher" \
  --scope /subscriptions/<subscriptionId>/resourceGroups/<gallery resourceGroup>
```

The upload disk and snapshot are created in the gallery's resource group and
deleted once the version exists. The runtime provider keeps only
`Microsoft.Compute/galleries/images/versions/read` and
`Microsoft.Compute/galleries/images/read` on the gallery, to read what was
published and the definition's security type. `Microsoft.Compute/locations/capsOperations/read` is the
status read of a gallery's long-running operations.

## A policy-governed subscription (ADR-0172)

**Customer-managed keys.** When `spec.connection.azure.diskEncryptionSetId`
names a disk encryption set, every OS disk, upload disk, snapshot and image
version banlieue creates names it, and ARM checks that the caller may read
the set (a linked access check). The set is often in the security team's
resource group, so neither main role is widened to it: a third, single-action
role is assigned on the set itself, to both identities.

```sh
az role definition create --role-definition deploy/provider-azure/runtime/disk-encryption-set-reader-role-definition.json
for id in <clientId> <publisher clientId>; do
  az role assignment create --assignee "$id" \
    --role "banlieue Azure disk encryption set reader" \
    --scope <diskEncryptionSetId>
done
```

Edit `AssignableScopes` to the set's resource group first. The set must be in
the `Provider`'s subscription and region (Azure's restriction; admission and
the provider refuse another subscription). Granting the set's own managed
identity access to the key in Key Vault is the key owner's step; banlieue
never touches the key.

**Encryption at host.** `spec.connection.azure.encryptionAtHost: true` needs
no extra action: it is part of `virtualMachines/write`. It needs the
subscription feature, registered once by a subscription owner (banlieue does
not do it):

```sh
az feature register --namespace Microsoft.Compute --name EncryptionAtHost
az feature show --namespace Microsoft.Compute --name EncryptionAtHost --query properties.state
az provider register --namespace Microsoft.Compute
```

**Required tags.** `spec.connection.azure.tags` need no extra action: tags
are part of each resource's own `write`.

## What this role does not hold

No snapshot, disk import, image or gallery write: publishing a `VMImage` into
Azure is the image publisher's job, under a **separate** identity and role
([ADR-0162](../../docs/adr/0162-publishing-a-vmimage-into-a-cloud.md)). No
resource-group create or delete, no role assignment, no Key Vault access,
and no access to a disk encryption set beyond reading it (the separate
reader role above).
