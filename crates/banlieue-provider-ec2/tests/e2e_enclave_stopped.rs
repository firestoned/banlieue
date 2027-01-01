// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Roadmap 27 phase F: a Nitro Enclave that stops, end to end against a real
//! cluster and a real AWS account in a Canadian region (ADR-0197 Decision 3,
//! ADR-0187 Decision 5, ADR-0046): `make ec2-enclave-stopped-e2e`.
//!
//! The EIF of `BANLIEUE_E2E_ENCLAVE_STOPPING_IMAGE` runs for a while and then
//! exits. Nothing else stops it: no suite logs into the guest.
//!
//! - `a_machine_whose_enclave_exits_reports_it_and_is_left_alone`: a single
//!   `VirtualMachine` reaches `GuestReady` with `EnclaveRunning=True`. Once
//!   its own console says `EnclaveStopped ... reason=EnclaveExited`,
//!   `EnclaveRunning` turns `False` with reason `EnclaveStopped` on the
//!   `EC2Machine` and the `VirtualMachine` within one steady provider pass
//!   (`STEADY_REQUEUE`) plus the console's refresh
//!   (`common::enclave::DETECTION_SLACK`). Then, for longer than another
//!   steady pass: `Ready` and `GuestReady` keep their status, reason and
//!   transition time; the condition stays `False`; the instance keeps
//!   running on the same boot; and the console shows the stopped line
//!   repeated with no running line after it, so neither the guest nor
//!   banlieue started the enclave again.
//! - `a_pool_reaps_an_unclaimed_member_whose_enclave_stopped_and_keeps_a_claimed_one`:
//!   a `GuestReady` pool of one warm member. The member is claimed while its
//!   enclave runs, and the pool refills. Both enclaves then exit. The
//!   **claimed** member stays: same object, same running instance, claim
//!   still `Bound`, with `EnclaveRunning=False` mirrored on the claim. The
//!   **unclaimed** one is deleted after its `VirtualMachine` said
//!   `EnclaveRunning=False`, its instance and volumes are gone, and a new
//!   member becomes `GuestReady` with its own enclave running. The claimed
//!   member is checked again once a whole pool pass has run since its enclave
//!   was reported stopped: until then, being kept would prove nothing.
//!
//! **What stale state cannot satisfy.** Each `False` is waited for only
//! after the same object said `True` for the same instance; the replacement
//! is a member name that did not exist before; the reaped member's reason is
//! read from its own condition, seen `False` while it still existed.
//!
//! **The test enclave image.** As for `e2e_enclave.rs`, banlieue ships none.
//! The `VMImage` must declare an EIF, measured, whose application:
//!
//! - lets the enclave boot normally (AWS's init sends the heartbeat);
//! - exits on its own **about 300 s** after it started, with no help from the
//!   parent. Much sooner and the pool case cannot claim the member while its
//!   enclave runs (it fails saying so); later than [`EXIT_TIMEOUT`] and both
//!   cases time out waiting for the stopped line. When the application
//!   exits, AWS's init reboots, which ends the enclave.
//!
//! No relay is needed: these cases read only banlieue's own console lines.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=ec2-cc \
//! BANLIEUE_E2E_ENCLAVE_STOPPING_IMAGE=kairos-ec2-enclave-stopping \
//! BANLIEUE_E2E_ENCLAVE_CLASS=ec2-enclave-small \
//! BANLIEUE_E2E_ZONES=ca-central-1a \
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=... \
//!   cargo test -p banlieue-provider-ec2 --test e2e_enclave_stopped -- \
//!     --ignored --nocapture --test-threads=1
//! ```
//!
//! One zone is enough; each named one must list the class in
//! `enclaveVmClasses`. The observer's credentials and the optional settings
//! (`BANLIEUE_E2E_USER_DATA`, `BANLIEUE_E2E_CLAIM_AS`,
//! `BANLIEUE_E2E_SUBJECT_ID`, `BANLIEUE_E2E_ISSUER`, the namespaces) are as
//! in `e2e_pool.rs`. The `Provider`'s region must be `ca-central-1` or
//! `ca-west-1`. Each case takes 15 to 30 minutes, nearly all of it waiting
//! for the enclave to exit and for steady passes. Everything a case creates
//! is named with a unique prefix and removed, also after a failure; a case
//! fails at the start if an earlier run left an instance or a volume.
//!
//! With an `arm64` image the suite runs unchanged, on a Graviton class.

