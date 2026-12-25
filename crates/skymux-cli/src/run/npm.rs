//! What `skymux run npm install` does before npm starts: it reads what the project needs, and has the
//! running SkyMux get the descriptions of just those versions. If anything is unusual, npm runs as it
//! always does.

use super::settings::Settings;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{Map, Value};
use skymux_client::{Prepared, RUN_HEADER};
use skymux_net::Head;
use skymux_proto::packages::{Need, PackagesRequest};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const REGISTRY: &str = "https://registry.npmjs.org/";
/// All of npm's words for installing.
const INSTALL: [&str; 13] = [
    "install", "add", "i", "in", "ins", "inst", "insta", "instal", "isnt", "isnta", "isntal",
    "isntall", "ci",
];
/// Options that leave alone which versions npm picks. With any other, npm runs as always.
const HARMLESS: [&str; 26] = [
    "-D",
    "-E",
    "-O",
    "-P",
    "-S",
    "-d",
    "-dd",
    "-f",
    "-q",
    "-s",
    "--force",
    "--ignore-scripts",
    "--legacy-peer-deps",
    "--loglevel",
    "--no-audit",
    "--no-fund",
    "--no-progress",
    "--no-save",
    "--quiet",
    "--save",
    "--save-dev",
    "--save-exact",
    "--save-optional",
    "--save-prod",
    "--silent",
    "--verbose",
];
/// npm asks for this many packages at once. Its own limit of 15 makes many short waits long ones.
const AT_ONCE: &str = "48";
const PREPARE_WITHIN: Duration = Duration::from_secs(120);
const MAX_ANSWER_BYTES: u64 = 1024 * 1024;

/// Settings for npm. Empty if there is nothing to gain.
pub(super) async fn prepare(npm: &OsStr, args: &[OsString], proxy: &str) -> Settings {
    let args: Option<Vec<&str>> = args.iter().map(|arg| arg.to_str()).collect();
    let Some(args) = args.filter(|args| {
        let word = args.iter().find(|arg| !arg.starts_with('-'));
        word.is_some_and(|word| INSTALL.contains(word))
    }) else {
        return Settings::new();
    };
    let mut settings = Settings::new();
    if std::env::var_os("npm_config_maxsockets").is_none() {
        settings.push(("npm_config_maxsockets", AT_ONCE.into()));
    }
    let start = Instant::now();
    match look_up(npm, &args, proxy).await {
        Ok(None) => {}
        Ok(Some(prepared)) => {
            let registry = format!("http://{proxy}{}", prepared.path);
            settings.push(("npm_config_registry", registry.into()));
            eprintln!(
                "SkyMux looked up {} packages in {:.1} s.",
                prepared.packages,
                start.elapsed().as_secs_f64()
            );
        }
        Err(e) => eprintln!("SkyMux can't make this install smaller: {e:#}"),
    }
    settings
}

async fn look_up(npm: &OsStr, args: &[&str], proxy: &str) -> Result<Option<Prepared>> {
    if args.contains(&"ci") {
        return Ok(None);
    }
    let options = read_options(args)?;
    let config = read_config(npm).await?;
    let here = std::env::current_dir()?;
    let project = if options.is_global {
        None
    } else {
        project_folder(&here)
    };
    let request = what_is_needed(&options, project.as_deref(), &config)?;
    if request.wanted.is_empty() {
        return Ok(None);
    }
    let asked = tokio::time::timeout(PREPARE_WITHIN, ask(proxy, &request));
    let prepared = asked.await.map_err(|_| anyhow!("it took too long"))??;
    if let Some(first) = prepared.missing.first() {
        bail!("npm doesn't show {first} to everyone");
    }
    Ok(Some(prepared))
}

struct Options<'a> {
    is_global: bool,
    packages: Vec<&'a str>,
}

fn read_options<'a>(args: &[&'a str]) -> Result<Options<'a>> {
    let mut options = Options {
        is_global: false,
        packages: Vec::new(),
    };
    for arg in args {
        let name = arg.split('=').next().unwrap_or(arg);
        if matches!(name, "-g" | "--global") {
            options.is_global = true;
        } else if name.starts_with('-') {
            // One of these without `=` would take the next word as its value.
            let is_known = HARMLESS.contains(&name) && (name != "--loglevel" || arg.contains('='))
                || arg.starts_with("--omit=")
                || arg.starts_with("--include=");
            ensure!(is_known, "it doesn't know the option {name}");
        } else {
            options.packages.push(arg);
        }
    }
    // The first is `install` itself.
    options.packages.remove(0);
    Ok(options)
}

