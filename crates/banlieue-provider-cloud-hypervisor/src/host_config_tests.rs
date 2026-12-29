// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `host_config.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::path::Path;

    /// Exactly what the shell bootstrap wrote before `banlieue host cloud-hypervisor install`
    /// replaced it (ADR-0067), comments included. Hosts prepared then still
    /// carry this file, so it must keep loading.
    const FROM_BOOTSTRAP: &str = r#"# banlieue Cloud Hypervisor host configuration.
# Written by scripts/bootstrap-cloud-hypervisor-host.sh.

[provider]
name = "bar"
namespace = "banlieue-system"
kubeconfig = "/etc/banlieue/kubeconfig"

[vmm]
binary = "/usr/local/bin/cloud-hypervisor"
version = "v55.0"
firmware = "/opt/banlieue/firmware/ch-97eeb7b09/CLOUDHV.fd"

[paths]
run_root = "/run/banlieue/ch"
state_root = "/var/lib/banlieue"

[guests]
uid_base = 2000000
uid_count = 10000

[tpm]
swtpm = "/usr/bin/swtpm"
swtpm_setup = "/usr/bin/swtpm_setup"
setup_config = "/etc/banlieue/swtpm/swtpm_setup.conf"
ek_ca_certificate = "/var/lib/banlieue/swtpm-localca/issuercert.pem"

[storage_classes]
default = "/srv/banlieue/ch"

