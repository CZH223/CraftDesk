//! Resolve where a managed server actually lives.
//!
//! A "server directory" is not always the Minecraft core directory: MCDReforged
//! keeps the core in `server/` and its own config/plugins at the root.

use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;

use crate::model::{is_content_dir_name, is_proxy_kind, ServerConfig};
use crate::properties;
use crate::proxy;
use crate::util;

#[derive(Clone, Debug)]
pub struct ServerLayout {
    pub root: PathBuf,
    pub core: PathBuf,
    pub core_rel: String,
    pub is_mcdr: bool,
    pub mcdr_start_command: Option<String>,
    pub mcdr_plugins_dir: Option<PathBuf>,
    pub mcdr_config_dir: Option<PathBuf>,
    pub mcdr_config_file: Option<PathBuf>,
    pub mc_plugins_dir: Option<PathBuf>,
    pub mods_dir: Option<PathBuf>,
    pub config_dir: Option<PathBuf>,
    pub server_properties: PathBuf,
    pub players_dir: PathBuf,
    pub is_proxy: bool,
    pub proxy_config_file: Option<PathBuf>,
    pub configured_port: Option<u16>,
}

#[derive(Clone, Debug, Default)]
pub struct McdrConfig {
    pub is_mcdr: bool,
    pub start_command: Option<String>,
    pub plugin_dirs: Vec<String>,
}

fn has_file_with_ext(dir: &Path, exts: &[&str]) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let Ok(ft) = entry.file_type() else {
            return false;
        };
        if !ft.is_file() {
            return false;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let name = name.strip_suffix(".disabled").unwrap_or(&name);
        exts.iter().any(|ext| name.ends_with(ext))
    })
}

pub fn read_mcdr_config(root: &Path) -> McdrConfig {
    let file = root.join("config.yml");
    let Ok(bytes) = fs::read(file) else {
        return McdrConfig::default();
    };
    let text = util::read_text_lossy(&bytes);
    let is_mcdr = Regex::new(r"(?m)^\s*(plugin_directories|handler|start_command)\s*:")
        .ok()
        .map(|re| re.is_match(&text))
        .unwrap_or(false)
        || text.to_ascii_lowercase().contains("mcdreforged");

    let mut start_command = None;
    if let Ok(re) = Regex::new(r"(?m)^\s*start_command\s*:\s*[|>]-?\s*\n((?:[ \t]+.*\n?)+)") {
        if let Some(caps) = re.captures(&text) {
            let cmd = caps[1]
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if !cmd.is_empty() {
                start_command = Some(cmd);
            }
        }
    }
    if start_command.is_none() {
        if let Ok(re) = Regex::new(r"(?m)^\s*start_command\s*:\s*(.+)$") {
            if let Some(caps) = re.captures(&text) {
                let value = caps[1].trim().trim_matches(|c| c == '"' || c == '\'');
                if !value.is_empty() {
                    start_command = Some(value.to_string());
                }
            }
        }
    }

    let mut plugin_dirs = Vec::new();
    if let Ok(re) = Regex::new(r"(?m)^\s*plugin_directories\s*:\s*\n((?:[ \t]*-.*\n?)+)") {
        if let Some(caps) = re.captures(&text) {
            for line in caps[1].lines() {
                if let Some(value) = line.trim().strip_prefix('-') {
                    let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
                    if !value.is_empty() {
                        plugin_dirs.push(value.to_string());
                    }
                }
            }
        }
    }
    if plugin_dirs.is_empty() {
        plugin_dirs.push("plugins".into());
    }

    McdrConfig {
        is_mcdr,
        start_command,
        plugin_dirs,
    }
}

pub fn parse_memory_from_command(cmd: &str) -> (Option<u64>, Option<u64>) {
    fn to_mb(raw: &str) -> Option<u64> {
        let lower = raw.to_ascii_lowercase();
        let (number, multiplier) = match lower.chars().last()? {
            'k' => (&lower[..lower.len() - 1], 1.0 / 1024.0),
            'm' => (&lower[..lower.len() - 1], 1.0),
            'g' => (&lower[..lower.len() - 1], 1024.0),
            _ => (lower.as_str(), 1.0),
        };
        let value = number.parse::<f64>().ok()?;
        Some((value * multiplier).round() as u64)
    }
    let mut min = None;
    let mut max = None;
    for token in cmd.split_whitespace() {
        if let Some(value) = token.strip_prefix("-Xms") {
            min = to_mb(value);
        } else if let Some(value) = token.strip_prefix("-Xmx") {
            max = to_mb(value);
        }
    }
    (min, max)
}

