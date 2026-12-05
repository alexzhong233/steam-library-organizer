//! Saved reports / backups. Exact port of `history.go`: each record is a
//! directory under `<home>/history/<id>` with a payload file and a
//! `history.json` sidecar whose path is rebased when the folder is moved.

use chrono::{Local, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::shared::write_json_atomic;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryItem {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub created_at: String,
    pub path: String,
}

pub fn history_root(home: &Path) -> PathBuf {
    home.join("history")
}

/// A filename must be a single component (matching `filepath.Base`).
fn valid_filename(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
}

/// A kind is used as part of a directory name and must not contain separators
/// or `..` (matching `strings.ContainsAny(kind, "/\\") || strings.Contains(kind, "..")`).
fn valid_kind(value: &str) -> bool {
    !value.contains('/') && !value.contains('\\') && !value.contains("..")
}

pub fn save_history<T: Serialize>(
    home: &Path,
    title: &str,
    kind: &str,
    filename: &str,
    value: T,
) -> Result<HistoryItem, String> {
    if !valid_filename(filename) {
        return Err("历史文件名无效".to_string());
    }
    if !valid_kind(kind) {
        return Err("历史类型无效".to_string());
    }

    // Go: time.Now().UTC().Format("20060102T150405.000000000Z")
    let id = format!("{}-{kind}", Utc::now().format("%Y%m%dT%H%M%S%.9fZ"));
    let dir = history_root(home).join(&id);
    let path = dir.join(filename);
    write_json_atomic(&path, &value)?;

    let item = HistoryItem {
        id,
        title: title.to_string(),
        kind: kind.to_string(),
        // Go: time.Now().Format(time.RFC3339) - seconds precision, local zone.
        created_at: Local::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        path: path.to_string_lossy().into_owned(),
    };
    let mut stored = item.clone();
    stored.path = filename.to_string();
    write_json_atomic(&dir.join("history.json"), &stored)?;
    Ok(item)
}

pub fn list_history(home: &Path) -> Result<Vec<HistoryItem>, String> {
    let entries = match fs::read_dir(history_root(home)) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };

    let mut items = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let sidecar = history_root(home).join(entry.file_name()).join("history.json");
        let Ok(bytes) = fs::read(sidecar) else {
            continue;
        };
        let Ok(mut item) = serde_json::from_slice::<HistoryItem>(&bytes) else {
            continue;
        };
        if item.id.is_empty() {
            continue;
        }
        // Rebase older records that stored a path relative to the launch folder.
        let base = Path::new(&item.path)
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new(""))
            .to_owned();
        item.path = history_root(home)
            .join(entry.file_name())
            .join(base)
            .to_string_lossy()
            .into_owned();
        items.push(item);
    }
    items.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(items)
}

pub fn delete_history(home: &Path, id: &str) -> Result<(), String> {
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        return Err("历史记录编号无效".to_string());
    }
    let path = history_root(home).join(id);
    if fs::metadata(path.join("history.json")).is_err() {
        return Err("历史记录不存在".to_string());
    }
    fs::remove_dir_all(path).map_err(|e| e.to_string())
}
