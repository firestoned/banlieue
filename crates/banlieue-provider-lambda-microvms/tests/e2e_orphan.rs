// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! What a provider restart must not break on Lambda MicroVMs, against a real
//! cluster and a real AWS account (roadmap 25; ADR-0168 Decision 5, ADR-0186
//! criterion C1). Two tests, both of which stop and start the provider:
//!
//! **A restart mid-create launches nothing twice.** The provider is stopped
//! the moment the account shows the machine's MicroVM. With it down, the
//! test removes `status.microvmId` if it was already recorded, so the
//! machine is in the state a crash between `RunMicrovm` and the status write
//! leaves. The restarted provider must launch again with the same client
//! token (from the machine's UID) and record the **same** MicroVM.
//!
//! **The orphan sweep ends a MicroVM no machine records, and only that one.**
//! Two `VirtualMachine`s run. With the provider down, one is deleted and its
//! `LambdaMicrovmMachine`'s finalizer removed, so its MicroVM is recorded
//! nowhere. The restarted provider must end it, not before the sweep's grace
//! period, and leave the other running. This takes up to about 30 minutes:
//! the grace is 15 and the sweep runs every 10.
//!
//! The image must be one the provider **published** (a `BuildContext`
//! source): the sweep never judges a MicroVM of an image that does not carry
//! this `Provider`'s ownership tag, so with a `Template` image the second
//! test times out.
//!
//! `BANLIEUE_E2E_PROVIDER_STOP` and `BANLIEUE_E2E_PROVIDER_START` are shell
//! lines run with `sh -c`; each returns only when its work is done, and START
//! always runs after a STOP, even when the test fails between them.
//! `make lambda-microvms-orphan-e2e` uses `scripts/ec2-e2e-provider.sh` with
//! this class's workload name unless they are set. The other settings and the
//! observer's credentials are those of `e2e_machine.rs`. `#[ignore]`d: a
//! missing setting fails, never skips.
//!
//! The cost guard is `e2e_machine.rs`'s. A failed sweep test can leave its
//! orphan running until its maximum duration: the test then names it.

use std::collections::BTreeSet;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use banlieue_api::banlieue::{Provider, VirtualMachine};
use banlieue_api::common::condition_types;
use banlieue_api::infrastructure::{LAMBDA_MICROVMS_PROVIDER_CLASS, LambdaMicrovmMachine};
use banlieue_aws::lambda_microvms::MicrovmFilter;
use banlieue_aws::{
    CredentialSource, LambdaMicrovmsApi, LambdaMicrovmsClient, StaticSource, WebIdentityConfig,
    WebIdentitySource,
};
use banlieue_cloud::leftovers::{Leftover, ensure_none_left};
use banlieue_provider_lambda_microvms::reconciler::machine::MACHINE_FINALIZER;
use banlieue_provider_lambda_microvms::reconciler::microvms::{SWEEP_GRACE, SWEEP_INTERVAL};
use futures::FutureExt as _;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::config::KubeConfigOptions;
use kube::{Client, Resource as _, ResourceExt};
use serde_json::json;

const ENV_PROVIDER: &str = "BANLIEUE_E2E_PROVIDER";
const ENV_PROVIDER_NAMESPACE: &str = "BANLIEUE_E2E_PROVIDER_NAMESPACE";
const ENV_NAMESPACE: &str = "BANLIEUE_E2E_NAMESPACE";
const ENV_IMAGE: &str = "BANLIEUE_E2E_IMAGE";
const ENV_CLASS: &str = "BANLIEUE_E2E_CLASS";
const ENV_IMAGE_ARN: &str = "BANLIEUE_E2E_IMAGE_ARN";
const ENV_KUBE_CONTEXT: &str = "BANLIEUE_E2E_KUBE_CONTEXT";
const ENV_ROLE_ARN: &str = "AWS_ROLE_ARN";
const ENV_TOKEN_FILE: &str = "AWS_WEB_IDENTITY_TOKEN_FILE";
const ENV_REGION: &str = "AWS_REGION";
const ENV_STOP: &str = "BANLIEUE_E2E_PROVIDER_STOP";
const ENV_START: &str = "BANLIEUE_E2E_PROVIDER_START";
const OBSERVER_SESSION_NAME: &str = "banlieue-e2e-observer";
const DEFAULT_NAMESPACE: &str = "banlieue-system";

