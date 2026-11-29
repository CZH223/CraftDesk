//! Enumerate editable configuration files for a server.
//!
//! Ported from `src/main/configs.ts`. Two roots are kept separate because they
//! live in different places on disk:
//! - `mcdr`  : MCDReforged's own `config.yml` and its `config/` directory
//! - `server`: the Minecraft server / mod `config/` directory
//!
//! `server.properties` is deliberately not listed (it has its own editor), and
//! only text-ish extensions are considered.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::layout::ServerLayout;
use crate::util;

/// Extensions that are almost certainly text configuration.
const TEXT_EXTS: &[&str] = &[
    ".yml", ".yaml", ".json", ".json5", ".toml", ".properties", ".txt", ".conf", ".cfg", ".ini",
    ".env", ".md",
];

/// Cache/log directories that are not worth walking.
const SKIP_DIRS: &[&str] = &[
    "__pycache__",
    "node_modules",
    ".git",
    "logs",
    "cache",
    "backups",
    ".cache",
];

/// Files that must never be offered for editing even if their extension
/// would otherwise qualify.
const SECRET_NAMES: &[&str] = &["forwarding.secret"];

const MAX_DEPTH: usize = 4;
const MAX_FILES: usize = 600;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigFile {
    pub name: String,
    /// Path relative to the server root, using `/` separators.
    pub path: String,
    pub size: u64,
    pub mtime: u64,
    /// `mcdr` or `server`.
    pub source: String,
    pub group: String,
}

struct Walk<'a> {
    root: &'a Path,
    config_root: &'a Path,
    source: &'a str,
    out: &'a mut Vec<ConfigFile>,
}

fn extension_after_backup(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let stripped = lower
        .strip_suffix(".bak")
        .or_else(|| lower.strip_suffix(".old"))
        .or_else(|| lower.strip_suffix(".orig"))
        .unwrap_or(&lower);
    Path::new(stripped)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{ext}"))
}

fn walk(dir: &Path, depth: usize, opts: &mut Walk<'_>) {
    if depth > MAX_DEPTH || opts.out.len() >= MAX_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        if opts.out.len() >= MAX_FILES {
            return;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') && name != ".env" {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let full = entry.path();

        if file_type.is_dir() {
            if SKIP_DIRS.contains(&name.to_ascii_lowercase().as_str()) {
                continue;
            }
            walk(&full, depth + 1, opts);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        // server.properties has a dedicated editor; secrets are never editable.
        if name.eq_ignore_ascii_case("server.properties")
            || SECRET_NAMES
                .iter()
                .any(|secret| name.eq_ignore_ascii_case(secret))
        {
            continue;
        }

        // Keep `.bak` / `.old` copies but classify them by their real extension.
        let Some(ext) = extension_after_backup(&name) else {
            continue;
        };
        if !TEXT_EXTS.contains(&ext.as_str()) {
            continue;
        }

        let Ok(meta) = fs::metadata(&full) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }

        let rel_from_config = util::to_rel(&opts.config_root.to_string_lossy(), &full);
        let parts: Vec<&str> = rel_from_config.split('/').collect();
        // Group by the first directory under the config root; root files use ".".
        let group = if parts.len() > 1 {
            parts[0].to_string()
        } else {
            ".".to_string()
        };

        opts.out.push(ConfigFile {
            name,
            path: util::to_rel(&opts.root.to_string_lossy(), &full),
            size: meta.len(),
            mtime: util::mtime_ms(&meta),
            source: opts.source.to_string(),
            group,
        });
    }
}

fn group_before(a: &ConfigFile, b: &ConfigFile) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if a.group == b.group {
        return Ordering::Equal;
    }
    match (a.group.as_str(), b.group.as_str()) {
        (".", _) => Ordering::Less,
        (_, ".") => Ordering::Greater,
        _ => a.group.to_lowercase().cmp(&b.group.to_lowercase()),
    }
}

