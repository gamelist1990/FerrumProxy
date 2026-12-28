use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::warn;

const VIOLATION_DECAY_AFTER: Duration = Duration::from_secs(30);
const TEMP_BLOCK_AFTER_VIOLATIONS: u32 = 24;
const TEMP_BLOCK_BASE: Duration = Duration::from_secs(20);
const TEMP_BLOCK_MAX: Duration = Duration::from_secs(10 * 60);
const IDLE_STATE_RETENTION: Duration = Duration::from_secs(10 * 60);
const NUM_SHARDS: usize = 64;
const PRUNE_INTERVAL: Duration = Duration::from_secs(30);
const MAX_STATES_PER_SHARD: usize = 2048;

#[derive(Debug, Clone)]
pub struct DdosGuardSettings {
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

impl Default for DdosGuardSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            tcp_max_active_per_ip: 256,
            tcp_new_connections_per_second: 100.0,
            tcp_new_connection_burst: 500.0,
            udp_packets_per_second: 400.0,
            udp_packet_burst: 800.0,
            udp_bytes_per_second: 2.0 * 1024.0 * 1024.0,
            udp_byte_burst: 4.0 * 1024.0 * 1024.0,
            udp_max_datagram_bytes: 8 * 1024,
        }
    }
}

struct GuardShard {
    states: HashMap<IpAddr, IpProtectionState>,
    last_pruned: Instant,
}

impl GuardShard {
    fn new(now: Instant) -> Self {
        Self {
            states: HashMap::new(),
            last_pruned: now,
        }
    }

    /// Amortized O(1) maintenance: prune idle entries at most once every
    /// `PRUNE_INTERVAL` (or when approaching `MAX_STATES_PER_SHARD`), and evict
    /// the oldest unblocked idle entry if a spoofed-IP flood fills the shard.
    fn maybe_maintain(&mut self, now: Instant, incoming_ip: IpAddr) {
        let should_prune = now.duration_since(self.last_pruned) >= PRUNE_INTERVAL
            || self.states.len() >= MAX_STATES_PER_SHARD;
        if should_prune {
            prune_idle_states(&mut self.states, now);
            self.last_pruned = now;
        }
        if self.states.len() >= MAX_STATES_PER_SHARD && !self.states.contains_key(&incoming_ip) {
            if let Some(evict_ip) = self
                .states
                .iter()
                .filter(|(_, s)| {
                    s.active_tcp_connections == 0
                        && !s.temporary_block_until.is_some_and(|u| u > now)
                })
                .min_by_key(|(_, s)| s.last_seen)
                .map(|(ip, _)| *ip)
            {
                self.states.remove(&evict_ip);
            } else if let Some(evict_ip) = self
                .states
                .iter()
                .filter(|(_, s)| s.active_tcp_connections == 0)
                .min_by_key(|(_, s)| s.last_seen)
                .map(|(ip, _)| *ip)
            {
                self.states.remove(&evict_ip);
            }
        }
    }
}

#[inline]
fn shard_index(ip: IpAddr) -> usize {
    let mut x = match ip {
        IpAddr::V4(v4) => u32::from(v4) as u64,
        IpAddr::V6(v6) => {
            let bits = u128::from(v6);
            (bits as u64) ^ ((bits >> 64) as u64).rotate_left(17)
        }
    };
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58476d1ce4e5b9);
    x ^= x >> 27;
    (x as usize) & (NUM_SHARDS - 1)
}

#[derive(Clone)]
pub struct DdosGuard {
    shards: Arc<Vec<Mutex<GuardShard>>>,
    settings: Arc<DdosGuardSettings>,
}

impl Default for DdosGuard {
    fn default() -> Self {
        Self::new(DdosGuardSettings::default())
    }
}

impl DdosGuard {
    pub fn new(settings: DdosGuardSettings) -> Self {
        let now = Instant::now();
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for _ in 0..NUM_SHARDS {
            shards.push(Mutex::new(GuardShard::new(now)));
        }
        Self {
            shards: Arc::new(shards),
            settings: Arc::new(settings),
        }
    }

    pub fn tcp_connection_opened(&self, ip: IpAddr) -> Result<TcpConnectionPermit, DropReason> {
        if !self.settings.enabled {
            return Ok(TcpConnectionPermit {
                ip,
                guard: self.clone(),
                released: true,
            });
        }

        let now = Instant::now();
        let mut shard = self.shards[shard_index(ip)]
            .lock()
            .expect("ddos guard mutex poisoned");
        shard.maybe_maintain(now, ip);

        let settings = &self.settings;
        let state = shard
            .states
            .entry(ip)
            .or_insert_with(|| IpProtectionState::new(now, settings));
        if let Some(reason) = state.block_reason(now) {
            return Err(reason);
        }

        if state.active_tcp_connections >= settings.tcp_max_active_per_ip {
            return Err(state.record_violation(now, DropReason::TcpActiveConnectionLimit));
        }

        if !state.tcp_new_connections.consume(1.0, now) {
            return Err(state.record_violation(now, DropReason::TcpNewConnectionRateLimit));
        }

        state.active_tcp_connections += 1;
        state.last_seen = now;
        Ok(TcpConnectionPermit {
            ip,
            guard: self.clone(),
            released: false,
        })
    }

