// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue-ec2-guest enclave-run`: start the image's EIF in the carved
//! enclave and watch it (ADR-0187 Decision 5, ADR-0197 Decisions 2 and 3).
//!
//! A long-running service. On an installed boot on EC2 with an enclave
//! request ([`crate::request`]); otherwise it exits 0 at once:
//!
//! - **No `imageSha256`**: carve only. It never opens, let alone starts, a
//!   file it finds at the EIF path, and exits 0.
//! - **A refused carve** (`enclave-refused` exists): nothing is started.
//! - Otherwise it checks that `enclave` carved on this boot, opens
//!   [`EIF_PATH`] and hashes it; a missing EIF or one whose SHA-256 differs
//!   from the request is **refused** (`EifMissing`, `EifMismatch`): the
//!   reason goes to the console and to `enclave-refused`, and `ready` never
//!   reports.
//! - It starts the EIF through the driver ([`crate::nitro::Driver`]):
//!   `NE_CREATE_VM`, hugepage regions (1 GiB pages, then 2 MiB), the raw EIF
//!   copied at `NE_GET_IMAGE_LOAD_INFO`'s offset, `NE_SET_USER_MEMORY_REGION`
//!   per region, `NE_ADD_VCPU` per vCPU, a vsock listener on
//!   ([`crate::nitro::VMADDR_CID_PARENT`], [`HEARTBEAT_PORT`]), then `NE_START_ENCLAVE`
//!   with flags 0 (production mode, the only mode) and the fixed CID
//!   [`ENCLAVE_CID`].
//! - Once the enclave's init sends [`HEARTBEAT_BYTE`] and it is echoed, it
//!   writes `enclave-running` (the boot ID) and, at the ready line's level,
//!   `banlieue-ec2-guest: EnclaveRunning instance=<id> boot=<boot-id>`. It
//!   repeats that line every [`RUNNING_REPEAT_SECS`], [`RUNNING_REPEATS`]
//!   times: EC2's console misses the first seconds of a restarted instance.
//! - It holds the enclave's descriptor (closing it stops the enclave). When
//!   the enclave exits or the descriptor fails, it removes `enclave-running`
//!   and writes `banlieue-ec2-guest: EnclaveStopped instance=<id>
//!   boot=<boot-id> reason=<word>`, repeated every [`STOPPED_REPEAT_SECS`]
//!   so it stays in the console tail the provider reads. It never restarts
//!   the enclave.
//!
//! Anything that fails before the heartbeat is echoed is a refusal: the
//! enclave never started, so there is no stopped line.
//!
//! **Never twice on one boot.** The stop is recorded in `enclave-stopped`
//! ([`crate::markers`]). An `enclave-run` that finds that marker, or a
//! running marker left by an earlier `enclave-run` of this boot that died
//! (an OOM kill, an abort, a `SIGKILL`), starts nothing: it records the
//! stop if nobody did (`EnclaveRunLost`) and repeats the stopped line. So a
//! restart of the unit after an abnormal death (`Restart=on-abnormal`)
//! keeps the line repeating and never restarts the enclave; the death
//! itself is reported at once by `enclave-stopped` ([`crate::stopped`]),
//! the unit's `ExecStopPost=`.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::clock::{Clock, SystemClock};
use crate::ec2::{self, Gate, Host};
use crate::kmsg::Logger;
use crate::markers::Markers;
use crate::nitro::{
    Driver, Exit, HEARTBEAT_BYTE, HEARTBEAT_PORT, NE_ENCLAVE_PRODUCTION_MODE, NitroOpener, Opener,
    ne_error_name,
};
use crate::ready::READY_LEVEL;
use crate::request::{EnclaveRequest, RequestError, read_request};
use crate::state::State;
use crate::userdata::OEM_DIR;

/// Where the image builder puts the EIF (ADR-0197 Decision 2). Read-only
/// `/usr`, covered by the AMI's source digest.
pub const EIF_PATH: &str = "/usr/share/banlieue/enclave/enclave.eif";

