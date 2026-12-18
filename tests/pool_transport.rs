// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: MIT

use std::{io, sync::Arc, time::Duration};

use libredfish::{reqwest, Endpoint, Redfish, RedfishClientPool, RedfishError};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_rustls::rustls::{
    self,
    crypto::{aws_lc_rs, CryptoProvider, SupportedKxGroup},
    pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer},
};
use tokio_rustls::TlsAcceptor;

fn certificate() -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(include_bytes!("cert.pem")).unwrap()
}

fn provider(groups: &[&'static dyn SupportedKxGroup]) -> Arc<CryptoProvider> {
    Arc::new(CryptoProvider {
        kx_groups: groups.to_vec(),
        ..aws_lc_rs::default_provider()
    })
}

fn pool(
    groups: &[&'static dyn SupportedKxGroup],
    roots: rustls::RootCertStore,
) -> RedfishClientPool {
    let tls = rustls::ClientConfig::builder_with_provider(provider(groups))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    RedfishClientPool::from_http_client_builder(|| {
        reqwest::Client::builder()
            .use_preconfigured_tls(tls.clone())
            .https_only(true)
            .no_proxy()
            .timeout(Duration::from_secs(5))
    })
    .unwrap()
}

// Observe the negotiated group or the TLS handshake error on the peer side.
async fn read_root(
    pool: &RedfishClientPool,
    peer_groups: &[&'static dyn SupportedKxGroup],
    version: &'static rustls::SupportedProtocolVersion,
) -> (Result<String, RedfishError>, io::Result<rustls::NamedGroup>) {
    let key = PrivateKeyDer::from_pem_slice(include_bytes!("key.pem")).unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(provider(peer_groups))
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate()], key)
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = pool
        .create_standard_client(Endpoint {
            host: "127.0.0.1".into(),
            port: Some(listener.local_addr().unwrap().port()),
            ..Endpoint::default()
        })
        .unwrap();

    let server = async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut conn = TlsAcceptor::from(Arc::new(tls)).accept(tcp).await?;
        let group = conn
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .unwrap()
            .name();
        let mut headers = BufReader::new(&mut conn).lines();
        assert_eq!(
            headers.next_line().await.unwrap().as_deref(),
            Some("GET /redfish/v1/ HTTP/1.1")
        );
        while !headers.next_line().await.unwrap().unwrap().is_empty() {}
        let body = r##"{"@odata.id":"/redfish/v1/","@odata.type":"#ServiceRoot.v1_16_0.ServiceRoot","Id":"Root","RedfishVersion":"1.16.0"}"##;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        conn.write_all(reply.as_bytes()).await.unwrap();
        conn.shutdown().await.unwrap();
        Ok(group)
    };
    let (root, selected) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(client.get_service_root(), server)
    })
    .await
    .unwrap();
    (root.map(|v| v.redfish_version), selected)
}

#[tokio::test]
async fn pools_use_independent_tls_groups_and_trust() {
    use aws_lc_rs::kx_group::{X25519, X25519MLKEM768};

    let hybrid_only = &[X25519MLKEM768][..];
    let classical_only = &[X25519][..];
    let mixed = &[X25519MLKEM768, X25519][..];
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate()).unwrap();
    let hybrid = pool(hybrid_only, roots.clone());
    let classical = pool(classical_only, roots.clone());
    let compatible = pool(mixed, roots);
    let untrusted = pool(hybrid_only, rustls::RootCertStore::empty());

    for (client, peer, expected) in [
        (&hybrid, hybrid_only, X25519MLKEM768),
        (&classical, classical_only, X25519),
        (&hybrid, mixed, X25519MLKEM768),
        (&classical, mixed, X25519),
        (&compatible, mixed, X25519MLKEM768),
        (&compatible, hybrid_only, X25519MLKEM768),
        (&compatible, classical_only, X25519),
    ] {
        let (root, selected) = read_root(client, peer, &rustls::version::TLS13).await;
        assert_eq!(root.unwrap(), "1.16.0");
        assert_eq!(selected.unwrap(), expected.name());
    }
    let no_common_group =
        rustls::Error::PeerIncompatible(rustls::PeerIncompatible::NoKxGroupsInCommon);
    for (client, peer, expected) in [
        (&classical, hybrid_only, no_common_group.clone()),
        (&hybrid, classical_only, no_common_group),
        (
            &untrusted,
            hybrid_only,
            rustls::Error::AlertReceived(rustls::AlertDescription::UnknownCA),
        ),
    ] {
        let (result, selected) = read_root(client, peer, &rustls::version::TLS13).await;
        assert!(
            matches!(&result, Err(RedfishError::NetworkError { source, .. }) if source.is_connect()),
            "unexpected result for {expected:?}: {result:?}",
        );
        let error = selected.unwrap_err();
        assert_eq!(
            error
                .get_ref()
                .and_then(|e| e.downcast_ref::<rustls::Error>()),
            Some(&expected)
        );
    }
}

#[tokio::test]
async fn supplied_client_can_reach_a_tls12_only_peer() {
    let ca = reqwest::Certificate::from_pem(include_bytes!("cert.pem")).unwrap();
    let pool = RedfishClientPool::from_http_client_builder(|| {
        reqwest::Client::builder()
            .no_proxy()
            .https_only(true)
            .add_root_certificate(ca.clone())
    })
    .unwrap();
    let (root, group) = read_root(
        &pool,
        &[aws_lc_rs::kx_group::X25519],
        &rustls::version::TLS12,
    )
    .await;
    assert_eq!(root.unwrap(), "1.16.0");
    assert_eq!(group.unwrap(), rustls::NamedGroup::X25519);
}
