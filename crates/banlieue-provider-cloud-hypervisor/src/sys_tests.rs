// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `sys.rs` that need no privilege. Tap and bridge calls are
//! exercised for real in `tests/live_sys.rs`, inside a user+network
//! namespace.

#[cfg(test)]
mod tests {
    use super::super::*;

    #[test]
    fn interface_names_that_do_not_fit_are_refused_before_any_syscall() {
        assert!(ifreq_named("").is_err());
        assert!(ifreq_named("sixteen-chars-xx").is_err());
        assert!(ifreq_named("nul\0inside").is_err());
        assert!(ifreq_named("bch0f3c9a1e5b0").is_ok());
    }

    /// The kernel's own rule (dev_valid_name): not "." or "..", no '/',
    /// ':' or whitespace. Checked here too, so nothing reaches a syscall or
    /// a sysfs path that the kernel would not accept as a name.
    #[test]
    fn interface_names_follow_the_kernels_rules() {
        for bad in [
            ".",
            "..",
            "a b",
            "a:b",
            "a/b",
            "tab\there",
            "",
            "sixteen-chars-xx",
        ] {
            assert!(!valid_ifname(bad), "{bad:?}");
            assert!(ifreq_named(bad).is_err(), "{bad:?}");
        }
        for good in [
            "lo",
            "br0",
            "virbr0",
            "bch0f3c9a1e5b0",
            "enp9s0",
            "fifteen-chars-x",
        ] {
            assert!(valid_ifname(good), "{good:?}");
        }
        assert!(
            !interface_exists(".."),
            ".. is /sys/class, not an interface"
        );
        assert!(master_of("..").is_none());
    }

    /// Our `ifreq` must be byte-for-byte the kernel's: the ioctls read and
    /// write exactly `size_of::<libc::ifreq>()` bytes through the pointer.
    #[test]
    fn our_ifreq_has_the_kernels_layout() {
        assert_eq!(
            std::mem::size_of::<IfReq>(),
            std::mem::size_of::<libc::ifreq>()
        );
        assert_eq!(
            std::mem::align_of::<IfReq>(),
            std::mem::align_of::<libc::ifreq>()
        );
        let mut r = ifreq_named("br0").unwrap();
        assert_eq!(&r.name[..4], b"br0\0");
        r.set_flags(0x1043);
        assert_eq!(r.flags(), 0x1043);
        r.set_ifindex(7);
        assert_eq!(&r.data[..4], &7_i32.to_ne_bytes());
    }

    #[test]
    fn loopback_exists_and_a_made_up_interface_does_not() {
        assert!(interface_exists("lo"));
        assert!(!interface_exists("bchdoesnotexist"));
        assert!(!interface_exists("../lo"));
        assert!(!interface_exists(""));
    }

    #[test]
    fn deleting_an_absent_tap_is_success() {
        assert!(delete_persistent_tap("bchabsent00").is_ok());
    }

