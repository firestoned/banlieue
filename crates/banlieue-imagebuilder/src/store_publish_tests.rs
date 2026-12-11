// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::super::store_publish`].

#[cfg(test)]
mod tests {
    use super::super::*;
    use banlieue_oci::manifest::hex;
    use sha2::Sha256;
    use std::collections::BTreeSet;
    use std::io::{Read, Write};
    use std::time::Duration;

    const VMIMAGE: &str = "egress-gateway-dev";
    const GRACE: Duration = Duration::from_secs(3600);
    const OLD: Duration = Duration::from_secs(7200);
    const YOUNG: Duration = Duration::from_secs(60);

    fn sha_hex(data: &[u8]) -> String {
        hex(&Sha256::digest(data))
    }

    /// A raw "disk": compressible, with a hole of zeros, larger than one
    /// read buffer so chunking is exercised.
    fn disk() -> Vec<u8> {
        let mut v = vec![0u8; READ_CHUNK_FOR_TESTS * 2 + 17];
        v.extend((0..4096u32).flat_map(|i| i.to_le_bytes()));
        v
    }
    const READ_CHUNK_FOR_TESTS: usize = 1024 * 1024;

    struct Fixture {
        _dir: tempfile::TempDir,
        args: PublishArgs,
        raw: Vec<u8>,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("store");
        std::fs::create_dir(&store).expect("store dir");
        let raw = disk();
        let source = dir.path().join("image.raw");
        std::fs::File::create(&source)
            .and_then(|mut f| f.write_all(&raw))
            .expect("write raw");
        let args = PublishArgs {
            source,
            store_dir: store,
            vmimage: VMIMAGE.to_string(),
            expect_sha256: format!("sha256:{}", sha_hex(&raw)),
            keep: Vec::new(),
            gc_grace_secs: GRACE.as_secs(),
            termination_log: dir.path().join("termination-log"),
        };
        Fixture {
            _dir: dir,
            args,
            raw,
        }
    }

    #[test]
    fn the_store_file_name_is_the_vmimage_and_the_raw_hash() {
        assert_eq!(
            store_file_name("my-image", &"a".repeat(64)),
            format!("my-image-{}.raw.gz", "a".repeat(64))
        );
    }

