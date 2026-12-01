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
        let mut argv = vec!["ec2"];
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
            "ec2-cc",
            "--watch-namespace-selector",
            "banlieue.io/tenant=true",
        ]);
        assert_eq!(cli.web_identity_token_file, Path::new("/tmp/token"));
        assert_eq!(cli.provider_name.as_deref(), Some("ec2-cc"));
        assert_eq!(
            cli.watch_namespace_selector.as_deref(),
            Some("banlieue.io/tenant=true")
        );
    }

    #[test]
    fn the_role_names_the_binary() {
        assert_eq!(ROLE, "banlieue-provider-ec2");
    }
    // ----- publishing (roadmap 24 phase D) ---------------------------------------------------

    #[test]
    fn without_a_publish_image_publishing_is_off() {
        let cli = parse(&[]);
        assert_eq!(cli.publish_image, None);
        assert_eq!(cli.build_namespace, "banlieue-imagebuild");
        assert_eq!(cli.publisher_service_account, "banlieue-ec2-publisher");
        assert!(publish_config(&cli).expect("valid").is_none());
    }

    #[test]
    fn a_publish_image_turns_it_on_with_web_identity_by_default() {
        let cli = parse(&["--publish-image", "registry.example.com/banlieue:dev"]);
        let config = publish_config(&cli).expect("valid").expect("on");
        assert_eq!(config.image, "registry.example.com/banlieue:dev");
        assert_eq!(config.build_namespace, "banlieue-imagebuild");
        assert_eq!(config.service_account, "banlieue-ec2-publisher");
        assert_eq!(config.credentials, JobCredentials::WebIdentity);
    }

    /// The operator passes every backend the image the provider runs as
    /// `--import-image`, as Azure takes it: for EC2 that is the publish Job's
    /// image, so an operator-managed provider publishes on its own version.
    #[test]
    fn the_operators_import_image_flag_turns_publishing_on() {
        let cli = parse(&["--import-image", "registry.example.com/banlieue:dev"]);
        let config = publish_config(&cli).expect("valid").expect("on");
        assert_eq!(config.image, "registry.example.com/banlieue:dev");
        assert_eq!(config.service_account, "banlieue-ec2-publisher");
    }

    /// The operator's `--build-toleration` reaches the publish Job, whose
    /// placement follows the artifacts volume it mounts.
    #[test]
    fn build_tolerations_reach_the_publish_job() {
        let cli = parse(&[
            "--import-image",
            "registry.example.com/banlieue:dev",
            "--build-toleration",
            "dedicated=imagebuild:NoSchedule",
        ]);
        let config = publish_config(&cli).expect("valid").expect("on");
        assert_eq!(config.tolerations.len(), 1);
        assert_eq!(config.tolerations[0].key.as_deref(), Some("dedicated"));
        assert_eq!(config.tolerations[0].value.as_deref(), Some("imagebuild"));
        assert_eq!(config.tolerations[0].effect.as_deref(), Some("NoSchedule"));
    }

    /// A malformed toleration fails the process at startup, not later as an
    /// unschedulable Job.
    #[test]
    fn a_malformed_build_toleration_is_refused() {
        let cli = parse(&[
            "--publish-image",
            "registry.example.com/banlieue:dev",
            "--build-toleration",
            "no-effect-here",
        ]);
        assert!(publish_config(&cli).is_err());
    }

    #[test]
    fn a_credentials_secret_switches_the_job_to_the_access_key() {
        let cli = parse(&[
            "--publish-image",
            "registry.example.com/banlieue:dev",
            "--publish-credentials-secret",
            "aws-ec2-credentials",
            "--build-namespace",
            "image-builds",
        ]);
        let config = publish_config(&cli).expect("valid").expect("on");
        assert_eq!(
            config.credentials,
            JobCredentials::AccessKey {
                secret_name: "aws-ec2-credentials".into()
            }
        );
        assert_eq!(config.build_namespace, "image-builds");
    }

    #[test]
    fn a_job_maps_to_the_vmimage_its_label_names() {
        use k8s_openapi::api::batch::v1::Job;
        use kube::api::ObjectMeta;

        let labelled = Job {
            metadata: ObjectMeta {
                labels: Some(std::collections::BTreeMap::from([(
                    LABEL_VMIMAGE.to_string(),
                    "kairos".to_string(),
                )])),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            vmimage_ref_from_job(labelled).map(|r| r.name),
            Some("kairos".to_string())
        );
        assert!(vmimage_ref_from_job(Job::default()).is_none());
    }

    #[test]
    fn the_access_key_secret_flag_is_optional_and_parsed() {
        assert!(parse(&[]).access_key_secret.is_none());
        let cli = parse(&["--access-key-secret", "banlieue-system/aws-keys"]);
        assert_eq!(
            cli.access_key_secret.as_deref(),
            Some("banlieue-system/aws-keys")
        );
    }
}
