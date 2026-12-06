// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `metrics.rs`: this provider's sweep counters keep their
//! names (an operator contract). How they count is `banlieue_cloud::sweep`'s
//! and tested there.

#[cfg(test)]
mod tests {
    use banlieue_provider_sdk::metrics::Metrics;

    use super::super::*;

    const PROVIDER: &str = "banlieue-system.lmvm-test";

    #[test]
    fn the_counters_are_registered_under_this_providers_names() {
        assert_eq!(SWEEPS_NAME, "banlieue_lambda_microvms_orphan_sweeps");
        assert_eq!(
            SWEEP_RESOURCES_NAME,
            "banlieue_lambda_microvms_orphan_sweep_resources"
        );
        let metrics = Metrics::new("banlieue-provider-lambda-microvms");
        let sweep = SweepMetrics::default();
        sweep.register(&metrics, &SWEEP_METRIC_NAMES);
        sweep.record_skipped(PROVIDER);
        sweep.record(
            PROVIDER,
            &banlieue_cloud::sweep::SweepReport::for_candidates(1),
        );
        let text = metrics.encode().expect("encode");
        for expected in [
            format!(
                r#"banlieue_lambda_microvms_orphan_sweeps_total{{provider="{PROVIDER}",result="{}"}} 1"#,
                sweep_result::SKIPPED
            ),
            format!(
                r#"banlieue_lambda_microvms_orphan_sweep_resources_total{{provider="{PROVIDER}",result="{}"}} 1"#,
                resource_result::FOUND
            ),
        ] {
            assert!(text.contains(&expected), "missing {expected}:\n{text}");
        }
        assert!(text.contains(SWEEP_METRIC_NAMES.resources_help), "{text}");
    }
}
