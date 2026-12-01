// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `vfio-grant` and `vfio-release`: root hands a guest uid one IOMMU group,
//! and takes it back (ADR-0136 Decision 5).
//!
//! They run as `banlieue-vfio@<uid>.service`, a hardened root oneshot the
//! provider starts and stops. Nothing the provider controls reaches root's
//! environment: the unit has no `EnvironmentFile=`, these verbs take only
//! `--uid` and define no `env =` argument, and the host config is read
//! from its fixed path and refused unless root owns it and no one else can
//! write it.
//!
//! The grant reads the provider's request as **data**: from a directory and
//! file opened without following links, refused unless the file is a
//! regular file with one link owned by the directory's owner (the
//! provider's user, never root or a guest), at most
//! [`vfio::MAX_REQUEST_BYTES`] long and exactly one `address=` line. The
//! decision is [`vfio::decide_grant`]'s, against root's own config and the
//! host as it is now. A node's owner changes only through a handle opened
//! without following links and re-checked as a VFIO character device.
//!
//! Release reads nothing the provider wrote: [`vfio::held_nodes`] over
//! root's config.

use crate::error::Error;
use crate::paths;
use banlieue_provider_cloud_hypervisor::host_config::{GuestsSection, HostConfig};
use banlieue_provider_cloud_hypervisor::plan::UNITS_ENV_DIR;
use banlieue_provider_cloud_hypervisor::vfio::{self, Grant, VfioView};
use std::path::Path;

/// The largest host config the grant reads.
pub const MAX_CONFIG_BYTES: usize = 1 << 20;
/// Write bits for group and other.
const GROUP_OTHER_WRITE: u32 = 0o022;
/// A group node's mode while a guest holds it, and after release.
pub const NODE_MODE: u32 = 0o600;
/// Root.
const ROOT: u32 = 0;
/// The permission bits of a mode.
const PERMISSION_BITS: u32 = 0o7777;

/// `banlieue host cloud-hypervisor vfio-grant` and `vfio-release`. No
/// `env =`: nothing in root's environment chooses what is checked.
#[derive(Debug, clap::Args)]
pub struct GrantArgs {
    /// The guest uid (the unit's instance).
    #[arg(long)]
    pub uid: u32,
}

/// What the grant reads and the one thing it changes. The real host is
/// [`RealGrantIo`]; tests use a fake.
pub trait GrantIo {
    /// The host's sysfs, `/proc` and `/dev/vfio`, read-only.
    fn view(&self) -> &dyn VfioView;
    /// The host config's text.
    ///
    /// # Errors
    /// Unless `path` is a regular file (not a link) owned by root that no
    /// one else can write, at most [`MAX_CONFIG_BYTES`].
    fn config_text(&self, path: &Path) -> Result<String, String>;
    /// A request's text.
    ///
    /// # Errors
    /// Unless `dir` is a directory (not a link) owned by neither root nor a
    /// guest, and `name` in it a regular file (not a link) with one link,
    /// owned by `dir`'s owner, at most [`vfio::MAX_REQUEST_BYTES`].
    fn request_text(
        &self,
        dir: &Path,
        name: &str,
        guests: &GuestsSection,
    ) -> Result<String, String>;
    /// Make `node` `owner:owner` [`NODE_MODE`].
    ///
    /// # Errors
    /// Unless `node` is, without following a link, a character device of
    /// major `major` currently owned by `current`.
    fn set_owner(&self, node: &Path, owner: u32, current: u32, major: u32) -> Result<(), String>;
}

fn vfio_error(why: impl Into<String>) -> Error {
    Error::Vfio(why.into())
}

/// Root's host config, as the grant trusts it.
fn load_config(io: &dyn GrantIo) -> Result<HostConfig, Error> {
    let text = io
        .config_text(Path::new(paths::HOST_CONFIG))
        .map_err(|e| vfio_error(format!("{}: {e}", paths::HOST_CONFIG)))?;
    HostConfig::parse(&text).map_err(|e| vfio_error(format!("{}: {e}", paths::HOST_CONFIG)))
}

/// Grant guest `uid` the group of the device its request names.
///
/// # Errors
/// [`Error::Vfio`] naming why nothing was changed.
pub fn grant(io: &dyn GrantIo, uid: u32) -> Result<String, Error> {
    let config = load_config(io)?;
    if !config.guests.contains(uid) {
        return Err(vfio_error(format!("{uid} is not a guest uid on this host")));
    }
    let dir = config.paths.state_root.join(UNITS_ENV_DIR);
    let name = vfio::request_file_name(uid);
    let text = io
        .request_text(&dir, &name, &config.guests)
        .map_err(|e| vfio_error(format!("{}: {e}", dir.join(&name).display())))?;
    let address = vfio::parse_request(&text)
        .map_err(|e| vfio_error(format!("{}: {e}", dir.join(&name).display())))?;
    let decision = vfio::decide_grant(
        io.view(),
        &config.device_classes,
        &config.guests,
        uid,
        &address,
    )
    .map_err(vfio_error)?;
    match decision {
        Grant::AlreadyHeld { node, group } => Ok(format!(
            "{address}: IOMMU group {group} ({}) already held by guest uid {uid}",
            node.display()
        )),
        Grant::Change { node, group } => {
            let major = vfio::vfio_major(io.view())
                .ok_or_else(|| vfio_error("no vfio major in /proc/devices"))?;
            io.set_owner(&node, uid, ROOT, major)
                .map_err(|e| vfio_error(format!("{}: {e}", node.display())))?;
            Ok(format!(
                "{address}: IOMMU group {group} ({}) granted to guest uid {uid}",
                node.display()
            ))
        }
    }
}