    pub fn udp_datagram_allowed(&self, ip: IpAddr, bytes: usize) -> Result<(), DropReason> {
        self.udp_datagram_allowed_for_session(ip, bytes, false)
    }

    /// Check whether a UDP datagram is allowed. When `established_session` is true and the
    /// datagram is a small control/keepalive packet (<= 192 bytes, covering Bedrock
    /// NetworkStackLatency/KeepAlive, SCTP SACK/HEARTBEAT, STUN Binding, and RakNet ACK),
    /// a dedicated control token bucket prevents chunk-transfer bursts from starving
    /// keepalive replies or triggering temporary IP blocks.
    pub fn udp_datagram_allowed_for_session(
        &self,
        ip: IpAddr,
        bytes: usize,
        established_session: bool,
    ) -> Result<(), DropReason> {
        const CONTROL_PACKET_MAX_BYTES: usize = 192;

        if !self.settings.enabled {
            return Ok(());
        }

        let now = Instant::now();
        let mut shard = self.shards[shard_index(ip)]
            .lock()
            .expect("ddos guard mutex poisoned");
        shard.maybe_maintain(now, ip);

        let settings = &self.settings;
        let state = shard
            .states
            .entry(ip)
            .or_insert_with(|| IpProtectionState::new(now, settings));
        if let Some(reason) = state.block_reason(now) {
            return Err(reason);
        }

        if bytes > settings.udp_max_datagram_bytes {
            return Err(state.record_violation(now, DropReason::UdpDatagramTooLarge));
        }

        let is_established_control = established_session && bytes <= CONTROL_PACKET_MAX_BYTES;
        if !state.udp_packets.consume(1.0, now) {
            if is_established_control && state.udp_control_packets.consume(1.0, now) {
                state.last_seen = now;
                return Ok(());
            }
            return Err(state.record_violation(now, DropReason::UdpPacketRateLimit));
        }

        if !state.udp_bytes.consume(bytes as f64, now) {
            if is_established_control && state.udp_control_packets.consume(1.0, now) {
                state.last_seen = now;
                return Ok(());
            }
            return Err(state.record_violation(now, DropReason::UdpByteRateLimit));
        }

        state.last_seen = now;
        Ok(())
    }

    fn tcp_connection_closed(&self, ip: IpAddr) {
        let mut shard = self.shards[shard_index(ip)]
            .lock()
            .expect("ddos guard mutex poisoned");
        let Some(state) = shard.states.get_mut(&ip) else {
            return;
        };
        state.active_tcp_connections = state.active_tcp_connections.saturating_sub(1);
        state.last_seen = Instant::now();
    }
}

pub struct TcpConnectionPermit {
    ip: IpAddr,
    guard: DdosGuard,
    released: bool,
}

impl Drop for TcpConnectionPermit {
    fn drop(&mut self) {
        if !self.released {
            self.guard.tcp_connection_closed(self.ip);
            self.released = true;
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum DropReason {
    TemporarilyBlocked,
    TcpActiveConnectionLimit,
    TcpNewConnectionRateLimit,
    UdpPacketRateLimit,
    UdpByteRateLimit,
    UdpDatagramTooLarge,
}

impl DropReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TemporarilyBlocked => "temporarily_blocked",
            Self::TcpActiveConnectionLimit => "tcp_active_connection_limit",
            Self::TcpNewConnectionRateLimit => "tcp_new_connection_rate_limit",
            Self::UdpPacketRateLimit => "udp_packet_rate_limit",
            Self::UdpByteRateLimit => "udp_byte_rate_limit",
            Self::UdpDatagramTooLarge => "udp_datagram_too_large",
        }
    }
}

struct IpProtectionState {
    active_tcp_connections: usize,
    tcp_new_connections: TokenBucket,
    udp_packets: TokenBucket,
    udp_control_packets: TokenBucket,
    udp_bytes: TokenBucket,
    violations: u32,
    last_violation: Option<Instant>,
    temporary_block_until: Option<Instant>,
    last_seen: Instant,
}

impl IpProtectionState {
    fn new(now: Instant, settings: &DdosGuardSettings) -> Self {
        Self {
            active_tcp_connections: 0,
            tcp_new_connections: TokenBucket::new(
                settings.tcp_new_connections_per_second,
                settings.tcp_new_connection_burst,
                now,
            ),
            udp_packets: TokenBucket::new(
                settings.udp_packets_per_second,
                settings.udp_packet_burst,
                now,
            ),
            udp_control_packets: TokenBucket::new(64.0, 128.0, now),
            udp_bytes: TokenBucket::new(
                settings.udp_bytes_per_second,
                settings.udp_byte_burst,
                now,
            ),
            violations: 0,
            last_violation: None,
            temporary_block_until: None,
            last_seen: now,
        }
    }

    fn block_reason(&mut self, now: Instant) -> Option<DropReason> {
        if self.temporary_block_until.is_some_and(|until| until > now) {
            self.last_seen = now;
            return Some(DropReason::TemporarilyBlocked);
        }
        self.temporary_block_until = None;
        None
    }

