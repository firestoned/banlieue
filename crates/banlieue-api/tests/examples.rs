// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Every `examples/*.yaml` must parse into the types it names.
//!
//! `rules/documentation.md` says never to guess a field name in an example,
//! and the way that rule gets broken is not carelessness — it is writing
//! `reference:` where the type says `ref:`, which YAML accepts, serde
//! silently drops, and `kubectl apply --dry-run=client` only catches when a
//! cluster with the CRD installed happens to be reachable. This test makes
//! it a compile-time-ish failure instead.
//!
//! The round-trip is what gives it teeth: serde ignores unknown fields by
//! default, so merely deserializing an example proves nothing about a
//! misspelled key. Re-serializing and comparing key sets does.

use banlieue_api::banlieue::{ClaimPhase, Provider, VirtualMachineClaim, VirtualMachineMove};

/// Repo-relative path to `examples/`, resolved from this crate.
const EXAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

fn read_example(file: &str) -> serde_json::Value {
    let path = format!("{EXAMPLES}/{file}");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_saphyr::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// The documents of a multi-document YAML file: split on `---` lines, with
/// empty and comment-only documents (a license header) dropped.
fn yaml_documents(text: &str) -> Vec<String> {
    let mut docs = vec![String::new()];
    for line in text.lines() {
        if line.trim_end() == "---" {
            docs.push(String::new());
            continue;
        }
        if let Some(doc) = docs.last_mut() {
            doc.push_str(line);
            doc.push('\n');
        }
    }
    docs.into_iter()
        .filter(|d| {
            d.lines()
                .any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        })
        .collect()
}

/// Recursively collect `a.b.c` paths of every mapping key.
fn key_paths(value: &serde_json::Value, prefix: &str, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, v) in map {
                let path = if prefix.is_empty() {
                    key.to_string()
                } else {
                    format!("{prefix}.{key}")
                };
                out.push(path.clone());
                key_paths(v, &path, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                key_paths(item, prefix, out);
            }
        }
        _ => {}
    }
}

/// Assert that re-serializing `parsed` loses none of `original`'s keys —
/// i.e. that every key the example author wrote is a field the type has.
fn assert_no_dropped_keys<T: serde::Serialize>(original: &serde_json::Value, parsed: &T) {
    let round_tripped = serde_json::to_value(parsed).expect("re-serialize");

    let mut before = Vec::new();
    key_paths(original, "", &mut before);
    let mut after = Vec::new();
    key_paths(&round_tripped, "", &mut after);

    let dropped: Vec<&String> = before.iter().filter(|k| !after.contains(k)).collect();
    assert!(
        dropped.is_empty(),
        "these keys are in the example but not on the type — misspelled, or \
         invented: {dropped:?}"
    );
}

#[test]
fn virtualmachineclaim_example_matches_the_type() {
    let doc = read_example("20-virtualmachineclaim.yaml");
    let claim: VirtualMachineClaim =
        serde_json::from_value(doc.clone()).expect("example must parse as a VirtualMachineClaim");

    assert_eq!(
        claim.spec.pool_ref.as_ref().map(|r| r.name.as_str()),
        Some("sandbox-pool")
    );
    assert!(claim.spec.pool_selector.is_none());
    assert_eq!(claim.spec.ttl_seconds, 900);
    assert!(
        claim.spec.subject.issuer.starts_with("https://"),
        "the example issuer should look like an OIDC issuer URL"
    );

    let spec_doc = doc.get("spec").expect("example has a spec");
    assert_no_dropped_keys(spec_doc, &claim.spec);
}

/// The selector example takes exactly one of the two pool fields, which the
/// CRD's CEL rule enforces on a real API server (ADR-0132).
#[test]
fn virtualmachineclaim_selector_example_matches_the_type() {
    let doc = read_example("27-virtualmachineclaim-pool-selector.yaml");
    let claim: VirtualMachineClaim =
        serde_json::from_value(doc.clone()).expect("example must parse as a VirtualMachineClaim");

    assert!(claim.spec.pool_ref.is_none(), "exactly one pool field");
    let selector = claim.spec.pool_selector.as_ref().expect("a poolSelector");
    assert!(
        !selector.match_labels.is_empty(),
        "the example should select by a label"
    );

    let spec_doc = doc.get("spec").expect("example has a spec");
    assert_no_dropped_keys(spec_doc, &claim.spec);
}

/// The strategy example spreads one subject's sandboxes across failure
/// domains (ADR-0135). A misspelled `selection` would be dropped by serde and
/// the claim would silently rank as `LongestReady`, so the round-trip matters.
#[test]
fn virtualmachineclaim_spread_example_selects_a_strategy() {
    use banlieue_api::banlieue::SelectionStrategy;
    let doc = read_example("29-virtualmachineclaim-spread.yaml");
    let claim: VirtualMachineClaim =
        serde_json::from_value(doc.clone()).expect("example must parse as a VirtualMachineClaim");

    assert_eq!(claim.spec.strategy(), SelectionStrategy::Spread);
    assert!(
        claim.spec.pool_selector.is_some(),
        "spread is about several pools' members"
    );

    let spec_doc = doc.get("spec").expect("example has a spec");
    assert_no_dropped_keys(spec_doc, &claim.spec);
}

