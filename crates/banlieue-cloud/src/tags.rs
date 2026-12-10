// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Ownership tags on every cloud resource banlieue creates (ADR-0158
//! Decision 4), the same on every cloud.
//!
//! Names use `-`, never `/` (Azure refuses a `/` in a tag name). banlieue
//! deletes only a resource whose [`TAG_OWNER_UID`] equals the object it acts
//! for ([`owned_by`]), and adopts a tagged resource instead of creating a
//! second one ([`Ownership`]). **An empty owner UID is never ours** (ADR-0158
//! Decision 7): a resource tagged with one is foreign to every object.
//!
//! What is each cloud's own stays in its client: the tag syntax and limits
//! (a [`TagRules`] implementation) and the wire encoding.

use std::collections::BTreeMap;

/// The owning object's `metadata.uid`.
pub const TAG_OWNER_UID: &str = "banlieue-owner-uid";
/// The kind that created the resource.
pub const TAG_OWNER_KIND: &str = "banlieue-owner-kind";
/// `<namespace>.<name>` of the `Provider` the resource belongs to.
pub const TAG_PROVIDER: &str = "banlieue-provider";
/// The owning object's namespace (ADR-0158 Decision 4, amended 2026-11-25):
/// lets a provider that can list only its home namespace sweep exactly the
/// resources it can prove are orphans, and nothing a tenant namespace owns.
pub const TAG_OWNER_NAMESPACE: &str = "banlieue-owner-namespace";
/// On a published image: the SHA-256 (lowercase hex) of the raw disk it was
/// published from (ADR-0162 Decision 6).
pub const TAG_SOURCE_SHA256: &str = "banlieue-source-sha256";
/// The prefix of every tag banlieue sets itself. Azure refuses configured
/// extra tags with it, in any case (ADR-0172 Decision 1); EC2 refuses only
/// [`BANLIEUE_SET_TAG_KEYS`] (ADR-0186 Decision 1).
pub const RESERVED_TAG_PREFIX: &str = "banlieue-";
/// Every key banlieue writes and reads back, the exact set EC2 refuses in
/// configured extra tags (ADR-0186 Decision 1). A key banlieue starts to set
/// later MUST be added here in the same change; a test fails if a `TAG_*`
/// constant is missing. Mirrored by `banlieue-api` (`aws::validate_extra_tags`)
/// and the CEL rule in `deploy/admission/provider-ec2-governance.yaml`.
pub const BANLIEUE_SET_TAG_KEYS: [&str; 5] = [
    TAG_OWNER_UID,
    TAG_OWNER_KIND,
    TAG_OWNER_NAMESPACE,
    TAG_PROVIDER,
    TAG_SOURCE_SHA256,
];
/// The most ownership tags one resource carries: UID, kind, provider and
/// owner namespace.
pub const OWNERSHIP_TAG_COUNT: usize = 4;

/// What prefixes a foreign owner's description.
const FOREIGN_TAGGED: &str = "is tagged";
/// The description of a resource without [`TAG_OWNER_UID`].
const FOREIGN_UNTAGGED: &str = "carries no";

/// A cloud's tag syntax and limits, applied when ownership and extra tags
/// are merged ([`OwnershipTags::merged_under`]).
pub trait TagRules {
    /// The cloud's error for a refused tag set.
    type Error;

    /// Validates tags configured on a `Provider` (ADR-0172 Decision 1): the
    /// cloud's key and value rules, no key in [`RESERVED_TAG_PREFIX`], and
    /// a count that leaves room for banlieue's own.
    ///
    /// # Errors
    /// The cloud's error naming the first rule broken.
    fn validate_extra(&self, extra: &BTreeMap<String, String>) -> Result<(), Self::Error>;

    /// Validates a resource's whole tag set against the cloud's rules.
    ///
    /// # Errors
    /// The cloud's error naming the first rule broken.
    fn validate(&self, tags: &BTreeMap<String, String>) -> Result<(), Self::Error>;
}

/// The ownership tags (ADR-0158 Decision 4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnershipTags {
    /// The owning object's UID.
    pub owner_uid: String,
    /// The owning object's kind.
    pub owner_kind: String,
    /// `<namespace>.<name>` of the `Provider`.
    pub provider: String,
    /// The owning object's namespace, when it has one.
    pub owner_namespace: Option<String>,
}

impl OwnershipTags {
    /// Tags for an object of `owner_kind` with `owner_uid`, served by the
    /// `Provider` `provider_namespace/provider_name`.
    #[must_use]
    pub fn new(
        owner_uid: &str,
        owner_kind: &str,
        provider_namespace: &str,
        provider_name: &str,
    ) -> Self {
        Self {
            owner_uid: owner_uid.to_string(),
            owner_kind: owner_kind.to_string(),
            provider: format!("{provider_namespace}.{provider_name}"),
            owner_namespace: None,
        }
    }

    /// The same tags, also naming the owning object's namespace
    /// ([`TAG_OWNER_NAMESPACE`]).
    #[must_use]
    pub fn with_owner_namespace(mut self, namespace: &str) -> Self {
        self.owner_namespace = Some(namespace.to_string());
        self
    }

