//! Keeps recordings in a folder on this device, one readable JSON file each.

use super::result::WifiRecord;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Save `record` in `dir`, creating the folder if needed.
pub fn save(dir: &Path, record: &WifiRecord) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("wifi-{}.json", record.recorded_at));
    // Written beside it first, so a flat battery never leaves half a record.
    let unfinished = path.with_extension("part");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&unfinished)?;
    file.write_all(&serde_json::to_vec(record)?)?;
    file.sync_all()?;
    fs::rename(&unfinished, &path)?;
    Ok(path)
}

/// Every readable record in `dir`, newest first. A folder that doesn't exist yet has none.
pub fn load_all(dir: &Path) -> io::Result<Vec<WifiRecord>> {
    let files = match fs::read_dir(dir) {
        Ok(files) => files,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut records: Vec<WifiRecord> = files
        .filter_map(|file| {
            let path = file.ok()?.path();
            (path.extension()? == "json").then_some(())?;
            serde_json::from_slice(&fs::read(path).ok()?).ok()
        })
        .collect();
    records.sort_by_key(|r| std::cmp::Reverse(r.recorded_at));
    Ok(records)
}
