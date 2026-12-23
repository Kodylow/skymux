//! Reads which file uses which, and finds what breaks the rules.

use super::apps;
use super::rust::{self, Crate, Module};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Deserialize)]
struct Config {
    /// Bottom first.
    layers: Vec<String>,
    crates: BTreeMap<String, CrateConfig>,
    apps: BTreeMap<String, AppConfig>,
}

#[derive(Deserialize)]
struct CrateConfig {
    layer: String,
    /// The modules at the top of the crate, bottom first. What `lib.rs` itself holds is `lib`, and
    /// sits above them all unless it is listed.
    modules: Vec<String>,
}

#[derive(Deserialize)]
struct AppConfig {
    root: PathBuf,
    /// Extension of its source files.
    files: String,
    /// The folders in `root`, bottom first.
    folders: Vec<String>,
    /// The crate that holds its engine, as a library or a program.
    runs: String,
}

/// A file, or a crate as a whole.
#[derive(Serialize)]
struct Node {
    name: String,
    /// The crate or app that it is in.
    package: String,
    /// The place of its module or folder in the package.
    place: usize,
    lines: usize,
}

/// `from` uses `to`, by place in the list of nodes.
#[derive(Serialize)]
struct Use {
    from: usize,
    to: usize,
    line: usize,
    name: String,
}

#[derive(Serialize)]
struct Package {
    name: String,
    /// Place in the list of layers. Apps stand above them.
    layer: usize,
    /// Modules or folders, bottom first.
    parts: Vec<String>,
    /// The crate that an app runs.
    runs: Option<String>,
}

#[derive(Serialize)]
pub struct Graph {
    layers: Vec<String>,
    packages: Vec<Package>,
    files: Vec<Node>,
    uses: Vec<Use>,
    /// Everything that breaks the rules, one line each.
    pub problems: Vec<String>,
}

/// The crates that each crate ships with, by folder.
fn dependencies(root: &Path) -> Result<BTreeMap<String, Vec<String>>> {
    let args = [
        "metadata",
        "--format-version",
        "1",
        "--no-deps",
        "--offline",
    ];
    let output = Command::new(option_env!("CARGO").unwrap_or("cargo"))
        .args(args)
        .current_dir(root)
        .output()?;
    ensure!(output.status.success(), "cargo metadata failed");
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let packages = metadata["packages"].as_array().context("no packages")?;
    // The command's package is `skymux`, so crates are named by folder.
    let folder = |package: &serde_json::Value| {
        let manifest = Path::new(package["manifest_path"].as_str()?);
        Some(manifest.parent()?.file_name()?.to_str()?.to_string())
    };
    let folders: BTreeMap<&str, String> = packages
        .iter()
        .filter_map(|p| Some((p["name"].as_str()?, folder(p)?)))
        .collect();
    let shipped = |package: &serde_json::Value| -> Vec<String> {
        let all = package["dependencies"].as_array().into_iter().flatten();
        all.filter(|d| d["kind"].as_str() != Some("dev"))
            .filter_map(|d| folders.get(d["name"].as_str()?).cloned())
            .collect()
    };
    Ok(packages
        .iter()
        .filter_map(|p| Some((folder(p)?, shipped(p))))
        .collect())
}

impl Graph {
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Read the code under `root`, the repository's folder.
    pub fn read(root: &Path) -> Result<Self> {
        let config = std::fs::read(root.join(".config/layers.json"))?;
        let config: Config = serde_json::from_slice(&config).context(".config/layers.json")?;
        let mut graph = Self {
            layers: config.layers.clone(),
            packages: Vec::new(),
            files: Vec::new(),
            uses: Vec::new(),
            problems: Vec::new(),
        };
        graph.add_crates(root, &config)?;
        for (name, app) in &config.apps {
            graph.add_app(root, name, app, config.layers.len())?;
        }
        graph.check_places();
        graph.check_circles();
        Ok(graph)
    }