/// Scheduling, the launch, `GuestReady`, and a restarted provider's start.
const READY_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Terminate and the finalizer.
const DELETE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// The orphan passes its grace, then waits at most one sweep interval, plus
/// slack for the `Provider`'s own requeue.
const SWEEP_TIMEOUT: Duration =
    Duration::from_secs(SWEEP_GRACE.as_secs() + 2 * SWEEP_INTERVAL.as_secs());
const POLL: Duration = Duration::from_secs(3);
/// Polled fast so the stop lands inside the create.
const FAST_POLL: Duration = Duration::from_millis(300);
const SUITE: &str = "e2e_orphan";
/// Every object this suite creates is named `e2e-lmvm-orphan-...`.
const RUN_NAME_PREFIX: &str = "e2e-lmvm-orphan";

fn optional(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn required(name: &str) -> String {
    optional(name)
        .unwrap_or_else(|| panic!("{name} is not set; see the module docs of tests/e2e_orphan.rs"))
}

fn run_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after the epoch")
        .subsec_nanos();
    format!("{RUN_NAME_PREFIX}-{:x}{nanos:x}", std::process::id())
}

fn condition_true(conditions: &[Condition], kind: &str) -> bool {
    conditions
        .iter()
        .any(|c| c.type_ == kind && c.status == "True")
}

/// Poll `check` every [`POLL`] until it returns `Some`, or panic naming
/// `what`.
async fn wait_for<T, F, Fut>(what: &str, timeout: Duration, mut check: F) -> T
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
        tokio::time::sleep(POLL).await;
    }
}

struct Fixture {
    client: Client,
    namespace: String,
    provider: Provider,
    image: String,
    class: String,
    image_arn: String,
    observer: LambdaMicrovmsClient,
}

impl Fixture {
    /// Read every setting first, then check the cluster's side and build
    /// the observer, failing in seconds on anything missing.
    async fn load() -> Self {
        let provider_name = required(ENV_PROVIDER);
        let image = required(ENV_IMAGE);
        let class = required(ENV_CLASS);
        let image_arn = required(ENV_IMAGE_ARN);
        let provider_namespace =
            optional(ENV_PROVIDER_NAMESPACE).unwrap_or_else(|| DEFAULT_NAMESPACE.to_string());
        let namespace = optional(ENV_NAMESPACE).unwrap_or_else(|| provider_namespace.clone());

        banlieue_tls::install_default_crypto_provider();
        let config = match optional(ENV_KUBE_CONTEXT) {
            Some(context) => kube::Config::from_kubeconfig(&KubeConfigOptions {
                context: Some(context.clone()),
                ..KubeConfigOptions::default()
            })
            .await
            .unwrap_or_else(|e| panic!("kubeconfig context {context}: {e}")),
            None => kube::Config::infer().await.unwrap_or_else(|e| {
                panic!("no kubeconfig: set KUBECONFIG or {ENV_KUBE_CONTEXT}: {e}")
            }),
        };
        let client = Client::try_from(config).expect("a client from the kubeconfig");
        let provider: Provider = Api::namespaced(client.clone(), &provider_namespace)
            .get(&provider_name)
            .await
            .unwrap_or_else(|e| panic!("Provider {provider_namespace}/{provider_name}: {e}"));
        assert_eq!(
            provider.spec.provider_class_ref.name, LAMBDA_MICROVMS_PROVIDER_CLASS,
            "{provider_name} is not a lambda-microvms Provider"
        );
        let region = provider
            .spec
            .connection
            .lambda_microvms
            .as_ref()
            .expect("the Provider's connection.lambdaMicrovms")
            .region
            .clone();
        assert!(
            provider
                .status
                .as_ref()
                .is_some_and(|s| !s.failure_domains.is_empty()),
            "Provider {provider_name} publishes no failure domain: is it Ready?"
        );
        Self {
            client,
            namespace,
            provider,
            image,
            class,
            image_arn,
            observer: observer(&region),
        }
    }

    fn api<K>(&self) -> Api<K>
    where
        K: kube::Resource<Scope = k8s_openapi::NamespaceResourceScope>,
        <K as kube::Resource>::DynamicType: Default,
    {
        Api::namespaced(self.client.clone(), &self.namespace)
    }

    fn region(&self) -> String {
        self.provider
            .spec
            .connection
            .lambda_microvms
            .as_ref()
            .map(|c| c.region.clone())
            .unwrap_or_default()
    }

    /// Placement on this `Provider`'s one failure domain, the region, by
    /// its `name` label (the region names it).
    fn placement(&self) -> serde_json::Value {
        let region = self.region();
        assert!(!region.is_empty(), "the Provider names no region");
        json!({
            "failureDomainSelector": {
                "matchExpressions": [
                    { "key": "name", "operator": "In", "values": [region] }
                ]
            }
        })
    }

