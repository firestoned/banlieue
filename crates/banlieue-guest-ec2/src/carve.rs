// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue-ec2-guest enclave`: carve CPUs and hugepage memory out of the
//! parent for one Nitro Enclave (ADR-0187 Decision 3, ADR-0197 Decision 1).
//!
//! On an installed boot on EC2, when `/oem/.banlieue-enclave-request`
//! exists ([`crate::request`]); otherwise it does nothing and succeeds:
//!
//! 1. **Wait for the driver**, bounded: udev loads `nitro_enclaves` from the
//!    PCI alias with no configuration (measured 18 s after kernel start on
//!    Hadron), and `/dev/nitro_enclaves` is the guest's evidence that the
//!    instance has enclaves enabled. Absent after [`DEVICE_WAIT_SECS`]:
//!    refused, `DeviceMissing`.
//! 2. **Validate before any write**: whole cores (threads per core from CPU
//!    0's siblings), and the parent keeps at least [`PARENT_FLOOR_MIB`] of
//!    `MemTotal` (it always keeps CPU 0's whole core, which is never in a
//!    pool).
//! 3. **Already carved?** A pool of the requested size, offline, on one
//!    node holding enough hugepages: nothing is written (rewriting the pool
//!    would online and offline every CPU again). Otherwise an old pool is
//!    released and its node's hugepages freed.
//! 4. **Plan** whole cores per NUMA node, lowest IDs first, never CPU 0's
//!    core.
//! 5. **Reserve hugepages on that node first**, through the per-node
//!    `nr_hugepages` files: 1 GiB pages for as much as fits, then 2 MiB
//!    pages for the rest (and whatever 1 GiB pages the kernel could not
//!    give). Only those two sizes, the ones `enclave-run` maps: arm64's
//!    64 KiB and 32 MiB sizes are never used. A shortfall restores the
//!    node's counts and tries the next node.
//! 6. **Write `ne_cpus`**; the driver offlines the CPUs. A refusal puts the
//!    node's hugepage counts back as they were.
//!
//! A driver whose `ne_cpus` reads `dynamic` (Amazon Linux 2023's) has no
//! pool to set up: only the hugepages are reserved.
//!
//! Every refusal has a reason word, written to the console at error level
//! and to `/run/banlieue-ec2-guest/enclave-refused`; success writes
//! `enclave-carved` with the boot ID ([`crate::markers`]). The pool and the
//! hugepages do not survive a reboot, so each boot carves again; a rerun in
//! the same boot finds the carve in place and writes nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

use crate::clock::{Clock, SystemClock};
use crate::ec2::{self, Gate, Host};
use crate::kmsg::Logger;
use crate::markers::Markers;
use crate::request::{EnclaveRequest, RequestError, read_request};
use crate::userdata::OEM_DIR;

/// The driver's CPU pool parameter (mode 0644, the setter needs
/// `CAP_SYS_ADMIN`). Present once `nitro_enclaves` is loaded.
pub const NE_CPUS_PATH: &str = "/sys/module/nitro_enclaves/parameters/ne_cpus";

/// The driver's misc device, created when the Nitro Enclaves PCI device
/// (vendor 0x1d0f, device 0xe4c1) is probed.
pub const NE_DEVICE_PATH: &str = "/dev/nitro_enclaves";

/// CPU sysfs root.
pub const CPU_SYSFS_DIR: &str = "/sys/devices/system/cpu";

/// NUMA node sysfs root.
pub const NODE_SYSFS_DIR: &str = "/sys/devices/system/node";

/// The kernel's memory summary, for `MemTotal`.
pub const MEMINFO_PATH: &str = "/proc/meminfo";

/// Under [`CPU_SYSFS_DIR`]: the online CPUs, as a cpulist.
pub const CPU_ONLINE_FILE: &str = "online";

/// Under `cpuN/`: the CPU's thread siblings, itself included. Absent while
/// the CPU is offline, so only online CPUs are planned.
pub const THREAD_SIBLINGS_FILE: &str = "topology/thread_siblings_list";

/// Under `nodeN/`: the node's online CPUs.
pub const NODE_CPULIST_FILE: &str = "cpulist";

/// Under `nodeN/`: one directory per hugepage size.
pub const NODE_HUGEPAGES_DIR: &str = "hugepages";

/// Hugepage size directory name: `hugepages-<size>kB`.
pub const HUGEPAGES_PREFIX: &str = "hugepages-";
/// Suffix of a hugepage size directory name.
pub const HUGEPAGES_SUFFIX: &str = "kB";

/// Under a hugepage size directory: the persistent page count on the node.
pub const NR_HUGEPAGES_FILE: &str = "nr_hugepages";

/// Prefix of a NUMA node directory, and of the `cpuN/nodeM` link that stays
/// while the CPU is offline.
pub const NODE_PREFIX: &str = "node";
/// Prefix of a CPU directory.
pub const CPU_PREFIX: &str = "cpu";

