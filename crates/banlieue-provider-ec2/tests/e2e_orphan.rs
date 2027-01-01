// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! What a provider restart must not break on EC2, and what ends an instance
//! nobody records any more, against a real cluster and a real AWS account
//! (roadmap 24's definition of done; ADR-0174 Decision 2, ADR-0158
//! Decisions 4 to 6, ADR-0186 criterion C1). Three tests, each of which stops
//! and starts the provider:
//!
//! 1. **A restart mid-create duplicates nothing**
//!    (`a_provider_killed_mid_create_duplicates_nothing_and_leaves_nothing`,
//!    1 to 3 minutes). The provider is stopped the moment the account shows an
//!    instance tagged with the `EC2Machine`'s UID, and started again. The run
//!    says whether `status.instanceId` was already recorded: usually it was,
//!    and the restarted provider then reads the instance **by ID**.
//! 2. **A lost record is adopted by tag**
//!    (`a_restarted_provider_adopts_an_unrecorded_instance_by_its_tag`, 1 to 4
//!    minutes). The same, but with the provider down the test removes
//!    `status.instanceId` if it was recorded: the state a crash between
//!    `RunInstances` and the status write leaves. The restarted provider must
//!    record the **same** instance, and its log must say that it adopted it
//!    (a repeated `RunInstances` with the same client token would return the
//!    same ID, and would not be adoption).
//! 3. **The orphan sweep ends an instance no machine records, and only that
//!    one** (`the_orphan_sweep_ends_only_the_instance_no_machine_records`, 20
//!    to 40 minutes: the grace period is 15, and the sweep runs about every
//!    10). Two `VirtualMachine`s run, the one that stays launched first. With
//!    the provider down, the other is deleted and its `EC2Machine`'s finalizer
//!    removed, so its instance is recorded nowhere. A pass of the restarted
//!    provider's sweep inside the grace period must leave it running, a pass
//!    after it must terminate it, and the instance that is recorded, older
//!    than the orphan, must stay.
//!
//! **Nitro Enclaves.** Tests 1 and 2 also run on a `nitroEnclave` class:
//! `BANLIEUE_E2E_CLASS` names it and `BANLIEUE_E2E_IMAGE` an image with an
//! `enclaveImage`. Adoption has a check of its own there (an instance whose
//! enclave option differs from the spec is refused), so test 2 also requires
//! `status.enclaveEnabled` to equal the spec. `make ec2-adoption-e2e` runs
//! test 2 alone; the sweep does not look at enclaves.
//!
//! **Stop and start.** `BANLIEUE_E2E_PROVIDER_STOP` and
//! `BANLIEUE_E2E_PROVIDER_START` are shell lines run with `sh -c`. Each must
//! return only when its work is done: STOP once no provider process for this
//! `Provider` is running, START once one is serving again. A command that
//! fails, fails the test. `scripts/ec2-e2e-provider.sh` implements both for
//! the operator's workload (pause the `Provider` so the operator leaves the
//! Deployment alone, scale it to zero and kill the pod; then the reverse),
//! and `make ec2-orphan-e2e` uses it unless the variables are set. The
//! provider must run as a pod the operator rendered: tests 2 and 3 read its
//! log, at `info` or finer.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=ec2-cc \
//! BANLIEUE_E2E_IMAGE=kairos-ec2 \
//! BANLIEUE_E2E_CLASS=ec2-small \
//! BANLIEUE_E2E_PROVIDER_STOP='scripts/ec2-e2e-provider.sh stop' \
//! BANLIEUE_E2E_PROVIDER_START='scripts/ec2-e2e-provider.sh start' \
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=... \
//!   cargo test -p banlieue-provider-ec2 --test e2e_orphan -- \
//!   --ignored --nocapture --test-threads=1
//! ```
//!
//! **Permissions.** In AWS the observer only reads, with
//! `ec2:DescribeInstances` and `ec2:DescribeVolumes`: the orphan is made by
//! losing its Kubernetes object, never by tagging or launching anything, so
//! it carries the tags the provider itself wrote. Its credentials must
//! outlive the run: an hour for all three tests. In the cluster, beyond what
//! `e2e_machine.rs` needs: `patch` on `ec2machines` and `ec2machines/status`,
//! `list` on `pods` and `get` on `pods/log`, plus what STOP and START do. The
//! optional settings are as in `e2e_machine.rs`.
//!
//! **If a run dies.** A failed test, or one stopped with Ctrl-C, starts the
//! provider it stopped, deletes its `VirtualMachine`s and waits until nothing
//! of it is left; an orphan is then the sweep's to end, which the cleanup
//! waits for (up to 35 minutes). A process killed outright does none of that.
//! What it printed last says how to start the provider, and a running
//! provider ends the orphan by itself within that time: the instance keeps
//! its ownership tags and no machine has its UID. Until the provider is
//! started, nothing does, and the instance bills. The next run's cost guard
//! names whatever is still there (every object is named
//! `e2e-ec2-orphan-...`).

