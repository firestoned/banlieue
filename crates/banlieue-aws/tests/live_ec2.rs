// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Live protocol tier for `banlieue-aws` (ADR-0174; `rules/testing.md`).
//!
//! Proves that EC2 and STS accept what the client sends and that the client
//! reads what they answer. Every test is `#[ignore]`d: running one is an
//! explicit request to talk to AWS, so a missing variable or a refused call
//! is a **failure**, never a skip.
//!
//! Credentials come either the way production gets them, a ServiceAccount
//! token exchanged at STS (ADR-0159), or from an operator's own temporary
//! session (ADR-0159 Decision 4's fallback). Give the role only the actions
//! the provider would hold, so a missing permission fails here, not in a
//! cluster.
//!
//! ```sh
//! # Production path: a projected token exchanged at STS.
//! kubectl create token <provider-sa> -n <ns> \
//!   --audience sts.amazonaws.com --duration 10m > "$TOKEN_FILE"
//! AWS_REGION=ca-central-1 \
//! AWS_ROLE_ARN=arn:aws:iam::111122223333:role/banlieue-ec2 \
//! AWS_WEB_IDENTITY_TOKEN_FILE="$TOKEN_FILE" \
//!   cargo test -p banlieue-aws --test live_ec2 -- --ignored --test-threads=1
//!
//! # Or an operator session (AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY and
//! # AWS_SESSION_TOKEN all set); `web_identity_exchange` still needs the
//! # three variables above and fails without them.
//!
//! # A static key that assumes a role (ADR-0185 Decision 2):
//! AWS_REGION=ca-central-1 AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... \
//! AWS_ASSUME_ROLE_ARN=arn:aws:iam::111122223333:role/banlieue-ec2 \
//!   cargo test -p banlieue-aws --test live_ec2 assume_role_with_a_static_key \
//!   -- --ignored
//! ```
//!
//! `describe_image_reads_a_real_ami` needs `BANLIEUE_LIVE_AMI_ID`, the ID of
//! an AMI the role may see (the trial's NitroTPM image, say), and
//! `BANLIEUE_LIVE_GONE_AMI_ID`, an AMI of the account that has been
//! deregistered (from CloudTrail's `DeregisterImage` events); it prints the
//! fields banlieue records and never the owner account or an ID.
//!
//! `reads_the_vcpu_quota_and_its_usage` reads the Running On-Demand
//! Standard vCPU quota (`L-1216C47A`) from Service Quotas over AWS JSON 1.1
//! and lists the region's active instances; it prints the quota, the vCPU
//! count in use and the headroom, never an instance ID.
//!
//! `reads_zones_offerings_and_instance_types` takes `AWS_INSTANCE_TYPE`
//! (default `t3.small`). `run_observe_terminate` launches one instance and
//! always terminates it; it also needs `AWS_IMAGE_ID` (a UEFI AMI with
//! NitroTPM), `AWS_SUBNET_ID`, `AWS_SECURITY_GROUP_ID` and `AWS_ZONE` (a
//! zone name in the subnet's zone), and takes `AWS_ROOT_DEVICE` (default
//! `/dev/xvda`) and `AWS_ROOT_GIB` (default 10). Its tags are a real
//! provider's: `banlieue-provider=banlieue-system.aws-ca-central-1` and the
//! owner tags, so the production tag-scoped policy can
//! allow it. It also finds the root volume by the owner tag while the
//! instance runs, and after the terminate waits for every volume so tagged
//! to be deleting or gone, deleting any left `available` (the finalizer's
//! leftover-volume check). Nothing printed names an account, an ARN or a
//! whole instance ID.
//!
//! `reads_nitro_enclaves_support` (roadmap 27 phase A, ADR-0187) reads
//! `nitroEnclavesSupport` of two real types, read only: one EC2 reports
//! `supported` (`AWS_ENCLAVE_INSTANCE_TYPE`, default `m7i.xlarge`) and one
//! it reports `unsupported` (`AWS_NO_ENCLAVE_INSTANCE_TYPE`, default
//! `t3.small`, a family that never has enclaves). It launches nothing.
//!
//! ```sh
//! AWS_REGION=ca-central-1 AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... \
//! AWS_SESSION_TOKEN=... \
//!   cargo test -p banlieue-aws --test live_ec2 reads_nitro_enclaves_support \
//!   -- --ignored
//! ```
//!
//! **Cost guard** (ADR-0158 Decision 8): before it launches anything,
//! `run_observe_terminate` lists the instances and volumes an earlier run
//! left, by the tags this test sets (the `banlieue-provider` value above
//! and a `Name` tag starting `banlieue-live-`), and fails naming each one.
//! It never deletes them: they were not this run's.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use banlieue_aws::api::Ec2Api;
use banlieue_aws::console::{ReadyState, ready_state};
use banlieue_aws::instance::{EkKeyType, RunInstancesRequest, VolumeType, client_token_for};
use banlieue_aws::quotas::{QUOTA_STANDARD, vcpu_quota_code};
use banlieue_aws::sigv4::sha256_hex;
use banlieue_aws::tags::{OwnershipTags, ResourceTags, TAG_NAME, TAG_OWNER_UID};
use banlieue_aws::types::InstanceState;
use banlieue_aws::volume::VolumeState;
use banlieue_aws::{
    AssumeRoleConfig, AssumeRoleSource, CredentialSource, Ec2Client, StaticSource,
    WebIdentityConfig, WebIdentitySource,
};
use banlieue_cloud::leftovers::{Leftover, ensure_none_left, still_held};

