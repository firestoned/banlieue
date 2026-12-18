// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `tags.rs`: the ownership tags and verdict both clouds share.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::*;

    const UID: &str = "0b9c5f0e-7a40-4d27-9e2c-1c3a8f5d2b11";
    const KIND: &str = "EC2Machine";

    fn ownership() -> OwnershipTags {
        OwnershipTags::new(UID, KIND, "banlieue-system", "cloud-a")
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    /// A rule set that refuses what the test names, recording nothing else.
    struct Rules {
        max: usize,
    }

    impl TagRules for Rules {
        type Error = String;

        fn validate_extra(&self, extra: &BTreeMap<String, String>) -> Result<(), String> {
            if extra.keys().any(|k| is_reserved_key(k)) {
                return Err("reserved".to_string());
            }
            Ok(())
        }

        fn validate(&self, tags: &BTreeMap<String, String>) -> Result<(), String> {
            if tags.len() > self.max {
                return Err("too many".to_string());
            }
            Ok(())
        }
    }

    const ROOMY: Rules = Rules { max: 50 };

    // ---- names: one set on every cloud (ADR-0158 Decision 4) ----

    #[test]
    fn the_tag_names_are_the_operator_contract() {
        assert_eq!(TAG_OWNER_UID, "banlieue-owner-uid");
        assert_eq!(TAG_OWNER_KIND, "banlieue-owner-kind");
        assert_eq!(TAG_PROVIDER, "banlieue-provider");
        assert_eq!(TAG_OWNER_NAMESPACE, "banlieue-owner-namespace");
        assert_eq!(TAG_SOURCE_SHA256, "banlieue-source-sha256");
        assert_eq!(RESERVED_TAG_PREFIX, "banlieue-");
    }

    #[test]
    fn ownership_tags_render_as_three_tags_and_the_provider_key() {
        let tags = ownership().to_map();
        assert_eq!(tags.len(), OWNERSHIP_TAG_COUNT - 1);
        assert_eq!(tags.get(TAG_OWNER_UID).map(String::as_str), Some(UID));
        assert_eq!(tags.get(TAG_OWNER_KIND).map(String::as_str), Some(KIND));
        assert_eq!(
            tags.get(TAG_PROVIDER).map(String::as_str),
            Some("banlieue-system.cloud-a")
        );
    }

    #[test]
    fn the_owner_namespace_is_tagged_only_when_set_and_reads_back() {
        assert!(!ownership().to_map().contains_key(TAG_OWNER_NAMESPACE));
        let scoped = ownership().with_owner_namespace("team-a");
        let tags = scoped.to_map();
        assert_eq!(tags.len(), OWNERSHIP_TAG_COUNT);
        assert_eq!(
            tags.get(TAG_OWNER_NAMESPACE).map(String::as_str),
            Some("team-a")
        );
        assert_eq!(OwnershipTags::from_tags(&tags), Some(scoped));
    }

    #[test]
    fn ownership_does_not_read_back_without_all_three() {
        let mut tags = ownership().to_map();
        tags.remove(TAG_PROVIDER);
        assert_eq!(OwnershipTags::from_tags(&tags), None);
    }

    // ---- ownership: the UID tag, exactly, and never an empty one ----

    #[test]
    fn owned_by_is_true_only_for_the_exact_uid() {
        let tags = ownership().to_map();
        assert!(owned_by(&tags, UID));
        assert!(ownership().owns(&tags));
        assert!(!owned_by(&tags, "another-uid"));
        assert!(!owned_by(&tags, &UID.to_uppercase()));
        assert!(!owned_by(&BTreeMap::new(), UID));
    }

    #[test]
    fn owned_by_ignores_a_uid_in_any_other_tag() {
        let tags = map(&[("Name", UID), ("Banlieue-Owner-Uid", UID)]);
        assert!(!owned_by(&tags, UID));
    }

    /// ADR-0158 Decision 7: the stricter copy wins on every cloud.
    #[test]
    fn an_empty_uid_is_never_ours() {
        let nobody = OwnershipTags::new("", KIND, "ns", "p");
        assert!(!owned_by(&nobody.to_map(), ""));
        assert!(!owned_by(&BTreeMap::new(), ""));
        assert!(!nobody.owns(&nobody.to_map()));
        assert_eq!(
            Ownership::of(Some(&nobody.to_map()), ""),
            Ownership::Foreign(Some(String::new()))
        );
    }

    #[test]
    fn the_verdict_is_ours_foreign_or_absent() {
        let mine = ownership().to_map();
        let other = map(&[(TAG_OWNER_UID, "another-uid")]);
        assert_eq!(Ownership::of(None, UID), Ownership::Absent);
        assert_eq!(Ownership::of(Some(&mine), UID), Ownership::Ours);
        assert_eq!(
            Ownership::of(Some(&other), UID),
            Ownership::Foreign(Some("another-uid".to_string()))
        );
        assert_eq!(
            Ownership::of(Some(&BTreeMap::new()), UID),
            Ownership::Foreign(None)
        );
    }

    #[test]
    fn a_foreign_owner_is_described_by_its_tag() {
        assert_eq!(describe_owner(None), "carries no banlieue-owner-uid tag");
        assert_eq!(describe_owner(Some("x")), "is tagged banlieue-owner-uid=x");
    }

    // ---- merging extra tags under a cloud's rules ----

    #[test]
    fn extra_tags_merge_beside_ownership_and_the_cloud_fixed_tags() {
        let merged = ownership()
            .merged_under(&ROOMY, &map(&[("CostCentre", "42")]), &[("Name", "web-0")])
            .expect("merges");
        assert_eq!(merged.get("CostCentre").map(String::as_str), Some("42"));
        assert_eq!(merged.get("Name").map(String::as_str), Some("web-0"));
        assert!(owned_by(&merged, UID));
        assert_eq!(merged.len(), OWNERSHIP_TAG_COUNT + 1);
    }

    #[test]
    fn the_cloud_rules_refuse_the_extra_set_and_the_result() {
        let hostile = map(&[(TAG_OWNER_UID, "someone-else")]);
        assert_eq!(
            ownership().merged_under(&ROOMY, &hostile, &[]),
            Err("reserved".to_string())
        );
        let tight = Rules { max: 2 };
        assert_eq!(
            ownership().merged_under(&tight, &BTreeMap::new(), &[]),
            Err("too many".to_string())
        );
    }

    #[test]
    fn a_reserved_key_is_recognised_in_any_case() {
        assert!(is_reserved_key("banlieue-anything"));
        assert!(is_reserved_key("Banlieue-Owner-Uid"));
        assert!(is_reserved_key("BANLIEUE-x"));
        assert!(!is_reserved_key("banlieue"));
        assert!(!is_reserved_key("cost-centre"));
        assert!(!is_reserved_key("b"));
    }

    // ---- ADR-0186 Decision 1: the exact keys banlieue sets ----

    /// Every `TAG_*` key banlieue writes is in the set: a key added later and
    /// left out would be configurable, and so forgeable, from a `Provider`.
    #[test]
    fn the_set_keys_are_every_tag_constant_banlieue_writes() {
        let mut have: Vec<&str> = BANLIEUE_SET_TAG_KEYS.to_vec();
        have.sort_unstable();
        let mut want = vec![
            TAG_OWNER_KIND,
            TAG_OWNER_NAMESPACE,
            TAG_OWNER_UID,
            TAG_PROVIDER,
            TAG_SOURCE_SHA256,
        ];
        want.sort_unstable();
        assert_eq!(have, want);
    }

    #[test]
    fn a_key_banlieue_sets_is_recognised_in_any_case() {
        for key in BANLIEUE_SET_TAG_KEYS {
            assert!(is_banlieue_set_key(key), "{key}");
            assert!(is_banlieue_set_key(&key.to_ascii_uppercase()), "{key}");
            assert!(is_banlieue_set_key(&format!("B{}", &key[1..])), "{key}");
        }
    }

    #[test]
    fn another_banlieue_key_is_not_one_banlieue_sets() {
        for key in [
            "banlieue-purpose",
            "banlieue-",
            "banlieue",
            "banlieue-owner-uid-2",
            "banlieue-provider-extra",
            "xbanlieue-provider",
            "cost-centre",
            "",
        ] {
            assert!(!is_banlieue_set_key(key), "{key:?}");
        }
    }

    /// The prefix check Azure still uses is unchanged by the exact-key set.
    #[test]
    fn the_prefix_check_is_unchanged_for_azure() {
        assert!(is_reserved_key("banlieue-purpose"));
        assert!(!is_banlieue_set_key("banlieue-purpose"));
    }

    #[test]
    fn ascii_prefix_matching_ignores_case_and_never_splits_a_character() {
        assert!(starts_with_ignore_ascii_case("AWS:thing", "aws:"));
        assert!(!starts_with_ignore_ascii_case("aw", "aws:"));
        assert!(!starts_with_ignore_ascii_case("é-bad", "e-"));
    }
}
