// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `app.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::test_fixtures::config;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        cli: Cli,
    }

    fn parse(args: &[&str]) -> Cli {
        let mut argv = vec!["cloud-hypervisor"];
        argv.extend_from_slice(args);
        Wrapper::parse_from(argv).cli
    }

    fn selector(labels: &[(&str, &str)]) -> LabelSelector {
        LabelSelector {
            match_labels: labels
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    /// No selector, or an empty one, serves the home namespace only; never
    /// every namespace (ADR-0133 Decision 11).
    #[test]
    fn no_or_empty_selector_serves_home_only() {
        for s in [None, Some(LabelSelector::default())] {
            let scope = provider_scope(s.as_ref(), "banlieue-system").unwrap();
            assert_eq!(scope.home(), "banlieue-system");
            assert_eq!(scope.selector(), None);
        }
    }

    #[test]
    fn a_selector_is_rendered_and_home_stays_the_provider_namespace() {
        let s = selector(&[("banlieue.io/tenant", "true")]);
        let scope = provider_scope(Some(&s), "banlieue-system").unwrap();
        assert_eq!(scope.home(), "banlieue-system");
        assert_eq!(scope.selector(), Some("banlieue.io/tenant=true"));
    }

    #[test]
    fn defaults_are_production() {
        let cli = parse(&[]);
        assert_eq!(cli.config, PathBuf::from(DEFAULT_CONFIG_PATH));
        assert_eq!(cli.bus, BusArg::System);
        assert!(!cli.no_leader_elect);
        assert_eq!(cli.health_port, DEFAULT_HEALTH_PORT);
        assert_eq!(cli.metrics_port, DEFAULT_METRICS_PORT);
    }

    #[test]
    fn metrics_port_is_configurable() {
        let cli = parse(&["--metrics-port", "9464"]);
        assert_eq!(cli.metrics_port, 9464);
    }

    #[test]
    fn session_bus_is_selectable_for_development() {
        let cli = parse(&["--bus", "session", "--config", "/tmp/x.toml"]);
        assert_eq!(cli.bus, BusArg::Session);
        assert_eq!(systemd::Bus::from(cli.bus), systemd::Bus::Session);
        assert_eq!(cli.config, PathBuf::from("/tmp/x.toml"));
    }

    #[test]
    /// The Lease is the one the operator's Role grants an External
    /// provider by name: the operator's workload name for this Provider.
    fn the_lease_is_the_one_the_operator_grants() {
        let lc = leader_config(&config(), "cloud-hypervisor", Some("id-1".into()));
        assert_eq!(lc.namespace, "banlieue-system");
        assert_eq!(
            lc.lease_name,
            banlieue_provider_sdk::naming::workload_name("cloud-hypervisor", "ch-a")
        );
        assert_eq!(lc.identity, "id-1");
    }

    #[test]
    fn the_provider_watch_is_narrowed_to_this_host() {
        let wc = provider_watch_config(&config());
        assert_eq!(wc.field_selector.as_deref(), Some("metadata.name=ch-a"));
    }

    /// The import unit's command line parses back into the subcommand.
    #[test]
    fn the_import_subcommand_parses_after_the_config_flag() {
        let cli = parse(&[
            "--config",
            "/etc/banlieue/cloud-hypervisor.toml",
            "import",
            "--reference",
            "registry.internal:5000/d@sha256:0",
            "--file",
            "sha256-0.raw",
        ]);
        assert_eq!(
            cli.config,
            std::path::Path::new("/etc/banlieue/cloud-hypervisor.toml")
        );
        let Some(ChCommand::Import(args)) = cli.command else {
            panic!("expected import");
        };
        assert_eq!(args.file, "sha256-0.raw");
    }

    /// The served form: the unit passes the target through its environment
    /// file, but the same names work as flags.
    #[test]
    fn the_import_subcommand_takes_a_served_target() {
        let cli = parse(&[
            "import",
            "--file",
            "gw-0.raw",
            "--served-file",
            "gw-0.raw.gz",
            "--vmimage-name",
            "gw",
            "--raw-size",
            "4096",
        ]);
        let Some(ChCommand::Import(args)) = cli.command else {
            panic!("expected import");
        };
        assert_eq!(args.served_file.as_deref(), Some("gw-0.raw.gz"));
        assert_eq!(args.vmimage_name.as_deref(), Some("gw"));
        assert_eq!(args.raw_size, Some(4096));
        assert!(args.reference.is_none());
    }
}
