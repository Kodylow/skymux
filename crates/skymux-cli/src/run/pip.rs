//! What `skymux run pip install` does before pip starts: it reads what pip was asked, and has the
//! running SkyMux load what pip will want next. If anything is unusual, pip runs as it always does.

use super::ask;
use super::settings::Settings;
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use skymux_client::{Installed, PipRequest};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

const INSTALL: [&str; 3] = ["install", "download", "wheel"];
const PUBLIC: &str = "https://pypi.org/simple";
/// Options that leave alone which files pip picks. With any other, pip runs as always.
const HARMLESS: [&str; 26] = [
    "-q",
    "-qq",
    "-v",
    "-vv",
    "--break-system-packages",
    "--compile",
    "--debug",
    "--disable-pip-version-check",
    "--dry-run",
    "--no-build-isolation",
    "--no-cache-dir",
    "--no-clean",
    "--no-color",
    "--no-compile",
    "--no-input",
    "--no-python-version-warning",
    "--no-warn-conflicts",
    "--no-warn-script-location",
    "--prefer-binary",
    "--quiet",
    "--require-hashes",
    "--require-virtualenv",
    "--use-pep517",
    "--user",
    "--verbose",
    "--check-build-dependencies",
];
/// The same, followed by a value.
const HARMLESS_WITH_VALUE: [&str; 16] = [
    "--cache-dir",
    "--cert",
    "--client-cert",
    "--dest",
    "-d",
    "--exists-action",
    "--log",
    "--retries",
    "--root-user-action",
    "--src",
    "--timeout",
    "--trusted-host",
    "-w",
    "--wheel-dir",
    "--progress-bar",
    "--upgrade-strategy",
];
/// Settings that change which files pip picks, or where it gets them.
const DECISIVE: [&str; 15] = [
    "index-url",
    "extra-index-url",
    "find-links",
    "no-index",
    "no-binary",
    "only-binary",
    "platform",
    "python-version",
    "implementation",
    "abi",
    "report",
    "proxy",
    "python",
    "requirement",
    "constraint",
];
/// pip gives up after 15 silent seconds, which are normal on a plane.
const PATIENCE_SECONDS: &str = "180";
const LONGEST_LIST: u64 = 4 * 1024 * 1024;

/// How to call pip, and what it was asked. `None` if this isn't pip.
pub(super) fn read_command<'a>(
    program: &'a OsStr,
    rest: &'a [OsString],
) -> Option<(Vec<&'a OsStr>, &'a [OsString])> {
    let name = Path::new(program).file_name()?.to_str()?;
    let is_version = |text: &str| text.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if name.strip_prefix("pip").is_some_and(is_version) {
        return Some((vec![program], rest));
    }
    let is_python = name.strip_prefix("python").is_some_and(is_version);
    let is_pip = rest.len() > 2 && rest[0] == "-m" && rest[1] == "pip";
    (is_python && is_pip).then(|| (vec![program, &rest[0], &rest[1]], &rest[2..]))
}

/// Settings for pip. Empty if there is nothing to gain.
pub(super) async fn prepare(pip: &[&OsStr], args: &[OsString], proxy: &str) -> Settings {
    let args: Option<Vec<&str>> = args.iter().map(|arg| arg.to_str()).collect();
    let Some(args) = args.filter(|args| {
        let word = args.iter().find(|arg| !arg.starts_with('-'));
        word.is_some_and(|word| INSTALL.contains(word))
    }) else {
        return Settings::new();
    };
    let mut settings = Settings::new();
    let names = ["PIP_TIMEOUT", "PIP_DEFAULT_TIMEOUT"];
    if names.iter().all(|name| std::env::var_os(name).is_none()) {
        settings.push((names[0], PATIENCE_SECONDS.into()));
    }
    match look_ahead(pip, &args, proxy).await {
        Ok(install) => {
            let index = format!("http://{proxy}/pypi/{install}/simple");
            settings.push(("PIP_INDEX_URL", index.into()));
        }
        Err(e) => eprintln!("SkyMux can't look ahead for pip: {e:#}"),
    }
    settings
}

/// Runs pip and returns what it prints.
fn run(pip: &[&OsStr], args: &'static [&str]) -> tokio::task::JoinHandle<Result<String>> {
    let mut command = Command::new(pip[0]);
    command
        .args(&pip[1..])
        .args(args)
        .stdin(std::process::Stdio::null());
    tokio::task::spawn_blocking(move || {
        let output = command.output()?;
        ensure!(output.status.success(), "it needs pip 22.3 or newer");
        Ok(String::from_utf8(output.stdout)?)
    })
}

