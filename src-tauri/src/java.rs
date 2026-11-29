//! Java discovery and version probing.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use regex::Regex;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::model::JavaInfo;

#[derive(Clone, Debug, Default)]
pub struct RunOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub async fn run_capture(
    cmd: &str,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
) -> RunOutput {
    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(0x08000000); // CREATE_NO_WINDOW
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let Ok(mut child) = command.spawn() else {
        return RunOutput {
            code: -1,
            ..Default::default()
        };
    };

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut stream) = stdout.take() {
            let _ = stream.read_to_end(&mut buf).await;
        }
        buf
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut stream) = stderr.take() {
            let _ = stream.read_to_end(&mut buf).await;
        }
        buf
    });

    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            let stdout = stdout_task.await.unwrap_or_default();
            let stderr = stderr_task.await.unwrap_or_default();
            RunOutput {
                code: status.code().unwrap_or(-1),
                stdout: crate::util::read_text_lossy(&stdout),
                stderr: crate::util::read_text_lossy(&stderr),
            }
        }
        _ => {
            let _ = child.kill().await;
            RunOutput {
                code: -1,
                ..Default::default()
            }
        }
    }
}

pub async fn probe_java(path: &str) -> JavaInfo {
    let mut info = JavaInfo {
        path: path.into(),
        version: String::new(),
        major: 0,
        vendor: String::new(),
        valid: false,
    };
    if path.is_empty() || !Path::new(path).exists() {
        return info;
    }
    let out = run_capture(
        path,
        &["-XshowSettings:properties".into(), "-version".into()],
        None,
        Duration::from_secs(12),
    )
    .await;
    let text = format!("{}\n{}", out.stderr, out.stdout);
    let version_re = Regex::new(r#"java\.version\s*=\s*(\S+)|version "([^"]+)""#).unwrap();
    if let Some(caps) = version_re.captures(&text) {
        info.version = caps
            .get(1)
            .or_else(|| caps.get(2))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
    }
    if let Some(caps) = Regex::new(r"java\.vendor\s*=\s*(.+)").unwrap().captures(&text) {
        info.vendor = caps[1].trim().to_string();
    }
    if let Some(caps) = Regex::new(r"^(\d+)(?:\.(\d+))?").unwrap().captures(&info.version) {
        let first = caps[1].parse::<u32>().unwrap_or(0);
        info.major = if first == 1 && caps.get(2).is_some() {
            caps[2].parse().unwrap_or(0)
        } else {
            first
        };
    }
    info.valid = out.code == 0 || !info.version.is_empty();
    info
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

async fn detect_candidates() -> HashSet<PathBuf> {
    let mut candidates = HashSet::new();

    let out = run_capture("where", &["java".into()], None, Duration::from_secs(5)).await;
    if out.code == 0 {
        for line in out.stdout.lines() {
            let line = line.trim();
            if !line.is_empty() {
                candidates.insert(PathBuf::from(line));
            }
        }
    }
    if let Some(home) = env_path("JAVA_HOME") {
        candidates.insert(home.join("bin").join("java.exe"));
    }

    let mut roots = vec![
        PathBuf::from(r"C:\Program Files\Java"),
        PathBuf::from(r"C:\Program Files\Eclipse Adoptium"),
        PathBuf::from(r"C:\Program Files\Microsoft\jdk"),
        PathBuf::from(r"C:\Program Files\Amazon Corretto"),
        PathBuf::from(r"C:\Program Files\Zulu"),
        PathBuf::from(r"C:\Program Files\BellSoft"),
        PathBuf::from(r"C:\Program Files (x86)\Java"),
    ];
    let local = env_path("LOCALAPPDATA")
        .or_else(|| env_path("USERPROFILE").map(|p| p.join("AppData").join("Local")));
    if let Some(local) = &local {
        roots.push(local.join("Programs").join("Eclipse Adoptium"));
    }
    for root in roots {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    candidates.insert(entry.path().join("bin").join("java.exe"));
                }
            }
        }
    }

    let roaming = env_path("APPDATA")
        .or_else(|| env_path("USERPROFILE").map(|p| p.join("AppData").join("Roaming")));
    let mut launcher_roots = Vec::new();
    if let Some(roaming) = &roaming {
        launcher_roots.push(roaming.join(".minecraft").join("runtime"));
        launcher_roots.push(roaming.join("PCL"));
    }
    if let Some(local) = &local {
        launcher_roots.push(local.join("Programs").join("HMCL").join("java"));
    }
    for root in launcher_roots {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    continue;
                }
                candidates.insert(entry.path().join("bin").join("java.exe"));
                candidates.insert(entry.path().join("java.exe"));
            }
        }
    }
    candidates
}

pub async fn detect_java() -> Vec<JavaInfo> {
    let candidates = detect_candidates().await;
    let mut out = Vec::new();
    for path in candidates {
        let path_str = path.to_string_lossy().to_string();
        if !path.exists() {
            continue;
        }
        let info = probe_java(&path_str).await;
        if info.valid {
            out.push(info);
        }
    }
    out.sort_by(|a, b| b.major.cmp(&a.major));
    out
}

pub fn required_java_major(mc_version: &str) -> u32 {
    if let Some(caps) = Regex::new(r"^1\.(\d+)(?:\.(\d+))?").unwrap().captures(mc_version) {
        let minor: u32 = caps[1].parse().unwrap_or(0);
        let patch: u32 = caps.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
        return match minor {
            21.. => 21,
            20 => {
                if patch >= 5 {
                    21
                } else {
                    17
                }
            }
            18..=19 => 17,
            17 => 16,
            _ => 8,
        };
    }
    if let Some(caps) = Regex::new(r"^(\d+)(?:\.(\d+))?").unwrap().captures(mc_version) {
        let major: u32 = caps[1].parse().unwrap_or(0);
        return match major {
            26.. => 25,
            21..=25 => 21,
            18..=20 => 17,
            17 => 16,
            _ => 17,
        };
    }
    17
}

pub fn proxy_java_major(kind: &str, version: &str) -> u32 {
    if kind == "waterfall" {
        required_java_major(version)
    } else {
        17
    }
}

pub fn java_hint_text(mc_version: &str) -> String {
    let major = required_java_major(mc_version);
    format!(
        "Minecraft {mc_version} 建议使用 Java {major}{}",
        if major == 8 { "（或更高）" } else { "+" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java_major_rules() {
        assert_eq!(required_java_major("1.20.4"), 17);
        assert_eq!(required_java_major("1.20.5"), 21);
        assert_eq!(required_java_major("1.21.11"), 21);
        assert_eq!(required_java_major("26.2"), 25);
        assert_eq!(proxy_java_major("velocity", "3.5.0"), 17);
    }
}
