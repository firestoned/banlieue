// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Roadmap 27 phase F: a pool of Nitro Enclave members, end to end against
//! a real cluster and a real AWS account in a Canadian region (ADR-0187
//! Decision 5, ADR-0197 Decision 3, ADR-0046, ADR-0047):
//! `make ec2-enclave-pool-e2e`.
//!
//! A `GuestReady` `VirtualMachinePool` of two warm members of a
//! `nitroEnclave` class, from a `VMImage` with a measured `enclaveImage`:
//!
//! - lands one member in each of two zones, each on its own instance with
//!   enclaves enabled (EC2's `enclaveOptions`, `EC2Machine.status` and the
//!   `VirtualMachine` agree), each `GuestReady` with `EnclaveRunning=True`
//!   read from **its own** console line (a warm member is warm with its
//!   enclave, ADR-0187 Decision 5);
//! - a `VirtualMachineClaim` binds one, and the claim mirrors
//!   `enclaveEnabled` and `EnclaveRunning`;
//! - the pool creates a replacement, which becomes `GuestReady` with its own
//!   enclave running in one of the two zones;
//! - releasing the claim terminates the bound member's instance and leaves
//!   no volume; teardown checks every member this run had.
//!
//! The refill waits on the replacement member **existing** and then on its
//! own `GuestReady` and `EnclaveRunning`, never on `status.available`,
//! which still holds its pre-claim value until the pool next reconciles
//! (`rules/testing.md`). The run prints the warm-up and refill times.
//!
//! The enclave image need not be the attestation suite's test EIF: this
//! suite reads only banlieue's own signals (and EC2's), so any EIF the
//! image builder measured will do.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=ec2-cc \
//! BANLIEUE_E2E_ENCLAVE_IMAGE=kairos-ec2-enclave \
//! BANLIEUE_E2E_ENCLAVE_CLASS=ec2-enclave-small \
//! BANLIEUE_E2E_ZONES=ca-central-1a,ca-central-1b \
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=... \
//!   cargo test -p banlieue-provider-ec2 --test e2e_enclave_pool -- \
//!     --ignored --nocapture --test-threads=1
//! ```
//!
//! The class must be in `enclaveVmClasses` in both zones. The observer's
//! credentials and the optional settings (`BANLIEUE_E2E_USER_DATA`,
//! `BANLIEUE_E2E_CLAIM_AS`, `BANLIEUE_E2E_SUBJECT_ID`,
//! `BANLIEUE_E2E_ISSUER`, the namespaces) are as in `e2e_pool.rs`. The
//! `Provider`'s region must be `ca-central-1` or `ca-west-1`.

mod common;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use banlieue_api::banlieue::{
    LABEL_CLAIM, LABEL_POOL, VirtualMachine, VirtualMachineClaim, VirtualMachinePool,
    pool_condition_types,
};
use banlieue_api::common::condition_types;
use banlieue_provider_ec2::enclave_console::{EnclaveReport, latest_enclave_report};
use common::{
    ENV_ENCLAVE_CLASS, ENV_ENCLAVE_IMAGE, ENV_USER_DATA, Fixture, condition_true, optional,
    require_canadian_region, run_prefix, short, wait_for, wait_for_opt, xml_values,
};
use futures::FutureExt as _;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::ResourceExt;
use kube::api::{Api, DeleteParams, ListParams, PostParams};
use serde_json::json;

/// Two members boot concurrently, each carving and starting its enclave.
const WARM_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const BIND_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// The console refreshes about every 30 s; the provider reads it every
/// pass of an enclave machine.
const CONSOLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_secs(5);
/// Warm members: two, one per zone.
const WARM: u32 = 2;
/// Headroom above `WARM` for the replacement while the claimed member lives.
const MAX_REPLICAS: u32 = WARM + 2;
/// Long enough that expiry never races the test.
const CLAIM_TTL_SECS: u64 = 3600;
/// A member still provisioning after this long is replaced (ADR-0046).
const MEMBER_PROVISIONING_TIMEOUT_SECS: u64 = 900;
/// This suite's name, in the cost guard's failure.
const SUITE: &str = "e2e_enclave_pool";
/// This suite's run label: every object is named `e2e-ec2-enclave-pool-...`.
const RUN_LABEL: &str = "enclave-pool";

