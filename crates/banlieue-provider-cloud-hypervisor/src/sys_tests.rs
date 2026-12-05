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

    /// Reading an address needs no privilege; loopback's is all zeros. Setting loopback's own
    /// address is success without the privileged call, and a multicast address is refused.
    #[test]
    fn a_hardware_address_is_read_and_an_unchanged_one_is_not_written() {
        assert_eq!(hw_addr("lo").unwrap(), [0; 6]);
        set_hw_addr("lo", [0; 6]).unwrap();
        assert_eq!(
            set_hw_addr("lo", [1, 0, 0, 0, 0, 1]).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert!(hw_addr("no/such").is_err());
    }

    /// Run `ARP_FILTER` on a frame as the kernel would, for the five opcodes it
    /// uses; anything else fails the test rather than guessing. Returns the
    /// bytes kept (0 is dropped).
    fn run_arp_filter(frame: &[u8], pkttype: u32) -> u32 {
        let mut a: u32 = 0;
        let mut pc = 0_usize;
        loop {
            let i = ARP_FILTER[pc];
            match i.code {
                BPF_LDH_ABS => {
                    let at = i.k as usize;
                    let Some(b) = frame.get(at..at + 2) else {
                        return 0;
                    };
                    a = u32::from(u16::from_be_bytes([b[0], b[1]]));
                }
                BPF_LD_ABS => {
                    assert_eq!(i.k, SKF_AD_PKTTYPE, "the only word load is pkttype");
                    a = pkttype;
                }
                BPF_JEQ_K => {
                    pc += usize::from(if a == i.k { i.jt } else { i.jf });
                }
                BPF_RET_K => return i.k,
                other => panic!("opcode {other:#x} is not modelled"),
            }
            pc += 1;
        }
    }

    const PACKET_HOST: u32 = 0;
    const PACKET_BROADCAST: u32 = 1;
    const PACKET_OTHERHOST: u32 = 3;

    fn frame(ethertype: u16) -> Vec<u8> {
        let mut f = vec![0xff; 6];
        f.extend_from_slice(&[0x02, 0x7d, 0x4e, 0x2a, 0x9c, 0x00]);
        f.extend_from_slice(&ethertype.to_be_bytes());
        f.resize(60, 0);
        f
    }

    /// What the guest transmits arrives on its tap as host, broadcast or
    /// other-host traffic: its ARP is kept whole, whatever the destination.
    #[test]
    fn the_filter_keeps_the_arp_a_guest_transmits() {
        for pkttype in [PACKET_HOST, PACKET_BROADCAST, PACKET_OTHERHOST] {
            assert_eq!(run_arp_filter(&frame(0x0806), pkttype), ARP_FILTER_KEEP);
        }
    }

    /// ARP going toward the guest (the host's, or another port's forwarded by
    /// the bridge) is outgoing on the tap, and would teach the watcher an
    /// address the guest never claimed.
    #[test]
    fn the_filter_drops_arp_on_its_way_to_the_guest() {
        assert_eq!(run_arp_filter(&frame(0x0806), PACKET_OUTGOING), 0);
    }

    #[test]
    fn the_filter_drops_everything_that_is_not_arp() {
        for ethertype in [0x0800, 0x86dd, 0x8100, 0x8035, 0x0000, 0xffff] {
            for pkttype in [PACKET_HOST, PACKET_BROADCAST, PACKET_OUTGOING] {
                assert_eq!(
                    run_arp_filter(&frame(ethertype), pkttype),
                    0,
                    "{ethertype:#06x}"
                );
            }
        }
        assert_eq!(run_arp_filter(&[0; 13], PACKET_HOST), 0, "a runt frame");
    }

    /// The kernel rejects a program whose jumps leave it or that can fall off
    /// its end; check both here so a bad edit fails without privilege.
    #[test]
    fn the_filter_is_a_well_formed_program() {
        let n = ARP_FILTER.len();
        for (pc, i) in ARP_FILTER.iter().enumerate() {
            if i.code == BPF_JEQ_K {
                assert!(pc + 1 + usize::from(i.jt) < n, "jt at {pc}");
                assert!(pc + 1 + usize::from(i.jf) < n, "jf at {pc}");
            }
        }
        assert_eq!(ARP_FILTER[n - 1].code, BPF_RET_K);
        assert!(n <= usize::from(u16::MAX));
    }
}
