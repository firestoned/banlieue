// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `fake_s3.rs`: it must refuse what S3 refuses
//! (rules/testing.md, rule 1).

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::error::Error;
    use crate::s3::S3Api;

    const KEY: &str = "images/sha256-0123abcd.vmdk";

    fn fake() -> FakeS3 {
        let fake = FakeS3::new();
        fake.set_min_part_bytes(4); // so tests need not carry 5 MiB parts
        fake
    }

    #[tokio::test]
    async fn parts_complete_into_one_object_in_part_order() {
        let s3 = fake();
        let id = s3.create_multipart_upload(KEY).await.unwrap();
        let b = s3
            .upload_part(KEY, &id, 2, b"world".to_vec())
            .await
            .unwrap();
        let a = s3
            .upload_part(KEY, &id, 1, b"hello ".to_vec())
            .await
            .unwrap();
        s3.complete_multipart_upload(KEY, &id, &[(1, a), (2, b)])
            .await
            .expect("complete");
        assert_eq!(s3.object(KEY).as_deref(), Some(&b"hello world"[..]));
        assert_eq!(s3.object_size(KEY).await.unwrap(), Some(11));
        assert_eq!(s3.upload_count(), 0, "a completed upload is gone");
    }

    #[tokio::test]
    async fn an_object_exists_only_once_the_upload_completes() {
        let s3 = fake();
        let id = s3.create_multipart_upload(KEY).await.unwrap();
        s3.upload_part(KEY, &id, 1, b"data".to_vec()).await.unwrap();
        assert_eq!(s3.object_size(KEY).await.unwrap(), None);
    }

    #[tokio::test]
    async fn listed_parts_and_the_upload_in_flight_are_found_for_adoption() {
        let s3 = fake();
        let id = s3.create_multipart_upload(KEY).await.unwrap();
        s3.upload_part(KEY, &id, 1, b"abcd".to_vec()).await.unwrap();
        s3.upload_part(KEY, &id, 3, b"xyz!".to_vec()).await.unwrap();
        let parts = s3.list_parts(KEY, &id).await.unwrap();
        assert_eq!(
            parts.iter().map(|p| (p.number, p.size)).collect::<Vec<_>>(),
            vec![(1, 4), (3, 4)]
        );
        assert_eq!(
            s3.find_multipart_upload(KEY).await.unwrap().as_deref(),
            Some(id.as_str())
        );
        assert_eq!(
            s3.find_multipart_upload("images/other").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_part_too_small_to_be_followed_by_another_is_refused() {
        let s3 = fake();
        let id = s3.create_multipart_upload(KEY).await.unwrap();
        let a = s3.upload_part(KEY, &id, 1, b"ab".to_vec()).await.unwrap();
        let b = s3.upload_part(KEY, &id, 2, b"last".to_vec()).await.unwrap();
        let err = s3
            .complete_multipart_upload(KEY, &id, &[(1, a), (2, b)])
            .await
            .expect_err("EntityTooSmall");
        assert_eq!(err.fault().expect("fault").code, "EntityTooSmall");
        assert_eq!(s3.object(KEY), None);
    }

    #[tokio::test]
    async fn a_part_list_naming_an_etag_s3_did_not_return_is_refused() {
        let s3 = fake();
        let id = s3.create_multipart_upload(KEY).await.unwrap();
        s3.upload_part(KEY, &id, 1, b"abcd".to_vec()).await.unwrap();
        let b = s3.upload_part(KEY, &id, 2, b"efgh".to_vec()).await.unwrap();
        let bad = s3
            .complete_multipart_upload(KEY, &id, &[(1, "\"nope\"".to_string()), (2, b)])
            .await
            .expect_err("InvalidPart");
        assert_eq!(bad.fault().expect("fault").code, "InvalidPart");
        assert_eq!(
            s3.upload_count(),
            1,
            "a refused completion leaves the upload"
        );
    }

    #[tokio::test]
    async fn an_unknown_upload_is_not_found_and_aborting_it_succeeds() {
        let s3 = fake();
        let err = s3
            .upload_part(KEY, "no-such-id", 1, b"abcd".to_vec())
            .await
            .expect_err("nf");
        assert!(err.is_not_found(), "{err:?}");
        assert!(
            s3.list_parts(KEY, "no-such-id")
                .await
                .expect_err("nf")
                .is_not_found()
        );
        s3.abort_multipart_upload(KEY, "no-such-id")
            .await
            .expect("gone");
    }

    #[tokio::test]
    async fn an_aborted_upload_is_gone_and_a_deleted_object_stays_deleted() {
        let s3 = fake();
        let id = s3.create_multipart_upload(KEY).await.unwrap();
        s3.abort_multipart_upload(KEY, &id).await.unwrap();
        assert_eq!(s3.upload_count(), 0);
        let id = s3.create_multipart_upload(KEY).await.unwrap();
        let a = s3.upload_part(KEY, &id, 1, b"abcd".to_vec()).await.unwrap();
        s3.complete_multipart_upload(KEY, &id, &[(1, a)])
            .await
            .unwrap();
        s3.delete_object(KEY).await.unwrap();
        s3.delete_object(KEY).await.expect("already gone");
        assert_eq!(s3.object_size(KEY).await.unwrap(), None);
    }

    #[tokio::test]
    async fn part_numbers_and_empty_parts_are_refused_as_the_client_refuses_them() {
        let s3 = fake();
        let id = s3.create_multipart_upload(KEY).await.unwrap();
        assert!(matches!(
            s3.upload_part(KEY, &id, 0, b"abcd".to_vec()).await,
            Err(Error::Invalid(_))
        ));
        assert!(matches!(
            s3.upload_part(KEY, &id, 1, Vec::new()).await,
            Err(Error::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn throttling_applies_to_any_call_then_stops() {
        let s3 = fake();
        s3.throttle_next(1);
        assert!(
            s3.create_multipart_upload(KEY)
                .await
                .expect_err("throttled")
                .is_throttled()
        );
        s3.create_multipart_upload(KEY).await.expect("recovered");
    }
    #[tokio::test]
    async fn the_parts_sent_are_counted() {
        let s3 = fake();
        let id = s3.create_multipart_upload(KEY).await.unwrap();
        s3.upload_part(KEY, &id, 1, b"abcd".to_vec()).await.unwrap();
        s3.upload_part(KEY, &id, 1, b"abcd".to_vec()).await.unwrap();
        assert_eq!(s3.parts_uploaded(), 2, "a re-sent part is a second send");
    }
}