    /// The machine the controller made for the `VirtualMachine` `vm`.
    async fn machine_of(&self, vm: &str) -> Option<LambdaMicrovmMachine> {
        self.api::<LambdaMicrovmMachine>()
            .list(&ListParams::default())
            .await
            .ok()?
            .items
            .into_iter()
            .find(|m| {
                m.owner_references()
                    .iter()
                    .any(|o| o.kind == "VirtualMachine" && o.name == vm)
            })
    }

    /// The cost guard: fails, naming each, on a live MicroVM of the image
    /// that no machine in the cluster records. Never deletes anything.
    async fn refuse_leftovers(&self) {
        let recorded: BTreeSet<String> = Api::<LambdaMicrovmMachine>::all(self.client.clone())
            .list(&ListParams::default())
            .await
            .unwrap_or_else(|e| panic!("{SUITE}: listing LambdaMicrovmMachines: {e}"))
            .items
            .into_iter()
            .filter_map(|m| m.status.and_then(|s| s.microvm_id))
            .collect();
        let found: Vec<Leftover> = self
            .observer
            .list_microvms(&MicrovmFilter::image(&self.image_arn))
            .await
            .unwrap_or_else(|e| panic!("{SUITE}: listing the image's MicroVMs: {e}"))
            .into_iter()
            .filter(|m| !m.state.is_ending() && !recorded.contains(&m.microvm_id))
            .map(|m| Leftover::new("microvm", &m.microvm_id, m.state.as_str()))
            .collect();
        if let Err(message) = ensure_none_left(SUITE, &self.image_arn, &found) {
            panic!("{message}");
        }
    }
}

/// The observer: an operator's session, or a role assumed by web identity.
fn observer(region: &str) -> LambdaMicrovmsClient {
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
    LambdaMicrovmsClient::new(region, source).expect("observer Lambda MicroVMs client")
}

/// Run one of the two commands; fail naming it if it does not succeed.
fn run_command(var: &str, command: &str) -> Result<(), String> {
    eprintln!("  $ {command}   ({var})");
    let status = Command::new("sh")
        .arg("-c")
        .arg(command)
        .status()
        .map_err(|e| format!("{var}: {e}"))?;
    if !status.success() {
        return Err(format!("{var} failed ({status}): {command}"));
    }
    Ok(())
}

/// The provider's stop and start lines, and whether this run stopped it.
struct Switch {
    stop: String,
    start: String,
    stopped: bool,
}

impl Switch {
    fn load() -> Self {
        Self {
            stop: required(ENV_STOP),
            start: required(ENV_START),
            stopped: false,
        }
    }

    fn stop(&mut self) {
        self.stopped = true;
        run_command(ENV_STOP, &self.stop).unwrap_or_else(|e| panic!("{e}"));
    }

    fn start(&mut self) {
        run_command(ENV_START, &self.start).unwrap_or_else(|e| panic!("{e}"));
        self.stopped = false;
    }
}

