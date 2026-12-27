// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The files `install` writes (ADR-0067 Decision 5).
//!
//! The systemd, tmpfiles and polkit files are the ones in
//! `deploy/provider-cloud-hypervisor/host/`, compiled in: they stay in the
//! repository as files, reviewed and documented as files, and a placeholder
//! no value fills is an error, never a unit shipped with `@NAME@` in it. The
//! host config is serialized from the provider's own `HostConfig` and parsed
//! back before it is written, so the installer cannot write a file the
//! provider would refuse.

use crate::attestation;
use crate::error::Error;
use crate::ops::Probe;
use crate::paths::{
    BANLIEUE_USER, CREDENTIALS_DIR, EK_CA_CERT, EK_CA_DIR, HOST_CONFIG, KUBECONFIG_PATH,
    PROVIDER_BINARY, REGISTRY_CREDENTIALS_DIR, RUN_ROOT, STATE_ROOT, SWTPM_CONF_DIR,
    SWTPM_SETUP_CONF, VMM_BINARY,
};
use crate::pins::Release;
use crate::settings::Settings;
use banlieue_provider_cloud_hypervisor::host_config::AttestationSection;
use banlieue_provider_cloud_hypervisor::host_config::{
    GuestsSection, HardeningSection, HostConfig, MoveSection, NetworkClass, NetworkClassTable,
    PathsSection, ProviderSection, RegistrySection, TpmSection, VmmSection,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A template compiled into the binary: its file name and text.
pub struct Template {
    /// File name, as installed.
    pub name: &'static str,
    /// Text, with `@NAME@` placeholders.
    pub text: &'static str,
}

macro_rules! template {
    ($name:literal) => {
        Template {
            name: $name,
            text: include_str!(concat!(
                "../../../deploy/provider-cloud-hypervisor/host/",
                $name
            )),
        }
    };
}

/// The unit templates the provider starts instances of.
pub const UNIT_TEMPLATES: [Template; 5] = [
    template!("banlieue-ch@.service"),
    template!("banlieue-swtpm@.service"),
    template!("banlieue-swtpm-setup@.service"),
    template!("banlieue-ch-import@.service"),
    template!("banlieue-vfio@.service"),
];
/// The slice every guest and vTPM runs in (ADR-0105).
pub const GUEST_SLICE: Template = template!("banlieue-guests.slice");
/// The provider's own unit.
pub const PROVIDER_UNIT: Template = template!("banlieue-provider-cloud-hypervisor.service");
/// The run root, recreated at every boot.
pub const TMPFILES: Template = template!("banlieue-cloud-hypervisor.tmpfiles.conf");
/// The polkit rule.
pub const POLKIT_RULE: Template = template!("60-banlieue-cloud-hypervisor.rules");

/// Where a command is on this host, or where Debian puts it.
fn command_path(probe: &dyn Probe, command: &str) -> PathBuf {
    probe
        .which(command)
        .unwrap_or_else(|| Path::new("/usr/bin").join(command))
}

fn space_joined<'a>(items: impl Iterator<Item = &'a Path>) -> String {
    items
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Every placeholder's value.
#[must_use]
pub fn values(s: &Settings, probe: &dyn Probe) -> BTreeMap<&'static str, String> {
    let dirs: Vec<&Path> = s.storage.iter().map(|(_, p)| p.as_path()).collect();
    let image_dirs: Vec<PathBuf> = dirs
        .iter()
        .map(|d| d.join(banlieue_provider_cloud_hypervisor::plan::IMAGES_DIR))
        .collect();
    let state = Path::new(STATE_ROOT);
    let mut rw = vec![PathBuf::from(RUN_ROOT)];
    rw.extend(dirs.iter().map(|d| d.to_path_buf()));
    rw.extend(["ek", "tpm", "units"].iter().map(|d| state.join(d)));
    let run_parent = Path::new(RUN_ROOT)
        .parent()
        .map_or_else(String::new, |p| p.display().to_string());
    BTreeMap::from([
        ("BANLIEUE_USER", BANLIEUE_USER.to_string()),
        ("PROVIDER_BINARY", PROVIDER_BINARY.to_string()),
        ("KUBECONFIG_PATH", KUBECONFIG_PATH.to_string()),
        ("CREDENTIALS_DIR", CREDENTIALS_DIR.to_string()),
        ("HOST_CONFIG", HOST_CONFIG.to_string()),
        ("RUN_ROOT", RUN_ROOT.to_string()),
        ("RUN_PARENT", run_parent),
        (
            "PROVIDER_RW_PATHS",
            space_joined(rw.iter().map(PathBuf::as_path)),
        ),
        ("STATE_ROOT", STATE_ROOT.to_string()),
        ("VMM_BINARY", VMM_BINARY.to_string()),
        ("STORAGE_DIRS", space_joined(dirs.iter().copied())),
        (
            "STORAGE_IMAGE_DIRS",
            space_joined(image_dirs.iter().map(PathBuf::as_path)),
        ),
        ("SWTPM", command_path(probe, "swtpm").display().to_string()),
        (
            "SWTPM_SETUP",
            command_path(probe, "swtpm_setup").display().to_string(),
        ),
        ("SWTPM_SETUP_CONF", SWTPM_SETUP_CONF.to_string()),
        ("EK_CA_DIR", EK_CA_DIR.to_string()),
        ("GUEST_UID_BASE", s.uid_base.to_string()),
        ("GUEST_UID_COUNT", s.uid_count.to_string()),
        ("GUEST_SLICE_LIMITS", s.guest_slice.limits()),
    ])
}

