//! Ported from src/main/plugins.ts
//!
//! Inventory of every extension attached to a server. Four kinds are kept
//! separate because they live in different directories and run in different
//! processes:
//!
//! * `mcdr`   — MCDReforged Python plugins (`.mcdr` / `.pyz` / `.py` / folder)
//! * `proxy`  — Velocity / BungeeCord plugins in `plugins/`
//! * `plugin` — Bukkit-family server plugins in `plugins/`
//! * `mod`    — Fabric / Forge / NeoForge jars in `mods/`
//!
//! Output matches `PluginInfo` in `src/shared/types.ts` (camelCase), plus
//! `missing` / `disabledDeps` convenience arrays and an optional `icon`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{json, Value};

use crate::extmeta::{
    parse_json, parse_mcdr_deps, pick_author, pick_localized, read_jar_meta, ExtMeta,
};
use crate::layout::{self, ServerLayout};
use crate::relations::{build_relations, DependentRef, ExtItem, RelationEdge};
use crate::util;
use crate::zip::ZipReader;

const MCDR_META_NAMES: [&str; 2] = ["mcdreforged.plugin.json", "mcdr.plugin.json"];

#[derive(Clone, Debug, Default)]
struct McdrMeta {
    id: String,
    name: String,
    version: String,
    author: String,
    description: String,
    dependencies: Vec<String>,
    ranges: HashMap<String, String>,
}

/// Full internal record. Kept separate from `relations::ExtItem` so relation
/// building stays independent of the UI schema.
#[derive(Clone, Debug, Default)]
struct PluginEntry {
    id: String,
    name: String,
    file: String,
    path: String,
    size: u64,
    enabled: bool,
    kind: String,
    version: String,
    author: String,
    description: String,
    dependencies: Vec<String>,
    group: String,
    loaders: Vec<String>,
    loader_mismatch: bool,
    depends: Vec<String>,
    soft_depends: Vec<String>,
    provides: Vec<String>,
    breaks: Vec<String>,
    ranges: HashMap<String, String>,
    broken: bool,
    side: String,
    requires: Vec<RelationEdge>,
    used_by: Vec<DependentRef>,
    icon: Option<String>,
    missing: Vec<String>,
    disabled_deps: Vec<String>,
}

impl PluginEntry {
    fn relation_item(&self) -> ExtItem {
        ExtItem {
            id: self.id.clone(),
            name: self.name.clone(),
            path: self.path.clone(),
            enabled: self.enabled,
            loader_mismatch: self.loader_mismatch,
            depends: self.depends.clone(),
            soft_depends: self.soft_depends.clone(),
            provides: self.provides.clone(),
            ranges: self.ranges.clone(),
            requires: Vec::new(),
            used_by: Vec::new(),
        }
    }
}

// ---------------------------------------------------------------- MCDR

fn parse_mcdr_meta(raw: &str) -> McdrMeta {
    let Some(j) = parse_json(raw) else {
        return McdrMeta::default();
    };
    let deps = parse_mcdr_deps(j.get("dependencies"));
    McdrMeta {
        id: j.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
        name: j
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        version: j
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        author: pick_author(j.get("author")),
        description: pick_localized(j.get("description")),
        dependencies: deps.hard,
        ranges: deps.ranges,
    }
}

fn py_field(body: &str, key: &str) -> String {
    let pattern = format!(
        r#"['"]{}['"]\s*:\s*['"]([^'"]*)['"]"#,
        regex::escape(key)
    );
    Regex::new(&pattern)
        .ok()
        .and_then(|re| re.captures(body))
        .map(|caps| caps[1].to_string())
        .unwrap_or_default()
}

