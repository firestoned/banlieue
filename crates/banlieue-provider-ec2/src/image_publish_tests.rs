// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `image_publish.rs`: the flags, and how they become a
//! publish plan. The workflow itself is tested in `publish_tests.rs`.

#[cfg(test)]
mod tests {
    use banlieue_aws::publish::ImageArchitecture;
    use banlieue_aws::tags::{TAG_OWNER_KIND, TAG_OWNER_UID, TAG_PROVIDER, TAG_SOURCE_SHA256};
    use clap::Parser;

    use super::super::*;
    use crate::app::Cli;
    use crate::publish::Resumed;

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        cli: Cli,
    }

    fn parse(args: &[&str]) -> Result<PublishArgs, clap::Error> {
        let mut argv = vec!["ec2", "image-publish"];
        argv.extend_from_slice(args);
        let cli = Wrapper::try_parse_from(argv)?.cli;
        match cli.command {
            Some(Ec2Command::ImagePublish(args)) => Ok(args),
            None => panic!("the image-publish subcommand did not parse"),
        }
    }

    const REQUIRED: [&str; 12] = [
        "--disk",
        "/tmp/disk.raw",
        "--name",
        "sandbox-dev-v0.4.0-rc.5-ec2",
        "--owner-uid",
        "uid-1",
        "--provider-name",
        "aws-ca-central-1",
        "--bucket",
        "staging-bucket",
        "--role-name",
        "vmimport",
    ];

    #[test]
    fn the_required_flags_parse_and_the_rest_default() {
        let args = parse(&REQUIRED).expect("parses");
        assert_eq!(args.mode, Mode::Publish);
        assert_eq!(args.provider_namespace, "banlieue-system");
        assert_eq!(args.arch, Arch::X86_64);
        assert_eq!(args.root_device, "/dev/xvda");
        assert_eq!(args.part_mib, DEFAULT_PART_MIB);
        assert!(!args.tpm);
        assert_eq!(args.checksum, None);
        assert_eq!(args.kms_key_id, None);
    }

    #[test]
    fn delete_needs_no_disk() {
        let args = parse(&[
            "--mode",
            "delete",
            "--name",
            "n",
            "--owner-uid",
            "uid-1",
            "--provider-name",
            "p",
            "--bucket",
            "staging-bucket",
            "--role-name",
            "vmimport",
            "--checksum",
            DIGEST,
        ])
        .expect("a delete names the owner and the digest, not a disk");
        assert_eq!(args.mode, Mode::Delete);
        assert_eq!(args.disk, None);
    }

    #[test]
    fn a_missing_required_flag_is_refused() {
        assert!(parse(&["--name", "n"]).is_err());
    }

    #[test]
    fn a_checksum_may_carry_the_sha256_prefix_and_any_case() {
        assert_eq!(
            normalize_checksum(&format!("sha256:{}", DIGEST.to_uppercase())).unwrap(),
            DIGEST
        );
        assert_eq!(normalize_checksum(DIGEST).unwrap(), DIGEST);
        assert!(normalize_checksum("sha256:abc").is_err());
        assert!(normalize_checksum(&"g".repeat(64)).is_err());
        assert!(normalize_checksum("").is_err());
    }

    #[test]
    fn the_plan_carries_the_owner_the_provider_the_name_and_the_digest_as_tags() {
        let args = parse(&REQUIRED).unwrap();
        let plan = plan_from_args(&args, DIGEST).expect("plan");
        assert_eq!(plan.ami_name, "sandbox-dev-v0.4.0-rc.5-ec2");
        assert_eq!(plan.checksum_hex, DIGEST);
        assert_eq!(plan.bucket, "staging-bucket");
        assert_eq!(plan.role_name, "vmimport");
        assert_eq!(plan.tags[TAG_OWNER_UID], "uid-1");
        assert_eq!(plan.tags[TAG_OWNER_KIND], "VMImage");
        assert_eq!(plan.tags[TAG_PROVIDER], "banlieue-system.aws-ca-central-1");
        assert_eq!(plan.tags["Name"], "sandbox-dev-v0.4.0-rc.5-ec2");
        assert!(
            !plan.tags.contains_key(TAG_SOURCE_SHA256),
            "the digest is in the description, not a tag"
        );
        assert!(!plan.tpm_v2);
        assert_eq!(plan.architecture, ImageArchitecture::X86_64);
    }

    #[test]
    fn tpm_arch_root_size_and_kms_flow_into_the_plan() {
        let mut flags: Vec<&str> = REQUIRED.to_vec();
        flags.extend([
            "--tpm",
            "--arch",
            "arm64",
            "--root-gib",
            "30",
            "--kms-key-id",
            "key-1",
        ]);
        let plan = plan_from_args(&parse(&flags).unwrap(), DIGEST).unwrap();
        assert!(plan.tpm_v2);
        assert_eq!(plan.architecture, ImageArchitecture::Arm64);
        assert_eq!(plan.root_volume_gib, Some(30));
        assert_eq!(plan.kms_key_id.as_deref(), Some("key-1"));
    }

    #[test]
    fn a_name_that_is_not_an_ami_name_is_refused_before_anything_is_sent() {
        let mut flags: Vec<&str> = REQUIRED.to_vec();
        flags[3] = "has space";
        let args = parse(&flags).unwrap();
        assert!(plan_from_args(&args, DIGEST).is_err());
    }

    #[test]
    fn the_part_size_is_in_mib_within_s3s_limits() {
        let mut flags: Vec<&str> = REQUIRED.to_vec();
        flags.extend(["--part-mib", "16"]);
        let options = options_from_args(&parse(&flags).unwrap()).unwrap();
        assert_eq!(options.part_bytes, 16 * 1024 * 1024);

        for bad in ["1", "0", "5121"] {
            let mut flags: Vec<&str> = REQUIRED.to_vec();
            flags.extend(["--part-mib", bad]);
            assert!(options_from_args(&parse(&flags).unwrap()).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_result_is_one_line_naming_the_image_and_the_snapshot() {
        let line = result_line(&Published {
            image_id: "ami-0123456789abcdef0".into(),
            snapshot_id: "snap-0123456789abcdef0".into(),
            resumed: Resumed::Snapshot,
        });
        assert!(!line.contains('\n'));
        assert!(
            line.contains("\"imageId\":\"ami-0123456789abcdef0\""),
            "{line}"
        );
        assert!(
            line.contains("\"snapshotId\":\"snap-0123456789abcdef0\""),
            "{line}"
        );
        assert!(line.contains("\"resumed\":\"Snapshot\""), "{line}");
    }
    // ----- credentials and the failure line --------------------------------------------

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn with_no_role_the_session_in_the_environment_is_used() {
        assert_eq!(
            credential_mode(None, env(&[])).expect("a mode"),
            CredentialMode::Session
        );
    }

    #[test]
    fn a_role_and_a_projected_token_is_a_web_identity_exchange() {
        let mode = credential_mode(
            Some("arn:aws:iam::111122223333:role/publisher"),
            env(&[("AWS_WEB_IDENTITY_TOKEN_FILE", "/var/run/secrets/aws/token")]),
        )
        .expect("a mode");
        assert_eq!(
            mode,
            CredentialMode::WebIdentity {
                role_arn: "arn:aws:iam::111122223333:role/publisher".into(),
                token_file: "/var/run/secrets/aws/token".into(),
            }
        );
    }

    /// ADR-0174 as amended 2026-12-01: there is no access key mode. A role
    /// with no projected token is refused, even with a key in the
    /// environment, and the message names the way out without echoing it.
    #[test]
    fn a_role_without_a_token_is_refused_whatever_key_is_in_the_environment() {
        let err = credential_mode(
            Some("arn:aws:iam::111122223333:role/publisher"),
            env(&[
                ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE"),
                ("AWS_SECRET_ACCESS_KEY", "shh"),
            ]),
        )
        .expect_err("no access key mode");
        let message = err.to_string();
        assert!(message.contains("AWS_WEB_IDENTITY_TOKEN_FILE"), "{message}");
        assert!(!message.contains("AKIDEXAMPLE"), "{message}");
        assert!(!message.contains("shh"), "{message}");
    }

    #[test]
    fn each_mode_builds_a_credential_source_and_a_missing_key_is_named() {
        crate::client::install_default_crypto_provider();
        let args = parse(&REQUIRED).unwrap();
        let keys = env(&[
            ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE"),
            ("AWS_SECRET_ACCESS_KEY", "shh"),
        ]);
        credential_source(&args, &CredentialMode::Session, "ca-central-1", &keys).expect("session");
        let web = CredentialMode::WebIdentity {
            role_arn: "arn:aws:iam::111122223333:role/publisher".into(),
            token_file: "/var/run/secrets/aws/token".into(),
        };
        credential_source(&args, &web, "ca-central-1", &env(&[])).expect("web identity");

        let err = credential_source(&args, &CredentialMode::Session, "ca-central-1", &env(&[]))
            .err()
            .expect("no key");
        assert!(err.to_string().contains("AWS_ACCESS_KEY_ID"), "{err}");
        assert!(!err.to_string().contains("shh"));
    }

    #[test]
    fn a_failure_is_one_json_line_with_a_cut_message() {
        let line = error_line(&anyhow::anyhow!(
            "the snapshot import failed: {}",
            "x".repeat(5000)
        ));
        assert!(!line.contains('\n'));
        assert!(line.contains("\"error\":\"PublishFailed\""), "{line}");
        assert!(
            line.len() < 1500,
            "cut to fit the termination log: {}",
            line.len()
        );
        let multi = error_line(&anyhow::anyhow!("line one\nline two"));
        assert!(!multi.contains('\n'));
    }
    #[test]
    fn extra_tags_are_a_json_object_merged_under_banlieues_own() {
        let mut flags: Vec<&str> = REQUIRED.to_vec();
        flags.extend(["--tags", r#"{"cost-centre":"1234"}"#]);
        let plan = plan_from_args(&parse(&flags).unwrap(), DIGEST).unwrap();
        assert_eq!(plan.tags["cost-centre"], "1234");
        assert_eq!(
            plan.tags[TAG_OWNER_UID], "uid-1",
            "banlieue's own tags always win"
        );
    }

    #[test]
    fn extra_tags_that_are_not_json_or_use_a_reserved_key_are_refused() {
        for bad in [
            "not json",
            r#"["a"]"#,
            r#"{"banlieue-owner-uid":"x"}"#,
            r#"{"Name":"x"}"#,
        ] {
            let mut flags: Vec<&str> = REQUIRED.to_vec();
            flags.extend(["--tags", bad]);
            assert!(
                plan_from_args(&parse(&flags).unwrap(), DIGEST).is_err(),
                "{bad}"
            );
        }
    }

    /// ADR-0186 Decision 1: a `banlieue-` key banlieue does not set is a
    /// configured tag like any other.
    #[test]
    fn extra_tags_may_use_a_banlieue_key_banlieue_does_not_set() {
        let mut flags: Vec<&str> = REQUIRED.to_vec();
        flags.extend(["--tags", r#"{"banlieue-purpose":"banlieue"}"#]);
        let plan = plan_from_args(&parse(&flags).unwrap(), DIGEST).unwrap();
        assert_eq!(plan.tags["banlieue-purpose"], "banlieue");
        assert_eq!(plan.tags[TAG_OWNER_UID], "uid-1");
    }

    /// ADR-0186 Decision 2: `--tag-source-digest` puts the digest on every
    /// resource as a tag; without it the digest is only in the description.
    #[test]
    fn the_digest_is_a_tag_only_when_asked_to_be() {
        let off = plan_from_args(&parse(&REQUIRED).unwrap(), DIGEST).unwrap();
        assert!(!off.tags.contains_key(TAG_SOURCE_SHA256));

        let mut flags: Vec<&str> = REQUIRED.to_vec();
        flags.push("--tag-source-digest");
        let args = parse(&flags).unwrap();
        assert!(args.tag_source_digest);
        let on = plan_from_args(&args, DIGEST).unwrap();
        assert_eq!(on.tags[TAG_SOURCE_SHA256], DIGEST);
        assert_eq!(on.tags[TAG_OWNER_UID], "uid-1", "ownership is unchanged");
        assert_eq!(on.checksum_hex, DIGEST, "the description still carries it");
    }

    /// The most extra tags still fit EC2's 50 per resource beside the
    /// ownership tags, `Name` and the digest tag (ADR-0186 Decision 2).
    #[test]
    fn the_most_extra_tags_and_the_digest_tag_fit_ec2s_limit() {
        let most: BTreeMap<String, String> = (0..banlieue_api::aws::MAX_EXTRA_TAGS)
            .map(|i| (format!("cost-{i}"), "x".to_string()))
            .collect();
        let json = serde_json::to_string(&most).unwrap();
        let mut flags: Vec<&str> = REQUIRED.to_vec();
        flags.extend(["--tags", &json, "--tag-source-digest"]);
        let plan = plan_from_args(&parse(&flags).unwrap(), DIGEST).unwrap();
        assert!(
            plan.tags.len() <= banlieue_aws::tags::MAX_TAGS_PER_RESOURCE,
            "{} tags",
            plan.tags.len()
        );
    }

    #[test]
    fn the_digest_tag_defaults_off_in_the_flags() {
        assert!(!parse(&REQUIRED).unwrap().tag_source_digest);
    }

    /// `banlieue-api` mirrors the set of keys banlieue sets (it does not
    /// depend on `banlieue-cloud`); the two must never drift (ADR-0186).
    #[test]
    fn the_api_mirror_of_the_set_keys_matches_the_cloud_crate() {
        assert_eq!(
            banlieue_api::aws::BANLIEUE_SET_TAG_KEYS,
            banlieue_cloud::tags::BANLIEUE_SET_TAG_KEYS
        );
    }
}