mod common;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use banlieue_api::banlieue::{
    ClaimPhase, LABEL_CLAIM, VirtualMachine, VirtualMachineClaim, VirtualMachinePool,
    pool_condition_types,
};
use banlieue_api::common::{condition_reasons, condition_types};
use banlieue_provider_ec2::enclave_console::{EnclaveReport, latest_enclave_report};
use banlieue_provider_sdk::reconciler::REQUEUE_LONG_SECS;
use common::enclave::{
    CONSOLE_POLL, CONSOLE_TIMEOUT, CREATE_TIMEOUT, DETECTION_SLACK, POLL, Ready, Settled,
    TEARDOWN_TIMEOUT, check_instance_runs, claim_name, create_machine, delete_machine,
    detection_limit, enclave_false, finish, member_names, pool_name, settled, wait_ready,
};
use common::{
    ENV_ENCLAVE_CLASS, ENV_ENCLAVE_STOPPING_IMAGE, Fixture, condition_true, enclave_reports,
    enclave_restarted, require_canadian_region, run_prefix, short, wait_for,
};
use futures::FutureExt as _;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::ResourceExt;
use kube::api::{Api, PostParams};
use serde_json::json;

const BIND_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// The test EIF must have exited this long after its machine was ready.
const EXIT_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// The guest's word when the enclave itself exits.
const REASON_ENCLAVE_EXITED: &str = banlieue_guest_ec2::launch::STOP_EXITED;
/// The guest repeats the stopped line every minute: at least this many
/// after the hold show that it kept reporting, so the last read was not
/// stale.
const MIN_STOPPED_LINES: usize = 2;
/// One warm member is enough: the claimed one and its replacement are the
/// two members the case compares.
const WARM: u32 = 1;
/// The claimed member, a warm one, and room to replace it.
const MAX_REPLICAS: u32 = WARM + 2;
/// Long enough that expiry never races the test.
const CLAIM_TTL_SECS: u64 = 7200;
/// A member still provisioning after this long is replaced (ADR-0046).
const MEMBER_PROVISIONING_TIMEOUT_SECS: u64 = 900;
/// This suite's name, in the cost guard's failure.
const SUITE: &str = "e2e_enclave_stopped";
/// This suite's run label: every object is named `e2e-ec2-enclave-stopped-...`.
const RUN_LABEL: &str = "enclave-stopped";

#[tokio::test]
#[ignore = "needs a cluster running banlieue, an AWS account in ca-central-1 and a test enclave image that exits: see the module docs"]
async fn a_machine_whose_enclave_exits_reports_it_and_is_left_alone() {
    let fx = fixture().await;
    let name = run_prefix(RUN_LABEL);
    let mut owners = BTreeSet::new();
    let outcome = std::panic::AssertUnwindSafe(machine_case(&fx, &name, &mut owners))
        .catch_unwind()
        .await;
    finish(&fx, RUN_LABEL, &name, &mut owners, outcome).await;
}

#[tokio::test]
#[ignore = "needs a cluster running banlieue, an AWS account in ca-central-1 and a test enclave image that exits: see the module docs"]
async fn a_pool_reaps_an_unclaimed_member_whose_enclave_stopped_and_keeps_a_claimed_one() {
    let fx = fixture().await;
    let prefix = run_prefix(RUN_LABEL);
    let mut owners = BTreeSet::new();
    let outcome = std::panic::AssertUnwindSafe(pool_case(&fx, &prefix, &mut owners))
        .catch_unwind()
        .await;
    finish(&fx, RUN_LABEL, &prefix, &mut owners, outcome).await;
}

/// The checked fixture, with nothing of an earlier run left.
async fn fixture() -> Fixture {
    let fx = Fixture::load_with(ENV_ENCLAVE_STOPPING_IMAGE, ENV_ENCLAVE_CLASS, 1).await;
    require_canadian_region(&fx.region());
    fx.refuse_leftovers(SUITE, RUN_LABEL).await;
    fx
}