/// Pull `PLUGIN_METADATA = {...}` out of a single-file `.py` plugin.
fn parse_py_metadata(text: &str) -> McdrMeta {
    let Ok(block_re) = Regex::new(r"(?s)PLUGIN_METADATA\s*=\s*\{.*?\n\}") else {
        return McdrMeta::default();
    };
    let Some(block) = block_re.find(text) else {
        return McdrMeta::default();
    };
    let body = block.as_str();

    let dependencies = Regex::new(r#"(?s)['"]dependencies['"]\s*:\s*\[(.*?)\]"#)
        .ok()
        .and_then(|re| re.captures(body))
        .and_then(|caps| {
            Regex::new(r#"['"]([^'"]+)['"]"#)
                .ok()
                .map(|item_re| {
                    item_re
                        .captures_iter(&caps[1])
                        .map(|cap| cap[1].to_string())
                        .filter(|dep| dep != "mcdreforged")
                        .collect::<Vec<_>>()
                })
        })
        .unwrap_or_default();

    McdrMeta {
        id: py_field(body, "id"),
        version: py_field(body, "version"),
        author: py_field(body, "author"),
        description: py_field(body, "description"),
        dependencies,
        ..McdrMeta::default()
    }
}

fn read_mcdr_pack_meta(file: &Path) -> McdrMeta {
    let Some(mut zip) = ZipReader::open(file) else {
        return McdrMeta::default();
    };
    for name in MCDR_META_NAMES {
        if let Some(raw) = zip.read(name) {
            return parse_mcdr_meta(&raw);
        }
    }
    // Some packs put the descriptor inside a top-level folder.
    let nested = zip.list().into_iter().find(|name| {
        MCDR_META_NAMES
            .iter()
            .any(|meta| name.ends_with(&format!("/{meta}")))
    });
    if let Some(nested) = nested {
        if let Some(raw) = zip.read(&nested) {
            return parse_mcdr_meta(&raw);
        }
    }
    McdrMeta::default()
}

fn read_mcdr_dir_meta(dir: &Path) -> McdrMeta {
    for name in MCDR_META_NAMES {
        if let Ok(bytes) = fs::read(dir.join(name)) {
            return parse_mcdr_meta(&util::read_text_lossy(&bytes));
        }
    }
    McdrMeta::default()
}

// ---------------------------------------------------------------- helpers

/// Case-insensitive removal of one trailing `.disabled`.
fn strip_disabled_suffix(name: &str) -> String {
    if let Some(suffix) = name.get(name.len().saturating_sub(9)..) {
        if suffix.eq_ignore_ascii_case(".disabled") {
            return name[..name.len() - 9].to_string();
        }
    }
    name.to_string()
}

fn strip_jar_suffix(name: &str) -> String {
    if let Some(suffix) = name.get(name.len().saturating_sub(4)..) {
        if suffix.eq_ignore_ascii_case(".jar") {
            return name[..name.len() - 4].to_string();
        }
    }
    name.to_string()
}

/// `QuickBackupM-v1.10.1.mcdr` → (`QuickBackupM`, `1.10.1`).
fn mcdr_name_parts(bare: &str) -> (String, Option<String>) {
    let Ok(re) = Regex::new(r"^(.*?)-v?(\d[\w.+-]*)$") else {
        return (bare.to_string(), None);
    };
    if let Some(caps) = re.captures(bare) {
        return (caps[1].trim().to_string(), Some(caps[2].to_string()));
    }
    let stem = match bare.rfind('.') {
        Some(index) if index > 0 => &bare[..index],
        _ => bare,
    };
    (stem.trim().to_string(), None)
}

fn is_inside(parent: &Path, child: &Path) -> bool {
    // Windows paths compare case-insensitively in the TypeScript original.
    let parent = util::normalize_path(parent)
        .to_string_lossy()
        .to_ascii_lowercase();
    let child = util::normalize_path(child)
        .to_string_lossy()
        .to_ascii_lowercase();
    if child == parent {
        return false;
    }
    child.starts_with(&format!("{parent}\\")) || child.starts_with(&format!("{parent}/"))
}

// ---------------------------------------------------------------- MCDR scan

fn scan_mcdr_plugins(layout: &ServerLayout, dir: &Path, group_rel: &str) -> Vec<PluginEntry> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().to_string();
        let full = entry.path();

        if file_type.is_dir() {
            if name.starts_with('.') || name == "__pycache__" {
                continue;
            }
            let disabled = name.ends_with(".disabled");
            let meta = read_mcdr_dir_meta(&full);
            if meta.id.is_empty() && meta.name.is_empty() {
                continue;
            }
            let size = fs::metadata(&full).map(|m| m.len()).unwrap_or(0);
            let display_name = if !meta.name.is_empty() {
                meta.name.clone()
            } else if !meta.id.is_empty() {
                meta.id.clone()
            } else {
                name.strip_suffix(".disabled").unwrap_or(&name).to_string()
            };
            out.push(PluginEntry {
                id: if !meta.id.is_empty() {
                    meta.id.clone()
                } else {
                    name.clone()
                },
                name: display_name,
                file: name.clone(),
                path: layout::to_root_rel(layout, &full),
                size,
                enabled: !disabled,
                kind: "mcdr".into(),
                version: meta.version,
                author: meta.author,
                description: meta.description,
                dependencies: meta.dependencies.clone(),
                group: group_rel.to_string(),
                loaders: vec!["mcdr".into()],
                side: "server".into(),
                depends: meta.dependencies,
                ranges: meta.ranges,
                ..PluginEntry::default()
            });
            continue;
        }

        if !file_type.is_file() {
            continue;
        }

        let lower = name.to_lowercase();
        let disabled = lower.ends_with(".disabled");
        let bare = if disabled {
            strip_disabled_suffix(&name)
        } else {
            name.clone()
        };
        let bare_lower = bare.to_lowercase();

        let is_pack = bare_lower.ends_with(".mcdr") || bare_lower.ends_with(".pyz");
        let is_single = bare_lower.ends_with(".py");
        if (!is_pack && !is_single) || bare_lower.starts_with("__") {
            continue;
        }

        let size = fs::metadata(&full).map(|m| m.len()).unwrap_or(0);
        let meta = if is_pack {
            read_mcdr_pack_meta(&full)
        } else {
            match fs::read(&full) {
                Ok(bytes) => parse_py_metadata(&util::read_text_lossy(&bytes)),
                Err(_) => McdrMeta::default(),
            }
        };

        let (fallback_name, version_from_name) = mcdr_name_parts(&bare);
        let display_name = if !meta.name.is_empty() {
            meta.name.clone()
        } else if !meta.id.is_empty() {
            meta.id.clone()
        } else {
            fallback_name
        };

        out.push(PluginEntry {
            id: meta.id.clone(),
            name: display_name,
            file: name.clone(),
            path: layout::to_root_rel(layout, &full),
            size,
            enabled: !disabled,
            kind: "mcdr".into(),
            version: if !meta.version.is_empty() {
                meta.version
            } else {
                version_from_name.unwrap_or_default()
            },
            author: meta.author,
            description: meta.description,
            dependencies: meta.dependencies.clone(),
            group: group_rel.to_string(),
            loaders: vec!["mcdr".into()],
            side: "server".into(),
            depends: meta.dependencies,
            ranges: meta.ranges,
            ..PluginEntry::default()
        });
    }

    out
}

