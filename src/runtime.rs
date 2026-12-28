use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify};
use tracing::warn;

use crate::ddos_guard::{DdosGuard, DdosGuardSettings};
use crate::ip_block::IpBlockList;
use crate::webhook_queue::WebhookGroupNotifier;

const BUFFER_TIMEOUT_MS: i64 = 30_000;
const TIMESTAMP_TOLERANCE_MS: i64 = 30_000;
const MAX_PENDING_CONNECTIONS: usize = 8_192;
const MAX_CONNECTION_IP_RECORDS: usize = 16_384;
const IP_FLUSH_DEBOUNCE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy)]
pub struct TimeoutSettings {
    pub initial_client_data: Duration,
    pub connect: Duration,
    pub udp_session_idle: Duration,
}

impl TimeoutSettings {
    pub fn defaults() -> Self {
        Self {
            initial_client_data: Duration::from_secs(10),
            connect: Duration::from_secs(10),
            udp_session_idle: Duration::from_secs(10),
        }
    }
}

impl Default for TimeoutSettings {
    fn default() -> Self {
        Self::defaults()
    }
}

#[derive(Clone)]
pub struct AppRuntime {
    pub use_rest_api: bool,
    pub webhooks: Vec<String>,
    pub http_client: reqwest::Client,
    pub notifier: WebhookGroupNotifier,
    pub connection_buffer: ConnectionBuffer,
    pub player_mapper: TimestampPlayerMapper,
    pub player_ip_mapper: PlayerIpMapper,
    pub connection_ip_mapper: ConnectionIpMapper,
    pub metrics: PerformanceMetrics,
    pub ddos_guard: DdosGuard,
    pub ip_block: IpBlockList,

    pub timeouts: TimeoutSettings,
}

impl AppRuntime {
    #[allow(dead_code)]
    pub fn new(
        use_rest_api: bool,
        save_player_ip: bool,
        webhooks: Vec<String>,
        ddos_settings: DdosGuardSettings,
    ) -> Self {
        Self::with_timeouts(
            use_rest_api,
            save_player_ip,
            webhooks,
            ddos_settings,
            TimeoutSettings::defaults(),
        )
    }

    pub fn with_timeouts(
        use_rest_api: bool,
        save_player_ip: bool,
        webhooks: Vec<String>,
        ddos_settings: DdosGuardSettings,
        timeouts: TimeoutSettings,
    ) -> Self {
        Self::with_timeouts_and_ip_block(
            use_rest_api,
            save_player_ip,
            webhooks,
            ddos_settings,
            timeouts,
            IpBlockList::default(),
        )
    }

