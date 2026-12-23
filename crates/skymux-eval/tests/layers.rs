//! Code uses only layers below its own. `.config/layers.json` lists the crates by layer and, inside a
//! crate, its modules from the bottom up. Modules that need each other share one entry.
//!
//! When this fails, move the code to the layer it belongs to, not the entry to suit the code.

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Deserialize)]
struct Config {
    /// Bottom first.
    layers: Vec<String>,
    crates: BTreeMap<String, Crate>,
}

#[derive(Deserialize)]
struct Crate {
    layer: String,
    /// Bottom first. `lib` places code written in `lib.rs` itself, which otherwise sits on top.
    /// Without this list only the crate's own layer is checked.
    modules: Option<Vec<Vec<String>>>,
}

/// One use of a name through `crate::` or `super::`, as the first path segment after it.
#[derive(Debug, PartialEq)]
struct Use {
    line: usize,
    name: String,
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The first segments named by the path or `{…}` group that `text` starts with.
fn first_segments(text: &str) -> Vec<String> {
    let ident = |s: &str| s.chars().take_while(|c| is_ident(*c)).collect::<String>();
    let Some(group) = text.strip_prefix('{') else {
        return vec![ident(text)];
    };
    let mut depth = 0;
    let mut start = 0;
    let mut found = Vec::new();
    for (i, c) in group.char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth > 0 => depth -= 1,
            ',' | '}' if depth == 0 => {
                found.push(ident(group[start..i].trim_start()));
                start = i + 1;
                if c == '}' {
                    break;
                }
            }
            _ => {}
        }
    }
    found.retain(|name| !name.is_empty());
    found
}

/// Shipped code only: line comments and everything from the inline test module on are dropped.
fn shipped(source: &str) -> String {
    let end = source
        .find("#[cfg(test)]\nmod tests {")
        .unwrap_or(source.len());
    source[..end]
        .lines()
        .map(|line| line.split("//").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

fn uses(source: &str, prefix: &str) -> Vec<Use> {
    source
        .match_indices(prefix)
        .filter(|(at, _)| !source[..*at].ends_with(|c| is_ident(c) || c == ':'))
        .flat_map(|(at, _)| {
            let line = source[..at].matches('\n').count() + 1;
            first_segments(&source[at + prefix.len()..])
                .into_iter()
                .map(move |name| Use { line, name })
        })
        .collect()
}

/// Every `.rs` file under `dir`, sorted.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

fn check_modules(krate: &str, src: &Path, order: &[Vec<String>]) -> Vec<String> {
    let place = |name: &str| order.iter().position(|e| e.iter().any(|m| m == name));
    let lib_place = place("lib").unwrap_or(order.len());
    let mut problems = Vec::new();
    let mut seen = BTreeSet::from(["lib".to_string()]);

    for file in rust_files(src) {
        let inside = file.strip_prefix(src).unwrap();
        let top = inside.components().next().unwrap().as_os_str();
        let module = top.to_str().unwrap().trim_end_matches(".rs").to_string();
        let stem = file.file_stem().unwrap().to_str().unwrap();
        // Programs in `bin` sit on top of everything, like `lib.rs`.
        if module == "lib" || module == "bin" || stem == "tests" || stem.ends_with("_tests") {
            continue;
        }
        let first_visit = seen.insert(module.clone());
        let Some(from) = place(&module) else {
            if first_visit {
                problems.push(format!(
                    "{krate}: module `{module}` is not in .config/layers.json"
                ));
            }
            continue;
        };
        let source = shipped(&std::fs::read_to_string(&file).unwrap());
        let mut found = uses(&source, "crate::");
        if inside.components().count() == 1 || inside.ends_with("mod.rs") {
            found.extend(uses(&source, "super::"));
        }
        for Use { line, name } in found {
            // A name that is no module lives in `lib.rs`, or is re-exported there.
            let to = place(&name).unwrap_or(lib_place);
            if to > from {
                problems.push(format!(
                    "{krate}: {}:{line} uses `{name}`, which is above `{module}`",
                    inside.display()
                ));
            }
        }
    }
    for listed in order.iter().flatten().filter(|m| !seen.contains(*m)) {
        problems.push(format!(
            "{krate}: .config/layers.json lists `{listed}`, which does not exist"
        ));
    }
    problems
}

#[test]
fn nothing_uses_a_layer_above_its_own() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let config: Config =
        serde_json::from_slice(&std::fs::read(root.join(".config/layers.json")).unwrap()).unwrap();
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(output.status.success(), "cargo metadata failed");
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();

    // The command's package is `skymux`, so crates are named by folder.
    let packages: BTreeMap<&str, (&str, &serde_json::Value)> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let manifest = Path::new(p["manifest_path"].as_str().unwrap());
            let folder = manifest.parent().unwrap().file_name().unwrap();
            (p["name"].as_str().unwrap(), (folder.to_str().unwrap(), p))
        })
        .collect();
    let height = |folder: &str| {
        let layer = &config.crates.get(folder)?.layer;
        let height = config.layers.iter().position(|l| l == layer);
        Some(height.unwrap_or_else(|| panic!("{folder}: unknown layer {layer}")))
    };

    let mut problems = Vec::new();
    for (folder, package) in packages.values() {
        let Some(from) = height(folder) else {
            problems.push(format!("{folder} is not in .config/layers.json"));
            continue;
        };
        for dependency in package["dependencies"].as_array().unwrap() {
            let shipped = dependency["kind"].as_str() != Some("dev");
            let Some((to_folder, _)) = packages.get(dependency["name"].as_str().unwrap()) else {
                continue;
            };
            if shipped && height(to_folder).is_some_and(|to| to > from) {
                problems.push(format!(
                    "{folder} depends on {to_folder}, which is above it"
                ));
            }
        }
        if let Some(order) = &config.crates[*folder].modules {
            let src = root.join("crates").join(folder).join("src");
            problems.extend(check_modules(folder, &src, order));
        }
    }
    let folders: BTreeSet<&str> = packages.values().map(|(folder, _)| *folder).collect();
    for listed in config
        .crates
        .keys()
        .filter(|c| !folders.contains(c.as_str()))
    {
        problems.push(format!(
            ".config/layers.json lists {listed}, which does not exist"
        ));
    }
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn uses_are_found_in_paths_and_groups() {
    let source = "use crate::{pool::{self, io}, stream::Stream};\nlet x = crate::config::Y;\n\
                  // crate::comment\nlet z = my_crate::no;\n#[cfg(test)]\nmod tests {\nuse crate::top;\n}\n";
    let found: Vec<_> = uses(&shipped(source), "crate::")
        .into_iter()
        .map(|u| (u.line, u.name))
        .collect();
    let expected = [(1, "pool"), (1, "stream"), (2, "config")];
    assert_eq!(found, expected.map(|(line, name)| (line, name.to_string())));
}
