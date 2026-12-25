//! The relay this computer remembers, so that `skymux connect` needs no arguments.

use crate::private_file::write_private_file;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use skymux_client::{forget_checkups, LearningConfig, SavedPages};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SavedRelay {
    pub(crate) relay: String,
    pub(crate) auth_token: String,
}

/// Where SkyMux keeps this user's files.
pub(crate) fn folder() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .context("can't find your home folder. Set HOME")?;
    Ok(PathBuf::from(home).join(".config/skymux"))
}

fn saved_path() -> Result<PathBuf> {
    let folder = folder().context("nowhere to keep the relay. Pass --relay and a token")?;
    Ok(folder.join("relay.json"))
}

/// Where pages saved for the flight are kept, if there is a home folder.
pub(crate) fn pages() -> Option<SavedPages> {
    Some(SavedPages::new(folder().ok()?.join("pages")))
}

/// The file exists only while its owner agrees to share.
fn sharing_path() -> Result<PathBuf> {
    Ok(folder()?.join("share"))
}

/// Whether this person agreed to try settings and share how they did.
pub(crate) fn shares() -> bool {
    sharing_path().is_ok_and(|path| path.exists())
}

pub(crate) fn set_sharing(share: bool) -> Result<()> {
    let path = sharing_path()?;
    if share {
        return write_private_file(&path, b"")
            .with_context(|| format!("can't write {}", path.display()));
    }
    forget_checkups(&lesson_path()?);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("can't remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// What the relay has learned is kept here.
pub(crate) fn lesson_path() -> Result<PathBuf> {
    Ok(folder()?.join("lesson"))
}

/// What the relay has learned, and whether to help it learn more.
pub(crate) fn learning() -> LearningConfig {
    LearningConfig {
        file: lesson_path().ok(),
        share: shares(),
        ..LearningConfig::default()
    }
}

/// Where the engine keeps the address it last reached the relay at.
pub(crate) fn relay_addr_file() -> Option<PathBuf> {
    Some(folder().ok()?.join("relay-address"))
}

pub(crate) fn load() -> Result<Option<SavedRelay>> {
    // Without a home folder there is simply nothing saved.
    saved_path().map_or(Ok(None), |path| load_from(&path))
}

fn load_from(path: &Path) -> Result<Option<SavedRelay>> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("can't read {}", path.display())),
    };
    serde_json::from_slice(&raw).map(Some).with_context(|| {
        format!(
            "the saved relay in {} is damaged. Run `skymux forget`, then connect it again",
            path.display()
        )
    })
}

/// Writes the relay and its token to a file only this user can read.
pub(crate) fn save(relay: &SavedRelay) -> Result<()> {
    let path = saved_path()?;
    write_private_file(&path, &serde_json::to_vec_pretty(relay)?)
        .with_context(|| format!("can't save the relay to {}", path.display()))
}

/// Removes the saved relay. Returns whether there was one.
pub(crate) fn forget() -> Result<bool> {
    let path = saved_path()?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("can't remove {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_is_none_and_damaged_says_how_to_recover() {
        let dir = std::env::temp_dir().join(format!("skymux-cli-saved-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("relay.json");
        assert!(load_from(&path).unwrap().is_none());
        std::fs::write(&path, "{").unwrap();
        let err = load_from(&path).err().unwrap();
        assert!(err.to_string().contains("skymux forget"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
