// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Ownership tags on every AWS resource banlieue creates (ADR-0158
//! Decision 4).
//!
//! The names are the same on both clouds (ADR-0158): `banlieue-owner-uid`,
//! `banlieue-owner-kind`, `banlieue-provider`, `banlieue-owner-namespace`,
//! and `banlieue-source-sha256` on a published image (ADR-0162 Decision 6).
//! banlieue deletes only a resource whose [`TAG_OWNER_UID`] equals the
//! object it acts for ([`owned_by`]), and the sweep (ADR-0158 Decision 5)
//! finds candidates with an EC2 `tag:<key>` filter ([`tag_filter_name`]).
//!
//! EC2's tag rules, from
//! <https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/Using_Tags.html>:
//! a key of 1 to 128 Unicode characters, a value of 0 to 256, at most 50
//! tags per resource, no key starting with `aws:` (reserved for AWS), and
//! only letters, digits, spaces and `+ - = . _ : / @`. Tags are set at
//! create time through `TagSpecification` ([`tag_specification_params`]),
//! so a resource is never visible untagged.

use std::collections::BTreeMap;

use banlieue_cloud::tags::{
    BANLIEUE_SET_TAG_KEYS, TagRules, is_banlieue_set_key, starts_with_ignore_ascii_case,
};
pub use banlieue_cloud::tags::{
    OWNERSHIP_TAG_COUNT, OwnershipTags, RESERVED_TAG_PREFIX, TAG_OWNER_KIND, TAG_OWNER_NAMESPACE,
    TAG_OWNER_UID, TAG_PROVIDER, owned_by,
};

use crate::error::{Error, Result};

/// The SHA-256 (lowercase hex) of the raw disk an image was published from
/// (ADR-0162 Decision 6). The digest always travels in the description
/// ([`description_with_digest`]), which adoption reads. It is also set as this
/// tag only when the `Provider` sets `tagSourceDigest` (ADR-0186 Decision 2),
/// because an account's tag policy may list no key beyond the ownership tags
/// and `Name`.
pub const TAG_SOURCE_SHA256: &str = banlieue_cloud::tags::TAG_SOURCE_SHA256;
/// EC2's display name tag, shown in the console's Name column.
pub const TAG_NAME: &str = "Name";

/// EC2's limit on a tag key, in Unicode characters.
pub const MAX_TAG_KEY_LEN: usize = 128;
/// EC2's limit on a tag value, in Unicode characters.
pub const MAX_TAG_VALUE_LEN: usize = 256;
/// EC2's limit on tags per resource.
pub const MAX_TAGS_PER_RESOURCE: usize = 50;
/// The key prefix AWS reserves for itself, refused in any case.
pub const AWS_RESERVED_TAG_PREFIX: &str = "aws:";
/// The most tags banlieue sets itself on one resource: the four ownership
/// tags, [`TAG_NAME`] and, when the `Provider` sets `tagSourceDigest`,
/// [`TAG_SOURCE_SHA256`] (ADR-0186 Decision 2). [`MAX_EXTRA_TAGS`] leaves room
/// for all of them, so the setting needs no second count.
pub const BANLIEUE_TAG_COUNT: usize = OWNERSHIP_TAG_COUNT + 2;
/// What precedes the digest in a description.
pub const DIGEST_DESCRIPTION_MARKER: &str = "banlieue-source-sha256-";
/// A SHA-256 in lowercase hex, in characters.
const SHA256_HEX_CHARS: usize = 64;
/// The most extra tags a `Provider` may configure, so every resource fits
/// [`MAX_TAGS_PER_RESOURCE`] with all of banlieue's own.
pub const MAX_EXTRA_TAGS: usize = MAX_TAGS_PER_RESOURCE - BANLIEUE_TAG_COUNT;

/// EC2's prefix for a tag filter name (`Filter.N.Name=tag:<key>`).
const TAG_FILTER_PREFIX: &str = "tag:";
/// The punctuation EC2 allows in a tag key or value, besides letters and
/// digits.
const ALLOWED_TAG_PUNCTUATION: [char; 9] = [' ', '+', '-', '=', '.', '_', ':', '/', '@'];
/// The Query parameter prefix of a tag specification.
const TAG_SPECIFICATION_PARAM: &str = "TagSpecification";
/// Each tag encodes as a key pair and a value pair.
const QUERY_PAIRS_PER_TAG: usize = 2;

/// EC2's tag rules ([`validate_extra_tags`], [`validate_tags`]), for
/// [`OwnershipTags::merged_under`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ec2TagRules;