/// `c` is the report of an enclave that exited by itself.
fn check_stopped(c: &Condition, on: &str) {
    assert_eq!(
        c.reason,
        condition_reasons::ENCLAVE_STOPPED,
        "{on}: the reason of EnclaveRunning=False"
    );
    assert!(
        c.message.contains(REASON_ENCLAVE_EXITED),
        "{on}: the message does not carry the guest's reason {REASON_ENCLAVE_EXITED}: {}",
        c.message
    );
}

// ---------------------------------------------------------------------------
// One machine
// ---------------------------------------------------------------------------

async fn machine_case(fx: &Fixture, name: &str, owners: &mut BTreeSet<String>) {
    let vms = fx.api::<VirtualMachine>();
    fx.make_user_data(name, name).await;
    create_machine(fx, name).await;
    let m = wait_ready(fx, name, true, owners).await;

    // --- while it runs --------------------------------------------------------
    let boot = wait_for(
        CONSOLE_POLL,
        "the console to say the enclave runs",
        CONSOLE_TIMEOUT,
        || async {
            let console = fx.observer.console(&m.instance_id).await.ok()?;
            match latest_enclave_report(&console, &m.instance_id)? {
                EnclaveReport::Running { boot } => boot,
                EnclaveReport::Stopped { .. } => panic!(
                    "the enclave stopped before the suite saw it run: the test EIF must run for \
                     about 300 s (module docs)"
                ),
            }
        },
    )
    .await;
    let before = vms
        .get(name)
        .await
        .expect("the VirtualMachine")
        .status
        .expect("its status")
        .conditions;
    let ready = settled(&before, condition_types::READY).expect("Ready before the stop");
    let guest = settled(&before, condition_types::GUEST_READY).expect("GuestReady before the stop");
    assert_eq!(
        (ready.0.as_str(), guest.0.as_str()),
        ("True", "True"),
        "the machine was ready a moment ago"
    );
    eprintln!("  instance {} boot {boot}", short(&m.instance_id));

    // --- the enclave exits ------------------------------------------------------
    wait_for(
        CONSOLE_POLL,
        "the guest to say on the console that the enclave exited (is the image's EIF one that \
         exits?)",
        EXIT_TIMEOUT,
        || async {
            let console = fx.observer.console(&m.instance_id).await.ok()?;
            match latest_enclave_report(&console, &m.instance_id)? {
                EnclaveReport::Running { .. } => None,
                EnclaveReport::Stopped { boot: b, reason } => {
                    assert_eq!(reason, REASON_ENCLAVE_EXITED, "the guest's reason");
                    assert_eq!(b.as_deref(), Some(boot.as_str()), "stopped on another boot");
                    Some(())
                }
            }
        },
    )
    .await;
    // From here the line is on the console, so the next steady pass reads it.
    let on_console = Instant::now();
    let (on_machine, on_vm) = wait_for(
        POLL,
        "EnclaveRunning=False on the EC2Machine and the VirtualMachine, within one steady pass \
         and the console's refresh",
        detection_limit(),
        || async {
            let machine = fx.machine_of(name).await?.status?;
            let vm = vms.get(name).await.ok()?.status?;
            Some((
                enclave_false(&machine.conditions)?,
                enclave_false(&vm.conditions)?,
            ))
        },
    )
    .await;
    let reported_after = on_console.elapsed();
    check_stopped(&on_machine, "EC2Machine");
    check_stopped(&on_vm, "VirtualMachine");
    assert!(
        on_vm.message.contains(&boot),
        "the message does not name the boot: {}",
        on_vm.message
    );

    // --- and nothing acts on it ---------------------------------------------------
    hold_machine(fx, &m, &ready, &guest, &on_vm).await;
    let console = fx.observer.console(&m.instance_id).await.expect("observer");
    let reports = enclave_reports(&console, &m.instance_id);
    assert!(
        !enclave_restarted(&reports),
        "the enclave was started again after it stopped: {reports:?}"
    );
    let repeated = reports
        .iter()
        .filter(|r| matches!(r, EnclaveReport::Stopped { boot: Some(b), .. } if *b == boot))
        .count();
    assert!(
        repeated >= MIN_STOPPED_LINES,
        "{repeated} stopped line(s) for boot {boot} on the console after the hold; the guest \
         repeats it every minute: {reports:?}"
    );
    check_instance_runs(fx, &m).await;
    eprintln!("  ok left alone: same boot, instance running, enclave not restarted");

    delete_machine(fx, &m).await;
    eprintln!(
        "\n  RESULT ec2 enclave stopped, one machine: reported {}s after the console line \
         (limit {}s), Ready unchanged, not restarted\n",
        reported_after.as_secs(),
        detection_limit().as_secs()
    );
}

