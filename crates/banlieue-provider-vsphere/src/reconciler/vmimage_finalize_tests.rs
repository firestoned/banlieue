// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::super::destroy_zone_templates`] (ADR-0028:
//! `VMImage` deletion lifecycle).

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use banlieue_api::banlieue::{
        Architecture, FailureDomain, FailureDomainAttributes, GuestAgent, ImagePerProviderStatus,
        ImageSource, ImageSourceKind, OsFamily, VMImage, VMImageSpec, VMImageStatus,
        VMImageTemplate, ZoneImageStatus,
    };
    use kube::api::ObjectMeta;

    use crate::client::{Datacenter, FakeClient, Inventory};

    use crate::reconciler::test_fixtures::as_client;

    use super::super::{
        destroy_owned_zone_templates, destroy_zone_templates, finalizer_can_go,
        image_owns_templates, rows_to_clean, with_zones_cleared,
    };

    fn dc(name: &str) -> Datacenter {
        Datacenter {
            name: name.to_string(),
            moref: format!("datacenter-{name}"),
        }
    }

    fn failure_domain(zone_name: &str, datacenter: &str) -> FailureDomain {
        let mut raw = BTreeMap::new();
        raw.insert("datacenter".to_string(), datacenter.to_string());
        raw.insert("cluster".to_string(), "cluster-a".to_string());
        FailureDomain {
            name: zone_name.to_string(),
            labels: Default::default(),
            attributes: FailureDomainAttributes {
                raw,
                ..Default::default()
            },
        }
    }

    fn zone(name: &str, template: &str, folder: &str) -> ZoneImageStatus {
        ZoneImageStatus {
            name: name.to_string(),
            ready: true,
            resolved_ref: Some(template.to_string()),
            template_folder: Some(folder.to_string()),
            reason: None,
            message: None,
        }
    }

    fn image(
        kind: ImageSourceKind,
        retain_on_delete: bool,
        zones: Vec<ZoneImageStatus>,
    ) -> VMImage {
        VMImage {
            metadata: ObjectMeta {
                name: Some("adopted".to_string()),
                ..Default::default()
            },
            spec: VMImageSpec {
                os_family: OsFamily::Linux,
                os_distribution: "ubuntu".to_string(),
                os_version: "22.04".to_string(),
                architecture: Architecture::Amd64,
                guest_agent: GuestAgent::CloudInit,
                sources: vec![ImageSource {
                    provider_class: "vsphere".to_string(),
                    kind,
                    reference: "hadron-kairos-v0.1.0".to_string(),
                    import_from: None,
                    checksum: None,
                    microvm: None,
                }],
                cloud_configs: vec![],
                template: Some(VMImageTemplate {
                    retain_on_delete,
                    ..Default::default()
                }),
                iso_overlay: None,
                trusted_boot: None,
                first_boot_sealing: None,
                prelay: None,
                enclave_image: None,
            },
            status: Some(VMImageStatus {
                per_provider: vec![ImagePerProviderStatus {
                    provider_name: "prov".to_string(),
                    provider_namespace: "ns".to_string(),
                    ready: true,
                    resolved_ref: None,
                    reason: None,
                    message: None,
                    zones,
                    source_digest: None,
                    min_os_disk_size_gib: None,
                    superseded_refs: Vec::new(),
                    ec2: None,
                    lambda_microvms: None,
                }],
                ..Default::default()
            }),
        }
    }

    #[test]
    fn only_url_sourced_images_own_their_templates() {
        assert!(image_owns_templates(&image(
            ImageSourceKind::Url,
            false,
            vec![]
        )));
        assert!(!image_owns_templates(&image(
            ImageSourceKind::Template,
            false,
            vec![]
        )));
    }

    #[tokio::test]
    async fn template_kind_image_never_destroys_even_with_per_zone_status() {
        // The adopted template really exists in the zone's folder and the
        // status points straight at it: the exact shape that would be
        // destroyed if the guard looked at status instead of source kind.
        let inv = Inventory::builder()
            .with_dc("dc-east")
            .with_template_in_folder("dc-east", "templates/cluster-01", "hadron-kairos-v0.1.0")
            .build();
        let client = FakeClient::new(inv);
        let zones = vec![zone(
            "cluster-01",
            "hadron-kairos-v0.1.0",
            "templates/cluster-01",
        )];
        let img = image(ImageSourceKind::Template, false, zones.clone());

        destroy_owned_zone_templates(
            as_client(&client),
            &[dc("dc-east")],
            &[failure_domain("cluster-01", "dc-east")],
            &img,
            &zones,
        )
        .await
        .unwrap();

        assert!(client.destroyed_vms().is_empty());
    }

    #[tokio::test]
    async fn template_kind_image_never_destroys_without_per_zone_status() {
        let inv = Inventory::builder()
            .with_dc("dc-east")
            .with_template_in_folder("dc-east", "templates/cluster-01", "hadron-kairos-v0.1.0")
            .build();
        let client = FakeClient::new(inv);
        let img = image(ImageSourceKind::Template, false, vec![]);

        destroy_owned_zone_templates(
            as_client(&client),
            &[dc("dc-east")],
            &[failure_domain("cluster-01", "dc-east")],
            &img,
            &[],
        )
        .await
        .unwrap();

        assert!(client.destroyed_vms().is_empty());
    }

    #[tokio::test]
    async fn url_kind_image_still_destroys_what_it_imported() {
        let inv = Inventory::builder()
            .with_dc("dc-east")
            .with_template_in_folder("dc-east", "templates/cluster-01", "hadron-kairos-v0.1.0")
            .build();
        let client = FakeClient::new(inv);
        let zones = vec![zone(
            "cluster-01",
            "hadron-kairos-v0.1.0",
            "templates/cluster-01",
        )];
        let img = image(ImageSourceKind::Url, false, zones.clone());

        destroy_owned_zone_templates(
            as_client(&client),
            &[dc("dc-east")],
            &[failure_domain("cluster-01", "dc-east")],
            &img,
            &zones,
        )
        .await
        .unwrap();

        assert_eq!(
            client.destroyed_vms(),
            vec!["vm-template-templates/cluster-01-hadron-kairos-v0.1.0".to_string()]
        );
    }

    #[tokio::test]
    async fn destroys_the_template_when_found() {
        let inv = Inventory::builder()
            .with_dc("dc-east")
            .with_template_in_folder("dc-east", "templates/cluster-01", "hadron-kairos-v0.1.0")
            .build();
        let client = FakeClient::new(inv);
        let datacenters = vec![dc("dc-east")];
        let failure_domains = vec![failure_domain("cluster-01", "dc-east")];
        let zones = vec![zone(
            "cluster-01",
            "hadron-kairos-v0.1.0",
            "templates/cluster-01",
        )];

        destroy_zone_templates(as_client(&client), &datacenters, &failure_domains, &zones)
            .await
            .unwrap();

        assert_eq!(
            client.destroyed_vms(),
            vec!["vm-template-templates/cluster-01-hadron-kairos-v0.1.0".to_string()]
        );
    }

    #[tokio::test]
    async fn is_a_noop_when_template_already_absent() {
        let client = FakeClient::new(Inventory::default());
        let datacenters = vec![dc("dc-east")];
        let failure_domains = vec![failure_domain("cluster-01", "dc-east")];
        let zones = vec![zone(
            "cluster-01",
            "hadron-kairos-v0.1.0",
            "templates/cluster-01",
        )];

        destroy_zone_templates(as_client(&client), &datacenters, &failure_domains, &zones)
            .await
            .unwrap();

        assert!(client.destroyed_vms().is_empty());
    }

    #[tokio::test]
    async fn skips_a_zone_with_no_resolved_ref() {
        // Import never got far enough to build a template — nothing to
        // destroy, and must not error (the finalizer would never clear).
        let client = FakeClient::new(Inventory::default());
        let datacenters = vec![dc("dc-east")];
        let failure_domains = vec![failure_domain("cluster-01", "dc-east")];
        let zones = vec![ZoneImageStatus {
            name: "cluster-01".to_string(),
            ready: false,
            resolved_ref: None,
            template_folder: None,
            reason: None,
            message: None,
        }];

        destroy_zone_templates(as_client(&client), &datacenters, &failure_domains, &zones)
            .await
            .unwrap();

        assert!(client.destroyed_vms().is_empty());
    }

    #[tokio::test]
    async fn skips_a_zone_whose_failure_domain_is_gone() {
        // Provider.status.failureDomains no longer lists this zone (e.g. the
        // cluster was decommissioned) — can't resolve a datacenter, so skip
        // rather than fail the whole finalize over one stale zone.
        let client = FakeClient::new(Inventory::default());
        let datacenters = vec![dc("dc-east")];
        let failure_domains = vec![failure_domain("cluster-02", "dc-east")];
        let zones = vec![zone(
            "cluster-01",
            "hadron-kairos-v0.1.0",
            "templates/cluster-01",
        )];

        destroy_zone_templates(as_client(&client), &datacenters, &failure_domains, &zones)
            .await
            .unwrap();

        assert!(client.destroyed_vms().is_empty());
    }

    #[tokio::test]
    async fn destroys_multiple_zones_in_their_own_folders_without_cross_zone_collision() {
        // The exact bug ADR-0020 Decision #5 already fixed for lookups: two
        // zones share the identical template display name. Both must be
        // found and destroyed via their own folder, never each other's.
        let inv = Inventory::builder()
            .with_dc("dc-east")
            .with_template_in_folder("dc-east", "templates/cluster-01", "hadron-kairos-v0.1.0")
            .with_template_in_folder("dc-east", "templates/cluster-02", "hadron-kairos-v0.1.0")
            .build();
        let client = FakeClient::new(inv);
        let datacenters = vec![dc("dc-east")];
        let failure_domains = vec![
            failure_domain("cluster-01", "dc-east"),
            failure_domain("cluster-02", "dc-east"),
        ];
        let zones = vec![
            zone("cluster-01", "hadron-kairos-v0.1.0", "templates/cluster-01"),
            zone("cluster-02", "hadron-kairos-v0.1.0", "templates/cluster-02"),
        ];

        destroy_zone_templates(as_client(&client), &datacenters, &failure_domains, &zones)
            .await
            .unwrap();

        let mut destroyed = client.destroyed_vms();
        destroyed.sort();
        assert_eq!(
            destroyed,
            vec![
                "vm-template-templates/cluster-01-hadron-kairos-v0.1.0".to_string(),
                "vm-template-templates/cluster-02-hadron-kairos-v0.1.0".to_string(),
            ]
        );
    }

    // ---- per-Provider deletion (ADR-0087, Amendment 2026-11-01) -------------

    fn row(provider: &str, zones: Vec<ZoneImageStatus>) -> ImagePerProviderStatus {
        ImagePerProviderStatus {
            provider_name: provider.to_string(),
            provider_namespace: "banlieue-system".to_string(),
            ready: true,
            resolved_ref: None,
            reason: None,
            message: None,
            zones,
            source_digest: None,
            min_os_disk_size_gib: None,
            superseded_refs: Vec::new(),
            ec2: None,
            lambda_microvms: None,
        }
    }

    fn live(names: &[&str]) -> std::collections::BTreeSet<(String, String)> {
        names
            .iter()
            .map(|n| ("banlieue-system".to_string(), (*n).to_string()))
            .collect()
    }

    /// A workload for one Provider destroys that Provider's templates only:
    /// it holds no other Provider's credentials.
    #[test]
    fn a_workload_for_one_provider_cleans_only_its_own_rows() {
        let rows = vec![
            row("dc1", vec![zone("z1", "t1", "f")]),
            row("dc2", vec![zone("z2", "t2", "f")]),
            row("dc3", vec![]),
        ];
        let mine = rows_to_clean(&rows, Some("dc2"));
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].provider_name, "dc2");
        assert!(
            rows_to_clean(&rows, Some("dc3")).is_empty(),
            "nothing to destroy"
        );
    }

    #[test]
    fn a_static_install_cleans_every_row_with_templates() {
        let rows = vec![row("dc1", vec![zone("z1", "t1", "f")]), row("dc2", vec![])];
        let all: Vec<&str> = rows_to_clean(&rows, None)
            .iter()
            .map(|r| r.provider_name.as_str())
            .collect();
        assert_eq!(all, vec!["dc1"]);
    }

    /// The finalizer comes off once no existing Provider still has templates
    /// listed; a Provider that is gone cannot be cleaned and must not hold the
    /// delete forever (it used to).
    #[test]
    fn the_finalizer_waits_for_existing_providers_and_not_for_deleted_ones() {
        let rows = vec![row("dc1", vec![]), row("dc2", vec![zone("z2", "t2", "f")])];
        assert!(
            !finalizer_can_go(&rows, &live(&["dc1", "dc2"])),
            "dc2 still has templates"
        );
        assert!(
            finalizer_can_go(&rows, &live(&["dc1"])),
            "dc2 is gone; nothing can clean it"
        );
        assert!(finalizer_can_go(&[row("dc1", vec![])], &live(&["dc1"])));
        assert!(finalizer_can_go(&[], &live(&[])));
    }

    #[test]
    fn clearing_a_providers_zones_touches_only_that_providers_row() {
        let rows = vec![
            row("dc1", vec![zone("z1", "t1", "f")]),
            row("dc2", vec![zone("z2", "t2", "f")]),
        ];
        let after = with_zones_cleared(&rows, Some("dc1"));
        assert!(after[0].zones.is_empty());
        assert_eq!(after[1].zones.len(), 1);
        let all = with_zones_cleared(&rows, None);
        assert!(all.iter().all(|r| r.zones.is_empty()));
    }
}