const ENV_REGION: &str = "AWS_REGION";
const ENV_ROLE_ARN: &str = "AWS_ROLE_ARN";
const ENV_TOKEN_FILE: &str = "AWS_WEB_IDENTITY_TOKEN_FILE";
const ENV_ACCESS_KEY_ID: &str = "AWS_ACCESS_KEY_ID";
const ENV_SECRET_ACCESS_KEY: &str = "AWS_SECRET_ACCESS_KEY";
const ENV_SESSION_TOKEN: &str = "AWS_SESSION_TOKEN";
const ENV_ASSUME_ROLE_ARN: &str = "AWS_ASSUME_ROLE_ARN";
const ENV_ASSUME_ROLE_EXTERNAL_ID: &str = "AWS_ASSUME_ROLE_EXTERNAL_ID";

const DEFAULT_INSTANCE_TYPE: &str = "t3.small";
const ENV_ENCLAVE_INSTANCE_TYPE: &str = "AWS_ENCLAVE_INSTANCE_TYPE";
const ENV_NO_ENCLAVE_INSTANCE_TYPE: &str = "AWS_NO_ENCLAVE_INSTANCE_TYPE";
/// Reported `nitroEnclavesSupport=supported` in `ca-central-1` (2026-12-18).
const DEFAULT_ENCLAVE_INSTANCE_TYPE: &str = "m7i.xlarge";
/// The `t` family never supports Nitro Enclaves.
const DEFAULT_NO_ENCLAVE_INSTANCE_TYPE: &str = "t3.small";
const DEFAULT_ROOT_DEVICE: &str = "/dev/xvda";
const DEFAULT_ROOT_GIB: u32 = 10;
const DEFAULT_SESSION_NAME: &str = "banlieue-system.aws-ca-central-1";
const LIVE_KIND: &str = "EC2Machine";
/// The tags are the ones a real `Provider` sends (ADR-0158 Decision 4): the
/// `banlieue-provider` value is `<namespace>.<name>`, so a policy written for
/// production (`deploy/provider-ec2/runtime-policy.json`) admits this test.
const LIVE_NAMESPACE: &str = "banlieue-system";
const LIVE_PROVIDER: &str = "aws-ca-central-1";
const USER_DATA: &[u8] = b"#!/bin/sh\necho banlieue-live-ec2\n";
/// What every instance this test launches is named (its `Name` tag), before
/// the owner UID's first group.
const LIVE_NAME_PREFIX: &str = "banlieue-live-";
/// EC2's filter wildcard for any run of characters.
const FILTER_WILDCARD: &str = "*";
/// This test's name, in the cost guard's failure.
const LIVE_SUITE: &str = "live_ec2::run_observe_terminate";

/// RunInstances to `running`: the trial's launches took well under this.
const RUNNING_TIMEOUT: Duration = Duration::from_secs(600);
/// TerminateInstances to `shutting-down` or `terminated`.
const TERMINATE_TIMEOUT: Duration = Duration::from_secs(300);
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// How long the EK may stay unpublished after `running` before the test fails.
const EK_TIMEOUT: Duration = Duration::from_secs(300);
/// Characters of an instance ID printed: `i-0abc`.
const SHOWN_ID_CHARS: usize = 6;
/// A UID's random bytes and its `8-4-4-4-12` hex groups.
const UID_BYTES: usize = 16;
const UID_GROUPS: [usize; 5] = [8, 4, 4, 4, 12];

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn env(name: &str) -> String {
    var(name).unwrap_or_else(|| panic!("set {name}; see this file's module docs"))
}

