//! Finds source files.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Every file under `dir` with the extension `ext`, sorted.
pub(super) fn source_files(dir: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries =
            std::fs::read_dir(&dir).with_context(|| format!("can't read {}", dir.display()));
        for entry in entries? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if !is_test(&path) && path.extension().is_some_and(|found| found == ext) {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// By its name. Tests may use anything.
fn is_test(path: &Path) -> bool {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    stem == "tests" || stem.ends_with("_tests")
}
