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
    let mut binary = HashSet::new();
    for rule in &config.listeners {
        for m in rule.http_mappings.iter().filter(|m| m.protects_identity()) {
            ensure!(
                !(m.send_proxy_v2 && m.overwrite_x_forwarded_for),
                "sendProxyV2 and overwriteXForwardedFor are mutually exclusive"
            );
            let mode = if m.send_proxy_v2 {
                "sendProxyV2"
            } else {
                "overwriteXForwardedFor"
            };
            ensure!(
                rule.tcp.is_some()
                    && m.hostname.is_some()
                    && !rule.haproxy
                    && rule.uses_raknet_udp(),
                "{mode} requires an exact HTTP hostname, TCP, haproxy: false and no NetherNet"
            );
            ensure!(
                !m.origins().is_empty()
                    && rule
                        .http_mappings
                        .iter()
                        .filter(|other| { other.hostname == m.hostname && other.path == m.path })
                        .count()
                        == 1,
                "{mode} requires an unambiguous route with an explicit origin"
            );
            for target in m.origins() {
                let addr = endpoint(target)
                    .with_context(|| format!("{mode} requires a literal IP and TCP port"))?;
                ensure!(
                    target.original_url.is_none()
                        && target.url_protocol.is_none()
                        && target.host.parse::<IpAddr>().is_ok()
                        && addr.port() != 0
                        && !addr.ip().is_unspecified()
                        && !addr.ip().is_multicast(),
                    "{mode} requires a direct HTTP origin, not a URL or unspecified address"
                );
                ensure!(
                    !protected.contains(&addr) || binary.contains(&addr) == m.send_proxy_v2,
                    "sendProxyV2 and overwriteXForwardedFor cannot use the same endpoint"
                );
                if m.send_proxy_v2 {
                    binary.insert(addr);
                }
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
                .filter(|m| !m.protects_identity())
                .flat_map(|m| m.origins())
                .chain(fallback.iter());
            ensure!(
                !raw.filter_map(endpoint)
                    .any(|addr| protected.contains(&addr)),
                "a sendProxyV2 or overwriteXForwardedFor endpoint is also reachable through an unprotected route"
            );
        }
    }
    Ok(protected)
}

fn transport_source(peer: SocketAddr) -> Result<IpAddr> {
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
    Ok(source)
}

/// Only one identity channel is used per protected origin. A binary receiver
/// must not inherit any conflicting HTTP identity from the original client.
pub fn mapping_proxy_header(peer: SocketAddr, origin: SocketAddr) -> Result<Vec<u8>> {
    Ok(crate::proxy_protocol::build_proxy_v2_header(
        transport_source(peer)?,
        peer.port(),
        origin.ip().to_canonical(),
        origin.port(),
        false,
    ))
}

/// HeaderMap normalizes header case; remove() deletes every value. Ignore
/// underscore aliases as well, since some downstream stacks fold them.
pub fn strip_identity(headers: &mut HeaderMap) {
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
}