pub fn resolve_layout(cfg: &ServerConfig) -> ServerLayout {
    let root = PathBuf::from(&cfg.dir);
    let stored = cfg.core_dir.trim();
    let mut core_rel = if !stored.is_empty()
        && !is_content_dir_name(stored)
        && util::safe_join(&cfg.dir, stored).is_some()
    {
        stored.to_string()
    } else {
        String::new()
    };

    if core_rel.is_empty() && !root.join("server.properties").exists() {
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else { continue };
                if !ft.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let sub = root.join(&name);
                if sub.join("server.properties").exists()
                    || sub.join("fabric-server-launch.jar").exists()
                    || sub.join("eula.txt").exists()
                {
                    core_rel = name;
                    break;
                }
            }
        }
    }

    let core = if core_rel.is_empty() {
        root.clone()
    } else {
        root.join(&core_rel)
    };

    let mcdr_cfg = read_mcdr_config(&root);
    let has_mcdr_plugins = has_file_with_ext(&root.join("plugins"), &[".mcdr", ".pyz"])
        || root.join("config").join("mcdreforged").exists();
    let is_mcdr = !core_rel.is_empty() && (mcdr_cfg.is_mcdr || has_mcdr_plugins);

    let mcdr_plugins_dir = if is_mcdr {
        mcdr_cfg
            .plugin_dirs
            .iter()
            .filter_map(|dir| util::safe_join(&cfg.dir, dir))
            .find(|dir| dir.exists())
    } else {
        None
    };
    let mcdr_config_dir = if is_mcdr && root.join("config").exists() {
        Some(root.join("config"))
    } else {
        None
    };
    let mcdr_config_file = if is_mcdr && root.join("config.yml").exists() {
        Some(root.join("config.yml"))
    } else {
        None
    };

    let candidate_plugins = core.join("plugins");
    let mc_plugins_dir = if candidate_plugins.exists()
        && has_file_with_ext(&candidate_plugins, &[".jar"])
    {
        Some(candidate_plugins)
    } else {
        None
    };
    let mods_dir = core.join("mods").exists().then(|| core.join("mods"));
    let config_dir = core.join("config").exists().then(|| core.join("config"));

    let is_proxy = is_proxy_kind(&cfg.kind);
    let proxy_config_file = if is_proxy {
        proxy::find_proxy_config_file(&core, &cfg.kind)
    } else {
        None
    };
    let configured_port = if is_proxy {
        proxy::read_proxy_meta(&core, &cfg.kind).port
    } else {
        None
    };

    ServerLayout {
        root: root.clone(),
        core: core.clone(),
        core_rel,
        is_mcdr,
        mcdr_start_command: if is_mcdr {
            mcdr_cfg.start_command
        } else {
            None
        },
        mcdr_plugins_dir,
        mcdr_config_dir,
        mcdr_config_file,
        mc_plugins_dir,
        mods_dir,
        config_dir,
        server_properties: core.join("server.properties"),
        players_dir: core,
        is_proxy,
        proxy_config_file,
        configured_port,
    }
}

pub fn resolve_server_port(cfg: &ServerConfig) -> Option<u16> {
    let layout = resolve_layout(cfg);
    if layout.is_proxy {
        return layout.configured_port;
    }
    let props = properties::parse_properties_file(&layout.server_properties.to_string_lossy());
    properties::get_property(&props, "server-port")
        .and_then(|value| value.parse::<u16>().ok())
        .or(layout.configured_port)
}

pub fn to_root_rel(layout: &ServerLayout, abs: &Path) -> String {
    util::to_rel(&layout.root.to_string_lossy(), abs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_memory_units() {
        assert_eq!(
            parse_memory_from_command("-Xms1G -Xmx4096M"),
            (Some(1024), Some(4096))
        );
        assert_eq!(parse_memory_from_command("java -Xmx2g"), (None, Some(2048)));
    }
}
