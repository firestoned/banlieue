// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Roadmap 24's stop condition, end to end against a real cluster and a real
//! AWS account (ADR-0174, ADR-0175).
//!
//! A `VirtualMachine` with `spec.userData`, scheduled onto an `ec2`
//! `Provider`, becomes **one** instance in the zone banlieue chose, from the
//! AMI on its `EC2Machine`, in the mapped subnet and security groups, IMDSv2
//! only with a hop limit of 1, no public address, no instance profile and
//! encrypted volumes deleted on termination. The guest applies its
//! user-data (it writes a marker to the serial console, which the suite
//! reads back), reports `GuestReady`, and its private address reaches the
//! `VirtualMachine`, as does `provisioned=true` from the `EC2Machine`. IMDS
//! is then turned off. `desiredPowerState: PoweredOff` stops the instance
//! and `PoweredOn` starts the same instance again. Deleting the
//! `VirtualMachine` terminates it and leaves no volume behind.
//!
//! Everything in the account is checked from outside the provider by a
//! read-only observer (`tests/common/mod.rs`): `DescribeInstances` and
//! `DescribeVolumes` by banlieue's `banlieue-owner-uid` tag, the instance's
//! raw description, `GetConsoleOutput`. The provider itself runs as
//! production runs it: installed by the operator, authenticating with its
//! projected ServiceAccount token and nothing else.
//!
//! Assumes banlieue is installed: the controller and the operator running,
//! the `Provider` `Ready` (so its workload runs), a `VMImage` ready for it
//! and a `VMClass` it maps. It tests the machine lifecycle, not the install.
//! `#[ignore]`d: running it is an explicit request, and a missing setting, an
//! unreachable cluster or a refused AWS call fails, never skips.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=ec2-cc \
//! BANLIEUE_E2E_IMAGE=kairos-ec2 \
//! BANLIEUE_E2E_CLASS=ec2-small \
//! BANLIEUE_E2E_ZONES=ca-central-1a,ca-central-1b \
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=... \
//!   cargo test -p banlieue-provider-ec2 --test e2e_machine -- --ignored --nocapture
//! ```
//!
//! The observer's credentials are a session (the three `AWS_*` keys above)
//! or a role to assume by web identity (`AWS_ROLE_ARN`, for example
//! `arn:aws:iam::111122223333:role/banlieue-e2e-observer`, and
//! `AWS_WEB_IDENTITY_TOKEN_FILE`). It needs `ec2:DescribeInstances`,
//! `ec2:DescribeVolumes`, `ec2:GetConsoleOutput` and, for the sealed pool,
//! `ec2:GetInstanceTpmEkPub`. The region is the `Provider`'s.
//!
//! Optional: `BANLIEUE_E2E_PROVIDER_NAMESPACE` (default `banlieue-system`),
//! `BANLIEUE_E2E_NAMESPACE` (default the `Provider`'s), `BANLIEUE_E2E_ZONES`
//! (narrows placement to those zones' failure domains; unset, any of the
//! `Provider`'s), `BANLIEUE_E2E_USER_DATA` (a user-data file containing
//! `BANLIEUE_E2E_MARKER`; the default is a Kairos cloud-config that writes
//! the marker to `/dev/kmsg`). Or `make ec2-e2e`.
//!
//! **A customer managed key.** When the `Provider` sets
//! `connection.ec2.kmsKeyId`, the run also checks every volume is encrypted
//! with that key (`DescribeVolumes`' `kmsKeyId`). Give the key's ARN in
//! `BANLIEUE_E2E_KMS_KEY_ARN` when `kmsKeyId` is a key ID or an alias.

mod common;

use std::time::Duration;

use banlieue_api::banlieue::VirtualMachine;
use banlieue_api::common::{MachineAddressType, PowerState, condition_types};
use banlieue_api::infrastructure::{EC2Machine, ec2_provider_id};
use banlieue_aws::tags::TAG_PROVIDER;
use banlieue_aws::types::InstanceState;
use common::{
    ENV_CLASS, Fixture, condition_true, hardening_violations, imds_endpoint, marker_line, optional,
    run_prefix, short, wait_for, wait_for_opt, xml_values,
};
use futures::FutureExt as _;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::ResourceExt;
use kube::api::{Api, DeleteParams, Patch, PatchParams, PostParams};
use serde_json::json;

/// Optional: the ARN of the `Provider`'s customer managed key, when
/// `connection.ec2.kmsKeyId` is a key ID or an alias.
const ENV_KMS_KEY_ARN: &str = "BANLIEUE_E2E_KMS_KEY_ARN";
const KMS_ARN_PREFIX: &str = "arn:aws:kms:";
const KMS_KEY_RESOURCE: &str = ":key/";

/// `RunInstances` to `GuestReady`: 144 to 156 s in the trial for unsealed
/// images, 413 s for a raw sealed one. Scheduling and the console's 30 s
/// refresh come on top.
const READY_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Scheduling and the create: the controller and the provider react to
/// watches, so this is seconds.
const CREATE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// The console refreshes about every 30 s; allow several refreshes.
const CONSOLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// `StopInstances` to `stopped`, or `StartInstances` to `running`, plus a
/// slow-poll reconcile.
const POWER_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Terminate, the finalizer, and the root volume's deletion.
const DELETE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_secs(5);
/// This suite's name, in the cost guard's failure.
const SUITE: &str = "e2e_machine";
/// This suite's run label: every object is named `e2e-ec2-vm-...`.
const RUN_LABEL: &str = "vm";