    fn record_violation(&mut self, now: Instant, reason: DropReason) -> DropReason {
        if self
            .last_violation
            .is_none_or(|last| now.duration_since(last) > VIOLATION_DECAY_AFTER)
        {
            self.violations = 0;
        }

        self.violations = self.violations.saturating_add(1);
        self.last_violation = Some(now);
        self.last_seen = now;

        if self.violations >= TEMP_BLOCK_AFTER_VIOLATIONS {
            let multiplier = self.violations.saturating_sub(TEMP_BLOCK_AFTER_VIOLATIONS) + 1;
            let block_for = TEMP_BLOCK_BASE
                .saturating_mul(multiplier)
                .min(TEMP_BLOCK_MAX);
            self.temporary_block_until = Some(now + block_for);
            warn!(
                "DDoS guard temporarily blocked IP for {:?} after {} violations; last_reason={}",
                block_for,
                self.violations,
                reason.as_str()
            );
            return DropReason::TemporarilyBlocked;
        }

        reason
    }
}

struct TokenBucket {
    tokens: f64,
    refill_per_second: f64,
    burst: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(refill_per_second: f64, burst: f64, now: Instant) -> Self {
        Self {
            tokens: burst,
            refill_per_second,
            burst,
            last_refill: now,
        }
    }

    fn consume(&mut self, amount: f64, now: Instant) -> bool {
        self.refill(now);
        if self.tokens < amount {
            return false;
        }
        self.tokens -= amount;
        true
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        if elapsed <= 0.0 {
            return;
        }
        self.tokens = (self.tokens + elapsed * self.refill_per_second).min(self.burst);
        self.last_refill = now;
    }
}

fn prune_idle_states(states: &mut HashMap<IpAddr, IpProtectionState>, now: Instant) {
    states.retain(|_, state| {
        state.active_tcp_connections > 0
            || state
                .temporary_block_until
                .is_some_and(|blocked_until| blocked_until > now)
            || now.duration_since(state.last_seen) < IDLE_STATE_RETENTION
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_active_connections_are_limited_per_ip() {
        let limit = DdosGuardSettings::default().tcp_max_active_per_ip;
        let guard = DdosGuard::default();
        let ip = "192.0.2.10".parse().unwrap();
        let mut permits = Vec::new();

        for _ in 0..limit {
            permits.push(guard.tcp_connection_opened(ip).unwrap());
        }

        let denied = match guard.tcp_connection_opened(ip) {
            Ok(_) => panic!("connection above active limit was allowed"),
            Err(reason) => reason,
        };
        assert!(matches!(denied, DropReason::TcpActiveConnectionLimit));

        drop(permits.pop());
        assert!(guard.tcp_connection_opened(ip).is_ok());
    }

    #[test]
    fn oversized_udp_datagrams_are_dropped() {
        let max = DdosGuardSettings::default().udp_max_datagram_bytes;
        let guard = DdosGuard::default();
        let ip = "192.0.2.20".parse().unwrap();

        let denied = match guard.udp_datagram_allowed(ip, max + 1) {
            Ok(()) => panic!("oversized UDP datagram was allowed"),
            Err(reason) => reason,
        };
        assert!(matches!(denied, DropReason::UdpDatagramTooLarge));
    }

    #[test]
    fn disabled_guard_allows_everything() {
        let guard = DdosGuard::new(DdosGuardSettings {
            enabled: false,
            tcp_max_active_per_ip: 1,
            tcp_new_connections_per_second: 1.0,
            tcp_new_connection_burst: 1.0,
            ..DdosGuardSettings::default()
        });
        let ip = "192.0.2.30".parse().unwrap();

        for _ in 0..50 {
            assert!(guard.tcp_connection_opened(ip).is_ok());
        }
        assert!(guard.udp_datagram_allowed(ip, 10 * 1024 * 1024).is_ok());
    }

    #[test]
    fn established_small_control_packets_survive_bulk_udp_burst() {
        let guard = DdosGuard::new(DdosGuardSettings {
            udp_packets_per_second: 1.0,
            udp_packet_burst: 2.0,
            ..DdosGuardSettings::default()
        });
        let ip = "192.0.2.31".parse().unwrap();

        // Exhaust the normal bulk UDP bucket.
        assert!(guard.udp_datagram_allowed_for_session(ip, 1200, true).is_ok());
        assert!(guard.udp_datagram_allowed_for_session(ip, 1200, true).is_ok());
        assert!(matches!(
            guard.udp_datagram_allowed_for_session(ip, 1200, true),
            Err(DropReason::UdpPacketRateLimit)
        ));

        // Small KeepAlive/control datagrams from an established session still pass.
        assert!(guard.udp_datagram_allowed_for_session(ip, 64, true).is_ok());
        // Unestablished sources do not bypass the rate limit.
        assert!(matches!(
            guard.udp_datagram_allowed_for_session(ip, 64, false),
            Err(DropReason::UdpPacketRateLimit)
        ));
    }
}
