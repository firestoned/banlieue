// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `leftovers.rs`: the cost guard's failure message.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::sweep::Tagged;

    const SUITE: &str = "e2e_machine";
    const MARKER: &str = "tag Name=e2e-ec2-*";

    #[test]
    fn nothing_left_is_no_failure() {
        assert_eq!(leftovers_message(SUITE, MARKER, &[]), None);
        assert_eq!(ensure_none_left(SUITE, MARKER, &[]), Ok(()));
    }

    #[test]
    fn the_failure_names_the_suite_the_marker_and_every_leftover() {
        let found = [
            Leftover::new("instance", "i-0000000000000000a", "running, Name=e2e-ec2-x"),
            Leftover::new("volume", "vol-0000000000000000b", ""),
        ];
        let message = ensure_none_left(SUITE, MARKER, &found).expect_err("fails");
        assert!(
            message.starts_with(
                "e2e_machine: an earlier run left 2 billable resource(s) marked tag Name=e2e-ec2-*"
            ),
            "{message}"
        );
        assert!(message.contains("never deletes them"), "{message}");
        assert!(
            message.contains("\n  - instance i-0000000000000000a (running, Name=e2e-ec2-x)"),
            "{message}"
        );
        assert!(
            message.ends_with("\n  - volume vol-0000000000000000b"),
            "{message}"
        );
        assert_eq!(leftovers_message(SUITE, MARKER, &found), Some(message));
    }

    struct Listed {
        tags: std::collections::BTreeMap<String, String>,
        gone: bool,
    }

    impl crate::sweep::Tagged for Listed {
        fn tags(&self) -> &std::collections::BTreeMap<String, String> {
            &self.tags
        }
        fn created(&self) -> Option<jiff::Timestamp> {
            None
        }
        fn is_gone(&self) -> bool {
            self.gone
        }
    }

    fn listed(provider: &str, gone: bool) -> Listed {
        Listed {
            tags: std::collections::BTreeMap::from([(
                crate::tags::TAG_PROVIDER.to_string(),
                provider.to_string(),
            )]),
            gone,
        }
    }

    #[test]
    fn only_this_providers_resources_not_going_away_are_held() {
        let all = [
            listed("ns.p", false),
            listed("ns.p", true),
            listed("ns.other", false),
            Listed {
                tags: std::collections::BTreeMap::new(),
                gone: false,
            },
        ];
        let held = still_held(&all, "ns.p");
        assert_eq!(held.len(), 1);
        assert!(!held[0].gone);
    }

    fn owned(uid: &str, kind: &str, namespace: &str) -> Listed {
        let mut tags = crate::tags::OwnershipTags::new(uid, kind, "ns", "p")
            .with_owner_namespace(namespace)
            .to_map();
        tags.insert("e2e-run".to_string(), format!("e2e-az-iso-{uid}"));
        Listed { tags, gone: false }
    }

    #[test]
    fn an_orphan_is_this_providers_kind_and_namespace_with_its_owner_gone() {
        let live = std::collections::BTreeSet::from(["live".to_string()]);
        let all = [
            owned("dead", "AzureVirtualMachine", "home"),
            owned("live", "AzureVirtualMachine", "home"),
            owned("dead", "VMImage", "home"),
            owned("dead", "AzureVirtualMachine", "team-a"),
            owned("", "AzureVirtualMachine", "home"),
        ];
        let found = orphaned(&all, "ns.p", "AzureVirtualMachine", "home", &live);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].tag(crate::tags::TAG_OWNER_UID), Some("dead"));
        assert!(orphaned(&all, "ns.other", "AzureVirtualMachine", "home", &live).is_empty());
    }

    #[test]
    fn a_run_tag_matches_by_prefix_and_ignores_what_is_going_away() {
        let mut going = owned("b", "x", "home");
        going.gone = true;
        let all = [owned("a", "x", "home"), going, listed("ns.p", false)];
        let found = tagged_with_prefix(&all, "e2e-run", "e2e-az-iso-");
        assert_eq!(found.len(), 1);
        assert!(tagged_with_prefix(&all, "e2e-run", "e2e-az-pool-").is_empty());
    }
}