#[tokio::test]
#[ignore = "needs a cluster running banlieue and an AWS account in ca-central-1 with an enclave class in two zones: see the module docs"]
async fn an_enclave_pool_warms_across_two_zones_binds_and_refills_with_running_enclaves() {
    let fx = Fixture::load_with(ENV_ENCLAVE_IMAGE, ENV_ENCLAVE_CLASS, WARM as usize).await;
    require_canadian_region(&fx.region());
    fx.refuse_leftovers(SUITE, RUN_LABEL).await;
    let prefix = run_prefix(RUN_LABEL);
    let pool = format!("{prefix}-pool");
    let mut owners = BTreeSet::new();

    let outcome = std::panic::AssertUnwindSafe(pool_case(&fx, &prefix, &pool, &mut owners))
        .catch_unwind()
        .await;
    let left = teardown(&fx, &prefix, &pool, &mut owners).await;
    if let Err(payload) = outcome {
        if !left.is_empty() {
            eprintln!("  !! LEFT IN THE ACCOUNT: {}", left.join(", "));
        }
        std::panic::resume_unwind(payload);
    }
    assert!(
        left.is_empty(),
        "the run passed but left in the account: {}",
        left.join(", ")
    );
}

/// One member as the account sees it.
#[derive(Clone, Debug)]
struct Member {
    vm: String,
    uid: String,
    instance_id: String,
    zone: String,
}

async fn member_names(fx: &Fixture, pool: &str) -> Vec<String> {
    fx.api::<VirtualMachine>()
        .list(&ListParams::default().labels(&format!("{LABEL_POOL}={pool}")))
        .await
        .map(|l| l.into_iter().map(|vm| vm.name_any()).collect())
        .unwrap_or_default()
}

/// A member that is `GuestReady` with its enclave running and enabled, its
/// machine saying the same, and its one instance.
async fn member(fx: &Fixture, vm: &str) -> Option<Member> {
    let st = fx.api::<VirtualMachine>().get(vm).await.ok()?.status?;
    if !condition_true(&st.conditions, condition_types::GUEST_READY)
        || !condition_true(&st.conditions, condition_types::ENCLAVE_RUNNING)
        || !st.enclave_enabled
    {
        return None;
    }
    let m = fx.machine_of(vm).await?;
    let ms = m.status.clone()?;
    if !ms.enclave_enabled || !condition_true(&ms.conditions, condition_types::ENCLAVE_RUNNING) {
        return None;
    }
    Some(Member {
        vm: vm.to_string(),
        uid: m.uid()?,
        instance_id: ms.instance_id?,
        zone: m.spec.zone.clone(),
    })
}

async fn warmth(fx: &Fixture, pool: &str) -> (u32, bool) {
    fx.api::<VirtualMachinePool>()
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

async fn make_pool(fx: &Fixture, pool: &str) {
    let mut template = json!({
        "classRef": { "name": fx.class },
        "imageRef": { "name": fx.image },
        "placement": fx.placement(),
        "desiredPowerState": "PoweredOn",
        "migrationPolicy": "never",
    });
    if optional(ENV_USER_DATA).is_some() {
        fx.make_user_data(pool, pool).await;
        template["userData"] = json!({ "configMapRef": { "name": pool } });
    }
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
            "template": { "spec": template },
        },
    }))
    .expect("pool fixture");
    fx.api::<VirtualMachinePool>()
        .create(&PostParams::default(), &obj)
        .await
        .unwrap_or_else(|e| panic!("creating pool {pool}: {e}"));
}

/// `enclaveOptions.enabled` from a raw `DescribeInstances`.
fn enclave_option(instance_xml: &str) -> Option<String> {
    let start = instance_xml.find("<enclaveOptions>")?;
    let end = instance_xml[start..].find("</enclaveOptions>")? + start;
    xml_values(&instance_xml[start..end], "enabled")
        .into_iter()
        .next()
}

