// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Pool → Azure VMs → claim → release, end to end against Azure Resource
//! Manager (ADR-0046/0047, ADR-0164; roadmap 23 phase F).
//!
//! The libvirt and Cloud Hypervisor suites of the same name prove the pool
//! and claim mechanics against a hypervisor. This one proves the same two
//! sentences on Azure, where "the sandbox" is a VM, its NIC and its OS disk
//! in a resource group: **"claim deleted" means "sandbox destroyed"**, and
//! **"pool deleted" leaves a claimed sandbox running**. Destroyed is checked
//! at ARM, never only in Kubernetes: a member whose objects are gone while its
//! VM still runs and bills is exactly the failure this suite exists to catch.
//!
//! It also checks that the warm members span at least two availability zones
//! (the pool spreads them with a `preferred` zone anti-affinity), and prints
//! the warm-up, refill and release-to-gone times roadmap 23 records.
//!
//! It assumes banlieue is installed: the controller running, the Azure
//! provider for `BANLIEUE_E2E_PROVIDER` running and its `Provider` `Ready`
//! with at least two zones, a `VMImage` ready for it and a `VMClass` it
//! serves. Members are pinned to that `Provider`'s failure domains, so other
//! Providers are never touched. Each run costs a few VMs for some minutes.
//!
//! ARM is read with the provider's own identity: the subscription, resource
//! group, tenant and client come from the `Provider`'s
//! `spec.connection.azure`, and the token is a ServiceAccount token for the
//! provider's ServiceAccount, exchanged at Entra ID as production does
//! (ADR-0159). The suite only reads ARM; every change goes through
//! Kubernetes.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml
//! kubectl -n banlieue-system create token <provider-serviceaccount> \
//!   --audience api://AzureADTokenExchange --duration 2h > "$TOKEN_FILE"
//! AZURE_FEDERATED_TOKEN_FILE="$TOKEN_FILE" \
//! BANLIEUE_E2E_PROVIDER=<provider>     # an azure Provider
//! BANLIEUE_E2E_IMAGE=<vmimage>         # ready for that Provider
//! BANLIEUE_E2E_CLASS=<vmclass>
//!   cargo test -p banlieue-provider-azure --test e2e_pool_claim \
//!     -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Optional:
//!
//! - `AZURE_ACCESS_TOKEN_FILE`: an ARM access token instead of the federated
//!   exchange (`az account get-access-token --resource
//!   https://management.azure.com --query accessToken -o tsv`). The reads then
//!   run as that principal, so this checks the pool, not the provider's role.
//! - `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_AUTHORITY_HOST`: override
//!   the `Provider`'s values for the exchange.
//! - `BANLIEUE_E2E_READINESS`: the pool's `spec.readiness`, default
//!   `GuestReady` (on Azure, the guest's own ready report, ADR-0163).
//! - `BANLIEUE_E2E_USER_DATA`: a cloud-config file every member gets.
//! - `BANLIEUE_E2E_NAMESPACE`: default `banlieue-system`; must be the
//!   Provider's namespace.
//! - `BANLIEUE_E2E_CLAIM_AS`: create claims as this user (impersonation), so
//!   a cluster running the claim subject policy checks a real subject. Pair it
//!   with `BANLIEUE_E2E_SUBJECT_ID` (the raw subject, without the API server's
//!   prefix) and, if the policy's allowlist differs, `BANLIEUE_E2E_ISSUER`.
//!
//! Or `make azure-pool-claim-e2e`.
//!
//! Every run names its objects with a unique prefix and removes exactly
//! those, including after a failure, and reports anything left at ARM rather
//! than swallowing it.
//!
//! **Cost guard** (ADR-0158 Decision 8): before it creates anything, a run
//! lists the resource group and fails, naming each one, on a VM, NIC or
//! disk an earlier run left. ARM names them from their owner's UID, not
//! from anything the suite chose, so "left" is read from the `Provider`'s
//! own tags: `banlieue-provider` this `Provider`, `banlieue-owner-kind`
//! `AzureVirtualMachine`, `banlieue-owner-namespace` the suite's namespace,
//! and a `banlieue-owner-uid` that no `AzureVirtualMachine` there has. It
//! never deletes them (the orphan sweep, or a person, does).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use banlieue_api::banlieue::{
    LABEL_CLAIM, LABEL_POOL, Provider, VMImage, VirtualMachine, VirtualMachineClaim,
    VirtualMachinePool, pool_condition_types,
};
use banlieue_api::infrastructure::AzureVirtualMachine;
use banlieue_azure::auth::{ENV_AUTHORITY_HOST, ENV_CLIENT_ID, ENV_TENANT_ID};
use banlieue_azure::tags::{TAG_OWNER_KIND, TAG_OWNER_UID};
use banlieue_azure::types::{Power, Provisioning};
use banlieue_azure::vm::{nic_name, vm_name};
use banlieue_azure::{
    ArmApi, ArmClient, ArmConfig, FederatedConfig, FederatedToken, FileAccessToken, TokenProvider,
};
use banlieue_cloud::leftovers::{Leftover, ensure_none_left, orphaned};
use banlieue_provider_azure::reconciler::provider::{KEY_ZONE, LABEL_NAME};
use banlieue_provider_azure::reconciler::resources::{
    OWNER_KIND, RESOURCE_TYPE_NIC, RESOURCE_TYPE_VM,
};
use futures::FutureExt as _;
use k8s_openapi::api::core::v1::ConfigMap;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::api::{Api, DeleteParams, ListParams, PostParams};
use kube::{Client, ResourceExt};
use serde_json::json;

