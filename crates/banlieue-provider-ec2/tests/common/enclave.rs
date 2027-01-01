// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! What the enclave lifecycle suites share (`e2e_enclave_stopped.rs`,
//! `e2e_enclave_lifecycle.rs`): one machine and its conditions, the carve
//! report a guest writes for the carve-only case, and the teardown.

use std::collections::BTreeSet;
use std::time::Duration;

use banlieue_api::banlieue::{LABEL_POOL, VirtualMachine, VirtualMachineClaim, VirtualMachinePool};
use banlieue_api::common::condition_types;
use banlieue_aws::types::InstanceState;
use banlieue_provider_ec2::reconciler::ec2machine::STEADY_REQUEUE;
use k8s_openapi::api::core::v1::ConfigMap;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::ResourceExt;
use kube::api::{DeleteParams, ListParams, PostParams};
use serde_json::json;

use super::{Fixture, condition_true, wait_for, wait_for_opt};

/// Scheduling, launch, boot and the enclave's start, as in `e2e_enclave.rs`.
pub const READY_TIMEOUT: Duration = Duration::from_secs(15 * 60);
pub const CREATE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Several console refreshes (about every 30 s).
pub const CONSOLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
pub const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub const POLL: Duration = Duration::from_secs(5);
pub const CONSOLE_POLL: Duration = Duration::from_secs(15);
/// What detection may take beyond `STEADY_REQUEUE` (ADR-0197: "plus the
/// console's refresh"): two refreshes of about 30 s, then the pass and the
/// status mirror.
pub const DETECTION_SLACK: Duration = Duration::from_secs(90);
const CONDITION_FALSE: &str = "False";

/// `STEADY_REQUEUE` plus [`DETECTION_SLACK`]: how long an enclave line
/// already on the console may take to reach the conditions.
pub fn detection_limit() -> Duration {
    STEADY_REQUEUE + DETECTION_SLACK
}

/// The condition of type `kind`, if published.
pub fn condition<'a>(conditions: &'a [Condition], kind: &str) -> Option<&'a Condition> {
    conditions.iter().find(|c| c.type_ == kind)
}

/// A condition's status, reason and when the status last changed.
pub type Settled = (String, String, String);

/// What must not move while only the enclave changes.
pub fn settled(conditions: &[Condition], kind: &str) -> Option<Settled> {
    condition(conditions, kind).map(|c| {
        (
            c.status.clone(),
            c.reason.clone(),
            c.last_transition_time.0.to_string(),
        )
    })
}

/// The `EnclaveRunning` condition when it is `False`.
pub fn enclave_false(conditions: &[Condition]) -> Option<Condition> {
    condition(conditions, condition_types::ENCLAVE_RUNNING)
        .filter(|c| c.status == CONDITION_FALSE)
        .cloned()
}

/// One machine, ready.
#[derive(Clone, Debug)]
pub struct Ready {
    pub vm: String,
    /// The `VirtualMachine`'s UID.
    pub vm_uid: String,
    /// The `EC2Machine`'s UID: the owner tag in the account.
    pub owner: String,
    pub instance_id: String,
}

/// `vm` once it and its `EC2Machine` have every condition in `kinds` `True`
/// and say enclaves are enabled.
async fn ready(fx: &Fixture, vm: &str, kinds: &[&str]) -> Option<Ready> {
    let v = fx.api::<VirtualMachine>().get(vm).await.ok()?;
    let st = v.status.as_ref()?;
    let m = fx.machine_of(vm).await?;
    let ms = m.status.as_ref()?;
    let all = |conditions: &[Condition]| kinds.iter().all(|kind| condition_true(conditions, kind));
    if !(all(&st.conditions) && all(&ms.conditions) && st.enclave_enabled && ms.enclave_enabled) {
        return None;
    }
    Some(Ready {
        vm: vm.to_string(),
        vm_uid: v.uid()?,
        owner: m.uid()?,
        instance_id: ms.instance_id.clone()?,
    })
}

/// Record the account owner of `vm` as soon as its `EC2Machine` exists, so a
/// later failure still checks it, then wait until it is `Ready` and
/// `GuestReady`, with its enclave running when `enclave` is set.
pub async fn wait_ready(
    fx: &Fixture,
    vm: &str,
    enclave: bool,
    owners: &mut BTreeSet<String>,
) -> Ready {
    let owner = wait_for(
        POLL,
        &format!("{vm}'s EC2Machine"),
        CREATE_TIMEOUT,
        || async { fx.machine_of(vm).await?.uid() },
    )
    .await;
    owners.insert(owner);
    let mut kinds = vec![condition_types::READY, condition_types::GUEST_READY];
    if enclave {
        kinds.push(condition_types::ENCLAVE_RUNNING);
    }
    wait_for(
        POLL,
        &format!("{vm} and its EC2Machine to be {}", kinds.join(", ")),
        READY_TIMEOUT,
        || async { ready(fx, vm, &kinds).await },
    )
    .await
}