/// For longer than a steady provider pass, every read of the
/// `VirtualMachine` shows `Ready`, `GuestReady` and the stopped enclave as
/// they were when the stop was first reported.
async fn hold_machine(
    fx: &Fixture,
    m: &Ready,
    ready: &Settled,
    guest: &Settled,
    stopped: &Condition,
) {
    let vms = fx.api::<VirtualMachine>();
    let hold = detection_limit();
    eprintln!(
        "  ... holding {}s: Ready unchanged, enclave stays stopped",
        hold.as_secs()
    );
    let start = Instant::now();
    loop {
        // Decided before the read, so the last read is past the hold.
        let done = start.elapsed() >= hold;
        let vm = match vms.get(&m.vm).await {
            Ok(vm) => vm,
            // One failed read is not a change; it never ends the hold either.
            Err(e) => {
                eprintln!("  .. reading {}: {e}", m.vm);
                assert!(
                    start.elapsed() < hold + CREATE_TIMEOUT,
                    "the API server stopped answering during the hold: {e}"
                );
                tokio::time::sleep(POLL).await;
                continue;
            }
        };
        assert_eq!(
            vm.uid().as_deref(),
            Some(m.vm_uid.as_str()),
            "{} was replaced",
            m.vm
        );
        assert!(
            vm.metadata.deletion_timestamp.is_none(),
            "{} is being deleted",
            m.vm
        );
        let conditions = vm.status.expect("status").conditions;
        assert_eq!(
            settled(&conditions, condition_types::READY).as_ref(),
            Some(ready),
            "the stopped enclave changed Ready"
        );
        assert_eq!(
            settled(&conditions, condition_types::GUEST_READY).as_ref(),
            Some(guest),
            "the stopped enclave changed GuestReady"
        );
        let now = enclave_false(&conditions)
            .unwrap_or_else(|| panic!("EnclaveRunning is no longer False on {}", m.vm));
        assert_eq!(
            now.last_transition_time, stopped.last_transition_time,
            "EnclaveRunning changed and changed back"
        );
        if done {
            eprintln!("  ok held {}s", start.elapsed().as_secs());
            return;
        }
        tokio::time::sleep(POLL).await;
    }
}

// ---------------------------------------------------------------------------
// A pool
// ---------------------------------------------------------------------------

async fn make_pool(fx: &Fixture, pool: &str) {
    fx.make_user_data(pool, pool).await;
    let obj: VirtualMachinePool = serde_json::from_value(json!({
        "apiVersion": "banlieue.io/v1alpha1",
        "kind": "VirtualMachinePool",
        "metadata": { "name": pool },
        "spec": {
            "warmReplicas": WARM,
            "maxReplicas": MAX_REPLICAS,
            "maxSurge": WARM,
            "provisioningTimeoutSeconds": MEMBER_PROVISIONING_TIMEOUT_SECS,
            "readiness": "GuestReady",
            "template": { "spec": {
                "classRef": { "name": fx.class },
                "imageRef": { "name": fx.image },
                "placement": fx.placement(),
                "userData": { "configMapRef": { "name": pool } },
                "desiredPowerState": "PoweredOn",
                "migrationPolicy": "never",
            } },
        },
    }))
    .expect("pool fixture");
    fx.api::<VirtualMachinePool>()
        .create(&PostParams::default(), &obj)
        .await
        .unwrap_or_else(|e| panic!("creating pool {pool}: {e}"));
}

/// A member of `pool` whose name is not in `known`.
async fn new_member(fx: &Fixture, pool: &str, known: &[&str], what: &str) -> String {
    wait_for(POLL, what, BIND_TIMEOUT, || async {
        member_names(fx, pool)
            .await?
            .into_iter()
            .find(|m| !known.contains(&m.as_str()))
    })
    .await
}