/// Two members to `GuestReady`, plus one replacement if a member is poisoned.
/// A create took 61 s to `GuestReady` on 2026-11-26 and up to 330 s in the
/// spike; a create that hits a refusing zone backs off for 5 minutes.
const PROVISION_TIMEOUT: Duration = Duration::from_secs(25 * 60);
/// The pool's `provisioningTimeoutSeconds`: past the spike's slowest create
/// (330 s), short enough that one replacement lands inside
/// `PROVISION_TIMEOUT`.
const MEMBER_PROVISIONING_TIMEOUT_SECS: u64 = 900;
/// Kubernetes objects gone: the provider's finalizer waits on ARM's delete,
/// which took one to three minutes in the spike.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// ARM resources gone after the objects are: the resource-group listing is
/// eventually consistent and can trail a delete by minutes.
const ARM_GONE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Slower than the host suites: every poll is an ARM read, and ARM throttles
/// reads per subscription.
const POLL: Duration = Duration::from_secs(10);

/// Warm members the pool keeps. Two, not one: with one member a refill and a
/// claim are indistinguishable, and two members can show a zone spread.
const WARM: u32 = 2;
/// Zones the warm members must span (roadmap 23 phase F).
const MIN_WARM_ZONES: usize = 2;
/// Long enough that expiry never races the test (expiry is `live_claim.rs`).
const CLAIM_TTL_SECS: u64 = 3600;
const DEFAULT_NAMESPACE: &str = "banlieue-system";
const DEFAULT_READINESS: &str = "GuestReady";
/// Claim subject when `BANLIEUE_E2E_SUBJECT_ID` is unset.
const DEFAULT_SUBJECT_ID: &str = "e2e-subject-0c3b7f2e";
/// Claim issuer when `BANLIEUE_E2E_ISSUER` is unset: the policy's shipped
/// placeholder allowlist entry.
const DEFAULT_ISSUER: &str = "https://issuer.example.com";
const USER_DATA_KEY: &str = "user-data";
/// Template label naming this run; the zone anti-affinity selects on it.
const RUN_LABEL: &str = "e2e.banlieue.io/run";
const ENV_ACCESS_TOKEN_FILE: &str = "AZURE_ACCESS_TOKEN_FILE";
/// This suite's name, in the cost guard's failure.
const SUITE: &str = "e2e_pool_claim";

// ---------------------------------------------------------------------------
// Settings and small helpers
// ---------------------------------------------------------------------------

struct Settings {
    provider: String,
    image: String,
    class: String,
    namespace: String,
    readiness: String,
    user_data: Option<String>,
}

/// A set, non-empty environment variable.
fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The environment variable `name`, or a panic pointing at the module docs.
fn required(name: &str) -> String {
    env(name).unwrap_or_else(|| {
        panic!("{name} is not set; see the module docs of tests/e2e_pool_claim.rs")
    })
}

fn settings() -> Settings {
    let user_data = env("BANLIEUE_E2E_USER_DATA").map(|p| {
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("BANLIEUE_E2E_USER_DATA {p}: {e}"))
    });
    Settings {
        provider: required("BANLIEUE_E2E_PROVIDER"),
        image: required("BANLIEUE_E2E_IMAGE"),
        class: required("BANLIEUE_E2E_CLASS"),
        namespace: env("BANLIEUE_E2E_NAMESPACE").unwrap_or_else(|| DEFAULT_NAMESPACE.into()),
        readiness: env("BANLIEUE_E2E_READINESS").unwrap_or_else(|| DEFAULT_READINESS.into()),
        user_data,
    }
}

