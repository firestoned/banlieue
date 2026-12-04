// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::move_stream`] (ADR-0127 Decision 7): a disk sent over an in-memory
//! stream, precopy then delta, arrives byte for byte.

#[cfg(test)]
mod tests {
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Seek, SeekFrom, Write};

    use tokio::io::duplex;

    use super::super::*;
    use crate::delta::DeltaOp;

    const MIB: u64 = 1 << 20;
    const ID: &str = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";

    fn write_at(f: &mut File, offset: u64, byte: u8, len: u64) {
        f.seek(SeekFrom::Start(offset)).unwrap();
        f.write_all(&vec![byte; usize::try_from(len).unwrap()])
            .unwrap();
    }

    fn bytes(path: &std::path::Path) -> Vec<u8> {
        let mut v = Vec::new();
        File::open(path).unwrap().read_to_end(&mut v).unwrap();
        v
    }

    /// A disk with data, a hole, data and a sparse tail.
    fn disk(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("os.raw");
        let mut f = File::create(&path).unwrap();
        write_at(&mut f, 0, 0xa5, MIB);
        write_at(&mut f, 3 * MIB, 0x5a, 2 * MIB + 17);
        f.set_len(8 * MIB).unwrap();
        f.sync_all().unwrap();
        path
    }

    #[tokio::test]
    async fn a_precopy_then_a_delta_arrives_byte_for_byte() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let src = disk(dir.path());
        let dst = dir.path().join("received.raw");
        let (mut tx, mut rx) = duplex(256 * 1024);

        // Precopy: the whole disk as it is.
        let sender = {
            let src = src.clone();
            tokio::spawn(async move {
                send_hello(&mut tx, ID, 8 * MIB).await.unwrap();
                let sent = send_precopy(&mut tx, &File::open(&src).unwrap())
                    .await
                    .unwrap();
                // Only data is sent: SEEK_DATA works in blocks, so each data range may be
                // rounded up to the next 4 KiB, never more.
                let written = MIB + 2 * MIB + 17;
                assert!(
                    (written..=written + 2 * 4096).contains(&sent),
                    "sent {sent} for {written} written"
                );
                tx
            })
        };
        let out = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&dst)
            .unwrap();
        let size = receive_hello(&mut rx, ID).await.unwrap();
        assert_eq!(size, 8 * MIB);
        assert_eq!(receive(&mut rx, &out, size).await.unwrap(), End::Precopy);
        let mut tx = sender.await.unwrap();
        assert_eq!(bytes(&src), bytes(&dst));

        // The guest writes and discards; the delta brings the copy up to date.
        let mut f = OpenOptions::new().write(true).open(&src).unwrap();
        write_at(&mut f, 6 * MIB, 0x77, MIB);
        rustix::fs::fallocate(
            &f,
            rustix::fs::FallocateFlags::PUNCH_HOLE | rustix::fs::FallocateFlags::KEEP_SIZE,
            0,
            MIB,
        )
        .unwrap();
        f.sync_all().unwrap();
        let ops = [
            DeltaOp::Punch {
                offset: 0,
                length: MIB,
            },
            DeltaOp::Copy {
                offset: 6 * MIB,
                length: MIB,
            },
        ];
        let sender = {
            let src = src.clone();
            tokio::spawn(async move {
                let sent = send_delta(&mut tx, &File::open(&src).unwrap(), &ops)
                    .await
                    .unwrap();
                assert_eq!(sent, MIB);
            })
        };
        assert_eq!(receive(&mut rx, &out, size).await.unwrap(), End::Delta);
        sender.await.unwrap();
        assert_eq!(bytes(&src), bytes(&dst));
    }

    #[tokio::test]
    async fn a_hello_for_another_move_is_refused() {
        let (mut tx, mut rx) = duplex(1024);
        send_hello(&mut tx, "another-move", MIB).await.unwrap();
        assert!(receive_hello(&mut rx, ID).await.is_err());
    }

    #[tokio::test]
    async fn a_write_past_the_disk_is_refused() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let out = File::create(dir.path().join("received.raw")).unwrap();
        let (mut tx, mut rx) = duplex(64 * 1024);
        // A peer that claims a 1 MiB disk and writes at 2 MiB.
        tokio::spawn(async move {
            send_frame_data(&mut tx, 2 * MIB, &[1u8; 16]).await.unwrap();
        });
        assert!(receive(&mut rx, &out, MIB).await.is_err());
        let (mut tx, mut rx) = duplex(64 * 1024);
        tokio::spawn(async move {
            send_frame_punch(&mut tx, MIB - 4, 8).await.unwrap();
        });
        assert!(receive(&mut rx, &out, MIB).await.is_err());
    }

    #[tokio::test]
    async fn a_chunk_larger_than_the_limit_is_refused() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let out = File::create(dir.path().join("received.raw")).unwrap();
        let (mut tx, mut rx) = duplex(64 * 1024);
        tokio::spawn(async move {
            // A header announcing more than MAX_CHUNK bytes.
            send_frame_header_only(&mut tx, 0, MAX_CHUNK + 1)
                .await
                .unwrap();
        });
        assert!(receive(&mut rx, &out, 64 * MIB).await.is_err());
    }

    #[tokio::test]
    async fn a_stream_that_ends_early_is_an_error() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let out = File::create(dir.path().join("received.raw")).unwrap();
        let (tx, mut rx) = duplex(1024);
        drop(tx);
        assert!(receive(&mut rx, &out, MIB).await.is_err());
    }

    // ---------------------------------------------------------- the taps' host-side MACs

    /// Found live: the destination VMM restores each tap's host-side MAC from the migrated
    /// config and, unprivileged, cannot set it. The source sends its taps' MACs so the
    /// destination's provider sets them first.
    #[tokio::test]
    async fn taps_arrive_as_sent() {
        let (mut tx, mut rx) = duplex(4096);
        let taps = vec![
            (
                "bch5c100752380".to_string(),
                [0xca, 0xb6, 0x76, 0xca, 0xfc, 0xc6],
            ),
            ("bch5c100752381".to_string(), [0x02, 0, 0, 0, 0, 1]),
        ];
        send_taps(&mut tx, &taps).await.unwrap();
        assert_eq!(receive_taps(&mut rx).await.unwrap(), taps);
        send_taps(&mut tx, &[]).await.unwrap();
        assert!(receive_taps(&mut rx).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn too_many_taps_or_a_bad_name_is_refused() {
        let many: Vec<_> = (0..=MAX_TAPS)
            .map(|i| (format!("bch{i:011}"), [2, 0, 0, 0, 0, 1]))
            .collect();
        let (mut tx, _rx) = duplex(1 << 16);
        assert!(send_taps(&mut tx, &many).await.is_err());
        for bad in ["", "a/b", "a-name-far-too-long-for-linux"] {
            let (mut tx, mut rx) = duplex(4096);
            send_frame_taps_unchecked(&mut tx, &[(bad.to_string(), [2, 0, 0, 0, 0, 1])])
                .await
                .unwrap();
            assert!(receive_taps(&mut rx).await.is_err(), "{bad:?}");
        }
    }
}
