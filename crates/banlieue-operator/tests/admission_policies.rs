// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Structural checks on the ADR-0133 admission policies, and on the azure
//! and ec2 rules (ADR-0159, ADR-0162, ADR-0167, ADR-0174) in
//! `provider-connection.yaml`, `provider-ec2-governance.yaml`,
//! `provider-attestation-ektrustbundle.yaml`,
//! `ec2machine-attestation-keys.yaml`,
//! `vmimage-enclave-measurements.yaml` (ADR-0187 Decision 4),
//! `provider-ec2-hosts-finalizer.yaml` (ADR-0196 Decision 4),
//! `vmimage-cloud-install-mode.yaml`,
//! `azurevirtualmachine-custom-data.yaml` (ADR-0164 Decision 5) and the
//! lambda-microvms policies (ADR-0169), offline. What the ec2 rules decide is
//! evaluated as CEL by `make provider-connection-policy-test` and
//! `make ec2-governance-policy-test` and
//! `make ec2-attestation-keys-policy-test` and
//! `make enclave-measurements-policy-test` and
//! `make ec2-hosts-finalizer-policy-test`.
//!
//! What a policy *decides* can only be checked against a real API server (CEL
//! is evaluated there; no CEL evaluator is linked into this workspace); that
//! is `make provider-ref-policy-live-test`. These tests catch the mistakes
//! that need no cluster to see: a binding that names a policy that is not
//! there, a policy that is not set to `Deny`, a controller identity that has
//! drifted from the ServiceAccount the controller actually runs as, an admin
//! role broader than the one virtual permission, a rule that has gone
//! missing, or an allowlist that has drifted from the provider binary's.

use serde_json::Value;

const PROVIDER_REF: &str = include_str!("../../../deploy/admission/machine-provider-ref.yaml");
const SELECTOR_AUTHZ: &str =
    include_str!("../../../deploy/admission/provider-namespace-selector-authorization.yaml");
const CONTROLLER_SA: &str = include_str!("../../../deploy/controller/rbac/serviceaccount.yaml");
const CLAIM_SUBJECT: &str =
    include_str!("../../../deploy/admission/virtualmachineclaim-subject-authorization.yaml");
const PROVIDER_CONNECTION: &str =
    include_str!("../../../deploy/admission/provider-connection.yaml");
const VMIMAGE_CLOUD_INSTALL_MODE: &str =
    include_str!("../../../deploy/admission/vmimage-cloud-install-mode.yaml");
const CREDENTIALSREF_AUTHORIZATION: &str =
    include_str!("../../../deploy/admission/provider-credentialsref-authorization.yaml");
const PROVIDER_JOBS: &str = include_str!("../../../deploy/admission/provider-jobs.yaml");
const PROVIDER_EC2_GOVERNANCE: &str =
    include_str!("../../../deploy/admission/provider-ec2-governance.yaml");
const PROVIDER_EK_TRUST_BUNDLE: &str =
    include_str!("../../../deploy/admission/provider-attestation-ektrustbundle.yaml");
const EC2_ATTESTATION_KEYS: &str =
    include_str!("../../../deploy/admission/ec2machine-attestation-keys.yaml");
const ENCLAVE_MEASUREMENTS: &str =
    include_str!("../../../deploy/admission/vmimage-enclave-measurements.yaml");
const EC2_HOSTS_FINALIZER_POLICY: &str =
    include_str!("../../../deploy/admission/provider-ec2-hosts-finalizer.yaml");
const PROVIDER_EC2_CLUSTER_ROLE: &str =
    include_str!("../../../deploy/provider-ec2/rbac/clusterrole.yaml");
const IMAGEBUILDER_SA: &str = include_str!("../../../deploy/imagebuilder/rbac/serviceaccount.yaml");
const AZURE_CUSTOM_DATA: &str =
    include_str!("../../../deploy/admission/azurevirtualmachine-custom-data.yaml");
const LAMBDA_GOVERNANCE: &str =
    include_str!("../../../deploy/admission/provider-lambda-microvms-governance.yaml");
const LAMBDA_MACHINE_SPEC: &str =
    include_str!("../../../deploy/admission/lambdamicrovmmachine-spec.yaml");
const LAMBDA_VMIMAGE: &str = include_str!("../../../deploy/admission/vmimage-lambda-microvms.yaml");
const EC2MACHINE_CRD: &str =
    include_str!("../../../deploy/crds/infrastructure.banlieue.io_ec2machines.yaml");
/// The provider binary's cloud table, which the admission allowlist must
/// match string for string.
const AZURE_CLOUD_TABLE: &str = include_str!("../../banlieue-provider-azure/src/cloud.rs");
const VMIMAGE_CRD: &str = include_str!("../../../deploy/crds/banlieue.io_vmimages.yaml");
const PROVIDER_CRD: &str = include_str!("../../../deploy/crds/banlieue.io_providers.yaml");

/// The known Azure clouds: (Resource Manager endpoint, Entra ID login host).
const AZURE_CLOUDS: [(&str, &str); 3] = [
    (
        "https://management.azure.com",
        "https://login.microsoftonline.com",
    ),
    (
        "https://management.usgovcloudapi.net",
        "https://login.microsoftonline.us",
    ),
    (
        "https://management.chinacloudapi.cn",
        "https://login.chinacloudapi.cn",
    ),
];

/// The controller's identity as the API server reports it in `userInfo`.
const CONTROLLER_IDENTITY: &str = "system:serviceaccount:banlieue-system:banlieue-controller";

fn docs(yaml: &str) -> Vec<Value> {
    yaml.split("\n---\n")
        .filter(|d| {
            d.lines()
                .any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        })
        .map(|d| serde_saphyr::from_str::<Value>(d).expect("manifest parses"))
        .collect()
}

fn of_kind<'a>(docs: &'a [Value], kind: &str) -> Vec<&'a Value> {
    docs.iter().filter(|d| d["kind"] == kind).collect()
}

fn name(doc: &Value) -> &str {
    doc["metadata"]["name"].as_str().expect("name")
}

#[test]
fn every_binding_names_a_policy_in_the_same_file_and_denies() {
    for yaml in [
        PROVIDER_REF,
        SELECTOR_AUTHZ,
        PROVIDER_CONNECTION,
        VMIMAGE_CLOUD_INSTALL_MODE,
        PROVIDER_JOBS,
        PROVIDER_EC2_GOVERNANCE,
        PROVIDER_EK_TRUST_BUNDLE,
        EC2_ATTESTATION_KEYS,
        ENCLAVE_MEASUREMENTS,
        EC2_HOSTS_FINALIZER_POLICY,
        AZURE_CUSTOM_DATA,
        LAMBDA_GOVERNANCE,
        LAMBDA_MACHINE_SPEC,
        LAMBDA_VMIMAGE,
    ] {
        let all = docs(yaml);
        let policies: Vec<&str> = of_kind(&all, "ValidatingAdmissionPolicy")
            .into_iter()
            .map(name)
            .collect();
        let bindings = of_kind(&all, "ValidatingAdmissionPolicyBinding");
        assert_eq!(policies.len(), bindings.len(), "one binding per policy");
        for b in bindings {
            let target = b["spec"]["policyName"].as_str().expect("policyName");
            assert!(
                policies.contains(&target),
                "{} names a missing policy",
                name(b)
            );
            assert_eq!(
                b["spec"]["validationActions"],
                serde_json::json!(["Deny"]),
                "{} must enforce, not warn or audit",
                name(b)
            );
        }
    }
}

#[test]
fn the_policies_fail_closed() {
    for yaml in [
        PROVIDER_REF,
        SELECTOR_AUTHZ,
        PROVIDER_CONNECTION,
        VMIMAGE_CLOUD_INSTALL_MODE,
        PROVIDER_JOBS,
        PROVIDER_EC2_GOVERNANCE,
        PROVIDER_EK_TRUST_BUNDLE,
        EC2_ATTESTATION_KEYS,
        ENCLAVE_MEASUREMENTS,
        EC2_HOSTS_FINALIZER_POLICY,
        AZURE_CUSTOM_DATA,
        LAMBDA_GOVERNANCE,
        LAMBDA_MACHINE_SPEC,
        LAMBDA_VMIMAGE,
    ] {
        for p in of_kind(&docs(yaml), "ValidatingAdmissionPolicy") {
            assert_eq!(p["spec"]["failurePolicy"], "Fail", "{}", name(p));
        }
    }
}