fn condition_true(conditions: &[Condition], kind: &str) -> bool {
    conditions
        .iter()
        .any(|c| c.type_ == kind && c.status == "True")
}

/// Poll `check` until it returns `Some`, or fail naming `what`. Prints each
/// wait as it starts and ends: the runs are long.
async fn wait_for<T, F, Fut>(what: &str, timeout: Duration, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let start = Instant::now();
    eprintln!("  … {what}");
    loop {
        if let Some(v) = check().await {
            eprintln!("  ✓ {what} ({}s)", start.elapsed().as_secs());
            return v;
        }
        assert!(
            start.elapsed() < timeout,
            "timed out after {}s waiting for: {what}",
            timeout.as_secs()
        );
        tokio::time::sleep(POLL).await;
    }
}

/// [`wait_for`] that reports failure instead of panicking: teardown must
/// finish its remaining steps even when one of them times out.
async fn wait_for_opt<F, Fut>(what: &str, timeout: Duration, mut check: F) -> Option<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<()>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if check().await.is_some() {
            eprintln!("  ✓ {what}");
            return Some(());
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(POLL).await;
    }
}

// ---------------------------------------------------------------------------
// ARM
// ---------------------------------------------------------------------------

/// One member as ARM knows it: the `AzureVirtualMachine`'s UID names its VM
/// and NIC and is the value of the ownership tag on all three resources.
#[derive(Debug, Clone)]
struct Member {
    name: String,
    uid: String,
    zone: String,
}

/// Reads of the `Provider`'s resource group, as the provider's identity.
struct Arm {
    api: ArmClient,
    resource_group: String,
}

impl Arm {
    /// The ARM client for `provider`, from its `spec.connection.azure`.
    fn for_provider(provider: &Provider) -> Self {
        let azure =
            provider.spec.connection.azure.clone().unwrap_or_else(|| {
                panic!("Provider {} is not an azure Provider", provider.name_any())
            });
        let _ = banlieue_tls::install_default_crypto_provider();
        let token: Arc<dyn TokenProvider> = match env(ENV_ACCESS_TOKEN_FILE) {
            Some(path) => Arc::new(FileAccessToken::new(PathBuf::from(path))),
            None => {
                let from_spec = |key: &str| match key {
                    ENV_TENANT_ID => Some(azure.tenant_id.clone()),
                    ENV_CLIENT_ID => Some(azure.client_id.clone()),
                    ENV_AUTHORITY_HOST => azure.authority_host.clone(),
                    _ => None,
                };
                let config = FederatedConfig::from_lookup(|k| env(k).or_else(|| from_spec(k)))
                    .unwrap_or_else(|e| {
                        panic!(
                            "{e}: set AZURE_FEDERATED_TOKEN_FILE (or {ENV_ACCESS_TOKEN_FILE}); \
                             see the module docs"
                        )
                    });
                Arc::new(FederatedToken::new(config).expect("federated token source"))
            }
        };
        let api =
            ArmClient::new(ArmConfig::new(&azure.subscription_id), token).expect("ARM client");
        Self {
            api,
            resource_group: azure.resource_group,
        }
    }

