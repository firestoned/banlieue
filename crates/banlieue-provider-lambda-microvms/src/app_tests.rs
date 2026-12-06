// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `app.rs`.

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        cli: Cli,
    }

    fn parse(args: &[&str]) -> Cli {
        let mut argv = vec!["lambda-microvms"];
        argv.extend_from_slice(args);
        Wrapper::parse_from(argv).cli
    }

    #[test]
    fn defaults_are_applied() {
        let cli = parse(&[]);
        assert_eq!(cli.health_port, DEFAULT_HEALTH_PORT);
        assert!(!cli.no_leader_elect);
        assert_eq!(cli.leader_election_id, DEFAULT_LEADER_ELECTION_ID);
        assert_eq!(cli.provider_name, None);
        assert_eq!(cli.watch_namespace_selector, None);
    }

    /// ADR-0159: the token path defaults to where the operator mounts it
    /// (unless the environment overrides it, as the operator does).
    #[test]
    fn the_token_file_defaults_to_the_projected_token_path() {
        if std::env::var_os("AWS_WEB_IDENTITY_TOKEN_FILE").is_some() {
            return;
        }
        assert_eq!(
            parse(&[]).web_identity_token_file,
            Path::new(DEFAULT_WEB_IDENTITY_TOKEN_FILE)
        );
    }

    #[test]
    fn the_token_file_and_scope_flags_are_parsed() {
        let cli = parse(&[
            "--web-identity-token-file",
            "/tmp/token",
            "--provider-name",
            "lmvm-cc",
            "--watch-namespace-selector",
            "banlieue.io/tenant=true",
        ]);
        assert_eq!(cli.web_identity_token_file, Path::new("/tmp/token"));
        assert_eq!(cli.provider_name.as_deref(), Some("lmvm-cc"));
        assert_eq!(
            cli.watch_namespace_selector.as_deref(),
            Some("banlieue.io/tenant=true")
        );
    }

    /// ADR-0169 Decision 3: five launches a second by default, configurable.
    #[test]
    fn the_launch_rate_defaults_to_the_accounts_and_is_configurable() {
        if std::env::var_os("BANLIEUE_LAMBDA_MICROVMS_LAUNCHES_PER_SECOND").is_some() {
            return;
        }
        assert_eq!(
            parse(&[]).launches_per_second.get(),
            DEFAULT_LAUNCHES_PER_SECOND
        );
        assert_eq!(
            parse(&["--launches-per-second", "2"])
                .launches_per_second
                .get(),
            2
        );
    }

    #[test]
    fn a_launch_rate_of_zero_is_refused() {
        let parsed = Wrapper::try_parse_from(["lambda-microvms", "--launches-per-second", "0"]);
        assert!(parsed.is_err());
    }

    /// The quota codes are not published by AWS: configuration only, per
    /// architecture, and a blank one is none.
    #[test]
    fn the_quota_codes_come_from_the_flags() {
        let cli = parse(&[
            "--arm64-memory-quota-code",
            "L-0000AAAA",
            "--amd64-memory-quota-code",
            " ",
        ]);
        let quota = cli.quota_config();
        assert_eq!(quota.arm64_code.as_deref(), Some("L-0000AAAA"));
        assert_eq!(quota.amd64_code, None);
        assert_eq!(quota.service_code, DEFAULT_QUOTA_SERVICE_CODE);
        assert_eq!(quota.unit_mib, DEFAULT_QUOTA_UNIT_MIB);
    }

    /// The operator passes every backend `--import-image` and
    /// `--build-toleration`: the image the provider runs becomes the publish
    /// Job's, in the build namespace, as the publisher ServiceAccount.
    #[test]
    fn the_operators_common_flags_turn_publishing_on() {
        let cli = parse(&[
            "--import-image",
            "ghcr.io/firestoned/banlieue:v0.7.1",
            "--build-toleration",
            "dedicated=build:NoSchedule",
        ]);
        let config = publish_config(&cli).expect("valid").expect("publishing on");
        assert_eq!(config.image, "ghcr.io/firestoned/banlieue:v0.7.1");
        assert_eq!(config.build_namespace, DEFAULT_BUILD_NAMESPACE);
        assert_eq!(config.service_account, DEFAULT_PUBLISHER_SERVICE_ACCOUNT);
        assert_eq!(config.tolerations.len(), 1);
    }

    /// No publish image, no publishing: a `BuildContext` row says
    /// `PublishNotEnabled`, a blank image too.
    #[test]
    fn publishing_is_off_without_a_publish_image() {
        if std::env::var_os("BANLIEUE_PUBLISH_IMAGE").is_some() {
            return;
        }
        assert_eq!(publish_config(&parse(&[])).expect("valid"), None);
        let blank = parse(&["--publish-image", " "]);
        assert_eq!(publish_config(&blank).expect("valid"), None);
    }

    /// A malformed toleration fails the process at startup.
    #[test]
    fn a_malformed_build_toleration_is_refused() {
        let cli = parse(&["--publish-image", "img", "--build-toleration", "no-effect"]);
        assert!(publish_config(&cli).is_err());
    }

    /// The build namespace and the publisher can be moved.
    #[test]
    fn the_build_namespace_and_publisher_are_flags() {
        let cli = parse(&[
            "--publish-image",
            "img",
            "--build-namespace",
            "builds",
            "--publisher-service-account",
            "lmvm-publisher",
        ]);
        let config = publish_config(&cli).expect("valid").expect("on");
        assert_eq!(config.build_namespace, "builds");
        assert_eq!(config.service_account, "lmvm-publisher");
    }

    /// A Job's `banlieue.io/vmimage` label names the `VMImage` to wake; a Job
    /// without it wakes nothing.
    #[test]
    fn a_job_maps_back_to_its_vmimage_by_label() {
        use k8s_openapi::api::batch::v1::Job;

        let mut job = Job::default();
        assert!(vmimage_ref_from_job(job.clone()).is_none());
        job.metadata.labels = Some(std::collections::BTreeMap::from([(
            LABEL_VMIMAGE.to_string(),
            "sandbox".to_string(),
        )]));
        let r = vmimage_ref_from_job(job).expect("a reference");
        assert_eq!(r.name, "sandbox");
    }
}
