// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! An in-memory S3 for unit tests (the counterpart of
//! [`crate::fake_images::FakeEc2Images`]).
//!
//! It refuses what S3 refuses (rules/testing.md, rule 1), each refusal the
//! fault S3 answers run through [`classify`]:
//!
//! - **An object exists only once its upload completes**: parts are not an
//!   object, so a restarted Job that finds an object knows the upload
//!   finished.
//! - **`EntityTooSmall`** (400) completing an upload whose non-final part is
//!   under the minimum, 5 MiB by default ([`FakeS3::set_min_part_bytes`] lets
//!   a test use tiny parts).
//! - **`InvalidPart`** (400) for a part list naming an ETag S3 did not
//!   return, or an unknown part.
//! - **`NoSuchUpload`** (404) for an upload ID S3 does not know, which the
//!   client reads as not found (and an abort of one as success).
//! - **Throttling**: `SlowDown` (503) for the next calls of any method.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;

use crate::error::{AwsFault, Error, Result, classify};
use crate::s3::{S3Api, UploadedPart};

const STATUS_BAD_REQUEST: u16 = 400;
const STATUS_NOT_FOUND: u16 = 404;
const STATUS_THROTTLED: u16 = 503;
const FAKE_REQUEST_ID: &str = "fake-request";
/// S3's smallest non-final part: 5 MiB.
const DEFAULT_MIN_PART_BYTES: usize = 5 * 1024 * 1024;
const MIN_PART_NUMBER: u32 = 1;
const MAX_PART_NUMBER: u32 = 10_000;

struct Upload {
    key: String,
    parts: BTreeMap<u32, (String, Vec<u8>)>,
}

#[derive(Default)]
struct State {
    next_id: u64,
    uploads: BTreeMap<String, Upload>,
    objects: BTreeMap<String, Vec<u8>>,
    throttle: u32,
    min_part_bytes: usize,
    parts_uploaded: u64,
    deny_probes: bool,
}

/// An in-memory S3 bucket.
pub struct FakeS3 {
    state: Mutex<State>,
}

impl Default for FakeS3 {
    fn default() -> Self {
        Self::new()
    }
}

fn fault(status: u16, code: &str, message: &str) -> Error {
    classify(AwsFault::new(status, code, message, FAKE_REQUEST_ID))
}

impl FakeS3 {
    /// An empty bucket.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                min_part_bytes: DEFAULT_MIN_PART_BYTES,
                ..State::default()
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The smallest non-final part completion accepts.
    pub fn set_min_part_bytes(&self, bytes: usize) {
        self.state().min_part_bytes = bytes;
    }

    /// Deny the two read probes (`object_size`, `find_multipart_upload`) with
    /// an empty-bodied 403, as a policy granting only the write actions does:
    /// `HEAD` needs `s3:GetObject`, and listing uploads needs a bucket grant.
    pub fn deny_probes(&self) {
        self.state().deny_probes = true;
    }

    fn check_probe(&self) -> Result<()> {
        if !self.state().deny_probes {
            return Ok(());
        }
        Err(fault(403, "", ""))
    }

    /// The next `n` calls, of any method, answer `SlowDown`.
    pub fn throttle_next(&self, n: u32) {
        self.state().throttle = n;
    }

    fn check_throttle(&self) -> Result<()> {
        let mut state = self.state();
        if state.throttle == 0 {
            return Ok(());
        }
        state.throttle -= 1;
        Err(fault(
            STATUS_THROTTLED,
            "SlowDown",
            "Please reduce your request rate.",
        ))
    }

    /// The bytes of object `key`, `None` when absent.
    #[must_use]
    pub fn object(&self, key: &str) -> Option<Vec<u8>> {
        self.state().objects.get(key).cloned()
    }

    /// How many `UploadPart` calls succeeded, re-sent parts included.
    #[must_use]
    pub fn parts_uploaded(&self) -> u64 {
        self.state().parts_uploaded
    }

    /// How many uploads are in flight.
    #[must_use]
    pub fn upload_count(&self) -> usize {
        self.state().uploads.len()
    }
}

fn no_such_upload() -> Error {
    fault(
        STATUS_NOT_FOUND,
        "NoSuchUpload",
        "The specified upload does not exist.",
    )
}

