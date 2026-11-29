//! Decide whether a backend can receive proxy forwarding.

use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Serialize;

use crate::layout::ServerLayout;

pub struct ProxyMod {
    pub name: &'static str,
    pub file: String,
    pub config_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyReady {
    pub ready: bool,
    pub via: Option<String>,
    pub via_kind: Option<&'static str>,
}

fn read_if_exists(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|bytes| crate::util::read_text_lossy(&bytes))
}

fn mod_specs() -> Vec<(&'static str, Regex, Vec<&'static str>)> {
    vec![
        (
            "FabricProxy-Lite",
            Regex::new(r"(?i)^fabricproxy[-_]?lite").unwrap(),
            vec!["config/FabricProxy-Lite.toml"],
        ),
        (
            "FabricProxy",
            Regex::new(r"(?i)^fabricproxy").unwrap(),
            vec![
                "config/FabricProxy.toml",
                "config/FabricProxy/config.toml",
                "config/fabricproxy.toml",
            ],
        ),
        (
            "ProxyCompatibleForge",
            Regex::new(r"(?i)^proxy[-_]?compatible[-_]?forge").unwrap(),
            vec!["config/proxy-compatible-forge.toml"],
        ),
        (
            "ProxyForward",
            Regex::new(r"(?i)^proxyforward").unwrap(),
            vec!["config/proxyforward.toml"],
        ),
    ]
}

pub fn find_proxy_mod(layout: &ServerLayout, proxy_format: Option<&str>) -> Option<ProxyMod> {
    let mods_dir = layout.mods_dir.as_ref()?;
    let entries = fs::read_dir(mods_dir).ok()?;
    let jars: Vec<String> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .to_ascii_lowercase()
                .ends_with(".jar")
        })
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();

    let mut found = Vec::new();
    for (name, pattern, configs) in mod_specs() {
        let Some(file) = jars.iter().find(|jar| {
            let stem = jar
                .strip_suffix(".jar")
                .or_else(|| jar.strip_suffix(".JAR"))
                .unwrap_or(jar);
            if name == "FabricProxy" && stem.to_ascii_lowercase().contains("fabricproxy-lite") {
                return false;
            }
            pattern.is_match(stem)
        }) else {
            continue;
        };
        let config_path = configs
            .iter()
            .map(|rel| layout.core.join(rel))
            .find(|path| path.exists());
        found.push(ProxyMod {
            name,
            file: file.clone(),
            config_path,
        });
    }
    if found.is_empty() {
        return None;
    }

    if proxy_format == Some("bungee") {
        return found
            .iter()
            .position(|m| m.name == "ProxyForward")
            .or_else(|| found.iter().position(|m| m.name != "FabricProxy-Lite"))
            .map(|index| found.remove(index));
    }
    if proxy_format == Some("velocity") {
        return found
            .iter()
            .position(|m| m.name == "FabricProxy-Lite")
            .or_else(|| found.iter().position(|m| m.name == "ProxyForward"))
            .map(|index| found.remove(index));
    }
    found.into_iter().next()
}