    pub fn with_timeouts_and_ip_block(
        use_rest_api: bool,
        save_player_ip: bool,
        webhooks: Vec<String>,
        ddos_settings: DdosGuardSettings,
        timeouts: TimeoutSettings,
        ip_block: IpBlockList,
    ) -> Self {
        let http_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            use_rest_api,
            webhooks,
            notifier: WebhookGroupNotifier::new(http_client.clone()),
            http_client,
            connection_buffer: ConnectionBuffer::default(),
            player_mapper: TimestampPlayerMapper::default(),
            player_ip_mapper: PlayerIpMapper::new(PathBuf::from("playerIP.json"), save_player_ip),
            connection_ip_mapper: ConnectionIpMapper::new(
                PathBuf::from("connectionIP.json"),
                save_player_ip,
            ),
            metrics: PerformanceMetrics::new(),
            ddos_guard: DdosGuard::new(ddos_settings),
            ip_block,
            timeouts,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformanceSnapshot {
    pub uptime_seconds: u64,
    pub tcp: ProtocolMetricsSnapshot,
    pub udp: ProtocolMetricsSnapshot,
    pub total_active_sessions: u64,
    pub total_sessions: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolMetricsSnapshot {
    pub active_sessions: u64,
    pub total_sessions: u64,
    pub bytes_client_to_target: u64,
    pub bytes_target_to_client: u64,
    pub total_bytes: u64,
}

#[derive(Clone)]
pub struct PerformanceMetrics {
    started_at: Instant,
    tcp: Arc<ProtocolMetrics>,
    udp: Arc<ProtocolMetrics>,
}

impl PerformanceMetrics {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            tcp: Arc::new(ProtocolMetrics::default()),
            udp: Arc::new(ProtocolMetrics::default()),
        }
    }

    pub fn tcp_session_opened(&self) {
        self.tcp.session_opened();
    }

    pub fn tcp_session_closed(&self) {
        self.tcp.session_closed();
    }

    pub fn tcp_client_to_target_bytes(&self, bytes: usize) {
        self.tcp.client_to_target_bytes(bytes);
    }

    pub fn tcp_target_to_client_bytes(&self, bytes: usize) {
        self.tcp.target_to_client_bytes(bytes);
    }

    pub fn udp_session_opened(&self) {
        self.udp.session_opened();
    }

    pub fn udp_session_closed(&self) {
        self.udp.session_closed();
    }

    pub fn udp_client_to_target_bytes(&self, bytes: usize) {
        self.udp.client_to_target_bytes(bytes);
    }

    pub fn udp_target_to_client_bytes(&self, bytes: usize) {
        self.udp.target_to_client_bytes(bytes);
    }

    pub fn snapshot(&self) -> PerformanceSnapshot {
        let tcp = self.tcp.snapshot();
        let udp = self.udp.snapshot();
        PerformanceSnapshot {
            uptime_seconds: self.started_at.elapsed().as_secs(),
            total_active_sessions: tcp.active_sessions + udp.active_sessions,
            total_sessions: tcp.total_sessions + udp.total_sessions,
            total_bytes: tcp.total_bytes + udp.total_bytes,
            tcp,
            udp,
        }
    }
}

#[derive(Default)]
struct ProtocolMetrics {
    active_sessions: AtomicU64,
    total_sessions: AtomicU64,
    bytes_client_to_target: AtomicU64,
    bytes_target_to_client: AtomicU64,
}

impl ProtocolMetrics {
    fn session_opened(&self) {
        self.active_sessions.fetch_add(1, Ordering::Relaxed);
        self.total_sessions.fetch_add(1, Ordering::Relaxed);
    }

