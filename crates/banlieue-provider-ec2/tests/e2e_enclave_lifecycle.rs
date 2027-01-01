// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Roadmap 27 phase F: an enclave machine after its first boot, and one that
//! only carves, end to end against a real cluster and a real AWS account in
//! a Canadian region (ADR-0187, ADR-0197): `make ec2-enclave-lifecycle-e2e`.
//!
//! - `the_enclave_runs_again_after_a_power_cycle`: a machine with a measured
//!   EIF is `GuestReady` with its enclave running on boot A.
//!   `desiredPowerState: PoweredOff` stops the instance, and
//!   `EnclaveRunning` goes away on the `EC2Machine` and the `VirtualMachine`
//!   (absent, not `False`: a stopped parent runs no enclave, and a pool must
//!   not reap a member for being off). `PoweredOn` starts the same instance:
//!   IMDS is off on that boot, so the guest takes the enclave request from
//!   its saved copy, carves again and starts the EIF again. The proof is a
//!   running line naming a **new boot ID**, then `EnclaveRunning=True` whose
//!   message names that boot, within a steady pass and the console's refresh
//!   of the line. Shutting down wrote no stopped line.
//! - `a_class_with_an_enclave_and_an_image_without_an_eif_only_carves`: the
//!   same class on `BANLIEUE_E2E_IMAGE`, which declares no `enclaveImage`.
//!   The machine reaches `GuestReady`; the parent's **kernel** shows the
//!   class's CPUs in the driver's pool and its memory in hugepages (the
//!   suite's own user data prints both, `common::enclave::carve_user_data`);
//!   and no enclave is reported, started or refused: `EnclaveRunning` is
//!   absent and the console has no enclave line.
//!
//! **What proves nothing here.** `GuestReady` is sticky, so it stays `True`
//! over the power cycle whether or not the enclave came back; and the
//! provider believes the latest console line for the instance, so if EC2
//! still returns the last boot's console just after the start,
//! `EnclaveRunning=True` can name the **old** boot until the next steady
//! pass. The case never takes either for the answer, and its RESULT line
//! says whether an old-boot report was seen.
//!
//! There is no reboot case: `VirtualMachine.spec.desiredPowerState` has no
//! reboot, so one would test the guest's own `reboot`, not banlieue.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=ec2-cc \
//! BANLIEUE_E2E_IMAGE=kairos-ec2 \
//! BANLIEUE_E2E_ENCLAVE_IMAGE=kairos-ec2-enclave \
//! BANLIEUE_E2E_ENCLAVE_CLASS=ec2-enclave-small \
//! BANLIEUE_E2E_ZONES=ca-central-1a \
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=... \
//!   cargo test -p banlieue-provider-ec2 --test e2e_enclave_lifecycle -- \
//!     --ignored --nocapture --test-threads=1
//! ```
//!
//! `BANLIEUE_E2E_ENCLAVE_IMAGE` is any `VMImage` whose EIF keeps running
//! (**not** the one that exits); `BANLIEUE_E2E_IMAGE` is a Kairos image of
//! the same architecture without one. The carve-only case does not use
//! `BANLIEUE_E2E_USER_DATA`. Everything else is as in
//! `e2e_enclave_stopped.rs`. About 20 minutes for both cases.

mod common;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use banlieue_api::banlieue::{VMClass, VMImage, VirtualMachine};
use banlieue_api::common::{PowerState, condition_types};
use banlieue_aws::types::InstanceState;
use banlieue_provider_ec2::enclave_console::{EnclaveReport, latest_enclave_report};
use common::enclave::{
    CONSOLE_POLL, CONSOLE_TIMEOUT, POLL, Ready, carve_report, carve_user_data, check_instance_runs,
    condition, create_machine, delete_machine, detection_limit, enclave_refusals, finish,
    wait_ready,
};
use common::{
    ENV_ENCLAVE_CLASS, ENV_ENCLAVE_IMAGE, ENV_IMAGE, Fixture, condition_true, enclave_reports,
    require_canadian_region, run_prefix, short, wait_for, wait_for_opt,
};
use futures::FutureExt as _;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::api::{Api, Patch, PatchParams};
use serde_json::json;

