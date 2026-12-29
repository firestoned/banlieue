// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! An in-memory host for the unit tests.
//!
//! As strict as the real one where it matters (`rules/testing.md`: a fake
//! more permissive than the real thing hides bugs): writing into a missing
//! directory fails, `mkdir` refuses a symlink, changing the mode of a
//! symlink fails, and an owner must be a user and group that exist. The
//! commands the stages run are simulated: `useradd` creates the user,
//! `swtpm_setup` creates the CA
//! and writes an EK certificate, `systemctl enable --now` starts a unit.

use crate::ops::{CgroupMode, Cmd, Host, Kind, Owner, Probe, Stat};
use banlieue_provider_cloud_hypervisor::vfio::NodeInfo;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// An EK certificate `swtpm_setup` minted for
/// `banlieue-selftest:00000000-0000-4000-8000-000000000000` (DER).
pub const SELFTEST_EK_DER: &[u8] = include_bytes!("fixtures/ek-rsa2048-selftest.der");

/// The provider user's ids when the fake `useradd` creates it.
const FAKE_SYSTEM_ID: u32 = 998;
/// The systemd a modern fake host runs.
const FAKE_SYSTEMD_VERSION: u32 = 252;
/// The kvm group's id.
const FAKE_KVM_GID: u32 = 993;
/// The GPU [`FakeHost::put_vfio_gpu`] puts.
pub const FAKE_GPU: &str = "0000:01:00.0";
/// Its audio function, in the same IOMMU group.
pub const FAKE_GPU_AUDIO: &str = "0000:01:00.1";
/// Their root port, a PCI bridge in the same group.
pub const FAKE_ROOT_PORT: &str = "0000:00:01.0";
/// Their IOMMU group.
pub const FAKE_GPU_GROUP: u32 = 1;
/// The `misc` major, the VFIO container's.
const FAKE_MISC_MAJOR: u32 = 10;
/// The `vfio` major, the group nodes'.
const FAKE_VFIO_MAJOR: u32 = 241;

/// The attestation CA directory's mode.
const ATTESTATION_DIR_MODE: u32 = 0o700;
/// The attestation CA key's mode.
const ATTESTATION_KEY_MODE: u32 = 0o600;
/// The attestation CA certificate's mode.
const ATTESTATION_CERT_MODE: u32 = 0o644;

/// One filesystem entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// What it is.
    pub kind: Kind,
    /// A file's bytes.
    pub data: Vec<u8>,
    /// Permission bits.
    pub mode: u32,
    /// Owner.
    pub owner: Owner,
}

/// Everything the fake remembers; `Clone` + `Eq` so a test can snapshot it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// The filesystem.
    pub fs: BTreeMap<PathBuf, Node>,
    /// Users: name → (uid, gid).
    pub users: BTreeMap<String, (u32, u32)>,
    /// Groups: name → (gid, members).
    pub groups: BTreeMap<String, (u32, BTreeSet<String>)>,
    /// Units and their state.
    pub units: BTreeMap<String, String>,
    /// Device nodes' majors, numeric owners and modes, by path (ADR-0136).
    pub device_nodes: BTreeMap<PathBuf, NodeInfo>,
}

/// Knobs that are not state.
#[derive(Clone, Debug)]
pub struct Env {
    /// `systemd-detect-virt --vm`.
    pub virt: Option<String>,
    /// CPU architecture.
    pub arch: String,
    /// Short host name.
    pub hostname: String,
    /// systemd is PID 1.
    pub systemd_running: bool,
    /// The process is root.
    pub root: bool,
    /// NSS consults `/etc/userdb` (the `systemd` module).
    pub nss_systemd: bool,
    /// Free bytes by path prefix.
    pub free: BTreeMap<PathBuf, u64>,
    /// `systemctl --version`'s major number; `None` when unreadable.
    pub systemd_version: Option<u32>,
    /// cgroup v2 (the unified hierarchy).
    pub cgroup_unified: bool,
    /// What `iptables -S` prints, by table (`filter`, `nat`); a table not
    /// here is one `iptables` fails to read.
    pub iptables: BTreeMap<String, String>,
}

impl Default for Env {
    fn default() -> Self {
        Self {
            virt: None,
            arch: "x86_64".into(),
            hostname: "bar".into(),
            systemd_running: true,
            root: true,
            nss_systemd: true,
            free: BTreeMap::new(),
            systemd_version: Some(FAKE_SYSTEMD_VERSION),
            cgroup_unified: true,
            iptables: BTreeMap::new(),
        }
    }
}

