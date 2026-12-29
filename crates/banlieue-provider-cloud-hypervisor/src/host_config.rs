// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The host-local configuration (ADR-0062 Decision 4).
//!
//! Written once by `banlieue host cloud-hypervisor install` (ADR-0067, which renders it from
//! this very type and parses it back), read by the provider at start. It is the **only** source of host paths and bridge
//! names: machines name a storage or network *class*, and this file alone
//! says what directory or bridge that class means on this host. A cluster
//! credential that is stolen can therefore choose among what the host owner
//! declared here, and nothing else on the host.
//!
//! Parsing is strict. Unknown keys, relative paths, a uid range that reaches
//! root or overflows, and impossible interface names are all refused, since a
//! mistake here would otherwise surface much later as a guest that fails to
//! start, or as one that starts somewhere it should not.

use banlieue_provider_sdk::ssa::{FIELD_MANAGER_PROVIDER_CLOUD_HYPERVISOR, provider_field_manager};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Longest Linux interface name: `IFNAMSIZ` (16) minus the terminating NUL.
pub const MAX_INTERFACE_NAME: usize = 15;
/// Longest class name: a DNS label.
const MAX_CLASS_NAME: usize = 63;

/// Why the host config was refused.
#[derive(Debug, thiserror::Error)]
pub enum HostConfigError {
    /// The file could not be read.
    #[error("reading {path}: {source}")]
    Read {
        /// The file.
        path: PathBuf,
        /// The I/O error.
        source: std::io::Error,
    },
    /// The file is not valid TOML of the expected shape.
    #[error("parsing host config: {0}")]
    Parse(#[from] toml::de::Error),
    /// The file parsed but a value is not acceptable.
    #[error("invalid host config: {0}")]
    Invalid(String),
}
/// The whole host config.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    /// Which `Provider` this host is.
    pub provider: ProviderSection,
    /// The pinned VMM and firmware.
    pub vmm: VmmSection,
    /// Runtime and state directories.
    pub paths: PathsSection,
    /// The uid range guests run as (ADR-0063 Decision 3).
    pub guests: GuestsSection,
    /// swtpm, when this host offers a vTPM (ADR-0065). Absent means no vTPM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tpm: Option<TpmSection>,
    /// Where `Url` images are pulled from (ADR-0064). Absent means this host
    /// serves `BackingFile` images only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<RegistrySection>,
    /// Where a built disk is fetched from inside the cluster, by port-forward
    /// to one named pod (ADR-0190). Absent means this host fetches nothing
    /// from the cluster's artifact store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<ArtifactsSection>,
    /// Storage class name to directory.
    pub storage_classes: BTreeMap<String, PathBuf>,
    /// Network class name to its bridge, and whether guest ports on it are
    /// isolated (ADR-0144 Decision 3).
    pub network_classes: BTreeMap<String, NetworkClass>,
    /// Guest-sandbox directives this host cannot enforce and whose absence
    /// the operator accepted at install time (ADR-0139 Decision 4). Absent
    /// means none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardening: Option<HardeningSection>,
    /// The attestation CA this host signs its guests' certificates with
    /// (ADR-0146). Absent means the host does not opt in: no signer runs,
    /// no `attestationSubject` is published, and nothing about the vTPM path
    /// changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<AttestationSection>,
    /// Device class name to the PCI addresses of the functions it may hand
    /// out (ADR-0136 Decision 1). Absent on a host with no passthrough.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub device_classes: BTreeMap<String, Vec<String>>,
    /// Where this host listens for a move's link (ADR-0127 Decision 10). Absent means the host
    /// takes part in no move: it does not advertise `move`, so no move is admitted to or from it.
    #[serde(default, rename = "move", skip_serializing_if = "Option::is_none")]
    pub r#move: Option<MoveSection>,
}

/// `[move]`: the host's listener for a move's link (ADR-0127 Decision 10).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MoveSection {
    /// The address and port the destination listens on, on the zone network. An address, not a
    /// name: the peer is pinned by certificate, and a name would add a resolver to the path.
    pub listen: std::net::SocketAddr,
    /// How long either side waits for its peer at each step of a move, seconds: the source for
    /// the link to connect, the destination for the source to connect and, at cutover, for its
    /// VMM's migration socket. The cutover itself is bounded separately
    /// (`moving::CUTOVER_LIMIT`).
    #[serde(default = "MoveSection::default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
}