/// Claim a member of `pool` and return the bound member's name.
async fn bind(fx: &Fixture, pool: &str, claim: &str) -> String {
    let obj: VirtualMachineClaim = serde_json::from_value(json!({
        "apiVersion": "banlieue.io/v1alpha1",
        "kind": "VirtualMachineClaim",
        "metadata": { "name": claim },
        "spec": {
            "poolRef": { "name": pool },
            "subject": fx.subject(),
            "ttlSeconds": CLAIM_TTL_SECS,
        },
    }))
    .expect("claim fixture");
    Api::<VirtualMachineClaim>::namespaced(fx.claim_client(), &fx.namespace)
        .create(&PostParams::default(), &obj)
        .await
        .unwrap_or_else(|e| panic!("creating claim {claim}: {e}"));
    let claims = fx.api::<VirtualMachineClaim>();
    wait_for(POLL, "the claim to bind a member", BIND_TIMEOUT, || async {
        claims
            .get(claim)
            .await
            .ok()?
            .status?
            .virtual_machine_ref
            .map(|r| r.name)
    })
    .await
}

/// Waits for the claimed member `m` and its claim to report the enclave
/// stopped; returns when they did.
async fn claimed_stop_reported(fx: &Fixture, m: &Ready, claim: &str) -> Instant {
    let (on_vm, on_claim) = wait_for(
        POLL,
        &format!(
            "claimed member {} and its claim to report EnclaveRunning=False",
            m.vm
        ),
        EXIT_TIMEOUT + detection_limit(),
        || async {
            let vm = fx.api::<VirtualMachine>().get(&m.vm).await.ok()?.status?;
            let claims = fx.api::<VirtualMachineClaim>();
            let c = claims.get(claim).await.ok()?.status?;
            Some((
                enclave_false(&vm.conditions)?,
                enclave_false(&c.conditions)?,
            ))
        },
    )
    .await;
    check_stopped(&on_vm, "the claimed VirtualMachine");
    check_stopped(&on_claim, "the VirtualMachineClaim");
    Instant::now()
}

/// Follows the unclaimed member `m` until it is gone, and fails unless its
/// own `VirtualMachine` said `EnclaveRunning=False` before it went: gone for
/// another reason proves nothing. The instance takes tens of seconds to
/// terminate behind the finalizer, so the condition is there to be read.
async fn reaped_because_it_stopped(fx: &Fixture, m: &Ready) {
    let vms = fx.api::<VirtualMachine>();
    let timeout = EXIT_TIMEOUT + detection_limit() + TEARDOWN_TIMEOUT;
    let start = Instant::now();
    eprintln!("  ... unclaimed member {} to be reaped", m.vm);
    let mut stopped = false;
    loop {
        match vms.get_opt(&m.vm).await {
            Ok(None) => break,
            Ok(Some(v)) => {
                assert!(
                    !v.labels().contains_key(LABEL_CLAIM),
                    "{} was claimed by something else",
                    m.vm
                );
                let seen = v.status.and_then(|st| enclave_false(&st.conditions));
                if let (false, Some(c)) = (stopped, &seen) {
                    check_stopped(c, "the unclaimed VirtualMachine");
                    eprintln!(
                        "  ok {} reports its enclave stopped ({}s)",
                        m.vm,
                        start.elapsed().as_secs()
                    );
                    stopped = true;
                }
            }
            Err(e) => eprintln!("  .. reading {}: {e}", m.vm),
        }
        assert!(
            start.elapsed() < timeout,
            "{} is still there after {}s (reported stopped: {stopped})",
            m.vm,
            timeout.as_secs()
        );
        tokio::time::sleep(POLL).await;
    }
    assert!(
        stopped,
        "{} went away without ever reporting EnclaveRunning=False: reaped for another reason",
        m.vm
    );
    wait_for(
        POLL,
        "the reaped member's instance terminated and its volumes gone",
        TEARDOWN_TIMEOUT,
        || async {
            let held = fx.observer.leaks(&m.owner).await.ok()?;
            held.is_empty().then_some(())
        },
    )
    .await;
}

