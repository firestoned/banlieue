// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Ownership tags on every Azure resource banlieue creates (ADR-0158
//! Decision 4).
//!
//! Azure refuses tag names containing `<`, `>`, `%`, `&`, `\`, `?` or `/`
//! (`InvalidTagNameCharacters`, seen live), so the Kubernetes convention
//! `banlieue.io/owner-uid` cannot be used; the names are dash-separated.
//! banlieue deletes only a resource whose [`TAG_OWNER_UID`] equals the object
//! it acts for, and adopts a tagged resource instead of creating another.

use std::collections::BTreeMap;

pub use banlieue_cloud::tags::{
    OWNERSHIP_TAG_COUNT, OwnershipTags, RESERVED_TAG_PREFIX, TAG_OWNER_KIND, TAG_OWNER_NAMESPACE,
    TAG_OWNER_UID, TAG_PROVIDER, TAG_SOURCE_SHA256, owned_by,
};
use banlieue_cloud::tags::{TagRules, is_reserved_key};

use crate::error::{Error, Result};

/// Azure's limit on a tag name.
pub const MAX_TAG_NAME_LEN: usize = 512;
/// Azure's limit on a tag value.
pub const MAX_TAG_VALUE_LEN: usize = 256;
/// Azure's limit on tags per resource.
pub const MAX_TAGS_PER_RESOURCE: usize = 50;
/// The most extra tags a `Provider` may configure: [`MAX_TAGS_PER_RESOURCE`]
/// less the four ownership tags and [`TAG_SOURCE_SHA256`], so every
/// resource fits (ADR-0172 Decision 1).
pub const MAX_EXTRA_TAGS: usize = MAX_TAGS_PER_RESOURCE - OWNERSHIP_TAG_COUNT - 1;

/// Characters Azure refuses in a tag name.
const RESERVED_TAG_NAME_CHARS: [char; 7] = ['<', '>', '%', '&', '\\', '?', '/'];

/// Azure's tag rules ([`validate_extra_tags`], [`validate_tags`]), for
/// [`OwnershipTags::merged_under`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AzureTagRules;

impl TagRules for AzureTagRules {
    type Error = Error;

    fn validate_extra(&self, extra: &BTreeMap<String, String>) -> Result<()> {
        validate_extra_tags(extra)
    }

    fn validate(&self, tags: &BTreeMap<String, String>) -> Result<()> {
        validate_tags(tags)
    }
}

/// The tags of a resource banlieue creates on Azure, from its ownership
/// tags.
pub trait MergedTags {
    /// The ownership tags plus `extra` (tags an organisation's Azure Policy
    /// requires, ADR-0172 Decision 1), validated and within Azure's count
    /// limit. The ownership tags always win: `extra` may not name anything
    /// in [`RESERVED_TAG_PREFIX`], in any case.
    ///
    /// # Errors
    /// [`Error::InvalidTag`] when [`validate_extra_tags`] refuses `extra`,
    /// or when the result is not a valid tag set.
    fn merged_with(&self, extra: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>>;
}

impl MergedTags for OwnershipTags {
    fn merged_with(&self, extra: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
        self.merged_under(&AzureTagRules, extra, &[])
    }
}

/// Validates tags configured on a `Provider` (ADR-0172 Decision 1): each
/// name and value as Azure requires, no name in [`RESERVED_TAG_PREFIX`]
/// (compared case-insensitively, since Azure folds tag-name case and
/// `Banlieue-Owner-Uid` would replace the ownership tag), no two names that
/// differ only in case, and at most [`MAX_EXTRA_TAGS`].
///
/// # Errors
/// [`Error::InvalidTag`] naming the first rule broken.
pub fn validate_extra_tags(extra: &BTreeMap<String, String>) -> Result<()> {
    if extra.len() > MAX_EXTRA_TAGS {
        return Err(Error::InvalidTag(format!(
            "{} extra tags; at most {MAX_EXTRA_TAGS} fit beside banlieue's own",
            extra.len()
        )));
    }
    for (name, value) in extra {
        validate_tag_name(name)?;
        validate_tag_value(value)?;
        if is_reserved_key(name) {
            return Err(Error::InvalidTag(format!(
                "{name} is in banlieue's own {RESERVED_TAG_PREFIX} tag namespace and cannot be set from configuration"
            )));
        }
    }
    check_case_folded_duplicates(extra)
}

/// Refuses two names that differ only in case: Azure treats them as one tag.
fn check_case_folded_duplicates(tags: &BTreeMap<String, String>) -> Result<()> {
    let mut seen = std::collections::BTreeSet::new();
    for name in tags.keys() {
        if !seen.insert(name.to_lowercase()) {
            return Err(Error::InvalidTag(format!(
                "tag {name} differs from another only in case; Azure tag names are case-insensitive"
            )));
        }
    }
    Ok(())
}

/// Validates a tag name against Azure's rules.
///
/// # Errors
/// [`Error::InvalidTag`] if the name is empty, too long, or contains a
/// reserved or control character.
pub fn validate_tag_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::InvalidTag(
            "a tag name must not be empty".to_string(),
        ));
    }
    if name.chars().count() > MAX_TAG_NAME_LEN {
        return Err(Error::InvalidTag(format!(
            "tag name longer than {MAX_TAG_NAME_LEN} characters"
        )));
    }
    if let Some(c) = name
        .chars()
        .find(|c| RESERVED_TAG_NAME_CHARS.contains(c) || c.is_control())
    {
        return Err(Error::InvalidTag(format!(
            "tag name {name:?} contains {c:?}, which Azure refuses"
        )));
    }
    Ok(())
}

/// Validates a tag value against Azure's length limit.
///
/// # Errors
/// [`Error::InvalidTag`] if the value is too long.
pub fn validate_tag_value(value: &str) -> Result<()> {
    if value.chars().count() > MAX_TAG_VALUE_LEN {
        return Err(Error::InvalidTag(format!(
            "tag value longer than {MAX_TAG_VALUE_LEN} characters"
        )));
    }
    Ok(())
}

/// Validates every tag, the count, and that no two names differ only in
/// case.
///
/// # Errors
/// [`Error::InvalidTag`] on the first invalid name or value, too many tags,
/// or a case-folded duplicate.
pub fn validate_tags(tags: &BTreeMap<String, String>) -> Result<()> {
    if tags.len() > MAX_TAGS_PER_RESOURCE {
        return Err(Error::InvalidTag(format!(
            "{} tags; Azure allows {MAX_TAGS_PER_RESOURCE}",
            tags.len()
        )));
    }
    for (name, value) in tags {
        validate_tag_name(name)?;
        validate_tag_value(value)?;
    }
    check_case_folded_duplicates(tags)
}

#[cfg(test)]
#[path = "tags_tests.rs"]
mod tags_tests;
