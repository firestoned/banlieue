// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A sealed EC2 root volume opens only with its own NitroTPM: the
//! cross-member negative test (roadmap 18 invariant 2, ADR-0167 Decision 4,
//! ADR-0088), as `make ch-sealing-isolation-e2e` is for Cloud Hypervisor.
//!
//! Every member of a sealed pool boots the same AMI, so every member's
//! `COS_PERSISTENT` has the same LUKS header UUID. That is harmless only if
//! each member's volume key is its own and sealed to its own NitroTPM. The
//! sealed pool suite shows members get distinct EKs; this one shows a sealed
//! disk **cannot** be opened under any other NitroTPM:
//!
//! 1. member A boots a `tpmEnabled` class from a sealing image through
//!    banlieue (`GuestReady`), and its console shows `/usr/local`
//!    (`COS_PERSISTENT`) mounted from a device-mapper device: unlocked;
//! 2. A is powered off through banlieue, and its root volume is copied
//!    (`CreateSnapshot`, then `RegisterImage` with `TpmSupport=v2.0`) into a
//!    new AMI. EC2 never copies NitroTPM state into a snapshot or an AMI;
//! 3. the copy boots through banlieue as a new machine, which gets a freshly
//!    made NitroTPM: it must never mount `COS_PERSISTENT` from a mapper
//!    device and never be `GuestReady`, and its console must show why:
//!    Kairos's unlock failure, the probe finding no unlocked partition, or
//!    (what EC2 shows, since a `quiet` Kairos initramfs writes to `tty1`) the
//!    kernel restarting boot after boot;
//! 4. A is powered on again with its own NitroTPM and unlocks, in a new boot:
//!    so step 3 failed because of the TPM, not because the copy was damaged.
//!
//! **The probe** is user data (applied in the same boot, ADR-0175 Decision
//! 6), so the image needs no test-only layer: a `boot` stage writes, at
//! kernel level 3 so it reaches `GetConsoleOutput`,
//! `banlieue-e2e-persistent <run> <boot id> <source of /usr/local>`.
//!
//! **Identities.** banlieue launches, stops, starts and terminates every
//! instance under its own role, as in production. The observer reads. Only
//! the copy needs writes no banlieue role holds (`CreateSnapshot`, and
//! `RegisterImage` from that snapshot), so they are the **actor**'s, a
//! test-only role holding
//! `deploy/provider-ec2/iam/e2e/sealing-isolation-actor.json`: it may
//! snapshot only volumes the `Provider` tagged, and delete only what carries
//! this run's `banlieue-e2e-run` tag.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=ec2-cc \
//! BANLIEUE_E2E_IMAGE=kairos-ec2-sealed \
//! BANLIEUE_E2E_TPM_CLASS=ec2-small-tpm \
//! BANLIEUE_E2E_ACTOR_ROLE_ARN=arn:aws:iam::111122223333:role/banlieue-e2e-actor \
//! AWS_ROLE_ARN=arn:aws:iam::111122223333:role/banlieue-e2e-observer \
//! AWS_WEB_IDENTITY_TOKEN_FILE=<token> \
//!   cargo test -p banlieue-provider-ec2 --test e2e_sealing_isolation -- \
//!     --ignored --nocapture --test-threads=1
//! ```
//!
//! Or `make ec2-sealing-isolation-e2e`. `BANLIEUE_E2E_IMAGE` must seal
//! `COS_PERSISTENT` on first boot (`spec.firstBootSealing`) and be published
//! with `TpmSupport=v2.0`. The actor uses the observer's token file unless
//! `BANLIEUE_E2E_ACTOR_TOKEN_FILE` is set. Everything the run creates is
//! named with a unique prefix and removed, including after a failure; the
//! run fails if the account still holds any of it.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use banlieue_api::banlieue::{Architecture, VMImage, VirtualMachine};
use banlieue_api::common::condition_types;
use banlieue_aws::publish::{
    Ec2ImageApi as _, ImageArchitecture, RegisterImageRequest, SnapshotState,
};
use banlieue_aws::tags::{TAG_NAME, TAG_PROVIDER};
use banlieue_aws::types::InstanceState;
use common::{
    Actor, ENV_TPM_CLASS, Fixture, TAG_E2E_RUN, condition_true, refuse, run_pattern, run_prefix,
    short, wait_for, wait_for_opt,
};
use futures::FutureExt as _;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::ResourceExt;
use kube::api::{Api, DeleteParams, Patch, PatchParams, PostParams};
use serde_json::json;

