// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The `nitro_enclaves` driver's ABI (`include/uapi/linux/nitro_enclaves.h`)
//! and the vsock heartbeat, behind the [`Driver`] trait (ADR-0187
//! Decision 5).
//!
//! Starting an EIF is five ioctls on `/dev/nitro_enclaves` plus hugepage
//! memory, a raw byte copy of the EIF and one vsock accept; the parent never
//! parses the EIF. [`crate::launch`] drives the steps through [`Driver`], so
//! every decision is unit tested against a fake that refuses what the driver
//! refuses; [`NitroDevice`] is the real one and holds the crate's only
//! `unsafe` blocks for the enclave (each with a `SAFETY` comment).
//!
//! **Production mode only.** The start flags constant is
//! [`NE_ENCLAVE_PRODUCTION_MODE`] (0); the driver's debug flag is not
//! defined anywhere in this crate, so no code path can ask for it.

use std::io;
use std::time::Duration;

/// The driver's misc device.
pub const NE_DEVICE_PATH: &str = "/dev/nitro_enclaves";

/// The ioctl type of every Nitro Enclaves ioctl.
pub const NE_MAGIC: u64 = 0xAE;

const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;
const IOC_DIRSHIFT: u64 = 30;
const IOC_SIZESHIFT: u64 = 16;
const IOC_TYPESHIFT: u64 = 8;

/// The kernel's generic `_IOC` encoding, the same on x86_64 and arm64.
const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << IOC_DIRSHIFT) | ((size as u64) << IOC_SIZESHIFT) | (NE_MAGIC << IOC_TYPESHIFT) | nr
}

/// `struct ne_image_load_info`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct NeImageLoadInfo {
    /// In: [`NE_EIF_IMAGE`].
    pub flags: u64,
    /// Out: where the image starts in enclave memory.
    pub memory_offset: u64,
}

/// `struct ne_user_memory_region`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct NeUserMemoryRegion {
    /// [`NE_DEFAULT_MEMORY_REGION`].
    pub flags: u64,
    /// Bytes, a multiple of 2 MiB.
    pub memory_size: u64,
    /// The region's address in this process.
    pub userspace_addr: u64,
}

/// `struct ne_enclave_start_info`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct NeEnclaveStartInfo {
    /// In: [`NE_ENCLAVE_PRODUCTION_MODE`], always.
    pub flags: u64,
    /// In: the CID to use; out: the CID used.
    pub enclave_cid: u64,
}

const NR_CREATE_VM: u64 = 0x20;
const NR_ADD_VCPU: u64 = 0x21;
const NR_GET_IMAGE_LOAD_INFO: u64 = 0x22;
const NR_SET_USER_MEMORY_REGION: u64 = 0x23;
const NR_START_ENCLAVE: u64 = 0x24;

/// `_IOR(0xAE, 0x20, __u64)`: a new enclave slot, returned as an fd.
pub const NE_CREATE_VM: u64 = ioc(IOC_READ, NR_CREATE_VM, size_of::<u64>());
/// `_IOWR(0xAE, 0x21, __u32)`: add a vCPU (0: the driver picks from the pool).
pub const NE_ADD_VCPU: u64 = ioc(IOC_READ | IOC_WRITE, NR_ADD_VCPU, size_of::<u32>());
/// `_IOWR(0xAE, 0x22, struct ne_image_load_info)`.
pub const NE_GET_IMAGE_LOAD_INFO: u64 = ioc(
    IOC_READ | IOC_WRITE,
    NR_GET_IMAGE_LOAD_INFO,
    size_of::<NeImageLoadInfo>(),
);
/// `_IOW(0xAE, 0x23, struct ne_user_memory_region)`.
pub const NE_SET_USER_MEMORY_REGION: u64 = ioc(
    IOC_WRITE,
    NR_SET_USER_MEMORY_REGION,
    size_of::<NeUserMemoryRegion>(),
);
/// `_IOWR(0xAE, 0x24, struct ne_enclave_start_info)`.
pub const NE_START_ENCLAVE: u64 = ioc(
    IOC_READ | IOC_WRITE,
    NR_START_ENCLAVE,
    size_of::<NeEnclaveStartInfo>(),
);

/// `NE_EIF_IMAGE`: the image is an EIF.
pub const NE_EIF_IMAGE: u64 = 0x01;
/// `NE_DEFAULT_MEMORY_REGION`.
pub const NE_DEFAULT_MEMORY_REGION: u64 = 0x00;
/// `NE_ENCLAVE_PRODUCTION_MODE`: the only start flags this helper sends.
pub const NE_ENCLAVE_PRODUCTION_MODE: u64 = 0x00;