/// The fake host.
#[derive(Debug, Default)]
pub struct FakeHost {
    /// Its state.
    pub state: Mutex<State>,
    /// Its environment.
    pub env: Mutex<Env>,
    /// Every mutating command, in order.
    pub ran: Mutex<Vec<Cmd>>,
}

fn not_found(p: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("{}: not found", p.display()),
    )
}

impl FakeHost {
    /// A Debian-like host with root, a kvm group, `/dev/kvm`, a bridge
    /// `virbr0`, systemd in `nsswitch.conf`, and nothing banlieue installed.
    #[must_use]
    pub fn debian() -> Self {
        let h = Self::default();
        {
            let mut s = h.state.lock().unwrap();
            s.users.insert("root".into(), (0, 0));
            s.groups.insert("root".into(), (0, BTreeSet::new()));
            s.groups
                .insert("kvm".into(), (FAKE_KVM_GID, BTreeSet::new()));
        }
        for d in [
            "/",
            "/etc",
            "/var",
            "/var/lib",
            "/run",
            "/usr",
            "/usr/local",
            "/srv",
            "/opt",
            "/dev",
        ] {
            h.put_dir(d);
        }
        h.put_dir("/usr/local/bin");
        h.put_file("/dev/kvm", b"", Kind::Other);
        h.put_dir("/sys/class/net/virbr0/bridge");
        h.put_file(
            "/etc/nsswitch.conf",
            b"passwd:         files systemd\ngroup:          files systemd\n",
            Kind::File,
        );
        h.env.lock().unwrap().free.insert("/srv".into(), 500 << 30);
        h
    }

    /// Set what `iptables [-t table] -S` prints for `table`.
    pub fn put_iptables(&self, table: &str, output: &str) {
        self.env
            .lock()
            .unwrap()
            .iptables
            .insert(table.to_string(), output.to_string());
    }

    /// Put a root-owned directory (and its ancestors) at `path`.
    pub fn put_dir(&self, path: &str) {
        let mut s = self.state.lock().unwrap();
        for a in Path::new(path).ancestors() {
            s.fs.entry(a.to_path_buf()).or_insert_with(|| Node {
                kind: Kind::Dir,
                data: vec![],
                mode: 0o755,
                owner: Owner::root(),
            });
        }
    }

    /// Put a root-owned entry at `path`.
    pub fn put_file(&self, path: &str, data: &[u8], kind: Kind) {
        if let Some(parent) = Path::new(path).parent() {
            self.put_dir(&parent.to_string_lossy());
        }
        self.state.lock().unwrap().fs.insert(
            PathBuf::from(path),
            Node {
                kind,
                data: data.to_vec(),
                mode: 0o644,
                owner: Owner::root(),
            },
        );
    }

    /// Put a symlink at `path` pointing at `target`, replacing what is
    /// there (sysfs names devices and drivers by links).
    pub fn put_link(&self, path: &str, target: &str) {
        if let Some(parent) = Path::new(path).parent() {
            self.put_dir(&parent.to_string_lossy());
        }
        self.state.lock().unwrap().fs.insert(
            PathBuf::from(path),
            Node {
                kind: Kind::Symlink(PathBuf::from(target)),
                data: vec![],
                mode: 0o777,
                owner: Owner::root(),
            },
        );
    }