/// What `ne_cpus` reads on a driver with automatic CPU discovery.
pub const NE_CPUS_DYNAMIC: &str = "dynamic";

/// `NE_CPUS_SIZE` is 512 bytes including the NUL.
pub const NE_CPUS_MAX_LEN: usize = 511;

/// KiB in a 2 MiB hugepage.
pub const HUGEPAGE_2M_KIB: u64 = 2 * KIB_PER_MIB;
/// KiB in a 1 GiB hugepage.
pub const HUGEPAGE_1G_KIB: u64 = KIB_PER_MIB * KIB_PER_MIB;

/// The only hugepage sizes carved, largest first: the sizes `enclave-run`
/// maps (ADR-0187 Decision 3). Never 64 KiB (below the driver's 2 MiB
/// region alignment) and never 32 MiB.
pub const HUGEPAGE_SIZES_KIB: [u64; 2] = [HUGEPAGE_1G_KIB, HUGEPAGE_2M_KIB];

/// The parent keeps at least this much of `MemTotal`, MiB (ADR-0187
/// Decision 3).
pub const PARENT_FLOOR_MIB: u64 = 1024;

/// CPU 0 and its siblings stay with the parent.
pub const BOOT_CPU: u32 = 0;

/// Writing a newline tears the pool down (onlines every pool CPU), then the
/// driver refuses the empty list with `EINVAL`. A zero-length write never
/// reaches the driver at all (both observed in phase 0).
pub const POOL_RELEASE: &str = "\n";

/// How long to wait for `/dev/nitro_enclaves` to appear.
pub const DEVICE_WAIT_SECS: u64 = 120;
/// Between two looks for it.
pub const DEVICE_POLL_MILLIS: u64 = 500;

/// KiB in a MiB.
pub const KIB_PER_MIB: u64 = 1024;

const MEMTOTAL_KEY: &str = "MemTotal:";
const MEMINFO_UNIT: &str = "kB";

/// A set of CPU IDs.
pub type CpuSet = BTreeSet<u32>;

/// Why the carve was refused or failed. Each has a reason word
/// ([`CarveError::reason`]).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CarveError {
    /// The request file is malformed.
    #[error(transparent)]
    Request(#[from] RequestError),
    /// The kernel's boot ID could not be read.
    #[error("no boot ID")]
    NoBootId,
    /// No `/dev/nitro_enclaves`: the instance does not have enclaves
    /// enabled, or the driver is missing.
    #[error("{NE_DEVICE_PATH} did not appear within {DEVICE_WAIT_SECS} s")]
    DeviceMissing,
    /// The device exists but `ne_cpus` does not.
    #[error("the nitro_enclaves driver exposes no ne_cpus")]
    DriverMissing,
    /// Not a whole number of cores.
    #[error("{cpus} vCPUs is not a whole number of {threads_per_core}-thread cores")]
    NotWholeCores {
        /// Asked.
        cpus: u32,
        /// Threads per core on this instance.
        threads_per_core: u32,
    },
    /// The parent would keep less than [`PARENT_FLOOR_MIB`].
    #[error(
        "{memory_mib} MiB for the enclave leaves the parent less than {PARENT_FLOOR_MIB} MiB of {total_mib} MiB"
    )]
    ParentMemoryFloor {
        /// Asked.
        memory_mib: u64,
        /// `MemTotal`, MiB.
        total_mib: u64,
    },
    /// No node has enough whole cores outside CPU 0's core.
    #[error("no NUMA node has {0} vCPUs in whole cores outside CPU 0's core")]
    NotEnoughCores(u32),
    /// No candidate node could reserve the memory.
    #[error(
        "could not reserve {memory_mib} MiB of 1 GiB and 2 MiB hugepages on any candidate node (best {best_mib} MiB)"
    )]
    InsufficientHugepages {
        /// Asked.
        memory_mib: u64,
        /// Most any node reached before rollback.
        best_mib: u64,
    },
    /// An enclave runs, so the pool cannot change (`EPERM`).
    #[error("an enclave is running; the CPU pool cannot change")]
    EnclaveRunning,
    /// The driver refused the pool.
    #[error("the driver refused CPU pool {pool}: {reason}")]
    PoolRefused {
        /// The pool written.
        pool: String,
        /// What the kernel said.
        reason: String,
    },
    /// A host file did not parse.
    #[error("malformed {path}: {value:?}")]
    Malformed {
        /// The file.
        path: String,
        /// Its content.
        value: String,
    },
    /// Any other I/O error.
    #[error("{path}: {message}")]
    Io {
        /// The file.
        path: String,
        /// The error.
        message: String,
    },
}