impl MoveSection {
    /// The default idle timeout, seconds.
    pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 120;
    /// The longest idle timeout, seconds.
    pub const MAX_IDLE_TIMEOUT_SECS: u64 = 3600;

    fn default_idle_timeout_secs() -> u64 {
        Self::DEFAULT_IDLE_TIMEOUT_SECS
    }

    /// [`Self::idle_timeout_secs`] as a duration.
    #[must_use]
    pub fn idle_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.idle_timeout_secs)
    }
}

/// `[attestation]`: the host opts in to the guest certificate signer
/// (ADR-0146 Decisions 1 and 5). Rendered by the installer from this type.
///
/// Exactly one signer is chosen: `ca_dir` signs under the host's own CA
/// (ADR-0146), `[attestation.openbao]` has OpenBao sign each request and
/// holds no CA on the host (ADR-0193). Both, or neither, is refused, so the
/// provider never starts with a half-configured section.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AttestationSection {
    /// Directory holding `ca.key` and `ca.crt` (ADR-0143 Decision 1): the
    /// local-CA signer. Absent with `[attestation.openbao]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_dir: Option<PathBuf>,
    /// Validity of every certificate the signer issues (or asks OpenBao
    /// for), in seconds; within the signer's own bounds. Default one day.
    #[serde(default = "AttestationSection::default_certificate_ttl_secs")]
    pub certificate_ttl_secs: u64,
    /// The OpenBao signer (ADR-0193). Absent with `ca_dir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openbao: Option<OpenBaoSignerSection>,
}

/// Which signer an [`AttestationSection`] chose; valid once the config parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignerChoice<'a> {
    /// The host's own CA in this directory (ADR-0146).
    LocalCa(&'a Path),
    /// OpenBao signs each request (ADR-0193).
    OpenBao(&'a OpenBaoSignerSection),
}

impl AttestationSection {
    /// The default certificate lifetime: one day.
    pub const DEFAULT_CERTIFICATE_TTL_SECS: u64 = 86_400;

    fn default_certificate_ttl_secs() -> u64 {
        Self::DEFAULT_CERTIFICATE_TTL_SECS
    }

    /// A local-CA section, as the installer writes it (ADR-0146 Decision 5).
    #[must_use]
    pub fn local_ca(ca_dir: PathBuf, certificate_ttl_secs: u64) -> Self {
        Self {
            ca_dir: Some(ca_dir),
            certificate_ttl_secs,
            openbao: None,
        }
    }

    /// [`Self::certificate_ttl_secs`] as a duration.
    #[must_use]
    pub fn certificate_ttl(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.certificate_ttl_secs)
    }

    /// The chosen signer. A section that names both or neither does not
    /// pass [`HostConfig::parse`]; on one built by hand, `ca_dir` wins.
    #[must_use]
    pub fn signer(&self) -> Option<SignerChoice<'_>> {
        match (&self.ca_dir, &self.openbao) {
            (Some(dir), _) => Some(SignerChoice::LocalCa(dir)),
            (None, Some(bao)) => Some(SignerChoice::OpenBao(bao)),
            (None, None) => None,
        }
    }

    /// The local CA's directory, when that is the signer.
    #[must_use]
    pub fn local_ca_dir(&self) -> Option<&Path> {
        match self.signer() {
            Some(SignerChoice::LocalCa(dir)) => Some(dir),
            _ => None,
        }
    }
}