    /// Fail in seconds if the identity cannot read the resource group.
    async fn require_access(&self) {
        self.api
            .list_resources(&self.resource_group)
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "cannot list resource group {} at ARM: {e}",
                    self.resource_group
                )
            });
        eprintln!("  ✓ ARM: resource group {} readable", self.resource_group);
    }

    /// The cost guard (ADR-0158 Decision 8, see the module docs): fails,
    /// naming each one, when the resource group holds a machine resource
    /// of `provider_tag` for `namespace` whose owner is not in `live`.
    /// Never deletes what it finds.
    async fn refuse_leftovers(&self, provider_tag: &str, namespace: &str, live: &BTreeSet<String>) {
        let listed = self
            .api
            .list_resources(&self.resource_group)
            .await
            .unwrap_or_else(|e| panic!("{SUITE}: listing what an earlier run left: {e}"));
        let found: Vec<Leftover> = orphaned(&listed, provider_tag, OWNER_KIND, namespace, live)
            .into_iter()
            .map(|r| {
                let owner = r.tags.get(TAG_OWNER_UID).map_or("", String::as_str);
                Leftover::new(
                    &r.resource_type,
                    &r.name,
                    &format!("{TAG_OWNER_UID}={owner}"),
                )
            })
            .collect();
        let marker = format!(
            "banlieue-provider={provider_tag}, {TAG_OWNER_KIND}={OWNER_KIND} in {namespace}, owner gone"
        );
        if let Err(message) = ensure_none_left(SUITE, &marker, &found) {
            panic!("{message}");
        }
    }

    /// Everything of `m` still at ARM. Empty means the sandbox is gone. A
    /// failed read is reported as a trace, never as absence.
    async fn traces(&self, m: &Member) -> Vec<String> {
        let rg = &self.resource_group;
        let vm = vm_name(&m.uid);
        let nic = nic_name(&m.uid);
        let mut left = BTreeSet::new();
        // Strongly consistent reads first, then the listing, which also
        // finds the OS disk (tagged by Azure with the VM's tags at create).
        match self.api.vm_tags(rg, &vm).await {
            Ok(Some(_)) => {
                left.insert(format!("{RESOURCE_TYPE_VM} {vm}"));
            }
            Ok(None) => {}
            Err(e) => {
                left.insert(format!("{RESOURCE_TYPE_VM} {vm} (read failed: {e})"));
            }
        }
        match self.api.nic_private_ip(rg, &nic).await {
            Ok(_) => {
                left.insert(format!("{RESOURCE_TYPE_NIC} {nic}"));
            }
            Err(e) if e.is_not_found() => {}
            Err(e) => {
                left.insert(format!("{RESOURCE_TYPE_NIC} {nic} (read failed: {e})"));
            }
        }
        match self.api.list_resources(rg).await {
            Ok(resources) => {
                for r in resources
                    .into_iter()
                    .filter(|r| r.tags.get(TAG_OWNER_UID) == Some(&m.uid))
                {
                    left.insert(format!("{} {}", r.resource_type, r.name));
                }
            }
            Err(e) => {
                left.insert(format!("resource group listing failed: {e}"));
            }
        }
        left.into_iter().collect()
    }

    /// Why `m` is not a running sandbox at ARM; empty when it is.
    async fn missing(&self, m: &Member) -> Vec<String> {
        let rg = &self.resource_group;
        let mut gaps = Vec::new();
        match self.api.vm_instance_view(rg, &vm_name(&m.uid)).await {
            Ok(view) => {
                if view.provisioning != Provisioning::Succeeded {
                    gaps.push(format!("VM provisioning is {:?}", view.provisioning));
                }
                if view.power != Power::Running {
                    gaps.push(format!("VM power is {:?}", view.power));
                }
            }
            Err(e) => gaps.push(format!("VM instance view: {e}")),
        }
        if let Err(e) = self.api.nic_private_ip(rg, &nic_name(&m.uid)).await {
            gaps.push(format!("NIC: {e}"));
        }
        gaps
    }

    /// Wait until nothing of `m` is left at ARM, or fail naming what is.
    async fn wait_gone(&self, m: &Member, why: &str) {
        let start = Instant::now();
        loop {
            let left = self.traces(m).await;
            if left.is_empty() {
                eprintln!(
                    "  ✓ {} is gone at ARM ({}s)",
                    m.name,
                    start.elapsed().as_secs()
                );
                return;
            }
            assert!(
                start.elapsed() < ARM_GONE_TIMEOUT,
                "{why}: {} is gone from Kubernetes but ARM still has {} after {}s",
                m.name,
                left.join(", "),
                start.elapsed().as_secs()
            );
            tokio::time::sleep(POLL).await;
        }
    }
}

// ---------------------------------------------------------------------------
// One run's objects
// ---------------------------------------------------------------------------

/// One run's objects, in the Provider's namespace, isolated by name prefix.
struct Scratch {
    client: Client,
    s: Settings,
    prefix: String,
    arm: Arm,
    /// The Provider's failure domains: members are pinned to them.
    failure_domains: Vec<String>,
}

impl Scratch {
    /// Connects, checks the fixture and fails in seconds if it cannot work.
    async fn new(label: &str) -> Self {
        let s = settings();
        let client = Client::try_default()
            .await
            .expect("no reachable cluster: set KUBECONFIG");
        let provider = require_provider(&client, &s).await;
        require_image(&client, &s).await;
        let failure_domains: Vec<String> = provider
            .status
            .as_ref()
            .map(|st| st.failure_domains.iter().map(|f| f.name.clone()).collect())
            .unwrap_or_default();
        assert!(
            failure_domains.len() >= MIN_WARM_ZONES,
            "Provider {} reports {} failure domain(s); this suite needs at least \
             {MIN_WARM_ZONES} zones",
            s.provider,
            failure_domains.len()
        );
        let arm = Arm::for_provider(&provider);
        arm.require_access().await;
        let live: BTreeSet<String> =
            Api::<AzureVirtualMachine>::namespaced(client.clone(), &s.namespace)
                .list(&ListParams::default())
                .await
                .unwrap_or_else(|e| panic!("{SUITE}: listing AzureVirtualMachines: {e}"))
                .items
                .iter()
                .filter_map(ResourceExt::uid)
                .collect();
        arm.refuse_leftovers(
            &format!("{}.{}", s.namespace, s.provider),
            &s.namespace,
            &live,
        )
        .await;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after the epoch")
            .subsec_nanos();
        let prefix = format!("e2e-az-{label}-{:x}{nanos:x}", std::process::id());
        eprintln!(
            "  namespace: {}, prefix: {prefix}, failure domains: {failure_domains:?}",
            s.namespace
        );
        Self {
            client,
            s,
            prefix,
            arm,
            failure_domains,
        }
    }

