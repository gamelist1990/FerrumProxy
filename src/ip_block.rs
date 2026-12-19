use std::collections::HashSet;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

const DEFAULT_VPN_FEED_URL: &str =
    "https://raw.githubusercontent.com/X4BNet/lists_vpn/main/output/vpn/ipv4.txt";
const DEFAULT_DATACENTER_FEED_URL: &str =
    "https://raw.githubusercontent.com/X4BNet/lists_vpn/main/output/datacenter/ipv4.txt";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IpBlockEntry {
    pub ip: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct IpBlockConfig {
    pub enabled: bool,
    pub block_vpn: bool,
    pub block_datacenter: bool,
    #[serde(default = "default_vpn_feed_url")]
    pub vpn_feed_url: String,
    #[serde(default = "default_datacenter_feed_url")]
    pub datacenter_feed_url: String,
    /// How often to refresh feeds from GitHub, in seconds. 0 = only on startup.
    #[serde(default = "default_feed_refresh_interval_seconds")]
    pub feed_refresh_interval_seconds: u64,
    #[serde(default)]
    pub blocked_ips: Vec<IpBlockEntry>,
    #[serde(default)]
    pub blocked_cidrs: Vec<String>,
}

impl Default for IpBlockConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            block_vpn: false,
            block_datacenter: false,
            vpn_feed_url: default_vpn_feed_url(),
            datacenter_feed_url: default_datacenter_feed_url(),
            feed_refresh_interval_seconds: default_feed_refresh_interval_seconds(),
            blocked_ips: Vec::new(),
            blocked_cidrs: Vec::new(),
        }
    }
}

fn default_vpn_feed_url() -> String {
    DEFAULT_VPN_FEED_URL.to_string()
}

fn default_datacenter_feed_url() -> String {
    DEFAULT_DATACENTER_FEED_URL.to_string()
}

fn default_feed_refresh_interval_seconds() -> u64 {
    86400
}

#[derive(Clone)]
pub struct IpBlockList {
    enabled_flag: Arc<AtomicBool>,
    inner: Arc<RwLock<IpBlockState>>,
}

#[derive(Default)]
struct CompiledCidrIndex {
    /// Sorted, merged inclusive IPv4 ranges `(start, end)` for O(log N) lookup.
    v4: Vec<(u32, u32)>,
    /// Sorted, merged inclusive IPv6 ranges `(start, end)` for O(log N) lookup.
    v6: Vec<(u128, u128)>,
}

impl CompiledCidrIndex {
    fn rebuild(
        manual: &[(IpAddr, u8)],
        vpn: &[(IpAddr, u8)],
        block_vpn: bool,
        datacenter: &[(IpAddr, u8)],
        block_datacenter: bool,
    ) -> Self {
        let cap_hint = manual.len()
            + if block_vpn { vpn.len() } else { 0 }
            + if block_datacenter { datacenter.len() } else { 0 };
        let mut raw_v4 = Vec::with_capacity(cap_hint);
        let mut raw_v6 = Vec::new();

        let mut push_slice = |slice: &[(IpAddr, u8)]| {
            for &(net, prefix) in slice {
                match net {
                    IpAddr::V4(v4) => raw_v4.push(cidr_v4_range(u32::from(v4), prefix)),
                    IpAddr::V6(v6) => raw_v6.push(cidr_v6_range(u128::from(v6), prefix)),
                }
            }
        };

        push_slice(manual);
        if block_vpn {
            push_slice(vpn);
        }
        if block_datacenter {
            push_slice(datacenter);
        }

        Self {
            v4: merge_u32_ranges(raw_v4),
            v6: merge_u128_ranges(raw_v6),
        }
    }

    #[inline]
    fn contains(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => {
                let target = u32::from(v4);
                let idx = self.v4.partition_point(|&(start, _)| start <= target);
                idx > 0 && target <= self.v4[idx - 1].1
            }
            IpAddr::V6(v6) => {
                let target = u128::from(v6);
                let idx = self.v6.partition_point(|&(start, _)| start <= target);
                idx > 0 && target <= self.v6[idx - 1].1
            }
        }
    }
}