// ---------------------------------------------------------------- jar scan

fn is_jar_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".jar") || lower.ends_with(".jar.disabled")
}

fn scan_jars(
    layout: &ServerLayout,
    dir: &Path,
    kind: &str,
    preferred_loaders: &[String],
) -> Vec<PluginEntry> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let group_rel = layout::to_root_rel(layout, dir);
    let mut out = Vec::new();

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_jar_file(&name) {
            continue;
        }

        let full = entry.path();
        let lower = name.to_lowercase();
        let disabled = lower.ends_with(".disabled");
        let base = if disabled {
            strip_disabled_suffix(&name)
        } else {
            name.clone()
        };
        let size = fs::metadata(&full).map(|m| m.len()).unwrap_or(0);
        let meta = read_jar_meta(&full, preferred_loaders);
        let display_name = if !meta.name.is_empty() {
            meta.name.clone()
        } else {
            strip_jar_suffix(&base)
        };

        let mut entry = plugin_from_meta(
            layout,
            &full,
            &name,
            &display_name,
            size,
            !disabled,
            kind,
            &group_rel,
            meta,
        );
        entry.icon = crate::extmeta::read_jar_icon(&full, &entry.id);
        out.push(entry);
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn plugin_from_meta(
    layout: &ServerLayout,
    full: &Path,
    file: &str,
    display_name: &str,
    size: u64,
    enabled: bool,
    kind: &str,
    group_rel: &str,
    meta: ExtMeta,
) -> PluginEntry {
    PluginEntry {
        id: meta.id,
        name: display_name.to_string(),
        file: file.to_string(),
        path: layout::to_root_rel(layout, full),
        size,
        enabled,
        kind: kind.to_string(),
        version: meta.version,
        author: meta.author,
        description: meta.description,
        dependencies: Vec::new(),
        group: group_rel.to_string(),
        loaders: meta.loaders,
        loader_mismatch: false,
        depends: meta.depends,
        soft_depends: meta.soft_depends,
        provides: meta.provides,
        breaks: meta.breaks,
        ranges: meta.ranges,
        broken: meta.broken,
        side: meta.side.as_str().to_string(),
        requires: Vec::new(),
        used_by: Vec::new(),
        icon: None,
        missing: Vec::new(),
        disabled_deps: Vec::new(),
    }
}