mod common;

use std::panic::AssertUnwindSafe;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use banlieue_api::banlieue::VirtualMachine;
use banlieue_api::common::condition_types;
use banlieue_api::infrastructure::EC2Machine;
use banlieue_aws::types::{Instance, InstanceState};
use banlieue_provider_ec2::reconciler::ec2machine::{LOG_ADOPTING, MACHINE_FINALIZER};
use banlieue_provider_ec2::reconciler::instances::{
    LOG_SWEEP_FINISHED, LOG_SWEPT, SWEEP_GRACE, SWEEP_INTERVAL,
};
use common::{
    ENV_CLASS, Fixture, condition_true, require_canadian_region, required, run_prefix, short,
    wait_for, wait_for_opt,
};
use futures::FutureExt as _;
use k8s_openapi::api::core::v1::{ConfigMap, Pod};
use kube::ResourceExt;
use kube::api::{Api, DeleteParams, ListParams, LogParams, Patch, PatchParams, PostParams};
use serde_json::json;

const ENV_STOP: &str = "BANLIEUE_E2E_PROVIDER_STOP";
const ENV_START: &str = "BANLIEUE_E2E_PROVIDER_START";

/// Scheduling and the controller creating the `EC2Machine`.
const CREATE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// From the `EC2Machine` to the first tagged instance: one `RunInstances`.
const INSTANCE_TIMEOUT: Duration = Duration::from_secs(3 * 60);
/// Polled fast so the stop lands inside the create, not after the boot.
const FAST_POLL: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_secs(5);
/// This suite's name, in the cost guard's failure.
const SUITE: &str = "e2e_orphan";
/// This suite's run label: every object is named `e2e-ec2-orphan-...`.
const RUN_LABEL: &str = "orphan";
/// A restarted provider, a booting guest and the console's 30 s refresh.
const READY_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const DELETE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// A restarted provider's first pass over the `Provider` or a machine, and
/// its line in the log.
const LOG_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// An orphan passes its grace, then waits for a pass: one interval, or
/// nearly two when a reconcile in between found the sweep not due yet.
const SWEEP_TIMEOUT: Duration =
    Duration::from_secs(SWEEP_GRACE.as_secs() + 2 * SWEEP_INTERVAL.as_secs());
/// Selects the pods of one `Provider`'s workload, with its name appended:
/// the Deployment's selector (`banlieue-operator`'s `naming.rs`), the same
/// one `scripts/ec2-e2e-provider.sh` uses.
const PROVIDER_POD_SELECTOR: &str = "app.kubernetes.io/name=banlieue,banlieue.io/provider";

/// Set once Ctrl-C ended a test, so the ones after it do not start.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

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
        eprintln!(
            "  stopping the provider. If this process is killed before it says the provider \
             is started again, run: {}",
            self.start
        );
        self.stopped = true;
        run_command(ENV_STOP, &self.stop).unwrap_or_else(|e| panic!("{e}"));
    }

    fn start(&mut self) {
        run_command(ENV_START, &self.start).unwrap_or_else(|e| panic!("{e}"));
        self.stopped = false;
        eprintln!("  the provider is started again");
    }
}

/// What one test did that cleanup has to undo.
struct Run {
    switch: Switch,
    /// Its `VirtualMachine`s, each with a `ConfigMap` of the same name.
    names: Vec<String>,
    /// The UIDs of their `EC2Machine`s, as far as it got.
    owners: Vec<String>,
    /// It left an instance only the sweep ends.
    orphaned: bool,
}