/// The enclave's vsock CID, fixed by the helper (ADR-0187 Decision 5): 4 or
/// more, never `U32_MAX`. 16 was accepted live on both arches.
pub const ENCLAVE_CID: u64 = 16;

/// The start flags, always: production mode.
pub const START_FLAGS: u64 = NE_ENCLAVE_PRODUCTION_MODE;

/// Enclave memory must be at least this many times the EIF (nitro-cli's
/// rule: the kernel and ramdisks unpack inside it).
pub const EIF_MEMORY_RATIO: u64 = 4;

/// Bytes in a MiB.
pub const BYTES_PER_MIB: u64 = 1 << 20;
/// Bytes in a 2 MiB hugepage.
pub const PAGE_2M_BYTES: u64 = 2 * BYTES_PER_MIB;
/// Bytes in a 1 GiB hugepage.
pub const PAGE_1G_BYTES: u64 = 1 << 30;

/// The page sizes mapped, largest first: the sizes `enclave` carves.
pub const REGION_PAGE_BYTES: [u64; 2] = [PAGE_1G_BYTES, PAGE_2M_BYTES];

/// The EIF is copied through a buffer of this size.
pub const COPY_CHUNK_BYTES: usize = 1 << 20;

/// Boot timeout: this many seconds per started [`TIMEOUT_EIF_STEP_BYTES`]
/// of EIF and per started [`TIMEOUT_MEMORY_STEP_BYTES`] of memory
/// (nitro-cli's formula).
pub const TIMEOUT_STEP_SECS: u64 = 90;
/// EIF bytes per timeout step: 6 GiB.
pub const TIMEOUT_EIF_STEP_BYTES: u64 = 6 * PAGE_1G_BYTES;
/// Memory bytes per timeout step: 100 GiB.
pub const TIMEOUT_MEMORY_STEP_BYTES: u64 = 100 * PAGE_1G_BYTES;
/// The boot timeout is never shorter than this.
pub const MIN_BOOT_TIMEOUT_SECS: u64 = 180;

/// How often the stopped line is repeated while the enclave stays stopped.
pub const STOPPED_REPEAT_SECS: u64 = 60;

/// How often the running line is repeated after the enclave starts. EC2's
/// console misses the first seconds of a restarted instance (a line 14 s
/// into the boot was lost, measured 2027-01-01), so one line is not enough.
pub const RUNNING_REPEAT_SECS: u64 = 30;
/// How many times it is repeated: five minutes of them, then none, so a
/// running enclave does not push everything else out of the console.
pub const RUNNING_REPEATS: u32 = 10;

/// What follows the `banlieue-ec2-guest: ` prefix of the running line.
pub const RUNNING_TEXT: &str = "EnclaveRunning instance=";
/// What follows the `banlieue-ec2-guest: ` prefix of the stopped line.
pub const STOPPED_TEXT: &str = "EnclaveStopped instance=";

/// Stop reason: the enclave exited (`POLLHUP` on its descriptor).
pub const STOP_EXITED: &str = "EnclaveExited";
/// Stop reason: the descriptor failed (`POLLERR`, `POLLNVAL`).
pub const STOP_DESCRIPTOR_FAILED: &str = "DescriptorFailed";
/// Stop reason: watching the descriptor failed; the enclave is stopped on
/// exit, since the descriptor closes with the process.
pub const STOP_WATCH_FAILED: &str = "WatchFailed";
/// Stop reason: an earlier `enclave-run` on this boot reached running and
/// died without recording why (and `enclave-stopped` did not either).
pub const STOP_RUN_LOST: &str = "EnclaveRunLost";

/// The running line's message (the logger adds the prefix and level).
#[must_use]
pub fn running_message(instance_id: &str, boot_id: &str) -> String {
    format!("{RUNNING_TEXT}{instance_id} boot={boot_id}")
}