#[derive(Deserialize)]
struct Inspected {
    pip_version: String,
    installed: Vec<Found>,
    environment: HashMap<String, String>,
}

#[derive(Deserialize)]
struct Found {
    metadata: Installed,
}

async fn look_ahead(pip: &[&OsStr], args: &[&str], proxy: &str) -> Result<String> {
    let mut asked = read_options(args)?;
    ensure!(
        !asked.request.needs.is_empty(),
        "there is nothing to look up"
    );
    let config = run(pip, &["config", "list"]);
    let inspected = run(pip, &["inspect"]);
    let tags = run(pip, &["debug", "--verbose"]);
    let config = read_config(&config.await??)?;
    let inspected: Inspected = serde_json::from_str(&inspected.await??)?;
    let mut version = inspected
        .pip_version
        .split('.')
        .map(|part| part.parse().unwrap_or(0));
    let version = (version.next().unwrap_or(0), version.next().unwrap_or(0));
    ensure!(version >= (22, 3), "it needs pip 22.3 or newer");
    let request = &mut asked.request;
    request.environment = inspected.environment;
    if !asked.ignores_installed && !config.ignores_installed {
        request.installed = inspected
            .installed
            .into_iter()
            .map(|found| found.metadata)
            .collect();
    }
    request.is_upgrade |= config.request.is_upgrade;
    request.allows_pre_releases |= config.request.allows_pre_releases;
    request.without_dependencies |= config.request.without_dependencies;
    request.cache = asked.cache.or(config.cache).or_else(usual_cache);
    let tags = tags.await??;
    let tags = tags
        .lines()
        .skip_while(|line| !line.starts_with("Compatible tags"));
    request.tags = tags.skip(1).map(|line| line.trim().to_string()).collect();
    ensure!(
        !request.tags.is_empty(),
        "pip doesn't say which files work here"
    );
    let install = ask::ask(proxy, "/pypi/prepare", &serde_json::to_vec(&asked.request)?).await?;
    Ok(String::from_utf8(install)?)
}

fn usual_cache() -> Option<String> {
    let folder = std::env::var("XDG_CACHE_HOME")
        .ok()
        .filter(|_| !cfg!(target_os = "macos"));
    let folder = folder.map(PathBuf::from).or_else(|| {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let is_mac = cfg!(target_os = "macos");
        Some(home.join(if is_mac { "Library/Caches" } else { ".cache" }))
    })?;
    Some(folder.join("pip").to_str()?.to_string())
}

#[derive(Default)]
struct Asked {
    request: PipRequest,
    ignores_installed: bool,
    cache: Option<String>,
}

/// Reads the lines of `pip config list`, such as `global.timeout='60'` or `:env:.pre='1'`.
fn read_config(list: &str) -> Result<Asked> {
    let mut config = Asked::default();
    for line in list.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let name = key.rsplit('.').next().unwrap_or(key).replace('_', "-");
        let value = value.trim_matches(['\'', '"']);
        let is_on = !matches!(value, "" | "0" | "false" | "False" | "no" | "off");
        let is_public = name == "index-url" && value.trim_end_matches('/') == PUBLIC;
        ensure!(
            is_public || !DECISIVE.contains(&&*name),
            "pip has a setting for {name}"
        );
        match &*name {
            "upgrade" => config.request.is_upgrade = is_on,
            "pre" => config.request.allows_pre_releases = is_on,
            "no-deps" | "no-dependencies" => config.request.without_dependencies = is_on,
            "ignore-installed" | "force-reinstall" | "target" | "root" | "prefix" => {
                config.ignores_installed |= is_on;
            }
            "cache-dir" => config.cache = Some(value.to_string()),
            _ => {}
        }
    }
    Ok(config)
}

