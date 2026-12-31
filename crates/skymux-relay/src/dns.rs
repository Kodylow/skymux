use crate::config::MAX_ALLOWED_DNS_CACHE_ENTRIES;
use crate::origin::Upstream;
use crate::owner::Owner;
use anyhow::{anyhow, Result};
use futures_util::future::{BoxFuture, FutureExt, Shared};
use rustls::{ClientConfig, RootCertStore};
use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};
use tokio::net::lookup_host;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Trusts the public certificate authorities, and keeps idle connections to websites for reuse.
pub(crate) fn web_upstream() -> Result<Arc<Upstream>> {
    let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let cfg =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(Arc::new(Upstream::new(Arc::new(cfg))))
}

/// Nearly every lookup that gets an answer has it by now: 99% of 1,273 popular sites, asked from a
/// data centre for the first time, took under 0.64 seconds.
const LOST_AFTER: Duration = Duration::from_millis(700);
/// Lost packets are rare. When more names than this are late, asking again only adds to the load.
const MAX_SECOND_QUESTIONS: usize = 64;
/// Names one person can look up at once. More of them wait. Each holds one of the system's 512
/// threads for lookups until there is an answer, and some name servers never give one.
const MAX_LOOKUPS_PER_PERSON: usize = 64;

type SharedLookup = Shared<BoxFuture<'static, std::result::Result<Arc<[IpAddr]>, Arc<str>>>>;
type Resolver = dyn Fn(String) -> BoxFuture<'static, std::io::Result<Vec<IpAddr>>> + Send + Sync;

struct DnsEntry {
    ips: Arc<[IpAddr]>,
    resolved_at: Instant,
}

#[derive(Default)]
struct DnsState {
    /// How many more names each person may look up now.
    shares: HashMap<Owner, Weak<Semaphore>>,
    entries: HashMap<Arc<str>, DnsEntry>,
    /// One record per answer, so eviction never scans live hosts under the shared lock.
    by_age: BTreeSet<(Instant, Arc<str>)>,
    /// Lookups in progress. A host leaves this map as soon as its lookup finishes.
    inflight: HashMap<String, SharedLookup>,
}

struct DnsInner {
    ttl: Duration,
    max_entries: usize,
    resolver: Box<Resolver>,
    state: Mutex<DnsState>,
}

/// Host lookup cache shared by tunnels and page loads.
///
/// Concurrent lookups of one host always share a single query. Answers are kept only when the TTL
/// is non-zero, so blind (zero-knowledge) relays, which run with a zero TTL, retain no host names.
///
/// Callers must check every returned address against the egress policy on every call: a cached
/// answer is never proof that an address is allowed.
pub(crate) struct DnsCache {
    inner: Arc<DnsInner>,
}

/// Asks again if there is no answer after `late`, and takes the first. The system waits 5 seconds
/// for a lost packet.
///
/// A question to a name server that never answers holds one of the system's few threads for as long,
/// so only `spare` second ones run at once. They keep their place until they end, even if nobody
/// waits for them any more.
async fn asked_twice<T, F>(
    late: Duration,
    spare: Arc<Semaphore>,
    ask: impl Fn() -> F,
) -> std::io::Result<T>
where
    T: Send + 'static,
    F: Future<Output = std::io::Result<T>> + Send + 'static,
{
    let first = ask();
    tokio::pin!(first);
    if let Ok(answer) = tokio::time::timeout(late, &mut first).await {
        return answer;
    }
    let Ok(place) = spare.try_acquire_owned() else {
        return first.await;
    };
    let second = ask();
    let second = tokio::spawn(async move {
        let answer = second.await;
        drop(place);
        answer
    });
    let second = async { second.await.map_err(std::io::Error::other)? };
    tokio::pin!(second);
    tokio::select! {
        answer = &mut first => match answer {
            Err(_) => second.await,
            ok => ok,
        },
        answer = &mut second => match answer {
            Err(_) => first.await,
            ok => ok,
        },
    }
}

impl DnsCache {
    pub(crate) fn new(ttl_secs: u64, max_entries: usize) -> Self {
        let spare = Arc::new(Semaphore::new(MAX_SECOND_QUESTIONS));
        Self::with_resolver(
            Duration::from_secs(ttl_secs),
            max_entries,
            Box::new(move |host| {
                asked_twice(LOST_AFTER, spare.clone(), move || {
                    let host = host.clone();
                    async move {
                        let addrs = lookup_host((host.as_str(), 0)).await?;
                        Ok(addrs.map(|a| a.ip()).collect())
                    }
                })
                .boxed()
            }),
        )
    }

    fn with_resolver(ttl: Duration, max_entries: usize, resolver: Box<Resolver>) -> Self {
        Self {
            inner: Arc::new(DnsInner {
                ttl,
                max_entries: max_entries.min(MAX_ALLOWED_DNS_CACHE_ENTRIES),
                resolver,
                state: Mutex::new(DnsState::default()),
            }),
        }
    }

