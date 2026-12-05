// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The two things `grow` does to the machine, behind traits so every
//! decision above them is unit tested against fakes: block-device I/O (with
//! the kernel's partition-resize ioctl) and running a program directly,
//! never through a shell.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Where `grow`'s two programs are looked for, in order. Absolute paths
/// only: the helper never resolves a program through `PATH`.
pub const PROGRAM_DIRS: [&str; 4] = ["/usr/sbin", "/sbin", "/usr/bin", "/bin"];

/// A block device opened by the helper.
pub trait BlockDevice {
    /// Its size in bytes.
    ///
    /// # Errors
    /// The I/O error.
    fn size_bytes(&mut self) -> io::Result<u64>;

    /// Fill `buf` from `offset`.
    ///
    /// # Errors
    /// The I/O error, including a short read.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;

    /// Write all of `buf` at `offset`.
    ///
    /// # Errors
    /// The I/O error.
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()>;

    /// Flush what was written to the device.
    ///
    /// # Errors
    /// The I/O error.
    fn sync(&mut self) -> io::Result<()>;

    /// Tell the kernel partition `number` of this disk now spans `length`
    /// bytes from `start` (`BLKPG_RESIZE_PARTITION`), so a mounted
    /// partition grows without re-reading the whole table.
    ///
    /// # Errors
    /// The ioctl's error.
    fn resize_partition(&mut self, number: u32, start: u64, length: u64) -> io::Result<()>;
}

/// The machine, as `grow` uses it.
pub trait System {
    /// Open the block device at `path`, for writing when `write`.
    ///
    /// # Errors
    /// The open's error.
    fn open(&mut self, path: &Path, write: bool) -> io::Result<Box<dyn BlockDevice>>;

    /// Run the program `name` (looked up in [`PROGRAM_DIRS`]) with `args`,
    /// directly; `Ok(true)` when it exits 0.
    ///
    /// # Errors
    /// The program is not found or cannot be started.
    fn run(&mut self, name: &str, args: &[&str]) -> io::Result<bool>;
}

/// The first `dirs/name` that is a file.
#[must_use]
pub fn find_program(name: &str, dirs: &[&Path]) -> Option<PathBuf> {
    if name.contains('/') {
        return None;
    }
    dirs.iter().map(|d| d.join(name)).find(|p| p.is_file())
}

/// A real block device.
pub struct DeviceFile {
    file: File,
}

impl BlockDevice for DeviceFile {
    fn size_bytes(&mut self) -> io::Result<u64> {
        self.file.seek(SeekFrom::End(0))
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.file.write_all_at(buf, offset)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }

    fn resize_partition(&mut self, number: u32, start: u64, length: u64) -> io::Result<()> {
        blkpg::resize_partition(&self.file, number, start, length)
    }
}

#[cfg(target_os = "linux")]
mod blkpg {
    //! `ioctl(BLKPG, BLKPG_RESIZE_PARTITION)`, as `<linux/blkpg.h>` defines
    //! it. `libc` does not export these, so they are declared here.

    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;

    /// `_IO(0x12, 105)`.
    const BLKPG: u32 = 0x1269;
    /// `BLKPG_RESIZE_PARTITION`.
    const BLKPG_RESIZE_PARTITION: libc::c_int = 3;
    /// `BLKPG_DEVNAMELTH` and `BLKPG_VOLNAMELTH`.
    const BLKPG_NAME_LEN: usize = 64;

    #[repr(C)]
    struct BlkpgPartition {
        start: libc::c_longlong,
        length: libc::c_longlong,
        pno: libc::c_int,
        devname: [libc::c_char; BLKPG_NAME_LEN],
        volname: [libc::c_char; BLKPG_NAME_LEN],
    }

    #[repr(C)]
    struct BlkpgIoctlArg {
        op: libc::c_int,
        flags: libc::c_int,
        datalen: libc::c_int,
        data: *mut libc::c_void,
    }

    fn too_large() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, "partition out of range")
    }

    pub fn resize_partition(disk: &File, number: u32, start: u64, length: u64) -> io::Result<()> {
        let mut part = BlkpgPartition {
            start: i64::try_from(start).map_err(|_| too_large())?,
            length: i64::try_from(length).map_err(|_| too_large())?,
            pno: libc::c_int::try_from(number).map_err(|_| too_large())?,
            devname: [0; BLKPG_NAME_LEN],
            volname: [0; BLKPG_NAME_LEN],
        };
        let mut arg = BlkpgIoctlArg {
            op: BLKPG_RESIZE_PARTITION,
            flags: 0,
            datalen: libc::c_int::try_from(std::mem::size_of::<BlkpgPartition>())
                .map_err(|_| too_large())?,
            data: std::ptr::addr_of_mut!(part).cast(),
        };
        // SAFETY: `arg` and the `part` it points to are valid, initialised
        // `repr(C)` structs matching <linux/blkpg.h> and outlive the call;
        // the fd is open for the duration.
        let rc = unsafe { libc::ioctl(disk.as_raw_fd(), BLKPG as _, std::ptr::addr_of_mut!(arg)) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
mod blkpg {
    use std::fs::File;
    use std::io;

    pub fn resize_partition(_: &File, _: u32, _: u64, _: u64) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// The real machine.
pub struct RealSystem;

impl System for RealSystem {
    fn open(&mut self, path: &Path, write: bool) -> io::Result<Box<dyn BlockDevice>> {
        let file = OpenOptions::new().read(true).write(write).open(path)?;
        Ok(Box::new(DeviceFile { file }))
    }

    fn run(&mut self, name: &str, args: &[&str]) -> io::Result<bool> {
        let dirs: Vec<&Path> = PROGRAM_DIRS.iter().map(Path::new).collect();
        let program = find_program(name, &dirs)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{name} not found")))?;
        let status = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .env_clear()
            .status()?;
        Ok(status.success())
    }
}

#[cfg(test)]
#[path = "system_tests.rs"]
mod system_tests;
