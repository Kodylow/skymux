//! `skymux run`: runs a developer tool so that it, and everything it starts, goes through SkyMux.

mod npm;
mod pip;

use crate::args::RunArgs;
use anyhow::{anyhow, ensure, Context, Result};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tokio::net::TcpStream;

const CONNECT_WITHIN: Duration = Duration::from_secs(2);
/// Addresses on this computer and its network, which a relay can't reach.
const NOT_THROUGH: &str = "localhost,127.0.0.1,::1,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,.local";

/// Tools that this does more for than setting a proxy.
const STAND_INS: [&str; 3] = ["npm", "pip", "pip3"];

/// What the tool gets to know.
type Settings = Vec<(&'static str, OsString)>;

fn proxy_settings(proxy: &str) -> Settings {
    let url = format!("http://{proxy}");
    let mut not_through = NOT_THROUGH.to_string();
    if let Some(own) = ["no_proxy", "NO_PROXY"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
    {
        not_through = format!("{own},{not_through}");
    }
    let mut settings = Settings::new();
    // Tools disagree about the capitals.
    for name in ["https_proxy", "HTTPS_PROXY", "http_proxy", "HTTP_PROXY"] {
        settings.push((name, url.clone().into()));
    }
    for name in ["no_proxy", "NO_PROXY", "npm_config_noproxy"] {
        settings.push((name, not_through.clone().into()));
    }
    settings
}

/// Where the stand-ins for [`STAND_INS`] are. It comes first in the `PATH` of what runs, so an AI
/// coding tool that calls `npm install` gets the same as a person who types `skymux run npm install`.
fn stand_ins_folder() -> Result<PathBuf> {
    Ok(crate::saved::folder()?.join("run"))
}

/// Makes stand-ins for the tools in `path`.
#[cfg(unix)]
fn make_stand_ins(folder: &Path, path: &OsStr, proxy: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(folder)?;
    let this = std::env::current_exe()?;
    let this = this.to_str().context("the path of skymux is not text")?;
    let this = format!("'{}'", this.replace('\'', r"'\''"));
    for name in STAND_INS {
        if find(OsStr::new(name), path, Some(folder)).is_none() {
            continue;
        }
        let script = format!(
            "#!/bin/sh\nSKYMUX_HTTP_PROXY=\"${{SKYMUX_HTTP_PROXY:-{proxy}}}\" \
             exec {this} run -- {name} \"$@\"\n"
        );
        let file = folder.join(name);
        if std::fs::read_to_string(&file).ok().as_deref() != Some(&script) {
            // Another `skymux run` may be reading the old one.
            let new = folder.join(format!("{name}.{}", std::process::id()));
            std::fs::write(&new, script)?;
            std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
            std::fs::rename(&new, &file)?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn make_stand_ins(_folder: &Path, _path: &OsStr, _proxy: &str) -> Result<()> {
    Err(anyhow!("not on this system"))
}

/// The real program called `name`, and not SkyMux's stand-in for it.
fn find(name: &OsStr, path: &OsStr, stand_ins: Option<&Path>) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|folder| Some(folder.as_path()) != stand_ins)
        .map(|folder| folder.join(name))
        .find(|file| is_program(file))
}

#[cfg(unix)]
fn is_program(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(file).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_program(file: &Path) -> bool {
    file.is_file()
}

/// Becomes `command`, so that its signals, terminal and exit code are its own.
#[cfg(unix)]
fn become_program(mut command: Command) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let failed = command.exec();
    Err(anyhow!(
        "can't run {}: {failed}",
        command.get_program().to_string_lossy()
    ))
}

#[cfg(not(unix))]
fn become_program(mut command: Command) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("can't run {}", command.get_program().to_string_lossy()))?;
    std::process::exit(status.code().unwrap_or(1));
}

pub(crate) async fn run_command(args: RunArgs) -> Result<()> {
    let (name, rest) = args.command.split_first().context("nothing to run")?;
    let connecting = TcpStream::connect(&args.http_proxy);
    let is_on = matches!(
        tokio::time::timeout(CONNECT_WITHIN, connecting).await,
        Ok(Ok(_))
    );

    let path = std::env::var_os("PATH").unwrap_or_default();
    let folder = stand_ins_folder().ok();
    let is_name = Path::new(name).components().count() == 1;
    let found = is_name
        .then(|| find(name, &path, folder.as_deref()))
        .flatten();
    let is_ours = STAND_INS.iter().any(|ours| name == ours);
    // Looking for it by name could find the stand-in, which would look for it again.
    ensure!(
        !is_ours || found.is_some(),
        "{} isn't installed",
        name.to_string_lossy()
    );
    let program = found.as_deref().map_or(name.as_os_str(), Path::as_os_str);
    let mut command = Command::new(program);
    command.args(rest);
    if !is_on {
        eprintln!("SkyMux isn't on, so this runs without it. Turn it on with `skymux connect`.");
        return become_program(command);
    }
    command.envs(proxy_settings(&args.http_proxy));
    let ready = |folder: &&PathBuf| make_stand_ins(folder, &path, &args.http_proxy).is_ok();
    if let Some(folder) = folder.as_ref().filter(ready) {
        let others = std::env::split_paths(&path).filter(|other| other != folder);
        let all = std::iter::once(folder.clone()).chain(others);
        command.env("PATH", std::env::join_paths(all)?);
    }
    if Path::new(name).file_name() == Some(OsStr::new("npm")) {
        command.envs(npm::prepare(program, rest, &args.http_proxy).await);
    } else if let Some((python, rest)) = pip::python_of(Path::new(program), rest) {
        command.envs(pip::prepare(&python, rest, &args.http_proxy).await);
    }
    become_program(command)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_stand_in_never_finds_itself() {
        let base = std::env::temp_dir().join(format!("skymux-run-{}", std::process::id()));
        let folder = |name: &str| base.join(name);
        for (name, mode) in [("ours", 0o755), ("text", 0o644), ("real", 0o755)] {
            std::fs::create_dir_all(folder(name)).unwrap();
            let file = folder(name).join("npm");
            std::fs::write(&file, "").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let path = std::env::join_paths(["ours", "text", "real"].map(folder)).unwrap();
        let npm = OsStr::new("npm");
        let found = find(npm, &path, Some(&folder("ours")));
        assert_eq!(found, Some(folder("real").join("npm")));
        assert_eq!(find(OsStr::new("pip"), &path, None), None);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
