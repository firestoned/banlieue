// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The S3 calls that stage an image for VM Import (ADR-0162 Decision 9):
//! a multipart upload of the VMDK to the admin's staging bucket, with the
//! calls that let a restarted Job adopt an upload in flight (`ListParts`,
//! `ListMultipartUploads`) and clean up (`AbortMultipartUpload`,
//! `DeleteObject`).
//!
//! SigV4 for S3 differs from the other services: the key is encoded once
//! and never normalized, and `x-amz-content-sha256` is signed
//! ([`SigningOptions::s3`]). A bucket is addressed virtual-hosted
//! (`<bucket>.s3.<region>.amazonaws.com`), or by path when its name has a
//! dot, which would not match S3's wildcard certificate.
//!
//! S3 may answer `200` with an `<Error>` in the body for
//! `CompleteMultipartUpload`; that is read as the failure it is.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use jiff::Timestamp;
use serde::Deserialize;

use crate::auth::CredentialSource;
use crate::client::{build_http, check_endpoint, host_header, read_capped, validate_region};
use crate::error::{Error, Result};
use crate::publish::check_bucket;
use crate::sigv4::{Payload, SigningOptions, SigningRequest, canonical_query, sign, wire_path};
use crate::types::{decode, parse_error};

const S3_SERVICE: &str = "s3";
const SCHEME_HTTPS: &str = "https";
const STATUS_NOT_FOUND: u16 = 404;
/// S3's part numbers run 1 to 10,000.
const MIN_PART_NUMBER: u32 = 1;
const MAX_PART_NUMBER: u32 = 10_000;
/// S3's longest object key.
const MAX_KEY_BYTES: usize = 1024;
/// S3's answers to these calls are small; a far larger one is not S3's.
const MAX_S3_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Pages followed at most, so a misbehaving answer cannot loop forever.
const MAX_PAGES: usize = 1000;
const XML_NS: &str = "http://s3.amazonaws.com/doc/2006-03-01/";
const ETAG_HEADER: &str = "etag";

/// One uploaded part, as `ListParts` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadedPart {
    /// The part number, from 1.
    pub number: u32,
    /// The part's ETag, quotes included.
    pub etag: String,
    /// Its size in bytes.
    pub size: u64,
}

/// What staging an image asks of S3.
#[async_trait]
pub trait S3Api: Send + Sync {
    /// `CreateMultipartUpload` for `key`; returns the upload ID.
    ///
    /// # Errors
    /// Typed per [`crate::error::classify`], or [`Error::Invalid`].
    async fn create_multipart_upload(&self, key: &str) -> Result<String>;

    /// `UploadPart`; returns the part's ETag (quotes included).
    ///
    /// # Errors
    /// [`Error::Invalid`] for a part number outside 1 to 10,000 or an empty
    /// part, before anything is sent; any S3 error.
    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        body: Vec<u8>,
    ) -> Result<String>;

    /// Every part uploaded so far, across pages: how a restarted Job resumes.
    ///
    /// # Errors
    /// Any S3 error; `NoSuchUpload` is [`Error::NotFound`].
    async fn list_parts(&self, key: &str, upload_id: &str) -> Result<Vec<UploadedPart>>;

    /// The ID of an upload in flight for exactly `key`, if any.
    ///
    /// # Errors
    /// Any S3 error.
    async fn find_multipart_upload(&self, key: &str) -> Result<Option<String>>;

    /// `CompleteMultipartUpload`, parts in ascending order.
    ///
    /// # Errors
    /// Any S3 error, including one S3 put in a `200` body.
    async fn complete_multipart_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> Result<()>;

    /// `AbortMultipartUpload`; an upload already gone is success.
    ///
    /// # Errors
    /// Anything but not-found.
    async fn abort_multipart_upload(&self, key: &str, upload_id: &str) -> Result<()>;

    /// `DeleteObject`; an object already gone is success.
    ///
    /// # Errors
    /// Anything but not-found.
    async fn delete_object(&self, key: &str) -> Result<()>;

    /// The size of the object `key` by `HeadObject`; `Ok(None)` when absent.
    ///
    /// # Errors
    /// Anything but not-found.
    async fn object_size(&self, key: &str) -> Result<Option<u64>>;
}

/// An S3 client for one bucket.
pub struct S3Client {
    http: reqwest::Client,
    region: String,
    bucket: String,
    scheme: String,
    host: String,
    path_style: bool,
    credentials: Arc<dyn CredentialSource>,
}

impl fmt::Debug for S3Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Client")
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

/// What came back from a successful call.
struct Answer {
    body: String,
    etag: Option<String>,
    content_length: Option<u64>,
}