impl TagRules for Ec2TagRules {
    type Error = Error;

    fn validate_extra(&self, extra: &BTreeMap<String, String>) -> Result<()> {
        validate_extra_tags(extra)
    }

    fn validate(&self, tags: &BTreeMap<String, String>) -> Result<()> {
        validate_tags(tags)
    }
}

/// The tags of a resource banlieue creates on EC2, from its ownership tags.
pub trait ResourceTags {
    /// Every tag for a resource banlieue creates: the ownership tags, the
    /// [`TAG_NAME`] tag when `name` is given, and the `Provider`'s
    /// configured `extra` tags. banlieue's own tags always win: `extra` may
    /// not use a key in [`BANLIEUE_SET_TAG_KEYS`] nor set [`TAG_NAME`].
    ///
    /// # Errors
    /// [`Error::Invalid`] when [`validate_extra_tags`] refuses `extra`, or
    /// when the result breaks an EC2 rule ([`validate_tags`]).
    fn resource_tags(
        &self,
        name: Option<&str>,
        extra: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>>;
}

impl ResourceTags for OwnershipTags {
    fn resource_tags(
        &self,
        name: Option<&str>,
        extra: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>> {
        let fixed: Vec<(&str, &str)> = name.map(|n| (TAG_NAME, n)).into_iter().collect();
        self.merged_under(&Ec2TagRules, extra, &fixed)
    }
}

/// `base` followed by the digest marker and `digest`: where a published
/// image's source digest lives (a description, which no tag policy governs).
/// Only letters, digits, spaces and `-`, which every EC2 description field
/// accepts.
#[must_use]
pub fn description_with_digest(base: &str, digest: &str) -> String {
    format!("{base} {DIGEST_DESCRIPTION_MARKER}{digest}")
}

/// The digest [`description_with_digest`] put in `description`, lowercase, or
/// `None` when there is none or it is not exactly 64 hex characters.
#[must_use]
pub fn digest_from_description(description: &str) -> Option<String> {
    let after = description.split(DIGEST_DESCRIPTION_MARKER).nth(1)?;
    let hex: String = after
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    let valid = hex.len() == SHA256_HEX_CHARS && hex.bytes().all(|b| b.is_ascii_hexdigit());
    valid.then(|| hex.to_ascii_lowercase())
}

/// EC2's filter name for a tag key: `tag:<key>`, for `Filter.N.Name`.
#[must_use]
pub fn tag_filter_name(key: &str) -> String {
    format!("{TAG_FILTER_PREFIX}{key}")
}

/// Whether EC2 allows `c` in a tag key or value: a Unicode letter or digit,
/// or one of `space + - = . _ : / @`.
fn is_allowed_tag_char(c: char) -> bool {
    c.is_alphanumeric() || ALLOWED_TAG_PUNCTUATION.contains(&c)
}

/// Refuses the first character EC2 does not allow in `text`.
fn check_tag_chars(what: &str, text: &str) -> Result<()> {
    let Some(c) = text.chars().find(|c| !is_allowed_tag_char(*c)) else {
        return Ok(());
    };
    Err(Error::Invalid(format!(
        "tag {what} {text:?} contains {c:?}; EC2 allows letters, digits, spaces and + - = . _ : / @"
    )))
}

/// Validates a tag key against EC2's rules.
///
/// # Errors
/// [`Error::Invalid`] if the key is empty, longer than [`MAX_TAG_KEY_LEN`]
/// characters, starts with [`AWS_RESERVED_TAG_PREFIX`] in any case, or holds
/// a character EC2 does not allow.
pub fn validate_tag_key(key: &str) -> Result<()> {
    if key.is_empty() {
        return Err(Error::Invalid("a tag key must not be empty".to_string()));
    }
    if key.chars().count() > MAX_TAG_KEY_LEN {
        return Err(Error::Invalid(format!(
            "tag key longer than {MAX_TAG_KEY_LEN} characters"
        )));
    }
    if starts_with_ignore_ascii_case(key, AWS_RESERVED_TAG_PREFIX) {
        return Err(Error::Invalid(format!(
            "tag key {key:?} starts with {AWS_RESERVED_TAG_PREFIX}, which AWS reserves"
        )));
    }
    check_tag_chars("key", key)
}

/// Validates a tag value against EC2's rules.
///
/// # Errors
/// [`Error::Invalid`] if the value is longer than [`MAX_TAG_VALUE_LEN`]
/// characters or holds a character EC2 does not allow.
pub fn validate_tag_value(value: &str) -> Result<()> {
    if value.chars().count() > MAX_TAG_VALUE_LEN {
        return Err(Error::Invalid(format!(
            "tag value longer than {MAX_TAG_VALUE_LEN} characters"
        )));
    }
    check_tag_chars("value", value)
}

/// Validates a resource's whole tag set: every key and value, and at most
/// [`MAX_TAGS_PER_RESOURCE`].
///
/// # Errors
/// [`Error::Invalid`] on too many tags or the first invalid key or value.
pub fn validate_tags(tags: &BTreeMap<String, String>) -> Result<()> {
    if tags.len() > MAX_TAGS_PER_RESOURCE {
        return Err(Error::Invalid(format!(
            "{} tags; EC2 allows {MAX_TAGS_PER_RESOURCE} per resource",
            tags.len()
        )));
    }
    for (key, value) in tags {
        validate_tag_key(key)?;
        validate_tag_value(value)?;
    }
    Ok(())
}

/// Validates tags configured on a `Provider` (ADR-0172 Decision 1, applied
/// to EC2): each key and value as EC2 requires, no key banlieue sets
/// ([`BANLIEUE_SET_TAG_KEYS`], in any case, so a configured tag can never
/// pose as an ownership tag; ADR-0186 Decision 1), any other `banlieue-` key
/// allowed, not [`TAG_NAME`] (banlieue sets it), and at most
/// [`MAX_EXTRA_TAGS`] so every resource fits beside banlieue's own.
///
/// # Errors
/// [`Error::Invalid`] naming the first rule broken.
pub fn validate_extra_tags(extra: &BTreeMap<String, String>) -> Result<()> {
    if extra.len() > MAX_EXTRA_TAGS {
        return Err(Error::Invalid(format!(
            "{} extra tags; at most {MAX_EXTRA_TAGS} fit beside banlieue's own",
            extra.len()
        )));
    }
    for (key, value) in extra {
        validate_tag_key(key)?;
        validate_tag_value(value)?;
        if is_banlieue_set_key(key) {
            return Err(Error::Invalid(format!(
                "{key} is a tag banlieue sets itself ({}) and cannot be set from configuration",
                BANLIEUE_SET_TAG_KEYS.join(", ")
            )));
        }
        if key == TAG_NAME {
            return Err(Error::Invalid(format!(
                "{TAG_NAME} is set by banlieue and cannot be set from configuration"
            )));
        }
    }
    Ok(())
}

/// The resource types banlieue tags at create time, as EC2's
/// `TagSpecification.N.ResourceType` names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TagResourceType {
    /// `instance`
    Instance,
    /// `volume`
    Volume,
    /// `network-interface`
    NetworkInterface,
    /// `snapshot`
    Snapshot,
    /// `image`
    Image,
    /// `import-snapshot-task`
    ImportSnapshotTask,
    /// `dedicated-host`
    DedicatedHost,
}

impl TagResourceType {
    /// EC2's string for the type.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Instance => "instance",
            Self::Volume => "volume",
            Self::NetworkInterface => "network-interface",
            Self::Snapshot => "snapshot",
            Self::Image => "image",
            Self::ImportSnapshotTask => "import-snapshot-task",
            Self::DedicatedHost => "dedicated-host",
        }
    }
}

impl std::fmt::Display for TagResourceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The EC2 Query pairs of one tag specification:
/// `TagSpecification.<index>.ResourceType`, then
/// `TagSpecification.<index>.Tag.<n>.Key` and `.Value` for each tag, `n`
/// from 1 in key order, so the same tags always encode the same way.
/// `index` is the caller's 1-based position among the request's
/// specifications. The tags are not validated here; build them with
/// [`OwnershipTags::resource_tags`].
#[must_use]
pub fn tag_specification_params(
    index: usize,
    resource_type: TagResourceType,
    tags: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let prefix = format!("{TAG_SPECIFICATION_PARAM}.{index}");
    let mut params = Vec::with_capacity(1 + tags.len() * QUERY_PAIRS_PER_TAG);
    params.push((
        format!("{prefix}.ResourceType"),
        resource_type.as_str().to_string(),
    ));
    for (n, (key, value)) in (1..).zip(tags) {
        params.push((format!("{prefix}.Tag.{n}.Key"), key.clone()));
        params.push((format!("{prefix}.Tag.{n}.Value"), value.clone()));
    }
    params
}

#[cfg(test)]
#[path = "tags_tests.rs"]
mod tags_tests;