impl Fixture {
    /// The ID of every MicroVM the account lists for the image, ended ones
    /// included.
    async fn listed(&self) -> Result<BTreeSet<String>, String> {
        Ok(self
            .observer
            .list_microvms(&MicrovmFilter::image(&self.image_arn))
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|m| m.microvm_id)
            .collect())
    }

    /// Whether MicroVM `id` is gone or ending; `None` when it cannot be read.
    async fn ended(&self, id: &str) -> Option<bool> {
        let vm = self.observer.get_microvm(id).await.ok()?;
        Some(vm.is_none_or(|vm| vm.state.is_ending()))
    }

    async fn create_vm(&self, name: &str) {
        let vm: VirtualMachine = serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VirtualMachine",
            "metadata": { "name": name },
            "spec": {
                "classRef": { "name": self.class },
                "imageRef": { "name": self.image },
                "placement": self.placement(),
                "desiredPowerState": "PoweredOn",
                "migrationPolicy": "never"
            }
        }))
        .expect("VirtualMachine JSON");
        self.api::<VirtualMachine>()
            .create(&PostParams::default(), &vm)
            .await
            .unwrap_or_else(|e| panic!("creating VirtualMachine {name}: {e}"));
    }

    /// Wait until `name`'s machine records a MicroVM and the
    /// `VirtualMachine` mirrors `GuestReady`; the machine and MicroVM names.
    async fn guest_ready(&self, name: &str) -> (String, String) {
        let vms = self.api::<VirtualMachine>();
        wait_for(
            &format!("{name}: a recorded MicroVM and GuestReady"),
            READY_TIMEOUT,
            || async {
                let m = self.machine_of(name).await?;
                let machine = m.name_any();
                let st = m.status?;
                let vm = vms.get(name).await.ok()?.status?;
                (condition_true(&st.conditions, condition_types::GUEST_READY)
                    && condition_true(&vm.conditions, condition_types::GUEST_READY))
                .then_some((machine, st.microvm_id?))
            },
        )
        .await
    }

    /// Delete `name` and wait until it and MicroVM `id` are gone.
    async fn delete_and_wait(&self, name: &str, id: &str) {
        let vms = self.api::<VirtualMachine>();
        vms.delete(name, &DeleteParams::default())
            .await
            .unwrap_or_else(|e| panic!("deleting VirtualMachine {name}: {e}"));
        wait_for(
            &format!("{name} gone and its MicroVM ended"),
            DELETE_TIMEOUT,
            || async {
                let gone = vms.get_opt(name).await.ok()?.is_none();
                (gone && self.ended(id).await?).then_some(())
            },
        )
        .await;
    }

    /// After a run, passed or not: start a provider it stopped, delete its
    /// `VirtualMachine`s, wait for its MicroVMs to end, and only then fail.
    async fn finish(
        &self,
        switch: &Switch,
        names: &[&str],
        baseline: &BTreeSet<String>,
        outcome: std::thread::Result<()>,
    ) {
        let restarted = if switch.stopped {
            run_command(ENV_START, &switch.start)
        } else {
            Ok(())
        };
        for name in names {
            let _ = self
                .api::<VirtualMachine>()
                .delete(name, &DeleteParams::default())
                .await;
        }
        let start = Instant::now();
        let left = loop {
            let mut left = Vec::new();
            match self.listed().await {
                Ok(ids) => {
                    for id in ids.difference(baseline) {
                        if self.ended(id).await != Some(true) {
                            left.push(id.clone());
                        }
                    }
                }
                Err(e) => left.push(format!("unknown: {e}")),
            }
            if left.is_empty() || start.elapsed() >= DELETE_TIMEOUT {
                break left;
            }
            tokio::time::sleep(POLL).await;
        };
        if let Err(e) = &restarted {
            eprintln!("  !! the provider was left stopped: {e}");
        }
        if !left.is_empty() {
            eprintln!("  !! LEFT IN THE ACCOUNT: {}", left.join(", "));
        }
        if let Err(payload) = outcome {
            std::panic::resume_unwind(payload);
        }
        restarted.expect("restarting the provider");
        assert!(left.is_empty(), "the run passed but left {left:?}");
    }
}

#[tokio::test]
#[ignore = "needs a cluster running banlieue, an AWS account and a way to stop the provider: see the module docs"]
async fn a_provider_restarted_mid_create_launches_nothing_twice() {
    let mut switch = Switch::load();
    let fx = Fixture::load().await;
    fx.refuse_leftovers().await;
    let baseline = fx.listed().await.expect("observer");
    let name = run_name();
    let outcome = std::panic::AssertUnwindSafe(adopt(&fx, &name, &baseline, &mut switch))
        .catch_unwind()
        .await;
    fx.finish(&switch, &[&name], &baseline, outcome).await;
}

async fn adopt(fx: &Fixture, name: &str, baseline: &BTreeSet<String>, switch: &mut Switch) {
    fx.create_vm(name).await;
    let start = Instant::now();
    let first = loop {
        if let Some(id) = fx
            .listed()
            .await
            .ok()
            .and_then(|ids| ids.difference(baseline).next().cloned())
        {
            break id;
        }
        assert!(start.elapsed() < READY_TIMEOUT, "no MicroVM was launched");
        tokio::time::sleep(FAST_POLL).await;
    };
    switch.stop();

    // With the provider down: one MicroVM, and no record of it.
    let machine = fx.machine_of(name).await.expect("the machine");
    let machine_name = machine.name_any();
    let machines = fx.api::<LambdaMicrovmMachine>();
    match machine.status.and_then(|s| s.microvm_id) {
        Some(id) => {
            assert_eq!(id, first, "the machine recorded another MicroVM");
            eprintln!("  stopped after status.microvmId was recorded: removing it");
            machines
                .patch_status(
                    &machine_name,
                    &PatchParams::default(),
                    &Patch::Merge(json!({ "status": { "microvmId": null } })),
                )
                .await
                .unwrap_or_else(|e| panic!("removing status.microvmId: {e}"));
        }
        None => eprintln!("  stopped before status.microvmId was recorded"),
    }
    let unrecorded = fx.machine_of(name).await.expect("the machine");
    assert_eq!(
        unrecorded.status.and_then(|s| s.microvm_id),
        None,
        "status.microvmId is still set: the restart would prove nothing"
    );
    let one = BTreeSet::from([first.clone()]);
    let launched = |ids: BTreeSet<String>| ids.difference(baseline).cloned().collect();
    let before: BTreeSet<String> = launched(fx.listed().await.expect("observer"));
    assert_eq!(before, one, "MicroVMs before the restart");

    switch.start();
    let (_, id) = fx.guest_ready(name).await;
    assert_eq!(id, first, "the restarted provider recorded another MicroVM");
    let after: BTreeSet<String> = launched(fx.listed().await.expect("observer"));
    assert_eq!(after, one, "the restart launched a second MicroVM");
    fx.delete_and_wait(name, &id).await;
}

