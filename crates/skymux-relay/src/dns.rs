use crate::config::MAX_ALLOWED_DNS_CACHE_ENTRIES;
use anyhow::{anyhow, Result};
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::{pem::PemObject, CertificateDer};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::lookup_host;
use tokio::sync::RwLock;

pub(crate) fn build_edge_tls_config(extra_ca: Option<&PathBuf>) -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = extra_ca {
        let data = std::fs::read(path)?;
        let mut rd = std::io::BufReader::new(data.as_slice());
        for cert in CertificateDer::pem_reader_iter(&mut rd) {
            roots.add(cert?)?;
        }
    }
    let cfg =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(cfg))
}

type DnsCacheMap = HashMap<(String, u16), (Vec<SocketAddr>, Instant)>;

pub(crate) struct DnsCache {
    ttl: Duration,
    max_entries: usize,
    entries: RwLock<DnsCacheMap>,
}

impl DnsCache {
    pub(crate) fn new(ttl_secs: u64, max_entries: usize) -> Self {
        Self {
            ttl: Duration::from_secs(ttl_secs),
            max_entries: max_entries.min(MAX_ALLOWED_DNS_CACHE_ENTRIES),
            entries: RwLock::new(HashMap::new()),
        }
    }

    pub(crate) async fn insert(&self, key: (String, u16), addrs: Vec<SocketAddr>) {
        if self.ttl == Duration::ZERO || self.max_entries == 0 {
            return;
        }
        let now = Instant::now();
        let mut map = self.entries.write().await;
        if !map.contains_key(&key) && map.len() >= self.max_entries {
            map.retain(|_, (_, exp)| *exp > now);
            while map.len() >= self.max_entries {
                if let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, (_, exp))| *exp)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest_key);
                } else {
                    break;
                }
            }
        }
        map.insert(key, (addrs, now + self.ttl));
    }

    pub(crate) async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>> {
        let key = (host.to_string(), port);
        if self.ttl > Duration::ZERO && self.max_entries > 0 {
            if let Some((addrs, exp)) = self.entries.read().await.get(&key) {
                if Instant::now() < *exp {
                    return Ok(addrs.clone());
                }
            }
        }
        let addrs: Vec<SocketAddr> = lookup_host((host, port)).await?.collect();
        if addrs.is_empty() {
            return Err(anyhow!(
                "DNS lookup returned no addresses for {host}:{port}"
            ));
        }
        self.insert(key, addrs.clone()).await;
        Ok(addrs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dns_cache_enforces_max_entries_with_eviction() {
        let cache = DnsCache::new(60, 2);
        let addr: SocketAddr = "93.184.216.34:443".parse().unwrap();
        cache
            .insert(("a.example".to_string(), 443), vec![addr])
            .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        cache
            .insert(("b.example".to_string(), 443), vec![addr])
            .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        cache
            .insert(("c.example".to_string(), 443), vec![addr])
            .await;

        let map = cache.entries.read().await;
        assert_eq!(map.len(), 2);
        assert!(
            !map.contains_key(&("a.example".to_string(), 443)),
            "earliest-expiring entry should be evicted"
        );
        assert!(map.contains_key(&("b.example".to_string(), 443)));
        assert!(map.contains_key(&("c.example".to_string(), 443)));
    }
}
