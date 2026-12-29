// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Roadmap 27's stop condition for one machine, end to end against a real
//! cluster and a real AWS account in a Canadian region (ADR-0187,
//! ADR-0197): `make ec2-enclave-e2e`.
//!
//! A `VirtualMachine` whose `VMClass` sets `nitroEnclave` and whose
//! `VMImage` declares a measured `enclaveImage`, scheduled onto an `ec2`
//! `Provider`:
//!
//! 1. becomes **one** hardened instance with enclaves enabled (EC2 says so,
//!    and so do `EC2Machine.status`, the `VirtualMachine` and the
//!    `EC2Machine.spec.nitroEnclave` request, whose `imageSha256` is the
//!    `VMImage`'s measured `eifSha256`); the guest applies the user part of
//!    the envelope (the user-data marker reaches the console), reports
//!    `GuestReady`, and `EnclaveRunning` is `True`, read from its own
//!    console line;
//! 2. an **attestation document** produced inside the enclave verifies
//!    against the pinned AWS Nitro Enclaves root (certificate chain on
//!    aws-lc-rs, ES384 COSE signature on aws-lc-rs) and carries PCR0, PCR1
//!    and PCR2 equal to `VMImage.status.enclaveMeasurements`, none of them
//!    zero (a debug enclave's are);
//! 3. a **KMS key** whose policy is banlieue's own template,
//!    `deploy/provider-ec2/iam/setup/kms-enclave-key-policy.json`, rendered
//!    with that PCR0 (`kms:RecipientAttestation:ImageSha384`, which is
//!    PCR0) decrypts for the enclave: `Decrypt` with the enclave's document
//!    as `Recipient` returns `CiphertextForRecipient`, enveloped to the key
//!    only the enclave holds, and no plaintext. The same principal without
//!    the enclave (the parent's position: no attestation) is refused, and
//!    once the policy names a PCR0 one digit off the enclave is refused too.
//!    The key is scheduled for deletion (KMS's 7-day minimum) in teardown;
//! 4. deleting the `VirtualMachine` terminates the instance and leaves no
//!    volume; the owner had one instance over its life.
//!
//! **Identities.** banlieue launches and terminates the instance under its
//! own role, as in production. The observer only reads (as in
//! `e2e_machine.rs`). The KMS key is the **actor**'s
//! (`BANLIEUE_E2E_ACTOR_ROLE_ARN`, as in `e2e_sealing_isolation.rs`), a
//! test-only role: it creates the key with the run's `banlieue-e2e-run`
//! tag and an alias `alias/e2e-ec2-enclave-...`, encrypts, replaces the
//! policy and schedules the deletion. Its IAM policy is
//! `deploy/provider-ec2/iam/e2e/enclave-kms-actor.json`, which reaches no
//! existing key: what it does with its own key, a statement the suite adds
//! to that key's policy allows (`with_actor_statement`). The **consumer** that decrypts is
//! `BANLIEUE_E2E_ENCLAVE_CONSUMER_ROLE_ARN` (default: the actor); the
//! template's statement names it, so it needs no IAM grant of its own. No
//! banlieue identity touches KMS.
//!
//! **The test enclave image.** banlieue starts an EIF; what runs inside is
//! the image owner's (ADR-0187 Decision 5), and banlieue ships no test
//! application. `BANLIEUE_E2E_ENCLAVE_IMAGE` names a `VMImage` whose
//! `spec.enclaveImage` is an EIF built for this suite, and whose AMI
//! carries a parent-side relay, and the pair must:
//!
//! - inside the enclave, after boot, generate an RSA key pair (2048 to 4096
//!   bits; KMS's recipient wrap is `RSAES_OAEP_SHA_256`), request an
//!   attestation document from the Nitro Secure Module
//!   (`/dev/nsm`, `Attestation` with `public_key` set to the key's
//!   SubjectPublicKeyInfo DER; `user_data` and `nonce` optional), and send
//!   it to the parent over vsock (CID 3, any port but the heartbeat's
//!   9000); request and send a **fresh** document at least every 60 s for
//!   as long as the enclave runs (KMS judges a document's age, so the suite
//!   uses only one under four minutes old);
//! - on the parent, relay what the enclave sends, as whole lines, to the
//!   serial console `/dev/ttyS0` (never `/dev/console`, which is `tty1` on
//!   Hadron), in the format `tests/common/nitro.rs` documents:
//!   `banlieue-e2e-enclave attestation <seq> <index>/<count> <base64>`,
//!   lines of at most about 1 KiB, a new `<seq>` per document; and
//!   `banlieue-e2e-enclave error <text>` when the application fails, which
//!   fails the suite at once with that text. `nitro::attestation_lines` is
//!   the reference encoder. The relay is the test image's (a unit in the
//!   AMI, or started from `BANLIEUE_E2E_USER_DATA`), not banlieue's.
//!
//! The document never needs credentials or network inside the enclave: the
//! suite makes the KMS call itself with the enclave's document as
//! `Recipient`, which is what an enclave's own `Decrypt` sends.
//!
//! ```sh
//! export KUBECONFIG=~/.kube/<cluster>.yaml   # or BANLIEUE_E2E_KUBE_CONTEXT=<context>
//! BANLIEUE_E2E_PROVIDER=ec2-cc \
//! BANLIEUE_E2E_ENCLAVE_IMAGE=kairos-ec2-enclave-e2e \
//! BANLIEUE_E2E_ENCLAVE_CLASS=ec2-enclave-small \
//! BANLIEUE_E2E_ACTOR_ROLE_ARN=arn:aws:iam::123456789012:role/banlieue-e2e-actor \
//! AWS_ROLE_ARN=arn:aws:iam::123456789012:role/banlieue-e2e-observer \
//! AWS_WEB_IDENTITY_TOKEN_FILE=<token> \
//!   cargo test -p banlieue-provider-ec2 --test e2e_enclave -- \
//!     --ignored --nocapture --test-threads=1
//! ```
//!
//! Or `make ec2-enclave-e2e`. Optional: `BANLIEUE_E2E_ENCLAVE_CONSUMER_ROLE_ARN`,
//! `BANLIEUE_E2E_ACTOR_TOKEN_FILE` (default the observer's token file, used
//! for the consumer too), `BANLIEUE_E2E_ZONES`, `BANLIEUE_E2E_USER_DATA`
//! (must contain `BANLIEUE_E2E_MARKER`; the default is a Kairos
//! cloud-config writing the marker to `/dev/kmsg`), and the namespace
//! settings of `e2e_machine.rs`. The `Provider`'s region must be
//! `ca-central-1` or `ca-west-1`. Everything the run creates is named with
//! a unique prefix and removed (the key scheduled for deletion), including
//! after a failure; a run fails at the start if an earlier run left an
//! instance, a volume or a key not pending deletion.

