#![allow(dead_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, Mutex, Notify, RwLock};
use tokio::time::Duration;
use tracing::{debug, error, info, warn};

use crate::bedrock::{
    describe_unconnected_pong, is_offline_ping, is_unconnected_pong,
    rewrite_unconnected_pong_ports, rewrite_unconnected_pong_timestamp,
};
use crate::config::{ProxyConfig, SharedServiceConfig};
use crate::proxy_protocol::build_proxy_v2_header;
use crate::runtime::AppRuntime;
use crate::tcp_tuning::{apply_tcp_keepalive, apply_tcp_nodelay};
use crate::token_security::hash_token;

// 64 KiB per direction keeps relay throughput high without pinning 2 MiB per idle connection.
const BUFFER_SIZE: usize = 64 * 1024;
const MAX_UDP_FRAME_ADDR_LEN: usize = 128;
const MAX_UDP_FRAME_PAYLOAD_LEN: usize = 65_535;

pub struct SharedRelayState {
    pub config: SharedServiceConfig,
    pub config_path: Option<PathBuf>,
    pub tcp_connections: Arc<RwLock<HashMap<String, TcpConnection>>>,
    pub udp_peers: Arc<RwLock<HashMap<String, UdpPeer>>>,
    pub port_allocations: Arc<RwLock<HashMap<u16, PortAllocation>>>,
    pub tcp_tunnels: Arc<Mutex<HashMap<u16, VecDeque<ClientTcpTunnel>>>>,
    pub udp_tunnels: Arc<Mutex<HashMap<u16, mpsc::Sender<UdpRelayPacket>>>>,
    pub udp_sockets: Arc<Mutex<HashMap<u16, Arc<UdpSocket>>>>,
    pub udp_cached_pongs: Arc<RwLock<HashMap<String, Vec<u8>>>>,
    pub allocation_notify: Arc<Notify>,
    pub waiting_clients: Arc<Mutex<usize>>,
    pub waiting_priority_clients: Arc<Mutex<usize>>,
    pub next_port: Arc<RwLock<u16>>,
}

#[derive(Debug, Clone)]
pub struct TcpConnection {
    pub token: Option<String>,
    pub client_addr: SocketAddr,
    pub target_host: String,
    pub target_port: u16,
    pub connected_at: u64,
}

#[derive(Debug, Clone)]
pub struct UdpPeer {
    pub token: Option<String>,
    pub client_addr: SocketAddr,
    pub target_host: String,
    pub target_port: u16,
    pub expires_at: u64,
}

#[derive(Debug, Clone)]
pub struct PortAllocation {
    pub port: u16,
    pub token: Option<String>,
    pub client_addr: SocketAddr,
}

pub struct ClientTcpTunnel {
    pub stream: TcpStream,
    pub haproxy: bool,
}

#[derive(Debug, Clone)]
pub struct UdpRelayPacket {
    pub remote_addr: SocketAddr,
    pub destination_addr: SocketAddr,
    pub payload: Vec<u8>,
}

pub async fn start_shared_relay(
    config: SharedServiceConfig,
    config_path: Option<PathBuf>,
    runtime: Arc<AppRuntime>,
) -> Result<()> {
    let bind_addr = &config.control_bind;
    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind shared relay on {bind_addr}"))?;

    info!("Shared relay listening on {}", bind_addr);

    let state = Arc::new(SharedRelayState {
        config: config.clone(),
        config_path,
        tcp_connections: Arc::new(RwLock::new(HashMap::new())),
        udp_peers: Arc::new(RwLock::new(HashMap::new())),
        port_allocations: Arc::new(RwLock::new(HashMap::new())),
        tcp_tunnels: Arc::new(Mutex::new(HashMap::new())),
        udp_tunnels: Arc::new(Mutex::new(HashMap::new())),
        udp_sockets: Arc::new(Mutex::new(HashMap::new())),
        udp_cached_pongs: Arc::new(RwLock::new(HashMap::new())),
        allocation_notify: Arc::new(Notify::new()),
        waiting_clients: Arc::new(Mutex::new(0)),
        waiting_priority_clients: Arc::new(Mutex::new(0)),
        next_port: Arc::new(RwLock::new(config.port_range.start)),
    });

    loop {
        match listener.accept().await {
            Ok((stream, client_addr)) => {
                apply_tcp_nodelay(&stream, "shared relay control");
                apply_tcp_keepalive(&stream, "shared relay control");
                let state = Arc::clone(&state);
                let config = config.clone();
                let runtime = Arc::clone(&runtime);
                tokio::spawn(async move {
                    if let Err(e) =
                        handle_control_connection(stream, client_addr, state, config, runtime).await
                    {
                        debug!("Control connection error from {}: {}", client_addr, e);
                    }
                });
            }
            Err(e) => {
                error!("Failed to accept connection: {}", e);
            }
        }
    }
}

async fn handle_control_connection(
    mut stream: TcpStream,
    client_addr: SocketAddr,
    state: Arc<SharedRelayState>,
    config: SharedServiceConfig,
    _runtime: Arc<AppRuntime>,
) -> Result<()> {
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).await?;

    if n == 0 {
        return Ok(());
    }

    let request = String::from_utf8_lossy(&buf[..n]);
    let request = request.trim();

    if request.starts_with("TUNNEL ") {
        handle_tcp_tunnel(request, stream, &state).await?;
        return Ok(());
    }
    if request.starts_with("UDP_TUNNEL ") {
        handle_udp_tunnel(request, stream, &state).await?;
        return Ok(());
    }

    let response = if request.starts_with("CONNECT ") {
        handle_connect(request, client_addr, &state, &config).await
    } else if request.starts_with("UDP ") {
        handle_udp_associate(request, &state, &config).await
    } else if request == "TOKEN" || request.starts_with("TOKEN ") {
        handle_token_validation(request, &state, &config).await
    } else if request == "PING" {
        Ok("PONG\n".to_string())
    } else if request == "STATS" {
        handle_stats(&state).await
    } else if request == "HOST_METRICS" {
        handle_host_metrics(&state).await
    } else if request == "LIST" {
        handle_list_allocations(&state).await
    } else if request.starts_with("RELEASE ") {
        handle_release(request, &state, &config).await
    } else {
        Ok("ERROR Unknown command\n".to_string())
    };

    let response = response?;
    stream.write_all(response.as_bytes()).await?;
    Ok(())
}

async fn handle_host_metrics(state: &Arc<SharedRelayState>) -> Result<String> {
    let active_sessions = state.port_allocations.read().await.len();
    tokio::task::spawn_blocking(move || {
        let first = read_cpu_times();
        std::thread::sleep(std::time::Duration::from_millis(250));
        let second = read_cpu_times();
        let idle_delta = second.0.saturating_sub(first.0) as f64;
        let total_delta = second.1.saturating_sub(first.1).max(1) as f64;
        let cpu_percent = ((1.0 - idle_delta / total_delta) * 100.0).clamp(0.0, 100.0);
        let (memory_total, memory_free) = read_memory_bytes();
        let memory_used = memory_total.saturating_sub(memory_free);
        let memory_percent = if memory_total == 0 {
            0.0
        } else {
            memory_used as f64 / memory_total as f64 * 100.0
        };
        let load_percent = (cpu_percent * 0.75 + memory_percent * 0.25).clamp(0.0, 100.0);
        let load = read_load_average();
        let uptime = read_uptime_seconds();
        format!(
            "HOST_METRICS cpu={cpu_percent:.1} memory={memory_percent:.1} load_percent={load_percent:.1} load1={:.2} load5={:.2} load15={:.2} mem_total={memory_total} mem_used={memory_used} mem_free={memory_free} uptime={uptime} sessions={active_sessions}\n",
            load.0, load.1, load.2,
        )
    })
    .await
    .context("failed to collect host metrics")
}

#[cfg(target_os = "linux")]
fn read_cpu_times() -> (u64, u64) {
    let Ok(contents) = std::fs::read_to_string("/proc/stat") else {
        return (0, 0);
    };
    let Some(line) = contents.lines().next() else {
        return (0, 0);
    };
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    let total = values.iter().copied().sum();
    let idle = values.get(3).copied().unwrap_or(0) + values.get(4).copied().unwrap_or(0);
    (idle, total)
}