    fn name(&self, what: &str) -> String {
        format!("{}-{what}", self.prefix)
    }

    fn api<K>(&self) -> Api<K>
    where
        K: kube::Resource<Scope = k8s_openapi::NamespaceResourceScope>,
        <K as kube::Resource>::DynamicType: Default,
    {
        Api::namespaced(self.client.clone(), &self.s.namespace)
    }

    /// Members of *this run's* pool, by the pool label.
    async fn member_names(&self, pool: &str) -> Vec<String> {
        self.api::<VirtualMachine>()
            .list(&ListParams::default().labels(&format!("{LABEL_POOL}={pool}")))
            .await
            .map(|l| l.into_iter().map(|vm| vm.name_any()).collect())
            .unwrap_or_default()
    }

    /// The member's `AzureVirtualMachine` (same name), once it exists.
    async fn member(&self, name: &str) -> Option<Member> {
        let m = self
            .api::<AzureVirtualMachine>()
            .get_opt(name)
            .await
            .ok()??;
        Some(Member {
            name: name.to_string(),
            uid: m.uid()?,
            zone: m.spec.zone.clone(),
        })
    }

    async fn make_pool(&self, pool: &str) {
        let mut template = json!({
            "classRef": { "name": self.s.class },
            "imageRef": { "name": self.s.image },
            // Only this Provider's zones, whatever else the cluster serves,
            // and spread across them: phase F's "across two zones".
            "placement": {
                "failureDomainSelector": {
                    "matchExpressions": [{
                        "key": LABEL_NAME,
                        "operator": "In",
                        "values": self.failure_domains,
                    }]
                },
                "antiAffinity": [{
                    "topologyKey": KEY_ZONE,
                    "labelSelector": { "matchLabels": { RUN_LABEL: self.prefix } },
                    "mode": "preferred",
                }],
            },
            "desiredPowerState": "PoweredOn",
            "migrationPolicy": "never",
        });
        if let Some(data) = &self.s.user_data {
            let cm: ConfigMap = serde_json::from_value(json!({
                "metadata": { "name": pool },
                "data": { USER_DATA_KEY: data },
            }))
            .expect("user-data ConfigMap");
            self.api::<ConfigMap>()
                .create(&PostParams::default(), &cm)
                .await
                .expect("create user-data ConfigMap");
            template["userData"] = json!({ "configMapRef": { "name": pool } });
        }
        let obj: VirtualMachinePool = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VirtualMachinePool",
            "metadata": { "name": pool },
            "spec": {
                "warmReplicas": WARM,
                "maxReplicas": WARM + 1,
                "maxSurge": 1,
                "provisioningTimeoutSeconds": MEMBER_PROVISIONING_TIMEOUT_SECS,
                "readiness": self.s.readiness,
                "template": {
                    "labels": { RUN_LABEL: self.prefix },
                    "spec": template,
                },
            },
        }))
        .expect("pool fixture");
        self.api::<VirtualMachinePool>()
            .create(&PostParams::default(), &obj)
            .await
            .expect("create pool");
    }

    async fn make_claim(&self, claim: &str, pool: &str) {
        let obj: VirtualMachineClaim = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VirtualMachineClaim",
            "metadata": { "name": claim },
            "spec": {
                "poolRef": { "name": pool },
                "subject": {
                    "issuer": env("BANLIEUE_E2E_ISSUER")
                        .unwrap_or_else(|| DEFAULT_ISSUER.into()),
                    "id": env("BANLIEUE_E2E_SUBJECT_ID")
                        .unwrap_or_else(|| DEFAULT_SUBJECT_ID.into()),
                },
                "ttlSeconds": CLAIM_TTL_SECS,
            },
        }))
        .expect("claim fixture");
        let claims: Api<VirtualMachineClaim> =
            Api::namespaced(self.claim_client().await, &self.s.namespace);
        claims
            .create(&PostParams::default(), &obj)
            .await
            .expect("create claim");
    }

    /// The client claims are created with: `BANLIEUE_E2E_CLAIM_AS`
    /// impersonated when set. Reads, deletes and teardown stay on the admin
    /// client.
    async fn claim_client(&self) -> Client {
        let Some(user) = env("BANLIEUE_E2E_CLAIM_AS") else {
            return self.client.clone();
        };
        let mut config = kube::Config::infer().await.expect("kubeconfig");
        config.auth_info.impersonate = Some(user);
        Client::try_from(config).expect("impersonating client")
    }

    async fn wait_bound(&self, claim: &str) -> String {
        wait_for("the claim to bind a member", TEARDOWN_TIMEOUT, || async {
            self.api::<VirtualMachineClaim>()
                .get(claim)
                .await
                .ok()?
                .status?
                .virtual_machine_ref
                .map(|r| r.name)
        })
        .await
    }

    /// `(available, Warm=True)` for the pool.
    async fn warmth(&self, pool: &str) -> (u32, bool) {
        self.api::<VirtualMachinePool>()
            .get(pool)
            .await
            .ok()
            .and_then(|p| p.status)
            .map_or((0, false), |st| {
                (
                    st.available,
                    condition_true(&st.conditions, pool_condition_types::WARM),
                )
            })
    }

    /// Wait for `Warm=True` with `available >= WARM`; returns the time since
    /// `since`.
    async fn wait_warm(&self, pool: &str, what: &str, since: Instant) -> Duration {
        wait_for(what, PROVISION_TIMEOUT, || async {
            let (available, warm) = self.warmth(pool).await;
            (warm && available >= WARM).then_some(())
        })
        .await;
        since.elapsed()
    }

    /// Every current member of the pool, as ARM knows it. Fails if a member
    /// has no `AzureVirtualMachine`: a claimable member must have one.
    async fn members(&self, pool: &str) -> Vec<Member> {
        let mut out = Vec::new();
        for name in self.member_names(pool).await {
            let m = self.member(&name).await.unwrap_or_else(|| {
                panic!("member {name} is claimable but has no AzureVirtualMachine")
            });
            out.push(m);
        }
        out
    }

    /// Delete this run's objects and report anything left at ARM.
    ///
    /// Never trusts the API alone: a member whose finalizer was forced, or a
    /// create the provider lost track of, can leave a VM, a NIC or a disk
    /// billing in the resource group, and the report names it.
    async fn teardown(&self, pool: &str, members: &[Member]) {
        eprintln!("  tearing down {}", self.prefix);
        let claims = self.api::<VirtualMachineClaim>();
        if let Ok(list) = claims.list(&ListParams::default()).await {
            for c in list
                .into_iter()
                .filter(|c| c.name_any().starts_with(&self.prefix))
            {
                let _ = claims
                    .delete(&c.name_any(), &DeleteParams::background())
                    .await;
            }
        }
        let _ = self
            .api::<VirtualMachinePool>()
            .delete(pool, &DeleteParams::background())
            .await;
        let _ = self
            .api::<ConfigMap>()
            .delete(pool, &DeleteParams::default())
            .await;

        let gone = wait_for_opt("every member to be deleted", TEARDOWN_TIMEOUT, || async {
            self.member_names(pool).await.is_empty().then_some(())
        })
        .await;
        if gone.is_none() {
            eprintln!(
                "  ⚠ members still present: {:?}",
                self.member_names(pool).await
            );
        }
        for m in members {
            let cleared = wait_for_opt(
                &format!("{} to be gone at ARM", m.name),
                ARM_GONE_TIMEOUT,
                || async { self.arm.traces(m).await.is_empty().then_some(()) },
            )
            .await;
            if cleared.is_none() {
                eprintln!(
                    "  ⚠ LEFT AT ARM by {} (uid {}): {}",
                    m.name,
                    m.uid,
                    self.arm.traces(m).await.join(", ")
                );
            }
        }
    }
}

