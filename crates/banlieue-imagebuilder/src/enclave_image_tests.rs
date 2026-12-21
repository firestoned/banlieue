// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `enclave_image.rs`: the pure decisions directly, and the
//! pull plus measurement against a read-only registry served on loopback
//! (no network). The tar and EIF rules have their own tests in
//! `banlieue-oci` and `eif_tests.rs`; here each class of failure is shown
//! to land on the right reason.

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use sha2::{Digest as _, Sha256};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::super::*;

    const TAR_BLOCK: usize = 512;
    const READ_CHUNK: usize = 16 * 1024;
    const HEADER_END: &[u8] = b"\r\n\r\n";
    const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
    const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
    const OCI_LAYER_TAR: &str = "application/vnd.oci.image.layer.v1.tar";
    const ARM64_FLAG: u16 = 0x1;

    fn digest(bytes: &[u8]) -> String {
        format!(
            "sha256:{}",
            banlieue_oci::manifest::hex(&Sha256::digest(bytes))
        )
    }

    // ---------------------------------------------------------------- a registry

    /// A read-only registry: manifests and blobs by digest.
    struct Registry {
        objects: Arc<Mutex<HashMap<String, Vec<u8>>>>,
        addr: String,
    }

    impl Registry {
        async fn start() -> Self {
            banlieue_oci::install_crypto_provider();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let objects: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
            let shared = objects.clone();
            tokio::spawn(async move {
                while let Ok((mut conn, _)) = listener.accept().await {
                    let objects = shared.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = vec![0u8; READ_CHUNK];
                        while !buf.windows(HEADER_END.len()).any(|w| w == HEADER_END) {
                            match conn.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let head = String::from_utf8_lossy(&buf).into_owned();
                        let path = head.split_whitespace().nth(1).unwrap_or_default();
                        let key = path.rsplit('/').next().unwrap_or_default().to_string();
                        let body = objects.lock().unwrap().get(&key).cloned();
                        let (status, body) = match body {
                            Some(b) => ("200 OK", b),
                            None => ("404 Not Found", Vec::new()),
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = conn.write_all(head.as_bytes()).await;
                        let _ = conn.write_all(&body).await;
                        let _ = conn.shutdown().await;
                    });
                }
            });
            Self { objects, addr }
        }

        fn put(&self, bytes: &[u8]) -> String {
            let d = digest(bytes);
            self.objects
                .lock()
                .unwrap()
                .insert(d.clone(), bytes.to_vec());
            d
        }

        /// Publish a one-layer image holding `layer`; its reference.
        fn image(&self, layer: &[u8]) -> String {
            self.put(b"{}");
            self.put(layer);
            let manifest = serde_json::to_vec(&json!({
                "schemaVersion": 2,
                "mediaType": OCI_MANIFEST,
                "config": {"mediaType": "application/vnd.oci.empty.v1+json", "digest": digest(b"{}"), "size": 2},
                "layers": [{"mediaType": OCI_LAYER_TAR, "digest": digest(layer), "size": layer.len()}],
            }))
            .unwrap();
            format!("{}/enclave/app@{}", self.addr, self.put(&manifest))
        }

        fn client(&self) -> Client {
            Client::new(
                banlieue_oci::tls::http_client(None).unwrap(),
                Credentials::anonymous(),
                true,
            )
        }
    }

    // ---------------------------------------------------------------- fixtures

    /// A minimal EIF: kernel, cmdline, two ramdisks, with `flags`.
    fn eif(flags: u16) -> Vec<u8> {
        let sections: [(u16, &[u8]); 4] = [
            (1, b"kernel"),
            (2, b"cmdline"),
            (3, b"bootstrap"),
            (3, b"application"),
        ];
        let mut out = vec![0u8; crate::eif::EIF_HEADER_LEN];
        out[..4].copy_from_slice(crate::eif::EIF_MAGIC);
        out[6..8].copy_from_slice(&flags.to_be_bytes());
        out[26..28].copy_from_slice(&(sections.len() as u16).to_be_bytes());
        let mut offset = crate::eif::EIF_HEADER_LEN as u64;
        let mut body = Vec::new();
        for (i, (kind, data)) in sections.iter().enumerate() {
            out[28 + 8 * i..36 + 8 * i].copy_from_slice(&offset.to_be_bytes());
            out[284 + 8 * i..292 + 8 * i].copy_from_slice(&(data.len() as u64).to_be_bytes());
            body.extend_from_slice(&kind.to_be_bytes());
            body.extend_from_slice(&[0, 0]);
            body.extend_from_slice(&(data.len() as u64).to_be_bytes());
            body.extend_from_slice(data);
            offset += crate::eif::SECTION_HEADER_LEN as u64 + data.len() as u64;
        }
        out.extend(body);
        out
    }

    fn tar_header(name: &str, typeflag: u8, size: usize) -> [u8; TAR_BLOCK] {
        let mut h = [0u8; TAR_BLOCK];
        h[..name.len()].copy_from_slice(name.as_bytes());
        let mode: &[u8; 8] = if typeflag == b'5' {
            b"0000755\0"
        } else {
            b"0000644\0"
        };
        h[100..108].copy_from_slice(mode);
        h[108..116].copy_from_slice(b"0000000\0");
        h[116..124].copy_from_slice(b"0000000\0");
        h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
        h[156] = typeflag;
        h[257..265].copy_from_slice(b"ustar\x0000");
        h[148..156].fill(b' ');
        let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    fn tar(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, typeflag, data) in entries {
            out.extend(tar_header(name, *typeflag, data.len()));
            out.extend_from_slice(data);
            out.extend(std::iter::repeat_n(
                0u8,
                (TAR_BLOCK - data.len() % TAR_BLOCK) % TAR_BLOCK,
            ));
        }
        out.extend([0u8; 2 * TAR_BLOCK]);
        out
    }

    fn spec(classes: &[&str], enclave_image: Option<&str>) -> VMImageSpec {
        let sources: Vec<_> = classes
            .iter()
            .map(|c| json!({"providerClass": c, "kind": "Url", "ref": "kairos", "importFrom": "oci://bar.foo.io/kairos:v1"}))
            .collect();
        let mut v = json!({
            "osFamily": "linux",
            "osDistribution": "kairos",
            "osVersion": "1",
            "architecture": "amd64",
            "sources": sources,
        });
        if let Some(e) = enclave_image {
            v["enclaveImage"] = json!(e);
        }
        serde_json::from_value(v).unwrap()
    }

    fn measurements(image: &str) -> EnclaveMeasurements {
        EnclaveMeasurements {
            image: image.to_string(),
            pcr0: "0".repeat(96),
            pcr1: "1".repeat(96),
            pcr2: "2".repeat(96),
            pcr8: None,
            eif_sha256: "e".repeat(64),
        }
    }

    const IMAGE: &str = "registry.internal:5000/enclave/app@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    // ---------------------------------------------------------------- pure

    #[test]
    fn only_an_ec2_build_carries_the_enclave_image() {
        let with = spec(&["ec2"], Some(IMAGE));
        assert_eq!(enclave_image_to_build(CloudGuests::EC2, &with), Some(IMAGE));
        assert_eq!(enclave_image_to_build(CloudGuests::AZURE, &with), None);
        assert_eq!(enclave_image_to_build(CloudGuests::NONE, &with), None);
        let without = spec(&["ec2"], None);
        assert_eq!(enclave_image_to_build(CloudGuests::EC2, &without), None);
    }

    #[test]
    fn recorded_measurements_are_reused_only_for_the_same_reference() {
        let status = VMImageStatus {
            enclave_measurements: Some(measurements(IMAGE)),
            ..VMImageStatus::default()
        };
        assert_eq!(
            recorded_measurements(Some(&status), IMAGE),
            Some(measurements(IMAGE))
        );
        let other = IMAGE.replace("@sha256:a", "@sha256:b");
        assert_eq!(recorded_measurements(Some(&status), &other), None);
        assert_eq!(recorded_measurements(None, IMAGE), None);
        assert_eq!(
            recorded_measurements(Some(&VMImageStatus::default()), IMAGE),
            None
        );
    }

    #[test]
    fn malformed_recorded_measurements_are_not_reused() {
        let mut bad = measurements(IMAGE);
        bad.pcr0 = "short".into();
        let status = VMImageStatus {
            enclave_measurements: Some(bad),
            ..VMImageStatus::default()
        };
        assert_eq!(recorded_measurements(Some(&status), IMAGE), None);
    }

    #[test]
    fn pull_failures_sort_into_refusals_and_outages() {
        use banlieue_oci::Error as E;
        for refused in [
            E::Reference("x".into()),
            E::Manifest("x".into()),
            E::Layer("x".into()),
            E::DigestMismatch {
                expected: "a".into(),
                actual: "b".into(),
            },
        ] {
            assert_eq!(
                classify(&refused).reason(),
                REASON_ENCLAVE_IMAGE_REFUSED,
                "{refused}"
            );
        }
        for outage in [
            E::Registry {
                status: 503,
                url: "u".into(),
                body: String::new(),
            },
            E::Auth("x".into()),
            E::Tls("x".into()),
            E::Io(std::io::Error::other("x")),
        ] {
            let sorted = classify(&outage);
            assert_eq!(
                sorted.reason(),
                REASON_ENCLAVE_IMAGE_UNAVAILABLE,
                "{outage}"
            );
            assert!(sorted.is_transient());
        }
    }

    #[test]
    fn a_refusal_fails_the_build_and_an_outage_leaves_it_pending() {
        let refused = enclave_image_refused_status(
            "img-build",
            BuildArtifactKind::CloudImage,
            IMAGE,
            &EnclaveImageError::Refused("an image index is not accepted".into()),
        );
        assert_eq!(refused.phase, BuildArtifactPhase::Failed);
        assert_eq!(
            refused.reason.as_deref(),
            Some(REASON_ENCLAVE_IMAGE_REFUSED)
        );
        let message = refused.message.unwrap();
        assert!(
            message.contains(IMAGE) && message.contains("image index"),
            "{message}"
        );
        assert_eq!(refused.os_artifact_ref, "img-build");

        let pending = enclave_image_refused_status(
            "img-build",
            BuildArtifactKind::CloudImage,
            IMAGE,
            &EnclaveImageError::Unavailable("registry 503".into()),
        );
        assert_eq!(pending.phase, BuildArtifactPhase::Pending);
        assert_eq!(
            pending.reason.as_deref(),
            Some(REASON_ENCLAVE_IMAGE_UNAVAILABLE)
        );
    }

    #[test]
    fn the_constants_are_the_adr_s() {
        assert_eq!(EIF_PATH_IN_IMAGE, "usr/share/banlieue/enclave/enclave.eif");
        assert_eq!(MAX_EIF_BYTES, 1 << 31);
    }

    // ---------------------------------------------------------------- pull and measure

    #[tokio::test]
    async fn a_good_image_is_measured_into_the_status_record() {
        let registry = Registry::start().await;
        let file = eif(0);
        let reference = registry.image(&tar(&[
            ("usr/", b'5', b""),
            (EIF_PATH_IN_IMAGE, b'0', &file),
        ]));
        let m = measure_with(&registry.client(), &reference, &Architecture::Amd64)
            .await
            .unwrap();
        let expected = crate::eif::measure(&file[..]).unwrap();
        assert_eq!(m.image, reference);
        assert_eq!(m.pcr0, expected.pcr0);
        assert_eq!(m.pcr1, expected.pcr1);
        assert_eq!(m.pcr2, expected.pcr2);
        assert_eq!(m.pcr8, None);
        assert_eq!(
            m.eif_sha256,
            banlieue_oci::manifest::hex(&Sha256::digest(&file))
        );
    }

    #[tokio::test]
    async fn an_eif_for_another_architecture_is_refused() {
        let registry = Registry::start().await;
        let reference = registry.image(&tar(&[(EIF_PATH_IN_IMAGE, b'0', &eif(ARM64_FLAG))]));
        let err = measure_with(&registry.client(), &reference, &Architecture::Amd64)
            .await
            .unwrap_err();
        assert_eq!(err.reason(), REASON_ENCLAVE_IMAGE_REFUSED);
        assert!(format!("{err:?}").contains("aarch64"), "{err:?}");
    }

    #[tokio::test]
    async fn a_layer_with_a_symlink_is_refused() {
        let registry = Registry::start().await;
        let reference = registry.image(&tar(&[
            ("usr/bin/sh", b'2', b""),
            (EIF_PATH_IN_IMAGE, b'0', &eif(0)),
        ]));
        let err = measure_with(&registry.client(), &reference, &Architecture::Amd64)
            .await
            .unwrap_err();
        assert_eq!(err.reason(), REASON_ENCLAVE_IMAGE_REFUSED);
        assert!(format!("{err:?}").contains("symlink"), "{err:?}");
    }

    #[tokio::test]
    async fn a_file_that_is_not_an_eif_is_refused() {
        let registry = Registry::start().await;
        let reference = registry.image(&tar(&[(EIF_PATH_IN_IMAGE, b'0', b"#!/bin/sh\n")]));
        let err = measure_with(&registry.client(), &reference, &Architecture::Amd64)
            .await
            .unwrap_err();
        assert_eq!(err.reason(), REASON_ENCLAVE_IMAGE_REFUSED);
        assert!(format!("{err:?}").contains("not a valid EIF"), "{err:?}");
    }

    #[tokio::test]
    async fn an_index_is_refused() {
        let registry = Registry::start().await;
        let index = serde_json::to_vec(
            &json!({"schemaVersion": 2, "mediaType": OCI_INDEX, "manifests": []}),
        )
        .unwrap();
        let reference = format!("{}/enclave/app@{}", registry.addr, registry.put(&index));
        let err = measure_with(&registry.client(), &reference, &Architecture::Amd64)
            .await
            .unwrap_err();
        assert_eq!(err.reason(), REASON_ENCLAVE_IMAGE_REFUSED);
    }

    #[tokio::test]
    async fn a_missing_image_is_unavailable_and_retried() {
        let registry = Registry::start().await;
        let reference = format!("{}/enclave/app@sha256:{}", registry.addr, "c".repeat(64));
        let err = measure_with(&registry.client(), &reference, &Architecture::Amd64)
            .await
            .unwrap_err();
        assert_eq!(err.reason(), REASON_ENCLAVE_IMAGE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn a_reference_without_a_registry_host_is_refused() {
        let err = measure_with(
            &Client::new(
                banlieue_oci::tls::http_client(None).unwrap(),
                Credentials::anonymous(),
                true,
            ),
            &format!("enclave@sha256:{}", "d".repeat(64)),
            &Architecture::Amd64,
        )
        .await
        .unwrap_err();
        assert_eq!(err.reason(), REASON_ENCLAVE_IMAGE_REFUSED);
    }

    /// The image builder accepts the EIF at the path the guest opens it from:
    /// the two crates share no code, so a drift would build an image whose
    /// enclave never starts (`EifMissing`).
    #[test]
    fn the_eif_path_is_where_the_guest_opens_it() {
        assert_eq!(
            format!("/{EIF_PATH_IN_IMAGE}"),
            banlieue_guest_ec2::launch::EIF_PATH
        );
    }
}
