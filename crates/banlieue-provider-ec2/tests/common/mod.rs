// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! What the EC2 e2e suites share: settings from the environment, the
//! fixture's preconditions, polling, and a **read-only** observer of the AWS
//! account that checks what the provider did from outside it.
//!
//! The observer is deliberately not the provider's identity. The system
//! under test runs as production runs it (the operator's workload, its
//! projected ServiceAccount token, its role); the observer only reads, with
//! credentials the person running the suite supplies, and needs actions the
//! provider's role does not hold (`ec2:DescribeVolumes`, for one). Its
//! calls: `DescribeInstances`, `DescribeVolumes`, `GetConsoleOutput` and
//! `GetInstanceTpmEkPub`. It never creates, changes or deletes anything.
//!
//! **Cost guard** (ADR-0158 Decision 8). Every suite calls
//! [`Fixture::refuse_leftovers`] right after [`Fixture::load`], before it
//! creates anything: the instances and volumes an earlier run of the same
//! suite could have left are listed by the tags the suite itself sets (the
//! `Provider`'s `banlieue-provider` tag, and a `Name` tag starting with the
//! suite's run prefix, [`run_pattern`]), and the run fails naming each one.
//! Nothing found is deleted: it was not this run's.

// Each test binary compiles this module in full but uses only part of it.
#![allow(dead_code)]

pub mod enclave;
pub mod nitro;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use banlieue_api::banlieue::provider::RAW_EC2_ENCLAVE_VM_CLASSES;
use banlieue_api::banlieue::{Architecture, OsFamily, Provider, VMClass, VMImage, VirtualMachine};
use banlieue_api::infrastructure::EC2Machine;
use banlieue_aws::api::Ec2Api;
use banlieue_aws::instance::{Ec2Request, EkKeyType};
use banlieue_aws::publish::Ec2ImageApi;
use banlieue_aws::tags::{TAG_NAME, TAG_OWNER_UID, tag_filter_name};
use banlieue_aws::types::{Instance, InstanceState, to_pem_spki};
use banlieue_aws::{
    CredentialSource, Ec2Client, StaticSource, WebIdentityConfig, WebIdentitySource,
};
use banlieue_cloud::leftovers::{Leftover, ensure_none_left, still_held};
use banlieue_provider_ec2::enclave_console::{EnclaveReport, latest_enclave_report};
use banlieue_provider_ec2::reconciler::provider::{
    KEY_ZONE, RAW_KEY_AMD64_VM_CLASSES, RAW_KEY_ARM64_VM_CLASSES, RAW_KEY_TPM_VM_CLASSES,
    RAW_KEY_VM_CLASSES,
};
use k8s_openapi::NamespaceResourceScope;
use k8s_openapi::api::core::v1::ConfigMap;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::Client;
use kube::api::{Api, PostParams};
use kube::config::KubeConfigOptions;
use serde_json::json;

// ---------------------------------------------------------------------------
// Environment
// ---------------------------------------------------------------------------

/// Optional: the kubeconfig context to use; unset uses the current one.
pub const ENV_KUBE_CONTEXT: &str = "BANLIEUE_E2E_KUBE_CONTEXT";
/// Required: the `ec2` `Provider` under test.
pub const ENV_PROVIDER: &str = "BANLIEUE_E2E_PROVIDER";
/// Optional: the `Provider`'s namespace, default [`DEFAULT_NAMESPACE`].
pub const ENV_PROVIDER_NAMESPACE: &str = "BANLIEUE_E2E_PROVIDER_NAMESPACE";
/// Optional: where the test's objects go, default the `Provider`'s
/// namespace (a tenant namespace needs a shared `Provider`, ADR-0133).
pub const ENV_NAMESPACE: &str = "BANLIEUE_E2E_NAMESPACE";
/// Required: a `VMImage` ready for the `Provider`.
pub const ENV_IMAGE: &str = "BANLIEUE_E2E_IMAGE";
/// Required: a `VMClass` the `Provider` maps to an instance type.
pub const ENV_CLASS: &str = "BANLIEUE_E2E_CLASS";
/// Required by the sealed pool: a `tpmEnabled` `VMClass` on a NitroTPM type.
pub const ENV_TPM_CLASS: &str = "BANLIEUE_E2E_TPM_CLASS";
/// Required by the enclave suites: a `VMImage` with `spec.enclaveImage`,
/// measured (`status.enclaveMeasurements`) and ready for the `Provider`.
pub const ENV_ENCLAVE_IMAGE: &str = "BANLIEUE_E2E_ENCLAVE_IMAGE";
/// Required by the stopped-enclave suite: a `VMImage` like
/// [`ENV_ENCLAVE_IMAGE`]'s whose EIF exits on its own a while after it
/// started (the contract is in `tests/e2e_enclave_stopped.rs`).
pub const ENV_ENCLAVE_STOPPING_IMAGE: &str = "BANLIEUE_E2E_ENCLAVE_STOPPING_IMAGE";
/// Required by the enclave machine and pool suites: a `nitroEnclave`
/// `VMClass` the `Provider` lists in `enclaveVmClasses`.
pub const ENV_ENCLAVE_CLASS: &str = "BANLIEUE_E2E_ENCLAVE_CLASS";
/// Required by the enclave refusal suite: a `nitroEnclave` `VMClass` the
/// `Provider` maps to an instance type without Nitro Enclaves (offered in
/// `vmClasses`, absent from `enclaveVmClasses`).
pub const ENV_ENCLAVE_UNSUPPORTED_CLASS: &str = "BANLIEUE_E2E_ENCLAVE_UNSUPPORTED_CLASS";
/// Zone names, comma-separated. Required (two of them) by the pool suites;
/// optional for the machine suites, where it narrows placement.
pub const ENV_ZONES: &str = "BANLIEUE_E2E_ZONES";
/// Optional: a user-data file. It must contain [`MARKER_PLACEHOLDER`], which
/// is replaced with the run's marker.
pub const ENV_USER_DATA: &str = "BANLIEUE_E2E_USER_DATA";
/// Optional: create claims as this user (impersonation), so a cluster
/// running the claim subject policy checks a real subject.
pub const ENV_CLAIM_AS: &str = "BANLIEUE_E2E_CLAIM_AS";
/// Optional: the claim subject's raw `id`.
pub const ENV_SUBJECT_ID: &str = "BANLIEUE_E2E_SUBJECT_ID";
/// Optional: the claim subject's `issuer`.
pub const ENV_ISSUER: &str = "BANLIEUE_E2E_ISSUER";

