// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The cost guard of a live or e2e run (ADR-0158 Decision 8).
//!
//! Every live and e2e test that creates billable cloud resources starts by
//! listing what an earlier run of the same suite could have left, by the
//! suite's own tag, and fails naming each resource when anything is still
//! there. It never deletes what it finds: that was not created by this run,
//! and deleting it is a person's call.
//!
//! The listing is each suite's own (it holds the cloud client); this module
//! narrows it to what is still held ([`still_held`]) and turns that into
//! the failure ([`ensure_none_left`]), so the rule and the wording are the
//! same on every cloud and are unit tested.

use std::collections::BTreeSet;

use crate::sweep::Tagged;
use crate::tags::{TAG_OWNER_KIND, TAG_OWNER_NAMESPACE, TAG_OWNER_UID, TAG_PROVIDER};

/// One resource an earlier run left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Leftover {
    /// What it is (`instance`, `volume`, `ami`, `resource group`, ...).
    pub kind: String,
    /// The cloud's ID or name for it.
    pub id: String,
    /// What else helps a person find it: its state, its name tag.
    pub detail: String,
}

impl Leftover {
    /// A leftover of `kind` named `id`, with `detail`.
    #[must_use]
    pub fn new(kind: &str, id: &str, detail: &str) -> Self {
        Self {
            kind: kind.to_string(),
            id: id.to_string(),
            detail: detail.to_string(),
        }
    }
}

/// The resources of `listed` tagged for `provider` (`<namespace>.<name>` of
/// the `Provider` the suite drives) and not already going away: what an
/// earlier run still holds. A resource of another `Provider` is never the
/// suite's.
#[must_use]
pub fn still_held<'a, T: Tagged>(listed: &'a [T], provider: &str) -> Vec<&'a T> {
    listed
        .iter()
        .filter(|r| r.tag(TAG_PROVIDER) == Some(provider) && !r.is_gone())
        .collect()
}

/// The resources of `listed` banlieue created for an object of
/// `owner_kind` in `owner_namespace`, through the `Provider` tagged
/// `provider`, whose owner is not in `live_uids` and which are not already
/// going away. For a suite whose cloud resources carry no name it chose
/// (an Azure VM is named from its owner's UID), this is what an earlier run
/// left: the `Provider` under test's own tags, with an owner that no longer
/// exists. An empty owner tag is never anyone's (ADR-0158 Decision 7), so
/// it is not counted here.
#[must_use]
pub fn orphaned<'a, T: Tagged>(
    listed: &'a [T],
    provider: &str,
    owner_kind: &str,
    owner_namespace: &str,
    live_uids: &BTreeSet<String>,
) -> Vec<&'a T> {
    still_held(listed, provider)
        .into_iter()
        .filter(|r| r.tag(TAG_OWNER_KIND) == Some(owner_kind))
        .filter(|r| r.tag(TAG_OWNER_NAMESPACE) == Some(owner_namespace))
        .filter(|r| {
            r.tag(TAG_OWNER_UID)
                .is_some_and(|uid| !uid.is_empty() && !live_uids.contains(uid))
        })
        .collect()
}

/// The resources of `listed` whose tag `key` starts with `value_prefix`
/// (a suite's own run tag, whatever the run) and which are not already
/// going away.
#[must_use]
pub fn tagged_with_prefix<'a, T: Tagged>(
    listed: &'a [T],
    key: &str,
    value_prefix: &str,
) -> Vec<&'a T> {
    listed
        .iter()
        .filter(|r| r.tag(key).is_some_and(|v| v.starts_with(value_prefix)) && !r.is_gone())
        .collect()
}

/// The failure for `found`, listed by `marker` (how the suite tags or
/// names what it creates) before `suite` creates anything; `None` when
/// nothing is left.
#[must_use]
pub fn leftovers_message(suite: &str, marker: &str, found: &[Leftover]) -> Option<String> {
    if found.is_empty() {
        return None;
    }
    let lines: Vec<String> = found
        .iter()
        .map(|l| {
            if l.detail.is_empty() {
                return format!("  - {} {}", l.kind, l.id);
            }
            format!("  - {} {} ({})", l.kind, l.id, l.detail)
        })
        .collect();
    Some(format!(
        "{suite}: an earlier run left {} billable resource(s) marked {marker}; \
         this run creates nothing until they are gone, and never deletes them itself \
         (ADR-0158 Decision 8). Check and delete them, then run again:\n{}",
        found.len(),
        lines.join("\n")
    ))
}

/// `Ok` when `found` is empty, else the failure [`leftovers_message`]
/// writes.
///
/// # Errors
/// The failure message naming every leftover.
pub fn ensure_none_left(suite: &str, marker: &str, found: &[Leftover]) -> Result<(), String> {
    leftovers_message(suite, marker, found).map_or(Ok(()), Err)
}

#[cfg(test)]
#[path = "leftovers_tests.rs"]
mod leftovers_tests;
