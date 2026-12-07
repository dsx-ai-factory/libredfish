// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: MIT

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use tokio_rustls::{rustls, TlsAcceptor};

use crate::standard::{next_page, RedfishStandard};
use crate::{Endpoint, RedfishClientPool, RedfishError};

const NEXT_LINK: &str = "Members@odata.nextLink";

/// Starts a TLS peer that answers the given GET requests, in order, and then stops.
async fn paged_client(pages: Vec<(&'static str, Value)>) -> (RedfishStandard, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let cert = CertificateDer::from_pem_slice(include_bytes!("../tests/cert.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_slice(include_bytes!("../tests/key.pem")).unwrap();
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .unwrap();
    let tls = TlsAcceptor::from(Arc::new(config));
    let task = tokio::spawn(async move {
        for (api, body) in pages {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = tls.accept(stream).await.unwrap();
            let mut request: Vec<u8> = Vec::new();
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut buffer = [0u8; 4096];
                let n = stream.read(&mut buffer).await.unwrap();
                assert_ne!(n, 0);
                request.extend_from_slice(&buffer[..n]);
            }
            let request = String::from_utf8_lossy(&request);
            let expected = format!("GET /redfish/v1/{api} HTTP/1.1");
            assert_eq!(request.lines().next(), Some(expected.as_str()));
            let response = body.to_string();
            let headers = format!("HTTP/1.1 200 Response\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", response.len());
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    let pool = RedfishClientPool::builder()
        .danger_accept_invalid_certs()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let standard = pool
        .create_standard_client(Endpoint {
            host: "127.0.0.1".into(),
            port: Some(port),
            ..Default::default()
        })
        .unwrap();
    (*standard, task)
}

/// Waits until the TLS peer has answered every expected request, surfacing its panics.
async fn finish(server: JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("TLS peer sees every expected request")
        .expect("TLS peer answers every request");
}

/// Builds one page of a chassis collection, linked to `next` when there is one.
fn chassis_page(ids: &[&str], next: Option<&str>) -> Value {
    let members: Vec<Value> = ids
        .iter()
        .map(|id| json!({"@odata.id": format!("/redfish/v1/Chassis/{id}")}))
        .collect();
    let mut page = json!({"Members": members});
    if let Some(next) = next {
        page[NEXT_LINK] = json!(next);
    }
    page
}

/// Resolves `link` as the next link of a page read from `Chassis`.
fn resolve(link: Value) -> Result<Option<String>, RedfishError> {
    resolve_from("Chassis", link)
}

/// Resolves `link` as the next link of a page read from `page`.
fn resolve_from(page: &str, link: Value) -> Result<Option<String>, RedfishError> {
    let body = HashMap::from([(NEXT_LINK.to_string(), link)]);
    next_page(page, &body)
}

/// A collection split into pages returns the members of every page, in order.
#[tokio::test]
async fn get_members_follows_next_link() {
    let first = chassis_page(&["A", "B"], Some("/redfish/v1/Chassis?$skip=2"));
    let last = chassis_page(&["C"], None);
    let pages = vec![("Chassis/", first), ("Chassis?$skip=2", last)];
    let (standard, server) = paged_client(pages).await;
    let members = standard.get_members("Chassis/").await;
    finish(server).await;
    assert_eq!(members.unwrap(), ["A", "B", "C"]);
}

/// A next link that names another host is read from the BMC the collection came from.
#[tokio::test]
async fn get_members_reads_next_link_from_same_bmc() {
    let link = "https://other.invalid/redfish/v1/Chassis?$skip=1";
    let first = chassis_page(&["A"], Some(link));
    let last = chassis_page(&["B"], None);
    let pages = vec![("Chassis/", first), ("Chassis?$skip=1", last)];
    let (standard, server) = paged_client(pages).await;
    let members = standard.get_members("Chassis/").await;
    finish(server).await;
    assert_eq!(members.unwrap(), ["A", "B"]);
}

/// A next link that leads back to a page already read fails the read instead of looping.
#[tokio::test]
async fn get_members_rejects_repeated_page() {
    let first = chassis_page(&["A"], Some("/redfish/v1/Chassis?$skip=1"));
    let again = chassis_page(&["B"], Some("/redfish/v1/Chassis?$skip=1"));
    let pages = vec![("Chassis/", first), ("Chassis?$skip=1", again)];
    let (standard, server) = paged_client(pages).await;
    let members = standard.get_members("Chassis/").await;
    finish(server).await;
    let error = members.unwrap_err().to_string();
    assert!(error.contains("repeats page"), "{error}");
}

/// A next link back to the first page fails the read even when it drops the trailing slash.
#[tokio::test]
async fn get_members_rejects_first_page_without_trailing_slash() {
    let first = chassis_page(&["A"], Some("/redfish/v1/Chassis"));
    let (standard, server) = paged_client(vec![("Chassis/", first)]).await;
    let members = standard.get_members("Chassis/").await;
    finish(server).await;
    let error = members.unwrap_err().to_string();
    assert!(error.contains("repeats page"), "{error}");
}

/// Absolute, full and relative next links all resolve to an API path with its query.
#[test]
fn next_page_keeps_path_and_query() {
    let links = [
        "/redfish/v1/Chassis?$skip=50",
        "https://other.invalid/redfish/v1/Chassis?$skip=50",
        "Chassis?$skip=50",
        "?$skip=50",
    ];
    for link in links {
        let next = resolve(json!(link)).unwrap();
        assert_eq!(next.as_deref(), Some("Chassis?$skip=50"), "{link}");
    }
}

/// Next links of a page read with a trailing slash, as `get_chassis_all` reads it.
#[test]
fn next_page_resolves_from_page_with_trailing_slash() {
    let links = [
        ("/redfish/v1/Chassis?$skip=50", "Chassis?$skip=50"),
        ("https://other.invalid/redfish/v1/Chassis?$skip=50", "Chassis?$skip=50"),
        ("?$skip=50", "Chassis/?$skip=50"),
    ];
    for (link, expected) in links {
        let next = resolve_from("Chassis/", json!(link)).unwrap();
        assert_eq!(next.as_deref(), Some(expected), "{link}");
    }
}

/// A missing, null or empty next link ends the collection.
#[test]
fn next_page_is_none_on_last_page() {
    assert_eq!(next_page("Chassis", &HashMap::new()).unwrap(), None);
    assert_eq!(resolve(Value::Null).unwrap(), None);
    assert_eq!(resolve(json!("")).unwrap(), None);
}

/// A next link outside the service root, or of the wrong JSON type, is an error.
#[test]
fn next_page_rejects_bad_links() {
    let outside = resolve(json!("/other/Chassis?$skip=50"));
    assert!(matches!(outside, Err(RedfishError::GenericError { .. })));
    let number = resolve(json!(50));
    assert!(matches!(number, Err(RedfishError::InvalidKeyType { .. })));
}