    /// The host of #190, ready for passthrough (ADR-0136): an IOMMU, a GPU
    /// (`FAKE_GPU`) and its audio function on `vfio-pci` sharing IOMMU
    /// group 1 with their root port, a reset method, the VFIO container and
    /// a free group node. Tests break one piece at a time.
    pub fn put_vfio_gpu(&self) {
        let function = |address: &str, driver: &str, group: u32, class: &str| {
            let dev = format!("/sys/bus/pci/devices/{address}");
            self.put_link(
                &format!("{dev}/driver"),
                &format!("../../../bus/pci/drivers/{driver}"),
            );
            self.put_link(
                &format!("{dev}/iommu_group"),
                &format!("../../../kernel/iommu_groups/{group}"),
            );
            self.put_file(
                &format!("{dev}/class"),
                format!("{class}\n").as_bytes(),
                Kind::File,
            );
            self.put_file(&format!("{dev}/vendor"), b"0x10de\n", Kind::File);
            self.put_file(&format!("{dev}/device"), b"0x2684\n", Kind::File);
            // Last: sysfs lists each function as a link to its device.
            self.put_link(&dev, &format!("../../../devices/pci0000:00/{address}"));
            self.put_link(
                &format!("/sys/kernel/iommu_groups/{group}/devices/{address}"),
                &format!("../../../../devices/pci0000:00/{address}"),
            );
        };
        function(FAKE_GPU, "vfio-pci", FAKE_GPU_GROUP, "0x030000");
        function(FAKE_GPU_AUDIO, "vfio-pci", FAKE_GPU_GROUP, "0x040300");
        function(FAKE_ROOT_PORT, "pcieport", FAKE_GPU_GROUP, "0x060400");
        self.put_file(
            &format!("/sys/bus/pci/devices/{FAKE_GPU}/reset_method"),
            b"flr bus\n",
            Kind::File,
        );
        self.put_file(
            "/proc/cmdline",
            b"BOOT_IMAGE=/vmlinuz root=/dev/mapper/vg-root intel_iommu=on iommu=pt\n",
            Kind::File,
        );
        self.put_file(
            "/proc/devices",
            b"Character devices:\n 10 misc\n240 vfio-dev\n241 vfio\n\nBlock devices:\n  8 sd\n",
            Kind::File,
        );
        self.put_file(
            "/sys/module/vfio_iommu_type1/parameters/allow_unsafe_interrupts",
            b"N\n",
            Kind::File,
        );
        let mut s = self.state.lock().unwrap();
        s.device_nodes.insert(
            "/dev/vfio/vfio".into(),
            NodeInfo {
                char_major: Some(FAKE_MISC_MAJOR),
                uid: 0,
                gid: 0,
                mode: 0o666,
            },
        );
        s.device_nodes.insert(
            format!("/dev/vfio/{FAKE_GPU_GROUP}").into(),
            NodeInfo {
                char_major: Some(FAKE_VFIO_MAJOR),
                uid: 0,
                gid: 0,
                mode: 0o600,
            },
        );
    }

    /// A device node at `path`, replacing whatever was there.
    pub fn put_vfio_node(&self, path: &str, info: NodeInfo) {
        self.state
            .lock()
            .unwrap()
            .device_nodes
            .insert(path.into(), info);
    }

    /// What the host's own package manager would have installed: the
    /// commands of `packages`, on `PATH`. banlieue installs none of them
    /// (ADR-0084 Decision 1).
    pub fn install_packages(&self, packages: &[&str]) {
        for p in packages {
            for cmd in commands_of(p) {
                self.put_file(&format!("/usr/bin/{cmd}"), b"", Kind::File);
            }
        }
    }