#[cfg(not(target_os = "linux"))]
fn read_cpu_times() -> (u64, u64) {
    (0, 0)
}

#[cfg(target_os = "linux")]
fn read_memory_bytes() -> (u64, u64) {
    let Ok(contents) = std::fs::read_to_string("/proc/meminfo") else {
        return (0, 0);
    };
    let mut total = 0;
    let mut available = 0;
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("MemTotal:") => {
                total = fields
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
                    * 1024
            }
            Some("MemAvailable:") => {
                available = fields
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0)
                    * 1024
            }
            _ => {}
        }
    }
    (total, available)
}

#[cfg(not(target_os = "linux"))]
fn read_memory_bytes() -> (u64, u64) {
    (0, 0)
}

#[cfg(target_os = "linux")]
fn read_load_average() -> (f64, f64, f64) {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|text| {
            let mut values = text
                .split_whitespace()
                .take(3)
                .filter_map(|v| v.parse().ok());
            Some((values.next()?, values.next()?, values.next()?))
        })
        .unwrap_or((0.0, 0.0, 0.0))
}

#[cfg(not(target_os = "linux"))]
fn read_load_average() -> (f64, f64, f64) {
    (0.0, 0.0, 0.0)
}

#[cfg(target_os = "linux")]
fn read_uptime_seconds() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|text| text.split_whitespace().next()?.parse::<f64>().ok())
        .map(|value| value as u64)
        .unwrap_or(0)
}

#[cfg(not(target_os = "linux"))]
fn read_uptime_seconds() -> u64 {
    0
}

async fn shared_service_auth_config(
    state: &Arc<SharedRelayState>,
    fallback: &SharedServiceConfig,
) -> SharedServiceConfig {
    use std::sync::{Mutex as StdMutex, OnceLock};
    type AuthCache = (PathBuf, std::time::SystemTime, u64, SharedServiceConfig);
    static AUTH_CACHE: OnceLock<StdMutex<Option<AuthCache>>> = OnceLock::new();

    let Some(config_path) = state.config_path.clone() else {
        return fallback.clone();
    };
    let fallback_clone = fallback.clone();

    let loaded = tokio::task::spawn_blocking(move || {
        let meta = std::fs::metadata(&config_path).ok();
        let stamp = meta
            .as_ref()
            .and_then(|m| m.modified().ok().map(|t| (t, m.len())));
        let cache = AUTH_CACHE.get_or_init(|| StdMutex::new(None));
        if let Some((mtime, len)) = stamp {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_path, cached_mtime, cached_len, cached_cfg)) = guard.as_ref() {
                if *cached_path == config_path && *cached_mtime == mtime && *cached_len == len {
                    return cached_cfg.clone();
                }
            }
        }
        match ProxyConfig::load(&config_path) {
            Ok(proxy_config) => {
                if let Some(shared_service) = proxy_config.shared_service {
                    debug!(
                        "Reloaded shared relay auth config from {}: allow_anonymous={}, legacy_tokens={}, tokens={}",
                        config_path.display(),
                        shared_service.allow_anonymous,
                        shared_service.auth_tokens.len(),
                        shared_service.tokens.len()
                    );
                    if let Some((mtime, len)) = stamp {
                        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                        *guard = Some((config_path, mtime, len, shared_service.clone()));
                    }
                    shared_service
                } else {
                    debug!(
                        "Shared relay auth reload skipped because {} has no sharedService section",
                        config_path.display()
                    );
                    fallback_clone
                }
            }
            Err(err) => {
                debug!(
                    "Shared relay auth reload failed from {}: {err:#}; using startup config",
                    config_path.display()
                );
                fallback_clone
            }
        }
    })
    .await;

    loaded.unwrap_or_else(|_| fallback.clone())
}

async fn handle_connect(
    request: &str,
    client_addr: SocketAddr,
    state: &Arc<SharedRelayState>,
    config: &SharedServiceConfig,
) -> Result<String> {
    let parts: Vec<&str> = request.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok("ERROR Usage: CONNECT <token:host:port> or CONNECT <host:port>\n".to_string());
    }

    let target = parts[1];
    let target_parts: Vec<&str> = target.splitn(3, ':').collect();
    let auth_config = shared_service_auth_config(state, config).await;

    let (token, target_host, target_port) = if target_parts.len() == 3 {
        let token_value = target_parts[0].trim();
        if token_value.is_empty() {
            return Ok("ERROR Invalid token\n".to_string());
        }
        let port: u16 = target_parts[2].parse().unwrap_or(0);
        (
            Some(token_value.to_string()),
            target_parts[1].trim().to_string(),
            port,
        )
    } else if target_parts.len() == 2 {
        if !auth_config.allow_anonymous {
            return Ok("ERROR Token required\n".to_string());
        }
        let port: u16 = target_parts[1].parse().unwrap_or(0);
        (None, target_parts[0].to_string(), port)
    } else {
        return Ok("ERROR Invalid format. Use token:host:port or host:port\n".to_string());
    };

    if target_port == 0 {
        return Ok("ERROR Invalid port\n".to_string());
    }

    let fixed_port = if let Some(ref token_value) = token {
        if !shared_token_is_valid(&auth_config, token_value) {
            return Ok("ERROR Invalid token\n".to_string());
        }
        auth_config
            .tokens
            .iter()
            .find(|t| shared_token_matches(t, token_value, &auth_config.server_salt))
            .and_then(|token| token.fixed_port)
    } else {
        None
    };
    if let Some(fixed_port) = fixed_port {
        if fixed_port < config.port_range.start || fixed_port > config.port_range.end {
            return Ok(format!(
                "ERROR Fixed port {fixed_port} is outside port range {}-{}\n",
                config.port_range.start, config.port_range.end
            ));
        }
    }

    let is_priority_client = token.is_some();
    let port = match allocate_or_wait_for_port(
        state,
        config,
        token.clone(),
        client_addr,
        fixed_port,
        is_priority_client,
    )
    .await?
    {
        AllocationResult::Allocated(port) => port,
        AllocationResult::TokenInUse => {
            return Ok("ERROR Token already has an active relay\n".to_string())
        }
        AllocationResult::Full => return Ok("ERROR Waiting queue full\n".to_string()),
    };
    let _bind_addr = format!("{}:{}", config.public_bind, port);
    let public_host =
        public_host_for_response(&config.public_host, &config.control_bind, client_addr);
    let public_addr = format!("{public_host}:{port}");

    info!(
        "Allocated relay port {} for {} -> {}:{} (client: {})",
        port,
        token.as_deref().unwrap_or("anonymous"),
        target_host,
        target_port,
        client_addr
    );

    let relay_state = Arc::clone(state);
    let relay_config = Arc::new(config.clone());
    let relay_target_host = target_host.clone();
    let relay_token = token.clone();
    tokio::spawn(async move {
        let udp_state = Arc::clone(&relay_state);
        let udp_config = Arc::clone(&relay_config);
        tokio::spawn(async move {
            if let Err(e) = start_udp_relay_port(port, udp_config, udp_state).await {
                warn!("UDP relay port {} stopped: {}", port, e);
            }
        });

        if let Err(e) = start_relay_port(
            port,
            relay_target_host,
            target_port,
            relay_token,
            relay_config,
            relay_state,
        )
        .await
        {
            warn!("Relay port {} stopped: {}", port, e);
        }
    });

    Ok(format!("OK {port} {public_addr}\n"))
}

fn public_host_for_response(
    configured_public_host: &str,
    control_bind: &str,
    client_addr: SocketAddr,
) -> String {
    let configured = configured_public_host.trim();
    if !configured.is_empty() && !is_loopback_or_unspecified_host(configured) {
        return configured.to_string();
    }

    let control_host = control_bind
        .rsplit_once(':')
        .map(|(host, _)| host.trim_matches(['[', ']']))
        .unwrap_or(control_bind)
        .trim();
    if !control_host.is_empty() && !is_loopback_or_unspecified_host(control_host) {
        return control_host.to_string();
    }

    client_addr.ip().to_string()
}

