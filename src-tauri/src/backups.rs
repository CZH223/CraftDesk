//! Whole-directory server backups.
//!
//! Ported from `src/main/backups.ts`. A backup is a recursive copy of the
//! server directory (excluding the `backups/` directory itself). Restoring
//! first moves the current contents into a `.before-restore-*` rescue folder so
//! a bad restore can still be undone.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::util;

pub const BACKUP_DIR: &str = "backups";

const RESCUE_PREFIX: &str = ".before-restore-";
const DIR_SIZE_BUDGET_MS: u64 = 2000;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupInfo {
    pub name: String,
    /// Relative to the server root, always `backups/<name>`.
    pub path: String,
    pub size: u64,
    pub created_at: u64,
}

/// UTC timestamp in `YYYYMMDD-HHMMSS` form.
///
/// The Electron version used local time; `std` has no local-time API, so this
/// stays on UTC. The value only needs to be unique and sortable.
fn stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

fn dir_size(dir: &Path) -> u64 {
    util::dir_size(dir, DIR_SIZE_BUDGET_MS).bytes
}

fn safe_label(label: &str) -> String {
    label
        .chars()
        .filter(|c| !matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .collect::<String>()
        .trim()
        .to_string()
}

/// Recursively copy `src` into `dst`, skipping paths listed in `skip` (relative
/// to `root`, which stays fixed across recursion). Returns the file count.
fn copy_tree(src: &Path, dst: &Path, skip: &HashSet<String>, root: &Path) -> u64 {
    if fs::create_dir_all(dst).is_err() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(src) else {
        return 0;
    };

    let mut copied = 0;
    for entry in entries.flatten() {
        let from = entry.path();
        let rel = util::to_rel(&root.to_string_lossy(), &from);
        if skip.contains(&rel) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copied += copy_tree(&from, &to, skip, root);
        } else if file_type.is_file() && fs::copy(&from, &to).is_ok() {
            copied += 1;
        }
    }
    copied
}

fn server_dir_str(server_dir: &Path) -> String {
    server_dir.to_string_lossy().to_string()
}

pub fn list_backups(server_dir: &Path) -> Vec<BackupInfo> {
    let root = server_dir.join(BACKUP_DIR);
    let Ok(entries) = fs::read_dir(&root) else {
        return vec![];
    };

    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let path = root.join(&name);
        let created_at = fs::metadata(&path)
            .map(|meta| util::mtime_ms(&meta))
            .unwrap_or(0);
        out.push(BackupInfo {
            path: format!("{BACKUP_DIR}/{name}"),
            name,
            size: dir_size(&path),
            created_at,
        });
    }
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    out
}

/// Create a backup. `on_progress` receives short human-readable status strings.
pub fn create_backup_with_progress(
    server_dir: &Path,
    label: &str,
    on_progress: Option<&dyn Fn(&str)>,
) -> Result<BackupInfo, String> {
    let label = safe_label(label);
    let stamp = stamp();
    let name = if label.is_empty() {
        stamp
    } else {
        format!("{stamp}-{label}")
    };
    let dst = util::safe_join(&server_dir_str(server_dir), &format!("{BACKUP_DIR}/{name}"))
        .ok_or_else(|| "备份路径越界".to_string())?;

    if let Some(report) = on_progress {
        report("正在复制文件…");
    }
    let mut skip = HashSet::new();
    skip.insert(BACKUP_DIR.to_string());
    let copied = copy_tree(server_dir, &dst, &skip, server_dir);
    if let Some(report) = on_progress {
        report(&format!("已复制 {copied} 个文件"));
    }

    let created_at = fs::metadata(&dst)
        .map(|meta| util::mtime_ms(&meta))
        .unwrap_or_else(|_| util::now_ms());
    Ok(BackupInfo {
        path: format!("{BACKUP_DIR}/{name}"),
        name,
        size: dir_size(&dst),
        created_at,
    })
}

pub fn create_backup(server_dir: &Path, label: &str) -> Result<BackupInfo, String> {
    create_backup_with_progress(server_dir, label, None)
}

pub fn delete_backup(server_dir: &Path, rel_path: &str) -> Result<(), String> {
    let full = util::safe_join(&server_dir_str(server_dir), rel_path)
        .ok_or_else(|| "路径越界".to_string())?;
    let rel = util::to_rel(&server_dir_str(server_dir), &full);
    if !rel.starts_with(&format!("{BACKUP_DIR}/")) {
        return Err("只能删除备份目录内的文件".into());
    }
    if full.is_dir() {
        fs::remove_dir_all(&full).map_err(|err| format!("删除备份失败: {err}"))
    } else if full.exists() {
        fs::remove_file(&full).map_err(|err| format!("删除备份失败: {err}"))
    } else {
        Ok(())
    }
}