    /// A copy of the state, for before/after comparison.
    #[must_use]
    pub fn snapshot(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    /// The mutating commands run so far, as strings.
    #[must_use]
    pub fn commands(&self) -> Vec<String> {
        self.ran.lock().unwrap().iter().map(Cmd::display).collect()
    }

    fn check_owner(s: &State, owner: &Owner) -> io::Result<()> {
        if !s.users.contains_key(&owner.user) && !Self::userdb_has(s, &owner.user) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no passwd entry for {}", owner.user),
            ));
        }
        if !s.groups.contains_key(&owner.group) && !Self::userdb_has(s, &owner.group) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no group entry for {}", owner.group),
            ));
        }
        Ok(())
    }

    fn userdb_has(s: &State, name: &str) -> bool {
        s.fs.contains_key(&Path::new("/etc/userdb").join(format!("{name}.user")))
    }

    fn parent_is_dir(s: &State, path: &Path) -> io::Result<()> {
        let parent = path.parent().ok_or_else(|| not_found(path))?;
        match s.fs.get(parent) {
            Some(n) if n.kind == Kind::Dir => Ok(()),
            _ => Err(not_found(parent)),
        }
    }

    /// `getent passwd`/`group` lines from users, groups and (with the
    /// systemd NSS module) userdb records.
    fn nss_lines(&self, db: &str) -> Vec<String> {
        let s = self.state.lock().unwrap();
        let mut lines = Vec::new();
        if db == "passwd" {
            for (name, (uid, gid)) in &s.users {
                lines.push(format!("{name}:x:{uid}:{gid}::/:/usr/sbin/nologin"));
            }
        } else {
            for (name, (gid, members)) in &s.groups {
                let m: Vec<&str> = members.iter().map(String::as_str).collect();
                lines.push(format!("{name}:x:{gid}:{}", m.join(",")));
            }
        }
        if self.env.lock().unwrap().nss_systemd {
            let ext = if db == "passwd" { ".user" } else { ".group" };
            for (p, n) in &s.fs {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                if !p.starts_with("/etc/userdb") || n.kind != Kind::File || !name.ends_with(ext) {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_slice(&n.data).unwrap_or_default();
                if db == "passwd" {
                    lines.push(format!(
                        "{}:x:{}:{}::/:/usr/sbin/nologin",
                        v["userName"].as_str().unwrap_or_default(),
                        v["uid"],
                        v["gid"]
                    ));
                } else {
                    lines.push(format!(
                        "{}:x:{}:",
                        v["groupName"].as_str().unwrap_or_default(),
                        v["gid"]
                    ));
                }
            }
        }
        lines
    }

    fn simulate(&self, cmd: &Cmd) -> io::Result<String> {
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        match (cmd.program.as_str(), args.as_slice()) {
            ("useradd", [.., name]) => self.useradd(&args, name)?,
            ("groupadd", [.., name]) => self.groupadd(&args, name)?,
            ("usermod", ["-aG", group, user]) => {
                let mut s = self.state.lock().unwrap();
                let g = s
                    .groups
                    .get_mut(*group)
                    .ok_or_else(|| io::Error::other(format!("usermod: no group {group}")))?;
                g.1.insert((*user).to_string());
            }
            ("gpasswd", ["-d", user, group]) => {
                let mut s = self.state.lock().unwrap();
                let g = s
                    .groups
                    .get_mut(*group)
                    .ok_or_else(|| io::Error::other(format!("gpasswd: no group {group}")))?;
                if !g.1.remove(*user) {
                    return Err(io::Error::other(format!(
                        "gpasswd: {user} is not in {group}"
                    )));
                }
            }
            ("systemctl", ["daemon-reload"]) => {}
            ("systemctl", ["restart", unit]) => {
                let s = self.state.lock().unwrap();
                if s.units.get(*unit).map(String::as_str) != Some("active") {
                    return Err(io::Error::other(format!("fake: {unit} is not running")));
                }
            }
            ("systemctl", ["enable", "--now", unit]) => {
                self.state
                    .lock()
                    .unwrap()
                    .units
                    .insert((*unit).to_string(), "active".into());
            }
            ("systemd-tmpfiles", ["--create", _]) => {
                let mut s = self.state.lock().unwrap();
                for (dir, mode, user) in [
                    ("/run/banlieue", 0o755, "root"),
                    ("/run/banlieue/ch", 0o711, "banlieue"),
                    ("/run/banlieue/ch/tpm", 0o711, "banlieue"),
                ] {
                    s.fs.entry(dir.into()).or_insert(Node {
                        kind: Kind::Dir,
                        data: vec![],
                        mode,
                        owner: Owner::new(user, user),
                    });
                }
                // The `c` line: the tun node, and its parent.
                s.fs.entry("/dev/net".into()).or_insert(Node {
                    kind: Kind::Dir,
                    data: vec![],
                    mode: 0o755,
                    owner: Owner::root(),
                });
                s.fs.entry("/dev/net/tun".into()).or_insert(Node {
                    kind: Kind::Other,
                    data: vec![],
                    mode: 0o666,
                    owner: Owner::root(),
                });
            }
            ("swtpm_setup", _) => self.swtpm_setup(&args)?,
            (p, _) => return Err(io::Error::other(format!("fake: unexpected command {p}"))),
        }
        Ok(String::new())
    }

    /// The value after `flag`, as a number.
    fn numeric_flag(args: &[&str], flag: &str) -> Option<u32> {
        args.iter()
            .position(|a| *a == flag)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok())
    }

    /// `groupadd [--system] [--gid N] name`: as the real one, a name or a gid
    /// already in use is an error.
    fn groupadd(&self, args: &[&str], name: &str) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        let gid = Self::numeric_flag(args, "--gid").unwrap_or(FAKE_SYSTEM_ID);
        if s.groups.contains_key(name) {
            return Err(io::Error::other(format!("groupadd: group '{name}' exists")));
        }
        if Self::numeric_flag(args, "--gid")
            .is_some_and(|g| s.groups.values().any(|(id, _)| *id == g))
        {
            return Err(io::Error::other(format!("groupadd: GID {gid} exists")));
        }
        s.groups.insert(name.to_string(), (gid, BTreeSet::new()));
        Ok(())
    }

    /// `useradd [--uid N] [--gid G | --user-group] name`: as the real one,
    /// a name or uid in use is an error, and `--gid` must name a group that
    /// exists.
    fn useradd(&self, args: &[&str], name: &str) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        if s.users.contains_key(name) {
            return Err(io::Error::other(format!("useradd: user '{name}' exists")));
        }
        let explicit_uid = Self::numeric_flag(args, "--uid");
        if explicit_uid.is_some_and(|u| s.users.values().any(|(id, _)| *id == u)) {
            return Err(io::Error::other("useradd: UID is not unique"));
        }
        let uid = explicit_uid.unwrap_or(FAKE_SYSTEM_ID);
        if let Some(gid) = Self::numeric_flag(args, "--gid") {
            if !s.groups.values().any(|(id, _)| *id == gid) {
                return Err(io::Error::other(format!(
                    "useradd: group {gid} does not exist"
                )));
            }
            s.users.insert(name.to_string(), (uid, gid));
            return Ok(());
        }
        s.users.insert(name.to_string(), (uid, uid));
        s.groups.insert(name.to_string(), (uid, BTreeSet::new()));
        Ok(())
    }

    /// `swtpm_setup`, as the provider's user: first use creates the CA it
    /// is configured with; every manufacture advances the CA's serial, as
    /// the real one does; `--write-ek-cert-files` writes the certificate.
    fn swtpm_setup(&self, args: &[&str]) -> io::Result<()> {
        let value = |flag: &str| {
            args.iter()
                .position(|a| *a == flag)
                .and_then(|i| args.get(i + 1))
                .map(|s| PathBuf::from(*s))
        };
        let ca = PathBuf::from(crate::paths::EK_CA_DIR);
        let owner = Owner::new("banlieue", "banlieue");
        let mut s = self.state.lock().unwrap();
        if !s.fs.contains_key(&ca.join("issuercert.pem")) {
            for (f, mode) in [("signkey.pem", 0o640), ("issuercert.pem", 0o640)] {
                s.fs.insert(
                    ca.join(f),
                    Node {
                        kind: Kind::File,
                        data: f.as_bytes().to_vec(),
                        mode,
                        owner: owner.clone(),
                    },
                );
            }
        }
        let serial = ca.join("certserial");
        let next =
            s.fs.get(&serial)
                .and_then(|n| String::from_utf8_lossy(&n.data).trim().parse::<u64>().ok())
                .unwrap_or(0)
                + 1;
        s.fs.insert(
            serial,
            Node {
                kind: Kind::File,
                data: next.to_string().into_bytes(),
                mode: 0o640,
                owner: owner.clone(),
            },
        );
        if let Some(dir) = value("--write-ek-cert-files") {
            s.fs.insert(
                dir.join("ek-rsa2048.crt"),
                Node {
                    kind: Kind::File,
                    data: SELFTEST_EK_DER.to_vec(),
                    mode: 0o640,
                    owner,
                },
            );
        }
        Ok(())
    }
}

