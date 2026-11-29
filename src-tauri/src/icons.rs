//! Server icons stored under `<userData>/icons`.
//!
//! Ported from `src/main/icons.ts`. An imported image is *copied* into the
//! icons directory and only the file name is stored in the server config, so
//! moving or deleting the original does not break the icon.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::images::{self, ImageData};
use crate::util;

pub const ICONS_SUBDIR: &str = "icons";
const ICON_NAME_MAX: usize = 120;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedIcon {
    pub name: String,
    pub bytes: u64,
}

/// Whether a file name is safe to join under the icons directory.
pub fn is_safe_icon_name(name: &str) -> bool {
    if name.is_empty() || name == "." || name.chars().count() > ICON_NAME_MAX {
        return false;
    }
    if name.contains("..") {
        return false;
    }
    if name
        .chars()
        .any(|c| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return false;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub fn icons_dir(user_data: &Path) -> PathBuf {
    user_data.join(ICONS_SUBDIR)
}

/// Resolve a config file name to an absolute path, rejecting unsafe names.
pub fn icon_abs_path(user_data: &Path, name: &str) -> Result<PathBuf, String> {
    if !is_safe_icon_name(name) {
        return Err(format!("图标文件名不合法：{name}"));
    }
    Ok(icons_dir(user_data).join(name))
}

pub fn read_icon(user_data: &Path, name: &str) -> Result<ImageData, String> {
    images::read_image_data_url(&icon_abs_path(user_data, name)?)
}

fn sanitized_id(server_id: &str) -> String {
    let safe: String = server_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if safe.is_empty() {
        "server".into()
    } else {
        safe.to_ascii_lowercase()
    }
}

/// File name for a server icon; one per server, so a new image replaces it.
pub fn icon_file_name(server_id: &str, ext: &str) -> String {
    let suffix = if ext.starts_with('.') {
        ext.to_string()
    } else {
        format!(".{ext}")
    };
    format!("{}{}", sanitized_id(server_id), suffix).to_ascii_lowercase()
}

/// Prefix shared by every icon belonging to a server (used for clean-up).
pub fn icon_name_prefix(server_id: &str) -> String {
    format!("{}.", sanitized_id(server_id))
}

/// Delete this server's old icons, keeping `keep`.
pub fn remove_other_icons(user_data: &Path, server_id: &str, keep: &str) -> Vec<String> {
    let dir = icons_dir(user_data);
    let prefix = icon_name_prefix(server_id);
    let Ok(entries) = fs::read_dir(&dir) else {
        return vec![];
    };

    let mut removed = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == keep || !name.starts_with(&prefix) {
            continue;
        }
        if fs::remove_file(entry.path()).is_ok() {
            removed.push(name);
        }
    }
    removed
}

/// Delete one icon by name. Unsafe names and failures return `false`.
pub fn remove_icon(user_data: &Path, name: &str) -> bool {
    if !is_safe_icon_name(name) {
        return false;
    }
    fs::remove_file(icon_abs_path_unchecked(user_data, name)).is_ok()
}

fn icon_abs_path_unchecked(user_data: &Path, name: &str) -> PathBuf {
    icons_dir(user_data).join(name)
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        util::normalize_path(path)
    } else {
        let cwd = std::env::current_dir().unwrap_or_default();
        util::normalize_path(&cwd.join(path))
    }
}

/// Copy a user-selected image into the icons directory. Returns the file name
/// to store in the server config.
///
/// The copy happens before the old icons are removed: if copying fails the
/// existing icon is left untouched.
pub fn import_icon(
    user_data: &Path,
    server_id: &str,
    src_path: &Path,
) -> Result<ImportedIcon, String> {
    let meta = images::validate_image(src_path)?;
    let dir = icons_dir(user_data);
    fs::create_dir_all(&dir).map_err(|err| format!("创建图标目录失败: {err}"))?;

    let name = icon_file_name(server_id, &meta.ext);
    let dest = dir.join(&name);

    if absolute(src_path) != absolute(&dest) {
        fs::copy(src_path, &dest).map_err(|err| format!("复制图标失败: {err}"))?;
    }
    remove_other_icons(user_data, server_id, &name);

    Ok(ImportedIcon {
        name,
        bytes: meta.bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "craftdesk-icons-{tag}-{}-{stamp}",
            std::process::id()
        ))
    }

    #[test]
    fn safe_names_follow_the_whitelist() {
        assert!(is_safe_icon_name("abc-DEF_1.png"));
        assert!(!is_safe_icon_name(""));
        assert!(!is_safe_icon_name("."));
        assert!(!is_safe_icon_name(".."));
        assert!(!is_safe_icon_name("a..b"));
        assert!(!is_safe_icon_name("C:foo"));
        assert!(!is_safe_icon_name("a/b.png"));
        assert!(!is_safe_icon_name("a\\b.png"));
        assert!(!is_safe_icon_name(&"a".repeat(121)));
    }

    #[test]
    fn file_names_are_stable_per_server() {
        assert_eq!(icon_file_name("Server-1", ".PNG"), "server-1.png");
        assert_eq!(icon_file_name("", "png"), "server.png");
        assert_eq!(icon_name_prefix("Server-1"), "server-1.");
        assert_eq!(icon_name_prefix(""), "server.");
    }

    #[test]
    fn import_copies_and_removes_previous_icons() {
        let dir = temp_dir("import");
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("picked.PNG");
        fs::write(&src, b"\x89PNG\r\n\x1a\nfake").unwrap();

        let first = import_icon(&dir, "srv-1", &src).unwrap();
        assert_eq!(first.name, "srv-1.png");
        assert_eq!(first.bytes, 12);

        let old = icons_dir(&dir).join("srv-1.jpg");
        fs::write(&old, b"old").unwrap();

        let second = import_icon(&dir, "srv-1", &src).unwrap();
        assert_eq!(second.name, "srv-1.png");
        assert!(!old.exists(), "old icon removed only after copy");
        assert!(icons_dir(&dir).join("srv-1.png").exists());

        let data = read_icon(&dir, "srv-1.png").unwrap();
        assert!(data.data_url.starts_with("data:image/png;base64,"));

        assert!(remove_icon(&dir, "srv-1.png"));
        assert!(!remove_icon(&dir, "srv-1.png"));
        assert!(!remove_icon(&dir, "../escape.png"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn removing_other_icons_keeps_the_selected_one() {
        let dir = temp_dir("remove-others");
        let icons = icons_dir(&dir);
        fs::create_dir_all(&icons).unwrap();
        fs::write(icons.join("srv-2.png"), b"a").unwrap();
        fs::write(icons.join("srv-2.jpg"), b"b").unwrap();
        fs::write(icons.join("other.png"), b"c").unwrap();

        let removed = remove_other_icons(&dir, "srv-2", "srv-2.png");
        assert_eq!(removed, vec!["srv-2.jpg".to_string()]);
        assert!(icons.join("srv-2.png").exists());
        assert!(icons.join("other.png").exists());

        let _ = fs::remove_dir_all(dir);
    }
}
