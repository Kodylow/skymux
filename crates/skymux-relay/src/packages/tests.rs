use super::*;

fn list(json: &str) -> Option<Arc<PackageList>> {
    Some(Arc::new(PackageList::read(json.as_bytes()).unwrap()))
}

/// Runs a search against a registry in memory, and returns `name@version` for all it found.
fn found(registry: &[(&str, &str)], wanted: &[(&str, &str)], if_needed: &[(&str, &str)]) -> String {
    let mut search = Search::new("v22.1.0");
    for (name, range) in if_needed {
        search.need_if_needed(name, range);
    }
    for (name, range) in wanted {
        search.need(name, range);
    }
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
        ("app", r#"{"dist-tags": {"latest": "1.0.0"}, "versions": {"1.0.0": {
            "dependencies": {"loop": "^1", "old": "npm:loop@~0.9", "gone": "1", "fork": "git://x"},
            "optionalDependencies": {"native": "*"}}}}"#),
        ("loop", r#"{"dist-tags": {"latest": "1.2.0"}, "versions": {"0.9.1": {}, "1.0.0": {},
            "1.2.0": {"dependencies": {"app": "*"}}}}"#),
        ("native", r#"{"versions": {"0.1.0": {"peerDependencies": {"unused": "1", "loop": "1.0.0"},
            "peerDependenciesMeta": {"unused": {"optional": true}, "loop": {"optional": true}}}}}"#),
        ("unused", r#"{"versions": {"1.0.0": {}}}"#),
    ];
    // `loop` 1.0.0 is there because npm may have to look at it for `native`.
    assert_eq!(
        found(&registry, &[("app", "")], &[]),
        "app@1.0.0 loop@1.2.0,1.0.0,0.9.1 native@0.1.0"
    );
}

#[test]
fn what_is_installed_counts_only_for_packages_that_are_needed() {
    let registry = [
        ("a", r#"{"dist-tags": {"latest": "2.0.0"}, "versions": {"1.0.0": {}, "2.0.0": {}}}"#),
        ("b", r#"{"versions": {"1.0.0": {}}}"#),
    ];
    let installed = [("a", "^1"), ("b", "^1")];
    assert_eq!(found(&registry, &[("a", "latest")], &installed), "a@2.0.0,1.0.0");
}

#[test]
fn only_real_names_become_addresses() {
    for name in ["a", "@types/node", "JSONStream", "lodash.merge", "a~b_c-d"] {
        assert!(is_name(name), "{name}");
    }
    for name in ["", ".", "..", "a/b", "@a", "@a/", "@a/b/c", "a?b", "a b", "a%2fb", "@/x", "\r\n"] {
        assert!(!is_name(name), "{name}");
    }
}

#[test]
fn one_person_gets_two_places() {
    let me = || Place::take("pass:places-test".to_string());
    let (one, two) = (me(), me());
    assert!(one.is_some() && two.is_some() && me().is_none());
    drop(one);
    assert!(me().is_some());
}