/// A guest may take minutes to shut down (250 s seen on EC2).
const POWER_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How much of the console a timed-out wait prints.
const CONSOLE_TAIL_LINES: usize = 200;
/// From the instance running again to the enclave's line of that boot.
const SECOND_BOOT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const KIB_PER_MIB: u64 = 1024;
/// This suite's name, in the cost guard's failure.
const SUITE: &str = "e2e_enclave_lifecycle";
/// This suite's run label: every object is named `e2e-ec2-enclave-life-...`.
const RUN_LABEL: &str = "enclave-life";

#[tokio::test]
#[ignore = "needs a cluster running banlieue, an AWS account in ca-central-1 and an enclave image: see the module docs"]
async fn the_enclave_runs_again_after_a_power_cycle() {
    let fx = fixture(ENV_ENCLAVE_IMAGE).await;
    let name = run_prefix(RUN_LABEL);
    let mut owners = BTreeSet::new();
    let outcome = std::panic::AssertUnwindSafe(power_case(&fx, &name, &mut owners))
        .catch_unwind()
        .await;
    finish(&fx, RUN_LABEL, &name, &mut owners, outcome).await;
}

#[tokio::test]
#[ignore = "needs a cluster running banlieue and an AWS account in ca-central-1: see the module docs"]
async fn a_class_with_an_enclave_and_an_image_without_an_eif_only_carves() {
    let fx = fixture(ENV_IMAGE).await;
    let name = run_prefix(RUN_LABEL);
    let mut owners = BTreeSet::new();
    let outcome = std::panic::AssertUnwindSafe(carve_case(&fx, &name, &mut owners))
        .catch_unwind()
        .await;
    finish(&fx, RUN_LABEL, &name, &mut owners, outcome).await;
}

/// The checked fixture, with nothing of an earlier run left.
async fn fixture(image_var: &str) -> Fixture {
    let fx = Fixture::load_with(image_var, ENV_ENCLAVE_CLASS, 1).await;
    require_canadian_region(&fx.region());
    fx.refuse_leftovers(SUITE, RUN_LABEL).await;
    fx
}

// ---------------------------------------------------------------------------
// Power off, then on
// ---------------------------------------------------------------------------

async fn set_power(fx: &Fixture, name: &str, state: &str) {
    fx.api::<VirtualMachine>()
        .patch(
            name,
            &PatchParams::default(),
            &Patch::Merge(json!({ "spec": { "desiredPowerState": state } })),
        )
        .await
        .unwrap_or_else(|e| panic!("setting desiredPowerState {state}: {e}"));
}

/// The conditions of the `EC2Machine` and of the `VirtualMachine`.
async fn conditions(fx: &Fixture, name: &str) -> Option<[Vec<Condition>; 2]> {
    let machine = fx.machine_of(name).await?.status?.conditions;
    let vm = fx.api::<VirtualMachine>().get(name).await.ok()?;
    Some([machine, vm.status?.conditions])
}

/// Whether both show `EnclaveRunning=True` with `boot` in the message.
fn runs_on_boot(both: &[Vec<Condition>; 2], boot: &str) -> bool {
    both.iter().all(|c| {
        condition_true(c, condition_types::ENCLAVE_RUNNING)
            && condition(c, condition_types::ENCLAVE_RUNNING)
                .is_some_and(|c| c.message.contains(boot))
    })
}

