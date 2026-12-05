// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Roadmap 24 phase F: pools on EC2, end to end against a real cluster and a
//! real AWS account (ADR-0046, ADR-0047, ADR-0167).
//!
//! Two tests, one shape:
//!
//! - `a_guest_ready_pool_warms_across_two_zones_binds_and_refills`: a
//!   `GuestReady` `VirtualMachinePool` of two warm members lands one member
//!   in each of two zones, a `VirtualMachineClaim` binds one, the pool
//!   creates a replacement, and releasing the claim terminates the bound
//!   member's instance and leaves no volume.
//! - `a_sealed_pool_gives_every_member_its_own_nitrotpm_ek`: the same with a
//!   `tpmEnabled` class on a NitroTPM type. Every member, booted from the
//!   same AMI, publishes both EK public keys (RSA-2048 and ECC P-384), each
//!   equal to what `GetInstanceTpmEkPub` returns for **its** instance, and no
//!   key is shared between members, the replacement included (ADR-0167
//!   Decision 1; roadmap 24 phase 0's open "two instances from one AMI").
//!
//! The refill waits on the replacement member **existing** and then on its
//! own `GuestReady`, never on `status.available`, which still holds its
//! pre-claim value until the pool next reconciles (`rules/testing.md`).
//! Each test prints the warm-up and refill times for the provider
//! comparison.
//!
//! Assumes banlieue is installed (controller, operator, the `Provider`
//! `Ready`), a `VMImage` ready for the `Provider` (for the sealed test, an
//! AMI registered with `TpmSupport=v2.0` and `BootMode=uefi`) and the
//! classes mapped on the `Provider` in both zones. Members are scheduled in
//! the `Provider`'s namespace unless the `Provider` is shared.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=ec2-cc \
//! BANLIEUE_E2E_IMAGE=kairos-ec2 \
//! BANLIEUE_E2E_CLASS=ec2-small \
//! BANLIEUE_E2E_TPM_CLASS=ec2-small-tpm \
//! BANLIEUE_E2E_ZONES=ca-central-1a,ca-central-1b \
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=... \
//!   cargo test -p banlieue-provider-ec2 --test e2e_pool -- \
//!     --ignored --nocapture --test-threads=1
//! ```
//!
//! `examples/34-virtualmachinepool-ec2-sealed.yaml` has the `tpmEnabled`
//! class and a pool of this shape. The observer's credentials and the other
//! optional settings are as in `e2e_machine.rs`, plus
//! `BANLIEUE_E2E_CLAIM_AS` (create the claim as this user, by
//! impersonation, so the claim subject policy sees a real subject),
//! `BANLIEUE_E2E_SUBJECT_ID` and `BANLIEUE_E2E_ISSUER`. Or
//! `make ec2-pool-e2e` and `make ec2-sealed-pool-e2e`.

mod common;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use banlieue_api::banlieue::{
    LABEL_CLAIM, LABEL_POOL, VirtualMachine, VirtualMachineClaim, VirtualMachinePool,
    pool_condition_types,
};
use banlieue_api::common::condition_types;
use common::{
    ENV_CLASS, ENV_TPM_CLASS, ENV_USER_DATA, Fixture, condition_true, optional, run_prefix, short,
    wait_for, wait_for_opt,
};
use futures::FutureExt as _;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::ResourceExt;
use kube::api::{Api, DeleteParams, ListParams, PostParams};
use serde_json::json;

/// Two members boot concurrently; a sealed raw image took 413 s in the
/// trial, a pre-laid one 50 s.
const WARM_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const BIND_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Terminate, two finalizers and the root volume's deletion.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_secs(5);
/// Warm members: two, one per zone, and with one a refill and a claim are
/// indistinguishable.
const WARM: u32 = 2;
/// Headroom above `WARM` for the replacement while the claimed member lives.
const MAX_REPLICAS: u32 = WARM + 2;
/// Long enough that expiry never races the test.
const CLAIM_TTL_SECS: u64 = 3600;
/// A member still provisioning after this long is replaced (ADR-0046).
const MEMBER_PROVISIONING_TIMEOUT_SECS: u64 = 900;
/// NitroTPM publishes two EK public keys: RSA-2048 and ECC P-384.
const EK_KEYS_PER_MEMBER: usize = 2;
/// This suite's name, in the cost guard's failure.
const SUITE: &str = "e2e_pool";

#[tokio::test]
#[ignore = "needs a cluster running banlieue and an AWS account: see the module docs"]
async fn a_guest_ready_pool_warms_across_two_zones_binds_and_refills() {
    pool_test(ENV_CLASS, "pool", false).await;
}

#[tokio::test]
#[ignore = "needs a cluster running banlieue and an AWS account with NitroTPM: see the module docs"]
async fn a_sealed_pool_gives_every_member_its_own_nitrotpm_ek() {
    pool_test(ENV_TPM_CLASS, "sealed", true).await;
}

/// One member as the account sees it.
#[derive(Clone, Debug)]
struct Member {
    vm: String,
    uid: String,
    instance_id: String,
    zone: String,
    image_id: String,
    keys: Vec<String>,
}

