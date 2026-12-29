// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `vmimage.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use kube::CustomResourceExt;

    fn sample_image_source(provider_class: &str) -> ImageSource {
        ImageSource {
            provider_class: provider_class.to_string(),
            kind: ImageSourceKind::Template,
            reference: "ubuntu-22.04-cloudinit".to_string(),
            import_from: None,
            checksum: None,
            microvm: None,
        }
    }

    fn minimal_vmimage_spec() -> VMImageSpec {
        VMImageSpec {
            os_family: OsFamily::Linux,
            os_distribution: "ubuntu".to_string(),
            os_version: "22.04".to_string(),
            architecture: Architecture::Amd64,
            guest_agent: GuestAgent::default(),
            sources: vec![sample_image_source("vsphere")],
            cloud_configs: vec![],
            template: None,
            iso_overlay: None,
            trusted_boot: None,
            first_boot_sealing: None,
            prelay: None,
            enclave_image: None,
        }
    }

    // ----------------------------------------------------------------------
    // Enums
    // ----------------------------------------------------------------------

    #[test]
    fn os_family_all_variants_round_trip() {
        for (variant, expected) in [
            (OsFamily::Linux, "linux"),
            (OsFamily::Windows, "windows"),
            (OsFamily::Bsd, "bsd"),
            (OsFamily::Macos, "macos"),
            (OsFamily::Other, "other"),
        ] {
            let json = serde_json::to_value(&variant).unwrap();
            assert_eq!(json, serde_json::json!(expected));
            let back: OsFamily = serde_json::from_value(json).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn os_family_rejects_unknown_variant() {
        let err = serde_json::from_str::<OsFamily>(r#""solaris""#);
        assert!(err.is_err());
    }

    #[test]
    fn architecture_all_variants_round_trip() {
        for (variant, expected) in [
            (Architecture::Amd64, "amd64"),
            (Architecture::Arm64, "arm64"),
        ] {
            let json = serde_json::to_value(&variant).unwrap();
            assert_eq!(json, serde_json::json!(expected));
            let back: Architecture = serde_json::from_value(json).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn architecture_rejects_unknown_variant() {
        let err = serde_json::from_str::<Architecture>(r#""riscv64""#);
        assert!(err.is_err());
    }

    #[test]
    fn guest_agent_default_is_cloud_init() {
        assert_eq!(GuestAgent::default(), GuestAgent::CloudInit);
    }

    #[test]
    fn guest_agent_all_variants_use_kebab_case() {
        for (variant, expected) in [
            (GuestAgent::CloudInit, "cloud-init"),
            (GuestAgent::Ignition, "ignition"),
            (GuestAgent::Sysprep, "sysprep"),
            (GuestAgent::None, "none"),
        ] {
            let json = serde_json::to_value(&variant).unwrap();
            assert_eq!(json, serde_json::json!(expected));
            let back: GuestAgent = serde_json::from_value(json).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn image_source_kind_all_variants_round_trip() {
        for (variant, expected) in [
            (ImageSourceKind::Template, "Template"),
            (ImageSourceKind::BackingFile, "BackingFile"),
            (ImageSourceKind::Url, "Url"),
            (ImageSourceKind::OciArtifact, "OciArtifact"),
            (ImageSourceKind::BuildContext, "BuildContext"),
        ] {
            let json = serde_json::to_value(&variant).unwrap();
            assert_eq!(json, serde_json::json!(expected));
            let back: ImageSourceKind = serde_json::from_value(json).unwrap();
            assert_eq!(back, variant);
        }
    }

    /// ADR-0142 Decision 2: `ref` is `<repository>@sha256:<manifest digest>`
    /// and `importFrom` is not used.
    #[test]
    fn oci_artifact_source_carries_a_digest_pinned_ref() {
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let src = ImageSource {
            provider_class: "firecracker".to_string(),
            kind: ImageSourceKind::OciArtifact,
            reference: format!("registry.internal:5000/banlieue/sandbox@{digest}"),
            import_from: None,
            checksum: None,
            microvm: None,
        };
        let json = serde_json::to_value(&src).unwrap();
        assert_eq!(json["kind"], "OciArtifact");
        assert_eq!(
            json["ref"],
            format!("registry.internal:5000/banlieue/sandbox@{digest}")
        );
        let back: ImageSource = serde_json::from_value(json).unwrap();
        assert_eq!(back, src);
    }

    #[test]
    fn image_source_kind_rejects_unknown_variant() {
        let err = serde_json::from_str::<ImageSourceKind>(r#""Snapshot""#);
        assert!(err.is_err());
    }

    // ----------------------------------------------------------------------
    // ImageSource — `ref` rename and optional fields
    // ----------------------------------------------------------------------

    #[test]
    fn image_source_serializes_reference_as_ref() {
        let src = sample_image_source("vsphere");
        let json = serde_json::to_value(&src).unwrap();
        let obj = json.as_object().unwrap();
        assert!(obj.contains_key("ref"), "field must rename to `ref`");
        assert!(!obj.contains_key("reference"));
        assert_eq!(obj["ref"], "ubuntu-22.04-cloudinit");
    }

    #[test]
    fn image_source_minimal_omits_optional_fields() {
        let src = sample_image_source("vsphere");
        let json = serde_json::to_value(&src).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("importFrom"));
        assert!(!obj.contains_key("checksum"));
    }

    #[test]
    fn image_source_with_import_and_checksum_round_trip() {
        let src = ImageSource {
            provider_class: "proxmox".to_string(),
            kind: ImageSourceKind::Url,
            reference: "ignored".to_string(),
            import_from: Some("https://cloud-images.ubuntu.com/u.qcow2".to_string()),
            checksum: Some("sha256:deadbeef".to_string()),
            microvm: None,
        };
        let json = serde_json::to_value(&src).unwrap();
        assert_eq!(
            json["importFrom"],
            "https://cloud-images.ubuntu.com/u.qcow2"
        );
        assert_eq!(json["checksum"], "sha256:deadbeef");
        let back: ImageSource = serde_json::from_value(json).unwrap();
        assert_eq!(back, src);
    }

    #[test]
    fn image_source_missing_ref_fails() {
        let err =
            serde_json::from_str::<ImageSource>(r#"{"providerClass":"vsphere","kind":"Template"}"#);
        assert!(err.is_err());
    }

    #[test]
    fn image_source_missing_provider_class_fails() {
        let err = serde_json::from_str::<ImageSource>(r#"{"kind":"Template","ref":"t"}"#);
        assert!(err.is_err());
    }

    // ----------------------------------------------------------------------
    // VMImageSpec
    // ----------------------------------------------------------------------

    #[test]
    fn vmimage_spec_minimal_round_trip() {
        let s = minimal_vmimage_spec();
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["osFamily"], "linux");
        assert_eq!(json["osDistribution"], "ubuntu");
        assert_eq!(json["osVersion"], "22.04");
        assert_eq!(json["architecture"], "amd64");
        let back: VMImageSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn vmimage_spec_guest_agent_default_when_omitted() {
        let json = serde_json::json!({
            "osFamily": "linux",
            "osDistribution": "ubuntu",
            "osVersion": "22.04",
            "architecture": "amd64",
            "sources": [{
                "providerClass": "vsphere",
                "kind": "Template",
                "ref": "ubuntu-22.04-cloudinit"
            }]
        });
        let s: VMImageSpec = serde_json::from_value(json).unwrap();
        assert_eq!(s.guest_agent, GuestAgent::CloudInit);
    }

    #[test]
    fn vmimage_spec_missing_sources_fails() {
        let err = serde_json::from_str::<VMImageSpec>(
            r#"{"osFamily":"linux","osDistribution":"u","osVersion":"22","architecture":"amd64"}"#,
        );
        assert!(err.is_err());
    }

    #[test]
    fn vmimage_spec_with_multiple_provider_sources_round_trip() {
        let s = VMImageSpec {
            sources: vec![
                sample_image_source("vsphere"),
                ImageSource {
                    provider_class: "proxmox".to_string(),
                    kind: ImageSourceKind::Template,
                    reference: "9000".to_string(),
                    import_from: None,
                    checksum: None,
                    microvm: None,
                },
                ImageSource {
                    provider_class: "libvirt".to_string(),
                    kind: ImageSourceKind::BackingFile,
                    reference: "/var/lib/libvirt/images/ubuntu.qcow2".to_string(),
                    import_from: None,
                    checksum: None,
                    microvm: None,
                },
            ],
            ..minimal_vmimage_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["sources"].as_array().unwrap().len(), 3);
        let back: VMImageSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    // ----------------------------------------------------------------------
    // VMImageStatus / ImagePerProviderStatus
    // ----------------------------------------------------------------------

    #[test]
    fn vmimage_status_default_omits_everything() {
        let s = VMImageStatus::default();
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json, serde_json::json!({}));
    }

    #[test]
    fn image_per_provider_status_minimal_round_trip() {
        let p = ImagePerProviderStatus {
            provider_name: "vsphere-dc1".to_string(),
            provider_namespace: "infra".to_string(),
            ready: true,
            resolved_ref: None,
            reason: None,
            message: None,
            zones: vec![],
            source_digest: None,
            min_os_disk_size_gib: None,
            superseded_refs: Vec::new(),
            ec2: None,
            lambda_microvms: None,
        };
        let json = serde_json::to_value(&p).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("resolvedRef"));
        assert!(!obj.contains_key("reason"));
        assert!(!obj.contains_key("message"));
        assert!(!obj.contains_key("zones"));
        let back: ImagePerProviderStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn image_per_provider_status_with_reason_and_message_round_trip() {
        let p = ImagePerProviderStatus {
            provider_name: "p".to_string(),
            provider_namespace: "ns".to_string(),
            ready: false,
            resolved_ref: Some("[dc1] folder/ubuntu".to_string()),
            reason: Some("ImagePending".to_string()),
            message: Some("Importing from URL".to_string()),
            zones: vec![],
            source_digest: None,
            min_os_disk_size_gib: None,
            superseded_refs: Vec::new(),
            ec2: None,
            lambda_microvms: None,
        };
        let json = serde_json::to_value(&p).unwrap();
        let back: ImagePerProviderStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, p);
    }

    /// ADR-0162 Decisions 4 and 8: a cloud row's digest, disk floor and
    /// superseded versions, in their wire names, and absent when unset.
    #[test]
    fn image_per_provider_status_cloud_fields_round_trip() {
        let json = serde_json::json!({
            "providerName": "az-east",
            "providerNamespace": "banlieue-system",
            "ready": true,
            "resolvedRef": "/subscriptions/s/resourceGroups/rg/providers/Microsoft.Compute/galleries/g/images/i/versions/1.0.0",
            "sourceDigest": "sha256:00",
            "minOsDiskSizeGiB": 64,
            "supersededRefs": ["/subscriptions/s/resourceGroups/rg/providers/Microsoft.Compute/galleries/g/images/i/versions/0.9.0"],
        });
        let row: ImagePerProviderStatus = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(row.source_digest.as_deref(), Some("sha256:00"));
        assert_eq!(row.min_os_disk_size_gib, Some(64));
        assert_eq!(row.superseded_refs.len(), 1);
        assert_eq!(serde_json::to_value(&row).unwrap(), json);

        let bare: ImagePerProviderStatus = serde_json::from_value(serde_json::json!({
            "providerName": "p",
            "providerNamespace": "n",
            "ready": false,
        }))
        .unwrap();
        let obj = serde_json::to_value(&bare).unwrap();
        for key in ["sourceDigest", "minOsDiskSizeGiB", "supersededRefs"] {
            assert!(obj.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn image_per_provider_status_missing_ready_fails() {
        let err = serde_json::from_str::<ImagePerProviderStatus>(
            r#"{"providerName":"p","providerNamespace":"n"}"#,
        );
        assert!(err.is_err());
    }

    #[test]
    fn image_per_provider_status_omitted_zones_defaults_empty() {
        let json = serde_json::json!({
            "providerName": "p",
            "providerNamespace": "n",
            "ready": true
        });
        let back: ImagePerProviderStatus = serde_json::from_value(json).unwrap();
        assert!(back.zones.is_empty());
    }

    // ----------------------------------------------------------------------
    // ZoneImageStatus — per-zone import progress within a Provider
    // ----------------------------------------------------------------------

    #[test]
    fn zone_image_status_minimal_round_trip() {
        let z = ZoneImageStatus {
            name: "az1".to_string(),
            ready: false,
            resolved_ref: None,
            template_folder: None,
            reason: Some("Importing".to_string()),
            message: None,
        };
        let json = serde_json::to_value(&z).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("resolvedRef"));
        assert!(!obj.contains_key("templateFolder"));
        assert!(!obj.contains_key("message"));
        let back: ZoneImageStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, z);
    }

    #[test]
    fn zone_image_status_with_template_folder_round_trip() {
        // resolved_ref is the bare template name; template_folder is the
        // per-zone folder it lives in — two structured fields, not one
        // decorated/parsed string.
        let z = ZoneImageStatus {
            name: "cluster-01".to_string(),
            ready: true,
            resolved_ref: Some("hadron-kairos-v0.1.0".to_string()),
            template_folder: Some("templates/cluster-01".to_string()),
            reason: Some("Reconciled".to_string()),
            message: None,
        };
        let json = serde_json::to_value(&z).unwrap();
        assert_eq!(json["resolvedRef"], "hadron-kairos-v0.1.0");
        assert_eq!(json["templateFolder"], "templates/cluster-01");
        let back: ZoneImageStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, z);
    }

    #[test]
    fn image_per_provider_status_with_zones_round_trip() {
        let p = ImagePerProviderStatus {
            provider_name: "vsphere-devnonprod".to_string(),
            provider_namespace: "infra".to_string(),
            ready: false,
            resolved_ref: None,
            reason: Some("Importing".to_string()),
            message: None,
            zones: vec![
                ZoneImageStatus {
                    name: "az1".to_string(),
                    ready: true,
                    resolved_ref: Some("kairos-ubuntu-2404".to_string()),
                    template_folder: Some("templates/az1".to_string()),
                    reason: Some("Reconciled".to_string()),
                    message: None,
                },
                ZoneImageStatus {
                    name: "az2".to_string(),
                    ready: false,
                    resolved_ref: None,
                    template_folder: None,
                    reason: Some("Importing".to_string()),
                    message: Some("uploading to datastore2".to_string()),
                },
            ],
            source_digest: None,
            min_os_disk_size_gib: None,
            superseded_refs: Vec::new(),
            ec2: None,
            lambda_microvms: None,
        };
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(json["zones"].as_array().unwrap().len(), 2);
        let back: ImagePerProviderStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, p);
    }

    // ----------------------------------------------------------------------
    // BuildArtifactKind / BuildArtifactPhase / BuildArtifactStatus /
    // VMImageStatus.buildArtifact (ADR-0020: typed, kairos-aligned)
    // ----------------------------------------------------------------------

    #[test]
    fn build_artifact_kind_serializes_to_kairos_vocabulary() {
        // Values MUST match kairos-operator's OSArtifactKind strings so the
        // vocabulary is not banlieue-invented.
        assert_eq!(
            serde_json::to_value(BuildArtifactKind::CloudImage).unwrap(),
            serde_json::json!("cloudImage")
        );
        assert_eq!(
            serde_json::to_value(BuildArtifactKind::Iso).unwrap(),
            serde_json::json!("iso")
        );
        let back: BuildArtifactKind = serde_json::from_str(r#""iso""#).unwrap();
        assert_eq!(back, BuildArtifactKind::Iso);
    }

    #[test]
    fn build_artifact_phase_all_variants_round_trip() {
        for (variant, expected) in [
            (BuildArtifactPhase::Pending, "Pending"),
            (BuildArtifactPhase::Building, "Building"),
            (BuildArtifactPhase::Ready, "Ready"),
            (BuildArtifactPhase::Failed, "Failed"),
        ] {
            let json = serde_json::to_value(&variant).unwrap();
            assert_eq!(json, serde_json::json!(expected));
            let back: BuildArtifactPhase = serde_json::from_value(json).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn build_artifact_phase_rejects_unknown_variant() {
        // In particular: kairos-operator's own `Exporting` / `Error` phases are
        // NOT valid banlieue BuildArtifactPhase values — banlieue-imagebuilder
        // maps Exporting->Building and Error->Failed before writing this field;
        // the raw kairos strings must never leak through unmapped.
        let err = serde_json::from_str::<BuildArtifactPhase>(r#""Exporting""#);
        assert!(err.is_err());
        let err = serde_json::from_str::<BuildArtifactPhase>(r#""Error""#);
        assert!(err.is_err());
    }

    #[test]
    fn build_artifact_status_pending_minimal_round_trip() {
        let s = BuildArtifactStatus {
            kind: BuildArtifactKind::CloudImage,
            phase: BuildArtifactPhase::Pending,
            os_artifact_ref: "kairos-ubuntu-2404-build".to_string(),
            os_artifact_uid: None,
            pvc_ref: None,
            file: None,
            reason: None,
            message: None,
            checksum: None,
            oci_artifact: None,
            served: None,
            first_boot_sealing_layer: false,
            prelaid_disk_size_gi_b: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("pvcRef"));
        assert!(!obj.contains_key("file"));
        assert_eq!(json["kind"], "cloudImage");
        let back: BuildArtifactStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn build_artifact_status_iso_ready_round_trip() {
        let s = BuildArtifactStatus {
            kind: BuildArtifactKind::Iso,
            phase: BuildArtifactPhase::Ready,
            os_artifact_ref: "kairos-rhel98-build".to_string(),
            os_artifact_uid: None,
            pvc_ref: Some(LocalObjectReference {
                name: "kairos-rhel98-build-artifacts".to_string(),
            }),
            file: Some("kairos-rhel98-build.iso".to_string()),
            reason: Some("Reconciled".to_string()),
            message: None,
            checksum: None,
            oci_artifact: None,
            served: None,
            first_boot_sealing_layer: false,
            prelaid_disk_size_gi_b: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["kind"], "iso");
        assert_eq!(json["pvcRef"]["name"], "kairos-rhel98-build-artifacts");
        assert_eq!(json["file"], "kairos-rhel98-build.iso");
        let back: BuildArtifactStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    // ADR-0027: os_artifact_uid — omitted when unknown, round-trips when set.
    #[test]
    fn build_artifact_status_os_artifact_uid_omitted_when_none() {
        let s = BuildArtifactStatus {
            kind: BuildArtifactKind::Iso,
            phase: BuildArtifactPhase::Pending,
            os_artifact_ref: "kairos-rhel98-build".to_string(),
            os_artifact_uid: None,
            pvc_ref: None,
            file: None,
            reason: None,
            message: None,
            checksum: None,
            oci_artifact: None,
            served: None,
            first_boot_sealing_layer: false,
            prelaid_disk_size_gi_b: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("osArtifactUid"));
    }

    #[test]
    fn build_artifact_status_os_artifact_uid_round_trips_when_known() {
        let s = BuildArtifactStatus {
            kind: BuildArtifactKind::Iso,
            phase: BuildArtifactPhase::Building,
            os_artifact_ref: "kairos-rhel98-build".to_string(),
            os_artifact_uid: Some("11111111-2222-3333-4444-555555555555".to_string()),
            pvc_ref: None,
            file: None,
            reason: None,
            message: None,
            checksum: None,
            oci_artifact: None,
            served: None,
            first_boot_sealing_layer: false,
            prelaid_disk_size_gi_b: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["osArtifactUid"],
            "11111111-2222-3333-4444-555555555555"
        );
        let back: BuildArtifactStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn build_artifact_status_missing_kind_fails() {
        let err = serde_json::from_str::<BuildArtifactStatus>(
            r#"{"phase":"Pending","osArtifactRef":"kairos-ubuntu-2404-build"}"#,
        );
        assert!(err.is_err());
    }

    #[test]
    fn build_artifact_status_missing_phase_fails() {
        let err = serde_json::from_str::<BuildArtifactStatus>(
            r#"{"kind":"iso","osArtifactRef":"kairos-ubuntu-2404-build"}"#,
        );
        assert!(err.is_err());
    }

    #[test]
    fn vmimage_status_omits_build_artifact_when_none() {
        let s = VMImageStatus::default();
        assert!(s.build_artifact.is_none());
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("buildArtifact"));
    }

    #[test]
    fn vmimage_status_with_build_artifact_round_trip() {
        let s = VMImageStatus {
            build_artifact: Some(BuildArtifactStatus {
                kind: BuildArtifactKind::Iso,
                phase: BuildArtifactPhase::Building,
                os_artifact_ref: "kairos-ubuntu-2404-build".to_string(),
                os_artifact_uid: None,
                pvc_ref: None,
                file: None,
                reason: None,
                message: None,
                checksum: None,
                oci_artifact: None,
                served: None,
                first_boot_sealing_layer: false,
                prelaid_disk_size_gi_b: None,
            }),
            ..VMImageStatus::default()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["buildArtifact"]["phase"], "Building");
        assert_eq!(json["buildArtifact"]["kind"], "iso");
        let back: VMImageStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    // ----------------------------------------------------------------------
    // VMImageSpec.cloudConfigs (ADR-0037)
    // ----------------------------------------------------------------------

    #[test]
    fn vmimage_spec_omits_cloud_configs_when_empty() {
        let s = minimal_vmimage_spec();
        assert!(s.cloud_configs.is_empty());
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("cloudConfigs"));
    }

    #[test]
    fn vmimage_spec_with_single_cloud_config_round_trip() {
        use crate::common::{CloudConfigSource, KeySelector};
        let s = VMImageSpec {
            cloud_configs: vec![CloudConfigSource {
                secret_ref: Some(KeySelector {
                    name: "kairos-base-cloud-config".to_string(),
                    key: None,
                }),
            }],
            ..minimal_vmimage_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["cloudConfigs"][0]["secretRef"]["name"],
            "kairos-base-cloud-config"
        );
        let back: VMImageSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn vmimage_spec_with_layered_cloud_configs_round_trip() {
        use crate::common::{CloudConfigSource, KeySelector};
        let s = VMImageSpec {
            cloud_configs: vec![
                CloudConfigSource {
                    secret_ref: Some(KeySelector {
                        name: "kairos-base-cloud-config".to_string(),
                        key: None,
                    }),
                },
                CloudConfigSource {
                    secret_ref: Some(KeySelector {
                        name: "kairos-crowdstrike-overlay".to_string(),
                        key: Some("90_crowdstrike.yaml".to_string()),
                    }),
                },
            ],
            ..minimal_vmimage_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["cloudConfigs"].as_array().unwrap().len(), 2);
        assert_eq!(
            json["cloudConfigs"][0]["secretRef"]["name"],
            "kairos-base-cloud-config"
        );
        assert_eq!(
            json["cloudConfigs"][1]["secretRef"]["name"],
            "kairos-crowdstrike-overlay"
        );
        assert_eq!(
            json["cloudConfigs"][1]["secretRef"]["key"],
            "90_crowdstrike.yaml"
        );
        let back: VMImageSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    // ----------------------------------------------------------------------
    // VMImageTemplate.installTimeoutSeconds (ADR-0021)
    // ----------------------------------------------------------------------

    #[test]
    fn vmimage_template_omits_install_timeout_when_none() {
        let t = VMImageTemplate::default();
        assert!(t.install_timeout_seconds.is_none());
        let json = serde_json::to_value(&t).unwrap();
        assert!(
            !json
                .as_object()
                .unwrap()
                .contains_key("installTimeoutSeconds")
        );
    }

    #[test]
    fn vmimage_template_with_install_timeout_round_trip() {
        let t = VMImageTemplate {
            install_timeout_seconds: Some(1800),
            ..VMImageTemplate::default()
        };
        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json["installTimeoutSeconds"], 1800);
        let back: VMImageTemplate = serde_json::from_value(json).unwrap();
        assert_eq!(back, t);
    }

    #[test]
    fn vmimage_template_defaults_to_immediate_install_mode() {
        let t = VMImageTemplate::default();
        assert_eq!(t.install_mode, InstallMode::Immediate);
        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json["installMode"], "immediate");
    }

    #[test]
    fn vmimage_template_missing_install_mode_deserializes_to_immediate() {
        let t: VMImageTemplate = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(t.install_mode, InstallMode::Immediate);
    }

    #[test]
    fn vmimage_template_deferred_install_mode_round_trip() {
        // ADR-0040: the sanctioned mode for a tpmEnabled: true VMClass — the
        // install runs once per clone, at that clone's own first boot.
        let t = VMImageTemplate {
            install_mode: InstallMode::Deferred,
            ..VMImageTemplate::default()
        };
        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json["installMode"], "deferred");
        let back: VMImageTemplate = serde_json::from_value(json).unwrap();
        assert_eq!(back, t);
    }

    #[test]
    fn vmimage_template_manual_install_mode_round_trip() {
        let t = VMImageTemplate {
            install_mode: InstallMode::Manual,
            ..VMImageTemplate::default()
        };
        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json["installMode"], "manual");
        let back: VMImageTemplate = serde_json::from_value(json).unwrap();
        assert_eq!(back, t);
    }

    // ----------------------------------------------------------------------
    // VMImageTemplate.retainOnDelete (ADR-0028)
    // ----------------------------------------------------------------------

    #[test]
    fn vmimage_template_defaults_to_not_retaining_on_delete() {
        let t = VMImageTemplate::default();
        assert!(!t.retain_on_delete);
    }

    #[test]
    fn vmimage_template_omits_retain_on_delete_when_false() {
        let t = VMImageTemplate::default();
        let json = serde_json::to_value(&t).unwrap();
        assert!(!json.as_object().unwrap().contains_key("retainOnDelete"));
    }

    #[test]
    fn vmimage_template_with_retain_on_delete_true_round_trip() {
        let t = VMImageTemplate {
            retain_on_delete: true,
            ..VMImageTemplate::default()
        };
        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json["retainOnDelete"], true);
        let back: VMImageTemplate = serde_json::from_value(json).unwrap();
        assert_eq!(back, t);
    }

    // ----------------------------------------------------------------------
    // VMImageTemplate.network: Vec<VMImageTemplateNic> (ADR-0031)
    // ----------------------------------------------------------------------

    #[test]
    fn vmimage_template_defaults_to_no_nics() {
        let t = VMImageTemplate::default();
        assert!(t.network.is_empty());
    }

    #[test]
    fn vmimage_template_omits_network_when_empty() {
        let t = VMImageTemplate::default();
        let json = serde_json::to_value(&t).unwrap();
        assert!(!json.as_object().unwrap().contains_key("network"));
    }

    #[test]
    fn vmimage_template_nic_defaults_are_all_none() {
        let nic = VMImageTemplateNic::default();
        assert!(nic.network.is_none());
        assert!(nic.adapter.is_none());
        assert!(nic.pci_slot.is_none());
    }

    #[test]
    fn vmimage_template_with_multiple_nics_round_trip() {
        let t = VMImageTemplate {
            network: vec![
                VMImageTemplateNic {
                    network: Some("vmnet-prod".to_string()),
                    adapter: Some(NicAdapter::Vmxnet3),
                    pci_slot: Some(192),
                },
                VMImageTemplateNic {
                    network: Some("vmnet-mgmt".to_string()),
                    adapter: None,
                    pci_slot: None,
                },
            ],
            ..VMImageTemplate::default()
        };
        let json = serde_json::to_value(&t).unwrap();
        assert_eq!(json["network"][0]["network"], "vmnet-prod");
        assert_eq!(json["network"][0]["adapter"], "vmxnet3");
        assert_eq!(json["network"][0]["pciSlot"], 192);
        assert_eq!(json["network"][1]["network"], "vmnet-mgmt");
        assert!(json["network"][1].get("adapter").is_none());
        assert!(json["network"][1].get("pciSlot").is_none());
        let back: VMImageTemplate = serde_json::from_value(json).unwrap();
        assert_eq!(back, t);
    }

    #[test]
    fn cloud_config_source_validate_requires_a_source() {
        use crate::common::{CloudConfigSource, KeySelector};
        assert!(CloudConfigSource::default().validate().is_err());
        let ok = CloudConfigSource {
            secret_ref: Some(KeySelector {
                name: "cc".to_string(),
                key: None,
            }),
        };
        assert!(ok.validate().is_ok());
    }

    // ----------------------------------------------------------------------
    // VMImageSpec.isoOverlay (ADR-0022)
    // ----------------------------------------------------------------------

    #[test]
    fn vmimage_spec_omits_iso_overlay_when_none() {
        let s = minimal_vmimage_spec();
        assert!(s.iso_overlay.is_none());
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("isoOverlay"));
    }

    #[test]
    fn vmimage_spec_with_iso_overlay_round_trip() {
        let s = VMImageSpec {
            iso_overlay: Some(IsoOverlaySource {
                secret_ref: LocalObjectReference {
                    name: "kairos-iso-overlay".to_string(),
                },
                files: vec![IsoOverlayFile {
                    key: "grub.cfg".to_string(),
                    path: "boot/grub2/grub.cfg".to_string(),
                }],
            }),
            ..minimal_vmimage_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["isoOverlay"]["secretRef"]["name"],
            "kairos-iso-overlay"
        );
        assert_eq!(json["isoOverlay"]["files"][0]["key"], "grub.cfg");
        assert_eq!(
            json["isoOverlay"]["files"][0]["path"],
            "boot/grub2/grub.cfg"
        );
        let back: VMImageSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn iso_overlay_source_missing_secret_ref_fails() {
        let err = serde_json::from_str::<IsoOverlaySource>(
            r#"{"files":[{"key":"grub.cfg","path":"boot/grub2/grub.cfg"}]}"#,
        );
        assert!(err.is_err());
    }

    #[test]
    fn iso_overlay_file_missing_path_fails() {
        let err = serde_json::from_str::<IsoOverlayFile>(r#"{"key":"grub.cfg"}"#);
        assert!(err.is_err());
    }

    // ----------------------------------------------------------------------
    // VMImageSpec.trustedBoot (ADR-0051)
    // ----------------------------------------------------------------------

    #[test]
    fn vmimage_spec_omits_trusted_boot_when_none() {
        let s = minimal_vmimage_spec();
        assert!(s.trusted_boot.is_none());
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("trustedBoot"));
    }

    #[test]
    fn vmimage_spec_with_trusted_boot_round_trip() {
        let s = VMImageSpec {
            trusted_boot: Some(TrustedBootSource {
                secret_ref: LocalObjectReference {
                    name: "kairos-trusted-boot-keys".to_string(),
                },
            }),
            ..minimal_vmimage_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["trustedBoot"]["secretRef"]["name"],
            "kairos-trusted-boot-keys"
        );
        let back: VMImageSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn trusted_boot_source_missing_secret_ref_fails() {
        let err = serde_json::from_str::<TrustedBootSource>(r#"{}"#);
        assert!(err.is_err());
    }

    // ----------------------------------------------------------------------
    // CRD generation
    // ----------------------------------------------------------------------

    #[test]
    fn vmimage_crd_metadata_matches_kube_attributes() {
        let crd = VMImage::crd();
        assert_eq!(crd.spec.group, "banlieue.io");
        assert_eq!(crd.spec.names.kind, "VMImage");
        assert_eq!(crd.spec.names.plural, "vmimages");
        // VMImage is cluster-scoped (no `namespaced` attribute on the macro).
        assert_eq!(crd.spec.scope, "Cluster");
    }

    #[test]
    fn sources_rejects_duplicate_provider_classes_at_admission() {
        // `sources[]` is one entry per backend binding for this catalog
        // entry (ADR: "one name, many backends") — at most one per
        // providerClass. `x-kubernetes-list-type: map` isn't just an SSA
        // merge hint: the API server enforces list-map-key uniqueness at
        // admission, rejecting a second `sources[]` entry for a
        // providerClass that already has one, instead of `find_url_source`
        // / `find_vsphere_source` silently picking whichever came first.
        let crd = VMImage::crd();
        let json = serde_json::to_value(&crd).unwrap();
        let sources_schema = &json["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]
            ["spec"]["properties"]["sources"];
        assert_eq!(sources_schema["x-kubernetes-list-type"], "map");
        assert_eq!(
            sources_schema["x-kubernetes-list-map-keys"][0],
            "providerClass"
        );
    }

    // ----------------------------------------------------------------------
    // prelay (ADR-0113, Amendment 2026-11-01)
    // ----------------------------------------------------------------------

    #[test]
    fn vmimage_spec_omits_prelay_when_absent() {
        let json = serde_json::to_value(minimal_vmimage_spec()).unwrap();
        assert!(!json.as_object().unwrap().contains_key("prelay"));
    }

    #[test]
    fn vmimage_spec_round_trips_a_prelay_disk_size() {
        let mut json = serde_json::to_value(minimal_vmimage_spec()).unwrap();
        json["prelay"] = serde_json::json!({ "diskSizeGiB": 20 });
        let spec: VMImageSpec = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(spec.prelay, Some(PrelaySpec { disk_size_gi_b: 20 }));
        assert_eq!(
            serde_json::to_value(&spec).unwrap()["prelay"],
            json["prelay"]
        );
    }

    #[test]
    fn prelay_requires_a_disk_size() {
        let mut json = serde_json::to_value(minimal_vmimage_spec()).unwrap();
        json["prelay"] = serde_json::json!({});
        assert!(serde_json::from_value::<VMImageSpec>(json).is_err());
    }

    /// The reset lays out about 8 GiB of COS_RECOVERY and COS_STATE before
    /// COS_PERSISTENT; a smaller disk cannot hold the result.
    #[test]
    fn prelay_disk_size_has_a_floor_in_the_crd() {
        let crd = serde_json::to_value(VMImage::crd()).unwrap();
        let size = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["properties"]
            ["prelay"]["properties"]["diskSizeGiB"];
        assert_eq!(
            size["minimum"].as_f64(),
            Some(f64::from(MIN_PRELAY_DISK_SIZE_GIB))
        );
    }

    #[test]
    fn build_artifact_status_records_a_prelaid_disk_size_only_when_set() {
        let mut s = BuildArtifactStatus {
            kind: BuildArtifactKind::CloudImage,
            phase: BuildArtifactPhase::Ready,
            reason: None,
            os_artifact_ref: "x-build".into(),
            os_artifact_uid: None,
            pvc_ref: None,
            file: None,
            message: None,
            checksum: None,
            oci_artifact: None,
            served: None,
            first_boot_sealing_layer: false,
            prelaid_disk_size_gi_b: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("prelaidDiskSizeGiB"));
        s.prelaid_disk_size_gi_b = Some(20);
        assert_eq!(serde_json::to_value(&s).unwrap()["prelaidDiskSizeGiB"], 20);
    }

    // ----------------------------------------------------------------------
    // firstBootSealing (ADR-0088)
    // ----------------------------------------------------------------------

    #[test]
    fn vmimage_spec_omits_first_boot_sealing_when_absent() {
        let json = serde_json::to_value(minimal_vmimage_spec()).unwrap();
        assert!(!json.as_object().unwrap().contains_key("firstBootSealing"));
    }

    #[test]
    fn vmimage_spec_accepts_an_empty_first_boot_sealing_block() {
        let mut json = serde_json::to_value(minimal_vmimage_spec()).unwrap();
        json["firstBootSealing"] = serde_json::json!({});
        let spec: VMImageSpec = serde_json::from_value(json).unwrap();
        assert_eq!(spec.first_boot_sealing, Some(FirstBootSealing::default()));
    }

    #[test]
    fn vmimage_status_first_boot_sealing_provenance_values() {
        for (v, expected) in [
            (FirstBootSealingProvenance::Built, "Built"),
            (FirstBootSealingProvenance::Asserted, "Asserted"),
        ] {
            assert_eq!(serde_json::to_value(v).unwrap(), expected);
        }
        let status = VMImageStatus {
            first_boot_sealing: Some(FirstBootSealingProvenance::Asserted),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&status).unwrap()["firstBootSealing"],
            "Asserted"
        );
        let empty = serde_json::to_value(VMImageStatus::default()).unwrap();
        assert!(!empty.as_object().unwrap().contains_key("firstBootSealing"));
    }

    /// Only the builder knows it appended the policy layer, so the flag lives
    /// on its own status block, and is omitted rather than written as `false`
    /// on every image that never asked for sealing.
    #[test]
    fn build_artifact_first_boot_sealing_layer_is_omitted_unless_true() {
        let mut ba = BuildArtifactStatus {
            kind: BuildArtifactKind::Iso,
            phase: BuildArtifactPhase::Ready,
            os_artifact_ref: "img-build".to_string(),
            os_artifact_uid: None,
            pvc_ref: None,
            file: None,
            reason: None,
            message: None,
            checksum: None,
            oci_artifact: None,
            served: None,
            first_boot_sealing_layer: false,
            prelaid_disk_size_gi_b: None,
        };
        let json = serde_json::to_value(&ba).unwrap();
        assert!(
            !json
                .as_object()
                .unwrap()
                .contains_key("firstBootSealingLayer")
        );
        ba.first_boot_sealing_layer = true;
        assert_eq!(
            serde_json::to_value(&ba).unwrap()["firstBootSealingLayer"],
            true
        );
        let back: BuildArtifactStatus = serde_json::from_value(
            serde_json::json!({"kind":"iso","phase":"Ready","osArtifactRef":"x"}),
        )
        .unwrap();
        assert!(!back.first_boot_sealing_layer);
    }

    #[test]
    fn vmimage_crd_schema_carries_first_boot_sealing() {
        let crd = serde_json::to_value(VMImage::crd()).unwrap();
        let spec = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["properties"];
        assert_eq!(
            spec["firstBootSealing"]["properties"]["partitions"]["minItems"],
            1
        );
    }

    // ---- Ec2ImageAttributes (roadmap 24 phase E) --------------------------

    fn ec2_attributes() -> Ec2ImageAttributes {
        Ec2ImageAttributes {
            architecture: Ec2ImageArchitecture::Amd64,
            root_device_name: "/dev/xvda".into(),
            boot_mode: Some("uefi".into()),
            tpm_support: Some("v2.0".into()),
            ena_support: true,
        }
    }

    #[test]
    fn ec2_attributes_round_trip_in_camel_case() {
        let a = ec2_attributes();
        let json = serde_json::to_value(&a).unwrap();
        assert_eq!(json["rootDeviceName"], "/dev/xvda");
        assert_eq!(json["tpmSupport"], "v2.0");
        assert_eq!(json["bootMode"], "uefi");
        assert_eq!(json["architecture"], "amd64");
        assert_eq!(json["enaSupport"], true);
        let back: Ec2ImageAttributes = serde_json::from_value(json).unwrap();
        assert_eq!(back, a);
    }

    #[test]
    fn an_ec2_image_architecture_keeps_a_mac_apart_from_linux_arm64() {
        for (arch, wire, mac, cpu) in [
            (
                Ec2ImageArchitecture::Amd64,
                "amd64",
                false,
                Architecture::Amd64,
            ),
            (
                Ec2ImageArchitecture::Arm64,
                "arm64",
                false,
                Architecture::Arm64,
            ),
            (
                Ec2ImageArchitecture::Arm64Mac,
                "arm64_mac",
                true,
                Architecture::Arm64,
            ),
        ] {
            assert_eq!(serde_json::to_value(arch).unwrap(), wire);
            let back: Ec2ImageArchitecture = serde_json::from_value(wire.into()).unwrap();
            assert_eq!(back, arch);
            assert_eq!(arch.is_mac(), mac, "{wire}");
            assert_eq!(arch.cpu(), cpu, "{wire}");
        }
    }

    #[test]
    fn nitro_tpm_needs_tpm_support_v2_and_uefi() {
        assert!(ec2_attributes().supports_nitro_tpm());
        let mut a = ec2_attributes();
        a.tpm_support = None;
        assert!(!a.supports_nitro_tpm());
        let mut a = ec2_attributes();
        a.boot_mode = Some("legacy-bios".into());
        assert!(!a.supports_nitro_tpm());
        let mut a = ec2_attributes();
        a.boot_mode = None;
        assert!(
            !a.supports_nitro_tpm(),
            "unset leaves it to the type: not assumed"
        );
    }

    #[test]
    fn a_row_without_ec2_attributes_omits_them() {
        let row = ImagePerProviderStatus {
            provider_name: "p".into(),
            provider_namespace: "ns".into(),
            ready: true,
            resolved_ref: None,
            reason: None,
            message: None,
            zones: vec![],
            source_digest: None,
            min_os_disk_size_gib: None,
            superseded_refs: vec![],
            ec2: None,
            lambda_microvms: None,
        };
        let json = serde_json::to_value(&row).unwrap();
        assert!(json.get("ec2").is_none(), "{json}");
    }

    // ----------------------------------------------------------------------
    // BuildContext sources and the lambda-microvms row (ADR-0169 Decision 5)
    // ----------------------------------------------------------------------

    const CONTEXT_DIGEST: &str =
        "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const LMVM_IMAGE: &str = "arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-1024";

    fn microvm_build() -> MicrovmBuildSpec {
        MicrovmBuildSpec {
            base_image: "al2023-1".to_string(),
            base_image_version: "2026.11.0".to_string(),
            port: 8080,
            hooks: MicrovmHooks {
                run: true,
                suspend: true,
                resume: true,
                terminate: false,
            },
            ready_timeout_seconds: Some(120),
        }
    }

    fn build_context(reference: &str, checksum: Option<&str>) -> ImageSource {
        ImageSource {
            provider_class: LAMBDA_MICROVMS_PROVIDER_CLASS.to_string(),
            kind: ImageSourceKind::BuildContext,
            reference: reference.to_string(),
            import_from: None,
            checksum: checksum.map(str::to_string),
            microvm: Some(microvm_build()),
        }
    }

    fn oci_context() -> ImageSource {
        build_context(
            &format!("registry.internal:5000/sandbox/context@{CONTEXT_DIGEST}"),
            None,
        )
    }

    fn refused(src: &ImageSource, why: &str) {
        let err = src.validate().expect_err("refused");
        assert!(err.contains(why), "expected {why:?} in {err:?}");
    }

    #[test]
    fn a_build_context_source_round_trips_in_camel_case() {
        let src = oci_context();
        let json = serde_json::to_value(&src).unwrap();
        assert_eq!(json["kind"], "BuildContext");
        assert_eq!(json["microvm"]["baseImage"], "al2023-1");
        assert_eq!(json["microvm"]["baseImageVersion"], "2026.11.0");
        assert_eq!(json["microvm"]["port"], 8080);
        assert_eq!(json["microvm"]["hooks"]["run"], true);
        assert!(json["microvm"]["hooks"].get("terminate").is_none());
        assert_eq!(json["microvm"]["readyTimeoutSeconds"], 120);
        let back: ImageSource = serde_json::from_value(json).unwrap();
        assert_eq!(back, src);
    }

    #[test]
    fn a_build_context_by_oci_digest_is_valid() {
        assert_eq!(oci_context().validate(), Ok(()));
    }

    #[test]
    fn a_build_context_by_https_url_with_a_checksum_is_valid() {
        let src = build_context(
            "https://artifacts.example.com/sandbox/context.zip",
            Some(CONTEXT_DIGEST),
        );
        assert_eq!(src.validate(), Ok(()));
    }

    /// Never a tag: a tag can be moved after review, a digest cannot.
    #[test]
    fn a_build_context_must_be_pinned() {
        refused(
            &build_context("registry.internal:5000/sandbox/context:v1", None),
            "ref",
        );
        refused(
            &build_context("registry.internal:5000/sandbox/context@sha256:abc", None),
            "ref",
        );
        refused(
            &build_context("https://artifacts.example.com/context.zip", None),
            "checksum",
        );
        refused(
            &build_context(
                "https://artifacts.example.com/context.zip",
                Some("sha1:0123456789abcdef0123456789abcdef01234567"),
            ),
            "checksum",
        );
        refused(
            &build_context(
                "http://artifacts.example.com/context.zip",
                Some(CONTEXT_DIGEST),
            ),
            "ref",
        );
    }

    #[test]
    fn a_build_context_needs_its_microvm_block_and_no_import_from() {
        let mut src = oci_context();
        src.microvm = None;
        refused(&src, "microvm");

        let mut src = oci_context();
        src.import_from = Some("quay.io/x/y@sha256:00".to_string());
        refused(&src, "importFrom");
    }

    #[test]
    fn the_microvm_block_is_checked() {
        let mut src = oci_context();
        src.microvm.as_mut().unwrap().base_image = String::new();
        refused(&src, "microvm.baseImage");

        let mut src = oci_context();
        src.microvm.as_mut().unwrap().base_image_version = "latest".to_string();
        refused(&src, "microvm.baseImageVersion");
        src.microvm.as_mut().unwrap().base_image_version = "stable".to_string();
        refused(&src, "microvm.baseImageVersion");

        let mut src = oci_context();
        src.microvm.as_mut().unwrap().port = 0;
        refused(&src, "microvm.port");

        let mut src = oci_context();
        src.microvm.as_mut().unwrap().ready_timeout_seconds = Some(0);
        refused(&src, "microvm.readyTimeoutSeconds");
    }

    #[test]
    fn a_microvm_block_belongs_to_a_build_context_only() {
        let mut src = sample_image_source("vsphere");
        src.microvm = Some(microvm_build());
        refused(&src, "microvm");
        assert_eq!(sample_image_source("vsphere").validate(), Ok(()));
    }

    /// The class runs a MicroVM build context or a published image named by
    /// ARN, nothing else.
    #[test]
    fn a_lambda_microvms_source_is_a_build_context_or_a_template_arn() {
        let template = ImageSource {
            provider_class: LAMBDA_MICROVMS_PROVIDER_CLASS.to_string(),
            kind: ImageSourceKind::Template,
            reference: LMVM_IMAGE.to_string(),
            import_from: None,
            checksum: None,
            microvm: None,
        };
        assert_eq!(template.validate(), Ok(()));
        let mut bad = template.clone();
        bad.reference = "ami-0123456789abcdef0".to_string();
        refused(&bad, "ref");
        for kind in [
            ImageSourceKind::Url,
            ImageSourceKind::BackingFile,
            ImageSourceKind::OciArtifact,
        ] {
            let mut bad = template.clone();
            bad.kind = kind;
            refused(&bad, "lambda-microvms");
        }
    }

    #[test]
    fn the_schema_ties_the_microvm_block_to_build_context() {
        let crd = VMImage::crd();
        let schema = serde_json::to_value(
            crd.spec.versions[0]
                .schema
                .clone()
                .unwrap()
                .open_api_v3_schema
                .unwrap(),
        )
        .unwrap();
        let source = &schema["properties"]["spec"]["properties"]["sources"]["items"];
        let rules = source["x-kubernetes-validations"].to_string();
        assert!(rules.contains("BuildContext"), "{rules}");
        assert!(rules.contains("microvm"), "{rules}");
        let microvm = &source["properties"]["microvm"]["properties"];
        assert_eq!(microvm["port"]["minimum"].as_f64(), Some(1.0));
        assert!(
            source["properties"]["kind"]["enum"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("BuildContext"))
        );
    }

    #[test]
    fn the_lambda_microvms_row_carries_one_entry_per_size() {
        let json = serde_json::json!({
            "providerName": "lambda-cc",
            "providerNamespace": "banlieue-system",
            "ready": true,
            "sourceDigest": CONTEXT_DIGEST,
            "lambdaMicrovms": {
                "images": [
                    {
                        "size": 1024,
                        "imageArn": LMVM_IMAGE,
                        "version": "3",
                        "sourceDigest": CONTEXT_DIGEST,
                        "baseVersion": "2026.11.0",
                    },
                    {
                        "size": 2048,
                        "imageArn": "arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-2048",
                        "version": "1",
                    },
                ],
            },
        });
        let row: ImagePerProviderStatus = serde_json::from_value(json.clone()).unwrap();
        let lmvm = row.lambda_microvms.as_ref().unwrap();
        assert_eq!(lmvm.images.len(), 2);
        assert_eq!(lmvm.image_for(1024).unwrap().version, "3");
        assert!(lmvm.image_for(512).is_none());
        assert_eq!(serde_json::to_value(&row).unwrap(), json);

        let bare: ImagePerProviderStatus = serde_json::from_value(serde_json::json!({
            "providerName": "p",
            "providerNamespace": "n",
            "ready": false,
        }))
        .unwrap();
        assert!(bare.lambda_microvms.is_none());
        let obj = serde_json::to_value(&bare).unwrap();
        assert!(obj.get("lambdaMicrovms").is_none(), "{obj}");
    }

    #[test]
    fn the_lambda_microvms_row_is_merge_keyed_by_size() {
        let crd = VMImage::crd();
        let schema = serde_json::to_value(
            crd.spec.versions[0]
                .schema
                .clone()
                .unwrap()
                .open_api_v3_schema
                .unwrap(),
        )
        .unwrap();
        let images = &schema["properties"]["status"]["properties"]["perProvider"]["items"]["properties"]
            ["lambdaMicrovms"]["properties"]["images"];
        assert_eq!(images["x-kubernetes-list-type"], "map");
        assert_eq!(
            images["x-kubernetes-list-map-keys"],
            serde_json::json!(["size"])
        );
    }

    #[test]
    fn the_lambda_microvms_constants_are_the_contract() {
        assert_eq!(
            LAMBDA_MICROVMS_VM_IMAGE_FINALIZER,
            "banlieue.io/vmimage-lambda-microvms"
        );
        assert_eq!(
            vmimage_condition_types::BASE_IMAGE_DEPRECATED,
            "BaseImageDeprecated"
        );
        assert_eq!(
            vmimage_condition_types::BASE_IMAGE_UNAVAILABLE,
            "BaseImageUnavailable"
        );
    }

    // ---- ServedArtifactStatus (ADR-0190) ----

    const SERVED_FILE: &str = "debian13-gateway-0123456789abcdef.raw.gz";

    fn served_ready() -> ServedArtifactStatus {
        ServedArtifactStatus {
            phase: ServedArtifactPhase::Ready,
            file: Some(SERVED_FILE.to_string()),
            raw_sha256: Some("a".repeat(64)),
            raw_size: Some(2_086_666_240),
            compressed_sha256: Some("b".repeat(64)),
            compressed_size: Some(383_390_932),
            message: None,
        }
    }

    /// The field names are the contract a host reads (camelCase, hashes as
    /// bare hex), and a pending publish carries only its phase.
    #[test]
    fn served_artifact_status_uses_camel_case_names() {
        let json = serde_json::to_value(served_ready()).unwrap();
        assert_eq!(json["phase"], "Ready");
        assert_eq!(json["file"], SERVED_FILE);
        assert_eq!(json["rawSha256"], "a".repeat(64));
        assert_eq!(json["rawSize"], 2_086_666_240_u64);
        assert_eq!(json["compressedSha256"], "b".repeat(64));
        assert_eq!(json["compressedSize"], 383_390_932_u64);
        assert!(json.get("message").is_none());

        let publishing = ServedArtifactStatus {
            phase: ServedArtifactPhase::Publishing,
            file: None,
            raw_sha256: None,
            raw_size: None,
            compressed_sha256: None,
            compressed_size: None,
            message: None,
        };
        assert_eq!(
            serde_json::to_value(publishing).unwrap(),
            serde_json::json!({ "phase": "Publishing" })
        );
    }

    #[test]
    fn served_artifact_status_round_trips() {
        let json = serde_json::to_value(served_ready()).unwrap();
        let back: ServedArtifactStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, served_ready());
    }

    /// `served` is omitted from a build artifact that has none, so a status
    /// written before ADR-0190 reads back unchanged.
    #[test]
    fn build_artifact_status_without_served_omits_it() {
        let s: BuildArtifactStatus = serde_json::from_value(serde_json::json!({
            "kind": "cloudImage",
            "phase": "Ready",
            "osArtifactRef": "x-build",
        }))
        .unwrap();
        assert!(s.served.is_none());
        assert!(serde_json::to_value(&s).unwrap().get("served").is_none());
    }

    /// The generated CRD knows the field, so a status patch persists.
    #[test]
    fn crd_schema_carries_served_on_the_build_artifact() {
        let crd = serde_json::to_value(VMImage::crd()).unwrap();
        let text = crd.to_string();
        for name in ["served", "rawSha256", "compressedSha256", "Publishing"] {
            assert!(text.contains(name), "CRD lacks {name}");
        }
    }

    // ----------------------------------------------------------------------
    // Nitro Enclaves: enclaveImage and enclaveMeasurements (ADR-0187
    // Decision 4)
    // ----------------------------------------------------------------------

    const EIF_REF: &str = "ghcr.io/firestoned/enclave-demo@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    const EIF_SHA256: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn pcr(fill: char) -> String {
        std::iter::repeat_n(fill, SHA384_HEX_LEN).collect()
    }

    fn measurements() -> EnclaveMeasurements {
        EnclaveMeasurements {
            image: EIF_REF.to_string(),
            pcr0: pcr('a'),
            pcr1: pcr('b'),
            pcr2: pcr('c'),
            pcr8: None,
            eif_sha256: EIF_SHA256.to_string(),
        }
    }

    fn spec_properties() -> serde_json::Value {
        let crd = serde_json::to_value(VMImage::crd()).unwrap();
        crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["properties"]
            .clone()
    }

    fn status_properties() -> serde_json::Value {
        let crd = serde_json::to_value(VMImage::crd()).unwrap();
        crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["status"]
            ["properties"]
            .clone()
    }

    #[test]
    fn enclave_image_is_omitted_when_absent() {
        let json = serde_json::to_value(minimal_vmimage_spec()).unwrap();
        assert!(json.get("enclaveImage").is_none(), "{json}");
    }

    #[test]
    fn enclave_image_round_trips_in_camel_case() {
        let spec = VMImageSpec {
            enclave_image: Some(EIF_REF.to_string()),
            ..minimal_vmimage_spec()
        };
        let json = serde_json::to_value(&spec).unwrap();
        assert_eq!(json["enclaveImage"], EIF_REF);
        let back: VMImageSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, spec);
    }

    #[test]
    fn enclave_image_must_be_digest_pinned() {
        let ok = VMImageSpec {
            sources: vec![sample_image_source(EC2_PROVIDER_CLASS)],
            enclave_image: Some(EIF_REF.to_string()),
            ..minimal_vmimage_spec()
        };
        assert_eq!(ok.validate_enclave_image(), Ok(()));
        assert_eq!(minimal_vmimage_spec().validate_enclave_image(), Ok(()));
        let with_port = VMImageSpec {
            enclave_image: Some(EIF_REF.replace("ghcr.io", "registry.internal:5000")),
            ..ok.clone()
        };
        assert_eq!(with_port.validate_enclave_image(), Ok(()));
    }

    #[test]
    fn enclave_image_refuses_a_tag_or_a_malformed_digest() {
        let short = EIF_REF.trim_end_matches('f');
        let upper = EIF_REF.replace("abcdef0123", "ABCDEF0123");
        let scheme = format!("https://{EIF_REF}");
        let spaced = EIF_REF.replace("enclave-demo", "enclave demo");
        let sha512 = EIF_REF.replace("@sha256:", "@sha512:");
        for bad in [
            "ghcr.io/firestoned/enclave-demo:v1",
            "ghcr.io/firestoned/enclave-demo",
            short,
            upper.as_str(),
            scheme.as_str(),
            spaced.as_str(),
            sha512.as_str(),
            "@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            let spec = VMImageSpec {
                sources: vec![sample_image_source(EC2_PROVIDER_CLASS)],
                enclave_image: Some(bad.to_string()),
                ..minimal_vmimage_spec()
            };
            let err = spec.validate_enclave_image().expect_err(bad);
            assert!(err.contains("enclaveImage"), "{bad}: {err}");
            assert!(err.contains("digest"), "{bad}: {err}");
        }
    }

    /// The API server refuses a tag too, with the same shape the Rust check
    /// uses, and a scheme by CEL.
    #[test]
    fn enclave_image_is_digest_pinned_in_the_crd() {
        let p = spec_properties();
        let field = &p["enclaveImage"];
        assert_eq!(field["pattern"], OCI_DIGEST_REFERENCE_PATTERN, "{field}");
        assert_eq!(
            field["maxLength"].as_u64(),
            Some(MAX_OCI_REFERENCE_LEN as u64)
        );
        assert_eq!(
            field["x-kubernetes-validations"][0]["rule"],
            "!self.contains('://')"
        );
        assert!(OCI_DIGEST_REFERENCE_PATTERN.starts_with('^'));
        assert!(OCI_DIGEST_REFERENCE_PATTERN.ends_with("@sha256:[0-9a-f]{64}$"));
    }

    #[test]
    fn vmimage_status_omits_enclave_measurements_when_absent() {
        let json = serde_json::to_value(VMImageStatus::default()).unwrap();
        assert!(json.get("enclaveMeasurements").is_none());
    }

    #[test]
    fn enclave_measurements_round_trip_and_omit_pcr8_when_unsigned() {
        let status = VMImageStatus {
            enclave_measurements: Some(measurements()),
            ..Default::default()
        };
        let json = serde_json::to_value(&status).unwrap();
        let m = &json["enclaveMeasurements"];
        assert_eq!(m["image"], EIF_REF);
        assert_eq!(m["pcr0"], pcr('a'));
        assert_eq!(m["pcr1"], pcr('b'));
        assert_eq!(m["pcr2"], pcr('c'));
        assert!(m.get("pcr8").is_none(), "{m}");
        let back: VMImageStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, status);

        let signed = EnclaveMeasurements {
            pcr8: Some(pcr('d')),
            ..measurements()
        };
        let json = serde_json::to_value(&signed).unwrap();
        assert_eq!(json["pcr8"], pcr('d'));
    }

    #[test]
    fn enclave_measurements_are_sha384_hex_from_a_pinned_image() {
        assert_eq!(SHA384_HEX_LEN, 96);
        assert_eq!(measurements().validate(), Ok(()));
        let signed = EnclaveMeasurements {
            pcr8: Some(pcr('d')),
            ..measurements()
        };
        assert_eq!(signed.validate(), Ok(()));

        let short = EnclaveMeasurements {
            pcr0: pcr('a')[1..].to_string(),
            ..measurements()
        };
        assert!(short.validate().unwrap_err().contains("pcr0"));
        let upper = EnclaveMeasurements {
            pcr1: pcr('A'),
            ..measurements()
        };
        assert!(upper.validate().unwrap_err().contains("pcr1"));
        let not_hex = EnclaveMeasurements {
            pcr2: pcr('g'),
            ..measurements()
        };
        assert!(not_hex.validate().unwrap_err().contains("pcr2"));
        let bad_pcr8 = EnclaveMeasurements {
            pcr8: Some(pcr('z')),
            ..measurements()
        };
        assert!(bad_pcr8.validate().unwrap_err().contains("pcr8"));
        let tagged = EnclaveMeasurements {
            image: "ghcr.io/firestoned/enclave-demo:v1".to_string(),
            ..measurements()
        };
        assert!(tagged.validate().unwrap_err().contains("image"));
    }

    /// The API server holds the same shapes, so a status patch with a
    /// truncated PCR or a tag is refused when stored.
    #[test]
    fn enclave_measurements_carry_their_patterns_in_the_crd() {
        let p = status_properties();
        let m = &p["enclaveMeasurements"];
        for pcr in ["pcr0", "pcr1", "pcr2", "pcr8"] {
            assert_eq!(m["properties"][pcr]["pattern"], SHA384_HEX_PATTERN, "{pcr}");
        }
        assert_eq!(
            m["properties"]["image"]["pattern"],
            OCI_DIGEST_REFERENCE_PATTERN
        );
        let required: Vec<&str> = m["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for field in ["image", "pcr0", "pcr1", "pcr2"] {
            assert!(required.contains(&field), "{field} not required");
        }
        assert!(!required.contains(&"pcr8"));
    }

    /// Debug mode zeroes the PCRs and opens the console to the parent, so
    /// banlieue offers no way to ask for it (ADR-0187 Decision 5).
    #[test]
    fn vmimage_crd_has_no_debug_mode() {
        let text = serde_json::to_value(VMImage::crd()).unwrap().to_string();
        assert!(!text.to_lowercase().contains("debugmode"));
    }

    // ---- ADR-0197 Decision 2: the EIF's own digest ----------------------

    #[test]
    fn enclave_measurements_carry_the_eif_sha256() {
        let json = serde_json::to_value(measurements()).unwrap();
        assert_eq!(json["eifSha256"], EIF_SHA256);
        let back: EnclaveMeasurements = serde_json::from_value(json).unwrap();
        assert_eq!(back, measurements());
        assert_eq!(SHA256_HEX_LEN, 64);
        assert!(is_sha256_hex(EIF_SHA256));
    }

    #[test]
    fn enclave_measurements_refuse_a_malformed_eif_sha256() {
        let upper = EIF_SHA256.to_uppercase();
        let prefixed = format!("sha256:{EIF_SHA256}");
        for bad in [upper.as_str(), &EIF_SHA256[1..], prefixed.as_str(), ""] {
            let m = EnclaveMeasurements {
                eif_sha256: bad.to_string(),
                ..measurements()
            };
            assert!(m.validate().unwrap_err().contains("eifSha256"), "{bad}");
        }
    }

    #[test]
    fn enclave_measurements_require_the_eif_sha256_in_the_crd() {
        let p = status_properties();
        let m = &p["enclaveMeasurements"];
        assert_eq!(m["properties"]["eifSha256"]["pattern"], SHA256_HEX_PATTERN);
        assert!(
            m["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "eifSha256"),
            "{m}"
        );
        assert_eq!(SHA256_HEX_PATTERN, "^[0-9a-f]{64}$");
    }

    // ---- Maintainer decision 2026-12-20: an EIF needs an ec2 source -----

    fn spec_rules() -> Vec<serde_json::Value> {
        let crd = serde_json::to_value(VMImage::crd()).unwrap();
        crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
            ["x-kubernetes-validations"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    /// Only an `ec2` build carries the EIF, so an `enclaveImage` on an image
    /// with no `ec2` source is refused when the object is stored.
    #[test]
    fn enclave_image_needs_an_ec2_source_in_the_crd() {
        let rules = spec_rules();
        let rule = rules
            .iter()
            .find(|r| r["rule"] == ENCLAVE_IMAGE_NEEDS_EC2_SOURCE_RULE)
            .expect("a spec-level enclaveImage rule");
        assert!(rule["message"].as_str().unwrap().contains("ec2"));
        assert!(ENCLAVE_IMAGE_NEEDS_EC2_SOURCE_RULE.contains("!has(self.enclaveImage)"));
        assert!(ENCLAVE_IMAGE_NEEDS_EC2_SOURCE_RULE.contains(&format!(
            "self.sources.exists(s, s.providerClass == '{EC2_PROVIDER_CLASS}')"
        )));
        assert_eq!(EC2_PROVIDER_CLASS, "ec2");
    }

    #[test]
    fn enclave_image_needs_an_ec2_source_in_rust() {
        let ec2 = VMImageSpec {
            sources: vec![
                sample_image_source("vsphere"),
                sample_image_source(EC2_PROVIDER_CLASS),
            ],
            enclave_image: Some(EIF_REF.to_string()),
            ..minimal_vmimage_spec()
        };
        assert_eq!(ec2.validate_enclave_image(), Ok(()));
        let no_ec2 = VMImageSpec {
            enclave_image: Some(EIF_REF.to_string()),
            ..minimal_vmimage_spec()
        };
        let err = no_ec2.validate_enclave_image().unwrap_err();
        assert!(err.contains("ec2") && err.contains("enclaveImage"), "{err}");
        // No EIF, no rule.
        assert_eq!(minimal_vmimage_spec().validate_enclave_image(), Ok(()));
    }
}
