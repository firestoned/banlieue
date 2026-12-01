// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `imds.rs`: response checks, failure classification, and
//! the real client against a local fake IMDS.

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn resp(status: u16, body: &[u8]) -> Response {
        Response {
            status,
            body: body.to_vec(),
        }
    }

    #[test]
    fn the_address_is_imds() {
        assert_eq!(imds_addr().to_string(), "169.254.169.254:80");
    }

    #[test]
    fn a_token_is_a_short_printable_line() {
        assert_eq!(
            token_from(&resp(200, b"AQAEAexampletoken==\n")).expect("token"),
            "AQAEAexampletoken=="
        );
        for bad in [&b""[..], b"two words", b"tok\x01en", &[b'a'; 300][..]] {
            assert!(
                matches!(token_from(&resp(200, bad)), Err(ImdsError::Malformed(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_forbidden_token_means_imds_is_off() {
        assert!(matches!(
            token_from(&resp(403, b"")),
            Err(ImdsError::Off(_))
        ));
        assert!(matches!(
            token_from(&resp(400, b"")),
            Err(ImdsError::Status { status: 400, .. })
        ));
    }

    #[test]
    fn items_are_bodies_404_is_none_403_is_off() {
        assert_eq!(
            item_from(resp(200, b"i-0abc"), "x").expect("ok"),
            Some(b"i-0abc".to_vec())
        );
        assert_eq!(item_from(resp(404, b"nope"), "x").expect("ok"), None);
        assert!(matches!(
            item_from(resp(403, b""), "x"),
            Err(ImdsError::Off(_))
        ));
        assert!(matches!(
            item_from(resp(401, b""), "x"),
            Err(ImdsError::Status { status: 401, .. })
        ));
    }

    #[test]
    fn a_refused_connection_is_off_and_anything_else_is_unreachable() {
        let refused = HttpError::Io(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert!(matches!(classify(&refused), ImdsError::Off(_)));
        let unreachable = HttpError::Io(std::io::Error::from(std::io::ErrorKind::TimedOut));
        assert!(matches!(classify(&unreachable), ImdsError::Unreachable(_)));
        assert!(matches!(
            classify(&HttpError::Malformed("x")),
            ImdsError::Malformed(_)
        ));
    }

    /// One request against a local server; returns what the client sent.
    fn serve_one(reply: &'static [u8]) -> (std::net::SocketAddr, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).expect("read");
            s.write_all(reply).expect("write");
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        (addr, handle)
    }

    #[test]
    fn the_token_is_a_put_with_a_ttl() {
        let (addr, server) = serve_one(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\ntoken");
        let token = HttpImds::at(addr).token().expect("token");
        assert_eq!(token, "token");
        let sent = server.join().expect("join");
        assert!(
            sent.starts_with("PUT /latest/api/token HTTP/1.1\r\n"),
            "{sent}"
        );
        assert!(
            sent.contains("X-aws-ec2-metadata-token-ttl-seconds: 60\r\n"),
            "{sent}"
        );
        assert!(sent.contains("Content-Length: 0\r\n"), "{sent}");
    }

    #[test]
    fn a_get_carries_the_token() {
        let (addr, server) =
            serve_one(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n#cloud-config");
        let body = HttpImds::at(addr)
            .get("tok", USER_DATA_PATH)
            .expect("get")
            .expect("some");
        assert_eq!(body, b"#cloud-config");
        let sent = server.join().expect("join");
        assert!(
            sent.starts_with("GET /latest/user-data HTTP/1.1\r\n"),
            "{sent}"
        );
        assert!(sent.contains("X-aws-ec2-metadata-token: tok\r\n"), "{sent}");
    }

    #[test]
    fn a_closed_port_is_off() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        assert!(matches!(HttpImds::at(addr).token(), Err(ImdsError::Off(_))));
    }
}