/// Return every declared group node `uid` owns to root.
///
/// # Errors
/// [`Error::Vfio`] for the first node that could not be returned.
pub fn release(io: &dyn GrantIo, uid: u32) -> Result<String, Error> {
    let config = load_config(io)?;
    if !config.guests.contains(uid) {
        return Err(vfio_error(format!("{uid} is not a guest uid on this host")));
    }
    let nodes = vfio::held_nodes(io.view(), &config.device_classes, uid);
    if nodes.is_empty() {
        return Ok(format!("guest uid {uid} holds no declared group"));
    }
    let major =
        vfio::vfio_major(io.view()).ok_or_else(|| vfio_error("no vfio major in /proc/devices"))?;
    for node in &nodes {
        io.set_owner(node, ROOT, uid, major)
            .map_err(|e| vfio_error(format!("{}: {e}", node.display())))?;
    }
    let names: Vec<String> = nodes.iter().map(|n| n.display().to_string()).collect();
    Ok(format!(
        "released {} from guest uid {uid}",
        names.join(", ")
    ))
}

/// The host itself.
#[derive(Debug, Default)]
pub struct RealGrantIo {
    /// Who must own the host config: root, except in tests.
    pub config_owner: u32,
}

impl RealGrantIo {
    /// The grant as it runs on a host: the config must be root's.
    #[must_use]
    pub fn new() -> Self {
        Self { config_owner: ROOT }
    }
}

/// Open flags for reading a file the grant must not be tricked into
/// following elsewhere.
fn read_flags() -> rustix::fs::OFlags {
    use rustix::fs::OFlags;
    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NOCTTY | OFlags::CLOEXEC | OFlags::NONBLOCK
}

/// Read at most `limit` bytes from `fd`; more is refused.
fn read_bounded(fd: rustix::fd::OwnedFd, limit: usize) -> Result<String, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    let max = u64::try_from(limit).map_err(|e| e.to_string())? + 1;
    std::fs::File::from(fd)
        .take(max)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > limit {
        return Err(format!("longer than {limit} bytes"));
    }
    String::from_utf8(bytes).map_err(|_| "not UTF-8".to_string())
}

impl GrantIo for RealGrantIo {
    fn view(&self) -> &dyn VfioView {
        &vfio::RealView
    }

    fn config_text(&self, path: &Path) -> Result<String, String> {
        use rustix::fs::{FileType, Mode, fstat, open};
        let fd = open(path, read_flags(), Mode::empty()).map_err(|e| e.to_string())?;
        let st = fstat(&fd).map_err(|e| e.to_string())?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err("not a regular file".into());
        }
        if st.st_uid != self.config_owner {
            return Err(format!("owned by uid {}, not root", st.st_uid));
        }
        if st.st_mode & GROUP_OTHER_WRITE != 0 {
            return Err(format!(
                "mode {:04o}: writable by someone other than its owner",
                st.st_mode & PERMISSION_BITS
            ));
        }
        read_bounded(fd, MAX_CONFIG_BYTES)
    }

    fn request_text(
        &self,
        dir: &Path,
        name: &str,
        guests: &GuestsSection,
    ) -> Result<String, String> {
        use rustix::fs::{FileType, Mode, OFlags, fstat, open, openat};
        let dfd = open(
            dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| format!("its directory: {e}"))?;
        let dst = fstat(&dfd).map_err(|e| e.to_string())?;
        let provider = dst.st_uid;
        if provider == ROOT || guests.contains(provider) {
            return Err(format!(
                "its directory is owned by uid {provider}, not the provider's user"
            ));
        }
        let fd = openat(&dfd, name, read_flags(), Mode::empty()).map_err(|e| e.to_string())?;
        let st = fstat(&fd).map_err(|e| e.to_string())?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err("not a regular file".into());
        }
        if st.st_nlink != 1 {
            return Err(format!("{} links, not one", st.st_nlink));
        }
        if st.st_uid != provider {
            return Err(format!(
                "owned by uid {}, not the provider's user ({provider})",
                st.st_uid
            ));
        }
        read_bounded(fd, vfio::MAX_REQUEST_BYTES)
    }

    fn set_owner(&self, node: &Path, owner: u32, current: u32, major: u32) -> Result<(), String> {
        use rustix::fd::AsRawFd;
        use rustix::fs::{AtFlags, CWD, FileType, Gid, Mode, OFlags, Uid, chmodat, chownat, fstat};
        let fd = rustix::fs::open(
            node,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| e.to_string())?;
        let st = fstat(&fd).map_err(|e| e.to_string())?;
        if FileType::from_raw_mode(st.st_mode) != FileType::CharacterDevice
            || rustix::fs::major(st.st_rdev) != major
        {
            return Err("not a vfio character device".into());
        }
        if st.st_uid != current {
            return Err(format!(
                "owned by uid {}, expected {current}: changed underneath, left alone",
                st.st_uid
            ));
        }
        // The node itself, through the handle: never a path that could be
        // swapped between the check above and the change.
        let by_handle = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let mode = Mode::from_raw_mode(NODE_MODE);
        // Mode first while the owner is still `current`, then the owner.
        chmodat(CWD, &by_handle, mode, AtFlags::empty()).map_err(|e| e.to_string())?;
        chownat(
            &fd,
            "",
            Some(Uid::from_raw(owner)),
            Some(Gid::from_raw(owner)),
            AtFlags::EMPTY_PATH,
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "vfio_grant_tests.rs"]
mod vfio_grant_tests;
