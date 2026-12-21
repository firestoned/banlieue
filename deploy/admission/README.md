<!-- Copyright (c) 2026 Erick Bourgeois, banlieue -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# banlieue admission policies

Optional, in-API-server hardening for banlieue CRDs using
[ValidatingAdmissionPolicy](https://kubernetes.io/docs/reference/access-authn-authz/validating-admission-policy/)
(CEL, GA in Kubernetes **1.30+**) and, for one file,
[MutatingAdmissionPolicy](https://kubernetes.io/docs/reference/access-authn-authz/mutating-admission-policy/)
(CEL, GA in Kubernetes **1.36+**). These enforce invariants the CRD OpenAPI
schema cannot express — cross-field and immutability rules, and (for the one
mutating policy) stamping an identity annotation — at admission time, before
the object is ever persisted, with no webhook to run or certificates to
rotate.

| Policy | Enforces |
| --- | --- |
| `virtualmachine-immutability.yaml` | `VirtualMachine.spec.classRef` / `spec.imageRef` are immutable after creation. |
| `provider-immutability.yaml` | `Provider.spec.providerClassRef.name` is immutable after creation. |
| `provider-cabundle-source.yaml` | `Provider.spec.connection.caBundle` sets exactly one of `inline` / `configMapRef` / `secretRef` (ADR-0008). |
| `provider-attestation-ektrustbundle.yaml` | `Provider.spec.attestation.ekTrustBundle` sets exactly one of `inline` / `configMapRef` / `secretRef` ([ADR-0049](../../docs/adr/0049-attestation-trust-anchors.md) Decision 10), and is refused on an `ec2` Provider: NitroTPM has no EK certificate to chain ([ADR-0167](../../docs/adr/0167-nitrotpm-and-the-ek-public-key.md) Decision 2). `make ektrustbundle-policy-test`. |
| `provider-attestation-hostca.yaml` | `Provider.spec.attestation.hostCa` sets exactly one of `inline` / `configMapRef` / `secretRef` ([ADR-0143](../../docs/adr/0143-firecracker-host-attestation-ca-and-guest-signer.md) Decision 2). The single-certificate and no-private-key rules stay in `ProviderAttestation::validate`. |
| `provider-connection.yaml` | `Provider.spec.connection.endpoint` is an absolute URL, `https://` for vsphere/proxmox/azure/ec2/lambda-microvms, no userinfo or fragment; `insecureSkipTLSVerify: true` requires the opt-in annotation `banlieue.io/allow-insecure-tls: "true"` (security review 2026-07-31). An `azure` Provider must set `spec.connection.azure` and may not set `credentialsRef` (workload identity federation only, [ADR-0159](../../docs/adr/0159-cloud-credentials-by-workload-identity-federation.md) Decision 1); an `ec2` Provider must set `spec.connection.ec2`, and `ec2.roleArn` unless `credentialsRef` is set (the static access key fallback, [ADR-0185](../../docs/adr/0185-ec2-static-access-key-fallback-where-federation-is-unworkable.md): without `roleArn` the key signs directly, with it the key calls `sts:AssumeRole`); with `credentialsRef` it may not set `ec2.publisher`, and without a `roleArn` not `ec2.stsEndpoint` either; `ec2.roleSessionName`, `externalId` and `sessionDurationSeconds` (STS's shapes and 900 to 43200) are accepted only with both `credentialsRef` and `roleArn`; any other class must not set either block. Token destinations are pinned: azure's endpoint and `authorityHost` to the known Azure clouds; ec2's endpoint to `https://ec2.<region>.amazonaws.com` (`.com.cn` in China) or the DNS name of an interface VPC endpoint for EC2 in the region, and `spec.connection.ec2.stsEndpoint` (unset by default, allowed whenever a STS call is made) likewise for STS ([ADR-0174](../../docs/adr/0174-ec2-inframachine-and-a-first-party-aws-client.md)). `make provider-connection-policy-test`. |
| `provider-azure-governance.yaml` | An `azure` Provider's `spec.connection.azure.tags` are at most 45, follow Azure's name and value rules, and none starts with `banlieue-` in any case (banlieue's own ownership tags); `spec.connection.azure.diskEncryptionSetId` is a `Microsoft.Compute/diskEncryptionSets` resource ID in the Provider's own subscription ([ADR-0172](../../docs/adr/0172-azure-policy-governed-subscriptions.md) Decision 5). Case-folded duplicate tag names are refused by the provider instead. `make azure-governance-policy-test`. |
| `azurevirtualmachine-custom-data.yaml` | An `AzureVirtualMachine`'s `spec.userData`, or an `AzureVirtualMachineTemplate`'s `spec.template.spec.userData`, is at most 65,535 bytes, counted in UTF-8 bytes: ARM refuses `customData` over 87,380 base64 characters, which is that many bytes encoded ([ADR-0164](../../docs/adr/0164-azure-inframachine-and-a-first-party-arm-client.md) Decision 5). A `VirtualMachine`'s `userData` is sized by the controller instead, once its references are resolved and its placeholders substituted: admission cannot read a referenced Secret or ConfigMap, nor know the backend. `make azure-custom-data-policy-test`. |
| `provider-ec2-governance.yaml` | An `ec2` Provider's `spec.connection.ec2.tags` are at most 44, keys 1 to 128 and values up to 256 characters of ASCII letters, digits, space and `+ - = . _ : / @`, and no key is one banlieue sets (`banlieue-owner-uid`, `banlieue-owner-kind`, `banlieue-owner-namespace`, `banlieue-provider`, `banlieue-source-sha256`), starts with `aws:`, or is `Name`, in any case (other `banlieue-` keys are allowed; AWS's reserved prefix). The shapes of the region, role ARNs, KMS keys and the publisher's bucket and VM Import role name are patterns in the Provider CRD; the role's partition matching the region and the publisher being a separate role in the same account are checked by the provider (`Ec2Connection::validate`). `make ec2-governance-policy-test`. |
| `provider-lambda-microvms-governance.yaml` | A `lambda-microvms` Provider's `spec.connection.lambdaMicrovms.idlePolicy.maxIdleSeconds` is at least 60 (and `suspendedSeconds`, when set, at least 1); its `extraTags` follow the `ec2` extra-tag rules; its publisher's `roleArn` and `buildRoleArn` are separate roles, distinct from the provider's `roleArn`; every `spec.capabilities.instanceSizes` size is a MicroVM size in MiB (`512`, `1024`, `2048`, `4096`, `8192`) with no `perZone`; and every network class's `target.networkConnectorArn` is an ARN ([ADR-0169](../../docs/adr/0169-the-lambda-microvm-inframachine.md) Decisions 1 and 4). `provider-connection.yaml` requires the block on that class only, refuses a `credentialsRef`, and pins `endpoint` to the region's Lambda, `stsEndpoint` to its STS and `serviceQuotasEndpoint` to its Service Quotas (or VPC endpoints of them). Partitions and same-account roles are checked by the provider (`LambdaMicrovmsConnection::validate`); whether a class fits its size, by the controller. `make lambda-microvms-policy-test`. |
| `lambdamicrovmmachine-spec.yaml` | A `LambdaMicrovmMachine`'s spec (or a template's `spec.template.spec`): `runHookPayload` at most 4096 characters, `maximumDurationSeconds` 1 to 28800, `size` one of the five MicroVM sizes, `desiredPowerState` never `PoweredOff`, and at most one egress connector with `defaultRoute` ([ADR-0169](../../docs/adr/0169-the-lambda-microvm-inframachine.md) Decisions 2 and 4). The CRD schema states the same limits. `make lambda-microvms-policy-test`. |
| `vmimage-lambda-microvms.yaml` | A `VMImage` source for `lambda-microvms` is a `BuildContext` or a `Template` naming a MicroVM image ARN; a `BuildContext` source is pinned (`<repository>@sha256:<digest>`, or an `https://` URL with a `sha256:` checksum; never a tag) and sets no `importFrom`; and a `VMImage` with a `lambda-microvms` source sets neither `trustedBoot` nor `firstBootSealing` ([ADR-0169](../../docs/adr/0169-the-lambda-microvm-inframachine.md) Decisions 4 and 5). `make lambda-microvms-policy-test`. |
| `provider-credentialsref-authorization.yaml` | Whoever creates a `Provider`, or changes its `spec.connection`, must be authorized to `get` or to `reference` the Secret named by `spec.connection.credentialsRef` (CEL `authorizer`; security review 2026-07-31, ADR-0157). A write that leaves the connection alone is not checked. `make credentialsref-policy-live-test`. |
| `virtualmachine-userdata-authorization.yaml` | The principal creating/updating a `VirtualMachine` must be authorized to `get` the Secret or ConfigMap named by `spec.userData` (CEL `authorizer`; [ADR-0042](../../docs/adr/0042-userdata-reference-authorization.md)). |
| `capi-bootstrap-data-authorization.yaml` | The principal setting a Cluster API `Machine`'s `spec.bootstrap.dataSecretName` or `spec.bootstrap.configRef` (or the same under a `MachineSet`/`MachineDeployment`'s `spec.template.spec`) must be authorized to `get` that Secret or bootstrap config, checked when the field is set or changed, or carried over by an update that switches `infrastructureRef` to banlieue (CEL `authorizer`; [ADR-0129](../../docs/adr/0129-capi-inframachines-receive-the-machines-bootstrap-data.md) Decision 5). Only Machines whose `infrastructureRef` is a banlieue InfraMachine are matched. Matches nothing on a cluster without Cluster API. |
| `machine-provider-ref.yaml` | Only `banlieue-controller` (`system:serviceaccount:banlieue-system:banlieue-controller`) sets or changes `spec.providerRef.namespace` on any of the seven machine kinds (`VSphereMachine`, `LibvirtMachine`, `ProxmoxMachine`, `CloudHypervisorMachine`, `AzureVirtualMachine`, `EC2Machine`, `LambdaMicrovmMachine`) or their templates ([ADR-0133](../../docs/adr/0133-shared-provider-serves-tenant-namespaces.md) Decision 6). A machine naming a provider in the provider namespace is a placement that skipped scheduling; without this a tenant could put a VM on a shared backend on their own say-so. **Required on any cluster that serves tenant namespaces from a shared provider.** `make provider-ref-policy-live-test` checks it against a real API server. |
| `provider-namespace-selector-authorization.yaml` | Setting or changing `Provider.spec.namespaceSelector` requires `update` on the virtual subresource `providers/namespaceselector` (CEL `authorizer`; [ADR-0133](../../docs/adr/0133-shared-provider-serves-tenant-namespaces.md) Decision 11). The file also ships the `banlieue-provider-namespaceselector-admin` ClusterRole that grants it; bind it to platform admins only. A principal without it can still create a Provider with no selector, which serves its own namespace only. |
| `vmimage-import-source.yaml` | Every `VMImage.spec.sources[].importFrom` is pinned to an `@sha256:` digest and references a registry in the `banlieue-vmimage-allowed-registries` parameter ConfigMap (security review 2026-07-31). |
| `vmimage-cloud-install-mode.yaml` | A `VMImage` with a source for a cloud class (`azure`, `ec2`) may not set `spec.template.installMode: deferred`: a cloud VM has no install-media path ([ADR-0162](../../docs/adr/0162-publishing-a-vmimage-into-a-cloud.md) Decision 7). A `VMImage` with an `ec2` source may not set `spec.trustedBoot`: UEFI Secure Boot on EC2 needs the AMI's own UEFI variable store, which banlieue does not write ([ADR-0167](../../docs/adr/0167-nitrotpm-and-the-ek-public-key.md) Decision 5). |
| `vmimage-first-boot-sealing.yaml` | `VMImage.spec.firstBootSealing.partitions` are plain Kairos labels and none of `COS_OEM`/`COS_STATE`/`COS_RECOVERY`/`COS_GRUB`, and `firstBootSealing` is not combined with `trustedBoot` (ADR-0088). Whether the field is honoured at all is the controller's `--enable-first-boot-sealing`. |
| `virtualmachineclaim-subject-authorization.yaml` | `VirtualMachineClaim.spec.subject.id` must equal the authenticated username (declared brokers exempt), `spec.subject.issuer` must be in the `banlieue-claim-subject-policy` parameter ConfigMap, and `spec` is immutable ([ADR-0047](../../docs/adr/0047-virtualmachineclaim.md) Decision 10). |
| `cloudhypervisormachine-move-fields.yaml` | Only `banlieue-controller` (`system:serviceaccount:banlieue-system:banlieue-controller`) sets or changes a `CloudHypervisorMachine`'s `spec.identity`, `spec.moveIn` and `spec.moveOut` ([ADR-0127](../../docs/adr/0127-move-a-cloud-hypervisor-vm-between-hosts-in-a-zone.md) Decision 4). A host provider's Role may `patch` every machine in its namespace; without this, a stolen host token could point another host's guest at a peer it controls. **Required on any cluster that moves VMs.** `make move-fields-policy-live-test` checks it against a real API server. |
| `ec2machine-attestation-keys.yaml` | Only an EC2 provider identity (`system:serviceaccount:<ns>:banlieue-provider-ec2` or `banlieue-provider-ec2-*`) sets, changes or clears an `EC2Machine`'s `status.tpmEndorsementPublicKeys`, on the status subresource ([ADR-0167](../../docs/adr/0167-nitrotpm-and-the-ek-public-key.md) Decision 1, amended 2026-11-28). NitroTPM has no EK certificate, so the key is the attestation anchor; without this, any `EC2Machine` status writer (the controller, the operator, Cluster API's manager) could choose the TPM a verifier accepts. **Required on any cluster with an `ec2` Provider.** `make ec2-attestation-keys-policy-test` evaluates it offline. |
| `provider-ec2-hosts-finalizer.yaml` | A provider ServiceAccount (`system:serviceaccount:<ns>:banlieue-provider` or `banlieue-provider-*`, any class name, truncated names included) may change a `Provider` only by adding or removing the finalizer `banlieue.io/ec2-hosts` ([ADR-0196](../../docs/adr/0196-mac-instances-on-ec2-dedicated-hosts.md) Decision 4): `spec`, labels, annotations and ownerReferences must stay as they were, and every other finalizer must stay. The EC2 provider holds `patch` on `providers` cluster-wide for that finalizer; without this policy it could rewrite any Provider. Matches every provider, not only EC2, because the ServiceAccount name carries the ProviderClass name, which the install chooses; no other provider can write `providers` anyway. **Required on any cluster with an `ec2` Provider.** `make ec2-hosts-finalizer-policy-test` evaluates it offline. |
| `vmimage-enclave-measurements.yaml` | Only the image builder (`system:serviceaccount:<ns>:banlieue-imagebuilder`) sets, changes or clears a `VMImage`'s `status.enclaveMeasurements`, on the status subresource ([ADR-0187](../../docs/adr/0187-nitro-enclaves-on-ec2.md) Decision 4). Those are the PCRs and the SHA-256 (`eifSha256`) of the Nitro Enclave image file the build carries, which a consumer names in a KMS key policy; every provider can write `vmimages/status` for its own row, so without this any provider identity could choose which enclave a key opens for. **Required on any cluster whose `VMImage`s set `spec.enclaveImage`.** `make enclave-measurements-policy-test` evaluates it offline. |
| `providerclass-guardrails.yaml` | `ProviderClass.spec.additionalRules` may not grant on `secrets`, use `*` resources/verbs, or use `escalate`/`bind`/`impersonate`; `spec.workloadNamespace` may not be a Kubernetes system namespace (security review 2026-07-31). |
| `provider-jobs.yaml` | A Job written by a provider ServiceAccount (`system:serviceaccount:<ns>:banlieue-provider-*`) is admitted only in the build namespace `banlieue-imagebuild`, only with `serviceAccountName` `banlieue-import`, `banlieue-azure-publisher` or `banlieue-ec2-publisher`, and only with a restricted pod: `runAsNonRoot`, no host namespaces, no privileged container, `allowPrivilegeEscalation: false`, no added capability, no `Unconfined` seccomp, volumes limited to a PVC, an `emptyDir` or a projected ServiceAccount token, and no Secret or ConfigMap through env. The provider's Job verbs are a Role in that namespace only ([ADR-0016](../../docs/adr/0016-imagebuild-namespace-isolation.md)); the namespace enforces Pod Security `privileged`, so this is the floor under those Jobs. Edit `variables.buildNamespace` if yours differs. |
| `virtualmachine-created-by.yaml` | Stamps `banlieue.io/created-by` on a `VirtualMachine` at CREATE from `request.userInfo.username` — an informational attribute, not an authorization boundary ([ADR-0089](../../docs/adr/0089-vspheremachine-custom-attributes.md)). The only `MutatingAdmissionPolicy` in this directory; needs Kubernetes 1.36+ (`apiVersion: v1`). |
| `compat/virtualmachine-created-by.v1beta1.yaml` | Same policy, for Kubernetes 1.34–1.35 (`apiVersion: v1beta1`). Lives outside this directory's blanket apply on purpose — apply this one **explicitly, by path**, instead of, never alongside, the file above. See the note below the table. |

