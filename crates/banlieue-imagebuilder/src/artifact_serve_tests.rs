// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::artifact_serve`] (ADR-0190 Decision 4).

#[cfg(test)]
mod tests {
    use super::super::*;
    use clap::Parser;
    use std::path::Path;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    // ---- file names ----

    #[test]
    fn only_plain_raw_gz_names_are_served() {
        let good = [
            "a.raw.gz",
            "debian13-gateway-0123abcd.raw.gz",
            "My_Image.v1.2-ff.raw.gz",
        ];
        for name in good {
            assert!(is_valid_file_name(name), "{name} should be served");
        }
        let bad = [
            "",
            ".raw.gz",
            "..raw.gz",
            ".hidden.raw.gz",
            "a.raw",
            "a.gz",
            "a.raw.gz.tmp",
            "a.RAW.GZ",
            "a/b.raw.gz",
            "../a.raw.gz",
            "a\\b.raw.gz",
            "a b.raw.gz",
            "a%2eb.raw.gz",
            "a?x.raw.gz",
            "a\u{e9}.raw.gz",
            "a\0.raw.gz",
            "notes.txt",
        ];
        for name in bad {
            assert!(!is_valid_file_name(name), "{name:?} must be refused");
        }
    }

    #[test]
    fn a_name_longer_than_the_file_system_limit_is_refused() {
        let ok = format!("{}.raw.gz", "a".repeat(MAX_NAME_BYTES - ".raw.gz".len()));
        assert!(is_valid_file_name(&ok));
        let too_long = format!("{}.raw.gz", "a".repeat(MAX_NAME_BYTES));
        assert!(!is_valid_file_name(&too_long));
    }

    // ---- Range ----

    const LEN: u64 = 1000;

    fn partial(start: u64, end: u64) -> RangeOutcome {
        RangeOutcome::Partial { start, end }
    }

    #[test]
    fn range_parsing_table() {
        let cases: [(&str, u64, RangeOutcome); 17] = [
            ("bytes=0-99", LEN, partial(0, 99)),
            ("bytes=900-", LEN, partial(900, 999)),
            ("bytes=-100", LEN, partial(900, 999)),
            ("bytes=-5000", LEN, partial(0, 999)),
            ("bytes=500-2000", LEN, partial(500, 999)),
            ("bytes=0-0", LEN, partial(0, 0)),
            ("bytes=999-999", LEN, partial(999, 999)),
            ("  bytes= 10-19 ", LEN, partial(10, 19)),
            // Unsatisfiable: nothing of the file is in the range.
            ("bytes=-0", LEN, RangeOutcome::Unsatisfiable),
            ("bytes=1000-", LEN, RangeOutcome::Unsatisfiable),
            ("bytes=5000-6000", LEN, RangeOutcome::Unsatisfiable),
            ("bytes=0-", 0, RangeOutcome::Unsatisfiable),
            // Ignored (served in full): not a single valid byte range.
            ("bytes=99-0", LEN, RangeOutcome::Full),
            ("bytes=0-99,200-299", LEN, RangeOutcome::Full),
            ("bytes=99999999999999999999-", LEN, RangeOutcome::Full),
            ("items=0-1", LEN, RangeOutcome::Full),
            ("bytes=a-b", LEN, RangeOutcome::Full),
        ];
        for (header, len, want) in cases {
            assert_eq!(parse_range(header, len), want, "Range: {header} over {len}");
        }
    }

    #[test]
    fn range_edge_cases_do_not_overflow() {
        let max = u64::MAX;
        assert_eq!(parse_range("bytes=0-", max), partial(0, max - 1));
        assert_eq!(
            parse_range(&format!("bytes=-{max}"), max),
            partial(0, max - 1)
        );
        assert_eq!(
            parse_range(&format!("bytes={max}-"), max),
            RangeOutcome::Unsatisfiable
        );
        assert_eq!(parse_range("bytes=", LEN), RangeOutcome::Full);
        assert_eq!(parse_range("bytes=-", LEN), RangeOutcome::Full);
        assert_eq!(parse_range("", LEN), RangeOutcome::Full);
    }

