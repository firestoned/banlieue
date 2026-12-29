// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `tags.rs`.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::*;

    const UID: &str = "0b9c5f0e-7a40-4d27-9e2c-1c3a8f5d2b11";
    const DIGEST: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    fn ownership() -> OwnershipTags {
        OwnershipTags::new(UID, "EC2Machine", "banlieue-system", "aws-us-east-1")
    }

    fn extra(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn assert_invalid(result: Result<()>) {
        assert!(
            matches!(result, Err(Error::Invalid(_))),
            "expected Error::Invalid, got {result:?}"
        );
    }

    // ---- names: the shared ones are banlieue-cloud's, `Name` is EC2's ----

    #[test]
    fn the_name_tag_is_ec2s_own() {
        assert_eq!(TAG_NAME, "Name");
        // Ownership, Name and the optional digest tag (ADR-0186 Decision 2).
        assert_eq!(BANLIEUE_TAG_COUNT, OWNERSHIP_TAG_COUNT + 2);
        assert_eq!(MAX_EXTRA_TAGS, 44, "the same ceiling as banlieue-api");
    }

    #[test]
    fn ownership_tags_render_as_a_map_ec2_accepts() {
        let map = ownership().to_map();
        assert_eq!(map.len(), 3);
        assert_eq!(map.get(TAG_OWNER_UID).map(String::as_str), Some(UID));
        assert_eq!(
            map.get(TAG_OWNER_KIND).map(String::as_str),
            Some("EC2Machine")
        );
        assert_eq!(
            map.get(TAG_PROVIDER).map(String::as_str),
            Some("banlieue-system.aws-us-east-1")
        );
        assert!(validate_tags(&map).is_ok());
    }

    #[test]
    fn a_key_of_one_to_128_characters_is_accepted() {
        assert!(validate_tag_key("a").is_ok());
        assert!(validate_tag_key(&"k".repeat(MAX_TAG_KEY_LEN)).is_ok());
    }

    #[test]
    fn an_empty_or_long_key_is_refused() {
        assert_invalid(validate_tag_key(""));
        assert_invalid(validate_tag_key(&"k".repeat(MAX_TAG_KEY_LEN + 1)));
    }

    #[test]
    fn key_length_counts_characters_not_bytes() {
        assert!(validate_tag_key(&"\u{e9}".repeat(MAX_TAG_KEY_LEN)).is_ok());
        assert_invalid(validate_tag_key(&"\u{e9}".repeat(MAX_TAG_KEY_LEN + 1)));
    }

    #[test]
    fn a_key_in_the_aws_prefix_is_refused_in_any_case() {
        assert_invalid(validate_tag_key("aws:cloudformation:stack-name"));
        assert_invalid(validate_tag_key("AWS:foo"));
        assert_invalid(validate_tag_key("Aws:foo"));
        assert_invalid(validate_tag_key("aws:"));
        assert!(validate_tag_key("awsfoo").is_ok());
        assert!(validate_tag_key("my:aws:thing").is_ok());
    }

    #[test]
    fn a_value_of_zero_to_256_characters_is_accepted() {
        assert!(validate_tag_value("").is_ok());
        assert!(validate_tag_value(&"v".repeat(MAX_TAG_VALUE_LEN)).is_ok());
        assert_invalid(validate_tag_value(&"v".repeat(MAX_TAG_VALUE_LEN + 1)));
    }

    #[test]
    fn ec2_documented_characters_are_accepted() {
        assert!(validate_tag_key("Cost Centre+1-2=3.4_5:6/7@8").is_ok());
        assert!(validate_tag_value("Cost Centre+1-2=3.4_5:6/7@8").is_ok());
        assert!(validate_tag_key("\u{e9}quipe").is_ok());
    }

    #[test]
    fn characters_outside_the_documented_set_are_refused() {
        for bad in [
            "a,b", "a;b", "a*b", "a<b", "a%b", "a\tb", "a\nb", "a#b", "a\"b",
        ] {
            assert_invalid(validate_tag_key(bad));
            assert_invalid(validate_tag_value(bad));
        }
    }

    #[test]
    fn at_most_50_tags_per_resource() {
        let full: BTreeMap<String, String> = (0..MAX_TAGS_PER_RESOURCE)
            .map(|i| (format!("k{i}"), String::new()))
            .collect();
        assert!(validate_tags(&full).is_ok());
        let mut over = full;
        over.insert("one-more".to_string(), String::new());
        assert_invalid(validate_tags(&over));
    }

    #[test]
    fn validate_tags_checks_every_key_and_value() {
        assert_invalid(validate_tags(&extra(&[("ok", "v"), ("aws:x", "v")])));
        assert_invalid(validate_tags(&extra(&[("ok", "bad,value")])));
    }

    // ---- configured extra tags (ADR-0172 for EC2) ----

    /// ADR-0186 Decision 1: the keys banlieue sets are refused in any case.
    #[test]
    fn extra_tags_may_not_use_a_key_banlieue_sets_in_any_case() {
        for key in [
            TAG_OWNER_UID,
            TAG_OWNER_KIND,
            TAG_PROVIDER,
            TAG_OWNER_NAMESPACE,
            TAG_SOURCE_SHA256,
        ] {
            for variant in [key.to_string(), key.to_ascii_uppercase()] {
                assert_invalid(validate_extra_tags(&extra(&[(&variant, "x")])));
            }
        }
        assert!(validate_extra_tags(&extra(&[("banlieue", "x")])).is_ok());
    }

    /// ADR-0186 Decision 1: any other `banlieue-` key is configurable, so an
    /// account whose policy keys on its own tag can be served.
    #[test]
    fn extra_tags_may_use_any_other_banlieue_key() {
        for key in [
            "banlieue-purpose",
            "Banlieue-Purpose",
            "banlieue-owner-uid-2",
        ] {
            assert!(
                validate_extra_tags(&extra(&[(key, "banlieue")])).is_ok(),
                "{key}"
            );
        }
    }

    /// The configured tag is on the resource, beside banlieue's own, and the
    /// ownership tags still win and still decide ownership.
    #[test]
    fn resource_tags_carry_a_configured_banlieue_key_beside_ownership() {
        let tags = ownership()
            .resource_tags(Some("web-0"), &extra(&[("banlieue-purpose", "banlieue")]))
            .unwrap();
        assert_eq!(
            tags.get("banlieue-purpose").map(String::as_str),
            Some("banlieue")
        );
        assert_eq!(tags.get(TAG_OWNER_UID).map(String::as_str), Some(UID));
        assert!(owned_by(&tags, UID));
        assert!(
            ownership()
                .resource_tags(None, &extra(&[("BANLIEUE-OWNER-UID", "x")]))
                .is_err(),
            "a configured key cannot pose as ownership"
        );
    }

    #[test]
    fn extra_tags_may_not_set_the_name_tag() {
        assert_invalid(validate_extra_tags(&extra(&[(TAG_NAME, "x")])));
    }

    #[test]
    fn extra_tags_must_leave_room_for_banlieues_own() {
        assert_eq!(MAX_EXTRA_TAGS + BANLIEUE_TAG_COUNT, MAX_TAGS_PER_RESOURCE);
        let fits: BTreeMap<String, String> = (0..MAX_EXTRA_TAGS)
            .map(|i| (format!("cost-{i}"), "x".to_string()))
            .collect();
        assert!(validate_extra_tags(&fits).is_ok());
        let mut over = fits;
        over.insert("one-more".to_string(), "x".to_string());
        assert_invalid(validate_extra_tags(&over));
    }

    #[test]
    fn resource_tags_carry_ownership_name_digest_and_extra() {
        let tags = ownership()
            .with_owner_namespace("tenant-a")
            .resource_tags(Some("web-0"), &extra(&[("CostCentre", "42")]))
            .unwrap();
        // Ownership (4), Name and the extra tag; the digest tag is not set here.
        assert_eq!(tags.len(), BANLIEUE_TAG_COUNT);
        assert_eq!(tags.get(TAG_NAME).map(String::as_str), Some("web-0"));
        assert!(
            !tags.contains_key(TAG_SOURCE_SHA256),
            "the digest travels in the description, not a tag (account policy)"
        );
        assert_eq!(tags.get("CostCentre").map(String::as_str), Some("42"));
        assert!(owned_by(&tags, UID));
    }

    #[test]
    fn resource_tags_fit_50_with_every_tag_banlieue_sets() {
        let most: BTreeMap<String, String> = (0..MAX_EXTRA_TAGS)
            .map(|i| (format!("cost-{i}"), "x".to_string()))
            .collect();
        let tags = ownership()
            .with_owner_namespace("tenant-a")
            .resource_tags(Some("web-0"), &most)
            .unwrap();
        // The publisher adds the digest tag (`tagSourceDigest`) after the merge:
        // that makes exactly 50.
        assert_eq!(tags.len() + 1, MAX_TAGS_PER_RESOURCE);
    }

    #[test]
    fn resource_tags_refuse_a_forged_ownership_tag() {
        let result = ownership().resource_tags(None, &extra(&[(TAG_OWNER_UID, "x")]));
        assert!(matches!(result, Err(Error::Invalid(_))));
    }

    #[test]
    fn resource_tags_refuse_an_invalid_name() {
        let result = ownership().resource_tags(Some("web;0"), &BTreeMap::new());
        assert!(matches!(result, Err(Error::Invalid(_))));
    }

    #[test]
    fn resource_tags_refuse_an_invalid_owner_value() {
        let bad = OwnershipTags::new(UID, "EC2Machine", "ns", "name,with,commas");
        let result = bad.resource_tags(None, &BTreeMap::new());
        assert!(matches!(result, Err(Error::Invalid(_))));
    }

    // ---- EC2 Query encoding ----

    #[test]
    fn tag_filter_name_is_tag_colon_key() {
        assert_eq!(tag_filter_name(TAG_OWNER_UID), "tag:banlieue-owner-uid");
        assert_eq!(tag_filter_name(TAG_NAME), "tag:Name");
    }

    #[test]
    fn resource_types_render_ec2_strings() {
        assert_eq!(TagResourceType::Instance.as_str(), "instance");
        assert_eq!(TagResourceType::Volume.as_str(), "volume");
        assert_eq!(
            TagResourceType::NetworkInterface.as_str(),
            "network-interface"
        );
        assert_eq!(TagResourceType::Snapshot.as_str(), "snapshot");
        assert_eq!(TagResourceType::Image.as_str(), "image");
        assert_eq!(
            TagResourceType::ImportSnapshotTask.as_str(),
            "import-snapshot-task"
        );
        assert_eq!(TagResourceType::DedicatedHost.as_str(), "dedicated-host");
        assert_eq!(TagResourceType::Volume.to_string(), "volume");
    }

    #[test]
    fn tag_specification_params_are_one_based_and_ordered() {
        let tags = extra(&[("b", "2"), ("a", "1")]);
        let params = tag_specification_params(2, TagResourceType::Volume, &tags);
        let expected: Vec<(String, String)> = [
            ("TagSpecification.2.ResourceType", "volume"),
            ("TagSpecification.2.Tag.1.Key", "a"),
            ("TagSpecification.2.Tag.1.Value", "1"),
            ("TagSpecification.2.Tag.2.Key", "b"),
            ("TagSpecification.2.Tag.2.Value", "2"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
        assert_eq!(params, expected);
    }

    #[test]
    fn tag_specification_params_keep_an_empty_value() {
        let params = tag_specification_params(1, TagResourceType::Instance, &extra(&[("k", "")]));
        assert!(params.contains(&("TagSpecification.1.Tag.1.Value".to_string(), String::new())));
    }

    #[test]
    fn tag_specification_params_with_no_tags_name_only_the_type() {
        let params = tag_specification_params(1, TagResourceType::Image, &BTreeMap::new());
        assert_eq!(
            params,
            vec![(
                "TagSpecification.1.ResourceType".to_string(),
                "image".to_string()
            )]
        );
    }

    // ----- the digest in a description ----------------------------------------------

    #[test]
    fn a_description_carries_the_digest_and_gives_it_back() {
        let d = description_with_digest("banlieue image web", DIGEST);
        assert!(d.starts_with("banlieue image web "), "{d}");
        assert_eq!(digest_from_description(&d).as_deref(), Some(DIGEST));
        assert!(d.chars().count() <= 255);
        assert!(
            d.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-'),
            "only characters every EC2 description field accepts: {d}"
        );
    }

    #[test]
    fn a_description_without_a_digest_has_none() {
        for d in [
            "",
            "banlieue image web",
            "banlieue-source-sha256-nothex",
            "banlieue-source-sha256-abc",
        ] {
            assert_eq!(digest_from_description(d), None, "{d:?}");
        }
    }

    #[test]
    fn the_digest_is_read_lowercase_and_exactly_64_characters() {
        let upper = DIGEST.to_ascii_uppercase();
        let d = format!("x banlieue-source-sha256-{upper}");
        assert_eq!(digest_from_description(&d).as_deref(), Some(DIGEST));
        let longer = format!("x banlieue-source-sha256-{DIGEST}ff");
        assert_eq!(
            digest_from_description(&longer),
            None,
            "65 characters is not a digest"
        );
    }
}
