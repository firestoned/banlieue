// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for the unified `banlieue` CLI dispatch tree.

#[cfg(test)]
mod tests {
    use super::super::*;
    use clap::CommandFactory;

    #[test]
    fn command_tree_is_valid() {
        // clap's own consistency checks (duplicate flags, bad defaults, …).
        Cli::command().debug_assert();
    }

    /// `banlieue host` names the backend it prepares (ADR-0084 Decision 7),
    /// spelled out or as the `ch` alias.
    #[test]
    #[cfg(feature = "host")]
    fn host_cloud_hypervisor_verbs_parse() {
        use banlieue_host::{Backend, Verb};
        for argv in [
            ["banlieue", "host", "cloud-hypervisor", "install"],
            ["banlieue", "host", "ch", "install"],
        ] {
            let cli = Cli::parse_from(argv);
            let Command::Host(host) = cli.command else {
                panic!("expected host subcommand");
            };
            let Backend::CloudHypervisor(ch) = host.backend;
            assert!(matches!(ch.verb, Verb::Install(_)), "{argv:?}");
        }
        for verb in ["preflight", "status", "selftest"] {
            assert!(
                Cli::try_parse_from(["banlieue", "host", "cloud-hypervisor", verb]).is_ok(),
                "{verb}"
            );
        }
    }

    /// The backend-less form is gone, not aliased: it did not say what it
    /// prepares.
    #[test]
    #[cfg(feature = "host")]
    fn host_without_a_backend_is_refused() {
        for verb in ["install", "preflight", "status", "selftest"] {
            assert!(
                Cli::try_parse_from(["banlieue", "host", verb]).is_err(),
                "{verb}"
            );
        }
    }

    #[test]
    fn controller_subcommand_parses() {
        let cli = Cli::parse_from(["banlieue", "controller", "--no-leader-elect"]);
        assert!(matches!(cli.command, Command::Controller(_)));
    }

    #[test]
    #[cfg(feature = "vsphere")]
    fn provider_vsphere_subcommand_parses() {
        let cli = Cli::parse_from(["banlieue", "provider", "vsphere", "--no-leader-elect"]);
        match cli.command {
            Command::Provider(p) => assert!(matches!(p.backend, ProviderBackend::Vsphere(_))),
            _ => panic!("expected provider subcommand"),
        }
    }

    #[test]
    #[cfg(feature = "imagebuilder")]
    fn imagebuilder_subcommand_parses() {
        let cli = Cli::parse_from(["banlieue", "imagebuilder", "--no-leader-elect"]);
        assert!(matches!(cli.command, Command::Imagebuilder(_)));
    }

    #[test]
    #[cfg(feature = "libvirt")]
    fn provider_libvirt_subcommand_parses() {
        let cli = Cli::parse_from(["banlieue", "provider", "libvirt", "--no-leader-elect"]);
        match cli.command {
            Command::Provider(p) => assert!(matches!(p.backend, ProviderBackend::Libvirt(_))),
            _ => panic!("expected provider subcommand"),
        }
    }

    #[test]
    #[cfg(feature = "cloud-hypervisor")]
    fn provider_cloud_hypervisor_subcommand_parses() {
        let cli = Cli::parse_from([
            "banlieue",
            "provider",
            "cloud-hypervisor",
            "--config",
            "/etc/banlieue/cloud-hypervisor.toml",
            "--bus",
            "session",
        ]);
        match cli.command {
            Command::Provider(p) => {
                assert!(matches!(p.backend, ProviderBackend::CloudHypervisor(_)));
            }
            _ => panic!("expected provider subcommand"),
        }
    }

    /// Since ADR-0060's External mode, `banlieue bootstrap` installs the
    /// cluster half of cloud-hypervisor (its ClusterRole and an External
    /// class); the host script installs the host half.
    #[test]
    #[cfg(feature = "proxmox")]
    fn provider_proxmox_subcommand_parses() {
        let cli = Cli::parse_from(["banlieue", "provider", "proxmox", "--no-leader-elect"]);
        match cli.command {
            Command::Provider(p) => assert!(matches!(p.backend, ProviderBackend::Proxmox(_))),
            _ => panic!("expected provider subcommand"),
        }
    }