/// `template` with every placeholder filled.
///
/// # Errors
/// [`Error::Template`] naming a placeholder no value fills.
pub fn render(
    template: &Template,
    values: &BTreeMap<&'static str, String>,
) -> Result<String, Error> {
    let mut out = template.text.to_string();
    for (k, v) in values {
        out = out.replace(&format!("@{k}@"), v);
    }
    if let Some(placeholder) = leftover_placeholder(&out) {
        return Err(Error::Template {
            template: template.name,
            placeholder,
        });
    }
    Ok(out)
}

/// The first `@NAME@` left in `text` (uppercase, digits, `_`). Unit names
/// such as `banlieue-ch@.service` also contain `@`, so every one is
/// checked, not only the first.
fn leftover_placeholder(text: &str) -> Option<String> {
    text.match_indices('@').find_map(|(start, _)| {
        let rest = &text[start + 1..];
        let end = rest.find('@')?;
        let name = &rest[..end];
        let is_placeholder = name.starts_with(|c: char| c.is_ascii_uppercase())
            && name
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        is_placeholder.then(|| format!("@{name}@"))
    })
}

const HOST_CONFIG_HEADER: &str = "\
# banlieue Cloud Hypervisor host configuration.
# Written by `banlieue host cloud-hypervisor install` (ADR-0067).
#
# Host-local BY DESIGN (ADR-0062 Decision 4): paths and bridges are resolved
# here and never taken from the cluster, so a stolen cluster credential can
# choose among what this file declares and nothing else. Machines name a
# class; the provider publishes the class names on its failure domain.
#
# Schema: crates/banlieue-provider-cloud-hypervisor/src/host_config.rs
# (unknown keys are refused, so a typo fails the provider at startup).

";

/// The `[vmm]` section naming `release`.
fn vmm_section(release: &Release) -> VmmSection {
    VmmSection {
        binary: VMM_BINARY.into(),
        version: release.version.clone(),
        firmware: release.firmware.clone(),
    }
}

/// `config` as the file the provider loads: the header, then the TOML,
/// parsed back before it is returned.
fn serialize(config: &HostConfig) -> Result<String, Error> {
    let body = toml::to_string(config).map_err(|e| Error::Config(e.to_string()))?;
    let text = format!("{HOST_CONFIG_HEADER}{body}");
    let parsed = HostConfig::parse(&text).map_err(|e| Error::Config(e.to_string()))?;
    if &parsed != config {
        return Err(Error::Config("it does not read back as written".into()));
    }
    Ok(text)
}