/// The parent's vsock CID (`VMADDR_CID_PARENT` in nitro-cli).
pub const VMADDR_CID_PARENT: u32 = 3;
/// The port the enclave's init connects to once booted.
pub const HEARTBEAT_PORT: u32 = 9000;
/// The byte it sends, and the parent echoes.
pub const HEARTBEAT_BYTE: u8 = 0xB7;

/// The first driver-specific errno (`NE_ERR_VCPU_ALREADY_USED`).
pub const NE_ERR_BASE: i32 = 256;

/// The driver's own errnos, from `NE_ERR_BASE` up, in header order.
const NE_ERR_NAMES: [&str; 20] = [
    "NE_ERR_VCPU_ALREADY_USED",
    "NE_ERR_VCPU_NOT_IN_CPU_POOL",
    "NE_ERR_VCPU_INVALID_CPU_CORE",
    "NE_ERR_INVALID_MEM_REGION_SIZE",
    "NE_ERR_INVALID_MEM_REGION_ADDR",
    "NE_ERR_UNALIGNED_MEM_REGION_ADDR",
    "NE_ERR_MEM_REGION_ALREADY_USED",
    "NE_ERR_MEM_NOT_HUGE_PAGE",
    "NE_ERR_MEM_DIFFERENT_NUMA_NODE",
    "NE_ERR_MEM_MAX_REGIONS",
    "NE_ERR_NO_MEM_REGIONS_ADDED",
    "NE_ERR_NO_VCPUS_ADDED",
    "NE_ERR_ENCLAVE_MEM_MIN_SIZE",
    "NE_ERR_FULL_CORES_NOT_USED",
    "NE_ERR_NOT_IN_INIT_STATE",
    "NE_ERR_INVALID_VCPU",
    "NE_ERR_NO_CPUS_AVAIL_IN_POOL",
    "NE_ERR_INVALID_PAGE_SIZE",
    "NE_ERR_INVALID_FLAG_VALUE",
    "NE_ERR_INVALID_ENCLAVE_CID",
];

/// The `NE_ERR_*` name of a driver errno, when it is one.
#[must_use]
pub fn ne_error_name(errno: i32) -> Option<&'static str> {
    let index = usize::try_from(errno.checked_sub(NE_ERR_BASE)?).ok()?;
    NE_ERR_NAMES.get(index).copied()
}

/// How the enclave's descriptor reported its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// `POLLHUP`: the enclave exited (the device's out-of-band event).
    Exited,
    /// `POLLERR` or `POLLNVAL`: the descriptor failed or closed.
    Failed,
}

/// The driver and the vsock, one enclave's worth. Every step must come from
/// the process that created the slot (the driver checks `mm`), and the
/// enclave lives exactly as long as the implementation holds its fd.
pub trait Driver {
    /// `NE_CREATE_VM`: a new enclave slot; returns its slot UID.
    ///
    /// # Errors
    /// The driver's errno.
    fn create_vm(&mut self) -> io::Result<u64>;
    /// Map one hugetlb region of exactly one `page_bytes` page.
    ///
    /// # Errors
    /// No page of that size is free (`ENOMEM`), or the size is not offered.
    fn map_region(&mut self, page_bytes: u64) -> io::Result<()>;
    /// `NE_GET_IMAGE_LOAD_INFO` with [`NE_EIF_IMAGE`]: where the EIF starts
    /// in the concatenated regions.
    ///
    /// # Errors
    /// The driver's errno.
    fn image_load_offset(&mut self) -> io::Result<u64>;
    /// Copy `data` into mapped region `region` at `offset`.
    ///
    /// # Errors
    /// The copy would leave the region.
    fn write_region(&mut self, region: usize, offset: u64, data: &[u8]) -> io::Result<()>;
    /// `NE_SET_USER_MEMORY_REGION` for mapped region `region`.
    ///
    /// # Errors
    /// The driver's errno (not a hugepage, wrong node, too many regions).
    fn set_memory_region(&mut self, region: usize) -> io::Result<()>;
    /// `NE_ADD_VCPU` with 0: the driver picks a CPU from the pool.
    ///
    /// # Errors
    /// The driver's errno.
    fn add_vcpu(&mut self) -> io::Result<u32>;
    /// Listen on vsock ([`VMADDR_CID_PARENT`], `port`): before the start,
    /// so the heartbeat is never missed.
    ///
    /// # Errors
    /// The socket's errno.
    fn listen(&mut self, port: u32) -> io::Result<()>;
    /// `NE_START_ENCLAVE`; returns the CID used.
    ///
    /// # Errors
    /// The driver's errno.
    fn start(&mut self, flags: u64, cid: u64) -> io::Result<u64>;
    /// Accept one connection on the listener and read one byte, within
    /// `timeout`.
    ///
    /// # Errors
    /// `TimedOut`, or the socket's errno.
    fn accept_byte(&mut self, timeout: Duration) -> io::Result<u8>;
    /// Write `byte` back on the accepted connection, then close it and the
    /// listener.
    ///
    /// # Errors
    /// The socket's errno.
    fn echo(&mut self, byte: u8) -> io::Result<()>;
    /// Wait until the enclave's descriptor reports its end, or for `limit`
    /// (`None` is forever). `Ok(None)`: it still runs after `limit`.
    ///
    /// # Errors
    /// `poll` failed.
    fn wait_exit(&mut self, limit: Option<Duration>) -> io::Result<Option<Exit>>;
}