impl CarveError {
    /// The reason word for the console and the refused marker.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Request(e) => e.reason(),
            Self::NoBootId => "NoBootId",
            Self::DeviceMissing => "DeviceMissing",
            Self::DriverMissing => "DriverMissing",
            Self::NotWholeCores { .. } => "NotWholeCores",
            Self::ParentMemoryFloor { .. } => "ParentMemoryFloor",
            Self::NotEnoughCores(_) => "NotEnoughCores",
            Self::InsufficientHugepages { .. } => "InsufficientHugepages",
            Self::EnclaveRunning => "EnclaveRunning",
            Self::PoolRefused { .. } => "PoolRefused",
            Self::Malformed { .. } | Self::Io { .. } => "HostUnreadable",
        }
    }
}

fn io_err(path: &Path, e: &io::Error) -> CarveError {
    CarveError::Io {
        path: path.display().to_string(),
        message: e.to_string(),
    }
}

/// Reads and writes the host's sysfs, procfs and device nodes. The real one
/// is files; the fake models the driver and hugetlb as phase 0 measured.
pub trait Sysfs {
    /// The file's content.
    ///
    /// # Errors
    /// Any I/O error.
    fn read(&self, path: &Path) -> io::Result<String>;
    /// Write `value` in one `write(2)`.
    ///
    /// # Errors
    /// Any I/O error, including the driver's refusal.
    fn write(&mut self, path: &Path, value: &str) -> io::Result<()>;
    /// Entry names in a directory.
    ///
    /// # Errors
    /// Any I/O error.
    fn list(&self, dir: &Path) -> io::Result<Vec<String>>;
    /// Whether the path exists.
    fn exists(&self, path: &Path) -> bool;
}

/// The host's files on a real guest.
#[derive(Debug, Default)]
pub struct RealSysfs;

impl Sysfs for RealSysfs {
    fn read(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
    }
    fn write(&mut self, path: &Path, value: &str) -> io::Result<()> {
        use std::io::Write;
        // No O_CREAT, no O_TRUNC: a sysfs attribute, one write.
        let mut f = fs::OpenOptions::new().write(true).open(path)?;
        f.write_all(value.as_bytes())
    }
    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(dir)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// Where the carve reads and writes.
#[derive(Debug, Clone)]
pub struct CarvePaths {
    /// [`NE_CPUS_PATH`].
    pub ne_cpus: PathBuf,
    /// [`NE_DEVICE_PATH`].
    pub device: PathBuf,
    /// [`CPU_SYSFS_DIR`].
    pub cpu_dir: PathBuf,
    /// [`NODE_SYSFS_DIR`].
    pub node_dir: PathBuf,
    /// [`MEMINFO_PATH`].
    pub meminfo: PathBuf,
}

impl CarvePaths {
    /// The paths on a real guest.
    #[must_use]
    pub fn system() -> Self {
        Self::under(Path::new("/"))
    }

    /// The same paths under `root` (a fake host in tests).
    #[must_use]
    pub fn under(root: &Path) -> Self {
        let at = |p: &str| root.join(p.trim_start_matches('/'));
        Self {
            ne_cpus: at(NE_CPUS_PATH),
            device: at(NE_DEVICE_PATH),
            cpu_dir: at(CPU_SYSFS_DIR),
            node_dir: at(NODE_SYSFS_DIR),
            meminfo: at(MEMINFO_PATH),
        }
    }

    fn cpu(&self, cpu: u32) -> PathBuf {
        self.cpu_dir.join(format!("{CPU_PREFIX}{cpu}"))
    }

    fn node(&self, node: u32) -> PathBuf {
        self.node_dir.join(format!("{NODE_PREFIX}{node}"))
    }

    /// `nodeN/hugepages/hugepages-<kib>kB/nr_hugepages`.
    #[must_use]
    pub fn nr_hugepages(&self, node: u32, size_kib: u64) -> PathBuf {
        self.node(node)
            .join(NODE_HUGEPAGES_DIR)
            .join(format!("{HUGEPAGES_PREFIX}{size_kib}{HUGEPAGES_SUFFIX}"))
            .join(NR_HUGEPAGES_FILE)
    }
}

/// Parse a kernel cpulist (`0-3,8,10-11`, trailing newline allowed).
///
/// # Errors
/// [`CarveError::Malformed`] for anything else.
pub fn parse_cpulist(text: &str) -> Result<CpuSet, CarveError> {
    let bad = || CarveError::Malformed {
        path: "cpulist".into(),
        value: text.into(),
    };
    let mut set = CpuSet::new();
    for part in text.trim().split(',').filter(|p| !p.is_empty()) {
        let (lo, hi) = part.split_once('-').unwrap_or((part, part));
        let lo: u32 = lo.parse().map_err(|_| bad())?;
        let hi: u32 = hi.parse().map_err(|_| bad())?;
        if lo > hi {
            return Err(bad());
        }
        set.extend(lo..=hi);
    }
    Ok(set)
}

/// The most compact cpulist for `set` (`2-5,8`), as the driver's 511-byte
/// buffer needs on large instances.
#[must_use]
pub fn format_cpulist(set: &CpuSet) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut iter = set.iter().copied().peekable();
    while let Some(start) = iter.next() {
        let mut end = start;
        while iter.peek() == Some(&(end + 1)) {
            end += 1;
            iter.next();
        }
        out.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
    }
    out.join(",")
}

