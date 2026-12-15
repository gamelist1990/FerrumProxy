use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::ddos_guard::DdosGuardSettings;
use crate::firewall::FirewallConfig;
use crate::ip_block::IpBlockConfig;

#[derive(Debug, Clone, Copy)]
pub enum Protocol {
    Tcp,
    Udp,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyConfig {
    #[serde(default = "default_endpoint")]
    pub endpoint: u16,
    #[serde(default)]
    pub use_rest_api: bool,
    #[serde(default = "default_save_player_ip")]
    pub save_player_ip: bool,
    #[serde(default)]
    pub debug: bool,
    #[serde(default)]
    pub shared_service: Option<SharedServiceConfig>,
    #[serde(default)]
    pub ddos_guard: DdosGuardConfig,
    #[serde(default)]
    pub high_latency: HighLatencyConfig,

    #[serde(default)]
    pub firewall: FirewallConfig,
    #[serde(default)]
    pub ip_block: IpBlockConfig,
    pub listeners: Vec<ListenerRule>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HighLatencyConfig {
    pub enabled: bool,

    pub initial_client_data_timeout_ms: u64,

    pub connect_timeout_ms: u64,

    pub udp_session_idle_timeout_ms: u64,
}

impl Default for HighLatencyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            initial_client_data_timeout_ms: default_initial_client_data_timeout_ms(),
            connect_timeout_ms: default_connect_timeout_ms(),
            udp_session_idle_timeout_ms: default_udp_session_idle_timeout_ms(),
        }
    }
}

impl HighLatencyConfig {
    #[allow(dead_code)]
    pub fn preset_extreme() -> Self {
        Self {
            enabled: true,
            initial_client_data_timeout_ms: 30_000,
            connect_timeout_ms: 30_000,
            udp_session_idle_timeout_ms: 600_000,
        }
    }

    pub fn effective_initial_client_data_timeout(&self) -> std::time::Duration {
        if self.enabled {
            std::time::Duration::from_millis(self.initial_client_data_timeout_ms)
        } else {
            std::time::Duration::from_millis(default_initial_client_data_timeout_ms())
        }
    }

    pub fn effective_connect_timeout(&self) -> std::time::Duration {
        if self.enabled {
            std::time::Duration::from_millis(self.connect_timeout_ms)
        } else {
            std::time::Duration::from_millis(default_connect_timeout_ms())
        }
    }

