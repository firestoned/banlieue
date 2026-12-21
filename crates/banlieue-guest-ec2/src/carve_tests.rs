// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `carve.rs`, over a fake host that behaves like the
//! `nitro_enclaves` driver and hugetlb did in the phase 0 runs (a KVM guest
//! with the real driver, then enclave-enabled instances on both arches):
//! the pool is refused for the driver's reasons, a pool CPU goes offline and
//! loses its topology directory, a newline tears the pool down and then
//! returns `EINVAL`, a zero-length write does nothing, `EPERM` while an
//! enclave runs, and a hugepage count is capped by what the node can give.

#[cfg(test)]
mod tests {
    use crate::carve::*;
    use crate::clock::VirtualClock;
    use crate::ec2::ACTIVE_MODE_FILE;
    use crate::markers::Markers;
    use crate::request::{EnclaveRequest, REQUEST_FILE_NAME};
    use crate::test_support::{BOOT_ID, FakeHost, captured, quiet};
    use std::collections::{BTreeMap, BTreeSet};
    use std::io;
    use std::path::{Path, PathBuf};

    const KIB_2M: u64 = 2048;
    const KIB_32M: u64 = 32_768;
    const KIB_1G: u64 = 1_048_576;
    const KIB_64K: u64 = 64;
    /// A c6a.xlarge-like `MemTotal`: 7,920,984 kB, measured.
    const MEM_TOTAL_KIB: u64 = 7_920_984;

    /// A guest's CPU, node, hugepage and meminfo files, with the driver.
    struct FakeSysfs {
        root: PathBuf,
        /// cpu -> (node, siblings), for every present CPU.
        present: BTreeMap<u32, (u32, CpuSet)>,
        online: CpuSet,
        pool: String,
        dynamic: bool,
        driver_loaded: bool,
        device: bool,
        enclave_running: bool,
        /// The driver refuses every pool (`EINVAL`), as after a race.
        refuse_pool: bool,
        mem_total_kib: u64,
        /// (node, size) -> (count, capacity).
        pages: BTreeMap<(u32, u64), (u64, u64)>,
        writes: Vec<(String, String)>,
    }

    impl FakeSysfs {
        /// `nodes` NUMA nodes, `cores` cores per node, `tpc` threads per
        /// core; CPU IDs numbered like EC2 x86 (all first threads, then all
        /// second threads), so cpu0's sibling is `nodes*cores`. Ample 2 MiB
        /// pages, no 1 GiB page available (the KVM worst case).
        fn new(nodes: u32, cores: u32, tpc: u32) -> Self {
            let total_cores = nodes * cores;
            let mut present = BTreeMap::new();
            for core in 0..total_cores {
                let node = core / cores;
                let sibs: CpuSet = (0..tpc).map(|t| core + t * total_cores).collect();
                for &c in &sibs {
                    present.insert(c, (node, sibs.clone()));
                }
            }
            let mut pages = BTreeMap::new();
            for n in 0..nodes {
                pages.insert((n, KIB_2M), (0, 4096));
                pages.insert((n, KIB_1G), (0, 0));
            }
            Self {
                root: PathBuf::from("/fake"),
                online: present.keys().copied().collect(),
                present,
                pool: String::new(),
                dynamic: false,
                driver_loaded: true,
                device: true,
                enclave_running: false,
                refuse_pool: false,
                mem_total_kib: MEM_TOTAL_KIB,
                pages,
                writes: Vec::new(),
            }
        }

        fn paths(&self) -> CarvePaths {
            CarvePaths::under(&self.root)
        }

        fn rel(&self, path: &Path) -> Vec<String> {
            path.strip_prefix(&self.root)
                .expect("under root")
                .iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect()
        }

        fn topology(&self) -> Topology {
            let mut cpus = BTreeMap::new();
            for c in &self.online {
                let (node, sibs) = &self.present[c];
                let siblings = sibs
                    .iter()
                    .copied()
                    .filter(|s| self.online.contains(s))
                    .collect();
                cpus.insert(
                    *c,
                    Cpu {
                        node: *node,
                        siblings,
                    },
                );
            }
            Topology { cpus }
        }