/// The observer's credentials: either a web identity (these two plus the
/// region, which comes from the `Provider`) ...
const ENV_ROLE_ARN: &str = "AWS_ROLE_ARN";
const ENV_TOKEN_FILE: &str = "AWS_WEB_IDENTITY_TOKEN_FILE";
/// ... or an operator's temporary session (all three).
const ENV_ACCESS_KEY_ID: &str = "AWS_ACCESS_KEY_ID";
const ENV_SECRET_ACCESS_KEY: &str = "AWS_SECRET_ACCESS_KEY";
const ENV_SESSION_TOKEN: &str = "AWS_SESSION_TOKEN";
/// Must match the `Provider`'s region when set.
const ENV_REGION: &str = "AWS_REGION";
/// The observer's STS session name when it assumes a role.
const OBSERVER_SESSION_NAME: &str = "banlieue-e2e-observer";

pub const DEFAULT_NAMESPACE: &str = "banlieue-system";
/// Claim subject when [`ENV_SUBJECT_ID`] is unset.
const DEFAULT_SUBJECT_ID: &str = "e2e-subject-0c3b7f2e";
/// Claim issuer when [`ENV_ISSUER`] is unset: the policy's shipped
/// placeholder allowlist entry.
const DEFAULT_ISSUER: &str = "https://issuer.example.com";
/// The text a user-data file carries where the run's marker goes.
pub const MARKER_PLACEHOLDER: &str = "BANLIEUE_E2E_MARKER";
/// The `providerClassRef` the EC2 provider serves.
const EC2_PROVIDER_CLASS: &str = "ec2";
const USER_DATA_KEY: &str = "user-data";
const LIST_SEPARATOR: char = ',';

/// The environment variable `name`, or a panic naming it and the suite's
/// module docs. Read every required variable before touching the cluster,
/// so a run with nothing set fails at once and says what is missing.
pub fn required(name: &str) -> String {
    let suite = module_path!().split("::").next().unwrap_or_default();
    optional(name)
        .unwrap_or_else(|| panic!("{name} is not set; see the module docs of tests/{suite}.rs"))
}