// ---------------------------------------------------------------- public API

/// Collect every extension on a server, compute relations, and serialize to
/// the `PluginInfo` shape (camelCase).
pub fn list_plugins(layout: &ServerLayout, server_kind: Option<&str>) -> Vec<Value> {
    let mut results: Vec<PluginEntry> = Vec::new();

    if let Some(dir) = &layout.mcdr_plugins_dir {
        let group_rel = layout::to_root_rel(layout, dir);
        results.extend(scan_mcdr_plugins(layout, dir, &group_rel));
    }

    let mod_loaders: Vec<String> = match server_kind {
        Some("fabric") => vec!["fabric".into()],
        Some("forge") => vec!["forge".into()],
        Some("neoforge") => vec!["neoforge".into(), "forge".into()],
        _ => Vec::new(),
    };

    if let Some(dir) = &layout.mc_plugins_dir {
        if layout.is_proxy {
            results.extend(scan_jars(
                layout,
                dir,
                "proxy",
                &["velocity".into(), "bungee".into(), "bukkit".into()],
            ));
        } else {
            results.extend(scan_jars(layout, dir, "plugin", &["bukkit".into()]));
        }
    }
    if let Some(dir) = &layout.mods_dir {
        results.extend(scan_jars(layout, dir, "mod", &mod_loaders));
    }

    // Loader matching: a Fabric jar dropped into a Forge server will never be
    // loaded, so its dependencies must not be treated as real requirements.
    if !mod_loaders.is_empty() {
        for item in &mut results {
            if item.kind != "mod" || item.loaders.is_empty() {
                continue;
            }
            item.loader_mismatch = !item
                .loaders
                .iter()
                .any(|loader| mod_loaders.iter().any(|want| want == loader));
        }
    }

    // Relations need the whole set: references cross directories and loaders.
    let mut relation_items: Vec<ExtItem> = results.iter().map(PluginEntry::relation_item).collect();
    build_relations(&mut relation_items);
    for (entry, item) in results.iter_mut().zip(relation_items.into_iter()) {
        entry.requires = item.requires;
        entry.used_by = item.used_by;

        let mut missing = Vec::new();
        let mut disabled = Vec::new();
        for edge in &entry.requires {
            if !edge.hard {
                continue;
            }
            match edge.state.as_str() {
                "missing" => {
                    if !missing.contains(&edge.id) {
                        missing.push(edge.id.clone());
                    }
                }
                "disabled" => {
                    if !disabled.contains(&edge.id) {
                        disabled.push(edge.id.clone());
                    }
                }
                _ => {}
            }
        }
        entry.missing = missing;
        entry.disabled_deps = disabled;
    }

    results.sort_by(|a, b| {
        let rank = |kind: &str| match kind {
            "mcdr" => 0,
            "proxy" => 1,
            "plugin" => 2,
            "mod" => 3,
            _ => 4,
        };
        let by_kind = rank(&a.kind).cmp(&rank(&b.kind));
        if by_kind != std::cmp::Ordering::Equal {
            return by_kind;
        }
        if a.enabled != b.enabled {
            return if a.enabled {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
        a.name.to_lowercase().cmp(&b.name.to_lowercase())
    });

    results.iter().map(entry_to_value).collect()
}

fn entry_to_value(entry: &PluginEntry) -> Value {
    let requires: Vec<Value> = entry
        .requires
        .iter()
        .map(|edge| {
            json!({
                "id": edge.id,
                "hard": edge.hard,
                "range": edge.range,
                "state": edge.state,
                "provider": edge.provider,
                "providerName": edge.provider_name,
            })
        })
        .collect();
    let used_by: Vec<Value> = entry
        .used_by
        .iter()
        .map(|used| {
            json!({
                "path": used.path,
                "name": used.name,
                "soft": used.soft,
            })
        })
        .collect();

    let mut value = json!({
        "id": entry.id,
        "name": entry.name,
        "file": entry.file,
        "path": entry.path,
        "size": entry.size,
        "enabled": entry.enabled,
        "kind": entry.kind,
        "version": entry.version,
        "author": entry.author,
        "description": entry.description,
        "dependencies": entry.dependencies,
        "group": entry.group,
        "loaders": entry.loaders,
        "loaderMismatch": entry.loader_mismatch,
        "depends": entry.depends,
        "softDepends": entry.soft_depends,
        "provides": entry.provides,
        "breaks": entry.breaks,
        "ranges": entry.ranges,
        "broken": entry.broken,
        "side": entry.side,
        "requires": requires,
        "usedBy": used_by,
        "missing": entry.missing,
        "disabledDeps": entry.disabled_deps,
    });
    if let (Value::Object(map), Some(icon)) = (&mut value, &entry.icon) {
        map.insert("icon".into(), json!(icon));
    }
    value
}

/// Resolve a client-supplied relative path and make sure it lives inside one of
/// the extension directories. This is the guard for delete/rename actions.
pub fn resolve_extension_file(layout: &ServerLayout, rel_path: &str) -> Result<PathBuf, String> {
    let root = layout.root.to_string_lossy();
    let full = util::safe_join(&root, rel_path).ok_or_else(|| "路径越界".to_string())?;

    let dirs = [
        layout.mcdr_plugins_dir.as_deref(),
        layout.mc_plugins_dir.as_deref(),
        layout.mods_dir.as_deref(),
    ];
    if !dirs
        .into_iter()
        .flatten()
        .any(|dir| is_inside(dir, &full))
    {
        return Err("只能删除插件与模组目录里的文件".to_string());
    }
    Ok(full)
}

/// Enable / disable an extension by renaming it to/from `*.disabled`.
pub fn toggle_plugin(root_dir: &str, rel_path: &str) -> Result<String, String> {
    let full = Path::new(root_dir).join(rel_path);
    let text = full.to_string_lossy();
    let disabled = text.to_lowercase().ends_with(".disabled");

    let target: PathBuf = if disabled {
        let mut stripped = text.to_string();
        stripped.truncate(stripped.len() - ".disabled".len());
        PathBuf::from(stripped)
    } else {
        let mut name = full.as_os_str().to_os_string();
        name.push(".disabled");
        PathBuf::from(name)
    };

    fs::rename(&full, &target).map_err(|err| err.to_string())?;
    Ok(util::to_rel(root_dir, &target))
}

fn absolutize(path: &str) -> PathBuf {
    let path = Path::new(path);
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    util::normalize_path(&full)
}

/// Batch enable / disable. Errors are collected per item instead of failing the
/// whole operation, so the UI can show exactly which files were skipped.
pub fn set_plugins_enabled(root_dir: &str, rel_paths: &[String], enabled: bool) -> Value {
    let root = absolutize(root_dir);
    let mut changed = 0usize;
    let mut errors: Vec<Value> = Vec::new();

    for rel_path in rel_paths {
        let full = util::normalize_path(&root.join(rel_path));
        if full != root && !full.starts_with(&root) {
            errors.push(json!({ "path": rel_path, "error": "路径不在服务器目录内" }));
            continue;
        }

        let text = full.to_string_lossy();
        let is_enabled = !text.to_lowercase().ends_with(".disabled");
        if is_enabled == enabled {
            continue;
        }

        let target: PathBuf = if enabled {
            let mut stripped = text.to_string();
            stripped.truncate(stripped.len() - ".disabled".len());
            PathBuf::from(stripped)
        } else {
            let mut name = full.as_os_str().to_os_string();
            name.push(".disabled");
            PathBuf::from(name)
        };

        match fs::rename(&full, &target) {
            Ok(()) => changed += 1,
            Err(err) => errors.push(json!({
                "path": rel_path,
                "error": err.to_string()
            })),
        }
    }

    json!({ "changed": changed, "errors": errors })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "craftdesk-plugins-{}-{}-{}-{}",
            std::process::id(),
            tag,
            stamp,
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::create_dir_all(root.join("plugins")).unwrap();
        root
    }

    fn write_zip(path: &Path, files: &[(&str, &str)]) {
        let mut writer = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in files {
            writer
                .start_file(
                    *name,
                    ::zip::write::SimpleFileOptions::default()
                        .compression_method(::zip::CompressionMethod::Stored),
                )
                .unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        let bytes = writer.finish().unwrap().into_inner();
        fs::write(path, bytes).unwrap();
    }

    fn layout_for(root: &Path) -> ServerLayout {
        ServerLayout {
            root: root.to_path_buf(),
            core: root.to_path_buf(),
            core_rel: String::new(),
            is_mcdr: true,
            mcdr_start_command: None,
            mcdr_plugins_dir: Some(root.join("mcdr_plugins")),
            mcdr_config_dir: None,
            mcdr_config_file: None,
            mc_plugins_dir: Some(root.join("plugins")),
            mods_dir: Some(root.join("mods")),
            config_dir: None,
            server_properties: root.join("server.properties"),
            players_dir: root.to_path_buf(),
            is_proxy: false,
            proxy_config_file: None,
            configured_port: None,
        }
    }

    fn find<'a>(items: &'a [Value], id: &str) -> &'a Value {
        items
            .iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(id))
            .unwrap_or_else(|| panic!("plugin {id} not found"))
    }

    fn edge_state(item: &Value, id: &str) -> String {
        item.get("requires")
            .and_then(Value::as_array)
            .and_then(|edges| {
                edges
                    .iter()
                    .find(|edge| edge.get("id").and_then(Value::as_str) == Some(id))
            })
            .and_then(|edge| edge.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    #[test]
    fn batch_toggle_respects_current_state_and_guards_paths() {
        let root = temp_root("batch");
        fs::write(root.join("mods/a.jar"), "a").unwrap();
        fs::write(root.join("mods/b.jar.disabled"), "b").unwrap();
        fs::write(root.join("mods/c.jar"), "c").unwrap();
        let root_str = root.to_string_lossy().to_string();

        let off = set_plugins_enabled(
            &root_str,
            &["mods/a.jar".into(), "mods/b.jar.disabled".into()],
            false,
        );
        assert_eq!(off.get("changed").and_then(Value::as_u64), Some(1));
        assert_eq!(
            off.get("errors").and_then(Value::as_array).map(Vec::len),
            Some(0)
        );
        assert!(root.join("mods/a.jar.disabled").exists());
        assert!(root.join("mods/b.jar.disabled").exists());

        let on = set_plugins_enabled(
            &root_str,
            &[
                "mods/a.jar.disabled".into(),
                "mods/b.jar.disabled".into(),
                "mods/c.jar".into(),
            ],
            true,
        );
        assert_eq!(on.get("changed").and_then(Value::as_u64), Some(2));
        assert!(root.join("mods/a.jar").exists());
        assert!(root.join("mods/b.jar").exists());
        assert!(root.join("mods/c.jar").exists());

        let bad = set_plugins_enabled(&root_str, &["../outside.jar".into()], false);
        assert_eq!(bad.get("changed").and_then(Value::as_u64), Some(0));
        assert_eq!(
            bad.get("errors").and_then(Value::as_array).map(Vec::len),
            Some(1)
        );

        let missing = set_plugins_enabled(&root_str, &["mods/nope.jar".into()], false);
        assert_eq!(
            missing.get("errors").and_then(Value::as_array).map(Vec::len),
            Some(1)
        );

        let renamed = toggle_plugin(&root_str, "mods/c.jar").unwrap();
        assert_eq!(renamed, "mods/c.jar.disabled");
        assert!(root.join("mods/c.jar.disabled").exists());
        let renamed = toggle_plugin(&root_str, "mods/c.jar.disabled").unwrap();
        assert_eq!(renamed, "mods/c.jar");
        assert!(root.join("mods/c.jar").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn list_plugins_reports_kinds_sides_and_relations() {
        let root = temp_root("list");

        write_zip(
            &root.join("mods/example.jar"),
            &[(
                "fabric.mod.json",
                r#"{"id":"example","name":"Example","version":"1","environment":"client","depends":{"minecraft":"*","fabric-api":"*"}}"#,
            )],
        );
        write_zip(
            &root.join("mods/fabric-api.jar"),
            &[(
                "fabric.mod.json",
                r#"{"id":"fabric-api","name":"Fabric API","version":"1"}"#,
            )],
        );
        write_zip(
            &root.join("mods/lonely.jar"),
            &[(
                "fabric.mod.json",
                r#"{"id":"lonely","name":"Lonely","version":"1","depends":{"nowhere":"*"}}"#,
            )],
        );
        write_zip(
            &root.join("mods/offlib.jar.disabled"),
            &[(
                "fabric.mod.json",
                r#"{"id":"offlib","name":"Off Lib","version":"1"}"#,
            )],
        );
        write_zip(
            &root.join("mods/consumer.jar"),
            &[(
                "fabric.mod.json",
                r#"{"id":"consumer","name":"Consumer","version":"1","depends":{"offlib":"*"}}"#,
            )],
        );
        write_zip(
            &root.join("plugins/MyPlugin.jar"),
            &[("plugin.yml", "name: MyPlugin\nversion: 1.2.3\ndepend: [Vault]\n")],
        );

        // Directory-style MCDR plugin.
        let mcdr_dir = root.join("mcdr_plugins/QuickBackupM");
        fs::create_dir_all(&mcdr_dir).unwrap();
        fs::write(
            mcdr_dir.join("mcdreforged.plugin.json"),
            r#"{"id":"quick_backup_multi","name":"QuickBackupM","version":"1.0","dependencies":{"mcdreforged":">=2.0"}}"#,
        )
        .unwrap();

        let layout = layout_for(&root);
        let items = list_plugins(&layout, Some("fabric"));
        assert_eq!(items.len(), 7);

        let example = find(&items, "example");
        assert_eq!(example.get("kind").and_then(Value::as_str), Some("mod"));
        assert_eq!(example.get("side").and_then(Value::as_str), Some("client"));
        assert_eq!(edge_state(example, "minecraft"), "platform");
        assert_eq!(edge_state(example, "fabric-api"), "ok");

        let lonely = find(&items, "lonely");
        assert_eq!(edge_state(lonely, "nowhere"), "missing");
        assert!(lonely
            .get("missing")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().any(|id| id == "nowhere"))
            .unwrap_or(false));

        let consumer = find(&items, "consumer");
        assert_eq!(edge_state(consumer, "offlib"), "disabled");
        assert!(consumer
            .get("disabledDeps")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().any(|id| id == "offlib"))
            .unwrap_or(false));

        let offlib = find(&items, "offlib");
        assert_eq!(offlib.get("enabled").and_then(Value::as_bool), Some(false));

        let plugin = find(&items, "MyPlugin");
        assert_eq!(plugin.get("kind").and_then(Value::as_str), Some("plugin"));
        assert_eq!(plugin.get("side").and_then(Value::as_str), Some("server"));
        assert_eq!(edge_state(plugin, "Vault"), "missing");

        let mcdr = find(&items, "quick_backup_multi");
        assert_eq!(mcdr.get("kind").and_then(Value::as_str), Some("mcdr"));
        assert_eq!(mcdr.get("side").and_then(Value::as_str), Some("server"));

        // Same plugins directory seen through a proxy is configured as `proxy`.
        let mut proxy_layout = layout.clone();
        proxy_layout.is_proxy = true;
        let proxy_items = list_plugins(&proxy_layout, None);
        let proxy_plugin = find(&proxy_items, "MyPlugin");
        assert_eq!(
            proxy_plugin.get("kind").and_then(Value::as_str),
            Some("proxy")
        );
        // ...and then every mod is loader-mismatched (no loader wanted).
        let proxy_consumer = find(&proxy_items, "consumer");
        assert_eq!(
            proxy_consumer.get("loaderMismatch").and_then(Value::as_bool),
            Some(false),
            "with no preferred loader, mismatch is never flagged"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resolve_extension_file_only_accepts_extension_dirs() {
        let root = temp_root("guard");
        let layout = layout_for(&root);
        assert!(resolve_extension_file(&layout, "mods/example.jar").is_ok());
        assert!(resolve_extension_file(&layout, "server.properties").is_err());
        assert!(resolve_extension_file(&layout, "../outside.jar").is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
