// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Fixtures shared by this crate's unit tests. Placeholders only: the
//! documentation account `111122223333` and the region of
//! `FakeLambdaMicrovms::ca_central_1`.

use std::collections::BTreeMap;

use banlieue_api::banlieue::{
    Architecture, InstanceSizeMapping, LambdaMicrovmsConnection, NetworkClassMapping, Provider,
    ProviderCapabilities, ProviderConnection, ProviderSpec,
};
use banlieue_api::common::LocalObjectReference;
use kube::api::ObjectMeta;

/// Region of `FakeLambdaMicrovms::ca_central_1`.
pub const REGION: &str = "ca-central-1";
/// The region's Lambda endpoint.
pub const ENDPOINT: &str = "https://lambda.ca-central-1.amazonaws.com";
/// A role in the documentation account.
pub const ROLE_ARN: &str = "arn:aws:iam::111122223333:role/banlieue-provider";
/// The execution role a `Provider` may pass to its MicroVMs.
pub const EXECUTION_ROLE_ARN: &str = "arn:aws:iam::111122223333:role/banlieue-guest";
/// A customer-managed key.
pub const KMS_KEY_ARN: &str =
    "arn:aws:kms:ca-central-1:111122223333:key/0123abcd-0000-4000-8000-000000000000";
/// A VPC egress network connector.
pub const CONNECTOR_ARN: &str =
    "arn:aws:lambda:ca-central-1:111122223333:network-connector:nc-0123456789abcdef0";
/// Provider name.
pub const PROVIDER: &str = "lmvm-cc";
/// Provider (home) namespace.
pub const HOME: &str = "banlieue-system";
/// The `banlieue-provider` tag value of [`PROVIDER`].
pub const PROVIDER_TAG: &str = "banlieue-system.lmvm-cc";
/// A `VMClass` mapped to a 2 GiB MicroVM.
pub const CLASS_SMALL: &str = "sandbox-small";
/// The size [`CLASS_SMALL`] maps to, MiB.
pub const SIZE_SMALL: u32 = 2048;
/// A network class mapped to [`CONNECTOR_ARN`].
pub const NETWORK_VPC: &str = "vpc-egress";

/// The `lambdaMicrovms` connection block.
#[must_use]
pub fn lmvm() -> LambdaMicrovmsConnection {
    LambdaMicrovmsConnection {
        region: REGION.into(),
        role_arn: ROLE_ARN.into(),
        architecture: Architecture::Arm64,
        sts_endpoint: None,
        service_quotas_endpoint: None,
        execution_role_arn: None,
        kms_key_arn: None,
        idle_policy: None,
        extra_tags: BTreeMap::new(),
        publisher: None,
    }
}

/// A connection, with or without its `lambdaMicrovms` block.
#[must_use]
pub fn connection(block: Option<LambdaMicrovmsConnection>) -> ProviderConnection {
    ProviderConnection {
        endpoint: ENDPOINT.into(),
        credentials_ref: None,
        insecure_skip_tls_verify: false,
        ca_bundle: None,
        azure: None,
        ec2: None,
        lambda_microvms: block,
    }
}

/// A size mapping.
#[must_use]
pub fn size(vm_class: &str, mib: u32) -> InstanceSizeMapping {
    InstanceSizeMapping {
        vm_class: vm_class.into(),
        size: mib.to_string(),
        per_zone: Vec::new(),
    }
}

/// A network class mapped to [`CONNECTOR_ARN`].
#[must_use]
pub fn network(name: &str) -> NetworkClassMapping {
    NetworkClassMapping {
        name: name.into(),
        target: Some(BTreeMap::from([(
            banlieue_api::banlieue::LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY.to_string(),
            CONNECTOR_ARN.to_string(),
        )])),
        ..Default::default()
    }
}

/// Capabilities mapping [`CLASS_SMALL`] to [`SIZE_SMALL`].
#[must_use]
pub fn capabilities() -> ProviderCapabilities {
    ProviderCapabilities {
        instance_sizes: vec![size(CLASS_SMALL, SIZE_SMALL)],
        ..Default::default()
    }
}

/// A `lambda-microvms` `Provider` with `capabilities`.
#[must_use]
pub fn provider(capabilities: ProviderCapabilities) -> Provider {
    Provider {
        metadata: ObjectMeta {
            name: Some(PROVIDER.into()),
            namespace: Some(HOME.into()),
            generation: Some(1),
            ..Default::default()
        },
        spec: ProviderSpec {
            provider_class_ref: LocalObjectReference {
                name: "lambda-microvms".into(),
            },
            connection: connection(Some(lmvm())),
            capabilities,
            paused: false,
            use_content_library: false,
            failure_domain_name_overrides: Vec::new(),
            attestation: None,
            scheduling: None,
            namespace_selector: None,
        },
        status: None,
    }
}

/// Registers a built image `name` of `mib` (arm64) in `fake`, tagged as
/// `provider_tag`'s when given; returns its ARN.
pub async fn image(
    fake: &banlieue_aws::FakeLambdaMicrovms,
    name: &str,
    mib: u32,
    provider_tag: Option<&str>,
) -> String {
    use banlieue_aws::LambdaMicrovmsApi;
    use banlieue_aws::lambda_microvms::Architecture as AwsArchitecture;
    use banlieue_aws::tags::{TAG_OWNER_KIND, TAG_PROVIDER};

    let arn = fake.add_image(name, mib, AwsArchitecture::Arm64);
    if let Some(tag) = provider_tag {
        let tags = BTreeMap::from([
            (TAG_PROVIDER.to_string(), tag.to_string()),
            (TAG_OWNER_KIND.to_string(), "VMImage".to_string()),
        ]);
        fake.tag_resource(&arn, &tags).await.expect("tags");
    }
    arn
}

/// Launches a MicroVM of `image_arn` in `fake` with `token`; returns its ID.
pub async fn launch(
    fake: &banlieue_aws::FakeLambdaMicrovms,
    image_arn: &str,
    token: &str,
) -> String {
    use banlieue_aws::LambdaMicrovmsApi;
    use banlieue_aws::lambda_microvms::{MAX_MAXIMUM_DURATION_SECONDS, RunMicrovmRequest};

    fake.run_microvm(&RunMicrovmRequest {
        image_arn: image_arn.into(),
        client_token: token.into(),
        maximum_duration_seconds: MAX_MAXIMUM_DURATION_SECONDS,
        ..RunMicrovmRequest::default()
    })
    .await
    .expect("launches")
    .microvm_id
}