struct Config {
    node: String,
    /// Scopes such as `@work` that come from another registry. Their names stay on this computer.
    other_scopes: BTreeSet<String>,
}

async fn read_config(npm: &OsStr) -> Result<Config> {
    let mut command = Command::new(npm);
    command.args(["config", "list", "--json"]);
    let output = tokio::task::spawn_blocking(move || command.output()).await??;
    ensure!(output.status.success(), "npm doesn't show its settings");
    let all: Map<String, Value> = serde_json::from_slice(&output.stdout)?;
    let text = |name: &str| all.get(name).and_then(Value::as_str).unwrap_or("");
    let registry = text("registry").trim_end_matches('/');
    ensure!(
        registry == REGISTRY.trim_end_matches('/'),
        "npm uses another registry"
    );
    ensure!(
        matches!(text("tag"), "" | "latest"),
        "npm is set to another tag"
    );
    for name in ["before", "min-release-age"] {
        let is_unset = all.get(name).is_none_or(Value::is_null);
        ensure!(is_unset, "npm is set to leave out new releases");
    }
    // `npm/10.9.9 node/v22.1.0 linux x64`
    let agent = text("user-agent").split_whitespace();
    let node = agent.filter_map(|word| word.strip_prefix("node/")).next();
    let scopes = all.keys().filter_map(|key| key.strip_suffix(":registry"));
    Ok(Config {
        node: node
            .context("npm doesn't say which Node.js it runs on")?
            .to_string(),
        other_scopes: scopes.map(str::to_string).collect(),
    })
}

