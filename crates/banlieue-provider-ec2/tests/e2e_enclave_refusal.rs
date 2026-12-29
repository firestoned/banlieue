// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Roadmap 27 phase F: what scheduling refuses for Nitro Enclaves, against
//! a real cluster and a real AWS account in a Canadian region (ADR-0187
//! Decision 2): `make ec2-enclave-refusal-e2e`.
//!
//! - `a_nitro_enclave_class_on_an_unsupported_type_is_never_placed`: a
//!   `VirtualMachine` of a `nitroEnclave` class that the `Provider` maps to
//!   an instance type without Nitro Enclaves (the class is in the zones'
//!   `vmClasses` but not their `enclaveVmClasses`) stays unscheduled with
//!   `Scheduled=False`, reason `NitroEnclavesUnsupported`.
//! - `an_enclave_image_on_a_class_without_an_enclave_is_never_placed`: a
//!   `VirtualMachine` of a class without `nitroEnclave` on a `VMImage` that
//!   declares an `enclaveImage` stays unscheduled with reason
//!   `EnclaveImageWithoutEnclave` (the EIF would never start).
//!
//! In both, the refusal must hold: for [`REFUSAL_HOLD`] the VM gets no
//! placement and no `EC2Machine`, and the account holds nothing named for
//! the run (the cost guard's query, run after the hold, is the proof that
//! nothing was created). The reasons are the scheduler's stable strings
//! (`banlieue-controller`, `reconciler/scheduler.rs`, `reasons::`).
//!
//! Placement is narrowed to `BANLIEUE_E2E_ZONES`, each of which must offer
//! the class (`vmClasses`): one of them that refuses for another reason would
//! make the compound refusal `NoFailureDomainMatched` instead. The class's
//! instance type must also run the image's architecture, for the same
//! reason.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=ec2-cc \
//! BANLIEUE_E2E_IMAGE=kairos-ec2 \
//! BANLIEUE_E2E_CLASS=ec2-small \
//! BANLIEUE_E2E_ENCLAVE_IMAGE=kairos-ec2-enclave \
//! BANLIEUE_E2E_ENCLAVE_UNSUPPORTED_CLASS=ec2-enclave-on-t3 \
//! BANLIEUE_E2E_ZONES=ca-central-1a \
//! AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_SESSION_TOKEN=... \
//!   cargo test -p banlieue-provider-ec2 --test e2e_enclave_refusal -- \
//!     --ignored --nocapture --test-threads=1
//! ```
//!
//! `BANLIEUE_E2E_CLASS` must not set `nitroEnclave`, and its type must run
//! the enclave image's architecture; `BANLIEUE_E2E_ENCLAVE_UNSUPPORTED_CLASS`
//! must set it and be mapped to a type without enclave support (a `t`
//! family type, for one), and must run `BANLIEUE_E2E_IMAGE`'s
//! architecture. The observer's credentials are as in `e2e_machine.rs`. The
//! `Provider`'s region must be `ca-central-1` or `ca-west-1`. Nothing is
//! created in the account; each VM is deleted at the end.

mod common;

use std::time::{Duration, Instant};

use banlieue_api::banlieue::provider::RAW_EC2_ENCLAVE_VM_CLASSES;
use banlieue_api::banlieue::{VMClass, VMImage, VirtualMachine};
use banlieue_api::common::condition_types;
use common::{
    ENV_CLASS, ENV_ENCLAVE_IMAGE, ENV_ENCLAVE_UNSUPPORTED_CLASS, ENV_IMAGE, Fixture,
    leftover_marker, refuse, require_canadian_region, run_prefix, wait_for, wait_for_opt,
};
use futures::FutureExt as _;
use kube::api::{Api, DeleteParams, PostParams};
use serde_json::json;

/// The scheduler's reason for a `nitroEnclave` class on a type that cannot
/// hold it (`reasons::NITRO_ENCLAVES_UNSUPPORTED`).
const NITRO_ENCLAVES_UNSUPPORTED: &str = "NitroEnclavesUnsupported";
/// The scheduler's reason for an `enclaveImage` on a class without
/// `nitroEnclave` (`reasons::ENCLAVE_IMAGE_WITHOUT_ENCLAVE`).
const ENCLAVE_IMAGE_WITHOUT_ENCLAVE: &str = "EnclaveImageWithoutEnclave";
/// The scheduler reacts to watches: a refusal is seconds away.
const REFUSAL_TIMEOUT: Duration = Duration::from_secs(3 * 60);
/// How long the refusal must hold: several reconciles, and long enough for
/// a create that slipped through to show in the account.
const REFUSAL_HOLD: Duration = Duration::from_secs(2 * 60);
const DELETE_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const POLL: Duration = Duration::from_secs(5);
const LIST_SEPARATOR: char = ',';
/// This suite's name, in the cost guard's failure.
const SUITE: &str = "e2e_enclave_refusal";