/// The `[hardening]` section for `accepted`: none when nothing is accepted.
fn hardening_section(accepted: &[String]) -> Option<HardeningSection> {
    (!accepted.is_empty()).then(|| HardeningSection {
        accepted_reduced: accepted.to_vec(),
    })
}

/// An existing host config with the sections the installer owns brought up
/// to date, or `None` when they already are: `[vmm]` names `release`
/// (ADR-0084 Decision 5) and `[hardening]` holds exactly `accepted`
/// (ADR-0139), and `[move]` is `moves`, the settings' resolution of
/// `--move-listen` against the kept section (ADR-0127 Decision 10). A config
/// written before ADR-0195 has no `guests.tpm_uid_base`, and a provider
/// refuses every vTPM without it: it gets `tpm_uid_base`, the base the
/// installer registered the vTPM accounts from. A base that is there is never
/// changed. Every other key keeps its value; comments an admin added are not
/// kept.
///
/// # Errors
/// [`Error::Config`] if `existing` does not parse as the provider would.
pub fn with_managed(
    existing: &str,
    release: &Release,
    accepted: &[String],
    moves: Option<&MoveSection>,
    tpm_uid_base: u32,
) -> Result<Option<String>, Error> {
    let mut config = HostConfig::parse(existing).map_err(|e| Error::Config(e.to_string()))?;
    let (vmm, hardening) = (vmm_section(release), hardening_section(accepted));
    let moves = moves.cloned();
    let tpm_base = config.guests.tpm_uid_base.or(Some(tpm_uid_base));
    if config.vmm == vmm
        && config.hardening == hardening
        && config.r#move == moves
        && config.guests.tpm_uid_base == tpm_base
    {
        return Ok(None);
    }
    config.vmm = vmm;
    config.hardening = hardening;
    config.r#move = moves;
    config.guests.tpm_uid_base = tpm_base;
    serialize(&config).map(Some)
}

/// An existing host config with its `[attestation]` section set to
/// `section`, or `None` when it already is. Every other key keeps its
/// value; comments an admin added are not kept.
///
/// # Errors
/// [`Error::Config`] if `existing` does not parse as the provider would.
pub fn with_attestation(
    existing: &str,
    section: &AttestationSection,
) -> Result<Option<String>, Error> {
    let mut config = HostConfig::parse(existing).map_err(|e| Error::Config(e.to_string()))?;
    if config.attestation.as_ref() == Some(section) {
        return Ok(None);
    }
    config.attestation = Some(section.clone());
    serialize(&config).map(Some)
}

/// The host config for `s` and `release`, as the provider will load it.
///
/// # Errors
/// [`Error::Config`] if it does not survive the provider's own parser.
pub fn host_config(s: &Settings, probe: &dyn Probe, release: &Release) -> Result<String, Error> {
    let config = HostConfig {
        provider: ProviderSection {
            name: s.provider_name.clone(),
            namespace: s.namespace.clone(),
            kubeconfig: KUBECONFIG_PATH.into(),
        },
        vmm: vmm_section(release),
        paths: PathsSection {
            run_root: RUN_ROOT.into(),
            state_root: STATE_ROOT.into(),
        },
        guests: GuestsSection {
            uid_base: s.uid_base,
            uid_count: s.uid_count,
            tpm_uid_base: Some(s.tpm_uid_base),
        },
        tpm: Some(TpmSection {
            swtpm: command_path(probe, "swtpm"),
            swtpm_setup: command_path(probe, "swtpm_setup"),
            setup_config: SWTPM_SETUP_CONF.into(),
            ek_ca_certificate: EK_CA_CERT.into(),
        }),
        registry: s.registry.as_ref().map(|r| RegistrySection {
            repository: r.repository.clone(),
            credentials_dir: Some(REGISTRY_CREDENTIALS_DIR.into()),
            plain_http: r.plain_http,
            keep_unreferenced: r.keep_unreferenced,
        }),
        // `[artifacts]` is written by hand (ADR-0190); a kept config carries it
        // through `with_managed`, a regenerated one starts without it.
        artifacts: None,
        storage_classes: s.storage.iter().cloned().collect(),
        network_classes: s
            .network
            .iter()
            .map(|(name, bridge)| (name.clone(), network_class(s, name, bridge)))
            .collect(),
        hardening: hardening_section(&s.accepted_reduced),
        // Only the self-signed route: a request or an import writes the section
        // itself, once there is a CA for the provider to load (ADR-0146
        // Decision 7), so a regenerated config never names a CA that is not there.
        attestation: s
            .attestation
            .as_ref()
            .filter(|a| a.route == crate::settings::CaRoute::SelfSigned)
            .map(|a| attestation::section(a.ttl))
            // An OpenBao signer (ADR-0193) is carried whole: dropping it would
            // leave every guest on the host unable to attest.
            .or_else(|| s.openbao_signer.clone()),
        device_classes: s.devices.iter().cloned().collect(),
        // A move's link (ADR-0127 Decision 10): the flag's, or the kept section whole.
        r#move: s.r#move.clone(),
    };
    serialize(&config)
}