/// The commands a package puts on `PATH`.
fn commands_of(package: &str) -> &'static [&'static str] {
    match package {
        "swtpm" => &["swtpm"],
        "swtpm-tools" => &["swtpm_setup", "swtpm_localca"],
        "systemd" => &["systemctl", "systemd-tmpfiles", "systemd-detect-virt"],
        _ => &[],
    }
}

impl Probe for FakeHost {
    fn stat(&self, path: &Path) -> Option<Stat> {
        let s = self.state.lock().unwrap();
        s.fs.get(path).map(|n| Stat {
            kind: n.kind.clone(),
            mode: n.mode,
            owner: n.owner.clone(),
        })
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let s = self.state.lock().unwrap();
        match s.fs.get(path) {
            Some(n) if n.kind == Kind::File || n.kind == Kind::Other => Ok(n.data.clone()),
            _ => Err(not_found(path)),
        }
    }

    fn list(&self, path: &Path) -> Vec<String> {
        let s = self.state.lock().unwrap();
        // Device nodes are entries of their directory too (`/dev/vfio`).
        s.fs.keys()
            .chain(s.device_nodes.keys())
            .filter(|p| p.parent() == Some(path))
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect()
    }

    fn which(&self, command: &str) -> Option<PathBuf> {
        ["/usr/bin", "/usr/sbin", "/usr/local/bin"]
            .iter()
            .map(|d| Path::new(d).join(command))
            .find(|p| self.exists(p))
    }

    fn getent(&self, db: &str, key: &str) -> Option<String> {
        self.nss_lines(db).into_iter().find(|l| {
            let f: Vec<&str> = l.split(':').collect();
            f.first() == Some(&key) || f.get(2) == Some(&key)
        })
    }

    fn getent_all(&self, db: &str) -> Vec<String> {
        self.nss_lines(db)
    }

    fn free_bytes(&self, path: &Path) -> Option<u64> {
        let env = self.env.lock().unwrap();
        path.ancestors().find_map(|a| env.free.get(a).copied())
    }

    fn virtualization(&self) -> Option<String> {
        self.env.lock().unwrap().virt.clone()
    }

    fn arch(&self) -> String {
        self.env.lock().unwrap().arch.clone()
    }

    fn hostname(&self) -> String {
        self.env.lock().unwrap().hostname.clone()
    }

    fn systemd_running(&self) -> bool {
        self.env.lock().unwrap().systemd_running
    }

