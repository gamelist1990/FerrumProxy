use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::net::lookup_host;

const NUM_SHARDS: usize = 32;
const POSITIVE_TTL: Duration = Duration::from_secs(30);
const NEGATIVE_TTL: Duration = Duration::from_secs(5);
const MAX_ENTRIES_PER_SHARD: usize = 512;

struct CacheEntry {
    addrs: Option<Arc<[SocketAddr]>>,
    expires_at: Instant,
}

struct DnsCache {
    shards: Vec<Mutex<HashMap<(String, u16), CacheEntry>>>,
}

impl DnsCache {
    fn new() -> Self {
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for _ in 0..NUM_SHARDS {
            shards.push(Mutex::new(HashMap::new()));
        }
        Self { shards }
    }

    fn shard_index(host: &str, port: u16) -> usize {
        let mut h: u64 = 0xcbf29ce484222325 ^ (port as u64);
        for b in host.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        (h as usize) & (NUM_SHARDS - 1)
    }

    fn get(&self, host: &str, port: u16, now: Instant) -> Option<Option<Arc<[SocketAddr]>>> {
        let shard = self.shards[Self::shard_index(host, port)]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = (host.to_string(), port);
        if let Some(entry) = shard.get(&key) {
            if entry.expires_at > now {
                return Some(entry.addrs.clone());
            }
        }
        None
    }

    fn insert(&self, host: String, port: u16, addrs: Option<Arc<[SocketAddr]>>, now: Instant) {
        let ttl = if addrs.is_some() {
            POSITIVE_TTL
        } else {
            NEGATIVE_TTL
        };
        let mut shard = self.shards[Self::shard_index(&host, port)]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if shard.len() >= MAX_ENTRIES_PER_SHARD {
            shard.retain(|_, entry| entry.expires_at > now);
            if shard.len() >= MAX_ENTRIES_PER_SHARD {
                if let Some(oldest_key) = shard
                    .iter()
                    .min_by_key(|(_, entry)| entry.expires_at)
                    .map(|(k, _)| k.clone())
                {
                    shard.remove(&oldest_key);
                }
            }
        }
        shard.insert(
            (host, port),
            CacheEntry {
                addrs,
                expires_at: now + ttl,
            },
        );
    }
}

fn global_cache() -> &'static DnsCache {
    static CACHE: OnceLock<DnsCache> = OnceLock::new();
    CACHE.get_or_init(DnsCache::new)
}

/// Resolve `(host, port)` with a zero-lock fast path for literal IP addresses
/// and a sharded 30 s TTL cache for hostnames so bursts never saturate Tokio's
/// blocking threadpool with redundant `getaddrinfo(3)` calls.
pub async fn resolve_all_cached(host: &str, port: u16) -> Result<Arc<[SocketAddr]>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(Arc::from([SocketAddr::new(ip, port)]));
    }

    let now = Instant::now();
    let cache = global_cache();
    if let Some(cached) = cache.get(host, port, now) {
        return cached.with_context(|| format!("DNS lookup for {host}:{port} recently failed"));
    }

    match lookup_host((host, port)).await {
        Ok(iter) => {
            let resolved: Vec<SocketAddr> = iter.collect();
            if resolved.is_empty() {
                cache.insert(host.to_string(), port, None, Instant::now());
                anyhow::bail!("DNS lookup for {host}:{port} returned no addresses");
            }
            let arc: Arc<[SocketAddr]> = Arc::from(resolved);
            cache.insert(host.to_string(), port, Some(Arc::clone(&arc)), Instant::now());
            Ok(arc)
        }
        Err(err) => {
            cache.insert(host.to_string(), port, None, Instant::now());
            Err(err).with_context(|| format!("failed to resolve {host}:{port}"))
        }
    }
}

pub async fn resolve_first_cached(host: &str, port: u16) -> Result<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    let addrs = resolve_all_cached(host, port).await?;
    addrs
        .first()
        .copied()
        .with_context(|| format!("no address resolved for {host}:{port}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn literal_ipv4_and_ipv6_resolve_without_dns() {
        let v4 = resolve_first_cached("127.0.0.1", 19132).await.unwrap();
        assert_eq!(v4, "127.0.0.1:19132".parse().unwrap());
        let v6 = resolve_first_cached("::1", 443).await.unwrap();
        assert_eq!(v6, "[::1]:443".parse().unwrap());
    }
}