fn read_options(args: &[&str]) -> Result<Asked> {
    let mut asked = Asked::default();
    let mut seen = HashSet::new();
    let mut args = args.iter().copied();
    let mut word = None;
    while let Some(arg) = args.next() {
        let (name, given) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value)),
            _ => (arg, None),
        };
        let mut value = || {
            let value = given.or_else(|| args.next());
            value.with_context(|| format!("{name} has no value"))
        };
        let request = &mut asked.request;
        match name {
            "-r" | "--requirement" => {
                read_list(Path::new(value()?), false, request, &mut seen)?;
            }
            "-c" | "--constraint" => read_list(Path::new(value()?), true, request, &mut seen)?,
            "-e" | "--editable" => read_need(value()?, request),
            "-U" | "--upgrade" => request.is_upgrade = true,
            "--pre" => request.allows_pre_releases = true,
            "--no-deps" => request.without_dependencies = true,
            "-I" | "--ignore-installed" | "--force-reinstall" => asked.ignores_installed = true,
            "-t" | "--target" | "--root" | "--prefix" => {
                value()?;
                asked.ignores_installed = true;
            }
            "--cache-dir" => asked.cache = Some(value()?.to_string()),
            _ if HARMLESS_WITH_VALUE.contains(&name) => {
                value()?;
            }
            _ if HARMLESS.contains(&name) => {}
            _ if name.starts_with('-') => bail!("it doesn't know the option {name}"),
            // The first is `install` itself.
            _ if word.is_none() => word = Some(name),
            _ => read_need(arg, request),
        }
    }
    asked.ignores_installed |= word != Some("install");
    Ok(asked)
}

/// Reads `name>=1`, or a folder with a project.
fn read_need(text: &str, request: &mut PipRequest) {
    let (folder, extras) = text.split_once('[').unwrap_or((text, ""));
    let is_folder = (folder.contains('/') || folder.starts_with('.')) && Path::new(folder).is_dir();
    if !is_folder {
        request.needs.push(text.to_string());
        return;
    }
    let file = Path::new(folder).join("pyproject.toml");
    let Ok(project) = std::fs::read_to_string(file) else {
        return;
    };
    let mut build = read_texts(&project, "build-system", "requires");
    if build.is_empty() {
        build.push("setuptools".to_string());
    }
    request.needs.extend(build);
    request
        .needs
        .extend(read_texts(&project, "project", "dependencies"));
    for extra in extras
        .trim_end_matches(']')
        .split(',')
        .filter(|extra| !extra.is_empty())
    {
        let table = "project.optional-dependencies";
        request
            .needs
            .extend(read_texts(&project, table, extra.trim()));
    }
}

/// Reads one list of texts from a TOML file. An unusual way to write it reads as empty.
fn read_texts(toml: &str, table: &str, key: &str) -> Vec<String> {
    let mut is_in_table = false;
    let mut start = 0;
    let mut at = None;
    for line in toml.split_inclusive('\n') {
        let words = line.trim();
        if let Some(name) = words.strip_prefix('[').filter(|_| !words.starts_with("[[")) {
            is_in_table = name
                .split(']')
                .next()
                .is_some_and(|name| name.trim() == table);
        } else if let Some((name, _)) = words.split_once('=').filter(|_| is_in_table) {
            if name.trim().trim_matches('"') == key {
                at = line.find('=').map(|equals| start + equals + 1);
                break;
            }
        }
        start += line.len();
    }
    let Some(list) = at.and_then(|at| toml[at..].trim_start().strip_prefix('[')) else {
        return Vec::new();
    };
    let mut texts = Vec::new();
    let mut rest = list;
    while let Some(first) = rest.find(['"', '\'', '#', ']']) {
        let mark = &rest[first..=first];
        rest = &rest[first + 1..];
        match mark {
            "]" => return texts,
            "#" => rest = rest.split_once('\n').map_or("", |(_, next)| next),
            _ => {
                let Some((text, after)) = rest.split_once(mark) else {
                    break;
                };
                texts.push(text.to_string());
                rest = after;
            }
        }
    }
    Vec::new()
}