/// A sealed first boot from a pre-laid image took 50 to 145 s live.
const READY_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const POWER_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// An 8 to 10 GiB snapshot, then the AMI.
const COPY_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How long the copy is watched once it runs: several times a sealed
/// member's whole first boot.
const COPY_WATCH: Duration = Duration::from_secs(8 * 60);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_secs(5);
const CONSOLE_POLL: Duration = Duration::from_secs(15);

const PROBE_TAG: &str = "banlieue-e2e-persistent";
/// Where Kairos mounts `COS_PERSISTENT`.
const PERSISTENT_MOUNT: &str = "/usr/local";
/// Sources that mean "opened through dm-crypt".
const MAPPER_PREFIXES: [&str; 2] = ["/dev/mapper/", "/dev/dm-"];
/// What Kairos prints when a sealed partition does not open (found under
/// QEMU and swtpm, 2026-11-07; matched loosely, lowercase).
const UNLOCK_FAILURES: [&str; 2] = ["failed to unlock", "passphrase does not match"];
/// The kernel's line when it reboots.
const KERNEL_RESTART: &str = "reboot: Restarting system";
/// Restarts that make a loop rather than one reboot.
const MIN_BOOT_LOOP_RESTARTS: usize = 2;
const USER_DATA_KEY: &str = "user-data";
/// Reasons the controller gives a VM it will never place.
const REFUSALS: [&str; 3] = [
    "ImageClassMismatch",
    "AmiTpmUnsupported",
    "NitroTpmUnsupported",
];
const EC2_PROVIDER_CLASS: &str = "ec2";
/// This suite's name, in the cost guard's failure.
const SUITE: &str = "e2e_sealing_isolation";
/// This suite's run label: every object is named, and every AMI and
/// snapshot tagged, `e2e-ec2-isolation-...`.
const RUN_LABEL: &str = "isolation";

#[tokio::test]
#[ignore = "needs a cluster running banlieue, an AWS account with NitroTPM and the actor role: see the module docs"]
async fn a_sealed_volume_does_not_unlock_under_another_nitrotpm() {
    let fx = Fixture::load(ENV_TPM_CLASS, 0).await;
    let region = fx
        .provider
        .spec
        .connection
        .ec2
        .as_ref()
        .map(|c| c.region.clone())
        .expect("connection.ec2");
    let actor = Actor::new(&region);
    // ADR-0158 Decision 8: the instances and volumes, then the actor's own
    // AMIs and snapshots, an earlier run left. Nothing is created first.
    fx.refuse_leftovers(SUITE, RUN_LABEL).await;
    let copies = actor
        .leftovers(RUN_LABEL)
        .await
        .unwrap_or_else(|e| panic!("{SUITE}: listing what an earlier run left: {e}"));
    refuse(
        SUITE,
        &format!("{TAG_E2E_RUN}={}", run_pattern(RUN_LABEL)),
        &copies,
    );
    let prefix = run_prefix(RUN_LABEL);
    let mut run = Run::default();

    let outcome = std::panic::AssertUnwindSafe(case(&fx, &actor, &prefix, &mut run))
        .catch_unwind()
        .await;
    let left = teardown(&fx, &actor, &prefix, &run).await;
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

/// What the run made, for the teardown.
#[derive(Default)]
struct Run {
    owners: Vec<String>,
    snapshot_id: Option<String>,
    image_id: Option<String>,
}

/// One probe line: the boot it came from and what `/usr/local` was.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Probe {
    boot_id: String,
    source: String,
}

impl Probe {
    fn unlocked(&self) -> bool {
        MAPPER_PREFIXES.iter().any(|p| self.source.starts_with(p))
    }
}

/// Every probe line for `marker` on a console, oldest first.
fn probes(console: &str, marker: &str) -> Vec<Probe> {
    let needle = format!("{PROBE_TAG} {marker} ");
    console
        .lines()
        .filter_map(|line| {
            let rest = &line[line.find(&needle)? + needle.len()..];
            let mut words = rest.split_whitespace();
            Some(Probe {
                boot_id: words.next()?.to_string(),
                source: words.next()?.to_string(),
            })
        })
        .collect()
}

