// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Roadmap 25 phase D's machine lifecycle, end to end against a real cluster
//! and a real AWS account (ADR-0169 Decisions 2 and 3).
//!
//! A `VirtualMachine` scheduled onto a `lambda-microvms` `Provider` becomes
//! **one** MicroVM of the image its `LambdaMicrovmMachine` names: the
//! machine records the MicroVM's ID and `providerID`, reports `GuestReady`
//! once the service shows it `RUNNING`, and carries `startedAt` and
//! `expiresAt`, which the `VirtualMachine` mirrors. `desiredPowerState:
//! Suspended` suspends that same MicroVM (still `GuestReady`) and
//! `PoweredOn` resumes it. Deleting the `VirtualMachine` terminates it.
//! When the `Provider`'s `idlePolicy` has `autoResume`, a suspended MicroVM
//! is already at `PoweredOn` (its first request resumes it), so the suite
//! instead checks that `PoweredOn` leaves it suspended and `GuestReady` for
//! a hold of several requeues: run it once with each setting to cover both.
//!
//! Everything in the account is checked from outside the provider by a
//! read-only observer: `GetMicrovm` by the recorded ID and `ListMicrovms` by
//! the image. The provider and the controller run however the cluster runs
//! them: installed by the operator, or as local binaries against a kind
//! cluster (`banlieue controller` and `banlieue provider lambda-microvms
//! --provider-name <name>`). A kind cluster has no issuer STS trusts, so the
//! local provider is started through
//! `banlieue_provider_lambda_microvms::run_with_factory` with an operator's
//! own session; this suite does not care which.
//!
//! Assumes banlieue is installed: the `Provider` `Ready`, a `VMImage` ready
//! for it (a `Template` source naming an image by ARN is enough) and a
//! `VMClass` it maps. `#[ignore]`d: running it is an explicit request, and a
//! missing setting, an unreachable cluster or a refused AWS call fails,
//! never skips.
//!
//! **Cost guard (ADR-0158 Decision 8).** Before creating anything, the
//! suite lists the MicroVMs of `BANLIEUE_E2E_IMAGE_ARN` that are not ending
//! and that no `LambdaMicrovmMachine` in the cluster records, and fails
//! naming each one: an earlier run left it. It never deletes what it finds,
//! and it deletes nothing it did not create (only its own `VirtualMachine`;
//! the controller and the provider do the rest).
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=lmvm-cc \
//! BANLIEUE_E2E_IMAGE=sandbox \
//! BANLIEUE_E2E_CLASS=sandbox-small \
//! BANLIEUE_E2E_IMAGE_ARN=arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-2048 \
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=... \
//!   cargo test -p banlieue-provider-lambda-microvms --test e2e_machine -- --ignored --nocapture
//! ```
//!
//! The observer's credentials are a session (the three `AWS_*` keys above)
//! or a role to assume by web identity (`AWS_ROLE_ARN` and
//! `AWS_WEB_IDENTITY_TOKEN_FILE`). It needs `lambda:GetMicrovm` and
//! `lambda:ListMicrovms`, nothing else. The region is the `Provider`'s.
//!
//! Optional: `BANLIEUE_E2E_PROVIDER_NAMESPACE` (default `banlieue-system`),
//! `BANLIEUE_E2E_NAMESPACE` (default the `Provider`'s).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use banlieue_api::banlieue::{Provider, VirtualMachine};
use banlieue_api::common::{PowerState, condition_types};
use banlieue_api::infrastructure::{
    LAMBDA_MICROVMS_PROVIDER_CLASS, LambdaMicrovmMachine, lambda_microvm_provider_id,
};
use banlieue_aws::lambda_microvms::{MicrovmFilter, MicrovmState};
use banlieue_aws::{
    CredentialSource, LambdaMicrovmsApi, LambdaMicrovmsClient, StaticSource, WebIdentityConfig,
    WebIdentitySource,
};
use banlieue_cloud::leftovers::{Leftover, ensure_none_left};
use futures::FutureExt as _;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::api::{Api, DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::config::KubeConfigOptions;
use kube::{Client, ResourceExt};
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
const OBSERVER_SESSION_NAME: &str = "banlieue-e2e-observer";
const DEFAULT_NAMESPACE: &str = "banlieue-system";

/// Scheduling and the launch: the controller and the provider react to
/// watches, and a launch is seconds.
const CREATE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// `RunMicrovm` to `RUNNING`: a snapshot restore and the `/run` hook.
const READY_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// A suspend or a resume (about a second each, measured) plus a poll.
const POWER_TIMEOUT: Duration = Duration::from_secs(3 * 60);
/// Terminate and the finalizer.
const DELETE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const POLL: Duration = Duration::from_secs(3);
/// With `autoResume`, how long `PoweredOn` must leave a suspended MicroVM
/// alone: several of the provider's requeues, so a stray `ResumeMicrovm`
/// would show.
const AUTO_RESUME_HOLD: Duration = Duration::from_secs(45);
const SUITE: &str = "e2e_machine";
/// Every object this suite creates is named `e2e-lmvm-vm-...`.
const RUN_NAME_PREFIX: &str = "e2e-lmvm-vm";

fn optional(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn required(name: &str) -> String {
    optional(name)
        .unwrap_or_else(|| panic!("{name} is not set; see the module docs of tests/e2e_machine.rs"))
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

/// Check `check` every [`POLL`] for `period`, and panic naming `what` the
/// first time it returns `None`: the state must hold, not merely be reached.
async fn hold<F, Fut>(what: &str, period: Duration, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<()>>,
{
    let start = Instant::now();
    eprintln!("  ... holding for {}s: {what}", period.as_secs());
    while start.elapsed() < period {
        assert!(
            check().await.is_some(),
            "did not hold after {}s: {what}",
            start.elapsed().as_secs()
        );
        tokio::time::sleep(POLL).await;
    }
    eprintln!("  ok held {what}");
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

    /// The `Provider`'s customer managed KMS key, when it names one.
    fn kms_key_arn(&self) -> Option<String> {
        self.provider
            .spec
            .connection
            .lambda_microvms
            .as_ref()
            .and_then(|c| c.kms_key_arn.clone())
    }

    /// Whether the `Provider`'s idle policy resumes a suspended MicroVM on
    /// its first request, which makes a suspended MicroVM count as
    /// `PoweredOn`.
    fn auto_resume(&self) -> bool {
        self.provider
            .spec
            .connection
            .lambda_microvms
            .as_ref()
            .and_then(|c| c.idle_policy.as_ref())
            .is_some_and(|p| p.auto_resume)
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

#[tokio::test]
#[ignore = "needs a cluster running banlieue and an AWS account: see the module docs"]
async fn a_virtual_machine_becomes_one_microvm_suspends_resumes_and_ends() {
    let fx = Fixture::load().await;
    fx.refuse_leftovers().await;
    let name = run_name();
    let mut launched: Option<String> = None;

    let outcome = std::panic::AssertUnwindSafe(run(&fx, &name, &mut launched))
        .catch_unwind()
        .await;

    // Always remove what this run created: its VirtualMachine. The
    // controller deletes the machine and the provider terminates the
    // MicroVM; this run never terminates anything itself.
    let _ = fx
        .api::<VirtualMachine>()
        .delete(&name, &DeleteParams::default())
        .await;
    let mut left: Option<String> = None;
    if let Some(id) = &launched {
        let start = Instant::now();
        loop {
            match fx.observer.get_microvm(id).await {
                Ok(None) => break,
                Ok(Some(vm)) if vm.state.is_ending() => break,
                _ if start.elapsed() >= DELETE_TIMEOUT => {
                    left = Some(id.clone());
                    break;
                }
                _ => tokio::time::sleep(POLL).await,
            }
        }
    }
    if let Err(payload) = outcome {
        if let Some(id) = &left {
            eprintln!("  !! LEFT IN THE ACCOUNT: microvm {id}");
        }
        std::panic::resume_unwind(payload);
    }
    assert!(left.is_none(), "the run passed but left MicroVM {left:?}");
}

async fn run(fx: &Fixture, name: &str, launched: &mut Option<String>) {
    let vms = fx.api::<VirtualMachine>();
    let vm: VirtualMachine = serde_json::from_value(json!({
        "apiVersion": "banlieue.io/v1alpha1",
        "kind": "VirtualMachine",
        "metadata": { "name": name },
        "spec": {
            "classRef": { "name": fx.class },
            "imageRef": { "name": fx.image },
            "placement": fx.placement(),
            "desiredPowerState": "PoweredOn",
            "migrationPolicy": "never"
        }
    }))
    .expect("VirtualMachine JSON");
    vms.create(&PostParams::default(), &vm)
        .await
        .unwrap_or_else(|e| panic!("creating VirtualMachine {name}: {e}"));

    // --- one MicroVM, recorded at once --------------------------------------
    let (machine_name, id) = wait_for(
        "the machine to record a MicroVM",
        CREATE_TIMEOUT,
        || async {
            let m = fx.machine_of(name).await?;
            Some((m.name_any(), m.status?.microvm_id?))
        },
    )
    .await;
    *launched = Some(id.clone());
    let region = fx.region();

    // --- RUNNING: GuestReady, provisioned, start and expiry, mirrored -------
    wait_for(
        "the VirtualMachine to mirror GuestReady, provisioned and expiresAt",
        READY_TIMEOUT,
        || async {
            let st = vms.get(name).await.ok()?.status?;
            (condition_true(&st.conditions, condition_types::GUEST_READY)
                && st.initialization.provisioned == Some(true)
                && st.expires_at.is_some())
            .then_some(())
        },
    )
    .await;
    let machine = fx.machine_of(name).await.expect("the machine");
    assert_eq!(machine.name_any(), machine_name);
    assert_eq!(
        machine.spec.provider_id.as_deref(),
        Some(lambda_microvm_provider_id(&region, &id).as_str()),
        "spec.providerID"
    );
    let st = machine.status.clone().expect("machine status");
    let started = st.started_at.clone().expect("startedAt").0;
    let expires = st.expires_at.clone().expect("expiresAt").0;
    assert_eq!(
        expires.duration_since(started).as_secs(),
        i64::from(machine.spec.maximum_duration_seconds),
        "expiresAt is startedAt plus the maximum duration"
    );
    let live = fx
        .observer
        .get_microvm(&id)
        .await
        .expect("observer")
        .expect("the recorded MicroVM exists");
    assert_eq!(live.state, MicrovmState::Running);
    assert_eq!(
        live.image_arn, machine.spec.image_arn,
        "the machine's image"
    );
    // The service reports milliseconds; a Kubernetes `Time` keeps whole
    // seconds, so the status is the account's expiry truncated.
    assert_eq!(
        live.expires_at().map(|at| at.as_second()),
        Some(expires.as_second()),
        "the account's expiry, to the second"
    );
    assert!(
        st.addresses.iter().any(|a| a.address == live.endpoint),
        "the endpoint is the machine's address"
    );
    // With a customer managed key on the `Provider`, the account must say
    // this MicroVM uses it: a run that dropped the key would pass otherwise.
    assert_eq!(
        live.kms_key_identifier,
        fx.kms_key_arn(),
        "the MicroVM's KMS key is the Provider's kmsKeyArn"
    );

    // --- suspend, then resume the same MicroVM ------------------------------
    // With the `Provider`'s `autoResume`, a suspended MicroVM is already at
    // `PoweredOn`: banlieue leaves it for its first request to resume, so
    // the account and both statuses stay suspended (and still `GuestReady`)
    // for the whole hold. Without it, banlieue calls `ResumeMicrovm`.
    let auto_resume = fx.auto_resume();
    if auto_resume {
        eprintln!("  (the Provider's idlePolicy has autoResume: PoweredOn leaves it suspended)");
    }
    let resumed = if auto_resume {
        (PowerState::Suspended, MicrovmState::Suspended)
    } else {
        (PowerState::PoweredOn, MicrovmState::Running)
    };
    let steps = [
        (
            PowerState::Suspended,
            (PowerState::Suspended, MicrovmState::Suspended),
        ),
        (PowerState::PoweredOn, resumed),
    ];
    for (step, (desired, (observed, state))) in steps.into_iter().enumerate() {
        let value = serde_json::to_value(&desired).expect("power state");
        vms.patch(
            name,
            &PatchParams::default(),
            &Patch::Merge(json!({ "spec": { "desiredPowerState": value } })),
        )
        .await
        .unwrap_or_else(|e| panic!("setting desiredPowerState {desired:?}: {e}"));
        let what = format!(
            "desired {desired:?}: {observed:?} on the machine and the VirtualMachine, {state:?} in the account"
        );
        let vms = &vms;
        let at_step = || {
            let observed = observed.clone();
            let state = state.clone();
            let id = id.clone();
            async move {
                let m = fx.machine_of(name).await?.status?;
                if m.observed_power_state != Some(observed.clone())
                    || !condition_true(&m.conditions, condition_types::GUEST_READY)
                {
                    return None;
                }
                let v = vms.get(name).await.ok()?.status?;
                if v.observed_power_state != Some(observed) {
                    return None;
                }
                let vm = fx.observer.get_microvm(&id).await.ok()??;
                (vm.state == state).then_some(())
            }
        };
        wait_for(&what, POWER_TIMEOUT, at_step).await;
        if step > 0 && auto_resume {
            hold(&what, AUTO_RESUME_HOLD, at_step).await;
        }
    }

    // --- delete: terminated, the machine gone --------------------------------
    vms.delete(name, &DeleteParams::default())
        .await
        .unwrap_or_else(|e| panic!("deleting VirtualMachine {name}: {e}"));
    let machines = fx.api::<LambdaMicrovmMachine>();
    wait_for(
        "the VirtualMachine and its machine to be gone",
        DELETE_TIMEOUT,
        || async {
            let vm_gone = vms.get_opt(name).await.ok()?.is_none();
            let m_gone = machines.get_opt(&machine_name).await.ok()?.is_none();
            (vm_gone && m_gone).then_some(())
        },
    )
    .await;
    wait_for("the MicroVM to be terminated", DELETE_TIMEOUT, || async {
        match fx.observer.get_microvm(&id).await.ok()? {
            None => Some(()),
            Some(vm) => vm.state.is_ending().then_some(()),
        }
    })
    .await;
}