/// A network class as the host config records it: the table form when the
/// operator declared it isolated (ADR-0144), the plain bridge string otherwise.
fn network_class(s: &Settings, name: &str, bridge: &str) -> NetworkClass {
    if !s.isolate_ports.iter().any(|n| n == name) {
        return NetworkClass::from(bridge);
    }
    NetworkClass::Table(NetworkClassTable {
        bridge: bridge.to_string(),
        isolate_ports: true,
    })
}

/// The swtpm and swtpm_localca configuration: `(path, text)`.
#[must_use]
pub fn swtpm_config(probe: &dyn Probe) -> Vec<(PathBuf, String)> {
    let dir = Path::new(SWTPM_CONF_DIR);
    let ca = Path::new(EK_CA_DIR);
    let localca_conf = dir.join("swtpm-localca.conf");
    let localca_options = dir.join("swtpm-localca.options");
    vec![
        (
            localca_conf.clone(),
            format!(
                "statedir = {ca}\nsigningkey = {key}\nissuercert = {cert}\ncertserial = {serial}\n",
                ca = ca.display(),
                key = ca.join("signkey.pem").display(),
                cert = ca.join("issuercert.pem").display(),
                serial = ca.join("certserial").display(),
            ),
        ),
        (
            localca_options.clone(),
            "--platform-manufacturer banlieue\n--platform-version 2.1\n--platform-model cloud-hypervisor\n"
                .to_string(),
        ),
        (
            PathBuf::from(SWTPM_SETUP_CONF),
            format!(
                "create_certs_tool = {tool}\ncreate_certs_tool_config = {conf}\ncreate_certs_tool_options = {opts}\nactive_pcr_banks = sha256\n",
                tool = command_path(probe, "swtpm_localca").display(),
                conf = localca_conf.display(),
                opts = localca_options.display(),
            ),
        ),
    ]
}

/// The `realName` of a guest account.
pub const GUEST_REAL_NAME: &str = "banlieue guest";
/// The `realName` of a vTPM account (ADR-0195).
pub const TPM_REAL_NAME: &str = "banlieue vTPM";

/// The userdb records of one account and its private group, `uid` for
/// both: a guest's (`banlieue-g<uid>`) or a vTPM's (`banlieue-t<guest uid>`,
/// ADR-0195). Locked, no home, no shell.
#[must_use]
pub fn account_records(name: &str, uid: u32, real_name: &str) -> (String, String) {
    let user = serde_json::json!({
        "userName": name,
        "uid": uid,
        "gid": uid,
        "realName": real_name,
        "homeDirectory": "/",
        "shell": "/usr/sbin/nologin",
        "locked": true,
    });
    let group = serde_json::json!({ "groupName": name, "gid": uid });
    (format!("{user}\n"), format!("{group}\n"))
}

#[cfg(test)]
#[path = "render_tests.rs"]
mod render_tests;