    pub(crate) async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>> {
        self.resolve_for(None, host, port).await
    }

    /// The same for something that `owner` opened, who gets a share of the lookups and no more.
    pub(crate) async fn resolve_for(
        &self,
        owner: Option<&Owner>,
        host: &str,
        port: u16,
    ) -> Result<Vec<SocketAddr>> {
        let with_port = |ips: &[IpAddr]| ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect();
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(with_port(&[ip]));
        }
        let key = host.to_ascii_lowercase();
        if let Some(ips) = self.inner.cached(&key) {
            return Ok(with_port(&ips));
        }
        let place = match owner.filter(|_| !self.inner.is_looking_up(&key)) {
            Some(owner) => Some(self.inner.share_of(owner).acquire_owned().await?),
            None => None,
        };
        match self.inner.lookup(key, place).await {
            Ok(ips) => Ok(with_port(&ips)),
            Err(e) => Err(anyhow!("{e}")),
        }
    }
}

impl DnsInner {
    fn state(&self) -> std::sync::MutexGuard<'_, DnsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_looking_up(&self, key: &str) -> bool {
        self.state().inflight.contains_key(key)
    }

    fn share_of(&self, owner: &Owner) -> Arc<Semaphore> {
        let mut state = self.state();
        if let Some(share) = state.shares.get(owner).and_then(Weak::upgrade) {
            return share;
        }
        // Nobody uses these any more.
        state.shares.retain(|_, share| share.strong_count() > 0);
        let share = Arc::new(Semaphore::new(MAX_LOOKUPS_PER_PERSON));
        state.shares.insert(owner.clone(), Arc::downgrade(&share));
        share
    }

    fn retains_answers(&self) -> bool {
        self.ttl > Duration::ZERO && self.max_entries > 0
    }

    /// A usable cached answer. One in the last quarter of its TTL is also refreshed in the
    /// background, so hosts in active use never wait for a lookup again.
    fn cached(self: &Arc<Self>, key: &str) -> Option<Arc<[IpAddr]>> {
        if !self.retains_answers() {
            return None;
        }
        let (ips, age) = {
            let state = self.state();
            let entry = state.entries.get(key)?;
            (entry.ips.clone(), entry.resolved_at.elapsed())
        };
        if age >= self.ttl {
            return None;
        }
        if age >= self.ttl.mul_f32(0.75) {
            drop(self.lookup(key.to_string(), None));
        }
        Some(ips)
    }

    /// Join the lookup in progress for `key`, or start one. The lookup runs in its own task, so it
    /// completes for the other waiters even if the caller that started it goes away.
    /// `place` is given back once there is an answer, not when the callers stop waiting.
    fn lookup(self: &Arc<Self>, key: String, place: Option<OwnedSemaphorePermit>) -> SharedLookup {
        let mut state = self.state();
        if let Some(pending) = state.inflight.get(&key) {
            return pending.clone();
        }
        let inner = self.clone();
        let host = key.clone();
        let shared = async move {
            let answer = (inner.resolver)(host.clone()).await;
            drop(place);
            let mut state = inner.state();
            state.inflight.remove(&host);
            match answer {
                Ok(ips) if ips.is_empty() => {
                    Err(format!("DNS lookup returned no addresses for {host}").into())
                }
                Ok(ips) => {
                    let ips: Arc<[IpAddr]> = ips.into();
                    if inner.retains_answers() {
                        state.insert(
                            host,
                            DnsEntry {
                                ips: ips.clone(),
                                resolved_at: Instant::now(),
                            },
                            inner.max_entries,
                            inner.ttl,
                        );
                    }
                    Ok(ips)
                }
                Err(e) => Err(e.to_string().into()),
            }
        }
        .boxed()
        .shared();
        state.inflight.insert(key, shared.clone());
        tokio::spawn(shared.clone());
        shared
    }
}