/// The account agrees with the member: one live instance, in its zone,
/// with enclaves enabled, whose own console says its enclave runs.
async fn verify_member(fx: &Fixture, m: &Member) {
    let live = fx.observer.live_instances(&m.uid).await.expect("observer");
    assert_eq!(live.len(), 1, "member {} owns {live:?}", m.vm);
    assert_eq!(live[0].instance_id, m.instance_id, "member {}", m.vm);
    assert_eq!(
        live[0].zone_name, m.zone,
        "member {} runs outside its zone",
        m.vm
    );
    let raw = fx
        .observer
        .describe_raw(&m.instance_id)
        .await
        .expect("observer");
    assert_eq!(
        enclave_option(&raw).as_deref(),
        Some("true"),
        "member {}'s instance {} does not have enclaves enabled",
        m.vm,
        short(&m.instance_id)
    );
    wait_for(
        POLL,
        &format!("member {}'s own console to say its enclave runs", m.vm),
        CONSOLE_TIMEOUT,
        || async {
            let console = fx.observer.console(&m.instance_id).await.ok()?;
            matches!(
                latest_enclave_report(&console, &m.instance_id),
                Some(EnclaveReport::Running { .. })
            )
            .then_some(())
        },
    )
    .await;
}

async fn pool_case(fx: &Fixture, prefix: &str, pool: &str, owners: &mut BTreeSet<String>) {
    let start = Instant::now();
    make_pool(fx, pool).await;
    wait_for(POLL, "the pool to be Warm", WARM_TIMEOUT, || async {
        let (available, warm) = warmth(fx, pool).await;
        (warm && available >= WARM).then_some(())
    })
    .await;
    let warm_up = start.elapsed();

    // --- one warm member per zone, each with its enclave running ---------
    let names = member_names(fx, pool).await;
    assert_eq!(names.len(), WARM as usize, "members: {names:?}");
    let mut members = Vec::new();
    for vm in &names {
        if let Some(uid) = fx.machine_of(vm).await.and_then(|m| m.uid()) {
            owners.insert(uid);
        }
        let m = wait_for(
            POLL,
            &format!("warm member {vm} to show its enclave running"),
            CONSOLE_TIMEOUT,
            || async { member(fx, vm).await },
        )
        .await;
        owners.insert(m.uid.clone());
        verify_member(fx, &m).await;
        members.push(m);
    }
    let zones: BTreeSet<&str> = members.iter().map(|m| m.zone.as_str()).collect();
    assert_eq!(
        zones.len(),
        WARM as usize,
        "the warm members share a zone: {:?}",
        members.iter().map(|m| (&m.vm, &m.zone)).collect::<Vec<_>>()
    );
    for z in &zones {
        assert!(
            fx.zones.iter().any(|f| f == z),
            "member in {z}, outside {:?}",
            fx.zones
        );
    }
    eprintln!("  ok warm across {zones:?}, every member's enclave running");

    // --- claim one ----------------------------------------------------------
    let claim = format!("{prefix}-claim");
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
    let bound = wait_for(POLL, "the claim to bind a member", BIND_TIMEOUT, || async {
        claims
            .get(&claim)
            .await
            .ok()?
            .status?
            .virtual_machine_ref
            .map(|r| r.name)
    })
    .await;
    assert!(
        names.contains(&bound),
        "bound {bound}, not a member of this pool"
    );
    let bound_vm = fx
        .api::<VirtualMachine>()
        .get(&bound)
        .await
        .expect("the bound member");
    assert_eq!(bound_vm.labels().get(LABEL_CLAIM), Some(&claim));
    wait_for(
        POLL,
        "the claim to mirror enclaveEnabled and EnclaveRunning",
        BIND_TIMEOUT,
        || async {
            let st = claims.get(&claim).await.ok()?.status?;
            (st.enclave_enabled && condition_true(&st.conditions, condition_types::ENCLAVE_RUNNING))
                .then_some(())
        },
    )
    .await;
    let bound_member = members
        .iter()
        .find(|m| m.vm == bound)
        .cloned()
        .expect("the bound member was a warm one");

    // --- the pool refills ---------------------------------------------------
    let refill = Instant::now();
    let replacement = wait_for(
        POLL,
        "the pool to create a replacement member",
        BIND_TIMEOUT,
        || async {
            member_names(fx, pool)
                .await
                .into_iter()
                .find(|m| !names.contains(m))
        },
    )
    .await;
    let replacement_uid = wait_for(
        POLL,
        "the replacement's EC2Machine",
        WARM_TIMEOUT,
        || async { fx.machine_of(&replacement).await?.uid() },
    )
    .await;
    owners.insert(replacement_uid);
    let r = wait_for(
        POLL,
        "the replacement to be GuestReady with its enclave running",
        WARM_TIMEOUT,
        || async { member(fx, &replacement).await },
    )
    .await;
    let refill_time = refill.elapsed();
    verify_member(fx, &r).await;
    assert!(
        fx.zones.contains(&r.zone),
        "replacement in {}, outside {:?}",
        r.zone,
        fx.zones
    );
    assert!(
        members.iter().all(|m| m.instance_id != r.instance_id),
        "the replacement reuses a member's instance"
    );
    // The bound member was not disturbed by the refill.
    verify_member(fx, &bound_member).await;

    // --- release --------------------------------------------------------------
    claims
        .delete(&claim, &DeleteParams::default())
        .await
        .unwrap_or_else(|e| panic!("deleting claim {claim}: {e}"));
    let release = Instant::now();
    let vms = fx.api::<VirtualMachine>();
    wait_for(
        POLL,
        "the claim and its member to be gone",
        TEARDOWN_TIMEOUT,
        || async {
            let claim_gone = claims.get_opt(&claim).await.ok()?.is_none();
            let vm_gone = vms.get_opt(&bound).await.ok()?.is_none();
            (claim_gone && vm_gone).then_some(())
        },
    )
    .await;
    wait_for(
        POLL,
        "the released member's instance terminated and its volumes gone",
        TEARDOWN_TIMEOUT,
        || async {
            fx.observer
                .leaks(&bound_member.uid)
                .await
                .ok()?
                .is_empty()
                .then_some(())
        },
    )
    .await;
    eprintln!(
        "  ok released member gone from the account ({}s)",
        release.elapsed().as_secs()
    );
    eprintln!(
        "\n  RESULT ec2 enclave pool: warm-up({WARM} members, 2 zones)={}s refill(1 member)={}s\n",
        warm_up.as_secs(),
        refill_time.as_secs()
    );
}