    /// The ownership tags as a key to value map.
    #[must_use]
    pub fn to_map(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::from([
            (TAG_OWNER_UID.to_string(), self.owner_uid.clone()),
            (TAG_OWNER_KIND.to_string(), self.owner_kind.clone()),
            (TAG_PROVIDER.to_string(), self.provider.clone()),
        ]);
        if let Some(namespace) = &self.owner_namespace {
            map.insert(TAG_OWNER_NAMESPACE.to_string(), namespace.clone());
        }
        map
    }

    /// Reads the ownership tags back from a resource's tags; `None` unless
    /// the UID, kind and provider tags are all present.
    #[must_use]
    pub fn from_tags(tags: &BTreeMap<String, String>) -> Option<Self> {
        Some(Self {
            owner_uid: tags.get(TAG_OWNER_UID)?.clone(),
            owner_kind: tags.get(TAG_OWNER_KIND)?.clone(),
            provider: tags.get(TAG_PROVIDER)?.clone(),
            owner_namespace: tags.get(TAG_OWNER_NAMESPACE).cloned(),
        })
    }

    /// Whether a resource with `tags` belongs to this owner ([`owned_by`]).
    #[must_use]
    pub fn owns(&self, tags: &BTreeMap<String, String>) -> bool {
        owned_by(tags, &self.owner_uid)
    }

    /// Every tag for a resource banlieue creates: the `Provider`'s
    /// configured `extra` tags, the ownership tags, then `fixed` (tags the
    /// cloud's provider sets itself, such as EC2's `Name`). banlieue's own
    /// tags always win; `rules` refuses an `extra` that would collide.
    ///
    /// # Errors
    /// The cloud's error when `rules` refuses `extra` or the merged set.
    pub fn merged_under<R: TagRules>(
        &self,
        rules: &R,
        extra: &BTreeMap<String, String>,
        fixed: &[(&str, &str)],
    ) -> Result<BTreeMap<String, String>, R::Error> {
        rules.validate_extra(extra)?;
        let mut tags = extra.clone();
        tags.extend(self.to_map());
        for (key, value) in fixed {
            tags.insert((*key).to_string(), (*value).to_string());
        }
        rules.validate(&tags)?;
        Ok(tags)
    }
}

/// Whether a resource with `tags` belongs to the object with `uid`: its
/// [`TAG_OWNER_UID`] equals `uid` exactly. Name, other tags and location are
/// never evidence of ownership, and an empty `uid` owns nothing.
#[must_use]
pub fn owned_by(tags: &BTreeMap<String, String>, uid: &str) -> bool {
    if uid.is_empty() {
        return false;
    }
    tags.get(TAG_OWNER_UID).map(String::as_str) == Some(uid)
}

/// Whom an existing resource banlieue would adopt belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ownership {
    /// Tagged with this object's UID.
    Ours,
    /// Exists, but its [`TAG_OWNER_UID`] is another UID (`Some`, possibly
    /// empty) or absent (`None`).
    Foreign(Option<String>),
    /// No such resource.
    Absent,
}

impl Ownership {
    /// The verdict on a resource read: `tags` is `None` when there is no
    /// resource, `uid` the object banlieue acts for.
    #[must_use]
    pub fn of(tags: Option<&BTreeMap<String, String>>, uid: &str) -> Self {
        let Some(tags) = tags else {
            return Self::Absent;
        };
        if owned_by(tags, uid) {
            return Self::Ours;
        }
        Self::Foreign(tags.get(TAG_OWNER_UID).cloned())
    }
}

/// A human description of a foreign owner, for conditions and logs:
/// `is tagged banlieue-owner-uid=<uid>`, or `carries no banlieue-owner-uid
/// tag`.
#[must_use]
pub fn describe_owner(owner_uid: Option<&str>) -> String {
    owner_uid.map_or_else(
        || format!("{FOREIGN_UNTAGGED} {TAG_OWNER_UID} tag"),
        |uid| format!("{FOREIGN_TAGGED} {TAG_OWNER_UID}={uid}"),
    )
}

/// Whether `text` starts with the ASCII `prefix`, ignoring ASCII case.
#[must_use]
pub fn starts_with_ignore_ascii_case(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Whether `key` is in banlieue's own [`RESERVED_TAG_PREFIX`], in any case.
#[must_use]
pub fn is_reserved_key(key: &str) -> bool {
    starts_with_ignore_ascii_case(key, RESERVED_TAG_PREFIX)
}

/// Whether `key` is one of the keys banlieue sets itself
/// ([`BANLIEUE_SET_TAG_KEYS`]), in any case.
#[must_use]
pub fn is_banlieue_set_key(key: &str) -> bool {
    BANLIEUE_SET_TAG_KEYS
        .iter()
        .any(|set| set.eq_ignore_ascii_case(key))
}

#[cfg(test)]
#[path = "tags_tests.rs"]
mod tags_tests;
