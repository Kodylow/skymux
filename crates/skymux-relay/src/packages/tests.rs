use super::list::{Effort, TooMuch};
use super::search::is_name;
use super::*;
use skymux_proto::packages::Need;

fn list(json: &str) -> Option<Arc<PackageList>> {
    Some(Arc::new(PackageList::read(json.as_bytes()).unwrap()))
}

/// Runs a search against a registry in memory, and returns `name@version` for all it found.
fn found(registry: &[(&str, &str)], wanted: &[(&str, &str)], if_needed: &[(&str, &str)]) -> String {
    try_to_find(registry, wanted, if_needed).unwrap()
}

fn try_to_find(
    registry: &[(&str, &str)],
    wanted: &[(&str, &str)],
    if_needed: &[(&str, &str)],
) -> Result<String, &'static str> {
    let needs = |pairs: &[(&str, &str)]| {
        let need = |(name, range): &(&str, &str)| Need {
            name: name.to_string(),
            range: range.to_string(),
        };
        pairs.iter().map(need).collect()
    };
    let request = PackagesRequest {
        wanted: needs(wanted),
        if_needed: needs(if_needed),
        node: "v22.1.0".to_string(),
    };
    let mut search = Search::new(&request, Instant::now() + DEADLINE);
    search.go_on()?;
    while let Some(name) = search.to_load.pop() {
        let json = registry.iter().find(|(n, _)| *n == &*name);
        search.loaded(name, json.and_then(|(_, json)| list(json)))?;
    }
    let all = search.result().into_iter();
    let all = all.map(|p| format!("{}@{}", p.name, p.versions.join(",")));
    Ok(all.collect::<Vec<_>>().join(" "))
}

#[test]
fn follows_dependencies_to_the_end() {
    let registry = [
        (
            "app",
            r#"{"dist-tags": {"latest": "1.0.0"}, "versions": {"1.0.0": {
            "dependencies": {"loop": "^1", "old": "npm:loop@~0.9", "gone": "1", "fork": "git://x"},
            "optionalDependencies": {"native": "*"}}}}"#,
        ),
        (
            "loop",
            r#"{"dist-tags": {"latest": "1.2.0"}, "versions": {"0.9.1": {}, "1.0.0": {},
            "1.2.0": {"dependencies": {"app": "*"}}}}"#,
        ),
        (
            "native",
            r#"{"versions": {"0.1.0": {"peerDependencies": {"tool": "1"},
            "peerDependenciesMeta": {"tool": {"optional": true}}}}}"#,
        ),
        (
            "tool",
            r#"{"versions": {"1.0.0": {"dependencies": {"left-out": "1"},
            "peerDependencies": {"loop": "1.0.0"}}}}"#,
        ),
        ("left-out", r#"{"versions": {"1.0.0": {}}}"#),
    ];
    // npm looks at `tool` and what goes with it, but installs neither it nor what it needs.
    assert_eq!(
        found(&registry, &[("app", "")], &[]),
        "app@1.0.0 loop@1.2.0,1.0.0,0.9.1 native@0.1.0 tool@1.0.0"
    );
}