/// One online CPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cpu {
    /// NUMA node.
    pub node: u32,
    /// Its core's threads, itself included.
    pub siblings: CpuSet,
}

/// The online CPUs, as the planner needs them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Topology {
    /// Online CPU ID to its node and siblings.
    pub cpus: BTreeMap<u32, Cpu>,
}

impl Topology {
    /// Threads per core, from CPU 0 (the driver does the same; CPU 0 is
    /// never in a pool, so it is always readable).
    #[must_use]
    pub fn threads_per_core(&self) -> u32 {
        self.cpus
            .get(&BOOT_CPU)
            .map_or(1, |c| u32::try_from(c.siblings.len()).unwrap_or(1))
    }

    /// Nodes with online CPUs, ascending.
    #[must_use]
    pub fn nodes(&self) -> BTreeSet<u32> {
        self.cpus.values().map(|c| c.node).collect()
    }

    fn boot_core(&self) -> CpuSet {
        self.cpus
            .get(&BOOT_CPU)
            .map(|c| c.siblings.clone())
            .unwrap_or_default()
    }
}

fn number_suffix(name: &str, prefix: &str) -> Option<u32> {
    name.strip_prefix(prefix)?.parse().ok()
}

fn read_cpulist(fs: &dyn Sysfs, path: &Path) -> Result<CpuSet, CarveError> {
    parse_cpulist(&fs.read(path).map_err(|e| io_err(path, &e))?)
}

/// Read the online topology.
///
/// # Errors
/// I/O or parse errors; a CPU listed online without a node is malformed.
pub fn read_topology(fs: &dyn Sysfs, p: &CarvePaths) -> Result<Topology, CarveError> {
    let online = read_cpulist(fs, &p.cpu_dir.join(CPU_ONLINE_FILE))?;
    let mut node_of = BTreeMap::new();
    for name in fs.list(&p.node_dir).map_err(|e| io_err(&p.node_dir, &e))? {
        let Some(node) = number_suffix(&name, NODE_PREFIX) else {
            continue;
        };
        for cpu in read_cpulist(fs, &p.node(node).join(NODE_CPULIST_FILE))? {
            node_of.insert(cpu, node);
        }
    }
    let mut cpus = BTreeMap::new();
    for cpu in online {
        let siblings = read_cpulist(fs, &p.cpu(cpu).join(THREAD_SIBLINGS_FILE))?;
        let node = *node_of.get(&cpu).ok_or_else(|| CarveError::Malformed {
            path: p.node_dir.display().to_string(),
            value: format!("no node lists cpu{cpu}"),
        })?;
        cpus.insert(cpu, Cpu { node, siblings });
    }
    Ok(Topology { cpus })
}

/// Why the driver would refuse a pool (`ne_setup_cpu_pool`, in its order).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolRefusal {
    /// Empty list.
    Empty,
    /// Longer than the 511-character buffer.
    TooLong,
    /// A CPU is offline ("has to be online to get its metadata").
    Offline(u32),
    /// CPUs on different nodes.
    DifferentNodes,
    /// CPU 0 or a sibling of it.
    BootCore(u32),
    /// A sibling of a pool CPU is missing.
    PartialCore(u32),
}

/// The driver's checks on a pool, against the online topology. The test
/// fake refuses with this, so tests refuse what the kernel refuses.
///
/// # Errors
/// The first check that fails.
pub fn driver_accepts(t: &Topology, pool: &CpuSet) -> Result<(), PoolRefusal> {
    if pool.is_empty() {
        return Err(PoolRefusal::Empty);
    }
    if format_cpulist(pool).len() > NE_CPUS_MAX_LEN {
        return Err(PoolRefusal::TooLong);
    }
    let mut node = None;
    for cpu in pool {
        let Some(c) = t.cpus.get(cpu) else {
            return Err(PoolRefusal::Offline(*cpu));
        };
        if *node.get_or_insert(c.node) != c.node {
            return Err(PoolRefusal::DifferentNodes);
        }
    }
    let boot = t.boot_core();
    if let Some(b) = pool.iter().find(|c| **c == BOOT_CPU || boot.contains(c)) {
        return Err(PoolRefusal::BootCore(*b));
    }
    for cpu in pool {
        let siblings = t.cpus.get(cpu).map(|c| &c.siblings);
        if let Some(missing) = siblings.and_then(|s| s.iter().find(|s| !pool.contains(s))) {
            return Err(PoolRefusal::PartialCore(*missing));
        }
    }
    Ok(())
}