/// The kernel's restarts on a console. Kairos v4 boots `quiet` and its
/// initramfs writes to the last `console=` (`tty1`), so a copy that cannot
/// unlock shows on the serial console only as boots that end in a restart
/// (seen live 2026-12-01: about 121 s into every boot). A restart is the
/// kernel running and giving up, so a guest that never booted cannot show it.
fn boot_loop_restarts(console: &str) -> usize {
    console.matches(KERNEL_RESTART).count()
}

fn unlock_failure(console: &str) -> Option<String> {
    console
        .lines()
        .find(|l| {
            let lower = l.to_lowercase();
            UNLOCK_FAILURES.iter().any(|f| lower.contains(f))
        })
        .map(|l| l.trim().to_string())
}

fn probe_user_data(marker: &str) -> String {
    format!(
        "#cloud-config\nstages:\n  boot:\n    - name: banlieue e2e persistent probe\n      \
         if: \"[ -f /run/cos/active_mode ] || [ -f /run/cos/passive_mode ]\"\n      \
         commands:\n        - echo \"<3>{PROBE_TAG} {marker} $(cat /proc/sys/kernel/random/boot_id) \
         $(findmnt -no SOURCE {PERSISTENT_MOUNT} || echo none)\" > /dev/kmsg\n"
    )
}

async fn make_probe(fx: &Fixture, name: &str) {
    let cm: ConfigMap = serde_json::from_value(json!({
        "metadata": { "name": name },
        "data": { USER_DATA_KEY: probe_user_data(name) },
    }))
    .expect("user-data ConfigMap");
    fx.api::<ConfigMap>()
        .create(&PostParams::default(), &cm)
        .await
        .unwrap_or_else(|e| panic!("creating ConfigMap {name}: {e}"));
}