/// The stopped line's message.
#[must_use]
pub fn stopped_message(instance_id: &str, boot_id: &str, reason: &str) -> String {
    format!("{STOPPED_TEXT}{instance_id} boot={boot_id} reason={reason}")
}

/// How long to wait for the heartbeat: nitro-cli's formula, at least
/// [`MIN_BOOT_TIMEOUT_SECS`].
#[must_use]
pub fn boot_timeout(eif_bytes: u64, memory_bytes: u64) -> Duration {
    let steps = eif_bytes.div_ceil(TIMEOUT_EIF_STEP_BYTES).max(1)
        + memory_bytes.div_ceil(TIMEOUT_MEMORY_STEP_BYTES).max(1);
    Duration::from_secs((steps * TIMEOUT_STEP_SECS).max(MIN_BOOT_TIMEOUT_SECS))
}

/// Why `enclave-run` did not start the enclave. Each has a reason word
/// ([`LaunchError::reason`]).
#[derive(Debug, Error)]
pub enum LaunchError {
    /// The request file is malformed.
    #[error(transparent)]
    Request(#[from] RequestError),
    /// The kernel's boot ID could not be read.
    #[error("no boot ID")]
    NoBootId,
    /// No instance ID recorded or in the DMI asset tag.
    #[error("no instance ID")]
    NoInstanceId,
    /// `enclave` refused on this boot (it recorded the reason).
    #[error("the carve was refused on this boot ({0}); nothing started")]
    CarveRefused(String),
    /// `enclave` has not carved on this boot.
    #[error("the CPUs and hugepages were not carved on this boot")]
    NotCarved,
    /// No EIF at [`EIF_PATH`].
    #[error("no EIF at {EIF_PATH}")]
    EifMissing,
    /// The EIF could not be read.
    #[error("reading the EIF: {0}")]
    EifUnreadable(io::Error),
    /// The EIF's SHA-256 is not the request's.
    #[error("the EIF's SHA-256 is not the one the image was measured with")]
    EifMismatch,
    /// The EIF does not fit the enclave's memory.
    #[error(
        "a {eif_bytes}-byte EIF needs at least {EIF_MEMORY_RATIO}x its size; the enclave has {memory_mib} MiB"
    )]
    EifTooLarge {
        /// The EIF's size.
        eif_bytes: u64,
        /// The enclave's memory.
        memory_mib: u32,
    },
    /// No `/dev/nitro_enclaves`.
    #[error("no {path}", path = crate::nitro::NE_DEVICE_PATH)]
    DeviceMissing,
    /// The device exists but could not be opened.
    #[error("opening {path}: {0}", path = crate::nitro::NE_DEVICE_PATH)]
    DeviceUnusable(io::Error),
    /// The carved hugepages could not be mapped.
    #[error("could not map {memory_mib} MiB of 1 GiB and 2 MiB hugepages")]
    HugepagesExhausted {
        /// The enclave's memory.
        memory_mib: u32,
    },
    /// The driver refused a step.
    #[error("{step}: {name}: {source}")]
    Driver {
        /// The ioctl or call.
        step: &'static str,
        /// The `NE_ERR_*` name, or `errno`.
        name: &'static str,
        /// The error.
        source: io::Error,
    },
    /// No heartbeat within the boot timeout.
    #[error("no heartbeat within {0:?}")]
    HeartbeatTimeout(Duration),
    /// The enclave sent something other than the heartbeat byte.
    #[error("heartbeat byte {0:#04x}, expected {HEARTBEAT_BYTE:#04x}")]
    BadHeartbeat(u8),
    /// A marker could not be written.
    #[error("writing {path}: {source}")]
    Marker {
        /// The marker directory.
        path: String,
        /// The error.
        source: io::Error,
    },
}