Apply after the CRDs:

```sh
kubectl apply -f deploy/crds/
kubectl apply -f deploy/admission/
```

`deploy/admission/compat/` is **not** picked up by that second command on
purpose — it holds version-pinned variants of a policy that already exists
at the top level (currently just the one), applied explicitly instead, by
their own path. See the `virtualmachine-created-by` notes below.

Each file ships a `ValidatingAdmissionPolicy` (the rule) and a
`ValidatingAdmissionPolicyBinding` with `validationActions: ["Deny"]` (enforce).
Switch a binding to `["Warn","Audit"]` to roll out in report-only mode first.
`virtualmachine-created-by.yaml` is the one exception: it ships a
`MutatingAdmissionPolicy` + `MutatingAdmissionPolicyBinding` instead, with
`failurePolicy: Ignore` rather than `Deny`/enforce — it stamps an annotation,
it does not reject anything.

Notes:

- `virtualmachineclaim-subject-authorization.yaml` ships its parameter
  ConfigMap first, for the same reason, and needs the `authorizer`-era
  apiserver plus CEL `variables`. **Edit its `issuers` list**: the shipped
  value is a placeholder, and an unedited cluster rejects every claim. Its
  `brokers` list is empty by default and is a trust concentration — anyone
  named there may attribute a sandbox to any identity. An API server that
  trusts several issuers also needs `issuerPrefixes`, one
  `<issuer> <prefix>` line each, matching its authentication configuration
  (ADR-0047 Decision 9, amended 2026-10-13); `make claim-policy-live-test`
  checks the policy against a real API server.