/// A pool on one node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuPlan {
    /// The node.
    pub node: u32,
    /// Whole cores, never CPU 0's.
    pub cpus: CpuSet,
}

/// Validate the request against the core size and the parent's floor.
///
/// # Errors
/// [`CarveError::NotWholeCores`] or [`CarveError::ParentMemoryFloor`].
pub fn validate(
    req: &EnclaveRequest,
    threads_per_core: u32,
    mem_total_mib: u64,
) -> Result<(), CarveError> {
    if req.cpus == 0 || !req.cpus.is_multiple_of(threads_per_core.max(1)) {
        return Err(CarveError::NotWholeCores {
            cpus: req.cpus,
            threads_per_core,
        });
    }
    let memory_mib = u64::from(req.memory_mib);
    if mem_total_mib < memory_mib.saturating_add(PARENT_FLOOR_MIB) {
        return Err(CarveError::ParentMemoryFloor {
            memory_mib,
            total_mib: mem_total_mib,
        });
    }
    Ok(())
}

/// Every node's pool for `cpus` vCPUs, in node order: whole cores, lowest
/// CPU IDs first, CPU 0's core skipped. A node that cannot fit is absent.
#[must_use]
pub fn candidate_plans(t: &Topology, cpus: u32) -> Vec<CpuPlan> {
    let want = cpus as usize;
    let boot = t.boot_core();
    let mut plans = Vec::new();
    for node in t.nodes() {
        let mut chosen = CpuSet::new();
        for (id, cpu) in t.cpus.iter().filter(|(_, c)| c.node == node) {
            if *id == BOOT_CPU || boot.contains(id) || chosen.contains(id) {
                continue;
            }
            let whole = cpu
                .siblings
                .iter()
                .all(|s| t.cpus.get(s).is_some_and(|c| c.node == node));
            if !whole || chosen.len() + cpu.siblings.len() > want {
                continue;
            }
            chosen.extend(cpu.siblings.iter().copied());
            if chosen.len() == want {
                plans.push(CpuPlan { node, cpus: chosen });
                break;
            }
        }
    }
    plans
}

/// The carved sizes (1 GiB, 2 MiB) `node` offers, largest first.
///
/// # Errors
/// I/O.
pub fn hugepage_sizes_kib(
    fs: &dyn Sysfs,
    p: &CarvePaths,
    node: u32,
) -> Result<Vec<u64>, CarveError> {
    let dir = p.node(node).join(NODE_HUGEPAGES_DIR);
    let offered: BTreeSet<u64> = fs
        .list(&dir)
        .map_err(|e| io_err(&dir, &e))?
        .iter()
        .filter_map(|name| {
            name.strip_prefix(HUGEPAGES_PREFIX)?
                .strip_suffix(HUGEPAGES_SUFFIX)?
                .parse()
                .ok()
        })
        .collect();
    Ok(HUGEPAGE_SIZES_KIB
        .into_iter()
        .filter(|s| offered.contains(s))
        .collect())
}

/// Pages of `size_kib` to ask for with `remaining_kib` still to place:
/// never more than fits, except the smallest size, which rounds up.
#[must_use]
pub fn pages_wanted(remaining_kib: u64, size_kib: u64, smallest: bool) -> u64 {
    if smallest {
        return remaining_kib.div_ceil(size_kib);
    }
    remaining_kib / size_kib
}

fn read_u64(fs: &dyn Sysfs, path: &Path) -> Result<u64, CarveError> {
    let text = fs.read(path).map_err(|e| io_err(path, &e))?;
    text.trim().parse().map_err(|_| CarveError::Malformed {
        path: path.display().to_string(),
        value: text,
    })
}

/// Hugepage counts per size on a node, KiB to pages.
pub type PageCounts = BTreeMap<u64, u64>;

/// Total of `counts`, MiB.
#[must_use]
pub fn counts_mib(counts: &PageCounts) -> u64 {
    counts.iter().map(|(k, n)| k * n).sum::<u64>() / KIB_PER_MIB
}

fn node_pages(fs: &dyn Sysfs, p: &CarvePaths, node: u32) -> Result<PageCounts, CarveError> {
    let mut pages = PageCounts::new();
    for s in hugepage_sizes_kib(fs, p, node)? {
        pages.insert(s, read_u64(fs, &p.nr_hugepages(node, s))?);
    }
    Ok(pages)
}

fn write_count(fs: &mut dyn Sysfs, path: &Path, count: u64) -> Result<(), CarveError> {
    fs.write(path, &format!("{count}\n"))
        .map_err(|e| io_err(path, &e))
}