/// Where npm installs to: the nearest folder that looks like a project.
fn project_folder(here: &Path) -> Option<PathBuf> {
    let is_project = |folder: &&Path| {
        folder.join("package.json").exists() || folder.join("node_modules").exists()
    };
    here.ancestors().find(is_project).map(Path::to_path_buf)
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Manifest {
    dependencies: Map<String, Value>,
    dev_dependencies: Map<String, Value>,
    optional_dependencies: Map<String, Value>,
    peer_dependencies: Map<String, Value>,
    workspaces: Value,
    overrides: Value,
}

impl Manifest {
    fn needs(&self) -> impl Iterator<Item = Need> + '_ {
        let all = [
            &self.dependencies,
            &self.dev_dependencies,
            &self.optional_dependencies,
            &self.peer_dependencies,
        ];
        all.into_iter().flatten().filter_map(|(name, range)| {
            Some(Need {
                name: name.clone(),
                range: range.as_str()?.to_string(),
            })
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Lock {
    /// By folder. The project itself is `""`.
    packages: std::collections::BTreeMap<String, Manifest>,
}

fn read_json<T: Default + for<'de> Deserialize<'de>>(file: &Path) -> Result<Option<T>> {
    match std::fs::read(file) {
        Ok(json) => serde_json::from_slice(&json)
            .map(Some)
            .with_context(|| format!("can't read {}", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("can't read {}", file.display())),
    }
}

/// Splits `name@range`. `None` for a folder, a file or an address.
fn read_package(typed: &str) -> Option<Need> {
    let at = typed.get(1..)?.find('@').map(|at| at + 1);
    let (name, range) = at.map_or((typed, ""), |at| (&typed[..at], &typed[at + 1..]));
    let slashes = name.matches('/').count();
    let is_name = slashes == usize::from(name.starts_with('@'))
        && !name.starts_with('.')
        && !name.contains([':', '\\'])
        && (range.starts_with("npm:") || !range.contains(['/', ':']))
        && ![".tgz", ".tar", ".tar.gz"]
            .iter()
            .any(|end| name.ends_with(end));
    is_name.then(|| Need {
        name: name.to_string(),
        range: range.to_string(),
    })
}

fn what_is_needed(
    options: &Options<'_>,
    project: Option<&Path>,
    config: &Config,
) -> Result<PackagesRequest> {
    let mut wanted: BTreeSet<Need> = options
        .packages
        .iter()
        .copied()
        .filter_map(read_package)
        .collect();
    let mut if_needed = BTreeSet::new();
    if let Some(project) = project {
        let manifest = read_json::<Manifest>(&project.join("package.json"))?.unwrap_or_default();
        ensure!(
            manifest.workspaces.is_null(),
            "it can't read workspaces yet"
        );
        ensure!(manifest.overrides.is_null(), "it can't read overrides yet");
        let locks = [
            "npm-shrinkwrap.json",
            "package-lock.json",
            "node_modules/.package-lock.json",
        ];
        let mut lock = None;
        for file in locks {
            if lock.is_none() {
                lock = read_json::<Lock>(&project.join(file))?;
            }
        }
        let mut lock = lock.unwrap_or_default();
        let known = lock.packages.remove("").unwrap_or_default();
        let known: BTreeSet<Need> = known.needs().collect();
        wanted.extend(manifest.needs().filter(|need| !known.contains(need)));
        if_needed.extend(lock.packages.values().flat_map(Manifest::needs));
        if_needed.extend(known);
    }
    let is_public = |need: &Need| {
        let scope = need.name.split('/').next().unwrap_or("");
        !config.other_scopes.contains(scope)
    };
    wanted.retain(is_public);
    if_needed.retain(is_public);
    Ok(PackagesRequest {
        wanted: wanted.into_iter().collect(),
        if_needed: if_needed.into_iter().collect(),
        node: config.node.clone(),
    })
}

async fn ask(proxy: &str, request: &PackagesRequest) -> Result<Prepared> {
    let body = serde_json::to_vec(request)?;
    let head = format!(
        "POST /npm/prepare HTTP/1.1\r\nHost: {proxy}\r\n{RUN_HEADER}: 1\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    let mut stream = TcpStream::connect(proxy).await?;
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    let mut answer = Vec::new();
    stream
        .take(MAX_ANSWER_BYTES)
        .read_to_end(&mut answer)
        .await?;
    let head = Head::parse(&answer).context("SkyMux didn't answer")?;
    let body = &answer[head.body_start()..];
    match head.status() {
        Some(200) => Ok(serde_json::from_slice(body)?),
        Some(502) => bail!("{}", String::from_utf8_lossy(body)),
        Some(403 | 400) => bail!("SkyMux has no server now, and this needs one"),
        Some(407) => bail!("it shares SkyMux with other devices, which needs a login"),
        _ => bail!("another program answers at {proxy}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn need(name: &str, range: &str) -> Need {
        Need {
            name: name.to_string(),
            range: range.to_string(),
        }
    }

    #[test]
    fn packages_are_told_from_folders_and_addresses() {
        for (typed, name, range) in [
            ("vite", "vite", ""),
            ("vite@^7", "vite", "^7"),
            ("@types/node", "@types/node", ""),
            ("@types/node@22", "@types/node", "22"),
            ("old@npm:@x/new@1", "old", "npm:@x/new@1"),
        ] {
            assert_eq!(read_package(typed), Some(need(name, range)), "{typed}");
        }
        for typed in [
            ".",
            "",
            "./a",
            "/a",
            "a/b",
            "@a",
            "a.tgz",
            "https://a.example/b",
            "git@a.example:b/c",
            "a@https://b.example/c",
            "a@file:../a",
            "github:a/b",
        ] {
            assert_eq!(read_package(typed), None, "{typed}");
        }
    }

    #[test]
    fn an_option_that_could_change_the_choice_is_refused() {
        let options = read_options(&["-D", "i", "a", "--loglevel=silent", "b@1", "-g"]).unwrap();
        assert_eq!(
            (options.is_global, options.packages),
            (true, vec!["a", "b@1"])
        );
        for args in [
            &["i", "--before=2024-01-01"][..],
            &["i", "--loglevel", "error"],
            &["i", "-w", "a"],
        ] {
            assert!(read_options(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn only_what_is_new_is_looked_up() {
        let folder = std::env::temp_dir().join(format!("skymux-npm-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let write = |name: &str, json: &str| std::fs::write(folder.join(name), json).unwrap();
        let config = Config {
            node: "v22.1.0".to_string(),
            other_scopes: BTreeSet::from(["@work".to_string()]),
        };
        let options = read_options(&["install", "@work/tool", "new@2"]).unwrap();
        let read = || what_is_needed(&options, Some(&folder), &config);

        write(
            "package.json",
            r#"{"dependencies": {"a": "^1", "@work/b": "1"}, "devDependencies": {"c": "~2"}}"#,
        );
        let request = read().unwrap();
        assert_eq!(
            request.wanted,
            [need("a", "^1"), need("c", "~2"), need("new", "2")]
        );
        assert_eq!(request.if_needed, []);

        write(
            "package-lock.json",
            r#"{"packages": {
            "": {"dependencies": {"a": "^1", "@work/b": "1"}},
            "node_modules/a": {"dependencies": {"d": "3"}, "peerDependencies": {"@work/e": "1"}}}}"#,
        );
        let request = read().unwrap();
        assert_eq!(request.wanted, [need("c", "~2"), need("new", "2")]);
        assert_eq!(request.if_needed, [need("a", "^1"), need("d", "3")]);

        write("package.json", r#"{"workspaces": ["packages/*"]}"#);
        assert!(read().is_err());
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