/// Opens the device: the real one, or a fake in tests.
pub trait Opener {
    /// A driver for one enclave.
    ///
    /// # Errors
    /// The device could not be opened (`NotFound` when it is absent).
    fn open(&mut self) -> io::Result<Box<dyn Driver>>;
}

/// Opens [`NitroDevice`].
#[derive(Debug, Default)]
pub struct NitroOpener;

impl Opener for NitroOpener {
    fn open(&mut self) -> io::Result<Box<dyn Driver>> {
        Ok(Box::new(NitroDevice::open()?))
    }
}

pub use sys::NitroDevice;

#[cfg(target_os = "linux")]
mod sys {
    //! The real device. `libc` exports neither the Nitro Enclaves ioctls
    //! nor their structs; they are declared in the parent module from the
    //! uapi header.

    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::time::Duration;

    use super::{
        Driver, Exit, NE_ADD_VCPU, NE_CREATE_VM, NE_DEFAULT_MEMORY_REGION, NE_DEVICE_PATH,
        NE_EIF_IMAGE, NE_GET_IMAGE_LOAD_INFO, NE_SET_USER_MEMORY_REGION, NE_START_ENCLAVE,
        NeEnclaveStartInfo, NeImageLoadInfo, NeUserMemoryRegion, VMADDR_CID_PARENT,
    };

    /// `MAP_HUGE_SHIFT`: the page size's log2 goes in the mmap flags here.
    const MAP_HUGE_SHIFT: u32 = 26;
    /// One pending connection is all the heartbeat needs.
    const LISTEN_BACKLOG: i32 = 1;
    /// `poll` without a timeout.
    const POLL_FOREVER: i32 = -1;