/// The claimed member is the object it was, not going away, and still the
/// claim's; its instance runs; the claim shows the stopped enclave.
async fn check_claimed_kept(fx: &Fixture, m: &Ready, claim: &str) {
    let vm = fx
        .api::<VirtualMachine>()
        .get(&m.vm)
        .await
        .unwrap_or_else(|e| panic!("the claimed member {}: {e}", m.vm));
    assert_eq!(
        vm.uid().as_deref(),
        Some(m.vm_uid.as_str()),
        "the claimed member was replaced"
    );
    assert!(
        vm.metadata.deletion_timestamp.is_none(),
        "the claimed member {} is being deleted",
        m.vm
    );
    assert_eq!(
        vm.labels().get(LABEL_CLAIM).map(String::as_str),
        Some(claim)
    );
    let vm_conditions = vm.status.expect("the claimed member's status").conditions;
    assert!(
        condition_true(&vm_conditions, condition_types::READY),
        "the claimed member is no longer Ready"
    );
    let st = fx
        .api::<VirtualMachineClaim>()
        .get(claim)
        .await
        .unwrap_or_else(|e| panic!("claim {claim}: {e}"))
        .status
        .expect("the claim's status");
    assert_eq!(st.phase, ClaimPhase::Bound, "the claim's phase");
    assert_eq!(
        st.virtual_machine_ref.map(|r| r.name).as_deref(),
        Some(m.vm.as_str()),
        "the claim's member"
    );
    assert!(
        condition_true(&st.conditions, pool_condition_types::BOUND),
        "the claim is no longer Bound"
    );
    let stopped = enclave_false(&st.conditions).expect("EnclaveRunning=False on the claim");
    check_stopped(&stopped, "the VirtualMachineClaim");
    check_instance_runs(fx, m).await;
}

async fn pool_case(fx: &Fixture, prefix: &str, owners: &mut BTreeSet<String>) {
    let pool = pool_name(prefix);
    let claim = claim_name(prefix);
    make_pool(fx, &pool).await;
    let first = new_member(fx, &pool, &[], "the pool to create its warm member").await;
    let claimed = wait_ready(fx, &first, true, owners).await;

    // --- claimed while its enclave runs, and the pool refills ---------------
    let bound = bind(fx, &pool, &claim).await;
    assert_eq!(
        bound, claimed.vm,
        "the claim bound another member: did {}'s enclave stop before the claim? The test EIF \
         must run for about 300 s (module docs)",
        claimed.vm
    );
    let second = new_member(
        fx,
        &pool,
        &[&claimed.vm],
        "the pool to refill after the claim",
    )
    .await;
    let unclaimed = wait_ready(fx, &second, true, owners).await;
    eprintln!(
        "  claimed {} ({}), unclaimed {} ({})",
        claimed.vm,
        short(&claimed.instance_id),
        unclaimed.vm,
        short(&unclaimed.instance_id)
    );

    // --- both enclaves exit ---------------------------------------------------
    // Followed at once: which one a steady pass reaches first is not ordered.
    let (claimed_stop, ()) = tokio::join!(
        claimed_stop_reported(fx, &claimed, &claim),
        reaped_because_it_stopped(fx, &unclaimed),
    );
    let third = new_member(
        fx,
        &pool,
        &[&claimed.vm, &unclaimed.vm],
        "the pool to replace the reaped member",
    )
    .await;
    let replacement = wait_ready(fx, &third, true, owners).await;
    assert!(
        replacement.instance_id != unclaimed.instance_id
            && replacement.instance_id != claimed.instance_id,
        "the replacement reuses a member's instance"
    );
    eprintln!("  ok unclaimed member reaped and replaced by {third}");

    // --- the claimed one is still there ------------------------------------------
    // The pool looks at its members at least every REQUEUE_LONG_SECS: past
    // that, it has seen the claimed member's stopped enclave and kept it.
    let pool_pass = Duration::from_secs(REQUEUE_LONG_SECS) + DETECTION_SLACK;
    let rest = pool_pass.saturating_sub(claimed_stop.elapsed());
    eprintln!(
        "  ... {}s more, for a whole pool pass since the claimed member's stop",
        rest.as_secs()
    );
    tokio::time::sleep(rest).await;
    check_claimed_kept(fx, &claimed, &claim).await;
    eprintln!(
        "\n  RESULT ec2 enclave stopped, pool: unclaimed member reaped and replaced, claimed \
         member kept {}s after its enclave was reported stopped\n",
        claimed_stop.elapsed().as_secs()
    );
}
