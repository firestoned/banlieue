// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Roadmap 28 phase G: a macOS `VirtualMachine` on an EC2 Mac, end to end
//! against a real cluster and a real AWS account (ADR-0196).
//!
//! **Each new Dedicated Host bills at least 24 hours** (about US$23.50 for
//! `mac2-m2.metal`), whatever this suite does, and the power-off and
//! power-on step usually needs a second one while the first is scrubbed. So
//! it is never run in CI, and it needs `BANLIEUE_E2E_MAC_ACCEPT_COST=yes`.
//! Runs on the same day reuse the hosts the `Provider` still holds.
//!
//! | | Two hosts (default) | One host (`BANLIEUE_E2E_MAC_ONE_HOST=yes`) |
//! | --- | --- | --- |
//! | `maxHosts` | at least 2 | exactly 1 |
//! | Hosts, `mac2-m2.metal` | about US$47.00 | about US$23.50 |
//! | Duration | about 50 minutes | about 2 h 20 m, at worst about 5 h 20 m |
//! | `PoweredOn` | on a second host at once | waits for the first host's scrub |
//!
//! **On one host**, `maxHosts` 1 is what keeps banlieue from allocating a
//! second: the suite checks it at the start and again just before the
//! power-on. It then requires that the machine reported `HostScrubbing`
//! (1 h 39 m was seen; AWS says up to 4.5 hours) and that EC2 shows the same
//! Mac running on that same host. A host the `Provider` already holds is
//! reused, after its scrub if need be; it must hold no more than one. The
//! observer's credentials must outlive the run: give a web identity token
//! file that is kept fresh, not session keys that expire on the way.
//!
//! What it proves: banlieue gives the machine a host of the `Provider`'s and
//! launches **one** hardened instance on it; `GuestReady` turns `True` with
//! reason `InstanceReachable`, since a Mac has no console output; IMDS stays
//! on, since `ec2-macos-init` needs it on every boot; `PoweredOff` stops the
//! Mac and gives its host up; `PoweredOn` starts the same instance on a host
//! again; deleting the `VirtualMachine` leaves no instance or volume.
//!
//! What it does not check: that user data ran (only SSH can show that on a
//! Mac), and the release of the empty hosts, which AWS allows only 24 hours
//! after each allocation. The run prints the hosts it used: check that they
//! are released. The settings are `e2e_machine.rs`'s, with a macOS image and a class
//! mapped to a Mac type, `maxHosts` as above, and `provider-mac.json` on
//! the provider role. No `BANLIEUE_E2E_USER_DATA`: this suite sends none.
//!
//! ```sh
//! BANLIEUE_E2E_MAC_ACCEPT_COST=yes \
//! BANLIEUE_E2E_PROVIDER=ec2-mac \
//! BANLIEUE_E2E_IMAGE=macos-xcode \
//! BANLIEUE_E2E_CLASS=mac-m2 \
//!   make ec2-mac-e2e
//! ```
//!
//! Add `BANLIEUE_E2E_MAC_ONE_HOST=yes` for one host.

mod common;

use std::cell::Cell;
use std::time::{Duration, Instant};

use banlieue_api::banlieue::{Provider, VirtualMachine};
use banlieue_api::common::{PowerState, condition_types};
use banlieue_api::infrastructure::EC2Machine;
use banlieue_api::infrastructure::ec2_machine::host_conditions;
use banlieue_aws::instance::is_mac_type;
use banlieue_aws::types::InstanceState;
use banlieue_provider_ec2::reconciler::ec2machine::reasons;
use common::{
    ENV_CLASS, Fixture, condition_true, hardening_violations, imds_endpoint, optional, run_prefix,
    short, wait_for, wait_for_opt,
};
use futures::FutureExt as _;
use kube::ResourceExt;
use kube::api::{DeleteParams, Patch, PatchParams, PostParams};
use serde_json::json;