impl S3Client {
    /// A client for `bucket` in `region`. Makes no request.
    ///
    /// # Errors
    /// [`Error::Invalid`] for a region or bucket name that is not one;
    /// [`Error::Transport`] if the HTTP client cannot be built.
    pub fn new(region: &str, bucket: &str, credentials: Arc<dyn CredentialSource>) -> Result<Self> {
        validate_region(region)?;
        check_bucket(bucket)?;
        let path_style = bucket.contains('.');
        let host = if path_style {
            format!("{S3_SERVICE}.{region}.amazonaws.com")
        } else {
            format!("{bucket}.{S3_SERVICE}.{region}.amazonaws.com")
        };
        Ok(Self {
            http: build_http(true)?,
            region: region.to_string(),
            bucket: bucket.to_string(),
            scheme: SCHEME_HTTPS.to_string(),
            host,
            path_style,
            credentials,
        })
    }

    /// The same client sending to `url` by path, for tests (a local server on
    /// loopback). `http://` is refused off loopback, as for EC2.
    ///
    /// # Errors
    /// [`Error::Invalid`] per [`check_endpoint`].
    pub fn with_endpoint(mut self, url: &str) -> Result<Self> {
        let endpoint = check_endpoint(url)?;
        self.scheme = endpoint.scheme().to_string();
        self.host = host_header(&endpoint)?;
        self.path_style = true;
        Ok(self)
    }

    /// The `host` requests are signed for.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Whether the bucket is in the path rather than the host.
    #[must_use]
    pub fn is_path_style(&self) -> bool {
        self.path_style
    }

    fn object_path(&self, key: &str) -> String {
        if self.path_style {
            format!("/{}/{key}", self.bucket)
        } else {
            format!("/{key}")
        }
    }

    fn bucket_path(&self) -> String {
        if self.path_style {
            format!("/{}", self.bucket)
        } else {
            "/".to_string()
        }
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        query: &[(String, String)],
        body: Vec<u8>,
    ) -> Result<Answer> {
        let credentials = self.credentials.credentials().await?;
        let options = SigningOptions::s3();
        let signed = sign(
            &SigningRequest {
                method,
                host: &self.host,
                path,
                query,
                headers: &[],
                payload: Payload::Bytes(&body),
                region: &self.region,
                service: S3_SERVICE,
                timestamp: Timestamp::now(),
            },
            &credentials,
            &options,
        )?;
        let mut url = format!(
            "{}://{}{}",
            self.scheme,
            self.host,
            wire_path(path, &options)
        );
        if !query.is_empty() {
            url.push('?');
            url.push_str(&canonical_query(query));
        }
        let http_method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| Error::Invalid(format!("HTTP method {method:?}")))?;
        let mut builder = self.http.request(http_method, url);
        for (name, value) in &signed.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let response = builder
            .body(body)
            .send()
            .await
            .map_err(|e| Error::Transport(e.without_url().to_string()))?;
        let status = response.status();
        let etag = response
            .headers()
            .get(ETAG_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        // Not `Response::content_length`: for a HEAD it is the (empty) body's.
        let content_length = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let bytes = read_capped(response, MAX_S3_RESPONSE_BYTES).await?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if !status.is_success() {
            return Err(parse_error(status.as_u16(), &text));
        }
        Ok(Answer {
            body: text,
            etag,
            content_length,
        })
    }
}

fn q(key: &str, value: impl Into<String>) -> (String, String) {
    (key.to_string(), value.into())
}