struct IpBlockState {
    enabled: bool,
    block_vpn: bool,
    block_datacenter: bool,
    exact: HashSet<IpAddr>,
    cidrs: Vec<(IpAddr, u8)>,
    vpn_feed_cidrs: Vec<(IpAddr, u8)>,
    datacenter_feed_cidrs: Vec<(IpAddr, u8)>,
    compiled: CompiledCidrIndex,
    last_feed_update: Option<Instant>,
}

impl IpBlockState {
    fn recompile(&mut self) {
        self.compiled = CompiledCidrIndex::rebuild(
            &self.cidrs,
            &self.vpn_feed_cidrs,
            self.block_vpn,
            &self.datacenter_feed_cidrs,
            self.block_datacenter,
        );
    }
}

impl IpBlockList {
    pub fn new(config: &IpBlockConfig) -> Self {
        let mut exact = HashSet::new();
        for entry in &config.blocked_ips {
            if let Ok(ip) = IpAddr::from_str(&entry.ip) {
                exact.insert(ip);
            }
        }
        let mut cidrs = Vec::new();
        for cidr in &config.blocked_cidrs {
            if let Some(parsed) = parse_cidr(cidr) {
                cidrs.push(parsed);
            }
        }
        let mut state = IpBlockState {
            enabled: config.enabled,
            block_vpn: config.block_vpn,
            block_datacenter: config.block_datacenter,
            exact,
            cidrs,
            vpn_feed_cidrs: Vec::new(),
            datacenter_feed_cidrs: Vec::new(),
            compiled: CompiledCidrIndex::default(),
            last_feed_update: None,
        };
        state.recompile();
        Self {
            enabled_flag: Arc::new(AtomicBool::new(config.enabled)),
            inner: Arc::new(RwLock::new(state)),
        }
    }

    #[inline]
    pub fn is_blocked(&self, ip: IpAddr) -> bool {
        if !self.enabled_flag.load(Ordering::Relaxed) {
            return false;
        }
        let state = self.inner.read().expect("ip block rwlock poisoned");
        if !state.enabled {
            return false;
        }
        if state.exact.contains(&ip) {
            return true;
        }
        state.compiled.contains(ip)
    }

    pub fn add_ip(&self, ip: IpAddr) {
        let mut state = self.inner.write().expect("ip block rwlock poisoned");
        state.exact.insert(ip);
    }

    pub fn remove_ip(&self, ip: IpAddr) -> bool {
        let mut state = self.inner.write().expect("ip block rwlock poisoned");
        state.exact.remove(&ip)
    }

    pub fn add_cidr(&self, cidr: &str) -> bool {
        if let Some(parsed) = parse_cidr(cidr) {
            let mut state = self.inner.write().expect("ip block rwlock poisoned");
            if !state.cidrs.contains(&parsed) {
                state.cidrs.push(parsed);
                state.recompile();
            }
            return true;
        }
        false
    }

    pub fn remove_cidr(&self, cidr: &str) -> bool {
        if let Some(parsed) = parse_cidr(cidr) {
            let mut state = self.inner.write().expect("ip block rwlock poisoned");
            let before = state.cidrs.len();
            state.cidrs.retain(|c| *c != parsed);
            if state.cidrs.len() < before {
                state.recompile();
                return true;
            }
        }
        false
    }

    pub fn list_ips(&self) -> Vec<IpAddr> {
        let state = self.inner.read().expect("ip block rwlock poisoned");
        state.exact.iter().copied().collect()
    }

    pub fn list_cidrs(&self) -> Vec<String> {
        let state = self.inner.read().expect("ip block rwlock poisoned");
        state
            .cidrs
            .iter()
            .map(|(ip, prefix)| format!("{ip}/{prefix}"))
            .collect()
    }

    pub fn set_enabled(&self, enabled: bool) {
        let mut state = self.inner.write().expect("ip block rwlock poisoned");
        state.enabled = enabled;
        self.enabled_flag.store(enabled, Ordering::Relaxed);
    }

    pub fn set_block_vpn(&self, block: bool) {
        let mut state = self.inner.write().expect("ip block rwlock poisoned");
        state.block_vpn = block;
        state.recompile();
    }