/// Wait for a running line, and return its boot ID; `not` is a boot that
/// does not count. A refusal on the console fails at once with its reason.
async fn running_boot(
    fx: &Fixture,
    m: &Ready,
    not: Option<&str>,
    what: &str,
    timeout: Duration,
) -> String {
    let found = wait_for_opt(CONSOLE_POLL, what, timeout, || async {
        let console = fx.observer.console(&m.instance_id).await.ok()?;
        let refused = enclave_refusals(&console);
        assert!(refused.is_empty(), "the guest refused: {refused:?}");
        match latest_enclave_report(&console, &m.instance_id)? {
            EnclaveReport::Running { boot } => boot.filter(|b| Some(b.as_str()) != not),
            EnclaveReport::Stopped { boot, reason } => {
                panic!("the enclave stopped on boot {boot:?}: {reason}")
            }
        }
    })
    .await;
    if let Some(boot) = found {
        return boot;
    }
    // The machine is deleted next, and its console with it.
    let console = fx
        .observer
        .console(&m.instance_id)
        .await
        .unwrap_or_else(|e| format!("unreadable: {e}"));
    let lines: Vec<&str> = console.lines().collect();
    let tail = lines[lines.len().saturating_sub(CONSOLE_TAIL_LINES)..].join("\n");
    panic!(
        "timed out after {}s waiting for: {what}; the console is {} lines, ending:\n{tail}",
        timeout.as_secs(),
        lines.len()
    );
}

async fn power_case(fx: &Fixture, name: &str, owners: &mut BTreeSet<String>) {
    fx.make_user_data(name, name).await;
    create_machine(fx, name).await;
    let m = wait_ready(fx, name, true, owners).await;
    let first = running_boot(
        fx,
        &m,
        None,
        "the console to say the enclave runs",
        CONSOLE_TIMEOUT,
    )
    .await;
    let before = conditions(fx, name).await.expect("conditions");
    assert!(
        runs_on_boot(&before, &first),
        "EnclaveRunning does not name boot {first}: {before:?}"
    );
    eprintln!("  instance {} boot {first}", short(&m.instance_id));

    // --- off: no enclave is claimed for a stopped parent ------------------------
    set_power(fx, name, "PoweredOff").await;
    wait_for(
        POLL,
        "the instance stopped, and no EnclaveRunning on the EC2Machine or the VirtualMachine",
        POWER_TIMEOUT,
        || async {
            let machine = fx.machine_of(name).await?.status?;
            let live = fx.observer.live_instances(&m.owner).await.ok()?;
            let both = conditions(fx, name).await?;
            (machine.observed_power_state == Some(PowerState::PoweredOff)
                && !live.is_empty()
                && live.iter().all(|i| i.state == InstanceState::Stopped)
                && both
                    .iter()
                    .all(|c| condition(c, condition_types::ENCLAVE_RUNNING).is_none()))
            .then_some(())
        },
    )
    .await;

    // --- on: the same instance, a new boot, its own enclave -----------------------
    set_power(fx, name, "PoweredOn").await;
    wait_for(
        POLL,
        "the same instance running again",
        POWER_TIMEOUT,
        || async {
            let live = fx.observer.live_instances(&m.owner).await.ok()?;
            live.iter()
                .any(|i| i.instance_id == m.instance_id && i.state == InstanceState::Running)
                .then_some(())
        },
    )
    .await;
    let started = Instant::now();
    // Followed together: an old-boot report lasts only until the next pass.
    let (second, old_boot_seen) = {
        let old_boot_seen = std::cell::Cell::new(false);
        let console = running_boot(
            fx,
            &m,
            Some(&first),
            "a running line from a new boot",
            SECOND_BOOT_TIMEOUT,
        );
        let watch = async {
            loop {
                if let Some(both) = conditions(fx, name).await
                    && both.iter().any(|c| {
                        condition(c, condition_types::ENCLAVE_RUNNING)
                            .is_some_and(|c| c.message.contains(&first))
                    })
                    && !old_boot_seen.replace(true)
                {
                    eprintln!(
                        "  !! EnclaveRunning names the old boot {first}, {}s after the start",
                        started.elapsed().as_secs()
                    );
                }
                tokio::time::sleep(POLL).await;
            }
        };
        tokio::pin!(console, watch);
        let second = tokio::select! {
            boot = &mut console => boot,
            () = &mut watch => unreachable!("the watch never ends"),
        };
        (second, old_boot_seen.get())
    };
    let line_after = started.elapsed();
    wait_for(
        POLL,
        "EnclaveRunning=True naming the new boot, within one steady pass and the console's refresh",
        detection_limit(),
        || async { runs_on_boot(&conditions(fx, name).await?, &second).then_some(()) },
    )
    .await;
    let condition_after = started.elapsed();
    for c in conditions(fx, name).await.expect("conditions") {
        for kind in [condition_types::READY, condition_types::GUEST_READY] {
            assert!(
                condition_true(&c, kind),
                "{kind} after the power cycle: {c:?}"
            );
        }
    }
    let console = fx.observer.console(&m.instance_id).await.expect("observer");
    let reports = enclave_reports(&console, &m.instance_id);
    assert!(
        !reports
            .iter()
            .any(|r| matches!(r, EnclaveReport::Stopped { .. })),
        "a shutdown must not be reported as a stopped enclave: {reports:?}"
    );
    check_instance_runs(fx, &m).await;
    eprintln!("  ok boot {second}: the enclave runs again");

    delete_machine(fx, &m).await;
    eprintln!(
        "\n  RESULT ec2 enclave power cycle: running line of the new boot {}s after the start, \
         EnclaveRunning {}s after; old boot reported meanwhile: {old_boot_seen}\n",
        line_after.as_secs(),
        condition_after.as_secs()
    );
}