[network_classes]
default = "br-test"
"#;

    fn parsed() -> HostConfig {
        HostConfig::parse(FROM_BOOTSTRAP).expect("the bootstrap script's output must parse")
    }

    #[test]
    fn the_bootstrap_scripts_output_parses() {
        let c = parsed();
        assert_eq!(c.provider.name, "bar");
        assert_eq!(c.provider.namespace, "banlieue-system");
        assert_eq!(c.vmm.version, "v55.0");
        assert_eq!(
            c.vmm.firmware,
            Path::new("/opt/banlieue/firmware/ch-97eeb7b09/CLOUDHV.fd")
        );
        assert_eq!(c.guests.uid_base, 2_000_000);
        assert_eq!(c.guests.uid_count, 10_000);
        assert_eq!(c.paths.run_root, Path::new("/run/banlieue/ch"));
        assert!(c.tpm.is_some());
    }

    #[test]
    fn classes_resolve_by_name() {
        let c = parsed();
        assert_eq!(
            c.storage_path("default"),
            Some(Path::new("/srv/banlieue/ch"))
        );
        assert_eq!(c.bridge("default"), Some("br-test"));
        assert_eq!(c.storage_path("gold"), None);
        assert_eq!(c.bridge("lan"), None);
    }

    /// What the provider publishes on its failure domain: names only, never
    /// the paths or bridges behind them (ADR-0062 Decision 4).
    #[test]
    fn published_class_names_are_names_only() {
        let c = parsed();
        assert_eq!(c.storage_class_names(), vec!["default".to_string()]);
        assert_eq!(c.network_class_names(), vec!["default".to_string()]);
    }

    /// A host without swtpm simply offers no vTPM.
    #[test]
    fn the_tpm_section_is_optional() {
        let without: String = FROM_BOOTSTRAP.split("[tpm]").next().unwrap().to_string()
            + "[storage_classes]\ndefault = \"/srv/banlieue/ch\"\n\n[network_classes]\ndefault = \"br0\"\n";
        let c = HostConfig::parse(&without).unwrap();
        assert!(c.tpm.is_none());
    }

    // ------------------------------------------------------------------
    // Refused
    // ------------------------------------------------------------------

    fn with(from: &str, to: &str) -> Result<HostConfig, HostConfigError> {
        assert!(FROM_BOOTSTRAP.contains(from), "fixture lacks {from:?}");
        HostConfig::parse(&FROM_BOOTSTRAP.replace(from, to))
    }

    /// A relative path would resolve against the provider's working
    /// directory, which nobody reasons about.
    #[test]
    fn a_relative_firmware_path_is_invalid() {
        let e = with(
            "firmware = \"/opt/banlieue/firmware/ch-97eeb7b09/CLOUDHV.fd\"",
            "firmware = \"CLOUDHV.fd\"",
        )
        .unwrap_err();
        assert!(matches!(e, HostConfigError::Invalid(_)), "{e:?}");
    }

    #[test]
    fn a_config_that_could_not_be_served_is_refused() {
        for (case, from, to) in [
            // A typo in a key must fail loudly, not be silently ignored.
            ("unknown key", "uid_count = 10000", "uid_cuont = 10000"),
            (
                "relative storage path",
                "default = \"/srv/banlieue/ch\"",
                "default = \"srv/ch\"",
            ),
            ("empty uid range", "uid_count = 10000", "uid_count = 0"),
            (
                "uid range that overflows",
                "uid_base = 2000000",
                "uid_base = 4294967290",
            ),
            // uid 0 is root. A guest must never run as it.
            (
                "uid range including root",
                "uid_base = 2000000",
                "uid_base = 0",
            ),
            ("no storage class", "default = \"/srv/banlieue/ch\"", ""),
            ("no network class", "default = \"br-test\"", ""),
        ] {
            assert!(with(from, to).is_err(), "{case} should be refused");
        }
    }

    // ------------------------------------------------ vTPM uids (ADR-0195)

    /// A host config written before ADR-0195 has no `tpm_uid_base`: it still
    /// loads, and names no vTPM uid for any guest, so a vTPM is refused
    /// rather than run as the guest's uid.
    #[test]
    fn a_config_without_a_tpm_uid_base_loads_and_names_no_vtpm_uid() {
        let c = parsed();
        assert_eq!(c.guests.tpm_uid_base, None);
        assert_eq!(c.guests.tpm_uid(2_000_007), None);
    }

    /// Each guest uid has the vTPM uid at the same offset in the vTPM range.
    #[test]
    fn a_guests_vtpm_uid_is_at_its_offset_in_the_vtpm_range() {
        let c = with(
            "uid_count = 10000",
            "uid_count = 10000\ntpm_uid_base = 2100000",
        )
        .unwrap();
        assert_eq!(c.guests.tpm_uid_base, Some(2_100_000));
        assert_eq!(c.guests.tpm_uid(2_000_000), Some(2_100_000));
        assert_eq!(c.guests.tpm_uid(2_000_007), Some(2_100_007));
        assert_eq!(c.guests.tpm_uid(2_009_999), Some(2_109_999));
        assert_eq!(c.guests.tpm_uid(2_010_000), None, "outside the guest range");
        assert_eq!(c.guests.tpm_uid(1_999_999), None, "outside the guest range");
    }

    /// The vTPM range must not reach root, overflow, or overlap the guests:
    /// a vTPM uid that is also a guest uid would hand one guest's VMM
    /// another guest's TPM state.
    #[test]
    fn a_vtpm_range_that_overlaps_the_guests_or_root_is_refused() {
        for (case, base) in [
            ("overlaps the guest range at its start", "2000000"),
            ("overlaps the guest range inside it", "2009999"),
            ("ends inside the guest range", "1990001"),
            ("includes root", "0"),
            ("overflows", "4294967290"),
        ] {
            let to = format!("uid_count = 10000\ntpm_uid_base = {base}");
            assert!(
                with("uid_count = 10000", &to).is_err(),
                "{case} should be refused"
            );
        }
        let ends_just_before = "uid_count = 10000\ntpm_uid_base = 1990000";
        assert!(with("uid_count = 10000", ends_just_before).is_ok());
    }

    /// Linux interface names are at most 15 characters (IFNAMSIZ − 1).
    #[test]
    fn an_impossible_bridge_name_is_refused() {
        assert!(with("\"br-test\"", "\"a-bridge-name-too-long\"").is_err());
        assert!(with("\"br-test\"", "\"br/0\"").is_err());
        assert!(with("\"br-test\"", "\"\"").is_err());
    }

    /// Class names end up in CR fields and failure-domain attributes.
    #[test]
    fn a_class_name_that_is_not_a_dns_label_is_refused() {
        assert!(with("default = \"/srv", "Default = \"/srv").is_err());
        assert!(with("default = \"br-test\"", "\"lan.prod\" = \"br-test\"").is_err());
    }

    #[test]
    fn load_reads_a_file_and_names_it_in_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cloud-hypervisor.toml");
        std::fs::write(&path, FROM_BOOTSTRAP).unwrap();
        assert_eq!(HostConfig::load(&path).unwrap(), parsed());

        let missing = dir.path().join("absent.toml");
        let e = HostConfig::load(&missing).unwrap_err().to_string();
        assert!(e.contains("absent.toml"), "{e}");
    }

    fn with_registry(section: &str) -> String {
        FROM_BOOTSTRAP.replace(
            "[storage_classes]",
            &format!("{section}\n[storage_classes]"),
        )
    }

    /// No `[registry]`: this host serves `BackingFile` images only.
    #[test]
    fn the_registry_section_is_optional() {
        assert!(parsed().registry.is_none());
    }

    /// The host pulls from the one repository its owner named, so a
    /// reference written into the cluster cannot point it elsewhere.
    #[test]
    fn a_registry_section_names_one_repository() {
        let c = HostConfig::parse(&with_registry(
            "[registry]\nrepository = \"registry.internal:5000/banlieue/disks\"\n\
             credentials_dir = \"/etc/banlieue/registry\"\n",
        ))
        .unwrap();
        let r = c.registry.unwrap();
        assert_eq!(r.repository, "registry.internal:5000/banlieue/disks");
        assert_eq!(
            r.credentials_dir.as_deref(),
            Some(Path::new("/etc/banlieue/registry"))
        );
        assert!(!r.plain_http);
        assert_eq!(r.keep_unreferenced, DEFAULT_KEEP_UNREFERENCED);
    }

    #[test]
    fn a_bad_registry_section_is_refused() {
        for bad in [
            "[registry]\nrepository = \"disks\"\n",
            "[registry]\nrepository = \"registry.internal:5000/disks:v1\"\n",
            "[registry]\nrepository = \"registry.internal:5000/disks\"\ncredentials_dir = \"rel\"\n",
            "[registry]\nrepository = \"registry.internal:5000/disks\"\nmirror = true\n",
        ] {
            assert!(HostConfig::parse(&with_registry(bad)).is_err(), "{bad}");
        }
    }

    // ========================================================================
    // field_manager (ADR-0087)
    // ========================================================================

    /// Each host must present a different field manager, because each applies
    /// only its OWN `VMImage.status.perProvider` row. Sharing one made every
    /// host's apply delete the other hosts' rows, which showed up as a
    /// permanent write loop rather than an error.
    #[test]
    fn two_hosts_get_distinct_field_managers() {
        let a = HostConfig::parse(&FROM_BOOTSTRAP.replace(r#"name = "bar""#, r#"name = "host-a""#))
            .expect("loads");
        let b = HostConfig::parse(&FROM_BOOTSTRAP.replace(r#"name = "bar""#, r#"name = "host-b""#))
            .expect("loads");
        assert_ne!(
            a.field_manager(),
            b.field_manager(),
            "two Cloud Hypervisor hosts must not share a field manager"
        );
    }

    /// The manager names this host's Provider, which is what makes
    /// `managedFields` answer "which host wrote this row".
    #[test]
    fn the_field_manager_names_this_hosts_provider() {
        let config = HostConfig::parse(FROM_BOOTSTRAP).expect("loads");
        let manager = config.field_manager();
        assert!(
            manager.contains("bar"),
            "must name the Provider, got {manager}"
        );
        assert!(
            manager.contains("banlieue-system"),
            "must name the namespace, got {manager}"
        );
        assert!(
            manager.starts_with("banlieue.io/provider-cloud-hypervisor"),
            "must stay greppable by class, got {manager}"
        );
    }

    #[test]
    fn the_field_manager_is_stable_across_loads() {
        let once = HostConfig::parse(FROM_BOOTSTRAP)
            .expect("loads")
            .field_manager();
        let twice = HostConfig::parse(FROM_BOOTSTRAP)
            .expect("loads")
            .field_manager();
        assert_eq!(
            once, twice,
            "an unstable manager would orphan every row the last process owned"
        );
    }

    // ------------------------------------------------------------------
    // [hardening] (ADR-0139): what the operator accepted not to have
    // ------------------------------------------------------------------

    /// The section is optional: a host that never needed an acceptance
    /// carries none, and `hardening()` says so.
    #[test]
    fn the_hardening_section_is_optional() {
        let c = parsed();
        assert!(c.hardening.is_none());
        assert!(c.accepted_reduced_hardening().is_empty());
    }

    #[test]
    fn an_accepted_reduction_is_read_back() {
        let text = format!("{FROM_BOOTSTRAP}\n[hardening]\naccepted_reduced = [\"PrivateIPC\"]\n");
        let c = HostConfig::parse(&text).unwrap();
        assert_eq!(c.accepted_reduced_hardening(), ["PrivateIPC".to_string()]);
    }

    #[test]
    fn an_accepted_reduction_survives_a_serialize_round_trip() {
        let mut c = parsed();
        c.hardening = Some(HardeningSection {
            accepted_reduced: vec!["PrivateIPC".into()],
        });
        let text = toml::to_string(&c).unwrap();
        assert!(text.contains("[hardening]"), "{text}");
        assert_eq!(HostConfig::parse(&text).unwrap(), c);
    }

    /// No acceptance is no section at all, never an empty one.
    #[test]
    fn no_acceptance_serializes_no_section() {
        let text = toml::to_string(&parsed()).unwrap();
        assert!(!text.contains("hardening"), "{text}");
    }

    // ------------------------------------------------------------------
    // Port isolation on a network class (ADR-0144 Decision 3)
    // ------------------------------------------------------------------

    /// Every config written before ADR-0144 names a class as a bridge string.
    /// It must keep loading, and it must not isolate: isolation is explicit.
    #[test]
    fn a_plain_bridge_class_does_not_isolate_ports() {
        let c = parsed();
        assert_eq!(c.bridge("default"), Some("br-test"));
        assert!(!c.isolate_ports("default"));
    }

    #[test]
    fn a_class_table_may_isolate_ports() {
        let c = with(
            "\"br-test\"",
            "{ bridge = \"br-test\", isolate_ports = true }",
        )
        .unwrap();
        assert_eq!(c.bridge("default"), Some("br-test"));
        assert!(c.isolate_ports("default"));
    }

    /// A table that only names the bridge is the same as the plain string.
    #[test]
    fn a_class_table_defaults_to_no_isolation() {
        let c = with("\"br-test\"", "{ bridge = \"br-test\" }").unwrap();
        assert_eq!(c.bridge("default"), Some("br-test"));
        assert!(!c.isolate_ports("default"));
    }

    /// An undeclared class is not isolated and has no bridge: the caller
    /// refuses the machine on the bridge lookup, never here.
    #[test]
    fn an_unknown_class_does_not_isolate_ports() {
        assert!(!parsed().isolate_ports("sandbox"));
    }

    /// A misspelt key must not silently leave a sandbox class unisolated.
    #[test]
    fn a_class_table_with_a_typo_or_no_bridge_is_refused() {
        for (case, to) in [
            (
                "typo in isolate_ports",
                "{ bridge = \"br-test\", isolate_port = true }",
            ),
            ("unknown key", "{ bridge = \"br-test\", uplink = true }"),
            ("no bridge", "{ isolate_ports = true }"),
            (
                "isolate_ports is not a bool",
                "{ bridge = \"br-test\", isolate_ports = \"yes\" }",
            ),
            (
                "an impossible bridge name",
                "{ bridge = \"a-bridge-name-too-long\", isolate_ports = true }",
            ),
        ] {
            assert!(with("\"br-test\"", to).is_err(), "{case} should be refused");
        }
    }

    /// The installer renders this type and parses it back (ADR-0067): an
    /// isolating class survives, and a plain class stays a plain string so a
    /// config that never asked for isolation is byte-for-byte what it was.
    #[test]
    fn classes_round_trip_and_a_plain_class_stays_a_string() {
        let plain = toml::to_string(&parsed()).unwrap();
        assert!(plain.contains("default = \"br-test\""), "{plain}");
        assert!(!plain.contains("isolate_ports"), "{plain}");
        assert_eq!(HostConfig::parse(&plain).unwrap(), parsed());

        let isolating = with(
            "\"br-test\"",
            "{ bridge = \"br-test\", isolate_ports = true }",
        )
        .unwrap();
        let text = toml::to_string(&isolating).unwrap();
        assert!(text.contains("isolate_ports = true"), "{text}");
        assert_eq!(HostConfig::parse(&text).unwrap(), isolating);
    }

    #[test]
    fn a_hardening_typo_or_a_bad_name_is_refused() {
        let base = format!("{FROM_BOOTSTRAP}\n[hardening]\n");
        assert!(HostConfig::parse(&format!("{base}accepted_reducd = []\n")).is_err());
        for bad in ["\"\"", "\"Private IPC\"", "\"Private=IPC\"", "\"a\\nb\""] {
            let text = format!("{base}accepted_reduced = [{bad}]\n");
            assert!(HostConfig::parse(&text).is_err(), "{bad} accepted");
        }
    }

    // ------------------------------------------------------------------
    // [attestation] (ADR-0146): the host opts in to a signer for its guests
    // ------------------------------------------------------------------

    const ATTESTATION: &str = "\n[attestation]\nca_dir = \"/var/lib/banlieue/attestation-ca\"\ncertificate_ttl_secs = 3600\n";

    #[test]
    fn the_attestation_section_is_optional() {
        assert!(parsed().attestation.is_none());
    }

    #[test]
    fn an_attestation_section_is_read_back() {
        let c = HostConfig::parse(&format!("{FROM_BOOTSTRAP}{ATTESTATION}")).unwrap();
        let a = c.attestation.expect("opted in");
        assert_eq!(
            a.ca_dir.as_deref(),
            Some(Path::new("/var/lib/banlieue/attestation-ca"))
        );
        assert_eq!(
            a.signer(),
            Some(SignerChoice::LocalCa(Path::new(
                "/var/lib/banlieue/attestation-ca"
            )))
        );
        assert_eq!(a.certificate_ttl_secs, 3600);
        assert_eq!(a.certificate_ttl(), std::time::Duration::from_secs(3600));
    }

    #[test]
    fn an_attestation_section_survives_a_serialize_round_trip() {
        let c = HostConfig::parse(&format!("{FROM_BOOTSTRAP}{ATTESTATION}")).unwrap();
        let text = toml::to_string(&c).unwrap();
        assert!(text.contains("[attestation]"), "{text}");
        assert_eq!(HostConfig::parse(&text).unwrap(), c);
    }

    #[test]
    fn no_attestation_serializes_no_section() {
        let text = toml::to_string(&parsed()).unwrap();
        assert!(!text.contains("attestation"), "{text}");
    }

    #[test]
    fn an_unknown_attestation_key_is_refused() {
        let text = format!("{FROM_BOOTSTRAP}{ATTESTATION}ca_name = \"x\"\n");
        assert!(HostConfig::parse(&text).is_err());
    }

    #[test]
    fn a_signer_is_required_and_the_ttl_defaults_to_a_day() {
        let no_ttl = format!("{FROM_BOOTSTRAP}\n[attestation]\nca_dir = \"/var/lib/ca\"\n");
        let a = HostConfig::parse(&no_ttl).unwrap().attestation.unwrap();
        assert_eq!(a.certificate_ttl_secs, 86_400);
        let no_dir = format!("{FROM_BOOTSTRAP}\n[attestation]\ncertificate_ttl_secs = 3600\n");
        let err = HostConfig::parse(&no_dir).unwrap_err().to_string();
        assert!(err.contains("needs a signer"), "{err}");
    }

    #[test]
    fn a_relative_ca_dir_is_refused_naming_the_key() {
        let text = format!(
            "{FROM_BOOTSTRAP}\n[attestation]\nca_dir = \"attestation-ca\"\ncertificate_ttl_secs = 3600\n"
        );
        let err = HostConfig::parse(&text).unwrap_err().to_string();
        assert!(err.contains("attestation.ca_dir"), "{err}");
    }

    #[test]
    fn a_ttl_outside_the_signers_bounds_is_refused() {
        let min = banlieue_attestation_ca::MIN_CERTIFICATE_TTL.as_secs();
        let max = banlieue_attestation_ca::MAX_CERTIFICATE_TTL.as_secs();
        for bad in [0, min - 1, max + 1] {
            let text = format!(
                "{FROM_BOOTSTRAP}\n[attestation]\nca_dir = \"/var/lib/ca\"\ncertificate_ttl_secs = {bad}\n"
            );
            let err = HostConfig::parse(&text).unwrap_err().to_string();
            assert!(
                err.contains("attestation.certificate_ttl_secs"),
                "{bad}: {err}"
            );
        }
        for ok in [min, max] {
            let text = format!(
                "{FROM_BOOTSTRAP}\n[attestation]\nca_dir = \"/var/lib/ca\"\ncertificate_ttl_secs = {ok}\n"
            );
            assert!(HostConfig::parse(&text).is_ok(), "{ok} refused");
        }
    }

    // ------------------------------------------------------------------
    // [attestation.openbao] (ADR-0193): OpenBao signs, the host holds no CA
    // ------------------------------------------------------------------

    const OPENBAO: &str = "\n[attestation]\ncertificate_ttl_secs = 86400\n\n[attestation.openbao]\naddress = \"https://bao.example.com:8200\"\nauth_mount = \"kubernetes\"\nauth_role = \"banlieue-node-certificates\"\npki_mount = \"pki-x509pop\"\npki_role = \"x509pop-node\"\ntrust_domain = \"sandbox.example.com\"\n";

    fn with_openbao(key: &str, value: &str) -> String {
        let section = OPENBAO
            .lines()
            .map(|l| {
                if l.starts_with(&format!("{key} =")) {
                    format!("{key} = \"{value}\"")
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("{FROM_BOOTSTRAP}{section}\n")
    }

    #[test]
    fn an_openbao_signer_needs_no_ca_dir_and_reads_back() {
        let c = HostConfig::parse(&format!("{FROM_BOOTSTRAP}{OPENBAO}")).unwrap();
        let a = c.attestation.clone().unwrap();
        assert!(a.ca_dir.is_none());
        assert!(a.local_ca_dir().is_none());
        let Some(SignerChoice::OpenBao(bao)) = a.signer() else {
            panic!("the OpenBao signer is chosen");
        };
        assert_eq!(bao.address, "https://bao.example.com:8200");
        assert_eq!(bao.auth_mount, "kubernetes");
        assert_eq!(bao.auth_role, "banlieue-node-certificates");
        assert_eq!(bao.pki_mount, "pki-x509pop");
        assert_eq!(bao.pki_role, "x509pop-node");
        assert_eq!(bao.trust_domain, "sandbox.example.com");
        assert_eq!(bao.audience, "openbao", "the default login audience");
        let text = toml::to_string(&c).unwrap();
        assert_eq!(HostConfig::parse(&text).unwrap(), c);
    }

    #[test]
    fn the_login_audience_may_be_named() {
        let text = format!("{FROM_BOOTSTRAP}{OPENBAO}audience = \"openbao-core\"\n");
        let c = HostConfig::parse(&text).unwrap();
        let a = c.attestation.unwrap();
        let Some(SignerChoice::OpenBao(bao)) = a.signer() else {
            panic!("openbao");
        };
        assert_eq!(bao.audience, "openbao-core");
        let bad = format!("{FROM_BOOTSTRAP}{OPENBAO}audience = \"has space\"\n");
        let err = HostConfig::parse(&bad).unwrap_err().to_string();
        assert!(err.contains("attestation.openbao.audience"), "{err}");
    }

    #[test]
    fn both_signers_at_once_are_refused() {
        let text = format!(
            "{FROM_BOOTSTRAP}{}",
            OPENBAO.replace(
                "certificate_ttl_secs = 86400",
                "certificate_ttl_secs = 86400\nca_dir = \"/var/lib/ca\""
            )
        );
        let err = HostConfig::parse(&text).unwrap_err().to_string();
        assert!(err.contains("choose one signer"), "{err}");
    }

    #[test]
    fn a_half_configured_openbao_section_is_refused() {
        for key in [
            "address",
            "auth_mount",
            "auth_role",
            "pki_mount",
            "pki_role",
            "trust_domain",
        ] {
            let section: String = OPENBAO
                .lines()
                .filter(|l| !l.starts_with(&format!("{key} =")))
                .collect::<Vec<_>>()
                .join("\n");
            let text = format!("{FROM_BOOTSTRAP}{section}\n");
            assert!(
                HostConfig::parse(&text).is_err(),
                "{key} missing was accepted"
            );
        }
    }

    #[test]
    fn an_unknown_openbao_key_is_refused() {
        let text = format!("{FROM_BOOTSTRAP}{OPENBAO}token = \"s.x\"\n");
        assert!(HostConfig::parse(&text).is_err());
    }

    #[test]
    fn openbao_values_are_refused_naming_their_key() {
        for (key, bad) in [
            ("address", "http://bao.example.com:8200"),
            ("address", "https://bao.example.com/v1"),
            ("address", "https://user:pw@bao.example.com"),
            ("auth_mount", "../sys"),
            ("auth_mount", ""),
            ("pki_mount", "pki//x"),
            ("auth_role", "a/b"),
            ("pki_role", ".."),
            ("trust_domain", "Sandbox.Example.com"),
            ("trust_domain", "sandbox example"),
            ("trust_domain", ""),
            ("trust_domain", "td/provider"),
        ] {
            let err = HostConfig::parse(&with_openbao(key, bad))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains(&format!("attestation.openbao.{key}")),
                "{key} = {bad:?}: {err}"
            );
        }
    }

    #[test]
    fn spiffe_trust_domains() {
        assert!(valid_trust_domain("sandbox.example.com"));
        assert!(valid_trust_domain("td_1-a.test"));
        assert!(!valid_trust_domain(&"a".repeat(256)));
        assert!(!valid_trust_domain("spiffe://td"));
    }

    // ------------------------------------------------------------------
    // [move] (ADR-0127 Decision 10): where a move's link listens
    // ------------------------------------------------------------------

    const MOVE: &str = "\n[move]\nlisten = \"192.0.2.12:7443\"\n";

    #[test]
    fn the_move_section_is_optional_and_absent_means_no_moves() {
        assert!(parsed().r#move.is_none());
        let text = toml::to_string(&parsed()).unwrap();
        assert!(!text.contains("[move]"), "{text}");
    }

    #[test]
    fn a_move_section_is_read_back_with_its_default_idle_timeout() {
        let c = HostConfig::parse(&format!("{FROM_BOOTSTRAP}{MOVE}")).unwrap();
        let m = c.r#move.expect("can move");
        assert_eq!(
            m.listen,
            "192.0.2.12:7443".parse::<std::net::SocketAddr>().unwrap()
        );
        assert_eq!(m.idle_timeout(), std::time::Duration::from_secs(120));
        let text = toml::to_string(&HostConfig::parse(&format!("{FROM_BOOTSTRAP}{MOVE}")).unwrap())
            .unwrap();
        assert!(text.contains("[move]"), "{text}");
        assert_eq!(
            HostConfig::parse(&text).unwrap().r#move.unwrap().listen,
            m.listen
        );
    }

    #[test]
    fn a_move_listen_address_must_be_an_address_with_a_port() {
        for bad in [
            "\"192.0.2.12\"",
            "\"host.example:7443\"",
            "\"192.0.2.12:0\"",
            // The provider holds no CAP_NET_BIND_SERVICE: a privileged port would fail only
            // at the first move.
            "\"192.0.2.12:443\"",
            "\"\"",
        ] {
            let text = format!("{FROM_BOOTSTRAP}\n[move]\nlisten = {bad}\n");
            assert!(HostConfig::parse(&text).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_move_idle_timeout_is_bounded() {
        for secs in [0, 3601] {
            let text = format!("{FROM_BOOTSTRAP}{MOVE}idle_timeout_secs = {secs}\n");
            assert!(HostConfig::parse(&text).is_err(), "{secs}");
        }
        let text = format!("{FROM_BOOTSTRAP}{MOVE}idle_timeout_secs = 300\n");
        assert_eq!(
            HostConfig::parse(&text)
                .unwrap()
                .r#move
                .unwrap()
                .idle_timeout(),
            std::time::Duration::from_secs(300)
        );
    }

    #[test]
    fn an_unknown_move_key_is_refused() {
        let text = format!("{FROM_BOOTSTRAP}{MOVE}port = 7443\n");
        assert!(HostConfig::parse(&text).is_err());
    }

    // ------------------------------------------------------------------
    // [device_classes] (ADR-0136 Decision 1)
    // ------------------------------------------------------------------

    fn with_devices(section: &str) -> Result<HostConfig, HostConfigError> {
        HostConfig::parse(&format!("{FROM_BOOTSTRAP}\n[device_classes]\n{section}"))
    }

    /// A host without devices declares none, and its config is unchanged.
    #[test]
    fn device_classes_are_optional_and_omitted_when_empty() {
        let c = parsed();
        assert!(c.device_classes.is_empty());
        let text = toml::to_string(&c).unwrap();
        assert!(!text.contains("device_classes"), "{text}");
    }

    #[test]
    fn a_device_class_names_pci_addresses() {
        let c = with_devices("gpu = [\"0000:01:00.0\", \"0000:41:00.0\"]\n").unwrap();
        assert_eq!(
            c.device_classes["gpu"],
            vec!["0000:01:00.0".to_string(), "0000:41:00.0".to_string()]
        );
        assert_eq!(c.device_class_names(), vec!["gpu".to_string()]);
        let back = HostConfig::parse(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn a_device_class_with_a_bad_address_is_refused() {
        for bad in ["01:00.0", "0000:01:00.0/..", "0000:AB:00.0", ""] {
            let e = with_devices(&format!("gpu = [\"{bad}\"]\n")).unwrap_err();
            assert!(matches!(e, HostConfigError::Invalid(_)), "{bad:?}: {e:?}");
        }
    }

    #[test]
    fn an_empty_device_class_is_refused() {
        assert!(with_devices("gpu = []\n").is_err());
    }

    /// One device is assigned whole, to one guest: it cannot be in two
    /// classes, or twice in one.
    #[test]
    fn a_device_declared_twice_is_refused() {
        let e = with_devices("gpu = [\"0000:01:00.0\"]\nbig = [\"0000:01:00.0\"]\n").unwrap_err();
        assert!(e.to_string().contains("0000:01:00.0"), "{e}");
        assert!(with_devices("gpu = [\"0000:01:00.0\", \"0000:01:00.0\"]\n").is_err());
    }

    #[test]
    fn a_device_class_name_must_be_a_dns_label() {
        assert!(with_devices("GPU = [\"0000:01:00.0\"]\n").is_err());
    }

    // ========================================================================
    // [artifacts] (ADR-0190 Decision 5)
    // ========================================================================

    /// No `[artifacts]`: this host fetches nothing from the cluster's store.
    #[test]
    fn the_artifacts_section_is_optional() {
        assert!(parsed().artifacts.is_none());
    }

    /// The host names the namespace and the one pod it port-forwards to, so
    /// a name written into the cluster cannot point it elsewhere.
    #[test]
    fn an_artifacts_section_names_one_pod() {
        let c = HostConfig::parse(&with_registry(
            "[artifacts]\nnamespace = \"banlieue-imagebuild\"\npod = \"banlieue-artifact-serve-0\"\n",
        ))
        .unwrap();
        let a = c.artifacts.unwrap();
        assert_eq!(a.namespace, "banlieue-imagebuild");
        assert_eq!(a.pod, "banlieue-artifact-serve-0");
        assert_eq!(a.port, DEFAULT_ARTIFACTS_PORT);
        assert_eq!(a.keep_unreferenced, DEFAULT_KEEP_UNREFERENCED);
    }

    #[test]
    fn an_artifacts_section_may_set_port_and_keep() {
        let c = HostConfig::parse(&with_registry(
            "[artifacts]\nnamespace = \"ns\"\npod = \"p-0\"\nport = 9090\nkeep_unreferenced = 3\n",
        ))
        .unwrap();
        let a = c.artifacts.unwrap();
        assert_eq!((a.port, a.keep_unreferenced), (9090, 3));
    }

    #[test]
    fn a_bad_artifacts_section_is_refused() {
        for bad in [
            "[artifacts]\nnamespace = \"ns\"\n",
            "[artifacts]\npod = \"p-0\"\n",
            "[artifacts]\nnamespace = \"\"\npod = \"p-0\"\n",
            "[artifacts]\nnamespace = \"Bad_NS\"\npod = \"p-0\"\n",
            "[artifacts]\nnamespace = \"ns\"\npod = \"has/slash\"\n",
            "[artifacts]\nnamespace = \"ns\"\npod = \"p-0\"\nport = 0\n",
            "[artifacts]\nnamespace = \"ns\"\npod = \"p-0\"\nmirror = true\n",
        ] {
            assert!(HostConfig::parse(&with_registry(bad)).is_err(), "{bad}");
        }
    }

    /// A section written by the installer round-trips.
    #[test]
    fn an_artifacts_section_round_trips() {
        let c = HostConfig::parse(&with_registry(
            "[artifacts]\nnamespace = \"ns\"\npod = \"p-0\"\n",
        ))
        .unwrap();
        let text = toml::to_string(&c).unwrap();
        assert_eq!(HostConfig::parse(&text).unwrap(), c);
    }
}