impl Run {
    fn new(names: &[&str]) -> Self {
        Self {
            switch: Switch::load(),
            names: names.iter().map(ToString::to_string).collect(),
            owners: Vec::new(),
            orphaned: false,
        }
    }
}

/// Runs a test's body; a panic in it, or Ctrl-C, is the returned error, so
/// that [`finish`] always follows.
async fn guarded(body: impl Future<Output = ()>) -> std::thread::Result<()> {
    AssertUnwindSafe(async {
        tokio::select! {
            () = body => {}
            signal = tokio::signal::ctrl_c() => {
                INTERRUPTED.store(true, Ordering::SeqCst);
                panic!("interrupted ({signal:?}); cleaning up, do not kill this process");
            }
        }
    })
    .catch_unwind()
    .await
}

/// What every test checks before it creates anything.
async fn load() -> Fixture {
    assert!(
        !INTERRUPTED.load(Ordering::SeqCst),
        "not started: the run was interrupted"
    );
    let fx = Fixture::load(ENV_CLASS, 0).await;
    require_canadian_region(&fx.region());
    fx.refuse_leftovers(SUITE, RUN_LABEL).await;
    fx
}

/// What this run still holds: everything tagged with its owners, and
/// everything named as this suite's (the cost guard saw none before it).
async fn left_by(fx: &Fixture, run: &Run) -> Result<Vec<String>, String> {
    let mut left = Vec::new();
    for uid in &run.owners {
        left.extend(fx.observer.leaks(uid).await?);
    }
    if left.is_empty() {
        left.extend(
            fx.observer
                .leftovers(&fx.provider_tag(), RUN_LABEL)
                .await?
                .into_iter()
                .map(|l| format!("{} {} ({})", l.kind, l.id, l.detail)),
        );
    }
    Ok(left)
}

/// After a run, passed or not: start a provider it stopped, delete its
/// objects, wait until the account holds nothing of it, and only then fail.
async fn finish(fx: &Fixture, run: &Run, outcome: std::thread::Result<()>) {
    let restarted = if run.switch.stopped {
        run_command(ENV_START, &run.switch.start)
    } else {
        Ok(())
    };
    for name in &run.names {
        let _ = fx
            .api::<VirtualMachine>()
            .delete(name, &DeleteParams::default())
            .await;
        let _ = fx
            .api::<ConfigMap>()
            .delete(name, &DeleteParams::default())
            .await;
    }
    let timeout = if run.orphaned {
        SWEEP_TIMEOUT
    } else {
        DELETE_TIMEOUT
    };
    let clean = wait_for_opt(
        POLL,
        "nothing of this run left in the account",
        timeout,
        || async { left_by(fx, run).await.ok()?.is_empty().then_some(()) },
    )
    .await;
    let left = match clean {
        Some(()) => Vec::new(),
        None => left_by(fx, run).await.unwrap_or_else(|e| vec![e]),
    };
    if let Err(e) = &restarted {
        eprintln!("  !! the provider was left stopped: {e}");
    }
    if let Err(payload) = outcome {
        if !left.is_empty() {
            eprintln!("  !! LEFT IN THE ACCOUNT: {}", left.join(", "));
        }
        std::panic::resume_unwind(payload);
    }
    restarted.expect("restarting the provider");
    assert!(
        left.is_empty(),
        "the run passed but left in the account: {}",
        left.join(", ")
    );
}

async fn create_vm(fx: &Fixture, name: &str) {
    fx.make_user_data(name, name).await;
    let vm: VirtualMachine = serde_json::from_value(json!({
        "apiVersion": "banlieue.io/v1alpha1",
        "kind": "VirtualMachine",
        "metadata": { "name": name },
        "spec": {
            "classRef": { "name": fx.class },
            "imageRef": { "name": fx.image },
            "placement": fx.placement(),
            "userData": { "configMapRef": { "name": name } },
            "desiredPowerState": "PoweredOn",
            "migrationPolicy": "never"
        }
    }))
    .expect("VirtualMachine JSON");
    fx.api::<VirtualMachine>()
        .create(&PostParams::default(), &vm)
        .await
        .unwrap_or_else(|e| panic!("creating VirtualMachine {name}: {e}"));
}