impl DnsState {
    fn insert(&mut self, host: String, entry: DnsEntry, max_entries: usize, ttl: Duration) {
        let host = if let Some((name, old)) = self.entries.remove_entry(host.as_str()) {
            // A refresh moves the name to the back without consuming another slot.
            self.by_age.remove(&(old.resolved_at, name.clone()));
            name
        } else {
            if self.entries.len() >= max_entries {
                // All answers have the same TTL, so expired answers form a prefix.
                while let Some((at, name)) = self.by_age.first() {
                    if self.entries.len() < max_entries
                        && entry.resolved_at.duration_since(*at) < ttl
                    {
                        break;
                    }
                    self.entries.remove(name);
                    self.by_age.pop_first();
                }
            }
            Arc::from(host)
        };
        self.by_age.insert((entry.resolved_at, host.clone()));
        self.entries.insert(host, entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Resolver that takes 20 ms and answers 93.184.216.N, where N counts the queries made.
    fn counting_cache(ttl: Duration, max_entries: usize) -> (DnsCache, Arc<AtomicUsize>) {
        let queries = Arc::new(AtomicUsize::new(0));
        let q = queries.clone();
        let cache = DnsCache::with_resolver(
            ttl,
            max_entries,
            Box::new(move |host| {
                let n = q.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    if host == "missing.example" {
                        return Err(std::io::Error::other("no such host"));
                    }
                    Ok(vec![IpAddr::from([93, 184, 216, n as u8])])
                }
                .boxed()
            }),
        );
        (cache, queries)
    }

    #[tokio::test]
    async fn dns_cache_enforces_max_entries_with_eviction() {
        let (cache, _) = counting_cache(Duration::from_secs(60), 2);
        for host in ["a.example", "b.example", "c.example"] {
            cache.resolve(host, 443).await.unwrap();
        }
        let state = cache.inner.state();
        assert_eq!(state.entries.len(), 2);
        assert!(
            !state.entries.contains_key("a.example"),
            "oldest entry should be evicted"
        );
    }

    #[test]
    fn refreshing_a_full_cache_protects_the_new_answer_from_eviction() {
        let mut state = DnsState::default();
        let start = Instant::now();
        for (host, n) in [("a", 1), ("b", 2), ("a", 3), ("c", 4)] {
            let ips = Arc::from([IpAddr::from([192, 0, 2, n])]);
            let resolved_at = start + Duration::from_secs(n.into());
            state.insert(
                host.into(),
                DnsEntry { ips, resolved_at },
                2,
                Duration::from_secs(60),
            );
        }
        assert_eq!(&*state.entries["a"].ips, &[IpAddr::from([192, 0, 2, 3])]);
        assert!(state.entries.contains_key("c"));
        assert!(!state.entries.contains_key("b"));
        assert_eq!(state.by_age.len(), 2);
    }

    #[test]
    fn eviction_removes_all_expired_answers_and_keeps_live_ones() {
        let mut state = DnsState::default();
        let start = Instant::now();
        for (host, seconds) in [("a", 0), ("b", 0), ("c", 1), ("d", 60)] {
            let entry = DnsEntry {
                ips: Arc::from([IpAddr::from([192, 0, 2, 1])]),
                resolved_at: start + Duration::from_secs(seconds),
            };
            state.insert(host.into(), entry, 3, Duration::from_secs(60));
        }
        assert_eq!(state.entries.len(), 2);
        assert!(state.entries.contains_key("c") && state.entries.contains_key("d"));
        assert_eq!(state.by_age.len(), 2);
    }

    /// The first answer takes 5 seconds, later ones none. Returns how long the lookup took.
    async fn first_question_lost(spare: &Arc<Semaphore>) -> Duration {
        let asked = Arc::new(AtomicUsize::new(0));
        let started = tokio::time::Instant::now();
        let answer = asked_twice(LOST_AFTER, spare.clone(), move || {
            let is_first = asked.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                if is_first {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                Ok(7)
            }
        });
        assert_eq!(answer.await.unwrap(), 7);
        started.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_question_is_asked_again() {
        let spare = Arc::new(Semaphore::new(1));
        assert_eq!(first_question_lost(&spare).await, LOST_AFTER);
        assert_eq!(spare.available_permits(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn one_person_cannot_block_the_lookups_of_others() {
        let cache = DnsCache::with_resolver(
            Duration::ZERO,
            8,
            Box::new(|host| {
                async move {
                    if host.ends_with(".silent.example") {
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                    Ok(vec![IpAddr::from([93, 184, 216, 1])])
                }
                .boxed()
            }),
        );
        let (greedy, other) = (Owner::Pass("a".to_string()), Owner::Session(1));
        let within = Duration::from_secs(6);
        let ask = |owner, host: String| {
            let cache = &cache;
            async move {
                let answer = cache.resolve_for(Some(owner), &host, 443);
                tokio::time::timeout(within, answer).await.is_ok()
            }
        };
        let silent = (0..300).map(|n| ask(&greedy, format!("{n}.silent.example")));
        futures_util::future::join_all(silent).await;
        // Everyone stopped waiting, but the name server still has not answered.
        assert_eq!(cache.inner.state().inflight.len(), MAX_LOOKUPS_PER_PERSON);
        assert!(ask(&other, "example.com".to_string()).await);

        tokio::time::sleep(within).await;
        assert!(ask(&greedy, "example.com".to_string()).await);
        assert_eq!(cache.inner.state().shares.len(), 1, "people who left stay");
    }

    #[tokio::test(start_paused = true)]
    async fn silent_name_servers_get_few_second_questions() {
        let spare = Arc::new(Semaphore::new(1));
        let silent = asked_twice(LOST_AFTER, spare.clone(), || async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(())
        });
        // Whoever asked has left, but the system is still busy with the question.
        assert!(tokio::time::timeout(LOST_AFTER * 2, silent).await.is_err());
        assert_eq!(first_question_lost(&spare).await, Duration::from_secs(5));
    }

    #[tokio::test]
    async fn one_answer_serves_every_port_and_letter_case() {
        let (cache, queries) = counting_cache(Duration::from_secs(60), 8);
        let https = cache.resolve("Example.com", 443).await.unwrap();
        let http = cache.resolve("example.com", 80).await.unwrap();
        assert_eq!(https, vec!["93.184.216.1:443".parse().unwrap()]);
        assert_eq!(http, vec!["93.184.216.1:80".parse().unwrap()]);
        assert_eq!(queries.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn blind_mode_shares_concurrent_lookups_but_retains_nothing() {
        let (cache, queries) = counting_cache(Duration::ZERO, 8);
        let lookups = (0..10).map(|_| cache.resolve("example.com", 443));
        for r in futures_util::future::join_all(lookups).await {
            r.unwrap();
        }
        assert_eq!(queries.load(Ordering::SeqCst), 1);
        {
            let state = cache.inner.state();
            assert!(
                state.entries.is_empty() && state.by_age.is_empty() && state.inflight.is_empty()
            );
        }
        cache.resolve("example.com", 443).await.unwrap();
        assert_eq!(queries.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn lookup_survives_the_caller_that_started_it() {
        let (cache, queries) = counting_cache(Duration::from_secs(60), 8);
        let impatient = cache.resolve("example.com", 443).now_or_never();
        assert!(impatient.is_none());
        cache.resolve("example.com", 443).await.unwrap();
        assert_eq!(queries.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failures_reach_every_waiter_and_are_not_cached() {
        let (cache, queries) = counting_cache(Duration::from_secs(60), 8);
        let (a, b) = tokio::join!(
            cache.resolve("missing.example", 443),
            cache.resolve("missing.example", 443)
        );
        assert!(a.is_err() && b.is_err());
        assert_eq!(queries.load(Ordering::SeqCst), 1);
        assert!(cache.resolve("missing.example", 443).await.is_err());
        assert_eq!(queries.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn active_hosts_refresh_before_expiry_and_expired_answers_are_not_served() {
        let (cache, queries) = counting_cache(Duration::from_millis(400), 8);
        cache.resolve("example.com", 443).await.unwrap();

        tokio::time::sleep(Duration::from_millis(320)).await;
        let early = cache.resolve("example.com", 443).await.unwrap();
        assert_eq!(early, vec!["93.184.216.1:443".parse().unwrap()]);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(queries.load(Ordering::SeqCst), 2, "refreshed ahead");

        tokio::time::sleep(Duration::from_millis(450)).await;
        let late = cache.resolve("example.com", 443).await.unwrap();
        assert_eq!(late, vec!["93.184.216.3:443".parse().unwrap()]);
    }

    #[tokio::test]
    async fn ip_literals_skip_the_resolver() {
        let (cache, queries) = counting_cache(Duration::from_secs(60), 8);
        assert_eq!(
            cache.resolve("::1", 443).await.unwrap(),
            vec!["[::1]:443".parse().unwrap()]
        );
        assert_eq!(queries.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    #[ignore = "release timing with a local resolver"]
    async fn time_full_dns_cache() {
        for (limit, count) in [(1024, 10000), (65536, 500)] {
            let cache = DnsCache::with_resolver(
                Duration::from_secs(60),
                limit,
                Box::new(|_| async { Ok(vec![IpAddr::from([192, 0, 2, 1])]) }.boxed()),
            );
            let names: Vec<_> = (0..limit + count)
                .map(|i| format!("host{i}.example"))
                .collect();
            let expected = [SocketAddr::from(([192, 0, 2, 1], 443))];
            for host in &names[..limit] {
                assert_eq!(cache.resolve(host, 443).await.unwrap(), expected);
            }
            let start = Instant::now();
            for host in &names[limit..] {
                assert_eq!(cache.resolve(host, 443).await.unwrap(), expected);
            }
            let miss = start.elapsed();
            let start = Instant::now();
            for host in names[limit..].iter().rev().take(500).cycle().take(100000) {
                assert_eq!(cache.resolve(host, 443).await.unwrap(), expected);
            }
            eprintln!(
                "{limit} miss {} ns hit {} ns",
                miss.as_nanos() / count as u128,
                start.elapsed().as_nanos() / 100000
            );
            assert_eq!(cache.inner.state().entries.len(), limit);
        }
    }
}