    // ---- request head ----

    #[test]
    fn a_request_head_is_parsed() {
        let head = b"GET /a.raw.gz HTTP/1.1\r\nHost: x\r\nrAnGe: bytes=1-2\r\n\r\n";
        let req = parse_request_head(head).expect("parses");
        assert_eq!(req.method, Method::Get);
        assert_eq!(req.target, "/a.raw.gz");
        assert_eq!(req.range.as_deref(), Some("bytes=1-2"));

        let head = b"HEAD /a.raw.gz HTTP/1.0\r\n\r\n";
        let req = parse_request_head(head).expect("parses");
        assert_eq!(req.method, Method::Head);
        assert_eq!(req.range, None);

        let head = b"DELETE /a.raw.gz HTTP/1.1\r\n\r\n";
        assert_eq!(
            parse_request_head(head).expect("parses").method,
            Method::Other
        );
    }

    #[test]
    fn two_range_headers_are_ignored() {
        let head = b"GET /a.raw.gz HTTP/1.1\r\nRange: bytes=0-1\r\nRange: bytes=2-3\r\n\r\n";
        assert_eq!(parse_request_head(head).expect("parses").range, None);
    }

    #[test]
    fn a_malformed_request_head_is_refused() {
        let bad: [&[u8]; 6] = [
            b"",
            b"\r\n\r\n",
            b"GET\r\n\r\n",
            b"GET /a.raw.gz\r\n\r\n",
            b"GET /a.raw.gz HTTP/2.0\r\n\r\n",
            b"GET /a.raw.gz HTTP/1.1 extra\r\n\r\n",
        ];
        for head in bad {
            assert!(parse_request_head(head).is_none(), "{head:?}");
        }
        assert!(parse_request_head(b"GET /\xff HTTP/1.1\r\n\r\n").is_none());
    }

    // ---- arguments ----

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn arguments_default_to_the_store_mount_and_port() {
        let args = Wrapper::parse_from(["serve"]).args;
        assert_eq!(args.dir, Path::new(DEFAULT_DIR));
        assert_eq!(args.listen, DEFAULT_LISTEN.parse().expect("socket address"));
        let args = Wrapper::parse_from(["serve", "--dir", "/x", "--listen", "127.0.0.1:1"]).args;
        assert_eq!(args.dir, Path::new("/x"));
    }

    // ---- the server, in process ----

    /// A reply split at the blank line.
    struct Reply {
        head: String,
        body: Vec<u8>,
    }

    impl Reply {
        fn status(&self) -> &str {
            self.head.lines().next().unwrap_or_default()
        }