/// Reserve `memory_mib` of hugepages on `node`, 1 GiB pages first. The
/// enclave owns every carved hugepage on that node: counts are set, not
/// added. On a shortfall every size is put back as it was.
///
/// # Errors
/// `Ok(Err(reached_mib))` when the node falls short (rolled back); `Err`
/// for I/O.
pub fn reserve_hugepages(
    fs: &mut dyn Sysfs,
    p: &CarvePaths,
    node: u32,
    memory_mib: u64,
) -> Result<Result<PageCounts, u64>, CarveError> {
    let before = node_pages(fs, p, node)?;
    let Some(&smallest) = before.keys().next() else {
        return Ok(Err(0));
    };
    let mut remaining = (memory_mib * KIB_PER_MIB).div_ceil(smallest) * smallest;
    let mut got = PageCounts::new();
    for &s in before.keys().rev() {
        let want = pages_wanted(remaining, s, s == smallest);
        let path = p.nr_hugepages(node, s);
        write_count(fs, &path, want)?;
        let have = read_u64(fs, &path)?.min(want);
        got.insert(s, have);
        remaining = remaining.saturating_sub(have * s);
    }
    if remaining == 0 {
        return Ok(Ok(got));
    }
    let reached = counts_mib(&got);
    for (&s, &n) in &before {
        write_count(fs, &p.nr_hugepages(node, s), n)?;
    }
    Ok(Err(reached))
}

/// What the driver's `ne_cpus` holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pool {
    /// A static pool (empty when none is set).
    Static(CpuSet),
    /// Automatic discovery: no pool to set up.
    Dynamic,
}

/// The pool the driver holds now.
///
/// # Errors
/// [`CarveError::DriverMissing`] without `ne_cpus`; parse errors.
pub fn current_pool(fs: &dyn Sysfs, p: &CarvePaths) -> Result<Pool, CarveError> {
    if !fs.exists(&p.ne_cpus) {
        return Err(CarveError::DriverMissing);
    }
    let text = fs.read(&p.ne_cpus).map_err(|e| io_err(&p.ne_cpus, &e))?;
    if text.trim() == NE_CPUS_DYNAMIC {
        return Ok(Pool::Dynamic);
    }
    parse_cpulist(&text).map(Pool::Static)
}

/// Hand every pool CPU back to the parent.
///
/// # Errors
/// [`CarveError::EnclaveRunning`] on `EPERM`.
pub fn release_pool(fs: &mut dyn Sysfs, p: &CarvePaths) -> Result<(), CarveError> {
    match fs.write(&p.ne_cpus, POOL_RELEASE) {
        Ok(()) => Ok(()),
        // The expected answer: torn down, then the empty list refused.
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => Err(CarveError::EnclaveRunning),
        Err(e) => Err(io_err(&p.ne_cpus, &e)),
    }
}

/// Write the pool; the driver offlines it.
///
/// # Errors
/// [`CarveError::PoolRefused`], [`CarveError::EnclaveRunning`].
pub fn set_pool(fs: &mut dyn Sysfs, p: &CarvePaths, pool: &CpuSet) -> Result<(), CarveError> {
    let text = format_cpulist(pool);
    match fs.write(&p.ne_cpus, &text) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => Err(CarveError::EnclaveRunning),
        Err(e) => Err(CarveError::PoolRefused {
            pool: text,
            reason: e.to_string(),
        }),
    }
}

/// The node a (possibly offline) CPU belongs to: the `cpuN/nodeM` link
/// stays while the CPU is offline.
fn node_of_cpu(fs: &dyn Sysfs, p: &CarvePaths, cpu: u32) -> Option<u32> {
    fs.list(&p.cpu(cpu))
        .ok()?
        .iter()
        .find_map(|n| number_suffix(n, NODE_PREFIX))
}

/// What was carved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allocation {
    /// The node.
    pub node: u32,
    /// The pool (empty with a dynamic driver).
    pub cpus: CpuSet,
    /// Hugepages reserved on the node.
    pub pages: PageCounts,
}

/// What the carve did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allocated {
    /// The pool and memory were already in place this boot.
    Already(Allocation),
    /// Carved now.
    Now(Allocation),
}

fn existing(
    fs: &dyn Sysfs,
    p: &CarvePaths,
    req: &EnclaveRequest,
    pool: &CpuSet,
) -> Result<Option<Allocation>, CarveError> {
    if pool.len() != req.cpus as usize {
        return Ok(None);
    }
    let online = read_cpulist(fs, &p.cpu_dir.join(CPU_ONLINE_FILE))?;
    if pool.iter().any(|c| online.contains(c)) {
        return Ok(None);
    }
    let nodes: BTreeSet<_> = pool.iter().map(|c| node_of_cpu(fs, p, *c)).collect();
    let [Some(node)] = nodes.into_iter().collect::<Vec<_>>()[..] else {
        return Ok(None);
    };
    let pages = node_pages(fs, p, node)?;
    if counts_mib(&pages) < u64::from(req.memory_mib) {
        return Ok(None);
    }
    Ok(Some(Allocation {
        node,
        cpus: pool.clone(),
        pages,
    }))
}