        fn nf() -> io::Error {
            io::Error::from(io::ErrorKind::NotFound)
        }

        fn num(s: &str, prefix: &str) -> io::Result<u32> {
            s.trim_start_matches(prefix).parse().map_err(|_| Self::nf())
        }

        fn kib(size: &str) -> io::Result<u64> {
            size.trim_start_matches("hugepages-")
                .trim_end_matches("kB")
                .parse()
                .map_err(|_| Self::nf())
        }

        fn ne_write(&mut self, value: &str) -> io::Result<()> {
            if value.is_empty() {
                return Ok(());
            }
            if self.refuse_pool && value != POOL_RELEASE {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            if self.enclave_running {
                return Err(io::Error::from_raw_os_error(libc::EPERM));
            }
            if let Ok(old) = parse_cpulist(&self.pool) {
                self.online.extend(old);
            }
            self.pool.clear();
            self.dynamic = false;
            let einval = || io::Error::from_raw_os_error(libc::EINVAL);
            let set = parse_cpulist(value).map_err(|_| einval())?;
            driver_accepts(&self.topology(), &set).map_err(|_| einval())?;
            for c in &set {
                self.online.remove(c);
            }
            self.pool = value.trim().to_string();
            Ok(())
        }
    }

    impl Sysfs for FakeSysfs {
        fn read(&self, path: &Path) -> io::Result<String> {
            let r = self.rel(path);
            let r: Vec<&str> = r.iter().map(String::as_str).collect();
            match r[..] {
                ["sys", "module", "nitro_enclaves", "parameters", "ne_cpus"]
                    if self.driver_loaded =>
                {
                    if self.dynamic {
                        return Ok("dynamic\n".to_string());
                    }
                    Ok(format!("{}\n", self.pool))
                }
                ["proc", "meminfo"] => Ok(format!(
                    "MemTotal:       {} kB\nMemFree:        1000 kB\n",
                    self.mem_total_kib
                )),
                ["sys", "devices", "system", "cpu", "online"] => {
                    Ok(format!("{}\n", format_cpulist(&self.online)))
                }
                [
                    "sys",
                    "devices",
                    "system",
                    "cpu",
                    cpu,
                    "topology",
                    "thread_siblings_list",
                ] => {
                    let c = Self::num(cpu, "cpu")?;
                    if !self.online.contains(&c) {
                        return Err(Self::nf());
                    }
                    let sibs = self.topology().cpus[&c].siblings.clone();
                    Ok(format!("{}\n", format_cpulist(&sibs)))
                }
                ["sys", "devices", "system", "node", node, "cpulist"] => {
                    let n = Self::num(node, "node")?;
                    let set: CpuSet = self
                        .online
                        .iter()
                        .copied()
                        .filter(|c| self.present[c].0 == n)
                        .collect();
                    Ok(format!("{}\n", format_cpulist(&set)))
                }
                [
                    "sys",
                    "devices",
                    "system",
                    "node",
                    node,
                    "hugepages",
                    size,
                    "nr_hugepages",
                ] => {
                    let key = (Self::num(node, "node")?, Self::kib(size)?);
                    let (count, _) = self.pages.get(&key).ok_or_else(Self::nf)?;
                    Ok(format!("{count}\n"))
                }
                _ => Err(Self::nf()),
            }
        }

        fn write(&mut self, path: &Path, value: &str) -> io::Result<()> {
            let r = self.rel(path).join("/");
            self.writes.push((r.clone(), value.to_string()));
            if r == "sys/module/nitro_enclaves/parameters/ne_cpus" && self.driver_loaded {
                return self.ne_write(value);
            }
            let parts: Vec<&str> = r.split('/').collect();
            if let [
                "sys",
                "devices",
                "system",
                "node",
                node,
                "hugepages",
                size,
                "nr_hugepages",
            ] = parts[..]
            {
                let key = (Self::num(node, "node")?, Self::kib(size)?);
                let want: u64 = value
                    .trim()
                    .parse()
                    .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
                let entry = self.pages.get_mut(&key).ok_or_else(Self::nf)?;
                entry.0 = want.min(entry.1);
                return Ok(());
            }
            Err(Self::nf())
        }

        fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
            let r = self.rel(dir);
            let r: Vec<&str> = r.iter().map(String::as_str).collect();
            match r[..] {
                ["sys", "devices", "system", "node"] => {
                    let nodes: BTreeSet<u32> = self.present.values().map(|(n, _)| *n).collect();
                    Ok(nodes
                        .iter()
                        .map(|n| format!("node{n}"))
                        .chain(["online".into()])
                        .collect())
                }
                ["sys", "devices", "system", "node", node, "hugepages"] => {
                    let n = Self::num(node, "node")?;
                    Ok(self
                        .pages
                        .keys()
                        .filter(|(pn, _)| *pn == n)
                        .map(|(_, k)| format!("hugepages-{k}kB"))
                        .collect())
                }
                ["sys", "devices", "system", "cpu", cpu] => {
                    let c = Self::num(cpu, "cpu")?;
                    let (node, _) = self.present.get(&c).ok_or_else(Self::nf)?;
                    let mut names = vec!["online".to_string(), format!("node{node}")];
                    if self.online.contains(&c) {
                        names.push("topology".into());
                    }
                    Ok(names)
                }
                _ => Err(Self::nf()),
            }
        }

        fn exists(&self, path: &Path) -> bool {
            if self.rel(path) == ["dev", "nitro_enclaves"] {
                return self.device;
            }
            self.read(path).is_ok() || self.list(path).is_ok()
        }
    }

    fn set(ids: &[u32]) -> CpuSet {
        ids.iter().copied().collect()
    }

    fn req(cpus: u32, memory_mib: u32) -> EnclaveRequest {
        EnclaveRequest {
            cpus,
            memory_mib,
            image_sha256: None,
        }
    }

    fn now(out: Allocated) -> Allocation {
        match out {
            Allocated::Now(a) => a,
            other => panic!("{other:?}"),
        }
    }

    // ------------------------------------------------------------ cpulists

    #[test]
    fn cpulists_round_trip_compactly() {
        let s = parse_cpulist("3,1,2,5-7,4\n").expect("parse");
        assert_eq!(s, set(&[1, 2, 3, 4, 5, 6, 7]));
        assert_eq!(format_cpulist(&s), "1-7");
        assert_eq!(format_cpulist(&set(&[2, 3, 8, 10, 11])), "2-3,8,10-11");
        assert!(parse_cpulist("").expect("empty").is_empty());
        assert!(parse_cpulist("5-3").is_err());
        assert!(parse_cpulist("abc").is_err());
    }

    #[test]
    fn a_large_pool_fits_the_driver_buffer_as_ranges() {
        let big: CpuSet = (1..192).collect();
        assert!(format_cpulist(&big).len() <= NE_CPUS_MAX_LEN);
    }

    // ------------------------------------------------------------ the fake refuses what the driver refused live

    #[test]
    fn the_fake_driver_refuses_what_the_real_one_refused() {
        let fake = FakeSysfs::new(2, 2, 2);
        let t = fake.topology();
        assert_eq!(
            driver_accepts(&t, &set(&[0, 4])),
            Err(PoolRefusal::BootCore(0))
        );
        assert_eq!(
            driver_accepts(&t, &set(&[4])),
            Err(PoolRefusal::BootCore(4))
        );
        assert_eq!(
            driver_accepts(&t, &set(&[1])),
            Err(PoolRefusal::PartialCore(5))
        );
        assert_eq!(
            driver_accepts(&t, &set(&[1, 5, 2, 6])),
            Err(PoolRefusal::DifferentNodes)
        );
        assert_eq!(driver_accepts(&t, &set(&[])), Err(PoolRefusal::Empty));
        assert_eq!(driver_accepts(&t, &set(&[1, 5])), Ok(()));
        let mut offline = t.clone();
        offline.cpus.remove(&1);
        assert_eq!(
            driver_accepts(&offline, &set(&[1, 5])),
            Err(PoolRefusal::Offline(1))
        );
    }

