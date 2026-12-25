//! What `skymux run pip install` does before pip starts: it points pip to the package index of the
//! running SkyMux, and starts a helper that asks there for what pip will want next.

use super::settings::Settings;
use anyhow::{anyhow, bail, ensure, Context, Result};
use ring::rand::{SecureRandom, SystemRandom};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const HELPER: &str = include_str!("pip_ahead.py");
const INSTALL: [&str; 3] = ["install", "download", "wheel"];
/// Python starts slowly on a busy computer.
const START_WITHIN: Duration = Duration::from_secs(10);
/// pip gives up after 15 silent seconds, which are normal on a plane.
const PATIENCE_SECONDS: &str = "180";

fn is_python(program: &Path) -> bool {
    let name = program.file_name().and_then(OsStr::to_str).unwrap_or("");
    let version = name
        .strip_prefix("python")
        .or_else(|| name.strip_prefix("pypy"));
    version.is_some_and(|version| version.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
}

/// The Python that pip runs in, and what pip was asked. `None` if this isn't pip.
pub(super) fn python_of<'a>(
    program: &Path,
    rest: &'a [OsString],
) -> Option<(PathBuf, &'a [OsString])> {
    if is_python(program) {
        let is_pip = rest.len() > 2 && rest[0] == "-m" && rest[1] == "pip";
        return is_pip.then(|| (program.to_path_buf(), &rest[2..]));
    }
    let name = program.file_name()?.to_str()?;
    let version = name.strip_prefix("pip")?;
    if !version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let script = std::fs::read(program).ok()?;
    let start = String::from_utf8_lossy(&script[..script.len().min(1024)]).into_owned();
    let python = read_python(&start).or_else(|| {
        // Tools that switch between Pythons put their own `pip` next to their own `python3`.
        let next = program.with_file_name("python3");
        next.is_file().then_some(next)
    })?;
    Some((python, rest))
}

/// Finds the Python in the first lines of pip's script.
fn read_python(script: &str) -> Option<PathBuf> {
    let mut lines = script.lines();
    let program = lines.next()?.strip_prefix("#!")?.trim();
    if program == "/bin/sh" {
        // `'''exec' "/a long path/python" "$0" "$@"`, for a path that is too long or has spaces.
        let line = lines.next()?.strip_prefix("'''exec' ")?;
        let path = line.strip_suffix(" \"$0\" \"$@\"")?.trim_matches('"');
        return Some(path.into()).filter(|path: &PathBuf| is_python(path));
    }
    let path = Path::new(program.split(" -").next()?);
    (path.is_absolute() && is_python(path)).then(|| path.to_path_buf())
}

/// Settings for pip. Empty if there is nothing to gain.
pub(super) async fn prepare(python: &Path, args: &[OsString], proxy: &str) -> Settings {
    let word = args
        .iter()
        .find(|arg| INSTALL.iter().any(|word| arg == word));
    if word.is_none() {
        return Settings::new();
    }
    let mut settings = Settings::new();
    let names = ["PIP_TIMEOUT", "PIP_DEFAULT_TIMEOUT"];
    if names.iter().all(|name| std::env::var_os(name).is_none()) {
        settings.push((names[0], PATIENCE_SECONDS.into()));
    }
    match start_helper(python, args, proxy).await {
        Ok(index) => settings.push(("PIP_INDEX_URL", index.into())),
        Err(e) => eprintln!("SkyMux can't look ahead for pip: {e:#}"),
    }
    settings
}

async fn start_helper(python: &Path, args: &[OsString], proxy: &str) -> Result<String> {
    let mut install = [0; 8];
    SystemRandom::new()
        .fill(&mut install)
        .map_err(|_| anyhow!("no random numbers"))?;
    let install = install.map(|b| format!("{b:02x}")).concat();
    let mut helper = Command::new(python)
        .args(["-c", HELPER, proxy, &install])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("can't start Python")?;
    let output = helper.stdout.take().context("no output")?;
    let reading = tokio::task::spawn_blocking(move || {
        let mut said = String::new();
        BufReader::new(output).read_line(&mut said).map(|_| said)
    });
    let Ok(said) = tokio::time::timeout(START_WITHIN, reading).await else {
        helper.kill()?;
        bail!("Python takes too long to start");
    };
    let said = said??;
    ensure!(!said.is_empty(), "this Python has no pip that it knows");
    ensure!(said.trim() == "ok", "{}", said.trim());
    Ok(format!("http://{proxy}/pypi/{install}/simple"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_python_of_pip() {
        for (script, python) in [
            ("#!/usr/bin/python3\n# -*- coding", Some("/usr/bin/python3")),
            (
                "#!/a/.venv/bin/python3.13 -s\nimport",
                Some("/a/.venv/bin/python3.13"),
            ),
            (
                "#!/bin/sh\n'''exec' \"/a b/bin/python\" \"$0\" \"$@\"\n' '''",
                Some("/a b/bin/python"),
            ),
            (
                "#!/bin/sh\n'''exec' /a/bin/python \"$0\" \"$@\"\n' '''",
                Some("/a/bin/python"),
            ),
            ("#!/usr/bin/env python3\n", None),
            ("#!/usr/bin/env bash\nset -e", None),
            ("#!/bin/sh\nexec pip", None),
            ("", None),
        ] {
            assert_eq!(read_python(script), python.map(PathBuf::from), "{script}");
        }
    }

    #[test]
    fn python_runs_pip_only_when_told_so() {
        let args = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
        let python = Path::new("/usr/bin/python3");
        let install = args(&["-m", "pip", "install", "a"]);
        assert_eq!(
            python_of(python, &install),
            Some((python.into(), &install[2..]))
        );
        assert_eq!(python_of(python, &args(&["-m", "venv", "a"])), None);
        assert_eq!(
            python_of(Path::new("/usr/bin/pipx"), &args(&["install", "a"])),
            None
        );
        assert_eq!(
            python_of(Path::new("/usr/bin/python3-config"), &install),
            None
        );
    }
}