/// List every editable config file belonging to `layout`.
pub fn list_configs(layout: &ServerLayout) -> Vec<ConfigFile> {
    let mut out = Vec::new();

    // The MCDR main config is listed separately; it controls the start command.
    if let Some(file) = &layout.mcdr_config_file {
        if let Ok(meta) = fs::metadata(file) {
            out.push(ConfigFile {
                name: file
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default(),
                path: util::to_rel(&layout.root.to_string_lossy(), file),
                size: meta.len(),
                mtime: util::mtime_ms(&meta),
                source: "mcdr".into(),
                group: ".".into(),
            });
        }
    }

    if let Some(dir) = &layout.mcdr_config_dir {
        let mut opts = Walk {
            root: &layout.root,
            config_root: dir,
            source: "mcdr",
            out: &mut out,
        };
        walk(dir, 0, &mut opts);
    }

    if let Some(dir) = &layout.config_dir {
        let mut opts = Walk {
            root: &layout.root,
            config_root: dir,
            source: "server",
            out: &mut out,
        };
        walk(dir, 0, &mut opts);
    }

    // Proxy configs (velocity.toml / BungeeCord config.yml) live outside the
    // config directories, so list the resolved file explicitly. `forwarding
    // .secret` is deliberately not included.
    if let Some(file) = &layout.proxy_config_file {
        if file
            .file_name()
            .map(|name| {
                let name = name.to_string_lossy();
                !SECRET_NAMES
                    .iter()
                    .any(|secret| name.eq_ignore_ascii_case(secret))
            })
            .unwrap_or(false)
        {
            if let Ok(meta) = fs::metadata(file) {
                let path = util::to_rel(&layout.root.to_string_lossy(), file);
                if !out.iter().any(|entry| entry.path == path) {
                    out.push(ConfigFile {
                        name: file
                            .file_name()
                            .map(|name| name.to_string_lossy().to_string())
                            .unwrap_or_default(),
                        path,
                        size: meta.len(),
                        mtime: util::mtime_ms(&meta),
                        source: "server".into(),
                        group: ".".into(),
                    });
                }
            }
        }
    }

    out.sort_by(|a, b| {
        if a.source != b.source {
            return if a.source == "mcdr" {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
        group_before(a, b).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    out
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
            "craftdesk-configs-{tag}-{}-{stamp}",
            std::process::id()
        ))
    }

    fn layout_for(root: &Path) -> ServerLayout {
        let core = root.join("server");
        let mcdr_config = root.join("config");
        let server_config = core.join("config");
        ServerLayout {
            root: root.to_path_buf(),
            core: core.clone(),
            core_rel: "server".into(),
            is_mcdr: true,
            mcdr_start_command: None,
            mcdr_plugins_dir: Some(root.join("plugins")),
            mcdr_config_dir: Some(mcdr_config.clone()),
            mcdr_config_file: Some(root.join("config.yml")),
            mc_plugins_dir: None,
            mods_dir: None,
            config_dir: Some(server_config),
            server_properties: core.join("server.properties"),
            players_dir: core,
            is_proxy: false,
            proxy_config_file: None,
            configured_port: None,
        }
    }

    #[test]
    fn collects_text_configs_and_groups_them() {
        let root = temp_dir("walk");
        fs::create_dir_all(root.join("config").join("plugin_a")).unwrap();
        fs::create_dir_all(root.join("server").join("config")).unwrap();
        fs::create_dir_all(root.join("server").join("config").join("mods")).unwrap();
        fs::write(root.join("config.yml"), b"start_command: java\n").unwrap();
        fs::write(root.join("config").join("mcdr.yml"), b"a: 1\n").unwrap();
        fs::write(
            root.join("config").join("plugin_a").join("settings.json"),
            b"{}",
        )
        .unwrap();
        fs::write(root.join("config").join(".env"), b"KEY=1\n").unwrap();
        fs::write(
            root.join("server").join("config").join("mod.toml"),
            b"x = 1\n",
        )
        .unwrap();
        fs::write(
            root.join("server")
                .join("config")
                .join("mods")
                .join("mod.yml"),
            b"y: 2\n",
        )
        .unwrap();
        fs::write(
            root.join("server").join("config").join("backup.yml.bak"),
            b"z: 3\n",
        )
        .unwrap();
        // Excluded: non-text, server.properties and skipped dirs.
        fs::write(
            root.join("server").join("config").join("blob.jar"),
            b"jar",
        )
        .unwrap();
        fs::write(
            root.join("server").join("config").join("server.properties"),
            b"p=1\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("server").join("config").join("logs")).unwrap();
        fs::write(
            root.join("server")
                .join("config")
                .join("logs")
                .join("latest.log"),
            b"log",
        )
        .unwrap();
        fs::create_dir_all(root.join("config").join("__pycache__")).unwrap();
        fs::write(
            root.join("config")
                .join("__pycache__")
                .join("cached.yml"),
            b"n: 1\n",
        )
        .unwrap();

        let layout = layout_for(&root);
        let files = list_configs(&layout);
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();

        assert!(paths.contains(&"config.yml"));
        assert!(paths.contains(&"config/mcdr.yml"));
        assert!(paths.contains(&"config/plugin_a/settings.json"));
        // `.env` is not hidden-skipped, but a bare dotfile has no extension, so
        // it is not listed — same as `path.extname('.env')` returning "".
        assert!(!paths.contains(&"config/.env"));
        assert!(paths.contains(&"server/config/mod.toml"));
        assert!(paths.contains(&"server/config/mods/mod.yml"));
        assert!(paths.contains(&"server/config/backup.yml.bak"));
        assert!(!paths.iter().any(|path| path.ends_with("blob.jar")));
        assert!(!paths.iter().any(|path| path.ends_with("server.properties")));
        assert!(!paths.iter().any(|path| path.contains("__pycache__")));
        assert!(!paths.iter().any(|path| path.contains("/logs/")));

        // mcdr entries sort before server entries.
        let first_server = files.iter().position(|f| f.source == "server").unwrap();
        assert!(files[..first_server].iter().all(|f| f.source == "mcdr"));

        let mcdr_root = files
            .iter()
            .find(|f| f.path == "config/mcdr.yml")
            .unwrap();
        assert_eq!(mcdr_root.group, ".");
        let plugin_a = files
            .iter()
            .find(|f| f.path == "config/plugin_a/settings.json")
            .unwrap();
        assert_eq!(plugin_a.group, "plugin_a");
        assert_eq!(plugin_a.name, "settings.json");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn proxy_config_is_listed_but_secrets_are_not() {
        let root = temp_dir("proxy");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("velocity.toml"), b"bind = \"0.0.0.0:25565\"\n").unwrap();
        fs::write(root.join("forwarding.secret"), b"hunter2").unwrap();

        let mut layout = layout_for(&root);
        layout.is_mcdr = false;
        layout.mcdr_config_dir = None;
        layout.mcdr_config_file = None;
        layout.config_dir = None;
        layout.is_proxy = true;
        layout.proxy_config_file = Some(root.join("velocity.toml"));

        let files = list_configs(&layout);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "velocity.toml");
        assert_eq!(files[0].path, "velocity.toml");
        assert_eq!(files[0].source, "server");
        assert_eq!(files[0].group, ".");

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn missing_directories_produce_an_empty_list() {
        let root = temp_dir("empty");
        fs::create_dir_all(&root).unwrap();
        let mut layout = layout_for(&root);
        layout.mcdr_config_file = None;
        layout.mcdr_config_dir = None;
        layout.config_dir = None;
        assert!(list_configs(&layout).is_empty());
        let _ = fs::remove_dir_all(root);
    }
}
