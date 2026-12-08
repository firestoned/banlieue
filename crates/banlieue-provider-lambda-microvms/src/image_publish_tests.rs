// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `image_publish.rs`: flag parsing, the plan, credentials and
//! the termination message, against the fakes.

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_trait::async_trait;
    use banlieue_api::banlieue::LambdaMicrovmImages;
    use banlieue_aws::FakeLambdaMicrovms;
    use banlieue_aws::LambdaMicrovmsApi;
    use banlieue_aws::fake_lambda_microvms::FAKE_BASE_VERSION;
    use banlieue_aws::fake_s3::FakeS3;
    use banlieue_aws::lambda_microvms::{Architecture, HookState, MicrovmImageVersionState};
    use clap::Parser;

    use super::super::*;
    use crate::publish::{ErrorCode, sha256_hex};

    const CONTEXT: &[u8] = b"PK fake zip: Dockerfile";
    const UID: &str = "0f3c5a2e-1111-4222-8333-444455556666";

    #[derive(Debug, Parser)]
    struct TestCli {
        #[command(subcommand)]
        command: LambdaMicrovmsCommand,
    }

    #[derive(Debug, Parser)]
    struct TestProviderCli {
        #[command(flatten)]
        cli: ProviderCli,
    }

    fn publish_argv(extra: &[&str]) -> Vec<String> {
        let checksum = format!("sha256:{}", sha256_hex(CONTEXT));
        let mut argv: Vec<String> = [
            "test",
            "publish-image",
            "--mode",
            "publish",
            "--region",
            "ca-central-1",
            "--role-arn",
            "arn:aws:iam::111122223333:role/banlieue-lmvm-publisher",
            "--provider",
            "lmvm-cc",
            "--provider-namespace",
            "banlieue-system",
            "--vmimage",
            "sandbox",
            "--vmimage-uid",
            UID,
            "--source-url",
            "https://bar.foo.io/context.zip",
            "--checksum",
            &checksum,
            "--staging-bucket",
            "banlieue-staging-example",
            "--build-role-arn",
            "arn:aws:iam::111122223333:role/banlieue-build",
            "--architecture",
            "arm64",
            "--base-image",
            "al2023-1",
            "--base-image-version",
            FAKE_BASE_VERSION,
            "--port",
            "8080",
            "--hook",
            "run",
            "--hook",
            "terminate",
            "--ready-timeout-seconds",
            "120",
            "--size",
            "512",
            "--size",
            "2048",
            "--extra-tag",
            "cost-centre=1234",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        argv.extend(extra.iter().map(ToString::to_string));
        argv
    }

    fn parse(argv: &[String]) -> PublishImageArgs {
        let LambdaMicrovmsCommand::PublishImage(args) = TestCli::parse_from(argv).command;
        args
    }

    fn delete_args(mode: &str, extra: &[&str]) -> PublishImageArgs {
        let mut owned = vec!["--vmimage-uid", UID];
        owned.extend_from_slice(extra);
        unowned_args(mode, &owned)
    }

    /// Prune or delete flags without `--vmimage-uid` unless `extra` has it.
    fn unowned_args(mode: &str, extra: &[&str]) -> PublishImageArgs {
        let mut argv: Vec<String> = [
            "test",
            "publish-image",
            "--mode",
            mode,
            "--region",
            "ca-central-1",
            "--provider",
            "lmvm-cc",
            "--provider-namespace",
            "banlieue-system",
        ]
        .iter()
        .map(ToString::to_string)
        .collect();
        argv.extend(extra.iter().map(ToString::to_string));
        parse(&argv)
    }

    /// `(deletedVersions, deletedImages)` of a success line.
    fn counts(line: &str) -> (u64, u64) {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        (
            v["deletedVersions"].as_u64().unwrap(),
            v["deletedImages"].as_u64().unwrap(),
        )
    }

    struct Fixed;

    #[async_trait]
    impl ContextFetcher for Fixed {
        async fn fetch(&self, _source: &ContextSource) -> Result<Vec<u8>, PublishError> {
            Ok(CONTEXT.to_vec())
        }
    }

    fn timings() -> Timings {
        Timings {
            poll_interval: Duration::from_secs(1),
            build_deadline: Duration::from_secs(60),
        }
    }

    async fn complete_builds(fake: &FakeLambdaMicrovms) {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            for image in fake.list_microvm_images(None).await.unwrap() {
                for v in fake
                    .list_microvm_image_versions(&image.image_arn)
                    .await
                    .unwrap()
                {
                    if v.state == MicrovmImageVersionState::Pending {
                        fake.complete_build(&image.image_arn, &v.image_version);
                    }
                }
            }
        }
    }

    // ----- flags --------------------------------------------------------------

    #[test]
    fn the_publish_flags_parse_into_a_plan() {
        let args = parse(&publish_argv(&[]));
        assert_eq!(args.mode, Mode::Publish);
        let plan = plan_from_args(&args).unwrap();
        assert_eq!(plan.sizes, vec![512, 2048]);
        assert_eq!(plan.vmimage_name, "sandbox");
        assert_eq!(plan.checksum_hex, sha256_hex(CONTEXT));
        assert_eq!(plan.architecture, Architecture::Arm64);
        assert!(plan.hooks.run && plan.hooks.terminate);
        assert!(!plan.hooks.suspend && !plan.hooks.resume);
        assert_eq!(plan.extra_tags["cost-centre"], "1234");
        let hooks = plan.service_hooks();
        assert_eq!(hooks.port, 8080);
        let microvm = hooks.microvm.unwrap();
        assert_eq!(microvm.run, Some(HookState::Enabled));
        assert_eq!(microvm.suspend, Some(HookState::Disabled));
        assert_eq!(hooks.image.unwrap().ready_timeout_seconds, Some(120));
    }

    #[test]
    fn amd64_is_the_services_x86_64() {
        let mut argv = publish_argv(&[]);
        let at = argv.iter().position(|a| a == "arm64").unwrap();
        argv[at] = "amd64".into();
        let plan = plan_from_args(&parse(&argv)).unwrap();
        assert_eq!(plan.architecture, Architecture::X86_64);
    }

    #[test]
    fn the_provider_command_still_parses_without_a_subcommand() {
        let cli = TestProviderCli::parse_from(["test", "--provider-name", "lmvm-cc"]);
        assert!(cli.cli.command.is_none());
        let mut argv = vec!["test".to_string(), "--log-format".into(), "json".into()];
        argv.extend(publish_argv(&[]).into_iter().skip(1));
        let cli = TestProviderCli::parse_from(argv);
        assert_eq!(cli.cli.provider.log_format, "json");
        assert!(matches!(
            cli.cli.command,
            Some(LambdaMicrovmsCommand::PublishImage(_))
        ));
    }

    #[test]
    fn missing_or_malformed_publish_flags_are_invalid_arguments() {
        let code = |args: &PublishImageArgs| plan_from_args(args).unwrap_err().code();
        let mut args = parse(&publish_argv(&[]));
        args.checksum = None;
        assert_eq!(code(&args), ErrorCode::InvalidArgument);
        let mut args = parse(&publish_argv(&[]));
        args.vmimage = Some("team-a/sandbox".into());
        assert_eq!(code(&args), ErrorCode::InvalidArgument);
        let mut args = parse(&publish_argv(&[]));
        args.source_url = Some("http://bar.foo.io/c.zip".into());
        assert_eq!(code(&args), ErrorCode::InvalidArgument);
        let mut args = parse(&publish_argv(&[]));
        args.extra_tags = vec!["no-equals".into()];
        assert_eq!(code(&args), ErrorCode::InvalidArgument);
        let mut args = parse(&publish_argv(&[]));
        args.extra_tags = vec!["banlieue-owner-uid=forged".into()];
        assert_eq!(code(&args), ErrorCode::InvalidArgument);
        let mut args = parse(&publish_argv(&[]));
        args.sizes.clear();
        assert_eq!(code(&args), ErrorCode::InvalidArgument);
        let mut args = parse(&publish_argv(&[]));
        args.port = None;
        assert_eq!(code(&args), ErrorCode::InvalidArgument);
    }

    #[test]
    fn an_oci_source_must_be_pinned_and_is_refused_for_now() {
        let mut args = parse(&publish_argv(&[]));
        args.source_url = None;
        args.source_oci = Some("ghcr.io/bar/ctx:latest".into());
        assert_eq!(
            source_from_args(&args).unwrap_err().code(),
            ErrorCode::InvalidArgument
        );
        args.source_oci = Some(format!("ghcr.io/bar/ctx@sha256:{}", sha256_hex(CONTEXT)));
        assert!(matches!(
            source_from_args(&args).unwrap(),
            ContextSource::Oci(_)
        ));
        let err = plan_from_args(&args).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
        args.source_oci = None;
        assert_eq!(
            source_from_args(&args).unwrap_err().code(),
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn vmimage_and_extra_tags_parse_strictly() {
        assert_eq!(parse_vmimage("name").unwrap(), "name");
        assert!(parse_vmimage("").is_err());
        assert!(parse_vmimage("ns/name").is_err());
        assert!(parse_vmimage("/name").is_err());
        let tags = parse_extra_tags(&["a=1".into(), "b=".into()]).unwrap();
        assert_eq!(tags["a"], "1");
        assert_eq!(tags["b"], "");
        assert!(parse_extra_tags(&["a=1".into(), "a=2".into()]).is_err());
        assert!(parse_extra_tags(&["=1".into()]).is_err());
    }

    // ----- credentials --------------------------------------------------------

    #[test]
    fn a_role_needs_the_projected_token_and_no_role_is_the_session() {
        let none = |_: &str| None;
        assert_eq!(
            credential_mode(None, none).unwrap(),
            CredentialMode::Session
        );
        let err = credential_mode(Some("arn:aws:iam::111122223333:role/p"), none).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
        assert!(err.to_string().contains("AWS_WEB_IDENTITY_TOKEN_FILE"));
        let token = |name: &str| {
            (name == "AWS_WEB_IDENTITY_TOKEN_FILE").then(|| "/var/run/token".to_string())
        };
        assert_eq!(
            credential_mode(Some("arn:aws:iam::111122223333:role/p"), token).unwrap(),
            CredentialMode::WebIdentity {
                role_arn: "arn:aws:iam::111122223333:role/p".into(),
                token_file: "/var/run/token".into(),
            }
        );
    }

    #[test]
    fn the_web_identity_source_refuses_a_plain_http_sts_endpoint() {
        // Building the STS client needs the process crypto provider, which
        // `run` installs first; a test cannot rely on another having done so.
        let _ = banlieue_tls::install_default_crypto_provider();
        let mut args = parse(&publish_argv(&[]));
        let mode = CredentialMode::WebIdentity {
            role_arn: "arn:aws:iam::111122223333:role/p".into(),
            token_file: "/var/run/token".into(),
        };
        let lookup = |_: &str| None;
        assert!(credential_source(&args, &mode, &lookup).is_ok());
        args.sts_endpoint = Some("http://sts.bar.foo.io".into());
        assert_eq!(
            credential_source(&args, &mode, &lookup)
                .err()
                .map(|e| e.code()),
            Some(ErrorCode::InvalidArgument)
        );
    }

    // ----- the termination message --------------------------------------------

    #[test]
    fn error_lines_carry_the_code_on_one_capped_line() {
        let err = PublishError::BuildFailed(format!("line one\nline two {}", "x".repeat(5000)));
        let line = error_line(&err);
        assert!(!line.contains('\n'));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["error"], "BuildFailed");
        assert_eq!(
            value["message"].as_str().unwrap().chars().count(),
            MAX_ERROR_MESSAGE_CHARS
        );
    }

    #[test]
    fn deleted_lines_are_the_contracts_shape() {
        let line = deleted_line(Deleted {
            versions: 3,
            images: 1,
        });
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).unwrap(),
            serde_json::json!({ "deletedVersions": 3, "deletedImages": 1 })
        );
    }

    #[test]
    fn the_termination_log_is_written_with_a_trailing_newline() {
        let path =
            std::env::temp_dir().join(format!("banlieue-lmvm-termination-{}", std::process::id()));
        write_termination_log(&path, "{\"x\":1}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"x\":1}\n");
        std::fs::remove_file(&path).unwrap();
        // An unwritable path is logged, never a panic.
        write_termination_log(std::path::Path::new("/nonexistent/dir/log"), "x");
    }

    #[test]
    fn urls_are_shown_without_user_information() {
        assert_eq!(
            redact_url("https://user:secret@bar.foo.io/c.zip"),
            "https://bar.foo.io/c.zip"
        );
        assert_eq!(
            redact_url("https://bar.foo.io/a@b"),
            "https://bar.foo.io/a@b"
        );
    }

    #[tokio::test]
    async fn the_https_fetcher_refuses_anything_but_https() {
        let _ = banlieue_tls::install_default_crypto_provider();
        let fetcher = HttpsFetcher::new().unwrap();
        let err = fetcher
            .fetch(&ContextSource::Https("http://bar.foo.io/c.zip".into()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
        let err = fetcher
            .fetch(&ContextSource::Oci("ghcr.io/bar/c@sha256:00".into()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
    }

    // ----- execute ------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn a_publish_run_writes_the_rows_shape_and_prune_and_delete_count() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let s3 = FakeS3::new();
        let args = parse(&publish_argv(&[]));
        let line = tokio::select! {
            line = execute(&args, &fake, Some(&s3), &Fixed, timings()) => line.unwrap(),
            () = complete_builds(&fake) => unreachable!(),
        };
        let images: LambdaMicrovmImages = serde_json::from_str(&line).unwrap();
        assert_eq!(images.images.len(), 2);
        assert_eq!(serde_json::to_string(&images).unwrap(), line);
        let arn = images.image_for(512).unwrap().image_arn.clone();

        let prune_args = delete_args("prune", &["--image-arn", &arn, "--keep-version", "1.0"]);
        let line = execute(&prune_args, &fake, None, &Fixed, timings())
            .await
            .unwrap();
        assert_eq!(counts(&line), (0, 0));

        let two = images.image_for(2048).unwrap().image_arn.clone();
        let delete = delete_args("delete", &["--image-arn", &arn, "--image-arn", &two]);
        let line = execute(&delete, &fake, None, &Fixed, timings())
            .await
            .unwrap();
        assert_eq!(counts(&line), (2, 2));
    }

    #[tokio::test]
    async fn prune_and_delete_need_the_vmimage_uid() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let arn = fake.add_image("sandbox-512", 512, Architecture::Arm64);
        for args in [
            unowned_args("prune", &["--image-arn", &arn, "--keep-version", "1.0"]),
            unowned_args("delete", &["--image-arn", &arn]),
        ] {
            let err = execute(&args, &fake, None, &Fixed, timings())
                .await
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::InvalidArgument);
        }
        assert!(fake.get_microvm_image(&arn).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn prune_takes_exactly_one_image_and_publish_needs_a_bucket() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let args = delete_args("prune", &["--keep-version", "1.0"]);
        let err = execute(&args, &fake, None, &Fixed, timings())
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
        let args = parse(&publish_argv(&[]));
        let err = execute(&args, &fake, None, &Fixed, timings())
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
    }
}