/// Create the `VirtualMachine` `name` with the user data in the ConfigMap of
/// the same name.
pub async fn create_machine(fx: &Fixture, name: &str) {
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

/// Delete the `VirtualMachine`, and wait until nothing of it is left in the
/// account and it never had a second instance.
pub async fn delete_machine(fx: &Fixture, m: &Ready) {
    let vms = fx.api::<VirtualMachine>();
    vms.delete(&m.vm, &DeleteParams::default())
        .await
        .unwrap_or_else(|e| panic!("deleting VirtualMachine {}: {e}", m.vm));
    wait_for(
        POLL,
        "the VirtualMachine gone and nothing of it left in the account",
        TEARDOWN_TIMEOUT,
        || async {
            let gone = vms.get_opt(&m.vm).await.ok()?.is_none();
            let clean = fx.observer.leaks(&m.owner).await.ok()?.is_empty();
            (gone && clean).then_some(())
        },
    )
    .await;
    let ever = fx.observer.instances(&m.owner).await.expect("observer");
    assert_eq!(
        ever.len(),
        1,
        "the machine had another instance over its life: {ever:?}"
    );
}

/// The account holds exactly `m`'s instance for its owner, running.
pub async fn check_instance_runs(fx: &Fixture, m: &Ready) {
    let live = fx
        .observer
        .live_instances(&m.owner)
        .await
        .expect("observer");
    assert_eq!(live.len(), 1, "{} owns {live:?}", m.vm);
    assert_eq!(live[0].instance_id, m.instance_id, "{}'s instance", m.vm);
    assert_eq!(
        live[0].state,
        InstanceState::Running,
        "{}'s instance is not running",
        m.vm
    );
}

/// The members of `pool` by name, or `None` when they could not be listed: a
/// failed list is not an empty pool.
pub async fn member_names(fx: &Fixture, pool: &str) -> Option<Vec<String>> {
    fx.api::<VirtualMachine>()
        .list(&ListParams::default().labels(&format!("{LABEL_POOL}={pool}")))
        .await
        .map(|l| l.into_iter().map(|vm| vm.name_any()).collect())
        .ok()
}

// ---------------------------------------------------------------------------
// The guest's refusals, and the carve it reports
// ---------------------------------------------------------------------------

/// What the guest helper writes, at the console's level, when `enclave` or
/// `enclave-run` refuses.
const REFUSAL_MARKERS: [&str; 2] = [
    "banlieue-ec2-guest: enclave: refused, reason=",
    "banlieue-ec2-guest: enclave-run: refused, reason=",
];

/// The guest helper's enclave refusals on `console`, each from its marker on.
pub fn enclave_refusals(console: &str) -> Vec<String> {
    console
        .lines()
        .filter_map(|line| {
            let at = REFUSAL_MARKERS.iter().find_map(|m| line.find(m))?;
            Some(line[at..].trim_end().to_string())
        })
        .collect()
}

/// What the carve-only case's user data writes before its fields.
const CARVE_MARKER: &str = "banlieue-e2e-carve";
const CARVE_CPUS: &str = "ne_cpus=";
const CARVE_HUGETLB: &str = "hugetlb_kb=";
/// Between two CPU ranges, and within one.
const CPU_LIST_SEPARATOR: char = ',';
const CPU_RANGE_SEPARATOR: char = '-';

/// What the parent's kernel says was carved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Carve {
    /// CPUs in the driver's pool.
    pub cpus: u32,
    /// Memory in hugepages of every size, in KiB.
    pub hugetlb_kib: u64,
}

/// User data that writes, once banlieue says it carved, what the **kernel**
/// shows: the driver's CPU pool and the memory held in hugepages. The
/// script is a file, so that nothing but the guest's shell expands it.
pub fn carve_user_data(name: &str) -> String {
    format!(
        r#"#cloud-config
hostname: {name}
stages:
  boot:
    - name: banlieue e2e carve report
      files:
        - path: /run/banlieue-e2e-carve.sh
          permissions: 0700
          content: |
            until [ -s /run/banlieue-ec2-guest/enclave-carved ]; do sleep 1; done
            read -r cpus < /sys/module/nitro_enclaves/parameters/ne_cpus
            kb=0
            while read -r key value _; do
              [ "$key" = Hugetlb: ] && kb=$value
            done < /proc/meminfo
            echo "<3>{CARVE_MARKER} {name} {CARVE_CPUS}$cpus {CARVE_HUGETLB}$kb" > /dev/kmsg
      commands:
        - systemd-run --unit=banlieue-e2e-carve /bin/sh /run/banlieue-e2e-carve.sh
"#
    )
}