// ---------------------------------------------------------------------------
// Carve only
// ---------------------------------------------------------------------------

async fn carve_case(fx: &Fixture, name: &str, owners: &mut BTreeSet<String>) {
    let image = Api::<VMImage>::all(fx.client.clone())
        .get(&fx.image)
        .await
        .unwrap_or_else(|e| panic!("VMImage {}: {e}", fx.image));
    assert!(
        image.spec.enclave_image.is_none(),
        "VMImage {} ({ENV_IMAGE}) declares an enclaveImage: this case needs one that does not",
        fx.image
    );
    let want = Api::<VMClass>::all(fx.client.clone())
        .get(&fx.class)
        .await
        .unwrap_or_else(|e| panic!("VMClass {}: {e}", fx.class))
        .spec
        .nitro_enclave
        .expect("checked by Fixture::load_with");
    fx.make_user_data_from(name, &carve_user_data(name)).await;
    create_machine(fx, name).await;
    let m = wait_ready(fx, name, false, owners).await;
    let request = fx
        .machine_of(name)
        .await
        .expect("the EC2Machine")
        .spec
        .nitro_enclave
        .expect("EC2Machine.spec.nitroEnclave on an enclave class");
    assert_eq!(
        (request.cpus, request.memory_mi_b, request.image_sha256),
        (want.cpus, want.memory_mi_b, None),
        "the enclave request of a class on an image without an EIF"
    );

    let (carve, console) = wait_for(
        CONSOLE_POLL,
        "the guest's report of what its kernel carved",
        CONSOLE_TIMEOUT,
        || async {
            let console = fx.observer.console(&m.instance_id).await.ok()?;
            Some((carve_report(&console, name)?, console))
        },
    )
    .await;
    assert_eq!(
        carve.cpus, want.cpus,
        "CPUs in the nitro_enclaves driver's pool"
    );
    assert!(
        carve.hugetlb_kib >= u64::from(want.memory_mi_b) * KIB_PER_MIB,
        "{} KiB in hugepages, the class asks for {} MiB",
        carve.hugetlb_kib,
        want.memory_mi_b
    );

    // The pass that read the ready line read the enclave lines too.
    assert_eq!(
        enclave_reports(&console, &m.instance_id),
        Vec::new(),
        "an enclave was reported on an image without an EIF"
    );
    assert_eq!(enclave_refusals(&console), Vec::<String>::new());
    for c in conditions(fx, name).await.expect("conditions") {
        assert!(
            condition(&c, condition_types::ENCLAVE_RUNNING).is_none(),
            "EnclaveRunning on a machine that only carves: {c:?}"
        );
    }
    check_instance_runs(fx, &m).await;
    delete_machine(fx, &m).await;
    eprintln!(
        "\n  RESULT ec2 enclave carve only: GuestReady, {} CPUs and {} MiB carved, no enclave\n",
        carve.cpus,
        carve.hugetlb_kib / KIB_PER_MIB
    );
}
