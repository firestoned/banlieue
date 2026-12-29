// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `image_file.rs`: the manifest checks as pure functions,
//! and the pull against the in-memory registry (no network). The tar rules
//! themselves are tested in `layer_tar_tests.rs`; here each is shown to
//! reach the caller as a refusal, never as a value.

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use serde_json::json;

    use super::super::*;
    use crate::layer_tar::TAR_BLOCK;
    use crate::manifest::{EMPTY_CONFIG, EMPTY_MEDIA_TYPE, sha256_digest};
    use crate::test_registry::Fake;

    const WANTED: &str = "usr/share/banlieue/enclave/enclave.eif";
    const MAX: u64 = 1024 * 1024;
    const EIF: &[u8] = b".eif pretend enclave image file";
    const ZSTD_LAYER: &str = "application/vnd.oci.image.layer.v1.tar+zstd";

    // ---------------------------------------------------------------- fixtures

    fn header(name: &str, typeflag: u8, mode: u64, size: usize) -> [u8; TAR_BLOCK] {
        let mut h = [0u8; TAR_BLOCK];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(format!("{mode:07o}\0").as_bytes());
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0");
        h[156] = typeflag;
        h[257..265].copy_from_slice(b"ustar\x0000");
        h[148..156].fill(b' ');
        let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    /// A tar of `(path, data)` regular files after the parent directories of
    /// [`WANTED`].
    fn tar(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for d in [
            "usr/",
            "usr/share/",
            "usr/share/banlieue/",
            "usr/share/banlieue/enclave/",
        ] {
            out.extend(header(d, b'5', 0o755, 0));
        }
        for (path, data) in files {
            out.extend(header(path, b'0', 0o644, data.len()));
            out.extend_from_slice(data);
            out.extend(std::iter::repeat_n(
                0u8,
                (TAR_BLOCK - data.len() % TAR_BLOCK) % TAR_BLOCK,
            ));
        }
        out.extend([0u8; 2 * TAR_BLOCK]);
        out
    }

    fn gz(bytes: &[u8]) -> Vec<u8> {
        let mut e = GzEncoder::new(Vec::new(), Compression::default());
        e.write_all(bytes).unwrap();
        e.finish().unwrap()
    }

    fn manifest_json(media_type: Option<&str>, layers: &[(&str, &[u8])]) -> Vec<u8> {
        let layers: Vec<_> = layers
            .iter()
            .map(|(t, b)| json!({"mediaType": t, "digest": sha256_digest(b), "size": b.len()}))
            .collect();
        let mut m = json!({
            "schemaVersion": 2,
            "config": {"mediaType": EMPTY_MEDIA_TYPE, "digest": sha256_digest(EMPTY_CONFIG), "size": EMPTY_CONFIG.len()},
            "layers": layers,
        });
        if let Some(t) = media_type {
            m["mediaType"] = json!(t);
        }
        serde_json::to_vec(&m).unwrap()
    }

    /// Publish `layer` (stored as `media_type`) in a one-layer OCI manifest.
    fn publish(fake: &Fake, media_type: &str, layer: &[u8]) -> Reference {
        fake.put_blob(layer);
        fake.put_manifest_bytes(
            &manifest_json(Some(MANIFEST_MEDIA_TYPE), &[(media_type, layer)]),
            None,
        )
    }

    fn read_all(r: &mut dyn Read) -> Vec<u8> {
        let mut v = Vec::new();
        let _ = r.read_to_end(&mut v);
        v
    }

    async fn pull(fake: &Fake, r: &Reference) -> Result<ImageFile<Vec<u8>>> {
        fake.client()
            .pull_image_file(r, WANTED, MAX, read_all)
            .await
    }

    async fn refused(fake: &Fake, r: &Reference, needle: &str) -> Error {
        let err = pull(fake, r).await.unwrap_err();
        let text = err.to_string();
        assert!(text.contains(needle), "wanted {needle:?} in {text:?}");
        err
    }

    // ---------------------------------------------------------------- pure

    #[test]
    fn the_accepted_layer_media_types_are_oci_and_docker_tar_and_gzip() {
        assert_eq!(
            layer_compression(OCI_LAYER_TAR),
            Some(LayerCompression::None)
        );
        assert_eq!(
            layer_compression(DOCKER_LAYER_TAR),
            Some(LayerCompression::None)
        );
        assert_eq!(
            layer_compression(OCI_LAYER_TAR_GZIP),
            Some(LayerCompression::Gzip)
        );
        assert_eq!(
            layer_compression(DOCKER_LAYER_TAR_GZIP),
            Some(LayerCompression::Gzip)
        );
        assert_eq!(layer_compression(ZSTD_LAYER), None);
        assert_eq!(
            layer_compression("application/vnd.banlieue.disk.v1+gzip"),
            None
        );
    }

    #[test]
    fn the_accept_header_asks_for_manifests_and_indexes() {
        let accept = manifest_accept();
        for t in [
            MANIFEST_MEDIA_TYPE,
            DOCKER_MANIFEST_MEDIA_TYPE,
            OCI_INDEX_MEDIA_TYPE,
            DOCKER_MANIFEST_LIST_MEDIA_TYPE,
        ] {
            assert!(accept.contains(t), "{accept}");
        }
    }

    #[test]
    fn a_one_layer_oci_or_docker_manifest_parses() {
        let layer = gz(&tar(&[(WANTED, EIF)]));
        for t in [MANIFEST_MEDIA_TYPE, DOCKER_MANIFEST_MEDIA_TYPE] {
            let bytes = manifest_json(Some(t), &[(OCI_LAYER_TAR_GZIP, &layer)]);
            let (d, c) = parse_image_manifest(&bytes, None).unwrap();
            assert_eq!(d.digest, sha256_digest(&layer));
            assert_eq!(c, LayerCompression::Gzip);
        }
    }

    #[test]
    fn a_manifest_without_a_media_type_takes_the_served_content_type() {
        let bytes = manifest_json(None, &[(OCI_LAYER_TAR, b"x")]);
        let served = format!("{MANIFEST_MEDIA_TYPE}; charset=utf-8");
        assert!(parse_image_manifest(&bytes, Some(&served)).is_ok());
        let err = parse_image_manifest(&bytes, None).unwrap_err();
        assert!(
            err.to_string().contains("is not an image manifest"),
            "{err}"
        );
    }

    #[test]
    fn an_index_or_manifest_list_is_refused() {
        let index = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": OCI_INDEX_MEDIA_TYPE,
            "manifests": [],
        }))
        .unwrap();
        for (bytes, served) in [
            (index.clone(), None),
            (
                manifest_json(Some(DOCKER_MANIFEST_LIST_MEDIA_TYPE), &[]),
                None,
            ),
            (manifest_json(None, &[]), Some(OCI_INDEX_MEDIA_TYPE)),
        ] {
            let err = parse_image_manifest(&bytes, served).unwrap_err();
            assert!(
                err.to_string().contains("image index is not accepted"),
                "{err}"
            );
        }
        // A `manifests` key makes it an index whatever it claims to be.
        let mut lying: serde_json::Value = serde_json::from_slice(&index).unwrap();
        lying["mediaType"] = json!(MANIFEST_MEDIA_TYPE);
        let err = parse_image_manifest(&serde_json::to_vec(&lying).unwrap(), None).unwrap_err();
        assert!(err.to_string().contains("image index"), "{err}");
    }

    #[test]
    fn not_exactly_one_accepted_layer_is_refused() {
        let none = manifest_json(Some(MANIFEST_MEDIA_TYPE), &[]);
        assert!(
            parse_image_manifest(&none, None)
                .unwrap_err()
                .to_string()
                .contains("found 0")
        );
        let two = manifest_json(
            Some(MANIFEST_MEDIA_TYPE),
            &[(OCI_LAYER_TAR, b"a"), (OCI_LAYER_TAR, b"b")],
        );
        assert!(
            parse_image_manifest(&two, None)
                .unwrap_err()
                .to_string()
                .contains("found 2")
        );
        let zstd = manifest_json(Some(MANIFEST_MEDIA_TYPE), &[(ZSTD_LAYER, b"a")]);
        assert!(
            parse_image_manifest(&zstd, None)
                .unwrap_err()
                .to_string()
                .contains("not a tar")
        );
    }

    #[test]
    fn a_manifest_of_another_schema_without_config_or_with_a_bad_digest_is_refused() {
        let mut v: serde_json::Value = serde_json::from_slice(&manifest_json(
            Some(MANIFEST_MEDIA_TYPE),
            &[(OCI_LAYER_TAR, b"a")],
        ))
        .unwrap();
        let mut schema1 = v.clone();
        schema1["schemaVersion"] = json!(1);
        let err = parse_image_manifest(&serde_json::to_vec(&schema1).unwrap(), None).unwrap_err();
        assert!(err.to_string().contains("schema version"), "{err}");
        let mut no_config = v.clone();
        no_config.as_object_mut().unwrap().remove("config");
        let err = parse_image_manifest(&serde_json::to_vec(&no_config).unwrap(), None).unwrap_err();
        assert!(err.to_string().contains("no config"), "{err}");
        v["layers"][0]["digest"] = json!("sha256:nothex");
        let err = parse_image_manifest(&serde_json::to_vec(&v).unwrap(), None).unwrap_err();
        assert!(matches!(err, Error::Reference(_)), "{err}");
        let err = parse_image_manifest(b"not json", None).unwrap_err();
        assert!(err.to_string().contains("not an image manifest"), "{err}");
    }

    // ---------------------------------------------------------------- pull

    #[tokio::test]
    async fn the_file_is_read_out_of_a_gzip_oci_layer() {
        let fake = Fake::start().await;
        let layer = gz(&tar(&[(WANTED, EIF)]));
        let r = publish(&fake, OCI_LAYER_TAR_GZIP, &layer);
        let got = pull(&fake, &r).await.unwrap();
        assert_eq!(got.value, EIF);
        assert_eq!(got.len, EIF.len() as u64);
        assert_eq!(got.layer_digest, sha256_digest(&layer));
        assert_eq!(Some(got.manifest_digest), r.digest);
    }

    #[tokio::test]
    async fn the_file_is_read_out_of_an_uncompressed_docker_layer() {
        let fake = Fake::start().await;
        let layer = tar(&[(WANTED, EIF)]);
        fake.put_blob(&layer);
        let bytes = manifest_json(
            Some(DOCKER_MANIFEST_MEDIA_TYPE),
            &[(DOCKER_LAYER_TAR, &layer)],
        );
        let r = fake.put_manifest_bytes(&bytes, None);
        assert_eq!(pull(&fake, &r).await.unwrap().value, EIF);
    }

    #[tokio::test]
    async fn a_large_file_streams_through_in_many_chunks() {
        let fake = Fake::start().await;
        let big: Vec<u8> = (0..600 * 1024u32).map(|i| (i % 251) as u8).collect();
        let layer = gz(&tar(&[(WANTED, &big)]));
        let r = publish(&fake, OCI_LAYER_TAR_GZIP, &layer);
        let got = pull(&fake, &r).await.unwrap();
        assert_eq!(got.value, big);
    }

    #[tokio::test]
    async fn an_index_is_refused_before_any_blob_is_read() {
        let fake = Fake::start().await;
        let index = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": OCI_INDEX_MEDIA_TYPE,
            "manifests": [{"mediaType": MANIFEST_MEDIA_TYPE, "digest": sha256_digest(b"x"), "size": 1}],
        }))
        .unwrap();
        let r = fake.put_manifest_bytes(&index, Some(OCI_INDEX_MEDIA_TYPE));
        let err = refused(&fake, &r, "image index").await;
        assert!(matches!(err, Error::Manifest(_)));
    }

    #[tokio::test]
    async fn a_layer_with_another_file_is_refused_even_though_the_file_was_read() {
        let fake = Fake::start().await;
        let layer = gz(&tar(&[(WANTED, EIF), ("usr/bin/sh", b"#!")]));
        let r = publish(&fake, OCI_LAYER_TAR_GZIP, &layer);
        let err = refused(&fake, &r, "is a file other than").await;
        assert!(matches!(err, Error::Layer(_)));
    }

    #[tokio::test]
    async fn a_layer_without_the_file_is_refused() {
        let fake = Fake::start().await;
        let r = publish(&fake, OCI_LAYER_TAR, &tar(&[]));
        refused(&fake, &r, "does not hold").await;
    }

    #[tokio::test]
    async fn a_layer_that_does_not_hash_to_its_digest_is_refused() {
        let fake = Fake::start().await;
        let layer = tar(&[(WANTED, EIF)]);
        let forged = tar(&[(WANTED, b"another enclave entirely")]);
        let bytes = manifest_json(Some(MANIFEST_MEDIA_TYPE), &[(OCI_LAYER_TAR, &layer)]);
        let r = fake.put_manifest_bytes(&bytes, None);
        fake.put_blob_as(&sha256_digest(&layer), &forged);
        let err = refused(&fake, &r, "digest mismatch").await;
        assert!(matches!(err, Error::DigestMismatch { .. }));
    }

    #[tokio::test]
    async fn a_manifest_that_does_not_hash_to_its_digest_is_refused() {
        let fake = Fake::start().await;
        let layer = tar(&[(WANTED, EIF)]);
        fake.put_blob(&layer);
        let bytes = manifest_json(Some(MANIFEST_MEDIA_TYPE), &[(OCI_LAYER_TAR, &layer)]);
        let r = fake.put_manifest_as(&sha256_digest(b"something else"), &bytes);
        let err = refused(&fake, &r, "digest mismatch").await;
        assert!(matches!(err, Error::DigestMismatch { .. }));
    }

    #[tokio::test]
    async fn a_layer_over_the_bound_is_refused_from_its_descriptor() {
        let fake = Fake::start().await;
        let layer = tar(&[(WANTED, &[0u8; 64])]);
        let r = publish(&fake, OCI_LAYER_TAR, &layer);
        let err = fake
            .client()
            .pull_image_file(&r, WANTED, 0, read_all)
            .await
            .unwrap_err();
        // 0 + the tar overhead still holds this small layer; the file itself
        // is over the bound.
        assert!(err.to_string().contains("-byte bound"), "{err}");

        let huge = vec![1u8; (TAR_OVERHEAD_MAX_BYTES + 1) as usize];
        let r = publish(&fake, OCI_LAYER_TAR, &huge);
        let err = fake
            .client()
            .pull_image_file(&r, WANTED, 0, read_all)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("over the"), "{err}");
        assert!(matches!(err, Error::Manifest(_)), "{err}");
    }

    #[tokio::test]
    async fn a_gzip_layer_that_decompresses_past_the_bound_is_refused() {
        let fake = Fake::start().await;
        let mut plain = tar(&[(WANTED, b"x")]);
        // Zero padding after the marker is legal, and compresses to almost
        // nothing; past the bound it is refused all the same.
        plain.extend(vec![0u8; (TAR_OVERHEAD_MAX_BYTES * 2) as usize]);
        let layer = gz(&plain);
        let r = publish(&fake, OCI_LAYER_TAR_GZIP, &layer);
        let err = fake
            .client()
            .pull_image_file(&r, WANTED, 1, read_all)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("decompresses to more than"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_second_gzip_member_is_walked_and_refused() {
        // A multistream unpacker (Go's, which kairos-operator uses) reads
        // every member, so the walk must too: a first member holding the
        // EIF alone, without its end marker, followed by a member with a
        // setuid shell, is the same tar stream to both.
        let fake = Fake::start().await;
        let first: Vec<u8> = {
            let t = tar(&[(WANTED, EIF)]);
            t[..t.len() - 2 * TAR_BLOCK].to_vec()
        };
        let mut second = header("usr/bin/sh", b'0', 0o4755, 2).to_vec();
        second.extend_from_slice(b"#!");
        second.extend(std::iter::repeat_n(0u8, TAR_BLOCK - 2));
        second.extend([0u8; 2 * TAR_BLOCK]);
        let mut layer = gz(&first);
        layer.extend(gz(&second));
        let r = publish(&fake, OCI_LAYER_TAR_GZIP, &layer);
        let err = refused(&fake, &r, "usr/bin/sh").await;
        assert!(matches!(err, Error::Layer(_)), "{err}");
    }

    #[tokio::test]
    async fn a_second_gzip_member_after_a_complete_archive_is_refused() {
        // Even after the marker: only zero padding may follow it.
        let fake = Fake::start().await;
        let mut layer = gz(&tar(&[(WANTED, EIF)]));
        layer.extend(gz(&tar(&[("etc/shadow", b"x")])));
        let r = publish(&fake, OCI_LAYER_TAR_GZIP, &layer);
        refused(&fake, &r, "follows the end-of-archive marker").await;
    }

    #[tokio::test]
    async fn a_layer_without_its_end_marker_is_refused() {
        let fake = Fake::start().await;
        let t = tar(&[(WANTED, EIF)]);
        let layer = gz(&t[..t.len() - 2 * TAR_BLOCK]);
        let r = publish(&fake, OCI_LAYER_TAR_GZIP, &layer);
        refused(&fake, &r, "no end-of-archive marker").await;
    }

    #[tokio::test]
    async fn a_pull_by_tag_is_refused() {
        let fake = Fake::start().await;
        let r = Reference::parse(&format!("{}:latest", fake.reference())).unwrap();
        refused(&fake, &r, "by digest only").await;
    }

    #[tokio::test]
    async fn a_missing_blob_is_a_registry_error() {
        let fake = Fake::start().await;
        let layer = tar(&[(WANTED, EIF)]);
        let bytes = manifest_json(Some(MANIFEST_MEDIA_TYPE), &[(OCI_LAYER_TAR, &layer)]);
        let r = fake.put_manifest_bytes(&bytes, None);
        let err = pull(&fake, &r).await.unwrap_err();
        assert!(matches!(err, Error::Registry { status: 404, .. }), "{err}");
    }
}