    fn session_closed(&self) {
        self.active_sessions
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_sub(1)
            })
            .ok();
    }

    fn client_to_target_bytes(&self, bytes: usize) {
        self.bytes_client_to_target
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn target_to_client_bytes(&self, bytes: usize) {
        self.bytes_target_to_client
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn snapshot(&self) -> ProtocolMetricsSnapshot {
        let bytes_client_to_target = self.bytes_client_to_target.load(Ordering::Relaxed);
        let bytes_target_to_client = self.bytes_target_to_client.load(Ordering::Relaxed);
        ProtocolMetricsSnapshot {
            active_sessions: self.active_sessions.load(Ordering::Relaxed),
            total_sessions: self.total_sessions.load(Ordering::Relaxed),
            bytes_client_to_target,
            bytes_target_to_client,
            total_bytes: bytes_client_to_target + bytes_target_to_client,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PendingConnection {
    pub ip: String,
    pub port: u16,
    pub protocol: &'static str,
    pub timestamp: i64,
    pub target: String,
}

#[derive(Clone, Default)]
pub struct ConnectionBuffer {
    pending: Arc<Mutex<HashMap<String, PendingConnection>>>,
}

impl ConnectionBuffer {
    pub async fn add_pending(&self, ip: String, port: u16, protocol: &'static str, target: String) {
        let now = now_ms();
        let key = format!("{ip}:{port}:{protocol}");
        let mut guard = self.pending.lock().await;
        if guard.len() >= 64 {
            guard.retain(|_, pending| now.saturating_sub(pending.timestamp) <= BUFFER_TIMEOUT_MS);
        }
        if guard.len() >= MAX_PENDING_CONNECTIONS && !guard.contains_key(&key) {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, pending)| pending.timestamp)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            key,
            PendingConnection {
                ip,
                port,
                protocol,
                timestamp: now,
                target,
            },
        );
    }

    pub async fn process_for_timestamp(&self, timestamp: i64) -> Vec<PendingConnection> {
        let now = now_ms();
        let mut guard = self.pending.lock().await;
        guard.retain(|_, pending| now.saturating_sub(pending.timestamp) <= BUFFER_TIMEOUT_MS);
        let keys = guard
            .iter()
            .filter_map(|(key, pending)| {
                (pending.timestamp - timestamp)
                    .abs()
                    .lt(&TIMESTAMP_TOLERANCE_MS)
                    .then(|| key.clone())
            })
            .collect::<Vec<_>>();

        keys.into_iter()
            .filter_map(|key| guard.remove(&key))
            .collect()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlayerEntry {
    pub username: String,
    pub timestamp: i64,
    #[serde(rename = "timestampStr")]
    pub timestamp_str: String,
}

#[derive(Clone, Default)]
pub struct TimestampPlayerMapper {
    players: Arc<Mutex<HashMap<i64, (String, i64)>>>,
}

impl TimestampPlayerMapper {
    pub async fn register_login(&self, timestamp: i64, username: String) {
        self.players
            .lock()
            .await
            .insert(timestamp, (username, timestamp));
    }

    pub async fn register_logout(&self, timestamp: i64, username: &str) {
        let mut guard = self.players.lock().await;
        let key = guard
            .iter()
            .find_map(|(key, (existing, existing_timestamp))| {
                (existing == username
                    && (*existing_timestamp - timestamp).abs() < TIMESTAMP_TOLERANCE_MS)
                    .then_some(*key)
            });
        if let Some(key) = key {
            guard.remove(&key);
        }
    }

    pub async fn all_players(&self) -> Vec<PlayerEntry> {
        self.players
            .lock()
            .await
            .values()
            .map(|(username, timestamp)| PlayerEntry {
                username: username.clone(),
                timestamp: *timestamp,
                timestamp_str: chrono::DateTime::from_timestamp_millis(*timestamp)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or_else(|| timestamp.to_string()),
            })
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerIpRecord {
    pub username: String,
    pub ips: Vec<PlayerIpInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerIpInfo {
    pub ip: String,
    pub protocol: String,
    #[serde(rename = "lastSeen")]
    pub last_seen: i64,
    #[serde(default = "default_connection_count")]
    pub connections: u64,
}

fn default_connection_count() -> u64 {
    1
}

/// Connection totals do not depend on a server reporting a player's username.
#[derive(Clone)]
pub struct ConnectionIpMapper {
    records: Arc<StdMutex<HashMap<(String, String), PlayerIpInfo>>>,
    file_path: PathBuf,
    enabled: bool,
    dirty: Arc<AtomicBool>,
    flush_notify: Arc<Notify>,
    write_lock: Arc<Mutex<()>>,
}

impl ConnectionIpMapper {
    pub fn new(file_path: PathBuf, enabled: bool) -> Self {
        let mut records = HashMap::<(String, String), PlayerIpInfo>::new();
        if enabled {
            if file_path.exists() {
                match std::fs::read_to_string(&file_path)
                    .map_err(anyhow::Error::from)
                    .and_then(|text| Ok(serde_json::from_str::<Vec<PlayerIpInfo>>(&text)?))
                {
                    Ok(saved) => {
                        for entry in saved {
                            let key = (entry.ip.clone(), entry.protocol.clone());
                            records
                                .entry(key)
                                .and_modify(|existing| {
                                    existing.connections =
                                        existing.connections.saturating_add(entry.connections);
                                    existing.last_seen = existing.last_seen.max(entry.last_seen);
                                })
                                .or_insert(entry);
                        }
                    }
                    Err(err) => warn!("failed to load connection IPs: {err:#}"),
                }
            } else {
                // Preserve historical totals on the first connection after an upgrade.
                if let Ok(text) = std::fs::read_to_string(file_path.with_file_name("playerIP.json"))
                {
                    if let Ok(players) = serde_json::from_str::<Vec<PlayerIpRecord>>(&text) {
                        for entry in players.into_iter().flat_map(|player| player.ips) {
                            let key = (entry.ip.clone(), entry.protocol.clone());
                            records
                                .entry(key)
                                .and_modify(|existing| {
                                    existing.connections =
                                        existing.connections.saturating_add(entry.connections);
                                    existing.last_seen = existing.last_seen.max(entry.last_seen);
                                })
                                .or_insert(entry);
                        }
                    }
                }
            }
        }
        let mapper = Self {
            records: Arc::new(StdMutex::new(records)),
            file_path,
            enabled,
            dirty: Arc::new(AtomicBool::new(false)),
            flush_notify: Arc::new(Notify::new()),
            write_lock: Arc::new(Mutex::new(())),
        };
        if enabled {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let bg = mapper.clone();
                handle.spawn(async move {
                    loop {
                        bg.flush_notify.notified().await;
                        tokio::time::sleep(IP_FLUSH_DEBOUNCE).await;
                        bg.flush().await;
                    }
                });
            }
        }
        mapper
    }

    pub async fn register_connection(&self, ip: String, protocol: &str) {
        if !self.enabled {
            return;
        }
        let now = now_ms();
        {
            let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
            let key = (ip.clone(), protocol.to_string());
            if let Some(entry) = records.get_mut(&key) {
                entry.connections = entry.connections.saturating_add(1);
                entry.last_seen = now;
            } else {
                if records.len() >= MAX_CONNECTION_IP_RECORDS {
                    if let Some(oldest_key) = records
                        .iter()
                        .min_by_key(|(_, entry)| entry.last_seen)
                        .map(|(k, _)| k.clone())
                    {
                        records.remove(&oldest_key);
                    }
                }
                records.insert(
                    key,
                    PlayerIpInfo {
                        ip,
                        protocol: protocol.to_string(),
                        last_seen: now,
                        connections: 1,
                    },
                );
            }
        }
        if !self.dirty.swap(true, Ordering::AcqRel) {
            self.flush_notify.notify_one();
        }
    }

    pub async fn flush(&self) {
        if !self.enabled || !self.dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let _guard = self.write_lock.lock().await;
        let snapshot: Vec<PlayerIpInfo> = {
            let records = self.records.lock().unwrap_or_else(|e| e.into_inner());
            records.values().cloned().collect()
        };
        if let Err(err) = write_ip_records(&self.file_path, &snapshot).await {
            self.dirty.store(true, Ordering::Release);
            warn!("failed to save connection IPs: {err:#}");
        }
    }
}

async fn write_ip_records(path: &std::path::Path, records: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(records)?;
    let temporary = path.with_extension("json.tmp");
    tokio::fs::write(&temporary, bytes).await?;
    tokio::fs::rename(&temporary, path).await?;
    Ok(())
}

#[derive(Clone)]
pub struct PlayerIpMapper {
    records: Arc<StdMutex<HashMap<String, PlayerIpRecord>>>,
    file_path: PathBuf,
    enabled: bool,
    dirty: Arc<AtomicBool>,
    flush_notify: Arc<Notify>,
    write_lock: Arc<Mutex<()>>,
}

impl PlayerIpMapper {
    pub fn new(file_path: PathBuf, enabled: bool) -> Self {
        let mapper = Self {
            records: Arc::new(StdMutex::new(HashMap::new())),
            file_path,
            enabled,
            dirty: Arc::new(AtomicBool::new(false)),
            flush_notify: Arc::new(Notify::new()),
            write_lock: Arc::new(Mutex::new(())),
        };
        mapper.load_sync();
        if enabled {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let bg = mapper.clone();
                handle.spawn(async move {
                    loop {
                        bg.flush_notify.notified().await;
                        tokio::time::sleep(IP_FLUSH_DEBOUNCE).await;
                        bg.flush().await;
                    }
                });
            }
        }
        mapper
    }

    pub async fn register_player_ip(&self, username: &str, ip: String, protocol: &str) {
        if !self.enabled {
            return;
        }

        let now = now_ms();
        {
            let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
            let record = guard
                .entry(username.to_string())
                .or_insert_with(|| PlayerIpRecord {
                    username: username.to_string(),
                    ips: Vec::new(),
                });
            if let Some(existing) = record
                .ips
                .iter_mut()
                .find(|entry| entry.ip == ip && entry.protocol == protocol)
            {
                existing.last_seen = now;
                existing.connections = existing.connections.saturating_add(1);
            } else {
                record.ips.push(PlayerIpInfo {
                    ip,
                    protocol: protocol.to_string(),
                    last_seen: now,
                    connections: 1,
                });
            }
        }
        if !self.dirty.swap(true, Ordering::AcqRel) {
            self.flush_notify.notify_one();
        }
    }

    pub async fn flush(&self) {
        if !self.enabled || !self.dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let _guard = self.write_lock.lock().await;
        let records = {
            let guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().cloned().collect::<Vec<_>>()
        };
        if let Err(err) = write_ip_records(&self.file_path, &records).await {
            self.dirty.store(true, Ordering::Release);
            warn!("failed to save player IPs: {err:#}");
        }
    }

    pub async fn get_player_ips(&self, username: &str) -> Option<PlayerIpRecord> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(username)
            .cloned()
    }

    fn load_sync(&self) {
        if !self.enabled || !self.file_path.exists() {
            return;
        }

        let Ok(text) = std::fs::read_to_string(&self.file_path) else {
            return;
        };
        let Ok(records) = serde_json::from_str::<Vec<PlayerIpRecord>>(&text) else {
            return;
        };
        let normalized = records
            .into_iter()
            .map(|record| (record.username.clone(), record))
            .collect::<HashMap<_, _>>();
        if let Ok(mut guard) = self.records.try_lock() {
            *guard = normalized;
        }
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod ip_tests {
    use super::*;

    pub fn temporary_directory() -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "ferrum-ip-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    pub fn read_connections(path: &std::path::Path) -> Vec<PlayerIpInfo> {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn connections_survive_concurrent_writes_and_restart() {
        let directory = temporary_directory();
        let path = directory.join("connectionIP.json");
        let mapper = ConnectionIpMapper::new(path.clone(), true);
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..20 {
            let mapper = mapper.clone();
            tasks.spawn(async move {
                mapper
                    .register_connection("203.0.113.1".into(), "UDP")
                    .await
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
        mapper.flush().await;
        assert_eq!(read_connections(&path)[0].connections, 20);
        let reloaded = ConnectionIpMapper::new(path.clone(), true);
        reloaded
            .register_connection("203.0.113.1".into(), "UDP")
            .await;
        reloaded
            .register_connection("203.0.113.1".into(), "TCP")
            .await;
        reloaded.flush().await;
        let records = read_connections(&path);
        let udp = records.iter().find(|r| r.protocol == "UDP").unwrap();
        let tcp = records.iter().find(|r| r.protocol == "TCP").unwrap();
        assert_eq!(udp.connections, 21);
        assert_eq!(tcp.connections, 1);
        assert!(udp.last_seen > 0);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn disabled_ip_saving_creates_no_file() {
        let directory = temporary_directory();
        let path = directory.join("connectionIP.json");
        let mapper = ConnectionIpMapper::new(path.clone(), false);
        mapper.register_connection("203.0.113.1".into(), "TCP").await;
        mapper.flush().await;
        assert!(!path.exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn player_ip_history_is_persisted_and_reloaded() {
        let directory = temporary_directory();
        let path = directory.join("playerIP.json");
        let mapper = PlayerIpMapper::new(path.clone(), true);
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let mapper = mapper.clone();
            tasks.spawn(async move {
                mapper
                    .register_player_ip("Alex", "203.0.113.1".into(), "UDP")
                    .await;
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
        mapper.flush().await;
        let reloaded = PlayerIpMapper::new(path, true);
        let record = reloaded.get_player_ips("Alex").await.unwrap();
        assert_eq!(record.ips[0].connections, 8);
        assert_eq!(record.ips[0].ip, "203.0.113.1");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn migrates_legacy_player_counts_only_once() {
        let directory = temporary_directory();
        std::fs::write(directory.join("playerIP.json"), r#"[
            {"username":"Alex","ips":[{"ip":"203.0.113.1","protocol":"UDP","lastSeen":1,"connections":3}]},
            {"username":"Steve","ips":[{"ip":"203.0.113.1","protocol":"UDP","lastSeen":2}]}
        ]"#).unwrap();
        let path = directory.join("connectionIP.json");
        let m1 = ConnectionIpMapper::new(path.clone(), true);
        m1.register_connection("203.0.113.1".into(), "UDP").await;
        m1.flush().await;
        assert_eq!(read_connections(&path)[0].connections, 5);
        let m2 = ConnectionIpMapper::new(path.clone(), true);
        m2.register_connection("203.0.113.1".into(), "UDP").await;
        m2.flush().await;
        assert_eq!(read_connections(&path)[0].connections, 6);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
