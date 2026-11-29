//! 便携数据目录选择。
//!
//! 与 Electron 版的 `src/main/portable.ts` 等价：
//! 优先使用 exe 旁边的 `data\`，写不进去才退回系统的 `%APPDATA%\CraftDesk`。
//! 判断方式是实际写一个探针文件，不猜权限。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use tauri::{AppHandle, Manager};

#[derive(Clone, Debug)]
pub struct DataDirChoice {
    pub dir: PathBuf,
    pub portable: bool,
    pub reason: String,
}

/// 往目录里写一个探针文件，确认真的能写。
pub fn can_write(dir: &Path) -> bool {
    if dir.as_os_str().is_empty() {
        return false;
    }
    let probe = dir.join(".craftdesk-write-test");
    let ok = fs::create_dir_all(dir)
        .and_then(|_| fs::write(&probe, b"ok"))
        .is_ok();
    let _ = fs::remove_file(&probe);
    ok
}

/// 按顺序挑第一个能写的候选目录，都不行就用系统目录。
pub fn pick_data_dir(
    candidates: &[Option<PathBuf>],
    fallback: &Path,
    writable: impl Fn(&Path) -> bool,
) -> DataDirChoice {
    let mut seen = HashSet::new();
    for candidate in candidates.iter().flatten() {
        if candidate == fallback || !seen.insert(candidate.clone()) {
            continue;
        }
        if writable(candidate) {
            return DataDirChoice {
                dir: candidate.clone(),
                portable: true,
                reason: "便携模式：配置与图标就放在 exe 旁边，拷走整个文件夹即可".into(),
            };
        }
    }

    DataDirChoice {
        dir: fallback.to_path_buf(),
        portable: false,
        reason: "配置放在系统的用户目录（exe 所在位置不可写）".into(),
    }
}

/// exe 同级的 data 目录。
pub fn data_dir_next_to(exe_path: &Path) -> PathBuf {
    exe_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("data")
}

fn fallback_data_dir(app: &AppHandle) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("CraftDesk");
        }
    }

    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| PathBuf::from("CraftDesk"))
}

/// 解析本次运行实际使用的数据目录。
pub fn resolve(app: &AppHandle) -> DataDirChoice {
    if let Some(override_dir) = std::env::var_os("CRAFTDESK_USER_DATA") {
        if !override_dir.is_empty() {
            return DataDirChoice {
                dir: PathBuf::from(override_dir),
                portable: false,
                reason: "由 CRAFTDESK_USER_DATA 指定（测试实例）".into(),
            };
        }
    }

    let fallback = fallback_data_dir(app);
    let portable_env = std::env::var_os("PORTABLE_EXECUTABLE_DIR")
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(v).join("data"));
    let beside_exe = std::env::current_exe()
        .ok()
        .map(|exe| data_dir_next_to(&exe));

    pick_data_dir(&[portable_env, beside_exe], &fallback, can_write)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "craftdesk-portable-{tag}-{}-{stamp}",
            std::process::id()
        ))
    }

    #[test]
    fn candidate_is_used_when_writable() {
        let candidate = temp_dir("candidate");
        let fallback = temp_dir("fallback");
        let choice = pick_data_dir(&[Some(candidate.clone())], &fallback, |_| true);
        assert!(choice.portable);
        assert_eq!(choice.dir, candidate);
    }

    #[test]
    fn fallback_is_used_when_candidate_is_not_writable() {
        let candidate = temp_dir("blocked");
        let fallback = temp_dir("fallback");
        let choice = pick_data_dir(&[Some(candidate)], &fallback, |_| false);
        assert!(!choice.portable);
        assert_eq!(choice.dir, fallback);
    }

    #[test]
    fn duplicate_and_fallback_candidates_are_skipped() {
        let fallback = temp_dir("same");
        let choice = pick_data_dir(
            &[Some(fallback.clone()), Some(fallback.clone()), None],
            &fallback,
            |_| true,
        );
        assert!(!choice.portable);
        assert_eq!(choice.dir, fallback);
    }

    #[test]
    fn probe_really_creates_and_removes_the_file() {
        let dir = temp_dir("probe");
        assert!(can_write(&dir));
        assert!(!dir.join(".craftdesk-write-test").exists());
        let _ = fs::remove_dir_all(dir);
    }
}
