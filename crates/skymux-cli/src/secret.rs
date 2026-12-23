//! Reads a secret given directly or in a file.

use anyhow::{anyhow, Result};
use std::fs;
use std::path::PathBuf;

pub(crate) fn resolve_secret_value(
    inline: Option<String>,
    file: Option<PathBuf>,
    flag_name: &str,
) -> Result<Option<String>> {
    if inline.is_some() && file.is_some() {
        return Err(anyhow!(
            "cannot specify both --{flag_name} and --{flag_name}-file; choose one"
        ));
    }
    if let Some(path) = file {
        let raw = fs::read_to_string(&path)
            .map_err(|e| anyhow!("failed to read --{flag_name}-file {}: {e}", path.display()))?;
        let trimmed = raw.trim_end_matches(['\r', '\n']).to_string();
        if trimmed.trim().is_empty() {
            return Err(anyhow!("--{flag_name}-file {} is empty", path.display()));
        }
        return Ok(Some(trimmed));
    }
    if let Some(val) = inline {
        let trimmed = val.trim().to_string();
        if trimmed.is_empty() {
            return Err(anyhow!("--{flag_name} must not be empty"));
        }
        return Ok(Some(trimmed));
    }
    Ok(None)
}