/// The Provider, `Ready` and of class azure.
async fn require_provider(client: &Client, s: &Settings) -> Provider {
    let p = Api::<Provider>::namespaced(client.clone(), &s.namespace)
        .get_opt(&s.provider)
        .await
        .expect("reading Providers")
        .unwrap_or_else(|| {
            panic!(
                "Provider {} not found in namespace {}; set BANLIEUE_E2E_NAMESPACE to where \
                 it lives",
                s.provider, s.namespace
            )
        });
    assert!(
        p.spec.connection.azure.is_some(),
        "Provider {} has no spec.connection.azure: not an azure Provider",
        s.provider
    );
    assert!(
        p.status
            .as_ref()
            .is_some_and(|st| condition_true(&st.conditions, "Ready")),
        "Provider {} is not Ready; this suite tests pools, not the install",
        s.provider
    );
    eprintln!("  ✓ Provider {} Ready", s.provider);
    p
}

/// The VMImage, ready for the Provider.
async fn require_image(client: &Client, s: &Settings) {
    let image = Api::<VMImage>::all(client.clone())
        .get(&s.image)
        .await
        .unwrap_or_else(|e| panic!("VMImage {}: {e}", s.image));
    assert!(
        image.status.as_ref().is_some_and(|st| st
            .per_provider
            .iter()
            .any(|r| r.provider_name == s.provider && r.ready)),
        "VMImage {} is not ready for Provider {}",
        s.image,
        s.provider
    );
    eprintln!("  ✓ VMImage {} ready for {}", s.image, s.provider);
}