- `vmimage-import-source.yaml` also ships its parameter ConfigMap (first
  document in the file — the binding fails closed when it is missing). **Edit
  the `registries` list per site** before applying; the defaults are
  convenience values, not a recommendation.
- `provider-credentialsref-authorization.yaml` and
  `virtualmachine-userdata-authorization.yaml` need an apiserver new enough to
  support the CEL `authorizer` variable in admission policies; on an older
  apiserver those files are rejected while the rest still apply.
- **`reference` on a Secret** (ADR-0157) lets a principal name it in a
  Provider's connection without reading it. It is as strong as `get` toward the
  endpoint: whoever holds it and may write Providers can have banlieue present
  that credential to an endpoint of their choice. Grant it by exact
  `resourceNames`, or to a controller that bounds what it names itself, for
  example faubourg's, whose own policy admits only `faubourg-` Secrets:

  ```yaml
  - apiGroups: [""]
    resources: ["secrets"]
    verbs: ["reference"]      # names a Secret; reads nothing
  ```
- **`virtualmachine-userdata-authorization.yaml` changes who may create a
  `VirtualMachine` that references user-data.** Any automation (CI, GitOps)
  creating VMs must itself hold `get` on the referenced Secret/ConfigMap.
  Roll it out as `["Warn","Audit"]` first if you are unsure which identities
  are affected. Without it, `create virtualmachines` in the controller's
  namespace is equivalent to reading every Secret in that namespace — see the
  [threat model](../../docs/src/security/threat-model.md).