    /// The probe must answer what `clone_file` will actually do in the same
    /// directory, whatever filesystem the test runs on (ext4, XFS, tmpfs).
    #[test]
    fn supports_reflink_agrees_with_clone_file() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.raw");
        std::fs::write(&src, vec![1u8; 4096]).unwrap();
        let (_file, kind) = clone_file(&src, &dir.path().join("dst.raw")).unwrap();
        let probed = supports_reflink(dir.path()).unwrap();
        assert_eq!(probed, kind == CloneKind::Reflink);
    }

    /// The probe leaves nothing behind: it runs in a directory guests' disks
    /// live in, on every reconcile.
    #[test]
    fn supports_reflink_leaves_no_files() {
        let dir = tempfile::tempdir().unwrap();
        supports_reflink(dir.path()).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn supports_reflink_errors_on_a_missing_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(supports_reflink(&dir.path().join("absent")).is_err());
    }

    #[test]
    fn clone_file_copies_content_and_refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("image.raw");
        std::fs::write(&src, b"kairos").unwrap();
        let dst = dir.path().join("os.raw");
        let (_file, kind) = clone_file(&src, &dst).unwrap();
        assert!(matches!(kind, CloneKind::Reflink | CloneKind::Copy));
        assert_eq!(std::fs::read(&dst).unwrap(), b"kairos");
        // Never clobber an existing OS disk: it may hold an installed guest.
        assert!(clone_file(&src, &dst).is_err());
    }

    #[test]
    fn effective_ids_match_the_process() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("probe");
        std::fs::write(&f, b"").unwrap();
        let m = std::fs::metadata(&f).unwrap();
        assert_eq!(m.uid(), effective_uid());
        assert_eq!(m.gid(), effective_gid());
    }

    /// The destination is opened O_CREAT|O_EXCL, which never follows a
    /// symlink; the fallback copy goes into that same open file, never back
    /// through the path. A symlink planted at the destination is refused and
    /// its target left alone.
    #[test]
    fn clone_file_never_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("image.raw");
        std::fs::write(&src, b"kairos").unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"precious").unwrap();
        let dst = dir.path().join("os.raw.tmp");
        std::os::unix::fs::symlink(&victim, &dst).unwrap();
        assert!(clone_file(&src, &dst).is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
    }

    /// Without reflink (tmpfs, ext4) the copy keeps the source's holes: an
    /// OS disk cloned from a 20 GiB image must not allocate 20 GiB. A hole
    /// at the end still counts toward the length.
    #[test]
    fn a_fallback_copy_stays_sparse() {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::unix::fs::MetadataExt;
        const MIB: u64 = 1024 * 1024;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("image.raw");
        let mut f = std::fs::File::create(&src).unwrap();
        f.write_all(b"MBR").unwrap();
        f.seek(SeekFrom::Start(9 * MIB)).unwrap();
        f.write_all(b"data").unwrap();
        f.set_len(32 * MIB).unwrap();
        drop(f);

        let dst = dir.path().join("os.raw");
        let (_file, _kind) = clone_file(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), std::fs::read(&src).unwrap());
        let allocated = std::fs::metadata(&dst).unwrap().blocks() * 512;
        assert!(allocated < 2 * MIB, "{allocated} bytes allocated");
    }

    /// FIEMAP as the move's delta reads it (ADR-0127 Decision 7): data and holes where they
    /// were written, and after a reflink every extent shared. In the crate directory, not
    /// `/tmp`, which is tmpfs on Debian and has no FIEMAP.
    #[test]
    fn extents_report_data_holes_and_sharing() {
        use crate::delta::{DeltaOp, delta};
        use std::io::{Seek, SeekFrom, Write};
        const MIB: u64 = 1 << 20;
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("os.raw");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&vec![0xa5; MIB as usize]).unwrap();
        f.seek(SeekFrom::Start(4 * MIB)).unwrap();
        f.write_all(&vec![0x5a; MIB as usize]).unwrap();
        f.set_len(8 * MIB).unwrap();
        f.sync_all().unwrap();
        let written = extents(&f).unwrap();
        assert!(written.iter().all(|e| !e.shared), "{written:?}");
        assert_eq!(
            delta(&written, 8 * MIB),
            vec![
                DeltaOp::Copy {
                    offset: 0,
                    length: MIB
                },
                DeltaOp::Punch {
                    offset: MIB,
                    length: 3 * MIB
                },
                DeltaOp::Copy {
                    offset: 4 * MIB,
                    length: MIB
                },
                DeltaOp::Punch {
                    offset: 5 * MIB,
                    length: 3 * MIB
                },
            ]
        );
        if supports_reflink(dir.path()).unwrap() {
            let (_clone, kind) = clone_file(&path, &dir.path().join("os.raw.move")).unwrap();
            assert_eq!(kind, CloneKind::Reflink);
            let after = extents(&std::fs::File::open(&path).unwrap()).unwrap();
            assert!(after.iter().all(|e| e.shared), "{after:?}");
            assert!(
                delta(&after, 8 * MIB)
                    .iter()
                    .all(|op| matches!(op, DeltaOp::Punch { .. }))
            );
        }
    }

    // ------------------------------------------------------------------
    // The packet filter on the ARP socket (ADR-0179)
    // ------------------------------------------------------------------

    /// `PACKET_HOST` and `PACKET_BROADCAST`: frames the guest sent, as the tap
    /// receives them. `PACKET_OUTGOING`: frames toward the guest.
    const HOST: u32 = 0;
    const BROADCAST: u32 = 1;

    /// Run `program` as the kernel would on `frame` of `pkttype`, for the
    /// handful of classic BPF instructions it may use; any other is a test
    /// failure. Returns how many bytes the kernel would keep (0: dropped).
    fn run(program: &[libc::sock_filter], frame: &[u8], pkttype: u32) -> u32 {
        let mut a: u32 = 0;
        let mut pc = 0_usize;
        loop {
            let ins = program[pc];
            pc += 1;
            match ins.code {
                // ldh [k]: a big-endian half-word from the frame; out of
                // bounds drops the frame, as the kernel does.
                0x28 => {
                    let k = ins.k as usize;
                    let Some(b) = frame.get(k..k + 2) else { return 0 };
                    a = u32::from(u16::from_be_bytes([b[0], b[1]]));
                }
                // ld [k] with k in the ancillary area: only pkttype is used.
                0x20 => {
                    assert_eq!(ins.k, 0xffff_f004, "only SKF_AD_PKTTYPE is read");
                    a = pkttype;
                }
                // jeq #k, jt, jf
                0x15 => pc += usize::from(if a == ins.k { ins.jt } else { ins.jf }),
                // ret #k
                0x06 => return ins.k,
                other => panic!("instruction {other:#x} is not expected in the ARP filter"),
            }
        }
    }

    fn frame(ethertype: u16) -> Vec<u8> {
        let mut f = vec![0xff; 6];
        f.extend_from_slice(&[0x02, 0, 0, 0, 0, 1]);
        f.extend_from_slice(&ethertype.to_be_bytes());
        f.resize(60, 0);
        f
    }

    #[test]
    fn the_filter_keeps_the_arp_a_guest_sends() {
        let p = arp_filter();
        assert!(run(&p, &frame(0x0806), BROADCAST) > 0);
        assert!(run(&p, &frame(0x0806), HOST) > 0);
    }

    #[test]
    fn the_filter_drops_everything_else_the_guest_sends() {
        let p = arp_filter();
        for ethertype in [0x0800, 0x86dd, 0x8100, 0x8035] {
            assert_eq!(run(&p, &frame(ethertype), BROADCAST), 0, "{ethertype:#06x}");
        }
        assert_eq!(run(&p, &frame(0x0806)[..13], BROADCAST), 0, "too short");
    }

    /// What the host sends toward the guest, the other guests' broadcasts the
    /// bridge floods out of this tap included, is never the guest's.
    #[test]
    fn the_filter_drops_arp_sent_toward_the_guest() {
        assert_eq!(run(&arp_filter(), &frame(0x0806), PACKET_OUTGOING), 0);
    }

    /// The kernel keeps at most `ret`'s bytes: a whole padded ARP frame fits.
    #[test]
    fn the_filter_keeps_a_whole_arp_frame() {
        assert!(run(&arp_filter(), &frame(0x0806), BROADCAST) >= 60);
    }
}