const ENV_ACCEPT_COST: &str = "BANLIEUE_E2E_MAC_ACCEPT_COST";
const ACCEPTED: &str = "yes";
/// Optional: run on one host, waiting for its scrub (module docs).
const ENV_ONE_HOST: &str = "BANLIEUE_E2E_MAC_ONE_HOST";
/// Two hosts: the first is scrubbed while the Mac is powered on again.
const MIN_MAX_HOSTS: u32 = 2;
/// With [`ENV_ONE_HOST`], exactly this: the cap is what keeps the power-on
/// from allocating, and billing, a second host.
const ONE_HOST: u32 = 1;
const POLL: Duration = Duration::from_secs(10);
/// A host, the launch, 6 to 20 minutes of boot and the status check.
const READY_TIMEOUT: Duration = Duration::from_secs(45 * 60);
const CREATE_TIMEOUT: Duration = Duration::from_secs(35 * 60);
/// A Mac took over 9 minutes from `stopping` to `stopped` (2026-12-28).
const STOP_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// A new host, or the wait for one, then the start.
const START_TIMEOUT: Duration = Duration::from_secs(45 * 60);
/// With [`ENV_ONE_HOST`], a create or a start behind a scrub, which AWS says
/// can take 4.5 hours, and then the launch itself.
const ONE_HOST_TIMEOUT: Duration = Duration::from_secs(330 * 60);
const DELETE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Long enough for the provider to have turned IMDS off, were it going to.
const SETTLE: Duration = Duration::from_secs(90);
const SUITE: &str = "e2e_mac";
/// Every object is named `e2e-ec2-mac-...`.
const RUN_LABEL: &str = "mac";

#[tokio::test]
#[ignore = "allocates Mac hosts that bill 24 hours each: see the module docs"]
async fn a_mac_runs_on_the_providers_hosts_and_leaves_no_instance() {
    assert_eq!(
        optional(ENV_ACCEPT_COST).as_deref(),
        Some(ACCEPTED),
        "each Mac host bills at least 24 hours: set {ENV_ACCEPT_COST}={ACCEPTED} to accept that"
    );
    let hosts = Hosts::from_setting(optional(ENV_ONE_HOST).as_deref()).unwrap_or_else(|e| {
        panic!("{e}");
    });
    let fx = Fixture::load(ENV_CLASS, 0).await;
    hosts
        .check_limit(max_hosts(&fx.provider))
        .unwrap_or_else(|e| panic!("{e}"));
    fx.refuse_leftovers(SUITE, RUN_LABEL).await;
    let name = run_prefix(RUN_LABEL);
    let mut owner: Option<String> = None;

    let outcome = std::panic::AssertUnwindSafe(run(&fx, hosts, &name, &mut owner))
        .catch_unwind()
        .await;

    // Always remove what this run created, and check the account after.
    let _ = fx
        .api::<VirtualMachine>()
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
    assert!(left.is_empty(), "left in the account: {}", left.join(", "));
}

/// How many hosts a run may use (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hosts {
    /// The default: the power-on takes a second host.
    Two,
    /// [`ENV_ONE_HOST`]: the power-on waits for the first host's scrub.
    One,
}

impl Hosts {
    /// From the value of [`ENV_ONE_HOST`]. Anything but `yes` or nothing is
    /// refused: read as the default, a misspelt one would buy a second host.
    fn from_setting(value: Option<&str>) -> Result<Self, String> {
        match value {
            None => Ok(Self::Two),
            Some(ACCEPTED) => Ok(Self::One),
            Some(other) => Err(format!(
                "{ENV_ONE_HOST} is {other:?}: set it to {ACCEPTED}, or leave it unset"
            )),
        }
    }

    /// Whether the `Provider`'s `maxHosts` fits this mode.
    fn check_limit(self, max: u32) -> Result<(), String> {
        match self {
            Self::Two if max < MIN_MAX_HOSTS => Err(format!(
                "maxHosts is {max}; this suite needs {MIN_MAX_HOSTS}"
            )),
            Self::One if max != ONE_HOST => Err(format!(
                "maxHosts is {max}; with {ENV_ONE_HOST} it must be {ONE_HOST}, or a second \
                 host could be allocated"
            )),
            _ => Ok(()),
        }
    }

    /// `usual`, or long enough for a scrub on one host.
    fn timeout(self, usual: Duration) -> Duration {
        match self {
            Self::Two => usual,
            Self::One => ONE_HOST_TIMEOUT,
        }
    }
}

fn max_hosts(provider: &Provider) -> u32 {
    provider
        .spec
        .connection
        .ec2
        .as_ref()
        .map_or(0, |e| e.max_hosts())
}