mod common;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use banlieue_api::banlieue::{VMClass, VMImage, VirtualMachine};
use banlieue_api::common::{condition_reasons, condition_types};
use banlieue_api::infrastructure::{EC2Machine, ec2_provider_id};
use banlieue_aws::types::InstanceState;
use banlieue_cloud::leftovers::Leftover;
use banlieue_provider_ec2::enclave_console::{EnclaveReport, latest_enclave_report};
use common::nitro::{
    AWS_NITRO_ROOT_SHA256_HEX, AttestationDoc, AttestationError, KMS_ALIAS_PREFIX,
    KMS_PENDING_DELETION, Kms, KmsError, PCR_BYTES, attestation_documents, enclave_errors,
    other_pcr, render_enclave_key_policy, verify_attestation, with_actor_statement,
};
use common::{
    Actor, ENV_ACTOR_ROLE_ARN, ENV_ENCLAVE_CLASS, ENV_ENCLAVE_IMAGE, Fixture, TAG_E2E_RUN,
    condition_true, hardening_violations, marker_line, optional, refuse, require_canadian_region,
    required, run_pattern, run_prefix, short, wait_for, wait_for_opt, web_identity_source,
    xml_values,
};
use futures::FutureExt as _;
use k8s_openapi::api::core::v1::ConfigMap;
use kube::ResourceExt;
use kube::api::{Api, DeleteParams, PostParams};
use serde_json::json;

/// Optional: the role that decrypts (named in the key policy); default the
/// actor.
const ENV_CONSUMER_ROLE_ARN: &str = "BANLIEUE_E2E_ENCLAVE_CONSUMER_ROLE_ARN";
const CONSUMER_SESSION_NAME: &str = "banlieue-e2e-enclave-consumer";