fn env_or(name: &str, default: &str) -> String {
    var(name).unwrap_or_else(|| default.to_string())
}

fn install_provider() {
    let _ = banlieue_tls::install_default_crypto_provider();
}

/// `i-0abc...`: enough to match a console line, not the whole ID.
fn short(instance_id: &str) -> String {
    let prefix: String = instance_id.chars().take(SHOWN_ID_CHARS).collect();
    format!("{prefix}...")
}

/// A fresh random UUID-shaped owner UID, from aws-lc-rs's generator.
fn random_uid() -> String {
    let mut bytes = [0u8; UID_BYTES];
    SystemRandom::new().fill(&mut bytes).expect("system random");
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let mut groups = Vec::new();
    let mut at = 0;
    for len in UID_GROUPS {
        groups.push(&hex[at..at + len]);
        at += len;
    }
    groups.join("-")
}

fn web_identity_source() -> WebIdentitySource {
    install_provider();
    let missing: Vec<&str> = [ENV_REGION, ENV_ROLE_ARN, ENV_TOKEN_FILE]
        .into_iter()
        .filter(|n| var(n).is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "web identity needs {}; see this file's module docs",
        missing.join(", ")
    );
    let config = WebIdentityConfig::from_lookup(var, DEFAULT_SESSION_NAME).expect("config");
    WebIdentitySource::new(config).expect("web identity source")
}

/// Web identity when its variables are set, else the operator's session;
/// neither is a failure naming what is missing.
fn credential_source() -> Arc<dyn CredentialSource> {
    install_provider();
    if var(ENV_ROLE_ARN).is_some() && var(ENV_TOKEN_FILE).is_some() {
        return Arc::new(web_identity_source());
    }
    // The session token is optional: a long-lived key (ADR-0185's static
    // key fallback) has none.
    let key_vars = [ENV_ACCESS_KEY_ID, ENV_SECRET_ACCESS_KEY];
    let missing: Vec<&str> = key_vars.into_iter().filter(|n| var(n).is_none()).collect();
    assert!(
        missing.is_empty(),
        "no credentials: set {ENV_ROLE_ARN} and {ENV_TOKEN_FILE}, or both of \
         {ENV_ACCESS_KEY_ID} and {ENV_SECRET_ACCESS_KEY} (plus {ENV_SESSION_TOKEN} \
         for a temporary session) (missing: {})",
        missing.join(", ")
    );
    Arc::new(StaticSource::from_lookup(var).expect("static credentials"))
}

fn client() -> Ec2Client {
    Ec2Client::new(&env(ENV_REGION), credential_source()).expect("client")
}

const ENV_LIVE_AMI_ID: &str = "BANLIEUE_LIVE_AMI_ID";
const ENV_LIVE_GONE_AMI_ID: &str = "BANLIEUE_LIVE_GONE_AMI_ID";

/// `DescribeImages` against a real AMI: every field banlieue records is
/// read, and an unknown well-formed ID is `Ok(None)`.
#[tokio::test]
#[ignore = "talks to EC2; see module docs"]
async fn describe_image_reads_a_real_ami() {
    let image_id = env(ENV_LIVE_AMI_ID);
    let client = client();
    let image = client
        .describe_image(&image_id)
        .await
        .expect("DescribeImages")
        .unwrap_or_else(|| panic!("{ENV_LIVE_AMI_ID} is not visible to this identity"));
    assert_eq!(image.image_id, image_id);
    assert!(!image.state.is_empty(), "{image:?}");
    assert!(!image.architecture.is_empty(), "{image:?}");
    assert!(!image.root_device_name.is_empty(), "{image:?}");
    assert!(!image.root_device_type.is_empty(), "{image:?}");
    println!(
        "image: state {}, {}, root {} ({}, {:?} GiB), boot mode {:?}, TPM {:?}, ENA {}",
        image.state,
        image.architecture,
        image.root_device_name,
        image.root_device_type,
        image.root_volume_size_gib,
        image.boot_mode,
        image.tpm_support,
        image.ena_support
    );

    // An image that existed and is gone is "not found", not an error. EC2's
    // idea of well-formed is stricter than the syntax: seen live, the
    // all-zero ID, `ami-0123456789abcdef0` and even a real ID with its last
    // hex digit changed are `Malformed`, so only an ID EC2 really issued
    // will do. A deregistered one answers an empty set.
    let missing_id = env(ENV_LIVE_GONE_AMI_ID);
    let missing = client
        .describe_image(&missing_id)
        .await
        .expect("not found is not an error");
    assert!(missing.is_none(), "{missing:?}");
}