    /// `banlieue bootstrap` seeds a ProviderClass and installs a ClusterRole
    /// only for backends compiled in.
    #[test]
    #[cfg(feature = "proxmox")]
    fn proxmox_is_a_bootstrap_backend() {
        assert!(COMPILED_BACKENDS.contains(&"proxmox"));
    }

    #[test]
    #[cfg(feature = "azure")]
    fn provider_azure_subcommand_parses() {
        let cli = Cli::parse_from([
            "banlieue",
            "provider",
            "azure",
            "--provider-name",
            "az-east",
            "--no-leader-elect",
        ]);
        match cli.command {
            Command::Provider(p) => assert!(matches!(p.backend, ProviderBackend::Azure(_))),
            _ => panic!("expected provider subcommand"),
        }
    }

    #[test]
    #[cfg(feature = "ec2")]
    fn provider_ec2_subcommand_parses() {
        let cli = Cli::parse_from([
            "banlieue",
            "provider",
            "ec2",
            "--provider-name",
            "ec2-cc",
            "--no-leader-elect",
        ]);
        match cli.command {
            Command::Provider(p) => assert!(matches!(p.backend, ProviderBackend::Ec2(_))),
            _ => panic!("expected provider subcommand"),
        }
    }

    /// A bootstrap backend since roadmap 24 phase E: `banlieue bootstrap`
    /// installs its ClusterRole and seeds its ProviderClass, and the operator
    /// renders its workload.
    #[test]
    #[cfg(feature = "ec2")]
    fn ec2_is_a_bootstrap_backend() {
        assert!(COMPILED_BACKENDS.contains(&"ec2"));
    }

    #[test]
    #[cfg(feature = "lambda-microvms")]
    fn provider_lambda_microvms_subcommand_parses() {
        let cli = Cli::parse_from([
            "banlieue",
            "provider",
            "lambda-microvms",
            "--provider-name",
            "lmvm-cc",
            "--no-leader-elect",
        ]);
        match cli.command {
            Command::Provider(p) => {
                assert!(matches!(p.backend, ProviderBackend::LambdaMicrovms(_)));
            }
            _ => panic!("expected provider subcommand"),
        }
    }

    /// The publish Job's command (roadmap 25 phase E), parsed exactly as the
    /// reconciler's Job passes it.
    #[test]
    #[cfg(feature = "lambda-microvms")]
    fn provider_lambda_microvms_publish_image_parses() {
        use banlieue_provider_lambda_microvms::image_publish::{LambdaMicrovmsCommand, Mode};
        let cli = Cli::parse_from([
            "banlieue",
            "provider",
            "lambda-microvms",
            "publish-image",
            "--mode",
            "delete",
            "--region",
            "ca-central-1",
            "--role-arn",
            "arn:aws:iam::111122223333:role/banlieue-lmvm-publisher",
            "--provider",
            "lmvm-cc",
            "--provider-namespace",
            "banlieue-system",
            "--image-arn",
            "arn:aws:lambda:ca-central-1:111122223333:microvm-image:banlieue-sandbox-512-0123456789ab",
        ]);
        let Command::Provider(p) = cli.command else {
            panic!("expected provider subcommand");
        };
        let ProviderBackend::LambdaMicrovms(lmvm) = p.backend else {
            panic!("expected the lambda-microvms backend");
        };
        let Some(LambdaMicrovmsCommand::PublishImage(args)) = lmvm.command else {
            panic!("expected publish-image");
        };
        assert_eq!(args.mode, Mode::Delete);
        assert_eq!(args.image_arns.len(), 1);
    }