/// On one host, `maxHosts` read again: someone may have raised it since the
/// start, and the power-on would then allocate a second host.
async fn recheck_limit(fx: &Fixture, hosts: Hosts) {
    if hosts == Hosts::Two {
        return;
    }
    let providers: kube::Api<Provider> =
        kube::Api::namespaced(fx.client.clone(), &fx.provider_namespace);
    let provider = providers
        .get(&fx.provider_name)
        .await
        .unwrap_or_else(|e| panic!("reading the Provider before the power-on: {e}"));
    hosts
        .check_limit(max_hosts(&provider))
        .unwrap_or_else(|e| panic!("before the power-on: {e}"));
}

async fn run(fx: &Fixture, hosts: Hosts, name: &str, owner: &mut Option<String>) {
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
    let started = Instant::now();
    vms.create(&PostParams::default(), &vm)
        .await
        .unwrap_or_else(|e| panic!("creating VirtualMachine {name}: {e}"));

    // --- a host, then one instance on it ---------------------------------
    let (uid, instance_id, first_host) = wait_for(
        POLL,
        "the EC2Machine to hold a host and an instance",
        hosts.timeout(CREATE_TIMEOUT),
        || async {
            let m = fx.machine_of(name).await?;
            let uid = m.uid()?;
            let st = m.status?;
            Some((uid, st.instance_id?, st.host_id?))
        },
    )
    .await;
    *owner = Some(uid.clone());
    eprintln!(
        "  instance {} on host {first_host} after {:?}",
        short(&instance_id),
        started.elapsed()
    );

    // --- GuestReady from the status check, mirrored ----------------------
    wait_ready(fx, name).await;
    eprintln!(
        "  ok GuestReady (InstanceReachable) after {:?}",
        started.elapsed()
    );
    let machine: EC2Machine = fx.machine_of(name).await.expect("the EC2Machine");
    assert!(
        is_mac_type(&machine.spec.instance_type),
        "{} is not a Mac type",
        machine.spec.instance_type
    );
    let live = fx.observer.live_instances(&uid).await.expect("observer");
    assert_eq!(live.len(), 1, "instances owned by {uid}: {live:?}");
    assert_eq!(live[0].instance_id, instance_id);
    assert_eq!(
        live[0].host_id.as_deref(),
        Some(first_host.as_str()),
        "the instance is not on the host in status.hostID"
    );
    let raw = fx
        .observer
        .describe_raw(&instance_id)
        .await
        .expect("observer");
    let volumes = fx.observer.volumes_raw(&uid).await.expect("observer");
    let bad = hardening_violations(&raw, &volumes);
    assert!(
        bad.is_empty(),
        "ADR-0174 Decision 3 hardening: {}",
        bad.join("; ")
    );

    // --- IMDS stays on ----------------------------------------------------
    tokio::time::sleep(SETTLE).await;
    assert_imds_on(fx, name, &instance_id).await;

    // --- power off gives the host up -------------------------------------
    let at = Instant::now();
    set_power(fx, name, "PoweredOff").await;
    wait_for(
        POLL,
        "the Mac to stop and its host to be given up",
        STOP_TIMEOUT,
        || async {
            let st = fx.machine_of(name).await?.status?;
            let live = fx.observer.live_instances(&uid).await.ok()?;
            (st.observed_power_state == Some(PowerState::PoweredOff)
                && st.host_id.is_none()
                && live.len() == 1
                && live[0].state == InstanceState::Stopped)
                .then_some(())
        },
    )
    .await;
    eprintln!("  ok stopped, host given up, after {:?}", at.elapsed());

    // --- power on: the same instance on a host again ---------------------
    recheck_limit(fx, hosts).await;
    let at = Instant::now();
    let scrub_seen = Cell::new(false);
    set_power(fx, name, "PoweredOn").await;
    let second_host = wait_for(
        POLL,
        "the same Mac to run on a host again",
        hosts.timeout(START_TIMEOUT),
        || async {
            let st = fx.machine_of(name).await?.status?;
            if !scrub_seen.get()
                && st.conditions.iter().any(|c| {
                    c.type_ == host_conditions::HOST_ASSIGNED
                        && c.reason == host_conditions::REASON_SCRUBBING
                })
            {
                eprintln!("  ... HostScrubbing after {:?}", at.elapsed());
                scrub_seen.set(true);
            }
            let host = st.host_id?;
            // At once, not after hours: a second host is already billing.
            assert!(
                hosts == Hosts::Two || host == first_host,
                "a second host, {host}, was used beside {first_host}"
            );
            let live = fx.observer.live_instances(&uid).await.ok()?;
            (st.observed_power_state == Some(PowerState::PoweredOn)
                && live.len() == 1
                && live[0].instance_id == instance_id
                && live[0].state == InstanceState::Running
                && live[0].host_id.as_deref() == Some(host.as_str()))
            .then_some(host)
        },
    )
    .await;
    eprintln!(
        "  ok running on host {second_host} after {:?}",
        at.elapsed()
    );
    assert!(
        hosts == Hosts::Two || scrub_seen.get(),
        "the Mac came back on {second_host} without ever reporting {}",
        host_conditions::REASON_SCRUBBING
    );
    assert_imds_on(fx, name, &instance_id).await;

    // --- delete ------------------------------------------------------------
    vms.delete(name, &DeleteParams::default())
        .await
        .unwrap_or_else(|e| panic!("deleting VirtualMachine {name}: {e}"));
    wait_for(
        POLL,
        "the VirtualMachine gone, its instance terminated and its volume deleted",
        DELETE_TIMEOUT,
        || async {
            let gone = vms.get_opt(name).await.ok()?.is_none();
            (gone && fx.observer.leaks(&uid).await.ok()?.is_empty()).then_some(())
        },
    )
    .await;
    let ever = fx.observer.instances(&uid).await.expect("observer");
    assert_eq!(
        ever.len(),
        1,
        "more than one instance was created: {ever:?}"
    );
    let used = if second_host == first_host {
        first_host
    } else {
        format!("{first_host}, {second_host}")
    };
    eprintln!(
        "  ok deleted. STILL BILLING until banlieue releases them, 24 hours after each was \
         allocated: {used}"
    );
}