#[tokio::test]
#[ignore = "talks to EC2; see module docs"]
async fn reads_zones_offerings_and_instance_types() {
    let client = client();
    let instance_type = env_or("AWS_INSTANCE_TYPE", DEFAULT_INSTANCE_TYPE);

    let zones = client.availability_zones().await.expect("zones");
    assert!(!zones.is_empty(), "the region has no zones");
    for zone in &zones {
        assert!(!zone.name.is_empty() && !zone.id.is_empty(), "{zone:?}");
        println!("zone {} = {} ({})", zone.name, zone.id, zone.state);
    }

    let types = vec![instance_type.clone()];
    let offerings = client
        .instance_type_offerings(&types)
        .await
        .expect("offerings");
    assert!(
        offerings.iter().any(|o| o.instance_type == instance_type),
        "{instance_type} is offered in no zone"
    );
    let locations: Vec<&str> = offerings.iter().map(|o| o.location.as_str()).collect();
    println!("{instance_type} offered in {locations:?}");

    let infos = client.instance_types(&types).await.expect("instance types");
    let info = infos
        .iter()
        .find(|i| i.instance_type == instance_type)
        .expect("the type is described");
    assert!(info.default_vcpus > 0, "{info:?}");
    assert!(!info.architectures.is_empty(), "{info:?}");
    println!(
        "{instance_type}: {} vCPUs, {:?}, NitroTPM {} {:?}, boot modes {:?}, Nitro Enclaves {}",
        info.default_vcpus,
        info.architectures,
        info.nitro_tpm_supported,
        info.nitro_tpm_versions,
        info.boot_modes,
        info.nitro_enclaves_supported
    );
    assert!(!client.throttling_sustained());
}

/// `DescribeInstanceTypes` reads `nitroEnclavesSupport` of a real type
/// each way (roadmap 27 phase A). Read only: nothing is launched.
#[tokio::test]
#[ignore = "talks to EC2; see module docs"]
async fn reads_nitro_enclaves_support() {
    let client = client();
    let supported = env_or(ENV_ENCLAVE_INSTANCE_TYPE, DEFAULT_ENCLAVE_INSTANCE_TYPE);
    let unsupported = env_or(
        ENV_NO_ENCLAVE_INSTANCE_TYPE,
        DEFAULT_NO_ENCLAVE_INSTANCE_TYPE,
    );
    let infos = client
        .instance_types(&[supported.clone(), unsupported.clone()])
        .await
        .expect("DescribeInstanceTypes");
    for (instance_type, expected) in [(&supported, true), (&unsupported, false)] {
        let info = infos
            .iter()
            .find(|i| &i.instance_type == instance_type)
            .unwrap_or_else(|| panic!("{instance_type} is not described"));
        println!(
            "{instance_type}: {} vCPUs, {:?}, Nitro Enclaves {}",
            info.default_vcpus, info.architectures, info.nitro_enclaves_supported
        );
        assert_eq!(
            info.nitro_enclaves_supported, expected,
            "{instance_type}: nitroEnclavesSupport read as {}, expected {expected}",
            info.nitro_enclaves_supported
        );
    }
    assert!(!client.throttling_sustained());
}

#[tokio::test]
#[ignore = "talks to STS and EC2; see module docs"]
async fn web_identity_exchange() {
    let source = web_identity_source();
    let first = source.credentials().await.expect("exchange");
    assert!(!first.access_key_id.is_empty());
    assert!(!first.secret_access_key.is_empty());
    assert!(first.session_token.is_some(), "a role session has a token");
    // Cached: no second exchange, the same session.
    let again = source.credentials().await.expect("cached");
    assert_eq!(again.access_key_id, first.access_key_id);

    // The session signs a call EC2 accepts.
    let client = Ec2Client::new(&env(ENV_REGION), Arc::new(source)).expect("client");
    let zones = client
        .availability_zones()
        .await
        .expect("signed with the session");
    assert!(!zones.is_empty());
}