impl LaunchError {
    /// The reason word for the console and the refused marker.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Request(e) => e.reason(),
            Self::NoBootId => "NoBootId",
            Self::NoInstanceId => "NoInstanceId",
            Self::CarveRefused(_) => "CarveRefused",
            Self::NotCarved => "NotCarved",
            Self::EifMissing => "EifMissing",
            Self::EifUnreadable(_) => "EifUnreadable",
            Self::EifMismatch => "EifMismatch",
            Self::EifTooLarge { .. } => "EifTooLarge",
            Self::DeviceMissing => "DeviceMissing",
            Self::DeviceUnusable(_) => "DeviceUnusable",
            Self::HugepagesExhausted { .. } => "HugepagesExhausted",
            Self::Driver { .. } => "StartFailed",
            Self::HeartbeatTimeout(_) => "HeartbeatTimeout",
            Self::BadHeartbeat(_) => "BadHeartbeat",
            Self::Marker { .. } => "HostUnwritable",
        }
    }
}

fn driver_err(step: &'static str) -> impl Fn(io::Error) -> LaunchError {
    move |source| LaunchError::Driver {
        step,
        name: source
            .raw_os_error()
            .and_then(ne_error_name)
            .unwrap_or("errno"),
        source,
    }
}

/// One stretch of the EIF's copy: `len` bytes into region `region` at
/// `offset`, the next `len` bytes of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    /// The region's index.
    pub region: usize,
    /// Where in the region.
    pub offset: u64,
    /// How many bytes.
    pub len: u64,
}

/// Where an `eif_len`-byte EIF lands in the concatenated `regions`
/// starting at `offset`, region by region; `None` when it does not fit.
#[must_use]
pub fn copy_plan(regions: &[u64], offset: u64, eif_len: u64) -> Option<Vec<Chunk>> {
    let end = offset.checked_add(eif_len)?;
    let mut base: u64 = 0;
    let mut chunks = Vec::new();
    for (region, &size) in regions.iter().enumerate() {
        let region_end = base.checked_add(size)?;
        let (lo, hi) = (base.max(offset), region_end.min(end));
        if lo < hi {
            chunks.push(Chunk {
                region,
                offset: lo - base,
                len: hi - lo,
            });
        }
        base = region_end;
    }
    (base >= end).then_some(chunks)
}

/// Map `memory_bytes` of hugepage regions, one page each: 1 GiB pages
/// while the rest is at least 1 GiB and the kernel gives them, then 2 MiB
/// pages for everything left. Returns each region's size, in order.
///
/// # Errors
/// [`LaunchError::HugepagesExhausted`] when a 2 MiB page cannot be mapped.
pub fn map_regions(
    driver: &mut dyn Driver,
    memory_bytes: u64,
    memory_mib: u32,
) -> Result<Vec<u64>, LaunchError> {
    let mut remaining = memory_bytes;
    let mut regions = Vec::new();
    for size in REGION_PAGE_BYTES {
        while remaining >= size && driver.map_region(size).is_ok() {
            remaining -= size;
            regions.push(size);
        }
    }
    while remaining > 0 {
        driver
            .map_region(PAGE_2M_BYTES)
            .map_err(|_| LaunchError::HugepagesExhausted { memory_mib })?;
        remaining = remaining.saturating_sub(PAGE_2M_BYTES);
        regions.push(PAGE_2M_BYTES);
    }
    Ok(regions)
}

/// What a successful start returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Started {
    /// The driver's slot UID.
    pub slot: u64,
    /// The CID the enclave runs with.
    pub cid: u64,
}