    /// A bootstrap backend (ADR-0169): `banlieue bootstrap` installs its
    /// ClusterRole and seeds its ProviderClass, and the operator renders its
    /// workload with the projected STS token.
    #[test]
    #[cfg(feature = "lambda-microvms")]
    fn lambda_microvms_is_a_bootstrap_backend() {
        assert!(COMPILED_BACKENDS.contains(&"lambda-microvms"));
    }

    #[test]
    #[cfg(feature = "azure")]
    fn azure_is_a_bootstrap_backend() {
        assert!(COMPILED_BACKENDS.contains(&"azure"));
    }

    #[test]
    #[cfg(feature = "cloud-hypervisor")]
    fn cloud_hypervisor_is_a_cluster_bootstrap_backend() {
        assert!(COMPILED_BACKENDS.contains(&"cloud-hypervisor"));
    }

    #[test]
    fn missing_subcommand_is_an_error() {
        // No role given → clap returns an error rather than a parsed Cli.
        assert!(Cli::try_parse_from(["banlieue"]).is_err());
    }

    #[test]
    fn unknown_provider_backend_is_an_error() {
        assert!(Cli::try_parse_from(["banlieue", "provider", "nope"]).is_err());
    }

    #[test]
    fn completion_subcommand_parses_zsh() {
        let cli = Cli::parse_from(["banlieue", "completion", "zsh"]);
        match cli.command {
            Command::Completion(args) => assert_eq!(args.shell, clap_complete::Shell::Zsh),
            _ => panic!("expected completion subcommand"),
        }
    }

    #[test]
    fn completion_accepts_other_shells() {
        for sh in ["bash", "fish", "elvish", "powershell"] {
            assert!(
                Cli::try_parse_from(["banlieue", "completion", sh]).is_ok(),
                "shell {sh} should parse"
            );
        }
    }

    #[test]
    fn completion_rejects_unknown_shell() {
        assert!(Cli::try_parse_from(["banlieue", "completion", "tcsh"]).is_err());
    }

    #[test]
    fn completion_requires_a_shell() {
        assert!(Cli::try_parse_from(["banlieue", "completion"]).is_err());
    }

    #[test]
    fn zsh_completion_script_is_non_empty_and_covers_the_tree() {
        let mut buf: Vec<u8> = Vec::new();
        write_completion(clap_complete::Shell::Zsh, &mut buf);
        let script = String::from_utf8(buf).expect("utf-8 completion");
        // zsh scripts open with the #compdef directive naming the binary.
        assert!(
            script.contains("#compdef banlieue"),
            "missing compdef header"
        );
        // The subcommand tree should be reflected in the script.
        assert!(
            script.contains("controller"),
            "missing controller subcommand"
        );
        assert!(script.contains("provider"), "missing provider subcommand");
        #[cfg(feature = "imagebuilder")]
        assert!(
            script.contains("imagebuilder"),
            "missing imagebuilder subcommand"
        );
        assert!(
            script.contains("completion"),
            "missing completion subcommand"
        );
    }

    // ----------------------------------------------------------------------
    // operator + bootstrap (ADR-0012 / ADR-0013)
    // ----------------------------------------------------------------------

    #[test]
    fn operator_subcommand_parses() {
        let cli = Cli::parse_from(["banlieue", "operator", "--no-leader-elect"]);
        assert!(matches!(cli.command, Command::Operator(_)));
    }

    #[test]
    fn bootstrap_operator_subcommand_parses() {
        let cli = Cli::parse_from(["banlieue", "bootstrap", "operator", "--dry-run"]);
        assert!(matches!(cli.command, Command::Bootstrap(_)));
    }

