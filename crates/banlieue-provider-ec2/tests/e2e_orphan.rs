// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Roadmap 24's orphan check (definition of done): kill the provider in the
//! middle of a create, restart it, and nothing is duplicated or left behind
//! (ADR-0174 Decision 2: the `ClientToken` from the UID and zone, adoption by
//! the `banlieue-owner-uid` tag).
//!
//! The procedure:
//!
//! 1. Create a `VirtualMachine` and wait for its `EC2Machine`.
//! 2. The moment the account shows an instance tagged with the
//!    `EC2Machine`'s UID, stop the provider (`BANLIEUE_E2E_PROVIDER_STOP`).
//!    The instance exists; the provider may or may not have recorded
//!    `status.instanceId` yet, and the run says which window it hit.
//! 3. With the provider down, the account holds exactly one instance for
//!    the owner. A run where the guest was already `GuestReady` at the stop
//!    fails: it stopped too late to prove anything about a create.
//! 4. Start the provider (`BANLIEUE_E2E_PROVIDER_START`) and wait for
//!    `GuestReady`, which only a provider that came back can now set.
//! 5. Over the owner's whole life the account saw **one** instance, and it
//!    is `status.instanceId`. Delete the `VirtualMachine`: the instance is
//!    terminated and no volume is left.
//!
//! The two commands are shell lines the suite runs with `sh -c`. Each must
//! return only when its work is done: STOP once no provider process for this
//! `Provider` is running, START once one is serving again. A command that
//! fails, fails the test; START always runs after a STOP, even when the test
//! fails between them. `scripts/ec2-e2e-provider.sh` implements both for
//! the operator's workload (pause the `Provider` so the operator leaves the
//! Deployment alone, scale it to zero and kill the pod; then the reverse),
//! and `make ec2-orphan-e2e` uses it unless the variables are set.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=ec2-cc \
//! BANLIEUE_E2E_IMAGE=kairos-ec2 \
//! BANLIEUE_E2E_CLASS=ec2-small \
//! BANLIEUE_E2E_PROVIDER_STOP='scripts/ec2-e2e-provider.sh stop' \
//! BANLIEUE_E2E_PROVIDER_START='scripts/ec2-e2e-provider.sh start' \
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=... \
//!   cargo test -p banlieue-provider-ec2 --test e2e_orphan -- --ignored --nocapture
//! ```
//!
//! The observer's credentials and the optional settings are as in
//! `e2e_machine.rs`. Or `make ec2-orphan-e2e`.

mod common;

use std::process::Command;
use std::time::Duration;

use banlieue_api::banlieue::VirtualMachine;
use banlieue_api::common::condition_types;
use banlieue_api::infrastructure::EC2Machine;
use common::{
    ENV_CLASS, Fixture, condition_true, required, run_prefix, short, wait_for, wait_for_opt,
};
use futures::FutureExt as _;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::ResourceExt;
use kube::api::{Api, DeleteParams, PostParams};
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

/// Where the run is: what cleanup has to undo.
#[derive(Default)]
struct Progress {
    owner: Option<String>,
    stopped: bool,
}

#[tokio::test]
#[ignore = "needs a cluster running banlieue, an AWS account and a way to stop the provider: see the module docs"]
async fn a_provider_killed_mid_create_duplicates_nothing_and_leaves_nothing() {
    let stop = required(ENV_STOP);
    let start = required(ENV_START);
    let fx = Fixture::load(ENV_CLASS, 0).await;
    fx.refuse_leftovers(SUITE, RUN_LABEL).await;
    let name = run_prefix(RUN_LABEL);
    let mut progress = Progress::default();

    let outcome = std::panic::AssertUnwindSafe(run(&fx, &name, &stop, &start, &mut progress))
        .catch_unwind()
        .await;

    // A provider this run stopped is always started again.
    let restarted = if progress.stopped {
        run_command(ENV_START, &start)
    } else {
        Ok(())
    };
    let _ = fx
        .api::<VirtualMachine>()
        .delete(&name, &DeleteParams::default())
        .await;
    let _ = fx
        .api::<ConfigMap>()
        .delete(&name, &DeleteParams::default())
        .await;
    let mut left = Vec::new();
    if let Some(uid) = &progress.owner {
        let clean = wait_for_opt(
            POLL,
            "nothing of this run left in the account",
            DELETE_TIMEOUT,
            || async { fx.observer.leaks(uid).await.ok()?.is_empty().then_some(()) },
        )
        .await;
        if clean.is_none() {
            left = fx.observer.leaks(uid).await.unwrap_or_else(|e| vec![e]);
        }
    }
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

async fn run(fx: &Fixture, name: &str, stop: &str, start: &str, progress: &mut Progress) {
    let vms = fx.api::<VirtualMachine>();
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
    vms.create(&PostParams::default(), &vm)
        .await
        .unwrap_or_else(|e| panic!("creating VirtualMachine {name}: {e}"));

    // --- 1. the EC2Machine ---------------------------------------------------
    let machine = wait_for(FAST_POLL, "the EC2Machine", CREATE_TIMEOUT, || async {
        fx.machine_of(name).await
    })
    .await;
    let uid = machine.uid().expect("the EC2Machine's UID");
    let machines: Api<EC2Machine> = Api::namespaced(
        fx.client.clone(),
        &machine.namespace().unwrap_or_else(|| fx.namespace.clone()),
    );
    let machine_name = machine.name_any();
    progress.owner = Some(uid.clone());

    // --- 2. stop the provider as soon as the instance exists -----------------
    let first = wait_for(
        FAST_POLL,
        "the first instance tagged with the owner",
        INSTANCE_TIMEOUT,
        || async { fx.observer.instances(&uid).await.ok()?.into_iter().next() },
    )
    .await;
    progress.stopped = true;
    run_command(ENV_STOP, stop).unwrap_or_else(|e| panic!("{e}"));

    // --- 3. with the provider down ---------------------------------------------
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

    // --- 4. restart, and the provider finishes the create -------------------
    run_command(ENV_START, start).unwrap_or_else(|e| panic!("{e}"));
    progress.stopped = false;
    let instance_id = wait_for(
        POLL,
        "GuestReady from the restarted provider",
        READY_TIMEOUT,
        || async {
            let m = fx.machine_of(name).await?;
            let st = m.status?;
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
    .await;

    // --- 5. exactly one, then none ---------------------------------------------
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
    eprintln!("  ok one instance across the restart");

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
        || async { fx.observer.leaks(&uid).await.ok()?.is_empty().then_some(()) },
    )
    .await;
    let ever = fx.observer.instances(&uid).await.expect("observer");
    assert_eq!(
        ever.len(),
        1,
        "an instance appeared during the delete: {ever:?}"
    );
    eprintln!("  ok deleted; nothing left in the account");
}