    pub fn set_block_datacenter(&self, block: bool) {
        let mut state = self.inner.write().expect("ip block rwlock poisoned");
        state.block_datacenter = block;
        state.recompile();
    }

    pub async fn refresh_feeds(
        &self,
        http_client: &reqwest::Client,
        config: &IpBlockConfig,
    ) -> (usize, usize) {
        let vpn_count = if config.block_vpn {
            match fetch_cidr_list(http_client, &config.vpn_feed_url).await {
                Ok(cidrs) => {
                    let count = cidrs.len();
                    let mut state = self.inner.write().expect("ip block rwlock poisoned");
                    state.vpn_feed_cidrs = cidrs;
                    state.last_feed_update = Some(Instant::now());
                    state.recompile();
                    info!("IP block: loaded {count} VPN CIDRs from feed");
                    count
                }
                Err(err) => {
                    warn!(
                        "IP block: failed to fetch VPN feed from {}: {err}",
                        config.vpn_feed_url
                    );
                    0
                }
            }
        } else {
            0
        };

        let datacenter_count = if config.block_datacenter {
            match fetch_cidr_list(http_client, &config.datacenter_feed_url).await {
                Ok(cidrs) => {
                    let count = cidrs.len();
                    let mut state = self.inner.write().expect("ip block rwlock poisoned");
                    state.datacenter_feed_cidrs = cidrs;
                    state.last_feed_update = Some(Instant::now());
                    state.recompile();
                    info!("IP block: loaded {count} datacenter CIDRs from feed");
                    count
                }
                Err(err) => {
                    warn!(
                        "IP block: failed to fetch datacenter feed from {}: {err}",
                        config.datacenter_feed_url
                    );
                    0
                }
            }
        } else {
            0
        };

        (vpn_count, datacenter_count)
    }

    pub fn feed_stats(&self) -> FeedStats {
        let state = self.inner.read().expect("ip block rwlock poisoned");
        FeedStats {
            vpn_cidrs: state.vpn_feed_cidrs.len(),
            datacenter_cidrs: state.datacenter_feed_cidrs.len(),
            last_updated_seconds_ago: state.last_feed_update.map(|t| t.elapsed().as_secs()),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedStats {
    pub vpn_cidrs: usize,
    pub datacenter_cidrs: usize,
    pub last_updated_seconds_ago: Option<u64>,
}

pub async fn start_feed_refresh_task(
    ip_block: IpBlockList,
    http_client: reqwest::Client,
    config: IpBlockConfig,
) {
    if !config.enabled || (!config.block_vpn && !config.block_datacenter) {
        return;
    }

    ip_block.refresh_feeds(&http_client, &config).await;

    if config.feed_refresh_interval_seconds == 0 {
        return;
    }

    let interval = Duration::from_secs(config.feed_refresh_interval_seconds);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            ip_block.refresh_feeds(&http_client, &config).await;
        }
    });
}

impl Default for IpBlockList {
    fn default() -> Self {
        Self::new(&IpBlockConfig::default())
    }
}

async fn fetch_cidr_list(client: &reqwest::Client, url: &str) -> anyhow::Result<Vec<(IpAddr, u8)>> {
    let text = client
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;

    let cidrs = text
        .lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(parse_cidr)
        .collect();
    Ok(cidrs)
}

fn parse_cidr(cidr: &str) -> Option<(IpAddr, u8)> {
    let (ip_str, prefix_str) = cidr.split_once('/')?;
    let ip = IpAddr::from_str(ip_str.trim()).ok()?;
    let prefix: u8 = prefix_str.trim().parse().ok()?;
    let max_prefix = match ip {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };
    if prefix > max_prefix {
        return None;
    }
    Some((ip, prefix))
}

fn cidr_v4_range(ip: u32, prefix: u8) -> (u32, u32) {
    if prefix == 0 {
        return (0, u32::MAX);
    }
    let mask = u32::MAX << (32 - prefix);
    let start = ip & mask;
    let end = start | !mask;
    (start, end)
}

fn cidr_v6_range(ip: u128, prefix: u8) -> (u128, u128) {
    if prefix == 0 {
        return (0, u128::MAX);
    }
    let mask = u128::MAX << (128 - prefix);
    let start = ip & mask;
    let end = start | !mask;
    (start, end)
}

