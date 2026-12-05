// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Fixtures shared by the unit tests: a guest's `/sys`, `/run/cos`, `/proc`
//! and `/oem` in a temporary directory, and a log sink the test reads back.
//! The disk fixtures (GPT images, a fake `/dev` and sysfs, a recording
//! system) are `banlieue_guest_disk::test_support`.

use std::cell::RefCell;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::rc::Rc;

use crate::ec2::{EC2_DMI_VENDOR, Host};
use crate::kmsg::Logger;

/// The boot ID every fake guest boots with.
pub const BOOT_ID: &str = "5c4b2d1e-0000-4000-8000-000000000001";

/// The instance ID a fake IMDS serves.
pub const INSTANCE_ID: &str = "i-0123456789abcdef0";

/// A guest's files under a temporary directory.
pub struct FakeHost {
    /// Keeps the directory alive.
    _root: tempfile::TempDir,
    /// The paths the helper reads.
    pub host: Host,
    /// The fake `/oem`.
    pub oem_dir: PathBuf,
}

impl FakeHost {
    /// A guest on EC2 or not, with one Kairos mode marker (or none).
    pub fn new(on_ec2: bool, mode_marker: Option<&str>) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dmi = root.path().join("dmi");
        let mode_dir = root.path().join("run-cos");
        let oem_dir = root.path().join("oem");
        for d in [&dmi, &mode_dir, &oem_dir] {
            fs::create_dir_all(d).expect("dir");
        }
        let vendor = if on_ec2 { EC2_DMI_VENDOR } else { "QEMU" };
        fs::write(dmi.join("sys_vendor"), format!("{vendor}\n")).expect("sys_vendor");
        fs::write(dmi.join("board_vendor"), format!("{vendor}\n")).expect("board_vendor");
        if let Some(marker) = mode_marker {
            fs::write(mode_dir.join(marker), "").expect("marker");
        }
        let boot_id = root.path().join("boot_id");
        fs::write(&boot_id, format!("{BOOT_ID}\n")).expect("boot_id");
        let host = Host {
            sys_vendor: dmi.join("sys_vendor"),
            board_vendor: dmi.join("board_vendor"),
            board_asset_tag: dmi.join("board_asset_tag"),
            mode_dir,
            boot_id,
        };
        Self {
            _root: root,
            host,
            oem_dir,
        }
    }

    /// An installed (active) boot on EC2.
    pub fn active() -> Self {
        Self::new(true, Some(crate::ec2::ACTIVE_MODE_FILE))
    }

    /// Start a new boot: a different boot ID.
    pub fn reboot(&self, boot_id: &str) {
        fs::write(&self.host.boot_id, format!("{boot_id}\n")).expect("boot_id");
    }
}

/// A writer the test can read back.
#[derive(Clone, Default)]
pub struct Shared(pub Rc<RefCell<Vec<u8>>>);

impl Shared {
    /// Everything written so far, as text.
    pub fn text(&self) -> String {
        String::from_utf8(self.0.borrow().clone()).expect("utf8")
    }
}

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A logger the test reads back through the returned sink.
pub fn captured() -> (Logger, Shared) {
    let sink = Shared::default();
    (Logger::to(Box::new(sink.clone())), sink)
}

/// A logger that drops everything.
pub fn quiet() -> Logger {
    Logger::to(Box::new(io::sink()))
}