/// Start an EIF of `eif_len` bytes from `eif` with the request's sizes,
/// and wait for its heartbeat. On any error the caller drops the driver,
/// which closes the slot.
///
/// # Errors
/// [`LaunchError`], naming the step.
pub fn launch(
    driver: &mut dyn Driver,
    eif: &mut dyn Read,
    eif_len: u64,
    req: &EnclaveRequest,
) -> Result<Started, LaunchError> {
    let memory_bytes = u64::from(req.memory_mib) * BYTES_PER_MIB;
    let too_large = || LaunchError::EifTooLarge {
        eif_bytes: eif_len,
        memory_mib: req.memory_mib,
    };
    if eif_len.saturating_mul(EIF_MEMORY_RATIO) > memory_bytes {
        return Err(too_large());
    }
    let slot = driver.create_vm().map_err(driver_err("NE_CREATE_VM"))?;
    let regions = map_regions(driver, memory_bytes, req.memory_mib)?;
    let offset = driver
        .image_load_offset()
        .map_err(driver_err("NE_GET_IMAGE_LOAD_INFO"))?;
    let plan = copy_plan(&regions, offset, eif_len).ok_or_else(too_large)?;
    let mut buf = vec![0u8; COPY_CHUNK_BYTES];
    for chunk in plan {
        let mut done: u64 = 0;
        while done < chunk.len {
            let n = usize::try_from(chunk.len - done)
                .unwrap_or(usize::MAX)
                .min(COPY_CHUNK_BYTES);
            eif.read_exact(&mut buf[..n])
                .map_err(LaunchError::EifUnreadable)?;
            driver
                .write_region(chunk.region, chunk.offset + done, &buf[..n])
                .map_err(driver_err("copy"))?;
            done += n as u64;
        }
    }
    for region in 0..regions.len() {
        driver
            .set_memory_region(region)
            .map_err(driver_err("NE_SET_USER_MEMORY_REGION"))?;
    }
    for _ in 0..req.cpus {
        driver.add_vcpu().map_err(driver_err("NE_ADD_VCPU"))?;
    }
    driver
        .listen(HEARTBEAT_PORT)
        .map_err(driver_err("vsock listen"))?;
    let cid = driver
        .start(START_FLAGS, ENCLAVE_CID)
        .map_err(driver_err("NE_START_ENCLAVE"))?;
    let timeout = boot_timeout(eif_len, memory_bytes);
    let byte = driver.accept_byte(timeout).map_err(|e| {
        if e.kind() == io::ErrorKind::TimedOut {
            return LaunchError::HeartbeatTimeout(timeout);
        }
        driver_err("heartbeat")(e)
    })?;
    if byte != HEARTBEAT_BYTE {
        return Err(LaunchError::BadHeartbeat(byte));
    }
    driver.echo(byte).map_err(driver_err("heartbeat echo"))?;
    Ok(Started { slot, cid })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Open the EIF at `path`, check its SHA-256 is `expected`, and return it
/// rewound with its length.
///
/// # Errors
/// [`LaunchError::EifMissing`], [`LaunchError::EifUnreadable`],
/// [`LaunchError::EifMismatch`].
pub fn open_verified(path: &Path, expected: &str) -> Result<(File, u64), LaunchError> {
    let mut file = File::open(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            return LaunchError::EifMissing;
        }
        LaunchError::EifUnreadable(e)
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; COPY_CHUNK_BYTES];
    let mut len: u64 = 0;
    loop {
        let n = file.read(&mut buf).map_err(LaunchError::EifUnreadable)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        len += n as u64;
    }
    if hex(&hasher.finalize()) != expected {
        return Err(LaunchError::EifMismatch);
    }
    file.seek(SeekFrom::Start(0))
        .map_err(LaunchError::EifUnreadable)?;
    Ok((file, len))
}

/// How the stopped line repeats.
#[derive(Debug, Clone, Copy)]
pub struct StopRepeat {
    /// Between two lines.
    pub interval: Duration,
    /// How many lines before returning; `None` (a real guest) is forever.
    pub limit: Option<u32>,
}

impl StopRepeat {
    /// Forever, every [`STOPPED_REPEAT_SECS`].
    #[must_use]
    pub fn system() -> Self {
        Self {
            interval: Duration::from_secs(STOPPED_REPEAT_SECS),
            limit: None,
        }
    }
}

/// What `enclave-run` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not on EC2, or not an installed boot.
    Skipped(Gate),
    /// No enclave request.
    NoRequest,
    /// The request names no EIF: carved only, nothing started.
    CarveOnly,
    /// The enclave ran on this boot and stopped for this reason (returned
    /// only with a limited [`StopRepeat`]).
    Stopped(String),
}