#[test]
fn the_provider_ref_policies_cover_every_machine_kind_and_its_template_on_create_and_update() {
    let all = docs(PROVIDER_REF);
    let mut resources: Vec<String> = Vec::new();
    for p in of_kind(&all, "ValidatingAdmissionPolicy") {
        let rule = &p["spec"]["matchConstraints"]["resourceRules"][0];
        assert_eq!(
            rule["apiGroups"],
            serde_json::json!(["infrastructure.banlieue.io"])
        );
        let ops: Vec<&str> = rule["operations"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            ops.contains(&"CREATE") && ops.contains(&"UPDATE"),
            "{ops:?}"
        );
        resources.extend(
            rule["resources"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|r| r.as_str().map(str::to_string)),
        );
    }
    resources.sort();
    assert_eq!(
        resources,
        [
            "azurevirtualmachines",
            "azurevirtualmachinetemplates",
            "cloudhypervisormachines",
            "cloudhypervisormachinetemplates",
            "ec2machines",
            "ec2machinetemplates",
            "lambdamicrovmmachines",
            "lambdamicrovmmachinetemplates",
            "libvirtmachines",
            "libvirtmachinetemplates",
            "proxmoxmachines",
            "proxmoxmachinetemplates",
            "vspheremachines",
            "vspheremachinetemplates",
        ]
    );
}

/// The status subresource is the provider's report, and must stay writable by
/// the provider: the policy matches the main resource only.
#[test]
fn the_provider_ref_policies_do_not_match_the_status_subresource() {
    for p in of_kind(&docs(PROVIDER_REF), "ValidatingAdmissionPolicy") {
        let rule = &p["spec"]["matchConstraints"]["resourceRules"][0];
        for r in rule["resources"].as_array().unwrap() {
            assert!(!r.as_str().unwrap().contains('/'), "{r}");
        }
    }
}

/// The exemption is the controller's real identity. If the ServiceAccount is
/// renamed and this string is not, the controller would be denied its own
/// placements and no VM on a shared provider would ever schedule.
#[test]
fn the_exempt_identity_is_the_controllers_service_account() {
    let sa = serde_saphyr::from_str::<Value>(CONTROLLER_SA).expect("serviceaccount parses");
    let identity = format!(
        "system:serviceaccount:{}:{}",
        sa["metadata"]["namespace"].as_str().unwrap(),
        sa["metadata"]["name"].as_str().unwrap()
    );
    assert_eq!(identity, CONTROLLER_IDENTITY);
    for p in of_kind(&docs(PROVIDER_REF), "ValidatingAdmissionPolicy") {
        let cond = p["spec"]["matchConditions"][0]["expression"]
            .as_str()
            .unwrap();
        assert!(
            cond.contains(CONTROLLER_IDENTITY),
            "{} exempts the wrong identity",
            name(p)
        );
        assert!(
            cond.contains("!="),
            "{} must exempt, not require, the controller",
            name(p)
        );
    }
}

/// CAPI's manager is deliberately not exempt (ADR-0133 Decision 10).
#[test]
fn only_the_controller_is_exempt() {
    for p in of_kind(&docs(PROVIDER_REF), "ValidatingAdmissionPolicy") {
        let conds = p["spec"]["matchConditions"].as_array().unwrap();
        assert_eq!(conds.len(), 1, "{}", name(p));
    }
}

#[test]
fn the_selector_policy_checks_the_virtual_subresource_with_the_authorizer() {
    let all = docs(SELECTOR_AUTHZ);
    let policy = of_kind(&all, "ValidatingAdmissionPolicy")[0];
    let expr = policy["spec"]["validations"][0]["expression"]
        .as_str()
        .unwrap();
    assert!(expr.contains("subresource('namespaceselector')"), "{expr}");
    assert!(expr.contains(".check('update').allowed()"), "{expr}");
    assert!(
        expr.contains("variables.unchanged"),
        "an unchanged selector needs no grant"
    );
}

