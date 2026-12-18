// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: MIT

use std::{sync::Arc, time::Duration};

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

fn provider(group: &'static dyn SupportedKxGroup) -> Arc<CryptoProvider> {
    Arc::new(CryptoProvider {
        kx_groups: vec![group],
        ..aws_lc_rs::default_provider()
    })
}

fn pool(group: &'static dyn SupportedKxGroup, roots: rustls::RootCertStore) -> RedfishClientPool {
    let tls = rustls::ClientConfig::builder_with_provider(provider(group))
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

// A fresh connection to a peer that accepts just one TLS group. The server
// reports the selected group after responding to the standard service-root GET.
async fn read_root(
    pool: &RedfishClientPool,
    peer_group: &'static dyn SupportedKxGroup,
) -> (Result<String, RedfishError>, Option<rustls::NamedGroup>) {
    let key = PrivateKeyDer::from_pem_slice(include_bytes!("key.pem")).unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(provider(peer_group))
        .with_protocol_versions(&[&rustls::version::TLS13])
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
        let mut conn = TlsAcceptor::from(Arc::new(tls)).accept(tcp).await.ok()?;
        let group = conn.get_ref().1.negotiated_key_exchange_group()?.name();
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
        Some(group)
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

    let mut roots = rustls::RootCertStore::empty();
    roots.add(certificate()).unwrap();
    let hybrid = pool(X25519MLKEM768, roots.clone());
    let classical = pool(X25519, roots);
    let untrusted = pool(X25519MLKEM768, rustls::RootCertStore::empty());

    for (client, group) in [(&hybrid, X25519MLKEM768), (&classical, X25519)] {
        let (root, selected) = read_root(client, group).await;
        assert_eq!(root.unwrap(), "1.16.0");
        assert_eq!(selected, Some(group.name()));
    }
    for (client, group) in [
        (&classical, X25519MLKEM768),
        (&hybrid, X25519),
        (&untrusted, X25519MLKEM768),
    ] {
        let (result, selected) = read_root(client, group).await;
        assert!(
            matches!(&result, Err(RedfishError::NetworkError { source, .. }) if source.is_connect()),
            "unexpected result for {:?}: {result:?}",
            group.name(),
        );
        assert_eq!(selected, None);
    }
}