    fn query(&self, cmd: &Cmd) -> Option<String> {
        let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
        match (cmd.program.as_str(), args.as_slice()) {
            ("systemctl", ["is-active", unit]) => Some(
                self.state
                    .lock()
                    .unwrap()
                    .units
                    .get(*unit)
                    .cloned()
                    .unwrap_or_else(|| "inactive".into()),
            ),
            ("systemctl", ["list-units", ..]) => Some(String::new()),
            ("iptables", ["-S"]) => self.env.lock().unwrap().iptables.get("filter").cloned(),
            ("iptables", ["-t", table, "-S"]) => {
                self.env.lock().unwrap().iptables.get(*table).cloned()
            }
            (p, ["--version"]) if self.exists(Path::new(p)) => Some(format!("{p} v55.0\n")),
            _ => None,
        }
    }

    fn is_root(&self) -> bool {
        self.env.lock().unwrap().root
    }

    fn cgroup_mode(&self) -> CgroupMode {
        if self.env.lock().unwrap().cgroup_unified {
            return CgroupMode::Unified;
        }
        CgroupMode::Legacy
    }

    fn systemd_version(&self) -> Option<u32> {
        self.env.lock().unwrap().systemd_version
    }

    /// The real checks, not a lookalike: the fake's CA files are copied,
    /// with their modes, into a scratch directory and loaded by the CA
    /// crate's own `load`, so the fake refuses exactly what it refuses.
    fn attestation_ca(&self, dir: &Path) -> Result<crate::attestation::CaInfo, String> {
        use std::os::unix::fs::PermissionsExt;
        let s = self.state.lock().unwrap();
        let dir_node = s.fs.get(dir).ok_or("nothing is there")?;
        if dir_node.kind != Kind::Dir {
            return Err("the CA directory is a symlink or not a directory".into());
        }
        let scratch = tempfile::tempdir().map_err(|e| e.to_string())?;
        let copy = scratch.path().join("ca");
        std::fs::create_dir(&copy).map_err(|e| e.to_string())?;
        for file in [
            crate::attestation::CA_KEY_FILE,
            crate::attestation::CA_CERT_FILE,
        ] {
            let Some(n) = s.fs.get(&dir.join(file)) else {
                continue;
            };
            let path = copy.join(file);
            match &n.kind {
                Kind::File => std::fs::write(&path, &n.data).map_err(|e| e.to_string())?,
                _ => {
                    std::os::unix::fs::symlink("/nonexistent", &path).map_err(|e| e.to_string())?
                }
            }
            if n.kind == Kind::File {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(n.mode))
                    .map_err(|e| e.to_string())?;
            }
        }
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(dir_node.mode))
            .map_err(|e| e.to_string())?;
        let out = crate::attestation::inspect(&copy);
        // Let the scratch directory be removed whatever its mode.
        let _ = std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o700));
        out
    }

    /// As the real one: the fake's pending files are copied, with their
    /// modes, into a scratch directory and loaded by the CA crate's own
    /// `PendingCa::load`.
    fn pending_attestation_ca(&self, dir: &Path) -> Result<String, String> {
        let s = self.state.lock().unwrap();
        let (_scratch, copy) = scratch_pending(&s, dir)?;
        let out = banlieue_attestation_ca::PendingCa::load(&copy)
            .map(|p| p.common_name().to_string())
            .map_err(|e| e.to_string());
        let _ =
            std::fs::set_permissions(&copy, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        out
    }
    fn vfio_node(&self, path: &Path) -> Option<NodeInfo> {
        self.state.lock().unwrap().device_nodes.get(path).copied()
    }
}

/// The fake's pending CA request in `dir`, copied with its modes into a
/// scratch directory so the CA crate can act on real files.
fn scratch_pending(s: &State, dir: &Path) -> Result<(tempfile::TempDir, PathBuf), String> {
    use std::os::unix::fs::PermissionsExt;
    let dir_node = s.fs.get(dir).ok_or("nothing is there")?;
    if dir_node.kind != Kind::Dir {
        return Err("the pending directory is a symlink or not a directory".into());
    }
    let scratch = tempfile::tempdir().map_err(|e| e.to_string())?;
    let copy = scratch.path().join("pending");
    std::fs::create_dir(&copy).map_err(|e| e.to_string())?;
    for file in [
        crate::attestation::CA_KEY_FILE,
        crate::attestation::CA_CSR_FILE,
    ] {
        let Some(n) = s.fs.get(&dir.join(file)) else {
            continue;
        };
        let path = copy.join(file);
        std::fs::write(&path, &n.data).map_err(|e| e.to_string())?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(n.mode))
            .map_err(|e| e.to_string())?;
    }
    std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(dir_node.mode))
        .map_err(|e| e.to_string())?;
    Ok((scratch, copy))
}

