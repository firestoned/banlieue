// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Live protocol tier for `banlieue-aws`'s Lambda MicroVMs client (roadmap
//! 25 phase B; `rules/testing.md`).
//!
//! Proves that Lambda MicroVMs accepts what [`LambdaMicrovmsClient`] sends
//! and that the client reads what it answers, and checks the rules the
//! in-memory fake applies where phase 0 did not measure them (a suspend of
//! a suspended MicroVM, a resume of a running one). Every test is
//! `#[ignore]`d: running one is an explicit request to talk to AWS, so a
//! missing variable or a refused call is a **failure**, never a skip.
//!
//! Credentials come the way `live_ec2` takes them: a ServiceAccount token
//! exchanged at STS (`AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE`), or
//! an operator's own temporary session (`AWS_ACCESS_KEY_ID`,
//! `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`). Give the role only the
//! actions the provider holds (ADR-0169 Decision 7), so a missing
//! permission fails here, not in a cluster.
//!
//! The image is not built here: `BANLIEUE_LIVE_MICROVM_IMAGE_ARN` names an
//! existing, built MicroVM image of the smallest size (512 MiB) kept for
//! this test alone, and `BANLIEUE_LIVE_MICROVM_IMAGE_VERSION` (optional)
//! the version to run, else the latest active one.
//!
//! ```sh
//! AWS_REGION=ca-central-1 \
//! AWS_ROLE_ARN=arn:aws:iam::111122223333:role/banlieue-lambda-microvms \
//! AWS_WEB_IDENTITY_TOKEN_FILE="$TOKEN_FILE" \
//! BANLIEUE_LIVE_MICROVM_IMAGE_ARN=arn:aws:lambda:ca-central-1:111122223333:microvm-image:banlieue-live-512 \
//! BANLIEUE_LIVE_MICROVM_EGRESS_CONNECTOR_ARN=arn:aws:lambda:ca-central-1:111122223333:network-connector:nc-0123456789abcdef:1 \
//!   cargo test -p banlieue-aws --test live_lambda_microvms -- --ignored --test-threads=1
//! ```
//!
//! `reads_images_and_base_versions` is read-only: the image, its versions,
//! its tags, the images listed by its name, and the managed base image's
//! versions (`al2023-1` in the region).
//!
//! `reads_the_baseline_memory_quota` also needs
//! `BANLIEUE_LIVE_MICROVM_QUOTA_CODE`, the Service Quotas code of the
//! baseline-memory quota for the image's architecture (`L-` and eight hex
//! digits, from `aws service-quotas list-service-quotas --service-code
//! lambda`), and takes `BANLIEUE_LIVE_MICROVM_QUOTA_SERVICE` (default
//! `lambda`).
//!
//! `run_suspend_resume_terminate` also needs
//! `BANLIEUE_LIVE_MICROVM_EGRESS_CONNECTOR_ARN`, the site's egress network
//! connector, version-qualified as the provider passes it
//! (`...:network-connector:nc-<id>:1`). A run with no egress connector
//! passes the managed `INTERNET_EGRESS`, which the provider's policy
//! refuses by design, so the test runs the way the provider does. It
//! launches **one** MicroVM with a
//! [`LIVE_MAXIMUM_DURATION_SECONDS`] lifetime, so one this test lost costs
//! at most that; observes `RUNNING`; checks a reused client token returns
//! the same MicroVM and refuses other parameters; suspends, resumes and
//! terminates it, waiting for each state. It always terminates, whatever
//! failed, and a guard terminates on a panic too.
//!
//! **Cost guard** (ADR-0158 Decision 8): before it launches anything, it
//! lists the image's MicroVMs and fails, naming each, when one an earlier
//! run left is not ending. MicroVMs carry no tags, so the image is the
//! marker: keep this image for this test. It never terminates what it
//! finds. Nothing printed names an account, an ARN or a whole MicroVM ID.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use banlieue_aws::lambda_api::LambdaMicrovmsApi;
use banlieue_aws::lambda_microvms::{
    Microvm, MicrovmFilter, MicrovmState, RunMicrovmRequest, image_name_of,
};
use banlieue_aws::{
    CredentialSource, Error, LambdaMicrovmsClient, StaticSource, WebIdentityConfig,
    WebIdentitySource,
};
use banlieue_cloud::leftovers::{Leftover, ensure_none_left};

