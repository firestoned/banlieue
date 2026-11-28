// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `vmdk.rs`: the stream-optimized layout, read back by a
//! decoder written here from the VMDK 5.0 specification (not from the writer),
//! and cross-checked against `qemu-img` in an `#[ignore]`d test.

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use super::super::*;

    const SECTOR: usize = 512;
    const GRAIN: usize = GRAIN_BYTES;
    const NAME: &str = "disk.vmdk";

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    fn u64_at(b: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
    }

    fn write(raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        VmdkStream::new(Cursor::new(raw.to_vec()), raw.len() as u64, NAME)
            .expect("stream")
            .read_to_end(&mut out)
            .expect("read");
        out
    }

    /// Reads a stream-optimized VMDK back to the raw disk it describes, using
    /// only the specification's structures: the footer at the end, the grain
    /// directory it names, each grain table, each grain marker.
    fn decode(vmdk: &[u8]) -> Vec<u8> {
        let len = vmdk.len();
        // ... footer marker, footer, end-of-stream marker.
        let eos = &vmdk[len - SECTOR..];
        assert!(
            eos.iter().all(|b| *b == 0),
            "the end-of-stream marker is zero"
        );
        let footer_marker = &vmdk[len - 3 * SECTOR..len - 2 * SECTOR];
        assert_eq!(u64_at(footer_marker, 0), 1, "footer is one sector");
        assert_eq!(
            u32_at(footer_marker, 8),
            0,
            "metadata markers carry no size"
        );
        assert_eq!(u32_at(footer_marker, 12), 3, "marker type: footer");
        let footer = &vmdk[len - 2 * SECTOR..len - SECTOR];
        assert_eq!(&footer[0..4], b"KDMV");
        let capacity = usize::try_from(u64_at(footer, 12)).unwrap();
        let gd_sector = usize::try_from(u64_at(footer, 56)).unwrap();
        assert_ne!(
            u64_at(footer, 56),
            u64::MAX,
            "the footer names the directory"
        );

        let grains = capacity.div_ceil(GRAIN_SECTORS as usize);
        let gts = grains.div_ceil(GTES_PER_GT as usize);
        let mut raw = vec![0u8; capacity * SECTOR];
        for gt_index in 0..gts {
            let gt_sector =
                usize::try_from(u32_at(vmdk, gd_sector * SECTOR + gt_index * 4)).unwrap();
            // The grain table is preceded by its own marker.
            let gt_marker = &vmdk[(gt_sector - 1) * SECTOR..gt_sector * SECTOR];
            assert_eq!(u32_at(gt_marker, 12), 1, "marker type: grain table");
            for entry in 0..GTES_PER_GT as usize {
                let grain = gt_index * GTES_PER_GT as usize + entry;
                if grain >= grains {
                    break;
                }
                let marker_sector =
                    usize::try_from(u32_at(vmdk, gt_sector * SECTOR + entry * 4)).unwrap();
                if marker_sector == 0 {
                    continue; // an omitted, all-zero grain
                }
                let at = marker_sector * SECTOR;
                let lba = usize::try_from(u64_at(vmdk, at)).unwrap();
                let size = usize::try_from(u32_at(vmdk, at + 8)).unwrap();
                assert_eq!(
                    lba,
                    grain * GRAIN_SECTORS as usize,
                    "the marker names its grain"
                );
                let mut data = Vec::new();
                flate2::read::ZlibDecoder::new(&vmdk[at + 12..at + 12 + size])
                    .read_to_end(&mut data)
                    .expect("a zlib grain");
                assert_eq!(data.len(), GRAIN, "a grain inflates to its full size");
                raw[lba * SECTOR..lba * SECTOR + GRAIN].copy_from_slice(&data);
            }
        }
        raw
    }

    /// A disk that is mostly zero with data scattered across several grain
    /// tables' worth of grains.
    fn sparse_disk(grains: usize) -> Vec<u8> {
        let mut raw = vec![0u8; grains * GRAIN];
        for g in (0..grains).filter(|g| g % 7 == 0 || *g == grains - 1) {
            for (i, byte) in raw[g * GRAIN..(g + 1) * GRAIN].iter_mut().enumerate() {
                *byte = u8::try_from((g + i) % 251).unwrap();
            }
        }
        raw
    }

    #[test]
    fn the_header_declares_a_compressed_stream_with_markers() {
        let out = write(&sparse_disk(4));
        assert_eq!(&out[0..4], b"KDMV");
        assert_eq!(u32_at(&out, 4), 3, "version 3 carries compression");
        assert_eq!(u32_at(&out, 8), 0x0003_0001, "valid, compressed, markers");
        assert_eq!(u64_at(&out, 12), 4 * GRAIN_SECTORS);
        assert_eq!(u64_at(&out, 20), GRAIN_SECTORS);
        assert_eq!(u64_at(&out, 28), 1, "the descriptor follows the header");
        assert_eq!(u64_at(&out, 36), DESCRIPTOR_SECTORS);
        assert_eq!(u32_at(&out, 44), GTES_PER_GT);
        assert_eq!(u64_at(&out, 48), 0, "no redundant directory");
        assert_eq!(u64_at(&out, 56), u64::MAX, "the directory is at the end");
        assert_eq!(u64_at(&out, 64), OVERHEAD_SECTORS);
        assert_eq!(&out[73..77], b"\n \r\n");
        assert_eq!(u16::from_le_bytes([out[77], out[78]]), 1, "deflate");
    }

    #[test]
    fn the_descriptor_names_the_type_and_extent() {
        let out = write(&sparse_disk(2));
        let text =
            String::from_utf8_lossy(&out[SECTOR..SECTOR * (1 + DESCRIPTOR_SECTORS as usize)]);
        let text = text.trim_end_matches('\0');
        assert!(text.starts_with("# Disk DescriptorFile\n"), "{text}");
        assert!(text.contains("createType=\"streamOptimized\""), "{text}");
        assert!(
            text.contains(&format!("RW {} SPARSE \"{NAME}\"", 2 * GRAIN_SECTORS)),
            "{text}"
        );
    }

    #[test]
    fn the_first_grain_starts_after_the_overhead() {
        let mut raw = vec![0u8; 2 * GRAIN];
        raw[GRAIN] = 1;
        let out = write(&raw);
        let at = usize::try_from(OVERHEAD_SECTORS).unwrap() * SECTOR;
        assert_eq!(u64_at(&out, at), GRAIN_SECTORS, "the marker names grain 1");
    }

    #[test]
    fn a_round_trip_returns_the_disk() {
        // 600 grains: two grain tables (512 entries each).
        let raw = sparse_disk(600);
        assert_eq!(decode(&write(&raw)), raw);
    }

    #[test]
    fn all_zero_grains_are_omitted() {
        let zeros = vec![0u8; 8 * GRAIN];
        let out = write(&zeros);
        let markers_and_tables = out.len() - usize::try_from(OVERHEAD_SECTORS).unwrap() * SECTOR;
        // Grain table marker + table (1 + 4 sectors), directory marker +
        // directory (1 + 1), footer marker + footer (1 + 1), end of stream
        // (1): no grain at all.
        assert_eq!(markers_and_tables, 10 * SECTOR);
        assert_eq!(decode(&out), zeros);
    }

    #[test]
    fn a_disk_that_is_not_a_whole_grain_is_padded_with_zeros() {
        let mut raw = vec![0u8; GRAIN + 1000];
        raw[GRAIN + 999] = 9;
        let out = write(&raw);
        assert_eq!(u64_at(&out, 12), 2 * GRAIN_SECTORS, "capacity rounds up");
        let decoded = decode(&out);
        assert_eq!(&decoded[..raw.len()], &raw[..]);
        assert!(decoded[raw.len()..].iter().all(|b| *b == 0));
    }

    #[test]
    fn data_is_compressed() {
        let raw = vec![0xABu8; 16 * GRAIN];
        // 64 KiB of fixed overhead, then about a sector per identical grain.
        assert!(write(&raw).len() < raw.len() / 8);
    }

    #[test]
    fn an_empty_disk_is_refused() {
        let err = VmdkStream::new(Cursor::new(Vec::new()), 0, NAME)
            .err()
            .expect("refused");
        assert_eq!(err, VmdkError::Empty);
    }

    #[test]
    fn a_name_that_would_break_the_descriptor_is_refused() {
        for name in ["", "a\"b.vmdk", "a\nb.vmdk"] {
            let err = VmdkStream::new(Cursor::new(vec![0u8; 8]), 8, name)
                .err()
                .expect(name);
            assert!(matches!(err, VmdkError::InvalidName(_)), "{name:?}");
        }
    }

    #[test]
    fn a_reader_shorter_than_declared_is_an_error_not_a_short_image() {
        let mut stream = VmdkStream::new(Cursor::new(vec![1u8; 100]), GRAIN as u64, NAME).unwrap();
        let err = stream.read_to_end(&mut Vec::new()).expect_err("short");
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn small_reads_return_the_same_bytes() {
        let raw = sparse_disk(5);
        let whole = write(&raw);
        let mut stream = VmdkStream::new(Cursor::new(raw.clone()), raw.len() as u64, NAME).unwrap();
        let mut pieces = Vec::new();
        let mut buf = [0u8; 37];
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            pieces.extend_from_slice(&buf[..n]);
        }
        assert_eq!(pieces, whole);
    }

    #[test]
    fn the_stream_reports_its_capacity() {
        let stream = VmdkStream::new(Cursor::new(vec![0u8; 10]), 10, NAME).unwrap();
        assert_eq!(stream.capacity_sectors(), GRAIN_SECTORS);
    }

    /// The real check: QEMU's own reader accepts what the writer produced and
    /// converts it back to the raw disk. Needs `qemu-img` on PATH; a missing
    /// binary fails the run, never skips it.
    #[test]
    #[ignore = "needs qemu-img: cargo test -p banlieue-diskformat -- --ignored"]
    fn qemu_img_reads_the_stream_back_to_the_same_disk() {
        use std::process::Command;
        let dir = tempfile::tempdir().expect("tempdir");
        let raw = sparse_disk(600);
        let vmdk_path = dir.path().join(NAME);
        std::fs::write(&vmdk_path, write(&raw)).expect("write vmdk");
        let back_path = dir.path().join("back.raw");

        let info = Command::new("qemu-img")
            .args(["info", "--output=json"])
            .arg(&vmdk_path)
            .output()
            .expect("qemu-img must be installed to run this test");
        let info = String::from_utf8_lossy(&info.stdout).into_owned();
        assert!(info.contains("\"format\": \"vmdk\""), "{info}");
        assert!(
            info.contains(&format!("\"virtual-size\": {}", raw.len())),
            "{info}"
        );

        let status = Command::new("qemu-img")
            .args(["convert", "-O", "raw"])
            .arg(&vmdk_path)
            .arg(&back_path)
            .status()
            .expect("qemu-img convert");
        assert!(status.success(), "qemu-img could not read the VMDK");
        assert_eq!(std::fs::read(&back_path).expect("read back"), raw);
    }
}