/// `RunInstances` to `GuestReady` with a running enclave: about 33 s on a
/// pre-laid Hadron parent in phase 0, plus scheduling and the console's
/// 30 s refresh. Generous, as in `e2e_machine.rs`.
const READY_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const CREATE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Several console refreshes (about every 30 s).
const CONSOLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// The first verified, fresh document: the application's start, its
/// first document, the relay and a few console refreshes.
const ATTESTATION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// A document older than this is not used for KMS: the test image sends a
/// fresh one at least every 60 s, and KMS judges a document's age.
const ATTESTATION_MAX_AGE: Duration = Duration::from_secs(4 * 60);
/// KMS key policies are eventually consistent (AWS: usually seconds, up to
/// about five minutes), so the first decrypt and the refusal after the
/// policy change are each waited for, within this.
const KMS_CONSISTENCY_TIMEOUT: Duration = Duration::from_secs(6 * 60);
const DELETE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_secs(5);
const CONSOLE_POLL: Duration = Duration::from_secs(15);
/// The PCRs banlieue publishes and the document must match.
const PUBLISHED_PCRS: [u64; 3] = [0, 1, 2];
/// This suite's name, in the cost guard's failure.
const SUITE: &str = "e2e_enclave";
/// This suite's run label: every object is named `e2e-ec2-enclave-...`.
const RUN_LABEL: &str = "enclave";
const MILLIS_PER_SECOND: u64 = 1000;

#[tokio::test]
#[ignore = "needs a cluster running banlieue, an AWS account in ca-central-1, the test enclave image and the actor role: see the module docs"]
async fn an_enclave_machine_attests_with_the_published_pcrs_and_unlocks_only_its_kms_key() {
    // Every required setting is read before the cluster is touched.
    let actor_role = required(ENV_ACTOR_ROLE_ARN);
    let fx = Fixture::load_with(ENV_ENCLAVE_IMAGE, ENV_ENCLAVE_CLASS, 0).await;
    let region = fx.region();
    require_canadian_region(&region);
    let actor = Actor::new(&region);
    let kms_actor = Kms::new(&region, actor.credentials.clone());
    let consumer_role = optional(ENV_CONSUMER_ROLE_ARN).unwrap_or_else(|| actor_role.clone());
    let kms_consumer = if consumer_role == actor_role {
        Kms::new(&region, actor.credentials.clone())
    } else {
        Kms::new(
            &region,
            web_identity_source(&region, &consumer_role, CONSUMER_SESSION_NAME),
        )
    };

    // ADR-0158 Decision 8: instances, volumes and keys an earlier run left.
    fx.refuse_leftovers(SUITE, RUN_LABEL).await;
    let keys = key_leftovers(&kms_actor)
        .await
        .unwrap_or_else(|e| panic!("{SUITE}: listing the keys an earlier run left: {e}"));
    refuse(SUITE, &alias_prefix(), &keys);

    let name = run_prefix(RUN_LABEL);
    let mut run = Run::default();
    let ids = Identities {
        kms_actor: &kms_actor,
        kms_consumer: &kms_consumer,
        consumer_role: &consumer_role,
        actor_role: &actor_role,
    };
    let outcome = std::panic::AssertUnwindSafe(case(&fx, &ids, &name, &mut run))
        .catch_unwind()
        .await;
    let left = teardown(&fx, &kms_actor, &name, &run).await;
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
    owner: Option<String>,
    key_id: Option<String>,
}

/// The KMS clients and the consumer the key policy names.
struct Identities<'a> {
    kms_actor: &'a Kms,
    kms_consumer: &'a Kms,
    consumer_role: &'a str,
    /// The actor's role, which the test key's policy names.
    actor_role: &'a str,
}

/// `alias/e2e-ec2-enclave-`: every run's key alias starts with it.
fn alias_prefix() -> String {
    format!(
        "{KMS_ALIAS_PREFIX}{}",
        run_pattern(RUN_LABEL).trim_end_matches('*')
    )
}

/// Keys an earlier run left that are not pending deletion, found by their
/// alias. Never deletes them.
async fn key_leftovers(kms: &Kms) -> Result<Vec<Leftover>, KmsError> {
    let mut found = Vec::new();
    for (alias, key_id) in kms.aliases(&alias_prefix()).await? {
        let state = kms.key_state(&key_id).await?;
        if state != KMS_PENDING_DELETION {
            found.push(Leftover::new(
                "kms key",
                &short(&key_id),
                &format!("{state}, {alias}"),
            ));
        }
    }
    Ok(found)
}