/// The environment variable `name` when set and not blank.
pub fn optional(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// [`ENV_ZONES`] as a list; empty when unset.
pub fn zones_from_env() -> Vec<String> {
    optional(ENV_ZONES)
        .map(|z| {
            z.split(LIST_SEPARATOR)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Fails unless the observer has credentials, before anything else runs.
pub fn require_observer_credentials() {
    if optional(ENV_ROLE_ARN).is_some() && optional(ENV_TOKEN_FILE).is_some() {
        return;
    }
    let missing: Vec<&str> = [ENV_ACCESS_KEY_ID, ENV_SECRET_ACCESS_KEY, ENV_SESSION_TOKEN]
        .into_iter()
        .filter(|n| optional(n).is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "the AWS observer has no credentials: set {ENV_ROLE_ARN} and {ENV_TOKEN_FILE}, \
         or all of {ENV_ACCESS_KEY_ID}, {ENV_SECRET_ACCESS_KEY} and {ENV_SESSION_TOKEN} \
         (missing: {}). It needs ec2:DescribeInstances, ec2:DescribeVolumes, \
         ec2:GetConsoleOutput and ec2:GetInstanceTpmEkPub, nothing else.",
        missing.join(", ")
    );
}

/// What every EC2 suite's object names start with. A machine's instance
/// and volumes carry its name as their `Name` tag.
const RUN_NAME_PREFIX: &str = "e2e-ec2";
/// EC2's filter wildcard for any run of characters.
const FILTER_WILDCARD: &str = "*";

/// A name prefix unique to this run, so a run removes exactly its own
/// objects.
pub fn run_prefix(label: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after the epoch")
        .subsec_nanos();
    format!(
        "{RUN_NAME_PREFIX}-{label}-{:x}{nanos:x}",
        std::process::id()
    )
}

/// The EC2 tag filter value that matches every run of the suite `label`:
/// any [`run_prefix`] of that label (`e2e-ec2-<label>-*`).
pub fn run_pattern(label: &str) -> String {
    format!("{RUN_NAME_PREFIX}-{label}-{FILTER_WILDCARD}")
}

// ---------------------------------------------------------------------------
// Waiting
// ---------------------------------------------------------------------------

/// Poll `check` every `poll` until it returns `Some`, printing the wait as
/// it starts and ends, or panic naming `what`.
pub async fn wait_for<T, F, Fut>(poll: Duration, what: &str, timeout: Duration, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let start = Instant::now();
    eprintln!("  ... {what}");
    loop {
        if let Some(v) = check().await {
            eprintln!("  ok {what} ({}s)", start.elapsed().as_secs());
            return v;
        }
        assert!(
            start.elapsed() < timeout,
            "timed out after {}s waiting for: {what}",
            timeout.as_secs()
        );
        tokio::time::sleep(poll).await;
    }
}

/// [`wait_for`] that returns `None` on timeout instead of panicking:
/// teardown must finish its remaining steps even when one times out.
pub async fn wait_for_opt<T, F, Fut>(
    poll: Duration,
    what: &str,
    timeout: Duration,
    mut check: F,
) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let start = Instant::now();
    loop {
        if let Some(v) = check().await {
            eprintln!("  ok {what} ({}s)", start.elapsed().as_secs());
            return Some(v);
        }
        if start.elapsed() >= timeout {
            eprintln!("  !! timed out after {}s: {what}", timeout.as_secs());
            return None;
        }
        tokio::time::sleep(poll).await;
    }
}

/// Whether the condition of type `kind` is `True`.
pub fn condition_true(conditions: &[Condition], kind: &str) -> bool {
    conditions
        .iter()
        .any(|c| c.type_ == kind && c.status == "True")
}

// ---------------------------------------------------------------------------
// The cluster
// ---------------------------------------------------------------------------

/// The kubeconfig: [`ENV_KUBE_CONTEXT`]'s context when set, else the usual
/// inference (`KUBECONFIG`, `~/.kube/config`, in-cluster).
pub async fn kube_config() -> kube::Config {
    if let Some(context) = optional(ENV_KUBE_CONTEXT) {
        let options = KubeConfigOptions {
            context: Some(context.clone()),
            ..KubeConfigOptions::default()
        };
        return kube::Config::from_kubeconfig(&options)
            .await
            .unwrap_or_else(|e| panic!("kubeconfig context {context}: {e}"));
    }
    kube::Config::infer()
        .await
        .unwrap_or_else(|e| panic!("no kubeconfig: set KUBECONFIG or {ENV_KUBE_CONTEXT}: {e}"))
}

/// What every suite needs: a reachable cluster, a `Ready` `ec2` `Provider`,
/// an image ready for it, a class it maps, and the observer.
pub struct Fixture {
    pub config: kube::Config,
    pub client: Client,
    pub provider: Provider,
    pub provider_name: String,
    pub provider_namespace: String,
    /// Where this run's objects go.
    pub namespace: String,
    pub image: String,
    pub class: String,
    /// The zones to place in (may be empty for the machine suites).
    pub zones: Vec<String>,
    /// The `Provider`'s failure domains for [`Self::zones`], same order.
    pub failure_domains: Vec<String>,
    pub observer: Observer,
}

impl Fixture {
    /// Read the settings (failing at once on a missing one), then check the
    /// cluster's side of the fixture and fail in seconds, not at a timeout.
    ///
    /// `class_var` names the variable holding the class (so the sealed pool
    /// can use [`ENV_TPM_CLASS`]); `min_zones` is how many zones the suite
    /// needs in [`ENV_ZONES`].
    pub async fn load(class_var: &str, min_zones: usize) -> Self {
        Self::load_with(ENV_IMAGE, class_var, min_zones).await
    }

    /// [`Self::load`] with the image read from `image_var` (so the enclave
    /// suites can use [`ENV_ENCLAVE_IMAGE`]). An image read from
    /// [`ENV_ENCLAVE_IMAGE`] or [`ENV_ENCLAVE_STOPPING_IMAGE`] must declare
    /// an `enclaveImage` and carry its measurements. The class must run the
    /// image's architecture in every named zone. A class read from
    /// [`ENV_ENCLAVE_CLASS`] or [`ENV_ENCLAVE_UNSUPPORTED_CLASS`] must set
    /// `nitroEnclave`; one from [`ENV_ENCLAVE_CLASS`] must be listed in each
    /// zone's `enclaveVmClasses`.
    pub async fn load_with(image_var: &str, class_var: &str, min_zones: usize) -> Self {
        let provider_name = required(ENV_PROVIDER);
        let image = required(image_var);
        let class = required(class_var);
        let zones = zones_from_env();
        assert!(
            zones.len() >= min_zones,
            "{ENV_ZONES} must name at least {min_zones} zone(s), comma-separated \
             (got {zones:?}); see the module docs"
        );
        require_observer_credentials();
        let provider_namespace =
            optional(ENV_PROVIDER_NAMESPACE).unwrap_or_else(|| DEFAULT_NAMESPACE.to_string());
        let namespace = optional(ENV_NAMESPACE).unwrap_or_else(|| provider_namespace.clone());

        let config = kube_config().await;
        let client = Client::try_from(config.clone()).expect("a client from the kubeconfig");

        let provider = Api::<Provider>::namespaced(client.clone(), &provider_namespace)
            .get_opt(&provider_name)
            .await
            .unwrap_or_else(|e| {
                panic!("reading Provider {provider_namespace}/{provider_name}: {e}")
            })
            .unwrap_or_else(|| {
                panic!(
                    "Provider {provider_name} not found in {provider_namespace}; set \
                     {ENV_PROVIDER_NAMESPACE}"
                )
            });
        assert_eq!(
            provider.spec.provider_class_ref.name, EC2_PROVIDER_CLASS,
            "Provider {provider_name} is not of class {EC2_PROVIDER_CLASS}"
        );
        let ec2 = provider
            .spec
            .connection
            .ec2
            .clone()
            .unwrap_or_else(|| panic!("Provider {provider_name} has no connection.ec2"));
        assert!(
            provider
                .status
                .as_ref()
                .is_some_and(|st| condition_true(&st.conditions, "Ready")),
            "Provider {provider_name} is not Ready; these suites test machines and pools, \
             not the install"
        );

        let vmimage = Api::<VMImage>::all(client.clone())
            .get(&image)
            .await
            .unwrap_or_else(|e| panic!("VMImage {image}: {e}"));
        assert!(
            vmimage.status.as_ref().is_some_and(|st| st
                .per_provider
                .iter()
                .any(|r| r.provider_name == provider_name && r.ready)),
            "VMImage {image} is not ready for Provider {provider_name}"
        );
        if image_var == ENV_ENCLAVE_IMAGE || image_var == ENV_ENCLAVE_STOPPING_IMAGE {
            let declared = vmimage.spec.enclave_image.as_deref().unwrap_or_else(|| {
                panic!("VMImage {image} ({image_var}) declares no spec.enclaveImage")
            });
            let measured = vmimage
                .status
                .as_ref()
                .and_then(|st| st.enclave_measurements.as_ref())
                .map(|m| m.image.as_str());
            assert_eq!(
                measured,
                Some(declared),
                "VMImage {image} ({image_var}): status.enclaveMeasurements is not for its \
                 spec.enclaveImage"
            );
        }
        let vmclass = Api::<VMClass>::all(client.clone())
            .get(&class)
            .await
            .unwrap_or_else(|e| panic!("VMClass {class}: {e}"));
        if class_var == ENV_TPM_CLASS {
            assert!(
                vmclass.spec.tpm_enabled,
                "VMClass {class} ({ENV_TPM_CLASS}) is not tpmEnabled"
            );
        }
        if class_var == ENV_ENCLAVE_CLASS || class_var == ENV_ENCLAVE_UNSUPPORTED_CLASS {
            assert!(
                vmclass.spec.nitro_enclave.is_some(),
                "VMClass {class} ({class_var}) does not set nitroEnclave"
            );
        }

        let offered_key = if class_var == ENV_ENCLAVE_CLASS {
            RAW_EC2_ENCLAVE_VM_CLASSES
        } else if vmclass.spec.tpm_enabled {
            RAW_KEY_TPM_VM_CLASSES
        } else {
            RAW_KEY_VM_CLASSES
        };
        let failure_domains = failure_domains_for(&provider, &zones, &class, offered_key);
        // The scheduler refuses the pair too, but a suite would only see that
        // as a timeout.
        for fd in provider
            .status
            .iter()
            .flat_map(|st| &st.failure_domains)
            .filter(|f| failure_domains.contains(&f.name))
        {
            if let Some(miss) = architecture_miss(
                &fd.attributes.raw,
                &class,
                &vmimage.spec.architecture,
                &vmimage.spec.os_family,
            ) {
                panic!("VMImage {image} on failure domain {}: {miss}", fd.name);
            }
        }
        let observer = Observer::new(&ec2.region);
        eprintln!(
            "  ok Provider {provider_namespace}/{provider_name} Ready ({}), VMImage {image} \
             ready, VMClass {class}; objects in {namespace}; zones {zones:?}",
            ec2.region
        );
        Self {
            config,
            client,
            provider,
            provider_name,
            provider_namespace,
            namespace,
            image,
            class,
            zones,
            failure_domains,
            observer,
        }
    }

    /// The `banlieue-provider` tag value of everything the `Provider` under
    /// test creates: `<namespace>.<name>`.
    pub fn provider_tag(&self) -> String {
        format!("{}.{}", self.provider_namespace, self.provider_name)
    }

    /// The cost guard (ADR-0158 Decision 8): fails, naming each one, when
    /// an earlier run of the suite `label` left an instance or a volume
    /// (tagged for this `Provider`, `Name` matching [`run_pattern`]). Call
    /// it before the run creates anything. Never deletes what it finds.
    pub async fn refuse_leftovers(&self, suite: &str, label: &str) {
        let found = self
            .observer
            .leftovers(&self.provider_tag(), label)
            .await
            .unwrap_or_else(|e| panic!("{suite}: listing what an earlier run left: {e}"));
        refuse(suite, &leftover_marker(&self.provider_tag(), label), &found);
    }

    /// An API for this run's namespace.
    pub fn api<K>(&self) -> Api<K>
    where
        K: kube::Resource<Scope = NamespaceResourceScope>,
        <K as kube::Resource>::DynamicType: Default,
    {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    /// The client claims are created with: [`ENV_CLAIM_AS`] impersonated
    /// when set. Reads, deletes and teardown stay on the main client.
    pub fn claim_client(&self) -> Client {
        let Some(user) = optional(ENV_CLAIM_AS) else {
            return self.client.clone();
        };
        let mut config = self.config.clone();
        config.auth_info.impersonate = Some(user);
        Client::try_from(config).expect("impersonating client")
    }

    /// The claim subject, from the environment or the placeholder.
    pub fn subject(&self) -> serde_json::Value {
        json!({
            "issuer": optional(ENV_ISSUER).unwrap_or_else(|| DEFAULT_ISSUER.into()),
            "id": optional(ENV_SUBJECT_ID).unwrap_or_else(|| DEFAULT_SUBJECT_ID.into()),
        })
    }

    /// `spec.placement` for a VM or a pool template: this `Provider`'s
    /// failure domains for the chosen zones, or all of this `Provider`'s
    /// when no zone was named.
    pub fn placement(&self) -> serde_json::Value {
        let names: Vec<String> = if self.failure_domains.is_empty() {
            self.provider
                .status
                .as_ref()
                .map(|st| st.failure_domains.iter().map(|f| f.name.clone()).collect())
                .unwrap_or_default()
        } else {
            self.failure_domains.clone()
        };
        assert!(
            !names.is_empty(),
            "Provider {} publishes no failure domain",
            self.provider_name
        );
        json!({
            "failureDomainSelector": {
                "matchExpressions": [
                    { "key": "name", "operator": "In", "values": names }
                ]
            }
        })
    }

    /// The zone name of the `Provider`'s failure domain `fd`.
    pub fn zone_of(&self, fd: &str) -> Option<String> {
        self.provider
            .status
            .as_ref()?
            .failure_domains
            .iter()
            .find(|f| f.name == fd)?
            .labels
            .get(KEY_ZONE)
            .cloned()
    }

    /// Create the user-data ConfigMap `name` with `marker` in it: the file
    /// from [`ENV_USER_DATA`] with [`MARKER_PLACEHOLDER`] replaced, or a
    /// Kairos cloud-config that writes the marker to the serial console.
    pub async fn make_user_data(&self, name: &str, marker: &str) {
        self.make_user_data_from(name, &user_data(marker)).await;
    }

    /// Create the user-data ConfigMap `name` holding `data` as it is, for a
    /// case whose user data is its own.
    pub async fn make_user_data_from(&self, name: &str, data: &str) {
        let cm: ConfigMap = serde_json::from_value(json!({
            "metadata": { "name": name },
            "data": { USER_DATA_KEY: data },
        }))
        .expect("user-data ConfigMap");
        self.api::<ConfigMap>()
            .create(&PostParams::default(), &cm)
            .await
            .unwrap_or_else(|e| panic!("creating ConfigMap {name}: {e}"));
    }

    /// The `EC2Machine` behind a `VirtualMachine`, by its
    /// `status.infrastructureRef`.
    pub async fn machine_of(&self, vm: &str) -> Option<EC2Machine> {
        let v = self.api::<VirtualMachine>().get_opt(vm).await.ok()??;
        let r = v.status?.infrastructure_ref?;
        let ns = r.namespace.unwrap_or_else(|| self.namespace.clone());
        Api::<EC2Machine>::namespaced(self.client.clone(), &ns)
            .get_opt(&r.name)
            .await
            .ok()?
    }
}

/// The `Provider`'s failure domains for `zones`, checking each lists
/// `class` under the raw key `offered_key` (`vmClasses`, `tpmVmClasses` or
/// `enclaveVmClasses`). Fails naming what is there.
fn failure_domains_for(
    provider: &Provider,
    zones: &[String],
    class: &str,
    offered_key: &str,
) -> Vec<String> {
    let fds = provider
        .status
        .as_ref()
        .map(|st| st.failure_domains.clone())
        .unwrap_or_default();
    zones
        .iter()
        .map(|zone| {
            let fd = fds
                .iter()
                .find(|f| f.labels.get(KEY_ZONE) == Some(zone))
                .unwrap_or_else(|| {
                    let have: Vec<_> = fds.iter().filter_map(|f| f.labels.get(KEY_ZONE)).collect();
                    panic!("no failure domain for zone {zone}; the Provider publishes {have:?}")
                });
            let offered = fd
                .attributes
                .raw
                .get(offered_key)
                .cloned()
                .unwrap_or_default();
            assert!(
                offered.split(LIST_SEPARATOR).any(|c| c == class),
                "zone {zone} does not offer VMClass {class} ({offered_key}: {offered:?})"
            );
            fd.name.clone()
        })
        .collect()
}

/// Why `class` cannot run a Linux image of `architecture` in a zone whose
/// raw attributes are `raw`, or `None` when it can, when the provider
/// published no list for that architecture (the scheduler does not judge it
/// then), or when the image is macOS (its classes are in neither list).
pub fn architecture_miss(
    raw: &BTreeMap<String, String>,
    class: &str,
    architecture: &Architecture,
    os_family: &OsFamily,
) -> Option<String> {
    if *os_family == OsFamily::Macos {
        return None;
    }
    let key = match architecture {
        Architecture::Amd64 => RAW_KEY_AMD64_VM_CLASSES,
        Architecture::Arm64 => RAW_KEY_ARM64_VM_CLASSES,
    };
    let listed = raw.get(key)?;
    if listed.split(LIST_SEPARATOR).any(|c| c.trim() == class) {
        return None;
    }
    Some(format!(
        "VMClass {class} is not in {key} ({listed:?}): its instance type does not run the \
         image's architecture"
    ))
}

/// The user data for `marker`.
fn user_data(marker: &str) -> String {
    if let Some(path) = optional(ENV_USER_DATA) {
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{ENV_USER_DATA} {path}: {e}"));
        assert!(
            text.contains(MARKER_PLACEHOLDER),
            "{ENV_USER_DATA} {path} must contain {MARKER_PLACEHOLDER}, which the suite \
             replaces with the run's marker and then looks for on the serial console"
        );
        return text.replace(MARKER_PLACEHOLDER, marker);
    }
    // A level-3 kernel message reaches the serial console even at a lowered
    // log level (the same channel ADR-0175's ready line uses), so the
    // observer can read it back with GetConsoleOutput.
    format!(
        "#cloud-config\nhostname: {marker}\nstages:\n  boot:\n    - name: banlieue e2e marker\n      commands:\n        - echo '<3>banlieue-e2e-user-data {marker}' > /dev/kmsg\n"
    )
}

/// The line [`user_data`] writes, as the console shows it.
pub fn marker_line(marker: &str) -> String {
    format!("banlieue-e2e-user-data {marker}")
}

// ---------------------------------------------------------------------------
// The AWS account, read only
// ---------------------------------------------------------------------------

/// `DescribeVolumes`, which `banlieue-aws` does not wrap (the provider does
/// not call it yet).
const ACTION_DESCRIBE_VOLUMES: &str = "DescribeVolumes";
const ACTION_DESCRIBE_INSTANCES: &str = "DescribeInstances";

/// Reads the account with credentials the person running the suite gave.
pub struct Observer {
    ec2: Ec2Client,
}

impl Observer {
    /// An observer in `region` (the `Provider`'s). Panics on a region
    /// mismatch with `AWS_REGION`, which would look in the wrong place.
    pub fn new(region: &str) -> Self {
        let _ = banlieue_tls::install_default_crypto_provider();
        if let Some(env_region) = optional(ENV_REGION) {
            assert_eq!(
                env_region, region,
                "{ENV_REGION} differs from the Provider's region: unset it"
            );
        }
        let region_owned = region.to_string();
        let lookup = move |name: &str| {
            if name == ENV_REGION {
                return Some(region_owned.clone());
            }
            optional(name)
        };
        let source: Arc<dyn CredentialSource> =
            if optional(ENV_ROLE_ARN).is_some() && optional(ENV_TOKEN_FILE).is_some() {
                let config = WebIdentityConfig::from_lookup(&lookup, OBSERVER_SESSION_NAME)
                    .expect("observer web identity settings");
                Arc::new(WebIdentitySource::new(config).expect("observer web identity"))
            } else {
                Arc::new(StaticSource::from_lookup(&lookup).expect("observer session credentials"))
            };
        Self {
            ec2: Ec2Client::new(region, source).expect("observer EC2 client"),
        }
    }

    /// Every instance tagged with `uid` as its owner, any state (a
    /// terminated one stays visible for about an hour).
    pub async fn instances(&self, uid: &str) -> Result<Vec<Instance>, String> {
        self.ec2
            .find_instances_by_tag(TAG_OWNER_UID, uid)
            .await
            .map_err(|e| format!("DescribeInstances by owner {uid}: {e}"))
    }

    /// The instances of `uid` that are not shutting down or terminated.
    pub async fn live_instances(&self, uid: &str) -> Result<Vec<Instance>, String> {
        Ok(self
            .instances(uid)
            .await?
            .into_iter()
            .filter(|i| !i.state.is_gone())
            .collect())
    }

    /// One instance, as EC2's raw XML (for fields `Instance` does not carry:
    /// metadata options, image, subnet, groups, public address).
    pub async fn describe_raw(&self, instance_id: &str) -> Result<String, String> {
        let request = Ec2Request {
            action: ACTION_DESCRIBE_INSTANCES,
            params: vec![("InstanceId.1".to_string(), instance_id.to_string())],
        };
        self.ec2
            .send(&request)
            .await
            .map_err(|e| format!("DescribeInstances {instance_id}: {e}"))
    }

    /// The IDs of the volumes tagged with `uid` as their owner.
    pub async fn volumes(&self, uid: &str) -> Result<Vec<String>, String> {
        let body = self.volumes_raw(uid).await?;
        Ok(xml_values(&body, "volumeId")
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect())
    }

    /// `DescribeVolumes` by owner tag, raw.
    pub async fn volumes_raw(&self, uid: &str) -> Result<String, String> {
        let request = Ec2Request {
            action: ACTION_DESCRIBE_VOLUMES,
            params: vec![
                ("Filter.1.Name".to_string(), tag_filter_name(TAG_OWNER_UID)),
                ("Filter.1.Value.1".to_string(), uid.to_string()),
            ],
        };
        self.ec2
            .send(&request)
            .await
            .map_err(|e| format!("DescribeVolumes by owner {uid}: {e}"))
    }

    /// The serial console's latest text.
    pub async fn console(&self, instance_id: &str) -> Result<String, String> {
        self.ec2
            .console_output(instance_id)
            .await
            .map_err(|e| format!("GetConsoleOutput {instance_id}: {e}"))
    }

    /// Both NitroTPM EK public keys as PEM, the way the provider publishes
    /// them.
    pub async fn ek_pems(&self, instance_id: &str) -> Result<Vec<String>, String> {
        let mut pems = Vec::new();
        for key_type in [EkKeyType::Rsa2048, EkKeyType::EccSecP384] {
            let ek = self
                .ec2
                .tpm_ek_pub(instance_id, key_type)
                .await
                .map_err(|e| format!("GetInstanceTpmEkPub {instance_id}: {e}"))?;
            pems.push(to_pem_spki(&ek.key_value));
        }
        Ok(pems)
    }

    /// What an earlier run of the suite `label` still holds for the
    /// `Provider` tagged `provider_tag`: instances not shutting down or
    /// terminated, and volumes not deleting, whose `Name` tag matches
    /// [`run_pattern`]. IDs are shortened ([`short`]); the `Name` tag says
    /// which run left it.
    pub async fn leftovers(
        &self,
        provider_tag: &str,
        label: &str,
    ) -> Result<Vec<Leftover>, String> {
        let pattern = run_pattern(label);
        let instances = self
            .ec2
            .find_instances_by_tag(TAG_NAME, &pattern)
            .await
            .map_err(|e| format!("DescribeInstances by {TAG_NAME}={pattern}: {e}"))?;
        let volumes = self
            .ec2
            .find_volumes_by_tag(TAG_NAME, &pattern)
            .await
            .map_err(|e| format!("DescribeVolumes by {TAG_NAME}={pattern}: {e}"))?;
        let mut found: Vec<Leftover> = still_held(&instances, provider_tag)
            .into_iter()
            .map(|i| {
                Leftover::new(
                    "instance",
                    &short(&i.instance_id),
                    &format!("{}, {}", i.state.as_str(), name_of(&i.tags)),
                )
            })
            .collect();
        found.extend(still_held(&volumes, provider_tag).into_iter().map(|v| {
            Leftover::new(
                "volume",
                &short(&v.volume_id),
                &format!("{}, {}", v.state.as_str(), name_of(&v.tags)),
            )
        }));
        Ok(found)
    }

    /// What `uid` still holds in the account: instances not yet
    /// `terminated`, and volumes. Empty means nothing is left.
    pub async fn leaks(&self, uid: &str) -> Result<Vec<String>, String> {
        let mut left: Vec<String> = self
            .instances(uid)
            .await?
            .into_iter()
            .filter(|i| i.state != InstanceState::Terminated)
            .map(|i| format!("instance {} ({})", short(&i.instance_id), i.state.as_str()))
            .collect();
        left.extend(
            self.volumes(uid)
                .await?
                .into_iter()
                .map(|v| format!("volume {}", short(&v))),
        );
        Ok(left)
    }
}

// ---------------------------------------------------------------------------
// The AWS account, written by the sealing isolation suite only
// ---------------------------------------------------------------------------

/// Required by the sealing isolation suite: the role the [`Actor`] assumes,
/// holding `deploy/provider-ec2/iam/e2e/sealing-isolation-actor.json`.
pub const ENV_ACTOR_ROLE_ARN: &str = "BANLIEUE_E2E_ACTOR_ROLE_ARN";
/// Optional: the actor's web identity token, default the observer's
/// (`AWS_WEB_IDENTITY_TOKEN_FILE`).
pub const ENV_ACTOR_TOKEN_FILE: &str = "BANLIEUE_E2E_ACTOR_TOKEN_FILE";
/// The actor's STS session name.
const ACTOR_SESSION_NAME: &str = "banlieue-e2e-actor";
/// The tag every resource the actor creates carries: the run's prefix. The
/// actor's policy lets it delete only what carries it.
pub const TAG_E2E_RUN: &str = "banlieue-e2e-run";

/// `Name=<value>` of a resource, for a leftover's description.
fn name_of(tags: &std::collections::BTreeMap<String, String>) -> String {
    format!(
        "{TAG_NAME}={}",
        tags.get(TAG_NAME).map_or("", String::as_str)
    )
}

/// How a suite's leftovers are found, for the failure message.
pub fn leftover_marker(provider_tag: &str, label: &str) -> String {
    format!(
        "banlieue-provider={provider_tag} and {TAG_NAME}={}",
        run_pattern(label)
    )
}

/// Panics with [`ensure_none_left`]'s message when `found` is not empty.
pub fn refuse(suite: &str, marker: &str, found: &[Leftover]) {
    if let Err(message) = ensure_none_left(suite, marker, found) {
        panic!("{message}");
    }
}

/// Copies a sealed member's root volume into an AMI, and removes the copy.
/// The only write identity in the EC2 suites, separate from the observer
/// (which stays read-only) and from the provider (which never snapshots).
pub struct Actor {
    pub ec2: Ec2Client,
    /// The role the actor assumed ([`ENV_ACTOR_ROLE_ARN`]).
    pub role_arn: String,
    /// The actor's credentials, for a client other than EC2 (the enclave
    /// suite's KMS calls, [`nitro::Kms`]).
    pub credentials: Arc<dyn CredentialSource>,
}

impl Actor {
    /// An actor in `region`, by web identity: [`ENV_ACTOR_ROLE_ARN`] and
    /// [`ENV_ACTOR_TOKEN_FILE`] (or the observer's token file). Fails at
    /// once, naming the variable, when either is missing.
    pub fn new(region: &str) -> Self {
        let role = required(ENV_ACTOR_ROLE_ARN);
        let source = web_identity_source(region, &role, ACTOR_SESSION_NAME);
        Self {
            ec2: Ec2Client::new(region, source.clone()).expect("actor EC2 client"),
            role_arn: role,
            credentials: source,
        }
    }

    /// The AMIs and snapshots an earlier run of the suite `label` left: those
    /// whose [`TAG_E2E_RUN`] matches [`run_pattern`] (the actor's own tag,
    /// which its policy lets it describe). Never deletes them.
    pub async fn leftovers(&self, label: &str) -> Result<Vec<Leftover>, String> {
        let pattern = run_pattern(label);
        let images = self
            .ec2
            .find_images_by_tag(TAG_E2E_RUN, &pattern)
            .await
            .map_err(|e| format!("DescribeImages by {TAG_E2E_RUN}={pattern}: {e}"))?;
        let snapshots = self
            .ec2
            .find_snapshots_by_tag(TAG_E2E_RUN, &pattern)
            .await
            .map_err(|e| format!("DescribeSnapshots by {TAG_E2E_RUN}={pattern}: {e}"))?;
        let run_of = |tags: &std::collections::BTreeMap<String, String>| {
            format!(
                "{TAG_E2E_RUN}={}",
                tags.get(TAG_E2E_RUN).map_or("", String::as_str)
            )
        };
        let mut found: Vec<Leftover> = images
            .iter()
            .map(|i| {
                Leftover::new(
                    "ami",
                    &short(&i.image_id),
                    &format!("{}, {}", i.state, run_of(&i.tags)),
                )
            })
            .collect();
        found.extend(
            snapshots
                .iter()
                .map(|s| Leftover::new("snapshot", &short(&s.snapshot_id), &run_of(&s.tags))),
        );
        Ok(found)
    }
}

/// Credentials for `role` in `region` by web identity, with the actor's
/// token ([`ENV_ACTOR_TOKEN_FILE`], or the observer's token file). Fails at
/// once, naming the variable, when there is no token.
pub fn web_identity_source(
    region: &str,
    role: &str,
    session_name: &str,
) -> Arc<dyn CredentialSource> {
    let _ = banlieue_tls::install_default_crypto_provider();
    let token = optional(ENV_ACTOR_TOKEN_FILE)
        .or_else(|| optional(ENV_TOKEN_FILE))
        .unwrap_or_else(|| panic!("{role} needs a web identity token: set {ENV_ACTOR_TOKEN_FILE}"));
    let region_owned = region.to_string();
    let role_owned = role.to_string();
    let lookup = move |name: &str| match name {
        ENV_REGION => Some(region_owned.clone()),
        ENV_ROLE_ARN => Some(role_owned.clone()),
        ENV_TOKEN_FILE => Some(token.clone()),
        _ => None,
    };
    let config = WebIdentityConfig::from_lookup(&lookup, session_name)
        .unwrap_or_else(|e| panic!("web identity settings for {session_name}: {e}"));
    Arc::new(
        WebIdentitySource::new(config)
            .unwrap_or_else(|e| panic!("web identity for {session_name}: {e}")),
    )
}

/// The regions a live suite may create anything in
/// (`.claude/rules/canada-only-regions.md`).
pub const CANADIAN_REGIONS: [&str; 2] = ["ca-central-1", "ca-west-1"];

/// Fails unless `region` is Canadian ([`CANADIAN_REGIONS`]): the suite
/// would otherwise create instances elsewhere.
pub fn require_canadian_region(region: &str) {
    assert!(
        CANADIAN_REGIONS.contains(&region),
        "the Provider's region is {region}: these suites create instances only in \
         {CANADIAN_REGIONS:?} (.claude/rules/canada-only-regions.md)"
    );
}

impl Fixture {
    /// The `Provider`'s region (`connection.ec2.region`).
    pub fn region(&self) -> String {
        self.provider
            .spec
            .connection
            .ec2
            .as_ref()
            .map(|c| c.region.clone())
            .expect("connection.ec2")
    }
}

/// Characters of an AWS resource ID printed: enough to tell two apart in a
/// log, not the whole ID.
const SHOWN_ID_CHARS: usize = 8;

/// `i-0abc12...`: never the whole ID in a log.
pub fn short(id: &str) -> String {
    let prefix: String = id.chars().take(SHOWN_ID_CHARS).collect();
    format!("{prefix}...")
}

/// Every text value of `<tag>...</tag>` in `xml`, in order.
pub fn xml_values(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else {
            break;
        };
        out.push(after[..end].trim().to_string());
        rest = &after[end + close.len()..];
    }
    out
}

/// The hardening ADR-0174 Decision 3 requires, checked on the instance's
/// raw `DescribeInstances` and its volumes. Returns each violation.
pub fn hardening_violations(instance_xml: &str, volumes_xml: &str) -> Vec<String> {
    let mut bad = Vec::new();
    let tokens = xml_values(instance_xml, "httpTokens");
    if tokens.first().map(String::as_str) != Some("required") {
        bad.push(format!("IMDSv2 not required (httpTokens {tokens:?})"));
    }
    let hops = xml_values(instance_xml, "httpPutResponseHopLimit");
    if hops.first().map(String::as_str) != Some("1") {
        bad.push(format!("IMDS hop limit is not 1 ({hops:?})"));
    }
    for public in ["ipAddress", "publicIp"] {
        if !xml_values(instance_xml, public).is_empty() {
            bad.push(format!("the instance has a public address ({public})"));
        }
    }
    if instance_xml.contains("<iamInstanceProfile>") {
        bad.push("the instance has an instance profile".into());
    }
    if xml_values(instance_xml, "deleteOnTermination")
        .iter()
        .any(|v| v != "true")
    {
        bad.push("a volume is not deleted on termination".into());
    }
    let encrypted = xml_values(volumes_xml, "encrypted");
    if encrypted.is_empty() || encrypted.iter().any(|v| v != "true") {
        bad.push(format!("a volume is not encrypted ({encrypted:?})"));
    }
    bad
}

/// Every enclave line on `console` naming `instance_id`, oldest first, each
/// read by the provider's own parser (`latest_enclave_report`).
pub fn enclave_reports(console: &str, instance_id: &str) -> Vec<EnclaveReport> {
    console
        .split_inclusive('\n')
        .filter_map(|line| latest_enclave_report(line, instance_id))
        .collect()
}

/// Whether an enclave was started again after it stopped: a running report
/// later than a stopped one.
pub fn enclave_restarted(reports: &[EnclaveReport]) -> bool {
    reports
        .iter()
        .skip_while(|r| !matches!(r, EnclaveReport::Stopped { .. }))
        .any(|r| matches!(r, EnclaveReport::Running { .. }))
}

/// The IMDS endpoint state from the instance's metadata options.
pub fn imds_endpoint(instance_xml: &str) -> Option<String> {
    xml_values(instance_xml, "httpEndpoint").into_iter().next()
}