    #[test]
    fn only_plain_gz_names_are_store_files() {
        let ok = format!("{VMIMAGE}-{}.raw.gz", "a".repeat(64));
        assert!(is_store_file_name(&ok));
        for bad in [
            "",
            ".hidden.raw.gz",
            "a/b.raw.gz",
            "..",
            "image.raw",
            "image.raw.gz.partial",
            "sp ace.raw.gz",
        ] {
            assert!(!is_store_file_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn publish_writes_a_gzip_named_by_vmimage_and_raw_hash() {
        let f = fixture();
        let out = publish_blocking(&f.args).expect("publish");
        let raw_hex = sha_hex(&f.raw);
        assert_eq!(out.file, store_file_name(VMIMAGE, &raw_hex));
        assert_eq!(out.raw_sha256, raw_hex);
        assert_eq!(out.raw_size, f.raw.len() as u64);

        let stored = std::fs::read(f.args.store_dir.join(&out.file)).expect("stored file");
        assert_eq!(out.compressed_size, stored.len() as u64);
        assert_eq!(out.compressed_sha256, sha_hex(&stored));
        assert!(stored.len() < f.raw.len(), "the disk compresses");

        let mut back = Vec::new();
        flate2::read::GzDecoder::new(&stored[..])
            .read_to_end(&mut back)
            .expect("gunzip");
        assert_eq!(back, f.raw);
    }

    #[test]
    fn publish_reports_through_the_termination_log() {
        let f = fixture();
        let out = publish_blocking(&f.args).expect("publish");
        let msg = std::fs::read_to_string(&f.args.termination_log).expect("log");
        let back: Published = serde_json::from_str(&msg).expect("json");
        assert_eq!(back, out);
        let json: serde_json::Value = serde_json::from_str(&msg).expect("json");
        assert!(json.get("rawSha256").is_some() && json.get("compressedSize").is_some());
    }

    /// A raw hash that is not the one the build measured stops the publish
    /// and leaves nothing in the store, not even a partial file.
    #[test]
    fn a_hash_mismatch_fails_and_leaves_the_store_empty() {
        let mut f = fixture();
        f.args.expect_sha256 = format!("sha256:{}", "0".repeat(64));
        let err = publish_blocking(&f.args).expect_err("mismatch");
        assert!(err.to_string().contains("does not match"), "{err}");
        let left: Vec<_> = std::fs::read_dir(&f.args.store_dir).expect("ls").collect();
        assert!(left.is_empty(), "{left:?}");
        assert!(!f.args.termination_log.exists());
    }

    #[test]
    fn expect_sha256_may_be_bare_hex() {
        let mut f = fixture();
        f.args.expect_sha256 = sha_hex(&f.raw);
        assert!(publish_blocking(&f.args).is_ok());
    }

    #[test]
    fn publishing_twice_is_idempotent() {
        let f = fixture();
        let a = publish_blocking(&f.args).expect("first");
        let b = publish_blocking(&f.args).expect("second");
        assert_eq!(a, b);
        assert_eq!(std::fs::read_dir(&f.args.store_dir).expect("ls").count(), 1);
    }

    #[test]
    fn a_missing_source_fails() {
        let mut f = fixture();
        f.args.source = f.args.source.with_file_name("nope.raw");
        assert!(publish_blocking(&f.args).is_err());
    }

    fn entry(name: &str, age: Duration) -> StoreEntry {
        StoreEntry {
            name: name.to_string(),
            age,
        }
    }

    #[test]
    fn gc_removes_unreferenced_old_store_files_only() {
        let kept = format!("a-{}.raw.gz", "1".repeat(64));
        let stale = format!("b-{}.raw.gz", "2".repeat(64));
        let young = format!("c-{}.raw.gz", "3".repeat(64));
        let entries = [
            entry(&kept, OLD),
            entry(&stale, OLD),
            entry(&young, YOUNG),
            entry("lost+found", OLD),
            entry("notes.txt", OLD),
        ];
        let keep = BTreeSet::from([kept.clone()]);
        assert_eq!(gc_candidates(&entries, &keep, GRACE), vec![stale]);
    }

    /// An abandoned partial file is removed after the grace period, never
    /// before (a publish may still be writing it).
    #[test]
    fn gc_removes_old_partial_files_but_not_young_ones() {
        let entries = [
            entry(".x.partial-1", OLD),
            entry(".y.partial-2", YOUNG),
            entry(".unrelated", OLD),
        ];
        assert_eq!(
            gc_candidates(&entries, &BTreeSet::new(), GRACE),
            vec![".x.partial-1".to_string()]
        );
    }

    #[test]
    fn sweep_deletes_candidates_on_disk() {
        let f = fixture();
        let stale = f
            .args
            .store_dir
            .join(format!("old-{}.raw.gz", "9".repeat(64)));
        std::fs::write(&stale, b"x").expect("write");
        let file = std::fs::File::open(&stale).expect("open");
        file.set_modified(std::time::SystemTime::now() - OLD)
            .expect("mtime");
        let removed = sweep_store(&f.args.store_dir, &BTreeSet::new(), GRACE).expect("sweep");
        assert_eq!(removed.len(), 1);
        assert!(!stale.exists());
    }

    /// The publish keeps what the controller named, and removes the rest.
    #[test]
    fn publish_sweeps_after_writing_and_never_removes_its_own_file() {
        let mut f = fixture();
        let stale = f
            .args
            .store_dir
            .join(format!("old-{}.raw.gz", "9".repeat(64)));
        std::fs::write(&stale, b"x").expect("write");
        std::fs::File::open(&stale)
            .expect("open")
            .set_modified(std::time::SystemTime::now() - OLD)
            .expect("mtime");
        f.args.keep = Vec::new();
        let out = publish_blocking(&f.args).expect("publish");
        assert!(!stale.exists(), "stale file removed");
        assert!(f.args.store_dir.join(&out.file).exists());
    }
}