#[tokio::test]
#[ignore = "needs a cluster running banlieue and an AWS account in ca-central-1: see the module docs"]
async fn a_nitro_enclave_class_on_an_unsupported_type_is_never_placed() {
    let fx = Fixture::load_with(ENV_IMAGE, ENV_ENCLAVE_UNSUPPORTED_CLASS, 1).await;
    require_canadian_region(&fx.region());
    // A zone that lists the class under enclaveVmClasses would place it, and
    // a refusal elsewhere would prove nothing about the filter.
    for fd in &fx.failure_domains {
        let listed = fx
            .provider
            .status
            .as_ref()
            .and_then(|st| st.failure_domains.iter().find(|f| &f.name == fd))
            .and_then(|f| f.attributes.raw.get(RAW_EC2_ENCLAVE_VM_CLASSES))
            .is_some_and(|l| l.split(LIST_SEPARATOR).any(|c| c == fx.class));
        assert!(
            !listed,
            "failure domain {fd} lists VMClass {} in {RAW_EC2_ENCLAVE_VM_CLASSES}: map \
             {ENV_ENCLAVE_UNSUPPORTED_CLASS} to a type without Nitro Enclaves",
            fx.class
        );
    }
    refusal_case(&fx, "enclave-unsupported", NITRO_ENCLAVES_UNSUPPORTED).await;
}

#[tokio::test]
#[ignore = "needs a cluster running banlieue and an AWS account in ca-central-1: see the module docs"]
async fn an_enclave_image_on_a_class_without_an_enclave_is_never_placed() {
    let fx = Fixture::load_with(ENV_ENCLAVE_IMAGE, ENV_CLASS, 1).await;
    require_canadian_region(&fx.region());
    let class = Api::<VMClass>::all(fx.client.clone())
        .get(&fx.class)
        .await
        .unwrap_or_else(|e| panic!("VMClass {}: {e}", fx.class));
    assert!(
        class.spec.nitro_enclave.is_none(),
        "VMClass {} ({ENV_CLASS}) sets nitroEnclave: this case needs a class without one",
        fx.class
    );
    let image = Api::<VMImage>::all(fx.client.clone())
        .get(&fx.image)
        .await
        .unwrap_or_else(|e| panic!("VMImage {}: {e}", fx.image));
    assert!(
        image.spec.enclave_image.is_some(),
        "VMImage {} ({ENV_ENCLAVE_IMAGE}) declares no enclaveImage",
        fx.image
    );
    refusal_case(&fx, "enclave-image-only", ENCLAVE_IMAGE_WITHOUT_ENCLAVE).await;
}

/// Creates one VM, waits for the refusal `reason`, holds it, checks the
/// account, and deletes the VM whatever happened.
async fn refusal_case(fx: &Fixture, label: &str, reason: &str) {
    fx.refuse_leftovers(SUITE, label).await;
    let name = run_prefix(label);
    let outcome = std::panic::AssertUnwindSafe(refused(fx, &name, label, reason))
        .catch_unwind()
        .await;
    let vms = fx.api::<VirtualMachine>();
    let _ = vms.delete(&name, &DeleteParams::default()).await;
    let gone = wait_for_opt(
        POLL,
        "the refused VirtualMachine to be gone",
        DELETE_TIMEOUT,
        || async { vms.get_opt(&name).await.ok()?.is_none().then_some(()) },
    )
    .await;
    if let Err(payload) = outcome {
        std::panic::resume_unwind(payload);
    }
    assert!(gone.is_some(), "VirtualMachine {name} was not deleted");
}

async fn refused(fx: &Fixture, name: &str, label: &str, reason: &str) {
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
    vms.create(&PostParams::default(), &vm)
        .await
        .unwrap_or_else(|e| panic!("creating VirtualMachine {name}: {e}"));

    // A new object: no earlier status can satisfy this wait.
    let message = wait_for(
        POLL,
        &format!("Scheduled=False with reason {reason}"),
        REFUSAL_TIMEOUT,
        || async {
            let st = vms.get(name).await.ok()?.status?;
            assert!(
                st.scheduled.is_none(),
                "VirtualMachine {name} was placed on {:?}; it must be refused with {reason}",
                st.scheduled.map(|s| s.failure_domain)
            );
            let c = st
                .conditions
                .iter()
                .find(|c| c.type_ == condition_types::SCHEDULED)?;
            (c.status == "False" && c.reason == reason).then(|| c.message.clone())
        },
    )
    .await;
    eprintln!("  ok refused: {message}");

    let hold = Instant::now();
    while hold.elapsed() < REFUSAL_HOLD {
        let v = vms
            .get(name)
            .await
            .unwrap_or_else(|e| panic!("reading VirtualMachine {name}: {e}"));
        let st = v.status.unwrap_or_default();
        assert!(
            st.scheduled.is_none() && st.infrastructure_ref.is_none(),
            "VirtualMachine {name} was placed after its refusal: {:?} {:?}",
            st.scheduled.map(|s| s.failure_domain),
            st.infrastructure_ref.map(|r| r.name)
        );
        let still = st
            .conditions
            .iter()
            .find(|c| c.type_ == condition_types::SCHEDULED)
            .is_some_and(|c| c.status == "False" && c.reason == reason);
        assert!(still, "VirtualMachine {name} no longer reports {reason}");
        tokio::time::sleep(POLL).await;
    }
    assert!(
        fx.machine_of(name).await.is_none(),
        "an EC2Machine exists for the refused VirtualMachine {name}"
    );
    let found = fx
        .observer
        .leftovers(&fx.provider_tag(), label)
        .await
        .unwrap_or_else(|e| panic!("listing what the run created: {e}"));
    refuse(SUITE, &leftover_marker(&fx.provider_tag(), label), &found);
    eprintln!(
        "  ok the refusal held for {}s; nothing in the account",
        REFUSAL_HOLD.as_secs()
    );
}