/// The `EC2Machine` the controller makes for `name`, once it exists; its UID
/// is added to `run`.
async fn machine_for(fx: &Fixture, name: &str, run: &mut Run) -> (EC2Machine, String) {
    let machine = wait_for(
        FAST_POLL,
        &format!("{name}: the EC2Machine"),
        CREATE_TIMEOUT,
        || async { fx.machine_of(name).await },
    )
    .await;
    let uid = machine.uid().expect("the EC2Machine's UID");
    run.owners.push(uid.clone());
    (machine, uid)
}

/// An API for the namespace `machine` is in.
fn machines_beside(fx: &Fixture, machine: &EC2Machine) -> Api<EC2Machine> {
    Api::namespaced(
        fx.client.clone(),
        &machine.namespace().unwrap_or_else(|| fx.namespace.clone()),
    )
}

/// Wait until `name`'s machine records an instance and both it and the
/// `VirtualMachine` are `GuestReady`; the instance ID.
async fn guest_ready(fx: &Fixture, name: &str) -> String {
    let vms = fx.api::<VirtualMachine>();
    wait_for(
        POLL,
        &format!("{name}: a recorded instance and GuestReady"),
        READY_TIMEOUT,
        || async {
            let st = fx.machine_of(name).await?.status?;
            if !condition_true(&st.conditions, condition_types::GUEST_READY) {
                return None;
            }
            let v = vms.get(name).await.ok()?.status?;
            if !condition_true(&v.conditions, condition_types::GUEST_READY) {
                return None;
            }
            st.instance_id
        },
    )
    .await
}

/// Delete `name` and wait until it, its `EC2Machine`, its instance and its
/// volumes are gone, and its owner never had but one instance.
async fn delete_and_wait(fx: &Fixture, name: &str, machine: &EC2Machine, uid: &str) {
    let vms = fx.api::<VirtualMachine>();
    let machines = machines_beside(fx, machine);
    let machine_name = machine.name_any();
    vms.delete(name, &DeleteParams::default())
        .await
        .unwrap_or_else(|e| panic!("deleting VirtualMachine {name}: {e}"));
    wait_for(
        POLL,
        "the VirtualMachine and its EC2Machine to be gone",
        DELETE_TIMEOUT,
        || async {
            let vm_gone = vms.get_opt(name).await.ok()?.is_none();
            let m_gone = machines.get_opt(&machine_name).await.ok()?.is_none();
            (vm_gone && m_gone).then_some(())
        },
    )
    .await;
    wait_for(
        POLL,
        "the instance terminated and its volumes gone",
        DELETE_TIMEOUT,
        || async { fx.observer.leaks(uid).await.ok()?.is_empty().then_some(()) },
    )
    .await;
    let ever = fx.observer.instances(uid).await.expect("observer");
    assert_eq!(
        ever.len(),
        1,
        "an instance appeared during the delete: {ever:?}"
    );
    eprintln!("  ok deleted; nothing left in the account");
}

/// One line of the provider's log, with the time the kubelet took it.
struct LogLine {
    at: jiff::Timestamp,
    text: String,
}

/// The log of the provider's pods now: after a restart, all of it is the
/// restarted provider's, since STOP leaves no pod.
async fn provider_log(fx: &Fixture) -> Result<Vec<LogLine>, String> {
    let pods: Api<Pod> = Api::namespaced(fx.client.clone(), &fx.provider_namespace);
    let selector = format!("{PROVIDER_POD_SELECTOR}={}", fx.provider_name);
    let listed = pods
        .list(&ListParams::default().labels(&selector))
        .await
        .map_err(|e| format!("listing pods {selector}: {e}"))?;
    if listed.items.is_empty() {
        return Err(format!(
            "no pod {selector} in {}: the provider must run as the operator's workload",
            fx.provider_namespace
        ));
    }
    let params = LogParams {
        timestamps: true,
        ..LogParams::default()
    };
    let mut lines = Vec::new();
    for pod in listed.items {
        let name = pod.name_any();
        let text = pods
            .logs(&name, &params)
            .await
            .map_err(|e| format!("reading the log of {name}: {e}"))?;
        lines.extend(text.lines().filter_map(|line| {
            let (at, text) = line.split_once(' ')?;
            Some(LogLine {
                at: at.parse().ok()?,
                text: text.to_string(),
            })
        }));
    }
    Ok(lines)
}