/// `[attestation.openbao]`: where the provider has each guest's node
/// certificate signed (ADR-0193).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OpenBaoSignerSection {
    /// OpenBao's address: a bare `https` origin, e.g. `https://bao.example.com:8200`.
    pub address: String,
    /// The Kubernetes auth mount the provider logs in to, e.g. `kubernetes`.
    pub auth_mount: String,
    /// The login role on that mount.
    pub auth_role: String,
    /// The PKI mount that signs node certificates.
    pub pki_mount: String,
    /// The PKI role, which fixes the URI SAN from the login's identity.
    pub pki_role: String,
    /// The SPIFFE trust domain in the certificate's URI SAN,
    /// `x509pop://<trust domain>/provider/<ServiceAccount>`.
    pub trust_domain: String,
    /// The audience of the token the provider logs in with: a fresh token for
    /// its own ServiceAccount, requested per login, which OpenBao's role pins
    /// (ADR-0193). Never the API server's audience. Default `openbao`.
    #[serde(default = "OpenBaoSignerSection::default_audience")]
    pub audience: String,
}

impl OpenBaoSignerSection {
    /// The default login audience.
    pub const DEFAULT_AUDIENCE: &str = "openbao";

    fn default_audience() -> String {
        Self::DEFAULT_AUDIENCE.to_string()
    }
}

/// Longest token audience accepted.
const MAX_AUDIENCE: usize = 253;

/// Longest SPIFFE trust domain.
const MAX_TRUST_DOMAIN: usize = 255;

/// Whether `td` is a SPIFFE trust domain: lowercase letters, digits, dots,
/// dashes and underscores, not empty, at most 255 characters.
#[must_use]
pub fn valid_trust_domain(td: &str) -> bool {
    !td.is_empty()
        && td.len() <= MAX_TRUST_DOMAIN
        && td.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
        })
}

/// A network class (ADR-0144): the bridge it names, and whether the taps of
/// guests on it are put in kernel port isolation.
///
/// Written as a bridge string, which is every config from before ADR-0144 and
/// does not isolate (`default = "br0"`), or as a table that says so
/// explicitly (`sandbox = { bridge = "br1", isolate_ports = true }`). Explicit
/// over implicit: nothing infers isolation from a class name.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum NetworkClass {
    /// `name = "br0"`: a bridge, no port isolation.
    Bridge(String),
    /// `name = { bridge = "br0", isolate_ports = true }`.
    Table(NetworkClassTable),
}

/// The table form of a [`NetworkClass`].
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkClassTable {
    /// The bridge the class means on this host.
    pub bridge: String,
    /// Put each guest's tap on this bridge in kernel port isolation, so it
    /// reaches only non-isolated ports. Absent means false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub isolate_ports: bool,
}

impl NetworkClass {
    /// The bridge this class names.
    #[must_use]
    pub fn bridge(&self) -> &str {
        match self {
            Self::Bridge(bridge) => bridge,
            Self::Table(table) => &table.bridge,
        }
    }

    /// Whether the taps of guests on this class are isolated.
    #[must_use]
    pub fn isolates_ports(&self) -> bool {
        match self {
            Self::Bridge(_) => false,
            Self::Table(table) => table.isolate_ports,
        }
    }
}

impl From<&str> for NetworkClass {
    fn from(bridge: &str) -> Self {
        Self::Bridge(bridge.to_string())
    }
}

/// `[hardening]`: what the operator accepted not to have (ADR-0139).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HardeningSection {
    /// Unit directives (`PrivateIPC`) this host's systemd does not enforce.
    pub accepted_reduced: Vec<String>,
}

impl HostConfig {
    /// The directives the operator accepted this host not enforcing; empty
    /// when none (ADR-0139).
    #[must_use]
    pub fn accepted_reduced_hardening(&self) -> &[String] {
        self.hardening
            .as_ref()
            .map_or(&[], |h| h.accepted_reduced.as_slice())
    }

    /// This host's field manager: the Cloud Hypervisor class scoped to the
    /// `Provider` this host serves (ADR-0087).
    ///
    /// One systemd unit per host (ADR-0060) means one writer per host, and
    /// every host runs the same class. Applying under the bare class constant
    /// made each host's apply delete the other hosts' `VMImage.status`
    /// `perProvider` rows, which produced a permanent write loop rather than
    /// an error.
    #[must_use]
    pub fn field_manager(&self) -> String {
        provider_field_manager(
            FIELD_MANAGER_PROVIDER_CLOUD_HYPERVISOR,
            &self.provider.namespace,
            &self.provider.name,
        )
    }
}

