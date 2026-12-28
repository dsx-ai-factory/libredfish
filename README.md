# libredfish

> [!WARNING]
> **`libredfish` is deprecated**
>
> NICo v2.5 deprecates `libredfish` but retains it as the supported default. On NICo `main` and starting with v2.6, the [BMC Driver Platform](https://docs.nvidia.com/infra-controller/documentation/architecture/redfish/bmc-driver-platform), built on [nv-redfish](https://github.com/dsx-ai-factory/nv-redfish), is the default.
>
> NICo will remove `libredfish` once the migration is complete.
>
> Please submit new features, hardware support, and bug fixes to [NICo's BMC drivers](https://github.com/dsx-ai-factory/infra-controller/tree/main/crates/bmc-drivers) or [nv-redfish](https://github.com/dsx-ai-factory/nv-redfish), as appropriate. If a supported NICo release needs a `libredfish` fix, please name the affected release in your PR so we can review it for backporting.
>
> [Developer guide](https://docs.nvidia.com/infra-controller/documentation/reference/development/adding-support-for-new-hardware) · [Migration tracker](https://github.com/dsx-ai-factory/infra-controller/issues/5925)

Native Rust redfish library for https://redfish.dmtf.org/

## TLS policy for a pool

Use `RedfishClientPool::builder().add_root_certificates(ca_pem)` to trust a
private CA. When pools need different TLS policies in one process, configure
each pool through `RedfishClientPool::from_http_client_builder`. The same
settings are used for both ordinary requests and firmware operations that
require the original reply. The latter disable redirects and transport retries.

The example configures TLS 1.3 with an explicit list of permitted key-exchange
groups. Supply the site's trusted roots and use the same rustls 0.23 version
as reqwest with the `aws_lc_rs` feature enabled.

```rust
use std::{sync::Arc, time::Duration};
use libredfish::{reqwest, RedfishClientPool};
use rustls::{crypto::{aws_lc_rs, SupportedKxGroup}, ClientConfig, RootCertStore};

fn tls_pool(
    roots: RootCertStore,
    groups: &[&'static dyn SupportedKxGroup],
) -> Result<RedfishClientPool, Box<dyn std::error::Error>> {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = groups.to_vec();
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

With `use rustls::crypto::aws_lc_rs::kx_group::{X25519, X25519MLKEM768};`,
choose the group list for each endpoint:

- `tls_pool(proxy_roots, &[X25519MLKEM768])?` requires hybrid key exchange.
- `tls_pool(site_roots, &[X25519MLKEM768, X25519])?` permits classical fallback.
- `tls_pool(bmc_roots, &[X25519])?` explicitly limits a TLS 1.3 BMC to X25519.

The ordinary builder follows the active provider's group defaults. For a
TLS 1.2-only BMC, return a client builder that permits TLS 1.2. The example uses
server authentication. Configure a client certificate on the rustls client
config when the endpoint requires mutual TLS.