fn check_key(key: &str) -> Result<()> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(Error::Invalid("S3 key is 1 to 1024 bytes".to_string()));
    }
    Ok(())
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The `CompleteMultipartUpload` body, parts in ascending order.
fn complete_body(parts: &[(u32, String)]) -> String {
    let mut sorted: Vec<&(u32, String)> = parts.iter().collect();
    sorted.sort_by_key(|(n, _)| *n);
    let mut xml = format!("<CompleteMultipartUpload xmlns=\"{XML_NS}\">");
    for (number, etag) in sorted {
        xml.push_str(&format!(
            "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>",
            xml_escape(etag)
        ));
    }
    xml.push_str("</CompleteMultipartUpload>");
    xml
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawInitiate {
    #[serde(default)]
    upload_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawPart {
    #[serde(default)]
    part_number: u32,
    #[serde(rename = "ETag", default)]
    etag: String,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawParts {
    #[serde(default)]
    is_truncated: Option<bool>,
    #[serde(default)]
    next_part_number_marker: Option<u32>,
    #[serde(rename = "Part", default)]
    parts: Vec<RawPart>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawUpload {
    #[serde(default)]
    key: String,
    #[serde(default)]
    upload_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawUploads {
    #[serde(default)]
    is_truncated: Option<bool>,
    #[serde(default)]
    next_key_marker: Option<String>,
    #[serde(default)]
    next_upload_id_marker: Option<String>,
    #[serde(rename = "Upload", default)]
    uploads: Vec<RawUpload>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawComplete {
    #[serde(rename = "ETag", default)]
    etag: Option<String>,
}

/// The upload ID of an `InitiateMultipartUploadResult`.
fn parse_initiate(body: &str) -> Result<String> {
    let raw: RawInitiate = decode("CreateMultipartUpload", body)?;
    let id = raw.upload_id.trim();
    if id.is_empty() {
        return Err(Error::Decode(
            "CreateMultipartUpload: no UploadId".to_string(),
        ));
    }
    Ok(id.to_string())
}

#[async_trait]
impl S3Api for S3Client {
    async fn create_multipart_upload(&self, key: &str) -> Result<String> {
        check_key(key)?;
        let answer = self
            .call(
                "POST",
                &self.object_path(key),
                &[q("uploads", "")],
                Vec::new(),
            )
            .await?;
        parse_initiate(&answer.body)
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        body: Vec<u8>,
    ) -> Result<String> {
        check_key(key)?;
        if !(MIN_PART_NUMBER..=MAX_PART_NUMBER).contains(&part_number) {
            return Err(Error::Invalid("part number is 1 to 10,000".to_string()));
        }
        if body.is_empty() {
            return Err(Error::Invalid("a part cannot be empty".to_string()));
        }
        let query = [
            q("partNumber", part_number.to_string()),
            q("uploadId", upload_id),
        ];
        let answer = self
            .call("PUT", &self.object_path(key), &query, body)
            .await?;
        answer
            .etag
            .ok_or_else(|| Error::Decode("UploadPart: no ETag in the response".to_string()))
    }

    async fn list_parts(&self, key: &str, upload_id: &str) -> Result<Vec<UploadedPart>> {
        check_key(key)?;
        let mut parts = Vec::new();
        let mut marker: Option<u32> = None;
        for _ in 0..MAX_PAGES {
            let mut query = vec![q("uploadId", upload_id)];
            if let Some(m) = marker {
                query.push(q("part-number-marker", m.to_string()));
            }
            let answer = self
                .call("GET", &self.object_path(key), &query, Vec::new())
                .await?;
            let page: RawParts = decode("ListParts", &answer.body)?;
            parts.extend(page.parts.into_iter().map(|p| UploadedPart {
                number: p.part_number,
                etag: p.etag.trim().to_string(),
                size: p.size,
            }));
            match (page.is_truncated, page.next_part_number_marker) {
                (Some(true), Some(next)) => marker = Some(next),
                _ => return Ok(parts),
            }
        }
        Err(Error::Decode(format!(
            "ListParts returned more than {MAX_PAGES} pages"
        )))
    }

    async fn find_multipart_upload(&self, key: &str) -> Result<Option<String>> {
        check_key(key)?;
        let mut markers: Option<(String, String)> = None;
        for _ in 0..MAX_PAGES {
            let mut query = vec![q("uploads", ""), q("prefix", key)];
            if let Some((key_marker, id_marker)) = &markers {
                query.push(q("key-marker", key_marker.clone()));
                query.push(q("upload-id-marker", id_marker.clone()));
            }
            let answer = self
                .call("GET", &self.bucket_path(), &query, Vec::new())
                .await?;
            let page: RawUploads = decode("ListMultipartUploads", &answer.body)?;
            if let Some(found) = page.uploads.iter().find(|u| u.key == key) {
                return Ok(Some(found.upload_id.trim().to_string()));
            }
            match (
                page.is_truncated,
                page.next_key_marker,
                page.next_upload_id_marker,
            ) {
                (Some(true), Some(k), Some(u)) => markers = Some((k, u)),
                _ => return Ok(None),
            }
        }
        Err(Error::Decode(format!(
            "ListMultipartUploads returned more than {MAX_PAGES} pages"
        )))
    }

    async fn complete_multipart_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> Result<()> {
        check_key(key)?;
        if parts.is_empty() {
            return Err(Error::Invalid("no parts to complete".to_string()));
        }
        let answer = self
            .call(
                "POST",
                &self.object_path(key),
                &[q("uploadId", upload_id)],
                complete_body(parts).into_bytes(),
            )
            .await?;
        // S3 can answer 200 and put the failure in the body.
        if answer.body.contains("<Error>") {
            return Err(parse_error(500, &answer.body));
        }
        let result: RawComplete = decode("CompleteMultipartUpload", &answer.body)?;
        if result.etag.is_none() {
            return Err(Error::Decode(
                "CompleteMultipartUpload: no ETag".to_string(),
            ));
        }
        Ok(())
    }

    async fn abort_multipart_upload(&self, key: &str, upload_id: &str) -> Result<()> {
        check_key(key)?;
        match self
            .call(
                "DELETE",
                &self.object_path(key),
                &[q("uploadId", upload_id)],
                Vec::new(),
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if e.is_not_found() => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn delete_object(&self, key: &str) -> Result<()> {
        check_key(key)?;
        match self
            .call("DELETE", &self.object_path(key), &[], Vec::new())
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if e.is_not_found() => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn object_size(&self, key: &str) -> Result<Option<u64>> {
        check_key(key)?;
        match self
            .call("HEAD", &self.object_path(key), &[], Vec::new())
            .await
        {
            Ok(answer) => Ok(answer.content_length),
            Err(e) if e.is_not_found() => Ok(None),
            // A HEAD answer has no body, so no code to classify: a 404 is
            // the whole message.
            Err(e) if e.fault().is_some_and(|f| f.status == STATUS_NOT_FOUND) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
#[path = "s3_tests.rs"]
mod s3_tests;
