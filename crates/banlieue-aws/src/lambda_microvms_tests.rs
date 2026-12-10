// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `lambda_microvms.rs`: each request against the shape the
//! `aws-sdk-lambdamicrovms` 1.23.0 serializers send, and each response in
//! the shape its deserializers read.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::super::*;

    const IMAGE_ARN: &str = "arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-512";
    const BASE_ARN: &str = "arn:aws:lambda:ca-central-1:aws:microvm-image:al2023-1";
    const MICROVM_ID: &str = "microvm-0f1e2d3c-4b5a-4968-8778-695a4b3c2d1e";

    fn run_request() -> RunMicrovmRequest {
        RunMicrovmRequest {
            image_arn: IMAGE_ARN.to_string(),
            image_version: Some("1.0".to_string()),
            client_token: "uid-hash-0123".to_string(),
            run_hook_payload: Some("{\"hello\":1}".to_string()),
            maximum_duration_seconds: 600,
            ..RunMicrovmRequest::default()
        }
    }

    fn body(request: &RestRequest) -> Value {
        serde_json::from_str(request.body.as_deref().expect("a body")).expect("JSON")
    }

    fn image_config() -> MicrovmImageConfig {
        MicrovmImageConfig {
            base_image_arn: BASE_ARN.to_string(),
            base_image_version: Some("4.2".to_string()),
            build_role_arn: "arn:aws:iam::111122223333:role/banlieue-build".to_string(),
            code_artifact_uri: "s3://banlieue-staging-example/contexts/sha256-ab.zip".to_string(),
            architecture: Some(Architecture::Arm64),
            minimum_memory_mib: Some(512),
            hooks: Some(Hooks {
                port: 9000,
                microvm: Some(MicrovmHooks {
                    run: Some(HookState::Enabled),
                    run_timeout_seconds: Some(30),
                    ..MicrovmHooks::default()
                }),
                image: Some(MicrovmImageHooks {
                    ready: Some(HookState::Enabled),
                    ready_timeout_seconds: Some(120),
                    ..MicrovmImageHooks::default()
                }),
            }),
            ..MicrovmImageConfig::default()
        }
    }

    // ----- endpoint and identifiers -----------------------------------------

    #[test]
    fn the_endpoint_is_the_regional_lambda_one() {
        assert_eq!(
            lambda_endpoint("ca-central-1").unwrap(),
            "https://lambda.ca-central-1.amazonaws.com/"
        );
        assert_eq!(
            lambda_endpoint("cn-north-1").unwrap(),
            "https://lambda.cn-north-1.amazonaws.com.cn/"
        );
        assert!(lambda_endpoint("evil.example.com/x").is_err());
    }

    #[test]
    fn an_image_is_named_by_its_arn_never_its_bare_name() {
        assert!(check_image_arn(IMAGE_ARN).is_ok());
        assert!(check_image_arn(BASE_ARN).is_ok());
        assert!(matches!(
            check_image_arn("sandbox-512"),
            Err(Error::Invalid(_))
        ));
        for bad in [
            "arn:aws:ec2:ca-central-1:111122223333:microvm-image:x",
            "arn:aws:lambda:ca-central-1:111122223333:function:x",
            "arn:aws:lambda:ca-central-1:1234:microvm-image:x",
            "arn:aws:lambda:nowhere:111122223333:microvm-image:x",
            "arn:aws:lambda:ca-central-1:111122223333:microvm-image:a/b",
            "arn:aws:lambda:ca-central-1:111122223333:microvm-image:",
        ] {
            assert!(check_image_arn(bad).is_err(), "{bad}");
        }
        assert_eq!(image_name_of(IMAGE_ARN), Some("sandbox-512"));
        assert_eq!(image_name_of("sandbox-512"), None);
    }

    #[test]
    fn an_id_that_could_change_the_path_is_refused_before_sending() {
        for bad in ["", ".", "..", "a/b", "a?b", "a#b", "a b", "a%2Fb"] {
            assert!(get_microvm(bad).is_err(), "{bad:?}");
        }
        assert!(get_microvm(&"m".repeat(MAX_IDENTIFIER_LEN + 1)).is_err());
    }

    // ----- MicroVM requests --------------------------------------------------

    #[test]
    fn run_microvm_posts_the_sdk_member_names() {
        let mut request = run_request();
        request.idle_policy = Some(IdlePolicy {
            max_idle_duration_seconds: 900,
            suspended_duration_seconds: 600,
            auto_resume_enabled: true,
        });
        request.execution_role_arn = Some("arn:aws:iam::111122223333:role/guest".to_string());
        request.kms_key_identifier =
            Some("arn:aws:kms:ca-central-1:111122223333:key/k".to_string());
        request.egress_network_connectors =
            vec!["arn:aws:lambda:ca-central-1:111122223333:network-connector:nc-1".to_string()];
        let rest = run_microvm(&request).unwrap();
        assert_eq!(rest.operation, "RunMicrovm");
        assert_eq!(rest.method, "POST");
        assert_eq!(rest.path, "/2025-09-09/microvms");
        assert!(rest.query.is_empty());
        assert_eq!(
            body(&rest),
            json!({
                "imageIdentifier": IMAGE_ARN,
                "imageVersion": "1.0",
                "clientToken": "uid-hash-0123",
                "runHookPayload": "{\"hello\":1}",
                "maximumDurationInSeconds": 600,
                "idlePolicy": {
                    "maxIdleDurationSeconds": 900,
                    "suspendedDurationSeconds": 600,
                    "autoResumeEnabled": true
                },
                "executionRoleArn": "arn:aws:iam::111122223333:role/guest",
                "kmsKeyIdentifier": "arn:aws:kms:ca-central-1:111122223333:key/k",
                "egressNetworkConnectors": [
                    "arn:aws:lambda:ca-central-1:111122223333:network-connector:nc-1"
                ]
            })
        );
    }

    #[test]
    fn run_microvm_omits_what_is_not_set() {
        let mut request = run_request();
        request.image_version = None;
        request.run_hook_payload = None;
        let sent = body(&run_microvm(&request).unwrap());
        let mut keys: Vec<&String> = sent.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            ["clientToken", "imageIdentifier", "maximumDurationInSeconds"]
        );
    }

    #[test]
    fn a_payload_of_4096_characters_is_sent_and_one_more_is_refused() {
        let mut request = run_request();
        request.run_hook_payload = Some("é".repeat(MAX_RUN_HOOK_PAYLOAD_CHARS));
        assert!(run_microvm(&request).is_ok(), "characters, not bytes");
        request.run_hook_payload = Some("x".repeat(MAX_RUN_HOOK_PAYLOAD_CHARS + 1));
        assert!(matches!(run_microvm(&request), Err(Error::Invalid(_))));
    }

    #[test]
    fn the_maximum_duration_is_one_to_eight_hours() {
        let mut request = run_request();
        for ok in [MIN_MAXIMUM_DURATION_SECONDS, MAX_MAXIMUM_DURATION_SECONDS] {
            request.maximum_duration_seconds = ok;
            assert!(run_microvm(&request).is_ok(), "{ok}");
        }
        for bad in [0, MAX_MAXIMUM_DURATION_SECONDS + 1] {
            request.maximum_duration_seconds = bad;
            assert!(
                matches!(run_microvm(&request), Err(Error::Invalid(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_run_without_a_good_token_image_or_idle_timeout_is_refused() {
        let mut no_token = run_request();
        no_token.client_token = String::new();
        assert!(run_microvm(&no_token).is_err());
        let mut long_token = run_request();
        long_token.client_token = "t".repeat(MAX_CLIENT_TOKEN_LEN + 1);
        assert!(run_microvm(&long_token).is_err());
        let mut by_name = run_request();
        by_name.image_arn = "sandbox-512".to_string();
        assert!(run_microvm(&by_name).is_err());
        let mut idle = run_request();
        idle.idle_policy = Some(IdlePolicy {
            max_idle_duration_seconds: MIN_MAX_IDLE_DURATION_SECONDS - 1,
            ..IdlePolicy::default()
        });
        assert!(run_microvm(&idle).is_err());
        let mut connectors = run_request();
        connectors.ingress_network_connectors = vec!["c".to_string(); MAX_NETWORK_CONNECTORS + 1];
        assert!(run_microvm(&connectors).is_err());
        let mut empty_role = run_request();
        empty_role.execution_role_arn = Some(" ".to_string());
        assert!(run_microvm(&empty_role).is_err());
    }

    #[test]
    fn the_payload_never_appears_in_debug_output() {
        let mut request = run_request();
        request.run_hook_payload = Some("secret-nonce-value".to_string());
        let shown = format!("{request:?}");
        assert!(!shown.contains("secret-nonce-value"), "{shown}");
    }

    #[test]
    fn get_suspend_resume_and_terminate_have_no_body() {
        let cases = [
            (get_microvm(MICROVM_ID).unwrap(), "GET", String::new()),
            (
                suspend_microvm(MICROVM_ID).unwrap(),
                "POST",
                "/suspend".to_string(),
            ),
            (
                resume_microvm(MICROVM_ID).unwrap(),
                "POST",
                "/resume".to_string(),
            ),
            (
                terminate_microvm(MICROVM_ID).unwrap(),
                "DELETE",
                String::new(),
            ),
        ];
        for (rest, method, suffix) in cases {
            assert_eq!(rest.method, method, "{}", rest.operation);
            assert_eq!(
                rest.path,
                format!("/2025-09-09/microvms/{MICROVM_ID}{suffix}")
            );
            assert!(rest.body.is_none(), "{}", rest.operation);
            assert!(rest.query.is_empty());
        }
    }

    #[test]
    fn list_microvms_filters_by_image_and_version_and_pages() {
        let mut filter = MicrovmFilter::image(IMAGE_ARN);
        filter.image_version = Some("1.0".to_string());
        let rest = list_microvms(&filter, Some("tok")).unwrap();
        assert_eq!(rest.method, "GET");
        assert_eq!(rest.path, "/2025-09-09/microvms");
        assert_eq!(
            rest.query,
            vec![
                ("maxResults".to_string(), "50".to_string()),
                ("nextToken".to_string(), "tok".to_string()),
                ("imageIdentifier".to_string(), IMAGE_ARN.to_string()),
                ("imageVersion".to_string(), "1.0".to_string()),
            ]
        );
        let all = list_microvms(&MicrovmFilter::default(), None).unwrap();
        assert_eq!(
            all.query,
            vec![("maxResults".to_string(), "50".to_string())]
        );
        let version_only = MicrovmFilter {
            image_arn: None,
            image_version: Some("1.0".to_string()),
        };
        assert!(list_microvms(&version_only, None).is_err());
    }

    // ----- image requests ------------------------------------------------------

    #[test]
    fn create_microvm_image_posts_lists_for_cpu_and_resources() {
        let mut tags = BTreeMap::new();
        tags.insert("banlieue-provider".to_string(), "ns.lmvm".to_string());
        let rest = create_microvm_image(&CreateMicrovmImageRequest {
            name: "sandbox-512".to_string(),
            tags,
            config: image_config(),
        })
        .unwrap();
        assert_eq!(rest.method, "POST");
        assert_eq!(rest.path, "/2025-09-09/microvm-images");
        assert_eq!(
            body(&rest),
            json!({
                "name": "sandbox-512",
                "baseImageArn": BASE_ARN,
                "baseImageVersion": "4.2",
                "buildRoleArn": "arn:aws:iam::111122223333:role/banlieue-build",
                "codeArtifact": {"uri": "s3://banlieue-staging-example/contexts/sha256-ab.zip"},
                "cpuConfigurations": [{"architecture": "ARM_64"}],
                "resources": [{"minimumMemoryInMiB": 512}],
                "hooks": {
                    "port": 9000,
                    "microvmHooks": {"run": "ENABLED", "runTimeoutInSeconds": 30},
                    "microvmImageHooks": {"ready": "ENABLED", "readyTimeoutInSeconds": 120}
                },
                "tags": {"banlieue-provider": "ns.lmvm"}
            })
        );
    }

    #[test]
    fn update_microvm_image_puts_to_the_arn_without_name_or_tags() {
        let rest = update_microvm_image(&UpdateMicrovmImageRequest {
            image_arn: IMAGE_ARN.to_string(),
            config: image_config(),
        })
        .unwrap();
        assert_eq!(rest.method, "PUT");
        assert_eq!(rest.path, format!("/2025-09-09/microvm-images/{IMAGE_ARN}"));
        let sent = body(&rest);
        assert!(sent.get("name").is_none());
        assert!(sent.get("tags").is_none());
        assert_eq!(
            sent["codeArtifact"]["uri"],
            json!("s3://banlieue-staging-example/contexts/sha256-ab.zip")
        );
    }

    #[test]
    fn an_image_the_service_would_refuse_is_refused_before_sending() {
        let create = |name: &str, config: MicrovmImageConfig| {
            create_microvm_image(&CreateMicrovmImageRequest {
                name: name.to_string(),
                tags: BTreeMap::new(),
                config,
            })
        };
        assert!(create("has space", image_config()).is_err());
        assert!(create(&"n".repeat(MAX_IMAGE_NAME_LEN + 1), image_config()).is_err());
        let mut https = image_config();
        https.code_artifact_uri = "https://example.com/c.zip".to_string();
        assert!(create("ok", https).is_err());
        let mut hook = image_config();
        hook.hooks = Some(Hooks {
            port: 9000,
            microvm: Some(MicrovmHooks {
                run_timeout_seconds: Some(MAX_RUNTIME_HOOK_TIMEOUT_SECONDS + 1),
                ..MicrovmHooks::default()
            }),
            image: None,
        });
        assert!(create("ok", hook).is_err());
        let mut port = image_config();
        port.hooks = Some(Hooks {
            port: 0,
            microvm: None,
            image: None,
        });
        assert!(create("ok", port).is_err());
        let mut base = image_config();
        base.base_image_arn = "al2023-1".to_string();
        assert!(create("ok", base).is_err());
        let mut env = image_config();
        for i in 0..=MAX_ENVIRONMENT_VARIABLES {
            env.environment_variables
                .insert(format!("K{i}"), "v".to_string());
        }
        assert!(create("ok", env).is_err());
        let mut tags = BTreeMap::new();
        tags.insert("aws:reserved".to_string(), "x".to_string());
        assert!(
            create_microvm_image(&CreateMicrovmImageRequest {
                name: "ok".to_string(),
                tags,
                config: image_config(),
            })
            .is_err()
        );
    }

    #[test]
    fn image_reads_versions_and_deletes_use_the_sdk_paths() {
        let cases = [
            (
                get_microvm_image(IMAGE_ARN).unwrap(),
                "GET",
                format!("/2025-09-09/microvm-images/{IMAGE_ARN}"),
            ),
            (
                delete_microvm_image(IMAGE_ARN).unwrap(),
                "DELETE",
                format!("/2025-09-09/microvm-images/{IMAGE_ARN}"),
            ),
            (
                get_microvm_image_version(IMAGE_ARN, "2.0").unwrap(),
                "GET",
                format!("/2025-09-09/microvm-images/{IMAGE_ARN}/versions/2.0"),
            ),
            (
                delete_microvm_image_version(IMAGE_ARN, "2.0").unwrap(),
                "DELETE",
                format!("/2025-09-09/microvm-images/{IMAGE_ARN}/versions/2.0"),
            ),
            (
                list_microvm_image_versions(IMAGE_ARN, None).unwrap(),
                "GET",
                format!("/2025-09-09/microvm-images/{IMAGE_ARN}/versions"),
            ),
            (
                list_managed_microvm_image_versions(BASE_ARN, None).unwrap(),
                "GET",
                format!("/2025-09-09/managed-microvm-images/{BASE_ARN}/versions"),
            ),
            (
                list_microvm_images(Some("sandbox"), None).unwrap(),
                "GET",
                "/2025-09-09/microvm-images".to_string(),
            ),
        ];
        for (rest, method, path) in cases {
            assert_eq!(rest.method, method, "{}", rest.operation);
            assert_eq!(rest.path, path, "{}", rest.operation);
            assert!(rest.body.is_none(), "{}", rest.operation);
        }
        let images = list_microvm_images(Some("sandbox"), None).unwrap();
        assert!(
            images
                .query
                .contains(&("nameFilter".to_string(), "sandbox".to_string()))
        );
        assert!(get_microvm_image_version(IMAGE_ARN, "..").is_err());
        assert!(list_microvm_images(Some(""), None).is_err());
    }

    #[test]
    fn tags_use_lambdas_2017_paths_and_capitalised_member() {
        let mut tags = BTreeMap::new();
        tags.insert("banlieue-owner-uid".to_string(), "u-1".to_string());
        let tag = tag_resource(IMAGE_ARN, &tags).unwrap();
        assert_eq!(tag.method, "POST");
        assert_eq!(tag.path, format!("/2017-03-31/tags/{IMAGE_ARN}"));
        assert_eq!(body(&tag), json!({"Tags": {"banlieue-owner-uid": "u-1"}}));

        let untag = untag_resource(IMAGE_ARN, &["a".to_string(), "b".to_string()]).unwrap();
        assert_eq!(untag.method, "DELETE");
        assert_eq!(
            untag.query,
            vec![
                ("tagKeys".to_string(), "a".to_string()),
                ("tagKeys".to_string(), "b".to_string())
            ]
        );
        assert!(untag.body.is_none());
        let list = list_tags(IMAGE_ARN).unwrap();
        assert_eq!(list.method, "GET");
        assert_eq!(list.path, format!("/2017-03-31/tags/{IMAGE_ARN}"));

        assert!(tag_resource(IMAGE_ARN, &BTreeMap::new()).is_err());
        assert!(untag_resource(IMAGE_ARN, &[]).is_err());
        assert!(
            tag_resource(MICROVM_ID, &tags).is_err(),
            "a MicroVM has no ARN"
        );
    }

    // ----- responses -------------------------------------------------------------

    #[test]
    fn a_microvm_is_read_with_epoch_second_timestamps() {
        let m = parse_microvm(
            r#"{"microvmId":"microvm-0f1e2d3c-4b5a-4968-8778-695a4b3c2d1e","state":"RUNNING",
                "endpoint":"microvm-0f1e.lambda-microvm.ca-central-1.on.aws",
                "imageArn":"arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-512",
                "imageVersion":"1.0","maximumDurationInSeconds":600,
                "startedAt":1764900000.25,"idlePolicy":{"maxIdleDurationSeconds":900,
                "suspendedDurationSeconds":600,"autoResumeEnabled":false},
                "ingressNetworkConnectors":["c"],"somethingNew":true}"#,
        )
        .unwrap();
        assert_eq!(m.microvm_id, MICROVM_ID);
        assert_eq!(m.state, MicrovmState::Running);
        assert_eq!(m.maximum_duration_seconds, 600);
        assert_eq!(
            m.started_at.unwrap(),
            jiff::Timestamp::from_millisecond(1_764_900_000_250).unwrap()
        );
        assert_eq!(
            m.expires_at().unwrap(),
            jiff::Timestamp::from_millisecond(1_764_900_600_250).unwrap()
        );
        assert!(m.terminated_at.is_none());
        assert!(!m.reached_maximum_duration());
        assert_eq!(m.idle_policy.unwrap().max_idle_duration_seconds, 900);
        assert_eq!(m.ingress_network_connectors, ["c"]);
    }

    #[test]
    fn a_microvm_ended_at_its_maximum_duration_reads_as_expired() {
        let expired = parse_microvm(
            r#"{"microvmId":"microvm-1","state":"TERMINATED","maximumDurationInSeconds":60,
                "startedAt":1000,"terminatedAt":1060}"#,
        )
        .unwrap();
        assert!(expired.reached_maximum_duration());
        let deleted = parse_microvm(
            r#"{"microvmId":"microvm-1","state":"TERMINATED","maximumDurationInSeconds":60,
                "startedAt":1000,"terminatedAt":1030}"#,
        )
        .unwrap();
        assert!(!deleted.reached_maximum_duration());
    }

    #[test]
    fn an_unknown_state_is_kept_not_refused_and_a_missing_id_is() {
        let m = parse_microvm(r#"{"microvmId":"microvm-1","state":"HIBERNATING"}"#).unwrap();
        assert_eq!(m.state, MicrovmState::Other("HIBERNATING".to_string()));
        assert!(matches!(
            parse_microvm(r#"{"state":"RUNNING"}"#),
            Err(Error::Decode(_))
        ));
        assert!(matches!(parse_microvm("not json"), Err(Error::Decode(_))));
    }

    #[test]
    fn pages_read_items_and_a_null_next_token_ends_the_list() {
        let p = parse_microvm_page(
            r#"{"items":[{"microvmId":"microvm-1","state":"TERMINATED","imageArn":"a",
                "imageVersion":"1.0","startedAt":1}],"nextToken":null}"#,
        )
        .unwrap();
        assert_eq!(p.items.len(), 1);
        assert_eq!(p.items[0].state, MicrovmState::Terminated);
        assert!(p.next_token.is_none());
        let more = parse_microvm_page(r#"{"items":[],"nextToken":"n2"}"#).unwrap();
        assert_eq!(more.next_token.as_deref(), Some("n2"));
    }

    #[test]
    fn an_image_and_its_versions_are_read() {
        let image = parse_microvm_image(
            r#"{"name":"sandbox-512","imageArn":"arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-512",
                "state":"CREATING","imageVersion":"1.0","createdAt":1764900000,
                "tags":{"banlieue-provider":"ns.lmvm"}}"#,
        )
        .unwrap();
        assert_eq!(image.state, MicrovmImageState::Creating);
        assert_eq!(image.image_version.as_deref(), Some("1.0"));
        assert_eq!(image.tags["banlieue-provider"], "ns.lmvm");

        let version = parse_microvm_image_version(
            r#"{"imageArn":"arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-512",
                "imageVersion":"1.0","state":"SUCCESSFUL","status":"ACTIVE",
                "baseImageArn":"arn:aws:lambda:ca-central-1:aws:microvm-image:al2023-1",
                "baseImageVersion":"4.2","buildRoleArn":"r","createdAt":1,
                "resources":[{"minimumMemoryInMiB":512}],
                "cpuConfigurations":[{"architecture":"ARM_64"}]}"#,
        )
        .unwrap();
        assert!(version.is_runnable());
        assert_eq!(version.minimum_memory_mib, Some(512));
        assert_eq!(version.architectures, [Architecture::Arm64]);

        let failed = parse_microvm_image_version_page(
            r#"{"items":[{"imageArn":"a","imageVersion":"2.0","state":"FAILED","status":"ACTIVE",
                "stateReason":"CONTAINER_BUILD_FAILED"}]}"#,
        )
        .unwrap();
        assert!(!failed.items[0].is_runnable());
        assert_eq!(
            failed.items[0].state_reason.as_deref(),
            Some("CONTAINER_BUILD_FAILED")
        );
    }

    #[test]
    fn a_pinned_major_covers_its_resolved_minor() {
        // The service lists and takes base versions by major ("4") and
        // records the resolved one ("4.2") on a built version.
        assert!(base_version_covers("4", "4.2"));
        assert!(base_version_covers("4.2", "4.2"));
        assert!(base_version_covers("4", "4"));
        assert!(!base_version_covers("4", "41.0"));
        assert!(!base_version_covers("4.2", "4.3"));
        assert!(!base_version_covers("4.2", "4"));
        assert!(!base_version_covers("", "4.2"));
    }

    #[test]
    fn null_collections_and_strings_read_as_empty() {
        // GetMicrovmImageVersion answers "tags":null (and other nulls) on a
        // version that is still building; the CLI hides them.
        let version = parse_microvm_image_version(
            r#"{"additionalOsCapabilities":null,
                "imageArn":"arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-512",
                "imageVersion":"2.0","state":"IN_PROGRESS","status":"INACTIVE",
                "baseImageArn":null,"baseImageVersion":"4.2","buildRoleArn":null,
                "resources":null,"cpuConfigurations":null,"stateReason":null,
                "tags":null,"updatedAt":1.79664384762E9}"#,
        )
        .unwrap();
        assert!(version.tags.is_empty());
        assert!(version.architectures.is_empty());
        assert_eq!(version.minimum_memory_mib, None);
        assert!(version.base_image_arn.is_empty());

        let image = parse_microvm_image(
            r#"{"name":"sandbox-512","imageArn":"arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-512",
                "state":"UPDATING","tags":null}"#,
        )
        .unwrap();
        assert!(image.tags.is_empty());

        let page = parse_managed_image_version_page(
            r#"{"items":[{"imageArn":"arn:aws:lambda:ca-central-1:aws:microvm-image:al2023-1",
                "imageVersion":"4","status":"AVAILABLE","supportedCpuConfigurations":null}]}"#,
        )
        .unwrap();
        assert!(page.items[0].architectures.is_empty());
        assert!(parse_tags(r#"{"Tags":null}"#).unwrap().is_empty());
    }

    #[test]
    fn a_microvm_with_null_connectors_and_strings_reads_as_empty() {
        // Measured 2026-12-09 on a pool member just launched: GetMicrovm
        // answered "egressNetworkConnectors":null (column 31), and the
        // provider retried every 30 s for ten minutes on the decode error.
        let vm = parse_microvm(
            r#"{"egressNetworkConnectors":null,"ingressNetworkConnectors":null,
                "microvmId":"microvm-2ec68ba7-bfc5-34e0-98b9-50164a63039d","state":"PENDING",
                "endpoint":null,"imageArn":null,"imageVersion":null,
                "maximumDurationInSeconds":null,"startedAt":null,"stateReason":null}"#,
        )
        .unwrap();
        assert!(vm.egress_network_connectors.is_empty());
        assert!(vm.ingress_network_connectors.is_empty());
        assert!(vm.endpoint.is_empty());
        assert!(vm.image_arn.is_empty());
        assert!(vm.image_version.is_empty());
        assert_eq!(vm.maximum_duration_seconds, 0);
        assert_eq!(vm.expires_at(), None);

        let page = parse_microvm_page(
            r#"{"items":[{"microvmId":"microvm-2ec68ba7-bfc5-34e0-98b9-50164a63039d",
                "state":"PENDING","imageArn":null,"imageVersion":null,"startedAt":null}],
                "nextToken":null}"#,
        )
        .unwrap();
        assert!(page.items[0].image_arn.is_empty());
        assert!(page.items[0].image_version.is_empty());
    }

    #[test]
    fn managed_base_versions_and_tags_are_read() {
        let page = parse_managed_image_version_page(
            r#"{"items":[{"imageArn":"arn:aws:lambda:ca-central-1:aws:microvm-image:al2023-1",
                "imageVersion":"4.2","status":"DEPRECATED","createdAt":1,
                "supportedCpuConfigurations":[{"architecture":"ARM_64"},{"architecture":"X86_64"}]}]}"#,
        )
        .unwrap();
        assert_eq!(
            page.items[0].status,
            Some(ManagedImageVersionStatus::Deprecated)
        );
        assert_eq!(
            page.items[0].architectures,
            [Architecture::Arm64, Architecture::X86_64]
        );
        let tags = parse_tags(r#"{"Tags":{"a":"1"}}"#).unwrap();
        assert_eq!(tags["a"], "1");
        assert!(parse_tags("{}").unwrap().is_empty());
    }

    // ----- errors -------------------------------------------------------------------

    #[test]
    fn the_error_type_header_wins_and_is_sanitised() {
        let e = parse_rest_json_error(
            404,
            ErrorHeaders {
                error_type: Some("ResourceNotFoundException:http://internal.amazon.com/coral/"),
                request_id: Some("req-9"),
                retry_after: None,
            },
            r#"{"message":"MicroVM not found","resourceId":"microvm-1"}"#,
        );
        assert!(e.is_not_found());
        let fault = e.fault().unwrap();
        assert_eq!(fault.code, "ResourceNotFoundException");
        assert_eq!(fault.message, "MicroVM not found");
        assert_eq!(fault.request_id, "req-9");
    }

    #[test]
    fn without_the_header_the_body_type_is_read() {
        let e = parse_rest_json_error(
            409,
            ErrorHeaders::default(),
            r#"{"__type":"aws.protocol#ConflictException","Message":"not RUNNING"}"#,
        );
        assert!(e.is_conflict());
        assert_eq!(e.fault().unwrap().message, "not RUNNING");
    }

    #[test]
    fn throttling_carries_the_retry_after_header_or_body() {
        let e = parse_rest_json_error(
            429,
            ErrorHeaders {
                error_type: Some("ThrottlingException"),
                request_id: None,
                retry_after: Some("2"),
            },
            r#"{"message":"Rate exceeded","quotaCode":"q","serviceCode":"lambda"}"#,
        );
        assert!(e.is_throttled());
        assert_eq!(e.retry_after(), Some(Duration::from_secs(2)));
        let from_body = parse_rest_json_error(
            429,
            ErrorHeaders::default(),
            r#"{"__type":"ThrottlingException","retryAfterSeconds":4}"#,
        );
        assert_eq!(from_body.retry_after(), Some(Duration::from_secs(4)));
    }

    #[test]
    fn quota_capacity_and_validation_are_typed_and_a_non_json_body_still_classifies() {
        let quota = parse_rest_json_error(
            402,
            ErrorHeaders {
                error_type: Some("ServiceQuotaExceededException"),
                ..ErrorHeaders::default()
            },
            "{}",
        );
        assert!(matches!(quota, Error::QuotaExceeded(_)));
        let capacity = parse_rest_json_error(
            500,
            ErrorHeaders {
                error_type: Some("InsufficientCapacityException"),
                ..ErrorHeaders::default()
            },
            "{}",
        );
        assert!(matches!(capacity, Error::InsufficientCapacity(_)));
        let validation = parse_rest_json_error(
            400,
            ErrorHeaders {
                error_type: Some("ValidationException"),
                ..ErrorHeaders::default()
            },
            r#"{"message":"Invalid ARN format"}"#,
        );
        assert!(matches!(validation, Error::InvalidRequest(_)));
        let html = parse_rest_json_error(502, ErrorHeaders::default(), "<html>bad gateway</html>");
        assert!(matches!(html, Error::Server(_)));
    }

    #[test]
    fn wire_enums_round_trip_and_keep_unknown_values() {
        assert_eq!(
            MicrovmState::from_wire("SUSPENDED"),
            MicrovmState::Suspended
        );
        assert_eq!(MicrovmState::Suspended.as_str(), "SUSPENDED");
        assert_eq!(Architecture::X86_64.to_string(), "X86_64");
        assert_eq!(
            MicrovmImageVersionState::from_wire("SOMETHING"),
            MicrovmImageVersionState::Other("SOMETHING".to_string())
        );
        assert!(MicrovmState::Terminating.is_ending());
        assert!(!MicrovmState::Suspended.is_ending());
    }
}