fn merge_u32_ranges(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    let mut current = ranges[0];
    for &(start, end) in &ranges[1..] {
        if start <= current.1.saturating_add(1) {
            current.1 = current.1.max(end);
        } else {
            merged.push(current);
            current = (start, end);
        }
    }
    merged.push(current);
    merged
}

fn merge_u128_ranges(mut ranges: Vec<(u128, u128)>) -> Vec<(u128, u128)> {
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u128, u128)> = Vec::with_capacity(ranges.len());
    let mut current = ranges[0];
    for &(start, end) in &ranges[1..] {
        if start <= current.1.saturating_add(1) {
            current.1 = current.1.max(end);
        } else {
            merged.push(current);
            current = (start, end);
        }
    }
    merged.push(current);
    merged
}

pub fn normalize_ip_str(s: &str) -> Option<IpAddr> {
    IpAddr::from_str(s.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_cidr_index_matches_ipv4_and_ipv6_edge_cases() {
        let manual: Vec<(IpAddr, u8)> = [
            "10.0.0.0/24",
            "10.0.1.0/24",   // adjacent to 10.0.0.0/24 -> coalesced
            "10.0.0.128/25", // overlapping
            "192.0.2.42/32",
            "2001:db8::/32",
            "2001:db8:1::/48", // overlapping
            "::1/128",
        ]
        .into_iter()
        .filter_map(parse_cidr)
        .collect();

        let idx = CompiledCidrIndex::rebuild(&manual, &[], false, &[], false);
        // 10.0.0.0/24 + 10.0.1.0/24 coalesce into a single range, plus 192.0.2.42/32
        assert_eq!(idx.v4.len(), 2);
        assert_eq!(idx.v6.len(), 2);

        assert!(idx.contains("10.0.0.1".parse().unwrap()));
        assert!(idx.contains("10.0.1.255".parse().unwrap()));
        assert!(!idx.contains("10.0.2.0".parse().unwrap()));
        assert!(idx.contains("192.0.2.42".parse().unwrap()));
        assert!(!idx.contains("192.0.2.41".parse().unwrap()));
        assert!(!idx.contains("192.0.2.43".parse().unwrap()));
        assert!(idx.contains("2001:db8::1".parse().unwrap()));
        assert!(idx.contains("2001:db8:ffff::1".parse().unwrap()));
        assert!(!idx.contains("2001:db9::1".parse().unwrap()));
        assert!(idx.contains("::1".parse().unwrap()));
        assert!(!idx.contains("::2".parse().unwrap()));
    }

    #[test]
    fn compiled_cidr_index_handles_slash_zero() {
        let manual = vec![parse_cidr("0.0.0.0/0").unwrap(), parse_cidr("::/0").unwrap()];
        let idx = CompiledCidrIndex::rebuild(&manual, &[], false, &[], false);
        assert!(idx.contains("1.2.3.4".parse().unwrap()));
        assert!(idx.contains("255.255.255.255".parse().unwrap()));
        assert!(idx.contains("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn ip_block_list_fast_path_and_30k_cidrs() {
        let mut cfg = IpBlockConfig::default();
        cfg.enabled = false;
        cfg.blocked_cidrs.push("10.0.0.0/8".to_string());
        let list = IpBlockList::new(&cfg);
        assert!(!list.is_blocked("10.1.2.3".parse().unwrap()));

        // Populate 30,000 disjoint /24 networks (simulating X4BNet VPN list scale)
        cfg.enabled = true;
        cfg.blocked_cidrs.clear();
        for i in 0u32..30_000 {
            let b1 = ((i >> 8) & 0xff) as u8;
            let b2 = (i & 0xff) as u8;
            // Use odd second-level spacing so entries stay disjoint
            cfg.blocked_cidrs.push(format!("{}.{}.{}.0/25", 1 + (b1 % 220), b2, (i % 2) * 2));
        }
        let list = IpBlockList::new(&cfg);
        assert!(list.is_blocked("1.0.0.1".parse().unwrap()));
        assert!(!list.is_blocked("1.0.0.200".parse().unwrap()));
        assert!(!list.is_blocked("223.255.255.254".parse().unwrap()));
    }
}