/// The shared-provider example declares the namespaces it serves (ADR-0133).
/// A misspelled `namespaceSelector` would be silently dropped by serde and the
/// Provider would serve its own namespace only, so the round-trip matters.
#[test]
fn shared_provider_example_declares_a_namespace_selector() {
    let doc = read_example("28-provider-vsphere-shared.yaml");
    let provider: Provider =
        serde_json::from_value(doc.clone()).expect("example must parse as a Provider");

    let selector = provider
        .spec
        .namespace_selector
        .as_ref()
        .expect("a namespaceSelector");
    assert!(
        !selector.is_empty(),
        "an empty selector serves nothing, so the example must select by a label"
    );
    assert_eq!(
        selector
            .match_labels
            .get("banlieue.io/tenant")
            .map(String::as_str),
        Some("true")
    );

    let spec_doc = doc.get("spec").expect("example has a spec");
    assert_no_dropped_keys(spec_doc, &provider.spec);
}

/// The example's documented status block is what a consumer reads, so the
/// field names in it have to be real ones too.
#[test]
fn claim_status_phases_are_the_documented_four() {
    for (phase, token) in [
        (ClaimPhase::Pending, "Pending"),
        (ClaimPhase::Bound, "Bound"),
        (ClaimPhase::Releasing, "Releasing"),
        (ClaimPhase::Failed, "Failed"),
    ] {
        assert_eq!(serde_json::to_value(phase).unwrap(), token);
    }
}

