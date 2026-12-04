// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `install --dry-run`: look at the real host, change nothing, and print
//! each change `install` would make. The stages skip what is already in
//! place, so what is printed is the difference.

use crate::ops::{CgroupMode, Cmd, Host, Owner, Probe, Stat};
use banlieue_provider_cloud_hypervisor::vfio::NodeInfo;
use std::io;
use std::path::{Path, PathBuf};

/// A host that reports its changes instead of making them.
pub struct DryRun<'a> {
    inner: &'a dyn Probe,
}

impl<'a> DryRun<'a> {
    /// Wrap the host to look at.
    #[must_use]
    pub fn new(inner: &'a dyn Probe) -> Self {
        Self { inner }
    }
}

fn say(what: String) {
    println!("would {what}");
}

impl Probe for DryRun<'_> {
    fn stat(&self, path: &Path) -> Option<Stat> {
        self.inner.stat(path)
    }
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.inner.read(path)
    }
    fn list(&self, path: &Path) -> Vec<String> {
        self.inner.list(path)
    }
    fn which(&self, command: &str) -> Option<PathBuf> {
        self.inner.which(command)
    }
    fn getent(&self, db: &str, key: &str) -> Option<String> {
        self.inner.getent(db, key)
    }
    fn getent_all(&self, db: &str) -> Vec<String> {
        self.inner.getent_all(db)
    }
    fn free_bytes(&self, path: &Path) -> Option<u64> {
        self.inner.free_bytes(path)
    }
    fn virtualization(&self) -> Option<String> {
        self.inner.virtualization()
    }
    fn arch(&self) -> String {
        self.inner.arch()
    }
    fn hostname(&self) -> String {
        self.inner.hostname()
    }
    fn systemd_running(&self) -> bool {
        self.inner.systemd_running()
    }
    fn query(&self, cmd: &Cmd) -> Option<String> {
        self.inner.query(cmd)
    }
    fn is_root(&self) -> bool {
        self.inner.is_root()
    }
    fn cgroup_mode(&self) -> CgroupMode {
        self.inner.cgroup_mode()
    }
    fn systemd_version(&self) -> Option<u32> {
        self.inner.systemd_version()
    }
    fn attestation_ca(&self, dir: &Path) -> Result<crate::attestation::CaInfo, String> {
        self.inner.attestation_ca(dir)
    }
    fn pending_attestation_ca(&self, dir: &Path) -> Result<String, String> {
        self.inner.pending_attestation_ca(dir)
    }
    fn vfio_node(&self, path: &Path) -> Option<NodeInfo> {
        self.inner.vfio_node(path)
    }
}

impl Host for DryRun<'_> {
    fn mkdir(&self, path: &Path, mode: u32, owner: &Owner) -> io::Result<()> {
        say(format!(
            "create {} ({mode:04o} {}:{})",
            path.display(),
            owner.user,
            owner.group
        ));
        Ok(())
    }
    fn write(&self, path: &Path, data: &[u8], mode: u32, owner: &Owner) -> io::Result<()> {
        say(format!(
            "write {} ({} bytes, {mode:04o} {}:{})",
            path.display(),
            data.len(),
            owner.user,
            owner.group
        ));
        Ok(())
    }
    fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        say(format!("link {} -> {}", link.display(), target.display()));
        Ok(())
    }
    fn set_mode(&self, path: &Path, mode: u32) -> io::Result<()> {
        say(format!("chmod {mode:04o} {}", path.display()));
        Ok(())
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        say(format!("remove {}", path.display()));
        Ok(())
    }
    fn create_attestation_ca(&self, dir: &Path, name: &str, owner: &Owner) -> io::Result<()> {
        say(format!(
            "create the attestation CA {name} in {} (owned by {}:{}; the key is never printed)",
            dir.display(),
            owner.user,
            owner.group
        ));
        Ok(())
    }
    fn create_pending_attestation_ca(
        &self,
        dir: &Path,
        name: &str,
        owner: &Owner,
    ) -> io::Result<()> {
        say(format!(
            "create a pending attestation CA request for {name} in {} (owned by {}:{}; the key is never printed)",
            dir.display(),
            owner.user,
            owner.group
        ));
        Ok(())
    }
    fn import_attestation_ca(
        &self,
        pending_dir: &Path,
        ca_dir: &Path,
        _signed: &[u8],
        replace: bool,
        _owner: &Owner,
    ) -> io::Result<()> {
        say(format!(
            "import the signed attestation CA certificate for the request in {} into {}{}",
            pending_dir.display(),
            ca_dir.display(),
            if replace {
                " (replacing the live CA)"
            } else {
                ""
            }
        ));
        Ok(())
    }
    fn remove_attestation_ca(&self, dir: &Path) -> io::Result<()> {
        say(format!(
            "remove the attestation CA key and certificate in {}",
            dir.display()
        ));
        Ok(())
    }
    fn run(&self, cmd: &Cmd) -> io::Result<String> {
        say(format!("run {}", cmd.display()));
        Ok(String::new())
    }
}