/// Delete this run's objects, then report what the account still holds for
/// any member this run ever had.
async fn teardown(
    fx: &Fixture,
    prefix: &str,
    pool: &str,
    owners: &mut BTreeSet<String>,
) -> Vec<String> {
    eprintln!("  tearing down {prefix}");
    for vm in member_names(fx, pool).await {
        if let Some(uid) = fx.machine_of(&vm).await.and_then(|m| m.uid()) {
            owners.insert(uid);
        }
    }
    let claims = fx.api::<VirtualMachineClaim>();
    if let Ok(list) = claims.list(&ListParams::default()).await {
        for c in list
            .into_iter()
            .filter(|c| c.name_any().starts_with(prefix))
        {
            let _ = claims
                .delete(&c.name_any(), &DeleteParams::background())
                .await;
        }
    }
    let _ = fx
        .api::<VirtualMachinePool>()
        .delete(pool, &DeleteParams::background())
        .await;
    let _ = fx
        .api::<ConfigMap>()
        .delete(pool, &DeleteParams::default())
        .await;
    if wait_for_opt(
        POLL,
        "every member to be deleted",
        TEARDOWN_TIMEOUT,
        || async { member_names(fx, pool).await.is_empty().then_some(()) },
    )
    .await
    .is_none()
    {
        eprintln!(
            "  !! members still present: {:?}",
            member_names(fx, pool).await
        );
    }
    let mut left = Vec::new();
    for uid in owners.iter() {
        let clean = wait_for_opt(
            POLL,
            &format!("owner {uid} gone from the account"),
            TEARDOWN_TIMEOUT,
            || async { fx.observer.leaks(uid).await.ok()?.is_empty().then_some(()) },
        )
        .await;
        if clean.is_none() {
            let held = fx.observer.leaks(uid).await.unwrap_or_else(|e| vec![e]);
            left.extend(held.into_iter().map(|l| format!("{uid}: {l}")));
        }
    }
    left
}