pub fn overwrite_identity(headers: &mut HeaderMap, peer: SocketAddr) -> Result<()> {
    let source = transport_source(peer)?;
    strip_identity(headers);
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
    let sleep = tokio::time::sleep(idle);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            result = &mut response => return Ok(result),
            _ = activity.notified() => {
                sleep.as_mut().reset(tokio::time::Instant::now() + idle);
            }
            _ = &mut sleep => anyhow::bail!("HTTP origin inactive"),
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

    #[test]
    fn proxy_v2_mapping_is_opt_in_and_protected_across_the_whole_configuration() -> Result<()> {
        let yaml = "listeners:
  - tcp: 443
    haproxy: false
    targets: [{host: 127.0.0.1, tcp: 9001}]
    httpMappings:
      - {hostname: site.example, path: /, sendProxyV2: true, target: {host: 127.0.0.1, tcp: 8891}}
      - {hostname: blog.example, path: /, overwriteXForwardedFor: true, target: {host: 127.0.0.1, tcp: 8892}}
      - {hostname: legacy.example, path: /, futureExtension: true, target: {host: 127.0.0.1, tcp: 8893}}
  - tcp: 9091
    target: {host: 127.0.0.1, tcp: 8894}
";
        let file = std::env::temp_dir().join(format!("ferrum-test-{}.yml", rand::random::<u64>()));
        let load = |text: &str| -> Result<ProxyConfig> {
            std::fs::write(&file, text)?;
            let result = ProxyConfig::load(&file);
            std::fs::remove_file(&file)?;
            result
        };
        let cfg = load(yaml)?;
        let routes = &cfg.listeners[0].http_mappings;
        assert!(routes[0].send_proxy_v2 && !routes[0].overwrite_x_forwarded_for);
        assert!(routes[1].overwrite_x_forwarded_for && !routes[1].send_proxy_v2);
        assert!(!routes[2].protects_identity());
        assert!(cfg.listeners[1].reserved_http_origin("[::ffff:127.0.0.1]:8891".parse()?));
        let serialized = serde_yaml::to_string(&cfg)?;
        assert_eq!(serialized.matches("sendProxyV2: true").count(), 1);
        assert_eq!(serialized.matches("sendProxyV2:").count(), 1);
        assert!(load(&serialized)?.listeners[0].http_mappings[0].send_proxy_v2);
        load(
            &yaml
                .replace("futureExtension: true", "sendProxyV2: true")
                .replace("tcp: 8893", "tcp: 8891"),
        )?;
        for invalid in [
            yaml.replace("haproxy: false", "haproxy: true"),
            yaml.replace(
                "sendProxyV2: true",
                "sendProxyV2: true, overwriteXForwardedFor: true",
            ),
            yaml.replace("hostname: site.example, ", ""),
            yaml.replace("tcp: 9001", "tcp: 8891"),
            yaml.replace("tcp: 8892", "tcp: 8891"),
            yaml.replace("tcp: 8893", "tcp: 8891"),
            yaml.replace("tcp: 8894", "tcp: 8891"),
            yaml.replace("127.0.0.1, tcp: 8894", "'::ffff:127.0.0.1', tcp: 8891"),
            yaml.replace("hostname: legacy.example", "hostname: SITE.EXAMPLE."),
            yaml.replace("127.0.0.1, tcp: 8891", "localhost, tcp: 8891"),
            yaml.replace("127.0.0.1, tcp: 8891", "'http://127.0.0.1:8891'"),
            yaml.replace("127.0.0.1, tcp: 8891", "'0.0.0.0', tcp: 8891"),
            yaml.replace("tcp: 8891", "udp: 8891"),
            yaml.replace("tcp: 8891", "tcp: 0"),
            yaml.replace("tcp: 443", "tcp: 443\n    bedrockTransport: nethernet"),
        ] {
            assert!(load(&invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn mapping_preface_is_tcp_with_canonical_transport_identity() -> Result<()> {
        for (peer, expected, size) in [
            ("[::ffff:192.0.2.4]:32123", "192.0.2.4", 28),
            ("[2001:db8::1]:32123", "2001:db8::1", 52),
        ] {
            let header = mapping_proxy_header(peer.parse()?, "127.0.0.1:8891".parse()?)?;
            let parsed = crate::proxy_protocol::parse_proxy_chain(&header)?;
            assert_eq!(header.len(), size);
            assert_eq!(header[13] & 0x0f, 1);
            assert_eq!(parsed.headers.len(), 1);
            assert_eq!(parsed.headers[0].source_address.to_string(), expected);
            assert_eq!(parsed.headers[0].source_port, 32123);
            assert_eq!(parsed.headers[0].destination_port, 8891);
        }
        assert!(mapping_proxy_header("0.0.0.0:1".parse()?, "127.0.0.1:8891".parse()?).is_err());
        Ok(())
    }
}