    fn invalid(what: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, what.to_string())
    }

    /// One mapped hugetlb region; unmapped on drop.
    struct Region {
        addr: *mut u8,
        size: usize,
    }

    impl Drop for Region {
        fn drop(&mut self) {
            // SAFETY: `addr` and `size` are exactly what a successful
            // `mmap` returned and nothing else unmaps it; no slice into the
            // region outlives `write_region`.
            unsafe { libc::munmap(self.addr.cast(), self.size) };
        }
    }

    /// The Nitro Enclaves device, one enclave. Fields drop in order: the
    /// enclave fd first (closing it stops the enclave and frees its slot),
    /// then the vsock, then the memory regions, then the device.
    pub struct NitroDevice {
        enclave: Option<OwnedFd>,
        stream: Option<File>,
        listener: Option<OwnedFd>,
        regions: Vec<Region>,
        device: File,
    }

    fn ioctl<T>(fd: RawFd, request: u64, arg: &mut T) -> io::Result<i32> {
        // SAFETY: `arg` is a valid, initialised `repr(C)` value of the type
        // the request's encoded size names (the constants are built from
        // `size_of` of exactly these types), and it outlives the call.
        let rc = unsafe { libc::ioctl(fd, request as _, std::ptr::from_mut(arg)) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(rc)
    }

    fn poll_one(fd: RawFd, events: i16, timeout_ms: i32) -> io::Result<i16> {
        let mut p = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: one valid `pollfd` on the stack, count 1.
        match unsafe { libc::poll(&raw mut p, 1, timeout_ms) } {
            0 => Err(io::Error::from(io::ErrorKind::TimedOut)),
            n if n < 0 => Err(io::Error::last_os_error()),
            _ => Ok(p.revents),
        }
    }

    fn millis(d: Duration) -> i32 {
        i32::try_from(d.as_millis()).unwrap_or(i32::MAX)
    }

    impl NitroDevice {
        /// Open `/dev/nitro_enclaves`.
        ///
        /// # Errors
        /// The open's error (`NotFound` without the device).
        pub fn open() -> io::Result<Self> {
            let device = OpenOptions::new()
                .read(true)
                .write(true)
                .open(NE_DEVICE_PATH)?;
            Ok(Self {
                enclave: None,
                stream: None,
                listener: None,
                regions: Vec::new(),
                device,
            })
        }

        fn enclave_fd(&self) -> io::Result<RawFd> {
            self.enclave
                .as_ref()
                .map(AsRawFd::as_raw_fd)
                .ok_or_else(|| invalid("no enclave slot"))
        }
    }

    impl Driver for NitroDevice {
        fn create_vm(&mut self) -> io::Result<u64> {
            let mut slot_uid: u64 = 0;
            let fd = ioctl(self.device.as_raw_fd(), NE_CREATE_VM, &mut slot_uid)?;
            // SAFETY: on success `NE_CREATE_VM` returns a new fd that nothing
            // else owns.
            self.enclave = Some(unsafe { OwnedFd::from_raw_fd(fd) });
            Ok(slot_uid)
        }

        fn map_region(&mut self, page_bytes: u64) -> io::Result<()> {
            if !page_bytes.is_power_of_two() {
                return Err(invalid("hugepage size is not a power of two"));
            }
            let size = usize::try_from(page_bytes).map_err(|_| invalid("region too large"))?;
            let flags = libc::MAP_PRIVATE
                | libc::MAP_ANONYMOUS
                | libc::MAP_HUGETLB
                | ((page_bytes.trailing_zeros() as i32) << MAP_HUGE_SHIFT);
            // SAFETY: an anonymous private mapping at an address the kernel
            // chooses: no existing memory is touched. The result is checked
            // against MAP_FAILED before use.
            let addr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    flags,
                    -1,
                    0,
                )
            };
            if addr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            self.regions.push(Region {
                addr: addr.cast(),
                size,
            });
            Ok(())
        }

        fn image_load_offset(&mut self) -> io::Result<u64> {
            let mut info = NeImageLoadInfo {
                flags: NE_EIF_IMAGE,
                memory_offset: 0,
            };
            ioctl(self.enclave_fd()?, NE_GET_IMAGE_LOAD_INFO, &mut info)?;
            Ok(info.memory_offset)
        }

        fn write_region(&mut self, region: usize, offset: u64, data: &[u8]) -> io::Result<()> {
            let r = self
                .regions
                .get(region)
                .ok_or_else(|| invalid("no such region"))?;
            let start = usize::try_from(offset).map_err(|_| invalid("offset too large"))?;
            let end = start
                .checked_add(data.len())
                .filter(|end| *end <= r.size)
                .ok_or_else(|| invalid("copy leaves the region"))?;
            // SAFETY: `start..end` lies inside the live mapping (checked just
            // above), the mapping is private to this process and writable,
            // and `data` cannot overlap it (it is a separate buffer).
            let dst = unsafe { std::slice::from_raw_parts_mut(r.addr.add(start), end - start) };
            dst.copy_from_slice(data);
            Ok(())
        }

        fn set_memory_region(&mut self, region: usize) -> io::Result<()> {
            let r = self
                .regions
                .get(region)
                .ok_or_else(|| invalid("no such region"))?;
            let mut m = NeUserMemoryRegion {
                flags: NE_DEFAULT_MEMORY_REGION,
                memory_size: r.size as u64,
                userspace_addr: r.addr as u64,
            };
            ioctl(self.enclave_fd()?, NE_SET_USER_MEMORY_REGION, &mut m)?;
            Ok(())
        }

        fn add_vcpu(&mut self) -> io::Result<u32> {
            let mut cpu: u32 = 0;
            ioctl(self.enclave_fd()?, NE_ADD_VCPU, &mut cpu)?;
            Ok(cpu)
        }

        fn listen(&mut self, port: u32) -> io::Result<()> {
            // SAFETY: plain socket(2); the result is checked.
            let fd =
                unsafe { libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a new fd nothing else owns.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: `sockaddr_vm` is plain data for which all zeroes is a
            // valid value.
            let mut addr: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
            addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
            addr.svm_cid = VMADDR_CID_PARENT;
            addr.svm_port = port;
            let len = libc::socklen_t::try_from(size_of::<libc::sockaddr_vm>())
                .map_err(|_| invalid("sockaddr size"))?;
            // SAFETY: `addr` is a valid `sockaddr_vm` of `len` bytes that
            // outlives the call.
            let rc = unsafe { libc::bind(fd.as_raw_fd(), (&raw const addr).cast(), len) };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: listen(2) on a bound socket we own.
            if unsafe { libc::listen(fd.as_raw_fd(), LISTEN_BACKLOG) } < 0 {
                return Err(io::Error::last_os_error());
            }
            self.listener = Some(fd);
            Ok(())
        }

        fn start(&mut self, flags: u64, cid: u64) -> io::Result<u64> {
            let mut info = NeEnclaveStartInfo {
                flags,
                enclave_cid: cid,
            };
            ioctl(self.enclave_fd()?, NE_START_ENCLAVE, &mut info)?;
            Ok(info.enclave_cid)
        }

        fn accept_byte(&mut self, timeout: Duration) -> io::Result<u8> {
            let listener = self
                .listener
                .as_ref()
                .map(AsRawFd::as_raw_fd)
                .ok_or_else(|| invalid("not listening"))?;
            let deadline = std::time::Instant::now() + timeout;
            poll_one(listener, libc::POLLIN, millis(timeout))?;
            // SAFETY: accept4(2) on our listener without a peer address.
            let c = unsafe {
                libc::accept4(
                    listener,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    libc::SOCK_CLOEXEC,
                )
            };
            if c < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a new fd nothing else owns.
            let mut stream = unsafe { File::from_raw_fd(c) };
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            poll_one(stream.as_raw_fd(), libc::POLLIN, millis(left))?;
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte)?;
            self.stream = Some(stream);
            Ok(byte[0])
        }

        fn echo(&mut self, byte: u8) -> io::Result<()> {
            let mut stream = self
                .stream
                .take()
                .ok_or_else(|| invalid("no heartbeat connection"))?;
            stream.write_all(&[byte])?;
            self.listener = None;
            Ok(())
        }

        fn wait_exit(&mut self, limit: Option<Duration>) -> io::Result<Option<Exit>> {
            let fd = self.enclave_fd()?;
            let started = std::time::Instant::now();
            loop {
                let left = limit.map(|l| l.saturating_sub(started.elapsed()));
                match poll_one(fd, libc::POLLIN, left.map_or(POLL_FOREVER, millis)) {
                    Ok(rev) if rev & libc::POLLHUP != 0 => return Ok(Some(Exit::Exited)),
                    Ok(rev) if rev & (libc::POLLERR | libc::POLLNVAL) != 0 => {
                        return Ok(Some(Exit::Failed));
                    }
                    // Nothing ended it: a wake-up for anything else must not
                    // outlast the limit.
                    Ok(_) if left.is_some_and(|l| l.is_zero()) => return Ok(None),
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => return Ok(None),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    //! Nitro Enclaves exist only on Linux.

    use std::io;
    use std::time::Duration;

    use super::{Driver, Exit};

    /// Never constructed off Linux.
    pub struct NitroDevice;

    impl NitroDevice {
        /// Always `Unsupported` off Linux.
        ///
        /// # Errors
        /// Always.
        pub fn open() -> io::Result<Self> {
            Err(io::Error::from(io::ErrorKind::Unsupported))
        }
    }

    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    impl Driver for NitroDevice {
        fn create_vm(&mut self) -> io::Result<u64> {
            unsupported()
        }
        fn map_region(&mut self, _: u64) -> io::Result<()> {
            unsupported()
        }
        fn image_load_offset(&mut self) -> io::Result<u64> {
            unsupported()
        }
        fn write_region(&mut self, _: usize, _: u64, _: &[u8]) -> io::Result<()> {
            unsupported()
        }
        fn set_memory_region(&mut self, _: usize) -> io::Result<()> {
            unsupported()
        }
        fn add_vcpu(&mut self) -> io::Result<u32> {
            unsupported()
        }
        fn listen(&mut self, _: u32) -> io::Result<()> {
            unsupported()
        }
        fn start(&mut self, _: u64, _: u64) -> io::Result<u64> {
            unsupported()
        }
        fn accept_byte(&mut self, _: Duration) -> io::Result<u8> {
            unsupported()
        }
        fn echo(&mut self, _: u8) -> io::Result<()> {
            unsupported()
        }
        fn wait_exit(&mut self, _: Option<Duration>) -> io::Result<Option<Exit>> {
            unsupported()
        }
    }
}

#[cfg(test)]
#[path = "nitro_tests.rs"]
mod nitro_tests;