/// Exactly the one virtual permission, and not aggregated into any tenant role.
#[test]
fn the_selector_admin_role_grants_exactly_one_virtual_permission() {
    let all = docs(SELECTOR_AUTHZ);
    let roles = of_kind(&all, "ClusterRole");
    assert_eq!(roles.len(), 1);
    let role = roles[0];
    let rules = role["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["apiGroups"], serde_json::json!(["banlieue.io"]));
    assert_eq!(
        rules[0]["resources"],
        serde_json::json!(["providers/namespaceselector"])
    );
    assert_eq!(rules[0]["verbs"], serde_json::json!(["update"]));
    let labels = role["metadata"]["labels"].as_object().unwrap();
    assert!(
        labels.keys().all(|k| !k.contains("aggregate-to")),
        "the admin role must not be aggregated into admin/edit/view: {labels:?}"
    );
}

/// ADR-0135 Decision 7: `spec.selection` is read once, at pick time, so the
/// claim policy refuses an edit to it on UPDATE, and compares it with
/// optional access (`.?`): the field is usually absent, and comparing an
/// absent field errors in CEL, which this fail-closed policy would turn into
/// a denial of every update to every claim.
#[test]
fn the_claim_policy_freezes_selection_with_optional_access() {
    let all = docs(CLAIM_SUBJECT);
    let policy = of_kind(&all, "ValidatingAdmissionPolicy")
        .into_iter()
        .find(|p| name(p) == "banlieue-virtualmachineclaim-subject-authorization")
        .expect("claim subject policy");
    let expressions: Vec<&str> = policy["spec"]["validations"]
        .as_array()
        .expect("validations")
        .iter()
        .filter_map(|v| v["expression"].as_str())
        .collect();
    assert!(
        expressions.iter().any(|e| {
            e.contains("request.operation != 'UPDATE'")
                && e.contains("object.spec.?selection == oldObject.spec.?selection")
        }),
        "no UPDATE-scoped, optional-access immutability rule for spec.selection: {expressions:#?}"
    );
}

// ---- azure: provider-connection.yaml and vmimage-cloud-install-mode.yaml --

/// The one `ValidatingAdmissionPolicy` in `yaml`.
fn only_policy(yaml: &str) -> Value {
    let all = docs(yaml);
    let policies = of_kind(&all, "ValidatingAdmissionPolicy");
    assert_eq!(policies.len(), 1);
    policies[0].clone()
}

/// `text` with every run of whitespace collapsed to one space, so a rule is
/// matched however the YAML folds it.
fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Every validation of `policy`, as (expression, message or message
/// expression), whitespace collapsed.
fn validations(policy: &Value) -> Vec<(String, String)> {
    policy["spec"]["validations"]
        .as_array()
        .expect("validations")
        .iter()
        .map(|v| {
            let message = v["message"]
                .as_str()
                .or_else(|| v["messageExpression"].as_str())
                .unwrap_or_default();
            (
                squash(v["expression"].as_str().expect("expression")),
                squash(message),
            )
        })
        .collect()
}

/// The one validation whose expression contains every one of `fragments`;
/// it must carry a message naming `field`.
fn rule_with(policy: &Value, fragments: &[&str], field: &str) -> String {
    let found: Vec<(String, String)> = validations(policy)
        .into_iter()
        .filter(|(e, _)| fragments.iter().all(|f| e.contains(f)))
        .collect();
    assert_eq!(
        found.len(),
        1,
        "exactly one rule must contain {fragments:?}: {found:#?}"
    );
    let (expression, message) = found.into_iter().next().expect("one rule");
    assert!(
        message.contains(field),
        "the message of {expression:?} must name {field}: {message:?}"
    );
    expression
}

/// Every single-quoted `https://` literal in `expression`.
fn https_literals(expression: &str) -> Vec<String> {
    expression
        .split('\'')
        .skip(1)
        .step_by(2)
        .filter(|s| s.starts_with("https://"))
        .map(str::to_string)
        .collect()
}

/// `url` and `url/`, the two spellings a rule accepts.
fn both_spellings(url: &str) -> [String; 2] {
    [url.to_string(), format!("{url}/")]
}

/// The provider policy matches `providers` on create and update.
#[test]
fn the_provider_connection_policy_checks_every_provider_write() {
    let policy = only_policy(PROVIDER_CONNECTION);
    let rule = &policy["spec"]["matchConstraints"]["resourceRules"][0];
    assert_eq!(rule["apiGroups"], serde_json::json!(["banlieue.io"]));
    assert_eq!(rule["resources"], serde_json::json!(["providers"]));
    assert_eq!(rule["operations"], serde_json::json!(["CREATE", "UPDATE"]));
}

/// azure without `connection.azure` is refused: it names no tenant,
/// client, subscription, region or resource group.
#[test]
fn azure_without_its_connection_block_is_refused() {
    rule_with(
        &only_policy(PROVIDER_CONNECTION),
        &[
            "object.spec.providerClassRef.name != 'azure'",
            "|| has(object.spec.connection.azure)",
        ],
        "spec.connection.azure",
    );
}

/// azure with `credentialsRef` is refused: it reads no Secret (ADR-0159).
#[test]
fn azure_with_a_credentials_ref_is_refused() {
    let expression = rule_with(
        &only_policy(PROVIDER_CONNECTION),
        &[
            "object.spec.providerClassRef.name != 'azure'",
            "!has(object.spec.connection.credentialsRef)",
        ],
        "credentialsRef",
    );
    assert!(!expression.contains("cloud-hypervisor"), "{expression}");
}

/// An ec2 Provider needs `ec2.roleArn` unless `credentialsRef` is set
/// (ADR-0185 Decision 1), and the old "ec2 must not set `credentialsRef`" and
/// "exactly one of" rules are gone.
#[test]
fn ec2_needs_role_arn_unless_credentials_ref_is_set() {
    let policy = only_policy(PROVIDER_CONNECTION);
    let expression = rule_with(
        &policy,
        &[
            "object.spec.providerClassRef.name != 'ec2'",
            "|| has(object.spec.connection.ec2.roleArn)",
            "|| has(object.spec.connection.credentialsRef)",
        ],
        "roleArn is required",
    );
    assert!(!expression.contains("cloud-hypervisor"), "{expression}");
    for (expression, _) in validations(&policy) {
        assert_ne!(
            expression,
            "object.spec.providerClassRef.name != 'ec2' || !has(object.spec.connection.credentialsRef)",
            "ec2 may name a credentialsRef again (ADR-0185)"
        );
        assert!(
            !expression.contains("has(object.spec.connection.ec2.roleArn) != has("),
            "the exactly-one rule is replaced (ADR-0185 amended 2026-12-08)"
        );
    }
}

/// `ec2.stsEndpoint` is refused only with `credentialsRef` and no `roleArn`
/// (no STS call), and `ec2.publisher` with `credentialsRef` and no `roleArn`
/// (ADR-0185 Decision 2, ADR-0192: the key assumes the publisher role).
#[test]
fn ec2_refuses_sts_endpoint_without_a_sts_call_and_publisher_with_a_key() {
    let policy = only_policy(PROVIDER_CONNECTION);
    rule_with(
        &policy,
        &[
            "object.spec.providerClassRef.name != 'ec2'",
            "|| !has(object.spec.connection.credentialsRef)",
            "|| has(object.spec.connection.ec2.roleArn)",
            "|| !has(object.spec.connection.ec2.stsEndpoint)",
        ],
        "stsEndpoint",
    );
    rule_with(
        &policy,
        &[
            "object.spec.providerClassRef.name != 'ec2'",
            "|| !has(object.spec.connection.credentialsRef)",
            "|| has(object.spec.connection.ec2.roleArn)",
            "|| !has(object.spec.connection.ec2.publisher)",
        ],
        "publisher",
    );
}

/// The AssumeRole options are accepted only with `credentialsRef` and
/// `roleArn`, and carry STS's shapes (ADR-0185 Decision 2).
#[test]
fn ec2_assume_role_options_are_gated_and_shaped() {
    let policy = only_policy(PROVIDER_CONNECTION);
    for field in ["roleSessionName", "externalId", "sessionDurationSeconds"] {
        rule_with(
            &policy,
            &[
                "object.spec.providerClassRef.name != 'ec2'",
                "(has(object.spec.connection.credentialsRef) && has(object.spec.connection.ec2.roleArn))",
                &format!("|| !has(object.spec.connection.ec2.{field})"),
            ],
            field,
        );
    }
    rule_with(
        &policy,
        &["roleSessionName.matches('^[A-Za-z0-9_+=,.@-]{2,64}$')"],
        "roleSessionName",
    );
    rule_with(
        &policy,
        &[
            "size(object.spec.connection.ec2.externalId) >= 2",
            "size(object.spec.connection.ec2.externalId) <= 1224",
            "externalId.matches('^[A-Za-z0-9_+=,.@:/-]+$')",
        ],
        "externalId",
    );
    rule_with(
        &policy,
        &[
            "sessionDurationSeconds >= 900",
            "sessionDurationSeconds <= 43200",
        ],
        "sessionDurationSeconds",
    );
}

/// An ec2 Provider is not exempt from the Secret-read authorization: that
/// policy is class-independent and fires on any `credentialsRef`.
#[test]
fn credentialsref_authorization_covers_ec2() {
    let policy = only_policy(CREDENTIALSREF_AUTHORIZATION);
    let text = serde_json::to_string(&policy).expect("json");
    assert!(!text.contains("ec2"), "the policy must not scope by class");
    rule_with(
        &policy,
        &["!has(object.spec.connection.credentialsRef)"],
        "credentialsRef",
    );
}

/// azure is one of the classes that must speak https, and plain http is
/// refused for every class.
#[test]
fn azure_with_an_http_endpoint_is_refused() {
    let policy = only_policy(PROVIDER_CONNECTION);
    let expression = rule_with(
        &policy,
        &["object.spec.connection.endpoint.startsWith('https://')"],
        "https://",
    );
    assert!(
        expression.contains("['vsphere', 'proxmox', 'azure', 'ec2', 'lambda-microvms']"),
        "{expression}"
    );
    rule_with(
        &policy,
        &["!object.spec.connection.endpoint.startsWith('http://')"],
        "plain http",
    );
}

/// The `azure` block on any other class is refused.
#[test]
fn a_non_azure_provider_with_an_azure_block_is_refused() {
    rule_with(
        &only_policy(PROVIDER_CONNECTION),
        &[
            "object.spec.providerClassRef.name == 'azure'",
            "|| !has(object.spec.connection.azure)",
        ],
        "only valid for azure",
    );
}

/// The variables the token-destination rules read are what they claim to
/// be: the class, the endpoint, and the authority or '' when unset.
#[test]
fn the_azure_variables_read_the_right_fields() {
    let policy = only_policy(PROVIDER_CONNECTION);
    let vars: Vec<(String, String)> = policy["spec"]["variables"]
        .as_array()
        .expect("variables")
        .iter()
        .map(|v| {
            (
                v["name"].as_str().expect("name").to_string(),
                squash(v["expression"].as_str().expect("expression")),
            )
        })
        .collect();
    let get = |n: &str| {
        vars.iter()
            .find(|(name, _)| name == n)
            .map(|(_, e)| e.clone())
            .unwrap_or_else(|| panic!("variable {n}"))
    };
    let crd = squash(PROVIDER_CRD);
    assert!(
        crd.contains("authorityHost:"),
        "the Provider CRD has no authorityHost"
    );
    assert_eq!(
        get("isAzure"),
        "object.spec.providerClassRef.name == 'azure'"
    );
    assert_eq!(get("endpoint"), "object.spec.connection.endpoint");
    assert_eq!(
        get("authority"),
        "has(object.spec.connection.azure) && has(object.spec.connection.azure.authorityHost) ? object.spec.connection.azure.authorityHost : ''"
    );
}

/// The ARM token goes only to a known Resource Manager: the endpoint rule
/// allows exactly the three clouds' endpoints, with and without a trailing
/// slash, and nothing else.
#[test]
fn azure_with_an_endpoint_off_the_allowlist_is_refused() {
    let expression = rule_with(
        &only_policy(PROVIDER_CONNECTION),
        &["!variables.isAzure", "|| variables.endpoint in ["],
        "spec.connection.endpoint",
    );
    let mut got = https_literals(&expression);
    got.sort();
    let mut want: Vec<String> = AZURE_CLOUDS
        .iter()
        .flat_map(|(endpoint, _)| both_spellings(endpoint))
        .collect();
    want.sort();
    assert_eq!(got, want);
}

/// The ServiceAccount token goes only to the login host of the endpoint's
/// own cloud: each endpoint is paired with exactly its authority, and an
/// unset authority is the only other way through.
#[test]
fn azure_with_an_authority_off_the_allowlist_or_unpaired_is_refused() {
    let expression = rule_with(
        &only_policy(PROVIDER_CONNECTION),
        &["!variables.isAzure", "variables.authority in ["],
        "spec.connection.azure.authorityHost",
    );
    let clauses: Vec<&str> = expression.split(" || ").collect();
    assert_eq!(clauses[0], "!variables.isAzure");
    assert_eq!(clauses[1], "variables.authority == ''");
    let pairs = &clauses[2..];
    assert_eq!(pairs.len(), AZURE_CLOUDS.len(), "{clauses:#?}");
    for ((endpoint, authority), clause) in AZURE_CLOUDS.iter().zip(pairs) {
        let [e, e_slash] = both_spellings(endpoint);
        let [a, a_slash] = both_spellings(authority);
        assert_eq!(
            *clause,
            format!(
                "(variables.endpoint in ['{e}', '{e_slash}'] && variables.authority in ['{a}', '{a_slash}'])"
            )
        );
    }
}

/// A valid azure Provider (a known endpoint, its own authority or none, an
/// `azure` block, no `credentialsRef`) passes every rule: each rule that
/// names azure is either scoped to it with an escape for the valid shape,
/// or is one of the class-independent URL checks a known endpoint passes.
#[test]
fn a_valid_azure_provider_meets_every_azure_rule() {
    for (endpoint, _) in AZURE_CLOUDS {
        assert!(endpoint.starts_with("https://"));
        assert!(!endpoint.contains('@') && !endpoint.contains('#'));
    }
    for (expression, _) in validations(&only_policy(PROVIDER_CONNECTION)) {
        if !(expression.contains("'azure'") || expression.contains("variables.")) {
            continue;
        }
        let escapes = [
            "object.spec.providerClassRef.name != 'azure' ||",
            "!variables.isAzure ||",
            "object.spec.providerClassRef.name == 'azure' ||",
            "object.spec.providerClassRef.name in ['cloud-hypervisor', 'azure', 'ec2', 'lambda-microvms'] ||",
            "!(object.spec.providerClassRef.name in ['vsphere', 'proxmox', 'azure', 'ec2', 'lambda-microvms']) ||",
            // The ec2 and lambda-microvms token-destination rules read
            // variables too; they are scoped to their class and do not apply
            // to an azure Provider.
            "!variables.isEc2 ||",
            "!variables.isLambdaMicrovms ||",
        ];
        assert!(
            escapes.iter().any(|e| expression.starts_with(e)),
            "an azure rule without a recognised scope: {expression}"
        );
    }
}

/// The admission allowlist and the binary's cloud table are the same
/// strings: a cloud added to one and not the other would be refused by
/// whichever lags.
#[test]
fn the_admission_allowlist_matches_the_provider_binary() {
    for (endpoint, authority) in AZURE_CLOUDS {
        for url in [endpoint, authority] {
            assert!(
                AZURE_CLOUD_TABLE.contains(&format!("\"{url}\"")),
                "{url} is in the policy but not crates/banlieue-provider-azure/src/cloud.rs"
            );
        }
    }
    assert!(AZURE_CLOUD_TABLE.contains(&format!(
        "AZURE_CLOUDS: [AzureCloud; {}]",
        AZURE_CLOUDS.len()
    )));
}

/// A VMImage with an azure source and `installMode: deferred` is refused;
/// `immediate` (and every other mode) is not mentioned, so it is accepted.
#[test]
fn a_cloud_vmimage_refuses_deferred_install_only() {
    let policy = only_policy(VMIMAGE_CLOUD_INSTALL_MODE);
    let rule = &policy["spec"]["matchConstraints"]["resourceRules"][0];
    assert_eq!(rule["apiGroups"], serde_json::json!(["banlieue.io"]));
    assert_eq!(rule["resources"], serde_json::json!(["vmimages"]));
    assert_eq!(rule["operations"], serde_json::json!(["CREATE", "UPDATE"]));

    let conditions = policy["spec"]["matchConditions"]
        .as_array()
        .expect("matchConditions");
    assert_eq!(conditions.len(), 1);
    let scope = squash(conditions[0]["expression"].as_str().expect("expression"));
    assert_eq!(
        scope,
        "object.spec.sources.exists(s, s.providerClass in ['azure', 'ec2'])"
    );

    let rules = validations(&policy);
    assert_eq!(rules.len(), 2, "{rules:#?}");
    let (expression, message) = &rules[0];
    assert_eq!(
        expression,
        "!has(object.spec.template) || !has(object.spec.template.installMode) || object.spec.template.installMode != 'deferred'"
    );
    assert!(!expression.contains("immediate"), "{expression}");
    assert!(message.contains("deferred"), "{message}");
}

/// `trustedBoot` on an image with an `ec2` source is refused (ADR-0167
/// Decision 5), and only there: an azure-only image is not touched by it.
#[test]
fn an_ec2_vmimage_refuses_trusted_boot() {
    let expression = rule_with(
        &only_policy(VMIMAGE_CLOUD_INSTALL_MODE),
        &[
            "!has(object.spec.trustedBoot)",
            "!object.spec.sources.exists(s, s.providerClass == 'ec2')",
        ],
        "trustedBoot",
    );
    assert!(!expression.contains("azure"), "{expression}");
}

/// The field the rule reads is the CRD's own spelling.
#[test]
fn the_trusted_boot_field_the_policy_names_is_in_the_crd() {
    assert!(
        squash(VMIMAGE_CRD).contains("trustedBoot:"),
        "the trustedBoot field changed; re-check vmimage-cloud-install-mode.yaml"
    );
}

/// The policy compares against the CRD's own spelling of the mode: a value
/// the enum does not contain would make the rule never fire.
#[test]
fn the_install_modes_the_policy_names_are_the_crd_enum() {
    let crd = squash(VMIMAGE_CRD);
    assert!(
        crd.contains("enum: - immediate - deferred - manual"),
        "the installMode enum changed; re-check vmimage-cloud-install-mode.yaml"
    );
}

// ---- ec2: provider-connection.yaml, provider-ec2-governance.yaml, ---------
// ---- provider-attestation-ektrustbundle.yaml ------------------------------

/// ec2 without `connection.ec2` is refused: it names no region or role.
#[test]
fn ec2_without_its_connection_block_is_refused() {
    rule_with(
        &only_policy(PROVIDER_CONNECTION),
        &[
            "object.spec.providerClassRef.name != 'ec2'",
            "|| has(object.spec.connection.ec2)",
        ],
        "spec.connection.ec2",
    );
}

/// The `ec2` block on any other class is refused.
#[test]
fn a_non_ec2_provider_with_an_ec2_block_is_refused() {
    rule_with(
        &only_policy(PROVIDER_CONNECTION),
        &[
            "object.spec.providerClassRef.name == 'ec2'",
            "|| !has(object.spec.connection.ec2)",
        ],
        "only valid for ec2",
    );
}

/// The ec2 variables read the right fields, and the region they splice into
/// a pattern is itself pinned to a safe shape by the CRD schema.
#[test]
fn the_ec2_variables_read_the_right_fields() {
    let policy = only_policy(PROVIDER_CONNECTION);
    let vars: Vec<(String, String)> = policy["spec"]["variables"]
        .as_array()
        .expect("variables")
        .iter()
        .map(|v| {
            (
                v["name"].as_str().expect("name").to_string(),
                squash(v["expression"].as_str().expect("expression")),
            )
        })
        .collect();
    let get = |n: &str| {
        vars.iter()
            .find(|(name, _)| name == n)
            .map(|(_, e)| e.clone())
            .unwrap_or_else(|| panic!("variable {n}"))
    };
    assert_eq!(get("isEc2"), "object.spec.providerClassRef.name == 'ec2'");
    assert_eq!(
        get("region"),
        "has(object.spec.connection.ec2) ? object.spec.connection.ec2.region : ''"
    );
    assert_eq!(
        get("awsSuffix"),
        "variables.region.startsWith('cn-') ? 'amazonaws[.]com[.]cn' : 'amazonaws[.]com'"
    );
    assert_eq!(
        get("sts"),
        "has(object.spec.connection.ec2) && has(object.spec.connection.ec2.stsEndpoint) ? object.spec.connection.ec2.stsEndpoint : ''"
    );
    assert_eq!(
        get("quotas"),
        "has(object.spec.connection.ec2) && has(object.spec.connection.ec2.serviceQuotasEndpoint) ? object.spec.connection.ec2.serviceQuotasEndpoint : ''"
    );
    let crd = squash(PROVIDER_CRD);
    assert!(
        crd.contains("stsEndpoint:"),
        "the Provider CRD has no stsEndpoint"
    );
    assert!(
        crd.contains("serviceQuotasEndpoint:"),
        "the Provider CRD has no serviceQuotasEndpoint"
    );
    assert!(
        crd.contains(banlieue_api::aws::REGION_PATTERN),
        "the Provider CRD does not pin connection.ec2.region's shape"
    );
}

/// The session token goes only to the region's EC2 and Service Quotas (or
/// VPC endpoints of them), and the ServiceAccount token only to the region's
/// STS (or a VPC endpoint of it): anchored, with the service named.
#[test]
fn ec2_token_destinations_are_pinned_to_the_regions_names() {
    let policy = only_policy(PROVIDER_CONNECTION);
    for (fragment, service, field) in [
        (
            "variables.endpoint.matches(",
            "ec2",
            "spec.connection.endpoint",
        ),
        (
            "variables.sts.matches(",
            "sts",
            "spec.connection.ec2.stsEndpoint",
        ),
        (
            "variables.quotas.matches(",
            "servicequotas",
            "spec.connection.ec2.serviceQuotasEndpoint",
        ),
    ] {
        let expression = rule_with(&policy, &["!variables.isEc2", fragment], field);
        for part in [
            format!("'^https://({service}[.]' + variables.region"),
            format!(
                "'|vpce-[0-9a-f]{{17}}-[0-9a-z]{{8}}(-' + variables.region + '[a-z])?[.]{service}[.]' + variables.region + '[.]vpce)[.]'"
            ),
            "+ variables.awsSuffix + '/?$')".to_string(),
        ] {
            assert!(expression.contains(&part), "{part} not in {expression}");
        }
    }
}

/// A valid ec2 Provider passes every rule that names ec2 or reads its
/// variables: each is scoped to ec2 with an escape for the valid shape.
#[test]
fn a_valid_ec2_provider_meets_every_ec2_rule() {
    for (expression, _) in validations(&only_policy(PROVIDER_CONNECTION)) {
        if !(expression.contains("'ec2'") || expression.contains("variables.isEc2")) {
            continue;
        }
        let escapes = [
            "object.spec.providerClassRef.name != 'ec2' ||",
            "!variables.isEc2 ||",
            "object.spec.providerClassRef.name == 'ec2' ||",
            "object.spec.providerClassRef.name in ['cloud-hypervisor', 'azure', 'ec2', 'lambda-microvms'] ||",
            "!(object.spec.providerClassRef.name in ['vsphere', 'proxmox', 'azure', 'ec2', 'lambda-microvms']) ||",
        ];
        assert!(
            escapes.iter().any(|e| expression.starts_with(e)),
            "an ec2 rule without a recognised scope: {expression}"
        );
    }
}

/// The governance policy applies to providers with an ec2 block, and its
/// cap is the one the CRD schema and the Rust check use.
#[test]
fn the_ec2_governance_policy_checks_ec2_blocks_with_the_rust_limits() {
    let policy = only_policy(PROVIDER_EC2_GOVERNANCE);
    let rule = &policy["spec"]["matchConstraints"]["resourceRules"][0];
    assert_eq!(rule["resources"], serde_json::json!(["providers"]));
    assert_eq!(rule["operations"], serde_json::json!(["CREATE", "UPDATE"]));
    let conditions = policy["spec"]["matchConditions"]
        .as_array()
        .expect("matchConditions");
    assert_eq!(
        squash(conditions[0]["expression"].as_str().expect("expression")),
        "has(object.spec.connection.ec2)"
    );
    rule_with(
        &policy,
        &[&format!(
            "size(object.spec.connection.ec2.tags) <= {}",
            banlieue_api::aws::MAX_EXTRA_TAGS
        )],
        "at most",
    );
    // ADR-0186 Decision 1: the keys banlieue sets are refused by name, not
    // every key with the `banlieue-` prefix.
    rule_with(
        &policy,
        &["(?i)^banlieue-(owner-uid|owner-kind|owner-namespace|provider|source-sha256)$"],
        "banlieue-owner-uid",
    );
    assert!(
        !PROVIDER_EC2_GOVERNANCE.contains("'(?i)^banlieue-'"),
        "the whole banlieue- prefix is no longer refused"
    );
    rule_with(&policy, &["(?i)^aws:"], "aws:");
    rule_with(&policy, &["'Name' in"], "Name");
    let characters = format!("matches('{}')", banlieue_api::aws::TAG_CHARACTERS_PATTERN);
    rule_with(&policy, &["size(k) <= 128", &characters], "key");
    rule_with(&policy, &["<= 256", &characters], "value");
}

/// An ekTrustBundle on an ec2 Provider is refused (ADR-0167 Decision 2).
#[test]
fn an_ec2_provider_with_an_ek_trust_bundle_is_refused() {
    rule_with(
        &only_policy(PROVIDER_EK_TRUST_BUNDLE),
        &["object.spec.providerClassRef.name != 'ec2'"],
        "ec2",
    );
}

// ---- provider-jobs.yaml: what a provider identity's Jobs may run ----------

/// The ServiceAccounts a provider's Jobs may run as, sorted, as the policy
/// spells the list.
const JOB_ACCOUNTS: [&str; 4] = [
    "banlieue-azure-publisher",
    "banlieue-ec2-publisher",
    "banlieue-import",
    "banlieue-lambda-microvms-publisher",
];

#[test]
fn the_provider_jobs_policy_matches_job_creates_and_updates_only() {
    let policy = only_policy(PROVIDER_JOBS);
    let rules = policy["spec"]["matchConstraints"]["resourceRules"]
        .as_array()
        .expect("resourceRules");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["apiGroups"], serde_json::json!(["batch"]));
    assert_eq!(rules[0]["resources"], serde_json::json!(["jobs"]));
    assert_eq!(
        rules[0]["operations"],
        serde_json::json!(["CREATE", "UPDATE"])
    );
}

/// The match is on provider ServiceAccounts only: every name the operator or
/// bootstrap gives one starts `banlieue-provider-`, in any namespace.
#[test]
fn the_provider_jobs_policy_matches_provider_service_accounts() {
    let policy = only_policy(PROVIDER_JOBS);
    let conditions = policy["spec"]["matchConditions"]
        .as_array()
        .expect("matchConditions");
    assert_eq!(conditions.len(), 1);
    let expression = squash(conditions[0]["expression"].as_str().expect("expression"));
    assert!(
        expression.contains(
            "request.userInfo.username.matches('^system:serviceaccount:[^:]+:banlieue-provider-"
        ),
        "{expression}"
    );
    // The prefix is the one the provider workloads are named with.
    assert!(
        banlieue_provider_sdk::naming::workload_name("vsphere", "p")
            .starts_with("banlieue-provider-")
    );
}

#[test]
fn the_provider_jobs_policy_pins_the_build_namespace() {
    let policy = only_policy(PROVIDER_JOBS);
    let variables = policy["spec"]["variables"].as_array().expect("variables");
    let build = variables
        .iter()
        .find(|v| v["name"] == "buildNamespace")
        .expect("buildNamespace variable");
    assert_eq!(
        build["expression"].as_str().expect("expression").trim(),
        format!(
            "'{}'",
            banlieue_provider_sdk::defaults::DEFAULT_BUILD_NAMESPACE
        )
    );
    rule_with(
        &policy,
        &["object.metadata.namespace == variables.buildNamespace"],
        "build namespace",
    );
}

/// The allowed identities are exactly the four Job ServiceAccounts, sorted;
/// the provider's own identity is never one of them.
#[test]
fn the_provider_jobs_policy_allows_only_the_job_identities() {
    let policy = only_policy(PROVIDER_JOBS);
    let expression = rule_with(&policy, &["serviceAccountName in"], "serviceAccountName");
    let listed = format!(
        "[{}]",
        JOB_ACCOUNTS
            .iter()
            .map(|a| format!("'{a}'"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert!(expression.contains(&listed), "{expression}");
    let mut sorted = JOB_ACCOUNTS;
    sorted.sort_unstable();
    assert_eq!(sorted, JOB_ACCOUNTS);
    assert!(
        JOB_ACCOUNTS.contains(&banlieue_provider_sdk::defaults::DEFAULT_IMPORT_SERVICE_ACCOUNT)
    );
    assert!(JOB_ACCOUNTS.contains(
        &banlieue_provider_lambda_microvms::reconciler::publish_job::DEFAULT_PUBLISHER_SERVICE_ACCOUNT
    ));
    assert!(!expression.contains("banlieue-provider-"));
}

/// Each restricted-pod rule is present, with a message naming what it checks.
#[test]
fn the_provider_jobs_policy_requires_a_restricted_pod() {
    let policy = only_policy(PROVIDER_JOBS);
    rule_with(
        &policy,
        &["hostNetwork", "hostPID", "hostIPC"],
        "hostNetwork",
    );
    rule_with(&policy, &["runAsNonRoot", "runAsUser == 0"], "runAsNonRoot");
    rule_with(
        &policy,
        &["privileged", "allowPrivilegeEscalation", "capabilities.add"],
        "allowPrivilegeEscalation",
    );
    rule_with(&policy, &["Unconfined"], "seccomp");
    let volumes = rule_with(
        &policy,
        &["persistentVolumeClaim", "emptyDir", "serviceAccountToken"],
        "hostPath",
    );
    assert!(
        !volumes.contains("has(v.hostPath)"),
        "an allowlist, not a denylist"
    );
    rule_with(&policy, &["envFrom", "secretKeyRef"], "Secret");
    // Init containers are checked with the rest.
    let variables = policy["spec"]["variables"].as_array().expect("variables");
    let containers = variables
        .iter()
        .find(|v| v["name"] == "containers")
        .expect("containers variable");
    assert!(
        containers["expression"]
            .as_str()
            .expect("expression")
            .contains("initContainers")
    );
}

/// The identities `ec2machine-attestation-keys.yaml` lets change an
/// `EC2Machine`'s EK public keys (ADR-0167 Decision 1): an EC2 provider's
/// ServiceAccount, in any namespace.
const EC2_PROVIDER_IDENTITY_PATTERN: &str =
    "^system:serviceaccount:[^:]+:banlieue-provider-ec2(-[^:]+)?$";

/// The EK keys are written on the status subresource, so the policy must
/// match it, and only it: a write to the main resource cannot change status
/// on a CRD that serves the subresource.
#[test]
fn the_ec2_attestation_keys_policy_matches_the_status_subresource_on_update() {
    let crd = serde_saphyr::from_str::<Value>(EC2MACHINE_CRD).expect("crd parses");
    for version in crd["spec"]["versions"].as_array().expect("versions") {
        assert!(
            version["subresources"]["status"].is_object(),
            "EC2Machine must serve the status subresource, or status writes bypass the policy"
        );
    }
    let all = docs(EC2_ATTESTATION_KEYS);
    let policies = of_kind(&all, "ValidatingAdmissionPolicy");
    assert_eq!(policies.len(), 1);
    let rules = policies[0]["spec"]["matchConstraints"]["resourceRules"]
        .as_array()
        .expect("rules");
    assert_eq!(rules.len(), 1);
    assert_eq!(
        rules[0]["resources"],
        serde_json::json!(["ec2machines/status"])
    );
    assert_eq!(rules[0]["operations"], serde_json::json!(["UPDATE"]));
}

/// Only an EC2 provider is exempt, and every name the operator or a static
/// install gives one has the shape the pattern matches: `banlieue-provider-ec2`
/// alone, or followed by `-` and more, even when truncated with a hash.
#[test]
fn only_an_ec2_provider_identity_may_change_the_ek_keys() {
    let all = docs(EC2_ATTESTATION_KEYS);
    let policy = of_kind(&all, "ValidatingAdmissionPolicy")[0];
    let conds = policy["spec"]["matchConditions"].as_array().expect("conds");
    assert_eq!(conds.len(), 1, "one exemption");
    let cond = squash(conds[0]["expression"].as_str().expect("expression"));
    assert!(
        cond.contains(&format!(
            "!request.userInfo.username.matches('{EC2_PROVIDER_IDENTITY_PATTERN}')"
        )),
        "the exemption must be exactly the EC2 provider identity pattern: {cond}"
    );

    let static_install = "banlieue-provider-ec2";
    let short = banlieue_provider_sdk::naming::workload_name("ec2", "ec2-cc");
    let long = banlieue_provider_sdk::naming::workload_name("ec2", &"x".repeat(200));
    assert!(
        long.len() <= banlieue_provider_sdk::naming::MAX_NAME_LEN,
        "{long}"
    );
    for generated in [&short, &long] {
        assert!(
            generated.starts_with("banlieue-provider-ec2-") && !generated.contains(':'),
            "{generated} must match the policy's exemption"
        );
    }
    assert!(!static_install.contains(':'));
    // Another backend's provider shares the prefix only up to the class.
    let azure = banlieue_provider_sdk::naming::workload_name("azure", "ec2");
    assert!(!azure.starts_with("banlieue-provider-ec2"), "{azure}");
}

/// The identity `vmimage-enclave-measurements.yaml` lets change a
/// `VMImage`'s enclave measurements (ADR-0187 Decision 4): the image
/// builder's ServiceAccount, in any namespace, matched whole.
const IMAGEBUILDER_IDENTITY_PATTERN: &str = "^system:serviceaccount:[^:]+:banlieue-imagebuilder$";

/// The measurements are written on the status subresource, which every
/// provider may patch, so the policy must match it on update, and the CRD
/// must serve it or a write to the main resource could carry them.
#[test]
fn the_enclave_measurements_policy_matches_the_vmimage_status_subresource_on_update() {
    let crd = serde_saphyr::from_str::<Value>(VMIMAGE_CRD).expect("crd parses");
    for version in crd["spec"]["versions"].as_array().expect("versions") {
        assert!(
            version["subresources"]["status"].is_object(),
            "VMImage must serve the status subresource, or status writes bypass the policy"
        );
        assert!(
            version["schema"]["openAPIV3Schema"]["properties"]["status"]["properties"]
                ["enclaveMeasurements"]
                .is_object(),
            "the CRD must know status.enclaveMeasurements (run make crds)"
        );
    }
    let all = docs(ENCLAVE_MEASUREMENTS);
    let policies = of_kind(&all, "ValidatingAdmissionPolicy");
    assert_eq!(policies.len(), 1);
    let rules = policies[0]["spec"]["matchConstraints"]["resourceRules"]
        .as_array()
        .expect("rules");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["apiGroups"], serde_json::json!(["banlieue.io"]));
    assert_eq!(
        rules[0]["resources"],
        serde_json::json!(["vmimages/status"])
    );
    assert_eq!(rules[0]["operations"], serde_json::json!(["UPDATE"]));
}

/// Only the image builder is exempt, under the name both a static install
/// and the operator give its ServiceAccount.
#[test]
fn only_the_imagebuilder_identity_may_change_the_enclave_measurements() {
    let all = docs(ENCLAVE_MEASUREMENTS);
    let policy = of_kind(&all, "ValidatingAdmissionPolicy")[0];
    let conds = policy["spec"]["matchConditions"].as_array().expect("conds");
    assert_eq!(conds.len(), 1, "one exemption");
    let cond = squash(conds[0]["expression"].as_str().expect("expression"));
    assert!(
        cond.contains(&format!(
            "!request.userInfo.username.matches('{IMAGEBUILDER_IDENTITY_PATTERN}')"
        )),
        "the exemption must be exactly the image builder identity pattern: {cond}"
    );
    let sa = docs(IMAGEBUILDER_SA);
    let account = of_kind(&sa, "ServiceAccount");
    assert_eq!(account.len(), 1);
    assert_eq!(name(account[0]), "banlieue-imagebuilder");
    assert_eq!(
        banlieue_operator::bootstrap::InstallRole::Imagebuilder.name(),
        "banlieue-imagebuilder",
        "the operator's imagebuilder ServiceAccount must match the exemption"
    );
    let (expr, _) = validations(policy)
        .into_iter()
        .next()
        .expect("a validation");
    assert!(expr.contains("enclaveMeasurements"), "{expr}");
}

/// The identities `provider-ec2-hosts-finalizer.yaml` confines to the
/// `banlieue.io/ec2-hosts` finalizer (ADR-0196 Decision 4): every provider
/// ServiceAccount, in any namespace, under any class name.
const PROVIDER_IDENTITY_PATTERN: &str = "^system:serviceaccount:[^:]+:banlieue-provider(-[^:]+)?$";

/// The finalizer is patched on the main resource, so the policy matches it on
/// update, and not the status subresource, which every provider writes for
/// its own conditions. The CRD must serve status, or a main-resource write
/// could carry status too.
#[test]
fn the_ec2_hosts_finalizer_policy_matches_provider_updates_on_the_main_resource() {
    let crd = serde_saphyr::from_str::<Value>(PROVIDER_CRD).expect("crd parses");
    for version in crd["spec"]["versions"].as_array().expect("versions") {
        assert!(
            version["subresources"]["status"].is_object(),
            "Provider must serve the status subresource"
        );
    }
    let policy = only_policy(EC2_HOSTS_FINALIZER_POLICY);
    let rules = policy["spec"]["matchConstraints"]["resourceRules"]
        .as_array()
        .expect("rules");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["apiGroups"], serde_json::json!(["banlieue.io"]));
    assert_eq!(rules[0]["resources"], serde_json::json!(["providers"]));
    assert_eq!(rules[0]["operations"], serde_json::json!(["UPDATE"]));
}

/// Every provider ServiceAccount is matched, not only those whose name holds
/// `ec2`: the name carries the ProviderClass's name, which the install
/// chooses, while the ClusterRole follows the class's backend. Every name the
/// operator (truncated with a hash or not) or a static install gives an EC2
/// provider has the shape the pattern matches; the operator does not.
#[test]
fn the_ec2_hosts_finalizer_policy_matches_every_provider_identity() {
    let policy = only_policy(EC2_HOSTS_FINALIZER_POLICY);
    let conds = policy["spec"]["matchConditions"].as_array().expect("conds");
    assert_eq!(conds.len(), 1, "one match condition");
    let cond = squash(conds[0]["expression"].as_str().expect("expression"));
    assert_eq!(
        cond,
        format!("request.userInfo.username.matches('{PROVIDER_IDENTITY_PATTERN}')"),
        "the match must be exactly the provider identity pattern"
    );

    let static_install = banlieue_operator::bootstrap::InstallRole::Provider("ec2".to_string());
    let long = banlieue_provider_sdk::naming::workload_name("ec2", &"x".repeat(200));
    assert!(
        long.len() <= banlieue_provider_sdk::naming::MAX_NAME_LEN,
        "{long}"
    );
    for generated in [
        static_install.name().to_string(),
        banlieue_provider_sdk::naming::workload_name("ec2", "mac-fleet"),
        banlieue_provider_sdk::naming::workload_name("aws", "mac-fleet"),
        long,
    ] {
        let matched = generated == "banlieue-provider"
            || (generated.starts_with("banlieue-provider-")
                && generated.len() > "banlieue-provider-".len());
        assert!(
            matched && !generated.contains(':'),
            "{generated} must be matched by the policy"
        );
    }
    let operator = banlieue_operator::bootstrap::InstallRole::Operator.name();
    assert!(!operator.starts_with("banlieue-provider"), "{operator}");
}

/// The rules compare spec, labels, annotations and ownerReferences, and allow
/// the finalizer lists to differ only by the provider's own finalizer.
#[test]
fn the_ec2_hosts_finalizer_policy_freezes_everything_but_its_finalizer() {
    let policy = only_policy(EC2_HOSTS_FINALIZER_POLICY);
    let all: Vec<String> = validations(&policy).into_iter().map(|(e, _)| e).collect();
    let joined = all.join(" ");
    for field in [
        "object.spec == oldObject.spec",
        "object.metadata.labels",
        "object.metadata.annotations",
        "object.metadata.ownerReferences",
        "object.metadata.finalizers",
    ] {
        assert!(joined.contains(field), "no rule reads {field}");
    }
    let finalizers = all
        .iter()
        .find(|e| e.contains("metadata.finalizers"))
        .expect("a finalizer rule");
    assert!(
        finalizers.contains(&format!(
            "'{}'",
            banlieue_api::banlieue::EC2_HOSTS_FINALIZER
        )),
        "{finalizers}"
    );
    assert!(!joined.contains("status"), "status is not writable here");
}

/// The EC2 provider's ClusterRole grants `patch` (not `update`) on Providers,
/// for the finalizer only, and nothing on `providers/finalizers`.
#[test]
fn the_ec2_provider_patches_providers_only_for_its_finalizer() {
    let role = serde_saphyr::from_str::<Value>(PROVIDER_EC2_CLUSTER_ROLE).expect("role parses");
    let mut verbs: Vec<String> = Vec::new();
    for rule in role["rules"].as_array().expect("rules") {
        let resources = rule["resources"].as_array().expect("resources");
        assert!(
            !resources.contains(&serde_json::json!("providers/finalizers")),
            "no providers/finalizers"
        );
        if rule["apiGroups"] == serde_json::json!(["banlieue.io"])
            && resources.contains(&serde_json::json!("providers"))
        {
            for verb in rule["verbs"].as_array().expect("verbs") {
                verbs.push(verb.as_str().expect("verb").to_string());
            }
        }
    }
    verbs.sort();
    assert_eq!(verbs, ["get", "list", "patch", "watch"]);
    assert!(
        PROVIDER_EC2_CLUSTER_ROLE.contains("provider-ec2-hosts-finalizer.yaml"),
        "the grant must point at the policy that confines it"
    );
}

/// The admission limit on an Azure machine's user data is the one
/// `AzureVirtualMachineSpec::validate` enforces (ADR-0164 Decision 5),
/// counted in bytes, on both kinds that carry it inline.
#[test]
fn the_azure_custom_data_limit_matches_the_spec_validation() {
    use banlieue_api::infrastructure::azure_virtual_machine::MAX_USER_DATA_BYTES;
    let all = docs(AZURE_CUSTOM_DATA);
    let policies = of_kind(&all, "ValidatingAdmissionPolicy");
    assert_eq!(policies.len(), 1);
    let policy = policies[0];
    let resources = &policy["spec"]["matchConstraints"]["resourceRules"][0]["resources"];
    assert_eq!(
        resources,
        &serde_json::json!(["azurevirtualmachines", "azurevirtualmachinetemplates"])
    );
    let validations = policy["spec"]["validations"]
        .as_array()
        .expect("validations");
    let limit = format!("<= {MAX_USER_DATA_BYTES}");
    for path in ["object.spec.userData", "object.spec.template.spec.userData"] {
        let sized = format!("bytes({path}).size() {limit}");
        assert!(
            validations
                .iter()
                .any(|v| v["expression"].as_str().is_some_and(|e| e.contains(&sized))),
            "no rule `{sized}`"
        );
    }
}

// ---- lambda-microvms (ADR-0169): provider-connection.yaml and its own ---

/// lambda-microvms without `connection.lambdaMicrovms`, with a
/// `credentialsRef`, or the block on another class: refused.
#[test]
fn lambda_microvms_class_requirements_are_in_the_connection_policy() {
    let policy = only_policy(PROVIDER_CONNECTION);
    rule_with(
        &policy,
        &[
            "object.spec.providerClassRef.name != 'lambda-microvms'",
            "|| has(object.spec.connection.lambdaMicrovms)",
        ],
        "spec.connection.lambdaMicrovms",
    );
    rule_with(
        &policy,
        &[
            "object.spec.providerClassRef.name != 'lambda-microvms'",
            "!has(object.spec.connection.credentialsRef)",
        ],
        "credentialsRef",
    );
    rule_with(
        &policy,
        &[
            "object.spec.providerClassRef.name == 'lambda-microvms'",
            "|| !has(object.spec.connection.lambdaMicrovms)",
        ],
        "only valid for lambda-microvms",
    );
}

/// Every endpoint of a lambda-microvms Provider is pinned to the region's
/// own name for its service, anchored.
#[test]
fn lambda_microvms_token_destinations_are_pinned_to_the_regions_names() {
    let policy = only_policy(PROVIDER_CONNECTION);
    for (fragment, service, field) in [
        (
            "variables.endpoint.matches(",
            "lambda",
            "spec.connection.endpoint",
        ),
        (
            "variables.lmvmSts.matches(",
            "sts",
            "spec.connection.lambdaMicrovms.stsEndpoint",
        ),
        (
            "variables.lmvmQuotas.matches(",
            "servicequotas",
            "spec.connection.lambdaMicrovms.serviceQuotasEndpoint",
        ),
    ] {
        let expression = rule_with(&policy, &["!variables.isLambdaMicrovms", fragment], field);
        for part in [
            format!("'^https://({service}[.]' + variables.lmvmRegion"),
            format!(
                "'|vpce-[0-9a-f]{{17}}-[0-9a-z]{{8}}(-' + variables.lmvmRegion + '[a-z])?[.]{service}[.]' + variables.lmvmRegion + '[.]vpce)[.]'"
            ),
            "+ variables.lmvmSuffix + '/?$')".to_string(),
        ] {
            assert!(expression.contains(&part), "{part} not in {expression}");
        }
    }
}

/// The governance policy applies to providers with a lambdaMicrovms block,
/// with the limits the CRD schema and the Rust checks use.
#[test]
fn the_lambda_microvms_governance_policy_uses_the_rust_limits() {
    let policy = only_policy(LAMBDA_GOVERNANCE);
    let rule = &policy["spec"]["matchConstraints"]["resourceRules"][0];
    assert_eq!(rule["resources"], serde_json::json!(["providers"]));
    assert_eq!(rule["operations"], serde_json::json!(["CREATE", "UPDATE"]));
    let conditions = policy["spec"]["matchConditions"]
        .as_array()
        .expect("matchConditions");
    assert_eq!(
        squash(conditions[0]["expression"].as_str().expect("expression")),
        "has(object.spec.connection.lambdaMicrovms)"
    );
    rule_with(
        &policy,
        &[&format!(
            "maxIdleSeconds >= {}",
            banlieue_api::banlieue::MIN_LAMBDA_MICROVM_MAX_IDLE_SECONDS
        )],
        "maxIdleSeconds",
    );
    rule_with(
        &policy,
        &[&format!(
            "size(variables.lmvm.extraTags) <= {}",
            banlieue_api::aws::MAX_EXTRA_TAGS
        )],
        "at most",
    );
    let sizes = banlieue_api::infrastructure::LAMBDA_MICROVM_SIZES_MIB
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ");
    rule_with(&policy, &[&format!("m.size in [{sizes}]")], "instanceSizes");
    rule_with(&policy, &["m.perZone"], "perZone");
    rule_with(
        &policy,
        &[
            &format!(
                "'{}' in c.target",
                banlieue_api::banlieue::LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY
            ),
            banlieue_api::aws::REGIONAL_ARN_PATTERN,
        ],
        "networkConnectorArn",
    );
    rule_with(&policy, &["publisher.buildRoleArn"], "buildRoleArn");
}

/// The machine policy covers the machine and its template, with the limits
/// the Rust check uses.
#[test]
fn the_lambda_microvm_machine_policy_uses_the_rust_limits() {
    use banlieue_api::infrastructure::{
        LAMBDA_MICROVM_MAX_RUN_HOOK_PAYLOAD_CHARS, LAMBDA_MICROVM_SIZES_MIB,
        lambda_microvm_machine::{MAX_MAXIMUM_DURATION_SECONDS, MIN_MAXIMUM_DURATION_SECONDS},
    };
    let policy = only_policy(LAMBDA_MACHINE_SPEC);
    let rule = &policy["spec"]["matchConstraints"]["resourceRules"][0];
    assert_eq!(
        rule["apiGroups"],
        serde_json::json!(["infrastructure.banlieue.io"])
    );
    assert_eq!(
        rule["resources"],
        serde_json::json!(["lambdamicrovmmachines", "lambdamicrovmmachinetemplates"])
    );
    rule_with(
        &policy,
        &[&format!(
            "size(variables.spec.runHookPayload) <= {LAMBDA_MICROVM_MAX_RUN_HOOK_PAYLOAD_CHARS}"
        )],
        "runHookPayload",
    );
    rule_with(
        &policy,
        &[
            &format!("maximumDurationSeconds >= {MIN_MAXIMUM_DURATION_SECONDS}"),
            &format!("maximumDurationSeconds <= {MAX_MAXIMUM_DURATION_SECONDS}"),
        ],
        "maximumDurationSeconds",
    );
    let sizes = LAMBDA_MICROVM_SIZES_MIB
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    rule_with(&policy, &[&format!("in [{sizes}]")], "spec.size");
    rule_with(&policy, &["'PoweredOff'"], "PoweredOff");
    rule_with(&policy, &["c.defaultRoute"], "default route");
}

/// The VMImage policy pins a build context the way the Rust check does, and
/// refuses the vTPM features with a lambda-microvms source.
#[test]
fn the_lambda_microvms_vmimage_policy_pins_build_contexts() {
    let policy = only_policy(LAMBDA_VMIMAGE);
    rule_with(&policy, &["['BuildContext', 'Template']"], "BuildContext");
    rule_with(
        &policy,
        &[banlieue_api::aws::MICROVM_IMAGE_ARN_PATTERN],
        "ARN",
    );
    rule_with(
        &policy,
        &["@sha256:[0-9a-f]{64}$", "has(s.checksum)"],
        "pinned",
    );
    rule_with(&policy, &["!has(s.importFrom)"], "importFrom");
    rule_with(&policy, &["!has(object.spec.trustedBoot)"], "trustedBoot");
    rule_with(
        &policy,
        &["!has(object.spec.firstBootSealing)"],
        "firstBootSealing",
    );
    let crd = squash(VMIMAGE_CRD);
    for field in ["microvm:", "baseImageVersion:", "BuildContext"] {
        assert!(crd.contains(field), "the VMImage CRD has no {field}");
    }
}
