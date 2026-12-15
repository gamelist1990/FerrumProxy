//! Only the explicitly selected HTTP origin gets a transport-derived identity.
use crate::config::{Protocol, ProxyConfig, ProxyTarget};
use anyhow::{ensure, Context, Result};
use http::{HeaderMap, HeaderValue};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::sync::Notify;

fn endpoint(target: &ProxyTarget) -> Option<SocketAddr> {
    let host = target
        .host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&target.host);
    let ip = host.parse::<IpAddr>().ok()?.to_canonical();
    Some(SocketAddr::new(ip, target.tcp?))
}

/// A legacy mapping is a raw TCP splice after the first request. It must never
/// share a trusted origin. Carry the resulting set into each listener so a
/// legacy DNS alias cannot hit a reserved endpoint after resolution either.
pub fn validate(config: &ProxyConfig) -> Result<HashSet<SocketAddr>> {
    let mut protected = HashSet::new();
    for rule in &config.listeners {
        for m in rule
            .http_mappings
            .iter()
            .filter(|m| m.overwrite_x_forwarded_for)
        {
            ensure!(
                rule.tcp.is_some() && m.hostname.is_some() && !rule.haproxy && rule.uses_raknet_udp(),
                "overwriteXForwardedFor requires an exact HTTP hostname, TCP, haproxy: false and no NetherNet"
            );
            ensure!(
                !m.origins().is_empty()
                    && rule
                        .http_mappings
                        .iter()
                        .filter(|other| { other.hostname == m.hostname && other.path == m.path })
                        .count()
                        == 1,
                "overwriteXForwardedFor requires an unambiguous route with an explicit origin"
            );
            for target in m.origins() {
                let addr = endpoint(target)
                    .context("overwriteXForwardedFor requires a literal IP and TCP port")?;
                ensure!(
                    target.url_protocol.is_none()
                        && target.host.parse::<IpAddr>().is_ok()
                        && addr.port() != 0
                        && !addr.ip().is_unspecified()
                        && !addr.ip().is_multicast(),
                    "overwriteXForwardedFor requires a direct HTTP origin, not a URL or unspecified address"
                );
                protected.insert(addr);
            }
        }
    }
    if !protected.is_empty() {
        for rule in &config.listeners {
            let fallback = rule.targets_for(Protocol::Tcp);
            let raw = rule
                .http_mappings
                .iter()
                .filter(|m| !m.overwrite_x_forwarded_for)
                .flat_map(|m| m.origins())
                .chain(fallback.iter());
            ensure!(
                !raw.filter_map(endpoint)
                    .any(|addr| protected.contains(&addr)),
                "an overwriteXForwardedFor endpoint is also reachable through an unprotected route"
            );
        }
    }
    Ok(protected)
}

/// HeaderMap normalizes header case; remove() deletes every value. Ignore
/// underscore aliases as well, since some downstream stacks fold them.
pub fn overwrite_identity(headers: &mut HeaderMap, peer: SocketAddr) -> Result<()> {
    // A caller must supply the accepted transport address. There is deliberately
    // no header-based fallback when the address is unknown.
    let source = peer.ip().to_canonical();
    ensure!(
        peer.port() != 0
            && !source.is_unspecified()
            && !source.is_multicast()
            && !matches!(source, IpAddr::V4(ip) if ip.is_broadcast()),
        "missing or invalid transport peer"
    );
    let names: Vec<_> = headers
        .keys()
        .filter(|key| {
            let normalized;
            let name = if key.as_str().contains('_') {
                normalized = key.as_str().replace('_', "-");
                normalized.as_str()
            } else {
                key.as_str()
            };
            name.starts_with("x-forwarded-")
                || matches!(
                    name,
                    "forwarded"
                        | "forwarded-for"
                        | "x-forwarded"
                        | "x-originating-ip"
                        | "x-real-ip"
                        | "true-client-ip"
                        | "cf-connecting-ip"
                        | "cf-connecting-ipv6"
                        | "x-client-ip"
                        | "client-ip"
                        | "x-cluster-client-ip"
                        | "fastly-client-ip"
                        | "x-original-forwarded-for"
                        | "x-envoy-external-address"
                )
        })
        .cloned()
        .collect();
    for name in names {
        headers.remove(name);
    }
    headers.insert(
        "x-forwarded-for",
        HeaderValue::from_str(&source.to_string())?,
    );
    Ok(())
}

