// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `bootstrap.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;

    /// Every backend with a shipped `deploy/provider-<backend>/rbac/` manifest.
    /// Add a backend here when its ClusterRole lands, so the RBAC-coverage
    /// guards below start policing it too.
    const BACKENDS_WITH_ROLES: [&str; 7] = [
        "vsphere",
        "libvirt",
        "proxmox",
        "cloud-hypervisor",
        "azure",
        "ec2",
        "lambda-microvms",
    ];

    fn opts() -> InstallOptions {
        InstallOptions {
            namespace: DEFAULT_NAMESPACE.to_string(),
            version: "v0.1.0".to_string(),
            registry: None,
            build_node_selector: Vec::new(),
            build_toleration: Vec::new(),
            image_digest: None,
            prelay_image_digest: None,
            azure_guest_image: None,
            ec2_guest_image: None,
            ec2_guest_image_arm64: None,
            watch_namespace_selector: None,
        }
    }

    // ----------------------------------------------------------------------
    // Image resolution
    // ----------------------------------------------------------------------

    #[test]
    fn image_defaults_to_the_public_registry() {
        assert_eq!(resolve_image(&opts()), "ghcr.io/firestoned/banlieue:v0.1.0");
    }

    /// Air-gapped installs mirror the image to a private registry; the tag is
    /// preserved so the mirrored artifact is identifiable.
    #[test]
    fn registry_override_repoints_the_image() {
        let opts = InstallOptions {
            registry: Some("registry.internal:5000".to_string()),
            ..opts()
        };
        assert_eq!(
            resolve_image(&opts),
            "registry.internal:5000/banlieue:v0.1.0"
        );
    }

    /// Bootstrap must install the image matching the binary that ran it, or the
    /// CRDs it applies can disagree with the controller that consumes them.
    #[test]
    fn default_image_tag_tracks_the_binary_version() {
        assert_eq!(DEFAULT_IMAGE_TAG, concat!("v", env!("CARGO_PKG_VERSION")));
    }

    // ----------------------------------------------------------------------
    // Roles
    // ----------------------------------------------------------------------

    #[test]
    fn each_role_names_its_workload_and_subcommand() {
        assert_eq!(InstallRole::Controller.name(), "banlieue-controller");
        assert_eq!(InstallRole::Controller.args(), vec!["controller"]);

        assert_eq!(InstallRole::Operator.name(), "banlieue-operator");
        assert_eq!(InstallRole::Operator.args(), vec!["operator"]);

        assert_eq!(InstallRole::Imagebuilder.name(), "banlieue-imagebuilder");
        assert_eq!(InstallRole::Imagebuilder.args(), vec!["imagebuilder"]);

        let vsphere = InstallRole::Provider("vsphere".to_string());
        assert_eq!(vsphere.name(), "banlieue-provider-vsphere");
        assert_eq!(vsphere.args(), vec!["provider", "vsphere"]);
    }

    /// A statically installed provider carries no `--provider-name`: it serves
    /// every Provider of its class in its watch scope, which is the escape
    /// hatch's whole purpose. (The watch scope itself — `--namespace` — is
    /// appended in `build_container`, asserted below.)
    #[test]
    fn a_statically_installed_provider_is_not_scoped_to_one_provider() {
        let args = InstallRole::Provider("vsphere".to_string()).args();
        assert!(!args.iter().any(|a| a == "--provider-name"), "{args:?}");
    }

    #[test]
    fn every_role_ships_a_cluster_role_that_parses() {
        let roles = [
            InstallRole::Controller,
            InstallRole::Operator,
            InstallRole::Imagebuilder,
        ]
        .into_iter()
        .chain(
            BACKENDS_WITH_ROLES
                .iter()
                .map(|b| InstallRole::Provider((*b).to_string())),
        );
        for role in roles {
            let cluster_role = role.cluster_role().expect("embedded ClusterRole parses");
            assert_eq!(
                cluster_role.metadata.name.as_deref(),
                Some(role.name()),
                "ClusterRole name must match the role it serves"
            );
            assert!(
                cluster_role.rules.as_ref().is_some_and(|r| !r.is_empty()),
                "{} ClusterRole has no rules",
                role.name()
            );
        }
    }

    /// Flatten a ClusterRole into the set of (apiGroup, resource, verb) triples
    /// it grants.
    fn granted_triples(role: &InstallRole) -> std::collections::BTreeSet<(String, String, String)> {
        role.cluster_role()
            .unwrap()
            .rules
            .unwrap_or_default()
            .into_iter()
            .flat_map(|r| {
                let groups = r.api_groups.unwrap_or_default();
                let resources = r.resources.unwrap_or_default();
                let verbs = r.verbs;
                let mut out = Vec::new();
                for g in &groups {
                    for res in &resources {
                        for v in &verbs {
                            out.push((g.clone(), res.clone(), v.clone()));
                        }
                    }
                }
                out
            })
            .collect()
    }

    /// The operator binds each provider's shared ClusterRole to a per-instance
    /// ServiceAccount, and RBAC refuses to let a grantor hand out permissions it
    /// does not itself hold. Any triple the provider role grants must therefore
    /// also appear in the operator's (ADR-0012).
    ///
    /// Compares **verbs**, not just apiGroups: an earlier group-only version of
    /// this test passed while the provider role granted `secrets: list,watch`
    /// and the operator held only `get`, so every ClusterRoleBinding was
    /// rejected at runtime. Caught by the kind e2e; guarded properly here now.
    #[test]
    fn operator_cluster_role_covers_every_permission_it_grants_to_providers() {
        let operator = granted_triples(&InstallRole::Operator);

        for backend in BACKENDS_WITH_ROLES {
            for (group, resource, verb) in
                granted_triples(&InstallRole::Provider(backend.to_string()))
            {
                assert!(
                    operator.contains(&(group.clone(), resource.clone(), verb.clone())),
                    "operator ClusterRole cannot grant {verb} on {resource:?} (apiGroup \
                     {group:?}) to the {backend} provider because it does not hold it — RBAC \
                     will reject the ClusterRoleBinding. Either add it to \
                     deploy/operator/rbac/clusterrole.yaml, or (better) drop it from the \
                     provider role if it is not actually needed."
                );
            }
        }
    }

    /// A ClusterRoleBinding grants cluster-wide, so `list`/`watch` on Secrets in
    /// a provider's shared ClusterRole would let any provider pod read every
    /// Secret in the cluster — defeating the `resourceNames` narrowing that
    /// per-instance topology exists to provide (ADR-0003). The provider reads
    /// its credentials by name, so `get` is sufficient.
    #[test]
    fn no_provider_cluster_role_grants_blanket_secret_enumeration() {
        for backend in BACKENDS_WITH_ROLES {
            for (group, resource, verb) in
                granted_triples(&InstallRole::Provider(backend.to_string()))
            {
                if group.is_empty() && (resource == "secrets" || resource == "configmaps") {
                    assert!(
                        verb != "list" && verb != "watch",
                        "the {backend} provider ClusterRole grants {verb} on {resource} \
                         cluster-wide, which reads every {resource} in the cluster; read by \
                         name with `get` instead"
                    );
                }
            }
        }
    }

    /// The cluster-resident backends that serve tenant namespaces from a shared
    /// provider (ADR-0133), with the machine kind each one reconciles.
    const SHARED_BACKENDS: &[(&str, &str)] = &[
        ("vsphere", "vspheremachines"),
        ("libvirt", "libvirtmachines"),
        ("proxmox", "proxmoxmachines"),
    ];

    /// ADR-0133 Decision 7: a provider that serves namespaces by selector lists
    /// and watches `Namespace` objects, and its startup probe lists them. Without
    /// the grant a selector-scoped provider never becomes ready. Read-only: a
    /// provider that could relabel a namespace could choose its own scope.
    #[test]
    fn shared_capable_providers_may_only_read_namespaces() {
        for (backend, _) in SHARED_BACKENDS {
            let verbs: Vec<String> =
                granted_triples(&InstallRole::Provider((*backend).to_string()))
                    .into_iter()
                    .filter(|(g, r, _)| g.is_empty() && r == "namespaces")
                    .map(|(_, _, v)| v)
                    .collect();
            for needed in ["list", "watch"] {
                assert!(
                    verbs.iter().any(|v| v == needed),
                    "the {backend} provider cannot {needed} namespaces: {verbs:?}"
                );
            }
            assert!(
                verbs
                    .iter()
                    .all(|v| ["get", "list", "watch"].contains(&v.as_str())),
                "the {backend} provider must not write namespaces: {verbs:?}"
            );
        }
    }

    /// ADR-0133 Decisions 5 and 7: serving tenant namespaces must not give the
    /// provider Secret access there. The credential and CA reads stay in the
    /// provider's home namespace, through the namespaced Role (CHAIN-002).
    #[test]
    fn serving_tenant_namespaces_grants_no_provider_secret_access() {
        for (backend, _) in SHARED_BACKENDS {
            for (group, resource, verb) in
                granted_triples(&InstallRole::Provider((*backend).to_string()))
            {
                assert!(
                    !(group.is_empty() && (resource == "secrets" || resource == "configmaps")),
                    "the {backend} provider ClusterRole grants {verb} on {resource} cluster-wide, \
                     which would reach every tenant namespace"
                );
            }
        }
    }

    /// ADR-0133: each provider already patches its machines cluster-wide, which
    /// is what lets it serve a tenant namespace. Pinned so a later narrowing
    /// does not silently break shared serving. No `create`/`delete`: only the
    /// controller mints a machine.
    #[test]
    fn shared_capable_providers_reconcile_machines_in_any_served_namespace() {
        for (backend, kind) in SHARED_BACKENDS {
            let granted = granted_triples(&InstallRole::Provider((*backend).to_string()));
            let has = |resource: &str, verb: &str| {
                granted.iter().any(|(g, r, v)| {
                    g == "infrastructure.banlieue.io" && r == resource && v == verb
                })
            };
            for verb in ["get", "list", "watch", "patch"] {
                assert!(
                    has(kind, verb),
                    "the {backend} provider cannot {verb} {kind}"
                );
            }
            assert!(
                has(&format!("{kind}/finalizers"), "update"),
                "the {backend} provider cannot release its finalizer"
            );
            for verb in ["create", "delete"] {
                assert!(
                    !has(kind, verb),
                    "the {backend} provider must not {verb} {kind}: a compromised provider \
                     must not mint machines the controller never scheduled"
                );
            }
        }
    }

    const CH_SHARED_ROLE: &str =
        include_str!("../../../deploy/provider-cloud-hypervisor/rbac/clusterrole-shared.yaml");

    fn ch_shared_triples() -> Vec<(String, String, String)> {
        let role: k8s_openapi::api::rbac::v1::ClusterRole =
            serde_saphyr::from_str(CH_SHARED_ROLE).expect("shared CH ClusterRole parses");
        triples(&role.rules.unwrap_or_default())
    }

    /// ADR-0134: a Cloud Hypervisor host serves tenant namespaces only through a
    /// SECOND, opt-in ClusterRole, so a host that is not shared keeps a token
    /// that reaches machines in its own namespace alone. The always-bound base
    /// role must therefore grant no machine access.
    #[test]
    fn the_base_cloud_hypervisor_role_grants_no_machine_access() {
        for (group, resource, verb) in
            granted_triples(&InstallRole::Provider("cloud-hypervisor".to_string()))
        {
            assert!(
                !(group == "infrastructure.banlieue.io"
                    && resource.starts_with("cloudhypervisormachines")),
                "the always-bound cloud-hypervisor ClusterRole grants {verb} on {resource}: \
                 machine access across namespaces belongs in the opt-in shared role"
            );
        }
    }

    /// The shared role: this host's machines in any served namespace, read-only
    /// Namespaces for the selector, and nothing else. No Secret or ConfigMap
    /// (a stolen host token must not read a tenant's credentials), and no
    /// `create`/`delete` (only the controller mints a machine).
    #[test]
    fn the_shared_cloud_hypervisor_role_is_machines_and_namespaces_only() {
        let granted = ch_shared_triples();
        for (group, resource, verb) in &granted {
            let machines = group == "infrastructure.banlieue.io"
                && resource.starts_with("cloudhypervisormachines");
            let namespaces = group.is_empty() && resource == "namespaces";
            assert!(
                machines || namespaces,
                "unexpected grant: {group}/{resource} {verb}"
            );
            assert!(
                !["create", "delete", "deletecollection", "*"].contains(&verb.as_str()),
                "unexpected verb {verb} on {resource}"
            );
            if namespaces {
                assert!(
                    ["list", "watch"].contains(&verb.as_str()),
                    "namespaces {verb}"
                );
            }
        }
        assert!(
            granted
                .iter()
                .any(|(_, r, v)| r == "cloudhypervisormachines" && v == "patch")
        );
        assert!(
            granted
                .iter()
                .any(|(_, r, v)| r == "cloudhypervisormachines/finalizers" && v == "update")
        );
    }

    /// RBAC refuses to let a grantor delegate permissions it does not itself
    /// hold. If the operator's own ClusterRole were missing one of these, binding
    /// the shared role would fail on a real cluster with a Forbidden the unit
    /// tests never see.
    #[test]
    fn the_operator_holds_everything_the_shared_cloud_hypervisor_role_delegates() {
        let held = granted_triples(&InstallRole::Operator);
        for (group, resource, verb) in ch_shared_triples() {
            assert!(
                held.iter()
                    .any(|(g, r, v)| *g == group && *r == resource && *v == verb),
                "the operator cannot delegate {verb} on {group}/{resource}"
            );
        }
    }

    /// ADR-0129 Decision 9: the controller watches CAPI `Machine`s to deliver
    /// their bootstrap data, and reads nothing else of Cluster API's core
    /// group. A Machine carries the NAME of its bootstrap Secret, never the
    /// content, so this grant reads no secret material.
    #[test]
    fn controller_cluster_role_only_reads_capi_machines() {
        let capi: Vec<_> = granted_triples(&InstallRole::Controller)
            .into_iter()
            .filter(|(group, _, _)| group == "cluster.x-k8s.io")
            .collect();
        let mut verbs: Vec<_> = capi
            .iter()
            .map(|(_, resource, verb)| {
                assert_eq!(resource, "machines", "{capi:?}");
                verb.as_str()
            })
            .collect();
        verbs.sort_unstable();
        assert_eq!(verbs, ["get", "list", "watch"]);
    }

    /// ADR-0129 Decision 2: the controller watches the one CRD that says
    /// whether Cluster API serves Machines, so it can start delivering when
    /// Cluster API is installed after banlieue. The grant is pinned to that
    /// name and to reads: it must never become a read of every CRD.
    #[test]
    fn controller_cluster_role_reads_only_the_capi_machine_crd() {
        let rules: Vec<_> = InstallRole::Controller
            .cluster_role()
            .expect("embedded ClusterRole parses")
            .rules
            .unwrap_or_default()
            .into_iter()
            .filter(|r| {
                r.api_groups
                    .as_ref()
                    .is_some_and(|g| g.iter().any(|g| g == "apiextensions.k8s.io"))
            })
            .collect();
        assert_eq!(rules.len(), 1, "{rules:?}");
        let rule = &rules[0];
        assert_eq!(
            rule.resources.as_deref(),
            Some(&["customresourcedefinitions".to_string()][..])
        );
        assert_eq!(
            rule.resource_names.as_deref(),
            Some(&["machines.cluster.x-k8s.io".to_string()][..]),
            "a CRD grant without resourceNames reads every CRD in the cluster"
        );
        let mut verbs = rule.verbs.clone();
        verbs.sort_unstable();
        assert_eq!(verbs, ["get", "list", "watch"]);
    }

    /// **TM-01 regression guard (ADR-0041).** A `ClusterRole` reached through a
    /// `ClusterRoleBinding` has no namespace scope, so ANY Secret rule in one
    /// reaches every Secret in the cluster. `banlieue-imagebuilder` shipped
    /// exactly that for a month — `secrets: get,list,watch,create,patch`, no
    /// `resourceNames` — under a comment claiming it was "scoped to the
    /// imagebuild namespace". It was not, and a comment cannot make it so.
    ///
    /// The single legitimate exception is `banlieue-operator`, which must hold
    /// `secrets: get` solely so RBAC's escalation-prevention permits it to
    /// delegate that verb into a per-Provider, `resourceNames`-scoped Role. It
    /// never exercises the grant itself (SEC-007, accepted-with-monitoring).
    ///
    /// Every other component reads Secrets through a namespaced Role, or not at
    /// all. If this test fails, do not add an exception: move the grant to a
    /// `Role`.
    #[test]
    fn only_the_operator_cluster_role_may_grant_secret_access() {
        let mut roles = vec![InstallRole::Controller, InstallRole::Imagebuilder];
        roles.extend(
            BACKENDS_WITH_ROLES
                .iter()
                .map(|b| InstallRole::Provider((*b).to_string())),
        );

        for role in roles {
            for (group, resource, verb) in granted_triples(&role) {
                assert!(
                    !(group.is_empty() && (resource == "secrets" || resource == "configmaps")),
                    "the {} ClusterRole grants {verb} on {resource} cluster-wide. A ClusterRole \
                     + ClusterRoleBinding has NO namespace scope, so this reaches every \
                     {resource} in every namespace — including every Provider's hypervisor \
                     credentials. Move it to a namespaced Role (ADR-0041), or scope it with \
                     resourceNames in an operator-minted Role.",
                    role.name()
                );
            }
        }
    }

    /// The reconciler holds a finalizer on every Provider, which writes
    /// `metadata.finalizers` on the **main** resource. That needs
    /// update/patch on `providers` — NOT the `providers/finalizers`
    /// subresource, which is the separate admission permission for
    /// `blockOwnerDeletion` on owner references.
    ///
    /// Conflating the two makes every reconcile 403 at `ensure_finalizer` and
    /// no workload is ever created. Unit tests cannot see that; the kind e2e
    /// caught it (ADR-0014). This guards the regression cheaply.
    #[test]
    fn operator_cluster_role_can_write_the_provider_finalizer() {
        let rules = InstallRole::Operator
            .cluster_role()
            .unwrap()
            .rules
            .unwrap_or_default();

        let can_patch_providers = rules.iter().any(|r| {
            r.api_groups
                .as_ref()
                .is_some_and(|g| g.contains(&"banlieue.io".to_string()))
                && r.resources
                    .as_ref()
                    .is_some_and(|res| res.contains(&"providers".to_string()))
                && (r.verbs.contains(&"patch".to_string())
                    || r.verbs.contains(&"update".to_string()))
        });

        assert!(
            can_patch_providers,
            "operator must hold update/patch on `providers` to add its finalizer; \
             `providers/finalizers` is a different permission and does not cover it"
        );
    }

    /// `blockOwnerDeletion: true` on a dependent requires `update` on the
    /// owner's `/finalizers` subresource. Every namespaced object the operator
    /// creates sets that flag, so this rule must survive too.
    #[test]
    fn operator_cluster_role_can_set_block_owner_deletion() {
        let rules = InstallRole::Operator
            .cluster_role()
            .unwrap()
            .rules
            .unwrap_or_default();

        assert!(
            rules.iter().any(|r| {
                r.resources
                    .as_ref()
                    .is_some_and(|res| res.contains(&"providers/finalizers".to_string()))
                    && r.verbs.contains(&"update".to_string())
            }),
            "owner references with blockOwnerDeletion need update on providers/finalizers"
        );
    }

    /// The ProviderClass reconciler reads the shared per-backend ClusterRole to
    /// decide whether a class is usable. Without `get`, every class reconcile
    /// 403s — the same failure mode as bug-104, caught here instead.
    #[test]
    fn operator_cluster_role_can_read_cluster_roles() {
        let granted = granted_triples(&InstallRole::Operator);
        assert!(
            granted.contains(&(
                "rbac.authorization.k8s.io".to_string(),
                "clusterroles".to_string(),
                "get".to_string()
            )),
            "operator must be able to read ClusterRoles to assess ProviderClass readiness"
        );
    }

    /// …but must never be able to create or modify one. Minting the permissions
    /// it hands out is precisely the escalation path ADR-0012 refuses.
    #[test]
    fn operator_cannot_write_cluster_roles() {
        let granted = granted_triples(&InstallRole::Operator);
        for verb in ["create", "update", "patch", "delete"] {
            assert!(
                !granted.contains(&(
                    "rbac.authorization.k8s.io".to_string(),
                    "clusterroles".to_string(),
                    verb.to_string()
                )),
                "operator must not hold {verb} on clusterroles — bootstrap installs them"
            );
        }
    }

    // ----------------------------------------------------------------------
    // Manifests
    // ----------------------------------------------------------------------

    #[test]
    fn operator_install_includes_every_crd() {
        let manifests = build_operator_install(&opts(), &["vsphere"], false).unwrap();
        let kinds: Vec<_> = manifests
            .crds
            .iter()
            .map(|c| c.spec.names.kind.clone())
            .collect();

        for expected in [
            "Provider",
            "ProviderClass",
            "VMClass",
            "VMImage",
            "VirtualMachine",
        ] {
            assert!(
                kinds.contains(&expected.to_string()),
                "missing CRD {expected}"
            );
        }
    }

    #[test]
    fn operator_install_deploys_both_the_controller_and_the_operator() {
        let manifests = build_operator_install(&opts(), &["vsphere"], false).unwrap();
        let names: Vec<_> = manifests
            .deployments
            .iter()
            .filter_map(|d| d.metadata.name.clone())
            .collect();
        assert!(names.contains(&"banlieue-controller".to_string()));
        assert!(names.contains(&"banlieue-operator".to_string()));
    }

    /// The normal path leaves a ProviderClass per compiled-in backend, so
    /// registering a backend afterwards is just `kubectl apply` of a Provider.
    #[test]
    fn operator_install_seeds_a_provider_class_per_compiled_backend() {
        let manifests = build_operator_install(&opts(), &BACKENDS_WITH_ROLES, false).unwrap();
        let names: Vec<_> = manifests
            .provider_classes
            .iter()
            .filter_map(|c| c.metadata.name.clone())
            .collect();
        assert_eq!(
            names,
            vec![
                "vsphere".to_string(),
                "libvirt".to_string(),
                "proxmox".to_string(),
                "cloud-hypervisor".to_string(),
                "azure".to_string(),
                "ec2".to_string(),
                "lambda-microvms".to_string()
            ]
        );

        let vsphere = &manifests.provider_classes[0];
        assert_eq!(vsphere.spec.backend, "vsphere");
        assert_eq!(
            vsphere.spec.image.as_ref().expect("image").reference(),
            "ghcr.io/firestoned/banlieue:v0.1.0"
        );
    }

    /// The operator binds the shared per-backend ClusterRole but cannot create
    /// it (that would be the escalation path ADR-0012 refuses). If bootstrap
    /// does not install it, every ClusterRoleBinding the operator writes points
    /// at a nonexistent role and the provider pod runs with no permissions —
    /// which looks like a healthy install right up until nothing works.
    #[test]
    fn operator_install_ships_the_shared_cluster_role_each_backend_needs() {
        let manifests = build_operator_install(&opts(), &["vsphere"], false).unwrap();
        let names: Vec<_> = manifests
            .cluster_roles
            .iter()
            .filter_map(|c| c.metadata.name.clone())
            .collect();

        assert!(
            names.contains(&"banlieue-provider-vsphere".to_string()),
            "bootstrap must install the ClusterRole the operator will bind, got {names:?}"
        );
    }

    /// …and the name it installs must be exactly the one the workload builder
    /// puts in the ClusterRoleBinding's roleRef, or they silently miss.
    #[test]
    fn the_installed_cluster_role_name_matches_what_the_binding_references() {
        let manifests = build_operator_install(&opts(), &["vsphere"], false).unwrap();
        let installed: Vec<_> = manifests
            .cluster_roles
            .iter()
            .filter_map(|c| c.metadata.name.clone())
            .collect();

        let referenced = crate::workload::shared_cluster_role_name("vsphere");
        assert!(
            installed.contains(&referenced),
            "workload binds roleRef {referenced:?} but bootstrap installs {installed:?}"
        );
    }

    /// A compiled-in backend with no ClusterRole manifest must fail the install
    /// rather than produce one where that backend can never work.
    #[test]
    fn a_compiled_backend_without_a_cluster_role_fails_the_operator_install() {
        let result = build_operator_install(&opts(), &["vsphere", "hyperv"], false);
        let err = result.expect_err("a backend with no ClusterRole must fail the install");
        assert!(
            format!("{err:#}").contains("hyperv"),
            "error should name the offending backend, got: {err:#}"
        );
    }

    #[test]
    fn provider_classes_can_be_skipped() {
        let manifests = build_operator_install(&opts(), &["vsphere"], true).unwrap();
        assert!(manifests.provider_classes.is_empty());
    }

    #[test]
    fn operator_install_honours_the_namespace() {
        let opts = InstallOptions {
            namespace: "banlieue-prod".to_string(),
            ..opts()
        };
        let manifests = build_operator_install(&opts, &["vsphere"], false).unwrap();

        assert_eq!(
            manifests.namespace.metadata.name.as_deref(),
            Some("banlieue-prod")
        );
        for deployment in &manifests.deployments {
            assert_eq!(
                deployment.metadata.namespace.as_deref(),
                Some("banlieue-prod")
            );
        }
        for binding in &manifests.cluster_role_bindings {
            assert_eq!(
                binding.subjects.as_ref().unwrap()[0].namespace.as_deref(),
                Some("banlieue-prod"),
                "ClusterRoleBinding subject must follow the namespace"
            );
        }
    }

    /// CRDs are cluster-scoped; giving them a namespace is a silent no-op that
    /// misleads anyone reading `--dry-run` output.
    #[test]
    fn crds_are_not_given_a_namespace() {
        let manifests = build_operator_install(&opts(), &["vsphere"], false).unwrap();
        for crd in &manifests.crds {
            assert!(crd.metadata.namespace.is_none());
        }
    }

    // ----------------------------------------------------------------------
    // Single-role installs
    // ----------------------------------------------------------------------

    #[test]
    fn a_provider_install_ships_only_that_backends_workload() {
        let manifests =
            build_role_install(&InstallRole::Provider("vsphere".to_string()), &opts()).unwrap();

        assert_eq!(manifests.deployments.len(), 1);
        assert_eq!(
            manifests.deployments[0].metadata.name.as_deref(),
            Some("banlieue-provider-vsphere")
        );
        assert!(
            manifests.crds.is_empty(),
            "a role install must not re-apply CRDs"
        );
        assert!(manifests.provider_classes.is_empty());
    }

    /// Security review 2026-07-31: with the shared ClusterRole stripped of cluster-wide Secret
    /// access, a standalone provider reads credentials and CA bundles through
    /// a namespaced Role in the install namespace — and its watch is scoped
    /// there too, so out-of-namespace Providers are never even reconciled.
    #[test]
    fn a_standalone_provider_install_scopes_credentials_to_the_install_namespace() {
        let manifests =
            build_role_install(&InstallRole::Provider("vsphere".to_string()), &opts()).unwrap();

        // The credentials Role, and the Job Role in the build namespace.
        assert_eq!(non_lease_count(&manifests.roles), 2);
        let role = &manifests.roles[0];
        assert_eq!(role.metadata.namespace.as_deref(), Some(DEFAULT_NAMESPACE));
        let rules = role.rules.as_ref().expect("the Role has rules");
        let granted: Vec<&str> = rules
            .iter()
            .flat_map(|r| r.resources.as_ref().unwrap().iter().map(String::as_str))
            .collect();
        assert_eq!(granted, ["secrets", "configmaps"], "{rules:?}");
        for rule in rules {
            assert_eq!(rule.verbs, ["get"], "{rule:?}");
            assert!(
                rule.resource_names.is_none(),
                "a standalone provider serves every Provider in the namespace, \
                 so it cannot name their Secrets up front: {rule:?}"
            );
        }

        assert_eq!(non_lease_binding_count(&manifests.role_bindings), 2);
        let binding = &manifests.role_bindings[0];
        assert_eq!(binding.role_ref.kind, "Role");
        assert_eq!(binding.role_ref.name, "banlieue-provider-vsphere");
        assert_eq!(
            binding.metadata.namespace.as_deref(),
            Some(DEFAULT_NAMESPACE)
        );

        let container = &manifests.deployments[0]
            .spec
            .template
            .spec
            .as_ref()
            .unwrap()
            .containers[0];
        let args = container.args.as_ref().unwrap();
        let ns_flag = args
            .iter()
            .position(|a| a == "--namespace")
            .expect("the standalone provider's watch is scoped, got {args:?}");
        assert_eq!(args[ns_flag + 1], DEFAULT_NAMESPACE);
    }

    /// Only standalone providers get the namespaced credential Role — other
    /// roles keep their existing permission shape.
    #[test]
    fn an_imagebuilder_install_ships_namespaced_cloud_config_rbac() {
        let manifests = build_role_install(&InstallRole::Imagebuilder, &opts()).unwrap();

        assert_eq!(
            non_lease_count(&manifests.roles),
            2,
            "the imagebuilder's cloudConfigs Role (ADR-0041) and the operator's artifact Role \
             (ADR-0190)"
        );
        assert_eq!(non_lease_binding_count(&manifests.role_bindings), 2);

        let role = &manifests.roles[0];
        assert_eq!(
            role.metadata.namespace.as_deref(),
            Some(DEFAULT_IMAGEBUILD_NAMESPACE),
            "the Role must live where the Secrets do — the build namespace, not the install \
             namespace"
        );
        let rule = &role.rules.as_ref().unwrap()[0];
        assert_eq!(
            rule.resources.as_deref(),
            Some(&["secrets".to_string()][..])
        );
        // Read the referenced cloud-configs, then server-side-apply the merged
        // Secret: apply is a CREATE when absent and a PATCH when present.
        for verb in ["get", "list", "watch", "create", "patch"] {
            assert!(
                rule.verbs.iter().any(|v| v == verb),
                "cloud-config merge needs {verb} on secrets"
            );
        }
        assert!(
            !rule.verbs.iter().any(|v| v == "delete"),
            "nothing in the merge path deletes a Secret"
        );
    }

    /// The operator grants each External Cloud Hypervisor host a Role on the
    /// artifact store's pod (ADR-0190 Decision 5), and RBAC refuses a grant
    /// the grantor does not hold. v0.7.8 shipped the operator's own Role only
    /// as a file no install rendered, so on an upgraded cluster every such
    /// `Provider` failed to reconcile. It ships with the namespace it is in.
    #[test]
    fn an_imagebuilder_install_ships_the_operators_artifact_role_as_the_manifest_declares() {
        let manifest = include_str!("../../../deploy/operator/rbac/build-role.yaml");
        let mut docs = manifest.split("\n---\n");
        let role: Role = serde_saphyr::from_str(docs.next().unwrap()).unwrap();
        let binding: RoleBinding = serde_saphyr::from_str(docs.next().unwrap()).unwrap();
        assert_eq!(
            role.rules.as_deref(),
            Some(&crate::workload::artifact_fetch_rules()[..]),
            "the operator holds exactly what it grants"
        );

        let install = build_role_install(&InstallRole::Imagebuilder, &opts()).unwrap();
        assert!(install.imagebuild_namespace.is_some());
        // The CLI adds its managed-by label to everything it renders; every
        // other field is the manifest's.
        let unlabelled = |mut m: ObjectMeta| {
            m.labels = m.labels.map(|mut l| {
                l.remove("app.kubernetes.io/managed-by");
                l
            });
            m
        };
        let mut rendered_role = install
            .roles
            .iter()
            .find(|r| r.metadata.name == role.metadata.name)
            .cloned()
            .expect("the operator's artifact Role");
        rendered_role.metadata = unlabelled(rendered_role.metadata);
        assert_eq!(rendered_role, role);
        let mut rendered_binding = install
            .role_bindings
            .iter()
            .find(|b| b.metadata.name == binding.metadata.name)
            .cloned()
            .expect("the operator's artifact RoleBinding");
        rendered_binding.metadata = unlabelled(rendered_binding.metadata);
        assert_eq!(rendered_binding, binding);
    }

    /// `install.yaml` and the clusterctl components are the operator install,
    /// applied to clusters with no build namespace: an object in it would fail
    /// `kubectl apply` and `clusterctl init`.
    #[test]
    fn an_operator_install_puts_nothing_in_the_build_namespace() {
        let install = build_operator_install(&opts(), &["cloud-hypervisor"], false).unwrap();
        let build = Some(DEFAULT_IMAGEBUILD_NAMESPACE);
        assert!(install.imagebuild_namespace.is_none());
        assert!(
            install
                .roles
                .iter()
                .all(|r| r.metadata.namespace.as_deref() != build)
        );
        assert!(
            install
                .role_bindings
                .iter()
                .all(|b| b.metadata.namespace.as_deref() != build)
        );
    }

    /// The binding names the operator where it is installed.
    #[test]
    fn the_operators_artifact_binding_follows_the_install_namespace() {
        let mut o = opts();
        o.namespace = "platform".into();
        let binding = build_operator_artifact_role_binding(&o);
        assert_eq!(
            binding.metadata.namespace.as_deref(),
            Some(DEFAULT_IMAGEBUILD_NAMESPACE)
        );
        let subject = &binding.subjects.unwrap()[0];
        assert_eq!(subject.name, "banlieue-operator");
        assert_eq!(subject.namespace.as_deref(), Some("platform"));
    }

    /// The Role lives with the objects it grants (the build namespace); the
    /// subject lives with the workload (the install namespace). That asymmetry
    /// is how cross-namespace RBAC is expressed, and getting it backwards
    /// produces a binding that silently grants nothing.
    #[test]
    fn the_imagebuilder_role_binding_crosses_namespaces_in_the_right_direction() {
        let manifests = build_role_install(&InstallRole::Imagebuilder, &opts()).unwrap();
        let binding = &manifests.role_bindings[0];

        assert_eq!(
            binding.metadata.namespace.as_deref(),
            Some(DEFAULT_IMAGEBUILD_NAMESPACE),
            "a RoleBinding must live in the same namespace as the Role it references"
        );
        assert_eq!(binding.role_ref.kind, "Role");
        assert_eq!(
            binding.role_ref.name,
            manifests.roles[0].metadata.name.clone().unwrap()
        );

        let subject = &binding.subjects.as_ref().unwrap()[0];
        assert_eq!(subject.name, "banlieue-imagebuilder");
        assert_eq!(
            subject.namespace.as_deref(),
            Some(DEFAULT_NAMESPACE),
            "the imagebuilder pod runs in the install namespace, not the build namespace"
        );
    }

    /// The registry push (ADR-0064) runs as a Job beside the artifacts PVC:
    /// the imagebuilder creates, reads and replaces it, and reads its pod's
    /// termination message — in the build namespace only, never a Secret
    /// verb beyond the cloud-config ones.
    #[test]
    fn the_imagebuilder_build_namespace_role_covers_the_push_job() {
        let manifests = build_role_install(&InstallRole::Imagebuilder, &opts()).unwrap();
        let rules = manifests.roles[0].rules.as_ref().unwrap();
        let verbs = |group: &str, resource: &str| -> Vec<String> {
            rules
                .iter()
                .filter(|r| {
                    r.api_groups.as_deref() == Some(&[group.to_string()][..])
                        && r.resources
                            .as_deref()
                            .is_some_and(|rs| rs.contains(&resource.to_string()))
                })
                .flat_map(|r| r.verbs.clone())
                .collect()
        };
        let jobs = verbs("batch", "jobs");
        for v in ["get", "create", "patch", "delete"] {
            assert!(jobs.contains(&v.to_string()), "jobs {v}: {jobs:?}");
        }
        assert_eq!(verbs("", "pods"), vec!["list".to_string()]);
        assert_eq!(
            manifests.roles[0].metadata.namespace.as_deref(),
            Some(DEFAULT_IMAGEBUILD_NAMESPACE)
        );
    }

    /// The rebuild gate reads the artifacts PVC's `deletionTimestamp` so it
    /// never recreates an `OSArtifact` over a volume still being torn down.
    /// Read-only: the imagebuilder never creates or deletes the PVC itself.
    #[test]
    fn the_imagebuilder_build_namespace_role_can_read_the_artifacts_pvc() {
        let manifests = build_role_install(&InstallRole::Imagebuilder, &opts()).unwrap();
        let rules = manifests.roles[0].rules.as_ref().unwrap();
        let pvc_verbs: Vec<String> = rules
            .iter()
            .filter(|r| {
                r.resources
                    .as_deref()
                    .is_some_and(|rs| rs.contains(&"persistentvolumeclaims".to_string()))
            })
            .flat_map(|r| r.verbs.clone())
            .collect();
        assert_eq!(pvc_verbs, vec!["get".to_string()]);
    }

    /// ADR-0115: the rebuild gate reads the artifacts PV and the node it is
    /// pinned to. Both are cluster-scoped, so the grant is on the ClusterRole,
    /// and it must stay read-only and as narrow as the gate needs.
    #[test]
    fn the_imagebuilder_cluster_role_reads_volumes_and_nodes_and_writes_neither() {
        let granted = granted_triples(&InstallRole::Imagebuilder);
        let on = |resource: &str| -> Vec<String> {
            granted
                .iter()
                .filter(|(g, r, _)| g.is_empty() && r == resource)
                .map(|(_, _, v)| v.clone())
                .collect()
        };
        assert_eq!(on("persistentvolumes"), vec!["get".to_string()]);
        assert_eq!(on("nodes"), vec!["list".to_string()]);
    }

    #[test]
    fn a_role_install_binds_its_service_account_to_its_cluster_role() {
        let manifests = build_role_install(&InstallRole::Imagebuilder, &opts()).unwrap();
        let binding = &manifests.cluster_role_bindings[0];

        assert_eq!(binding.role_ref.name, "banlieue-imagebuilder");
        let subject = &binding.subjects.as_ref().unwrap()[0];
        assert_eq!(subject.name, "banlieue-imagebuilder");
        assert_eq!(subject.namespace.as_deref(), Some(DEFAULT_NAMESPACE));
    }

    /// A backend with no `deploy/provider-<backend>/rbac/clusterrole.yaml` must
    /// fail the install loudly. Silently omitting the ClusterRole would produce
    /// a workload whose ServiceAccount is bound to a role that does not exist —
    /// a pod with no permissions, failing later with opaque 403s instead of now
    /// with a clear message.
    #[test]
    fn a_backend_without_a_cluster_role_fails_the_install() {
        let result = build_role_install(&InstallRole::Provider("hyperv".to_string()), &opts());
        let err = result.expect_err("a backend with no embedded ClusterRole must error");
        assert!(
            format!("{err:#}").contains("ClusterRole"),
            "error should name the missing ClusterRole, got: {err:#}"
        );
    }

    /// A standalone provider install must ship the namespaced Role that carries
    /// its Secret access (CHAIN-002) — the shared ClusterRole deliberately has
    /// none, because it is bound cluster-wide.
    #[test]
    fn a_provider_install_ships_its_namespaced_rbac() {
        let manifests =
            build_role_install(&InstallRole::Provider("vsphere".to_string()), &opts()).unwrap();

        assert_eq!(
            non_lease_count(&manifests.roles),
            2,
            "expected the credentials Role and the Job Role besides the leader-election one"
        );
        assert_eq!(non_lease_binding_count(&manifests.role_bindings), 2);

        let role = &manifests.roles[0];
        assert_eq!(role.metadata.namespace.as_deref(), Some(DEFAULT_NAMESPACE));

        let grants_secret_get = role.rules.as_ref().unwrap().iter().any(|r| {
            r.resources
                .as_ref()
                .is_some_and(|res| res.contains(&"secrets".to_string()))
                && r.verbs.contains(&"get".to_string())
        });
        assert!(
            grants_secret_get,
            "the namespaced Role is where a standalone provider's Secret access lives"
        );
    }

    /// `to_yaml` and `apply` are two traversals of the same struct and drifted
    /// once: the namespaced Role was emitted into `--dry-run` output but never
    /// applied, so GitOps installs worked while direct installs produced a
    /// provider with no Secret access. This pins the YAML half; the kind e2e
    /// (`kind-e2e-escape-hatch`) pins the apply half, which is what caught it.
    #[test]
    fn dry_run_output_includes_the_namespaced_rbac() {
        let manifests =
            build_role_install(&InstallRole::Provider("vsphere".to_string()), &opts()).unwrap();
        let yaml = manifests.to_yaml().unwrap();

        assert!(
            yaml.contains("kind: Role\n"),
            "Role missing from --dry-run output"
        );
        assert!(
            yaml.contains("kind: RoleBinding"),
            "RoleBinding missing from --dry-run output"
        );
    }

    // ----------------------------------------------------------------------
    // Dry run
    // ----------------------------------------------------------------------

    /// `--dry-run` must emit a stream `kubectl apply -f -` accepts, and must be
    /// usable with no cluster and no kubeconfig.
    #[test]
    fn dry_run_emits_a_multi_document_yaml_stream() {
        let manifests = build_operator_install(&opts(), &["vsphere"], false).unwrap();
        let yaml = manifests.to_yaml().expect("manifests serialize");

        assert!(yaml.starts_with("---"), "stream must open with a separator");
        assert!(yaml.contains("kind: CustomResourceDefinition"));
        assert!(yaml.contains("kind: Deployment"));
        assert!(yaml.contains("kind: ProviderClass"));
    }

    /// Applying in the wrong order fails: a CRD must exist before a CR of that
    /// kind, and RBAC must exist before the pod that uses it.
    #[test]
    fn dry_run_orders_crds_before_the_custom_resources_that_need_them() {
        let manifests = build_operator_install(&opts(), &["vsphere"], false).unwrap();
        let yaml = manifests.to_yaml().unwrap();

        let crd_at = yaml.find("kind: CustomResourceDefinition").unwrap();
        let deployment_at = yaml.find("kind: Deployment").unwrap();
        let provider_class_at = yaml.find("kind: ProviderClass").unwrap();
        let namespace_at = yaml.find("kind: Namespace").unwrap();

        assert!(namespace_at < crd_at, "Namespace first");
        assert!(crd_at < deployment_at, "CRDs before workloads");
        assert!(
            crd_at < provider_class_at,
            "the ProviderClass CRD must exist before a ProviderClass is applied"
        );
    }

    // ---------- per-backend additional Role rules ------------------------

    /// No backend's per-instance Role (the Provider's own namespace) carries
    /// `jobs`: every provider's Jobs run in the build namespace, which that
    /// Role cannot reach, and Job create in the Provider's namespace would let
    /// a pod run as the operator's ServiceAccount there.
    #[test]
    fn no_backend_gets_a_job_grant_in_its_per_instance_role() {
        for backend in [
            "vsphere",
            "libvirt",
            "proxmox",
            "azure",
            "ec2",
            "lambda-microvms",
            "cloud-hypervisor",
        ] {
            let t = triples(&backend_additional_rules(backend));
            assert!(
                !t.iter()
                    .any(|(_, r, _)| r == "jobs" || r.starts_with("pods")),
                "{backend}: {t:?}"
            );
            assert!(
                !triples(&build_provider_class(backend, &opts()).spec.additional_rules)
                    .iter()
                    .any(|(_, r, _)| r == "jobs"),
                "{backend}: the seeded class carries no Job grant"
            );
        }
    }

    /// No provider's shared ClusterRole grants `jobs` or `pods`: it is bound
    /// cluster-wide, where Job create is pod create in every namespace, as any
    /// ServiceAccount there.
    #[test]
    fn no_provider_cluster_role_grants_jobs_or_pods() {
        for backend in [
            "vsphere",
            "libvirt",
            "proxmox",
            "azure",
            "ec2",
            "lambda-microvms",
            "cloud-hypervisor",
        ] {
            let granted = granted_triples(&InstallRole::Provider(backend.to_string()));
            assert!(
                !granted
                    .iter()
                    .any(|(_, r, _)| r == "jobs" || r == "cronjobs" || r.starts_with("pods")),
                "{backend}: {granted:?}"
            );
        }
    }

    /// The operator renders each Provider's Job Role, so it must hold every
    /// rule in it (RBAC refuses a grantor what it lacks).
    #[test]
    fn the_operator_holds_every_job_rule_it_grants() {
        let operator = granted_triples(&InstallRole::Operator);
        for backend in ["vsphere", "libvirt", "azure", "ec2"] {
            let rules = crate::workload::job_rules(backend).expect("runs Jobs");
            for triple in triples(&rules) {
                assert!(operator.contains(&triple), "{backend}: {triple:?}");
            }
        }
    }

    /// A standalone provider of a backend that runs Jobs gets the same Job
    /// verbs the operator renders, as a Role in the build namespace bound to
    /// its ServiceAccount in the install namespace; the others get none.
    #[test]
    fn a_standalone_provider_gets_its_job_role_in_the_build_namespace() {
        for backend in ["vsphere", "libvirt", "azure", "ec2"] {
            let role = InstallRole::Provider(backend.to_string());
            let manifests = build_role_install(&role, &opts()).unwrap();
            let name = format!("{}-jobs", role.name());
            let jobs = manifests
                .roles
                .iter()
                .find(|r| r.metadata.name.as_deref() == Some(name.as_str()))
                .unwrap_or_else(|| panic!("{backend}: no {name} Role"));
            assert_eq!(
                jobs.metadata.namespace.as_deref(),
                Some(DEFAULT_IMAGEBUILD_NAMESPACE)
            );
            assert_eq!(jobs.rules, crate::workload::job_rules(backend));
            let binding = manifests
                .role_bindings
                .iter()
                .find(|b| b.metadata.name.as_deref() == Some(name.as_str()))
                .unwrap_or_else(|| panic!("{backend}: no {name} RoleBinding"));
            assert_eq!(
                binding.metadata.namespace.as_deref(),
                Some(DEFAULT_IMAGEBUILD_NAMESPACE)
            );
            assert_eq!(binding.role_ref.name, name);
            let subject = &binding.subjects.as_ref().unwrap()[0];
            assert_eq!(subject.name, role.name());
            assert_eq!(subject.namespace.as_deref(), Some(DEFAULT_NAMESPACE));
        }
        for backend in ["proxmox", "cloud-hypervisor"] {
            let role = InstallRole::Provider(backend.to_string());
            assert!(
                build_provider_jobs_role(&role, &opts()).is_none(),
                "{backend}"
            );
        }
        assert!(build_provider_jobs_role(&InstallRole::Imagebuilder, &opts()).is_none());
    }

    /// The static vSphere manifest grants what bootstrap grants.
    #[test]
    fn the_static_vsphere_job_role_matches_what_bootstrap_builds() {
        let manifest = include_str!("../../../deploy/provider-vsphere/rbac/role-jobs.yaml");
        let mut docs = manifest.split("\n---\n");
        let declared: Role = serde_saphyr::from_str(docs.next().unwrap()).unwrap();
        let declared_binding: RoleBinding =
            serde_saphyr::from_str(docs.next().expect("a RoleBinding document")).unwrap();
        let (built, binding) =
            build_provider_jobs_role(&InstallRole::Provider("vsphere".to_string()), &opts())
                .expect("vSphere runs Jobs");
        assert_eq!(built.metadata.name, declared.metadata.name);
        assert_eq!(built.metadata.namespace, declared.metadata.namespace);
        assert_eq!(built.rules, declared.rules);
        assert_eq!(binding.role_ref, declared_binding.role_ref);
        assert_eq!(binding.subjects, declared_binding.subjects);
    }

    /// Server-side apply to an object that does not exist yet is a **create**.
    /// A role with `patch` but not `create` therefore works for updates and
    /// fails the first time it has to make the object — which is the only time
    /// that matters for a build pipeline.
    ///
    /// This was a real 403 on a live cluster: the imagebuilder's role carried
    /// `patch` with a comment claiming it "covers server-side apply
    /// (create-or-update in one call)", and every OSArtifact creation was
    /// rejected. Unit tests could not see it — the reconciler's SSA call is
    /// mocked, and RBAC is only evaluated by a real apiserver.
    #[test]
    fn a_role_that_server_side_applies_an_object_can_also_create_it() {
        // (role, apiGroup, resource) pairs where the reconciler uses SSA to
        // bring an object into existence, not merely to update one.
        let applied: &[(InstallRole, &str, &str)] =
            &[(InstallRole::Imagebuilder, "build.kairos.io", "osartifacts")];

        for (role, group, resource) in applied {
            let granted = granted_triples(role);
            for verb in ["create", "patch"] {
                assert!(
                    granted.contains(&(
                        (*group).to_string(),
                        (*resource).to_string(),
                        verb.to_string()
                    )),
                    "{} must grant {verb} on {resource} ({group}): server-side \
                     apply creates the object when it is absent",
                    role.name()
                );
            }
        }
    }

    // ---------- namespace hardening (ADR-0016) ---------------------------

    /// The bootstrap CLI must produce the same PodSecurity posture as the
    /// shipped `deploy/controller/namespace.yaml`. It did not: `build_namespace`
    /// set only the app label, so installing via the documented CLI path
    /// (ADR-0013) yielded a control-plane namespace with **no admission floor**,
    /// while the manifest path enforced `restricted`.
    ///
    /// ADR-0016's entire argument — confine the privileged exception to the
    /// build namespace so `banlieue-system` keeps `restricted` — is void if
    /// `banlieue-system` never had it.
    #[test]
    fn the_control_plane_namespace_enforces_restricted() {
        let ns = build_namespace(DEFAULT_NAMESPACE);
        let labels = ns.metadata.labels.expect("namespace must carry labels");
        assert_eq!(
            labels
                .get("pod-security.kubernetes.io/enforce")
                .map(String::as_str),
            Some("restricted"),
            "the control-plane namespace must enforce restricted"
        );
        for k in ["audit", "warn"] {
            assert_eq!(
                labels
                    .get(&format!("pod-security.kubernetes.io/{k}"))
                    .map(String::as_str),
                Some("restricted"),
                "{k} must also be restricted"
            );
        }
    }

    /// kairos' OSArtifact builder needs `privileged: true`, which `baseline`
    /// denies as well as `restricted` — so the build namespace must enforce
    /// `privileged`, i.e. no enforcement at all (ADR-0016).
    #[test]
    fn the_build_namespace_admits_privileged_builds() {
        let ns = build_imagebuild_namespace(DEFAULT_IMAGEBUILD_NAMESPACE);
        let labels = ns.metadata.labels.expect("namespace must carry labels");
        assert_eq!(
            labels
                .get("pod-security.kubernetes.io/enforce")
                .map(String::as_str),
            Some("privileged"),
            "kairos build pods cannot run under restricted or baseline"
        );
    }

    /// Enforcement is off there, so audit and warn must stay at `restricted`:
    /// otherwise a *new* privileged workload appearing in the build namespace
    /// is indistinguishable from the one we knowingly allowed.
    #[test]
    fn the_build_namespace_still_audits_and_warns_at_restricted() {
        let ns = build_imagebuild_namespace(DEFAULT_IMAGEBUILD_NAMESPACE);
        let labels = ns.metadata.labels.expect("namespace must carry labels");
        for k in ["audit", "warn"] {
            assert_eq!(
                labels
                    .get(&format!("pod-security.kubernetes.io/{k}"))
                    .map(String::as_str),
                Some("restricted"),
                "{k} must remain restricted so violations stay visible"
            );
        }
    }

    /// The two namespaces must be distinct — the whole point of ADR-0016.
    #[test]
    fn the_build_namespace_is_not_the_control_plane_namespace() {
        assert_ne!(
            DEFAULT_NAMESPACE, DEFAULT_IMAGEBUILD_NAMESPACE,
            "granting privileged in the control-plane namespace would remove \
             the admission floor from the controller, the operator (an RBAC \
             grantor) and every provider pod"
        );
    }

    // ---------- build scheduling through the installer --------------------

    /// The operator forwards build scheduling to provider workloads and the
    /// imagebuilder sets it on OSArtifacts, but neither can be configured if
    /// the installer cannot pass it. Without this the documented install path
    /// produces a cluster where the flags must be patched on by hand.
    #[test]
    fn both_scheduling_consumers_receive_the_flags() {
        let opts = InstallOptions {
            build_node_selector: vec!["banlieue.io/imagebuild=true".to_string()],
            build_toleration: vec!["dedicated=imagebuild:NoSchedule".to_string()],
            image_digest: None,
            ..opts()
        };

        for role in [InstallRole::Operator, InstallRole::Imagebuilder] {
            let args = role.args_with(&opts);
            assert!(
                args.windows(2).any(|w| {
                    w[0] == "--build-node-selector" && w[1] == "banlieue.io/imagebuild=true"
                }),
                "{} must receive the selector: {args:?}",
                role.name()
            );
            assert!(
                args.windows(2).any(|w| {
                    w[0] == "--build-toleration" && w[1] == "dedicated=imagebuild:NoSchedule"
                }),
                "{} must receive the toleration: {args:?}",
                role.name()
            );
        }
    }

    /// ADR-0131: the operator serves only its own namespace unless told
    /// otherwise, so the installer must be able to tell it, or a multi-tenant
    /// install needs the Deployment patched by hand.
    #[test]
    fn only_the_operator_receives_the_watch_namespace_selector() {
        let opts = InstallOptions {
            watch_namespace_selector: Some("banlieue.io/tenant=true".to_string()),
            ..opts()
        };
        let args = InstallRole::Operator.args_with(&opts);
        assert!(
            args.windows(2).any(|w| {
                w[0] == "--watch-namespace-selector" && w[1] == "banlieue.io/tenant=true"
            }),
            "operator must receive the selector: {args:?}"
        );
        for role in [InstallRole::Controller, InstallRole::Imagebuilder] {
            let args = role.args_with(&opts);
            assert!(
                !args.iter().any(|a| a == "--watch-namespace-selector"),
                "{} does not declare the flag: {args:?}",
                role.name()
            );
        }
    }

    /// Omitted entirely when unset: clap rejects an empty value.
    #[test]
    fn no_watch_namespace_selector_is_passed_when_unset() {
        let args = InstallRole::Operator.args_with(&opts());
        assert!(!args.iter().any(|a| a == "--watch-namespace-selector"));
    }

    /// The controller has nothing to do with image builds; giving it flags it
    /// does not declare would make it fail to start.
    #[test]
    fn the_controller_is_not_given_build_scheduling_flags() {
        let opts = InstallOptions {
            build_node_selector: vec!["a=b".to_string()],
            build_toleration: vec!["k=v:NoSchedule".to_string()],
            image_digest: None,
            ..opts()
        };
        let args = InstallRole::Controller.args_with(&opts);
        assert!(
            !args.iter().any(|a| a == "--build-node-selector"),
            "{args:?}"
        );
        assert!(!args.iter().any(|a| a == "--build-toleration"), "{args:?}");
    }

    #[test]
    fn unset_scheduling_emits_no_flags() {
        // clap rejects an empty value, so an unset selector must be omitted
        // rather than passed as "".
        let args = InstallRole::Imagebuilder.args_with(&opts());
        assert!(
            !args
                .iter()
                .any(|a| a == "--build-node-selector" || a == "--build-toleration"),
            "{args:?}"
        );
    }

    // ---------- the pre-lay image (ADR-0113, amendment 2026-11-04) --------

    /// The value following `flag` in `args`, if any.
    fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.windows(2)
            .find(|w| w[0] == flag)
            .map(|w| w[1].as_str())
    }

    /// The imagebuilder is told which pre-lay image to run, for the version
    /// being installed, not left to the binary's own default.
    #[test]
    fn the_imagebuilder_gets_the_published_prelay_image() {
        let args = InstallRole::Imagebuilder.args_with(&opts());
        assert_eq!(
            flag_value(&args, "--prelay-image"),
            Some("ghcr.io/firestoned/banlieue-prelay:v0.1.0")
        );
    }

    /// A mirrored cluster cannot pull ghcr.io: the pre-lay image follows
    /// `--registry` like every other banlieue image.
    #[test]
    fn the_prelay_image_follows_a_registry_override() {
        let opts = InstallOptions {
            registry: Some("registry.internal:5000".to_string()),
            ..opts()
        };
        assert_eq!(
            prelay_install_image(&opts),
            "registry.internal:5000/banlieue-prelay:v0.1.0"
        );
    }

    /// A privileged Job pulled by a mutable tag can change under a running
    /// cluster (ADR-0103); `--prelay-image-digest` pins it, mirror or not.
    #[test]
    fn a_prelay_digest_pins_the_prelay_image() {
        let opts = InstallOptions {
            registry: Some("registry.internal:5000".to_string()),
            prelay_image_digest: Some(VALID_DIGEST.to_string()),
            ..opts()
        };
        let args = InstallRole::Imagebuilder.args_with(&opts);
        assert_eq!(
            flag_value(&args, "--prelay-image"),
            Some(format!("registry.internal:5000/banlieue-prelay:v0.1.0@{VALID_DIGEST}").as_str())
        );
    }

    /// `--image-digest` is the banlieue image's digest; it must never be
    /// applied to the pre-lay image, which is different bytes.
    #[test]
    fn the_banlieue_digest_does_not_pin_the_prelay_image() {
        let opts = InstallOptions {
            image_digest: Some(VALID_DIGEST.to_string()),
            ..opts()
        };
        assert_eq!(
            prelay_install_image(&opts),
            "ghcr.io/firestoned/banlieue-prelay:v0.1.0"
        );
    }

    /// Only the imagebuilder declares `--prelay-image`; any other role given
    /// it would refuse to start.
    #[test]
    fn only_the_imagebuilder_gets_the_prelay_image() {
        for role in [
            InstallRole::Controller,
            InstallRole::Operator,
            InstallRole::Provider("libvirt".to_string()),
        ] {
            let args = role.args_with(&opts());
            assert_eq!(flag_value(&args, "--prelay-image"), None, "{role:?}");
        }
    }

    /// `bootstrap imagebuilder --prelay-image-digest` takes only a sha256
    /// digest and reaches the install options.
    #[test]
    fn the_prelay_digest_flag_is_parsed_and_validated() {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            target: BootstrapTarget,
        }
        let parsed = Wrapper::try_parse_from([
            "bootstrap",
            "imagebuilder",
            "--prelay-image-digest",
            VALID_DIGEST,
        ])
        .expect("a valid digest parses");
        let BootstrapTarget::Imagebuilder {
            common,
            prelay_image_digest,
            ..
        } = parsed.target
        else {
            panic!("expected the imagebuilder target");
        };
        let (opts, _) = common.split();
        assert_eq!(
            opts.with_prelay_digest(prelay_image_digest)
                .prelay_image_digest
                .as_deref(),
            Some(VALID_DIGEST)
        );
        assert!(
            Wrapper::try_parse_from(["bootstrap", "imagebuilder", "--prelay-image-digest", "v1"])
                .is_err()
        );
        assert!(
            Wrapper::try_parse_from([
                "bootstrap",
                "operator",
                "--prelay-image-digest",
                VALID_DIGEST
            ])
            .is_err(),
            "only the imagebuilder install takes it"
        );
    }

    // ---------- push image and Azure guest image (ADR-0171) ---------------

    /// A digest-pinned Azure guest helper bundle reference.
    const PINNED_GUEST: &str = "ghcr.io/firestoned/banlieue-azure-guest@sha256:0f756fa0c0ffee00112233445566778899aabbccddeeff001122334455667788";

    /// The imagebuilder's measure, push and publish Jobs run the banlieue
    /// image. Left to the binary's default they run the release tag the
    /// binary was cut from, which on a pre-release install predates the Job
    /// subcommands the running imagebuilder asks for (found live: `banlieue
    /// imagebuilder digest` refused as an unrecognized subcommand).
    #[test]
    fn the_imagebuilder_jobs_run_the_installed_image() {
        let opts = InstallOptions {
            registry: Some("registry.internal:5000".to_string()),
            image_digest: Some(VALID_DIGEST.to_string()),
            ..opts()
        };
        let args = InstallRole::Imagebuilder.args_with(&opts);
        assert_eq!(
            flag_value(&args, "--push-image"),
            Some(install_image(&opts).as_str())
        );
    }

    /// Only the imagebuilder declares `--push-image` and
    /// `--azure-guest-image`; any other role given them would refuse to start.
    #[test]
    fn only_the_imagebuilder_gets_the_job_and_guest_images() {
        let opts = opts().with_azure_guest_image(Some(PINNED_GUEST.to_string()));
        for role in [
            InstallRole::Controller,
            InstallRole::Operator,
            InstallRole::Provider("azure".to_string()),
        ] {
            let args = role.args_with(&opts);
            assert_eq!(flag_value(&args, "--push-image"), None, "{role:?}");
            assert_eq!(flag_value(&args, "--azure-guest-image"), None, "{role:?}");
        }
    }

    /// Without `--azure-guest-image` the flag is omitted entirely: the
    /// imagebuilder then refuses Azure builds with `AzureGuestImageUnset`
    /// rather than building an image that cannot report ready.
    #[test]
    fn no_azure_guest_image_means_no_flag() {
        let args = InstallRole::Imagebuilder.args_with(&opts());
        assert_eq!(flag_value(&args, "--azure-guest-image"), None);
    }

    /// A set Azure guest image reaches the imagebuilder verbatim.
    #[test]
    fn the_azure_guest_image_reaches_the_imagebuilder() {
        let opts = opts().with_azure_guest_image(Some(PINNED_GUEST.to_string()));
        let args = InstallRole::Imagebuilder.args_with(&opts);
        assert_eq!(flag_value(&args, "--azure-guest-image"), Some(PINNED_GUEST));
    }

    /// `bootstrap imagebuilder --azure-guest-image` takes only a
    /// digest-pinned reference (the bundle is unpacked into every Azure
    /// image's root filesystem), and only on the imagebuilder target.
    #[test]
    fn the_azure_guest_image_flag_is_parsed_and_validated() {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            target: BootstrapTarget,
        }
        let parsed = Wrapper::try_parse_from([
            "bootstrap",
            "imagebuilder",
            "--azure-guest-image",
            PINNED_GUEST,
        ])
        .expect("a digest-pinned reference parses");
        let BootstrapTarget::Imagebuilder {
            azure_guest_image, ..
        } = parsed.target
        else {
            panic!("expected the imagebuilder target");
        };
        assert_eq!(azure_guest_image.as_deref(), Some(PINNED_GUEST));

        for bad in [
            "ghcr.io/firestoned/banlieue-azure-guest:v0.6.0",
            "ghcr.io/firestoned/banlieue-azure-guest@sha256:abc",
            "@sha256:0f756fa0c0ffee00112233445566778899aabbccddeeff001122334455667788",
        ] {
            assert!(
                Wrapper::try_parse_from(["bootstrap", "imagebuilder", "--azure-guest-image", bad])
                    .is_err(),
                "{bad} must be refused"
            );
        }
        assert!(
            Wrapper::try_parse_from(["bootstrap", "operator", "--azure-guest-image", PINNED_GUEST])
                .is_err(),
            "only the imagebuilder install takes it"
        );
    }

    /// The EC2 guest image (ADR-0175) reaches the imagebuilder verbatim,
    /// is omitted when unset, and never reaches another role.
    #[test]
    fn the_ec2_guest_image_reaches_only_the_imagebuilder() {
        let pinned = PINNED_GUEST.replace("azure", "ec2");
        let unset = InstallRole::Imagebuilder.args_with(&opts());
        assert_eq!(flag_value(&unset, "--ec2-guest-image"), None);
        let opts = opts().with_ec2_guest_image(Some(pinned.clone()));
        let args = InstallRole::Imagebuilder.args_with(&opts);
        assert_eq!(
            flag_value(&args, "--ec2-guest-image"),
            Some(pinned.as_str())
        );
        for role in [
            InstallRole::Controller,
            InstallRole::Operator,
            InstallRole::Provider("ec2".to_string()),
        ] {
            assert_eq!(
                flag_value(&role.args_with(&opts), "--ec2-guest-image"),
                None,
                "{role:?}"
            );
        }
    }

    #[test]
    fn the_ec2_guest_image_flag_is_parsed_and_validated() {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            target: BootstrapTarget,
        }
        let pinned = PINNED_GUEST.replace("azure", "ec2");
        let parsed = Wrapper::try_parse_from([
            "bootstrap",
            "imagebuilder",
            "--ec2-guest-image",
            pinned.as_str(),
        ])
        .expect("a digest-pinned reference parses");
        let BootstrapTarget::Imagebuilder {
            ec2_guest_image, ..
        } = parsed.target
        else {
            panic!("expected the imagebuilder target");
        };
        assert_eq!(ec2_guest_image.as_deref(), Some(pinned.as_str()));
        assert!(
            Wrapper::try_parse_from([
                "bootstrap",
                "imagebuilder",
                "--ec2-guest-image",
                "ghcr.io/firestoned/banlieue-ec2-guest:v0.6.1",
            ])
            .is_err()
        );
    }

    /// The arm64 EC2 guest image (ADR-0175, amendment 2026-12-03) reaches
    /// the imagebuilder as its own flag, independent of the amd64 one, and
    /// never reaches another role.
    #[test]
    fn the_ec2_guest_image_arm64_reaches_only_the_imagebuilder() {
        let pinned = PINNED_GUEST.replace("azure", "ec2");
        let unset = InstallRole::Imagebuilder.args_with(&opts());
        assert_eq!(flag_value(&unset, "--ec2-guest-image-arm64"), None);
        let opts = opts().with_ec2_guest_image_arm64(Some(pinned.clone()));
        let args = InstallRole::Imagebuilder.args_with(&opts);
        assert_eq!(
            flag_value(&args, "--ec2-guest-image-arm64"),
            Some(pinned.as_str())
        );
        assert_eq!(flag_value(&args, "--ec2-guest-image"), None);
        for role in [
            InstallRole::Controller,
            InstallRole::Operator,
            InstallRole::Provider("ec2".to_string()),
        ] {
            assert_eq!(
                flag_value(&role.args_with(&opts), "--ec2-guest-image-arm64"),
                None,
                "{role:?}"
            );
        }
    }

    #[test]
    fn the_ec2_guest_image_arm64_flag_is_parsed_and_validated() {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrapper {
            #[command(subcommand)]
            target: BootstrapTarget,
        }
        let pinned = PINNED_GUEST.replace("azure", "ec2");
        let parsed = Wrapper::try_parse_from([
            "bootstrap",
            "imagebuilder",
            "--ec2-guest-image-arm64",
            pinned.as_str(),
        ])
        .expect("a digest-pinned reference parses");
        let BootstrapTarget::Imagebuilder {
            ec2_guest_image,
            ec2_guest_image_arm64,
            ..
        } = parsed.target
        else {
            panic!("expected the imagebuilder target");
        };
        assert_eq!(ec2_guest_image, None);
        assert_eq!(ec2_guest_image_arm64.as_deref(), Some(pinned.as_str()));
        assert!(
            Wrapper::try_parse_from([
                "bootstrap",
                "imagebuilder",
                "--ec2-guest-image-arm64",
                "ghcr.io/firestoned/banlieue-ec2-guest:v0.7.0-arm64",
            ])
            .is_err()
        );
    }

    // ---------- digest pinning --------------------------------------------

    /// A Deployment built from a mutable tag has a spec that is identical
    /// across image pushes, so a new image triggers no rollout and pods keep
    /// running old layers. `imagePullPolicy: Always` does not save it — that
    /// only applies when a pod is created. Observed on the homelab cluster:
    /// a provider pod ran an hour-old digest while looking perfectly healthy.
    #[test]
    fn a_seeded_class_can_be_pinned_to_a_digest() {
        let opts = InstallOptions {
            image_digest: Some("sha256:0f756fa0".to_string()),
            ..opts()
        };
        let class = build_provider_class("libvirt", &opts);
        let reference = class.spec.image.as_ref().expect("image").reference();
        assert!(
            reference.ends_with("@sha256:0f756fa0"),
            "the class must pin the digest: {reference}"
        );
        assert!(
            reference.contains(":v0.1.0"),
            "and keep the tag as documentation of intent: {reference}"
        );
    }

    const VALID_DIGEST: &str =
        "sha256:0f756fa0c0ffee00112233445566778899aabbccddeeff001122334455667788";

    fn container_image(deployment: &Deployment) -> String {
        deployment
            .spec
            .template
            .spec
            .as_ref()
            .expect("pod spec")
            .containers[0]
            .image
            .clone()
            .expect("image")
    }

    /// `--image-digest` pinned only the seeded classes, so a digest-pinned
    /// install still ran the controller, operator and imagebuilder from a
    /// mutable tag (ADR-0103). Every banlieue workload bootstrap writes must
    /// carry the digest, with the tag kept beside it.
    #[test]
    fn a_digest_pins_every_installed_workload() {
        let opts = InstallOptions {
            image_digest: Some(VALID_DIGEST.to_string()),
            ..opts()
        };
        for role in [
            InstallRole::Controller,
            InstallRole::Operator,
            InstallRole::Imagebuilder,
            InstallRole::Provider("vsphere".to_string()),
        ] {
            let image = container_image(&build_deployment(&role, &opts));
            assert_eq!(
                image,
                format!("ghcr.io/firestoned/banlieue:v0.1.0@{VALID_DIGEST}"),
                "{role:?} must be pinned"
            );
        }
    }

    #[test]
    fn without_a_digest_workloads_reference_their_tag() {
        let image = container_image(&build_deployment(&InstallRole::Operator, &opts()));
        assert_eq!(image, "ghcr.io/firestoned/banlieue:v0.1.0");
    }

    /// A mirrored install pins the mirror's copy; the digest is the same bytes.
    #[test]
    fn a_digest_follows_a_registry_override() {
        let opts = InstallOptions {
            registry: Some("registry.internal:5000".to_string()),
            image_digest: Some(VALID_DIGEST.to_string()),
            ..opts()
        };
        assert_eq!(
            install_image(&opts),
            format!("registry.internal:5000/banlieue:v0.1.0@{VALID_DIGEST}")
        );
    }

    /// A malformed digest would only surface as an `ErrImagePull` on every
    /// pod after the install "succeeded"; refuse it at the command line.
    #[test]
    fn the_digest_flag_accepts_only_a_sha256_digest() {
        assert_eq!(
            parse_image_digest(VALID_DIGEST).as_deref(),
            Ok(VALID_DIGEST)
        );
        for bad in [
            "",
            "0f756fa0c0ffee00112233445566778899aabbccddeeff001122334455667788",
            "sha256:0f756fa0",
            "sha256:0F756FA0C0FFEE00112233445566778899AABBCCDDEEFF001122334455667788",
            "sha512:0f756fa0c0ffee00112233445566778899aabbccddeeff001122334455667788",
            "@sha256:0f756fa0c0ffee00112233445566778899aabbccddeeff001122334455667788",
        ] {
            assert!(parse_image_digest(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn without_a_digest_a_class_still_references_its_tag() {
        let class = build_provider_class("libvirt", &opts());
        assert!(
            !class
                .spec
                .image
                .as_ref()
                .expect("image")
                .reference()
                .contains('@')
        );
    }

    // ------------------------------------------------------------------
    // The CRD list must not drift from crdgen's
    // ------------------------------------------------------------------

    /// `banlieue bootstrap` installs whatever `build_crds` lists, while
    /// GitOps installs whatever `crdgen` wrote into `deploy/crds/`. Nothing
    /// links the two but this test — and a CRD present in one and absent
    /// from the other is invisible until a controller's first patch fails
    /// with "no matches for kind". Found exactly that way: `LibvirtMachine`
    /// (ADR-0050) reached `deploy/crds/` and `crdgen`, but not here.
    #[test]
    fn bootstrap_installs_every_crd_that_is_generated_into_deploy() {
        use std::collections::BTreeSet;

        let installed: BTreeSet<String> = all_crds()
            .iter()
            .map(|c| c.metadata.name.clone().unwrap_or_default())
            .collect();

        let generated: BTreeSet<String> =
            std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/crds"))
                .expect("deploy/crds must exist")
                .filter_map(|e| {
                    let path = e.ok()?.path();
                    if path.extension()? != "yaml" {
                        return None;
                    }
                    let doc = std::fs::read_to_string(&path).ok()?;
                    let crd: serde_json::Value = serde_saphyr::from_str(&doc).ok()?;
                    Some(crd.get("metadata")?.get("name")?.as_str()?.to_string())
                })
                .collect();

        assert!(!generated.is_empty(), "no CRDs found in deploy/crds");
        let missing: Vec<&String> = generated.difference(&installed).collect();
        assert!(
            missing.is_empty(),
            "these CRDs are in deploy/crds but `banlieue bootstrap` would not \
             install them: {missing:?}. Add them to all_crds()."
        );
        let extra: Vec<&String> = installed.difference(&generated).collect();
        assert!(
            extra.is_empty(),
            "these CRDs are installed by bootstrap but were never generated \
             into deploy/crds: {extra:?}. Run the regen-crds skill."
        );
    }

    // ----------------------------------------------------------------------
    // cloud-hypervisor: External (ADR-0060 Decisions 3 and 5)
    // ----------------------------------------------------------------------

    fn triples(rules: &[PolicyRule]) -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        for r in rules {
            for g in r.api_groups.clone().unwrap_or_default() {
                for res in r.resources.clone().unwrap_or_default() {
                    for v in &r.verbs {
                        out.push((g.clone(), res.clone(), v.clone()));
                    }
                }
            }
        }
        out
    }

    #[test]
    fn the_seeded_cloud_hypervisor_class_is_external_and_carries_its_machine_rules() {
        let class = build_provider_class("cloud-hypervisor", &opts());
        assert_eq!(
            class.spec.deployment_mode(),
            banlieue_api::banlieue::ProviderDeployment::External
        );
        assert!(
            class.spec.image.is_none(),
            "nothing is deployed, so no image"
        );
        let t = triples(&class.spec.additional_rules);
        for want in [
            ("cloudhypervisormachines", "patch"),
            ("cloudhypervisormachines/status", "patch"),
            ("cloudhypervisormachines/finalizers", "update"),
        ] {
            assert!(
                t.iter().any(|(g, r, v)| g == "infrastructure.banlieue.io"
                    && r == want.0
                    && v == want.1),
                "{want:?} missing from {t:?}"
            );
        }
        assert!(
            !t.iter().any(|(_, _, v)| v == "create" || v == "delete"),
            "the controller owns machines; the provider never creates or deletes them"
        );
        assert!(
            crate::reconciler::providerclass::assess(&class.spec, true).is_ready(),
            "the seeded class must pass the operator's own readiness check"
        );
    }

    /// RBAC refuses a grantor any permission it does not hold. Every rule the
    /// operator writes into an External provider's Role must therefore be in
    /// its ClusterRole — except the token rule, which it holds only in its
    /// namespaced Role so it can never mint tokens cluster-wide.
    #[test]
    fn the_operator_holds_every_rule_it_grants_an_external_provider() {
        let class = build_provider_class("cloud-hypervisor", &opts());
        let inputs = crate::workload::WorkloadInputs {
            class_name: "cloud-hypervisor",
            class: &class.spec,
            provider_name: "host-a",
            provider_namespace: "banlieue-system",
            workload_namespace: "banlieue-system",
            credentials_secret: None,
            build_toleration: &[],
            ca_bundle_config_map: None,
            ca_bundle_secret: None,
            watch_namespace_selector: None,
            azure_openbao: None,
            lambda_microvms_quota: None,
            owner: None,
        };
        let role = crate::workload::build_role(&inputs);
        let cluster = granted_triples(&InstallRole::Operator);
        let namespaced = triples(&build_operator_token_role(&opts()).rules.unwrap_or_default());
        for (g, r, v) in triples(&role.rules.unwrap_or_default()) {
            let held = cluster.contains(&(g.clone(), r.clone(), v.clone()))
                || namespaced.contains(&(g.clone(), r.clone(), v.clone()));
            assert!(held, "operator cannot grant {v} on {r:?} (group {g:?})");
            if r == "serviceaccounts/token" {
                assert!(
                    !cluster.contains(&(g.clone(), r.clone(), v.clone())),
                    "token minting must never be cluster-wide for the operator"
                );
            }
        }
    }

    #[test]
    fn bootstrap_emits_the_operator_token_role_as_the_manifest_declares() {
        let manifest = include_str!("../../../deploy/operator/rbac/role.yaml");
        let first = manifest.split("\n---\n").next().unwrap();
        let declared: Role = serde_saphyr::from_str(first).unwrap();
        let built = build_operator_token_role(&opts());
        assert_eq!(built.metadata.name, declared.metadata.name);
        assert_eq!(built.rules, declared.rules);

        let install = build_operator_install(&opts(), &["cloud-hypervisor"], false).unwrap();
        assert!(
            install
                .roles
                .iter()
                .any(|r| r.metadata.name == declared.metadata.name)
        );
        assert!(
            install
                .role_bindings
                .iter()
                .any(|b| b.metadata.name == declared.metadata.name)
        );
    }

    /// `ensure_finalizer` / `remove_finalizer` are merge patches on the
    /// object itself, so every kind the controller finalizes needs `patch`
    /// on the main resource, not only `<kind>/finalizers`. Claims lacked it,
    /// and no claim ever bound on a bootstrap install (found live, roadmap
    /// 17 phase G, 2026-10-09); `live_claim.rs` runs as cluster admin and
    /// could not see it.
    #[test]
    fn the_controller_may_patch_every_kind_it_finalizes() {
        let role = InstallRole::Controller.cluster_role().unwrap();
        let granted = triples(&role.rules.unwrap_or_default());
        for kind in ["virtualmachines", "vmimages", "virtualmachineclaims"] {
            assert!(
                granted
                    .iter()
                    .any(|(g, r, v)| g == "banlieue.io" && r == kind && v == "patch"),
                "controller cannot patch {kind}, so it cannot add its finalizer"
            );
        }
    }

    /// ADR-0130: selector mode lists and watches `Namespace` objects, and the
    /// startup probe lists them. Without the grant a selector install never
    /// becomes ready. It is read-only: the controller must not be able to
    /// relabel a namespace, which would let it choose its own scope.
    #[test]
    fn the_controller_may_only_read_namespaces() {
        let role = InstallRole::Controller.cluster_role().unwrap();
        let granted = triples(&role.rules.unwrap_or_default());
        let verbs: Vec<&str> = granted
            .iter()
            .filter(|(g, r, _)| g.is_empty() && r == "namespaces")
            .map(|(_, _, v)| v.as_str())
            .collect();
        for needed in ["get", "list", "watch"] {
            assert!(
                verbs.contains(&needed),
                "controller cannot {needed} namespaces"
            );
        }
        assert!(
            verbs.iter().all(|v| ["get", "list", "watch"].contains(v)),
            "controller must not write namespaces: {verbs:?}"
        );
    }

    /// ADR-0131: `--watch-namespace-selector` makes the operator list and
    /// watch Namespaces to learn which are served. Read-only: an operator
    /// that could relabel a namespace could choose its own scope.
    #[test]
    fn the_operator_may_only_read_namespaces() {
        let role = InstallRole::Operator.cluster_role().unwrap();
        let granted = triples(&role.rules.unwrap_or_default());
        let verbs: Vec<&str> = granted
            .iter()
            .filter(|(g, r, _)| g.is_empty() && r == "namespaces")
            .map(|(_, _, v)| v.as_str())
            .collect();
        for needed in ["get", "list", "watch"] {
            assert!(
                verbs.contains(&needed),
                "operator cannot {needed} namespaces"
            );
        }
        assert!(
            verbs.iter().all(|v| ["get", "list", "watch"].contains(v)),
            "operator must not write namespaces: {verbs:?}"
        );
    }

    /// The controller resolves `spec.userData` Secrets and ConfigMaps in the
    /// install namespace (ADR-0025, ADR-0038) through a namespaced Role. A
    /// bootstrap install without it 403s on the first VirtualMachine that
    /// carries user-data, which on a pool means no member ever schedules.
    #[test]
    fn bootstrap_emits_the_controller_userdata_role_as_the_manifest_declares() {
        let declared: Role =
            serde_saphyr::from_str(include_str!("../../../deploy/controller/rbac/role.yaml"))
                .unwrap();
        let declared_binding: RoleBinding = serde_saphyr::from_str(include_str!(
            "../../../deploy/controller/rbac/rolebinding.yaml"
        ))
        .unwrap();

        let install = build_operator_install(&opts(), &["cloud-hypervisor"], false).unwrap();
        let built = install
            .roles
            .iter()
            .find(|r| r.metadata.name == declared.metadata.name)
            .expect("bootstrap emits the controller's user-data Role");
        assert_eq!(built.rules, declared.rules);
        assert_eq!(built.metadata.namespace, Some(opts().namespace));

        let binding = install
            .role_bindings
            .iter()
            .find(|b| b.metadata.name == declared_binding.metadata.name)
            .expect("bootstrap emits the controller's user-data RoleBinding");
        assert_eq!(binding.role_ref, declared_binding.role_ref);
        let subject = &binding.subjects.as_ref().unwrap()[0];
        assert_eq!(subject.kind, "ServiceAccount");
        assert_eq!(subject.name, InstallRole::Controller.name());
        assert_eq!(subject.namespace, Some(opts().namespace));
    }

    // ----------------------------------------------------------------------
    // Cluster API aggregation and clusterctl packaging (ADR-0096)
    // ----------------------------------------------------------------------

    /// Label CAPI's manager ClusterRole aggregates on.
    const CAPI_AGGREGATE_LABEL: &str = "cluster.x-k8s.io/aggregate-to-manager";

    /// Label ADR-0005 stamps on every CRD that satisfies a CAPI v1beta2
    /// contract.
    const CAPI_CONTRACT_LABEL: &str = "cluster.x-k8s.io/v1beta2";

    /// The group the aggregate role is confined to.
    const INFRASTRUCTURE_GROUP: &str = "infrastructure.banlieue.io";

    /// What CAPI's manager needs on an infrastructure kind: MachineSets create
    /// machines from templates, and deleting a Machine deletes its
    /// infrastructure object.
    const CAPI_VERBS: [&str; 7] = [
        "get", "list", "watch", "create", "update", "patch", "delete",
    ];

    fn capi_role() -> ClusterRole {
        build_capi_aggregate_cluster_role().expect("embedded CAPI aggregate role parses")
    }

    #[test]
    fn capi_aggregate_role_is_named_and_aggregated_to_the_capi_manager() {
        let role = capi_role();
        assert_eq!(CAPI_AGGREGATE_CLUSTER_ROLE, "banlieue-capi-infrastructure");
        assert_eq!(
            role.metadata.name.as_deref(),
            Some(CAPI_AGGREGATE_CLUSTER_ROLE)
        );
        let labels = role.metadata.labels.unwrap_or_default();
        assert_eq!(
            labels.get(CAPI_AGGREGATE_LABEL).map(String::as_str),
            Some("true"),
            "the role exists only to be aggregated into CAPI's manager"
        );
    }

    /// ADR-0096, amended 2026-11-14: KubeadmControlPlane creates its machines
    /// from an InfraMachineTemplate itself, as its own manager, whose role
    /// aggregates on its own label. Without it, KCP cannot even list a banlieue
    /// template (found by `e2e_capi_bootstrap_data`). The same scoped rules
    /// go to exactly these two managers, and to no other aggregated role.
    #[test]
    fn capi_aggregate_role_aggregates_into_core_and_kubeadm_control_plane_only() {
        let labels = capi_role().metadata.labels.unwrap_or_default();
        let mut aggregated: Vec<&str> = labels
            .iter()
            .filter(|(k, v)| k.contains("/aggregate-to-") && v.as_str() == "true")
            .map(|(k, _)| k.as_str())
            .collect();
        aggregated.sort_unstable();
        assert_eq!(
            aggregated,
            [
                "cluster.x-k8s.io/aggregate-to-manager",
                "kubeadm.controlplane.cluster.x-k8s.io/aggregate-to-manager",
            ]
        );
    }

    /// ADR-0096 Decision 4: nothing in `banlieue.io`, no Secrets, IPAM, Events
    /// or Leases. One rule outside the infrastructure group is one too many.
    #[test]
    fn capi_aggregate_role_grants_nothing_outside_the_infrastructure_group() {
        let rules = capi_role().rules.unwrap_or_default();
        assert!(!rules.is_empty(), "the aggregate role grants nothing");
        for rule in &rules {
            assert_eq!(
                rule.api_groups.as_deref(),
                Some(&[INFRASTRUCTURE_GROUP.to_string()][..]),
                "rule {rule:?} reaches outside {INFRASTRUCTURE_GROUP}"
            );
            assert!(
                rule.non_resource_urls.is_none(),
                "no non-resource URLs: {rule:?}"
            );
            assert!(
                rule.resource_names.is_none(),
                "the role grants by kind, not by name: {rule:?}"
            );
            for resource in rule.resources.as_deref().unwrap_or_default() {
                assert!(!resource.contains('*'), "no wildcard resources: {resource}");
            }
            for verb in &rule.verbs {
                assert!(
                    CAPI_VERBS.contains(&verb.as_str()),
                    "verb {verb:?} is not one the contract needs"
                );
            }
        }
    }

    /// The role covers exactly the CRDs that carry the CAPI contract label,
    /// plus `/status` for those with a status subresource, with the full verb
    /// set on each. Derived from the generated CRDs, so a new infrastructure
    /// kind left out of the role fails here instead of failing a CAPI user at
    /// runtime with a 403.
    #[test]
    fn capi_aggregate_role_covers_exactly_the_capi_contract_kinds() {
        let mut expected = std::collections::BTreeSet::new();
        for crd in all_crds() {
            let labels = crd.metadata.labels.clone().unwrap_or_default();
            if !labels.contains_key(CAPI_CONTRACT_LABEL) {
                continue;
            }
            assert_eq!(crd.spec.group, INFRASTRUCTURE_GROUP);
            let plural = crd.spec.names.plural.clone();
            let has_status = crd
                .spec
                .versions
                .iter()
                .any(|v| v.subresources.as_ref().is_some_and(|s| s.status.is_some()));
            for verb in CAPI_VERBS {
                expected.insert((plural.clone(), verb.to_string()));
                if has_status {
                    expected.insert((format!("{plural}/status"), verb.to_string()));
                }
            }
        }
        assert!(
            !expected.is_empty(),
            "no CRD carries the CAPI contract label"
        );

        let mut granted = std::collections::BTreeSet::new();
        for rule in capi_role().rules.unwrap_or_default() {
            for resource in rule.resources.unwrap_or_default() {
                for verb in &rule.verbs {
                    granted.insert((resource.clone(), verb.clone()));
                }
            }
        }
        assert_eq!(granted, expected);
    }

    /// The label used to sit on `banlieue-controller`, handing CAPI's manager
    /// create and delete on every `banlieue.io` kind, IPAM claims, Events and
    /// Leases. ADR-0096 takes it off.
    #[test]
    fn controller_cluster_role_is_not_aggregated_to_the_capi_manager() {
        let role = InstallRole::Controller.cluster_role().unwrap();
        let labels = role.metadata.labels.unwrap_or_default();
        assert!(
            !labels.contains_key(CAPI_AGGREGATE_LABEL),
            "banlieue-controller must not be aggregated into CAPI's manager"
        );
    }

    /// No other ClusterRole the install ships may carry the label either.
    #[test]
    fn only_the_capi_aggregate_role_is_aggregated_to_the_capi_manager() {
        let manifests = build_operator_install(&opts(), &BACKENDS_WITH_ROLES, false).unwrap();
        let aggregated: Vec<_> = manifests
            .cluster_roles
            .iter()
            .filter(|r| {
                r.metadata
                    .labels
                    .as_ref()
                    .is_some_and(|l| l.contains_key(CAPI_AGGREGATE_LABEL))
            })
            .filter_map(|r| r.metadata.name.clone())
            .collect();
        assert_eq!(aggregated, vec![CAPI_AGGREGATE_CLUSTER_ROLE.to_string()]);
    }

    /// `bootstrap operator` is the clusterctl components file (ADR-0096
    /// Decision 2), so it must install the aggregate role, exactly as shipped.
    #[test]
    fn operator_install_ships_the_capi_aggregate_role() {
        let manifests = build_operator_install(&opts(), &["vsphere"], false).unwrap();
        let role = manifests
            .cluster_roles
            .iter()
            .find(|r| r.metadata.name.as_deref() == Some(CAPI_AGGREGATE_CLUSTER_ROLE))
            .expect("bootstrap operator must install the CAPI aggregate role");
        assert_eq!(role, &capi_role());
    }

    /// A single-role install never re-applies cluster-wide platform objects.
    #[test]
    fn role_installs_do_not_ship_the_capi_aggregate_role() {
        for role in [
            InstallRole::Imagebuilder,
            InstallRole::Provider("vsphere".to_string()),
        ] {
            let manifests = build_role_install(&role, &opts()).unwrap();
            assert!(
                !manifests
                    .cluster_roles
                    .iter()
                    .any(|r| r.metadata.name.as_deref() == Some(CAPI_AGGREGATE_CLUSTER_ROLE)),
                "{} install must not carry the CAPI aggregate role",
                role.name()
            );
        }
    }

    /// clusterctl reads the target namespace from the components file's one
    /// Namespace object, and rejects a file that carries more than one.
    #[test]
    fn operator_install_yaml_carries_exactly_one_namespace() {
        let yaml = build_operator_install(&opts(), &["vsphere"], false)
            .unwrap()
            .to_yaml()
            .unwrap();
        let namespaces: Vec<String> = yaml
            .split("\n---\n")
            .filter_map(|doc| serde_saphyr::from_str::<serde_json::Value>(doc).ok())
            .filter(|doc| doc.get("kind").and_then(|k| k.as_str()) == Some("Namespace"))
            .filter_map(|doc| {
                doc.get("metadata")
                    .and_then(|m| m.get("name"))
                    .and_then(|n| n.as_str())
                    .map(str::to_string)
            })
            .collect();
        assert_eq!(namespaces, vec![DEFAULT_NAMESPACE.to_string()]);
    }

    const CLUSTERCTL_METADATA: &str = include_str!("../../../config/clusterctl/metadata.yaml");

    /// `(major, minor, contract)` for each `releaseSeries` entry.
    fn release_series() -> Vec<(u64, u64, String)> {
        let doc: serde_json::Value = serde_saphyr::from_str(CLUSTERCTL_METADATA).unwrap();
        assert_eq!(
            doc.get("apiVersion").and_then(|v| v.as_str()),
            Some("clusterctl.cluster.x-k8s.io/v1alpha3")
        );
        assert_eq!(doc.get("kind").and_then(|v| v.as_str()), Some("Metadata"));
        doc.get("releaseSeries")
            .and_then(|s| s.as_array())
            .expect("releaseSeries is a list")
            .iter()
            .map(|entry| {
                (
                    entry
                        .get("major")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap(),
                    entry
                        .get("minor")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap(),
                    entry
                        .get("contract")
                        .and_then(|c| c.as_str())
                        .unwrap()
                        .to_string(),
                )
            })
            .collect()
    }

    /// clusterctl refuses to install a version whose series is missing from
    /// `metadata.yaml`, so a version bump without a new entry would ship a
    /// release `clusterctl init` cannot install (ADR-0096 Decision 3).
    #[test]
    fn clusterctl_metadata_has_an_entry_for_the_workspace_series() {
        let mut parts = env!("CARGO_PKG_VERSION").split('.');
        let major: u64 = parts.next().unwrap().parse().unwrap();
        let minor: u64 = parts.next().unwrap().parse().unwrap();
        let series = release_series();
        assert!(
            series
                .iter()
                .any(|(ma, mi, contract)| *ma == major && *mi == minor && contract == "v1beta2"),
            "config/clusterctl/metadata.yaml has no v1beta2 entry for {major}.{minor}: {series:?}"
        );
    }

    /// Every series banlieue has released implements the v1beta2 contract
    /// (ADR-0005): none may claim another, and none may repeat.
    #[test]
    fn clusterctl_metadata_maps_every_series_to_v1beta2_once() {
        let series = release_series();
        let mut seen = std::collections::BTreeSet::new();
        for (major, minor, contract) in &series {
            assert_eq!(contract, "v1beta2", "{major}.{minor}");
            assert!(seen.insert((*major, *minor)), "{major}.{minor} repeats");
        }
    }

    // ----------------------------------------------------------------------
    // Leader-election Leases: each role reaches only its own (ADR-0102)
    // ----------------------------------------------------------------------

    /// The roles that elect a leader through a Lease of their own and get a
    /// narrowed Role for it. The operator is not one: it must hold Lease
    /// rights cluster-wide to grant them to providers (§8 of the threat
    /// model), so its ClusterRole keeps them.
    fn lease_roles() -> Vec<InstallRole> {
        vec![
            InstallRole::Controller,
            InstallRole::Imagebuilder,
            InstallRole::Provider("vsphere".to_string()),
            InstallRole::Provider("libvirt".to_string()),
            InstallRole::Provider("proxmox".to_string()),
        ]
    }

    /// A ClusterRoleBinding grants cluster-wide, so a Lease rule in a shared
    /// ClusterRole let any provider rewrite any Lease: another provider's
    /// (forging or killing its heartbeat), the controller's and operator's
    /// (stealing leadership), and node heartbeats in `kube-node-lease`.
    #[test]
    fn no_shared_cluster_role_but_the_operators_grants_leases() {
        for role in lease_roles() {
            let leases: Vec<_> = granted_triples(&role)
                .into_iter()
                .filter(|(g, r, _)| g == "coordination.k8s.io" && r == "leases")
                .collect();
            assert!(
                leases.is_empty(),
                "{} ClusterRole grants {leases:?} cluster-wide; Lease access belongs in a \
                 namespaced Role narrowed to the role's own Lease",
                role.name()
            );
        }
        let operator = granted_triples(&InstallRole::Operator);
        for verb in ["get", "create", "update", "patch"] {
            assert!(
                operator.contains(&(
                    "coordination.k8s.io".to_string(),
                    "leases".to_string(),
                    verb.to_string()
                )),
                "the operator must hold leases/{verb} to grant it to providers"
            );
        }
    }

    /// Roles other than the leader-election one every role now carries.
    fn non_lease_count(roles: &[Role]) -> usize {
        roles
            .iter()
            .filter(|r| {
                !r.metadata
                    .name
                    .as_deref()
                    .unwrap_or_default()
                    .ends_with("-leader-election")
            })
            .count()
    }

    fn non_lease_binding_count(bindings: &[RoleBinding]) -> usize {
        bindings
            .iter()
            .filter(|b| {
                !b.metadata
                    .name
                    .as_deref()
                    .unwrap_or_default()
                    .ends_with("-leader-election")
            })
            .count()
    }

    fn custom_namespace() -> InstallOptions {
        InstallOptions {
            namespace: "tenant-x".to_string(),
            ..opts()
        }
    }

    /// `create` cannot be narrowed by `resourceNames`, so it is its own rule,
    /// namespaced; everything that names a Lease names only the role's own.
    #[test]
    fn each_role_gets_a_role_for_its_own_lease_in_its_install_namespace() {
        let opts = custom_namespace();
        for role in lease_roles() {
            let install = build_role_install(&role, &opts).unwrap();
            let name = format!("{}-leader-election", role.name());
            let built = install
                .roles
                .iter()
                .find(|r| r.metadata.name.as_deref() == Some(name.as_str()))
                .unwrap_or_else(|| panic!("{}: no {name} Role", role.name()));
            assert_eq!(built.metadata.namespace.as_deref(), Some("tenant-x"));
            assert_eq!(
                built.rules,
                Some(leader_election_rules(role.name())),
                "{}",
                role.name()
            );
            let binding = install
                .role_bindings
                .iter()
                .find(|b| b.metadata.name.as_deref() == Some(name.as_str()))
                .unwrap_or_else(|| panic!("{}: no {name} RoleBinding", role.name()));
            assert_eq!(binding.role_ref.kind, "Role");
            assert_eq!(binding.role_ref.name, name);
            let subject = &binding.subjects.as_ref().unwrap()[0];
            assert_eq!(subject.name, role.name());
            assert_eq!(subject.namespace.as_deref(), Some("tenant-x"));
        }
    }

    fn leader_election_rules(lease: &str) -> Vec<PolicyRule> {
        vec![
            PolicyRule {
                api_groups: Some(vec!["coordination.k8s.io".to_string()]),
                resources: Some(vec!["leases".to_string()]),
                verbs: vec!["create".to_string()],
                ..Default::default()
            },
            PolicyRule {
                api_groups: Some(vec!["coordination.k8s.io".to_string()]),
                resources: Some(vec!["leases".to_string()]),
                resource_names: Some(vec![lease.to_string()]),
                verbs: vec!["get".to_string(), "update".to_string(), "patch".to_string()],
                ..Default::default()
            },
        ]
    }

    /// The narrowed Role lives in the install namespace, so the Lease must
    /// too: each binary otherwise defaults to `banlieue-system`.
    #[test]
    fn each_role_elects_through_a_lease_in_its_install_namespace() {
        let opts = custom_namespace();
        for role in lease_roles() {
            let install = build_role_install(&role, &opts).unwrap();
            let args = install.deployments[0]
                .spec
                .template
                .spec
                .as_ref()
                .unwrap()
                .containers[0]
                .args
                .clone()
                .unwrap_or_default();
            let at = args
                .iter()
                .position(|a| a == "--leader-election-namespace")
                .unwrap_or_else(|| {
                    panic!(
                        "{}: no --leader-election-namespace in {args:?}",
                        role.name()
                    )
                });
            assert_eq!(args[at + 1], "tenant-x", "{}", role.name());
        }
    }

    /// The GitOps manifests grant what bootstrap grants, or one install path
    /// 403s on its own Lease while the other works.
    #[test]
    fn gitops_lease_roles_match_what_bootstrap_builds() {
        for (role, manifest) in [
            (
                InstallRole::Controller,
                include_str!("../../../deploy/controller/rbac/role-leader-election.yaml"),
            ),
            (
                InstallRole::Imagebuilder,
                include_str!("../../../deploy/imagebuilder/rbac/role-leader-election.yaml"),
            ),
            (
                InstallRole::Provider("vsphere".to_string()),
                include_str!("../../../deploy/provider-vsphere/rbac/role-leader-election.yaml"),
            ),
        ] {
            let mut docs = manifest.split("\n---\n");
            let declared: Role = serde_saphyr::from_str(docs.next().unwrap()).unwrap();
            let declared_binding: RoleBinding =
                serde_saphyr::from_str(docs.next().expect("a RoleBinding document")).unwrap();
            let install = build_role_install(&role, &opts()).unwrap();
            let built = install
                .roles
                .iter()
                .find(|r| r.metadata.name == declared.metadata.name)
                .unwrap_or_else(|| {
                    panic!(
                        "{}: bootstrap has no {:?}",
                        role.name(),
                        declared.metadata.name
                    )
                });
            assert_eq!(built.rules, declared.rules, "{}", role.name());
            assert_eq!(built.metadata.namespace, declared.metadata.namespace);
            assert_eq!(
                declared_binding.role_ref.name,
                declared.metadata.name.clone().unwrap()
            );
            assert_eq!(
                declared_binding.subjects.as_ref().unwrap()[0].name,
                role.name()
            );
        }
    }

    // ----------------------------------------------------------------------
    // azure: Managed, federated token, no Secrets (ADR-0159, ADR-0164)
    // ----------------------------------------------------------------------

    #[test]
    fn the_azure_class_is_managed_and_grants_no_extra_rules() {
        let class = build_provider_class("azure", &opts());
        assert_eq!(class.spec.backend, "azure");
        assert!(
            class.spec.image.is_some(),
            "the operator runs it in-cluster"
        );
        assert!(class.spec.deployment.is_none(), "Managed, not External");
        assert!(class.spec.additional_rules.is_empty());
    }

    #[test]
    fn the_azure_provider_cluster_role_grants_no_secret_or_configmap() {
        let granted = granted_triples(&InstallRole::Provider("azure".to_string()));
        assert!(
            !granted
                .iter()
                .any(|(g, r, _)| g.is_empty() && (r == "secrets" || r == "configmaps")),
            "{granted:?}"
        );
        for (resource, verb) in [
            ("azurevirtualmachines", "patch"),
            ("azurevirtualmachines/status", "patch"),
            ("azurevirtualmachines/finalizers", "update"),
        ] {
            assert!(
                granted.contains(&(
                    "infrastructure.banlieue.io".to_string(),
                    resource.to_string(),
                    verb.to_string()
                )),
                "{resource} {verb}"
            );
        }
        assert!(
            !granted
                .iter()
                .any(|(_, r, v)| r == "azurevirtualmachines" && (v == "create" || v == "delete")),
            "the controller owns the machine lifecycle"
        );
    }

    /// ADR-0162 Decision 1: the Azure provider holds the finalizer on a
    /// VMImage it published. Its Job and pod verbs are not here: they are a
    /// Role in the build namespace (`crate::workload::job_rules`).
    #[test]
    fn the_azure_provider_cluster_role_finalizes_vmimages_and_runs_no_jobs() {
        let granted = granted_triples(&InstallRole::Provider("azure".to_string()));
        assert!(
            !granted
                .iter()
                .any(|(_, r, _)| r == "jobs" || r.starts_with("pods")),
            "jobs and pods are granted in the build namespace only"
        );
        let jobs = crate::workload::job_rules("azure").expect("azure runs Jobs");
        let t = triples(&jobs);
        for verb in ["get", "list", "watch", "create", "patch", "delete"] {
            assert!(
                t.contains(&("batch".to_string(), "jobs".to_string(), verb.to_string())),
                "jobs {verb}"
            );
        }
        assert!(t.contains(&(String::new(), "pods".to_string(), "list".to_string())));
        assert!(
            !t.iter()
                .any(|(g, r, v)| g.is_empty() && r.starts_with("pods") && v != "list"),
            "pods: list only, no logs or exec"
        );
        for verb in ["update", "patch"] {
            assert!(
                granted.contains(&(
                    "banlieue.io".to_string(),
                    "vmimages".to_string(),
                    verb.to_string()
                )),
                "vmimages {verb} (finalizer)"
            );
        }
    }

    /// The publish Jobs' identities (Azure, ADR-0162 Decision 1; EC2,
    /// Decision 9) ship beside the import identity, with no API server token
    /// and no Kubernetes RBAC.
    #[test]
    fn an_imagebuilder_install_ships_the_publisher_identities() {
        let manifests = build_role_install(&InstallRole::Imagebuilder, &opts()).unwrap();
        assert!(
            manifests
                .service_accounts
                .iter()
                .any(|sa| sa.metadata.name.as_deref()
                    == Some(crate::workload::IMPORT_SERVICE_ACCOUNT))
        );
        for name in [
            AZURE_PUBLISHER_SERVICE_ACCOUNT,
            EC2_PUBLISHER_SERVICE_ACCOUNT,
            LAMBDA_MICROVMS_PUBLISHER_SERVICE_ACCOUNT,
        ] {
            let publisher = manifests
                .service_accounts
                .iter()
                .find(|sa| sa.metadata.name.as_deref() == Some(name))
                .unwrap_or_else(|| panic!("{name}: no ServiceAccount"));
            assert_eq!(
                publisher.metadata.namespace.as_deref(),
                Some(DEFAULT_IMAGEBUILD_NAMESPACE),
                "{name}"
            );
            assert_eq!(
                publisher.automount_service_account_token,
                Some(false),
                "{name}"
            );
            // No Role or binding names it: it holds no Kubernetes RBAC.
            assert!(
                manifests.role_bindings.iter().all(|b| b
                    .subjects
                    .iter()
                    .flatten()
                    .all(|s| s.name != name)),
                "{name}"
            );
            assert!(
                manifests.cluster_role_bindings.iter().all(|b| b
                    .subjects
                    .iter()
                    .flatten()
                    .all(|s| s.name != name)),
                "{name}"
            );
        }
    }

    /// The EC2 publisher is the name `banlieue provider ec2` runs its Jobs as
    /// by default, and the one the admission policy admits.
    #[test]
    fn the_ec2_publisher_is_the_one_the_provider_runs_its_jobs_as() {
        assert_eq!(
            EC2_PUBLISHER_SERVICE_ACCOUNT,
            banlieue_provider_ec2::reconciler::publish_job::DEFAULT_PUBLISHER_SERVICE_ACCOUNT
        );
    }

    /// A statically installed Azure provider gets the same projected token
    /// the operator mounts; every other role's pod is unchanged.
    #[test]
    fn only_a_static_azure_provider_mounts_the_federated_token() {
        let azure = build_deployment(&InstallRole::Provider("azure".to_string()), &opts());
        let pod = azure.spec.template.spec.as_ref().unwrap();
        let volumes = pod.volumes.as_ref().expect("token volume");
        assert_eq!(volumes[0].name, crate::workload::AZURE_TOKEN_VOLUME);
        let c = &pod.containers[0];
        assert_eq!(
            c.volume_mounts.as_ref().expect("mount")[0].mount_path,
            crate::workload::AZURE_TOKEN_MOUNT_PATH
        );
        assert!(
            c.env
                .as_ref()
                .unwrap()
                .iter()
                .any(|e| e.name == crate::workload::AZURE_FEDERATED_TOKEN_FILE_ENV)
        );

        for role in [
            InstallRole::Controller,
            InstallRole::Operator,
            InstallRole::Provider("proxmox".to_string()),
        ] {
            let d = build_deployment(&role, &opts());
            let pod = d.spec.template.spec.as_ref().unwrap();
            assert!(pod.volumes.is_none(), "{}", role.name());
            assert!(pod.containers[0].volume_mounts.is_none(), "{}", role.name());
            let names: Vec<&str> = pod.containers[0]
                .env
                .as_ref()
                .unwrap()
                .iter()
                .map(|e| e.name.as_str())
                .collect();
            assert_eq!(names, ["POD_NAME", "POD_NAMESPACE"], "{}", role.name());
        }
    }

    /// A statically installed EC2 provider gets the same projected STS
    /// token the operator mounts (ADR-0174 Decision 6), the Job Role the
    /// operator renders, and the installed image for its publish Jobs
    /// (ADR-0162 Decision 9): it has no compiled-in default, so without one
    /// publishing would stay off.
    #[test]
    fn a_static_ec2_provider_mounts_the_sts_token_and_publishes() {
        let role = InstallRole::Provider("ec2".to_string());
        assert_eq!(role.name(), "banlieue-provider-ec2");
        let d = build_deployment(&role, &opts());
        let pod = d.spec.template.spec.as_ref().unwrap();
        let volume = &pod.volumes.as_ref().expect("token volume")[0];
        assert_eq!(volume.name, crate::workload::EC2_TOKEN_VOLUME);
        let projection = volume.projected.as_ref().unwrap().sources.as_ref().unwrap()[0]
            .service_account_token
            .as_ref()
            .unwrap();
        assert_eq!(
            projection.audience.as_deref(),
            Some(crate::workload::EC2_TOKEN_AUDIENCE)
        );
        assert_eq!(
            projection.expiration_seconds,
            Some(crate::workload::EC2_TOKEN_EXPIRATION_SECS)
        );
        let c = &pod.containers[0];
        assert_eq!(
            c.volume_mounts.as_ref().expect("mount")[0].mount_path,
            crate::workload::EC2_TOKEN_MOUNT_PATH
        );
        let env = c
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|e| e.name == crate::workload::AWS_WEB_IDENTITY_TOKEN_FILE_ENV)
            .expect("token file env");
        assert_eq!(
            env.value.as_deref(),
            Some(crate::workload::ec2_web_identity_token_file().as_str())
        );

        let args = c.args.as_ref().unwrap();
        let want = install_image(&opts());
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--publish-image" && w[1] == want),
            "{args:?}"
        );

        let manifests = build_role_install(&role, &opts()).unwrap();
        let jobs = manifests
            .roles
            .iter()
            .find(|r| r.metadata.name.as_deref() == Some("banlieue-provider-ec2-jobs"))
            .expect("the ec2 Job Role");
        assert_eq!(jobs.rules, crate::workload::job_rules("ec2"));
    }

    /// Only a static EC2 provider is handed a publish image: every other
    /// role's command line is unchanged.
    #[test]
    fn only_a_static_ec2_provider_gets_a_publish_image() {
        for role in [
            InstallRole::Controller,
            InstallRole::Operator,
            InstallRole::Imagebuilder,
            InstallRole::Provider("azure".to_string()),
            InstallRole::Provider("vsphere".to_string()),
        ] {
            let d = build_deployment(&role, &opts());
            let args = d.spec.template.spec.as_ref().unwrap().containers[0]
                .args
                .clone()
                .unwrap();
            assert!(
                !args.iter().any(|a| a == "--publish-image"),
                "{}: {args:?}",
                role.name()
            );
        }
    }

    /// A lambda-microvms provider installs under its own name, with its own
    /// ClusterRole (now reading VMImages and writing their status and its
    /// finalizer, ADR-0169 Decision 5), the projected STS token EC2's uses,
    /// the Job Role the operator renders and the installed image for its
    /// publish Jobs.
    #[test]
    fn a_lambda_microvms_provider_is_a_cloud_provider_that_publishes() {
        let role = InstallRole::Provider("lambda-microvms".to_string());
        assert_eq!(role.name(), "banlieue-provider-lambda-microvms");
        let cluster_role = role.cluster_role().expect("embedded ClusterRole");
        assert_eq!(
            cluster_role.metadata.name.as_deref(),
            Some("banlieue-provider-lambda-microvms")
        );
        let granted = granted_triples(&role);
        for resource in [
            "lambdamicrovmmachines",
            "lambdamicrovmmachines/status",
            "lambdamicrovmmachines/finalizers",
            "vmimages",
            "vmimages/status",
        ] {
            assert!(
                granted.iter().any(|(_, r, _)| r == resource),
                "{resource}: {granted:?}"
            );
        }
        assert!(!granted.iter().any(|(_, r, _)| r == "secrets"));
        // Jobs and pods never in the cluster-wide role: only the build
        // namespace's Job Role.
        assert!(!granted.iter().any(|(_, r, _)| r == "jobs" || r == "pods"));
        assert_eq!(
            crate::workload::job_rules("lambda-microvms"),
            crate::workload::job_rules("ec2")
        );
        assert!(crate::workload::cloud_token("lambda-microvms").is_some());

        let manifests = build_role_install(&role, &opts()).unwrap();
        let jobs = manifests
            .roles
            .iter()
            .find(|r| r.metadata.name.as_deref() == Some("banlieue-provider-lambda-microvms-jobs"))
            .expect("the lambda-microvms Job Role");
        assert_eq!(
            jobs.metadata.namespace.as_deref(),
            Some(DEFAULT_IMAGEBUILD_NAMESPACE)
        );
        assert_eq!(jobs.rules, crate::workload::job_rules("lambda-microvms"));

        let d = build_deployment(&role, &opts());
        let args = d.spec.template.spec.as_ref().unwrap().containers[0]
            .args
            .clone()
            .unwrap();
        let want = install_image(&opts());
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--publish-image" && w[1] == want),
            "{args:?}"
        );
    }

    /// The Lambda MicroVMs publisher is the name `banlieue provider
    /// lambda-microvms` runs its Jobs as by default.
    #[test]
    fn the_lambda_microvms_publisher_is_the_one_the_provider_runs_its_jobs_as() {
        assert_eq!(
            LAMBDA_MICROVMS_PUBLISHER_SERVICE_ACCOUNT,
            banlieue_provider_lambda_microvms::reconciler::publish_job::DEFAULT_PUBLISHER_SERVICE_ACCOUNT
        );
    }
}