/// Wait for a line of the provider's log that contains every one of
/// `parts`; when it was written.
async fn logged(fx: &Fixture, parts: &[&str]) -> jiff::Timestamp {
    let what = format!("the provider to log {:?}", parts[0]);
    wait_for(POLL, &what, LOG_TIMEOUT, || async {
        match provider_log(fx).await {
            Ok(lines) => lines
                .into_iter()
                .find(|l| parts.iter().all(|p| l.text.contains(p)))
                .map(|l| l.at),
            Err(e) => {
                eprintln!("  .. {e}");
                None
            }
        }
    })
    .await
}

// ---------------------------------------------------------------------------
// A restart mid-create
// ---------------------------------------------------------------------------

/// What the test does with `status.instanceId` while the provider is down.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Record {
    /// Leaves the status as the stopped provider left it.
    AsLeft,
    /// Removes it, as if the provider had died before writing it.
    Removed,
}

#[tokio::test]
#[ignore = "needs a cluster running banlieue, an AWS account and a way to stop the provider: see the module docs"]
async fn a_provider_killed_mid_create_duplicates_nothing_and_leaves_nothing() {
    restart_test(Record::AsLeft).await;
}

#[tokio::test]
#[ignore = "needs a cluster running banlieue, an AWS account and a way to stop the provider: see the module docs"]
async fn a_restarted_provider_adopts_an_unrecorded_instance_by_its_tag() {
    restart_test(Record::Removed).await;
}

async fn restart_test(record: Record) {
    let name = run_prefix(RUN_LABEL);
    let mut run = Run::new(&[&name]);
    let fx = load().await;
    let outcome = guarded(restart_mid_create(&fx, &name, record, &mut run)).await;
    finish(&fx, &run, outcome).await;
}

async fn restart_mid_create(fx: &Fixture, name: &str, record: Record, run: &mut Run) {
    create_vm(fx, name).await;
    let (machine, uid) = machine_for(fx, name, run).await;

    // --- stop the provider as soon as the instance exists --------------------
    let first = wait_for(
        FAST_POLL,
        "the first instance tagged with the owner",
        INSTANCE_TIMEOUT,
        || async { fx.observer.instances(&uid).await.ok()?.into_iter().next() },
    )
    .await;
    run.switch.stop();

    // --- with the provider down ----------------------------------------------
    let at_stop = fx
        .machine_of(name)
        .await
        .and_then(|m| m.status)
        .unwrap_or_default();
    assert!(
        !condition_true(&at_stop.conditions, condition_types::GUEST_READY),
        "the guest was already GuestReady when the provider stopped: the stop came \
         too late to test a create; rerun"
    );
    let window = match &at_stop.instance_id {
        Some(id) if *id == first.instance_id => "after status.instanceId was recorded",
        Some(_) => "with status.instanceId naming ANOTHER instance",
        None => "before status.instanceId was recorded",
    };
    eprintln!(
        "  provider stopped {window} ({})",
        short(&first.instance_id)
    );
    let held = fx.observer.instances(&uid).await.expect("observer");
    assert_eq!(held.len(), 1, "two instances before the restart: {held:?}");
    if record == Record::Removed {
        remove_record(fx, name, &machine).await;
    }

    // --- restart, and the provider finishes the create -----------------------
    run.switch.start();
    let instance_id = guest_ready(fx, name).await;
    let ever = fx.observer.instances(&uid).await.expect("observer");
    assert_eq!(
        ever.len(),
        1,
        "the restart duplicated the instance: {ever:?}"
    );
    assert_eq!(
        ever[0].instance_id, instance_id,
        "status.instanceId is not the one instance the owner has"
    );
    assert_eq!(
        instance_id, first.instance_id,
        "the instance changed across the restart"
    );
    if record == Record::Removed {
        logged(fx, &[LOG_ADOPTING, &instance_id]).await;
        let enclave = machine.spec.enclave_enabled;
        let observed = fx
            .machine_of(name)
            .await
            .and_then(|m| m.status)
            .is_some_and(|s| s.enclave_enabled);
        assert_eq!(
            observed, enclave,
            "the adopted instance's Nitro Enclaves option is not the spec's"
        );
        eprintln!("  ok adopted by its tag (Nitro Enclaves: {enclave})");
    }
    eprintln!("  ok one instance across the restart");

    delete_and_wait(fx, name, &machine, &uid).await;
}

