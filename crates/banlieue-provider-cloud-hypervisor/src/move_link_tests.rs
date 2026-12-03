// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::move_link`] (ADR-0127 Decision 10): both ends over an in-memory
//! stream.

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls::pki_types::ServerName;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    use super::super::*;

    /// Runs a handshake between a destination (server) and a source (client) and returns
    /// whether both ends completed it.
    async fn handshake(
        server: rustls::ServerConfig,
        client: rustls::ClientConfig,
    ) -> Result<(), String> {
        let (a, b) = duplex(64 * 1024);
        let acceptor = TlsAcceptor::from(Arc::new(server));
        let connector = TlsConnector::from(Arc::new(client));
        let server = tokio::spawn(async move {
            let mut s = acceptor.accept(a).await.map_err(|e| e.to_string())?;
            let mut buf = [0u8; 5];
            s.read_exact(&mut buf).await.map_err(|e| e.to_string())?;
            s.write_all(b"pong!").await.map_err(|e| e.to_string())?;
            s.flush().await.map_err(|e| e.to_string())?;
            Ok::<_, String>(buf)
        });
        let name = ServerName::try_from(PEER_NAME).unwrap();
        let mut c = connector
            .connect(name, b)
            .await
            .map_err(|e| e.to_string())?;
        let (_, conn) = c.get_ref();
        assert_eq!(
            conn.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3)
        );
        assert_eq!(
            conn.negotiated_key_exchange_group().map(|g| g.name()),
            Some(rustls::NamedGroup::X25519MLKEM768)
        );
        c.write_all(b"ping!").await.map_err(|e| e.to_string())?;
        let mut buf = [0u8; 5];
        c.read_exact(&mut buf).await.map_err(|e| e.to_string())?;
        assert_eq!(&buf, b"pong!");
        let got = server.await.unwrap()?;
        assert_eq!(&got, b"ping!");
        Ok(())
    }

    fn pair() -> (MoveKey, MoveKey) {
        (
            MoveKey::generate("move-src").unwrap(),
            MoveKey::generate("move-dst").unwrap(),
        )
    }

    #[tokio::test]
    async fn two_hosts_pinned_to_each_other_connect_over_ml_kem_and_tls_1_3() {
        let (src, dst) = pair();
        let server = server_config(&dst, src.certificate_pem()).unwrap();
        let client = client_config(&src, dst.certificate_pem()).unwrap();
        handshake(server, client).await.unwrap();
    }

    #[tokio::test]
    async fn a_destination_that_is_not_the_pinned_one_is_refused() {
        let (src, dst) = pair();
        let impostor = MoveKey::generate("move-dst").unwrap();
        let server = server_config(&impostor, src.certificate_pem()).unwrap();
        let client = client_config(&src, dst.certificate_pem()).unwrap();
        assert!(handshake(server, client).await.is_err());
    }

    #[tokio::test]
    async fn a_source_that_is_not_the_pinned_one_is_refused() {
        let (src, dst) = pair();
        let impostor = MoveKey::generate("move-src").unwrap();
        let server = server_config(&dst, src.certificate_pem()).unwrap();
        let client = client_config(&impostor, dst.certificate_pem()).unwrap();
        assert!(handshake(server, client).await.is_err());
    }

    #[tokio::test]
    async fn a_peer_without_ml_kem_is_refused() {
        let (src, dst) = pair();
        let server = server_config(&dst, src.certificate_pem()).unwrap();
        // A client that offers only the classical group.
        let classical = rustls::crypto::CryptoProvider {
            kx_groups: vec![rustls::crypto::aws_lc_rs::kx_group::X25519],
            ..rustls::crypto::aws_lc_rs::default_provider()
        };
        let client = rustls::ClientConfig::builder_with_provider(Arc::new(classical))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(pinned_server(dst.certificate_pem()).unwrap())
            .with_client_auth_cert(vec![src.certificate_der()], src.private_key_der())
            .unwrap();
        assert!(handshake(server, client).await.is_err());
    }

    #[tokio::test]
    async fn a_peer_limited_to_tls_1_2_is_refused() {
        let (src, dst) = pair();
        let server = server_config(&dst, src.certificate_pem()).unwrap();
        let old = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS12])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(pinned_server(dst.certificate_pem()).unwrap())
        .with_client_auth_cert(vec![src.certificate_der()], src.private_key_der())
        .unwrap();
        assert!(handshake(server, old).await.is_err());
    }

    #[test]
    fn a_pin_that_is_not_one_certificate_is_refused() {
        let (src, _) = pair();
        assert!(server_config(&src, "not a certificate").is_err());
        assert!(client_config(&src, "").is_err());
        let two = format!("{}{}", src.certificate_pem(), src.certificate_pem());
        assert!(client_config(&src, &two).is_err());
    }

    #[test]
    fn a_move_key_never_shows_its_private_half() {
        let key = MoveKey::generate("move-src").unwrap();
        let shown = format!("{key:?}");
        assert!(!shown.contains("PRIVATE"), "{shown}");
        assert!(
            key.certificate_pem()
                .starts_with("-----BEGIN CERTIFICATE-----")
        );
    }
}