- `virtualmachine-created-by.yaml` (`apiVersion: .../v1`) needs Kubernetes
  1.36+ (`MutatingAdmissionPolicy` GA, on by default). On an older apiserver
  this file is rejected while the rest of `deploy/admission/` still apply;
  `VSphereMachine`'s `CreatedBy` vCenter custom attribute is then simply
  never set (`Template`/`CreatedAt` are unaffected — see ADR-0089).

  **On Kubernetes 1.34–1.35** (beta, off by default —
  `scripts/bootstrap-k0s-cluster.sh`'s default `K0S_VERSION` is 1.35.x, so a
  freshly bootstrapped cluster lands here; confirmed against a real k0s
  v1.35.1+k0s.1 cluster), apply `deploy/admission/compat/virtualmachine-created-by.v1beta1.yaml`
  **instead of** the `v1` file — pre-GA the resource is only served as
  `admissionregistration.k8s.io/v1beta1`. That cluster also needs the API
  group/version turned on, which the feature gate alone does not do:

  ```sh
  FEATURE_GATES=MutatingAdmissionPolicy=true \
  RUNTIME_CONFIG=admissionregistration.k8s.io/v1beta1=true \
  scripts/enable-feature-gate-k0s.sh enable
  kubectl apply -f deploy/admission/compat/virtualmachine-created-by.v1beta1.yaml
  ```

  `scripts/enable-feature-gate-k0s.sh` merges both into an existing
  `spec.api.extraArgs` cluster-wide, one controller at a time, with a backup
  and automatic rollback if an apiserver doesn't come back healthy with both
  settings in effect — confirm the cluster's exact stage first
  (`k0s version` / `kubectl version`) before setting `RUNTIME_CONFIG`: an
  apiserver that doesn't recognise a `--runtime-config` group/version
  refuses to start, a fatal error, not a warning. **Whether the policy's CEL
  mutation actually fires on `v1beta1` the same way it does on `v1` has not
  yet been confirmed against a real `VirtualMachine` create** — the live run
  so far only got as far as the gate/runtime-config restart; verify after
  applying with `kubectl annotate --dry-run=server` or a real create, and
  update this note (and ADR-0089) once confirmed.

  On Kubernetes 1.32–1.33 (alpha), the group is
  `admissionregistration.k8s.io/v1alpha1` instead — no manifest for that
  stage is shipped here yet; write one from
  `compat/virtualmachine-created-by.v1beta1.yaml` by changing only
  `apiVersion` if you are on one of those versions.

Rationale (VAP vs. webhook vs. CRD-embedded CEL) is recorded in
[ADR-0007](../../docs/adr/0007-admission-policies.md); the mutating-policy
rationale is in [ADR-0089](../../docs/adr/0089-vspheremachine-custom-attributes.md);
the attack chains the validating policies break are in the 2026-07-31
security review and the [threat model](../../docs/src/security/threat-model.md).
