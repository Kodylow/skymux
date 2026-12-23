use super::*;

const URL: &str = "https://example.com/a";
/// Sun, 06 Nov 1994 08:49:37 GMT
const NOW_UNIX: u64 = 784_111_777;

fn wall() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(NOW_UNIX)
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn response(headers: &str, body: &str) -> Bytes {
    format!(
        "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into()
}

fn policy(headers: &str) -> Option<Policy> {
    Policy::for_response(&response(headers, "hello"), wall())
}

fn lifetimes(headers: &str) -> Option<(u64, u64)> {
    policy(headers).map(|p| (p.fresh.as_secs(), p.stale.as_secs()))
}

fn req(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn store_at(cache: &EdgeCache, url: &str, raw: &Bytes, now: Instant) -> bool {
    cache.insert_at(url, &[], raw, now, wall())
}

fn kind(lookup: &Lookup) -> &'static str {
    match lookup {
        Lookup::Fresh(_) => "fresh",
        Lookup::Stale(_) => "stale",
        Lookup::Expired(_) => "expired",
        Lookup::Miss => "miss",
    }
}

fn stored(cache: &EdgeCache, url: &str, now: Instant) -> StoredResponse {
    match cache.get_at(url, &[], now) {
        Lookup::Fresh(s) | Lookup::Stale(s) | Lookup::Expired(s) => s,
        Lookup::Miss => panic!("{url} is not stored"),
    }
}

#[test]
fn lifetimes_follow_the_origin() {
    let cases = [
        ("Cache-Control: public, max-age=60\r\n", Some((60, 60))),
        ("cache-control: PUBLIC, MAX-AGE=120\r\n", Some((120, 120))),
        // Short lifetimes are usable for 30 s in total.
        ("Cache-Control: max-age=5\r\n", Some((5, 25))),
        ("Cache-Control: max-age=999999\r\n", Some((86_400, 86_400))),
        // Time already spent in a CDN counts.
        ("Cache-Control: max-age=60\r\nAge: 20\r\n", Some((40, 40))),
        ("Cache-Control: max-age=60\r\nAge: 90\r\n", None),
        (
            "Cache-Control: max-age=60, stale-while-revalidate=300\r\n",
            Some((60, 300)),
        ),
        (
            "Cache-Control: max-age=60, must-revalidate\r\n",
            Some((60, 0)),
        ),
        (
            "Cache-Control: max-age=60, s-maxage=9999\r\n",
            Some((60, 0)),
        ),
        ("Cache-Control: s-maxage=9999\r\n", None),
        // max-age wins over Expires.
        (
            "Cache-Control: max-age=60\r\nExpires: 0\r\n",
            Some((60, 60)),
        ),
        (
            "Expires: Sun, 06 Nov 1994 08:51:17 GMT\r\n",
            Some((100, 100)),
        ),
        // The origin's own clock is the reference when it sends one.
        (
            "Date: Sun, 06 Nov 1994 08:50:37 GMT\r\nExpires: Sun, 06 Nov 1994 08:51:17 GMT\r\n",
            Some((40, 40)),
        ),
        ("Expires: 0\r\n", None),
        // 1000 s old: guess a tenth of that, and do not stretch a guess any further.
        (
            "Last-Modified: Sun, 06 Nov 1994 08:32:57 GMT\r\n",
            Some((100, 0)),
        ),
        (
            "Last-Modified: Sat, 06 Nov 1993 08:49:37 GMT\r\n",
            Some((3600, 0)),
        ),
        // Kept only so it can be revalidated.
        ("Cache-Control: no-cache\r\nETag: \"a\"\r\n", Some((0, 0))),
        ("ETag: \"a\"\r\n", Some((0, 0))),
        ("Cache-Control: max-age=0\r\nETag: \"a\"\r\n", Some((0, 0))),
        ("Cache-Control: max-age=abc\r\n", None),
        ("Cache-Control: no-cache\r\n", None),
        ("Content-Type: text/plain\r\n", None),
    ];
    for (headers, expected) in cases {
        assert_eq!(lifetimes(headers), expected, "{headers:?}");
    }
}

#[test]
fn personal_or_unrepeatable_responses_are_never_stored() {
    for headers in [
        "Cache-Control: max-age=60, no-store\r\n",
        "Cache-Control: No-Store, max-age=60\r\n",
        "Cache-Control: PRIVATE, max-age=60\r\n",
        "Cache-Control: max-age=60\r\nCache-Control: private\r\n",
        "Cache-Control: max-age=60\r\nSet-Cookie: id=1\r\n",
        "Cache-Control: max-age=60\r\nVary: *\r\n",
        "Cache-Control: private\r\nETag: \"a\"\r\n",
    ] {
        assert_eq!(policy(headers), None, "{headers:?}");
    }
}

#[test]
fn other_statuses_and_damaged_responses_are_never_stored() {
    let raws: [&[u8]; 9] = [
        b"",
        b"\xff\xfe\xfd\xfc",
        b"HTTP/1.1 200 OK\r\nCache-Control: max-age=60",
        b"HTTP/1.1 206 Partial Content\r\nCache-Control: max-age=60\r\nContent-Length: 1\r\n\r\na",
        b"HTTP/1.1 301 Moved Permanently\r\nCache-Control: max-age=60\r\nContent-Length: 0\r\n\r\n",
        b"HTTP/1.1 304 Not Modified\r\nCache-Control: max-age=60\r\nContent-Length: 0\r\n\r\n",
        b"HTTP/1.1 500 Oops 200 \r\nCache-Control: max-age=60\r\nContent-Length: 0\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nCache-Control: max-age=60\r\nContent-Length: 10\r\n\r\ncut",
        b"HTTP/1.1 200 OK\r\nCache-Control: max-age=60\r\n\r\nunknown length",
    ];
    for raw in raws {
        assert_eq!(
            Policy::for_response(raw, wall()),
            None,
            "{}",
            String::from_utf8_lossy(raw)
        );
    }
}

#[test]
fn binary_bodies_and_header_lookalikes_in_the_body_are_ignored() {
    let mut raw =
        b"HTTP/1.1 200 OK\r\nCache-Control: max-age=45\r\nContent-Length: 4\r\n\r\n".to_vec();
    raw.extend_from_slice(&[0xff, 0xfe, 0x00, 0x80]);
    assert_eq!(Policy::for_response(&raw, wall()).unwrap().fresh, secs(45));
    let tricky = response("Cache-Control: max-age=30\r\n", "Cache-Control: no-store");
    assert!(Policy::for_response(&tricky, wall()).is_some());
}

#[test]
fn entries_go_from_fresh_to_stale_to_expired() {
    let cache = EdgeCache::new(8);
    let t0 = Instant::now();
    assert_eq!(cache.get_at(URL, &[], t0), Lookup::Miss);
    assert!(store_at(
        &cache,
        URL,
        &response("Cache-Control: max-age=60\r\n", "ok"),
        t0
    ));
    for (at, expected) in [
        (0, "fresh"),
        (59, "fresh"),
        (60, "stale"),
        (119, "stale"),
        (120, "expired"),
    ] {
        assert_eq!(
            kind(&cache.get_at(URL, &[], t0 + secs(at))),
            expected,
            "{at} s"
        );
    }
}

#[test]
fn served_copies_state_their_age() {
    let cache = EdgeCache::new(8);
    let t0 = Instant::now();
    let raw = response("Age: 7\r\nCache-Control: max-age=60\r\n", "ok");
    store_at(&cache, URL, &raw, t0);
    let (start, rest) = stored(&cache, URL, t0 + secs(10)).wire_parts();
    assert_eq!(
        [start, rest].concat(),
        b"HTTP/1.1 200 OK\r\nAge: 17\r\nCache-Control: max-age=60\r\nContent-Length: 2\r\n\r\nok"
    );
}

#[test]
fn vary_keeps_different_variants_apart() {
    let cache = EdgeCache::new(8);
    let raw = response(
        "Cache-Control: max-age=60\r\nVary: Accept-Encoding, Accept-Language\r\n",
        "bonjour",
    );
    let french = req(&[("Accept-Language", "fr"), ("Accept-Encoding", "gzip")]);
    cache.insert(URL, &french, &raw);
    let french_br = req(&[("accept-language", "fr"), ("Accept-Encoding", "br")]);
    assert_eq!(kind(&cache.get(URL, &french_br)), "fresh");
    assert_eq!(
        cache.get(URL, &req(&[("Accept-Language", "en")])),
        Lookup::Miss
    );
    assert_eq!(cache.get(URL, &[]), Lookup::Miss);
}

#[test]
fn least_recently_used_entries_leave_first() {
    let raw = response("Cache-Control: max-age=60\r\n", &"x".repeat(100));
    let t0 = Instant::now();
    for cache in [
        EdgeCache::new(2),
        EdgeCache::with_max_bytes(100, raw.len() * 9 / 2),
    ] {
        let room = if cache.max_entries == 2 { 2 } else { 4 };
        for i in 0..room {
            store_at(&cache, &format!("/{i}"), &raw, t0 + secs(i));
        }
        cache.get_at("/0", &[], t0 + secs(10));
        store_at(&cache, "/new", &raw, t0 + secs(11));
        assert_eq!(cache.get_at("/1", &[], t0 + secs(12)), Lookup::Miss);
        assert_eq!(kind(&cache.get_at("/0", &[], t0 + secs(12))), "fresh");
        let store = cache.store();
        assert_eq!(store.entries.len() as u64, room);
        assert_eq!(store.bytes, raw.len() * room as usize);
    }
}

#[test]
fn replacing_an_entry_evicts_nothing_and_huge_or_disabled_storage_is_skipped() {
    let cache = EdgeCache::with_max_bytes(2, 1000);
    let t0 = Instant::now();
    let raw = response("Cache-Control: max-age=60\r\n", "v1");
    store_at(&cache, "/a", &raw, t0);
    store_at(&cache, "/b", &raw, t0);
    store_at(&cache, "/a", &raw, t0 + secs(1));
    assert_eq!(cache.store().entries.len(), 2);

    let huge = response("Cache-Control: max-age=60\r\n", &"x".repeat(500));
    store_at(&cache, "/huge", &huge, t0);
    assert_eq!(cache.get("/huge", &[]), Lookup::Miss);

    let disabled = EdgeCache::new(0);
    store_at(&disabled, URL, &raw, t0);
    assert_eq!(disabled.get(URL, &[]), Lookup::Miss);
}

#[test]
fn an_uncacheable_response_displaces_the_old_copy() {
    let cache = EdgeCache::new(8);
    cache.insert(URL, &[], &response("Cache-Control: max-age=60\r\n", "old"));
    assert!(!cache.insert(URL, &[], &response("Cache-Control: no-store\r\n", "new")));
    assert_eq!(cache.get(URL, &[]), Lookup::Miss);
}

#[test]
fn a_304_renews_the_stored_body() {
    let cache = EdgeCache::new(8);
    let t0 = Instant::now();
    let raw = response(
        "ETag: \"v1\"\r\nCache-Control: max-age=60, must-revalidate\r\nX-Keep: 1\r\n",
        "body",
    );
    store_at(&cache, URL, &raw, t0);
    let old = stored(&cache, URL, t0 + secs(500));
    assert!(!old.serve_on_error());

    let mut headers = req(&[("Accept", "*/*"), ("If-None-Match", "\"browser\"")]);
    assert!(old.make_conditional(&mut headers));
    assert_eq!(
        headers,
        req(&[("Accept", "*/*"), ("If-None-Match", "\"v1\"")])
    );

    let renewed = old
        .refreshed_by(b"HTTP/1.1 304 Not Modified\r\nCache-Control: max-age=90\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        .unwrap();
    assert_eq!(
        renewed,
        "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nX-Keep: 1\r\nContent-Length: 4\r\nCache-Control: max-age=90\r\n\r\nbody"
    );
    store_at(&cache, URL, &renewed, t0 + secs(500));
    assert_eq!(kind(&cache.get_at(URL, &[], t0 + secs(589))), "fresh");
}

#[test]
fn requests_choose_their_cache_mode() {
    use CacheMode::*;
    let mode =
        |method: &str, pairs: &[(&str, &str)]| CacheMode::for_request(method, &req(pairs), false);
    assert_eq!(mode("GET", &[("Accept", "*/*")]), Use);
    assert_eq!(mode("GET", &[("Cache-Control", "max-age=0")]), Revalidate);
    assert_eq!(mode("GET", &[("Pragma", "no-cache")]), Revalidate);
    assert_eq!(
        mode("GET", &[("Cache-Control", "no-cache"), ("Cookie", "a=1")]),
        Bypass
    );
    assert_eq!(mode("GET", &[("Cache-Control", "no-store")]), Bypass);
    for personal in [
        "Authorization",
        "Cookie",
        "X-API-Key",
        "X-Auth-Token",
        "Api-Key",
    ] {
        assert_eq!(mode("GET", &[(personal, "x")]), Bypass, "{personal}");
    }
    assert_eq!(mode("GET", &[("Sec-Fetch-Mode", "cors")]), Use);
    assert_eq!(mode("GET", &[("Range", "bytes=0-1")]), Bypass);
    assert_eq!(mode("POST", &[]), Bypass);
    assert_eq!(CacheMode::for_request("GET", &[], true), Bypass);
}

fn lead(cache: &Arc<EdgeCache>, headers: &Headers) -> FetchLead {
    match cache.begin_fetch(URL, headers) {
        Fetch::Lead(lead) => lead,
        Fetch::Follow(_) => panic!("expected to lead"),
    }
}

fn follow(cache: &Arc<EdgeCache>, headers: &Headers) -> FetchFollower {
    match cache.begin_fetch(URL, headers) {
        Fetch::Follow(follower) => follower,
        Fetch::Lead(_) => panic!("expected to follow"),
    }
}

#[tokio::test]
async fn identical_requests_share_one_fetch() {
    let cache = Arc::new(EdgeCache::new(8));
    let raw = Bytes::from_static(b"shared");
    let leader = lead(&cache, &[]);
    let follower = follow(&cache, &req(&[("If-None-Match", "\"x\"")]));
    // A request that differs in any other header may get another response, so it never joins.
    drop(lead(&cache, &req(&[("Accept-Language", "fr")])));
    leader.share(&raw);
    assert_eq!(follower.wait().await, Some(raw));
    drop(lead(&cache, &[]));
}

#[tokio::test]
async fn followers_are_released_when_the_response_is_private_or_the_leader_dies() {
    let cache = Arc::new(EdgeCache::new(8));
    let leader = lead(&cache, &[]);
    let follower = follow(&cache, &[]);
    drop(leader);
    assert_eq!(follower.wait().await, None);

    let leader = lead(&cache, &[]);
    let follower = follow(&cache, &[]);
    leader.keep_private();
    assert_eq!(follower.wait().await, None);
    // From now on nobody waits for this URL, because waiting would only cost a round trip.
    let _a = lead(&cache, &[]);
    let _b = lead(&cache, &[]);
}