    pub fn effective_udp_session_idle_timeout(&self) -> std::time::Duration {
        if self.enabled {
            std::time::Duration::from_millis(self.udp_session_idle_timeout_ms)
        } else {
            std::time::Duration::from_millis(default_udp_session_idle_timeout_ms())
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DdosGuardConfig {
    pub enabled: bool,
    pub tcp_max_active_per_ip: usize,
    pub tcp_new_connections_per_second: f64,
    pub tcp_new_connection_burst: f64,
    pub udp_packets_per_second: f64,
    pub udp_packet_burst: f64,
    pub udp_bytes_per_second: f64,
    pub udp_byte_burst: f64,
    pub udp_max_datagram_bytes: usize,
}

impl Default for DdosGuardConfig {
    fn default() -> Self {
        Self::from_settings(&DdosGuardSettings::default())
    }
}

impl DdosGuardConfig {
    fn from_settings(s: &DdosGuardSettings) -> Self {
        Self {
            enabled: s.enabled,
            tcp_max_active_per_ip: s.tcp_max_active_per_ip,
            tcp_new_connections_per_second: s.tcp_new_connections_per_second,
            tcp_new_connection_burst: s.tcp_new_connection_burst,
            udp_packets_per_second: s.udp_packets_per_second,
            udp_packet_burst: s.udp_packet_burst,
            udp_bytes_per_second: s.udp_bytes_per_second,
            udp_byte_burst: s.udp_byte_burst,
            udp_max_datagram_bytes: s.udp_max_datagram_bytes,
        }
    }

    pub fn to_settings(&self) -> DdosGuardSettings {
        DdosGuardSettings {
            enabled: self.enabled,
            tcp_max_active_per_ip: self.tcp_max_active_per_ip,
            tcp_new_connections_per_second: self.tcp_new_connections_per_second,
            tcp_new_connection_burst: self.tcp_new_connection_burst,
            udp_packets_per_second: self.udp_packets_per_second,
            udp_packet_burst: self.udp_packet_burst,
            udp_bytes_per_second: self.udp_bytes_per_second,
            udp_byte_burst: self.udp_byte_burst,
            udp_max_datagram_bytes: self.udp_max_datagram_bytes,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedServiceConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_shared_control_bind")]
    pub control_bind: String,
    #[serde(default = "default_shared_public_bind")]
    pub public_bind: String,
    #[serde(default = "default_shared_public_host")]
    pub public_host: String,
    #[serde(default = "default_shared_port_range")]
    pub port_range: SharedServicePortRange,
    #[serde(default)]
    pub server_salt: String,
    #[serde(default)]
    pub auth_tokens: Vec<String>,
    #[serde(default = "default_true")]
    pub allow_anonymous: bool,
    #[serde(default)]
    pub queue: SharedServiceQueueConfig,
    #[serde(default)]
    pub tokens: Vec<SharedServiceToken>,
    #[serde(default)]
    pub defaults: SharedServiceLimits,
    #[serde(default)]
    pub maximums: SharedServiceLimits,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedServicePortRange {
    #[serde(default = "default_shared_port_start")]
    pub start: u16,
    #[serde(default = "default_shared_port_end")]
    pub end: u16,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedServiceQueueConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_shared_queue_max_size")]
    pub max_size: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedServiceToken {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token_hash: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer_id: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub fixed_port: Option<u16>,
    #[serde(default = "default_shared_token_priority")]
    pub priority: u16,
    #[serde(default)]
    pub limits: SharedServiceLimits,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedServiceLimits {
    #[serde(default = "default_max_bytes_per_second")]
    pub max_bytes_per_second: u64,
    #[serde(default = "default_idle_timeout_seconds")]
    pub idle_timeout_seconds: u64,
    #[serde(default = "default_udp_session_timeout_seconds")]
    pub udp_session_timeout_seconds: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListenerRule {
    #[serde(default = "default_bind")]
    pub bind: String,
    pub tcp: Option<u16>,
    pub udp: Option<u16>,
    #[serde(default)]
    pub haproxy: bool,
    /// NetherNet keeps TCP PROXY forwarding but relays WebRTC UDP unchanged.
    #[serde(default)]
    pub bedrock_transport: BedrockTransport,
    #[serde(default)]
    pub nethernet_diagnostics: bool,
    /// Literal public IP used for NetherNet SDP answers (opt-in).
    #[serde(default)]
    pub nethernet_advertise_host: Option<std::net::IpAddr>,
    #[serde(default)]
    pub nethernet_advertise_port: Option<u16>,
    #[serde(default)]
    pub https: Option<ListenerHttpsConfig>,
    #[serde(default = "default_rewrite_bedrock_pong_ports")]
    pub rewrite_bedrock_pong_ports: bool,
    #[serde(default)]
    pub webhook: Option<String>,
    #[serde(default)]
    pub target: Option<ProxyTarget>,
    #[serde(default)]
    pub targets: Vec<ProxyTarget>,
    #[serde(default)]
    pub http_mappings: Vec<HttpTargetMapping>,
    // Populated only after full config validation. Never serialized.
    #[serde(skip)]
    identity_origins: std::sync::Arc<std::collections::HashSet<std::net::SocketAddr>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BedrockTransport {
    #[default]
    Raknet,
    Nethernet,
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    #[test]
    fn existing_listeners_default_to_raknet_and_nethernet_survives_serialization() {
        let legacy: ListenerRule = serde_yaml::from_str("udp: 5000\nhaproxy: true").unwrap();
        assert!(legacy.uses_raknet_udp());
        let nethernet: ListenerRule = serde_yaml::from_str(
            "tcp: 5000\nudp: 5000\nhaproxy: true\nbedrockTransport: nethernet",
        )
        .unwrap();
        assert!(!nethernet.uses_raknet_udp());
        assert!(nethernet.haproxy);
        let restored: ListenerRule =
            serde_yaml::from_str(&serde_yaml::to_string(&nethernet).unwrap()).unwrap();
        assert_eq!(restored.bedrock_transport, BedrockTransport::Nethernet);
        assert!(serde_yaml::from_str::<ListenerRule>("udp: 5000\nbedrockTransport: typo").is_err());
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProxyTarget {
    pub host: String,
    pub tcp: Option<u16>,
    pub udp: Option<u16>,
    #[serde(skip)]
    pub url_protocol: Option<String>,
    #[serde(skip)]
    pub url_base_path: Option<String>,
    #[serde(skip)]
    pub mount_path: Option<String>,
    #[serde(skip)]
    pub original_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpTargetMapping {
    /// Optional exact HTTP Host name. Host-specific routes precede path-only routes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// Replace client-provided forwarding identity with the accepted socket IP.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub overwrite_x_forwarded_for: bool,
    /// Prefix each HTTP origin connection with the accepted peer's PROXY v2 identity.
    #[serde(
        default,
        rename = "sendProxyV2",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub send_proxy_v2: bool,
    pub path: String,
    #[serde(default)]
    pub target: Option<ProxyTarget>,
    #[serde(default)]
    pub targets: Vec<ProxyTarget>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListenerHttpsConfig {
    /// Serve HTTP/3 on UDP at the TCP TLS listener port; TCP remains available.
    #[serde(default)]
    pub http3: bool,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub auto_detect: bool,
    #[serde(default)]
    pub auto_provision: bool,
    pub lets_encrypt_domain: Option<String>,
    #[serde(default)]
    pub lets_encrypt_domains: Vec<String>,
    #[serde(default)]
    pub lets_encrypt_email: Option<String>,
    pub cert_path: Option<PathBuf>,
    pub key_path: Option<PathBuf>,
}

impl ProxyConfig {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            write_default_config(path)?;
        }

        let text = fs::read_to_string(path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let mut config: Self = serde_yaml::from_str(&text)
            .with_context(|| format!("failed to parse config {}", path.display()))?;
        config.normalize_targets();
        let protected = std::sync::Arc::new(crate::forwarded::validate(&config)?);
        for listener in &mut config.listeners {
            listener.identity_origins = protected.clone();
            if listener.https.as_ref().is_some_and(|tls| tls.http3) {
                anyhow::ensure!(
                    listener.https.as_ref().is_some_and(|tls| tls.enabled)
                        && listener.tcp.is_some(),
                    "HTTP/3 requires an HTTPS TCP listener"
                );
                anyhow::ensure!(
                    listener.udp != listener.tcp,
                    "HTTP/3 UDP port conflicts with the UDP relay"
                );
                anyhow::ensure!(
                    !listener.http_mappings.is_empty(),
                    "HTTP/3 requires explicit HTTP host routing"
                );
            }
            for mapping in &listener.http_mappings {
                if let Some(host) = &mapping.hostname {
                    anyhow::ensure!(
                        host.len() <= 253
                            && host.split('.').all(|label| !label.is_empty()
                                && label.len() <= 63
                                && !label.starts_with('-')
                                && !label.ends_with('-')
                                && label
                                    .bytes()
                                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')),
                        "Invalid HTTP routing hostname: {host}"
                    );
                }
            }
            if let Some(ip) = listener.nethernet_advertise_host {
                anyhow::ensure!(
                    !ip.is_unspecified() && !ip.is_multicast(),
                    "nethernetAdvertiseHost must be a usable IP address"
                );
                anyhow::ensure!(
                    !listener.uses_raknet_udp(),
                    "nethernetAdvertiseHost requires bedrockTransport: nethernet"
                );
                anyhow::ensure!(
                    listener.tcp.is_some()
                        && listener.udp.is_some()
                        && listener.has_targets_for(Protocol::Udp),
                    "NetherNet advertisement requires TCP signaling and UDP forwarding"
                );
                anyhow::ensure!(
                    listener
                        .nethernet_advertise_port
                        .or(listener.udp)
                        .is_some_and(|p| p != 0),
                    "NetherNet advertised port must be nonzero"
                );
            } else {
                anyhow::ensure!(
                    listener.nethernet_advertise_port.is_none(),
                    "nethernetAdvertisePort requires nethernetAdvertiseHost"
                );
            }
        }
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create config directory {}", parent.display())
            })?;
        }

        let text = serde_yaml::to_string(self)
            .with_context(|| format!("failed to serialize config {}", path.display()))?;
        fs::write(path, text).with_context(|| format!("failed to write config {}", path.display()))
    }

    fn normalize_targets(&mut self) {
        for listener in &mut self.listeners {
            if let Some(target) = &mut listener.target {
                target.normalize_url_host();
            }

            for target in &mut listener.targets {
                target.normalize_url_host();
            }

            for mapping in &mut listener.http_mappings {
                mapping.normalize();
            }
        }
    }
}

fn write_default_config(path: &Path) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config directory {}", parent.display()))?;
    }

    fs::write(path, default_config_text())
        .with_context(|| format!("failed to create default config {}", path.display()))?;
    Ok(())
}

fn default_config_text() -> &'static str {
    r#"endpoint: 6000
useRestApi: false
savePlayerIP: true
debug: false
sharedService:
  enabled: false
  controlBind: 0.0.0.0:7000
  publicBind: 0.0.0.0
  publicHost: ""
  serverSalt: ""
  portRange:
    start: 40000
    end: 49999
  authTokens: []
  allowAnonymous: true
  queue:
    enabled: true
    maxSize: 128
  tokens: []
  defaults:
    maxBytesPerSecond: 10485760
    idleTimeoutSeconds: 120
    udpSessionTimeoutSeconds: 60
  maximums:
    maxBytesPerSecond: 104857600
    idleTimeoutSeconds: 3600
    udpSessionTimeoutSeconds: 600
listeners:
  - bind: 0.0.0.0
    tcp: 8000
    udp: 8001
    haproxy: false
    https:
      enabled: false
      autoDetect: true
    webhook: ""
    rewriteBedrockPongPorts: true
    target:
      host: 127.0.0.1
      tcp: 9000
      udp: 9001
"#
}

impl ListenerRule {
    pub fn reserved_http_origin(&self, addr: std::net::SocketAddr) -> bool {
        !self.identity_origins.is_empty()
            && self.identity_origins.contains(&std::net::SocketAddr::new(
                addr.ip().to_canonical(),
                addr.port(),
            ))
    }

    pub fn uses_raknet_udp(&self) -> bool {
        self.bedrock_transport == BedrockTransport::Raknet
    }

    pub fn has_targets_for(&self, protocol: Protocol) -> bool {
        !self.targets_for(protocol).is_empty() || !self.http_targets_for(protocol).is_empty()
    }

    pub fn targets_for(&self, protocol: Protocol) -> Vec<ProxyTarget> {
        let mut targets = if self.targets.is_empty() {
            self.target.iter().cloned().collect::<Vec<_>>()
        } else {
            self.targets.clone()
        };

        targets.retain(|target| match protocol {
            Protocol::Tcp => target.tcp.is_some(),
            Protocol::Udp => target.udp.is_some(),
        });
        targets
    }

    fn http_targets_for(&self, protocol: Protocol) -> Vec<ProxyTarget> {
        self.http_mappings
            .iter()
            .flat_map(|mapping| {
                if mapping.targets.is_empty() {
                    mapping.target.iter().cloned().collect::<Vec<_>>()
                } else {
                    mapping.targets.clone()
                }
            })
            .filter(|target| match protocol {
                Protocol::Tcp => target.tcp.is_some(),
                Protocol::Udp => target.udp.is_some(),
            })
            .collect()
    }

    pub fn http_mapping_for_request(
        &self,
        request_path: Option<&str>,
        request_host: Option<&str>,
    ) -> Option<&HttpTargetMapping> {
        let path = request_path?;
        self.http_mappings
            .iter()
            .filter(|mapping| {
                path_matches_mapping(path, &mapping.path)
                    && mapping.hostname.as_deref().is_none_or(|host| {
                        request_host.is_some_and(|actual| host.eq_ignore_ascii_case(actual))
                    })
            })
            .max_by_key(|mapping| (mapping.hostname.is_some(), mapping.path.len()))
    }

    /// On mixed PROXY v2 listeners, an unknown host or unmapped path must
    /// not fall through to a legacy catch-all (including path-only routes).
    pub fn requires_explicit_mapping(&self, selected: Option<&HttpTargetMapping>) -> bool {
        !selected.is_some_and(|mapping| {
            mapping.hostname.is_some() && mapping.origins().iter().any(|t| t.tcp.is_some())
        }) && self
            .http_mappings
            .iter()
            .any(|mapping| mapping.send_proxy_v2)
    }

    pub fn http_targets_for_request(
        &self,
        protocol: Protocol,
        request_path: Option<&str>,
        request_host: Option<&str>,
    ) -> Vec<ProxyTarget> {
        let Some(mapping) = self.http_mapping_for_request(request_path, request_host) else {
            return Vec::new();
        };

        let mut targets = mapping.origins().to_vec();

        targets.retain(|target| match protocol {
            Protocol::Tcp => target.tcp.is_some(),
            Protocol::Udp => target.udp.is_some(),
        });
        targets
    }
}

impl ProxyTarget {
    fn normalize_url_host(&mut self) {
        let Ok(parsed) = Url::parse(&self.host) else {
            return;
        };

        let Some(host) = parsed.host_str() else {
            return;
        };

        let default_port = match parsed.scheme() {
            "https" => Some(443),
            "http" => Some(80),
            _ => None,
        };
        let port = parsed.port().or(default_port);

        self.host = host.to_string();
        self.url_protocol = match parsed.scheme() {
            "https" | "http" => Some(parsed.scheme().to_string()),
            _ => None,
        };
        self.url_base_path = match parsed.path() {
            "" | "/" => None,
            path => Some(path.trim_end_matches('/').to_string()),
        };
        self.original_url = Some(parsed.to_string());
        if self.tcp.is_none() {
            self.tcp = port;
        }
        if self.udp.is_none() {
            self.udp = port;
        }
    }
}

impl HttpTargetMapping {
    pub fn protects_identity(&self) -> bool {
        self.send_proxy_v2 || self.overwrite_x_forwarded_for
    }

    pub fn origins(&self) -> &[ProxyTarget] {
        if self.targets.is_empty() {
            self.target.as_slice()
        } else {
            &self.targets
        }
    }

    fn normalize(&mut self) {
        self.path = normalize_mapping_path(&self.path);
        self.hostname = self
            .hostname
            .take()
            .map(|host| host.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|host| !host.is_empty());

        if let Some(target) = &mut self.target {
            target.normalize_url_host();
            target.mount_path = Some(self.path.clone());
        }

        for target in &mut self.targets {
            target.normalize_url_host();
            target.mount_path = Some(self.path.clone());
        }
    }
}

fn normalize_mapping_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed == "/" {
        return "/".to_string();
    }
    format!("/{}", trimmed.trim_start_matches('/').trim_end_matches('/'))
}

fn path_matches_mapping(request_path: &str, mapping_path: &str) -> bool {
    mapping_path == "/"
        || request_path == mapping_path
        || request_path.starts_with(&format!("{mapping_path}/"))
}

fn default_endpoint() -> u16 {
    6000
}

fn default_bind() -> String {
    "0.0.0.0".to_string()
}

fn default_save_player_ip() -> bool {
    true
}

fn default_rewrite_bedrock_pong_ports() -> bool {
    true
}

impl Default for SharedServicePortRange {
    fn default() -> Self {
        Self {
            start: default_shared_port_start(),
            end: default_shared_port_end(),
        }
    }
}

impl Default for SharedServiceLimits {
    fn default() -> Self {
        Self {
            max_bytes_per_second: default_max_bytes_per_second(),
            idle_timeout_seconds: default_idle_timeout_seconds(),
            udp_session_timeout_seconds: default_udp_session_timeout_seconds(),
        }
    }
}

impl Default for SharedServiceQueueConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_size: default_shared_queue_max_size(),
        }
    }
}

fn default_shared_control_bind() -> String {
    "0.0.0.0:7000".to_string()
}

fn default_shared_public_bind() -> String {
    "0.0.0.0".to_string()
}

fn default_shared_public_host() -> String {
    String::new()
}

fn default_shared_port_range() -> SharedServicePortRange {
    SharedServicePortRange::default()
}

fn default_shared_port_start() -> u16 {
    40000
}

fn default_shared_port_end() -> u16 {
    49999
}

fn default_shared_queue_max_size() -> usize {
    128
}

fn default_shared_token_priority() -> u16 {
    10
}

fn default_max_bytes_per_second() -> u64 {
    10 * 1024 * 1024
}

fn default_idle_timeout_seconds() -> u64 {
    120
}

fn default_udp_session_timeout_seconds() -> u64 {
    60
}

fn default_initial_client_data_timeout_ms() -> u64 {
    10_000
}

fn default_connect_timeout_ms() -> u64 {
    10_000
}

fn default_udp_session_idle_timeout_ms() -> u64 {
    10_000
}

fn default_true() -> bool {
    true
}
#[cfg(test)]
mod hostname_tests {
    use super::*;
    #[test]
    fn exact_host_precedes_generic_path_and_retains_legacy_fallback() {
        let mut rule: ListenerRule = serde_yaml::from_str("tcp: 443\ntarget: {host: legacy, tcp: 8123}\nhttpMappings:\n  - {path: /deep, target: {host: generic, tcp: 80}}\n  - {hostname: SHARE.PEXSERVER.COM., path: /, target: {host: a8, tcp: 8100}}\n  - {hostname: share.pexserver.com, path: /deep, target: {host: a8-deep, tcp: 8101}}\n").unwrap();
        for mapping in &mut rule.http_mappings {
            mapping.normalize();
        }
        let select = |path, host| {
            rule.http_targets_for_request(Protocol::Tcp, Some(path), Some(host))
                .first()
                .map(|t| t.host.clone())
        };
        assert_eq!(
            select("/deep/x", "SHARE.PEXSERVER.COM"),
            Some("a8-deep".into())
        );
        assert_eq!(select("/deepest", "share.pexserver.com"), Some("a8".into()));
        assert_eq!(
            select("/deep/x", "play.pexserver.com"),
            Some("generic".into())
        );
        assert_eq!(select("/", "share.pexserver.com.evil.example"), None);
        assert_eq!(rule.targets_for(Protocol::Tcp)[0].host, "legacy");
        let restored: ListenerRule =
            serde_yaml::from_str(&serde_yaml::to_string(&rule).unwrap()).unwrap();
        assert_eq!(
            restored.http_mappings[1].hostname.as_deref(),
            Some("share.pexserver.com")
        );
    }
}
