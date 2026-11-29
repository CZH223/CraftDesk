//! Proxy (Velocity / BungeeCord / Waterfall) metadata helpers.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default)]
pub struct ProxyMeta {
    pub port: Option<u16>,
    pub motd: Option<String>,
    pub version: String,
}

fn strip_quotes(raw: &str) -> &str {
    raw.trim().trim_matches(|c| c == '"' || c == '\'')
}

fn value_after_equals(line: &str) -> Option<&str> {
    line.split_once('=').map(|(_, value)| value.trim())
}

fn port_from_address(raw: &str) -> Option<u16> {
    let raw = strip_quotes(raw);
    let (_, port) = raw.rsplit_once(':')?;
    port.trim().parse().ok()
}

fn proxy_version_from_name(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("velocity")
        .or_else(|| lower.strip_prefix("waterfall"))
        .or_else(|| lower.strip_prefix("bungeecord"))?;
    let rest = rest.trim_start_matches(['-', '_', 'v']);
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits.trim_end_matches('.').to_string())
    }
}

fn read_text(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|bytes| crate::util::read_text_lossy(&bytes))
}

pub fn find_proxy_config_file(dir: &Path, kind: &str) -> Option<PathBuf> {
    let names: &[&str] = if kind == "velocity" {
        &["velocity.toml"]
    } else {
        &["config.yml", "waterfall.yml", "bungeecord.yml"]
    };
    names
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.exists())
}

pub fn read_proxy_meta(dir: &Path, kind: &str) -> ProxyMeta {
    let mut out = ProxyMeta::default();

    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(version) = proxy_version_from_name(&entry.file_name().to_string_lossy()) {
                out.version = version;
                break;
            }
        }
    }

    if kind == "velocity" {
        if let Some(toml) = read_text(&dir.join("velocity.toml")) {
            for line in toml.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('#') {
                    continue;
                }
                if let Some(value) = value_after_equals(trimmed) {
                    if trimmed.starts_with("bind") {
                        out.port = port_from_address(value);
                    } else if trimmed.starts_with("motd") {
                        out.motd = Some(strip_quotes(value).to_string());
                    }
                }
            }
        }
        return out;
    }

    for name in ["config.yml", "waterfall.yml"] {
        let Some(yml) = read_text(&dir.join(name)) else {
            continue;
        };
        for line in yml.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') {
                continue;
            }
            if let Some(value) = trimmed.strip_prefix("host:") {
                out.port = port_from_address(value);
            } else if let Some(value) = trimmed.strip_prefix("motd:") {
                if out.motd.is_none() {
                    out.motd = Some(strip_quotes(value).to_string());
                }
            }
        }
        if out.port.is_some() {
            break;
        }
    }
    out
}

pub fn proxy_config_name(kind: &str) -> &'static str {
    if kind == "velocity" {
        "velocity.toml"
    } else {
        "config.yml"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proxy_versions() {
        assert_eq!(
            proxy_version_from_name("velocity-3.5.0-SNAPSHOT-592.jar").as_deref(),
            Some("3.5.0")
        );
        assert_eq!(
            proxy_version_from_name("waterfall-1.20-547.jar").as_deref(),
            Some("1.20")
        );
        assert_eq!(proxy_version_from_name("paper.jar"), None);
    }

    #[test]
    fn parses_address() {
        assert_eq!(port_from_address("\"0.0.0.0:25566\""), Some(25566));
        assert_eq!(port_from_address("[::]:25577"), Some(25577));
    }
}
