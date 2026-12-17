// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `naming.rs`. The operator's `naming_tests.rs` covers the
//! same functions through its re-export.
//!
//! The exact strings below are a contract (ADR-0193): mediatore's broker
//! computes a Cloud Hypervisor provider's ServiceAccount name with these
//! functions and pins the same values in its own tests. Changing one breaks
//! every `x509pop` agent ID derived from it.

#[cfg(test)]
mod tests {
    use super::super::*;

    #[test]
    fn workload_name_is_prefixed_class_then_provider() {
        assert_eq!(
            workload_name("cloud-hypervisor", "ch-host-1"),
            "banlieue-provider-cloud-hypervisor-ch-host-1"
        );
    }

    #[test]
    fn long_names_are_truncated_to_a_valid_length_with_a_stable_hash() {
        let long = "x".repeat(80);
        let a = workload_name("cloud-hypervisor", &long);
        assert_eq!(a.len(), MAX_NAME_LEN);
        assert_eq!(a, workload_name("cloud-hypervisor", &long), "deterministic");
        assert_ne!(a, workload_name("cloud-hypervisor", &format!("{long}y")));
    }

    #[test]
    fn cluster_scoped_names_include_the_namespace() {
        assert_ne!(
            cluster_scoped_name("c", "ns-a", "p"),
            cluster_scoped_name("c", "ns-b", "p")
        );
    }

    #[test]
    fn the_cloud_hypervisor_service_account_name_is_pinned() {
        assert_eq!(
            workload_name("cloud-hypervisor", "host-a"),
            "banlieue-provider-cloud-hypervisor-host-a"
        );
    }

    #[test]
    fn a_truncated_name_keeps_its_exact_fnv1a_suffix() {
        let provider = format!("{}end", "host-a-".repeat(6));
        assert_eq!(
            workload_name("cloud-hypervisor", &provider),
            "banlieue-provider-cloud-hypervisor-host-a-host-a-host-1efcbd78"
        );
    }

    #[test]
    fn fnv1a32_matches_the_published_test_vectors() {
        // FNV-1a 32-bit reference values (the empty string is the offset basis).
        assert_eq!(fnv1a32(""), 0x811c_9dc5);
        assert_eq!(fnv1a32("a"), 0xe40c_292c);
        assert_eq!(fnv1a32("foobar"), 0xbf9c_f968);
    }

    #[test]
    fn a_name_at_the_limit_is_not_truncated() {
        let name = "a".repeat(MAX_NAME_LEN);
        assert_eq!(truncate_with_hash(&name), name);
    }
}