fn now_ms() -> u64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after the epoch");
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// The published PCR0 to PCR2, lowercase.
fn published_pcrs(image: &VMImage) -> [String; 3] {
    let m = image
        .status
        .as_ref()
        .and_then(|st| st.enclave_measurements.clone())
        .unwrap_or_else(|| {
            panic!(
                "VMImage {} has no status.enclaveMeasurements",
                image.name_any()
            )
        });
    [m.pcr0, m.pcr1, m.pcr2].map(|p| p.to_lowercase())
}

/// Every check the document must pass beyond its signature: the published
/// PCRs, none zero, and a public key for KMS to envelope to.
fn check_document(doc: &AttestationDoc, published: &[String; 3]) {
    for (index, want) in PUBLISHED_PCRS.iter().zip(published) {
        let got = doc
            .pcr_hex(*index)
            .unwrap_or_else(|| panic!("the attestation document has no PCR{index}"));
        assert_eq!(
            got.len(),
            PCR_BYTES * 2,
            "PCR{index} is not a SHA-384 value"
        );
        assert!(
            got.bytes().any(|b| b != b'0'),
            "PCR{index} is all zeros: a debug-mode enclave, which banlieue never starts"
        );
        assert_eq!(
            &got, want,
            "PCR{index} in the attestation document is not the one banlieue published on the \
             VMImage"
        );
    }
    assert!(
        doc.public_key.as_ref().is_some_and(|k| !k.is_empty()),
        "the attestation document carries no public_key, so KMS cannot envelope to the \
         enclave: see the test enclave image's contract in the module docs"
    );
}

/// The newest attestation document on `instance_id`'s console that
/// verifies against the AWS root, matches the published PCRs and is under
/// [`ATTESTATION_MAX_AGE`] old, with its bytes. An untrusted document or an
/// error line from the test image fails at once; a malformed one (a line
/// cut by another writer) is waited past.
async fn fresh_attestation(
    fx: &Fixture,
    instance_id: &str,
    published: &[String; 3],
    what: &str,
) -> (Vec<u8>, AttestationDoc) {
    let max_age_ms = u64::try_from(ATTESTATION_MAX_AGE.as_millis()).unwrap_or(u64::MAX);
    wait_for(CONSOLE_POLL, what, ATTESTATION_TIMEOUT, || async {
        let console = fx.observer.console(instance_id).await.ok()?;
        let errors = enclave_errors(&console);
        assert!(
            errors.is_empty(),
            "the test enclave image reported: {}",
            errors.join(" | ")
        );
        for (seq, bytes) in attestation_documents(&console).into_iter().rev() {
            let bytes = match bytes {
                Ok(b) => b,
                Err(why) => {
                    eprintln!("  .. document {seq} on the console is incomplete: {why}");
                    continue;
                }
            };
            let doc = match verify_attestation(&bytes, AWS_NITRO_ROOT_SHA256_HEX) {
                Ok(doc) => doc,
                Err(AttestationError::Malformed(why)) => {
                    eprintln!("  .. document {seq} is malformed, waiting for the next: {why}");
                    continue;
                }
                Err(e @ AttestationError::Untrusted(_)) => panic!("document {seq}: {e}"),
            };
            check_document(&doc, published);
            let age = now_ms().saturating_sub(doc.timestamp_ms);
            if age > max_age_ms {
                eprintln!(
                    "  .. newest verified document {seq} is {}s old, waiting for a fresh one",
                    age / MILLIS_PER_SECOND
                );
                return None;
            }
            return Some((bytes, doc));
        }
        None
    })
    .await
}