#[async_trait]
impl S3Api for FakeS3 {
    async fn create_multipart_upload(&self, key: &str) -> Result<String> {
        self.check_throttle()?;
        if key.is_empty() {
            return Err(Error::Invalid("S3 key is 1 to 1024 bytes".to_string()));
        }
        let mut state = self.state();
        state.next_id += 1;
        let id = format!("upload-{}", state.next_id);
        state.uploads.insert(
            id.clone(),
            Upload {
                key: key.to_string(),
                parts: BTreeMap::new(),
            },
        );
        Ok(id)
    }

    async fn upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: u32,
        body: Vec<u8>,
    ) -> Result<String> {
        self.check_throttle()?;
        if !(MIN_PART_NUMBER..=MAX_PART_NUMBER).contains(&part_number) {
            return Err(Error::Invalid("part number is 1 to 10,000".to_string()));
        }
        if body.is_empty() {
            return Err(Error::Invalid("a part cannot be empty".to_string()));
        }
        let mut state = self.state();
        let upload = state
            .uploads
            .get_mut(upload_id)
            .filter(|u| u.key == key)
            .ok_or_else(no_such_upload)?;
        let etag = format!("\"etag-{part_number}-{}\"", body.len());
        upload.parts.insert(part_number, (etag.clone(), body));
        state.parts_uploaded += 1;
        Ok(etag)
    }

    async fn list_parts(&self, key: &str, upload_id: &str) -> Result<Vec<UploadedPart>> {
        self.check_throttle()?;
        let state = self.state();
        let upload = state
            .uploads
            .get(upload_id)
            .filter(|u| u.key == key)
            .ok_or_else(no_such_upload)?;
        Ok(upload
            .parts
            .iter()
            .map(|(number, (etag, body))| UploadedPart {
                number: *number,
                etag: etag.clone(),
                size: body.len() as u64,
            })
            .collect())
    }

    async fn find_multipart_upload(&self, key: &str) -> Result<Option<String>> {
        self.check_throttle()?;
        self.check_probe()?;
        Ok(self
            .state()
            .uploads
            .iter()
            .find(|(_, u)| u.key == key)
            .map(|(id, _)| id.clone()))
    }

    async fn complete_multipart_upload(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> Result<()> {
        self.check_throttle()?;
        if parts.is_empty() {
            return Err(Error::Invalid("no parts to complete".to_string()));
        }
        let mut state = self.state();
        let min = state.min_part_bytes;
        let upload = state
            .uploads
            .get(upload_id)
            .filter(|u| u.key == key)
            .ok_or_else(no_such_upload)?;
        let mut sorted: Vec<&(u32, String)> = parts.iter().collect();
        sorted.sort_by_key(|(n, _)| *n);
        let mut object = Vec::new();
        for (index, (number, etag)) in sorted.iter().enumerate() {
            let Some((have, body)) = upload.parts.get(number) else {
                return Err(fault(
                    STATUS_BAD_REQUEST,
                    "InvalidPart",
                    "One or more of the specified parts could not be found.",
                ));
            };
            if have != etag {
                return Err(fault(
                    STATUS_BAD_REQUEST,
                    "InvalidPart",
                    "One or more of the specified parts could not be found.",
                ));
            }
            let last = index + 1 == sorted.len();
            if !last && body.len() < min {
                return Err(fault(
                    STATUS_BAD_REQUEST,
                    "EntityTooSmall",
                    "Your proposed upload is smaller than the minimum allowed size.",
                ));
            }
            object.extend_from_slice(body);
        }
        state.uploads.remove(upload_id);
        state.objects.insert(key.to_string(), object);
        Ok(())
    }

    async fn abort_multipart_upload(&self, _key: &str, upload_id: &str) -> Result<()> {
        self.check_throttle()?;
        self.state().uploads.remove(upload_id);
        Ok(())
    }

    async fn delete_object(&self, key: &str) -> Result<()> {
        self.check_throttle()?;
        self.state().objects.remove(key);
        Ok(())
    }

    async fn object_size(&self, key: &str) -> Result<Option<u64>> {
        self.check_throttle()?;
        self.check_probe()?;
        Ok(self.state().objects.get(key).map(|o| o.len() as u64))
    }
}

#[cfg(test)]
#[path = "fake_s3_tests.rs"]
mod fake_s3_tests;