pub fn probe_forwarding(layout: &ServerLayout, proxy_format: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(module) = find_proxy_mod(layout, proxy_format) else {
        return (None, None);
    };
    let Some(path) = module.config_path else {
        return (Some(module.name.to_string()), None);
    };
    let Some(text) = read_if_exists(&path) else {
        return (Some(module.name.to_string()), None);
    };
    let secret = Regex::new(r#"(?m)^\s*(?:velocity_secret|secret)\s*=\s*["']([^"']*)["']"#)
        .ok()
        .and_then(|re| re.captures(&text))
        .map(|caps| caps[1].to_string());
    (Some(module.name.to_string()), secret)
}

pub fn probe_proxy_ready(
    layout: &ServerLayout,
    kind: &str,
    proxy_format: &str,
) -> ProxyReady {
    let (module, _) = probe_forwarding(layout, Some(proxy_format));
    if let Some(module) = module {
        if proxy_format == "bungee" && module == "FabricProxy-Lite" {
            return ProxyReady {
                ready: false,
                via: Some(module),
                via_kind: Some("mod"),
            };
        }
        if module == "ProxyForward" {
            let config = find_proxy_mod(layout, Some(proxy_format))
                .and_then(|m| m.config_path)
                .and_then(|path| read_if_exists(&path));
            if let Some(text) = config {
                let mode = Regex::new(r#"(?m)^\s*forwarding_mode\s*=\s*["']?([a-z]+)"#)
                    .ok()
                    .and_then(|re| re.captures(&text))
                    .map(|caps| caps[1].to_string());
                if let Some(mode) = mode {
                    if (mode == "bungee") != (proxy_format == "bungee") {
                        return ProxyReady {
                            ready: false,
                            via: Some(module),
                            via_kind: Some("mod"),
                        };
                    }
                }
            }
        }
        return ProxyReady {
            ready: true,
            via: Some(module),
            via_kind: Some("mod"),
        };
    }

    if proxy_format != "bungee" && matches!(kind, "paper" | "purpur" | "spigot" | "bukkit") {
        for rel in ["config/paper-global.yml", "config/paper-global.yaml"] {
            if let Some(text) = read_if_exists(&layout.core.join(rel)) {
                if yaml_flag_under(&text, &["proxies", "velocity", "enabled"], "true") {
                    return ProxyReady {
                        ready: true,
                        via: Some("Paper 原生 Velocity 转发".into()),
                        via_kind: Some("paper"),
                    };
                }
            }
        }
    }

    if let Some(text) = read_if_exists(&layout.core.join("spigot.yml")) {
        if yaml_flag_under(&text, &["settings", "bungeecord"], "true") {
            return ProxyReady {
                ready: true,
                via: Some("BungeeCord 转发".into()),
                via_kind: Some("bungee"),
            };
        }
    }
    ProxyReady {
        ready: false,
        via: None,
        via_kind: None,
    }
}

pub fn yaml_flag_under(text: &str, path: &[&str], value: &str) -> bool {
    yaml_value_under(text, path).as_deref() == Some(value)
}

pub fn yaml_value_under(text: &str, path: &[&str]) -> Option<String> {
    let comment_re = Regex::new(r"\s+#.*$").unwrap();
    let lines: Vec<String> = text
        .lines()
        .map(|line| comment_re.replace(line, "").to_string())
        .filter(|line| !line.trim().is_empty())
        .collect();

    let mut start = 0usize;
    let mut parent_indent: i32 = -1;
    for (depth, wanted) in path.iter().enumerate() {
        let mut next = None;
        for (index, line) in lines.iter().enumerate().skip(start) {
            let indent = (line.len() - line.trim_start().len()) as i32;
            if parent_indent >= 0 && indent <= parent_indent {
                break;
            }
            let Some(caps) = Regex::new(r"^([^:#][^:]*):\s*(.*)$")
                .ok()
                .and_then(|re| re.captures(line.trim()))
            else {
                continue;
            };
            if caps[1].trim() != *wanted {
                continue;
            }
            if depth == path.len() - 1 {
                return Some(unquote(caps[2].trim()));
            }
            parent_indent = indent;
            next = Some(index);
            break;
        }
        start = next? + 1;
    }
    None
}

fn unquote(value: &str) -> String {
    value
        .trim_matches(|c| c == '"' || c == '\'')
        .to_string()
}

pub fn may_have_backends(kind: &str) -> bool {
    crate::model::is_proxy_kind(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_nested_yaml_flags() {
        let text = "proxies:\n  velocity:\n    enabled: true\n    secret: abc\nsettings:\n  bungeecord: false\n";
        assert!(yaml_flag_under(text, &["proxies", "velocity", "enabled"], "true"));
        assert_eq!(
            yaml_value_under(text, &["proxies", "velocity", "secret"]).as_deref(),
            Some("abc")
        );
        assert!(yaml_flag_under(text, &["settings", "bungeecord"], "true") == false);
    }
}