async fn make_vm(fx: &Fixture, name: &str, image: &str) {
    make_probe(fx, name).await;
    let vm: VirtualMachine = serde_json::from_value(json!({
        "apiVersion": "banlieue.io/v1alpha1",
        "kind": "VirtualMachine",
        "metadata": { "name": name },
        "spec": {
            "classRef": { "name": fx.class },
            "imageRef": { "name": image },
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

async fn set_power(fx: &Fixture, name: &str, state: &str) {
    fx.api::<VirtualMachine>()
        .patch(
            name,
            &PatchParams::default(),
            &Patch::Merge(json!({ "spec": { "desiredPowerState": state } })),
        )
        .await
        .unwrap_or_else(|e| panic!("setting desiredPowerState {state} on {name}: {e}"));
}

/// The machine's UID and instance, once it has one.
async fn instance_of(fx: &Fixture, name: &str) -> (String, String) {
    wait_for(
        POLL,
        &format!("{name}'s EC2Machine to hold an instance"),
        READY_TIMEOUT,
        || async {
            // A VM the controller refuses never gets a machine: fail now,
            // naming why, rather than at the timeout.
            if let Some(st) = fx
                .api::<VirtualMachine>()
                .get(name)
                .await
                .ok()
                .and_then(|v| v.status)
            {
                let refused = st
                    .conditions
                    .iter()
                    .find(|c| c.status == "False" && REFUSALS.contains(&c.reason.as_str()));
                assert!(
                    refused.is_none(),
                    "VirtualMachine {name} was refused: {refused:?}"
                );
            }
            let m = fx.machine_of(name).await?;
            Some((m.uid()?, m.status?.instance_id?))
        },
    )
    .await
}

/// Both EK public keys of a running instance, waiting out EC2's brief
/// not-found after `running`.
async fn ek_of(fx: &Fixture, instance_id: &str, what: &str) -> Vec<String> {
    wait_for(POLL, what, POWER_TIMEOUT, || async {
        fx.observer.ek_pems(instance_id).await.ok()
    })
    .await
}

async fn instance_state(fx: &Fixture, uid: &str, instance_id: &str) -> Option<InstanceState> {
    fx.observer
        .instances(uid)
        .await
        .ok()?
        .into_iter()
        .find(|i| i.instance_id == instance_id)
        .map(|i| i.state)
}

/// The newest probe of `marker` on `instance_id`'s console that is not from
/// a boot in `seen`.
async fn new_probe(
    fx: &Fixture,
    instance_id: &str,
    marker: &str,
    seen: &[String],
    what: &str,
) -> Probe {
    wait_for(CONSOLE_POLL, what, READY_TIMEOUT, || async {
        let console = fx.observer.console(instance_id).await.ok()?;
        probes(&console, marker)
            .into_iter()
            .rev()
            .find(|p| !seen.contains(&p.boot_id))
    })
    .await
}

async fn case(fx: &Fixture, actor: &Actor, prefix: &str, run: &mut Run) {
    let vms = fx.api::<VirtualMachine>();
    let source = Api::<VMImage>::all(fx.client.clone())
        .get(&fx.image)
        .await
        .unwrap_or_else(|e| panic!("VMImage {}: {e}", fx.image));
    assert!(
        source.spec.first_boot_sealing.is_some(),
        "VMImage {} does not seal on first boot (spec.firstBootSealing): nothing to isolate",
        fx.image
    );

    // --- 1. member A seals and unlocks with its own NitroTPM --------------
    let a = format!("{prefix}-a");
    make_vm(fx, &a, &fx.image).await;
    let (a_uid, a_instance) = instance_of(fx, &a).await;
    run.owners.push(a_uid.clone());
    wait_for(POLL, "A to be GuestReady", READY_TIMEOUT, || async {
        let st = vms.get(&a).await.ok()?.status?;
        condition_true(&st.conditions, condition_types::GUEST_READY).then_some(())
    })
    .await;
    let first = new_probe(fx, &a_instance, &a, &[], "A's persistent probe").await;
    assert!(
        first.unlocked(),
        "A booted from a sealing image with its own NitroTPM, but {PERSISTENT_MOUNT} is \
         {} (not dm-crypt): the image did not seal, so isolation proves nothing",
        first.source
    );
    eprintln!("  ok A unlocked COS_PERSISTENT ({})", first.source);

    // A's EK, read while it runs (EC2 can answer not-found for a moment
    // after `running`, ADR-0167 Decision 1, so it is waited for).
    let a_ek = ek_of(fx, &a_instance, "A's NitroTPM EK").await;
    let machine = fx.machine_of(&a).await.expect("A's EC2Machine");
    let root_device = machine.spec.root_device_name.clone();
    let zone = machine.spec.zone.clone();

    // --- 2. A off, its root volume copied into an AMI ---------------------
    set_power(fx, &a, "PoweredOff").await;
    wait_for(
        POLL,
        "A's instance to be stopped",
        POWER_TIMEOUT,
        || async {
            (instance_state(fx, &a_uid, &a_instance).await? == InstanceState::Stopped).then_some(())
        },
    )
    .await;
    let volumes = fx.observer.volumes(&a_uid).await.expect("observer");
    assert_eq!(volumes.len(), 1, "A owns {volumes:?}, not one root volume");

    let provider_tag = format!("{}.{}", fx.provider_namespace, fx.provider_name);
    let tags = BTreeMap::from([
        (TAG_NAME.to_string(), format!("{prefix}-copy")),
        (TAG_PROVIDER.to_string(), provider_tag),
        (TAG_E2E_RUN.to_string(), prefix.to_string()),
    ]);
    let copy_start = Instant::now();
    let request = banlieue_aws::publish::create_snapshot(
        &volumes[0],
        "banlieue e2e: a sealed member's root volume, for the isolation test",
        &tags,
    )
    .expect("CreateSnapshot request");
    let body = actor
        .ec2
        .send(&request)
        .await
        .unwrap_or_else(|e| panic!("CreateSnapshot of A's root volume: {e}"));
    let snapshot_id = banlieue_aws::publish::parse_create_snapshot(&body).expect("snapshot ID");
    run.snapshot_id = Some(snapshot_id.clone());
    wait_for(POLL, "the snapshot to complete", COPY_TIMEOUT, || async {
        let snaps = actor
            .ec2
            .find_snapshots_by_tag(TAG_E2E_RUN, prefix)
            .await
            .ok()?;
        let s = snaps.into_iter().find(|s| s.snapshot_id == snapshot_id)?;
        assert_ne!(s.state, SnapshotState::Error, "the snapshot failed");
        (s.state == SnapshotState::Completed).then_some(())
    })
    .await;
    let image_id = actor
        .ec2
        .register_image(&RegisterImageRequest {
            name: format!("{prefix}-copy"),
            description: "banlieue e2e: copy of a sealed member, for the isolation test".into(),
            snapshot_id: snapshot_id.clone(),
            // The copy is the member's own disk: the source image's
            // architecture, amd64 or arm64 (Graviton).
            architecture: match source.spec.architecture {
                Architecture::Amd64 => ImageArchitecture::X86_64,
                Architecture::Arm64 => ImageArchitecture::Arm64,
            },
            root_device_name: root_device,
            root_volume_gib: None,
            tpm_v2: true,
            tags: tags.clone(),
        })
        .await
        .unwrap_or_else(|e| panic!("RegisterImage from the snapshot: {e}"));
    run.image_id = Some(image_id.clone());
    wait_for(
        POLL,
        "the copy AMI to be available",
        COPY_TIMEOUT,
        || async {
            actor
                .ec2
                .find_images_by_tag(TAG_E2E_RUN, prefix)
                .await
                .ok()?
                .into_iter()
                .find(|i| i.image_id == image_id)?
                .is_available()
                .then_some(())
        },
    )
    .await;
    eprintln!(
        "  ok A's volume copied to {} ({}s)",
        short(&image_id),
        copy_start.elapsed().as_secs()
    );

    // --- 3. the copy boots with a new NitroTPM and must not unlock --------
    let copy_image = format!("{prefix}-copy");
    let vmimage: VMImage = serde_json::from_value(json!({
        "apiVersion": "banlieue.io/v1alpha1",
        "kind": "VMImage",
        "metadata": { "name": copy_image },
        "spec": {
            "osFamily": source.spec.os_family,
            "osDistribution": source.spec.os_distribution,
            "osVersion": source.spec.os_version,
            "architecture": source.spec.architecture,
            "guestAgent": source.spec.guest_agent,
            // A tpmEnabled class pairs only with an image that declares
            // first-boot sealing (ADR-0048, ADR-0088). The copy is the
            // sealed disk itself, and a Template-only image is never built.
            "firstBootSealing": source.spec.first_boot_sealing,
            "sources": [
                { "providerClass": EC2_PROVIDER_CLASS, "kind": "Template", "ref": image_id }
            ]
        }
    }))
    .expect("VMImage JSON");
    let images = Api::<VMImage>::all(fx.client.clone());
    images
        .create(&PostParams::default(), &vmimage)
        .await
        .unwrap_or_else(|e| panic!("creating VMImage {copy_image}: {e}"));
    wait_for(
        POLL,
        "the copy VMImage to be ready",
        POWER_TIMEOUT,
        || async {
            images
                .get(&copy_image)
                .await
                .ok()?
                .status?
                .per_provider
                .iter()
                .any(|r| r.provider_name == fx.provider_name && r.ready)
                .then_some(())
        },
    )
    .await;

    let b = format!("{prefix}-b");
    make_vm(fx, &b, &copy_image).await;
    let (b_uid, b_instance) = instance_of(fx, &b).await;
    run.owners.push(b_uid.clone());
    wait_for(
        POLL,
        "the copy's instance to run",
        POWER_TIMEOUT,
        || async {
            (instance_state(fx, &b_uid, &b_instance).await? == InstanceState::Running).then_some(())
        },
    )
    .await;
    let b_ek = ek_of(fx, &b_instance, "the copy's NitroTPM EK").await;
    assert!(
        b_ek.iter().all(|k| !a_ek.contains(k)),
        "the copy's NitroTPM has A's EK: the test would prove nothing"
    );
    eprintln!(
        "  watching the copy {} in {zone} for {}s",
        short(&b_instance),
        COPY_WATCH.as_secs()
    );
    let watch = Instant::now();
    let mut evidence: Option<String> = None;
    while watch.elapsed() < COPY_WATCH {
        let st = vms.get(&b).await.ok().and_then(|v| v.status);
        assert!(
            !st.is_some_and(|s| condition_true(&s.conditions, condition_types::GUEST_READY)),
            "ISOLATION BROKEN: the copy of A's sealed volume is GuestReady under another NitroTPM"
        );
        if let Ok(console) = fx.observer.console(&b_instance).await {
            for p in probes(&console, &b) {
                assert!(
                    !p.unlocked(),
                    "ISOLATION BROKEN: the copy mounted {PERSISTENT_MOUNT} from {} under \
                     another NitroTPM",
                    p.source
                );
                evidence.get_or_insert_with(|| {
                    format!("the probe found {PERSISTENT_MOUNT} on {}", p.source)
                });
            }
            if let Some(line) = unlock_failure(&console) {
                evidence = Some(format!("Kairos: {line}"));
            } else if evidence.is_none() {
                let restarts = boot_loop_restarts(&console);
                if restarts >= MIN_BOOT_LOOP_RESTARTS {
                    evidence = Some(format!(
                        "a boot loop: the kernel restarted {restarts} times without the \
                         probe ever running"
                    ));
                }
            }
        }
        tokio::time::sleep(CONSOLE_POLL).await;
    }
    let evidence = evidence.unwrap_or_else(|| {
        panic!(
            "the copy was neither GuestReady nor unlocked for {}s, but its console never said \
             why (no unlock failure, no probe line, no boot loop): a guest that never booted \
             would pass the same way",
            COPY_WATCH.as_secs()
        )
    });
    eprintln!("  ok the copy did not unlock under a new NitroTPM: {evidence}");

    // --- 4. A, with its own NitroTPM, still unlocks -----------------------
    set_power(fx, &a, "PoweredOn").await;
    let second = new_probe(
        fx,
        &a_instance,
        &a,
        std::slice::from_ref(&first.boot_id),
        "A's probe from a new boot",
    )
    .await;
    assert!(
        second.unlocked(),
        "A no longer unlocks with its own NitroTPM ({}): the copy's failure is not shown to \
         be the TPM's",
        second.source
    );
    eprintln!(
        "  ok A unlocked again with its own NitroTPM ({})",
        second.source
    );
    eprintln!(
        "\n  RESULT ec2 sealing isolation: copy refused ({evidence}); A unlocks before and after\n"
    );
}

/// Remove this run's objects and the copy, then report what the account
/// still holds.
async fn teardown(fx: &Fixture, actor: &Actor, prefix: &str, run: &Run) -> Vec<String> {
    eprintln!("  tearing down {prefix}");
    let vms = fx.api::<VirtualMachine>();
    let names = [format!("{prefix}-a"), format!("{prefix}-b")];
    for name in &names {
        let _ = vms.delete(name, &DeleteParams::background()).await;
        let _ = fx
            .api::<ConfigMap>()
            .delete(name, &DeleteParams::default())
            .await;
    }
    let mut left = Vec::new();
    for uid in &run.owners {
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
    // The copy's VM is gone, so its VMImage and AMI can go.
    let _ = Api::<VMImage>::all(fx.client.clone())
        .delete(&format!("{prefix}-copy"), &DeleteParams::background())
        .await;
    // Everything the actor made carries the run tag, recorded or not.
    let images: BTreeSet<String> = actor
        .ec2
        .find_images_by_tag(TAG_E2E_RUN, prefix)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|i| i.image_id)
        .chain(run.image_id.clone())
        .collect();
    for i in &images {
        if let Err(e) = actor.ec2.deregister_image(i).await {
            left.push(format!("AMI {}: {e}", short(i)));
        }
    }
    let snaps: BTreeSet<String> = actor
        .ec2
        .find_snapshots_by_tag(TAG_E2E_RUN, prefix)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.snapshot_id)
        .chain(run.snapshot_id.clone())
        .collect();
    for s in &snaps {
        if let Err(e) = actor.ec2.delete_snapshot(s).await {
            left.push(format!("snapshot {}: {e}", short(s)));
        }
    }
    let remaining = actor
        .ec2
        .find_snapshots_by_tag(TAG_E2E_RUN, prefix)
        .await
        .map(|v| v.len())
        .unwrap_or_default()
        + actor
            .ec2
            .find_images_by_tag(TAG_E2E_RUN, prefix)
            .await
            .map(|v| v.len())
            .unwrap_or_default();
    if remaining > 0 {
        left.push(format!(
            "{remaining} snapshot(s) or AMI(s) tagged {TAG_E2E_RUN}={prefix}"
        ));
    }
    left
}
