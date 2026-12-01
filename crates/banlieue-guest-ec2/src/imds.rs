// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! EC2's instance metadata service, IMDSv2 only (ADR-0174 Decision 3,
//! ADR-0175 Decision 5).
//!
//! Every read takes a session token first: `PUT /latest/api/token` with a
//! TTL of 60 s, then the `GET` with the token in a header. banlieue launches
//! every instance with tokens required and a response hop limit of 1; the
//! helper sends no IMDSv1 request at all. The address is a constant: nothing
//! on the command line or in the environment can change it.
//!
//! [`Imds`] is the seam the commands are tested through; [`HttpImds`] is
//! the real one, and classifies failures the way `userdata` acts on them:
//! no route yet is worth waiting for ([`ImdsError::Unreachable`]), IMDS
//! turned off is not ([`ImdsError::Off`]).

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use thiserror::Error;

use crate::http::{self, HttpError, Request, Response};

/// IMDS's link-local address, AWS's documented constant.
pub const IMDS_IP: Ipv4Addr = Ipv4Addr::new(169, 254, 169, 254);

/// IMDS's plain-HTTP port.
pub const IMDS_PORT: u16 = 80;

/// Session token endpoint.
pub const TOKEN_PATH: &str = "/latest/api/token";

/// User data.
pub const USER_DATA_PATH: &str = "/latest/user-data";

/// The instance's ID.
pub const INSTANCE_ID_PATH: &str = "/latest/meta-data/instance-id";

/// The header asking for a token's lifetime.
pub const TOKEN_TTL_HEADER: &str = "X-aws-ec2-metadata-token-ttl-seconds";

/// The header carrying the token.
pub const TOKEN_HEADER: &str = "X-aws-ec2-metadata-token";

/// The token's lifetime: long enough for the two reads, no longer.
pub const TOKEN_TTL_SECS: &str = "60";

/// Connect, read and write timeout of one request.
pub const REQUEST_TIMEOUT_SECS: u64 = 2;

/// Longest token accepted; AWS's are a few dozen characters.
const MAX_TOKEN_LEN: usize = 256;

/// HTTP `Forbidden`: IMDS answers this when it is turned off.
const STATUS_FORBIDDEN: u16 = 403;
/// HTTP `Not Found`: the instance has no such item (no user data).
const STATUS_NOT_FOUND: u16 = 404;

/// Why an IMDS request failed.
#[derive(Debug, Error)]
pub enum ImdsError {
    /// No route, no answer, or a timeout: the network may not be up yet.
    #[error("IMDS unreachable: {0}")]
    Unreachable(String),
    /// IMDS refused the connection or answered `403`: it is turned off.
    #[error("IMDS is turned off ({0})")]
    Off(String),
    /// Any other status.
    #[error("IMDS {what} answered HTTP {status}")]
    Status {
        /// Which request.
        what: &'static str,
        /// The status code.
        status: u16,
    },
    /// A response that is not what IMDS sends.
    #[error("IMDS {0}")]
    Malformed(&'static str),
}

/// The metadata service, as the commands use it.
pub trait Imds {
    /// A session token.
    ///
    /// # Errors
    /// [`ImdsError`].
    fn token(&mut self) -> Result<String, ImdsError>;

    /// `GET path` with `token`; `Ok(None)` when IMDS has no such item.
    ///
    /// # Errors
    /// [`ImdsError`].
    fn get(&mut self, token: &str, path: &'static str) -> Result<Option<Vec<u8>>, ImdsError>;
}

/// IMDS's socket address.
#[must_use]
pub fn imds_addr() -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(IMDS_IP, IMDS_PORT))
}

/// A transport failure, classified.
#[must_use]
pub fn classify(err: &HttpError) -> ImdsError {
    match err {
        HttpError::Io(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            ImdsError::Off(e.to_string())
        }
        HttpError::Io(e) => ImdsError::Unreachable(e.to_string()),
        HttpError::TooLarge => ImdsError::Malformed("response too large"),
        HttpError::Malformed(m) => ImdsError::Malformed(m),
    }
}

/// A token response, checked: a 2xx with a short, printable, single-line
/// body.
///
/// # Errors
/// [`ImdsError::Off`] for 403, [`ImdsError::Status`] for any other non-2xx,
/// [`ImdsError::Malformed`] for a body that cannot be a token.
pub fn token_from(resp: &Response) -> Result<String, ImdsError> {
    if resp.status == STATUS_FORBIDDEN {
        return Err(ImdsError::Off("token request forbidden".to_string()));
    }
    if !resp.is_success() {
        return Err(ImdsError::Status {
            what: "token",
            status: resp.status,
        });
    }
    let token = std::str::from_utf8(&resp.body)
        .map_err(|_| ImdsError::Malformed("token is not text"))?
        .trim();
    if token.is_empty()
        || token.len() > MAX_TOKEN_LEN
        || !token.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(ImdsError::Malformed("token is not a token"));
    }
    Ok(token.to_string())
}

/// A `GET` response, checked: the body of a 2xx, `None` for 404.
///
/// # Errors
/// [`ImdsError::Off`] for 403, [`ImdsError::Status`] for any other non-2xx.
pub fn item_from(resp: Response, what: &'static str) -> Result<Option<Vec<u8>>, ImdsError> {
    match resp.status {
        STATUS_NOT_FOUND => Ok(None),
        STATUS_FORBIDDEN => Err(ImdsError::Off(format!("{what} forbidden"))),
        _ if resp.is_success() => Ok(Some(resp.body)),
        status => Err(ImdsError::Status { what, status }),
    }
}

/// IMDS over HTTP.
pub struct HttpImds {
    addr: SocketAddr,
    timeout: Duration,
}

impl HttpImds {
    /// IMDS at its constant address.
    #[must_use]
    pub fn system() -> Self {
        Self::at(imds_addr())
    }

    /// IMDS at `addr`: a test's local fake. Not reachable from the command
    /// line.
    #[must_use]
    pub fn at(addr: SocketAddr) -> Self {
        Self {
            addr,
            timeout: Duration::from_secs(REQUEST_TIMEOUT_SECS),
        }
    }
}

impl Imds for HttpImds {
    fn token(&mut self) -> Result<String, ImdsError> {
        let headers = [(TOKEN_TTL_HEADER, TOKEN_TTL_SECS)];
        let resp = http::send(
            self.addr,
            &Request {
                method: "PUT",
                path: TOKEN_PATH,
                headers: &headers,
                body: Some(&[]),
            },
            self.timeout,
        )
        .map_err(|e| classify(&e))?;
        token_from(&resp)
    }

    fn get(&mut self, token: &str, path: &'static str) -> Result<Option<Vec<u8>>, ImdsError> {
        let headers = [(TOKEN_HEADER, token)];
        let resp = http::send(
            self.addr,
            &Request {
                method: "GET",
                path,
                headers: &headers,
                body: None,
            },
            self.timeout,
        )
        .map_err(|e| classify(&e))?;
        item_from(resp, path)
    }
}

#[cfg(test)]
#[path = "imds_tests.rs"]
mod imds_tests;