#[tokio::test]
#[ignore = "needs a cluster running banlieue and an AWS account: see the module docs"]
async fn a_virtual_machine_becomes_one_hardened_instance_and_leaves_nothing() {
    let fx = Fixture::load(ENV_CLASS, 0).await;
    fx.refuse_leftovers(SUITE, RUN_LABEL).await;
    let name = run_prefix(RUN_LABEL);
    let mut owner: Option<String> = None;

    let outcome = std::panic::AssertUnwindSafe(run(&fx, &name, &mut owner))
        .catch_unwind()
        .await;

    // Always remove what this run created, and check the account after.
    let _ = fx
        .api::<VirtualMachine>()
        .delete(&name, &DeleteParams::default())
        .await;
    let _ = fx
        .api::<ConfigMap>()
        .delete(&name, &DeleteParams::default())
        .await;
    let mut left = Vec::new();
    if let Some(uid) = &owner {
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

async fn run(fx: &Fixture, name: &str, owner: &mut Option<String>) {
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

    // --- the zone banlieue chose -----------------------------------------
    let fd = wait_for(
        POLL,
        "the VirtualMachine to be scheduled",
        CREATE_TIMEOUT,
        || async { Some(vms.get(name).await.ok()?.status?.scheduled?.failure_domain) },
    )
    .await;
    let zone = fx
        .zone_of(&fd)
        .unwrap_or_else(|| panic!("failure domain {fd} is not one of the Provider's"));
    if !fx.zones.is_empty() {
        assert!(
            fx.zones.contains(&zone),
            "placed in {zone}, outside {:?}",
            fx.zones
        );
    }

    // --- one instance, owned by the EC2Machine's UID ---------------------
    let (uid, instance_id) = wait_for(
        POLL,
        "the EC2Machine to hold an instance",
        CREATE_TIMEOUT,
        || async {
            let m = fx.machine_of(name).await?;
            Some((m.uid()?, m.status?.instance_id?))
        },
    )
    .await;
    *owner = Some(uid.clone());
    eprintln!(
        "  instance {} for owner {uid} in {zone}",
        short(&instance_id)
    );

    // --- GuestReady, the address, provisioned, mirrored -------------------
    let address = wait_for(
        POLL,
        "the VirtualMachine to mirror GuestReady, provisioned and an InternalIP",
        READY_TIMEOUT,
        || async {
            let st = vms.get(name).await.ok()?.status?;
            if !condition_true(&st.conditions, condition_types::GUEST_READY)
                || st.initialization.provisioned != Some(true)
            {
                return None;
            }
            st.addresses
                .iter()
                .find(|a| a.address_type == MachineAddressType::InternalIP)
                .map(|a| a.address.clone())
        },
    )
    .await;
    let machine: EC2Machine = fx.machine_of(name).await.expect("the EC2Machine");
    let mst = machine.status.clone().expect("EC2Machine status");
    assert_eq!(
        mst.initialization.provisioned,
        Some(true),
        "EC2Machine not provisioned"
    );
    assert!(
        condition_true(&mst.conditions, condition_types::GUEST_READY),
        "the VirtualMachine says GuestReady but its EC2Machine does not"
    );
    assert_eq!(
        machine.spec.zone, zone,
        "EC2Machine zone vs the scheduled failure domain"
    );
    assert_eq!(
        machine.spec.provider_id.as_deref(),
        Some(ec2_provider_id(&zone, &instance_id).as_str()),
        "spec.providerID"
    );
    assert!(
        mst.addresses.iter().any(|a| a.address == address),
        "the VirtualMachine's address {address} is not the EC2Machine's"
    );

    // --- the account agrees ------------------------------------------------
    let live = fx.observer.live_instances(&uid).await.expect("observer");
    assert_eq!(live.len(), 1, "instances owned by {uid}: {live:?}");
    let instance = &live[0];
    assert_eq!(
        instance.instance_id, instance_id,
        "the tagged instance is not status.instanceId"
    );
    assert_eq!(
        instance.zone_name, zone,
        "the instance runs outside the chosen zone"
    );
    assert_eq!(
        instance.private_ip.as_deref(),
        Some(address.as_str()),
        "private address"
    );
    assert_eq!(
        instance.tags.get(TAG_PROVIDER).map(String::as_str),
        Some(format!("{}.{}", fx.provider_namespace, fx.provider_name).as_str()),
        "the {TAG_PROVIDER} tag"
    );
    let raw = fx
        .observer
        .describe_raw(&instance_id)
        .await
        .expect("observer");
    assert_eq!(
        xml_values(&raw, "imageId").first(),
        Some(&machine.spec.image_id),
        "the instance does not run the EC2Machine's AMI"
    );
    assert_eq!(
        xml_values(&raw, "subnetId").first(),
        Some(&machine.spec.subnet_id),
        "the instance is not in the mapped subnet"
    );
    let groups = xml_values(&raw, "groupId");
    for sg in &machine.spec.security_group_ids {
        assert!(
            groups.contains(sg),
            "security group {} is not on the instance",
            short(sg)
        );
    }
    let volumes = fx.observer.volumes(&uid).await.expect("observer");
    assert!(
        !volumes.is_empty(),
        "no volume carries the owner tag: the leak check after delete would prove nothing"
    );
    let volumes_raw = fx.observer.volumes_raw(&uid).await.expect("observer");
    let bad = hardening_violations(&raw, &volumes_raw);
    assert!(
        bad.is_empty(),
        "ADR-0174 Decision 3 hardening: {}",
        bad.join("; ")
    );
    eprintln!(
        "  ok one hardened instance, {} tagged volume(s)",
        volumes.len()
    );
    if let Some(key) = expected_kms_key(fx) {
        let keys = xml_values(&volumes_raw, "kmsKeyId");
        assert!(
            !keys.is_empty() && keys.iter().all(|k| *k == key),
            "connection.ec2.kmsKeyId is set, but the volumes are encrypted with {keys:?}, \
             not the customer managed key"
        );
        eprintln!("  ok every volume encrypted with the customer managed key");
    }

    // --- IMDS off once the guest is ready ---------------------------------
    wait_for(POLL, "IMDS to be turned off", CREATE_TIMEOUT, || async {
        let m = fx.machine_of(name).await?;
        if !m.status?.imds_disabled {
            return None;
        }
        let raw = fx.observer.describe_raw(&instance_id).await.ok()?;
        (imds_endpoint(&raw).as_deref() == Some("disabled")).then_some(())
    })
    .await;

    // --- the guest applied its user data ----------------------------------
    let line = marker_line(name);
    wait_for(
        POLL,
        "the user-data marker on the serial console",
        CONSOLE_TIMEOUT,
        || async {
            fx.observer
                .console(&instance_id)
                .await
                .ok()?
                .contains(&line)
                .then_some(())
        },
    )
    .await;

    // --- power off, then on ------------------------------------------------
    set_power(fx, name, "PoweredOff").await;
    wait_power(
        fx,
        name,
        &uid,
        &instance_id,
        PowerState::PoweredOff,
        InstanceState::Stopped,
    )
    .await;
    set_power(fx, name, "PoweredOn").await;
    wait_power(
        fx,
        name,
        &uid,
        &instance_id,
        PowerState::PoweredOn,
        InstanceState::Running,
    )
    .await;

    // --- delete ------------------------------------------------------------
    vms.delete(name, &DeleteParams::default())
        .await
        .unwrap_or_else(|e| panic!("deleting VirtualMachine {name}: {e}"));
    let machine_name = machine.name_any();
    let machines: Api<EC2Machine> = Api::namespaced(
        fx.client.clone(),
        &machine.namespace().unwrap_or_else(|| fx.namespace.clone()),
    );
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
        "the owner had more than one instance over its life (a duplicate create): {ever:?}"
    );
    eprintln!("  ok deleted; nothing left in the account");
}

/// The key ARN the volumes must carry when the `Provider` names a customer
/// managed key: the key ARN itself, or [`ENV_KMS_KEY_ARN`] for a key ID or
/// an alias (`DescribeVolumes` reports the key's ARN, and resolving an
/// alias needs `kms:DescribeKey`, which the observer does not hold).
fn expected_kms_key(fx: &Fixture) -> Option<String> {
    let configured = fx
        .provider
        .spec
        .connection
        .ec2
        .as_ref()?
        .kms_key_id
        .clone()?;
    if let Some(arn) = optional(ENV_KMS_KEY_ARN) {
        return Some(arn);
    }
    assert!(
        configured.starts_with(KMS_ARN_PREFIX) && configured.contains(KMS_KEY_RESOURCE),
        "connection.ec2.kmsKeyId is {configured:?}, not a key ARN: set {ENV_KMS_KEY_ARN} to \
         the key's ARN"
    );
    Some(configured)
}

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

/// Wait until the EC2Machine, the VirtualMachine and the account all show
/// `power`, on the same single instance. Each was at the other state before
/// the patch, so none of this is satisfied by stale status.
async fn wait_power(
    fx: &Fixture,
    name: &str,
    uid: &str,
    instance_id: &str,
    power: PowerState,
    state: InstanceState,
) {
    let what = format!("{power:?} on the EC2Machine, the VirtualMachine and in the account");
    wait_for(POLL, &what, POWER_TIMEOUT, || {
        let power = power.clone();
        let state = state.clone();
        async move {
            let m = fx.machine_of(name).await?;
            if m.status?.observed_power_state != Some(power.clone()) {
                return None;
            }
            let v = fx.api::<VirtualMachine>().get(name).await.ok()?;
            if v.status?.observed_power_state != Some(power) {
                return None;
            }
            let live = fx.observer.live_instances(uid).await.ok()?;
            (live.len() == 1 && live[0].instance_id == instance_id && live[0].state == state)
                .then_some(())
        }
    })
    .await;
}
