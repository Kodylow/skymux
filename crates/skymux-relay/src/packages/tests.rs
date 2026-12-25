use super::*;

fn list(json: &str) -> Option<Arc<PackageList>> {
    Some(Arc::new(PackageList::read(json.as_bytes()).unwrap()))
}

/// Runs a search against a registry in memory, and returns `name@version` for all it found.
fn found(registry: &[(&str, &str)], wanted: &[(&str, &str)], if_needed: &[(&str, &str)]) -> String {
    let needs = |pairs: &[(&str, &str)]| {
        let need = |(name, range): &(&str, &str)| Need {
            name: name.to_string(),
            range: range.to_string(),
        };
        pairs.iter().map(need).collect()
    };
    let mut search = Search::new(&PackagesRequest {
        wanted: needs(wanted),
        if_needed: needs(if_needed),
        node: "v22.1.0".to_string(),
    });
    while let Some(name) = search.to_load.pop() {
        let json = registry.iter().find(|(n, _)| *n == name);
        search.loaded(name, json.and_then(|(_, json)| list(json)));
    }
    let all = search.result().into_iter();
    let all = all.map(|p| format!("{}@{}", p.name, p.versions.join(",")));
    all.collect::<Vec<_>>().join(" ")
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
    let me = || places_of("pass:places-test".to_string());
    let first = me();
    let taken = first.clone().try_acquire_many_owned(2).unwrap();
    assert!(me().try_acquire().is_err());
    let other = places_of("pass:places-test-2".to_string());
    assert!(other.try_acquire().is_ok());
    drop((taken, first));
    assert!(me().try_acquire().is_ok());
}