/// With the provider down: make sure `name`'s machine records no instance,
/// the state a crash between `RunInstances` and the status write leaves.
async fn remove_record(fx: &Fixture, name: &str, machine: &EC2Machine) {
    machines_beside(fx, machine)
        .patch_status(
            &machine.name_any(),
            &PatchParams::default(),
            &Patch::Merge(json!({ "status": { "instanceId": null, "instanceState": null } })),
        )
        .await
        .unwrap_or_else(|e| panic!("removing status.instanceId: {e}"));
    let status = fx
        .machine_of(name)
        .await
        .expect("the EC2Machine")
        .status
        .unwrap_or_default();
    assert_eq!(
        status.instance_id, None,
        "status.instanceId is still set: the restart would prove nothing"
    );
    eprintln!("  ok no machine records the instance");
}

// ---------------------------------------------------------------------------
// The orphan sweep
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "needs a cluster running banlieue, an AWS account and a way to stop the provider: see the module docs"]
async fn the_orphan_sweep_ends_only_the_instance_no_machine_records() {
    let prefix = run_prefix(RUN_LABEL);
    let (kept, lost) = (format!("{prefix}-kept"), format!("{prefix}-lost"));
    let mut run = Run::new(&[&kept, &lost]);
    let fx = load().await;
    let outcome = guarded(sweep(&fx, &kept, &lost, &mut run)).await;
    finish(&fx, &run, outcome).await;
}

/// The one instance `uid` owns, once it runs and its machine records it.
async fn recorded_running(fx: &Fixture, name: &str, uid: &str) -> Instance {
    wait_for(
        POLL,
        &format!("{name}: its instance running and recorded"),
        INSTANCE_TIMEOUT,
        || async {
            let recorded = fx.machine_of(name).await?.status?.instance_id?;
            fx.observer
                .instances(uid)
                .await
                .ok()?
                .into_iter()
                .find(|i| i.instance_id == recorded && i.state == InstanceState::Running)
        },
    )
    .await
}

/// The states of `uid`'s instances: one, or an error naming what was seen.
async fn only_state(fx: &Fixture, uid: &str) -> Result<InstanceState, String> {
    let mut all = fx.observer.instances(uid).await?;
    match (all.pop(), all.is_empty()) {
        (Some(one), true) => Ok(one.state),
        (last, _) => Err(format!("expected one instance of {uid}: {last:?}, {all:?}")),
    }
}