// Response headers normally arrive only after the request body. Limit inactivity,
// not the total upload duration, so low-bandwidth clients can keep streaming.
pub(crate) async fn wait_while_upload_active<F: std::future::Future>(
    response: F,
    activity: &Notify,
    idle: Duration,
) -> Result<F::Output> {
    tokio::pin!(response);
    loop {
        tokio::select! {
            result = &mut response => return Ok(result),
            _ = activity.notified() => {},
            _ = tokio::time::sleep(idle) => anyhow::bail!("HTTP origin inactive"),
        }
    }
}

pub(crate) fn strip_hop_headers(headers: &mut HeaderMap) {
    let named: Vec<String> = headers
        .get_all("connection")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(',').map(|v| v.trim().to_owned()))
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "transfer-encoding",
        "upgrade",
        "te",
        "trailer",
        "proxy-authenticate",
        "proxy-authorization",
    ] {
        headers.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_peer_replaces_all_forwarding_identity_and_preserves_app_headers() {
        for (peer, ip) in [
            ("192.0.2.12:49999", "192.0.2.12"),
            ("[::ffff:192.0.2.12]:49999", "192.0.2.12"),
            ("[2001:db8:0:0::1]:443", "2001:db8::1"),
        ] {
            let mut headers = HeaderMap::new();
            for key in [
                "X-Forwarded-For",
                "x-forwarded-for",
                "X_FORWARDED_FOR",
                "x-real-ip",
                "Forwarded",
                "x-forwarded-host",
                "cf-connecting-ip",
            ] {
                headers.append(
                    http::HeaderName::from_bytes(key.as_bytes()).unwrap(),
                    HeaderValue::from_static("192.0.2.3, 192.0.2.4"),
                );
            }
            for key in [
                "host",
                "origin",
                "referer",
                "authorization",
                "cookie",
                "range",
            ] {
                headers.insert(key, HeaderValue::from_static("unchanged"));
            }
            overwrite_identity(&mut headers, peer.parse().unwrap()).unwrap();
            assert_eq!(headers.len(), 7);
            assert_eq!(headers.get_all("x-forwarded-for").iter().count(), 1);
            assert_eq!(headers["x-forwarded-for"], ip);
            for key in [
                "host",
                "origin",
                "referer",
                "authorization",
                "cookie",
                "range",
            ] {
                assert_eq!(headers[key], "unchanged");
            }
        }
    }

    #[test]
    fn invalid_peer_does_not_fall_back_to_a_client_header() {
        for peer in [
            "0.0.0.0:443",
            "[::]:443",
            "[::ffff:0.0.0.0]:443",
            "127.0.0.1:0",
            "224.0.0.1:443",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.3"));
            assert!(overwrite_identity(&mut headers, peer.parse().unwrap()).is_err());
        }
    }

    #[test]
    fn only_explicit_dedicated_http_origins_can_opt_in() {
        let yaml = "listeners:
  - tcp: 443
    haproxy: false
    targets: [{host: 127.0.0.1, tcp: 9001}]
    httpMappings:
      - {hostname: site.example, path: /, overwriteXForwardedFor: true, target: {host: 127.0.0.1, tcp: 9000}}
      - {hostname: site.example, path: /docs, target: {host: 127.0.0.1, tcp: 9002}}
      - {hostname: api.example, path: /, target: {host: 127.0.0.1, tcp: 9003}}
";
        let cfg: ProxyConfig = serde_yaml::from_str(yaml).unwrap();
        validate(&cfg).unwrap();
        let mappings = &cfg.listeners[0].http_mappings;
        assert!(mappings[0].overwrite_x_forwarded_for);
        assert!(!mappings[1].overwrite_x_forwarded_for);
        assert!(!mappings[2].overwrite_x_forwarded_for);
        assert_eq!(
            serde_yaml::to_string(&cfg)
                .unwrap()
                .matches("overwriteXForwardedFor:")
                .count(),
            1
        );
        for invalid in [
            yaml.replace("haproxy: false", "haproxy: true"),
            yaml.replace("hostname: site.example, path: /,", "path: /,"),
            yaml.replace("tcp: 9001", "tcp: 9000"),
            yaml.replace("tcp: 9003", "tcp: 9000"),
            yaml.replace("path: /docs", "path: /"),
            yaml.replace("127.0.0.1, tcp: 9000", "localhost, tcp: 9000"),
            yaml.replace("tcp: 9000", "udp: 9000"),
            yaml.replace("tcp: 9000", "tcp: 0"),
        ] {
            assert!(
                validate(&serde_yaml::from_str(&invalid).unwrap()).is_err(),
                "{invalid}"
            );
        }
    }
}