#[test]
fn the_one_host_setting_is_yes_or_nothing() {
    assert_eq!(Hosts::from_setting(None), Ok(Hosts::Two));
    assert_eq!(Hosts::from_setting(Some("yes")), Ok(Hosts::One));
    for other in ["true", "1", "YES", "no"] {
        assert!(Hosts::from_setting(Some(other)).is_err(), "{other}");
    }
}

#[test]
fn each_mode_takes_only_the_max_hosts_it_is_safe_with() {
    let ok = |hosts: Hosts, max: u32| hosts.check_limit(max).is_ok();
    assert!(!ok(Hosts::Two, 0) && !ok(Hosts::Two, 1));
    assert!(ok(Hosts::Two, 2) && ok(Hosts::Two, 3));
    assert!(!ok(Hosts::One, 0) && ok(Hosts::One, 1) && !ok(Hosts::One, 2));
}

#[test]
fn only_the_one_host_mode_waits_for_a_scrub() {
    for usual in [CREATE_TIMEOUT, START_TIMEOUT] {
        assert_eq!(Hosts::Two.timeout(usual), usual);
        assert_eq!(Hosts::One.timeout(usual), ONE_HOST_TIMEOUT);
    }
}

/// `GuestReady=True` on the `EC2Machine`, for a Mac's reason, and on the
/// `VirtualMachine`.
async fn wait_ready(fx: &Fixture, name: &str) {
    wait_for(
        POLL,
        "GuestReady (InstanceReachable) on the EC2Machine and the VirtualMachine",
        READY_TIMEOUT,
        || async {
            let m = fx.machine_of(name).await?.status?;
            let c = m
                .conditions
                .iter()
                .find(|c| c.type_ == condition_types::GUEST_READY && c.status == "True")?;
            assert_eq!(c.reason, reasons::INSTANCE_REACHABLE, "a Mac's reason");
            let vm = fx.api::<VirtualMachine>().get(name).await.ok()?.status?;
            condition_true(&vm.conditions, condition_types::GUEST_READY).then_some(())
        },
    )
    .await;
}

async fn assert_imds_on(fx: &Fixture, name: &str, instance_id: &str) {
    let st = fx
        .machine_of(name)
        .await
        .and_then(|m| m.status)
        .expect("EC2Machine status");
    assert!(!st.imds_disabled, "imdsDisabled is set on a Mac");
    let raw = fx
        .observer
        .describe_raw(instance_id)
        .await
        .expect("observer");
    assert_eq!(imds_endpoint(&raw).as_deref(), Some("enabled"));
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
