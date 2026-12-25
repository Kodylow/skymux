//! Works out what pip will ask for, the way pip does: the newest release that everything allows, then
//! what that one needs. pip still decides by itself, so a wrong guess costs only time.

use super::requirement::{normalize, Environment, Requirement};
use super::version::{Limits, Version};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

pub(super) const FILES_HOST: &str = "https://files.pythonhosted.org/";
const MAX_PACKAGES: usize = 2000;

/// What pip was asked, and the Python it installs for.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PipRequest {
    /// Such as `httpx[http2]>=0.23`.
    pub needs: Vec<String>,
    /// From files with constraints. They ask for nothing by themselves.
    pub limits: Vec<String>,
    pub environment: HashMap<String, String>,
    /// The kinds of files that work here, best first, such as `cp313-cp313-manylinux_2_39_x86_64`.
    pub tags: Vec<String>,
    pub installed: Vec<Installed>,
    /// Newer releases of what was named replace installed ones.
    pub is_upgrade: bool,
    pub allows_pre_releases: bool,
    pub without_dependencies: bool,
    /// Where pip keeps what it downloaded.
    pub cache: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Installed {
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub requires_dist: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct List {
    files: Vec<ListedFile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ListedFile {
    filename: String,
    url: String,
    #[serde(default)]
    size: usize,
    #[serde(default)]
    requires_python: Option<String>,
    #[serde(default)]
    yanked: Value,
    #[serde(default)]
    core_metadata: Value,
}

#[derive(Clone, Debug)]
pub(super) struct Release {
    version: Version,
    /// Its address, from `packages/` on.
    pub(super) path: String,
    pub(super) size: usize,
    /// Whether what it needs can be read without the file itself.
    has_metadata: bool,
}

/// Which files work here.
pub(super) struct Machine {
    environment: Environment,
    python: Option<Version>,
    tags: HashMap<String, usize>,
}

impl Machine {
    /// How good a file is, best first, and its version. `None` if pip wouldn't take it.
    fn judge(&self, file: &ListedFile) -> Option<(usize, Version)> {
        let is_yanked = !matches!(file.yanked, Value::Null | Value::Bool(false));
        let limits = Limits::parse(file.requires_python.as_deref().unwrap_or(""))?;
        if is_yanked
            || self
                .python
                .as_ref()
                .is_some_and(|python| !limits.allow(python))
        {
            return None;
        }
        let Some(name) = file.filename.strip_suffix(".whl") else {
            let name = [".tar.gz", ".zip"]
                .iter()
                .find_map(|end| file.filename.strip_suffix(end))?;
            return Some((usize::MAX, Version::parse(name.rsplit_once('-')?.1)?));
        };
        // `name-version(-build)-python-abi-platform`, where the last three can each be several.
        let parts: Vec<&str> = name.split('-').collect();
        let [_, version, .., pythons, abis, platforms] = parts[..] else {
            return None;
        };
        let mut best = None;
        for python in pythons.split('.') {
            for abi in abis.split('.') {
                for platform in platforms.split('.') {
                    let rank = self.tags.get(&format!("{python}-{abi}-{platform}"));
                    best = best.into_iter().chain(rank.copied()).min();
                }
            }
        }
        Some((best?, Version::parse(version)?))
    }

    /// The best file of each release, newest release first.
    pub(super) fn releases(&self, list: List) -> Vec<Release> {
        let mut best = std::collections::BTreeMap::<Version, (usize, ListedFile)>::new();
        for file in list.files {
            let Some((rank, version)) = self.judge(&file) else {
                continue;
            };
            if best.get(&version).is_none_or(|(other, _)| rank < *other) {
                best.insert(version, (rank, file));
            }
        }
        let releases = best.into_iter().rev().filter_map(|(version, (_, file))| {
            Some(Release {
                version,
                path: file.url.strip_prefix(FILES_HOST)?.to_string(),
                size: file.size,
                has_metadata: !matches!(file.core_metadata, Value::Null | Value::Bool(false)),
            })
        });
        releases.collect()
    }
}

/// What to load next.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Load {
    /// The list of a package.
    List(String),
    /// What the file at this address needs.
    Needs(String, String),
}

/// What a file needs. `None` while it is loading.
type Needs = Option<Vec<Requirement>>;

#[derive(Default)]
struct Package {
    limits: Limits,
    extras: BTreeSet<String>,
    /// `None` until its list is here. An installed one that will do has no list.
    releases: Option<Vec<Release>>,
    chosen: Option<usize>,
    /// By address, and under nothing for the installed one.
    needs: HashMap<String, Needs>,
}

impl Package {
    fn chosen(&self) -> Option<&Release> {
        self.releases.as_ref()?.get(self.chosen?)
    }

    fn known_needs(&self) -> &[Requirement] {
        let path = self.chosen().map_or("", |release| &release.path);
        self.needs
            .get(path)
            .and_then(Option::as_deref)
            .unwrap_or(&[])
    }
}

pub(super) struct Ahead {
    pub(super) machine: std::sync::Arc<Machine>,
    installed: HashMap<String, Installed>,
    allowed: HashMap<String, Limits>,
    is_upgrade: bool,
    allows_pre_releases: bool,
    without_dependencies: bool,
    packages: HashMap<String, Package>,
    loads: Vec<Load>,
}

fn read_all(texts: &[String]) -> Vec<Requirement> {
    texts
        .iter()
        .filter_map(|text| Requirement::parse(text))
        .collect()
}

impl Ahead {
    pub(super) fn new(request: PipRequest) -> Self {
        let python = request.environment.get("python_full_version");
        let tags = request
            .tags
            .into_iter()
            .enumerate()
            .map(|(rank, tag)| (tag, rank));
        let machine = Machine {
            python: python.and_then(|text| Version::parse(text)),
            tags: tags.collect(),
            environment: request.environment,
        };
        let mut allowed = HashMap::<String, Limits>::new();
        for limit in read_all(&request.limits) {
            allowed.entry(limit.name).or_default().add(&limit.limits);
        }
        let installed = request.installed.into_iter();
        let mut ahead = Self {
            machine: std::sync::Arc::new(machine),
            installed: installed
                .map(|package| (normalize(&package.name), package))
                .collect(),
            allowed,
            is_upgrade: request.is_upgrade,
            allows_pre_releases: request.allows_pre_releases,
            without_dependencies: request.without_dependencies,
            packages: HashMap::new(),
            loads: Vec::new(),
        };
        let needs = read_all(&request.needs);
        ahead.add(
            needs
                .into_iter()
                .map(|need| (need, BTreeSet::new()))
                .collect(),
            true,
        );
        ahead
    }

    pub(super) fn has_loads(&self) -> bool {
        !self.loads.is_empty()
    }

    /// What to load since the last call.
    pub(super) fn take_loads(&mut self) -> Vec<Load> {
        std::mem::take(&mut self.loads)
    }

    /// The files that pip will probably download.
    pub(super) fn chosen(&self) -> impl Iterator<Item = &Release> {
        self.packages.values().filter_map(Package::chosen)
    }

    /// Adds needs, each with the extras of the package that has it, and all that follows from them.
    fn add(&mut self, mut waiting: Vec<(Requirement, BTreeSet<String>)>, is_typed: bool) {
        while let Some((need, extras)) = waiting.pop() {
            if !need.applies(&self.machine.environment, &extras) {
                continue;
            }
            let is_new = !self.packages.contains_key(&need.name);
            if is_new {
                if self.packages.len() == MAX_PACKAGES {
                    return;
                }
                let package = self.start(&need, is_typed);
                self.packages.insert(need.name.clone(), package);
            }
            let Some(package) = self.packages.get_mut(&need.name) else {
                continue;
            };
            let before = package.extras.len();
            package.extras.extend(need.extras);
            let has_more_limits = package.limits.add(&need.limits);
            if is_new || has_more_limits || package.extras.len() > before {
                waiting.extend(self.choose(&need.name));
            }
        }
    }

    /// A package that nobody needed before.
    fn start(&mut self, need: &Requirement, is_typed: bool) -> Package {
        let mut package = Package {
            limits: self.allowed.get(&need.name).cloned().unwrap_or_default(),
            ..Package::default()
        };
        let installed = self
            .installed
            .get(&need.name)
            .filter(|_| !(self.is_upgrade && is_typed));
        let will_do = |installed: &&Installed| {
            let version = Version::parse(&installed.version);
            version.is_some_and(|v| need.limits.allow(&v) && package.limits.allow(&v))
        };
        if let Some(installed) = installed.filter(will_do) {
            package.releases = Some(Vec::new());
            let needs = read_all(&installed.requires_dist);
            package.needs.insert(String::new(), Some(needs));
        } else {
            self.loads.push(Load::List(need.name.clone()));
        }
        package
    }

    /// Chooses a release again, and returns what it needs if that is known.
    fn choose(&mut self, name: &str) -> Vec<(Requirement, BTreeSet<String>)> {
        let Some(package) = self.packages.get_mut(name) else {
            return Vec::new();
        };
        let releases = package.releases.as_deref().unwrap_or(&[]);
        let allowed = || {
            let releases = releases.iter().enumerate();
            releases.filter(|(_, release)| package.limits.allow(&release.version))
        };
        let allows_pre_releases = self.allows_pre_releases || package.limits.name_pre_release();
        let is_final = |release: &Release| allows_pre_releases || !release.version.is_pre_release();
        let best = allowed()
            .find(|(_, release)| is_final(release))
            .or_else(|| allowed().next());
        package.chosen = best.map(|(i, _)| i);
        if self.without_dependencies {
            return Vec::new();
        }
        if let Some((_, release)) = best.filter(|(_, release)| release.has_metadata) {
            if !package.needs.contains_key(&release.path) {
                package.needs.insert(release.path.clone(), None);
                self.loads
                    .push(Load::Needs(name.to_string(), release.path.clone()));
            }
        }
        let needs = package.known_needs().iter();
        needs
            .map(|need| (need.clone(), package.extras.clone()))
            .collect()
    }

    pub(super) fn list_is_here(&mut self, name: &str, releases: Vec<Release>) {
        if let Some(package) = self.packages.get_mut(name) {
            package.releases = Some(releases);
            let needs = self.choose(name);
            self.add(needs, false);
        }
    }

    /// Takes the `METADATA` of a file.
    pub(super) fn needs_are_here(&mut self, name: &str, path: &str, metadata: &str) {
        let head = metadata.split("\n\n").next().unwrap_or("");
        let lines = head
            .lines()
            .filter_map(|line| line.strip_prefix("Requires-Dist:"));
        let needs = lines.filter_map(Requirement::parse).collect();
        if let Some(package) = self.packages.get_mut(name) {
            package.needs.insert(path.to_string(), Some(needs));
            let needs = self.choose(name);
            self.add(needs, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|text| text.to_string()).collect()
    }

    fn request(needs: &[&str]) -> PipRequest {
        let environment = [
            ("python_full_version", "3.13.2"),
            ("python_version", "3.13"),
        ];
        PipRequest {
            needs: texts(needs),
            environment: environment
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .into(),
            tags: texts(&["cp313-cp313-manylinux_2_17_x86_64", "py3-none-any"]),
            ..PipRequest::default()
        }
    }

    /// Answers all loads. Each file is `name`, and what it needs.
    fn finish(ahead: &mut Ahead, index: &[(&str, &str)]) -> Vec<String> {
        loop {
            let loads = ahead.take_loads();
            if loads.is_empty() {
                break;
            }
            for load in loads {
                match load {
                    Load::List(name) => {
                        let start = format!("{name}-");
                        let files = index.iter().filter(|(file, _)| file.starts_with(&start));
                        let files: Vec<_> = files.map(|(file, _)| serde_json::json!({
                            "filename": file,
                            "url": format!("https://files.pythonhosted.org/packages/{file}"),
                            "size": 5,
                            "requires-python": file.contains("-9").then_some("<3"),
                            "yanked": file.contains("-8"),
                            "core-metadata": {"sha256": "ab"},
                        })).collect();
                        let list =
                            serde_json::from_value(serde_json::json!({ "files": files })).unwrap();
                        let releases = ahead.machine.releases(list);
                        ahead.list_is_here(&name, releases);
                    }
                    Load::Needs(name, path) => {
                        let file = path.strip_prefix("packages/").unwrap();
                        let needs = index.iter().find(|(name, _)| *name == file).unwrap().1;
                        let lines = needs.split('|').filter(|need| !need.is_empty());
                        let lines: String = lines
                            .map(|need| format!("Requires-Dist: {need}\n"))
                            .collect();
                        let metadata = format!("Name: x\n{lines}\nRequires-Dist: words\n");
                        ahead.needs_are_here(&name, &path, &metadata);
                    }
                }
            }
        }
        let mut chosen: Vec<_> = ahead
            .chosen()
            .map(|r| r.path["packages/".len()..].to_string())
            .collect();
        chosen.sort();
        chosen
    }

    #[test]
    fn chooses_the_newest_files_that_work_here() {
        let index = [
            ("a-1-py3-none-any.whl", ""),
            ("a-2-py3-none-any.whl", ""),
            (
                "a-2-cp313-cp313-manylinux1_x86_64.manylinux_2_17_x86_64.whl",
                "",
            ),
            ("a-2.tar.gz", ""),
            ("a-3-cp313-cp313-win_amd64.whl", ""),
            ("a-4rc1-py3-none-any.whl", ""),
            ("a-8-py3-none-any.whl", ""),
            ("a-9-py3-none-any.whl", ""),
        ];
        let best = "a-2-cp313-cp313-manylinux1_x86_64.manylinux_2_17_x86_64.whl";
        for (need, file) in [
            ("A", best),
            ("a<2", index[0].0),
            ("a>=3a1", index[5].0),
            ("a>3", index[5].0),
        ] {
            assert_eq!(
                finish(&mut Ahead::new(request(&[need])), &index),
                [file],
                "{need}"
            );
        }
    }

    #[test]
    fn follows_needs_until_everything_fits() {
        let index = [
            (
                "web-1-py3-none-any.whl",
                "core<2|speed; extra == 'fast'|old; python_version < '3'",
            ),
            ("core-1-py3-none-any.whl", "web"),
            ("core-2-py3-none-any.whl", "never"),
            ("speed-1-py3-none-any.whl", "core[more]"),
        ];
        let mut ahead = Ahead::new(request(&["core", "web[fast]"]));
        let files = [
            "core-1-py3-none-any.whl",
            "speed-1-py3-none-any.whl",
            "web-1-py3-none-any.whl",
        ];
        let chosen = finish(&mut ahead, &index);
        assert!(
            files.iter().all(|file| chosen.contains(&file.to_string())),
            "{chosen:?}"
        );

        let mut limited = request(&["core"]);
        limited.limits = texts(&["core<2", "speed==1"]);
        assert_eq!(
            finish(&mut Ahead::new(limited), &index),
            [files[0], files[2]]
        );
    }

    #[test]
    fn what_is_installed_stays_unless_it_no_longer_fits() {
        let index = [("a-2-py3-none-any.whl", ""), ("b-1-py3-none-any.whl", "")];
        let with_a = |needs: &[&str]| {
            let mut request = request(needs);
            request.installed.push(Installed {
                name: "A".to_string(),
                version: "1".to_string(),
                requires_dist: texts(&["b"]),
            });
            request
        };
        assert_eq!(
            finish(&mut Ahead::new(with_a(&["a"])), &index),
            [index[1].0]
        );
        assert_eq!(
            finish(&mut Ahead::new(with_a(&["a>1"])), &index),
            [index[0].0]
        );
        let mut upgrade = with_a(&["a"]);
        upgrade.is_upgrade = true;
        assert_eq!(finish(&mut Ahead::new(upgrade), &index), [index[0].0]);
    }
}