async fn case(fx: &Fixture, ids: &Identities<'_>, name: &str, run: &mut Run) {
    let vms = fx.api::<VirtualMachine>();

    // --- the image and the class ------------------------------------------
    let image = Api::<VMImage>::all(fx.client.clone())
        .get(&fx.image)
        .await
        .unwrap_or_else(|e| panic!("VMImage {}: {e}", fx.image));
    let eif = image.spec.enclave_image.clone().unwrap_or_else(|| {
        panic!(
            "VMImage {} declares no spec.enclaveImage ({ENV_ENCLAVE_IMAGE})",
            fx.image
        )
    });
    let measurements = image
        .status
        .as_ref()
        .and_then(|st| st.enclave_measurements.clone())
        .unwrap_or_else(|| {
            panic!(
                "VMImage {} has no status.enclaveMeasurements: the image builder has not \
                 measured its EIF",
                fx.image
            )
        });
    assert_eq!(
        measurements.image, eif,
        "the measurements belong to another EIF than spec.enclaveImage"
    );
    let published = published_pcrs(&image);
    let class = Api::<VMClass>::all(fx.client.clone())
        .get(&fx.class)
        .await
        .unwrap_or_else(|e| panic!("VMClass {}: {e}", fx.class));
    let enclave = class
        .spec
        .nitro_enclave
        .clone()
        .expect("checked by Fixture::load_with");
    eprintln!(
        "  EIF {eif}: PCR0 {}..., enclave {} vCPU / {} MiB",
        &published[0][..PCR_BYTES / 4],
        enclave.cpus,
        enclave.memory_mi_b
    );

    // --- the machine ----------------------------------------------------------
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
    run.owner = Some(uid.clone());
    eprintln!(
        "  instance {} for owner {uid} in {zone}",
        short(&instance_id)
    );

    // --- GuestReady with the enclave running, mirrored ---------------------
    let ready_start = Instant::now();
    wait_for(
        POLL,
        "the VirtualMachine to mirror GuestReady, EnclaveRunning and enclaveEnabled",
        READY_TIMEOUT,
        || async {
            let st = vms.get(name).await.ok()?.status?;
            (condition_true(&st.conditions, condition_types::GUEST_READY)
                && condition_true(&st.conditions, condition_types::ENCLAVE_RUNNING)
                && st.enclave_enabled
                && st.initialization.provisioned == Some(true))
            .then_some(())
        },
    )
    .await;
    eprintln!(
        "  ok GuestReady with the enclave running ({}s after the instance)",
        ready_start.elapsed().as_secs()
    );
    let machine: EC2Machine = fx.machine_of(name).await.expect("the EC2Machine");
    assert!(
        machine.spec.enclave_enabled,
        "EC2Machine.spec.enclaveEnabled"
    );
    let request = machine
        .spec
        .nitro_enclave
        .clone()
        .expect("EC2Machine.spec.nitroEnclave on an enclave machine");
    assert_eq!(
        (request.cpus, request.memory_mi_b),
        (enclave.cpus, enclave.memory_mi_b),
        "EC2Machine.spec.nitroEnclave is not the class's enclave"
    );
    assert_eq!(
        request.image_sha256.as_deref(),
        Some(measurements.eif_sha256.as_str()),
        "the enclave request's imageSha256 is not the measured eifSha256"
    );
    assert_eq!(
        machine.spec.provider_id.as_deref(),
        Some(ec2_provider_id(&zone, &instance_id).as_str()),
        "spec.providerID"
    );
    let mst = machine.status.clone().expect("EC2Machine status");
    assert!(
        mst.enclave_enabled,
        "EC2Machine.status.enclaveEnabled is false: EC2 does not report the enclave option"
    );
    let running = mst
        .conditions
        .iter()
        .find(|c| c.type_ == condition_types::ENCLAVE_RUNNING)
        .expect("EnclaveRunning on the EC2Machine");
    assert_eq!(
        (running.status.as_str(), running.reason.as_str()),
        ("True", condition_reasons::ENCLAVE_RUNNING),
        "EC2Machine EnclaveRunning"
    );

    // --- the account agrees --------------------------------------------------
    let live = fx.observer.live_instances(&uid).await.expect("observer");
    assert_eq!(live.len(), 1, "instances owned by {uid}: {live:?}");
    assert_eq!(live[0].instance_id, instance_id);
    assert_eq!(
        live[0].zone_name, zone,
        "the instance runs outside the chosen zone"
    );
    let raw = fx
        .observer
        .describe_raw(&instance_id)
        .await
        .expect("observer");
    assert_eq!(
        enclave_option(&raw).as_deref(),
        Some("true"),
        "DescribeInstances does not report enclaveOptions.enabled=true"
    );
    let volumes_raw = fx.observer.volumes_raw(&uid).await.expect("observer");
    let bad = hardening_violations(&raw, &volumes_raw);
    assert!(
        bad.is_empty(),
        "ADR-0174 Decision 3 hardening: {}",
        bad.join("; ")
    );
    let line = marker_line(name);
    wait_for(
        POLL,
        "the console to show the user-data marker and the guest's EnclaveRunning line",
        CONSOLE_TIMEOUT,
        || async {
            let console = fx.observer.console(&instance_id).await.ok()?;
            (console.contains(&line)
                && matches!(
                    latest_enclave_report(&console, &instance_id),
                    Some(EnclaveReport::Running { .. })
                ))
            .then_some(())
        },
    )
    .await;
    eprintln!("  ok one hardened instance with enclaves enabled; user part applied");

    // --- attestation -----------------------------------------------------------
    let (_, doc) = fresh_attestation(
        fx,
        &instance_id,
        &published,
        "a verified attestation document from inside the enclave",
    )
    .await;
    eprintln!(
        "  ok attestation by {} verifies against the AWS root (chain of {}), PCR0-2 = \
         the published ones",
        doc.module_id,
        doc.cabundle.len() + 1
    );

    // --- KMS ---------------------------------------------------------------
    let policy = render_enclave_key_policy(ids.consumer_role, &published[0])
        .and_then(|p| with_actor_statement(&p, ids.actor_role))
        .unwrap_or_else(|e| panic!("rendering the enclave key policy: {e}"));
    let key = ids
        .kms_actor
        .create_key(
            &policy,
            "banlieue e2e: decrypts only for the attested test enclave",
            &[(TAG_E2E_RUN, name)],
        )
        .await
        .unwrap_or_else(|e| panic!("CreateKey: {e}"));
    run.key_id = Some(key.key_id.clone());
    ids.kms_actor
        .create_alias(&format!("{KMS_ALIAS_PREFIX}{name}"), &key.key_id)
        .await
        .unwrap_or_else(|e| panic!("CreateAlias: {e}"));
    let plaintext = format!("banlieue e2e secret for {name}");
    let ciphertext = ids
        .kms_actor
        .encrypt(&key.key_id, plaintext.as_bytes())
        .await
        .unwrap_or_else(|e| panic!("Encrypt: {e}"));
    eprintln!(
        "  key {} created with PCR0 in its policy",
        short(&key.key_id)
    );

    // The enclave's decrypt. A new key's policy can take a moment to apply
    // everywhere, so a refusal is retried; success cannot come from stale
    // state, since no earlier policy allowed anything.
    let start = Instant::now();
    let envelope = loop {
        let (document, _) =
            fresh_attestation(fx, &instance_id, &published, "a fresh document").await;
        let refused = match ids
            .kms_consumer
            .decrypt(&key.key_id, &ciphertext, Some(&document))
            .await
        {
            Ok(out) => break out,
            Err(e) if e.is_access_denied() => e,
            Err(e) => panic!("Decrypt with the enclave's attestation as Recipient: {e}"),
        };
        assert!(
            start.elapsed() < KMS_CONSISTENCY_TIMEOUT,
            "KMS refused the enclave's Decrypt for {}s, with a policy naming its own PCR0: \
             {refused}",
            KMS_CONSISTENCY_TIMEOUT.as_secs()
        );
        tokio::time::sleep(POLL).await;
    };
    assert!(
        envelope.plaintext.is_none(),
        "Decrypt with a Recipient returned plaintext: whoever relays it would read it"
    );
    assert!(
        envelope
            .ciphertext_for_recipient
            .as_ref()
            .is_some_and(|c| !c.is_empty()),
        "Decrypt with a Recipient returned no CiphertextForRecipient"
    );
    eprintln!(
        "  ok KMS decrypts for the enclave: CiphertextForRecipient, enveloped to the \
         enclave's key, no plaintext ({}s)",
        start.elapsed().as_secs()
    );

    // The parent's position: the same principal, no attestation.
    match ids
        .kms_consumer
        .decrypt(&key.key_id, &ciphertext, None)
        .await
    {
        Ok(_) => panic!("KMS decrypted without an attestation: the parent can read the secret"),
        Err(e) if e.is_access_denied() => {
            eprintln!(
                "  ok the same principal without the enclave is refused ({})",
                e.code
            );
        }
        Err(e) => panic!("Decrypt without a Recipient failed for another reason: {e}"),
    }

    // A policy naming another PCR0 refuses the enclave. A stale policy can
    // only allow, so waiting for the refusal is a real wait.
    let wrong = render_enclave_key_policy(ids.consumer_role, &other_pcr(&published[0]))
        .and_then(|p| with_actor_statement(&p, ids.actor_role))
        .unwrap_or_else(|e| panic!("rendering the wrong-PCR0 policy: {e}"));
    ids.kms_actor
        .put_key_policy(&key.key_id, &wrong)
        .await
        .unwrap_or_else(|e| panic!("PutKeyPolicy: {e}"));
    let start = Instant::now();
    loop {
        let (document, _) =
            fresh_attestation(fx, &instance_id, &published, "a fresh document").await;
        match ids
            .kms_consumer
            .decrypt(&key.key_id, &ciphertext, Some(&document))
            .await
        {
            Err(e) if e.is_access_denied() => break,
            Err(e) => panic!("Decrypt under the wrong-PCR0 policy failed for another reason: {e}"),
            Ok(_) => {}
        }
        assert!(
            start.elapsed() < KMS_CONSISTENCY_TIMEOUT,
            "KMS still decrypts for the enclave {}s after its policy named another PCR0",
            KMS_CONSISTENCY_TIMEOUT.as_secs()
        );
        tokio::time::sleep(POLL).await;
    }
    eprintln!("  ok a policy naming another PCR0 refuses the enclave");

    // --- delete --------------------------------------------------------------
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
    assert!(
        ever.iter().all(|i| i.state == InstanceState::Terminated),
        "the instance is not terminated: {ever:?}"
    );
    eprintln!(
        "\n  RESULT ec2 enclave: attested, KMS decrypts only for the enclave, nothing left\n"
    );
}