/// Restore a backup over the current server directory.
///
/// Current contents (except `backups/` and the rescue directory) are moved into
/// `<server>/.before-restore-<stamp>` and the backup is copied back on top. The
/// caller must ensure the server is stopped. Returns the rescue folder name.
pub fn restore_backup(server_dir: &Path, rel_path: &str) -> Result<String, String> {
    let src = util::safe_join(&server_dir_str(server_dir), rel_path)
        .ok_or_else(|| "路径越界".to_string())?;
    let rel = util::to_rel(&server_dir_str(server_dir), &src);
    if !rel.starts_with(&format!("{BACKUP_DIR}/")) {
        return Err("只能还原备份目录内的内容".into());
    }

    let rescue_name = format!("{RESCUE_PREFIX}{}", stamp());
    let rescue = server_dir.join(&rescue_name);
    fs::create_dir_all(&rescue).map_err(|err| format!("创建救援目录失败: {err}"))?;

    if let Ok(entries) = fs::read_dir(server_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == BACKUP_DIR || name.starts_with(RESCUE_PREFIX) {
                continue;
            }
            // If something cannot be moved it is simply overwritten afterwards.
            let _ = fs::rename(entry.path(), rescue.join(&name));
        }
    }

    copy_tree(&src, server_dir, &HashSet::new(), &src);
    Ok(rescue_name)
}

pub fn backup_size_label(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes as f64;
    if value < KB {
        format!("{bytes} B")
    } else if value < MB {
        format!("{:.1} KB", value / KB)
    } else if value < GB {
        format!("{:.1} MB", value / MB)
    } else {
        format!("{:.2} GB", value / GB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "craftdesk-backups-{tag}-{}-{stamp}",
            std::process::id()
        ))
    }

    #[test]
    fn stamp_has_the_expected_shape() {
        let value = stamp();
        assert_eq!(value.len(), 15);
        assert_eq!(value.as_bytes()[8], b'-');
        assert!(value
            .chars()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_digit()));
    }

    #[test]
    fn size_labels_use_binary_units() {
        assert_eq!(backup_size_label(512), "512 B");
        assert_eq!(backup_size_label(1536), "1.5 KB");
        assert_eq!(backup_size_label(3 * 1024 * 1024), "3.0 MB");
        assert_eq!(backup_size_label(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn create_list_and_delete_round_trip() {
        let root = temp_dir("roundtrip");
        fs::create_dir_all(root.join("world")).unwrap();
        fs::write(root.join("world").join("level.dat"), b"world").unwrap();
        fs::write(root.join("server.properties"), b"p=1\n").unwrap();

        let info = create_backup(&root, "manual").unwrap();
        assert!(info.name.ends_with("-manual"));
        assert_eq!(info.path, format!("backups/{}", info.name));
        assert!(root.join(BACKUP_DIR).join(&info.name).is_dir());
        assert!(info.size >= 8);

        let list = list_backups(&root);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, info.name);

        assert!(delete_backup(&root, "../escape").is_err());
        assert!(delete_backup(&root, "world").is_err());
        delete_backup(&root, &info.path).unwrap();
        assert!(list_backups(&root).is_empty());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn backups_directory_is_not_copied_into_itself() {
        let root = temp_dir("nested");
        fs::create_dir_all(&root).unwrap();
        let first = create_backup(&root, "a").unwrap();
        let second = create_backup(&root, "b").unwrap();

        let nested = root.join(BACKUP_DIR).join(&second.name).join(BACKUP_DIR);
        assert!(!nested.exists(), "backups must be excluded from copies");
        assert!(root.join(BACKUP_DIR).join(&first.name).is_dir());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn restore_moves_current_state_aside_then_copies_back() {
        let root = temp_dir("restore");
        fs::create_dir_all(root.join("world")).unwrap();
        fs::write(root.join("world").join("a.txt"), b"original").unwrap();
        fs::write(root.join("server.properties"), b"p=1\n").unwrap();

        let info = create_backup(&root, "snapshot").unwrap();

        // Change the live directory after the backup.
        fs::write(root.join("world").join("a.txt"), b"changed").unwrap();
        fs::write(root.join("added-after.txt"), b"new").unwrap();

        let rescue = restore_backup(&root, &info.path).unwrap();
        assert!(rescue.starts_with(RESCUE_PREFIX));

        assert_eq!(
            fs::read(root.join("world").join("a.txt")).unwrap(),
            b"original".to_vec()
        );
        // The post-backup file was moved into the rescue directory, not lost.
        assert!(!root.join("added-after.txt").exists());
        assert_eq!(
            fs::read(root.join(&rescue).join("added-after.txt")).unwrap(),
            b"new".to_vec()
        );
        // Backups survive the restore.
        assert!(root.join(BACKUP_DIR).join(&info.name).is_dir());

        assert!(restore_backup(&root, "world").is_err());

        let _ = fs::remove_dir_all(root);
    }
}