/// Give everything back: the pool's CPUs, and the carved hugepages on the
/// pool's node. No pool: nothing to do.
///
/// # Errors
/// [`CarveError::EnclaveRunning`]; I/O.
pub fn release(fs: &mut dyn Sysfs, p: &CarvePaths) -> Result<(), CarveError> {
    let Pool::Static(pool) = current_pool(fs, p)? else {
        return Ok(());
    };
    if pool.is_empty() {
        return Ok(());
    }
    let nodes: BTreeSet<u32> = pool.iter().filter_map(|c| node_of_cpu(fs, p, *c)).collect();
    release_pool(fs, p)?;
    for node in nodes {
        for s in hugepage_sizes_kib(fs, p, node)? {
            write_count(fs, &p.nr_hugepages(node, s), 0)?;
        }
    }
    Ok(())
}

/// `MemTotal`, MiB.
///
/// # Errors
/// I/O, or no parsable `MemTotal` line.
pub fn mem_total_mib(fs: &dyn Sysfs, p: &CarvePaths) -> Result<u64, CarveError> {
    let text = fs.read(&p.meminfo).map_err(|e| io_err(&p.meminfo, &e))?;
    text.lines()
        .find_map(|l| l.strip_prefix(MEMTOTAL_KEY))
        .and_then(|v| v.trim().strip_suffix(MEMINFO_UNIT))
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|kib| kib / KIB_PER_MIB)
        .ok_or_else(|| CarveError::Malformed {
            path: p.meminfo.display().to_string(),
            value: MEMTOTAL_KEY.to_string(),
        })
}

/// Reserve on the first candidate node that can hold the memory; with a
/// static driver, then write the pool.
fn carve_on_candidates(
    fs: &mut dyn Sysfs,
    p: &CarvePaths,
    plans: Vec<CpuPlan>,
    memory_mib: u64,
    write_pool: bool,
) -> Result<Allocation, CarveError> {
    let mut best_mib = 0;
    for plan in plans {
        let before = node_pages(fs, p, plan.node)?;
        let pages = match reserve_hugepages(fs, p, plan.node, memory_mib)? {
            Ok(pages) => pages,
            Err(reached) => {
                best_mib = best_mib.max(reached);
                continue;
            }
        };
        if !write_pool {
            return Ok(Allocation {
                node: plan.node,
                cpus: CpuSet::new(),
                pages,
            });
        }
        if let Err(e) = set_pool(fs, p, &plan.cpus) {
            for (&s, &n) in &before {
                // Best effort: the refusal is the error worth reporting.
                let _ = write_count(fs, &p.nr_hugepages(plan.node, s), n);
            }
            return Err(e);
        }
        return Ok(Allocation {
            node: plan.node,
            cpus: plan.cpus,
            pages,
        });
    }
    Err(CarveError::InsufficientHugepages {
        memory_mib,
        best_mib,
    })
}

/// Carve `req` out of the parent: validate, plan, hugepages, pool.
///
/// # Errors
/// [`CarveError`]; on failure nothing new stays reserved, and a refused
/// request leaves an existing pool alone.
pub fn allocate(
    fs: &mut dyn Sysfs,
    p: &CarvePaths,
    req: &EnclaveRequest,
) -> Result<Allocated, CarveError> {
    let pool = current_pool(fs, p)?;
    let mut topology = read_topology(fs, p)?;
    validate(req, topology.threads_per_core(), mem_total_mib(fs, p)?)?;
    let memory_mib = u64::from(req.memory_mib);
    let Pool::Static(pool) = pool else {
        let plans = candidate_plans(&topology, req.cpus);
        for plan in &plans {
            let pages = node_pages(fs, p, plan.node)?;
            if counts_mib(&pages) >= memory_mib {
                return Ok(Allocated::Already(Allocation {
                    node: plan.node,
                    cpus: CpuSet::new(),
                    pages,
                }));
            }
        }
        if plans.is_empty() {
            return Err(CarveError::NotEnoughCores(req.cpus));
        }
        return carve_on_candidates(fs, p, plans, memory_mib, false).map(Allocated::Now);
    };
    if !pool.is_empty() {
        if let Some(a) = existing(fs, p, req, &pool)? {
            return Ok(Allocated::Already(a));
        }
        release(fs, p)?;
        topology = read_topology(fs, p)?;
    }
    let plans = candidate_plans(&topology, req.cpus);
    if plans.is_empty() {
        return Err(CarveError::NotEnoughCores(req.cpus));
    }
    carve_on_candidates(fs, p, plans, memory_mib, true).map(Allocated::Now)
}