/// Everything `enclave-run` reads and writes, injected.
pub struct RunEnv<'a> {
    /// Where the guest is.
    pub host: &'a Host,
    /// `/oem`, holding the request and the instance ID.
    pub oem_dir: &'a Path,
    /// The run-time markers.
    pub markers: &'a Markers,
    /// The EIF's path.
    pub eif: &'a Path,
    /// Opens the device.
    pub opener: &'a mut dyn Opener,
    /// The clock for the stopped line's repeat.
    pub clock: &'a mut dyn Clock,
    /// The stopped line's repeat.
    pub repeat: StopRepeat,
}

fn marker_err(markers: &Markers) -> impl Fn(io::Error) -> LaunchError + '_ {
    |source| LaunchError::Marker {
        path: markers.dir().display().to_string(),
        source,
    }
}

/// Wait until the enclave ends, repeating `line` while it runs: every
/// [`RUNNING_REPEAT_SECS`], [`RUNNING_REPEATS`] times.
fn watch(driver: &mut dyn Driver, line: &str, log: &mut Logger) -> io::Result<Exit> {
    for _ in 0..RUNNING_REPEATS {
        if let Some(exit) = driver.wait_exit(Some(Duration::from_secs(RUNNING_REPEAT_SECS)))? {
            return Ok(exit);
        }
        log.log(READY_LEVEL, line);
    }
    loop {
        if let Some(exit) = driver.wait_exit(None)? {
            return Ok(exit);
        }
    }
}

fn start_and_watch(env: &mut RunEnv<'_>, log: &mut Logger) -> Result<Outcome, LaunchError> {
    let Some(req) = read_request(env.oem_dir)? else {
        log.info("enclave-run: no enclave request, nothing to start");
        return Ok(Outcome::NoRequest);
    };
    if let Some(reason) = env.markers.refused() {
        return Err(LaunchError::CarveRefused(reason));
    }
    let Some(sha) = req.image_sha256.as_deref() else {
        log.info("enclave-run: the request names no EIF; carved only, nothing started");
        return Ok(Outcome::CarveOnly);
    };
    let boot_id = ec2::boot_id(&env.host.boot_id).ok_or(LaunchError::NoBootId)?;
    let instance_id = instance_id(env.host, env.oem_dir).ok_or(LaunchError::NoInstanceId)?;
    if let Some(reason) = earlier_stop(env.markers, &boot_id, log) {
        log.info(&format!(
            "enclave-run: the enclave already ran on this boot and stopped ({reason}); not starting it again"
        ));
        return Ok(repeat_stopped(env, log, &instance_id, &boot_id, reason));
    }
    if !env.markers.carved_on(&boot_id) {
        return Err(LaunchError::NotCarved);
    }
    let (mut eif, eif_len) = open_verified(env.eif, sha)?;
    let mut driver = env.opener.open().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            return LaunchError::DeviceMissing;
        }
        LaunchError::DeviceUnusable(e)
    })?;
    let started = launch(driver.as_mut(), &mut eif, eif_len, &req)?;
    drop(eif);
    env.markers
        .write_running(&boot_id)
        .map_err(marker_err(env.markers))?;
    log.info(&format!(
        "enclave-run: started slot {:#x} cid {} with {} vCPUs and {} MiB",
        started.slot, started.cid, req.cpus, req.memory_mib
    ));
    let running = running_message(&instance_id, &boot_id);
    log.log(READY_LEVEL, &running);

    let reason = match watch(driver.as_mut(), &running, log) {
        Ok(Exit::Exited) => STOP_EXITED,
        Ok(Exit::Failed) => STOP_DESCRIPTOR_FAILED,
        Err(e) => {
            log.error(&format!("enclave-run: watching the enclave: {e}"));
            STOP_WATCH_FAILED
        }
    };
    // Close the slot now: a failed watch must not leave a running enclave
    // nobody reports.
    drop(driver);
    record_stop(env.markers, &boot_id, reason, log);
    Ok(repeat_stopped(
        env,
        log,
        &instance_id,
        &boot_id,
        reason.to_string(),
    ))
}