/// `[provider]`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderSection {
    /// The `Provider` object's name. One Provider is one host (ADR-0060).
    pub name: String,
    /// Its namespace.
    pub namespace: String,
    /// Kubeconfig the provider authenticates with (ADR-0060 Decision 5).
    pub kubeconfig: PathBuf,
}

/// `[vmm]`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VmmSection {
    /// The `cloud-hypervisor` binary.
    pub binary: PathBuf,
    /// The version the bootstrap installed, for display. The provider trusts
    /// `vmm.ping`, not this string (ADR-0061 Decision 5).
    pub version: String,
    /// `CLOUDHV.fd`.
    pub firmware: PathBuf,
}

/// `[paths]`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PathsSection {
    /// Per-guest sockets live under here (tmpfs).
    pub run_root: PathBuf,
    /// Provider state (the EK CA) lives under here.
    pub state_root: PathBuf,
}

/// `[guests]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GuestsSection {
    /// First uid a guest may run as.
    pub uid_base: u32,
    /// How many uids, from `uid_base`.
    pub uid_count: u32,
    /// First uid of the vTPM range (ADR-0195 Decision 1): guest uid `g`'s
    /// swtpm runs as `tpm_uid_base + (g - uid_base)`, account
    /// `banlieue-t<g>`. `uid_count` uids, disjoint from the guests. Absent
    /// in a config written before ADR-0195; a vTPM is then refused until
    /// `install` is re-run, never run as the guest's uid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tpm_uid_base: Option<u32>,
}

impl GuestsSection {
    /// Whether `uid` is inside the guest range.
    #[must_use]
    pub fn contains(&self, uid: u32) -> bool {
        uid >= self.uid_base && uid - self.uid_base < self.uid_count
    }

    /// The uid guest `uid`'s vTPM runs as (ADR-0195 Decision 1); `None`
    /// when the host config has no vTPM range or `uid` is not a guest uid.
    #[must_use]
    pub fn tpm_uid(&self, uid: u32) -> Option<u32> {
        if !self.contains(uid) {
            return None;
        }
        self.tpm_uid_base?.checked_add(uid - self.uid_base)
    }
}

/// `[tpm]`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TpmSection {
    /// `swtpm`.
    pub swtpm: PathBuf,
    /// `swtpm_setup`.
    pub swtpm_setup: PathBuf,
    /// `swtpm_setup.conf` naming the host's EK CA.
    pub setup_config: PathBuf,
    /// The EK CA certificate the provider publishes (ADR-0065 Decision 6).
    pub ek_ca_certificate: PathBuf,
}

/// `[registry]`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RegistrySection {
    /// `registry/repository`, no tag or digest. The only repository this
    /// host pulls from: a reference in the cluster naming any other is
    /// refused, so whoever can write `VMImage` status still cannot point
    /// this host at an image its owner did not choose.
    pub repository: String,
    /// Directory holding `username` and `password`. Absent pulls
    /// anonymously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials_dir: Option<PathBuf>,
    /// Speak `http://`. Only for a registry on a private network or a test.
    #[serde(default)]
    pub plain_http: bool,
    /// Pulled images no `VMImage` or machine on this host uses any more
    /// (superseded by a rebuild) that are kept anyway, newest first, so a
    /// rollback does not pull again. Older ones are deleted (ADR-0064
    /// Decision 4).
    #[serde(default = "default_keep_unreferenced")]
    pub keep_unreferenced: u32,
}

/// Default for [`RegistrySection::keep_unreferenced`]: the previous build.
pub const DEFAULT_KEEP_UNREFERENCED: u32 = 1;

/// `[artifacts]`: the one pod this host port-forwards to for a built disk
/// (ADR-0190 Decision 5). Host-local by design (ADR-0062 Decision 4): the
/// namespace and pod come from here, never from the cluster, so whoever can
/// write `VMImage` status cannot point this host at another pod.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactsSection {
    /// The build namespace the serving pod runs in.
    pub namespace: String,
    /// The serving pod, by its fixed name (a StatefulSet's `-0` pod).
    pub pod: String,
    /// The port the pod serves on.
    #[serde(default = "default_artifacts_port")]
    pub port: u16,
    /// Fetched images no `VMImage` or machine on this host uses any more
    /// that are kept anyway, newest first, per image name (ADR-0190
    /// Decision 7).
    #[serde(default = "default_keep_unreferenced")]
    pub keep_unreferenced: u32,
}

