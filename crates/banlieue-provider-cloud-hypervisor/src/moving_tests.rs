// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::moving`] (ADR-0127): the step each side takes for what its machine's
//! spec asks and its status reports, and a whole move between two runs in one process, over a
//! real pinned link on loopback, with a fake VMM speaking the migration socket.

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use banlieue_api::infrastructure::{
        ChMoveIn, ChMoveInPhase, ChMoveInStatus, ChMoveOut, ChMoveOutPhase, ChMoveOutStatus,
        ChMovePeer,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::watch;

    use super::super::*;

    const ID: &str = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";
    const MIB: u64 = 1 << 20;

    fn out_spec() -> ChMoveOut {
        ChMoveOut {
            move_id: ID.into(),
            peer: None,
            cutover: false,
            abort: false,
        }
    }

    fn in_spec() -> ChMoveIn {
        ChMoveIn {
            move_id: ID.into(),
            peer: None,
            commit: false,
            host_uid: Some(2_000_001),
        }
    }

    fn out_report(phase: ChMoveOutPhase) -> ChMoveOutStatus {
        ChMoveOutStatus {
            move_id: ID.into(),
            phase,
            certificate: None,
            bytes_total: None,
            bytes_sent: None,
            message: None,
        }
    }

    fn in_report(phase: ChMoveInPhase) -> ChMoveInStatus {
        ChMoveInStatus {
            move_id: ID.into(),
            phase,
            certificate: None,
            endpoint: None,
            message: None,
        }
    }

    // ------------------------------------------------------------------ the source's steps

    #[test]
    fn a_new_move_out_starts_a_run() {
        assert_eq!(out_step(&out_spec(), None, false), OutStep::Start);
    }

    #[test]
    fn a_report_for_another_move_is_stale() {
        let mut old = out_report(ChMoveOutPhase::Sent);
        old.move_id = "an-earlier-move".into();
        assert_eq!(out_step(&out_spec(), Some(&old), false), OutStep::Start);
    }

    #[test]
    fn a_run_in_progress_is_driven() {
        for phase in [
            ChMoveOutPhase::Preparing,
            ChMoveOutPhase::Copying,
            ChMoveOutPhase::Precopied,
        ] {
            assert_eq!(
                out_step(&out_spec(), Some(&out_report(phase)), true),
                OutStep::Drive
            );
        }
        assert_eq!(out_step(&out_spec(), None, true), OutStep::Drive);
    }

    /// The provider restarted mid-move: the run, its key and its link are gone, and nothing
    /// says how far the cutover got. Fail closed: the controller aborts.
    #[test]
    fn a_move_in_progress_without_a_run_is_lost() {
        for phase in [
            ChMoveOutPhase::Preparing,
            ChMoveOutPhase::Copying,
            ChMoveOutPhase::Precopied,
        ] {
            assert_eq!(
                out_step(&out_spec(), Some(&out_report(phase)), false),
                OutStep::Lost
            );
        }
    }

    #[test]
    fn a_sent_guest_stays_stopped_until_an_abort_boots_it_from_its_disk() {
        let sent = out_report(ChMoveOutPhase::Sent);
        assert_eq!(out_step(&out_spec(), Some(&sent), false), OutStep::HoldSent);
        let abort = ChMoveOut {
            abort: true,
            ..out_spec()
        };
        assert_eq!(out_step(&abort, Some(&sent), false), OutStep::ColdBoot);
    }

    #[test]
    fn a_resumed_or_failed_source_runs_its_guest_as_usual() {
        for phase in [ChMoveOutPhase::Resumed, ChMoveOutPhase::Failed] {
            assert_eq!(
                out_step(&out_spec(), Some(&out_report(phase)), false),
                OutStep::Converge
            );
        }
    }

    #[test]
    fn an_abort_before_any_run_resumes_nothing_and_says_so() {
        let abort = ChMoveOut {
            abort: true,
            ..out_spec()
        };
        assert_eq!(out_step(&abort, None, false), OutStep::AbortUnstarted);
    }

    /// Found live: after an abort during Copying the destination went first, the stream broke,
    /// and the source reported `Failed`. The guest runs here either way; with `abort` set, the
    /// report says `Resumed` and keeps the stream's error as its message.
    #[test]
    fn a_failure_the_controller_asked_for_reads_as_resumed() {
        let abort = ChMoveOut {
            abort: true,
            ..out_spec()
        };
        let mut failed = out_report(ChMoveOutPhase::Failed);
        failed.message = Some("move stream: Connection reset by peer".into());
        let settled = settle_out(&abort, failed.clone());
        assert_eq!(settled.phase, ChMoveOutPhase::Resumed);
        assert_eq!(settled.message, failed.message);
        // Without an abort a failure stays a failure, and nothing else is rewritten.
        assert_eq!(settle_out(&out_spec(), failed.clone()), failed);
        for phase in [
            ChMoveOutPhase::Sent,
            ChMoveOutPhase::Copying,
            ChMoveOutPhase::Resumed,
        ] {
            let r = out_report(phase);
            assert_eq!(settle_out(&abort, r.clone()), r, "{phase:?}");
        }
    }

    // ------------------------------------------------------------- the destination's steps

    #[test]
    fn a_new_move_in_is_prepared_until_its_run_starts() {
        assert_eq!(in_step(&in_spec(), None, false), InStep::Prepare);
        let preparing = in_report(ChMoveInPhase::Preparing);
        assert_eq!(
            in_step(&in_spec(), Some(&preparing), false),
            InStep::Prepare
        );
        assert_eq!(in_step(&in_spec(), Some(&preparing), true), InStep::Drive);
    }

    #[test]
    fn a_listening_destination_without_a_run_is_lost() {
        let listening = in_report(ChMoveInPhase::Listening);
        assert_eq!(in_step(&in_spec(), Some(&listening), true), InStep::Drive);
        assert_eq!(in_step(&in_spec(), Some(&listening), false), InStep::Lost);
    }

    /// Decision 5: a received guest stays paused; only `commit` resumes it.
    #[test]
    fn a_received_guest_waits_for_commit() {
        let received = in_report(ChMoveInPhase::Received);
        assert_eq!(
            in_step(&in_spec(), Some(&received), false),
            InStep::HoldReceived
        );
        let commit = ChMoveIn {
            commit: true,
            ..in_spec()
        };
        assert_eq!(in_step(&commit, Some(&received), false), InStep::Commit);
    }

    /// `commit` before `Received` is never written; if it were, nothing resumes early.
    #[test]
    fn commit_before_received_resumes_nothing() {
        let commit = ChMoveIn {
            commit: true,
            ..in_spec()
        };
        let listening = in_report(ChMoveInPhase::Listening);
        assert_eq!(in_step(&commit, Some(&listening), true), InStep::Drive);
        assert_eq!(in_step(&commit, None, false), InStep::Prepare);
    }

    #[test]
    fn a_running_destination_converges_and_a_failed_one_holds() {
        assert_eq!(
            in_step(&in_spec(), Some(&in_report(ChMoveInPhase::Running)), false),
            InStep::Converge
        );
        assert_eq!(
            in_step(&in_spec(), Some(&in_report(ChMoveInPhase::Failed)), false),
            InStep::HoldFailed
        );
    }

    // ------------------------------------------------------------------ a whole move

    /// A VMM that keeps a guest state as bytes: `send_migration` connects to the URL's socket
    /// and writes them, `receive_migration` listens there and reads them.
    #[derive(Default)]
    struct FakeVmm {
        state: Mutex<Vec<u8>>,
        calls: Mutex<Vec<String>>,
        paused: Mutex<bool>,
        fail_send: bool,
        /// The source's taps and their host-side MACs, as its VMM reports them.
        taps: Vec<(String, [u8; 6])>,
        /// MACs set on the destination's taps, in order.
        set_macs: Mutex<Vec<(String, [u8; 6])>>,
    }

    impl FakeVmm {
        fn with_state(bytes: &[u8]) -> Self {
            let v = Self::default();
            *v.state.lock().unwrap() = bytes.to_vec();
            v
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn note(&self, call: &str) {
            self.calls.lock().unwrap().push(call.into());
        }
    }

    fn unix_path(url: &str) -> PathBuf {
        PathBuf::from(url.strip_prefix("unix:").expect("a unix URL"))
    }

    #[async_trait]
    impl MoveVmm for FakeVmm {
        async fn pause(&self) -> std::result::Result<(), String> {
            self.note("pause");
            *self.paused.lock().unwrap() = true;
            Ok(())
        }
        async fn resume(&self) -> std::result::Result<(), String> {
            self.note("resume");
            *self.paused.lock().unwrap() = false;
            Ok(())
        }
        async fn send_migration(&self, url: &str) -> std::result::Result<(), String> {
            self.note("send_migration");
            let mut s = tokio::net::UnixStream::connect(unix_path(url))
                .await
                .map_err(|e| e.to_string())?;
            if self.fail_send {
                return Err("the destination refused the VM".into());
            }
            let bytes = self.state.lock().unwrap().clone();
            s.write_all(&bytes).await.map_err(|e| e.to_string())?;
            s.shutdown().await.map_err(|e| e.to_string())?;
            // The receiver answers once it has everything.
            let mut ack = [0u8; 2];
            s.read_exact(&mut ack).await.map_err(|e| e.to_string())?;
            assert_eq!(&ack, b"OK");
            Ok(())
        }
        async fn receive_migration(&self, url: &str) -> std::result::Result<(), String> {
            self.note("receive_migration");
            let l = tokio::net::UnixListener::bind(unix_path(url)).map_err(|e| e.to_string())?;
            let (mut s, _) = l.accept().await.map_err(|e| e.to_string())?;
            let mut bytes = Vec::new();
            s.read_to_end(&mut bytes).await.map_err(|e| e.to_string())?;
            *self.state.lock().unwrap() = bytes;
            *self.paused.lock().unwrap() = true;
            s.write_all(b"OK").await.map_err(|e| e.to_string())?;
            Ok(())
        }
        async fn socket_ready(&self, path: &Path) -> std::result::Result<bool, String> {
            Ok(path.exists())
        }
        async fn stop(&self) -> std::result::Result<(), String> {
            self.note("stop");
            Ok(())
        }
        async fn tap_macs(&self) -> std::result::Result<Vec<(String, [u8; 6])>, String> {
            Ok(self.taps.clone())
        }
        async fn set_tap_mac(&self, tap: &str, mac: [u8; 6]) -> std::result::Result<(), String> {
            self.note("set_tap_mac");
            self.set_macs.lock().unwrap().push((tap.to_string(), mac));
            Ok(())
        }
    }

    fn write_at(f: &mut File, offset: u64, byte: u8, len: u64) {
        f.seek(SeekFrom::Start(offset)).unwrap();
        f.write_all(&vec![byte; usize::try_from(len).unwrap()])
            .unwrap();
    }

    fn bytes(path: &Path) -> Vec<u8> {
        let mut v = Vec::new();
        File::open(path).unwrap().read_to_end(&mut v).unwrap();
        v
    }

    struct Sides {
        _dir: tempfile::TempDir,
        _sockets: tempfile::TempDir,
        src: GuestFiles,
        dst: GuestFiles,
    }

    /// The disks stay in the tree, whose filesystem is the one reflink is
    /// tried on; the sockets go in the system temp directory, because a Unix
    /// socket path is capped at `SUN_LEN` (108 bytes on Linux) and a checkout
    /// with a long path went over it.
    fn sides() -> Sides {
        let dir = tempfile::tempdir_in(".").unwrap();
        let sockets = tempfile::tempdir().unwrap();
        let side = |name: &str| {
            let d = dir.path().join(name);
            std::fs::create_dir(&d).unwrap();
            GuestFiles {
                disk: d.join("os.raw"),
                clone: d.join("os.raw.move"),
                socket: sockets.path().join(format!("{name}.sock")),
            }
        };
        let (src, dst) = (side("src"), side("dst"));
        let mut f = File::create(&src.disk).unwrap();
        write_at(&mut f, 0, 0xa5, MIB);
        write_at(&mut f, 3 * MIB, 0x5a, MIB + 17);
        f.set_len(8 * MIB).unwrap();
        f.sync_all().unwrap();
        File::create(&dst.disk).unwrap();
        Sides {
            _dir: dir,
            _sockets: sockets,
            src,
            dst,
        }
    }

    async fn wait_out(
        r: &mut watch::Receiver<ChMoveOutStatus>,
        f: impl Fn(&ChMoveOutStatus) -> bool,
    ) -> ChMoveOutStatus {
        tokio::time::timeout(Duration::from_secs(20), r.wait_for(f))
            .await
            .expect("the source reports in time")
            .expect("the source run is alive")
            .clone()
    }

    async fn wait_in(
        r: &mut watch::Receiver<ChMoveInStatus>,
        f: impl Fn(&ChMoveInStatus) -> bool,
    ) -> ChMoveInStatus {
        tokio::time::timeout(Duration::from_secs(20), r.wait_for(f))
            .await
            .expect("the destination reports in time")
            .expect("the destination run is alive")
            .clone()
    }

    /// The controller's part, by hand: peers once both published, cutover once precopied.
    /// Returns the source's VMM, the destination's VMM and both final reports.
    async fn run_move(
        s: &Sides,
        src_vmm: Arc<FakeVmm>,
        guest_writes: impl FnOnce(&Path),
    ) -> (
        Arc<FakeVmm>,
        ChMoveOutStatus,
        ChMoveInStatus,
        watch::Sender<ChMoveOut>,
    ) {
        let listener = Arc::new(Listener::default());
        let addr = listener.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let dst_vmm = Arc::new(FakeVmm::default());

        let (in_tx, in_rx) = watch::channel(in_spec());
        let (in_report_tx, mut in_report) = watch::channel(initial_in(ID));
        tokio::spawn(receive_guest(
            dst_vmm.clone(),
            s.dst.clone(),
            in_rx,
            in_report_tx,
            listener.clone(),
            addr,
            Duration::from_secs(10),
        ));
        let (out_tx, out_rx) = watch::channel(out_spec());
        let (out_report_tx, mut out_report) = watch::channel(initial_out(ID));
        tokio::spawn(send_guest(
            src_vmm.clone(),
            s.src.clone(),
            out_rx,
            out_report_tx,
            Duration::from_secs(10),
        ));

        let o = wait_out(&mut out_report, |r| r.certificate.is_some()).await;
        let i = wait_in(&mut in_report, |r| r.phase == ChMoveInPhase::Listening).await;
        assert_eq!(i.endpoint.as_deref(), Some(addr.to_string().as_str()));
        in_tx.send_modify(|m| {
            m.peer = Some(ChMovePeer {
                certificate: o.certificate.clone().unwrap(),
                endpoint: None,
            });
        });
        out_tx.send_modify(|m| {
            m.peer = Some(ChMovePeer {
                certificate: i.certificate.clone().unwrap(),
                endpoint: i.endpoint.clone(),
            });
        });
        wait_out(&mut out_report, |r| r.phase == ChMoveOutPhase::Precopied).await;
        guest_writes(&s.src.disk);
        out_tx.send_modify(|m| m.cutover = true);
        let o = wait_out(&mut out_report, |r| {
            matches!(r.phase, ChMoveOutPhase::Sent | ChMoveOutPhase::Failed)
        })
        .await;
        let i = if o.phase == ChMoveOutPhase::Sent {
            wait_in(&mut in_report, |r| {
                matches!(r.phase, ChMoveInPhase::Received | ChMoveInPhase::Failed)
            })
            .await
        } else {
            in_report.borrow().clone()
        };
        (dst_vmm, o, i, out_tx)
    }

    #[tokio::test]
    async fn a_guest_moves_disk_and_state_byte_for_byte() {
        let s = sides();
        let src_vmm = Arc::new(FakeVmm::with_state(b"the guest's memory and devices"));
        let (dst_vmm, o, i, _) = run_move(&s, src_vmm.clone(), |disk| {
            // The guest writes after the precopy: the delta carries it.
            let mut f = std::fs::OpenOptions::new().write(true).open(disk).unwrap();
            write_at(&mut f, 6 * MIB, 0x77, MIB);
            f.sync_all().unwrap();
        })
        .await;
        assert_eq!(o.phase, ChMoveOutPhase::Sent, "{:?}", o.message);
        assert_eq!(i.phase, ChMoveInPhase::Received, "{:?}", i.message);
        assert_eq!(bytes(&s.src.disk), bytes(&s.dst.disk));
        assert_eq!(
            dst_vmm.state.lock().unwrap().as_slice(),
            b"the guest's memory and devices"
        );
        assert!(
            *dst_vmm.paused.lock().unwrap(),
            "received paused (Decision 5)"
        );
        // Paused for the clone and resumed, paused for the cutover, sent, stopped.
        assert_eq!(
            src_vmm.calls(),
            ["pause", "resume", "pause", "send_migration", "stop"]
        );
        assert!(!s.src.clone.exists(), "the precopy clone is removed");
        assert!(o.bytes_sent.is_some());
    }

    /// Found live: the destination's taps get the source's host-side MACs before its VMM
    /// receives the state, which would otherwise try to set them itself and be refused.
    #[tokio::test]
    async fn the_destination_takes_the_source_taps_macs_before_receiving() {
        let s = sides();
        let taps = vec![(
            "bch5c100752380".to_string(),
            [0xca, 0xb6, 0x76, 0xca, 0xfc, 0xc6],
        )];
        let src_vmm = Arc::new(FakeVmm {
            taps: taps.clone(),
            ..FakeVmm::with_state(b"state")
        });
        let (dst_vmm, o, i, _) = run_move(&s, src_vmm, |_| {}).await;
        assert_eq!(o.phase, ChMoveOutPhase::Sent, "{:?}", o.message);
        assert_eq!(i.phase, ChMoveInPhase::Received, "{:?}", i.message);
        assert_eq!(*dst_vmm.set_macs.lock().unwrap(), taps);
        let calls = dst_vmm.calls();
        let set = calls.iter().position(|c| c == "set_tap_mac").unwrap();
        let recv = calls.iter().position(|c| c == "receive_migration").unwrap();
        assert!(set < recv, "{calls:?}");
    }

    /// Decision 12: a failure before `Sent` resumes the guest where it was.
    #[tokio::test]
    async fn a_failed_send_resumes_the_guest_on_the_source() {
        let s = sides();
        let src_vmm = Arc::new(FakeVmm {
            fail_send: true,
            ..FakeVmm::with_state(b"state")
        });
        let (_, o, _, _) = run_move(&s, src_vmm.clone(), |_| {}).await;
        assert_eq!(o.phase, ChMoveOutPhase::Failed);
        assert!(o.message.unwrap().contains("refused"));
        assert_eq!(src_vmm.calls().last().map(String::as_str), Some("resume"));
        assert!(!*src_vmm.paused.lock().unwrap());
    }

    /// An abort while waiting for the cutover leaves the guest running and says `Resumed`.
    #[tokio::test]
    async fn an_abort_before_cutover_reports_resumed_and_never_pauses_again() {
        let s = sides();
        let src_vmm = Arc::new(FakeVmm::with_state(b"state"));
        let (out_tx, out_rx) = watch::channel(out_spec());
        let (out_report_tx, mut out_report) = watch::channel(initial_out(ID));
        tokio::spawn(send_guest(
            src_vmm.clone(),
            s.src.clone(),
            out_rx,
            out_report_tx,
            Duration::from_secs(10),
        ));
        wait_out(&mut out_report, |r| r.certificate.is_some()).await;
        out_tx.send_modify(|m| m.abort = true);
        let o = wait_out(&mut out_report, |r| r.phase == ChMoveOutPhase::Resumed).await;
        assert_eq!(o.phase, ChMoveOutPhase::Resumed);
        assert!(src_vmm.calls().is_empty(), "{:?}", src_vmm.calls());
    }

    /// The listener hands a link only to the move it was expected for: a source with the right
    /// SNI and the wrong certificate is refused, and the real source still gets through.
    #[tokio::test]
    async fn the_listener_refuses_a_stranger_and_keeps_waiting_for_the_source() {
        let listener = Arc::new(Listener::default());
        let addr = listener.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let dst = crate::move_link::MoveKey::generate("destination").unwrap();
        let src = crate::move_link::MoveKey::generate("source").unwrap();
        let stranger = crate::move_link::MoveKey::generate("stranger").unwrap();
        let server = crate::move_link::server_config(&dst, src.certificate_pem()).unwrap();
        let link = listener.expect(addr, ID, server).await.unwrap();

        let bad = connect(
            addr,
            ID,
            &stranger,
            dst.certificate_pem(),
            Duration::from_secs(5),
        )
        .await;
        // The stranger's handshake fails on one side or the other; either way no link is handed.
        if let Ok(mut s) = bad {
            let _ = s.write_all(b"x").await;
        }
        let good = tokio::spawn(async move {
            let mut s = connect(
                addr,
                ID,
                &src,
                dst.certificate_pem(),
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            s.write_all(b"hello").await.unwrap();
            s.flush().await.unwrap();
            s
        });
        let mut got = tokio::time::timeout(Duration::from_secs(10), link)
            .await
            .unwrap()
            .unwrap();
        let mut buf = [0u8; 5];
        got.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        drop(good.await.unwrap());
    }

    /// Decision 10: a host between moves has no port open for them.
    #[tokio::test]
    async fn the_listener_closes_once_no_move_is_expected() {
        let listener = Listener::default();
        let addr = listener.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let dst = crate::move_link::MoveKey::generate("destination").unwrap();
        let src = crate::move_link::MoveKey::generate("source").unwrap();
        let config = crate::move_link::server_config(&dst, src.certificate_pem()).unwrap();
        let _link = listener.expect(addr, ID, config).await.unwrap();
        listener.forget(ID);
        let closed = async {
            while listener.listening().await.is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), closed)
            .await
            .expect("the listener closes");
        let refused = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if tokio::net::TcpStream::connect(addr).await.is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        refused.await.expect("nothing listens on the port");
    }

    /// Found live: an expectation that ended before the listener was bound left a wake-up
    /// behind, and the next listener closed the moment it opened. A new listener starts with no
    /// wake-up from an earlier one.
    #[tokio::test]
    async fn a_new_listener_ignores_an_earlier_moves_end() {
        let listener = Listener::default();
        listener.forget("an-earlier-move");
        let addr = listener.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(listener.listening().await, Some(addr), "still listening");
    }

    /// Found live: the controller writes both peers in one step, so the source may connect
    /// before the destination's run expects it, and the listener refuses that connection. The
    /// source tries again within its wait instead of failing the move.
    #[tokio::test]
    async fn a_source_that_connects_before_it_is_expected_gets_through_later() {
        let listener = Arc::new(Listener::default());
        let addr = listener.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let dst = crate::move_link::MoveKey::generate("destination").unwrap();
        let src = crate::move_link::MoveKey::generate("source").unwrap();
        let dst_pem = dst.certificate_pem().to_string();
        let src_pem = src.certificate_pem().to_string();
        let early = tokio::spawn(async move {
            connect(addr, ID, &src, &dst_pem, Duration::from_secs(10)).await
        });
        tokio::time::sleep(Duration::from_millis(600)).await;
        // The expectation the destination's run registers once it has the source's pin.
        let config = crate::move_link::server_config(&dst, &src_pem).unwrap();
        let link = listener.expect(addr, ID, config).await.unwrap();
        let mut got = tokio::time::timeout(Duration::from_secs(10), link)
            .await
            .expect("handed over")
            .unwrap();
        let mut sent = early.await.unwrap().expect("the early source got through");
        sent.write_all(b"ok").await.unwrap();
        sent.flush().await.unwrap();
        let mut buf = [0u8; 2];
        got.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ok");
    }
}