/// `enclaveOptions.enabled` from a raw `DescribeInstances`.
fn enclave_option(instance_xml: &str) -> Option<String> {
    let start = instance_xml.find("<enclaveOptions>")?;
    let end = instance_xml[start..].find("</enclaveOptions>")? + start;
    xml_values(&instance_xml[start..end], "enabled")
        .into_iter()
        .next()
}

/// Remove this run's objects, schedule the key's deletion, then report what
/// the account still holds.
async fn teardown(fx: &Fixture, kms: &Kms, name: &str, run: &Run) -> Vec<String> {
    eprintln!("  tearing down {name}");
    let _ = fx
        .api::<VirtualMachine>()
        .delete(name, &DeleteParams::background())
        .await;
    let _ = fx
        .api::<ConfigMap>()
        .delete(name, &DeleteParams::default())
        .await;
    let mut left = Vec::new();
    if let Some(uid) = &run.owner {
        let clean = wait_for_opt(
            POLL,
            &format!("owner {uid} gone from the account"),
            DELETE_TIMEOUT,
            || async { fx.observer.leaks(uid).await.ok()?.is_empty().then_some(()) },
        )
        .await;
        if clean.is_none() {
            let held = fx.observer.leaks(uid).await.unwrap_or_else(|e| vec![e]);
            left.extend(held.into_iter().map(|l| format!("{uid}: {l}")));
        }
    }
    // The key by its recorded ID, and any key behind this run's alias (a
    // failure between CreateKey and recording it).
    let mut key_ids: Vec<String> = run.key_id.iter().cloned().collect();
    let alias = format!("{KMS_ALIAS_PREFIX}{name}");
    if let Ok(aliases) = kms.aliases(&alias).await {
        key_ids.extend(aliases.into_iter().map(|(_, k)| k));
    }
    key_ids.sort();
    key_ids.dedup();
    for key_id in &key_ids {
        if let Err(e) = kms.schedule_key_deletion(key_id).await {
            eprintln!("  !! ScheduleKeyDeletion {}: {e}", short(key_id));
        }
        match kms.key_state(key_id).await {
            Ok(state) if state == KMS_PENDING_DELETION => {
                eprintln!("  ok key {} pending deletion", short(key_id));
            }
            Ok(state) => left.push(format!("kms key {} ({state})", short(key_id))),
            Err(e) => left.push(format!("kms key {}: {e}", short(key_id))),
        }
    }
    left
}