const ENV_REGION: &str = "AWS_REGION";
const ENV_ROLE_ARN: &str = "AWS_ROLE_ARN";
const ENV_TOKEN_FILE: &str = "AWS_WEB_IDENTITY_TOKEN_FILE";
const ENV_ACCESS_KEY_ID: &str = "AWS_ACCESS_KEY_ID";
const ENV_SECRET_ACCESS_KEY: &str = "AWS_SECRET_ACCESS_KEY";
const ENV_SESSION_TOKEN: &str = "AWS_SESSION_TOKEN";
const ENV_IMAGE_ARN: &str = "BANLIEUE_LIVE_MICROVM_IMAGE_ARN";
const ENV_IMAGE_VERSION: &str = "BANLIEUE_LIVE_MICROVM_IMAGE_VERSION";
const ENV_QUOTA_CODE: &str = "BANLIEUE_LIVE_MICROVM_QUOTA_CODE";
const ENV_QUOTA_SERVICE: &str = "BANLIEUE_LIVE_MICROVM_QUOTA_SERVICE";
const ENV_EGRESS_CONNECTOR: &str = "BANLIEUE_LIVE_MICROVM_EGRESS_CONNECTOR_ARN";
const DEFAULT_QUOTA_SERVICE: &str = "lambda";
const DEFAULT_SESSION_NAME: &str = "banlieue-system.lambda-microvms-live";
/// The managed base image every region publishes.
const BASE_IMAGE_NAME: &str = "al2023-1";

/// Ten minutes: the most a MicroVM this test lost could cost.
const LIVE_MAXIMUM_DURATION_SECONDS: u32 = 600;
/// What `/run` receives; small and meaningless.
const LIVE_PAYLOAD: &str = "{\"banlieue-live\":\"lambda-microvms\"}";
const OTHER_PAYLOAD: &str = "{\"banlieue-live\":\"other-parameters\"}";
/// Client tokens start with this, then random hex.
const TOKEN_PREFIX: &str = "banlieue-live-";
const TOKEN_RANDOM_BYTES: usize = 16;
/// Phase 0 saw each transition at the first poll (about a second); this
/// is generous.
const TRANSITION_TIMEOUT: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Characters of a MicroVM ID printed: `microvm-0f1e`.
const SHOWN_ID_CHARS: usize = 12;
const LIVE_SUITE: &str = "live_lambda_microvms::run_suspend_resume_terminate";

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn env(name: &str) -> String {
    var(name).unwrap_or_else(|| panic!("set {name}; see this file's module docs"))
}

fn install_provider() {
    let _ = banlieue_tls::install_default_crypto_provider();
}

/// `microvm-0f1e...`: enough to find it, not the whole ID.
fn short(id: &str) -> String {
    let prefix: String = id.chars().take(SHOWN_ID_CHARS).collect();
    format!("{prefix}...")
}

fn random_token() -> String {
    let mut bytes = [0u8; TOKEN_RANDOM_BYTES];
    SystemRandom::new().fill(&mut bytes).expect("system random");
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("{TOKEN_PREFIX}{hex}")
}

/// Web identity when its variables are set, else the operator's session;
/// neither is a failure naming what is missing.
fn credential_source() -> Arc<dyn CredentialSource> {
    install_provider();
    if var(ENV_ROLE_ARN).is_some() && var(ENV_TOKEN_FILE).is_some() {
        assert!(var(ENV_REGION).is_some(), "set {ENV_REGION}");
        let config = WebIdentityConfig::from_lookup(var, DEFAULT_SESSION_NAME).expect("config");
        return Arc::new(WebIdentitySource::new(config).expect("web identity source"));
    }
    let missing: Vec<&str> = [ENV_ACCESS_KEY_ID, ENV_SECRET_ACCESS_KEY, ENV_SESSION_TOKEN]
        .into_iter()
        .filter(|n| var(n).is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "no credentials: set {ENV_ROLE_ARN} and {ENV_TOKEN_FILE}, or all of \
         {ENV_ACCESS_KEY_ID}, {ENV_SECRET_ACCESS_KEY}, {ENV_SESSION_TOKEN} (missing: {})",
        missing.join(", ")
    );
    Arc::new(StaticSource::from_lookup(var).expect("static credentials"))
}

fn client() -> Arc<LambdaMicrovmsClient> {
    Arc::new(LambdaMicrovmsClient::new(&env(ENV_REGION), credential_source()).expect("client"))
}

