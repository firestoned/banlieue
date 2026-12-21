// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `provider.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};
    use kube::CustomResourceExt;
    use std::collections::BTreeMap;

    fn sample_storage_class(name: &str) -> StorageClassMapping {
        let mut target = BTreeMap::new();
        target.insert("datastore".to_string(), "ds-fast-01".to_string());
        StorageClassMapping {
            name: name.to_string(),
            target: Some(target),
            ..Default::default()
        }
    }

    fn sample_network_class(name: &str) -> NetworkClassMapping {
        let mut target = BTreeMap::new();
        target.insert("portGroup".to_string(), "vmnet-prod".to_string());
        NetworkClassMapping {
            name: name.to_string(),
            target: Some(target),
            ..Default::default()
        }
    }

    // ----------------------------------------------------------------------
    // ProviderCapabilities::is_empty()
    // ----------------------------------------------------------------------

    #[test]
    fn provider_capabilities_default_is_empty() {
        let c = ProviderCapabilities::default();
        assert!(c.is_empty());
    }

    #[test]
    fn provider_capabilities_with_storage_class_is_not_empty() {
        let c = ProviderCapabilities {
            storage_classes: vec![sample_storage_class("gold")],
            network_classes: Vec::new(),
            features: Vec::new(),
            instance_sizes: vec![],
            device_classes: Vec::new(),
        };
        assert!(!c.is_empty());
    }

    #[test]
    fn provider_capabilities_with_network_class_is_not_empty() {
        let c = ProviderCapabilities {
            storage_classes: Vec::new(),
            network_classes: vec![sample_network_class("prod")],
            features: Vec::new(),
            instance_sizes: vec![],
            device_classes: Vec::new(),
        };
        assert!(!c.is_empty());
    }

    #[test]
    fn provider_capabilities_with_only_features_is_not_empty() {
        let c = ProviderCapabilities {
            storage_classes: Vec::new(),
            network_classes: Vec::new(),
            features: vec!["hotAddCPU".to_string()],
            instance_sizes: vec![],
            device_classes: Vec::new(),
        };
        assert!(!c.is_empty());
    }

    #[test]
    fn provider_capabilities_with_everything_is_not_empty() {
        let c = ProviderCapabilities {
            storage_classes: vec![sample_storage_class("gold")],
            network_classes: vec![sample_network_class("prod")],
            features: vec!["efiSecureBoot".to_string()],
            instance_sizes: vec![],
            device_classes: Vec::new(),
        };
        assert!(!c.is_empty());
    }

    // ----------------------------------------------------------------------
    // Serialization shape
    // ----------------------------------------------------------------------

    #[test]
    fn provider_connection_minimal_round_trip() {
        let c = ProviderConnection {
            endpoint: "https://vc.example.com/sdk".to_string(),
            credentials_ref: Some(LocalObjectReference {
                name: "vc-creds".to_string(),
            }),
            insecure_skip_tls_verify: false,
            ca_bundle: None,
            azure: None,
            ec2: None,
            lambda_microvms: None,
        };
        let json = serde_json::to_value(&c).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "endpoint": "https://vc.example.com/sdk",
                "credentialsRef": { "name": "vc-creds" }
            })
        );
        let back: ProviderConnection = serde_json::from_value(json).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn provider_connection_with_optional_ca_and_insecure_round_trip() {
        let c = ProviderConnection {
            azure: None,
            ec2: None,
            endpoint: "https://pve:8006".to_string(),
            credentials_ref: Some(LocalObjectReference {
                name: "pve-creds".to_string(),
            }),
            insecure_skip_tls_verify: true,
            ca_bundle: Some(CABundleSource {
                inline: Some("-----BEGIN CERT-----\n...".to_string()),
                ..Default::default()
            }),
            lambda_microvms: None,
        };
        let json = serde_json::to_value(&c).unwrap();
        assert_eq!(json["insecureSkipTLSVerify"], true);
        assert_eq!(json["caBundle"]["inline"], "-----BEGIN CERT-----\n...");
        let back: ProviderConnection = serde_json::from_value(json).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn provider_connection_missing_endpoint_fails() {
        let err = serde_json::from_str::<ProviderConnection>(r#"{"credentialsRef":{"name":"x"}}"#);
        assert!(err.is_err());
    }

    /// ADR-0060 Decision 4: a host-resident provider has nothing to
    /// authenticate to and must read no Secret, so the reference is optional
    /// — and absent from the serialized form, not `null`.
    #[test]
    fn provider_connection_without_credentials_ref_is_valid_and_omits_it() {
        let c = serde_json::from_str::<ProviderConnection>(r#"{"endpoint":"bar.foo.io"}"#)
            .expect("credentialsRef is optional");
        assert!(c.credentials_ref.is_none());
        let v = serde_json::to_value(&c).unwrap();
        assert!(v.get("credentialsRef").is_none(), "{v}");
    }

    /// ADR-0060 Decision 3: an External workload has no Deployment, so its
    /// status says so and carries no Deployment name or replica count.
    #[test]
    fn an_external_workload_status_has_no_deployment() {
        let s = ProviderWorkloadStatus {
            mode: WorkloadMode::External,
            deployment_name: None,
            namespace: "banlieue-system".into(),
            ready_replicas: None,
            observed_generation: Some(3),
            ..Default::default()
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["mode"], "External");
        assert!(
            v.get("deploymentName").is_none() && v.get("readyReplicas").is_none(),
            "{v}"
        );
        // An object written before `mode` existed reads as Managed.
        let old: ProviderWorkloadStatus =
            serde_json::from_str(r#"{"deploymentName":"d","namespace":"n","readyReplicas":1}"#)
                .unwrap();
        assert_eq!(old.mode, WorkloadMode::Managed);
    }

    #[test]
    fn provider_spec_minimal_serializes_without_paused_or_capabilities() {
        let s = ProviderSpec {
            provider_class_ref: LocalObjectReference {
                name: "vsphere".to_string(),
            },
            connection: ProviderConnection {
                endpoint: "https://vc.example.com/sdk".to_string(),
                credentials_ref: Some(LocalObjectReference {
                    name: "vc-creds".to_string(),
                }),
                insecure_skip_tls_verify: false,
                ca_bundle: None,
                azure: None,
                ec2: None,
                lambda_microvms: None,
            },
            capabilities: ProviderCapabilities::default(),
            paused: false,
            use_content_library: false,
            failure_domain_name_overrides: Vec::new(),
            attestation: None,
            scheduling: None,
            namespace_selector: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("paused"), "paused=false must be skipped");
        assert!(
            !obj.contains_key("useContentLibrary"),
            "useContentLibrary=false must be skipped"
        );
        assert!(
            !obj.contains_key("capabilities"),
            "empty capabilities must be skipped"
        );
        assert!(obj.contains_key("providerClassRef"));
    }

    #[test]
    fn provider_spec_paused_true_round_trip() {
        let s = ProviderSpec {
            provider_class_ref: LocalObjectReference {
                name: "libvirt".to_string(),
            },
            connection: ProviderConnection {
                endpoint: "qemu+ssh://host/system".to_string(),
                credentials_ref: Some(LocalObjectReference {
                    name: "ssh-key".to_string(),
                }),
                insecure_skip_tls_verify: false,
                ca_bundle: None,
                azure: None,
                ec2: None,
                lambda_microvms: None,
            },
            capabilities: ProviderCapabilities::default(),
            paused: true,
            use_content_library: false,
            failure_domain_name_overrides: Vec::new(),
            attestation: None,
            scheduling: None,
            namespace_selector: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["paused"], true);
        let back: ProviderSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn provider_spec_full_round_trip() {
        let s = ProviderSpec {
            provider_class_ref: LocalObjectReference {
                name: "vsphere".to_string(),
            },
            connection: ProviderConnection {
                endpoint: "https://vc/sdk".to_string(),
                credentials_ref: Some(LocalObjectReference {
                    name: "vc".to_string(),
                }),
                insecure_skip_tls_verify: false,
                ca_bundle: None,
                azure: None,
                ec2: None,
                lambda_microvms: None,
            },
            capabilities: ProviderCapabilities {
                storage_classes: vec![sample_storage_class("gold")],
                network_classes: vec![sample_network_class("prod")],
                features: vec!["hotAddCPU".to_string()],
                instance_sizes: vec![],
                device_classes: Vec::new(),
            },
            paused: false,
            use_content_library: true,
            failure_domain_name_overrides: Vec::new(),
            attestation: None,
            scheduling: None,
            namespace_selector: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["useContentLibrary"], true);
        let back: ProviderSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    // ----------------------------------------------------------------------
    // ProviderStatus / FailureDomain / FailureDomainAttributes
    // ----------------------------------------------------------------------

    #[test]
    fn provider_status_default_round_trip() {
        let s = ProviderStatus::default();
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json, serde_json::json!({}));
        let back: ProviderStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn provider_status_with_failure_domain_and_condition_round_trip() {
        let mut labels = BTreeMap::new();
        labels.insert("datacenter".to_string(), "dc1".to_string());
        let s = ProviderStatus {
            failure_domains: vec![FailureDomain {
                name: "vsphere-dc1".to_string(),
                labels,
                attributes: FailureDomainAttributes {
                    available_storage_classes: vec!["gold".to_string()],
                    available_network_classes: vec!["prod".to_string()],
                    features: vec!["hotAddCPU".to_string()],
                    raw: BTreeMap::new(),
                    capacity: None,
                },
            }],
            conditions: vec![Condition {
                last_transition_time: parse_time("2026-05-24T00:00:00Z"),
                message: "ok".to_string(),
                observed_generation: Some(1),
                reason: "ReconcileSucceeded".to_string(),
                status: "True".to_string(),
                type_: "Ready".to_string(),
            }],
            workload: None,
            observed_generation: Some(1),
            ek_ca_certificates: vec![],
            zone_skips: Vec::new(),
        };
        let json = serde_json::to_value(&s).unwrap();
        let back: ProviderStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn failure_domain_default_attributes_round_trip() {
        let fd = FailureDomain {
            name: "fd1".to_string(),
            labels: BTreeMap::new(),
            attributes: FailureDomainAttributes::default(),
        };
        let json = serde_json::to_value(&fd).unwrap();
        let back: FailureDomain = serde_json::from_value(json).unwrap();
        assert_eq!(back, fd);
    }

    #[test]
    fn failure_domain_missing_name_fails() {
        let err = serde_json::from_str::<FailureDomain>(r#"{}"#);
        assert!(err.is_err());
    }

    // ----------------------------------------------------------------------
    // StorageClassMapping / NetworkClassMapping
    // ----------------------------------------------------------------------

    #[test]
    fn storage_class_mapping_round_trip() {
        let s = sample_storage_class("gold");
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "gold",
                "target": { "datastore": "ds-fast-01" }
            })
        );
        let back: StorageClassMapping = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn storage_class_mapping_missing_name_fails() {
        let err = serde_json::from_str::<StorageClassMapping>(r#"{"target":{}}"#);
        assert!(err.is_err());
    }

    #[test]
    fn network_class_mapping_round_trip() {
        let s = sample_network_class("prod");
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["name"], "prod");
        assert_eq!(json["target"]["portGroup"], "vmnet-prod");
        let back: NetworkClassMapping = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn class_mapping_omits_per_zone_when_empty() {
        let s = sample_storage_class("gold");
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("perZone"));
    }

    // ----------------------------------------------------------------------
    // StorageClassMapping::target_for / NetworkClassMapping::target_for
    // (ADR-0030 per-zone capability targets)
    // ----------------------------------------------------------------------

    fn scoped(datacenter: &str, cluster: &str, key: &str, value: &str) -> ScopedTarget {
        let mut target = BTreeMap::new();
        target.insert(key.to_string(), value.to_string());
        ScopedTarget {
            datacenter: datacenter.to_string(),
            cluster: cluster.to_string(),
            zone: None,
            target,
        }
    }

    // ----------------------------------------------------------------------
    // Cloud zones (ADR-0158 Decision 3) and instance sizes (ADR-0160)
    // ----------------------------------------------------------------------

    fn zoned(zone: &str, key: &str, value: &str) -> ScopedTarget {
        ScopedTarget {
            zone: Some(zone.to_string()),
            target: BTreeMap::from([(key.to_string(), value.to_string())]),
            ..Default::default()
        }
    }

    #[test]
    fn target_for_zone_prefers_the_zone_entry() {
        let m = NetworkClassMapping {
            name: "lan".to_string(),
            target: Some(BTreeMap::from([(
                "subnetId".to_string(),
                "default".to_string(),
            )])),
            per_zone: vec![zoned("2", "subnetId", "zone-two")],
            ..Default::default()
        };
        assert_eq!(m.target_for_zone("2").unwrap()["subnetId"], "zone-two");
        assert_eq!(m.target_for_zone("1").unwrap()["subnetId"], "default");
    }

    #[test]
    fn target_for_zone_ignores_vsphere_scoped_entries() {
        let m = StorageClassMapping {
            name: "fast".to_string(),
            target: None,
            per_zone: vec![scoped("dc", "cl", "sku", "Premium_LRS")],
        };
        assert_eq!(m.target_for_zone("1"), None);
    }

    #[test]
    fn zoned_scoped_target_serializes_without_datacenter_or_cluster() {
        let json = serde_json::to_value(zoned("1", "sku", "Premium_LRS")).unwrap();
        assert_eq!(json["zone"], "1");
        assert!(json.get("datacenter").is_none());
        assert!(json.get("cluster").is_none());
    }

    #[test]
    fn instance_size_for_uses_per_zone_override_then_default() {
        let caps = ProviderCapabilities {
            instance_sizes: vec![InstanceSizeMapping {
                vm_class: "small".to_string(),
                size: "Standard_D2s_v5".to_string(),
                per_zone: vec![ZonedInstanceSize {
                    zone: "2".to_string(),
                    size: "Standard_D2as_v5".to_string(),
                }],
            }],
            ..Default::default()
        };
        assert_eq!(
            caps.instance_size_for("small", "1"),
            Some("Standard_D2s_v5")
        );
        assert_eq!(
            caps.instance_size_for("small", "2"),
            Some("Standard_D2as_v5")
        );
        assert_eq!(caps.instance_size_for("large", "1"), None);
        assert!(!caps.is_empty());
    }

    #[test]
    fn azure_connection_round_trips_in_camel_case() {
        let conn = AzureConnection {
            tenant_id: "t".to_string(),
            client_id: "c".to_string(),
            subscription_id: "s".to_string(),
            location: "canadacentral".to_string(),
            resource_group: "rg".to_string(),
            authority_host: None,
            image_gallery: None,
            publisher: None,
            ..AzureConnection::default()
        };
        let json = serde_json::to_value(&conn).unwrap();
        assert_eq!(json["resourceGroup"], "rg");
        assert_eq!(json["location"], "canadacentral");
        assert!(json.get("authorityHost").is_none());
        assert!(json.get("imageGallery").is_none());
        assert!(json.get("publisher").is_none());
        let back: AzureConnection = serde_json::from_value(json).unwrap();
        assert_eq!(back, conn);
    }

    /// ADR-0162 Decision 8: the gallery and the publisher identity a Url
    /// source is published with, in camelCase.
    #[test]
    fn azure_connection_carries_the_image_gallery_and_publisher() {
        let json = serde_json::json!({
            "tenantId": "t",
            "clientId": "c",
            "subscriptionId": "s",
            "location": "canadacentral",
            "resourceGroup": "rg",
            "imageGallery": { "resourceGroup": "rg-img", "name": "banlieue" },
            "publisher": { "clientId": "p" },
        });
        let conn: AzureConnection = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            conn.image_gallery,
            Some(AzureImageGallery {
                resource_group: "rg-img".to_string(),
                name: "banlieue".to_string(),
            })
        );
        assert_eq!(
            conn.publisher,
            Some(AzurePublisherIdentity {
                client_id: "p".to_string(),
            })
        );
        assert_eq!(serde_json::to_value(&conn).unwrap(), json);
    }

    /// ADR-0172: extra tags, a disk encryption set and encryption at host,
    /// in camelCase, all omitted when unset.
    #[test]
    fn azure_connection_carries_the_governance_settings() {
        let json = serde_json::json!({
            "tenantId": "t",
            "clientId": "c",
            "subscriptionId": "00000000-0000-0000-0000-000000000000",
            "location": "canadacentral",
            "resourceGroup": "rg",
            "tags": { "cost-centre": "1234", "env": "prod" },
            "diskEncryptionSetId": "/subscriptions/00000000-0000-0000-0000-000000000000/resourceGroups/rg-sec/providers/Microsoft.Compute/diskEncryptionSets/des-1",
            "encryptionAtHost": true,
        });
        let conn: AzureConnection = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            conn.tags.get("cost-centre").map(String::as_str),
            Some("1234")
        );
        assert!(conn.encryption_at_host);
        assert!(
            conn.disk_encryption_set_id
                .as_deref()
                .is_some_and(|id| id.ends_with("/diskEncryptionSets/des-1"))
        );
        assert_eq!(serde_json::to_value(&conn).unwrap(), json);
    }

    /// The schema caps the extra tags where Azure would (ADR-0172).
    #[test]
    fn azure_connection_tags_are_capped_in_the_schema() {
        use kube::CustomResourceExt;
        let crd = Provider::crd();
        let schema = crd.spec.versions[0].schema.clone().unwrap();
        let root = serde_json::to_value(schema.open_api_v3_schema.unwrap()).unwrap();
        let tags = &root["properties"]["spec"]["properties"]["connection"]["properties"]["azure"]["properties"]
            ["tags"];
        assert_eq!(tags["maxProperties"], 45, "got {tags}");
    }

    #[test]
    fn azure_connection_omits_unset_governance_settings() {
        let json = serde_json::to_value(AzureConnection::default()).unwrap();
        assert!(json.get("tags").is_none());
        assert!(json.get("diskEncryptionSetId").is_none());
        assert!(json.get("encryptionAtHost").is_none());
    }

    /// ADR-0176 Decision 8: the OpenBao block, in camelCase, with the audience
    /// defaulting to `openbao` and the namespace optional.
    #[test]
    fn azure_openbao_round_trips_and_defaults_the_audience() {
        let json = serde_json::json!({
            "address": "https://openbao.example.com",
            "namespace": "banlieue",
            "authMount": "k8s-jwt",
            "loginRole": "azure-az-prod",
            "tokenRole": "azure-az-prod",
            "audience": "openbao",
        });
        let bao: AzureOpenBao = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(bao.address, "https://openbao.example.com");
        assert_eq!(bao.namespace.as_deref(), Some("banlieue"));
        assert_eq!(serde_json::to_value(&bao).unwrap(), json);

        let minimal: AzureOpenBao = serde_json::from_value(serde_json::json!({
            "address": "https://openbao.example.com",
            "authMount": "k8s-jwt",
            "loginRole": "r",
            "tokenRole": "r",
        }))
        .unwrap();
        assert_eq!(minimal.audience, DEFAULT_OPENBAO_AUDIENCE);
        assert_eq!(minimal.audience, "openbao");
        assert_eq!(minimal.namespace, None);
        assert!(
            serde_json::to_value(&minimal)
                .unwrap()
                .get("namespace")
                .is_none()
        );
    }

    #[test]
    fn azure_connection_carries_the_openbao_block_and_omits_it_when_unset() {
        assert!(
            serde_json::to_value(AzureConnection::default())
                .unwrap()
                .get("openbao")
                .is_none()
        );
        let conn: AzureConnection = serde_json::from_value(serde_json::json!({
            "tenantId": "t",
            "clientId": "c",
            "subscriptionId": "s",
            "location": "canadacentral",
            "resourceGroup": "rg",
            "openbao": {
                "address": "https://openbao.example.com",
                "authMount": "k8s-jwt",
                "loginRole": "r",
                "tokenRole": "r",
            },
        }))
        .unwrap();
        assert_eq!(
            conn.openbao.as_ref().map(|b| b.auth_mount.as_str()),
            Some("k8s-jwt")
        );
    }

    fn openbao_schema() -> serde_json::Value {
        use kube::CustomResourceExt;
        let crd = Provider::crd();
        let schema = crd.spec.versions[0].schema.clone().unwrap();
        let root = serde_json::to_value(schema.open_api_v3_schema.unwrap()).unwrap();
        root["properties"]["spec"]["properties"]["connection"]["properties"]["azure"]["properties"]
            ["openbao"]
            .clone()
    }

    /// The schema refuses what the client would refuse (ADR-0176 Decision 8):
    /// a non-https address and names that could change a request path.
    #[test]
    fn the_openbao_schema_requires_https_and_safe_names() {
        let schema = openbao_schema();
        assert_ne!(
            schema,
            serde_json::Value::Null,
            "no openbao block in the CRD"
        );
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for name in ["address", "authMount", "loginRole", "tokenRole"] {
            assert!(
                required.contains(&name),
                "{name} not required: {required:?}"
            );
        }
        assert!(!required.contains(&"namespace"));
        assert!(!required.contains(&"audience"), "audience has a default");

        let props = &schema["properties"];
        let address = props["address"]["pattern"].as_str().unwrap();
        assert!(address.starts_with("^https://"), "{address}");
        for name in ["namespace", "authMount", "loginRole", "tokenRole"] {
            let pattern = props[name]["pattern"].as_str().unwrap_or_default();
            assert!(
                pattern.starts_with("^[A-Za-z0-9._-]+"),
                "{name} pattern {pattern:?}"
            );
            let rules = props[name]["x-kubernetes-validations"]
                .as_array()
                .unwrap_or_else(|| panic!("{name} has no traversal rule"));
            assert!(
                rules
                    .iter()
                    .any(|r| r["rule"].as_str().is_some_and(|r| r.contains("'..'"))),
                "{name}: {rules:?}"
            );
        }
        assert_eq!(props["audience"]["default"], "openbao");

        // Every string is capped: the API server prices a CEL rule by the
        // longest string it may see, and an uncapped `split('/')` exceeds the
        // per-rule budget, so the whole Provider CRD is refused at install.
        for name in [
            "namespace",
            "authMount",
            "loginRole",
            "tokenRole",
            "audience",
        ] {
            assert_eq!(
                props[name]["maxLength"].as_u64(),
                Some(256),
                "{name} has no maxLength"
            );
        }
        assert_eq!(props["address"]["maxLength"].as_u64(), Some(512));

        // The login token must never be a cloud-audience token (ADR-0176
        // Decision 8): the schema refuses the cloud audience.
        let rules = props["audience"]["x-kubernetes-validations"]
            .as_array()
            .expect("audience has no rule against the cloud audience");
        assert!(
            rules.iter().any(|r| r["rule"]
                .as_str()
                .is_some_and(|r| r.contains("api://AzureADTokenExchange"))),
            "{rules:?}"
        );
    }

    #[test]
    fn target_for_uses_the_default_when_no_per_zone_entries_exist() {
        let m = sample_network_class("network-01");
        let got = m.target_for("dc-east", "cluster-01").unwrap();
        assert_eq!(got.get("portGroup"), Some(&"vmnet-prod".to_string()));
    }

    #[test]
    fn target_for_prefers_an_exact_per_zone_match_over_the_default() {
        let m = NetworkClassMapping {
            name: "network-01".to_string(),
            per_zone: vec![scoped(
                "dc-east",
                "cluster-02",
                "portGroup",
                "cluster-02-specific-pg",
            )],
            ..sample_network_class("network-01")
        };
        let got = m.target_for("dc-east", "cluster-02").unwrap();
        assert_eq!(
            got.get("portGroup"),
            Some(&"cluster-02-specific-pg".to_string())
        );
    }

    #[test]
    fn target_for_falls_back_to_default_for_a_zone_not_listed_in_per_zone() {
        // The same class, on a cluster NOT covered by any per_zone entry,
        // still resolves via the default target — this is the exact "one
        // VMClass across every cluster of a Provider" case ADR-0030 fixes.
        let m = NetworkClassMapping {
            name: "network-01".to_string(),
            per_zone: vec![scoped(
                "dc-east",
                "cluster-02",
                "portGroup",
                "cluster-02-specific-pg",
            )],
            ..sample_network_class("network-01")
        };
        let got = m.target_for("dc-east", "cluster-01").unwrap();
        assert_eq!(got.get("portGroup"), Some(&"vmnet-prod".to_string()));
    }

    #[test]
    fn target_for_none_when_neither_default_nor_per_zone_covers_the_zone() {
        let m = NetworkClassMapping {
            name: "network-01".to_string(),
            target: None,
            per_zone: vec![scoped(
                "dc-east",
                "cluster-02",
                "portGroup",
                "cluster-02-specific-pg",
            )],
            ..Default::default()
        };
        assert!(m.target_for("dc-east", "cluster-01").is_none());
        assert!(m.target_for("dc-east", "cluster-02").is_some());
    }

    #[test]
    fn storage_class_target_for_has_the_same_precedence() {
        let m = StorageClassMapping {
            name: "gold".to_string(),
            per_zone: vec![scoped(
                "dc-east",
                "cluster-02",
                "datastoreCluster",
                "dsc-cluster-02",
            )],
            ..sample_storage_class("gold")
        };
        assert_eq!(
            m.target_for("dc-east", "cluster-02")
                .and_then(|t| t.get("datastoreCluster")),
            Some(&"dsc-cluster-02".to_string())
        );
        assert_eq!(
            m.target_for("dc-east", "cluster-01")
                .and_then(|t| t.get("datastore")),
            Some(&"ds-fast-01".to_string())
        );
    }

    #[test]
    fn per_zone_round_trips_and_uses_camel_case_key() {
        let m = NetworkClassMapping {
            name: "network-01".to_string(),
            per_zone: vec![scoped("dc-east", "cluster-01", "portGroup", "pg-1")],
            ..Default::default()
        };
        let json = serde_json::to_value(&m).unwrap();
        assert!(!json.as_object().unwrap().contains_key("target"));
        assert_eq!(json["perZone"][0]["datacenter"], "dc-east");
        assert_eq!(json["perZone"][0]["cluster"], "cluster-01");
        assert_eq!(json["perZone"][0]["target"]["portGroup"], "pg-1");
        let back: NetworkClassMapping = serde_json::from_value(json).unwrap();
        assert_eq!(back, m);
    }

    // ----------------------------------------------------------------------
    // NetworkClassMapping::subnet_for (ADR-0032 per-zone subnet shape)
    // ----------------------------------------------------------------------

    fn scoped_subnet(
        datacenter: &str,
        cluster: &str,
        gateway: &str,
        nameservers: &[&str],
        domain: &str,
    ) -> ScopedSubnet {
        ScopedSubnet {
            datacenter: datacenter.to_string(),
            cluster: cluster.to_string(),
            subnet: SubnetShape {
                gateway: Some(gateway.to_string()),
                nameservers: nameservers.iter().map(|s| s.to_string()).collect(),
                domain: Some(domain.to_string()),
            },
        }
    }

    #[test]
    fn subnet_for_is_none_when_nothing_is_declared() {
        let m = sample_network_class("network-01");
        assert!(m.subnet_for("dc-east", "cluster-01").is_none());
    }

    #[test]
    fn subnet_for_uses_the_default_when_no_per_zone_subnet_entries_exist() {
        let m = NetworkClassMapping {
            subnet: Some(SubnetShape {
                gateway: Some("10.0.0.1".to_string()),
                nameservers: vec!["10.0.0.53".to_string()],
                domain: Some("example.internal".to_string()),
            }),
            ..sample_network_class("network-01")
        };
        let got = m.subnet_for("dc-east", "cluster-01").unwrap();
        assert_eq!(got.gateway.as_deref(), Some("10.0.0.1"));
        assert_eq!(got.domain.as_deref(), Some("example.internal"));
    }

    #[test]
    fn subnet_for_prefers_an_exact_per_zone_subnet_match_over_the_default() {
        let m = NetworkClassMapping {
            subnet: Some(SubnetShape {
                gateway: Some("10.0.0.1".to_string()),
                nameservers: vec![],
                domain: None,
            }),
            per_zone_subnet: vec![scoped_subnet(
                "dc-east",
                "cluster-02",
                "10.0.2.1",
                &["10.0.2.53"],
                "cluster-02.internal",
            )],
            ..sample_network_class("network-01")
        };
        let got = m.subnet_for("dc-east", "cluster-02").unwrap();
        assert_eq!(got.gateway.as_deref(), Some("10.0.2.1"));
        assert_eq!(got.domain.as_deref(), Some("cluster-02.internal"));

        // A zone NOT covered by per_zone_subnet still falls back to the
        // default — the same "one class, many clusters" case ADR-0030's
        // target_for exists for.
        let fallback = m.subnet_for("dc-east", "cluster-01").unwrap();
        assert_eq!(fallback.gateway.as_deref(), Some("10.0.0.1"));
    }

    #[test]
    fn subnet_shape_omits_empty_fields() {
        let json = serde_json::to_value(SubnetShape::default()).unwrap();
        assert_eq!(json, serde_json::json!({}));
    }

    #[test]
    fn per_zone_subnet_round_trips_and_uses_camel_case_keys() {
        let m = NetworkClassMapping {
            per_zone_subnet: vec![scoped_subnet(
                "dc-east",
                "cluster-01",
                "10.0.1.1",
                &["10.0.1.53", "10.0.1.54"],
                "cluster-01.internal",
            )],
            ..sample_network_class("network-01")
        };
        let json = serde_json::to_value(&m).unwrap();
        assert!(!json.as_object().unwrap().contains_key("subnet"));
        let pzs = &json["perZoneSubnet"][0];
        assert_eq!(pzs["datacenter"], "dc-east");
        assert_eq!(pzs["cluster"], "cluster-01");
        assert_eq!(pzs["subnet"]["gateway"], "10.0.1.1");
        assert_eq!(pzs["subnet"]["domain"], "cluster-01.internal");
        let back: NetworkClassMapping = serde_json::from_value(json).unwrap();
        assert_eq!(back, m);
    }

    // ----------------------------------------------------------------------
    // CRD generation (`Provider::crd()`)
    // ----------------------------------------------------------------------

    #[test]
    fn provider_crd_metadata_matches_kube_attributes() {
        let crd = Provider::crd();
        assert_eq!(crd.spec.group, "banlieue.io");
        assert_eq!(crd.spec.names.kind, "Provider");
        assert_eq!(crd.spec.names.plural, "providers");
        assert_eq!(
            crd.spec.scope, "Namespaced",
            "Provider must be namespace-scoped"
        );
        assert!(
            crd.spec
                .versions
                .iter()
                .any(|v| v.name == "v1alpha1" && v.served && v.storage)
        );
    }

    #[test]
    fn failure_domain_name_overrides_rejects_duplicate_zone_at_admission() {
        // ADR-0023: an admin can't declare two overrides for the same
        // (datacenter, cluster) pair — the API server enforces list-map-key
        // uniqueness at admission, the same mechanism VMImageSpec.sources[]
        // uses for providerClass.
        let crd = Provider::crd();
        let json = serde_json::to_value(&crd).unwrap();
        let overrides_schema = &json["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]
            ["spec"]["properties"]["failureDomainNameOverrides"];
        assert_eq!(overrides_schema["x-kubernetes-list-type"], "map");
        assert_eq!(
            overrides_schema["x-kubernetes-list-map-keys"][0],
            "datacenter"
        );
        assert_eq!(overrides_schema["x-kubernetes-list-map-keys"][1], "cluster");
        // ADR-0178 Decision 1: a cloud zone is a key too.
        assert_eq!(overrides_schema["x-kubernetes-list-map-keys"][2], "zone");
    }

    #[test]
    fn failure_domain_name_override_keys_default_to_empty_in_the_schema() {
        // A list-map key must be required or defaulted; a cloud entry omits
        // datacenter and cluster, a vSphere entry omits zone (ADR-0178).
        let crd = Provider::crd();
        let json = serde_json::to_value(&crd).unwrap();
        let item = &json["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
            ["properties"]["failureDomainNameOverrides"]["items"];
        for key in ["datacenter", "cluster", "zone"] {
            assert_eq!(item["properties"][key]["default"], "", "{key}: {item}");
        }
        let required: Vec<&str> = item["required"]
            .as_array()
            .map(|r| r.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        assert_eq!(required, vec!["name"]);
    }

    #[test]
    fn failure_domain_name_override_for_a_zone_round_trips_without_vsphere_keys() {
        let o: FailureDomainNameOverride =
            serde_json::from_value(serde_json::json!({"zone": "1", "name": "east-a"})).unwrap();
        assert_eq!(o.zone, "1");
        assert!(o.datacenter.is_empty() && o.cluster.is_empty());
        let json = serde_json::to_value(&o).unwrap();
        assert_eq!(json, serde_json::json!({"zone": "1", "name": "east-a"}));
    }

    #[test]
    fn failure_domain_name_override_matches_zone_only_for_a_cloud_entry() {
        let cloud = FailureDomainNameOverride {
            zone: "1".to_string(),
            name: "east-a".to_string(),
            ..FailureDomainNameOverride::default()
        };
        assert!(cloud.matches_zone("1"));
        assert!(!cloud.matches_zone("2"));
        // A vSphere entry never names a cloud zone, even with `zone` set.
        let vsphere = FailureDomainNameOverride {
            datacenter: "dc".to_string(),
            cluster: "c".to_string(),
            zone: "1".to_string(),
            name: "x".to_string(),
        };
        assert!(!vsphere.matches_zone("1"));
        // An empty zone matches nothing.
        let empty = FailureDomainNameOverride::default();
        assert!(!empty.matches_zone(""));
    }

    // ----------------------------------------------------------------------
    // FailureDomainNameOverride (ADR-0023)
    // ----------------------------------------------------------------------

    #[test]
    fn failure_domain_name_override_round_trip() {
        let o = FailureDomainNameOverride {
            datacenter: "dc-example".to_string(),
            cluster: "compute-cluster-nonreplicated-01".to_string(),
            name: "cluster-01".to_string(),
            ..FailureDomainNameOverride::default()
        };
        let json = serde_json::to_value(&o).unwrap();
        assert_eq!(json["datacenter"], "dc-example");
        assert_eq!(json["cluster"], "compute-cluster-nonreplicated-01");
        assert_eq!(json["name"], "cluster-01");
        let back: FailureDomainNameOverride = serde_json::from_value(json).unwrap();
        assert_eq!(back, o);
    }

    #[test]
    fn provider_spec_omits_failure_domain_name_overrides_when_empty() {
        let s = ProviderSpec {
            provider_class_ref: LocalObjectReference {
                name: "vsphere".to_string(),
            },
            connection: ProviderConnection {
                endpoint: "https://vc.example.com/sdk".to_string(),
                credentials_ref: Some(LocalObjectReference {
                    name: "vc-creds".to_string(),
                }),
                insecure_skip_tls_verify: false,
                ca_bundle: None,
                azure: None,
                ec2: None,
                lambda_microvms: None,
            },
            capabilities: ProviderCapabilities::default(),
            paused: false,
            use_content_library: false,
            failure_domain_name_overrides: Vec::new(),
            attestation: None,
            scheduling: None,
            namespace_selector: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        assert!(
            !json
                .as_object()
                .unwrap()
                .contains_key("failureDomainNameOverrides"),
            "empty overrides must be skipped"
        );
    }

    #[test]
    fn provider_spec_with_failure_domain_name_overrides_round_trip() {
        let s = ProviderSpec {
            provider_class_ref: LocalObjectReference {
                name: "vsphere".to_string(),
            },
            connection: ProviderConnection {
                endpoint: "https://vc.example.com/sdk".to_string(),
                credentials_ref: Some(LocalObjectReference {
                    name: "vc-creds".to_string(),
                }),
                insecure_skip_tls_verify: false,
                ca_bundle: None,
                azure: None,
                ec2: None,
                lambda_microvms: None,
            },
            capabilities: ProviderCapabilities::default(),
            paused: false,
            use_content_library: false,
            failure_domain_name_overrides: vec![FailureDomainNameOverride {
                datacenter: "dc-example".to_string(),
                cluster: "cluster-example".to_string(),
                name: "cluster-01".to_string(),
                zone: String::new(),
            }],
            attestation: None,
            scheduling: None,
            namespace_selector: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["failureDomainNameOverrides"][0]["name"], "cluster-01");
        let back: ProviderSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    // ----------------------------------------------------------------------
    // spec.attestation — EK trust anchors (ADR-0049 Decision 10)
    // ----------------------------------------------------------------------

    fn minimal_spec() -> ProviderSpec {
        ProviderSpec {
            provider_class_ref: LocalObjectReference {
                name: "libvirt".to_string(),
            },
            connection: ProviderConnection {
                endpoint: "qemu://kvm-host.example.com/system".to_string(),
                credentials_ref: Some(LocalObjectReference {
                    name: "libvirt-creds".to_string(),
                }),
                insecure_skip_tls_verify: false,
                ca_bundle: None,
                azure: None,
                ec2: None,
                lambda_microvms: None,
            },
            capabilities: ProviderCapabilities::default(),
            paused: false,
            use_content_library: false,
            failure_domain_name_overrides: Vec::new(),
            attestation: None,
            scheduling: None,
            namespace_selector: None,
        }
    }

    #[test]
    fn provider_spec_omits_attestation_when_absent() {
        let json = serde_json::to_value(minimal_spec()).unwrap();
        assert!(
            !json.as_object().unwrap().contains_key("attestation"),
            "absent attestation must be skipped, not serialized as null"
        );
    }

    #[test]
    fn attestation_ek_trust_bundle_round_trips_and_uses_camel_case_keys() {
        let s = ProviderSpec {
            attestation: Some(ProviderAttestation {
                ek_trust_bundle: Some(CABundleSource {
                    config_map_ref: Some(KeySelector {
                        name: "swtpm-issuers".to_string(),
                        key: Some("ek-ca.crt".to_string()),
                    }),
                    ..Default::default()
                }),
                host_ca: None,
            }),
            ..minimal_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["attestation"]["ekTrustBundle"]["configMapRef"]["name"], "swtpm-issuers",
            "field must serialize as attestation.ekTrustBundle (camelCase)"
        );
        let back: ProviderSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn attestation_ek_trust_bundle_accepts_inline_pem() {
        let yaml = r#"
attestation:
  ekTrustBundle:
    inline: |
      -----BEGIN CERTIFICATE-----
      MIIB...
      -----END CERTIFICATE-----
"#;
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Partial {
            attestation: ProviderAttestation,
        }
        let p: Partial = serde_saphyr::from_str(yaml).unwrap();
        let bundle = p.attestation.ek_trust_bundle.as_ref().unwrap();
        assert!(bundle.inline.is_some());
        assert!(bundle.validate().is_ok());
    }

    #[test]
    fn attestation_ek_trust_bundle_reuses_the_exactly_one_source_invariant() {
        let a = ProviderAttestation {
            ek_trust_bundle: Some(CABundleSource {
                inline: Some("pem".to_string()),
                config_map_ref: Some(KeySelector {
                    name: "also-set".to_string(),
                    key: None,
                }),
                ..Default::default()
            }),
            host_ca: None,
        };
        assert!(
            a.ek_trust_bundle.as_ref().unwrap().validate().is_err(),
            "two sources must fail the CABundleSource invariant"
        );
    }

    #[test]
    fn provider_crd_schema_declares_attestation_ek_trust_bundle() {
        let crd = Provider::crd();
        let json = serde_json::to_value(&crd).unwrap();
        let spec_props = &json["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
            ["properties"];
        let bundle = &spec_props["attestation"]["properties"]["ekTrustBundle"];
        assert!(
            bundle.is_object(),
            "CRD schema must declare spec.attestation.ekTrustBundle"
        );
        for source in ["inline", "configMapRef", "secretRef"] {
            assert!(
                bundle["properties"][source].is_object(),
                "ekTrustBundle must carry the CABundleSource shape ({source})"
            );
        }
    }

    // ----------------------------------------------------------------------
    // status.workload — owned exclusively by banlieue-operator (ADR-0012)
    // ----------------------------------------------------------------------

    #[test]
    fn status_workload_defaults_to_absent() {
        assert!(ProviderStatus::default().workload.is_none());
    }

    #[test]
    fn status_workload_serializes_as_camel_case() {
        let status = ProviderStatus {
            workload: Some(ProviderWorkloadStatus {
                mode: WorkloadMode::Managed,
                deployment_name: Some("banlieue-provider-vsphere-prod-vc".to_string()),
                namespace: "banlieue-system".to_string(),
                ready_replicas: Some(1),
                observed_generation: Some(4),
                ..Default::default()
            }),
            ..Default::default()
        };
        let json = serde_json::to_value(&status).unwrap();
        let workload = &json["workload"];
        assert_eq!(
            workload["deploymentName"],
            "banlieue-provider-vsphere-prod-vc"
        );
        assert_eq!(workload["readyReplicas"], 1);
        assert_eq!(workload["observedGeneration"], 4);
        assert!(workload.get("deployment_name").is_none());
    }

    /// The operator writes `status.workload` while the provider's own field
    /// manager writes `status.conditions`. Serializing a workload-only status
    /// must not emit an empty `conditions`, or server-side apply would have the
    /// operator claim ownership of a list it does not manage.
    #[test]
    fn status_with_only_workload_does_not_emit_conditions() {
        let status = ProviderStatus {
            workload: Some(ProviderWorkloadStatus {
                mode: WorkloadMode::Managed,
                deployment_name: Some("banlieue-provider-vsphere-prod-vc".to_string()),
                namespace: "banlieue-system".to_string(),
                ready_replicas: Some(0),
                observed_generation: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let json = serde_json::to_value(&status).unwrap();
        assert!(json.get("conditions").is_none());
        assert!(json.get("failureDomains").is_none());
        assert!(json["workload"].get("observedGeneration").is_none());
    }

    #[test]
    fn status_workload_round_trips_through_json() {
        let workload = ProviderWorkloadStatus {
            mode: WorkloadMode::Managed,
            deployment_name: Some("banlieue-provider-libvirt-lab".to_string()),
            service_account_name: Some("banlieue-provider-libvirt-lab".to_string()),
            namespace: "tenant-a".to_string(),
            ready_replicas: Some(2),
            observed_generation: Some(9),
            heartbeat: Some(Heartbeat::Alive),
            last_heartbeat_time: Some(parse_time("2026-10-15T08:00:00Z")),
        };
        let round_tripped: ProviderWorkloadStatus =
            serde_json::from_str(&serde_json::to_string(&workload).unwrap()).unwrap();
        assert_eq!(round_tripped, workload);
    }

    // Parse an RFC3339 timestamp into the meta/v1 `Time` newtype. Goes through
    // serde so we don't need a direct dependency on `jiff` (k8s-openapi 0.27
    // switched its internal time representation from chrono to jiff).
    fn parse_time(rfc3339: &str) -> Time {
        let quoted = format!("\"{rfc3339}\"");
        serde_json::from_str(&quoted).unwrap()
    }

    // ----------------------------------------------------------------------
    // status.workload.heartbeat: provider liveness from its Lease (ADR-0102)
    // ----------------------------------------------------------------------

    #[test]
    fn heartbeat_serializes_with_its_last_renewal() {
        let workload = ProviderWorkloadStatus {
            mode: WorkloadMode::External,
            namespace: "banlieue-system".to_string(),
            heartbeat: Some(Heartbeat::Stale),
            last_heartbeat_time: Some(parse_time("2026-10-13T12:57:53Z")),
            ..Default::default()
        };
        let v = serde_json::to_value(&workload).unwrap();
        assert_eq!(v["heartbeat"], "Stale");
        assert_eq!(v["lastHeartbeatTime"], "2026-10-13T12:57:53Z");
    }

    /// A workload status written before ADR-0102 has no heartbeat, and must
    /// read as "not evaluated", never as any of the three states.
    #[test]
    fn a_workload_status_from_before_the_heartbeat_has_none() {
        let old: ProviderWorkloadStatus =
            serde_json::from_str(r#"{"namespace":"banlieue-system","mode":"External"}"#).unwrap();
        assert!(old.heartbeat.is_none());
        assert!(old.last_heartbeat_time.is_none());
        let v = serde_json::to_value(&old).unwrap();
        assert!(v.get("heartbeat").is_none(), "{v}");
    }

    #[test]
    fn every_heartbeat_state_has_a_stable_wire_name() {
        for (state, wire) in [
            (Heartbeat::Alive, "Alive"),
            (Heartbeat::Stale, "Stale"),
            (Heartbeat::Absent, "Absent"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), wire);
        }
    }

    #[test]
    fn kubectl_get_providers_shows_the_heartbeat() {
        let crd = Provider::crd();
        let columns = crd.spec.versions[0]
            .additional_printer_columns
            .as_ref()
            .expect("printer columns");
        let heartbeat = columns
            .iter()
            .find(|c| c.name == "Heartbeat")
            .expect("a Heartbeat column");
        assert_eq!(heartbeat.json_path, ".status.workload.heartbeat");
    }

    // ------------------------------------------------ capacity (ADR-0107)

    /// A provider that publishes no capacity writes nothing, so a backend
    /// that does not know its capacity is unchanged on the wire.
    #[test]
    fn attributes_without_capacity_omit_it() {
        let v = serde_json::to_value(FailureDomainAttributes::default()).unwrap();
        assert!(v.get("capacity").is_none(), "{v}");
    }

    #[test]
    fn capacity_round_trips_with_camel_case_fields() {
        let c = FailureDomainCapacity {
            cpus: Some(96),
            memory_mi_b: Some(204_800),
            memory_overhead_mi_b_per_vm: Some(512),
            ..FailureDomainCapacity::default()
        };
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"cpus": 96, "memoryMiB": 204_800, "memoryOverheadMiBPerVM": 512})
        );
        assert_eq!(
            serde_json::from_value::<FailureDomainCapacity>(v).unwrap(),
            c
        );
    }

    /// Every figure is optional: a backend fills in what it knows.
    #[test]
    fn a_partial_capacity_is_valid() {
        let c: FailureDomainCapacity =
            serde_json::from_value(serde_json::json!({"memoryMiB": 1024})).unwrap();
        assert_eq!(c.cpus, None);
        assert_eq!(c.memory_mi_b, Some(1024));
        assert_eq!(c.memory_overhead_mi_b_per_vm, None);
    }

    /// No `scheduling` block means the documented default ratio.
    #[test]
    fn the_cpu_overcommit_ratio_defaults_when_unset() {
        assert_eq!(
            ProviderScheduling::default().cpu_overcommit_ratio(),
            DEFAULT_CPU_OVERCOMMIT_RATIO
        );
        let explicit = ProviderScheduling {
            cpu_overcommit_ratio: Some(1),
            ..ProviderScheduling::default()
        };
        assert_eq!(explicit.cpu_overcommit_ratio(), 1);
        assert_eq!(DEFAULT_CPU_OVERCOMMIT_RATIO, 4);
    }

    // ------------------------------------- measured capacity (ADR-0128)

    #[test]
    fn measured_capacity_round_trips_with_camel_case_fields() {
        let c = FailureDomainCapacity {
            cpus: Some(32),
            memory_mi_b: Some(61_440),
            memory_overhead_mi_b_per_vm: Some(512),
            memory_available_mi_b: Some(40_960),
            storage: vec![StorageCapacity {
                storage_class: "fast".into(),
                total_gi_b: Some(718),
                free_gi_b: Some(512),
                shared: true,
            }],
            devices: Vec::new(),
            mac_hosts: None,
        };
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "cpus": 32,
                "memoryMiB": 61_440,
                "memoryOverheadMiBPerVM": 512,
                "memoryAvailableMiB": 40_960,
                "storage": [{
                    "storageClass": "fast",
                    "totalGiB": 718,
                    "freeGiB": 512,
                    "shared": true
                }]
            })
        );
        assert_eq!(
            serde_json::from_value::<FailureDomainCapacity>(v).unwrap(),
            c
        );
    }

    /// A provider that measures nothing new writes nothing new: ADR-0107's
    /// wire form is unchanged, and a store that is not shared says nothing.
    #[test]
    fn unmeasured_figures_and_unshared_storage_are_omitted() {
        let c = FailureDomainCapacity {
            memory_mi_b: Some(1024),
            storage: vec![StorageCapacity {
                storage_class: "local".into(),
                free_gi_b: Some(10),
                ..StorageCapacity::default()
            }],
            ..FailureDomainCapacity::default()
        };
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "memoryMiB": 1024,
                "storage": [{"storageClass": "local", "freeGiB": 10}]
            })
        );
        let empty = serde_json::to_value(FailureDomainCapacity::default()).unwrap();
        assert_eq!(empty, serde_json::json!({}));
    }

    #[test]
    fn storage_capacity_looks_up_a_class() {
        let c = FailureDomainCapacity {
            storage: vec![
                StorageCapacity {
                    storage_class: "a".into(),
                    free_gi_b: Some(1),
                    ..StorageCapacity::default()
                },
                StorageCapacity {
                    storage_class: "b".into(),
                    free_gi_b: Some(2),
                    ..StorageCapacity::default()
                },
            ],
            ..FailureDomainCapacity::default()
        };
        assert_eq!(c.storage_for("b").and_then(|s| s.free_gi_b), Some(2));
        assert!(c.storage_for("c").is_none());
    }

    #[test]
    fn the_storage_reserve_defaults_when_unset() {
        assert_eq!(
            ProviderScheduling::default().storage_reserve_percent(),
            DEFAULT_STORAGE_RESERVE_PERCENT
        );
        let explicit = ProviderScheduling {
            storage_reserve_percent: Some(0),
            ..ProviderScheduling::default()
        };
        assert_eq!(explicit.storage_reserve_percent(), 0);
        assert_eq!(DEFAULT_STORAGE_RESERVE_PERCENT, 10);
    }

    #[test]
    fn the_crd_bounds_the_storage_reserve() {
        let crd = serde_json::to_value(Provider::crd()).unwrap();
        let reserve = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
            ["properties"]["scheduling"]["properties"]["storageReservePercent"];
        assert_eq!(reserve["minimum"].as_f64(), Some(0.0), "{reserve}");
        assert_eq!(
            reserve["maximum"].as_f64(),
            Some(f64::from(MAX_STORAGE_RESERVE_PERCENT)),
            "{reserve}"
        );
        assert_eq!(MAX_STORAGE_RESERVE_PERCENT, 50);
    }

    /// The API server enforces the ratio's range, so a typo cannot disable
    /// the check (0) or make it meaningless (a huge value).
    #[test]
    fn the_crd_bounds_the_cpu_overcommit_ratio() {
        let crd = serde_json::to_value(Provider::crd()).unwrap();
        let ratio = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
            ["properties"]["scheduling"]["properties"]["cpuOvercommitRatio"];
        assert_eq!(
            ratio["minimum"].as_f64(),
            Some(f64::from(MIN_CPU_OVERCOMMIT_RATIO)),
            "{ratio}"
        );
        assert_eq!(
            ratio["maximum"].as_f64(),
            Some(f64::from(MAX_CPU_OVERCOMMIT_RATIO)),
            "{ratio}"
        );
    }

    // ----------------------------------------------------------------------
    // spec.namespaceSelector — the namespaces a Provider serves (ADR-0133)
    // ----------------------------------------------------------------------

    /// Absent means "my own namespace only": a Provider written before
    /// ADR-0133 must not start serving anyone else.
    #[test]
    fn provider_spec_omits_namespace_selector_when_absent() {
        let json = serde_json::to_value(minimal_spec()).unwrap();
        assert!(!json.as_object().unwrap().contains_key("namespaceSelector"));
    }

    #[test]
    fn provider_spec_namespace_selector_round_trips() {
        let mut s = minimal_spec();
        s.namespace_selector = Some(LabelSelector {
            match_labels: BTreeMap::from([("banlieue.io/tenant".to_string(), "true".to_string())]),
            ..Default::default()
        });
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["namespaceSelector"]["matchLabels"]["banlieue.io/tenant"],
            "true"
        );
        let back: ProviderSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back.namespace_selector, s.namespace_selector);
    }

    #[test]
    fn provider_crd_schema_declares_namespace_selector() {
        let crd = serde_json::to_value(Provider::crd()).unwrap();
        let props = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
            ["properties"];
        assert!(props.get("namespaceSelector").is_some());
    }

    // ----------------------------------------------------------------------
    // attestation.hostCa (ADR-0143 Decision 2)
    // ----------------------------------------------------------------------

    const BEGIN_CERT: &str = "-----BEGIN CERTIFICATE-----";
    const END_CERT: &str = "-----END CERTIFICATE-----";

    fn one_cert() -> String {
        format!("{BEGIN_CERT}\nMIIB\n{END_CERT}\n")
    }

    fn host_ca_inline(pem: String) -> ProviderAttestation {
        ProviderAttestation {
            ek_trust_bundle: None,
            host_ca: Some(CABundleSource {
                inline: Some(pem),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn attestation_host_ca_round_trips_and_uses_camel_case_keys() {
        let a = host_ca_inline(one_cert());
        let json = serde_json::to_value(&a).unwrap();
        assert!(json["hostCa"]["inline"].is_string(), "{json}");
        assert!(
            json.get("ekTrustBundle").is_none(),
            "absent ekTrustBundle must be skipped: {json}"
        );
        let back: ProviderAttestation = serde_json::from_value(json).unwrap();
        assert_eq!(back, a);
    }

    #[test]
    fn attestation_with_only_ek_trust_bundle_still_parses() {
        // Existing Providers carry ekTrustBundle alone.
        let json = serde_json::json!({ "ekTrustBundle": { "inline": one_cert() } });
        let a: ProviderAttestation = serde_json::from_value(json).unwrap();
        assert!(a.host_ca.is_none());
        assert!(a.validate().is_ok());
    }

    #[test]
    fn attestation_validate_accepts_one_inline_certificate() {
        assert_eq!(host_ca_inline(one_cert()).validate(), Ok(()));
    }

    #[test]
    fn attestation_validate_accepts_a_reference_without_reading_it() {
        let a = ProviderAttestation {
            ek_trust_bundle: None,
            host_ca: Some(CABundleSource {
                config_map_ref: Some(KeySelector {
                    name: "fc-host-ca".to_string(),
                    key: None,
                }),
                ..Default::default()
            }),
        };
        assert_eq!(a.validate(), Ok(()));
    }

    #[test]
    fn attestation_validate_rejects_no_source_and_two_sources_for_host_ca() {
        let none = ProviderAttestation {
            ek_trust_bundle: None,
            host_ca: Some(CABundleSource::default()),
        };
        assert!(none.validate().is_err());
        let two = ProviderAttestation {
            ek_trust_bundle: None,
            host_ca: Some(CABundleSource {
                inline: Some(one_cert()),
                secret_ref: Some(KeySelector {
                    name: "also".to_string(),
                    key: None,
                }),
                ..Default::default()
            }),
        };
        assert!(two.validate().is_err());
    }

    #[test]
    fn attestation_validate_rejects_two_inline_certificates() {
        let two = format!("{}{}", one_cert(), one_cert());
        let err = host_ca_inline(two).validate().unwrap_err();
        assert!(err.contains("exactly one certificate"), "{err}");
    }

    #[test]
    fn attestation_validate_rejects_inline_without_a_certificate() {
        let err = host_ca_inline("not a pem".to_string())
            .validate()
            .unwrap_err();
        assert!(err.contains("exactly one certificate"), "{err}");
    }

    #[test]
    fn attestation_validate_rejects_a_private_key_block_beside_the_certificate() {
        let key_kind = ["PRIVATE", "KEY"].join(" ");
        let pem = format!(
            "{}-----BEGIN {key_kind}-----\nAAAA\n-----END {key_kind}-----\n",
            one_cert()
        );
        let err = host_ca_inline(pem).validate().unwrap_err();
        assert!(err.contains("private key"), "{err}");
    }

    #[test]
    fn attestation_validate_rejects_other_private_key_flavours() {
        for kind in ["RSA PRIVATE KEY", "EC PRIVATE KEY", "ENCRYPTED PRIVATE KEY"] {
            let pem = format!("{}-----BEGIN {kind}-----\nAAAA\n", one_cert());
            assert!(host_ca_inline(pem).validate().is_err(), "{kind}");
        }
    }

    #[test]
    fn attestation_validate_rejects_an_empty_attestation() {
        let a = ProviderAttestation {
            ek_trust_bundle: None,
            host_ca: None,
        };
        assert!(a.validate().is_err());
    }

    #[test]
    fn attestation_validate_still_applies_the_one_source_rule_to_ek_trust_bundle() {
        let a = ProviderAttestation {
            ek_trust_bundle: Some(CABundleSource::default()),
            host_ca: None,
        };
        assert!(a.validate().is_err());
    }

    #[test]
    fn provider_crd_schema_declares_host_ca_and_no_longer_requires_ek_trust_bundle() {
        let json = serde_json::to_value(Provider::crd()).unwrap();
        let attestation = &json["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
            ["properties"]["attestation"];
        assert!(attestation["properties"]["hostCa"].is_object());
        let required = attestation["required"].as_array();
        assert!(
            required.is_none_or(|r| !r.iter().any(|v| v == "ekTrustBundle")),
            "a firecracker Provider has no EK trust bundle: {attestation}"
        );
    }

    // ---- ec2 (ADR-0174, ADR-0162 Decision 9) ---------------------------

    const EC2_ACCOUNT: &str = "111122223333";
    const EC2_ENDPOINT: &str = "https://ec2.ca-central-1.amazonaws.com";

    fn ec2_role(name: &str) -> String {
        format!("arn:aws:iam::{EC2_ACCOUNT}:role/{name}")
    }

    fn ec2_connection() -> Ec2Connection {
        Ec2Connection {
            region: "ca-central-1".to_string(),
            role_arn: Some(ec2_role("banlieue-provider")),
            ..Ec2Connection::default()
        }
    }

    fn ec2_publisher() -> Ec2Publisher {
        Ec2Publisher {
            role_arn: ec2_role("banlieue-publisher"),
            staging_bucket: "banlieue-image-staging".to_string(),
            vm_import_role_name: "vmimport".to_string(),
            kms_key_id: None,
            session_duration_seconds: None,
        }
    }

    fn ec2_refused(conn: &Ec2Connection, endpoint: &str, why: &str) {
        let err = conn.validate(endpoint).expect_err("refused");
        assert!(err.contains(why), "expected {why:?} in {err:?}");
    }

    // ---- ec2 authentication mode (ADR-0185 Decisions 1 and 2) ----------

    fn ec2_provider_connection(
        ec2: Ec2Connection,
        credentials: Option<&str>,
    ) -> ProviderConnection {
        ProviderConnection {
            endpoint: EC2_ENDPOINT.to_string(),
            credentials_ref: credentials.map(|name| LocalObjectReference {
                name: name.to_string(),
            }),
            insecure_skip_tls_verify: false,
            ca_bundle: None,
            azure: None,
            ec2: Some(ec2),
            lambda_microvms: None,
        }
    }

    fn static_key_ec2() -> Ec2Connection {
        Ec2Connection {
            role_arn: None,
            ..ec2_connection()
        }
    }

    #[test]
    fn ec2_role_arn_is_optional_in_serde_and_omitted_when_none() {
        let conn: Ec2Connection =
            serde_json::from_value(serde_json::json!({"region": "ca-central-1"})).unwrap();
        assert_eq!(conn.role_arn, None);
        let json = serde_json::to_value(&conn).unwrap();
        assert!(json.get("roleArn").is_none());
    }

    #[test]
    fn ec2_role_arn_alone_is_valid() {
        let c = ec2_provider_connection(ec2_connection(), None);
        assert_eq!(c.validate_ec2(), Ok(()));
        assert!(!c.ec2_uses_static_key());
    }

    #[test]
    fn ec2_credentials_ref_alone_is_valid_static_key_mode() {
        let c = ec2_provider_connection(static_key_ec2(), Some("aws-key"));
        assert_eq!(c.validate_ec2(), Ok(()));
        assert!(c.ec2_uses_static_key());
    }

    #[test]
    fn ec2_naming_both_role_arn_and_credentials_ref_is_assume_role_mode() {
        let c = ec2_provider_connection(ec2_connection(), Some("aws-key"));
        assert_eq!(c.validate_ec2(), Ok(()));
        assert!(!c.ec2_uses_static_key());
        assert!(c.ec2_assumes_role());
    }

    #[test]
    fn ec2_assumes_role_only_with_both() {
        assert!(!ec2_provider_connection(ec2_connection(), None).ec2_assumes_role());
        assert!(!ec2_provider_connection(static_key_ec2(), Some("k")).ec2_assumes_role());
        let mut c = ec2_provider_connection(ec2_connection(), Some("k"));
        c.ec2 = None;
        assert!(!c.ec2_assumes_role());
    }

    #[test]
    fn ec2_naming_neither_role_arn_nor_credentials_ref_is_refused() {
        let c = ec2_provider_connection(static_key_ec2(), None);
        let err = c.validate_ec2().expect_err("refused");
        assert!(err.contains("roleArn is required"), "{err}");
    }

    #[test]
    fn ec2_static_key_mode_refuses_sts_endpoint_and_publisher() {
        let mut ec2 = static_key_ec2();
        ec2.sts_endpoint = Some("https://sts.ca-central-1.amazonaws.com".to_string());
        let err = ec2_provider_connection(ec2, Some("aws-key"))
            .validate_ec2()
            .expect_err("refused");
        assert!(err.contains("stsEndpoint"), "{err}");

        let mut ec2 = static_key_ec2();
        ec2.publisher = Some(ec2_publisher());
        let err = ec2_provider_connection(ec2, Some("aws-key"))
            .validate_ec2()
            .expect_err("refused");
        assert!(err.contains("publisher"), "{err}");
    }

    // ---- AssumeRole mode: credentialsRef and roleArn (ADR-0185 Decision 2)

    fn assume_role_ec2() -> Ec2Connection {
        Ec2Connection {
            role_session_name: Some("ns.provider".to_string()),
            external_id: Some("org:ext-1".to_string()),
            session_duration_seconds: Some(3600),
            sts_endpoint: Some("https://sts.ca-central-1.amazonaws.com".to_string()),
            ..ec2_connection()
        }
    }

    fn assume_role_refused(ec2: Ec2Connection, why: &str) {
        let err = ec2_provider_connection(ec2, Some("aws-key"))
            .validate_ec2()
            .expect_err("refused");
        assert!(err.contains(why), "expected {why:?} in {err:?}");
    }

    #[test]
    fn ec2_assume_role_mode_accepts_every_option() {
        let c = ec2_provider_connection(assume_role_ec2(), Some("aws-key"));
        assert_eq!(c.validate_ec2(), Ok(()));
        assert!(c.ec2_assumes_role());
    }

    #[test]
    fn ec2_assume_role_mode_accepts_a_publisher() {
        let mut ec2 = assume_role_ec2();
        ec2.publisher = Some(ec2_publisher());
        let c = ec2_provider_connection(ec2, Some("aws-key"));
        assert_eq!(c.validate_ec2(), Ok(()));
    }

    #[test]
    fn ec2_assume_role_publisher_keeps_its_own_rules() {
        let mut ec2 = assume_role_ec2();
        let mut p = ec2_publisher();
        p.role_arn = ec2.role_arn.clone().expect("roleArn");
        ec2.publisher = Some(p);
        assume_role_refused(ec2, "separate");
    }

    #[test]
    fn ec2_publisher_session_duration_is_bounded() {
        let mut conn = ec2_connection();
        for ok in [900, 3600, 43_200] {
            let mut p = ec2_publisher();
            p.session_duration_seconds = Some(ok);
            conn.publisher = Some(p);
            assert_eq!(conn.validate(EC2_ENDPOINT), Ok(()), "{ok}");
        }
        for bad in [0, 899, 43_201] {
            let mut p = ec2_publisher();
            p.session_duration_seconds = Some(bad);
            conn.publisher = Some(p);
            ec2_refused(&conn, EC2_ENDPOINT, "publisher.sessionDurationSeconds");
        }
    }

    #[test]
    fn ec2_publisher_session_duration_defaults_to_an_hour() {
        let mut p = ec2_publisher();
        assert_eq!(p.session_duration(), std::time::Duration::from_secs(3600));
        p.session_duration_seconds = Some(7200);
        assert_eq!(p.session_duration(), std::time::Duration::from_secs(7200));
    }

    #[test]
    fn ec2_assume_role_mode_pins_the_sts_endpoint() {
        let mut ec2 = assume_role_ec2();
        ec2.sts_endpoint = Some("https://sts.bar.foo.io".to_string());
        assume_role_refused(ec2, "stsEndpoint");
    }

    fn with_option(base: Ec2Connection, field: &str) -> Ec2Connection {
        let mut ec2 = base;
        match field {
            "roleSessionName" => ec2.role_session_name = Some("ab".to_string()),
            "externalId" => ec2.external_id = Some("ab".to_string()),
            _ => ec2.session_duration_seconds = Some(900),
        }
        ec2
    }

    #[test]
    fn ec2_assume_role_options_without_assume_role_are_refused() {
        for field in ["roleSessionName", "externalId", "sessionDurationSeconds"] {
            // Static key, no roleArn: no STS call, so no option applies.
            assume_role_refused(with_option(static_key_ec2(), field), field);
            // Web identity: the options are AssumeRole's only.
            let err = ec2_provider_connection(with_option(ec2_connection(), field), None)
                .validate_ec2()
                .expect_err("refused");
            assert!(err.contains(field), "{err}");
        }
    }

    #[test]
    fn ec2_session_options_are_shape_checked() {
        for bad in ["a", "has space", &"a".repeat(65)] {
            let ec2 = Ec2Connection {
                role_session_name: Some(bad.to_string()),
                ..assume_role_ec2()
            };
            assume_role_refused(ec2, "roleSessionName");
        }
        for bad in ["a", "has space", &"a".repeat(1225)] {
            let ec2 = Ec2Connection {
                external_id: Some(bad.to_string()),
                ..assume_role_ec2()
            };
            assume_role_refused(ec2, "externalId");
        }
        for bad in [0, 899, 43_201] {
            let ec2 = Ec2Connection {
                session_duration_seconds: Some(bad),
                ..assume_role_ec2()
            };
            assume_role_refused(ec2, "sessionDurationSeconds");
        }
        for good in [900, 43_200] {
            let ec2 = Ec2Connection {
                session_duration_seconds: Some(good),
                ..assume_role_ec2()
            };
            assert_eq!(
                ec2_provider_connection(ec2, Some("aws-key")).validate_ec2(),
                Ok(())
            );
        }
    }

    #[test]
    fn ec2_session_options_round_trip_in_camel_case() {
        let conn: Ec2Connection = serde_json::from_value(serde_json::json!({
            "region": "ca-central-1",
            "roleSessionName": "ab",
            "externalId": "cd",
            "sessionDurationSeconds": 900
        }))
        .unwrap();
        assert_eq!(conn.session_duration_seconds, Some(900));
        let json = serde_json::to_value(&conn).unwrap();
        assert_eq!(json["roleSessionName"], "ab");
        assert_eq!(json["externalId"], "cd");
        let none = serde_json::to_value(static_key_ec2()).unwrap();
        for k in ["roleSessionName", "externalId", "sessionDurationSeconds"] {
            assert!(none.get(k).is_none(), "{k}");
        }
    }

    #[test]
    fn ec2_static_key_mode_keeps_the_endpoint_pins() {
        let mut c = ec2_provider_connection(static_key_ec2(), Some("aws-key"));
        c.endpoint = "https://evil.example.com".to_string();
        let err = c.validate_ec2().expect_err("refused");
        assert!(err.contains("endpoint"), "{err}");

        let mut ec2 = static_key_ec2();
        ec2.service_quotas_endpoint = Some("https://evil.example.com".to_string());
        let err = ec2_provider_connection(ec2, Some("aws-key"))
            .validate_ec2()
            .expect_err("refused");
        assert!(err.contains("serviceQuotasEndpoint"), "{err}");
    }

    #[test]
    fn ec2_validate_ec2_needs_the_ec2_block() {
        let mut c = ec2_provider_connection(ec2_connection(), None);
        c.ec2 = None;
        let err = c.validate_ec2().expect_err("refused");
        assert!(err.contains("connection.ec2"), "{err}");
        assert!(!c.ec2_uses_static_key());
    }

    #[test]
    fn ec2_validate_checks_a_present_role_arn_but_tolerates_none() {
        assert_eq!(static_key_ec2().validate(EC2_ENDPOINT), Ok(()));
    }

    #[test]
    fn ec2_publisher_without_role_arn_is_refused_by_validate() {
        let mut ec2 = static_key_ec2();
        ec2.publisher = Some(ec2_publisher());
        let err = ec2.validate(EC2_ENDPOINT).expect_err("refused");
        assert!(err.contains("publisher"), "{err}");
    }

    #[test]
    fn ec2_connection_round_trips_in_camel_case_and_omits_unset_fields() {
        let conn = ec2_connection();
        let json = serde_json::to_value(&conn).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "region": "ca-central-1",
                "roleArn": ec2_role("banlieue-provider"),
            })
        );
        let back: Ec2Connection = serde_json::from_value(json).unwrap();
        assert_eq!(back, conn);
    }

    #[test]
    fn ec2_connection_carries_every_optional_setting() {
        let json = serde_json::json!({
            "region": "ca-central-1",
            "roleArn": ec2_role("banlieue-provider"),
            "stsEndpoint": "https://sts.ca-central-1.amazonaws.com",
            "kmsKeyId": "alias/banlieue-ebs",
            "tags": { "cost-centre": "1234" },
            "publisher": {
                "roleArn": ec2_role("banlieue-publisher"),
                "stagingBucket": "banlieue-image-staging",
                "vmImportRoleName": "vmimport",
                "kmsKeyId": "alias/banlieue-snapshots",
            },
        });
        let conn: Ec2Connection = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            conn.publisher.as_ref().unwrap().vm_import_role_name,
            "vmimport"
        );
        assert_eq!(serde_json::to_value(&conn).unwrap(), json);
        assert_eq!(conn.validate(EC2_ENDPOINT), Ok(()));
    }

    #[test]
    fn provider_connection_carries_the_ec2_block() {
        let c = ProviderConnection {
            endpoint: EC2_ENDPOINT.to_string(),
            credentials_ref: None,
            insecure_skip_tls_verify: false,
            ca_bundle: None,
            azure: None,
            ec2: Some(ec2_connection()),
            lambda_microvms: None,
        };
        let json = serde_json::to_value(&c).unwrap();
        assert_eq!(json["ec2"]["region"], "ca-central-1");
        assert!(json.get("credentialsRef").is_none());
        let back: ProviderConnection = serde_json::from_value(json).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn a_minimal_ec2_connection_is_valid() {
        assert_eq!(ec2_connection().validate(EC2_ENDPOINT), Ok(()));
        assert_eq!(
            ec2_connection().validate(&format!("{EC2_ENDPOINT}/")),
            Ok(())
        );
    }

    #[test]
    fn ec2_region_must_have_the_aws_shape() {
        let mut conn = ec2_connection();
        conn.region = "Canada Central".to_string();
        ec2_refused(&conn, EC2_ENDPOINT, "region");
    }

    #[test]
    fn ec2_role_arn_must_be_an_iam_role_in_the_regions_partition() {
        let mut conn = ec2_connection();
        conn.role_arn = Some(format!("arn:aws:iam::{EC2_ACCOUNT}:user/banlieue"));
        ec2_refused(&conn, EC2_ENDPOINT, "roleArn");

        let mut conn = ec2_connection();
        conn.role_arn = Some(format!("arn:aws-cn:iam::{EC2_ACCOUNT}:role/r"));
        ec2_refused(&conn, EC2_ENDPOINT, "partition");

        let mut conn = ec2_connection();
        conn.region = "cn-north-1".to_string();
        conn.role_arn = Some(format!("arn:aws-cn:iam::{EC2_ACCOUNT}:role/r"));
        assert_eq!(
            conn.validate("https://ec2.cn-north-1.amazonaws.com.cn"),
            Ok(())
        );
    }

    /// The EC2 endpoint receives every signed request and its session token:
    /// the region's own EC2 name or a VPC endpoint of it, nothing else.
    #[test]
    fn ec2_endpoint_must_be_the_regions_ec2_endpoint() {
        let conn = ec2_connection();
        for bad in [
            "https://ec2.us-east-1.amazonaws.com",
            "http://ec2.ca-central-1.amazonaws.com",
            "https://ec2.ca-central-1.amazonaws.com.example.com",
            "https://ec2.bar.foo.io",
            "",
        ] {
            ec2_refused(&conn, bad, "endpoint");
        }
        assert_eq!(
            conn.validate(
                "https://vpce-0123456789abcdef0-abcd1234.ec2.ca-central-1.vpce.amazonaws.com"
            ),
            Ok(())
        );
    }

    /// The STS endpoint receives the projected ServiceAccount token, the
    /// `authorityHost` of AWS: the region's STS or a VPC endpoint of it.
    #[test]
    fn ec2_sts_endpoint_must_be_the_regions_sts_endpoint() {
        let mut conn = ec2_connection();
        conn.sts_endpoint = Some(
            "https://vpce-0123456789abcdef0-abcd1234.sts.ca-central-1.vpce.amazonaws.com"
                .to_string(),
        );
        assert_eq!(conn.validate(EC2_ENDPOINT), Ok(()));
        for bad in [
            "https://sts.amazonaws.com",
            "https://sts.us-east-1.amazonaws.com",
            "https://sts.bar.foo.io",
            "https://ec2.ca-central-1.amazonaws.com",
        ] {
            conn.sts_endpoint = Some(bad.to_string());
            ec2_refused(&conn, EC2_ENDPOINT, "stsEndpoint");
        }
        assert_eq!(
            ec2_connection().sts_endpoint_or_default(),
            "https://sts.ca-central-1.amazonaws.com"
        );
    }

    /// The Service Quotas endpoint receives the STS session token: the
    /// region's Service Quotas or a VPC endpoint of it.
    #[test]
    fn ec2_service_quotas_endpoint_must_be_the_regions() {
        let mut conn = ec2_connection();
        for good in [
            "https://servicequotas.ca-central-1.amazonaws.com",
            "https://servicequotas.ca-central-1.amazonaws.com/",
            "https://vpce-0123456789abcdef0-abcd1234.servicequotas.ca-central-1.vpce.amazonaws.com",
        ] {
            conn.service_quotas_endpoint = Some(good.to_string());
            assert_eq!(conn.validate(EC2_ENDPOINT), Ok(()), "{good}");
        }
        for bad in [
            "https://servicequotas.us-east-1.amazonaws.com",
            "https://servicequotas.bar.foo.io",
            "http://servicequotas.ca-central-1.amazonaws.com",
            "https://sts.ca-central-1.amazonaws.com",
            "https://vpce-0123456789abcdef0-abcd1234.sts.ca-central-1.vpce.amazonaws.com",
        ] {
            conn.service_quotas_endpoint = Some(bad.to_string());
            ec2_refused(&conn, EC2_ENDPOINT, "serviceQuotasEndpoint");
        }
        assert_eq!(
            ec2_connection().service_quotas_endpoint_or_default(),
            "https://servicequotas.ca-central-1.amazonaws.com"
        );
        let china = Ec2Connection {
            region: "cn-north-1".to_string(),
            ..ec2_connection()
        };
        assert_eq!(
            china.service_quotas_endpoint_or_default(),
            "https://servicequotas.cn-north-1.amazonaws.com.cn"
        );
    }

    #[test]
    fn ec2_kms_key_must_name_a_key() {
        let mut conn = ec2_connection();
        conn.kms_key_id = Some(format!(
            "arn:aws:kms:ca-central-1:{EC2_ACCOUNT}:key/1234abcd-12ab-34cd-56ef-1234567890ab"
        ));
        assert_eq!(conn.validate(EC2_ENDPOINT), Ok(()));
        conn.kms_key_id = Some("my key".to_string());
        ec2_refused(&conn, EC2_ENDPOINT, "kmsKeyId");
    }

    #[test]
    fn ec2_tags_follow_the_extra_tag_rules() {
        let mut conn = ec2_connection();
        conn.tags
            .insert("cost-centre".to_string(), "1234".to_string());
        assert_eq!(conn.validate(EC2_ENDPOINT), Ok(()));
        conn.tags
            .insert("Banlieue-Owner-Uid".to_string(), "x".to_string());
        // The refusal names the keys banlieue sets (ADR-0186 Decision 1).
        ec2_refused(&conn, EC2_ENDPOINT, "banlieue-owner-uid");
    }

    /// ADR-0186 Decision 1: a `banlieue-` key banlieue does not set is
    /// configurable, for an account whose policy keys on its own tag.
    #[test]
    fn ec2_tags_may_use_a_banlieue_key_banlieue_does_not_set() {
        let mut conn = ec2_connection();
        conn.tags
            .insert("banlieue-purpose".to_string(), "banlieue".to_string());
        assert_eq!(conn.validate(EC2_ENDPOINT), Ok(()));
        // The same holds in static key mode.
        let mut keyed = static_key_ec2();
        keyed
            .tags
            .insert("banlieue-purpose".to_string(), "banlieue".to_string());
        assert_eq!(keyed.validate(EC2_ENDPOINT), Ok(()));
    }

    /// ADR-0186 Decision 2: `tagSourceDigest` is off unless set, and an unset
    /// field is not serialized, so existing Providers are unchanged.
    #[test]
    fn ec2_tag_source_digest_defaults_to_false_and_is_omitted() {
        let conn = ec2_connection();
        assert!(!conn.tag_source_digest);
        let json = serde_json::to_value(&conn).unwrap();
        assert!(json.get("tagSourceDigest").is_none(), "{json}");
        let parsed: Ec2Connection = serde_json::from_value(serde_json::json!({
            "region": "ca-central-1",
            "roleArn": ec2_role("banlieue-provider"),
        }))
        .unwrap();
        assert!(!parsed.tag_source_digest);
    }

    #[test]
    fn ec2_tag_source_digest_round_trips_in_camel_case_and_validates() {
        let json = serde_json::json!({
            "region": "ca-central-1",
            "roleArn": ec2_role("banlieue-provider"),
            "tagSourceDigest": true,
        });
        let conn: Ec2Connection = serde_json::from_value(json.clone()).unwrap();
        assert!(conn.tag_source_digest);
        assert_eq!(serde_json::to_value(&conn).unwrap(), json);
        assert_eq!(conn.validate(EC2_ENDPOINT), Ok(()));
    }

    /// The CRD says it is a boolean that defaults to false.
    #[test]
    fn ec2_tag_source_digest_is_a_boolean_in_the_schema() {
        let ec2 = connection_schema();
        let field = &ec2["properties"]["tagSourceDigest"];
        assert_eq!(field["type"], "boolean", "{field}");
    }

    #[test]
    fn ec2_publisher_fields_are_checked() {
        let mut conn = ec2_connection();
        conn.publisher = Some(ec2_publisher());
        assert_eq!(conn.validate(EC2_ENDPOINT), Ok(()));

        let mut p = ec2_publisher();
        p.role_arn = "banlieue-ec2-publisher".to_string();
        conn.publisher = Some(p);
        ec2_refused(&conn, EC2_ENDPOINT, "publisher.roleArn");

        let mut p = ec2_publisher();
        p.staging_bucket = "Banlieue.Staging".to_string();
        conn.publisher = Some(p);
        ec2_refused(&conn, EC2_ENDPOINT, "publisher.stagingBucket");

        let mut p = ec2_publisher();
        p.vm_import_role_name = format!("arn:aws:iam::{EC2_ACCOUNT}:role/vmimport");
        conn.publisher = Some(p);
        ec2_refused(&conn, EC2_ENDPOINT, "publisher.vmImportRoleName");

        let mut p = ec2_publisher();
        p.kms_key_id = Some("alias/".to_string());
        conn.publisher = Some(p);
        ec2_refused(&conn, EC2_ENDPOINT, "publisher.kmsKeyId");
    }

    /// The publisher imports into the `Provider`'s own account: the AMI must
    /// be where the provider launches from.
    #[test]
    fn ec2_publisher_must_be_in_the_providers_account() {
        let mut conn = ec2_connection();
        let mut p = ec2_publisher();
        p.role_arn = "arn:aws:iam::444455556666:role/banlieue-publisher".to_string();
        conn.publisher = Some(p);
        ec2_refused(&conn, EC2_ENDPOINT, "account");
    }

    /// The publisher is a separate identity (ADR-0159 Decision 3).
    #[test]
    fn ec2_publisher_is_not_the_providers_role() {
        let mut conn = ec2_connection();
        let mut p = ec2_publisher();
        p.role_arn = conn.role_arn.clone().expect("roleArn");
        conn.publisher = Some(p);
        ec2_refused(&conn, EC2_ENDPOINT, "separate");
    }

    fn connection_schema() -> serde_json::Value {
        let crd = Provider::crd();
        let schema = crd.spec.versions[0].schema.clone().unwrap();
        let root = serde_json::to_value(schema.open_api_v3_schema.unwrap()).unwrap();
        root["properties"]["spec"]["properties"]["connection"]["properties"]["ec2"].clone()
    }

    /// The shapes the provider checks are also enforced when the `Provider`
    /// is stored, and the tags are capped where EC2 would cap them.
    #[test]
    fn ec2_connection_schema_carries_the_patterns() {
        let ec2 = connection_schema();
        let p = &ec2["properties"];
        assert_eq!(p["region"]["pattern"], crate::aws::REGION_PATTERN);
        assert_eq!(p["roleArn"]["pattern"], crate::aws::IAM_ROLE_ARN_PATTERN);
        assert_eq!(p["kmsKeyId"]["pattern"], crate::aws::KMS_KEY_PATTERN);
        assert_eq!(p["tags"]["maxProperties"], crate::aws::MAX_EXTRA_TAGS);
        let publisher = &p["publisher"]["properties"];
        assert_eq!(
            publisher["roleArn"]["pattern"],
            crate::aws::IAM_ROLE_ARN_PATTERN
        );
        assert_eq!(
            publisher["stagingBucket"]["pattern"],
            crate::aws::S3_BUCKET_NAME_PATTERN
        );
        assert_eq!(
            publisher["vmImportRoleName"]["pattern"],
            crate::aws::IAM_ROLE_NAME_PATTERN
        );
        assert_eq!(
            publisher["kmsKeyId"]["pattern"],
            crate::aws::KMS_KEY_PATTERN
        );
    }

    // ----------------------------------------------------------------------
    // Device classes and device capacity (ADR-0136 Decision 3)
    // ----------------------------------------------------------------------

    fn sample_device_class() -> DeviceClassMapping {
        DeviceClassMapping {
            name: "gpu".into(),
            target: DeviceClassTarget {
                host_class: "gpu-a".into(),
            },
            namespace_selector: None,
            max_per_namespace: None,
        }
    }

    #[test]
    fn provider_capabilities_with_only_device_classes_is_not_empty() {
        let c = ProviderCapabilities {
            device_classes: vec![sample_device_class()],
            ..ProviderCapabilities::default()
        };
        assert!(!c.is_empty());
    }

    /// The minimal mapping names the host class and nothing else: the
    /// limits are absent, never written as nulls.
    #[test]
    fn device_class_mapping_minimal_shape() {
        let json = serde_json::to_value(sample_device_class()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"name": "gpu", "target": {"hostClass": "gpu-a"}})
        );
    }

    #[test]
    fn device_class_mapping_round_trips_its_limits_in_camel_case() {
        let mut m = sample_device_class();
        m.namespace_selector = Some(LabelSelector {
            match_labels: [("gpu.banlieue.io/allowed".to_string(), "true".to_string())].into(),
            ..LabelSelector::default()
        });
        m.max_per_namespace = Some(2);
        let json = serde_json::to_value(&m).unwrap();
        assert_eq!(json["maxPerNamespace"], 2);
        assert_eq!(
            json["namespaceSelector"]["matchLabels"]["gpu.banlieue.io/allowed"],
            "true"
        );
        let back: DeviceClassMapping = serde_json::from_value(json).unwrap();
        assert_eq!(back, m);
    }

    /// A per-namespace cap of zero would be a class nobody can use: refused
    /// at admission rather than read as "no limit".
    #[test]
    fn max_per_namespace_is_at_least_one_in_the_crd() {
        use kube::CustomResourceExt;
        let crd = serde_json::to_value(Provider::crd()).unwrap();
        let item = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["properties"]
            ["capabilities"]["properties"]["deviceClasses"]["items"];
        assert_eq!(
            item["properties"]["maxPerNamespace"]["minimum"], 1.0,
            "got {item}"
        );
    }

    #[test]
    fn device_capacity_round_trips_and_is_found_by_host_class() {
        let c = FailureDomainCapacity {
            devices: vec![DeviceCapacity {
                device_class: "gpu-a".into(),
                total: 2,
                free: 1,
                vendor_device: Some("10de:2684".into()),
            }],
            ..FailureDomainCapacity::default()
        };
        let json = serde_json::to_value(&c).unwrap();
        assert_eq!(json["devices"][0]["deviceClass"], "gpu-a");
        assert_eq!(json["devices"][0]["vendorDevice"], "10de:2684");
        let back: FailureDomainCapacity = serde_json::from_value(json).unwrap();
        assert_eq!(back, c);
        assert_eq!(c.device_for("gpu-a").map(|d| d.free), Some(1));
        assert!(c.device_for("gpu-b").is_none());
    }

    /// A domain with no devices publishes no `devices` key, so every other
    /// provider's capacity is unchanged.
    #[test]
    fn device_capacity_is_omitted_when_empty() {
        let json = serde_json::to_value(FailureDomainCapacity::default()).unwrap();
        assert!(json.get("devices").is_none(), "got {json}");
    }
    /// `deviceClasses` is a map keyed by `name`, bounded, and maps each host
    /// class at most once, so the host and the scheduler read the same
    /// mapping (review #10).
    #[test]
    fn device_classes_are_keyed_by_name_and_map_a_host_class_once() {
        use kube::CustomResourceExt;
        let crd = serde_json::to_value(Provider::crd()).unwrap();
        let dc = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]["properties"]
            ["capabilities"]["properties"]["deviceClasses"];
        assert_eq!(dc["x-kubernetes-list-type"], "map", "{dc}");
        assert_eq!(
            dc["x-kubernetes-list-map-keys"],
            serde_json::json!(["name"]),
            "{dc}"
        );
        assert!(
            dc["maxItems"].as_u64().is_some(),
            "bounded for the rule's cost: {dc}"
        );
        let rules = dc["x-kubernetes-validations"].to_string();
        assert!(rules.contains("exists_one"), "{rules}");
        assert!(rules.contains("hostClass"), "{rules}");
    }

    // ---- lambda-microvms (ADR-0169 Decision 1) -------------------------

    const LMVM_ENDPOINT: &str = "https://lambda.ca-central-1.amazonaws.com";

    fn lmvm_connection() -> LambdaMicrovmsConnection {
        LambdaMicrovmsConnection {
            region: "ca-central-1".to_string(),
            role_arn: ec2_role("banlieue-provider-lambda"),
            architecture: Architecture::Arm64,
            sts_endpoint: None,
            service_quotas_endpoint: None,
            execution_role_arn: None,
            kms_key_arn: None,
            idle_policy: None,
            extra_tags: BTreeMap::new(),
            publisher: None,
        }
    }

    fn lmvm_publisher() -> LambdaMicrovmsPublisher {
        LambdaMicrovmsPublisher {
            role_arn: ec2_role("banlieue-lambda-publisher"),
            staging_bucket: "banlieue-microvm-staging".to_string(),
            build_role_arn: ec2_role("banlieue-microvm-build"),
        }
    }

    fn lmvm_refused(conn: &LambdaMicrovmsConnection, why: &str) {
        let err = conn.validate(LMVM_ENDPOINT).expect_err("refused");
        assert!(err.contains(why), "expected {why:?} in {err:?}");
    }

    #[test]
    fn lambda_microvms_connection_round_trips_in_camel_case_and_omits_unset_fields() {
        let conn = lmvm_connection();
        let json = serde_json::to_value(&conn).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "region": "ca-central-1",
                "roleArn": ec2_role("banlieue-provider-lambda"),
                "architecture": "arm64",
            })
        );
        let back: LambdaMicrovmsConnection = serde_json::from_value(json).unwrap();
        assert_eq!(back, conn);
    }

    #[test]
    fn lambda_microvms_connection_carries_every_optional_setting() {
        let json = serde_json::json!({
            "region": "ca-central-1",
            "roleArn": ec2_role("banlieue-provider-lambda"),
            "architecture": "amd64",
            "stsEndpoint": "https://sts.ca-central-1.amazonaws.com",
            "serviceQuotasEndpoint": "https://servicequotas.ca-central-1.amazonaws.com",
            "executionRoleArn": ec2_role("banlieue-microvm-guest"),
            "kmsKeyArn": format!(
                "arn:aws:kms:ca-central-1:{EC2_ACCOUNT}:key/1234abcd-12ab-34cd-56ef-1234567890ab"
            ),
            "idlePolicy": {
                "maxIdleSeconds": 300,
                "autoResume": true,
                "suspendedSeconds": 3600,
            },
            "extraTags": { "cost-centre": "1234" },
            "publisher": {
                "roleArn": ec2_role("banlieue-lambda-publisher"),
                "stagingBucket": "banlieue-microvm-staging",
                "buildRoleArn": ec2_role("banlieue-microvm-build"),
            },
        });
        let conn: LambdaMicrovmsConnection = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(conn.architecture, Architecture::Amd64);
        let idle = conn.idle_policy.as_ref().unwrap();
        assert!(idle.auto_resume);
        assert_eq!(idle.max_idle_seconds, 300);
        assert_eq!(serde_json::to_value(&conn).unwrap(), json);
        assert_eq!(conn.validate(LMVM_ENDPOINT), Ok(()));
    }

    #[test]
    fn provider_connection_carries_the_lambda_microvms_block() {
        let c = ProviderConnection {
            endpoint: LMVM_ENDPOINT.to_string(),
            credentials_ref: None,
            insecure_skip_tls_verify: false,
            ca_bundle: None,
            azure: None,
            ec2: None,
            lambda_microvms: Some(lmvm_connection()),
        };
        let json = serde_json::to_value(&c).unwrap();
        assert_eq!(json["lambdaMicrovms"]["region"], "ca-central-1");
        let back: ProviderConnection = serde_json::from_value(json).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn a_minimal_lambda_microvms_connection_is_valid() {
        assert_eq!(lmvm_connection().validate(LMVM_ENDPOINT), Ok(()));
        assert_eq!(
            lmvm_connection().sts_endpoint_or_default(),
            "https://sts.ca-central-1.amazonaws.com"
        );
        assert_eq!(
            lmvm_connection().service_quotas_endpoint_or_default(),
            "https://servicequotas.ca-central-1.amazonaws.com"
        );
    }

    #[test]
    fn lambda_microvms_region_and_role_are_checked() {
        let mut conn = lmvm_connection();
        conn.region = "Canada Central".to_string();
        lmvm_refused(&conn, "region");

        let mut conn = lmvm_connection();
        conn.role_arn = format!("arn:aws-cn:iam::{EC2_ACCOUNT}:role/r");
        lmvm_refused(&conn, "partition");
    }

    /// Every endpoint that receives a token is the region's own name for its
    /// service, or a VPC endpoint of it.
    #[test]
    fn lambda_microvms_endpoints_are_pinned_to_the_region() {
        let conn = lmvm_connection();
        for bad in [
            "https://lambda.us-east-1.amazonaws.com",
            "https://ec2.ca-central-1.amazonaws.com",
            "https://lambda.bar.foo.io",
            "",
        ] {
            let err = conn.validate(bad).expect_err("refused");
            assert!(err.contains("endpoint"), "{bad}: {err}");
        }
        let mut conn = lmvm_connection();
        conn.sts_endpoint = Some("https://sts.us-east-1.amazonaws.com".to_string());
        lmvm_refused(&conn, "stsEndpoint");
        let mut conn = lmvm_connection();
        conn.service_quotas_endpoint = Some("https://servicequotas.bar.foo.io".to_string());
        lmvm_refused(&conn, "serviceQuotasEndpoint");
    }

    #[test]
    fn lambda_microvms_execution_role_and_key_are_checked() {
        let mut conn = lmvm_connection();
        conn.execution_role_arn = Some(ec2_role("banlieue-microvm-guest"));
        assert_eq!(conn.validate(LMVM_ENDPOINT), Ok(()));
        conn.execution_role_arn = Some("guest".to_string());
        lmvm_refused(&conn, "executionRoleArn");
        conn.execution_role_arn = Some("arn:aws:iam::444455556666:role/guest".to_string());
        lmvm_refused(&conn, "executionRoleArn");

        let mut conn = lmvm_connection();
        conn.kms_key_arn = Some("alias/banlieue".to_string());
        lmvm_refused(&conn, "kmsKeyArn");
    }

    /// The service refuses an idle timeout under a minute.
    #[test]
    fn lambda_microvms_idle_policy_needs_a_minute() {
        let mut conn = lmvm_connection();
        conn.idle_policy = Some(LambdaMicrovmsIdlePolicy {
            max_idle_seconds: MIN_LAMBDA_MICROVM_MAX_IDLE_SECONDS,
            auto_resume: true,
            suspended_seconds: None,
        });
        assert_eq!(conn.validate(LMVM_ENDPOINT), Ok(()));
        conn.idle_policy = Some(LambdaMicrovmsIdlePolicy {
            max_idle_seconds: MIN_LAMBDA_MICROVM_MAX_IDLE_SECONDS - 1,
            auto_resume: false,
            suspended_seconds: None,
        });
        lmvm_refused(&conn, "idlePolicy.maxIdleSeconds");
        conn.idle_policy = Some(LambdaMicrovmsIdlePolicy {
            max_idle_seconds: MIN_LAMBDA_MICROVM_MAX_IDLE_SECONDS,
            auto_resume: false,
            suspended_seconds: Some(0),
        });
        lmvm_refused(&conn, "idlePolicy.suspendedSeconds");
    }

    #[test]
    fn lambda_microvms_extra_tags_follow_the_extra_tag_rules() {
        let mut conn = lmvm_connection();
        conn.extra_tags
            .insert("cost-centre".to_string(), "1234".to_string());
        assert_eq!(conn.validate(LMVM_ENDPOINT), Ok(()));
        conn.extra_tags
            .insert("banlieue-provider".to_string(), "x".to_string());
        lmvm_refused(&conn, "banlieue-");
    }

    #[test]
    fn lambda_microvms_publisher_is_a_separate_role_in_the_same_account() {
        let mut conn = lmvm_connection();
        conn.publisher = Some(lmvm_publisher());
        assert_eq!(conn.validate(LMVM_ENDPOINT), Ok(()));

        let mut p = lmvm_publisher();
        p.role_arn = conn.role_arn.clone();
        conn.publisher = Some(p);
        lmvm_refused(&conn, "separate role");

        let mut p = lmvm_publisher();
        p.role_arn = "arn:aws:iam::444455556666:role/banlieue-lambda-publisher".to_string();
        conn.publisher = Some(p);
        lmvm_refused(&conn, "same account");

        let mut p = lmvm_publisher();
        p.staging_bucket = "Banlieue.Staging".to_string();
        conn.publisher = Some(p);
        lmvm_refused(&conn, "publisher.stagingBucket");

        let mut p = lmvm_publisher();
        p.build_role_arn = "build".to_string();
        conn.publisher = Some(p);
        lmvm_refused(&conn, "publisher.buildRoleArn");

        let mut p = lmvm_publisher();
        p.build_role_arn = p.role_arn.clone();
        conn.publisher = Some(p);
        lmvm_refused(&conn, "publisher.buildRoleArn");
    }

    #[test]
    fn the_lambda_microvms_schema_carries_the_shapes() {
        let crd = Provider::crd();
        let schema = serde_json::to_value(
            crd.spec.versions[0]
                .schema
                .clone()
                .unwrap()
                .open_api_v3_schema
                .unwrap(),
        )
        .unwrap();
        let block = &schema["properties"]["spec"]["properties"]["connection"]["properties"]["lambdaMicrovms"];
        let p = &block["properties"];
        assert_eq!(p["region"]["pattern"], crate::aws::REGION_PATTERN);
        assert_eq!(p["roleArn"]["pattern"], crate::aws::IAM_ROLE_ARN_PATTERN);
        assert_eq!(
            p["architecture"]["enum"],
            serde_json::json!(["amd64", "arm64"])
        );
        assert_eq!(p["kmsKeyArn"]["pattern"], crate::aws::KMS_KEY_ARN_PATTERN);
        assert_eq!(
            p["idlePolicy"]["properties"]["maxIdleSeconds"]["minimum"].as_f64(),
            Some(f64::from(MIN_LAMBDA_MICROVM_MAX_IDLE_SECONDS))
        );
        assert_eq!(p["extraTags"]["maxProperties"], crate::aws::MAX_EXTRA_TAGS);
        let publisher = &p["publisher"]["properties"];
        assert_eq!(
            publisher["buildRoleArn"]["pattern"],
            crate::aws::IAM_ROLE_ARN_PATTERN
        );
    }

    // ---- lambda-microvms capabilities ----------------------------------

    fn sized(vm_class: &str, size: &str) -> InstanceSizeMapping {
        InstanceSizeMapping {
            vm_class: vm_class.to_string(),
            size: size.to_string(),
            per_zone: Vec::new(),
        }
    }

    fn connector_class(name: &str, arn: &str) -> NetworkClassMapping {
        let mut target = BTreeMap::new();
        target.insert(
            LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY.to_string(),
            arn.to_string(),
        );
        NetworkClassMapping {
            name: name.to_string(),
            target: Some(target),
            ..Default::default()
        }
    }

    #[test]
    fn lambda_microvm_sizes_are_the_five_baselines() {
        let mut caps = ProviderCapabilities::default();
        for size in ["512", "1024", "2048", "4096", "8192"] {
            caps.instance_sizes = vec![sized("sandbox", size)];
            assert_eq!(caps.validate_lambda_microvms(), Ok(()), "{size}");
        }
        for size in ["768", "16384", "1GiB", "m7i.large", ""] {
            caps.instance_sizes = vec![sized("sandbox", size)];
            let err = caps.validate_lambda_microvms().expect_err(size);
            assert!(err.contains("instanceSizes"), "{size}: {err}");
        }
    }

    /// One failure domain, the region: a per-zone size has no zone to apply to.
    #[test]
    fn lambda_microvm_sizes_have_no_per_zone_override() {
        let mut mapping = sized("sandbox", "1024");
        mapping.per_zone = vec![ZonedInstanceSize {
            zone: "ca-central-1a".to_string(),
            size: "2048".to_string(),
        }];
        let caps = ProviderCapabilities {
            instance_sizes: vec![mapping],
            ..Default::default()
        };
        let err = caps.validate_lambda_microvms().expect_err("refused");
        assert!(err.contains("perZone"), "{err}");
    }

    #[test]
    fn lambda_microvm_network_classes_name_a_connector() {
        let ok =
            format!("arn:aws:lambda:ca-central-1:{EC2_ACCOUNT}:network-connector:isolated-egress");
        let mut caps = ProviderCapabilities {
            network_classes: vec![connector_class("isolated", &ok)],
            ..Default::default()
        };
        assert_eq!(caps.validate_lambda_microvms(), Ok(()));
        caps.network_classes = vec![connector_class("isolated", "subnet-0123456789abcdef0")];
        let err = caps.validate_lambda_microvms().expect_err("refused");
        assert!(err.contains("networkClasses"), "{err}");
        caps.network_classes = vec![NetworkClassMapping {
            name: "isolated".to_string(),
            ..Default::default()
        }];
        let err = caps.validate_lambda_microvms().expect_err("refused");
        assert!(
            err.contains(LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY),
            "{err}"
        );
    }

    #[test]
    fn lambda_microvm_size_of_reads_a_mapping() {
        let caps = ProviderCapabilities {
            instance_sizes: vec![sized("sandbox", "2048"), sized("odd", "768")],
            ..Default::default()
        };
        assert_eq!(caps.lambda_microvm_size_for("sandbox"), Some(2048));
        assert_eq!(caps.lambda_microvm_size_for("odd"), None);
        assert_eq!(caps.lambda_microvm_size_for("absent"), None);
    }

    // ----------------------------------------------------------------------
    // Mac hosts (ADR-0196 Decisions 2 and 5)
    // ----------------------------------------------------------------------

    /// Each host bills for at least a day, so no `Provider` holds one unless
    /// its admin said how many.
    #[test]
    fn max_hosts_is_zero_unless_the_admin_sets_it() {
        let conn = ec2_connection();
        assert_eq!(conn.max_hosts(), 0);
        let v = serde_json::to_value(&conn).unwrap();
        assert!(v.get("maxHosts").is_none(), "{v}");

        let conn: Ec2Connection =
            serde_json::from_value(serde_json::json!({"region": "ca-central-1", "maxHosts": 2}))
                .unwrap();
        assert_eq!(conn.max_hosts(), 2);
        assert_eq!(serde_json::to_value(&conn).unwrap()["maxHosts"], 2);
    }

    #[test]
    fn max_hosts_has_no_default_and_no_negative_in_the_schema() {
        let ec2 = connection_schema();
        let max = &ec2["properties"]["maxHosts"];
        assert_eq!(max["type"], "integer");
        assert_eq!(max["minimum"].as_f64(), Some(0.0));
        assert!(max.get("default").is_none(), "{max}");
    }

    #[test]
    fn mac_host_capacity_round_trips_and_is_omitted_when_unpublished() {
        let none = serde_json::to_value(FailureDomainCapacity::default()).unwrap();
        assert!(none.get("macHosts").is_none(), "{none}");
        let c = FailureDomainCapacity {
            mac_hosts: Some(MacHostCapacity {
                free: 1,
                allocatable: 0,
            }),
            ..FailureDomainCapacity::default()
        };
        let v = serde_json::to_value(&c).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"macHosts": {"free": 1, "allocatable": 0}})
        );
        assert_eq!(
            serde_json::from_value::<FailureDomainCapacity>(v).unwrap(),
            c
        );
    }

    /// A count left out is an error, never read as zero or as unlimited.
    #[test]
    fn mac_host_capacity_needs_both_counts() {
        for partial in [
            serde_json::json!({"free": 1}),
            serde_json::json!({"allocatable": 1}),
        ] {
            assert!(serde_json::from_value::<MacHostCapacity>(partial).is_err());
        }
    }

    /// The provider writes this key and the scheduler reads it.
    #[test]
    fn the_mac_class_list_has_its_own_key() {
        assert_eq!(RAW_KEY_MAC_VM_CLASSES, "macVmClasses");
    }

    /// The EC2 provider adds it, the operator waits for it, and an admission
    /// policy names it: one string for all three.
    #[test]
    fn the_hosts_finalizer_is_named_once() {
        assert_eq!(EC2_HOSTS_FINALIZER, "banlieue.io/ec2-hosts");
    }

    // ---- ec2 enclave facts per failure domain (ADR-0187 Decision 2) -----

    fn c6a_xlarge() -> EnclaveTypeSizing {
        EnclaveTypeSizing {
            default_vcpus: 4,
            default_threads_per_core: 2,
            memory_mi_b: 8192,
        }
    }

    fn c6g_large() -> EnclaveTypeSizing {
        EnclaveTypeSizing {
            default_vcpus: 2,
            default_threads_per_core: 1,
            memory_mi_b: 4096,
        }
    }

    /// The keys sit beside `tpmVmClasses`, in the same camelCase.
    #[test]
    fn enclave_raw_keys_are_named_beside_tpm_vm_classes() {
        assert_eq!(RAW_EC2_ENCLAVE_VM_CLASSES, "enclaveVmClasses");
        assert_eq!(RAW_EC2_ENCLAVE_VM_CLASS_SIZES, "enclaveVmClassSizes");
    }

    #[test]
    fn enclave_class_sizes_format_one_entry_per_class_in_order() {
        let text = format_enclave_class_sizes([("large", c6a_xlarge()), ("arm", c6g_large())]);
        assert_eq!(text, "arm=2/1/4096,large=4/2/8192");
        assert_eq!(format_enclave_class_sizes([]), "");
    }

    #[test]
    fn enclave_class_sizes_round_trip_and_join_by_class_name() {
        let text = format_enclave_class_sizes([("large", c6a_xlarge()), ("arm", c6g_large())]);
        let sizes = parse_enclave_class_sizes(&text).unwrap();
        assert_eq!(sizes.len(), 2);
        assert_eq!(sizes["large"], c6a_xlarge());
        assert_eq!(sizes["arm"], c6g_large());
        assert!(parse_enclave_class_sizes("").unwrap().is_empty());
    }

    /// A malformed value is an error, never a partial map: the scheduler
    /// treats it as unpublished, and an unpublished fact refuses.
    #[test]
    fn enclave_class_sizes_refuse_a_malformed_value() {
        for bad in [
            "large",
            "large=4/2",
            "large=4/2/8192/1",
            "large=four/2/8192",
            "large=4/0/8192",
            "large=0/2/8192",
            "large=4/2/0",
            "=4/2/8192",
            "large=4/2/8192,large=4/2/8192",
            "large=4/2/8192,",
            "large=-4/2/8192",
        ] {
            assert!(parse_enclave_class_sizes(bad).is_err(), "{bad}");
        }
    }
}