async fn pool_test(class_var: &str, label: &str, sealed: bool) {
    let fx = Fixture::load(class_var, WARM as usize).await;
    fx.refuse_leftovers(SUITE, label).await;
    let prefix = run_prefix(label);
    let pool = format!("{prefix}-pool");
    let mut owners = BTreeSet::new();

    let outcome = std::panic::AssertUnwindSafe(pool_case(&fx, &prefix, &pool, sealed, &mut owners))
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

async fn member_names(fx: &Fixture, pool: &str) -> Vec<String> {
    fx.api::<VirtualMachine>()
        .list(&ListParams::default().labels(&format!("{LABEL_POOL}={pool}")))
        .await
        .map(|l| l.into_iter().map(|vm| vm.name_any()).collect())
        .unwrap_or_default()
}

/// A `GuestReady` member, its machine and its one live instance.
async fn member(fx: &Fixture, vm: &str) -> Option<Member> {
    let v = fx.api::<VirtualMachine>().get(vm).await.ok()?;
    let st = v.status?;
    if !condition_true(&st.conditions, condition_types::GUEST_READY) {
        return None;
    }
    let m = fx.machine_of(vm).await?;
    let ms = m.status.clone()?;
    Some(Member {
        vm: vm.to_string(),
        uid: m.uid()?,
        instance_id: ms.instance_id?,
        zone: m.spec.zone.clone(),
        image_id: m.spec.image_id.clone(),
        keys: st.tpm_endorsement_public_keys,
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

/// Every check on one member that the account and the API must agree on.
async fn verify_member(fx: &Fixture, m: &Member, sealed: bool) {
    let live = fx.observer.live_instances(&m.uid).await.expect("observer");
    assert_eq!(live.len(), 1, "member {} owns {live:?}", m.vm);
    assert_eq!(live[0].instance_id, m.instance_id, "member {}", m.vm);
    assert_eq!(
        live[0].zone_name, m.zone,
        "member {} runs outside its zone",
        m.vm
    );
    if !sealed {
        return;
    }
    assert_eq!(
        m.keys.len(),
        EK_KEYS_PER_MEMBER,
        "member {} publishes {} EK public keys, not RSA-2048 and ECC P-384",
        m.vm,
        m.keys.len()
    );
    let from_aws = fx.observer.ek_pems(&m.instance_id).await.expect("observer");
    let published: BTreeSet<&str> = m.keys.iter().map(|k| k.trim()).collect();
    let read: BTreeSet<&str> = from_aws.iter().map(|k| k.trim()).collect();
    assert_eq!(
        published,
        read,
        "member {}'s published EK keys are not GetInstanceTpmEkPub's for {}",
        m.vm,
        short(&m.instance_id)
    );
}

/// No EK public key appears on two members.
fn assert_distinct_keys(members: &[Member]) {
    let mut seen = BTreeSet::new();
    for m in members {
        for k in &m.keys {
            assert!(
                seen.insert(k.trim().to_string()),
                "member {} shares an EK public key with another member",
                m.vm
            );
        }
    }
}

async fn pool_case(
    fx: &Fixture,
    prefix: &str,
    pool: &str,
    sealed: bool,
    owners: &mut BTreeSet<String>,
) {
    let start = Instant::now();
    make_pool(fx, pool).await;
    wait_for(POLL, "the pool to be Warm", WARM_TIMEOUT, || async {
        let (available, warm) = warmth(fx, pool).await;
        (warm && available >= WARM).then_some(())
    })
    .await;
    let warm_up = start.elapsed();

    // --- one warm member per zone ----------------------------------------
    let names = member_names(fx, pool).await;
    assert_eq!(names.len(), WARM as usize, "members: {names:?}");
    let mut members = Vec::new();
    for vm in &names {
        let m = member(fx, vm).await.unwrap_or_else(|| {
            panic!("member {vm} is claimable but not GuestReady with an instance")
        });
        owners.insert(m.uid.clone());
        verify_member(fx, &m, sealed).await;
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
    if sealed {
        let amis: BTreeSet<&str> = members.iter().map(|m| m.image_id.as_str()).collect();
        assert_eq!(amis.len(), 1, "the members do not share one AMI: {amis:?}");
        assert_distinct_keys(&members);
        eprintln!("  ok two members from one AMI, each with its own NitroTPM EK");
    }
    eprintln!("  ok warm across {zones:?}");

    // --- claim one ---------------------------------------------------------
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
    let owner_kinds: Vec<&str> = bound_vm
        .owner_references()
        .iter()
        .map(|o| o.kind.as_str())
        .collect();
    assert_eq!(
        owner_kinds,
        vec!["VirtualMachineClaim"],
        "ADR-0047 Decision 3: the claim must be the member's sole owner"
    );
    let bound_member = members
        .iter()
        .find(|m| m.vm == bound)
        .cloned()
        .expect("the bound member was a warm one");

    // --- the pool refills ------------------------------------------------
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
    let r = wait_for(
        POLL,
        "the replacement to be GuestReady",
        WARM_TIMEOUT,
        || async { member(fx, &replacement).await },
    )
    .await;
    owners.insert(r.uid.clone());
    let refill_time = refill.elapsed();
    verify_member(fx, &r, sealed).await;
    assert!(
        fx.zones.contains(&r.zone),
        "replacement in {}, outside {:?}",
        r.zone,
        fx.zones
    );
    if sealed {
        members.push(r.clone());
        assert_distinct_keys(&members);
        eprintln!("  ok the replacement has its own EK too");
    }
    // The bound member was not disturbed by the refill.
    verify_member(fx, &bound_member, sealed).await;

    // --- release -----------------------------------------------------------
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
        "\n  RESULT ec2 readiness=GuestReady sealed={sealed} warm-up({WARM} members, 2 zones)={}s \
         refill(1 member)={}s\n",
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
    // Members this run did not get to record (a failure mid-warm-up).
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