/// Proves the round-trip check above actually bites: a misspelled key must
/// be reported, not silently ignored. Without this, a broken
/// `assert_no_dropped_keys` would make every example test vacuously pass.
#[test]
#[should_panic(expected = "misspelled, or invented")]
fn a_misspelled_key_is_caught() {
    let mut doc = read_example("20-virtualmachineclaim.yaml");
    let spec = doc.get_mut("spec").unwrap().as_object_mut().unwrap();
    let pool_ref = spec.get_mut("poolRef").unwrap().as_object_mut().unwrap();
    let name = pool_ref.remove("name").unwrap();
    pool_ref.insert("reference".into(), name);

    let spec_doc = doc.get("spec").unwrap().clone();
    // `poolRef.name` is required, so parse a well-formed spec for this check.
    let claim: banlieue_api::banlieue::VirtualMachineClaimSpec = serde_json::from_value(
        serde_saphyr::from_str(
            r#"
poolRef: { name: sandbox-pool }
subject: { issuer: "https://issuer.example.com", id: "x" }
ttlSeconds: 900
"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_no_dropped_keys(&spec_doc, &claim);
}

/// Every document in `22-virtualmachine-proxmox.yaml` must parse into the
/// type its `kind` names, and no key may be dropped on the way. The Provider
/// also has to declare the storage class the controller looks up by its
/// well-known name for the seed ISO (ADR-0075 Decision 5).
#[test]
fn proxmox_example_matches_the_types() {
    use banlieue_api::banlieue::{Provider, VMClass, VMImage, VirtualMachine};

    let path = format!("{EXAMPLES}/22-virtualmachine-proxmox.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut seen = Vec::new();

    for text in yaml_documents(&text) {
        let doc: serde_json::Value = serde_saphyr::from_str(&text).expect("valid YAML");
        let kind = doc["kind"].as_str().expect("kind").to_string();
        let spec = doc.get("spec").cloned();
        match kind.as_str() {
            "Provider" => {
                let p: Provider = serde_json::from_value(doc.clone()).expect("Provider");
                assert_no_dropped_keys(&spec.unwrap(), &p.spec);
                let classes = &p.spec.capabilities.storage_classes;
                assert!(
                    classes.iter().any(|c| c.name == "seed-iso"),
                    "the example must declare the `seed-iso` storage class"
                );
                assert!(
                    classes
                        .iter()
                        .all(|c| c.target.as_ref().is_some_and(|t| t.contains_key("storage"))),
                    "Proxmox storage classes name a `storage` target"
                );
            }
            "VMImage" => {
                let i: VMImage = serde_json::from_value(doc.clone()).expect("VMImage");
                assert_no_dropped_keys(&spec.unwrap(), &i.spec);
                assert!(
                    i.spec.sources.iter().any(|s| s.provider_class == "proxmox"),
                    "the image needs a proxmox source"
                );
            }
            "VMClass" => {
                let c: VMClass = serde_json::from_value(doc.clone()).expect("VMClass");
                assert_no_dropped_keys(&spec.unwrap(), &c.spec);
            }
            "VirtualMachine" => {
                let v: VirtualMachine =
                    serde_json::from_value(doc.clone()).expect("VirtualMachine");
                assert_no_dropped_keys(&spec.unwrap(), &v.spec);
            }
            _ => {}
        }
        seen.push(kind);
    }
    for kind in ["Provider", "VMImage", "VMClass", "VirtualMachine"] {
        assert!(seen.iter().any(|k| k == kind), "example lacks a {kind}");
    }
}

/// `33-provider-azure-openbao.yaml` must parse into the types it names with no
/// dropped key, name no credential, and declare the OpenBao block over `https`
/// with the audience the cloud token never shares (ADR-0176 Decision 8).
#[test]
fn azure_openbao_example_matches_the_types() {
    use banlieue_api::banlieue::Provider;

    let path = format!("{EXAMPLES}/33-provider-azure-openbao.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut providers = 0;
    for text in yaml_documents(&text) {
        let doc: serde_json::Value = serde_saphyr::from_str(&text).expect("valid YAML");
        assert_eq!(doc["kind"], "Provider");
        let p: Provider = serde_json::from_value(doc.clone()).expect("Provider");
        assert_no_dropped_keys(&doc["spec"], &p.spec);
        assert!(p.spec.connection.credentials_ref.is_none());
        let bao = p
            .spec
            .connection
            .azure
            .as_ref()
            .and_then(|a| a.openbao.as_ref())
            .expect("connection.azure.openbao");
        assert!(bao.address.starts_with("https://"), "{}", bao.address);
        assert_ne!(
            bao.audience, "api://AzureADTokenExchange",
            "the two tokens must not share an audience"
        );
        providers += 1;
    }
    assert_eq!(providers, 1);
}

/// Every document in `31-virtualmachine-azure.yaml` must parse into the type
/// its `kind` names with no dropped key. The Provider carries no credential
/// (ADR-0159 Decision 1), names its Azure identity, and maps the class the
/// VirtualMachine uses to an instance size (ADR-0160 Decision 1).
#[test]
fn azure_example_matches_the_types() {
    use banlieue_api::banlieue::{Provider, VMClass, VMImage, VirtualMachine};

    let path = format!("{EXAMPLES}/31-virtualmachine-azure.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut seen = Vec::new();
    let mut sized = Vec::new();
    let mut class_names = Vec::new();

    for text in yaml_documents(&text) {
        let doc: serde_json::Value = serde_saphyr::from_str(&text).expect("valid YAML");
        let kind = doc["kind"].as_str().expect("kind").to_string();
        let spec = doc.get("spec").cloned();
        match kind.as_str() {
            "Provider" => {
                let p: Provider = serde_json::from_value(doc.clone()).expect("Provider");
                assert_no_dropped_keys(&spec.unwrap(), &p.spec);
                assert_eq!(p.spec.provider_class_ref.name, "azure");
                assert!(
                    p.spec.connection.credentials_ref.is_none(),
                    "an azure Provider must not name a Secret (ADR-0159 Decision 1)"
                );
                assert!(p.spec.connection.endpoint.starts_with("https://"));
                let azure = p.spec.connection.azure.as_ref().expect("connection.azure");
                assert_eq!(azure.location, "canadacentral");
                assert_eq!(azure.resource_group, "banlieue-vms");
                let caps = &p.spec.capabilities;
                assert!(
                    caps.storage_classes
                        .iter()
                        .all(|c| c.target.as_ref().is_some_and(|t| t.contains_key("sku"))),
                    "Azure storage classes name a managed-disk `sku`"
                );
                assert!(
                    caps.network_classes.iter().all(|c| c
                        .target
                        .as_ref()
                        .is_some_and(|t| t.contains_key("subnetId"))),
                    "Azure network classes name a `subnetId`"
                );
                sized.extend(caps.instance_sizes.iter().map(|s| s.vm_class.clone()));
            }
            "VMImage" => {
                let i: VMImage = serde_json::from_value(doc.clone()).expect("VMImage");
                assert_no_dropped_keys(&spec.unwrap(), &i.spec);
                assert!(
                    i.spec.sources.iter().any(|s| s.provider_class == "azure"
                        && s.reference
                            .contains("/providers/Microsoft.Compute/galleries/")),
                    "the image needs an azure gallery image version source"
                );
            }
            "VMClass" => {
                let c: VMClass = serde_json::from_value(doc.clone()).expect("VMClass");
                assert_no_dropped_keys(&spec.unwrap(), &c.spec);
                class_names.push(c.metadata.name.clone().unwrap_or_default());
            }
            "VirtualMachine" => {
                let v: VirtualMachine =
                    serde_json::from_value(doc.clone()).expect("VirtualMachine");
                assert_no_dropped_keys(&spec.unwrap(), &v.spec);
                assert!(v.spec.user_data.is_some(), "the example shows userData");
            }
            _ => {}
        }
        seen.push(kind);
    }
    for kind in ["Provider", "VMImage", "VMClass", "VirtualMachine"] {
        assert!(seen.iter().any(|k| k == kind), "example lacks a {kind}");
    }
    for class in &class_names {
        assert!(
            sized.contains(class),
            "VMClass {class} has no instance size"
        );
    }
}

/// Every document in `33-virtualmachine-ec2.yaml` must parse into the type
/// its `kind` names with no dropped key. The Provider carries no credential
/// (ADR-0159 Decision 1), passes the provider's own connection check
/// (`Ec2Connection::validate`, ADR-0174), maps every zone's network class to a
/// subnet and security groups of the right shape, and maps the class the
/// VirtualMachine uses to an instance type (ADR-0160 Decision 1).
#[test]
fn ec2_example_matches_the_types() {
    use banlieue_api::aws;
    use banlieue_api::banlieue::{Provider, VMClass, VMImage, VirtualMachine};

    let path = format!("{EXAMPLES}/33-virtualmachine-ec2.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut seen = Vec::new();
    let mut sized = Vec::new();
    let mut class_names = Vec::new();

    for text in yaml_documents(&text) {
        let doc: serde_json::Value = serde_saphyr::from_str(&text).expect("valid YAML");
        let kind = doc["kind"].as_str().expect("kind").to_string();
        let spec = doc.get("spec").cloned();
        match kind.as_str() {
            "Provider" => {
                let p: Provider = serde_json::from_value(doc.clone()).expect("Provider");
                assert_no_dropped_keys(&spec.unwrap(), &p.spec);
                assert_eq!(p.spec.provider_class_ref.name, "ec2");
                assert!(
                    p.spec.connection.credentials_ref.is_none(),
                    "the ec2 example is federated: it names roleArn, not a Secret (ADR-0159 Decision 1)"
                );
                assert!(p.spec.connection.azure.is_none());
                assert!(p.spec.attestation.is_none(), "no ekTrustBundle on ec2");
                let ec2 = p.spec.connection.ec2.as_ref().expect("connection.ec2");
                assert_eq!(ec2.validate(&p.spec.connection.endpoint), Ok(()));
                assert_eq!(
                    aws::account_of_role_arn(ec2.role_arn.as_deref().expect("roleArn")),
                    Some("111122223333")
                );
                let caps = &p.spec.capabilities;
                assert!(
                    caps.storage_classes.iter().all(|c| c
                        .target
                        .as_ref()
                        .is_some_and(|t| t.contains_key("volumeType"))),
                    "EC2 storage classes name an EBS `volumeType`"
                );
                for class in &caps.network_classes {
                    assert!(!class.per_zone.is_empty(), "subnets are zonal");
                    for zone in &class.per_zone {
                        let t = &zone.target;
                        assert!(
                            t.get("subnetId").is_some_and(|s| aws::is_subnet_id(s)),
                            "{t:?}"
                        );
                        let groups = t.get("securityGroupIds").expect("securityGroupIds");
                        assert!(groups.split(',').all(aws::is_security_group_id), "{groups}");
                    }
                }
                sized.extend(caps.instance_sizes.iter().map(|s| s.vm_class.clone()));
            }
            "VMImage" => {
                let i: VMImage = serde_json::from_value(doc.clone()).expect("VMImage");
                assert_no_dropped_keys(&spec.unwrap(), &i.spec);
                assert!(
                    i.spec
                        .sources
                        .iter()
                        .any(|s| s.provider_class == "ec2" && aws::is_ami_id(&s.reference)),
                    "the image needs an ec2 AMI source"
                );
            }
            "VMClass" => {
                let c: VMClass = serde_json::from_value(doc.clone()).expect("VMClass");
                assert_no_dropped_keys(&spec.unwrap(), &c.spec);
                class_names.push(c.metadata.name.clone().unwrap_or_default());
            }
            "VirtualMachine" => {
                let v: VirtualMachine =
                    serde_json::from_value(doc.clone()).expect("VirtualMachine");
                assert_no_dropped_keys(&spec.unwrap(), &v.spec);
                assert!(v.spec.user_data.is_some(), "the example shows userData");
            }
            _ => {}
        }
        seen.push(kind);
    }
    for kind in ["Provider", "VMImage", "VMClass", "VirtualMachine"] {
        assert!(seen.iter().any(|k| k == kind), "example lacks a {kind}");
    }
    for class in &class_names {
        assert!(
            sized.contains(class),
            "VMClass {class} has no instance size"
        );
    }
}

/// `34-virtualmachinepool-ec2-sealed.yaml` (roadmap 24 phase F): a
/// `tpmEnabled` class that the Provider in `33-virtualmachine-ec2.yaml`
/// sizes, and a `GuestReady` pool of it. Every key must be a field.
#[test]
fn ec2_sealed_pool_example_matches_the_types() {
    use banlieue_api::banlieue::{PoolReadiness, VMClass, VirtualMachinePool};

    let provider_text = std::fs::read_to_string(format!("{EXAMPLES}/33-virtualmachine-ec2.yaml"))
        .expect("33-virtualmachine-ec2.yaml");
    let sized: Vec<String> = yaml_documents(&provider_text)
        .into_iter()
        .map(|t| serde_saphyr::from_str::<serde_json::Value>(&t).expect("valid YAML"))
        .filter(|d| d["kind"] == "Provider")
        .flat_map(|d| {
            let p: Provider = serde_json::from_value(d).expect("Provider");
            p.spec
                .capabilities
                .instance_sizes
                .into_iter()
                .map(|s| s.vm_class)
        })
        .collect();

    let path = format!("{EXAMPLES}/34-virtualmachinepool-ec2-sealed.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut seen = Vec::new();
    for text in yaml_documents(&text) {
        let doc: serde_json::Value = serde_saphyr::from_str(&text).expect("valid YAML");
        let kind = doc["kind"].as_str().expect("kind").to_string();
        let spec = doc.get("spec").cloned().expect("spec");
        match kind.as_str() {
            "VMClass" => {
                let c: VMClass = serde_json::from_value(doc.clone()).expect("VMClass");
                assert_no_dropped_keys(&spec, &c.spec);
                assert!(c.spec.tpm_enabled, "the sealed pool's class is tpmEnabled");
                let name = c.metadata.name.clone().unwrap_or_default();
                assert!(
                    sized.contains(&name),
                    "the ec2 Provider does not size {name}"
                );
            }
            "VirtualMachinePool" => {
                let p: VirtualMachinePool =
                    serde_json::from_value(doc.clone()).expect("VirtualMachinePool");
                assert_no_dropped_keys(&spec, &p.spec);
                assert_eq!(p.spec.readiness, PoolReadiness::GuestReady);
                assert!(p.spec.max_replicas > p.spec.warm_replicas, "room to refill");
            }
            other => panic!("unexpected kind {other}"),
        }
        seen.push(kind);
    }
    for kind in ["VMClass", "VirtualMachinePool"] {
        assert!(seen.iter().any(|k| k == kind), "example lacks a {kind}");
    }
}

/// `41-vmclass-ec2-nitro-enclave.yaml` (ADR-0187, roadmap 27 phase B): a
/// `nitroEnclave` class within the schema's floors that the Provider in
/// `33-virtualmachine-ec2.yaml` sizes, and an `ec2` image whose EIF is
/// pinned by digest. Every key must be a field.
#[test]
fn ec2_nitro_enclave_example_matches_the_types() {
    use banlieue_api::banlieue::vmclass::{
        MIN_NITRO_ENCLAVE_MEMORY_MIB, NITRO_ENCLAVE_MEMORY_MULTIPLE_MIB,
    };
    use banlieue_api::banlieue::{VMClass, VMImage};

    let provider_text = std::fs::read_to_string(format!("{EXAMPLES}/33-virtualmachine-ec2.yaml"))
        .expect("33-virtualmachine-ec2.yaml");
    let sized: Vec<String> = yaml_documents(&provider_text)
        .into_iter()
        .map(|t| serde_saphyr::from_str::<serde_json::Value>(&t).expect("valid YAML"))
        .filter(|d| d["kind"] == "Provider")
        .flat_map(|d| {
            let p: Provider = serde_json::from_value(d).expect("Provider");
            p.spec
                .capabilities
                .instance_sizes
                .into_iter()
                .map(|s| s.vm_class)
        })
        .collect();

    let path = format!("{EXAMPLES}/41-vmclass-ec2-nitro-enclave.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut seen = Vec::new();
    for text in yaml_documents(&text) {
        let doc: serde_json::Value = serde_saphyr::from_str(&text).expect("valid YAML");
        let kind = doc["kind"].as_str().expect("kind").to_string();
        let spec = doc.get("spec").cloned().expect("spec");
        match kind.as_str() {
            "VMClass" => {
                let c: VMClass = serde_json::from_value(doc.clone()).expect("VMClass");
                assert_no_dropped_keys(&spec, &c.spec);
                let enclave = c.spec.nitro_enclave.as_ref().expect("a nitroEnclave class");
                assert!(enclave.cpus >= 1);
                assert!(
                    enclave.cpus < c.spec.hardware.cpus,
                    "the parent keeps vCPUs"
                );
                assert!(enclave.memory_mi_b >= MIN_NITRO_ENCLAVE_MEMORY_MIB);
                assert_eq!(enclave.memory_mi_b % NITRO_ENCLAVE_MEMORY_MULTIPLE_MIB, 0);
                assert!(enclave.memory_mi_b < c.spec.hardware.memory_mi_b);
                let name = c.metadata.name.clone().unwrap_or_default();
                assert!(
                    sized.contains(&name),
                    "the ec2 Provider does not size {name}"
                );
            }
            "VMImage" => {
                let i: VMImage = serde_json::from_value(doc.clone()).expect("VMImage");
                assert_no_dropped_keys(&spec, &i.spec);
                assert!(i.spec.enclave_image.is_some(), "the image carries an EIF");
                assert_eq!(i.spec.validate_enclave_image(), Ok(()));
                assert!(
                    i.spec
                        .sources
                        .iter()
                        .any(|s| s.provider_class
                            == banlieue_api::infrastructure::EC2_PROVIDER_CLASS),
                    "an enclaveImage needs an ec2 source"
                );
                assert!(i.spec.prelay.is_some(), "an image for EC2 is pre-laid");
            }
            other => panic!("unexpected kind {other}"),
        }
        seen.push(kind);
    }
    for kind in ["VMClass", "VMImage"] {
        assert!(seen.iter().any(|k| k == kind), "example lacks a {kind}");
    }
}

/// The Cloud Hypervisor Provider example (ADR-0060, ADR-0107): it must parse
/// with no dropped key, carry no credential (an External provider reads no
/// Secret), map every class to a `hostClass`, and show the scheduling knob
/// inside the range the CRD enforces.
#[test]
fn cloud_hypervisor_provider_example_matches_the_type() {
    use banlieue_api::banlieue::{MAX_CPU_OVERCOMMIT_RATIO, MIN_CPU_OVERCOMMIT_RATIO, Provider};

    let doc = read_example("01-provider-cloud-hypervisor.yaml");
    let p: Provider = serde_json::from_value(doc.clone()).expect("a Provider");
    assert_no_dropped_keys(&doc["spec"], &p.spec);

    assert_eq!(p.spec.provider_class_ref.name, "cloud-hypervisor");
    assert!(
        p.spec.connection.credentials_ref.is_none(),
        "a Cloud Hypervisor Provider must not name a Secret (ADR-0060 Decision 4)"
    );
    let caps = &p.spec.capabilities;
    assert!(!caps.storage_classes.is_empty() && !caps.network_classes.is_empty());
    for target in caps
        .storage_classes
        .iter()
        .map(|c| &c.target)
        .chain(caps.network_classes.iter().map(|c| &c.target))
    {
        assert!(
            target.as_ref().is_some_and(|t| t.contains_key("hostClass")),
            "every class maps to a host class, got {target:?}"
        );
    }
    let ratio = p
        .spec
        .scheduling
        .as_ref()
        .and_then(|s| s.cpu_overcommit_ratio)
        .expect("the example shows spec.scheduling.cpuOvercommitRatio");
    assert!((MIN_CPU_OVERCOMMIT_RATIO..=MAX_CPU_OVERCOMMIT_RATIO).contains(&ratio));
}

/// The isolated sandbox segment (ADR-0109): every document parses with no
/// dropped key, and the example keeps the decisions that make the segment
/// isolated. The gateway class puts `egress` first (static, with the default
/// route, Decision 6) and `sandbox` second on the segment; a sandbox has one
/// NIC, on the segment; the pool draws addresses with **no gateway**
/// (Decision 7), so a member has no default route.
#[test]
fn isolated_segment_example_matches_the_types() {
    use banlieue_api::banlieue::{Provider, VMClass, VirtualMachine, VirtualMachinePool};

    const SEGMENT: &str = "sandbox-segment";
    let path = format!("{EXAMPLES}/25-isolated-sandbox-segment.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut seen = Vec::new();

    for text in yaml_documents(&text) {
        let doc: serde_json::Value = serde_saphyr::from_str(&text).expect("valid YAML");
        let kind = doc["kind"].as_str().expect("kind").to_string();
        let name = doc["metadata"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let spec = doc.get("spec").cloned();
        match kind.as_str() {
            "Provider" => {
                let p: Provider = serde_json::from_value(doc.clone()).expect("Provider");
                assert_no_dropped_keys(&spec.unwrap(), &p.spec);
                let names: Vec<&str> = p
                    .spec
                    .capabilities
                    .network_classes
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect();
                assert!(
                    names.contains(&SEGMENT),
                    "the Provider must offer the segment: {names:?}"
                );
                assert!(
                    names.len() >= 2,
                    "and a routable class for the gateways' egress"
                );
            }
            "VMClass" => {
                let c: VMClass = serde_json::from_value(doc.clone()).expect("VMClass");
                assert_no_dropped_keys(&spec.unwrap(), &c.spec);
                let nics = &c.spec.network.interfaces;
                if name.contains("gateway") {
                    assert_eq!(nics.len(), 2, "a gateway has two NICs");
                    assert_ne!(nics[0].network_class, SEGMENT, "egress first");
                    assert!(
                        nics[0]
                            .ipam
                            .static_
                            .as_ref()
                            .is_some_and(|s| s.gateway.is_some()),
                        "egress is static and carries the default route"
                    );
                    assert_eq!(
                        nics[1].network_class, SEGMENT,
                        "sandbox second, on the segment"
                    );
                } else {
                    assert_eq!(nics.len(), 1, "a sandbox has one NIC");
                    assert_eq!(nics[0].network_class, SEGMENT);
                }
            }
            "VirtualMachine" => {
                let v: VirtualMachine =
                    serde_json::from_value(doc.clone()).expect("VirtualMachine");
                assert_no_dropped_keys(&spec.unwrap(), &v.spec);
            }
            "VirtualMachinePool" => {
                let pool: VirtualMachinePool =
                    serde_json::from_value(doc.clone()).expect("VirtualMachinePool");
                assert_no_dropped_keys(&spec.unwrap(), &pool.spec);
                let addressing = pool.spec.addressing.as_ref().expect("static addressing");
                assert!(
                    addressing.gateway.is_none(),
                    "a sandbox member has no default route (ADR-0109 Decision 7)"
                );
            }
            _ => {}
        }
        seen.push(kind);
    }
    for kind in [
        "Provider",
        "VMClass",
        "VirtualMachine",
        "VirtualMachinePool",
        "ConfigMap",
    ] {
        assert!(seen.iter().any(|k| k == kind), "example lacks a {kind}");
    }
}

/// `26-capi-machinedeployment-cloud-hypervisor.yaml` (ADR-0129): the
/// CloudHypervisorMachineTemplate parses with no dropped key, carries no
/// `userData` (on a CAPI-owned machine the bootstrap data replaces it), and
/// sits in the install namespace with the MachineDeployment, since a Cloud
/// Hypervisor host serves only its Provider's namespace. The MachineDeployment
/// gets its data from a bootstrap config, never a hand-named Secret.
#[test]
fn capi_cloud_hypervisor_example_matches_the_types() {
    use banlieue_api::infrastructure::CloudHypervisorMachineTemplate;

    const NAMESPACE: &str = "banlieue-system";
    let path = format!("{EXAMPLES}/26-capi-machinedeployment-cloud-hypervisor.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut seen = Vec::new();
    for text in yaml_documents(&text) {
        let doc: serde_json::Value = serde_saphyr::from_str(&text).expect("valid YAML");
        let kind = doc["kind"].as_str().expect("kind").to_string();
        assert_eq!(doc["metadata"]["namespace"], NAMESPACE, "{kind}");
        match kind.as_str() {
            "CloudHypervisorMachineTemplate" => {
                let t: CloudHypervisorMachineTemplate =
                    serde_json::from_value(doc.clone()).expect("CloudHypervisorMachineTemplate");
                assert_no_dropped_keys(&doc["spec"], &t.spec);
                assert_eq!(t.spec.template.spec.user_data, None);
            }
            "MachineDeployment" => {
                let bootstrap = &doc["spec"]["template"]["spec"]["bootstrap"];
                assert!(bootstrap.get("configRef").is_some(), "{bootstrap}");
                assert!(bootstrap.get("dataSecretName").is_none(), "{bootstrap}");
            }
            _ => {}
        }
        seen.push(kind);
    }
    for kind in [
        "Cluster",
        "MachineDeployment",
        "CloudHypervisorMachineTemplate",
        "KubeadmConfigTemplate",
    ] {
        assert!(seen.iter().any(|k| k == kind), "example lacks a {kind}");
    }
}

/// Example 32: the EC2 `VMImage` names the `ec2` source class, builds from a
/// URL, is pre-laid (ADR-0175 Decision 2; the image builder refuses an `ec2`
/// build without it, `Ec2NeedsPrelay`), seals first boot (ADR-0088), and reads
/// the site's cloud-config from the Secret beside it. That config is the
/// site's own: the image builder adds the EC2 guest layer and helper itself
/// (ADR-0175), so the example carries no ready line and no IMDS code, and it
/// never sets `install.encrypted_partitions` (`FirstBootSealingConflict`).
#[test]
fn ec2_vmimage_example_matches_the_types() {
    use banlieue_api::banlieue::VMImage;
    use banlieue_api::banlieue::vmimage::ImageSourceKind;

    let path = format!("{EXAMPLES}/32-vmimage-kairos-ec2.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut secret_name = None;
    let mut layer = String::new();
    let mut image = None;

    for text in yaml_documents(&text) {
        let doc: serde_json::Value = serde_saphyr::from_str(&text).expect("valid YAML");
        match doc["kind"].as_str().expect("kind") {
            "Secret" => {
                secret_name = doc["metadata"]["name"].as_str().map(str::to_string);
                layer = doc["stringData"]["cloud-config.yaml"]
                    .as_str()
                    .expect("the layer under stringData")
                    .to_string();
            }
            "VMImage" => {
                let img: VMImage = serde_json::from_value(doc.clone()).expect("VMImage");
                assert_no_dropped_keys(&doc["spec"], &img.spec);
                image = Some(img);
            }
            other => panic!("unexpected kind {other}"),
        }
    }

    let spec = image.expect("example has a VMImage").spec;
    assert_eq!(spec.sources.len(), 1);
    assert_eq!(spec.sources[0].provider_class, "ec2");
    assert_eq!(spec.sources[0].kind, ImageSourceKind::Url);
    assert!(
        spec.first_boot_sealing.is_some(),
        "the template seals to NitroTPM on first boot"
    );
    let prelay = spec.prelay.expect("an image for EC2 is pre-laid");
    assert!(prelay.disk_size_gi_b >= banlieue_api::banlieue::vmimage::MIN_PRELAY_DISK_SIZE_GIB);

    assert_eq!(spec.cloud_configs.len(), 1);
    let key = spec.cloud_configs[0]
        .secret_ref
        .as_ref()
        .expect("secretRef");
    assert_eq!(Some(key.name.clone()), secret_name);

    assert!(layer.starts_with("#cloud-config"));
    assert!(
        layer.contains("users:"),
        "Kairos runs no configured stage without a user"
    );
    for builder_owned in ["GuestReady", "169.254.169.254", "growpart"] {
        assert!(
            !layer.contains(builder_owned),
            "{builder_owned}: the image builder's EC2 layer does this (ADR-0175)"
        );
    }
    assert!(
        !layer.contains("encrypted_partitions"),
        "the sealing policy comes from firstBootSealing, not this layer"
    );
}

/// A move names its VM and, optionally, the host to go to (ADR-0127 Decision 2).
#[test]
fn virtualmachinemove_example_matches_the_type() {
    let doc = read_example("35-virtualmachinemove.yaml");
    let mv: VirtualMachineMove =
        serde_json::from_value(doc.clone()).expect("example must parse as a VirtualMachineMove");
    assert_eq!(mv.spec.vm_ref.name, "web-0");
    let target = mv.spec.target.as_ref().expect("the example names a target");
    assert!(
        target.provider_name.is_some() != target.provider_selector.is_some(),
        "exactly one of providerName and providerSelector"
    );
    let spec_doc = doc.get("spec").expect("example has a spec");
    assert_no_dropped_keys(spec_doc, &mv.spec);
}

/// `38-virtualmachine-lambda-microvms.yaml` (ADR-0169): every document parses
/// with no dropped key; the Provider carries no credential and passes the
/// provider's own checks (`LambdaMicrovmsConnection::validate`,
/// `ProviderCapabilities::validate_lambda_microvms`); the VMImage's source is
/// a pinned build context; and the class fits the size it is mapped to.
#[test]
fn lambda_microvms_example_matches_the_types() {
    use banlieue_api::banlieue::{ImageSourceKind, VMClass, VMImage, VirtualMachine};
    use banlieue_api::infrastructure::{LAMBDA_MICROVMS_PROVIDER_CLASS, lambda_microvm_machine};

    let path = format!("{EXAMPLES}/38-virtualmachine-lambda-microvms.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut seen = Vec::new();
    let mut sizes = std::collections::BTreeMap::new();
    let mut classes = Vec::new();

    for text in yaml_documents(&text) {
        let doc: serde_json::Value = serde_saphyr::from_str(&text).expect("valid YAML");
        let kind = doc["kind"].as_str().expect("kind").to_string();
        let spec = doc.get("spec").cloned();
        match kind.as_str() {
            "Provider" => {
                let p: Provider = serde_json::from_value(doc.clone()).expect("Provider");
                assert_no_dropped_keys(&spec.unwrap(), &p.spec);
                assert_eq!(
                    p.spec.provider_class_ref.name,
                    LAMBDA_MICROVMS_PROVIDER_CLASS
                );
                assert!(p.spec.connection.credentials_ref.is_none());
                assert!(p.spec.connection.ec2.is_none());
                let lmvm = p
                    .spec
                    .connection
                    .lambda_microvms
                    .as_ref()
                    .expect("connection.lambdaMicrovms");
                assert_eq!(lmvm.validate(&p.spec.connection.endpoint), Ok(()));
                assert_eq!(p.spec.capabilities.validate_lambda_microvms(), Ok(()));
                for m in &p.spec.capabilities.instance_sizes {
                    let size = p
                        .spec
                        .capabilities
                        .lambda_microvm_size_for(&m.vm_class)
                        .expect("a MicroVM size");
                    sizes.insert(m.vm_class.clone(), size);
                }
            }
            "VMImage" => {
                let i: VMImage = serde_json::from_value(doc.clone()).expect("VMImage");
                assert_no_dropped_keys(&spec.unwrap(), &i.spec);
                assert!(i.spec.trusted_boot.is_none() && i.spec.first_boot_sealing.is_none());
                let source = i
                    .spec
                    .sources
                    .iter()
                    .find(|s| s.provider_class == LAMBDA_MICROVMS_PROVIDER_CLASS)
                    .expect("a lambda-microvms source");
                assert_eq!(source.kind, ImageSourceKind::BuildContext);
                assert_eq!(source.validate(), Ok(()));
            }
            "VMClass" => {
                let c: VMClass = serde_json::from_value(doc.clone()).expect("VMClass");
                assert_no_dropped_keys(&spec.unwrap(), &c.spec);
                assert!(!c.spec.tpm_enabled, "a MicroVM has no vTPM");
                assert_eq!(c.spec.hardware.disks.len(), 1, "only the size's own disk");
                classes.push(c);
            }
            "VirtualMachine" => {
                let v: VirtualMachine =
                    serde_json::from_value(doc.clone()).expect("VirtualMachine");
                assert_no_dropped_keys(&spec.unwrap(), &v.spec);
                assert!(v.spec.user_data.is_some(), "the run hook payload");
            }
            _ => {}
        }
        seen.push(kind);
    }
    for kind in ["Provider", "VMImage", "VMClass", "VirtualMachine"] {
        assert!(seen.iter().any(|k| k == kind), "example lacks a {kind}");
    }
    for class in &classes {
        let name = class.metadata.name.clone().unwrap_or_default();
        let size = sizes
            .get(&name)
            .unwrap_or_else(|| panic!("VMClass {name} has no size"));
        assert!(
            lambda_microvm_machine::size_fits(
                *size,
                class.spec.hardware.cpus,
                class.spec.hardware.memory_mi_b
            ),
            "VMClass {name} does not fit size {size}"
        );
    }
}

/// `39-virtualmachinepool-lambda-microvms.yaml`: a `GuestReady` pool of the
/// class example 38 sizes, with a lifetime floor. Every key must be a field.
#[test]
fn lambda_microvms_pool_example_matches_the_types() {
    use banlieue_api::banlieue::{PoolReadiness, VirtualMachinePool};

    let path = format!("{EXAMPLES}/39-virtualmachinepool-lambda-microvms.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let docs = yaml_documents(&text);
    assert_eq!(docs.len(), 1, "one pool");
    let doc: serde_json::Value = serde_saphyr::from_str(&docs[0]).expect("valid YAML");
    let p: VirtualMachinePool = serde_json::from_value(doc.clone()).expect("VirtualMachinePool");
    assert_no_dropped_keys(doc.get("spec").expect("spec"), &p.spec);
    assert_eq!(p.spec.readiness, PoolReadiness::GuestReady);
    assert!(p.spec.min_remaining_lifetime_seconds.is_some());
    assert_eq!(p.spec.template.spec.class_ref.name, "microvm-small");
}

/// `40-lambdamicrovmmachine.yaml`: the machine parses with no dropped key and
/// passes the provider's check.
#[test]
fn lambda_microvm_machine_example_matches_the_type() {
    use banlieue_api::infrastructure::LambdaMicrovmMachine;

    let doc = read_example("40-lambdamicrovmmachine.yaml");
    let m: LambdaMicrovmMachine =
        serde_json::from_value(doc.clone()).expect("a LambdaMicrovmMachine");
    assert_no_dropped_keys(doc.get("spec").expect("spec"), &m.spec);
    assert_eq!(m.spec.validate(), Ok(()));
}

/// Example 41 (ADR-0196): one Mac. The `Provider` says how many hosts may
/// bill, sizes the class as a Mac type, and the image is a macOS AMI.
#[test]
fn ec2_mac_example_matches_the_types() {
    use banlieue_api::aws;
    use banlieue_api::banlieue::{ImageSourceKind, OsFamily, VMClass, VMImage, VirtualMachine};

    let path = format!("{EXAMPLES}/42-virtualmachine-ec2-mac.yaml");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut seen = Vec::new();

    for text in yaml_documents(&text) {
        let doc: serde_json::Value = serde_saphyr::from_str(&text).expect("valid YAML");
        let kind = doc["kind"].as_str().expect("kind").to_string();
        let spec = doc["spec"].clone();
        match kind.as_str() {
            "Provider" => {
                let p: Provider = serde_json::from_value(doc).expect("Provider");
                assert_no_dropped_keys(&spec, &p.spec);
                let ec2 = p.spec.connection.ec2.as_ref().expect("connection.ec2");
                assert_eq!(ec2.validate(&p.spec.connection.endpoint), Ok(()));
                assert_eq!(ec2.max_hosts(), 1);
                let sizes = &p.spec.capabilities.instance_sizes;
                assert_eq!(sizes.len(), 1);
                assert_eq!(sizes[0].vm_class, "mac-m2");
                assert_eq!(
                    spec["capabilities"]["instanceSizes"][0]["size"],
                    "mac2-m2.metal"
                );
            }
            "VMImage" => {
                let i: VMImage = serde_json::from_value(doc).expect("VMImage");
                assert_no_dropped_keys(&spec, &i.spec);
                assert_eq!(i.spec.os_family, OsFamily::Macos);
                assert!(
                    i.spec.sources.iter().all(|s| s.provider_class == "ec2"
                        && s.kind == ImageSourceKind::Template
                        && aws::is_ami_id(&s.reference)),
                    "a macOS image is an AMI made outside banlieue"
                );
            }
            "VMClass" => {
                let c: VMClass = serde_json::from_value(doc).expect("VMClass");
                assert_no_dropped_keys(&spec, &c.spec);
            }
            "VirtualMachine" => {
                let vm: VirtualMachine = serde_json::from_value(doc).expect("VirtualMachine");
                assert_no_dropped_keys(&spec, &vm.spec);
                assert_eq!(vm.spec.class_ref.name, "mac-m2");
                assert_eq!(vm.spec.image_ref.name, "macos-xcode");
            }
            other => panic!("unexpected kind {other}"),
        }
        seen.push(kind);
    }
    assert_eq!(seen, ["Provider", "VMImage", "VMClass", "VirtualMachine"]);
}