/// How long to wait for the device.
#[derive(Debug, Clone, Copy)]
pub struct DeviceWait {
    /// Between two looks.
    pub poll: Duration,
    /// Total time allowed.
    pub deadline: Duration,
}

impl DeviceWait {
    /// The policy on a real guest.
    #[must_use]
    pub fn system() -> Self {
        Self {
            poll: Duration::from_millis(DEVICE_POLL_MILLIS),
            deadline: Duration::from_secs(DEVICE_WAIT_SECS),
        }
    }
}

/// Wait, bounded, for `/dev/nitro_enclaves`.
///
/// # Errors
/// [`CarveError::DeviceMissing`] after the deadline.
pub fn wait_for_device(
    fs: &dyn Sysfs,
    p: &CarvePaths,
    clock: &mut dyn Clock,
    wait: &DeviceWait,
    log: &mut Logger,
) -> Result<(), CarveError> {
    let mut logged = false;
    while !fs.exists(&p.device) {
        if clock.elapsed() + wait.poll > wait.deadline {
            return Err(CarveError::DeviceMissing);
        }
        if !logged {
            log.info(&format!("enclave: waiting for {NE_DEVICE_PATH}"));
            logged = true;
        }
        clock.sleep(wait.poll);
    }
    Ok(())
}

/// What `enclave` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not on EC2, or not an installed boot: nothing read or written.
    Skipped(Gate),
    /// No enclave request: this class has no enclave.
    NoRequest,
    /// Carved, or found carved.
    Carved(Allocated),
}

/// Everything `enclave` reads and writes, injected.
pub struct CarveEnv<'a> {
    /// Where the guest is.
    pub host: &'a Host,
    /// `/oem`, holding the request.
    pub oem_dir: &'a Path,
    /// The run-time markers.
    pub markers: &'a Markers,
    /// The host's files.
    pub fs: &'a mut dyn Sysfs,
    /// Their paths.
    pub paths: &'a CarvePaths,
    /// The clock for the device wait.
    pub clock: &'a mut dyn Clock,
    /// The device wait.
    pub wait: DeviceWait,
}

fn carve(env: &mut CarveEnv<'_>, log: &mut Logger) -> Result<Outcome, CarveError> {
    let Some(req) = read_request(env.oem_dir)? else {
        log.info("enclave: no enclave request, nothing to carve");
        return Ok(Outcome::NoRequest);
    };
    let boot_id = ec2::boot_id(&env.host.boot_id).ok_or(CarveError::NoBootId)?;
    wait_for_device(&*env.fs, env.paths, env.clock, &env.wait, log)?;
    let allocated = allocate(env.fs, env.paths, &req)?;
    env.markers
        .write_carved(&boot_id)
        .map_err(|e| io_err(env.markers.dir(), &e))?;
    let (verb, a) = match &allocated {
        Allocated::Already(a) => ("already carved", a),
        Allocated::Now(a) => ("carved", a),
    };
    let pages: Vec<String> = a
        .pages
        .iter()
        .map(|(kib, n)| format!("{n}x{}MiB", kib / KIB_PER_MIB))
        .collect();
    log.info(&format!(
        "enclave: {verb}: node {} cpus [{}] hugepages {}",
        a.node,
        format_cpulist(&a.cpus),
        pages.join(",")
    ));
    Ok(Outcome::Carved(allocated))
}

/// The whole `enclave` command with every input injected. A refusal is
/// logged at error level with its reason word and recorded in the refused
/// marker.
///
/// # Errors
/// [`CarveError`].
pub fn run_with(env: &mut CarveEnv<'_>, log: &mut Logger) -> Result<Outcome, CarveError> {
    let g = ec2::gate(env.host);
    if g != Gate::Act {
        log.info(&format!("enclave: {g:?}, nothing to do"));
        return Ok(Outcome::Skipped(g));
    }
    carve(env, log).inspect_err(|e| {
        let reason = e.reason();
        log.error(&format!("enclave: refused, reason={reason}: {e}"));
        if let Err(w) = env.markers.write_refused(reason) {
            log.error(&format!("enclave: recording the refusal: {w}"));
        }
    })
}

/// The `enclave` command on a real guest.
///
/// # Errors
/// As [`run_with`].
pub fn run(log: &mut Logger) -> Result<Outcome, CarveError> {
    let markers = Markers::system();
    let paths = CarvePaths::system();
    let mut env = CarveEnv {
        host: &Host::system(),
        oem_dir: Path::new(OEM_DIR),
        markers: &markers,
        fs: &mut RealSysfs,
        paths: &paths,
        clock: &mut SystemClock::default(),
        wait: DeviceWait::system(),
    };
    run_with(&mut env, log)
}

#[cfg(test)]
#[path = "carve_tests.rs"]
mod carve_tests;