#[tokio::test]
#[ignore = "needs a cluster running banlieue, an AWS account and a way to stop the provider: see the module docs"]
async fn the_orphan_sweep_ends_only_the_microvm_no_machine_records() {
    let mut switch = Switch::load();
    let fx = Fixture::load().await;
    fx.refuse_leftovers().await;
    let baseline = fx.listed().await.expect("observer");
    let run = run_name();
    let (orphan, kept) = (format!("{run}-lost"), format!("{run}-kept"));
    let outcome = std::panic::AssertUnwindSafe(sweep(&fx, &orphan, &kept, &mut switch))
        .catch_unwind()
        .await;
    fx.finish(&switch, &[&orphan, &kept], &baseline, outcome)
        .await;
}

async fn sweep(fx: &Fixture, orphan: &str, kept: &str, switch: &mut Switch) {
    fx.create_vm(orphan).await;
    fx.create_vm(kept).await;
    let (orphan_machine, orphan_id) = fx.guest_ready(orphan).await;
    let (_, kept_id) = fx.guest_ready(kept).await;
    let started = fx
        .observer
        .get_microvm(&orphan_id)
        .await
        .expect("observer")
        .and_then(|vm| vm.started_at)
        .expect("the orphan's start time");
    switch.stop();

    // Lose the machine: deleted, with nobody to run its finalizer.
    let vms = fx.api::<VirtualMachine>();
    let machines = fx.api::<LambdaMicrovmMachine>();
    vms.delete(orphan, &DeleteParams::default())
        .await
        .unwrap_or_else(|e| panic!("deleting VirtualMachine {orphan}: {e}"));
    let held = wait_for("the machine to be deleting", DELETE_TIMEOUT, || async {
        machines
            .get(&orphan_machine)
            .await
            .ok()
            .filter(|m| m.meta().deletion_timestamp.is_some())
    })
    .await;
    let rest: Vec<String> = held
        .finalizers()
        .iter()
        .filter(|f| *f != MACHINE_FINALIZER)
        .cloned()
        .collect();
    machines
        .patch(
            &orphan_machine,
            &PatchParams::default(),
            &Patch::Merge(json!({ "metadata": { "finalizers": rest } })),
        )
        .await
        .unwrap_or_else(|e| panic!("removing the finalizer of {orphan_machine}: {e}"));
    wait_for("the machine to be gone", DELETE_TIMEOUT, || async {
        machines
            .get_opt(&orphan_machine)
            .await
            .ok()?
            .is_none()
            .then_some(())
    })
    .await;
    assert_eq!(
        fx.ended(&orphan_id).await,
        Some(false),
        "the MicroVM ended with its machine: it was never an orphan"
    );

    switch.start();
    wait_for("the sweep to end the orphan", SWEEP_TIMEOUT, || async {
        assert_ne!(
            fx.ended(&kept_id).await,
            Some(true),
            "the MicroVM a machine records was ended"
        );
        fx.ended(&orphan_id).await?.then_some(())
    })
    .await;
    let age = jiff::Timestamp::now().duration_since(started);
    eprintln!("  the orphan was ended at age {}s", age.as_secs());
    assert!(
        age.unsigned_abs() >= SWEEP_GRACE,
        "ended before the grace period: age {}s",
        age.as_secs()
    );
    let (_, still) = fx.guest_ready(kept).await;
    assert_eq!(still, kept_id, "the kept machine's MicroVM changed");
    fx.delete_and_wait(kept, &kept_id).await;
}