/// Members by zone, for the result line.
fn zones(members: &[Member]) -> BTreeMap<String, Vec<String>> {
    let mut by_zone: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for m in members {
        by_zone
            .entry(m.zone.clone())
            .or_default()
            .push(m.name.clone());
    }
    by_zone
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// A pool of Azure VMs warms across two zones, one is handed out and the pool
/// refills, and releasing the claim removes that VM, its NIC and its OS disk
/// at ARM.
#[tokio::test]
#[ignore = "needs an azure Provider running banlieue and an Azure subscription: see the module docs"]
async fn a_claimed_vm_is_destroyed_at_arm_when_the_claim_is_released() {
    let s = Scratch::new("release").await;
    let pool = s.name("pool");
    let mut members = Vec::new();
    let result = std::panic::AssertUnwindSafe(release_case(&s, &pool, &mut members))
        .catch_unwind()
        .await;
    s.teardown(&pool, &members).await;
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

async fn release_case(s: &Scratch, pool: &str, seen: &mut Vec<Member>) {
    let start = Instant::now();
    s.make_pool(pool).await;
    let warm_up = s.wait_warm(pool, "the pool to reach Warm", start).await;

    let warm = s.members(pool).await;
    seen.extend(warm.iter().cloned());
    assert_eq!(warm.len() as u32, WARM, "members: {warm:?}");
    for m in &warm {
        let gaps = s.arm.missing(m).await;
        assert!(
            gaps.is_empty(),
            "member {} is claimable but is not a running VM at ARM: {}",
            m.name,
            gaps.join(", ")
        );
    }
    let warm_zones = zones(&warm);
    assert!(
        warm_zones.len() >= MIN_WARM_ZONES,
        "the warm members share one zone ({warm_zones:?}); roadmap 23 phase F needs them \
         across {MIN_WARM_ZONES}"
    );
    eprintln!("  ✓ both warm members are running VMs at ARM, zones {warm_zones:?}");

    // --- claim one ---------------------------------------------------------
    let claim = s.name("claim");
    s.make_claim(&claim, pool).await;
    let bound = s.wait_bound(&claim).await;
    let bound_member = warm
        .iter()
        .find(|m| m.name == bound)
        .cloned()
        .unwrap_or_else(|| panic!("bound {bound}, which was not one of the warm members"));
    let vm = s
        .api::<VirtualMachine>()
        .get(&bound)
        .await
        .expect("get bound member");
    assert_eq!(vm.labels().get(LABEL_CLAIM), Some(&claim));
    let owners: Vec<&str> = vm
        .owner_references()
        .iter()
        .map(|o| o.kind.as_str())
        .collect();
    assert_eq!(
        owners,
        vec!["VirtualMachineClaim"],
        "ADR-0047 Decision 3: the claim must be the member's sole owner"
    );
    let gaps = s.arm.missing(&bound_member).await;
    assert!(
        gaps.is_empty(),
        "binding disturbed the running VM: {}",
        gaps.join(", ")
    );

    // --- the pool refills --------------------------------------------------
    // Wait on the replacement existing, not on `available >= WARM`, which is
    // still true from before the claim until the pool next reconciles.
    let refill = Instant::now();
    let warm_names: Vec<&str> = warm.iter().map(|m| m.name.as_str()).collect();
    let replacement = wait_for(
        "the pool to create a replacement for the claimed member",
        PROVISION_TIMEOUT,
        || async {
            s.member_names(pool)
                .await
                .into_iter()
                .find(|m| !warm_names.contains(&m.as_str()))
        },
    )
    .await;
    let refill_time = s.wait_warm(pool, "the pool to be Warm again", refill).await;
    let replacement = s
        .member(&replacement)
        .await
        .unwrap_or_else(|| panic!("replacement {replacement} has no AzureVirtualMachine"));
    seen.push(replacement.clone());
    let gaps = s.arm.missing(&replacement).await;
    assert!(
        gaps.is_empty(),
        "the replacement is Warm but not a running VM at ARM: {}",
        gaps.join(", ")
    );

    // --- release -----------------------------------------------------------
    s.api::<VirtualMachineClaim>()
        .delete(&claim, &DeleteParams::default())
        .await
        .expect("delete claim");
    let release = Instant::now();
    wait_for(
        "the claim and its member to be gone",
        TEARDOWN_TIMEOUT,
        || async {
            let claim_gone = s
                .api::<VirtualMachineClaim>()
                .get_opt(&claim)
                .await
                .ok()?
                .is_none();
            let vm_gone = s
                .api::<VirtualMachine>()
                .get_opt(&bound)
                .await
                .ok()?
                .is_none();
            (claim_gone && vm_gone).then_some(())
        },
    )
    .await;

    // THE assertion: the released VM has left nothing at ARM.
    s.arm
        .wait_gone(
            &bound_member,
            "ADR-0047 Decision 6 is violated: \"claim deleted\" must mean \"sandbox destroyed\"",
        )
        .await;
    let release_time = release.elapsed();

    eprintln!(
        "\n  RESULT readiness={} warm-up({WARM} members)={}s zones={:?} refill(1 member, zone {})={}s \
         release-to-gone-at-ARM={}s\n",
        s.s.readiness,
        warm_up.as_secs(),
        warm_zones.keys().collect::<Vec<_>>(),
        replacement.zone,
        refill_time.as_secs(),
        release_time.as_secs()
    );
}

/// ADR-0047 Decision 3 on Azure: deleting the pool must not take a VM
/// somebody is using with it, and must remove the others at ARM.
#[tokio::test]
#[ignore = "needs an azure Provider running banlieue and an Azure subscription: see the module docs"]
async fn deleting_a_pool_leaves_a_claimed_vm_running() {
    let s = Scratch::new("poolgc").await;
    let pool = s.name("pool");
    let mut members = Vec::new();
    let result = std::panic::AssertUnwindSafe(pool_gc_case(&s, &pool, &mut members))
        .catch_unwind()
        .await;
    s.teardown(&pool, &members).await;
    if let Err(payload) = result {
        std::panic::resume_unwind(payload);
    }
}

async fn pool_gc_case(s: &Scratch, pool: &str, seen: &mut Vec<Member>) {
    s.make_pool(pool).await;
    s.wait_warm(pool, "the pool to reach Warm", Instant::now())
        .await;
    seen.extend(s.members(pool).await);

    let claim = s.name("claim");
    s.make_claim(&claim, pool).await;
    let bound = s.wait_bound(&claim).await;
    let bound_member = seen
        .iter()
        .find(|m| m.name == bound)
        .cloned()
        .unwrap_or_else(|| panic!("bound {bound}, which was not one of the warm members"));

    // A refill may have started between the bind and the delete; record it
    // so its VM is checked too.
    for name in s.member_names(pool).await {
        if let Some(m) = s.member(&name).await
            && !seen.iter().any(|x| x.uid == m.uid)
        {
            seen.push(m);
        }
    }

    s.api::<VirtualMachinePool>()
        .delete(pool, &DeleteParams::background())
        .await
        .expect("delete pool");
    wait_for(
        "the unclaimed members to be collected",
        TEARDOWN_TIMEOUT,
        || async {
            let remaining: Vec<String> = s
                .api::<VirtualMachine>()
                .list(&ListParams::default().labels(&format!("{LABEL_POOL}={pool}")))
                .await
                .ok()?
                .into_iter()
                .filter(|vm| vm.metadata.deletion_timestamp.is_none())
                .map(|vm| vm.name_any())
                .collect();
            (remaining == vec![bound.clone()]).then_some(())
        },
    )
    .await;

    let gaps = s.arm.missing(&bound_member).await;
    assert!(
        gaps.is_empty(),
        "deleting the pool disturbed a VM in use: {}",
        gaps.join(", ")
    );
    eprintln!("  ✓ the claimed VM outlived its pool");

    // The collected members left nothing at ARM.
    for m in seen.iter().filter(|m| m.uid != bound_member.uid) {
        s.arm
            .wait_gone(m, "a collected pool member was not destroyed")
            .await;
    }
}