async fn sweep(fx: &Fixture, kept: &str, lost: &str, run: &mut Run) {
    // The one that stays is launched first: whenever the orphan is past its
    // grace, so is it, and only its record keeps it.
    create_vm(fx, kept).await;
    let (kept_machine, kept_uid) = machine_for(fx, kept, run).await;
    let kept_instance = recorded_running(fx, kept, &kept_uid).await;
    create_vm(fx, lost).await;
    let (lost_machine, lost_uid) = machine_for(fx, lost, run).await;
    let orphan = recorded_running(fx, lost, &lost_uid).await;
    guest_ready(fx, kept).await;
    let launched = orphan.launch_time.expect("the orphan's launch time");
    let kept_launched = kept_instance.launch_time.expect("the launch time");
    assert!(
        kept_launched <= launched,
        "the instance that stays is younger than the orphan: its grace would protect it"
    );
    run.switch.stop();

    lose_machine(fx, lost, &lost_machine, run).await;
    assert_eq!(
        only_state(fx, &lost_uid).await,
        Ok(InstanceState::Running),
        "the instance ended with its machine: it was never an orphan"
    );

    // --- a pass inside the grace leaves it ------------------------------------
    run.switch.start();
    let first_pass = logged(fx, &[LOG_SWEEP_FINISHED]).await;
    let age = first_pass.duration_since(launched);
    assert!(
        age.unsigned_abs() < SWEEP_GRACE,
        "the first pass ran at age {}s, past the grace: nothing tested it; rerun",
        age.as_secs()
    );
    assert_eq!(
        only_state(fx, &lost_uid).await,
        Ok(InstanceState::Running),
        "a pass at age {}s, inside the grace, did not leave the orphan running",
        age.as_secs()
    );
    eprintln!("  ok a pass at age {}s left the orphan", age.as_secs());

    // --- a pass after it ends it, and only it ---------------------------------
    let start = Instant::now();
    eprintln!("  ... the sweep to end the orphan");
    loop {
        match only_state(fx, &kept_uid).await {
            Ok(state) => assert!(
                !state.is_gone(),
                "the instance a machine records was terminated"
            ),
            Err(e) => eprintln!("  .. {e}"),
        }
        match only_state(fx, &lost_uid).await {
            Ok(state) if state.is_gone() => break,
            Ok(_) => {}
            Err(e) => eprintln!("  .. {e}"),
        }
        assert!(
            start.elapsed() < SWEEP_TIMEOUT,
            "the sweep did not end the orphan in {}s",
            SWEEP_TIMEOUT.as_secs()
        );
        tokio::time::sleep(POLL).await;
    }
    let swept = logged(fx, &[LOG_SWEPT, &orphan.instance_id]).await;
    let age = swept.duration_since(launched);
    assert!(
        age.unsigned_abs() >= SWEEP_GRACE,
        "swept before the grace period: age {}s",
        age.as_secs()
    );
    eprintln!("  ok the sweep ended the orphan at age {}s", age.as_secs());
    wait_for(
        POLL,
        "the orphan terminated and its volume gone",
        DELETE_TIMEOUT,
        || async {
            let left = fx.observer.leaks(&lost_uid).await.ok()?;
            left.is_empty().then_some(())
        },
    )
    .await;
    run.orphaned = false;

    assert_eq!(
        guest_ready(fx, kept).await,
        kept_instance.instance_id,
        "the kept machine's instance changed"
    );
    assert_eq!(
        only_state(fx, &kept_uid).await,
        Ok(InstanceState::Running),
        "the recorded instance, older than the orphan, does not run"
    );
    eprintln!("  ok the recorded instance still runs");
    delete_and_wait(fx, kept, &kept_machine, &kept_uid).await;
}

/// With the provider down: delete `name` and take its `EC2Machine` away
/// without its finalizer having run, so nothing records its instance.
async fn lose_machine(fx: &Fixture, name: &str, machine: &EC2Machine, run: &mut Run) {
    let machines = machines_beside(fx, machine);
    let machine_name = machine.name_any();
    fx.api::<VirtualMachine>()
        .delete(name, &DeleteParams::default())
        .await
        .unwrap_or_else(|e| panic!("deleting VirtualMachine {name}: {e}"));
    let held = wait_for(
        POLL,
        "the EC2Machine to be deleting",
        DELETE_TIMEOUT,
        || async {
            let m = machines.get(&machine_name).await.ok()?;
            m.metadata.deletion_timestamp.is_some().then_some(m)
        },
    )
    .await;
    let rest: Vec<&String> = held
        .finalizers()
        .iter()
        .filter(|f| *f != MACHINE_FINALIZER)
        .collect();
    run.orphaned = true;
    eprintln!("  from here only the sweep of a running provider ends the instance");
    machines
        .patch(
            &machine_name,
            &PatchParams::default(),
            &Patch::Merge(json!({ "metadata": { "finalizers": rest } })),
        )
        .await
        .unwrap_or_else(|e| panic!("removing the finalizer of {machine_name}: {e}"));
    wait_for(
        POLL,
        "the EC2Machine to be gone",
        DELETE_TIMEOUT,
        || async {
            machines
                .get_opt(&machine_name)
                .await
                .ok()?
                .is_none()
                .then_some(())
        },
    )
    .await;
}