    #[test]
    fn a_zero_length_write_is_ignored_and_a_newline_releases_with_einval() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        let p = fake.paths();
        set_pool(&mut fake, &p, &set(&[1, 5])).expect("set");
        assert!(!fake.online.contains(&1));
        fake.write(&p.ne_cpus, "").expect("no-op");
        assert_eq!(fake.pool, "1,5");
        let e = fake.write(&p.ne_cpus, POOL_RELEASE).expect_err("EINVAL");
        assert_eq!(e.raw_os_error(), Some(libc::EINVAL));
        assert!(fake.online.contains(&1) && fake.pool.is_empty());
    }

    // ------------------------------------------------------------ planning and validation

    #[test]
    fn the_smallest_x86_enclave_takes_one_whole_core_never_cpu0s() {
        let fake = FakeSysfs::new(1, 4, 2);
        assert_eq!(
            candidate_plans(&fake.topology(), 2),
            vec![CpuPlan {
                node: 0,
                cpus: set(&[1, 5])
            }]
        );
    }

    #[test]
    fn graviton_has_one_thread_per_core_so_one_vcpu_is_whole() {
        let fake = FakeSysfs::new(1, 2, 1);
        let t = fake.topology();
        assert_eq!(t.threads_per_core(), 1);
        assert_eq!(
            candidate_plans(&t, 1),
            vec![CpuPlan {
                node: 0,
                cpus: set(&[1])
            }]
        );
        assert!(
            candidate_plans(&t, 2).is_empty(),
            "the parent keeps cpu0's core"
        );
    }

    #[test]
    fn an_odd_count_on_smt_is_refused_before_anything_is_written() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        let p = fake.paths();
        let e = allocate(&mut fake, &p, &req(3, 512)).expect_err("refused");
        assert_eq!(
            e,
            CarveError::NotWholeCores {
                cpus: 3,
                threads_per_core: 2
            }
        );
        assert_eq!(e.reason(), "NotWholeCores");
        assert!(fake.writes.is_empty());
    }

    #[test]
    fn the_parent_keeps_a_gib_of_memtotal() {
        // 7,735 MiB MemTotal: 6,710 leaves 1,025; 6,712 leaves 1,023.
        let total = MEM_TOTAL_KIB / KIB_PER_MIB;
        assert_eq!(validate(&req(2, 6710), 2, total), Ok(()));
        assert_eq!(
            validate(&req(2, 6712), 2, total),
            Err(CarveError::ParentMemoryFloor {
                memory_mib: 6712,
                total_mib: total
            })
        );
        let mut fake = FakeSysfs::new(1, 4, 2);
        let p = fake.paths();
        let e = allocate(&mut fake, &p, &req(2, 6712)).expect_err("floor");
        assert_eq!(e.reason(), "ParentMemoryFloor");
        assert!(fake.writes.is_empty(), "refused before any write");
    }

    #[test]
    fn a_request_bigger_than_a_node_minus_cpu0s_core_has_no_plan_there() {
        let fake = FakeSysfs::new(2, 2, 2);
        assert_eq!(
            candidate_plans(&fake.topology(), 4),
            vec![CpuPlan {
                node: 1,
                cpus: set(&[2, 3, 6, 7])
            }]
        );
        assert!(candidate_plans(&fake.topology(), 6).is_empty());
        let mut fake = FakeSysfs::new(1, 2, 2);
        let p = fake.paths();
        assert_eq!(
            allocate(&mut fake, &p, &req(4, 512)),
            Err(CarveError::NotEnoughCores(4))
        );
    }

    #[test]
    fn every_plan_is_accepted_by_the_driver_model() {
        for (nodes, cores, tpc) in [(1, 4, 2), (2, 24, 2), (1, 16, 1), (2, 2, 2)] {
            let fake = FakeSysfs::new(nodes, cores, tpc);
            let t = fake.topology();
            for cpus in (tpc..=nodes * cores * tpc).step_by(tpc as usize) {
                for plan in candidate_plans(&t, cpus) {
                    assert_eq!(
                        driver_accepts(&t, &plan.cpus),
                        Ok(()),
                        "{nodes}x{cores}x{tpc} {cpus}"
                    );
                    assert_eq!(plan.cpus.len(), cpus as usize);
                }
            }
        }
    }

    // ------------------------------------------------------------ hugepages

    #[test]
    fn only_1g_and_2m_pages_are_carved_never_64k_or_32m() {
        let mut fake = FakeSysfs::new(1, 4, 1);
        fake.pages.insert((0, KIB_64K), (0, 100_000));
        fake.pages.insert((0, KIB_32M), (0, 100_000));
        let p = fake.paths();
        assert_eq!(
            hugepage_sizes_kib(&fake, &p, 0).expect("sizes"),
            vec![KIB_1G, KIB_2M]
        );
        let a = now(allocate(&mut fake, &p, &req(1, 512)).expect("carve"));
        assert_eq!(a.pages, BTreeMap::from([(KIB_1G, 0), (KIB_2M, 256)]));
        assert_eq!(
            fake.pages[&(0, KIB_32M)].0,
            0,
            "the 32 MiB pool is never written"
        );
        assert!(
            !fake
                .writes
                .iter()
                .any(|(path, _)| path.contains("32768kB") || path.contains("64kB"))
        );
    }

    #[test]
    fn pages_wanted_fills_with_large_pages_and_rounds_up_the_smallest() {
        assert_eq!(pages_wanted(3 * KIB_1G + KIB_2M, KIB_1G, false), 3);
        assert_eq!(pages_wanted(KIB_2M + 1, KIB_2M, true), 2);
    }

    #[test]
    fn one_gib_pages_are_preferred_where_the_memory_fits() {
        // Measured on c6a.xlarge: 2,048 MiB took 2 x 1G; 4,096 MiB with
        // three 1G available took 3 x 1G + 512 x 2M.
        let mut fake = FakeSysfs::new(1, 4, 2);
        fake.pages.insert((0, KIB_1G), (0, 3));
        let p = fake.paths();
        let a = now(allocate(&mut fake, &p, &req(2, 2048)).expect("2 GiB"));
        assert_eq!(a.pages, BTreeMap::from([(KIB_1G, 2), (KIB_2M, 0)]));
        let mut fake = FakeSysfs::new(1, 4, 2);
        fake.pages.insert((0, KIB_1G), (0, 3));
        let a = now(allocate(&mut fake, &p, &req(2, 4096)).expect("4 GiB"));
        assert_eq!(a.pages, BTreeMap::from([(KIB_1G, 3), (KIB_2M, 512)]));
        let mut fake = FakeSysfs::new(1, 4, 2);
        fake.pages.insert((0, KIB_1G), (0, 3));
        let a = now(allocate(&mut fake, &p, &req(2, 512)).expect("512 MiB"));
        assert_eq!(
            a.pages,
            BTreeMap::from([(KIB_1G, 0), (KIB_2M, 256)]),
            "no 1G page wasted on 512 MiB"
        );
    }

    #[test]
    fn when_1g_pages_fail_at_runtime_2m_pages_make_up_the_rest() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        let p = fake.paths();
        let a = now(allocate(&mut fake, &p, &req(2, 2048)).expect("allocate"));
        assert_eq!(a.pages, BTreeMap::from([(KIB_1G, 0), (KIB_2M, 1024)]));
        assert_eq!(fake.pool, "1,5");
    }

    #[test]
    fn a_memory_shortfall_rolls_back_and_never_touches_the_cpus() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        fake.pages.insert((0, KIB_2M), (0, 100));
        let p = fake.paths();
        let e = allocate(&mut fake, &p, &req(2, 512)).expect_err("short");
        assert_eq!(
            e,
            CarveError::InsufficientHugepages {
                memory_mib: 512,
                best_mib: 200
            }
        );
        assert_eq!(e.reason(), "InsufficientHugepages");
        assert_eq!(fake.pages[&(0, KIB_2M)].0, 0);
        assert!(fake.pool.is_empty());
        assert!(
            !fake
                .writes
                .iter()
                .any(|(path, _)| path.ends_with("ne_cpus"))
        );
    }

    #[test]
    fn a_short_node_falls_through_to_the_next_node() {
        let mut fake = FakeSysfs::new(2, 4, 2);
        fake.pages.insert((0, KIB_2M), (0, 10));
        let p = fake.paths();
        let a = now(allocate(&mut fake, &p, &req(2, 512)).expect("ok"));
        assert_eq!(a.node, 1);
        assert_eq!(fake.pages[&(0, KIB_2M)].0, 0, "node 0 rolled back");
    }

    // ------------------------------------------------------------ idempotence and the driver

    #[test]
    fn a_second_run_in_the_same_boot_changes_nothing() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        let p = fake.paths();
        let first = now(allocate(&mut fake, &p, &req(2, 512)).expect("1"));
        let writes = fake.writes.len();
        let again = allocate(&mut fake, &p, &req(2, 512)).expect("2");
        assert_eq!(again, Allocated::Already(first));
        assert_eq!(fake.writes.len(), writes, "no write on the second run");
        fake.enclave_running = true;
        assert!(
            matches!(
                allocate(&mut fake, &p, &req(2, 512)),
                Ok(Allocated::Already(_))
            ),
            "a rerun while the enclave runs touches nothing"
        );
    }

    #[test]
    fn a_different_request_releases_the_old_pool_and_replans() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        let p = fake.paths();
        allocate(&mut fake, &p, &req(2, 512)).expect("1");
        let a = now(allocate(&mut fake, &p, &req(4, 512)).expect("2"));
        assert_eq!(a.cpus, set(&[1, 2, 5, 6]));
        assert_eq!(fake.online, set(&[0, 3, 4, 7]));
    }

    #[test]
    fn moving_the_pool_to_another_node_frees_the_old_nodes_hugepages() {
        let mut fake = FakeSysfs::new(2, 2, 2);
        let p = fake.paths();
        allocate(&mut fake, &p, &req(2, 512)).expect("node 0");
        let a = now(allocate(&mut fake, &p, &req(4, 512)).expect("node 1"));
        assert_eq!(a.node, 1);
        assert_eq!(fake.pages[&(0, KIB_2M)].0, 0, "node 0 pages leaked");
    }

    #[test]
    fn a_refused_request_leaves_the_existing_pool_alone() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        let p = fake.paths();
        allocate(&mut fake, &p, &req(2, 512)).expect("1");
        let before = fake.writes.len();
        let e = allocate(&mut fake, &p, &req(3, 512)).expect_err("odd");
        assert!(matches!(e, CarveError::NotWholeCores { .. }));
        assert_eq!(fake.pool, "1,5");
        assert_eq!(fake.writes.len(), before, "nothing written");
    }

    #[test]
    fn a_refused_pool_restores_the_nodes_previous_hugepages() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        fake.pages.insert((0, KIB_2M), (10, 4096));
        fake.pages.insert((0, KIB_1G), (1, 2));
        fake.refuse_pool = true;
        let p = fake.paths();
        let e = allocate(&mut fake, &p, &req(2, 512)).expect_err("refused");
        assert!(matches!(e, CarveError::PoolRefused { .. }), "{e:?}");
        assert_eq!(e.reason(), "PoolRefused");
        assert_eq!(
            fake.pages[&(0, KIB_2M)].0,
            10,
            "pre-existing 2 MiB pages kept"
        );
        assert_eq!(
            fake.pages[&(0, KIB_1G)].0,
            1,
            "pre-existing 1 GiB page kept"
        );
        assert!(fake.pool.is_empty());
    }

    #[test]
    fn a_running_enclave_blocks_a_change() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        let p = fake.paths();
        allocate(&mut fake, &p, &req(2, 512)).expect("1");
        fake.enclave_running = true;
        let e = allocate(&mut fake, &p, &req(4, 512)).expect_err("EPERM");
        assert_eq!(e, CarveError::EnclaveRunning);
        assert_eq!(e.reason(), "EnclaveRunning");
    }

    #[test]
    fn a_pool_cpu_onlined_by_hand_is_drift_and_is_redone() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        let p = fake.paths();
        allocate(&mut fake, &p, &req(2, 512)).expect("1");
        fake.online.insert(1);
        assert!(matches!(
            allocate(&mut fake, &p, &req(2, 512)),
            Ok(Allocated::Now(_))
        ));
        assert!(!fake.online.contains(&1));
    }

    #[test]
    fn without_the_driver_nothing_is_written() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        fake.driver_loaded = false;
        let p = fake.paths();
        assert_eq!(
            allocate(&mut fake, &p, &req(2, 512)),
            Err(CarveError::DriverMissing)
        );
        assert!(fake.writes.is_empty());
    }

    #[test]
    fn release_frees_the_cpus_and_the_nodes_hugepages() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        let p = fake.paths();
        allocate(&mut fake, &p, &req(2, 512)).expect("1");
        release(&mut fake, &p).expect("release");
        assert!(fake.pool.is_empty());
        assert_eq!(fake.online.len(), 8);
        assert_eq!(fake.pages[&(0, KIB_2M)].0, 0);
    }

    #[test]
    fn a_dynamic_driver_gets_hugepages_and_no_pool() {
        let mut fake = FakeSysfs::new(1, 4, 2);
        fake.dynamic = true;
        let p = fake.paths();
        assert_eq!(current_pool(&fake, &p), Ok(Pool::Dynamic));
        let a = now(allocate(&mut fake, &p, &req(2, 512)).expect("carve"));
        assert!(a.cpus.is_empty());
        assert_eq!(a.pages[&KIB_2M], 256);
        assert!(
            !fake
                .writes
                .iter()
                .any(|(path, _)| path.ends_with("ne_cpus"))
        );
        assert_eq!(fake.online.len(), 8, "no CPU offlined");
        let writes = fake.writes.len();
        assert!(matches!(
            allocate(&mut fake, &p, &req(2, 512)),
            Ok(Allocated::Already(_))
        ));
        assert_eq!(fake.writes.len(), writes);
    }

    #[test]
    fn memtotal_is_read_in_mib() {
        let fake = FakeSysfs::new(1, 4, 2);
        assert_eq!(
            mem_total_mib(&fake, &fake.paths()),
            Ok(MEM_TOTAL_KIB / KIB_PER_MIB)
        );
    }

    // ------------------------------------------------------------ the command

    struct Rig {
        g: FakeHost,
        fake: FakeSysfs,
        markers_root: tempfile::TempDir,
    }

    impl Rig {
        fn new(request: Option<&str>) -> Self {
            let g = FakeHost::active();
            if let Some(body) = request {
                std::fs::write(g.oem_dir.join(REQUEST_FILE_NAME), body).expect("request");
            }
            Self {
                g,
                fake: FakeSysfs::new(1, 4, 2),
                markers_root: tempfile::tempdir().expect("run dir"),
            }
        }

        fn markers(&self) -> Markers {
            Markers::at(self.markers_root.path())
        }

        fn run(
            &mut self,
            clock: &mut VirtualClock,
            log: &mut crate::kmsg::Logger,
        ) -> Result<Outcome, CarveError> {
            let markers = self.markers();
            let paths = self.fake.paths();
            let mut env = CarveEnv {
                host: &self.g.host,
                oem_dir: &self.g.oem_dir,
                markers: &markers,
                fs: &mut self.fake,
                paths: &paths,
                clock,
                wait: DeviceWait::system(),
            };
            run_with(&mut env, log)
        }
    }

    #[test]
    fn without_a_request_the_command_does_nothing() {
        let mut rig = Rig::new(None);
        let out = rig
            .run(&mut VirtualClock::default(), &mut quiet())
            .expect("no-op");
        assert_eq!(out, Outcome::NoRequest);
        assert!(rig.fake.writes.is_empty());
        assert!(!rig.markers().carved_on(BOOT_ID));
    }

    #[test]
    fn off_ec2_the_command_does_nothing_even_with_a_request() {
        let mut rig = Rig::new(Some("cpus=2\nmemoryMiB=512\n"));
        rig.g = FakeHost::new(false, Some(ACTIVE_MODE_FILE));
        std::fs::write(
            rig.g.oem_dir.join(REQUEST_FILE_NAME),
            "cpus=2\nmemoryMiB=512\n",
        )
        .expect("req");
        let out = rig
            .run(&mut VirtualClock::default(), &mut quiet())
            .expect("no-op");
        assert_eq!(out, Outcome::Skipped(crate::ec2::Gate::NotEc2));
        assert!(rig.fake.writes.is_empty());
    }

    #[test]
    fn a_request_carves_and_records_this_boot() {
        let mut rig = Rig::new(Some("cpus=2\r\nmemoryMiB=512\r\n"));
        let (mut log, sink) = captured();
        let out = rig
            .run(&mut VirtualClock::default(), &mut log)
            .expect("carve");
        assert!(matches!(out, Outcome::Carved(Allocated::Now(_))));
        assert!(rig.markers().carved_on(BOOT_ID));
        assert_eq!(rig.markers().refused(), None);
        assert!(
            sink.text().contains("enclave: carved: node 0 cpus [1,5]"),
            "{}",
            sink.text()
        );
        let again = rig
            .run(&mut VirtualClock::default(), &mut quiet())
            .expect("rerun");
        assert!(matches!(again, Outcome::Carved(Allocated::Already(_))));
    }

    #[test]
    fn a_refusal_is_on_the_console_with_its_reason_and_recorded() {
        let mut rig = Rig::new(Some("cpus=3\nmemoryMiB=512\n"));
        let (mut log, sink) = captured();
        let e = rig
            .run(&mut VirtualClock::default(), &mut log)
            .expect_err("odd");
        assert_eq!(e.reason(), "NotWholeCores");
        assert!(
            sink.text()
                .starts_with("<3>banlieue-ec2-guest: enclave: refused, reason=NotWholeCores: "),
            "{}",
            sink.text()
        );
        assert_eq!(rig.markers().refused().as_deref(), Some("NotWholeCores"));
        assert!(!rig.markers().carved_on(BOOT_ID));
    }

    #[test]
    fn a_damaged_request_is_refused_as_bad_request() {
        let mut rig = Rig::new(Some("cpus=2\nmemoryMiB=512\ndebug=1\n"));
        let e = rig
            .run(&mut VirtualClock::default(), &mut quiet())
            .expect_err("bad");
        assert_eq!(e.reason(), "BadRequest");
        assert_eq!(rig.markers().refused().as_deref(), Some("BadRequest"));
        assert!(rig.fake.writes.is_empty());
    }

    #[test]
    fn a_missing_device_is_waited_for_then_refused() {
        let mut rig = Rig::new(Some("cpus=2\nmemoryMiB=512\n"));
        rig.fake.device = false;
        let mut clock = VirtualClock::default();
        let e = rig.run(&mut clock, &mut quiet()).expect_err("no device");
        assert_eq!(e, CarveError::DeviceMissing);
        assert_eq!(rig.markers().refused().as_deref(), Some("DeviceMissing"));
        assert!(clock.now <= std::time::Duration::from_secs(DEVICE_WAIT_SECS));
        assert!(
            clock.now + std::time::Duration::from_millis(DEVICE_POLL_MILLIS)
                > std::time::Duration::from_secs(DEVICE_WAIT_SECS)
        );
        assert!(rig.fake.writes.is_empty());
    }

    #[test]
    fn every_reason_is_one_word() {
        let all = [
            CarveError::NoBootId,
            CarveError::DeviceMissing,
            CarveError::DriverMissing,
            CarveError::NotEnoughCores(2),
            CarveError::EnclaveRunning,
            CarveError::Io {
                path: "p".into(),
                message: "m".into(),
            },
        ];
        for e in all {
            let r = e.reason();
            assert!(
                !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphanumeric()),
                "{r}"
            );
        }
    }
}