fn is_loopback_or_unspecified_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "0.0.0.0" | "::1" | "::")
}

fn shared_token_matches(
    token_config: &crate::config::SharedServiceToken,
    token_value: &str,
    server_salt: &str,
) -> bool {
    if !token_config.enabled {
        return false;
    }
    if let Some(expires_at) = token_config.expires_at.as_deref() {
        if let Ok(expires_at) = chrono::DateTime::parse_from_rfc3339(expires_at) {
            if expires_at <= chrono::Utc::now() {
                return false;
            }
        }
    }
    if !token_config.token.is_empty() && token_config.token == token_value {
        return true;
    }
    !token_config.token_hash.is_empty()
        && !server_salt.is_empty()
        && token_config.token_hash == hash_token(token_value, server_salt)
}

fn shared_token_is_valid(auth_config: &SharedServiceConfig, token_value: &str) -> bool {
    auth_config
        .tokens
        .iter()
        .any(|t| shared_token_matches(t, token_value, &auth_config.server_salt))
        || auth_config.auth_tokens.iter().any(|t| t == token_value)
}

fn random_port_offset(range_size: usize) -> usize {
    if range_size <= 1 {
        return 0;
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let mixed = nanos ^ ((std::process::id() as u128) << 64);
    (mixed % range_size as u128) as usize
}

enum AllocationResult {
    Allocated(u16),
    TokenInUse,
    Full,
}

async fn allocate_or_wait_for_port(
    state: &Arc<SharedRelayState>,
    config: &SharedServiceConfig,
    token: Option<String>,
    client_addr: SocketAddr,
    fixed_port: Option<u16>,
    is_priority_client: bool,
) -> Result<AllocationResult> {
    let queue_enabled = config.queue.enabled;
    let queue_max_size = config.queue.max_size;
    let mut queued = false;

    loop {
        match try_allocate_port(state, config, token.clone(), client_addr, fixed_port).await {
            AllocationResult::Allocated(port) => {
                if queued {
                    decrement_waiting_counter(state, is_priority_client).await;
                    info!(
                        "Dequeued shared relay client {}; allocated port {}",
                        client_addr, port
                    );
                }
                return Ok(AllocationResult::Allocated(port));
            }
            AllocationResult::TokenInUse => {
                if queued {
                    decrement_waiting_counter(state, is_priority_client).await;
                }
                return Ok(AllocationResult::TokenInUse);
            }
            AllocationResult::Full => {}
        }

        if !queue_enabled {
            return Ok(AllocationResult::Full);
        }

        if !queued {
            if !is_priority_client {
                let mut waiting = state.waiting_clients.lock().await;
                if *waiting >= queue_max_size {
                    return Ok(AllocationResult::Full);
                }
                *waiting += 1;
                info!(
                    "Queued shared relay client {}; waiting={}/{}",
                    client_addr, *waiting, queue_max_size
                );
            } else {
                let mut priority_waiting = state.waiting_priority_clients.lock().await;
                *priority_waiting += 1;
                info!(
                    "Queued priority shared relay client {}; priority_waiting={} (normal queue cap={})",
                    client_addr, *priority_waiting, queue_max_size
                );
            }
            queued = true;
        }

        state.allocation_notify.notified().await;
    }
}

async fn decrement_waiting_counter(state: &Arc<SharedRelayState>, is_priority_client: bool) {
    if is_priority_client {
        let mut waiting = state.waiting_priority_clients.lock().await;
        if *waiting > 0 {
            *waiting -= 1;
        }
    } else {
        let mut waiting = state.waiting_clients.lock().await;
        if *waiting > 0 {
            *waiting -= 1;
        }
    }
}

async fn try_allocate_port(
    state: &Arc<SharedRelayState>,
    config: &SharedServiceConfig,
    token: Option<String>,
    client_addr: SocketAddr,
    fixed_port: Option<u16>,
) -> AllocationResult {
    let port_range_start = config.port_range.start;
    let port_range_end = config.port_range.end;
    let port_range_size = (port_range_end - port_range_start + 1) as usize;

    let mut port_allocations = state.port_allocations.write().await;
    if let Some(token_value) = token.as_deref().filter(|token| !token.is_empty()) {
        if port_allocations
            .values()
            .any(|allocation| allocation.token.as_deref() == Some(token_value))
        {
            return AllocationResult::TokenInUse;
        }
    }

    if let Some(candidate) = fixed_port {
        if candidate < port_range_start || candidate > port_range_end {
            warn!(
                "Fixed shared relay port {} is outside configured range {}-{}",
                candidate, port_range_start, port_range_end
            );
            return AllocationResult::Full;
        }

        if !port_allocations.contains_key(&candidate) {
            port_allocations.insert(
                candidate,
                PortAllocation {
                    port: candidate,
                    token,
                    client_addr,
                },
            );
            return AllocationResult::Allocated(candidate);
        }

        return AllocationResult::Full;
    }

    let random_offset = random_port_offset(port_range_size);
    for i in 0..port_range_size {
        let candidate = port_range_start + ((random_offset + i) % port_range_size) as u16;
        if !port_allocations.contains_key(&candidate) {
            port_allocations.insert(
                candidate,
                PortAllocation {
                    port: candidate,
                    token: token.clone(),
                    client_addr,
                },
            );
            return AllocationResult::Allocated(candidate);
        }
    }

    AllocationResult::Full
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        SharedServiceLimits, SharedServicePortRange, SharedServiceQueueConfig, SharedServiceToken,
    };
    use crate::runtime::AppRuntime;
    use std::fs;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UdpSocket;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    const PROXY_V2_SIGNATURE: &[u8; 12] = b"\r\n\r\n\0\r\nQUIT\n";

    #[tokio::test]
    async fn shared_relay_reports_host_metrics_over_control_port() -> Result<()> {
        let control_port = free_tcp_port().await?;
        let public_port = free_dual_stack_port().await?;
        let relay = spawn_test_relay(control_port, public_port);

        let response = send_control(control_port, "HOST_METRICS\n").await?;
        assert!(response.starts_with("HOST_METRICS cpu="));
        assert!(response.contains(" memory="));
        assert!(response.contains(" load1="));
        assert!(response.contains(" load5="));
        assert!(response.contains(" load15="));
        assert!(response.contains(" uptime="));
        assert!(response.contains(" sessions="));

        relay.abort();
        Ok(())
    }

    #[tokio::test]
    async fn shared_relay_forwards_tcp_through_client_tunnel() -> Result<()> {
        let control_port = free_tcp_port().await?;
        let public_port = free_dual_stack_port().await?;
        let echo_port = start_tcp_echo().await?;
        let relay = spawn_test_relay(control_port, public_port);

        let response =
            send_control(control_port, &format!("CONNECT 127.0.0.1:{echo_port}\n")).await?;
        let allocated = parse_test_public_port(&response)?;
        assert_eq!(allocated, public_port);

        let mut tunnel_tasks = Vec::new();
        for _ in 0..4 {
            tunnel_tasks.push(tokio::spawn(async move {
                let mut tunnel = TcpStream::connect(("127.0.0.1", control_port)).await?;
                tunnel
                    .write_all(format!("TUNNEL {allocated}\n").as_bytes())
                    .await?;

                let mut start = [0u8; 6];
                tunnel.read_exact(&mut start).await?;
                assert_eq!(&start, b"START\n");

                let mut local = TcpStream::connect(("127.0.0.1", echo_port)).await?;
                let _ = tokio::io::copy_bidirectional(&mut tunnel, &mut local).await?;
                Ok::<_, anyhow::Error>(())
            }));
        }

        let (first, second) = tokio::try_join!(
            tcp_roundtrip(public_port, b"hello over tcp 1"),
            tcp_roundtrip(public_port, b"hello over tcp 2"),
        )?;
        assert_eq!(first, b"hello over tcp 1");
        assert_eq!(second, b"hello over tcp 2");

        relay.abort();
        for task in tunnel_tasks {
            task.abort();
        }
        Ok(())
    }

    #[tokio::test]
    async fn shared_relay_forwards_udp_through_client_tunnel() -> Result<()> {
        let control_port = free_tcp_port().await?;
        let public_port = free_dual_stack_port().await?;
        let echo_port = start_udp_echo().await?;
        let relay = spawn_test_relay(control_port, public_port);

        let response =
            send_control(control_port, &format!("CONNECT 127.0.0.1:{echo_port}\n")).await?;
        let allocated = parse_test_public_port(&response)?;
        assert_eq!(allocated, public_port);
        wait_for_udp_port(public_port).await?;

        let tunnel_task = tokio::spawn(async move {
            let mut tunnel = TcpStream::connect(("127.0.0.1", control_port)).await?;
            tunnel
                .write_all(format!("UDP_TUNNEL {allocated}\n").as_bytes())
                .await?;
            let mut ready = [0u8; 6];
            tunnel.read_exact(&mut ready).await?;
            assert_eq!(&ready, b"READY\n");
            let local = UdpSocket::bind("127.0.0.1:0").await?;
            let mut buf = vec![0u8; 65_507];

            for _ in 0..2 {
                let (remote_addr, payload) = read_udp_frame(&mut tunnel).await?;
                local.send_to(&payload, ("127.0.0.1", echo_port)).await?;
                let (len, _) = local.recv_from(&mut buf).await?;
                write_udp_frame(&mut tunnel, remote_addr, &buf[..len]).await?;
            }
            Ok::<_, anyhow::Error>(())
        });

        let (first, second) = tokio::try_join!(
            udp_roundtrip(public_port, b"hello over udp 1"),
            udp_roundtrip(public_port, b"hello over udp 2"),
        )?;
        assert_eq!(first, b"hello over udp 1");
        assert_eq!(second, b"hello over udp 2");

        relay.abort();
        tunnel_task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn shared_relay_prepends_haproxy_header_for_tcp_tunnel() -> Result<()> {
        let control_port = free_tcp_port().await?;
        let public_port = free_dual_stack_port().await?;
        let (received_tx, received_rx) = oneshot::channel();
        let local_listener = TcpListener::bind("127.0.0.1:0").await?;
        let local_port = local_listener.local_addr()?.port();
        let relay = spawn_test_relay(control_port, public_port);

        tokio::spawn(async move {
            if let Ok((mut socket, _)) = local_listener.accept().await {
                let mut buf = vec![0u8; 128];
                if let Ok(len) = socket.read(&mut buf).await {
                    buf.truncate(len);
                    let _ = received_tx.send(buf);
                }
            }
        });

        let response =
            send_control(control_port, &format!("CONNECT 127.0.0.1:{local_port}\n")).await?;
        let allocated = parse_test_public_port(&response)?;
        assert_eq!(allocated, public_port);

        let tunnel_task = tokio::spawn(async move {
            let mut tunnel = TcpStream::connect(("127.0.0.1", control_port)).await?;
            tunnel
                .write_all(format!("TUNNEL {allocated} HAPROXY\n").as_bytes())
                .await?;

            let mut start = [0u8; 6];
            tunnel.read_exact(&mut start).await?;
            assert_eq!(&start, b"START\n");

            let mut local = TcpStream::connect(("127.0.0.1", local_port)).await?;
            let _ = tokio::io::copy_bidirectional(&mut tunnel, &mut local).await?;
            Ok::<_, anyhow::Error>(())
        });

        let mut public = TcpStream::connect(("127.0.0.1", public_port)).await?;
        public.write_all(b"hello tcp").await?;

        let received = timeout(Duration::from_secs(5), received_rx).await??;
        assert!(received.starts_with(PROXY_V2_SIGNATURE));
        assert!(received.ends_with(b"hello tcp"));

        relay.abort();
        tunnel_task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn shared_relay_prepends_haproxy_header_for_udp_tunnel() -> Result<()> {
        let control_port = free_tcp_port().await?;
        let public_port = free_dual_stack_port().await?;
        let backend = UdpSocket::bind("127.0.0.1:0").await?;
        let backend_port = backend.local_addr()?.port();
        let (received_tx, received_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let relay = spawn_test_relay(control_port, public_port);

        tokio::spawn(async move {
            let mut buf = vec![0u8; 512];
            if let Ok((len, _)) = backend.recv_from(&mut buf).await {
                buf.truncate(len);
                let _ = received_tx.send(buf);
            }
        });

        let response =
            send_control(control_port, &format!("CONNECT 127.0.0.1:{backend_port}\n")).await?;
        let allocated = parse_test_public_port(&response)?;
        assert_eq!(allocated, public_port);
        wait_for_udp_port(public_port).await?;

        let tunnel_task = tokio::spawn(async move {
            let mut tunnel = TcpStream::connect(("127.0.0.1", control_port)).await?;
            tunnel
                .write_all(format!("UDP_TUNNEL {allocated} HAPROXY\n").as_bytes())
                .await?;
            let mut ready = [0u8; 6];
            tunnel.read_exact(&mut ready).await?;
            assert_eq!(&ready, b"READY\n");
            let _ = ready_tx.send(());
            let local = UdpSocket::bind("127.0.0.1:0").await?;

            let (_, payload) = read_udp_frame(&mut tunnel).await?;
            local.send_to(&payload, ("127.0.0.1", backend_port)).await?;
            Ok::<_, anyhow::Error>(())
        });

        let client = UdpSocket::bind("127.0.0.1:0").await?;
        timeout(Duration::from_secs(5), ready_rx).await??;
        client
            .send_to(b"hello udp", ("127.0.0.1", public_port))
            .await?;

        let received = timeout(Duration::from_secs(5), received_rx).await??;
        assert!(received.starts_with(PROXY_V2_SIGNATURE));
        assert!(received.ends_with(b"hello udp"));

        relay.abort();
        tunnel_task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn shared_relay_rewrites_bedrock_pong_to_public_udp_port() -> Result<()> {
        let control_port = free_tcp_port().await?;
        let public_port = free_dual_stack_port().await?;
        let relay = spawn_test_relay(control_port, public_port);

        let response = send_control(control_port, "CONNECT 127.0.0.1:19132\n").await?;
        let allocated = parse_test_public_port(&response)?;
        assert_eq!(allocated, public_port);
        wait_for_udp_port(public_port).await?;

        let tunnel_task = tokio::spawn(async move {
            let mut tunnel = TcpStream::connect(("127.0.0.1", control_port)).await?;
            tunnel
                .write_all(format!("UDP_TUNNEL {allocated}\n").as_bytes())
                .await?;
            let mut ready = [0u8; 6];
            tunnel.read_exact(&mut ready).await?;
            assert_eq!(&ready, b"READY\n");

            let (remote_addr, _) = read_udp_frame(&mut tunnel).await?;
            let pong = bedrock_pong_with_ports(19132);
            write_udp_frame(&mut tunnel, remote_addr, &pong).await?;
            Ok::<_, anyhow::Error>(())
        });

        let response = udp_roundtrip(public_port, b"bedrock ping").await?;
        let text = String::from_utf8_lossy(&response);
        assert!(
            text.contains(&format!(";{public_port};{public_port};")),
            "pong was not rewritten to public port {public_port}: {text}"
        );

        relay.abort();
        tunnel_task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn shared_relay_reloads_tokens_from_config_file() -> Result<()> {
        let control_port = free_tcp_port().await?;
        let public_port = free_dual_stack_port().await?;
        let config_path = temp_config_path("shared-relay-token-reload");
        write_shared_relay_config(&config_path, control_port, public_port, "old-token")?;

        let config = ProxyConfig::load(&config_path)?.shared_service.unwrap();
        let runtime = Arc::new(AppRuntime::new(
            false,
            false,
            Vec::new(),
            crate::ddos_guard::DdosGuardSettings::default(),
        ));
        let relay = tokio::spawn({
            let config_path = config_path.clone();
            async move {
                let _ = start_shared_relay(config, Some(config_path), runtime).await;
            }
        });

        wait_for_tcp_port(control_port).await?;
        assert!(send_control(control_port, "TOKEN old-token\n")
            .await?
            .starts_with("OK"));
        assert!(send_control(control_port, "TOKEN new-token\n")
            .await?
            .starts_with("ERROR"));

        write_shared_relay_config(&config_path, control_port, public_port, "new-token")?;

        assert!(send_control(control_port, "TOKEN new-token\n")
            .await?
            .starts_with("OK"));
        assert!(
            send_control(control_port, "CONNECT new-token:127.0.0.1:19132\n")
                .await?
                .starts_with("OK")
        );

        relay.abort();
        let _ = fs::remove_file(config_path);
        Ok(())
    }

    #[tokio::test]
    async fn shared_relay_queues_when_public_ports_are_exhausted() -> Result<()> {
        let control_port = free_tcp_port().await?;
        let public_port = free_dual_stack_port().await?;
        let relay = spawn_test_relay_with_queue(control_port, public_port, 1);

        let first = send_control(control_port, "CONNECT 127.0.0.1:19132\n").await?;
        let allocated = parse_test_public_port(&first)?;
        assert_eq!(allocated, public_port);

        let queued =
            tokio::spawn(
                async move { send_control(control_port, "CONNECT 127.0.0.1:19133\n").await },
            );

        timeout(Duration::from_secs(5), async {
            loop {
                let stats = send_control(control_port, "STATS\n").await?;
                if stats.contains("waiting=1") && stats.contains("queue_max=1") {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;

        let full = send_control(control_port, "CONNECT 127.0.0.1:19134\n").await?;
        assert_eq!(full.trim(), "ERROR Waiting queue full");

        let released = send_control(control_port, &format!("RELEASE {public_port}\n")).await?;
        assert_eq!(released.trim(), "OK Released");

        let second = timeout(Duration::from_secs(5), queued).await???;
        let allocated_after_wait = parse_test_public_port(&second)?;
        assert_eq!(allocated_after_wait, public_port);

        let released = send_control(control_port, &format!("RELEASE {public_port}\n")).await?;
        assert_eq!(released.trim(), "OK Released");

        relay.abort();
        Ok(())
    }

    #[tokio::test]
    async fn shared_relay_allows_priority_token_to_wait_even_when_queue_is_full() -> Result<()> {
        let control_port = free_tcp_port().await?;
        let public_port = free_dual_stack_port().await?;
        let relay = spawn_test_relay_with_config(
            control_port,
            SharedServicePortRange {
                start: public_port,
                end: public_port,
            },
            1,
            true,
            vec![SharedServiceToken {
                id: String::new(),
                name: "priority".to_string(),
                token: "vip-token".to_string(),
                token_hash: String::new(),
                scopes: Vec::new(),
                expires_at: None,
                created_at: None,
                last_used_at: None,
                issuer_id: None,
                enabled: true,
                fixed_port: None,
                priority: 100,
                limits: SharedServiceLimits::default(),
            }],
        );

        let first = send_control(control_port, "CONNECT 127.0.0.1:19132\n").await?;
        let allocated = parse_test_public_port(&first)?;
        assert_eq!(allocated, public_port);

        let queued_normal =
            tokio::spawn(
                async move { send_control(control_port, "CONNECT 127.0.0.1:19133\n").await },
            );

        timeout(Duration::from_secs(5), async {
            loop {
                let stats = send_control(control_port, "STATS\n").await?;
                if stats.contains("waiting=1") {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;

        let queued_priority = tokio::spawn(async move {
            send_control(control_port, "CONNECT vip-token:127.0.0.1:19134\n").await
        });

        timeout(Duration::from_secs(5), async {
            loop {
                let stats = send_control(control_port, "STATS\n").await?;
                if stats.contains("waiting=1") && stats.contains("waiting_priority=1") {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await??;

        let full = send_control(control_port, "CONNECT 127.0.0.1:19135\n").await?;
        assert_eq!(full.trim(), "ERROR Waiting queue full");

        let released = send_control(control_port, &format!("RELEASE {public_port}\n")).await?;
        assert_eq!(released.trim(), "OK Released");

        let _ = timeout(Duration::from_secs(5), queued_normal).await???;

        let released = send_control(control_port, &format!("RELEASE {public_port}\n")).await?;
        assert_eq!(released.trim(), "OK Released");

        let priority_result = timeout(Duration::from_secs(5), queued_priority).await???;
        assert!(priority_result.starts_with("OK"), "{priority_result}");

        let released = send_control(control_port, &format!("RELEASE {public_port}\n")).await?;
        assert_eq!(released.trim(), "OK Released");

        relay.abort();
        Ok(())
    }

    #[tokio::test]
    async fn shared_relay_rejects_second_active_relay_for_same_token() -> Result<()> {
        let control_port = free_tcp_port().await?;
        let first_public_port = free_dual_stack_port().await?;
        let second_public_port = free_dual_stack_port().await?;
        let relay = spawn_test_relay_with_config(
            control_port,
            SharedServicePortRange {
                start: first_public_port.min(second_public_port),
                end: first_public_port.max(second_public_port),
            },
            128,
            false,
            vec![SharedServiceToken {
                id: String::new(),
                name: "single-use".to_string(),
                token: "single-token".to_string(),
                token_hash: String::new(),
                scopes: Vec::new(),
                expires_at: None,
                created_at: None,
                last_used_at: None,
                issuer_id: None,
                enabled: true,
                fixed_port: None,
                priority: 0,
                limits: SharedServiceLimits::default(),
            }],
        );

        let first = send_control(control_port, "CONNECT single-token:127.0.0.1:19132\n").await?;
        assert!(first.starts_with("OK"), "{first}");
        let allocated = parse_test_public_port(&first)?;

        let second = send_control(control_port, "CONNECT single-token:127.0.0.1:19133\n").await?;
        assert_eq!(second.trim(), "ERROR Token already has an active relay");

        let released = send_control(control_port, &format!("RELEASE {allocated}\n")).await?;
        assert_eq!(released.trim(), "OK Released");

        let third = send_control(control_port, "CONNECT single-token:127.0.0.1:19134\n").await?;
        assert!(third.starts_with("OK"), "{third}");
        let allocated = parse_test_public_port(&third)?;
        let released = send_control(control_port, &format!("RELEASE {allocated}\n")).await?;
        assert_eq!(released.trim(), "OK Released");

        relay.abort();
        Ok(())
    }

    #[tokio::test]
    async fn shared_relay_rejects_invalid_token_even_when_anonymous_access_is_allowed() -> Result<()>
    {
        let control_port = free_tcp_port().await?;
        let public_port = free_dual_stack_port().await?;
        let relay = spawn_test_relay_with_config(
            control_port,
            SharedServicePortRange {
                start: public_port,
                end: public_port,
            },
            128,
            true,
            Vec::new(),
        );

        assert_eq!(
            send_control(control_port, "TOKEN\n").await?.trim(),
            "OK Anonymous allowed"
        );

        let anonymous = send_control(control_port, "CONNECT 127.0.0.1:19132\n").await?;
        assert!(anonymous.starts_with("OK"), "{anonymous}");

        assert_eq!(
            send_control(control_port, "TOKEN aaaaaaaaaaaaaaaaaaa\n")
                .await?
                .trim(),
            "ERROR Invalid token"
        );
        assert_eq!(
            send_control(
                control_port,
                "CONNECT aaaaaaaaaaaaaaaaaaa:127.0.0.1:19133\n"
            )
            .await?
            .trim(),
            "ERROR Invalid token"
        );

        relay.abort();
        Ok(())
    }

    fn spawn_test_relay(control_port: u16, public_port: u16) -> tokio::task::JoinHandle<()> {
        spawn_test_relay_with_queue(control_port, public_port, 128)
    }

    fn spawn_test_relay_with_queue(
        control_port: u16,
        public_port: u16,
        queue_max_size: usize,
    ) -> tokio::task::JoinHandle<()> {
        spawn_test_relay_with_config(
            control_port,
            SharedServicePortRange {
                start: public_port,
                end: public_port,
            },
            queue_max_size,
            true,
            Vec::<SharedServiceToken>::new(),
        )
    }

    fn spawn_test_relay_with_config(
        control_port: u16,
        port_range: SharedServicePortRange,
        queue_max_size: usize,
        allow_anonymous: bool,
        tokens: Vec<SharedServiceToken>,
    ) -> tokio::task::JoinHandle<()> {
        let config = SharedServiceConfig {
            enabled: true,
            control_bind: format!("127.0.0.1:{control_port}"),
            public_bind: "127.0.0.1".to_string(),
            public_host: "127.0.0.1".to_string(),
            port_range,
            server_salt: String::new(),
            auth_tokens: Vec::new(),
            allow_anonymous,
            queue: SharedServiceQueueConfig {
                enabled: true,
                max_size: queue_max_size,
            },
            tokens,
            defaults: SharedServiceLimits::default(),
            maximums: SharedServiceLimits::default(),
        };
        let runtime = Arc::new(AppRuntime::new(
            false,
            false,
            Vec::new(),
            crate::ddos_guard::DdosGuardSettings::default(),
        ));
        tokio::spawn(async move {
            let _ = start_shared_relay(config, None, runtime).await;
        })
    }

    fn temp_config_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("{name}-{nanos}.yml"))
    }

    fn write_shared_relay_config(
        path: &PathBuf,
        control_port: u16,
        public_port: u16,
        token: &str,
    ) -> Result<()> {
        fs::write(
            path,
            format!(
                r#"endpoint: 0
useRestApi: false
savePlayerIP: false
debug: false
sharedService:
  enabled: true
  controlBind: "127.0.0.1:{control_port}"
  publicBind: "127.0.0.1"
  publicHost: "127.0.0.1"
  portRange:
    start: {public_port}
    end: {public_port}
  allowAnonymous: false
  authTokens: []
  tokens:
    - name: live
      token: "{token}"
      enabled: true
      priority: 0
listeners: []
"#
            ),
        )?;
        Ok(())
    }

    async fn start_tcp_echo() -> Result<u16> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = socket.split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                });
            }
        });
        Ok(port)
    }

    async fn start_udp_echo() -> Result<u16> {
        let socket = UdpSocket::bind("127.0.0.1:0").await?;
        let port = socket.local_addr()?.port();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65_507];
            while let Ok((len, remote)) = socket.recv_from(&mut buf).await {
                let _ = socket.send_to(&buf[..len], remote).await;
            }
        });
        Ok(port)
    }

    async fn send_control(control_port: u16, command: &str) -> Result<String> {
        wait_for_tcp_port(control_port).await?;
        let mut stream = TcpStream::connect(("127.0.0.1", control_port)).await?;
        stream.write_all(command.as_bytes()).await?;
        let mut response = String::new();
        stream.read_to_string(&mut response).await?;
        Ok(response)
    }

    async fn tcp_roundtrip(port: u16, payload: &[u8]) -> Result<Vec<u8>> {
        let started = tokio::time::Instant::now();
        loop {
            match timeout(Duration::from_secs(2), async {
                let mut public = TcpStream::connect(("127.0.0.1", port)).await?;
                public.write_all(payload).await?;
                let mut buf = vec![0u8; payload.len()];
                public.read_exact(&mut buf).await?;
                Ok::<_, anyhow::Error>(buf)
            })
            .await
            {
                Ok(Ok(buf)) => return Ok(buf),
                Ok(Err(_)) | Err(_) => {
                    anyhow::ensure!(
                        started.elapsed() < Duration::from_secs(5),
                        "TCP roundtrip through public port {port} did not complete"
                    );
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    async fn udp_roundtrip(port: u16, payload: &[u8]) -> Result<Vec<u8>> {
        let client = UdpSocket::bind("127.0.0.1:0").await?;
        let started = tokio::time::Instant::now();
        let mut buf = vec![0u8; 128];
        loop {
            client.send_to(payload, ("127.0.0.1", port)).await?;
            match timeout(Duration::from_millis(300), client.recv(&mut buf)).await {
                Ok(Ok(len)) => return Ok(buf[..len].to_vec()),
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => {
                    anyhow::ensure!(
                        started.elapsed() < Duration::from_secs(5),
                        "UDP roundtrip through public port {port} did not complete"
                    );
                }
            }
        }
    }

    fn parse_test_public_port(response: &str) -> Result<u16> {
        let parts = response.split_whitespace().collect::<Vec<_>>();
        anyhow::ensure!(
            parts.len() >= 2 && parts[0] == "OK",
            "bad response: {response}"
        );
        Ok(parts[1].parse()?)
    }

    async fn wait_for_tcp_port(port: u16) -> Result<()> {
        let started = tokio::time::Instant::now();
        loop {
            if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                return Ok(());
            }
            anyhow::ensure!(
                started.elapsed() < Duration::from_secs(5),
                "TCP port {port} did not open"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn wait_for_udp_port(port: u16) -> Result<()> {
        let started = tokio::time::Instant::now();
        loop {
            match UdpSocket::bind(("127.0.0.1", port)).await {
                Ok(socket) => {
                    drop(socket);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(_) => return Ok(()),
            }
            anyhow::ensure!(
                started.elapsed() < Duration::from_secs(5),
                "UDP port {port} did not open"
            );
        }
    }

    async fn free_tcp_port() -> Result<u16> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        Ok(listener.local_addr()?.port())
    }

    async fn free_dual_stack_port() -> Result<u16> {
        for _ in 0..32 {
            let tcp = TcpListener::bind("127.0.0.1:0").await?;
            let port = tcp.local_addr()?.port();
            if let Ok(udp) = UdpSocket::bind(("127.0.0.1", port)).await {
                drop(udp);
                drop(tcp);
                return Ok(port);
            }
        }
        anyhow::bail!("failed to reserve a TCP/UDP test port")
    }

    fn bedrock_pong_with_ports(port: u16) -> Vec<u8> {
        let motd = format!(
            "MCPE;Dedicated Server;390;1.20.0;0;10;123456789;World;Survival;1;{port};{port};"
        );
        let mut payload = Vec::new();
        payload.push(0x1c);
        payload.extend_from_slice(&0u64.to_be_bytes());
        payload.extend_from_slice(&0u64.to_be_bytes());
        payload.extend_from_slice(&[
            0x00, 0xff, 0xff, 0x00, 0xfe, 0xfe, 0xfe, 0xfe, 0xfd, 0xfd, 0xfd, 0xfd, 0x12, 0x34,
            0x56, 0x78,
        ]);
        payload.extend_from_slice(&(motd.len() as u16).to_be_bytes());
        payload.extend_from_slice(motd.as_bytes());
        payload
    }
}

async fn handle_udp_associate(
    _request: &str,
    _state: &Arc<SharedRelayState>,
    _config: &SharedServiceConfig,
) -> Result<String> {
    Ok("OK UDP associated\n".to_string())
}

async fn handle_token_validation(
    request: &str,
    state: &Arc<SharedRelayState>,
    config: &SharedServiceConfig,
) -> Result<String> {
    let parts: Vec<&str> = request.split_whitespace().collect();
    if parts.len() < 2 {
        let auth_config = shared_service_auth_config(state, config).await;
        return if auth_config.allow_anonymous {
            Ok("OK Anonymous allowed\n".to_string())
        } else {
            Ok("ERROR Token required\n".to_string())
        };
    }

    let token = parts[1];
    let auth_config = shared_service_auth_config(state, config).await;

    if shared_token_is_valid(&auth_config, token) {
        Ok("OK Token valid\n".to_string())
    } else {
        Ok("ERROR Invalid token\n".to_string())
    }
}

async fn handle_stats(state: &Arc<SharedRelayState>) -> Result<String> {
    let tcp_count = state.tcp_connections.read().await.len();
    let udp_count = state.udp_peers.read().await.len();
    let port_count = state.port_allocations.read().await.len();
    let tunnel_count = state
        .tcp_tunnels
        .lock()
        .await
        .values()
        .map(VecDeque::len)
        .sum::<usize>();
    let waiting_clients = *state.waiting_clients.lock().await;
    let waiting_priority_clients = *state.waiting_priority_clients.lock().await;
    let queue_max_size = state.config.queue.max_size;

    Ok(format!(
        "STAT tcp={tcp_count} udp={udp_count} ports={port_count} tunnels={tunnel_count} waiting={waiting_clients} waiting_priority={waiting_priority_clients} queue_max={queue_max_size} queue_enabled={}\n",
        state.config.queue.enabled
    ))
}

async fn handle_tcp_tunnel(
    request: &str,
    stream: TcpStream,
    state: &Arc<SharedRelayState>,
) -> Result<()> {
    let parts: Vec<&str> = request.split_whitespace().collect();
    if !(2..=3).contains(&parts.len()) {
        return Ok(());
    }

    let port = match parts[1].parse::<u16>() {
        Ok(port) => port,
        Err(_) => return Ok(()),
    };

    if !state.port_allocations.read().await.contains_key(&port) {
        return Ok(());
    }

    let haproxy = parts
        .get(2)
        .is_some_and(|part| part.eq_ignore_ascii_case("HAPROXY"));
    apply_tcp_nodelay(&stream, "shared relay tcp tunnel");
    apply_tcp_keepalive(&stream, "shared relay tcp tunnel");
    state
        .tcp_tunnels
        .lock()
        .await
        .entry(port)
        .or_default()
        .push_back(ClientTcpTunnel { stream, haproxy });
    debug!(
        "Queued client tunnel for relay port {} (haproxy={})",
        port, haproxy
    );
    Ok(())
}

async fn handle_udp_tunnel(
    request: &str,
    mut stream: TcpStream,
    state: &Arc<SharedRelayState>,
) -> Result<()> {
    let parts: Vec<&str> = request.split_whitespace().collect();
    if !(2..=3).contains(&parts.len()) {
        return Ok(());
    }

    let port = match parts[1].parse::<u16>() {
        Ok(port) => port,
        Err(_) => return Ok(()),
    };

    if !state.port_allocations.read().await.contains_key(&port) {
        return Ok(());
    }

    let haproxy = parts
        .get(2)
        .is_some_and(|part| part.eq_ignore_ascii_case("HAPROXY"));
    apply_tcp_nodelay(&stream, "shared relay udp tunnel");
    apply_tcp_keepalive(&stream, "shared relay udp tunnel");
    let Some(socket) = state.udp_sockets.lock().await.get(&port).cloned() else {
        return Ok(());
    };

    let (tx, mut rx) = mpsc::channel::<UdpRelayPacket>(512);
    let registered_tunnel = tx.clone();
    state.udp_tunnels.lock().await.insert(port, tx);

    stream.write_all(b"READY\n").await?;
    let (mut reader, mut writer) = stream.into_split();
    let write_task = tokio::spawn(async move {
        let mut proxy_header_sent = HashSet::<SocketAddr>::new();
        while let Some(packet) = rx.recv().await {
            let send_proxy_header = haproxy
                && (is_offline_ping(&packet.payload)
                    || !proxy_header_sent.contains(&packet.remote_addr));
            let payload = if send_proxy_header {
                let header = build_proxy_v2_header(
                    packet.remote_addr.ip(),
                    packet.remote_addr.port(),
                    packet.destination_addr.ip(),
                    packet.destination_addr.port(),
                    true,
                );
                if !is_offline_ping(&packet.payload) {
                    proxy_header_sent.insert(packet.remote_addr);
                }
                [header, packet.payload].concat()
            } else {
                packet.payload
            };

            if write_udp_frame(&mut writer, packet.remote_addr, &payload)
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let cache_state = Arc::clone(state);
    let read_task = tokio::spawn(async move {
        while let Ok((remote_addr, payload)) = read_udp_frame(&mut reader).await {
            debug!(
                "[UDP SEND] Received response from tunnel: {} bytes to send to {}",
                payload.len(),
                remote_addr
            );
            let payload = if let Some(rewritten) = rewrite_unconnected_pong_ports(&payload, port) {
                debug!(
                    "[UDP SEND] Rewrote Bedrock pong port for {}: before={} after={}",
                    remote_addr,
                    describe_unconnected_pong(&payload).unwrap_or_else(|| "unparsed".to_string()),
                    describe_unconnected_pong(&rewritten).unwrap_or_else(|| "unparsed".to_string())
                );
                rewritten
            } else {
                if payload.first().copied() == Some(0x1c) {
                    debug!(
                        "[UDP SEND] Bedrock pong port rewrite skipped: {}",
                        describe_unconnected_pong(&payload)
                            .unwrap_or_else(|| { format!("unparsed pong len={}", payload.len()) })
                    );
                }
                payload
            };

            if is_unconnected_pong(&payload) {
                cache_state
                    .udp_cached_pongs
                    .write()
                    .await
                    .insert(udp_peer_key(port, remote_addr), payload.clone());
            }

            let socket_addr = socket
                .local_addr()
                .unwrap_or_else(|_| "UNKNOWN".parse().unwrap());
            match socket.send_to(&payload, remote_addr).await {
                Ok(sent) => {
                    debug!(
                        "[UDP SEND] Successfully sent {} bytes from {} to {} on port {} (first 20 bytes: {:?})",
                        sent,
                        socket_addr,
                        remote_addr,
                        port,
                        &payload[..payload.len().min(20)]
                    );
                }
                Err(e) => {
                    warn!(
                        "[UDP SEND] Failed to send {} bytes from {} to {} on port {}: {}",
                        payload.len(),
                        socket_addr,
                        remote_addr,
                        port,
                        e
                    );
                }
            }
        }
    });

    let _ = tokio::join!(write_task, read_task);
    let mut udp_tunnels = state.udp_tunnels.lock().await;
    if udp_tunnels
        .get(&port)
        .is_some_and(|current| current.same_channel(&registered_tunnel))
    {
        udp_tunnels.remove(&port);
    }
    Ok(())
}

async fn write_udp_frame<W>(writer: &mut W, remote_addr: SocketAddr, payload: &[u8]) -> Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    let remote = remote_addr.to_string();
    let remote_bytes = remote.as_bytes();
    let mut frame = Vec::with_capacity(2 + remote_bytes.len() + 4 + payload.len());
    frame.extend_from_slice(&(remote_bytes.len() as u16).to_be_bytes());
    frame.extend_from_slice(remote_bytes);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    writer.write_all(&frame).await?;
    Ok(())
}

async fn read_udp_frame<R>(reader: &mut R) -> Result<(SocketAddr, Vec<u8>)>
where
    R: AsyncReadExt + Unpin,
{
    let addr_len = reader.read_u16().await? as usize;
    if addr_len == 0 || addr_len > MAX_UDP_FRAME_ADDR_LEN {
        anyhow::bail!("invalid UDP frame address length: {addr_len}");
    }
    let mut addr_bytes = vec![0u8; addr_len];
    reader.read_exact(&mut addr_bytes).await?;
    let addr_text = String::from_utf8(addr_bytes)?;
    let remote_addr = addr_text.parse::<SocketAddr>()?;
    let payload_len = reader.read_u32().await? as usize;
    if payload_len > MAX_UDP_FRAME_PAYLOAD_LEN {
        anyhow::bail!("UDP frame payload length exceeds limit: {payload_len}");
    }
    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload).await?;
    Ok((remote_addr, payload))
}

async fn handle_list_allocations(state: &Arc<SharedRelayState>) -> Result<String> {
    let allocations = state.port_allocations.read().await;
    if allocations.is_empty() {
        return Ok("LIST empty\n".to_string());
    }

    let mut lines = Vec::new();
    for (port, alloc) in allocations.iter() {
        lines.push(format!(
            "  port={} token={} client={}",
            port,
            alloc.token.as_deref().unwrap_or("anonymous"),
            alloc.client_addr
        ));
    }

    Ok(format!(
        "LIST {}\n{}\n",
        allocations.len(),
        lines.join("\n")
    ))
}

async fn handle_release(
    request: &str,
    state: &Arc<SharedRelayState>,
    config: &SharedServiceConfig,
) -> Result<String> {
    let parts: Vec<&str> = request.split_whitespace().collect();
    if parts.len() != 2 {
        return Ok("ERROR Usage: RELEASE <port>\n".to_string());
    }

    let port = match parts[1].parse::<u16>() {
        Ok(port) => port,
        Err(_) => return Ok("ERROR Invalid port\n".to_string()),
    };

    let removed = state.port_allocations.write().await.remove(&port).is_some();
    if removed {
        let wake_addr = format!("127.0.0.1:{port}");
        tokio::spawn(async move {
            let _ = TcpStream::connect(wake_addr).await;
        });
        tokio::spawn(async move {
            if let Ok(socket) = UdpSocket::bind("127.0.0.1:0").await {
                let _ = socket.send_to(&[], format!("127.0.0.1:{port}")).await;
            }
        });
        state.tcp_tunnels.lock().await.remove(&port);
        state.udp_tunnels.lock().await.remove(&port);
        state.udp_sockets.lock().await.remove(&port);
        state.allocation_notify.notify_one();
        info!("Released relay port {} by client request", port);
        Ok("OK Released\n".to_string())
    } else if port >= config.port_range.start && port <= config.port_range.end {
        Ok("OK Not allocated\n".to_string())
    } else {
        Ok("ERROR Port outside shared relay range\n".to_string())
    }
}

pub async fn start_relay_port(
    port: u16,
    target_host: String,
    target_port: u16,
    token: Option<String>,
    _config: Arc<SharedServiceConfig>,
    state: Arc<SharedRelayState>,
) -> Result<()> {
    let bind_addr = format!("0.0.0.0:{port}");
    let listener = TcpListener::bind(&bind_addr).await?;

    info!(
        "Relay port {} listening for {} -> {}:{}",
        port,
        token.as_deref().unwrap_or("anonymous"),
        target_host,
        target_port
    );

    loop {
        match listener.accept().await {
            Ok((client_stream, client_addr)) => {
                apply_tcp_nodelay(&client_stream, "shared relay public client");
                apply_tcp_keepalive(&client_stream, "shared relay public client");
                if !state.port_allocations.read().await.contains_key(&port) {
                    info!("Relay port {} released, stopping listener", port);
                    return Ok(());
                }

                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    if let Err(e) =
                        relay_tcp_connection(client_stream, client_addr, port, state).await
                    {
                        debug!("Relay error on port {}: {}", port, e);
                    }
                });
            }
            Err(e) => {
                error!("Failed to accept on relay port {port}: {e}");
            }
        }
    }
}

async fn start_udp_relay_port(
    port: u16,
    config: Arc<SharedServiceConfig>,
    state: Arc<SharedRelayState>,
) -> Result<()> {
    let bind_addr = format!("{}:{}", config.public_bind, port);
    let socket = Arc::new(UdpSocket::bind(&bind_addr).await?);

    let local_addr = socket.local_addr()?;
    info!("UDP relay port {} listening on {}", port, local_addr);

    state.udp_sockets.lock().await.insert(port, socket.clone());

    let mut buf = vec![0u8; 65_507];
    loop {
        let (len, remote_addr) = socket.recv_from(&mut buf).await?;
        debug!(
            "[UDP RECV] Received {} bytes from {} on port {}",
            len, remote_addr, port
        );

        if !state.port_allocations.read().await.contains_key(&port) {
            state.udp_sockets.lock().await.remove(&port);
            clear_udp_cached_pongs_for_port(&state, port).await;
            state.allocation_notify.notify_one();
            return Ok(());
        }

        if is_offline_ping(&buf[..len]) {
            if let (Some(cached_pong), Some(timestamp)) = (
                state
                    .udp_cached_pongs
                    .read()
                    .await
                    .get(&udp_peer_key(port, remote_addr))
                    .cloned(),
                buf.get(1..9),
            ) {
                let immediate_pong = rewrite_unconnected_pong_timestamp(&cached_pong, timestamp)
                    .unwrap_or_else(|| cached_pong.clone());
                match socket.send_to(&immediate_pong, remote_addr).await {
                    Ok(sent) => {
                        debug!(
                            "[UDP SEND] Sent cached Bedrock pong {} bytes to {} on port {}: {}",
                            sent,
                            remote_addr,
                            port,
                            describe_unconnected_pong(&immediate_pong)
                                .unwrap_or_else(|| format!("len={}", immediate_pong.len()))
                        );
                    }
                    Err(err) => {
                        debug!(
                            "[UDP SEND] Cached Bedrock pong send to {} on port {} failed: {}",
                            remote_addr, port, err
                        );
                    }
                }
            }
        }

        let tunnel = state.udp_tunnels.lock().await.get(&port).cloned();
        if let Some(tunnel) = tunnel {
            if let Err(err) = tunnel.try_send(UdpRelayPacket {
                remote_addr,
                destination_addr: local_addr,
                payload: buf[..len].to_vec(),
            }) {
                debug!("Dropped UDP datagram on port {port} (tunnel backpressure/closed): {err}");
            }
        } else {
            debug!(
                "Dropped UDP datagram on {} because no client tunnel is ready",
                port
            );
        }
    }
}

fn udp_peer_key(port: u16, remote_addr: SocketAddr) -> String {
    format!("{port}:{remote_addr}")
}

async fn clear_udp_cached_pongs_for_port(state: &SharedRelayState, port: u16) {
    let prefix = format!("{port}:");
    state
        .udp_cached_pongs
        .write()
        .await
        .retain(|key, _| !key.starts_with(&prefix));
}

async fn relay_tcp_connection(
    mut client_stream: TcpStream,
    client_addr: SocketAddr,
    port: u16,
    state: Arc<SharedRelayState>,
) -> Result<()> {
    let destination_addr = client_stream.local_addr()?;
    let mut target_tunnel = wait_for_ready_client_tunnel(port, state).await?;
    if target_tunnel.haproxy {
        let header = build_proxy_v2_header(
            client_addr.ip(),
            client_addr.port(),
            destination_addr.ip(),
            destination_addr.port(),
            false,
        );
        target_tunnel.stream.write_all(&header).await?;
    }

    debug!(
        "Relay connection {} -> client tunnel on {}",
        client_addr, port
    );

    let (mut client_read, mut client_write) = client_stream.split();
    let (mut target_read, mut target_write) = target_tunnel.stream.split();

    let client_to_target = async {
        let mut buf = vec![0u8; BUFFER_SIZE];
        loop {
            let n = client_read.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            target_write.write_all(&buf[..n]).await?;
        }
        target_write.shutdown().await?;
        Ok::<_, anyhow::Error>(())
    };

    let target_to_client = async {
        let mut buf = vec![0u8; BUFFER_SIZE];
        loop {
            let n = target_read.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            client_write.write_all(&buf[..n]).await?;
        }
        client_write.shutdown().await?;
        Ok::<_, anyhow::Error>(())
    };

    tokio::select! {
        result = client_to_target => {
            if let Err(e) = result {
                debug!("Relay client->target error: {}", e);
            }
        }
        result = target_to_client => {
            if let Err(e) = result {
                debug!("Relay target->client error: {}", e);
            }
        }
    }

    Ok(())
}

async fn wait_for_client_tunnel(
    port: u16,
    state: Arc<SharedRelayState>,
) -> Result<ClientTcpTunnel> {
    loop {
        if let Some(stream) = state
            .tcp_tunnels
            .lock()
            .await
            .get_mut(&port)
            .and_then(VecDeque::pop_front)
        {
            return Ok(stream);
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_ready_client_tunnel(
    port: u16,
    state: Arc<SharedRelayState>,
) -> Result<ClientTcpTunnel> {
    loop {
        let mut stream = wait_for_client_tunnel(port, Arc::clone(&state)).await?;
        match stream.stream.write_all(b"START\n").await {
            Ok(()) => return Ok(stream),
            Err(err) => {
                debug!("Discarded stale client tunnel for relay port {port}: {err}");
            }
        }
    }
}
