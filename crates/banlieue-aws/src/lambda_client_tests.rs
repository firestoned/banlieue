// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `lambda_client.rs`, against a one-shot local server
//! answering in the shapes `aws-sdk-lambdamicrovms` 1.23.0 reads: each call's
//! method, path, query, headers, signature and body as sent, and each
//! answer as read.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use jiff::civil::DateTime;
    use jiff::tz::TimeZone;
    use serde_json::{Value, json};

    use super::super::*;
    use crate::auth::StaticSource;
    use crate::lambda_microvms::{
        CreateMicrovmImageRequest, MicrovmFilter, MicrovmImageConfig, MicrovmImageState,
        MicrovmImageVersionState, MicrovmState, RunMicrovmRequest,
    };
    use crate::retry::{MAX_RETRY_AFTER, RetryPolicy, SUSTAINED_THROTTLE_COUNT};
    use crate::sigv4::{
        AUTHORIZATION, Credentials, Payload, SigningOptions, SigningRequest, X_AMZ_DATE,
        X_AMZ_SECURITY_TOKEN, sign,
    };
    use crate::test_server::{Recorded, install_provider, ok, respond, serve};

    const REGION: &str = "ca-central-1";
    const ACCESS_KEY: &str = "AKIDEXAMPLE";
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
    const SESSION_TOKEN: &str = "session-token-EXAMPLE";
    const IMAGE_ARN: &str = "arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-512";
    const IMAGE_ARN_ON_THE_WIRE: &str =
        "arn%3Aaws%3Alambda%3Aca-central-1%3A111122223333%3Amicrovm-image%3Asandbox-512";
    const BASE_ARN: &str = "arn:aws:lambda:ca-central-1:aws:microvm-image:al2023-1";
    const MICROVM_ID: &str = "microvm-0f1e2d3c-4b5a-4968-8778-695a4b3c2d1e";
    const AMZ_DATE_FORMAT: &str = "%Y%m%dT%H%M%SZ";

    const MICROVM_PENDING: &str = r#"{"microvmId":"microvm-0f1e2d3c-4b5a-4968-8778-695a4b3c2d1e",
        "state":"PENDING","endpoint":"microvm-0f1e2d3c-4b5a-4968-8778-695a4b3c2d1e.lambda-microvm.ca-central-1.on.aws",
        "imageArn":"arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-512",
        "imageVersion":"1.0","maximumDurationInSeconds":600,"startedAt":1764900000}"#;

    fn credentials() -> Credentials {
        Credentials::new(ACCESS_KEY, SECRET, Some(SESSION_TOKEN.to_string()))
    }

    fn client(endpoint: &str) -> LambdaMicrovmsClient {
        install_provider();
        LambdaMicrovmsClient::new(REGION, Arc::new(StaticSource::new(credentials())))
            .expect("client")
            .with_endpoint(endpoint)
            .expect("endpoint")
            .with_service_quotas_endpoint(endpoint)
            .expect("quotas endpoint")
    }

    fn rest_error(status: u16, error_type: &str, extra: &[(&str, &str)]) -> String {
        let mut headers = vec![
            ("x-amzn-errortype", error_type),
            ("x-amzn-requestid", "req-lmvm-1"),
        ];
        headers.extend_from_slice(extra);
        respond(status, &headers, r#"{"message":"from the fixture"}"#)
    }

    fn run_request() -> RunMicrovmRequest {
        RunMicrovmRequest {
            image_arn: IMAGE_ARN.to_string(),
            image_version: Some("1.0".to_string()),
            client_token: "uid-hash-0123".to_string(),
            run_hook_payload: Some("p".to_string()),
            maximum_duration_seconds: 600,
            ..RunMicrovmRequest::default()
        }
    }

    fn host_of(endpoint: &str) -> String {
        endpoint
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_string()
    }

    /// Re-signs what the server saw with the unencoded `path` and `query`
    /// the client was asked for, and returns the `Authorization` it should
    /// have carried.
    fn expected_authorization(
        seen: &Recorded,
        endpoint: &str,
        method: &str,
        path: &str,
        query: &[(String, String)],
    ) -> String {
        let date = seen.header(X_AMZ_DATE).expect("x-amz-date");
        let timestamp = DateTime::strptime(AMZ_DATE_FORMAT, &date)
            .unwrap()
            .to_zoned(TimeZone::UTC)
            .unwrap()
            .timestamp();
        let headers: Vec<(String, String)> = seen
            .header("content-type")
            .filter(|_| !seen.body.is_empty())
            .map(|v| vec![("content-type".to_string(), v)])
            .unwrap_or_default();
        let host = host_of(endpoint);
        sign(
            &SigningRequest {
                method,
                host: &host,
                path,
                query,
                headers: &headers,
                payload: Payload::Bytes(&seen.body),
                region: REGION,
                service: "lambda",
                timestamp,
            },
            &credentials(),
            &SigningOptions::standard(),
        )
        .unwrap()
        .headers
        .into_iter()
        .find(|(k, _)| k == AUTHORIZATION)
        .unwrap()
        .1
    }

    fn json_body(seen: &Recorded) -> Value {
        serde_json::from_slice(&seen.body).expect("JSON body")
    }

    // ----- the request -----------------------------------------------------

    #[tokio::test]
    async fn run_microvm_is_a_signed_json_post_under_the_lambda_signing_name() {
        let (endpoint, server) = serve(vec![ok(MICROVM_PENDING)]).await;
        let microvm = client(&endpoint)
            .run_microvm(&run_request())
            .await
            .expect("run");
        assert_eq!(microvm.microvm_id, MICROVM_ID);
        assert_eq!(microvm.state, MicrovmState::Pending);

        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 1);
        let req = &seen[0];
        assert_eq!(req.target(), "POST /2025-09-09/microvms");
        assert_eq!(
            req.header("content-type").as_deref(),
            Some("application/json")
        );
        assert_eq!(
            req.header(X_AMZ_SECURITY_TOKEN).as_deref(),
            Some(SESSION_TOKEN)
        );
        let auth = req.header("authorization").expect("authorization");
        assert!(
            auth.contains(&format!("/{REGION}/lambda/aws4_request")),
            "{auth}"
        );
        assert_eq!(
            auth,
            expected_authorization(req, &endpoint, "POST", "/2025-09-09/microvms", &[])
        );
        assert_eq!(
            json_body(req),
            json!({
                "imageIdentifier": IMAGE_ARN,
                "imageVersion": "1.0",
                "clientToken": "uid-hash-0123",
                "runHookPayload": "p",
                "maximumDurationInSeconds": 600
            })
        );
        assert!(!req.body_str().contains(SECRET));
    }

    #[tokio::test]
    async fn get_microvm_is_an_unbodied_get_and_not_found_is_none() {
        let (endpoint, server) = serve(vec![
            ok(MICROVM_PENDING),
            rest_error(404, "ResourceNotFoundException", &[]),
        ])
        .await;
        let c = client(&endpoint);
        assert!(c.get_microvm(MICROVM_ID).await.unwrap().is_some());
        assert!(c.get_microvm(MICROVM_ID).await.unwrap().is_none());
        let seen = server.await.unwrap();
        let path = format!("/2025-09-09/microvms/{MICROVM_ID}");
        assert_eq!(seen[0].target(), format!("GET {path}"));
        assert!(seen[0].body.is_empty());
        assert!(seen[0].header("content-type").is_none());
        assert_eq!(
            seen[0].header("authorization").unwrap(),
            expected_authorization(&seen[0], &endpoint, "GET", &path, &[])
        );
    }

    #[tokio::test]
    async fn an_image_arn_in_the_path_is_percent_encoded_and_signed_twice_encoded() {
        let (endpoint, server) = serve(vec![ok(r#"{"Tags":{"banlieue-provider":"ns.p"}}"#)]).await;
        let tags = client(&endpoint).list_tags(IMAGE_ARN).await.unwrap();
        assert_eq!(tags["banlieue-provider"], "ns.p");
        let seen = server.await.unwrap();
        assert_eq!(
            seen[0].target(),
            format!("GET /2017-03-31/tags/{IMAGE_ARN_ON_THE_WIRE}")
        );
        assert_eq!(
            seen[0].header("authorization").unwrap(),
            expected_authorization(
                &seen[0],
                &endpoint,
                "GET",
                &format!("/2017-03-31/tags/{IMAGE_ARN}"),
                &[]
            )
        );
    }

    #[tokio::test]
    async fn list_microvms_follows_next_token_with_the_filter_on_every_page() {
        let page1 = r#"{"items":[{"microvmId":"microvm-1","state":"RUNNING","imageArn":"a",
            "imageVersion":"1.0","startedAt":1}],"nextToken":"page-2"}"#;
        let page2 = r#"{"items":[{"microvmId":"microvm-2","state":"TERMINATED","imageArn":"a",
            "imageVersion":"1.0","startedAt":2}],"nextToken":null}"#;
        let (endpoint, server) = serve(vec![ok(page1), ok(page2)]).await;
        let items = client(&endpoint)
            .list_microvms(&MicrovmFilter::image(IMAGE_ARN))
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[1].state, MicrovmState::Terminated);
        let seen = server.await.unwrap();
        assert_eq!(
            seen[0].target(),
            format!(
                "GET /2025-09-09/microvms?imageIdentifier={IMAGE_ARN_ON_THE_WIRE}&maxResults=50"
            )
        );
        assert_eq!(
            seen[1].target(),
            format!(
                "GET /2025-09-09/microvms?imageIdentifier={IMAGE_ARN_ON_THE_WIRE}&maxResults=50&nextToken=page-2"
            )
        );
        let query = vec![
            ("maxResults".to_string(), "50".to_string()),
            ("nextToken".to_string(), "page-2".to_string()),
            ("imageIdentifier".to_string(), IMAGE_ARN.to_string()),
        ];
        assert_eq!(
            seen[1].header("authorization").unwrap(),
            expected_authorization(&seen[1], &endpoint, "GET", "/2025-09-09/microvms", &query)
        );
    }

    #[tokio::test]
    async fn suspend_and_resume_post_without_a_body_and_a_conflict_is_typed() {
        let (endpoint, server) = serve(vec![
            ok("{}"),
            ok(""),
            rest_error(409, "ConflictException", &[]),
        ])
        .await;
        let c = client(&endpoint);
        c.suspend_microvm(MICROVM_ID).await.expect("suspend");
        c.resume_microvm(MICROVM_ID).await.expect("resume");
        let err = c.suspend_microvm(MICROVM_ID).await.unwrap_err();
        assert!(err.is_conflict(), "{err}");
        assert_eq!(err.fault().unwrap().request_id, "req-lmvm-1");
        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 3, "a conflict is not retried");
        assert_eq!(
            seen[0].target(),
            format!("POST /2025-09-09/microvms/{MICROVM_ID}/suspend")
        );
        assert_eq!(
            seen[1].target(),
            format!("POST /2025-09-09/microvms/{MICROVM_ID}/resume")
        );
        assert!(seen[0].body.is_empty());
        assert!(seen[0].header("content-type").is_none());
    }

    #[tokio::test]
    async fn terminate_is_a_delete_and_a_gone_microvm_is_success() {
        let (endpoint, server) = serve(vec![
            ok(""),
            rest_error(404, "ResourceNotFoundException", &[]),
        ])
        .await;
        let c = client(&endpoint);
        c.terminate_microvm(MICROVM_ID).await.expect("terminate");
        c.terminate_microvm(MICROVM_ID).await.expect("gone is done");
        let seen = server.await.unwrap();
        assert_eq!(
            seen[0].target(),
            format!("DELETE /2025-09-09/microvms/{MICROVM_ID}")
        );
    }

    #[tokio::test]
    async fn a_refused_run_is_the_services_typed_error() {
        let (endpoint, _server) = serve(vec![
            rest_error(402, "ServiceQuotaExceededException", &[]),
            rest_error(500, "InsufficientCapacityException", &[]),
            rest_error(400, "ValidationException", &[]),
        ])
        .await;
        let c = client(&endpoint);
        assert!(matches!(
            c.run_microvm(&run_request()).await,
            Err(Error::QuotaExceeded(_))
        ));
        assert!(matches!(
            c.run_microvm(&run_request()).await,
            Err(Error::InsufficientCapacity(_))
        ));
        assert!(matches!(
            c.run_microvm(&run_request()).await,
            Err(Error::InvalidRequest(_))
        ));
    }

    #[tokio::test]
    async fn a_request_the_service_would_refuse_is_never_sent() {
        install_provider();
        // No server: anything sent would fail to connect, not be Invalid.
        let c = LambdaMicrovmsClient::new(REGION, Arc::new(StaticSource::new(credentials())))
            .unwrap()
            .with_endpoint("http://127.0.0.1:9/")
            .unwrap();
        let mut long = run_request();
        long.run_hook_payload =
            Some("x".repeat(crate::lambda_microvms::MAX_RUN_HOOK_PAYLOAD_CHARS + 1));
        assert!(matches!(c.run_microvm(&long).await, Err(Error::Invalid(_))));
        assert!(matches!(c.get_microvm("a/b").await, Err(Error::Invalid(_))));
        assert!(matches!(
            c.get_microvm_image("sandbox-512").await,
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            c.service_quota("lambda", "L-12").await,
            Err(Error::Invalid(_))
        ));
    }

    // ----- images ------------------------------------------------------------

    #[tokio::test]
    async fn create_image_posts_json_and_reads_the_201() {
        let created = r#"{"name":"sandbox-512","imageArn":"arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-512",
            "state":"CREATING","imageVersion":"1.0","baseImageArn":"x","buildRoleArn":"r","createdAt":1}"#;
        let (endpoint, server) = serve(vec![respond(201, &[], created)]).await;
        let mut tags = BTreeMap::new();
        tags.insert("banlieue-provider".to_string(), "ns.p".to_string());
        let image = client(&endpoint)
            .create_microvm_image(&CreateMicrovmImageRequest {
                name: "sandbox-512".to_string(),
                tags,
                config: MicrovmImageConfig {
                    base_image_arn: BASE_ARN.to_string(),
                    build_role_arn: "arn:aws:iam::111122223333:role/build".to_string(),
                    code_artifact_uri: "s3://banlieue-staging-example/c.zip".to_string(),
                    minimum_memory_mib: Some(512),
                    ..MicrovmImageConfig::default()
                },
            })
            .await
            .unwrap();
        assert_eq!(image.state, MicrovmImageState::Creating);
        assert_eq!(image.image_version.as_deref(), Some("1.0"));
        let seen = server.await.unwrap();
        assert_eq!(seen[0].target(), "POST /2025-09-09/microvm-images");
        assert_eq!(
            seen[0].header("content-type").as_deref(),
            Some("application/json")
        );
        let sent = json_body(&seen[0]);
        assert_eq!(sent["name"], json!("sandbox-512"));
        assert_eq!(sent["resources"], json!([{"minimumMemoryInMiB": 512}]));
        assert_eq!(sent["tags"], json!({"banlieue-provider": "ns.p"}));
    }

    #[tokio::test]
    async fn image_versions_are_read_and_a_gone_one_is_none_or_deleted() {
        let version = r#"{"imageArn":"arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-512",
            "imageVersion":"1.0","state":"SUCCESSFUL","status":"ACTIVE","baseImageArn":"b",
            "buildRoleArn":"r","createdAt":1}"#;
        let (endpoint, server) = serve(vec![
            ok(version),
            rest_error(404, "ResourceNotFoundException", &[]),
            ok(r#"{"imageIdentifier":"x","imageVersion":"1.0","state":"DELETING"}"#),
            rest_error(404, "ResourceNotFoundException", &[]),
            rest_error(404, "ResourceNotFoundException", &[]),
        ])
        .await;
        let c = client(&endpoint);
        let read = c
            .get_microvm_image_version(IMAGE_ARN, "1.0")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read.state, MicrovmImageVersionState::Successful);
        assert!(read.is_runnable());
        assert!(
            c.get_microvm_image_version(IMAGE_ARN, "9.0")
                .await
                .unwrap()
                .is_none()
        );
        c.delete_microvm_image_version(IMAGE_ARN, "1.0")
            .await
            .unwrap();
        c.delete_microvm_image_version(IMAGE_ARN, "1.0")
            .await
            .unwrap();
        c.delete_microvm_image(IMAGE_ARN).await.unwrap();
        let seen = server.await.unwrap();
        assert_eq!(
            seen[0].target(),
            format!("GET /2025-09-09/microvm-images/{IMAGE_ARN_ON_THE_WIRE}/versions/1.0")
        );
        assert_eq!(
            seen[2].target(),
            format!("DELETE /2025-09-09/microvm-images/{IMAGE_ARN_ON_THE_WIRE}/versions/1.0")
        );
        assert_eq!(
            seen[4].target(),
            format!("DELETE /2025-09-09/microvm-images/{IMAGE_ARN_ON_THE_WIRE}")
        );
    }

    #[tokio::test]
    async fn tag_posts_capitalised_tags_and_untag_repeats_tag_keys() {
        let (endpoint, server) = serve(vec![respond(204, &[], ""), respond(204, &[], "")]).await;
        let c = client(&endpoint);
        let mut tags = BTreeMap::new();
        tags.insert("k".to_string(), "v".to_string());
        c.tag_resource(IMAGE_ARN, &tags).await.unwrap();
        c.untag_resource(IMAGE_ARN, &["a".to_string(), "b".to_string()])
            .await
            .unwrap();
        let seen = server.await.unwrap();
        assert_eq!(
            seen[0].target(),
            format!("POST /2017-03-31/tags/{IMAGE_ARN_ON_THE_WIRE}")
        );
        assert_eq!(json_body(&seen[0]), json!({"Tags": {"k": "v"}}));
        assert_eq!(
            seen[1].target(),
            format!("DELETE /2017-03-31/tags/{IMAGE_ARN_ON_THE_WIRE}?tagKeys=a&tagKeys=b")
        );
    }

    #[tokio::test]
    async fn managed_base_versions_and_images_are_listed() {
        let managed = r#"{"items":[{"imageArn":"arn:aws:lambda:ca-central-1:aws:microvm-image:al2023-1",
            "imageVersion":"4.2","status":"AVAILABLE","createdAt":1}]}"#;
        let images = r#"{"items":[{"name":"sandbox-512","imageArn":"arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-512",
            "state":"CREATED","createdAt":1}]}"#;
        let (endpoint, server) = serve(vec![ok(managed), ok(images)]).await;
        let c = client(&endpoint);
        assert_eq!(
            c.list_managed_microvm_image_versions(BASE_ARN)
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            c.list_microvm_images(Some("sandbox")).await.unwrap().len(),
            1
        );
        let seen = server.await.unwrap();
        assert!(
            seen[0]
                .target()
                .starts_with("GET /2025-09-09/managed-microvm-images/arn%3Aaws%3Alambda%3Aca-central-1%3Aaws%3Amicrovm-image%3Aal2023-1/versions?"),
            "{}",
            seen[0].target()
        );
        assert_eq!(
            seen[1].target(),
            "GET /2025-09-09/microvm-images?maxResults=50&nameFilter=sandbox"
        );
    }

    // ----- Service Quotas --------------------------------------------------------

    #[tokio::test]
    async fn the_quota_read_is_json_1_1_to_service_quotas() {
        let quota = r#"{"Quota":{"ServiceCode":"lambda","QuotaCode":"L-0123ABCD",
            "QuotaName":"Baseline memory","Value":8.0}}"#;
        let (endpoint, server) = serve(vec![ok(quota)]).await;
        let q = client(&endpoint)
            .service_quota("lambda", "L-0123ABCD")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(q.whole_units(), 8);
        let seen = server.await.unwrap();
        assert_eq!(seen[0].target(), "POST /");
        assert_eq!(
            seen[0].header("x-amz-target").as_deref(),
            Some("ServiceQuotasV20190624.GetServiceQuota")
        );
        assert!(
            seen[0]
                .header("authorization")
                .unwrap()
                .contains("/servicequotas/aws4_request")
        );
    }

    // ----- throttling ------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn a_throttled_answer_waits_the_retry_after_the_service_gave() {
        let (endpoint, server) = serve(vec![
            rest_error(429, "ThrottlingException", &[("Retry-After", "2")]),
            ok(MICROVM_PENDING),
        ])
        .await;
        let c = client(&endpoint).without_timeouts().unwrap();
        let started = tokio::time::Instant::now();
        assert!(c.get_microvm(MICROVM_ID).await.unwrap().is_some());
        assert!(started.elapsed() >= Duration::from_secs(2));
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_after_longer_than_the_client_waits_is_handed_back() {
        let too_long = (MAX_RETRY_AFTER.as_secs() + 1).to_string();
        let (endpoint, server) = serve(vec![rest_error(
            429,
            "ThrottlingException",
            &[("Retry-After", too_long.as_str())],
        )])
        .await;
        let c = client(&endpoint).without_timeouts().unwrap();
        let err = c.get_microvm(MICROVM_ID).await.unwrap_err();
        assert!(err.is_throttled());
        assert_eq!(
            err.retry_after(),
            Some(MAX_RETRY_AFTER + Duration::from_secs(1))
        );
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn many_throttled_answers_are_reported_as_sustained() {
        let policy = RetryPolicy {
            max_attempts: u32::try_from(SUSTAINED_THROTTLE_COUNT).unwrap(),
            ..RetryPolicy::default()
        };
        let (endpoint, _server) = serve(vec![
            rest_error(429, "ThrottlingException", &[]);
            SUSTAINED_THROTTLE_COUNT
        ])
        .await;
        let c = client(&endpoint)
            .with_retry_policy(policy)
            .without_timeouts()
            .unwrap();
        assert!(!c.throttling_sustained());
        assert!(c.get_microvm(MICROVM_ID).await.is_err());
        assert!(c.throttling_sustained());
    }

    // ----- construction ------------------------------------------------------------

    #[test]
    fn the_client_targets_the_regional_lambda_endpoint() {
        install_provider();
        let c =
            LambdaMicrovmsClient::new(REGION, Arc::new(StaticSource::new(credentials()))).unwrap();
        assert_eq!(c.endpoint(), "https://lambda.ca-central-1.amazonaws.com/");
        assert_eq!(
            c.service_quotas_endpoint(),
            "https://servicequotas.ca-central-1.amazonaws.com/"
        );
        assert_eq!(c.region(), REGION);
        assert!(c.with_endpoint("http://lambda.example.com/").is_err());
    }
}