    fn add_crates(&mut self, root: &Path, config: &Config) -> Result<()> {
        let dependencies = dependencies(root)?;
        let layer = |folder: &str| {
            let layer = &config.crates.get(folder)?.layer;
            config.layers.iter().position(|l| l == layer)
        };
        for (folder, uses) in &dependencies {
            let Some(own) = layer(folder) else {
                self.problems
                    .push(format!("{folder} has no layer in .config/layers.json"));
                continue;
            };
            for other in uses.iter().filter(|other| layer(other) >= Some(own)) {
                let problem = format!("{folder} depends on {other}, which is not below it");
                self.problems.push(problem);
            }
        }
        let mut crates = Vec::new();
        for (folder, krate) in &config.crates {
            if !dependencies.contains_key(folder) {
                self.problems
                    .push(format!("{folder} is listed, but does not exist"));
                continue;
            }
            crates.push(Crate::read(
                folder,
                &root.join("crates").join(folder).join("src"),
            )?);
            let mut parts = krate.modules.clone();
            // Programs and the root use everything, unless the root is listed lower down.
            for top in ["lib", "bin"] {
                if !parts.iter().any(|part| part == top) {
                    parts.push(top.to_string());
                }
            }
            self.packages.push(Package {
                name: folder.clone(),
                layer: layer(folder).unwrap_or(0),
                parts,
                runs: None,
            });
        }
        let mut places = BTreeMap::<(String, Module), usize>::new();
        for krate in &crates {
            let mut seen = BTreeSet::from(["lib", "bin"].map(str::to_string));
            for (module, file) in &krate.files {
                let part = module.first().map_or("lib", |part| part);
                seen.insert(part.to_string());
                places.insert((krate.folder.clone(), module.clone()), self.files.len());
                let name = if module.is_empty() {
                    "lib".to_string()
                } else {
                    module.join("/")
                };
                self.add_file(&krate.folder, name, part, file.lines);
            }
            self.check_listed(&krate.folder, &seen);
        }
        for krate in &crates {
            for module in krate.files.keys() {
                let from = places[&(krate.folder.clone(), module.clone())];
                for (folder, module, (line, name)) in rust::uses(&crates, krate, module) {
                    let to = places[&(folder, module)];
                    self.add_use(Use {
                        from,
                        to,
                        line,
                        name,
                    });
                }
            }
        }
        Ok(())
    }

    fn add_app(&mut self, root: &Path, name: &str, app: &AppConfig, layer: usize) -> Result<()> {
        if !self.packages.iter().any(|p| p.name == app.runs) {
            self.problems
                .push(format!("{name} runs {}, which does not exist", app.runs));
        }
        let files = apps::read(&root.join(&app.root), &app.files)?;
        self.packages.push(Package {
            name: name.to_string(),
            layer,
            parts: app.folders.clone(),
            runs: Some(app.runs.clone()),
        });
        let first = self.files.len();
        let mut seen = BTreeSet::new();
        for (path, file) in &files {
            let folder = path.split_once('/').map_or("", |(folder, _)| folder);
            seen.insert(folder.to_string());
            self.add_file(name, path.clone(), folder, file.lines);
        }
        self.check_listed(name, &seen);
        let place = |path: &str| first + files.keys().position(|p| p == path).unwrap_or(0);
        for path in files.keys() {
            for (there, (line, name)) in apps::uses(&files, path) {
                let (from, to) = (place(path), place(&there));
                self.add_use(Use {
                    from,
                    to,
                    line,
                    name,
                });
            }
        }
        Ok(())
    }

    fn package(&self, name: &str) -> &Package {
        let found = self.packages.iter().find(|p| p.name == name);
        found.expect("files are added after their package")
    }

    fn add_file(&mut self, package: &str, name: String, part: &str, lines: usize) {
        let parts = &self.package(package).parts;
        let place = parts.iter().position(|p| p == part);
        if place.is_none() {
            let problem = format!("{package}: {name} is in no part listed in .config/layers.json");
            self.problems.push(problem);
        }
        self.files.push(Node {
            name,
            package: package.to_string(),
            place: place.unwrap_or(0),
            lines,
        });
    }

    fn check_listed(&mut self, package: &str, seen: &BTreeSet<String>) {
        let parts = &self.package(package).parts;
        let missing = parts.iter().filter(|part| !seen.contains(*part));
        let missing: Vec<_> = missing
            .map(|part| format!("{package}: `{part}` is listed, but does not exist"))
            .collect();
        self.problems.extend(missing);
    }

    /// Keep one use for each pair of files.
    fn add_use(&mut self, new: Use) {
        if new.from != new.to
            && !self
                .uses
                .iter()
                .any(|u| (u.from, u.to) == (new.from, new.to))
        {
            self.uses.push(new);
        }
    }

    fn describe(&self, used: &Use) -> String {
        let (from, to) = (&self.files[used.from], &self.files[used.to]);
        let (package, line, name) = (&from.package, used.line, &used.name);
        format!(
            "{package}: {} uses `{name}` from {} (line {line})",
            from.name, to.name
        )
    }

    fn check_places(&mut self) {
        let is_up = |u: &&Use| {
            let (from, to) = (&self.files[u.from], &self.files[u.to]);
            from.package == to.package && to.place > from.place
        };
        let up = self.uses.iter().filter(is_up);
        let up: Vec<_> = up
            .map(|u| self.describe(u) + ", which is above it")
            .collect();
        self.problems.extend(up);
    }

    fn check_circles(&mut self) {
        let mut used_by_each = vec![Vec::new(); self.files.len()];
        for used in &self.uses {
            used_by_each[used.from].push(used.to);
        }
        let reaches = |from: usize, to: usize| {
            let mut seen = BTreeSet::new();
            let mut pending = vec![from];
            while let Some(file) = pending.pop() {
                if file == to {
                    return true;
                }
                if seen.insert(file) {
                    pending.extend(&used_by_each[file]);
                }
            }
            false
        };
        let round = self.uses.iter().filter(|u| reaches(u.to, u.from));
        let round: Vec<_> = round.map(|u| self.describe(u) + ", in a circle").collect();
        self.problems.extend(round);
    }
}
