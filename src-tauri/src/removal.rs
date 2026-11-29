//! Guard rails for destructive server deletion.

use std::fs;
use std::path::{Path, PathBuf};

use crate::util;

fn norm(path: &Path) -> String {
    util::normalize_path(path)
        .to_string_lossy()
        .to_ascii_lowercase()
}

fn same_path(a: &Path, b: &Path) -> bool {
    norm(a) == norm(b)
}

pub fn is_inside(parent: &Path, child: &Path) -> bool {
    let parent = norm(parent);
    let child = norm(child);
    child != parent && child.starts_with(&(parent + "\\"))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn why_not_deletable(dir: &str, protected_dirs: &[PathBuf]) -> Option<String> {
    if dir.trim().is_empty() {
        return Some("这台服务器没有记录目录".into());
    }
    let full = util::normalize_path(Path::new(dir));
    let depth = full
        .components()
        .filter(|component| matches!(component, std::path::Component::Normal(_)))
        .count();
    // At least two normal components: D:\servers\world is fine,
    // D:\servers is deliberately rejected.
    if depth == 0 {
        return Some(format!("{} 是磁盘根目录，不像是服务器目录", full.display()));
    }
    if depth < 2 {
        return Some(format!(
            "{} 直接挂在磁盘根目录下，删掉它可能牵连别的文件夹。确实要删这个目录的话，请在资源管理器里手动删。",
            full.display()
        ));
    }

    if let Some(home) = home_dir() {
        if same_path(&full, &home) {
            return Some("这是当前用户的主目录".into());
        }
    }
    for protected in protected_dirs {
        if protected.as_os_str().is_empty() {
            continue;
        }
        if same_path(&full, protected) {
            return Some(format!("{} 是 CraftDesk 自己的数据目录", full.display()));
        }
        if is_inside(&full, protected) {
            return Some(format!(
                "CraftDesk 的数据目录（{}）在它里面，删除会连带丢失服务器列表",
                protected.display()
            ));
        }
    }
    None
}

pub fn trash_directory(dir: &str) -> Result<(), String> {
    let full = util::normalize_path(Path::new(dir));
    let meta = fs::metadata(&full).map_err(|_| format!("目录不存在：{}", full.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} 不是目录", full.display()));
    }
    trash::delete(&full).map_err(|err| {
        format!(
            "{} 无法移入回收站（{err}），已取消删除。需要的话请手动删除这个目录。",
            full.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_shallow_and_root_paths() {
        if cfg!(windows) {
            assert!(why_not_deletable(r"D:\", &[]).is_some());
            assert!(why_not_deletable(r"D:\servers", &[]).is_some());
        }
    }

    #[test]
    fn accepts_a_normal_server_path() {
        if cfg!(windows) {
            assert!(why_not_deletable(r"D:\servers\survival", &[]).is_none());
        }
    }
}