fn image_arn() -> String {
    let arn = env(ENV_IMAGE_ARN);
    assert!(
        image_name_of(&arn).is_some(),
        "{ENV_IMAGE_ARN} must be a MicroVM image ARN"
    );
    arn
}

/// Polls until `done` holds for the MicroVM (or it is gone, when
/// `gone_is_done`), or fails after [`TRANSITION_TIMEOUT`].
async fn wait_for(
    client: &LambdaMicrovmsClient,
    id: &str,
    what: &str,
    gone_is_done: bool,
    done: impl Fn(&MicrovmState) -> bool,
) -> Result<Option<Microvm>, String> {
    let started = Instant::now();
    loop {
        let seen = client
            .get_microvm(id)
            .await
            .map_err(|e| format!("GetMicrovm {}: {e}", short(id)))?;
        match &seen {
            None if gone_is_done => {
                println!("{}: gone after {:?}", short(id), started.elapsed());
                return Ok(None);
            }
            None => return Err(format!("{} vanished waiting for {what}", short(id))),
            Some(m) if done(&m.state) => {
                println!("{}: {} after {:?}", short(id), m.state, started.elapsed());
                return Ok(seen);
            }
            Some(_) => {}
        }
        if started.elapsed() >= TRANSITION_TIMEOUT {
            let state = seen.map(|m| m.state.to_string()).unwrap_or_default();
            return Err(format!(
                "{} still {state} after {TRANSITION_TIMEOUT:?} waiting for {what}",
                short(id)
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Terminates the MicroVM when dropped armed: the run's last line of
/// defence if a panic skips the explicit terminate.
struct TerminateGuard {
    client: Arc<LambdaMicrovmsClient>,
    id: String,
    armed: bool,
}

impl Drop for TerminateGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let client = Arc::clone(&self.client);
        let id = self.id.clone();
        // A fresh runtime on its own thread: drop cannot await, and the
        // test's runtime may be the one unwinding.
        let outcome = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?
                .block_on(client.terminate_microvm(&id))
                .map_err(|e| e.to_string())
        })
        .join();
        match outcome {
            Ok(Ok(())) => eprintln!("guard: terminated {}", short(&self.id)),
            Ok(Err(e)) => eprintln!(
                "guard: could not terminate {}: {e}; it ends by itself within {LIVE_MAXIMUM_DURATION_SECONDS} s",
                short(&self.id)
            ),
            Err(_) => eprintln!("guard: the terminate thread panicked"),
        }
    }
}

/// The cost guard (ADR-0158 Decision 8): fails, naming each one, when an
/// earlier run left a MicroVM of this image that is not ending. Never
/// terminates what it finds.
async fn refuse_leftovers(client: &LambdaMicrovmsClient, image_arn: &str) {
    let listed = client
        .list_microvms(&MicrovmFilter::image(image_arn))
        .await
        .unwrap_or_else(|e| panic!("{LIVE_SUITE}: listing earlier runs' MicroVMs: {e}"));
    let found: Vec<Leftover> = listed
        .iter()
        .filter(|m| !m.state.is_ending())
        .map(|m| Leftover::new("MicroVM", &short(&m.microvm_id), m.state.as_str()))
        .collect();
    let name = image_name_of(image_arn).unwrap_or_default();
    let marker = format!("image {name}");
    if let Err(message) = ensure_none_left(LIVE_SUITE, &marker, &found) {
        panic!("{message}");
    }
}

fn run_request(image_arn: &str, token: &str, payload: &str) -> RunMicrovmRequest {
    RunMicrovmRequest {
        image_arn: image_arn.to_string(),
        image_version: var(ENV_IMAGE_VERSION),
        client_token: token.to_string(),
        run_hook_payload: Some(payload.to_string()),
        maximum_duration_seconds: LIVE_MAXIMUM_DURATION_SECONDS,
        egress_network_connectors: vec![env(ENV_EGRESS_CONNECTOR)],
        ..RunMicrovmRequest::default()
    }
}

/// Everything between the launch and the terminate.
async fn exercise(
    client: &LambdaMicrovmsClient,
    image_arn: &str,
    token: &str,
    launched: &Microvm,
) -> Result<(), String> {
    let id = launched.microvm_id.as_str();
    if !launched.microvm_id.starts_with("microvm-") {
        return Err(format!("unexpected ID shape {}", short(id)));
    }
    if launched.endpoint.is_empty() || launched.endpoint.contains("://") {
        return Err("the endpoint is empty or carries a scheme".to_string());
    }
    if launched.maximum_duration_seconds != LIVE_MAXIMUM_DURATION_SECONDS {
        return Err(format!(
            "maximumDurationInSeconds read back as {}",
            launched.maximum_duration_seconds
        ));
    }

    let again = client
        .run_microvm(&run_request(image_arn, token, LIVE_PAYLOAD))
        .await
        .map_err(|e| format!("RunMicrovm retried with the same token: {e}"))?;
    if again.microvm_id != launched.microvm_id {
        return Err("the same token and parameters launched a second MicroVM".to_string());
    }
    println!("same token, same parameters: same MicroVM");
    match client
        .run_microvm(&run_request(image_arn, token, OTHER_PAYLOAD))
        .await
    {
        Err(Error::InvalidRequest(fault)) => {
            println!("same token, other parameters: {} (as measured)", fault.code);
        }
        Ok(m) => {
            return Err(format!(
                "the same token with other parameters was accepted ({})",
                short(&m.microvm_id)
            ));
        }
        Err(e) => return Err(format!("same token, other parameters: unexpected {e}")),
    }

    let running = wait_for(client, id, "RUNNING", false, |s| {
        *s == MicrovmState::Running || s.is_ending()
    })
    .await?
    .ok_or("vanished")?;
    if running.state != MicrovmState::Running {
        return Err(format!(
            "ended before RUNNING: {} ({})",
            running.state,
            running.state_reason.unwrap_or_default()
        ));
    }
    let expires = running.expires_at().ok_or("no startedAt")?;
    println!("expires at {expires}");

    // Measured 2026-12-09: a resume of a RUNNING MicroVM succeeds and
    // changes nothing; the fake answers the same.
    client
        .resume_microvm(id)
        .await
        .map_err(|e| format!("resume while RUNNING: {e}"))?;
    let after = client
        .get_microvm(id)
        .await
        .map_err(|e| format!("GetMicrovm after the resume: {e}"))?
        .ok_or("vanished after the resume")?;
    if after.state != MicrovmState::Running {
        return Err(format!("resume while RUNNING left it {}", after.state));
    }
    println!("resume while RUNNING: accepted, still RUNNING");

    client
        .suspend_microvm(id)
        .await
        .map_err(|e| format!("SuspendMicrovm: {e}"))?;
    wait_for(client, id, "SUSPENDED", false, |s| {
        *s == MicrovmState::Suspended
    })
    .await?;
    // Measured 2026-12-09: a suspend of a SUSPENDED MicroVM succeeds and
    // changes nothing; the fake answers the same.
    client
        .suspend_microvm(id)
        .await
        .map_err(|e| format!("suspend while SUSPENDED: {e}"))?;
    let after = client
        .get_microvm(id)
        .await
        .map_err(|e| format!("GetMicrovm after the suspend: {e}"))?
        .ok_or("vanished after the suspend")?;
    if after.state != MicrovmState::Suspended {
        return Err(format!("suspend while SUSPENDED left it {}", after.state));
    }
    println!("suspend while SUSPENDED: accepted, still SUSPENDED");

    client
        .resume_microvm(id)
        .await
        .map_err(|e| format!("ResumeMicrovm: {e}"))?;
    wait_for(client, id, "RUNNING after resume", false, |s| {
        *s == MicrovmState::Running
    })
    .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "launches and terminates one Lambda MicroVM; see module docs"]
async fn run_suspend_resume_terminate() {
    let client = client();
    let image_arn = image_arn();
    refuse_leftovers(&client, &image_arn).await;

    let token = random_token();
    let launched = client
        .run_microvm(&run_request(&image_arn, &token, LIVE_PAYLOAD))
        .await
        .unwrap_or_else(|e| panic!("RunMicrovm: {e}"));
    println!(
        "launched {} ({}), version {}",
        short(&launched.microvm_id),
        launched.state,
        launched.image_version
    );
    let mut guard = TerminateGuard {
        client: Arc::clone(&client),
        id: launched.microvm_id.clone(),
        armed: true,
    };

    let outcome = exercise(&client, &image_arn, &token, &launched).await;

    // Always, whatever `exercise` found.
    let id = launched.microvm_id.as_str();
    let terminated = async {
        client
            .terminate_microvm(id)
            .await
            .map_err(|e| format!("TerminateMicrovm: {e}"))?;
        client
            .terminate_microvm(id)
            .await
            .map_err(|e| format!("TerminateMicrovm again (idempotent): {e}"))?;
        let ended = wait_for(&client, id, "TERMINATED", true, |s| {
            *s == MicrovmState::Terminated
        })
        .await?;
        if let Some(m) = ended
            && m.reached_maximum_duration()
        {
            return Err("a terminate read back as an expiry".to_string());
        }
        Ok::<(), String>(())
    }
    .await;
    if terminated.is_ok() {
        guard.armed = false;
    }
    drop(guard);

    outcome.expect("exercise");
    terminated.expect("terminate");
    let left = client
        .list_microvms(&MicrovmFilter::image(&image_arn))
        .await
        .expect("ListMicrovms after");
    assert!(
        left.iter()
            .filter(|m| m.microvm_id == launched.microvm_id)
            .all(|m| m.state.is_ending()),
        "the MicroVM is listed as live after its terminate"
    );
    assert!(!client.throttling_sustained());
}

/// Read-only: the image, its versions and tags, the image list, and the
/// managed base image's versions.
#[tokio::test]
#[ignore = "talks to Lambda MicroVMs; see module docs"]
async fn reads_images_and_base_versions() {
    let client = client();
    let image_arn = image_arn();
    let image = client
        .get_microvm_image(&image_arn)
        .await
        .expect("GetMicrovmImage")
        .unwrap_or_else(|| panic!("{ENV_IMAGE_ARN} names no image"));
    println!(
        "image {} ({}), latest active {:?}",
        image.name, image.state, image.latest_active_image_version
    );
    let versions = client
        .list_microvm_image_versions(&image_arn)
        .await
        .expect("ListMicrovmImageVersions");
    assert!(!versions.is_empty());
    for v in &versions {
        println!(
            "  version {}: {} {:?}, {:?} MiB, {:?}, base {:?}",
            v.image_version,
            v.state,
            v.status,
            v.minimum_memory_mib,
            v.architectures,
            v.base_image_version
        );
    }
    let first = &versions[0];
    let one = client
        .get_microvm_image_version(&image_arn, &first.image_version)
        .await
        .expect("GetMicrovmImageVersion")
        .expect("the listed version");
    assert_eq!(one.image_version, first.image_version);
    assert!(
        client
            .get_microvm_image_version(&image_arn, "999.0")
            .await
            .expect("an unknown version reads as None")
            .is_none()
    );

    let tags = client.list_tags(&image_arn).await.expect("ListTags");
    println!("  {} tag(s)", tags.len());
    let listed = client
        .list_microvm_images(Some(&image.name))
        .await
        .expect("ListMicrovmImages");
    assert!(listed.iter().any(|i| i.image_arn == image_arn));

    let region = env(ENV_REGION);
    let base = format!("arn:aws:lambda:{region}:aws:microvm-image:{BASE_IMAGE_NAME}");
    let base_versions = client
        .list_managed_microvm_image_versions(&base)
        .await
        .expect("ListManagedMicrovmImageVersions");
    assert!(!base_versions.is_empty());
    for v in &base_versions {
        println!(
            "base {BASE_IMAGE_NAME} {}: {:?} {:?}",
            v.image_version, v.status, v.architectures
        );
    }
    assert!(!client.throttling_sustained());
}

/// Service Quotas, through the same signer: the baseline-memory quota.
#[tokio::test]
#[ignore = "talks to Service Quotas; see module docs"]
async fn reads_the_baseline_memory_quota() {
    let client = client();
    let service = var(ENV_QUOTA_SERVICE).unwrap_or_else(|| DEFAULT_QUOTA_SERVICE.to_string());
    let code = env(ENV_QUOTA_CODE);
    let quota = client
        .service_quota(&service, &code)
        .await
        .expect("GetServiceQuota")
        .unwrap_or_else(|| panic!("Service Quotas has no {code} for {service}"));
    println!(
        "{} ({}): {}",
        quota.quota_name, quota.quota_code, quota.value
    );
    assert!(quota.value > 0.0);
    let live = client
        .list_microvms(&MicrovmFilter::default())
        .await
        .expect("ListMicrovms");
    println!(
        "{} MicroVM(s) listed, {} not ending",
        live.len(),
        live.iter().filter(|m| !m.state.is_ending()).count()
    );
}
