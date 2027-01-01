// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `launch.rs`, against a fake driver that refuses what the
//! `nitro_enclaves` driver refused in the phase 0 live runs: a start flag
//! other than production (`NE_ERR_INVALID_FLAG_VALUE`), a CID of 3 or less
//! (`NE_ERR_INVALID_ENCLAVE_CID`), less than 64 MiB
//! (`NE_ERR_ENCLAVE_MEM_MIN_SIZE`), a vCPU count that is not whole cores
//! (`NE_ERR_FULL_CORES_NOT_USED`), more vCPUs than the pool
//! (`NE_ERR_NO_CPUS_AVAIL_IN_POOL`), and a hugepage size with no free page
//! (`ENOMEM` from `mmap`).

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::clock::VirtualClock;
    use crate::ec2::ACTIVE_MODE_FILE;
    use crate::markers::Markers;
    use crate::nitro::{Driver, Exit, NE_ERR_BASE, Opener};
    use crate::request::REQUEST_FILE_NAME;
    use crate::test_support::{BOOT_ID, FakeHost, INSTANCE_ID, captured, quiet};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::io;
    use std::path::PathBuf;
    use std::rc::Rc;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    /// Where the fake driver says the EIF starts.
    const LOAD_OFFSET: u64 = 2 * MIB;
    /// The driver's smallest enclave.
    const MIN_MEMORY: u64 = 64 * MIB;
    /// The lowest CID the driver accepts.
    const MIN_CID: u64 = 4;

    fn ne_err(offset: i32) -> io::Error {
        io::Error::from_raw_os_error(NE_ERR_BASE + offset)
    }
    const INVALID_FLAG: i32 = 18;
    const INVALID_CID: i32 = 19;
    const MEM_MIN_SIZE: i32 = 12;
    const FULL_CORES: i32 = 13;
    const NO_CPUS_IN_POOL: i32 = 16;

    /// What the fake saw; shared with the test because the opener hands the
    /// driver out boxed.
    #[derive(Default)]
    struct Seen {
        calls: Vec<String>,
        regions: Vec<Vec<u8>>,
        sizes: Vec<u64>,
        registered: Vec<usize>,
        vcpus: u32,
        start: Option<(u64, u64)>,
        echoed: Option<u8>,
        running_marker_at_wait: Option<bool>,
        waits: Vec<Option<std::time::Duration>>,
    }

    struct FakeDriver {
        seen: Rc<RefCell<Seen>>,
        /// Free pages per size.
        free: BTreeMap<u64, u64>,
        pool_cpus: u32,
        threads_per_core: u32,
        heartbeat: io::Result<u8>,
        exit: io::Result<Exit>,
        /// How many bounded waits the enclave outlives before `exit`.
        outlives: u32,
        /// Checked when the enclave is watched.
        markers: Option<(Markers, String)>,
    }

    impl FakeDriver {
        fn new(seen: Rc<RefCell<Seen>>) -> Self {
            Self {
                seen,
                free: BTreeMap::from([(PAGE_2M_BYTES, 4096), (PAGE_1G_BYTES, 0)]),
                pool_cpus: 2,
                threads_per_core: 2,
                heartbeat: Ok(HEARTBEAT_BYTE),
                exit: Ok(Exit::Exited),
                outlives: 0,
                markers: None,
            }
        }

        fn call(&self, what: &str) {
            self.seen.borrow_mut().calls.push(what.to_string());
        }
    }

    impl Driver for FakeDriver {
        fn create_vm(&mut self) -> io::Result<u64> {
            self.call("create");
            Ok(1)
        }
        fn map_region(&mut self, page_bytes: u64) -> io::Result<()> {
            let free = self
                .free
                .get_mut(&page_bytes)
                .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
            if *free == 0 {
                return Err(io::Error::from_raw_os_error(libc::ENOMEM));
            }
            *free -= 1;
            // Recorded sparsely: only the bytes written matter.
            let mut seen = self.seen.borrow_mut();
            seen.regions.push(Vec::new());
            seen.sizes.push(page_bytes);
            Ok(())
        }
        fn image_load_offset(&mut self) -> io::Result<u64> {
            self.call("load-info");
            Ok(LOAD_OFFSET)
        }
        fn write_region(&mut self, region: usize, offset: u64, data: &[u8]) -> io::Result<()> {
            let mut seen = self.seen.borrow_mut();
            let r = seen
                .regions
                .get_mut(region)
                .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
            let start = usize::try_from(offset).expect("offset");
            if r.len() < start + data.len() {
                r.resize(start + data.len(), 0);
            }
            r[start..start + data.len()].copy_from_slice(data);
            Ok(())
        }
        fn set_memory_region(&mut self, region: usize) -> io::Result<()> {
            let mut seen = self.seen.borrow_mut();
            if region >= seen.regions.len() {
                return Err(io::Error::from(io::ErrorKind::InvalidInput));
            }
            seen.registered.push(region);
            Ok(())
        }
        fn add_vcpu(&mut self) -> io::Result<u32> {
            let mut seen = self.seen.borrow_mut();
            if seen.vcpus >= self.pool_cpus {
                return Err(ne_err(NO_CPUS_IN_POOL));
            }
            seen.vcpus += 1;
            Ok(seen.vcpus)
        }
        fn listen(&mut self, port: u32) -> io::Result<()> {
            self.call(&format!("listen {port}"));
            Ok(())
        }
        fn start(&mut self, flags: u64, cid: u64) -> io::Result<u64> {
            self.call("start");
            let mut seen = self.seen.borrow_mut();
            if flags != 0 {
                return Err(ne_err(INVALID_FLAG));
            }
            if cid < MIN_CID || cid >= u64::from(u32::MAX) {
                return Err(ne_err(INVALID_CID));
            }
            let memory: u64 = seen.registered.iter().map(|r| seen.sizes[*r]).sum();
            if memory < MIN_MEMORY {
                return Err(ne_err(MEM_MIN_SIZE));
            }
            if !seen.vcpus.is_multiple_of(self.threads_per_core) {
                return Err(ne_err(FULL_CORES));
            }
            seen.start = Some((flags, cid));
            Ok(cid)
        }
        fn accept_byte(&mut self, _: std::time::Duration) -> io::Result<u8> {
            self.call("accept");
            match &self.heartbeat {
                Ok(b) => Ok(*b),
                Err(e) => Err(io::Error::from(e.kind())),
            }
        }
        fn echo(&mut self, byte: u8) -> io::Result<()> {
            self.seen.borrow_mut().echoed = Some(byte);
            Ok(())
        }
        fn wait_exit(&mut self, limit: Option<std::time::Duration>) -> io::Result<Option<Exit>> {
            self.seen.borrow_mut().waits.push(limit);
            if let Some((m, boot)) = &self.markers {
                self.seen.borrow_mut().running_marker_at_wait = Some(m.running_on(boot));
            }
            if limit.is_some() && self.outlives > 0 {
                self.outlives -= 1;
                return Ok(None);
            }
            match &self.exit {
                Ok(e) => Ok(Some(*e)),
                Err(e) => Err(io::Error::from(e.kind())),
            }
        }
    }

    fn req(cpus: u32, memory_mib: u32, sha: Option<&str>) -> EnclaveRequest {
        EnclaveRequest {
            cpus,
            memory_mib,
            image_sha256: sha.map(str::to_string),
        }
    }

    fn eif_bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    // ------------------------------------------------------------ pure parts

    #[test]
    fn the_eif_lands_at_the_offset_across_regions() {
        let two = PAGE_2M_BYTES;
        assert_eq!(
            copy_plan(&[two, two, two], two / 2, two),
            Some(vec![
                Chunk {
                    region: 0,
                    offset: two / 2,
                    len: two / 2
                },
                Chunk {
                    region: 1,
                    offset: 0,
                    len: two / 2
                },
            ])
        );
        assert_eq!(
            copy_plan(&[GIB, two], 0, 10),
            Some(vec![Chunk {
                region: 0,
                offset: 0,
                len: 10
            }])
        );
        assert_eq!(copy_plan(&[two], two, 1), None, "past the end");
        assert_eq!(copy_plan(&[two], 1, two), None, "one byte short");
        assert_eq!(copy_plan(&[two], u64::MAX, 2), None, "overflow");
        assert_eq!(copy_plan(&[two], 0, 0), Some(vec![]));
    }

    #[test]
    fn the_boot_timeout_follows_nitro_clis_formula() {
        assert_eq!(
            boot_timeout(10 * MIB, 512 * MIB),
            std::time::Duration::from_secs(180)
        );
        assert_eq!(
            boot_timeout(0, 0),
            std::time::Duration::from_secs(MIN_BOOT_TIMEOUT_SECS)
        );
        assert_eq!(
            boot_timeout(8 * GIB, GIB),
            std::time::Duration::from_secs(270)
        );
        assert_eq!(
            boot_timeout(MIB, 150 * GIB),
            std::time::Duration::from_secs(270)
        );
    }

    #[test]
    fn regions_take_1g_pages_first_then_2m() {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let mut d = FakeDriver::new(seen);
        d.free.insert(PAGE_1G_BYTES, 1);
        let regions = map_regions(&mut d, 2 * GIB + 4 * MIB, 2052).expect("map");
        assert_eq!(regions.iter().filter(|s| **s == PAGE_1G_BYTES).count(), 1);
        assert_eq!(regions.iter().filter(|s| **s == PAGE_2M_BYTES).count(), 514);
        assert_eq!(regions.iter().sum::<u64>(), 2 * GIB + 4 * MIB);
        assert_eq!(regions[0], PAGE_1G_BYTES, "largest first");
    }

    #[test]
    fn no_free_2m_page_is_named() {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let mut d = FakeDriver::new(seen);
        d.free.insert(PAGE_2M_BYTES, 10);
        let e = map_regions(&mut d, 512 * MIB, 512).expect_err("short");
        assert_eq!(e.reason(), "HugepagesExhausted");
    }

    #[test]
    fn only_production_mode_and_a_fixed_valid_cid_are_ever_sent() {
        assert_eq!(START_FLAGS, 0);
        assert!(ENCLAVE_CID >= MIN_CID && ENCLAVE_CID < u64::from(u32::MAX));
    }

    // ------------------------------------------------------------ launch

    #[test]
    fn a_start_copies_the_eif_raw_and_echoes_the_heartbeat() {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let mut d = FakeDriver::new(seen.clone());
        let eif = eif_bytes(3 * usize::try_from(MIB).expect("mib") + 17);
        let started = launch(
            &mut d,
            &mut eif.as_slice(),
            eif.len() as u64,
            &req(2, 512, None),
        )
        .expect("start");
        assert_eq!(
            started,
            Started {
                slot: 1,
                cid: ENCLAVE_CID
            }
        );
        let s = seen.borrow();
        assert_eq!(
            s.start,
            Some((0, ENCLAVE_CID)),
            "production mode, fixed CID"
        );
        assert_eq!(s.vcpus, 2);
        assert_eq!(s.echoed, Some(HEARTBEAT_BYTE));
        assert_eq!(
            s.registered.len(),
            256,
            "512 MiB of 2 MiB regions, each registered"
        );
        // Concatenate the regions back and find the EIF at the offset.
        let two = usize::try_from(PAGE_2M_BYTES).expect("2m");
        let mut memory = vec![0u8; two * 3];
        for (i, r) in s.regions.iter().take(3).enumerate() {
            memory[i * two..i * two + r.len()].copy_from_slice(r);
        }
        let off = usize::try_from(LOAD_OFFSET).expect("offset");
        assert_eq!(&memory[off..off + eif.len()], eif.as_slice());
        let listen = s
            .calls
            .iter()
            .position(|c| c == "listen 9000")
            .expect("listened");
        let start = s.calls.iter().position(|c| c == "start").expect("started");
        assert!(
            listen < start,
            "the listener is up before the enclave starts"
        );
    }

    #[test]
    fn memory_below_four_times_the_eif_is_refused_before_the_driver() {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let mut d = FakeDriver::new(seen.clone());
        let len = 17 * MIB;
        let e = launch(&mut d, &mut io::empty(), len, &req(2, 64, None)).expect_err("too big");
        assert_eq!(e.reason(), "EifTooLarge");
        assert!(seen.borrow().calls.is_empty());
    }

    #[test]
    fn a_wrong_heartbeat_is_never_echoed() {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let mut d = FakeDriver::new(seen.clone());
        d.heartbeat = Ok(0x00);
        let e = launch(&mut d, &mut [0u8; 8].as_slice(), 8, &req(2, 512, None)).expect_err("bad");
        assert!(matches!(e, LaunchError::BadHeartbeat(0)));
        assert_eq!(e.reason(), "BadHeartbeat");
        assert_eq!(seen.borrow().echoed, None);
    }

    #[test]
    fn no_heartbeat_within_the_timeout_is_named() {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let mut d = FakeDriver::new(seen);
        d.heartbeat = Err(io::Error::from(io::ErrorKind::TimedOut));
        let e = launch(&mut d, &mut [0u8; 8].as_slice(), 8, &req(2, 512, None)).expect_err("late");
        assert!(matches!(e, LaunchError::HeartbeatTimeout(t) if t == boot_timeout(8, 512 * MIB)));
    }

    #[test]
    fn a_driver_refusal_names_the_step_and_the_ne_error() {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let mut d = FakeDriver::new(seen);
        d.pool_cpus = 2;
        let e = launch(&mut d, &mut [0u8; 8].as_slice(), 8, &req(4, 512, None)).expect_err("pool");
        assert_eq!(e.reason(), "StartFailed");
        assert!(
            e.to_string()
                .starts_with("NE_ADD_VCPU: NE_ERR_NO_CPUS_AVAIL_IN_POOL"),
            "{e}"
        );

        let seen = Rc::new(RefCell::new(Seen::default()));
        let mut d = FakeDriver::new(seen);
        d.pool_cpus = 4;
        d.threads_per_core = 2;
        let e = launch(&mut d, &mut [0u8; 8].as_slice(), 8, &req(3, 512, None)).expect_err("cores");
        assert!(
            e.to_string()
                .starts_with("NE_START_ENCLAVE: NE_ERR_FULL_CORES_NOT_USED"),
            "{e}"
        );

        // The request parser refuses below 64 MiB; the driver would too.
        let seen = Rc::new(RefCell::new(Seen::default()));
        let mut d = FakeDriver::new(seen);
        let e = launch(&mut d, &mut [0u8; 8].as_slice(), 8, &req(2, 32, None)).expect_err("small");
        assert!(
            e.to_string()
                .starts_with("NE_START_ENCLAVE: NE_ERR_ENCLAVE_MEM_MIN_SIZE"),
            "{e}"
        );
    }

    #[test]
    fn a_short_eif_read_is_named() {
        let seen = Rc::new(RefCell::new(Seen::default()));
        let mut d = FakeDriver::new(seen);
        let e = launch(&mut d, &mut [0u8; 4].as_slice(), 8, &req(2, 512, None)).expect_err("short");
        assert_eq!(e.reason(), "EifUnreadable");
    }

    // ------------------------------------------------------------ the EIF check

    #[test]
    fn the_eif_must_hash_to_the_request() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("enclave.eif");
        assert!(matches!(
            open_verified(&path, &"0".repeat(64)),
            Err(LaunchError::EifMissing)
        ));
        let eif = eif_bytes(4096);
        std::fs::write(&path, &eif).expect("eif");
        let (_, len) = open_verified(&path, &sha256_hex(&eif)).expect("match");
        assert_eq!(len, 4096);
        let e = open_verified(&path, &sha256_hex(b"another")).expect_err("mismatch");
        assert_eq!(e.reason(), "EifMismatch");
    }

    // ------------------------------------------------------------ the command

    struct FakeOpener {
        seen: Rc<RefCell<Seen>>,
        device: bool,
        opened: u32,
        configure: Box<dyn Fn(&mut FakeDriver)>,
    }

    impl Opener for FakeOpener {
        fn open(&mut self) -> io::Result<Box<dyn Driver>> {
            self.opened += 1;
            if !self.device {
                return Err(io::Error::from(io::ErrorKind::NotFound));
            }
            let mut d = FakeDriver::new(self.seen.clone());
            (self.configure)(&mut d);
            Ok(Box::new(d))
        }
    }

    struct Rig {
        g: FakeHost,
        run_root: tempfile::TempDir,
        eif: PathBuf,
        seen: Rc<RefCell<Seen>>,
        opener: FakeOpener,
        clock: VirtualClock,
    }

    impl Rig {
        fn new(request: Option<String>) -> Self {
            let g = FakeHost::active();
            if let Some(body) = request {
                std::fs::write(g.oem_dir.join(REQUEST_FILE_NAME), body).expect("request");
            }
            State {
                instance_id: INSTANCE_ID.to_string(),
                boot_id: BOOT_ID.to_string(),
            }
            .write(&g.oem_dir)
            .expect("state");
            let run_root = tempfile::tempdir().expect("run");
            let eif = run_root.path().join("enclave.eif");
            let seen = Rc::new(RefCell::new(Seen::default()));
            let markers = Markers::at(&run_root.path().join("m"));
            let boot = BOOT_ID.to_string();
            let opener = FakeOpener {
                seen: seen.clone(),
                device: true,
                opened: 0,
                configure: Box::new(move |d| d.markers = Some((markers.clone(), boot.clone()))),
            };
            Self {
                g,
                run_root,
                eif,
                seen,
                opener,
                clock: VirtualClock::default(),
            }
        }

        fn markers(&self) -> Markers {
            Markers::at(&self.run_root.path().join("m"))
        }

        fn run(&mut self, log: &mut crate::kmsg::Logger) -> Result<Outcome, LaunchError> {
            let markers = self.markers();
            let mut env = RunEnv {
                host: &self.g.host,
                oem_dir: &self.g.oem_dir,
                markers: &markers,
                eif: &self.eif,
                opener: &mut self.opener,
                clock: &mut self.clock,
                repeat: StopRepeat {
                    interval: std::time::Duration::from_secs(STOPPED_REPEAT_SECS),
                    limit: Some(3),
                },
            };
            run_with(&mut env, log)
        }
    }

    fn with_eif(rig: &Rig) -> String {
        let eif = eif_bytes(8192);
        std::fs::write(&rig.eif, &eif).expect("eif");
        format!(
            "cpus=2\r\nmemoryMiB=512\r\nimageSha256={}\r\n",
            sha256_hex(&eif)
        )
    }

    #[test]
    fn without_a_request_nothing_is_opened() {
        let mut rig = Rig::new(None);
        assert_eq!(rig.run(&mut quiet()).expect("no-op"), Outcome::NoRequest);
        assert_eq!(rig.opener.opened, 0);
    }

    #[test]
    fn off_ec2_nothing_runs() {
        let mut rig = Rig::new(Some("cpus=2\nmemoryMiB=512\n".to_string()));
        rig.g = FakeHost::new(false, Some(ACTIVE_MODE_FILE));
        assert_eq!(
            rig.run(&mut quiet()).expect("no-op"),
            Outcome::Skipped(crate::ec2::Gate::NotEc2)
        );
        assert_eq!(rig.opener.opened, 0);
    }

    #[test]
    fn without_an_image_hash_a_found_eif_is_never_started() {
        let mut rig = Rig::new(Some("cpus=2\nmemoryMiB=512\n".to_string()));
        std::fs::write(&rig.eif, eif_bytes(64)).expect("a stray EIF");
        rig.markers().write_carved(BOOT_ID).expect("carved");
        assert_eq!(
            rig.run(&mut quiet()).expect("carve only"),
            Outcome::CarveOnly
        );
        assert_eq!(rig.opener.opened, 0);
        assert!(!rig.markers().running_on(BOOT_ID));
        assert_eq!(rig.markers().refused(), None);
    }

    #[test]
    fn a_refused_carve_starts_nothing_and_keeps_its_reason() {
        let mut rig = Rig::new(None);
        let body = with_eif(&rig);
        std::fs::write(rig.g.oem_dir.join(REQUEST_FILE_NAME), body).expect("req");
        rig.markers()
            .write_refused("NotWholeCores")
            .expect("refused");
        let e = rig.run(&mut quiet()).expect_err("refused");
        assert!(matches!(e, LaunchError::CarveRefused(ref r) if r == "NotWholeCores"));
        assert_eq!(rig.markers().refused().as_deref(), Some("NotWholeCores"));
        assert_eq!(rig.opener.opened, 0);
    }

    #[test]
    fn nothing_starts_before_the_carve() {
        let mut rig = Rig::new(None);
        let body = with_eif(&rig);
        std::fs::write(rig.g.oem_dir.join(REQUEST_FILE_NAME), body).expect("req");
        let e = rig.run(&mut quiet()).expect_err("not carved");
        assert_eq!(e.reason(), "NotCarved");
        assert_eq!(rig.markers().refused().as_deref(), Some("NotCarved"));
    }

    #[test]
    fn a_missing_or_different_eif_is_refused_on_the_console() {
        let sha = "ab".repeat(32);
        let mut rig = Rig::new(Some(format!("cpus=2\nmemoryMiB=512\nimageSha256={sha}\n")));
        rig.markers().write_carved(BOOT_ID).expect("carved");
        let (mut log, sink) = captured();
        let e = rig.run(&mut log).expect_err("missing");
        assert_eq!(e.reason(), "EifMissing");
        assert!(
            sink.text()
                .starts_with("<3>banlieue-ec2-guest: enclave-run: refused, reason=EifMissing: "),
            "{}",
            sink.text()
        );
        assert_eq!(rig.markers().refused().as_deref(), Some("EifMissing"));
        assert!(!sink.text().contains("EnclaveRunning") && !sink.text().contains("EnclaveStopped"));

        let mut rig = Rig::new(Some(format!("cpus=2\nmemoryMiB=512\nimageSha256={sha}\n")));
        rig.markers().write_carved(BOOT_ID).expect("carved");
        std::fs::write(&rig.eif, eif_bytes(64)).expect("eif");
        let e = rig.run(&mut quiet()).expect_err("mismatch");
        assert_eq!(e.reason(), "EifMismatch");
        assert_eq!(rig.markers().refused().as_deref(), Some("EifMismatch"));
        assert_eq!(
            rig.opener.opened, 0,
            "the device is not touched for a wrong EIF"
        );
    }

    #[test]
    fn a_missing_device_is_refused() {
        let mut rig = Rig::new(None);
        let body = with_eif(&rig);
        std::fs::write(rig.g.oem_dir.join(REQUEST_FILE_NAME), body).expect("req");
        rig.markers().write_carved(BOOT_ID).expect("carved");
        rig.opener.device = false;
        let e = rig.run(&mut quiet()).expect_err("no device");
        assert_eq!(e.reason(), "DeviceMissing");
    }

    /// A rig whose carved enclave outlives `waits` bounded waits, run.
    fn run_outliving(waits: u32) -> (Rig, String) {
        let mut rig = Rig::new(None);
        let body = with_eif(&rig);
        std::fs::write(rig.g.oem_dir.join(REQUEST_FILE_NAME), body).expect("req");
        rig.markers().write_carved(BOOT_ID).expect("carved");
        rig.opener.configure = Box::new(move |d| d.outlives = waits);
        let (mut log, sink) = captured();
        rig.run(&mut log).expect("ran");
        let text = sink.text();
        (rig, text)
    }

    /// EC2's console misses the first seconds of a restarted instance
    /// (measured 2027-01-01: a line 14 s into the boot was lost, one at 16 s
    /// kept), so a running line written once is never seen after a stop and
    /// start.
    #[test]
    fn the_running_line_repeats_for_the_first_minutes_then_stays_quiet() {
        let (rig, text) = run_outliving(u32::MAX);
        let line = running_message(INSTANCE_ID, BOOT_ID);
        assert_eq!(
            text.matches(&line).count(),
            usize::try_from(RUNNING_REPEATS).expect("small") + 1,
            "{text}"
        );
        let waits = rig.seen.borrow().waits.clone();
        let (last, bounded) = waits.split_last().expect("waited");
        assert_eq!(*last, None, "then watched without a limit");
        assert!(
            bounded
                .iter()
                .all(|w| *w == Some(std::time::Duration::from_secs(RUNNING_REPEAT_SECS))),
            "{bounded:?}"
        );
        assert!(
            RUNNING_REPEAT_SECS * u64::from(RUNNING_REPEATS) >= 300,
            "longer than the provider's steady pass"
        );
    }

    #[test]
    fn an_enclave_that_stops_between_repeats_is_reported_stopped_last() {
        let (rig, text) = run_outliving(2);
        assert_eq!(
            text.matches("EnclaveRunning instance=").count(),
            3,
            "{text}"
        );
        let running = text.rfind("EnclaveRunning instance=").expect("running");
        let stopped = text.find("EnclaveStopped instance=").expect("stopped");
        assert!(running < stopped, "{text}");
        assert!(!rig.markers().running_on(BOOT_ID));
    }

    #[test]
    fn a_run_reports_running_then_stopped_repeatedly_and_never_restarts() {
        let mut rig = Rig::new(None);
        let body = with_eif(&rig);
        std::fs::write(rig.g.oem_dir.join(REQUEST_FILE_NAME), body).expect("req");
        rig.markers().write_carved(BOOT_ID).expect("carved");
        let (mut log, sink) = captured();
        let out = rig.run(&mut log).expect("ran");
        assert_eq!(out, Outcome::Stopped(STOP_EXITED.to_string()));
        assert_eq!(rig.opener.opened, 1, "never restarted");
        assert_eq!(
            rig.seen.borrow().running_marker_at_wait,
            Some(true),
            "marked running while it ran"
        );
        assert!(!rig.markers().running_on(BOOT_ID), "cleared once stopped");
        assert_eq!(
            rig.markers().stopped_on(BOOT_ID).as_deref(),
            Some(STOP_EXITED)
        );
        let text = sink.text();
        let running = format!(
            "<3>banlieue-ec2-guest: EnclaveRunning instance={INSTANCE_ID} boot={BOOT_ID}\n"
        );
        let stopped = format!(
            "<3>banlieue-ec2-guest: EnclaveStopped instance={INSTANCE_ID} boot={BOOT_ID} reason=EnclaveExited\n"
        );
        assert_eq!(text.matches(&running).count(), 1, "{text}");
        assert_eq!(text.matches(&stopped).count(), 3, "{text}");
        assert!(text.find(&running) < text.find(&stopped));
        assert_eq!(
            rig.clock.sleeps,
            vec![std::time::Duration::from_secs(STOPPED_REPEAT_SECS); 2]
        );
    }

    #[test]
    fn a_failed_descriptor_is_its_own_reason() {
        let mut rig = ready_to_start();
        rig.opener.configure = Box::new(|d| d.exit = Ok(Exit::Failed));
        assert_eq!(
            rig.run(&mut quiet()).expect("ran"),
            Outcome::Stopped(STOP_DESCRIPTOR_FAILED.to_string())
        );
        let mut rig = ready_to_start();
        rig.opener.configure = Box::new(|d| d.exit = Err(io::Error::from(io::ErrorKind::Other)));
        assert_eq!(
            rig.run(&mut quiet()).expect("ran"),
            Outcome::Stopped(STOP_WATCH_FAILED.to_string())
        );
    }

    #[test]
    fn the_lines_are_the_contract() {
        assert_eq!(
            running_message("i-0123456789abcdef0", "b-1"),
            "EnclaveRunning instance=i-0123456789abcdef0 boot=b-1"
        );
        assert_eq!(
            stopped_message("i-0123456789abcdef0", "b-1", "EnclaveExited"),
            "EnclaveStopped instance=i-0123456789abcdef0 boot=b-1 reason=EnclaveExited"
        );
        assert_eq!(EIF_PATH, "/usr/share/banlieue/enclave/enclave.eif");
    }

    fn ready_to_start() -> Rig {
        let rig = Rig::new(None);
        let body = with_eif(&rig);
        std::fs::write(rig.g.oem_dir.join(REQUEST_FILE_NAME), body).expect("req");
        rig.markers().write_carved(BOOT_ID).expect("carved");
        rig
    }

    #[test]
    fn a_second_run_on_the_same_boot_never_restarts_the_enclave() {
        let mut rig = ready_to_start();
        rig.run(&mut quiet()).expect("first");
        assert_eq!(rig.opener.opened, 1);
        let (mut log, sink) = captured();
        let out = rig.run(&mut log).expect("again");
        assert_eq!(out, Outcome::Stopped(STOP_EXITED.to_string()));
        assert_eq!(rig.opener.opened, 1, "the device is never opened again");
        let text = sink.text();
        assert!(!text.contains("EnclaveRunning"), "{text}");
        assert_eq!(text.matches("reason=EnclaveExited\n").count(), 3, "{text}");
    }

    #[test]
    fn a_running_marker_left_by_a_dead_run_is_reported_not_restarted() {
        let mut rig = ready_to_start();
        rig.markers()
            .write_running(BOOT_ID)
            .expect("a run that died");
        let (mut log, sink) = captured();
        let out = rig.run(&mut log).expect("resume");
        assert_eq!(out, Outcome::Stopped(STOP_RUN_LOST.to_string()));
        assert_eq!(rig.opener.opened, 0);
        assert!(!rig.markers().running_on(BOOT_ID));
        assert_eq!(
            rig.markers().stopped_on(BOOT_ID).as_deref(),
            Some(STOP_RUN_LOST)
        );
        assert!(sink.text().contains(&format!(
            "EnclaveStopped instance={INSTANCE_ID} boot={BOOT_ID} reason=EnclaveRunLost"
        )));
    }

    #[test]
    fn a_stop_recorded_by_enclave_stopped_is_repeated_with_its_reason() {
        let mut rig = ready_to_start();
        rig.markers()
            .write_stopped(BOOT_ID, "OomKill")
            .expect("stopped");
        let (mut log, sink) = captured();
        assert_eq!(
            rig.run(&mut log).expect("resume"),
            Outcome::Stopped("OomKill".to_string())
        );
        assert_eq!(rig.opener.opened, 0);
        assert_eq!(sink.text().matches("reason=OomKill\n").count(), 3);
    }
}
