// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `artifact_fetch.rs`: the HTTP framing and the hash and size
//! checks are pure; the resume loop runs against an in-memory "pod" on a
//! `tokio::io::duplex` pair, so no cluster is involved.

#[cfg(test)]
mod tests {
    use super::super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use sha2::{Digest, Sha256};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const FILE: &str = "gw-0123.raw.gz";

    fn sha(bytes: &[u8]) -> String {
        hex_of(&Sha256::digest(bytes))
    }

    fn gzip(raw: &[u8]) -> Vec<u8> {
        let mut e = GzEncoder::new(Vec::new(), Compression::fast());
        e.write_all(raw).unwrap();
        e.finish().unwrap()
    }

    /// A raw "disk": data, a run of zeros big enough to become a hole, then
    /// pseudo-random bytes so the gzip stream is long enough to cut.
    fn raw_disk() -> Vec<u8> {
        let mut v = vec![0xAB_u8; 10_000];
        v.extend(std::iter::repeat_n(0_u8, 64 * 1024));
        let mut x: u32 = 0x1234_5678;
        v.extend((0..20_000_u32).map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x & 0xFF) as u8
        }));
        v
    }

    fn expected_for(raw: &[u8], gz: &[u8]) -> Expected {
        Expected {
            raw_sha256: sha(raw),
            raw_size: raw.len() as u64,
            compressed_sha256: sha(gz),
            compressed_size: gz.len() as u64,
        }
    }

    // ---- framing ----------------------------------------------------------

    #[test]
    fn a_first_request_has_no_range_and_a_resume_has_one() {
        let first = String::from_utf8(request_bytes(FILE, 0)).unwrap();
        assert_eq!(
            first,
            "GET /gw-0123.raw.gz HTTP/1.1\r\nHost: artifacts\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"
        );
        let resume = String::from_utf8(request_bytes(FILE, 1234)).unwrap();
        assert!(resume.contains("\r\nRange: bytes=1234-\r\n"), "{resume}");
        assert!(resume.ends_with("\r\n\r\n"));
    }

    #[test]
    fn a_head_is_parsed_once_complete() {
        let raw = b"HTTP/1.1 206 Partial Content\r\ncontent-length: 10\r\nContent-Range: bytes 90-99/100\r\n\r\nBODY";
        assert_eq!(parse_head(&raw[..20]).unwrap(), None, "incomplete");
        let (head, used) = parse_head(raw).unwrap().unwrap();
        assert_eq!(head.status, 206);
        assert_eq!(head.content_length, Some(10));
        assert_eq!(head.content_range, Some((90, 99, 100)));
        assert_eq!(&raw[used..], b"BODY");
    }

    #[test]
    fn a_malformed_head_is_refused() {
        for bad in [
            &b"garbage\r\n\r\n"[..],
            b"HTTP/1.1 abc OK\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n",
            b"HTTP/1.1 206 Partial\r\nContent-Range: bytes 1-x/9\r\n\r\n",
        ] {
            assert!(parse_head(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn a_head_that_never_ends_is_refused() {
        let long = vec![b'a'; MAX_HEAD_BYTES + 1];
        assert!(parse_head(&long).is_err());
    }

    fn head(status: u16, len: Option<u64>, range: Option<(u64, u64, u64)>) -> ResponseHead {
        ResponseHead {
            status,
            content_length: len,
            content_range: range,
            chunked: false,
        }
    }

    /// Each row: offset, head, and the body length it must yield or refuse.
    #[test]
    fn a_head_is_checked_against_the_offset_and_the_expected_size() {
        let total = 100;
        for (offset, h, ok) in [
            (0, head(200, Some(100), None), Some(100)),
            (0, head(206, Some(100), Some((0, 99, 100))), Some(100)),
            (40, head(206, Some(60), Some((40, 99, 100))), Some(60)),
            (40, head(200, Some(100), None), None),
            (40, head(206, Some(60), Some((41, 99, 100))), None),
            (40, head(206, Some(60), Some((40, 99, 101))), None),
            (40, head(206, Some(59), Some((40, 99, 100))), None),
            (0, head(200, Some(99), None), None),
            (0, head(200, None, None), None),
            (0, head(404, Some(0), None), None),
            (100, head(416, Some(0), None), None),
            (
                0,
                ResponseHead {
                    chunked: true,
                    ..head(200, Some(100), None)
                },
                None,
            ),
        ] {
            let got = check_head(&h, offset, total).ok();
            assert_eq!(got, ok, "offset {offset} head {h:?}");
        }
    }

    // ---- unpacking and verification --------------------------------------

    fn unpacker(dir: &std::path::Path, expected: &Expected) -> (Unpacker, std::path::PathBuf) {
        let path = dir.join("out.partial");
        let file = std::fs::File::create(&path).unwrap();
        (Unpacker::new(file, expected.clone()), path)
    }

    #[test]
    fn a_good_stream_unpacks_to_the_raw_bytes_and_verifies() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let expected = expected_for(&raw, &gz);
        let dir = tempfile::tempdir().unwrap();
        let (mut u, path) = unpacker(dir.path(), &expected);
        for chunk in gz.chunks(777) {
            u.write_compressed(chunk).unwrap();
        }
        let _file = u.finish().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), raw);
    }

    #[test]
    fn a_corrupted_stream_fails_the_compressed_hash_first() {
        let raw = raw_disk();
        let mut gz = gzip(&raw);
        let expected = expected_for(&raw, &gz);
        let last = gz.len() / 2;
        gz[last] ^= 0xFF;
        let dir = tempfile::tempdir().unwrap();
        let (mut u, _p) = unpacker(dir.path(), &expected);
        let wrote = gz.chunks(500).try_for_each(|c| u.write_compressed(c));
        // Either the gzip layer notices first, or the hash check does: never Ok.
        let result = wrote.and_then(|()| u.finish().map(|_| ()));
        assert!(result.is_err());
    }

    #[test]
    fn a_wrong_raw_hash_fails_closed() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let mut expected = expected_for(&raw, &gz);
        expected.raw_sha256 = "0".repeat(64);
        let dir = tempfile::tempdir().unwrap();
        let (mut u, _p) = unpacker(dir.path(), &expected);
        gz.chunks(4096).for_each(|c| u.write_compressed(c).unwrap());
        assert!(matches!(
            u.finish(),
            Err(FetchError::RawHashMismatch { .. })
        ));
    }

    #[test]
    fn a_wrong_compressed_hash_fails_closed() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let mut expected = expected_for(&raw, &gz);
        expected.compressed_sha256 = "f".repeat(64);
        let dir = tempfile::tempdir().unwrap();
        let (mut u, _p) = unpacker(dir.path(), &expected);
        gz.chunks(4096).for_each(|c| u.write_compressed(c).unwrap());
        assert!(matches!(
            u.finish(),
            Err(FetchError::CompressedHashMismatch { .. })
        ));
    }

    #[test]
    fn a_stream_longer_than_declared_is_refused_as_it_arrives() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let mut expected = expected_for(&raw, &gz);
        expected.compressed_size = gz.len() as u64 - 10;
        let dir = tempfile::tempdir().unwrap();
        let (mut u, _p) = unpacker(dir.path(), &expected);
        let result: Result<(), FetchError> =
            gz.chunks(1000).try_for_each(|c| u.write_compressed(c));
        assert!(matches!(result, Err(FetchError::Overrun { .. })));
    }

    #[test]
    fn a_short_stream_is_refused_at_the_end() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let expected = expected_for(&raw, &gz);
        let dir = tempfile::tempdir().unwrap();
        let (mut u, _p) = unpacker(dir.path(), &expected);
        u.write_compressed(&gz[..gz.len() - 5]).unwrap();
        assert!(matches!(u.finish(), Err(FetchError::Incomplete { .. })));
    }

    #[test]
    fn a_raw_size_that_differs_from_the_declared_one_is_refused() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let mut expected = expected_for(&raw, &gz);
        expected.raw_size += 4096;
        let dir = tempfile::tempdir().unwrap();
        let (mut u, _p) = unpacker(dir.path(), &expected);
        gz.chunks(4096).for_each(|c| u.write_compressed(c).unwrap());
        assert!(u.finish().is_err());
    }

    // ---- the resume loop against an in-memory pod ------------------------

    /// What the fake pod does on each connection.
    #[derive(Clone)]
    struct Pod {
        body: Arc<Vec<u8>>,
        /// Cut the n-th connection (0-based) after this many body bytes.
        cut_after: Arc<Vec<Option<usize>>>,
        /// Ignore `Range` and always answer 200 with the whole file.
        ignore_range: bool,
        /// Fail the first n connects outright.
        refuse_first: Arc<AtomicU32>,
        connections: Arc<AtomicUsize>,
        requested_offsets: Arc<std::sync::Mutex<Vec<u64>>>,
    }

    impl Pod {
        fn new(body: Vec<u8>) -> Self {
            Self {
                body: Arc::new(body),
                cut_after: Arc::new(Vec::new()),
                ignore_range: false,
                refuse_first: Arc::new(AtomicU32::new(0)),
                connections: Arc::new(AtomicUsize::new(0)),
                requested_offsets: Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
    }

    /// Take one from a counter that is above zero, atomically; false when it
    /// is already zero. A compare-exchange loop rather than `fetch_update`,
    /// which newer toolchains deprecate in favour of `try_update`, so this
    /// builds the same on every toolchain CI and a developer may have.
    fn take_one(counter: &AtomicU32) -> bool {
        let mut current = counter.load(Ordering::SeqCst);
        loop {
            if current == 0 {
                return false;
            }
            match counter.compare_exchange(current, current - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    #[async_trait::async_trait]
    impl Forwarder for Pod {
        async fn connect(&self) -> std::io::Result<Connection> {
            if take_one(&self.refuse_first) {
                return Err(std::io::Error::other("connection refused"));
            }
            let n = self.connections.fetch_add(1, Ordering::SeqCst);
            let (client, mut server) = tokio::io::duplex(8192);
            let pod = self.clone();
            tokio::spawn(async move {
                let mut req = Vec::new();
                let mut buf = [0_u8; 512];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(k) = server.read(&mut buf).await else {
                        return;
                    };
                    if k == 0 {
                        return;
                    }
                    req.extend_from_slice(&buf[..k]);
                }
                let text = String::from_utf8_lossy(&req).to_string();
                let offset = text
                    .lines()
                    .find_map(|l| l.strip_prefix("Range: bytes="))
                    .and_then(|r| r.trim_end_matches('-').parse::<u64>().ok())
                    .unwrap_or(0);
                pod.requested_offsets.lock().unwrap().push(offset);
                let total = pod.body.len() as u64;
                let (status, start) = if offset > 0 && !pod.ignore_range {
                    (206, offset)
                } else {
                    (200, 0)
                };
                let slice = &pod.body[usize::try_from(start).unwrap()..];
                let head = if status == 206 {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{}/{total}\r\n\r\n",
                        slice.len(),
                        total - 1
                    )
                } else {
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", slice.len())
                };
                let _ = server.write_all(head.as_bytes()).await;
                let cut = pod.cut_after.get(n).copied().flatten();
                let send = cut.map_or(slice.len(), |c| c.min(slice.len()));
                let _ = server.write_all(&slice[..send]).await;
                // Dropping `server` ends the stream: a cut connection or EOF.
            });
            Ok(Connection::new(Box::new(client)))
        }
    }

    fn policy() -> RetryPolicy {
        RetryPolicy {
            max_stalled_attempts: 3,
            backoff: std::time::Duration::ZERO,
        }
    }

    async fn run_fetch(
        pod: &Pod,
        raw: &[u8],
        gz: &[u8],
    ) -> (Result<FetchStats, FetchError>, Vec<u8>) {
        let expected = expected_for(raw, gz);
        let dir = tempfile::tempdir().unwrap();
        let (mut u, path) = unpacker(dir.path(), &expected);
        let result = fetch(pod, FILE, &mut u, &policy()).await;
        let out = match result {
            Ok(_) => {
                let _ = u.finish().unwrap();
                std::fs::read(&path).unwrap()
            }
            Err(_) => Vec::new(),
        };
        (result, out)
    }

    #[tokio::test]
    async fn a_clean_fetch_unpacks_the_disk() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let pod = Pod::new(gz.clone());
        let (result, out) = run_fetch(&pod, &raw, &gz).await;
        let stats = result.unwrap();
        assert_eq!(stats.bytes, gz.len() as u64);
        assert_eq!(stats.attempts, 1);
        assert_eq!(out, raw);
    }

    /// The point of Range: a cut mid-transfer resumes at the byte received,
    /// not from the start, and the result is identical.
    #[tokio::test]
    async fn a_cut_connection_resumes_where_it_stopped() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let mut pod = Pod::new(gz.clone());
        pod.cut_after = Arc::new(vec![Some(300), Some(200), None]);
        let (result, out) = run_fetch(&pod, &raw, &gz).await;
        let stats = result.unwrap();
        assert_eq!(stats.attempts, 3);
        assert_eq!(out, raw);
        assert_eq!(
            *pod.requested_offsets.lock().unwrap(),
            vec![0, 300, 500],
            "each retry asks for exactly the missing tail"
        );
    }

    #[tokio::test]
    async fn a_refused_connect_is_retried() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let pod = Pod::new(gz.clone());
        pod.refuse_first.store(2, Ordering::SeqCst);
        let (result, out) = run_fetch(&pod, &raw, &gz).await;
        assert!(result.is_ok());
        assert_eq!(out, raw);
    }

    /// A pod that keeps failing without delivering a byte is given up on.
    #[tokio::test]
    async fn a_pod_that_makes_no_progress_is_given_up_on() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let pod = Pod::new(gz.clone());
        pod.refuse_first.store(100, Ordering::SeqCst);
        let (result, _) = run_fetch(&pod, &raw, &gz).await;
        assert!(
            matches!(result, Err(FetchError::Stalled { .. })),
            "{result:?}"
        );
    }

    /// Progress resets the stall counter: many short cuts still finish.
    #[tokio::test]
    async fn steady_progress_is_never_a_stall() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let mut pod = Pod::new(gz.clone());
        pod.cut_after = Arc::new(vec![Some(2000); 40]);
        let (result, out) = run_fetch(&pod, &raw, &gz).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(out, raw);
    }

    /// A server that ignores Range cannot be resumed from: fail closed
    /// rather than splice a full body onto a partial one.
    #[tokio::test]
    async fn a_server_that_ignores_range_fails_closed_on_resume() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let mut pod = Pod::new(gz.clone());
        pod.ignore_range = true;
        pod.cut_after = Arc::new(vec![Some(300)]);
        let (result, _) = run_fetch(&pod, &raw, &gz).await;
        assert!(
            matches!(result, Err(FetchError::RangeIgnored)),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn a_pod_serving_the_wrong_bytes_fails_the_hash() {
        let raw = raw_disk();
        let gz = gzip(&raw);
        let mut wrong = gz.clone();
        let mid = wrong.len() / 3;
        wrong[mid] ^= 0x01;
        let pod = Pod::new(wrong);
        let expected = expected_for(&raw, &gz);
        let dir = tempfile::tempdir().unwrap();
        let (mut u, _p) = unpacker(dir.path(), &expected);
        let fetched = fetch(&pod, FILE, &mut u, &policy()).await;
        // The gzip layer or the hash check refuses it, never Ok end to end.
        let ok = fetched.is_ok() && u.finish().is_ok();
        assert!(!ok);
    }

    #[test]
    fn the_transfer_rate_is_reported_in_whole_mebibytes_per_second() {
        let s = FetchStats {
            bytes: 100 * 1024 * 1024,
            seconds: 4.0,
            attempts: 1,
        };
        assert_eq!(s.mib_per_second(), 25);
        assert_eq!(
            FetchStats {
                bytes: 5,
                seconds: 0.0,
                attempts: 1
            }
            .mib_per_second(),
            0
        );
    }
}