#[test]
fn what_is_installed_counts_only_for_packages_that_are_needed() {
    let registry = [
        (
            "a",
            r#"{"dist-tags": {"latest": "2.0.0"}, "versions": {"1.0.0": {}, "2.0.0": {}}}"#,
        ),
        ("b", r#"{"versions": {"1.0.0": {}}}"#),
    ];
    let installed = [("a", "^1"), ("b", "^1")];
    assert_eq!(
        found(&registry, &[("a", "latest")], &installed),
        "a@2.0.0,1.0.0"
    );
}

#[test]
fn only_real_names_become_addresses() {
    for name in ["a", "@types/node", "JSONStream", "lodash.merge", "a~b_c-d"] {
        assert!(is_name(name), "{name}");
    }
    for name in [
        "", ".", "..", "a/b", "@a", "@a/", "@a/b/c", "a?b", "a b", "a%2fb", "@/x", "\r\n",
    ] {
        assert!(!is_name(name), "{name}");
    }
}

#[test]
fn one_person_gets_two_places() {
    let me = || places_of("pass:places-test".to_string()).unwrap();
    let first = me();
    let taken = first.clone().try_acquire_many_owned(2).unwrap();
    assert!(me().try_acquire().is_err());
    let other = places_of("pass:places-test-2".to_string()).unwrap();
    assert!(other.try_acquire().is_ok());
    drop((taken, first));
    assert!(me().try_acquire().is_ok());
}

#[test]
fn a_person_has_only_a_few_requests_waiting() {
    let me = || places_of("pass:waiting-test".to_string());
    let mut waiting: Vec<_> = std::iter::from_fn(me).take(100).collect();
    assert_eq!(waiting.len(), PARALLEL_PER_PERSON + WAITING_PER_PERSON);
    assert!(places_of("pass:waiting-test-2".to_string()).is_some());
    waiting.pop();
    assert!(me().is_some());
}

/// A package with `count` releases that each need the next one.
fn chain(count: usize) -> String {
    let release = |i| format!(r#""{i}.0.0": {{"dependencies": {{"a": "{}.0.0"}}}}"#, i + 1);
    let all: Vec<_> = (0..count).map(release).collect();
    format!(r#"{{"versions": {{{}}}}}"#, all.join(","))
}

#[test]
fn a_package_that_needs_itself_over_and_over_does_no_harm() {
    let find = |json: &str| try_to_find(&[("a", json)], &[("a", "0.0.0")], &[]);
    let all = find(&chain(5000)).unwrap();
    assert_eq!(all.split(',').count(), 5000);
    // More than a device takes.
    assert_eq!(find(&chain(20_001)), Err(TOO_MANY));
}

#[test]
fn a_range_can_not_keep_the_relay_busy() {
    let releases: Vec<_> = (0..3000).map(|i| format!(r#""{i}.0.0": {{}}"#)).collect();
    let json = format!(r#"{{"versions": {{{}}}}}"#, releases.join(","));
    let long = "<0||".repeat(1_000_000) + "*";
    assert_eq!(found(&[("a", &json)], &[("a", &long)], &[]), "");
    // Many short ones reach the limit of the whole search.
    let ranges: Vec<_> = (0..2000)
        .map(|i| "<0||".repeat(250) + &format!("<{i}"))
        .collect();
    let wanted: Vec<_> = ranges.iter().map(|range| ("a", &range[..])).collect();
    assert_eq!(try_to_find(&[("a", &json)], &wanted, &[]), Err(TOO_MANY));
    let list = list(&json).unwrap();
    assert_eq!(list.choose("<0", None, &mut Effort(100)), Err(TooMuch));
}

#[test]
fn a_search_ends_at_its_deadline() {
    let request = PackagesRequest {
        wanted: vec![Need {
            name: "a".to_string(),
            range: String::new(),
        }],
        if_needed: Vec::new(),
        node: String::new(),
    };
    let mut search = Search::new(&request, Instant::now());
    assert_eq!(search.go_on(), Err(TOO_LATE));
}

#[test]
fn cache_evicts_least_recently_used_without_wiping_hot_packages() {
    let sample = list(r#"{"versions": {"1.0.0": {}}}"#).unwrap();
    let mut kept = Kept::new(sample.bytes * 2);
    let t0 = Instant::now();
    kept.keep("hot".to_string(), &sample, t0);
    kept.keep("cold".to_string(), &sample, t0 + Duration::from_secs(1));
    // Touching "hot" makes "cold" the oldest-used entry.
    assert!(kept.get("hot", t0 + Duration::from_secs(2)).is_some());
    kept.keep("new".to_string(), &sample, t0 + Duration::from_secs(3));
    assert!(kept.get("hot", t0 + Duration::from_secs(4)).is_some());
    assert!(kept.get("new", t0 + Duration::from_secs(4)).is_some());
    assert!(kept.get("cold", t0 + Duration::from_secs(4)).is_none());
}

#[tokio::test]
async fn concurrent_requests_for_the_same_package_share_one_fetch() {
    let cache = Arc::new(PackageCache::new(MAX_KEPT_BYTES));
    let fetches = Arc::new(AtomicUsize::new(0));
    let requests = (0..8).map(|_| {
        let (cache, fetches) = (Arc::clone(&cache), Arc::clone(&fetches));
        async move {
            cache
                .get_or_load("react", move || async move {
                    fetches.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Ok(PackageList::read(br#"{"versions": {"1.0.0": {}}}"#)?)
                })
                .await
        }
    });
    let results = futures_util::future::join_all(requests).await;
    assert!(results.iter().all(Result::is_ok));
    assert_eq!(fetches.load(Ordering::SeqCst), 1);
}