/// Default for [`ArtifactsSection::port`]: where `banlieue artifact-serve`
/// listens.
pub const DEFAULT_ARTIFACTS_PORT: u16 = 8080;

/// Longest Kubernetes object name (a DNS subdomain).
const MAX_OBJECT_NAME: usize = 253;

fn default_artifacts_port() -> u16 {
    DEFAULT_ARTIFACTS_PORT
}

/// Whether `name` is a DNS-1123 subdomain: lowercase alphanumerics, `-` and
/// `.`, starting and ending alphanumeric.
fn is_dns_subdomain(name: &str) -> bool {
    let edge = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let bytes = name.as_bytes();
    name.len() <= MAX_OBJECT_NAME
        && edge(bytes.first())
        && edge(bytes.last())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'.'))
}

fn default_keep_unreferenced() -> u32 {
    DEFAULT_KEEP_UNREFERENCED
}

impl HostConfig {
    /// Parse and validate `text`.
    ///
    /// # Errors
    /// [`HostConfigError::Parse`] for malformed TOML or unknown keys,
    /// [`HostConfigError::Invalid`] for a value that parses but is refused.
    pub fn parse(text: &str) -> Result<Self, HostConfigError> {
        let config: Self = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    /// Read, parse and validate the file at `path`.
    ///
    /// # Errors
    /// [`HostConfigError::Read`] naming the path, or any [`Self::parse`]
    /// error.
    pub fn load(path: &Path) -> Result<Self, HostConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| HostConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&text)
    }

    /// Directory behind a storage class, if this host declares it.
    #[must_use]
    pub fn storage_path(&self, class: &str) -> Option<&Path> {
        self.storage_classes.get(class).map(PathBuf::as_path)
    }

    /// Bridge behind a network class, if this host declares it.
    #[must_use]
    pub fn bridge(&self, class: &str) -> Option<&str> {
        self.network_classes.get(class).map(NetworkClass::bridge)
    }

    /// Whether the taps of guests on this network class are isolated
    /// (ADR-0144). False for a class this host does not declare: the caller
    /// refuses the machine on the bridge lookup, never here.
    #[must_use]
    pub fn isolate_ports(&self, class: &str) -> bool {
        self.network_classes
            .get(class)
            .is_some_and(NetworkClass::isolates_ports)
    }

    /// Storage class names, for the failure domain. Names only.
    #[must_use]
    pub fn storage_class_names(&self) -> Vec<String> {
        self.storage_classes.keys().cloned().collect()
    }

    /// Device class names. Names only.
    #[must_use]
    pub fn device_class_names(&self) -> Vec<String> {
        self.device_classes.keys().cloned().collect()
    }

    /// Network class names, for the failure domain. Names only.
    #[must_use]
    pub fn network_class_names(&self) -> Vec<String> {
        self.network_classes.keys().cloned().collect()
    }

    fn validate(&self) -> Result<(), HostConfigError> {
        let mut paths: Vec<(&str, &Path)> = vec![
            ("provider.kubeconfig", &self.provider.kubeconfig),
            ("vmm.binary", &self.vmm.binary),
            ("vmm.firmware", &self.vmm.firmware),
            ("paths.run_root", &self.paths.run_root),
            ("paths.state_root", &self.paths.state_root),
        ];
        if let Some(t) = &self.tpm {
            paths.extend([
                ("tpm.swtpm", t.swtpm.as_path()),
                ("tpm.swtpm_setup", t.swtpm_setup.as_path()),
                ("tpm.setup_config", t.setup_config.as_path()),
                ("tpm.ek_ca_certificate", t.ek_ca_certificate.as_path()),
            ]);
        }
        if let Some(a) = &self.attestation {
            match (&a.ca_dir, &a.openbao) {
                (Some(_), Some(_)) => {
                    return invalid(
                        "[attestation] names both ca_dir and [attestation.openbao]: choose one signer",
                    );
                }
                (None, None) => {
                    return invalid(
                        "[attestation] needs a signer: ca_dir (the host's own CA) or [attestation.openbao]",
                    );
                }
                (Some(dir), None) => paths.push(("attestation.ca_dir", dir.as_path())),
                (None, Some(bao)) => validate_openbao(bao)?,
            }
            let ttl = a.certificate_ttl();
            if !(banlieue_attestation_ca::MIN_CERTIFICATE_TTL
                ..=banlieue_attestation_ca::MAX_CERTIFICATE_TTL)
                .contains(&ttl)
            {
                return invalid(format!(
                    "attestation.certificate_ttl_secs = {} is outside {} to {} seconds",
                    a.certificate_ttl_secs,
                    banlieue_attestation_ca::MIN_CERTIFICATE_TTL.as_secs(),
                    banlieue_attestation_ca::MAX_CERTIFICATE_TTL.as_secs(),
                ));
            }
        }
        if let Some(m) = &self.r#move {
            if m.listen.port() == 0 {
                return invalid("move.listen needs a port");
            }
            // The provider holds no CAP_NET_BIND_SERVICE; refused here, not at the first move.
            if m.listen.port() < 1024 {
                return invalid("move.listen needs a port of 1024 or above");
            }
            if !(1..=MoveSection::MAX_IDLE_TIMEOUT_SECS).contains(&m.idle_timeout_secs) {
                return invalid(format!(
                    "move.idle_timeout_secs = {} is outside 1 to {} seconds",
                    m.idle_timeout_secs,
                    MoveSection::MAX_IDLE_TIMEOUT_SECS
                ));
            }
        }
        if let Some(r) = &self.registry {
            if let Some(dir) = &r.credentials_dir {
                paths.push(("registry.credentials_dir", dir.as_path()));
            }
            let repo = banlieue_oci::Reference::parse(&r.repository)
                .map_err(|e| HostConfigError::Invalid(format!("registry.repository: {e}")))?;
            if repo.tag.is_some() || repo.digest.is_some() {
                return invalid("registry.repository must not carry a tag or digest");
            }
        }
        if let Some(a) = &self.artifacts {
            if !is_dns_subdomain(&a.namespace) {
                return invalid("artifacts.namespace is not a Kubernetes name");
            }
            if !is_dns_subdomain(&a.pod) {
                return invalid("artifacts.pod is not a Kubernetes name");
            }
            if a.port == 0 {
                return invalid("artifacts.port must not be 0");
            }
        }
        for (what, p) in paths {
            require_absolute(what, p)?;
        }

        let g = self.guests;
        if g.uid_count == 0 {
            return invalid("guests.uid_count must be at least 1");
        }
        if g.uid_base == 0 {
            return invalid("guests.uid_base must not include uid 0 (root)");
        }
        if g.uid_base.checked_add(g.uid_count - 1).is_none() {
            return invalid("guests.uid_base + uid_count overflows the uid space");
        }
        if let Some(t) = g.tpm_uid_base {
            if t == 0 {
                return invalid("guests.tpm_uid_base must not include uid 0 (root)");
            }
            let Some(t_end) = t.checked_add(g.uid_count - 1) else {
                return invalid("guests.tpm_uid_base + uid_count overflows the uid space");
            };
            let g_end = g.uid_base + (g.uid_count - 1);
            if t <= g_end && g.uid_base <= t_end {
                return invalid("guests.tpm_uid_base: the vTPM range overlaps the guest range");
            }
        }

        if self.storage_classes.is_empty() {
            return invalid("at least one [storage_classes] entry is required");
        }
        if self.network_classes.is_empty() {
            return invalid("at least one [network_classes] entry is required");
        }
        for (name, path) in &self.storage_classes {
            require_class_name(name)?;
            require_absolute(&format!("storage_classes.{name}"), path)?;
        }
        for (name, class) in &self.network_classes {
            require_class_name(name)?;
            require_interface_name(&format!("network_classes.{name}"), class.bridge())?;
        }
        for name in self.accepted_reduced_hardening() {
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return invalid(format!(
                    "hardening.accepted_reduced: {name:?} is not a unit directive name"
                ));
            }
        }
        self.validate_device_classes()
    }

    /// Each class is a DNS label naming at least one well-formed address,
    /// and no address is declared twice.
    fn validate_device_classes(&self) -> Result<(), HostConfigError> {
        let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
        for (name, addresses) in &self.device_classes {
            require_class_name(name)?;
            if addresses.is_empty() {
                return invalid(format!("device_classes.{name} names no device"));
            }
            for a in addresses {
                if !crate::vfio::valid_address(a) {
                    return invalid(format!(
                        "device_classes.{name}: {a:?} is not a PCI address (DDDD:BB:DD.F, lowercase)"
                    ));
                }
                if let Some(other) = seen.insert(a, name) {
                    return invalid(format!(
                        "device {a} is declared twice (device_classes.{other} and \
                         device_classes.{name}): a device belongs to one class"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Every `[attestation.openbao]` value, refused naming its key.
fn validate_openbao(bao: &OpenBaoSignerSection) -> Result<(), HostConfigError> {
    crate::openbao::check_origin(&bao.address)
        .map_err(|e| HostConfigError::Invalid(format!("attestation.openbao.address: {e}")))?;
    for (key, value) in [
        ("auth_mount", &bao.auth_mount),
        ("pki_mount", &bao.pki_mount),
    ] {
        if !crate::openbao::valid_path(value) {
            return invalid(format!(
                "attestation.openbao.{key} = {value:?} is not a mount path \
                 (letters, digits, '.', '-', '_', segments separated by '/')"
            ));
        }
    }
    for (key, value) in [("auth_role", &bao.auth_role), ("pki_role", &bao.pki_role)] {
        if !crate::openbao::valid_segment(value) {
            return invalid(format!(
                "attestation.openbao.{key} = {value:?} is not a role name (letters, digits, '.', '-', '_')"
            ));
        }
    }
    let audience_ok = !bao.audience.is_empty()
        && bao.audience.len() <= MAX_AUDIENCE
        && bao.audience.bytes().all(|b| (b'!'..=b'~').contains(&b));
    if !audience_ok {
        return invalid(format!(
            "attestation.openbao.audience = {:?} must be printable ASCII with no spaces",
            bao.audience
        ));
    }
    if !valid_trust_domain(&bao.trust_domain) {
        return invalid(format!(
            "attestation.openbao.trust_domain = {:?} is not a SPIFFE trust domain \
             (lowercase letters, digits, '.', '-', '_')",
            bao.trust_domain
        ));
    }
    Ok(())
}

fn invalid<T>(msg: impl Into<String>) -> Result<T, HostConfigError> {
    Err(HostConfigError::Invalid(msg.into()))
}

fn require_absolute(what: &str, p: &Path) -> Result<(), HostConfigError> {
    if p.is_absolute() {
        return Ok(());
    }
    invalid(format!(
        "{what} must be an absolute path, got {}",
        p.display()
    ))
}

/// A lowercase DNS label: what a class name has to be to live in a CR.
fn require_class_name(name: &str) -> Result<(), HostConfigError> {
    let ok = !name.is_empty()
        && name.len() <= MAX_CLASS_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if ok {
        return Ok(());
    }
    invalid(format!(
        "class name {name:?} must be a lowercase DNS label (a-z, 0-9, '-')"
    ))
}

/// A Linux interface name: 1 to 15 bytes, no '/', no whitespace, not "." or "..".
pub(crate) fn require_interface_name(what: &str, name: &str) -> Result<(), HostConfigError> {
    // One rule, the kernel's, shared with the syscalls in `sys`.
    if crate::sys::valid_ifname(name) {
        return Ok(());
    }
    invalid(format!(
        "{what} = {name:?} is not a valid interface name (1-{MAX_INTERFACE_NAME} chars, no '/' ':' or spaces)"
    ))
}

#[cfg(test)]
#[path = "host_config_tests.rs"]
mod host_config_tests;