impl Host for FakeHost {
    fn mkdir(&self, path: &Path, mode: u32, owner: &Owner) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        Self::check_owner(&s, owner)?;
        let mut missing: Vec<PathBuf> = path
            .ancestors()
            .skip(1)
            .take_while(|a| !s.fs.contains_key(*a))
            .map(Path::to_path_buf)
            .collect();
        missing.reverse();
        for a in missing {
            s.fs.insert(
                a,
                Node {
                    kind: Kind::Dir,
                    data: vec![],
                    mode: 0o755,
                    owner: Owner::root(),
                },
            );
        }
        match s.fs.get_mut(path) {
            Some(n) if n.kind != Kind::Dir => Err(io::Error::other(format!(
                "{}: not a directory ({:?})",
                path.display(),
                n.kind
            ))),
            Some(n) => {
                n.mode = mode;
                n.owner = owner.clone();
                Ok(())
            }
            None => {
                s.fs.insert(
                    path.to_path_buf(),
                    Node {
                        kind: Kind::Dir,
                        data: vec![],
                        mode,
                        owner: owner.clone(),
                    },
                );
                Ok(())
            }
        }
    }

    fn write(&self, path: &Path, data: &[u8], mode: u32, owner: &Owner) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        Self::check_owner(&s, owner)?;
        Self::parent_is_dir(&s, path)?;
        if s.fs.get(path).is_some_and(|n| n.kind == Kind::Dir) {
            return Err(io::Error::other(format!(
                "{}: is a directory",
                path.display()
            )));
        }
        s.fs.insert(
            path.to_path_buf(),
            Node {
                kind: Kind::File,
                data: data.to_vec(),
                mode,
                owner: owner.clone(),
            },
        );
        Ok(())
    }

    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        Self::parent_is_dir(&s, link)?;
        s.fs.insert(
            link.to_path_buf(),
            Node {
                kind: Kind::Symlink(target.to_path_buf()),
                data: vec![],
                mode: 0o777,
                owner: Owner::root(),
            },
        );
        Ok(())
    }

    fn set_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        match s.fs.get_mut(path) {
            None => Err(not_found(path)),
            Some(n) if matches!(n.kind, Kind::Symlink(_)) => Err(io::Error::other(format!(
                "{}: refusing a symlink",
                path.display()
            ))),
            Some(n) => {
                n.mode = mode;
                Ok(())
            }
        }
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        s.fs.retain(|p, _| !p.starts_with(path));
        Ok(())
    }

    /// As the real one: a name outside the alphabet is refused (by the CA
    /// crate itself), an existing key or certificate is never replaced, the
    /// owner must exist and the parent directory must exist. The directory
    /// is `0700`, the key `0600`, the certificate `0644`, all owned by
    /// `owner`.
    fn create_attestation_ca(&self, dir: &Path, name: &str, owner: &Owner) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        Self::check_owner(&s, owner)?;
        Self::parent_is_dir(&s, dir)?;
        for file in [
            crate::attestation::CA_KEY_FILE,
            crate::attestation::CA_CERT_FILE,
        ] {
            if s.fs.contains_key(&dir.join(file)) {
                return Err(io::Error::other(format!(
                    "{}: the CA already exists",
                    dir.display()
                )));
            }
        }
        let scratch = tempfile::tempdir()?;
        let made = scratch.path().join("ca");
        banlieue_attestation_ca::AttestationCa::create(&made, name, None)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let node = |kind: Kind, data: Vec<u8>, mode: u32| Node {
            kind,
            data,
            mode,
            owner: owner.clone(),
        };
        s.fs.insert(
            dir.to_path_buf(),
            node(Kind::Dir, vec![], ATTESTATION_DIR_MODE),
        );
        for (file, mode) in [
            (crate::attestation::CA_KEY_FILE, ATTESTATION_KEY_MODE),
            (crate::attestation::CA_CERT_FILE, ATTESTATION_CERT_MODE),
        ] {
            let data = std::fs::read(made.join(file))?;
            s.fs.insert(dir.join(file), node(Kind::File, data, mode));
        }
        Ok(())
    }

    /// As the real one: both files go (a symlink in either name is removed as
    /// an entry, its target untouched), the directory stays.
    fn remove_attestation_ca(&self, dir: &Path) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        for file in [
            crate::attestation::CA_KEY_FILE,
            crate::attestation::CA_CERT_FILE,
            crate::attestation::CA_CHAIN_FILE,
        ] {
            s.fs.remove(&dir.join(file));
        }
        Ok(())
    }

    /// As the real one: a name outside the alphabet is refused (by the CA
    /// crate itself), a request already there is never replaced, the owner
    /// and the parent directory must exist. The directory is `0700`, the key
    /// `0600`, the request `0644`, all owned by `owner`; no certificate.
    fn create_pending_attestation_ca(
        &self,
        dir: &Path,
        name: &str,
        owner: &Owner,
    ) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        Self::check_owner(&s, owner)?;
        Self::parent_is_dir(&s, dir)?;
        for file in [
            crate::attestation::CA_KEY_FILE,
            crate::attestation::CA_CSR_FILE,
        ] {
            if s.fs.contains_key(&dir.join(file)) {
                return Err(io::Error::other(format!(
                    "{}: a request is already pending",
                    dir.display()
                )));
            }
        }
        let scratch = tempfile::tempdir()?;
        let made = scratch.path().join("pending");
        banlieue_attestation_ca::PendingCa::create(&made, name, None)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let node = |kind: Kind, data: Vec<u8>, mode: u32| Node {
            kind,
            data,
            mode,
            owner: owner.clone(),
        };
        s.fs.insert(
            dir.to_path_buf(),
            node(Kind::Dir, vec![], ATTESTATION_DIR_MODE),
        );
        for (file, mode) in [
            (crate::attestation::CA_KEY_FILE, ATTESTATION_KEY_MODE),
            (crate::attestation::CA_CSR_FILE, ATTESTATION_CERT_MODE),
        ] {
            let data = std::fs::read(made.join(file))?;
            s.fs.insert(dir.join(file), node(Kind::File, data, mode));
        }
        Ok(())
    }

    /// As the real one, through the CA crate's own `import` on a scratch copy
    /// of the request: a refusal leaves the fake's files as they were, a live
    /// CA is refused without `replace`, and on success the key moves (the
    /// request's directory goes with it) and `ca.crt`, and `ca-chain.pem`
    /// when the CA has an issuer above it, are owned by `owner`.
    fn import_attestation_ca(
        &self,
        pending_dir: &Path,
        ca_dir: &Path,
        signed: &[u8],
        replace: bool,
        owner: &Owner,
    ) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        Self::check_owner(&s, owner)?;
        Self::parent_is_dir(&s, ca_dir)?;
        let live = [
            crate::attestation::CA_KEY_FILE,
            crate::attestation::CA_CERT_FILE,
        ]
        .iter()
        .any(|f| s.fs.contains_key(&ca_dir.join(f)));
        if live && !replace {
            return Err(io::Error::other(format!(
                "{}: the CA already exists",
                ca_dir.display()
            )));
        }
        let (scratch, pending_copy) = scratch_pending(&s, pending_dir).map_err(io::Error::other)?;
        let pending = banlieue_attestation_ca::PendingCa::load(&pending_copy)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let made = scratch.path().join("ca");
        pending
            .import(
                &made,
                &String::from_utf8_lossy(signed),
                std::time::SystemTime::now(),
                false,
                None,
            )
            .map_err(|e| io::Error::other(e.to_string()))?;
        if live {
            for file in [
                crate::attestation::CA_KEY_FILE,
                crate::attestation::CA_CERT_FILE,
                crate::attestation::CA_CHAIN_FILE,
            ] {
                s.fs.remove(&ca_dir.join(file));
            }
        }
        let node = |kind: Kind, data: Vec<u8>, mode: u32| Node {
            kind,
            data,
            mode,
            owner: owner.clone(),
        };
        s.fs.insert(
            ca_dir.to_path_buf(),
            node(Kind::Dir, vec![], ATTESTATION_DIR_MODE),
        );
        for (file, mode) in [
            (crate::attestation::CA_KEY_FILE, ATTESTATION_KEY_MODE),
            (crate::attestation::CA_CERT_FILE, ATTESTATION_CERT_MODE),
            (crate::attestation::CA_CHAIN_FILE, ATTESTATION_CERT_MODE),
        ] {
            if let Ok(data) = std::fs::read(made.join(file)) {
                s.fs.insert(ca_dir.join(file), node(Kind::File, data, mode));
            }
        }
        for file in [
            crate::attestation::CA_KEY_FILE,
            crate::attestation::CA_CSR_FILE,
        ] {
            s.fs.remove(&pending_dir.join(file));
        }
        s.fs.remove(pending_dir);
        Ok(())
    }

    fn run(&self, cmd: &Cmd) -> io::Result<String> {
        self.ran.lock().unwrap().push(cmd.clone());
        self.simulate(cmd)
    }
}
