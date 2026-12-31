//! Keeps recordings in a folder on this device, one readable JSON file each.

use super::result::WifiRecord;
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Save `record` in `dir`, creating the folder if needed.
pub fn save(dir: &Path, record: &WifiRecord) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec(record)?;
    // Two recordings can start in one second. Only the same recording may replace itself.
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let path = dir.join(format!("wifi-{}-{digest}.json", record.recorded_at));
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let (unfinished, mut file) = loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = dir.join(format!("wifi-{}-{id}.part", std::process::id()));
        match options.open(&temp) {
            Ok(file) => break (temp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let written = file.write_all(&bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written.and_then(|()| fs::rename(&unfinished, &path)) {
        let _ = fs::remove_file(unfinished);
        return Err(error);
    }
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