/// A static key that calls `sts:AssumeRole` (ADR-0185 Decision 2): the key
/// signs the STS call, the session signs one `DescribeAvailabilityZones`.
/// Takes `AWS_REGION`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` (no
/// session token needed), `AWS_ASSUME_ROLE_ARN` and, if the role's trust
/// policy has an `sts:ExternalId` condition, `AWS_ASSUME_ROLE_EXTERNAL_ID`.
/// Prints that it worked and the zone names, nothing else.
#[tokio::test]
#[ignore = "talks to STS and EC2; see module docs"]
async fn assume_role_with_a_static_key() {
    install_provider();
    let required = [
        ENV_REGION,
        ENV_ACCESS_KEY_ID,
        ENV_SECRET_ACCESS_KEY,
        ENV_ASSUME_ROLE_ARN,
    ];
    let missing: Vec<&str> = required.into_iter().filter(|n| var(n).is_none()).collect();
    assert!(
        missing.is_empty(),
        "assume_role_with_a_static_key needs {}; see this file's module docs",
        missing.join(", ")
    );
    let region = env(ENV_REGION);
    let base = StaticSource::from_lookup(var).expect("static key");
    let mut config = AssumeRoleConfig::new(
        &region,
        &env(ENV_ASSUME_ROLE_ARN),
        DEFAULT_SESSION_NAME,
        Arc::new(base),
    );
    config.external_id = var(ENV_ASSUME_ROLE_EXTERNAL_ID);
    let source = Arc::new(AssumeRoleSource::new(config).expect("assume role source"));

    let first = source.credentials().await.expect("AssumeRole");
    assert!(first.session_token.is_some(), "a role session has a token");
    let again = source.credentials().await.expect("cached");
    assert_eq!(again.access_key_id, first.access_key_id, "cached session");

    let client = Ec2Client::new(&region, source).expect("client");
    let zones = client
        .availability_zones()
        .await
        .expect("signed with the role session");
    assert!(!zones.is_empty(), "the region has no zones");
    let names: Vec<&str> = zones.iter().map(|z| z.name.as_str()).collect();
    println!("assume role with a static key worked; zones {names:?}");
}

fn run_request(uid: &str) -> RunInstancesRequest {
    let zone = env("AWS_ZONE");
    let owner = OwnershipTags::new(uid, LIVE_KIND, LIVE_NAMESPACE, LIVE_PROVIDER);
    let name = format!("{LIVE_NAME_PREFIX}{}", &uid[..UID_GROUPS[0]]);
    let tags = owner
        .resource_tags(Some(&name), &BTreeMap::new())
        .expect("tags");
    let root_gib = env_or("AWS_ROOT_GIB", &DEFAULT_ROOT_GIB.to_string())
        .parse()
        .expect("AWS_ROOT_GIB is a whole number");
    RunInstancesRequest {
        image_id: env("AWS_IMAGE_ID"),
        instance_type: env_or("AWS_INSTANCE_TYPE", DEFAULT_INSTANCE_TYPE),
        client_token: client_token_for(uid, &zone),
        zone_name: zone,
        subnet_id: env("AWS_SUBNET_ID"),
        security_group_ids: vec![env("AWS_SECURITY_GROUP_ID")],
        root_device_name: env_or("AWS_ROOT_DEVICE", DEFAULT_ROOT_DEVICE),
        root_volume_size_gib: root_gib,
        volume_type: VolumeType::Gp3,
        iops: None,
        throughput: None,
        kms_key_id: None,
        user_data: USER_DATA.to_vec(),
        instance_tags: tags.clone(),
        volume_tags: tags.clone(),
        network_interface_tags: tags,
        host_id: None,
        enclave_enabled: false,
    }
}

