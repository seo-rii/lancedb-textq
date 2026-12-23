//! Requests to services that the operator configures. Their addresses and credentials
//! never appear in an error or a log entry.
use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use anyhow::{anyhow, ensure};
use reqwest::{Client, Url, header::HeaderMap, redirect::Policy};

/// Check an address that receives credentials. Errors call it by the given name.
pub(crate) fn endpoint(name: &str, url: &str) -> anyhow::Result<Url> {
    let url = Url::parse(url).map_err(|_| anyhow!("invalid {name}"))?;
    let host = url.host_str().unwrap_or_default();
    let loopback = matches!(host, "localhost" | "[::1]")
        || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback());
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "{name} requires HTTPS or loopback HTTP"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "{name} must omit credentials, query and fragment"
    );
    Ok(url)
}

pub(crate) fn client(headers: HeaderMap, timeout: Duration) -> reqwest::Result<Client> {
    // LanceDB brings both ring and AWS-LC. Respect any existing provider.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        // Keep localhost on loopback even with a custom resolver.
        .resolve_to_addrs(
            "localhost",
            &[
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
            ],
        )
        .default_headers(headers)
        .timeout(timeout)
        .build()
}