/// How many CPUs a kernel CPU list (`1,3`, `2-3,6`) names; `None` when it is
/// not one.
fn cpu_list_len(list: &str) -> Option<u32> {
    let mut count = 0;
    for part in list.split(CPU_LIST_SEPARATOR) {
        let (first, last) = part.split_once(CPU_RANGE_SEPARATOR).unwrap_or((part, part));
        let (first, last) = (first.parse::<u32>().ok()?, last.parse::<u32>().ok()?);
        count += last.checked_sub(first)? + 1;
    }
    Some(count)
}

/// The carve [`carve_user_data`] reported for `name`, from a complete line;
/// `None` when there is none, or the driver's pool is empty.
pub fn carve_report(console: &str, name: &str) -> Option<Carve> {
    let (complete, _) = console.rsplit_once('\n')?;
    let marker = format!("{CARVE_MARKER} {name} ");
    complete.lines().rev().find_map(|line| {
        let (_, fields) = line.split_once(&marker)?;
        let field = |key: &str| fields.split_whitespace().find_map(|f| f.strip_prefix(key));
        Some(Carve {
            cpus: cpu_list_len(field(CARVE_CPUS)?)?,
            hugetlb_kib: field(CARVE_HUGETLB)?.parse().ok()?,
        })
    })
}

// ---------------------------------------------------------------------------
// Teardown
// ---------------------------------------------------------------------------

/// Tear down, then report the case's failure, or what it left.
pub async fn finish(
    fx: &Fixture,
    run_label: &str,
    prefix: &str,
    owners: &mut BTreeSet<String>,
    outcome: std::thread::Result<()>,
) {
    let left = teardown(fx, run_label, prefix, owners).await;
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

/// The name of the run's pool, when it makes one.
pub fn pool_name(prefix: &str) -> String {
    format!("{prefix}-pool")
}

/// The name of the run's claim, when it makes one.
pub fn claim_name(prefix: &str) -> String {
    format!("{prefix}-claim")
}

/// Delete this run's objects (whichever case made them), then report what
/// the account still holds: for every machine recorded, and for any other
/// instance or volume named for this suite, since a pool whose enclaves keep
/// exiting replaces members the case never saw.
async fn teardown(
    fx: &Fixture,
    run_label: &str,
    prefix: &str,
    owners: &mut BTreeSet<String>,
) -> Vec<String> {
    eprintln!("  tearing down {prefix}");
    let vms = fx.api::<VirtualMachine>();
    let run_vms = || async {
        vms.list(&ListParams::default()).await.ok().map(|l| {
            l.into_iter()
                .map(|v| v.name_any())
                .filter(|n| n.starts_with(prefix))
                .collect::<Vec<_>>()
        })
    };
    for vm in run_vms().await.unwrap_or_default() {
        if let Some(uid) = fx.machine_of(&vm).await.and_then(|m| m.uid()) {
            owners.insert(uid);
        }
    }
    // The pool first, so it stops replacing members; then the claim, which
    // holds its member; then the single machine.
    let pool = pool_name(prefix);
    let _ = fx
        .api::<VirtualMachinePool>()
        .delete(&pool, &DeleteParams::background())
        .await;
    let _ = fx
        .api::<VirtualMachineClaim>()
        .delete(&claim_name(prefix), &DeleteParams::background())
        .await;
    let _ = vms.delete(prefix, &DeleteParams::background()).await;
    for cm in [prefix, pool.as_str()] {
        let _ = fx
            .api::<ConfigMap>()
            .delete(cm, &DeleteParams::default())
            .await;
    }
    let mut left = Vec::new();
    let deleted = wait_for_opt(
        POLL,
        "every VirtualMachine of this run to be deleted",
        TEARDOWN_TIMEOUT,
        || async { run_vms().await?.is_empty().then_some(()) },
    )
    .await;
    if deleted.is_none() {
        left.push(format!(
            "VirtualMachines (None: the cluster did not answer): {:?}",
            run_vms().await
        ));
    }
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
    match fx.observer.leftovers(&fx.provider_tag(), run_label).await {
        Ok(found) => left.extend(
            found
                .into_iter()
                .map(|l| format!("{} {} ({})", l.kind, l.id, l.detail)),
        ),
        Err(e) => left.push(format!("could not list what is left: {e}")),
    }
    left
}