    #[test]
    fn bootstrap_operator_accepts_the_install_flags() {
        use banlieue_operator::bootstrap::BootstrapTarget;
        let cli = Cli::parse_from([
            "banlieue",
            "bootstrap",
            "operator",
            "--namespace",
            "banlieue-prod",
            "--version",
            "v9.9.9",
            "--registry",
            "registry.internal:5000",
        ]);
        match cli.command {
            Command::Bootstrap(b) => match b.target {
                BootstrapTarget::Operator { common, .. } => {
                    assert_eq!(common.namespace, "banlieue-prod");
                    assert_eq!(common.version, "v9.9.9");
                    assert_eq!(common.registry.as_deref(), Some("registry.internal:5000"));
                    assert!(!common.dry_run);
                }
                _ => panic!("expected the operator target"),
            },
            _ => panic!("expected bootstrap subcommand"),
        }
    }

    #[test]
    fn bootstrap_provider_requires_a_backend() {
        assert!(Cli::try_parse_from(["banlieue", "bootstrap", "provider"]).is_err());
    }

    #[test]
    fn bootstrap_requires_a_target() {
        assert!(Cli::try_parse_from(["banlieue", "bootstrap"]).is_err());
    }

    /// The bootstrap CLI offers backends by name at runtime, so the compiled-in
    /// list must actually reflect the enabled features.
    #[test]
    #[cfg(feature = "vsphere")]
    fn compiled_backends_includes_vsphere() {
        assert!(COMPILED_BACKENDS.contains(&"vsphere"));
    }

    #[test]
    fn compiled_backends_is_never_empty_in_a_default_build() {
        assert!(
            !COMPILED_BACKENDS.is_empty(),
            "a default build must ship at least one backend"
        );
    }

    #[test]
    fn bash_completion_script_names_the_binary() {
        let mut buf: Vec<u8> = Vec::new();
        write_completion(clap_complete::Shell::Bash, &mut buf);
        let script = String::from_utf8(buf).expect("utf-8 completion");
        assert!(!script.is_empty());
        assert!(
            script.contains("banlieue"),
            "bash script should name the binary"
        );
    }

    // ---------- cross-crate contract ------------------------------------

    /// `banlieue-imagebuilder` creates the artifacts PVC in its
    /// `--build-namespace`; the libvirt provider mounts that PVC into the
    /// import Job it creates in *its* `--build-namespace`. A PVC cannot be
    /// mounted across namespaces (ADR-0010), so the two defaults must agree or
    /// the documented install is broken out of the box.
    ///
    /// Each crate's own tests pass regardless — they only ever see one side.
    /// This is the only crate that links both, so it is the only place the
    /// disagreement is visible. It was a real bug: the imagebuilder defaulted
    /// to `banlieue-imagebuild` and the provider to `banlieue-system`, and the
    /// mismatch only surfaced on a real cluster.
    #[test]
    fn imagebuilder_and_libvirt_provider_agree_on_the_build_namespace() {
        use clap::Parser;

        #[derive(Parser)]
        struct ImagebuilderWrapper {
            #[command(flatten)]
            cli: banlieue_imagebuilder::Cli,
        }
        #[derive(Parser)]
        struct LibvirtWrapper {
            #[command(flatten)]
            cli: banlieue_provider_libvirt::Cli,
        }

        let ib = ImagebuilderWrapper::parse_from(["imagebuilder"]).cli;
        let lv = LibvirtWrapper::parse_from(["libvirt"]).cli;

        // Tolerations must agree: if the artifacts volume lands on a tainted
        // build node, both the build pod and the import Job that mounts it
        // need permission to be there.
        assert_eq!(
            ib.build_toleration, lv.build_toleration,
            "both must accept the same --build-toleration flag"
        );
        // The node SELECTOR is deliberately imagebuilder-only. A build pod is
        // placed by policy; an import Job is placed by the PVC it mounts, and
        // the scheduler resolves that from the bound PV without our help.
        assert_eq!(
            ib.build_namespace, lv.build_namespace,
            "imagebuilder writes the artifacts PVC into {:?} but the libvirt \
             provider mounts it from {:?}; a PVC cannot cross namespaces",
            ib.build_namespace, lv.build_namespace
        );
    }
}