/// This instance's ID: the one `userdata` recorded, or the one a Nitro
/// instance's DMI board asset tag carries.
#[must_use]
pub fn instance_id(host: &Host, oem_dir: &Path) -> Option<String> {
    State::read(oem_dir)
        .map(|s| s.instance_id)
        .or_else(|| ec2::instance_id_from_asset_tag(&host.board_asset_tag))
}

/// Record that the enclave of boot `boot_id` stopped for `reason`: the
/// stopped marker, then the running marker removed. Failures are logged:
/// the console line still goes out.
pub fn record_stop(markers: &Markers, boot_id: &str, reason: &str, log: &mut Logger) {
    if let Err(e) = markers.write_stopped(boot_id, reason) {
        log.error(&format!("recording the enclave's stop: {e}"));
    }
    if let Err(e) = markers.clear_running() {
        log.error(&format!("clearing the running marker: {e}"));
    }
}

/// The reason an enclave already stopped on this boot, when one ran: the
/// recorded stop, or [`STOP_RUN_LOST`] for a running marker an `enclave-run`
/// that died left behind (recorded now).
fn earlier_stop(markers: &Markers, boot_id: &str, log: &mut Logger) -> Option<String> {
    if let Some(reason) = markers.stopped_on(boot_id) {
        return Some(reason);
    }
    if !markers.running_on(boot_id) {
        return None;
    }
    record_stop(markers, boot_id, STOP_RUN_LOST, log);
    Some(STOP_RUN_LOST.to_string())
}

/// Write the stopped line every [`StopRepeat::interval`], forever on a
/// real guest.
fn repeat_stopped(
    env: &mut RunEnv<'_>,
    log: &mut Logger,
    instance_id: &str,
    boot_id: &str,
    reason: String,
) -> Outcome {
    let line = stopped_message(instance_id, boot_id, &reason);
    let mut written: u32 = 0;
    loop {
        log.log(READY_LEVEL, &line);
        written = written.saturating_add(1);
        if env.repeat.limit.is_some_and(|limit| written >= limit) {
            return Outcome::Stopped(reason);
        }
        env.clock.sleep(env.repeat.interval);
    }
}

/// The whole `enclave-run` command with every input injected. A refusal is
/// logged at error level with its reason word and recorded in the refused
/// marker (a refused carve is already recorded and is left as it is).
///
/// # Errors
/// [`LaunchError`]; the enclave is not running.
pub fn run_with(env: &mut RunEnv<'_>, log: &mut Logger) -> Result<Outcome, LaunchError> {
    let g = ec2::gate(env.host);
    if g != Gate::Act {
        log.info(&format!("enclave-run: {g:?}, nothing to do"));
        return Ok(Outcome::Skipped(g));
    }
    start_and_watch(env, log).inspect_err(|e| {
        let reason = e.reason();
        log.error(&format!("enclave-run: refused, reason={reason}: {e}"));
        if matches!(e, LaunchError::CarveRefused(_)) {
            return;
        }
        if let Err(w) = env.markers.write_refused(reason) {
            log.error(&format!("enclave-run: recording the refusal: {w}"));
        }
    })
}

/// The `enclave-run` command on a real guest. Returns only when there is
/// nothing to start or the start was refused.
///
/// # Errors
/// As [`run_with`].
pub fn run(log: &mut Logger) -> Result<Outcome, LaunchError> {
    let markers = Markers::system();
    let mut env = RunEnv {
        host: &Host::system(),
        oem_dir: Path::new(OEM_DIR),
        markers: &markers,
        eif: Path::new(EIF_PATH),
        opener: &mut NitroOpener,
        clock: &mut SystemClock::default(),
        repeat: StopRepeat::system(),
    };
    run_with(&mut env, log)
}

#[cfg(test)]
#[path = "launch_tests.rs"]
mod launch_tests;