/// Everything between the create and the terminate; an error is reported
/// after the instance is gone.
async fn observe(client: &Ec2Client, instance_id: &str, uid: &str) -> Result<(), String> {
    let shown = short(instance_id);
    let deadline = Instant::now() + RUNNING_TIMEOUT;
    loop {
        // Not visible yet just after the create is `None`, not gone.
        let seen = client
            .describe_instance(instance_id)
            .await
            .map_err(|e| format!("describe {shown}: {e}"))?;
        let state = seen.map(|i| i.state);
        if state == Some(InstanceState::Running) {
            break;
        }
        if state.as_ref().is_some_and(InstanceState::is_gone) {
            return Err(format!("{shown} went to {state:?} before running"));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "{shown} not running after {RUNNING_TIMEOUT:?}: {state:?}"
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    println!("{shown} running");

    let console = client
        .console_output(instance_id)
        .await
        .map_err(|e| format!("console: {e}"))?;
    let ready = ready_state(&console, instance_id) == ReadyState::Ready;
    println!(
        "console: {} bytes, ready marker present: {ready}",
        console.len()
    );

    // EC2 answers `InstanceTpmEkPub.NotFound` for a while after `running`
    // (seen live 2026-11-27): the EK is published some time into boot, so
    // not-found here means "not yet" and is retried to a deadline.
    let running_at = Instant::now();
    for key_type in [EkKeyType::Rsa2048, EkKeyType::EccSecP384] {
        let deadline = Instant::now() + EK_TIMEOUT;
        let ek = loop {
            match client.tpm_ek_pub(instance_id, key_type).await {
                Ok(ek) => break ek,
                Err(e) if e.is_not_found() && Instant::now() < deadline => {
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
                Err(e) => return Err(format!("EK {}: {e}", key_type.as_str())),
            }
        };
        println!(
            "EK {} ({}): sha256 {}, readable {:?} after running",
            key_type.as_str(),
            ek.key_format,
            sha256_hex(&ek.key_value),
            running_at.elapsed()
        );
    }

    client
        .disable_instance_metadata(instance_id)
        .await
        .map_err(|e| format!("disable IMDS: {e}"))?;
    println!("IMDS disabled");

    let found = client
        .find_instances_by_tag(TAG_OWNER_UID, uid)
        .await
        .map_err(|e| format!("find by owner tag: {e}"))?;
    if !found.iter().any(|i| i.instance_id == instance_id) {
        return Err(format!("{shown} not found by its owner tag"));
    }
    println!("found by owner tag ({} instance(s))", found.len());

    let volumes = client
        .find_volumes_by_tag(TAG_OWNER_UID, uid)
        .await
        .map_err(|e| format!("find volumes by owner tag: {e}"))?;
    if !volumes.iter().any(|v| {
        v.state == VolumeState::InUse && v.attachments.iter().any(|a| a.instance_id == instance_id)
    }) {
        return Err(format!(
            "{shown}'s root volume not found in use by its owner tag: {} volume(s)",
            volumes.len()
        ));
    }
    println!("root volume found by owner tag, in use");
    Ok(())
}

/// After the terminate: waits until every volume tagged with `uid` is
/// deleting or gone, deleting any left `available`, as the machine
/// finalizer does.
async fn volumes_gone(client: &Ec2Client, uid: &str) -> Result<(), String> {
    let deadline = Instant::now() + TERMINATE_TIMEOUT;
    loop {
        let volumes = client
            .find_volumes_by_tag(TAG_OWNER_UID, uid)
            .await
            .map_err(|e| format!("find volumes by owner tag: {e}"))?;
        let mut left = 0;
        for volume in &volumes {
            if volume.state.is_gone() {
                continue;
            }
            left += 1;
            if !volume.state.is_deletable() {
                continue;
            }
            match client.delete_volume(&volume.volume_id).await {
                Ok(()) => println!("deleted a leftover {} volume", volume.state.as_str()),
                Err(e) if e.is_not_found() => {}
                Err(e) => return Err(format!("delete volume: {e}")),
            }
        }
        if left == 0 {
            println!("no volume left by the owner tag");
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "{left} volume(s) tagged with the owner still not deleting after {TERMINATE_TIMEOUT:?}"
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Terminates and waits for `shutting-down` or `terminated`.
async fn terminate(client: &Ec2Client, instance_id: &str) -> Result<(), String> {
    let shown = short(instance_id);
    let state = client
        .terminate_instance(instance_id)
        .await
        .map_err(|e| format!("terminate {shown}: {e}"))?;
    println!("terminate {shown}: {state:?}");
    let deadline = Instant::now() + TERMINATE_TIMEOUT;
    loop {
        let state = client
            .describe_instance(instance_id)
            .await
            .map_err(|e| format!("describe {shown}: {e}"))?
            .map(|i| i.state);
        if matches!(
            state,
            None | Some(InstanceState::ShuttingDown | InstanceState::Terminated)
        ) {
            println!("{shown}: {state:?}");
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "{shown} still {state:?} after {TERMINATE_TIMEOUT:?}"
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// The cost guard (ADR-0158 Decision 8): fails, naming each one, when an
/// earlier run left an instance or a volume tagged as this test's. Never
/// deletes what it finds.
async fn refuse_leftovers(client: &Ec2Client) {
    let provider = format!("{LIVE_NAMESPACE}.{LIVE_PROVIDER}");
    let pattern = format!("{LIVE_NAME_PREFIX}{FILTER_WILDCARD}");
    let instances = client
        .find_instances_by_tag(TAG_NAME, &pattern)
        .await
        .unwrap_or_else(|e| panic!("{LIVE_SUITE}: listing earlier runs' instances: {e}"));
    let volumes = client
        .find_volumes_by_tag(TAG_NAME, &pattern)
        .await
        .unwrap_or_else(|e| panic!("{LIVE_SUITE}: listing earlier runs' volumes: {e}"));
    let mut found: Vec<Leftover> = still_held(&instances, &provider)
        .into_iter()
        .map(|i| Leftover::new("instance", &short(&i.instance_id), i.state.as_str()))
        .collect();
    found.extend(
        still_held(&volumes, &provider)
            .into_iter()
            .map(|v| Leftover::new("volume", &short(&v.volume_id), v.state.as_str())),
    );
    let marker = format!("banlieue-provider={provider} and {TAG_NAME}={pattern}");
    if let Err(message) = ensure_none_left(LIVE_SUITE, &marker, &found) {
        panic!("{message}");
    }
}

#[tokio::test]
#[ignore = "launches and terminates one EC2 instance; see module docs"]
async fn run_observe_terminate() {
    let client = client();
    refuse_leftovers(&client).await;
    let uid = random_uid();
    let request = run_request(&uid);

    let instance_id = match client.run_instance(&request).await {
        Ok(id) => id,
        Err(e) => {
            // A create that failed after EC2 accepted it may still have
            // left an instance: sweep by the owner tag before failing.
            if let Ok(left) = client.find_instances_by_tag(TAG_OWNER_UID, &uid).await {
                for instance in left {
                    let _ = terminate(&client, &instance.instance_id).await;
                }
            }
            panic!("RunInstances: {e}");
        }
    };
    println!("launched {}", short(&instance_id));

    let outcome = observe(&client, &instance_id, &uid).await;
    // Always, whatever `observe` found.
    let terminated = terminate(&client, &instance_id).await;
    let volumes = volumes_gone(&client, &uid).await;

    outcome.expect("observe");
    terminated.expect("terminate");
    volumes.expect("volumes");
}

/// Service Quotas over AWS JSON 1.1, through the same signer: the Running
/// On-Demand Standard quota, and the usage counted from the region's active
/// instances the way the provider counts it.
#[tokio::test]
#[ignore = "talks to Service Quotas and EC2; see module docs"]
async fn reads_the_vcpu_quota_and_its_usage() {
    let client = client();
    let quota = client
        .ec2_service_quota(QUOTA_STANDARD)
        .await
        .expect("GetServiceQuota")
        .unwrap_or_else(|| panic!("Service Quotas has no {QUOTA_STANDARD} for ec2"));
    assert_eq!(quota.quota_code, QUOTA_STANDARD);
    assert_eq!(quota.service_code, "ec2");
    assert!(quota.whole_units() > 0, "{quota:?}");

    let active = client
        .find_active_instances()
        .await
        .expect("DescribeInstances by state");
    let standard: Vec<String> = active
        .iter()
        .filter(|i| i.is_on_demand() && vcpu_quota_code(&i.instance_type) == Some(QUOTA_STANDARD))
        .map(|i| i.instance_type.clone())
        .collect();
    let mut used: u32 = 0;
    if !standard.is_empty() {
        let mut distinct = standard.clone();
        distinct.sort();
        distinct.dedup();
        let infos = client
            .instance_types(&distinct)
            .await
            .expect("DescribeInstanceTypes");
        for t in &standard {
            let info = infos
                .iter()
                .find(|i| &i.instance_type == t)
                .unwrap_or_else(|| panic!("{t} not described"));
            used += info.default_vcpus;
        }
    }
    println!(
        "{} ({}): {} vCPUs, {used} in use by {} instance(s), headroom {}",
        quota.quota_name,
        quota.quota_code,
        quota.whole_units(),
        standard.len(),
        quota.whole_units().saturating_sub(used)
    );
    assert!(!client.throttling_sustained());
}
