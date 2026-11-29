//! Server-directory file operations with path traversal protection.

use std::cmp::Ordering;
use std::fs;
use std::path::Path;

use crate::model::FileEntry;
use crate::util;

fn natural_cmp(a: &str, b: &str) -> Ordering {
    let a = a.to_lowercase();
    let b = b.to_lowercase();
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let mut na = String::new();
                    let mut nb = String::new();
                    while let Some(c) = ai.peek().copied() {
                        if !c.is_ascii_digit() {
                            break;
                        }
                        na.push(c);
                        ai.next();
                    }
                    while let Some(c) = bi.peek().copied() {
                        if !c.is_ascii_digit() {
                            break;
                        }
                        nb.push(c);
                        bi.next();
                    }
                    let va = na.parse::<u128>().unwrap_or(0);
                    let vb = nb.parse::<u128>().unwrap_or(0);
                    if va != vb {
                        return va.cmp(&vb);
                    }
                } else {
                    if ca != cb {
                        return ca.cmp(&cb);
                    }
                    ai.next();
                    bi.next();
                }
            }
        }
    }
}

pub fn list_dir(root: &str, rel: &str) -> Vec<FileEntry> {
    let Some(full) = util::safe_join(root, rel) else {
        return vec![];
    };
    let Ok(entries) = fs::read_dir(&full) else {
        return vec![];
    };

    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = meta.is_dir();
        let ext = if is_dir {
            String::new()
        } else {
            Path::new(&name)
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| format!(".{}", e.to_ascii_lowercase()))
                .unwrap_or_default()
        };
        out.push(FileEntry {
            name: name.clone(),
            path: util::to_rel(root, &path),
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
            mtime: util::mtime_ms(&meta),
            ext,
            hidden: name.starts_with('.'),
        });
    }
    out.sort_by(|a, b| {
        if a.is_dir != b.is_dir {
            return if a.is_dir {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }
        natural_cmp(&a.name, &b.name)
    });
    out
}

pub fn create_dir(root: &str, rel: &str) -> Result<(), String> {
    let full = util::safe_join(root, rel).ok_or_else(|| "路径越界".to_string())?;
    fs::create_dir_all(full).map_err(|err| format!("创建目录失败: {err}"))
}

pub fn rename_path(root: &str, rel: &str, new_name: &str) -> Result<(), String> {
    let full = util::safe_join(root, rel).ok_or_else(|| "路径越界".to_string())?;
    if new_name.trim().is_empty()
        || new_name
            .chars()
            .any(|c| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err("名称包含非法字符".into());
    }
    let target = full
        .parent()
        .ok_or_else(|| "没有父目录".to_string())?
        .join(new_name);
    fs::rename(full, target).map_err(|err| format!("重命名失败: {err}"))
}

pub fn delete_path(root: &str, rel: &str) -> Result<&'static str, String> {
    let full = util::safe_join(root, rel).ok_or_else(|| "路径越界".to_string())?;
    match trash::delete(&full) {
        Ok(()) => Ok("trash"),
        Err(_) => {
            if full.is_dir() {
                fs::remove_dir_all(&full)
            } else {
                fs::remove_file(&full)
            }
            .map_err(|err| format!("删除失败: {err}"))?;
            Ok("permanent")
        }
    }
}

/// Probe whether a file is exclusively locked on Windows.
/// Rename-to-self is the same trick the Electron implementation uses: a shared
/// open still succeeds, but a rename/delete fails while another process holds it.
pub fn file_lock_info(path: &Path) -> Option<(bool, u64)> {
    let size = fs::metadata(path).ok()?.len();
    match fs::rename(path, path) {
        Ok(()) => Some((false, size)),
        Err(err) => match err.raw_os_error() {
            Some(32) | Some(5) | Some(33) => Some((true, size)),
            _ => None,
        },
    }
}

pub fn path_exists(path: &str) -> bool {
    Path::new(path).exists()
}
