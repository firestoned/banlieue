// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `s3.rs`, against a one-shot local server answering as S3's
//! API reference documents.

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::super::*;
    use crate::auth::StaticSource;
    use crate::sigv4::Credentials;
    use crate::test_server::{install_provider, ok, respond, serve};

    const REGION: &str = "ca-central-1";
    const BUCKET: &str = "banlieue-staging-example";
    const KEY: &str = "images/sha256-0123abcd.vmdk";
    const UPLOAD: &str = "VXBsb2FkIElEIGZvciA2aWWpbmcncyBteS1tb3ZpZS5tMnRzIHVwbG9hZA";
    const SECRET: &str = "s3-secret-EXAMPLEKEY";

    fn client(endpoint: &str) -> S3Client {
        install_provider();
        S3Client::new(
            REGION,
            BUCKET,
            Arc::new(StaticSource::new(Credentials::new(
                "AKIDEXAMPLE",
                SECRET,
                None,
            ))),
        )
        .expect("client")
        .with_endpoint(endpoint)
        .expect("endpoint")
    }

    fn s3_error(code: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?><Error><Code>{code}</Code><Message>m</Message><RequestId>r</RequestId></Error>"
        )
    }

    // ----- addressing ---------------------------------------------------------

    #[test]
    fn a_plain_bucket_is_addressed_virtual_hosted_and_a_dotted_one_by_path() {
        install_provider();
        let creds = || Arc::new(StaticSource::new(Credentials::new("A", "s", None)));
        let plain = S3Client::new(REGION, BUCKET, creds()).unwrap();
        assert_eq!(plain.host(), format!("{BUCKET}.s3.{REGION}.amazonaws.com"));
        assert!(!plain.is_path_style());
        let dotted = S3Client::new(REGION, "my.bucket.name", creds()).unwrap();
        assert_eq!(dotted.host(), format!("s3.{REGION}.amazonaws.com"));
        assert!(
            dotted.is_path_style(),
            "dots break the wildcard certificate"
        );
    }

    #[test]
    fn a_bucket_or_region_s3_would_refuse_is_refused() {
        install_provider();
        let creds = || Arc::new(StaticSource::new(Credentials::new("A", "s", None)));
        assert!(S3Client::new(REGION, "UPPER", creds()).is_err());
        assert!(S3Client::new(REGION, "ab", creds()).is_err());
        assert!(S3Client::new("not a region", BUCKET, creds()).is_err());
    }

    // ----- the calls ----------------------------------------------------------

    #[tokio::test]
    async fn a_multipart_upload_is_started_with_a_signed_post_to_the_key() {
        let body = format!(
            "<InitiateMultipartUploadResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Bucket>{BUCKET}</Bucket><Key>{KEY}</Key><UploadId>{UPLOAD}</UploadId></InitiateMultipartUploadResult>"
        );
        let (endpoint, server) = serve(vec![ok(&body)]).await;
        let id = client(&endpoint)
            .create_multipart_upload(KEY)
            .await
            .expect("create");
        assert_eq!(id, UPLOAD);
        let seen = server.await.unwrap();
        assert_eq!(seen[0].target(), format!("POST /{BUCKET}/{KEY}?uploads="));
        let auth = seen[0].header("authorization").expect("signed");
        assert!(
            auth.contains(&format!("/{REGION}/s3/aws4_request")),
            "{auth}"
        );
        assert!(!auth.contains(SECRET));
        assert!(seen[0].header("x-amz-content-sha256").is_some());
    }

    #[tokio::test]
    async fn a_part_is_a_put_with_its_number_the_upload_id_and_the_bytes_and_its_etag_comes_back() {
        let (endpoint, server) = serve(vec![respond(200, &[("ETag", "\"etag-2\"")], "")]).await;
        let etag = client(&endpoint)
            .upload_part(KEY, UPLOAD, 2, vec![7u8; 1000])
            .await
            .expect("part");
        assert_eq!(etag, "\"etag-2\"");
        let seen = server.await.unwrap();
        assert_eq!(
            seen[0].target(),
            format!("PUT /{BUCKET}/{KEY}?partNumber=2&uploadId={UPLOAD}")
        );
        assert_eq!(seen[0].body.len(), 1000);
        assert_eq!(seen[0].header("content-length").as_deref(), Some("1000"));
    }

    /// No waiting between attempts.
    fn eager() -> RetryPolicy {
        RetryPolicy {
            base: Duration::ZERO,
            cap: Duration::ZERO,
            max_attempts: 3,
        }
    }

    #[tokio::test]
    async fn a_part_whose_connection_drops_is_sent_again() {
        // An empty answer is a connection closed without one.
        let (endpoint, server) =
            serve(vec![String::new(), respond(200, &[("ETag", "\"e\"")], "")]).await;
        let etag = client(&endpoint)
            .with_part_upload(PART_TIMEOUT, eager())
            .upload_part(KEY, UPLOAD, 2, vec![7u8; 1000])
            .await
            .expect("the second attempt");
        assert_eq!(etag, "\"e\"");
        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].target(), seen[1].target());
        assert_eq!(seen[1].body, vec![7u8; 1000]);
    }

    #[tokio::test]
    async fn a_part_is_sent_again_after_a_throttle_a_server_error_or_a_slow_body() {
        for (status, code) in [
            (503, "SlowDown"),
            (500, "InternalError"),
            (400, "RequestTimeout"),
        ] {
            let (endpoint, server) = serve(vec![
                respond(status, &[], &s3_error(code)),
                respond(200, &[("ETag", "\"e\"")], ""),
            ])
            .await;
            client(&endpoint)
                .with_part_upload(PART_TIMEOUT, eager())
                .upload_part(KEY, UPLOAD, 1, vec![1])
                .await
                .unwrap_or_else(|e| panic!("{code}: {e}"));
            assert_eq!(server.await.unwrap().len(), 2, "{code}");
        }
    }

    #[tokio::test]
    async fn a_part_s3_refuses_is_not_sent_again_and_a_lost_one_only_so_often() {
        let (endpoint, server) = serve(vec![respond(403, &[], &s3_error("AccessDenied"))]).await;
        let refused = client(&endpoint)
            .with_part_upload(PART_TIMEOUT, eager())
            .upload_part(KEY, UPLOAD, 1, vec![1])
            .await
            .expect_err("denied");
        // A second attempt would find the listener gone: a transport error.
        assert!(!matches!(refused, Error::Transport(_)), "{refused}");
        assert_eq!(server.await.unwrap().len(), 1);

        let (endpoint, server) = serve(vec![String::new(); 3]).await;
        let lost = client(&endpoint)
            .with_part_upload(PART_TIMEOUT, eager())
            .upload_part(KEY, UPLOAD, 1, vec![1])
            .await
            .expect_err("never arrives");
        assert!(matches!(lost, Error::Transport(_)), "{lost}");
        assert_eq!(server.await.unwrap().len(), 3, "the attempt budget");
    }

    #[tokio::test]
    async fn a_part_has_its_own_time_limit_and_one_that_hits_it_is_sent_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/", listener.local_addr().unwrap());
        // Accepts both attempts and never answers.
        let server = tokio::spawn(async move {
            let first = listener.accept().await.unwrap();
            let second = listener.accept().await.unwrap();
            (first, second)
        });
        let policy = RetryPolicy {
            max_attempts: 2,
            ..eager()
        };
        let error = client(&endpoint)
            .with_part_upload(Duration::from_millis(100), policy)
            .upload_part(KEY, UPLOAD, 1, vec![1])
            .await
            .expect_err("no answer");
        assert!(matches!(error, Error::Transport(_)), "{error}");
        // Bounded: with no second attempt the server would wait for ever.
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("a second attempt")
            .expect("server");
    }

    #[tokio::test]
    async fn a_part_s3_would_refuse_is_refused_before_sending() {
        let c = client("http://127.0.0.1:9/");
        assert!(
            c.upload_part(KEY, UPLOAD, 0, vec![1]).await.is_err(),
            "part numbers start at 1"
        );
        assert!(
            c.upload_part(KEY, UPLOAD, 10_001, vec![1]).await.is_err(),
            "and end at 10,000"
        );
        assert!(
            c.upload_part(KEY, UPLOAD, 1, Vec::new()).await.is_err(),
            "no empty part"
        );
        assert!(
            c.upload_part("", UPLOAD, 1, vec![1]).await.is_err(),
            "no key"
        );
    }

    #[tokio::test]
    async fn parts_are_completed_in_order_and_a_200_carrying_an_error_is_a_failure() {
        let done = format!(
            "<CompleteMultipartUploadResult><Location>l</Location><Bucket>{BUCKET}</Bucket><Key>{KEY}</Key><ETag>\"final\"</ETag></CompleteMultipartUploadResult>"
        );
        let (endpoint, server) = serve(vec![ok(&done)]).await;
        let parts = vec![(2, "\"b\"".to_string()), (1, "\"a\"".to_string())];
        client(&endpoint)
            .complete_multipart_upload(KEY, UPLOAD, &parts)
            .await
            .expect("complete");
        let body = server.await.unwrap()[0].body_str();
        assert!(
            body.find("<PartNumber>1</PartNumber>").unwrap()
                < body.find("<PartNumber>2</PartNumber>").unwrap()
        );
        assert!(
            body.contains("<ETag>&quot;a&quot;</ETag>") || body.contains("<ETag>\"a\"</ETag>"),
            "{body}"
        );

        // S3 may answer 200 and put an <Error> in the body.
        let (endpoint, _s) = serve(vec![ok(&s3_error("InternalError"))]).await;
        let err = client(&endpoint)
            .complete_multipart_upload(KEY, UPLOAD, &parts)
            .await
            .expect_err("an error body is an error");
        assert!(err.fault().is_some(), "{err:?}");
    }

    #[tokio::test]
    async fn listed_parts_are_followed_across_pages() {
        let page1 = "<ListPartsResult><IsTruncated>true</IsTruncated><NextPartNumberMarker>2</NextPartNumberMarker><Part><PartNumber>1</PartNumber><ETag>\"a\"</ETag><Size>100</Size></Part><Part><PartNumber>2</PartNumber><ETag>\"b\"</ETag><Size>100</Size></Part></ListPartsResult>";
        let page2 = "<ListPartsResult><IsTruncated>false</IsTruncated><Part><PartNumber>3</PartNumber><ETag>\"c\"</ETag><Size>50</Size></Part></ListPartsResult>";
        let (endpoint, server) = serve(vec![ok(page1), ok(page2)]).await;
        let parts = client(&endpoint)
            .list_parts(KEY, UPLOAD)
            .await
            .expect("parts");
        assert_eq!(
            parts.iter().map(|p| p.number).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(parts[2].size, 50);
        assert_eq!(parts[0].etag, "\"a\"");
        let seen = server.await.unwrap();
        assert!(
            seen[1].target().contains("part-number-marker=2"),
            "{}",
            seen[1].target()
        );
    }

    #[tokio::test]
    async fn an_upload_in_flight_is_found_by_its_key_for_adoption() {
        let body = format!(
            "<ListMultipartUploadsResult><IsTruncated>false</IsTruncated><Upload><Key>{KEY}</Key><UploadId>{UPLOAD}</UploadId></Upload><Upload><Key>images/other.vmdk</Key><UploadId>x</UploadId></Upload></ListMultipartUploadsResult>"
        );
        let (endpoint, server) = serve(vec![ok(&body)]).await;
        let found = client(&endpoint)
            .find_multipart_upload(KEY)
            .await
            .expect("list");
        assert_eq!(
            found.as_deref(),
            Some(UPLOAD),
            "only an exact key matches, not a prefix"
        );
        assert!(server.await.unwrap()[0].target().contains("prefix="));
    }

    #[tokio::test]
    async fn aborting_and_deleting_what_is_gone_is_success() {
        let (endpoint, _s) = serve(vec![respond(404, &[], &s3_error("NoSuchUpload"))]).await;
        client(&endpoint)
            .abort_multipart_upload(KEY, UPLOAD)
            .await
            .expect("gone");
        let (endpoint, _s) = serve(vec![respond(204, &[], "")]).await;
        client(&endpoint).delete_object(KEY).await.expect("deleted");
        let (endpoint, _s) = serve(vec![respond(404, &[], &s3_error("NoSuchKey"))]).await;
        client(&endpoint)
            .delete_object(KEY)
            .await
            .expect("already gone");
    }

    #[tokio::test]
    async fn an_object_is_sized_by_head_and_a_missing_one_is_none() {
        let (endpoint, server) = serve(vec![respond(200, &[], "abcd")]).await;
        assert_eq!(
            client(&endpoint).object_size(KEY).await.expect("head"),
            Some(4)
        );
        assert!(server.await.unwrap()[0].target().starts_with("HEAD "));
        let (endpoint, _s) = serve(vec![respond(404, &[], "")]).await;
        assert_eq!(
            client(&endpoint).object_size(KEY).await.expect("head"),
            None
        );
    }

    #[tokio::test]
    async fn a_refusal_by_policy_is_forbidden_and_never_quotes_the_secret() {
        let (endpoint, _s) = serve(vec![respond(403, &[], &s3_error("AccessDenied"))]).await;
        let err = client(&endpoint)
            .create_multipart_upload(KEY)
            .await
            .expect_err("denied");
        assert!(matches!(err, crate::error::Error::Forbidden(_)), "{err:?}");
        assert!(!err.to_string().contains(SECRET));
    }

    #[test]
    fn debug_never_shows_credentials() {
        let shown = format!("{:?}", client("http://127.0.0.1:9/"));
        assert!(!shown.contains(SECRET));
    }
}