        fn header(&self, name: &str) -> Option<String> {
            self.head.lines().skip(1).find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
            })
        }
    }

    /// Serve `dir` on an ephemeral loopback port.
    async fn start(dir: &Path) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let dir = dir.to_path_buf();
        tokio::spawn(async move {
            let _ = serve(listener, dir).await;
        });
        addr
    }

    /// Send `raw` and read until the server closes the connection.
    async fn exchange(addr: SocketAddr, raw: &str) -> Reply {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream.write_all(raw.as_bytes()).await.expect("write");
        let mut all = Vec::new();
        stream.read_to_end(&mut all).await.expect("read");
        let split = all
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("a blank line ends the head");
        Reply {
            head: String::from_utf8(all[..split].to_vec()).expect("utf-8 head"),
            body: all[split + 4..].to_vec(),
        }
    }

    fn get(path: &str) -> String {
        format!("GET {path} HTTP/1.1\r\nHost: store\r\n\r\n")
    }

    /// Bytes that differ at every position, so a wrong offset shows.
    fn pattern(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| u8::try_from(i % 251).expect("fits"))
            .collect()
    }

    /// Three chunks and a bit, so the copy loop crosses its boundaries.
    fn big_len() -> usize {
        READ_CHUNK_BYTES * 3 + 7
    }

    struct Fixture {
        root: tempfile::TempDir,
        addr: SocketAddr,
        data: Vec<u8>,
    }

    async fn fixture() -> Fixture {
        let root = tempfile::tempdir().expect("tempdir");
        let store = root.path().join("store");
        std::fs::create_dir(&store).expect("store dir");
        let data = pattern(big_len());
        std::fs::write(store.join("a.raw.gz"), &data).expect("file");
        std::fs::write(store.join("notes.txt"), b"not an image").expect("txt");
        std::fs::create_dir(store.join("d.raw.gz")).expect("dir named like an image");
        std::fs::write(root.path().join("secret.raw.gz"), b"outside the store").expect("secret");
        std::os::unix::fs::symlink(root.path().join("secret.raw.gz"), store.join("link.raw.gz"))
            .expect("symlink");
        let addr = start(&store).await;
        Fixture { root, addr, data }
    }

    #[tokio::test]
    async fn get_streams_the_whole_file() {
        let fx = fixture().await;
        let reply = exchange(fx.addr, &get("/a.raw.gz")).await;
        assert_eq!(reply.status(), "HTTP/1.1 200 OK");
        assert_eq!(reply.body, fx.data);
        assert_eq!(
            reply.header("content-length"),
            Some(fx.data.len().to_string())
        );
        assert_eq!(reply.header("accept-ranges").as_deref(), Some("bytes"));
        assert_eq!(reply.header("connection").as_deref(), Some("close"));
        let etag = reply.header("etag").expect("etag");
        assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
        drop(fx.root);
    }

    #[tokio::test]
    async fn head_has_the_headers_and_no_body() {
        let fx = fixture().await;
        let reply = exchange(fx.addr, "HEAD /a.raw.gz HTTP/1.1\r\nHost: s\r\n\r\n").await;
        assert_eq!(reply.status(), "HTTP/1.1 200 OK");
        assert_eq!(
            reply.header("content-length"),
            Some(fx.data.len().to_string())
        );
        assert!(reply.body.is_empty());
    }

    #[tokio::test]
    async fn a_range_is_answered_with_exactly_those_bytes() {
        let fx = fixture().await;
        let len = fx.data.len();
        let cases = [
            ("bytes=0-9", 0, 9),
            ("bytes=100-", 100, len - 1),
            ("bytes=-50", len - 50, len - 1),
            // Straddles the copy chunk boundary.
            (
                "bytes=65530-65545",
                READ_CHUNK_BYTES - 6,
                READ_CHUNK_BYTES + 9,
            ),
        ];
        for (range, start, end) in cases {
            let req = format!("GET /a.raw.gz HTTP/1.1\r\nRange: {range}\r\n\r\n");
            let reply = exchange(fx.addr, &req).await;
            assert_eq!(reply.status(), "HTTP/1.1 206 Partial Content", "{range}");
            assert_eq!(
                reply.header("content-range"),
                Some(format!("bytes {start}-{end}/{len}")),
                "{range}"
            );
            assert_eq!(reply.body, fx.data[start..=end], "{range}");
        }
    }

    #[tokio::test]
    async fn an_unsatisfiable_range_is_416_with_the_size() {
        let fx = fixture().await;
        let len = fx.data.len();
        let req = format!("GET /a.raw.gz HTTP/1.1\r\nRange: bytes={len}-\r\n\r\n");
        let reply = exchange(fx.addr, &req).await;
        assert_eq!(reply.status(), "HTTP/1.1 416 Range Not Satisfiable");
        assert_eq!(
            reply.header("content-range"),
            Some(format!("bytes */{len}"))
        );
        assert!(reply.body.is_empty());
    }

    #[tokio::test]
    async fn multiple_ranges_are_ignored_and_the_whole_file_is_sent() {
        let fx = fixture().await;
        let req = "GET /a.raw.gz HTTP/1.1\r\nRange: bytes=0-1,5-6\r\n\r\n";
        let reply = exchange(fx.addr, req).await;
        assert_eq!(reply.status(), "HTTP/1.1 200 OK");
        assert_eq!(reply.body, fx.data);
    }

    #[tokio::test]
    async fn other_methods_are_405_and_say_what_is_allowed() {
        let fx = fixture().await;
        for method in ["POST", "PUT", "DELETE", "PATCH", "OPTIONS"] {
            let req = format!("{method} /a.raw.gz HTTP/1.1\r\nContent-Length: 0\r\n\r\n");
            let reply = exchange(fx.addr, &req).await;
            assert_eq!(
                reply.status(),
                "HTTP/1.1 405 Method Not Allowed",
                "{method}"
            );
            assert_eq!(reply.header("allow").as_deref(), Some("GET, HEAD"));
            assert!(reply.body.is_empty());
        }
    }

    #[tokio::test]
    async fn everything_that_is_not_a_stored_image_is_404_with_no_detail() {
        let fx = fixture().await;
        let targets = [
            "/",
            "/missing.raw.gz",
            "/notes.txt",
            "/d.raw.gz",
            "/link.raw.gz",
            "/a.raw.gz/",
            "/a.raw.gz?x=1",
            "/store/a.raw.gz",
            "a.raw.gz",
        ];
        for target in targets {
            let reply = exchange(fx.addr, &get(target)).await;
            assert_eq!(reply.status(), "HTTP/1.1 404 Not Found", "{target}");
            assert!(reply.body.is_empty(), "{target}");
        }
    }

    /// The file one level up is a valid image name, yet no spelling of a
    /// path reaches it.
    #[tokio::test]
    async fn path_traversal_never_leaves_the_store() {
        let fx = fixture().await;
        assert!(Path::new(&fx.root.path().join("secret.raw.gz")).exists());
        let targets = [
            "/../secret.raw.gz",
            "/..%2fsecret.raw.gz",
            "/%2e%2e/secret.raw.gz",
            "/./a.raw.gz",
            "//secret.raw.gz",
            "/a.raw.gz/../secret.raw.gz",
            "/..\\secret.raw.gz",
        ];
        for target in targets {
            let reply = exchange(fx.addr, &get(target)).await;
            assert_eq!(reply.status(), "HTTP/1.1 404 Not Found", "{target}");
            assert!(reply.body.is_empty(), "{target}");
        }
    }

    #[tokio::test]
    async fn a_garbled_request_is_400() {
        let fx = fixture().await;
        let reply = exchange(fx.addr, "nonsense\r\n\r\n").await;
        assert_eq!(reply.status(), "HTTP/1.1 400 Bad Request");
        assert!(reply.body.is_empty());
    }

    /// One byte over the limit and no blank line: the server has read it all
    /// when it refuses, so the close is clean (a larger flood may be reset
    /// by the peer, which is also a refusal).
    #[tokio::test]
    async fn a_head_that_never_ends_is_refused_not_buffered() {
        let fx = fixture().await;
        let prefix = "GET /a.raw.gz HTTP/1.1\r\nX: ";
        let filler = "a".repeat(MAX_HEAD_BYTES + 1 - prefix.len());
        let reply = exchange(fx.addr, &format!("{prefix}{filler}")).await;
        assert_eq!(reply.status(), "HTTP/1.1 400 Bad Request");
        assert!(reply.body.is_empty());
    }

    #[tokio::test]
    async fn the_etag_changes_when_the_file_changes() {
        let fx = fixture().await;
        let first = exchange(fx.addr, &get("/a.raw.gz")).await;
        let store = fx.root.path().join("store");
        std::fs::write(store.join("a.raw.gz"), b"different and shorter").expect("rewrite");
        let second = exchange(fx.addr, &get("/a.raw.gz")).await;
        assert_ne!(first.header("etag"), second.header("etag"));
        assert_eq!(second.body, b"different and shorter");
    }
}