/// Reads a file with requirements, and the ones it names.
fn read_list(
    file: &Path,
    is_limits: bool,
    request: &mut PipRequest,
    seen: &mut HashSet<(PathBuf, bool)>,
) -> Result<()> {
    ensure!(
        !file.to_string_lossy().contains("://"),
        "a list of requirements comes from an address"
    );
    let failed = || format!("can't read {}", file.display());
    let path = file.canonicalize().with_context(failed)?;
    if !seen.insert((path.clone(), is_limits)) {
        return Ok(());
    }
    ensure!(
        std::fs::metadata(&path)?.len() <= LONGEST_LIST,
        "a list of requirements is too long"
    );
    let text = std::fs::read_to_string(&path).with_context(failed)?;
    let text = text
        .trim_start_matches('\u{feff}')
        .replace("\\\r\n", "")
        .replace("\\\n", "");
    for line in text.lines() {
        let line = line.split_once(" #").map_or(line, |(line, _)| line).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !line.starts_with('-') {
            let need = line.split_once(" --").map_or(line, |(need, _)| need).trim();
            if is_limits {
                request.limits.push(need.to_string());
            } else {
                read_need(need, request);
            }
            continue;
        }
        let end = line.find([' ', '=']).unwrap_or(line.len());
        let (name, value) = line.split_at(end);
        let value = value.trim_matches([' ', '=', '"', '\'']);
        match name {
            "-r" | "--requirement" | "-c" | "--constraint" => {
                let is_limits = is_limits || name.ends_with('c') || name == "--constraint";
                read_list(&file.with_file_name(value), is_limits, request, seen)?;
            }
            "-e" | "--editable" => read_need(value, request),
            "--require-hashes" | "--prefer-binary" => {}
            _ => bail!("a list of requirements has the option {name}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_runs_pip_only_when_told_so() {
        let args = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
        let python = OsStr::new("/usr/bin/python3.13");
        let install = args(&["-m", "pip", "install", "a"]);
        let (pip, rest) = read_command(python, &install).unwrap();
        assert_eq!((pip.len(), rest), (3, &install[2..]));
        assert!(read_command(OsStr::new("pip3.13"), &install[2..]).is_some());
        assert!(read_command(python, &args(&["-m", "venv", "a"])).is_none());
        assert!(read_command(OsStr::new("pipx"), &args(&["install", "a"])).is_none());
        assert!(read_command(OsStr::new("python3-config"), &install).is_none());
    }

    #[test]
    fn an_option_that_could_change_the_choice_is_refused() {
        let args = [
            "-q",
            "install",
            "a>1",
            "--timeout",
            "5",
            "-U",
            "--target=o",
            "b",
        ];
        let asked = read_options(&args).unwrap();
        assert_eq!(asked.request.needs, ["a>1", "b"]);
        assert!(asked.request.is_upgrade && asked.ignores_installed);
        assert!(!read_options(&["install", "a"]).unwrap().ignores_installed);
        assert!(read_options(&["download", "a"]).unwrap().ignores_installed);
        for option in [
            "-i",
            "--index-url=https://a.example",
            "--platform",
            "--no-binary",
            "--python",
        ] {
            assert!(read_options(&["install", option, "a"]).is_err(), "{option}");
        }
    }

    #[test]
    fn settings_that_change_the_choice_are_refused() {
        let list = ":env:.cert='/a.crt'\nglobal.index-url='https://pypi.org/simple/'\ninstall.pre='true'\n";
        assert!(read_config(list).unwrap().request.allows_pre_releases);
        for line in [
            "global.index-url='https://a.example/simple'",
            ":env:.extra-index-url='x'",
            "install.no_binary=':all:'",
        ] {
            assert!(read_config(line).is_err(), "{line}");
        }
    }

    #[test]
    fn lists_and_projects_are_read() {
        let folder = std::env::temp_dir().join(format!("skymux-pip-{}", std::process::id()));
        let project = folder.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let write = |name: &str, text: &str| std::fs::write(folder.join(name), text).unwrap();
        write(
            "a.txt",
            "# all\nweb[fast] >= 1 \\\n  --hash=sha256:ab # why\n-r b.txt\n-c limits.txt\n",
        );
        write("b.txt", "tool ; python_version > '3'\n-r a.txt\n");
        write("limits.txt", "web<2\n-r b.txt\n");
        write(
            "other.txt",
            "--extra-index-url https://a.example/simple\na\n",
        );
        let toml = "[tool.x]\ndependencies = ['no']\n[project]\nname = 'p'\ndependencies = [\n  'a[b]>=1', # ]\n  \"c; os_name == 'nt'\",\n]\n[project.optional-dependencies]\ndev = ['d']\n";
        write("project/pyproject.toml", toml);

        let mut asked = PipRequest::default();
        read_list(
            &folder.join("a.txt"),
            false,
            &mut asked,
            &mut HashSet::new(),
        )
        .unwrap();
        assert_eq!(
            asked.needs,
            ["web[fast] >= 1", "tool ; python_version > '3'"]
        );
        assert_eq!(asked.limits[0], "web<2");
        assert!(read_list(
            &folder.join("other.txt"),
            false,
            &mut asked,
            &mut HashSet::new()
        )
        .is_err());

        let mut asked = PipRequest::default();
        read_need(&format!("{}[dev]", project.display()), &mut asked);
        assert_eq!(
            asked.needs,
            ["setuptools", "a[b]>=1", "c; os_name == 'nt'", "d"]
        );
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
