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
    /// `--build-toleration`: accepted so the workload starts.
    #[test]
    fn the_operators_common_flags_are_accepted() {
        let cli = parse(&[
            "--import-image",
            "ghcr.io/firestoned/banlieue:v0.7.1",
            "--build-toleration",
            "dedicated=build:NoSchedule",
        ]);
        assert!(cli.import_image.is_some());
        assert_eq!(cli.build_toleration.len(), 1);
    }
}
