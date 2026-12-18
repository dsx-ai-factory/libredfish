# libredfish
Native Rust redfish library for https://redfish.dmtf.org/

## TLS policy for a pool

Use `RedfishClientPool::builder().add_root_certificates(ca_pem)` to trust a
private CA. When pools need different TLS policies in one process, configure
each pool through `RedfishClientPool::from_http_client_builder`. The same
settings are used for both ordinary requests and firmware operations that
require the original reply. The latter disable redirects and transport retries.

For example, this pool requires TLS 1.3 and hybrid X25519MLKEM768 for a
management proxy. Supply the proxy's trusted roots and use the same rustls
0.23 version as reqwest with the `aws_lc_rs` feature enabled.

```rust
use std::{sync::Arc, time::Duration};
use libredfish::{reqwest, RedfishClientPool};
use rustls::{crypto::aws_lc_rs, ClientConfig, RootCertStore};

fn hybrid_pool(roots: RootCertStore) -> Result<RedfishClientPool, Box<dyn std::error::Error>> {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
    let tls = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(RedfishClientPool::from_http_client_builder(|| {
        reqwest::Client::builder()
            .use_preconfigured_tls(tls.clone())
            .https_only(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
    })?)
}
```

Older BMCs that require a classical key exchange can use a separate pool built
with `RedfishClientPool::builder()`. Each new connection uses its pool's policy.
