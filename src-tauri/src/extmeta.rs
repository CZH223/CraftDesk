//! Ported from src/main/extmeta.ts
//!
//! Figure out "what is this extension" and "what does it need" from the five
//! descriptor flavours:
//!
//! | Loader   | File                       | Dependency shape                       |
//! |----------|----------------------------|----------------------------------------|
//! | Fabric   | `fabric.mod.json`          | `depends` / `recommends` / `provides`  |
//! | Forge    | `META-INF/mods.toml`       | `[[dependencies.<id>]]` + `mandatory`  |
//! | Bukkit   | `plugin.yml`               | `depend` / `softdepend` / `loadbefore` |
//! | Bungee   | `bungee.yml`               | `depends` / `softDepends`              |
//! | Velocity | `velocity-plugin.json`     | `dependencies: [{id, optional}]`       |
//! | MCDR     | `mcdreforged.plugin.json`  | `dependencies: {id: range}`            |
//!
//! Real-world descriptor files are not always strict JSON: some start with a
//! UTF-8 BOM and some contain raw newlines inside string literals. Both are
//! accepted by the loaders themselves, so [`parse_json`] retries with control
//! characters escaped instead of giving up.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use regex::Regex;
use serde_json::Value;

use crate::zip::{parse_simple_yaml, yaml_list, ZipReader};

/// Where an extension has an effect. Only Fabric declares this explicitly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModSide {
    Both,
    Client,
    Server,
    #[default]
    Unknown,
}

impl ModSide {
    pub fn as_str(self) -> &'static str {
        match self {
            ModSide::Both => "both",
            ModSide::Client => "client",
            ModSide::Server => "server",
            ModSide::Unknown => "unknown",
        }
    }
}

/// Everything read out of a jar's descriptor.
#[derive(Clone, Debug, Default)]
pub struct ExtMeta {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    /// Hard dependencies: the extension will not load without them.
    pub depends: Vec<String>,
    /// Soft dependencies: nice to have, not required.
    pub soft_depends: Vec<String>,
    /// Other ids this jar provides (Fabric `provides`, nested jar mods).
    pub provides: Vec<String>,
    /// Explicitly incompatible ids.
    pub breaks: Vec<String>,
    /// Version requirements, for display only.
    pub ranges: HashMap<String, String>,
    pub side: ModSide,
    /// Descriptor files found inside the jar (a mixed jar may have several).
    pub loaders: Vec<String>,
    /// The file itself could not be read (bad/truncated ZIP), as opposed to a
    /// valid jar that simply has no descriptor.
    pub broken: bool,
}

pub fn empty_meta() -> ExtMeta {
    ExtMeta::default()
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn field_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// Tolerant JSON parsing: strips one leading BOM, then retries with raw control
/// characters inside strings escaped.
pub fn parse_json(text: &str) -> Option<Value> {
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    if let Ok(value) = serde_json::from_str::<Value>(clean) {
        return Some(value);
    }
    serde_json::from_str::<Value>(&escape_control_chars(clean)).ok()
}

fn escape_control_chars(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;

    for ch in text.chars() {
        if in_string {
            if escaped {
                out.push(ch);
                escaped = false;
                continue;
            }
            if ch == '\\' {
                out.push(ch);
                escaped = true;
                continue;
            }
            if ch == '"' {
                out.push(ch);
                in_string = false;
                continue;
            }
            if (ch as u32) < 0x20 {
                match ch {
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    '\u{8}' => out.push_str("\\b"),
                    '\u{c}' => out.push_str("\\f"),
                    other => out.push_str(&format!("\\u{:04x}", other as u32)),
                }
                continue;
            }
            out.push(ch);
            continue;
        }
        if ch == '"' {
            in_string = true;
        }
        out.push(ch);
    }

    out
}

/// `description` may be an object keyed by locale; prefer Chinese, then English.
pub fn pick_localized(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(map)) => {
            for key in ["zh_cn", "zh_CN", "zh", "en_us", "en_US", "en"] {
                if let Some(Value::String(s)) = map.get(key) {
                    if !s.trim().is_empty() {
                        return s.clone();
                    }
                }
            }
            for value in map.values() {
                if let Value::String(s) = value {
                    if !s.trim().is_empty() {
                        return s.clone();
                    }
                }
            }
            String::new()
        }
        Some(_) => String::new(),
    }
}

/// Authors can be a string, an array of strings, or an array of `{name}` objects.
pub fn pick_author(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(s) => s.clone(),
                Value::Object(map) => map
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                _ => String::new(),
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        _ => String::new(),
    }
}

struct Dependencies {
    ids: Vec<String>,
    ranges: HashMap<String, String>,
}

/// Dependency declarations come either as `{id: range}` or `["id"]`.
fn read_depends(value: Option<&Value>) -> Dependencies {
    let mut ids = Vec::new();
    let mut ranges = HashMap::new();

    match value {
        Some(Value::Array(items)) => {
            for item in items {
                if let Value::String(s) = item {
                    let s = s.trim();
                    if !s.is_empty() {
                        ids.push(s.to_string());
                    }
                }
            }
        }
        Some(Value::Object(map)) => {
            for (key, value) in map {
                ids.push(key.clone());
                if let Value::String(s) = value {
                    let s = s.trim();
                    if !s.is_empty() {
                        ranges.insert(key.clone(), s.to_string());
                    }
                }
            }
        }
        _ => {}
    }

    Dependencies { ids, ranges }
}

fn dedupe(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| seen.insert(value.clone()))
        .collect()
}

/// Fabric: `fabric.mod.json`.
pub fn parse_fabric_meta(json: &str) -> Option<ExtMeta> {
    let j = parse_json(json)?;
    if !truthy(&j) {
        return None;
    }

    let mut meta = empty_meta();
    meta.id = field_str(&j, "id").unwrap_or("").to_string();
    let name = field_str(&j, "name").unwrap_or("");
    meta.name = if name.is_empty() {
        meta.id.clone()
    } else {
        name.to_string()
    };
    meta.version = field_str(&j, "version").unwrap_or("").to_string();
    meta.author = pick_author(j.get("authors"));
    meta.description = pick_localized(j.get("description"));

    let hard = read_depends(j.get("depends"));
    let recommended = read_depends(j.get("recommends"));
    let suggested = read_depends(j.get("suggests"));

    meta.depends = hard.ids.clone();
    meta.soft_depends = recommended
        .ids
        .iter()
        .chain(suggested.ids.iter())
        .filter(|id| !hard.ids.contains(id))
        .cloned()
        .collect();

    let mut ranges = hard.ranges;
    ranges.extend(recommended.ranges);
    meta.ranges = ranges;

    let env = field_str(&j, "environment")
        .unwrap_or("")
        .trim()
        .to_lowercase();
    meta.side = match env.as_str() {
        "client" => ModSide::Client,
        "server" => ModSide::Server,
        _ => ModSide::Both,
    };

    meta.provides = read_depends(j.get("provides")).ids;
    meta.breaks = read_depends(j.get("breaks"))
        .ids
        .into_iter()
        .chain(read_depends(j.get("conflicts")).ids)
        .collect();

    Some(meta)
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

/// Forge / NeoForge: only `[[mods]]` and `[[dependencies.<id>]]` matter.
pub fn parse_mods_toml(text: &str) -> ExtMeta {
    let mut meta = empty_meta();
    let mut section = String::new();

    let mut values: HashMap<String, String> = HashMap::new();
    let mut deps: Vec<(String, bool, String)> = Vec::new();
    let mut current: Option<(String, bool, String)> = None;

    let Ok(inline_comment) = Regex::new(r"\s+#.*$") else {
        return meta;
    };
    let Ok(header_re) = Regex::new(r"^\[\[(.+?)\]\]$") else {
        return meta;
    };
    let Ok(section_re) = Regex::new(r"^\[.+?\]$") else {
        return meta;
    };
    let Ok(kv_re) = Regex::new(r"^([A-Za-z_][\w.]*)\s*=\s*(.*)$") else {
        return meta;
    };

    for raw_line in text.lines() {
        let line = inline_comment.replace(raw_line, "");
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if let Some(caps) = header_re.captures(line) {
            if let Some(dep) = current.take() {
                deps.push(dep);
            }
            let name = caps[1].trim();
            if name.starts_with("dependencies.") {
                current = Some((String::new(), true, String::new()));
            } else {
                current = None;
            }
            section = name.to_string();
            continue;
        }
        if section_re.is_match(line) {
            // A regular section ends any dependency block.
            if let Some(dep) = current.take() {
                deps.push(dep);
            }
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }

        let Some(kv) = kv_re.captures(line) else {
            continue;
        };
        let key = &kv[1];
        let value = unquote(&kv[2]);

        if let Some(dep) = current.as_mut() {
            match key {
                "modId" => dep.0 = value,
                "mandatory" => dep.1 = value != "false",
                "versionRange" => dep.2 = value,
                _ => {}
            }
            continue;
        }

        if section == "mods" || section.starts_with("mods.") {
            let slot = match key {
                "modId" => Some("modId"),
                "displayName" => Some("displayName"),
                "version" => Some("version"),
                "description" => Some("description"),
                "authors" => Some("authors"),
                _ => None,
            };
            if let Some(slot) = slot {
                if values.get(slot).map_or(true, |v| v.is_empty()) {
                    values.insert(slot.to_string(), value);
                }
            }
        }
    }
    if let Some(dep) = current.take() {
        deps.push(dep);
    }

    meta.id = values.get("modId").cloned().unwrap_or_default();
    meta.name = values
        .get("displayName")
        .filter(|v| !v.is_empty())
        .cloned()
        .or_else(|| values.get("modId").cloned())
        .unwrap_or_default();
    meta.version = values.get("version").cloned().unwrap_or_default();
    meta.author = values.get("authors").cloned().unwrap_or_default();
    meta.description = values.get("description").cloned().unwrap_or_default();

    for (id, mandatory, range) in deps {
        if id.is_empty() {
            continue;
        }
        if mandatory {
            meta.depends.push(id.clone());
            if !range.is_empty() {
                meta.ranges.insert(id, range);
            }
        } else {
            meta.soft_depends.push(id);
        }
    }

    meta
}

fn scalar_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// Old Forge metadata: `mcmod.info`.
pub fn parse_mcmod_info(json: &str) -> Option<ExtMeta> {
    let j = parse_json(json)?;
    if !truthy(&j) {
        return None;
    }
    let first = match &j {
        Value::Array(items) => items.first(),
        _ => j
            .get("modList")
            .and_then(Value::as_array)
            .and_then(|items| items.first()),
    }?;

    let mut meta = empty_meta();
    let Value::Object(obj) = first else {
        // A truthy but non-object entry yields an empty descriptor.
        return Some(meta);
    };

    let mod_id = scalar_string(obj.get("modid"));
    meta.id = mod_id.clone();
    meta.name = match obj.get("name") {
        Some(Value::Null) | None => mod_id,
        Some(value) => scalar_string(Some(value)),
    };
    meta.version = scalar_string(obj.get("version"));
    meta.author = {
        let author = pick_author(obj.get("authorList"));
        if author.is_empty() {
            scalar_string(obj.get("author"))
        } else {
            author
        }
    };
    meta.description = scalar_string(obj.get("description"));
    Some(meta)
}

fn yaml_value<'a>(map: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    map.get(key).map(String::as_str).filter(|s| !s.is_empty())
}

/// Bukkit / Paper: `plugin.yml` (also used for `paper-plugin.yml`, `bukkit.yml`).
pub fn parse_bukkit_meta(text: &str) -> ExtMeta {
    let y = parse_simple_yaml(text);
    let mut meta = empty_meta();
    // Server plugins are inherently server-side.
    meta.side = ModSide::Server;

    let id = yaml_value(&y, "name").or_else(|| yaml_value(&y, "id")).unwrap_or("");
    meta.id = id.to_string();
    meta.name = id.to_string();
    meta.version = y.get("version").cloned().unwrap_or_default();
    meta.author = yaml_value(&y, "authors")
        .or_else(|| yaml_value(&y, "author"))
        .unwrap_or("")
        .to_string();
    meta.description = y.get("description").cloned().unwrap_or_default();

    let soft = yaml_list(text, "softdepend");
    meta.depends = yaml_list(text, "depend")
        .into_iter()
        .filter(|id| !id.is_empty())
        .collect();
    meta.soft_depends = soft
        .into_iter()
        .chain(yaml_list(text, "loadbefore"))
        .filter(|id| !meta.depends.contains(id))
        .collect();
    meta.provides = yaml_list(text, "provides");

    meta
}

/// BungeeCord / Waterfall: `bungee.yml`.
pub fn parse_bungee_meta(text: &str) -> ExtMeta {
    let y = parse_simple_yaml(text);
    let mut meta = empty_meta();
    meta.side = ModSide::Server;
    meta.id = y.get("name").cloned().unwrap_or_default();
    meta.name = meta.id.clone();
    meta.version = y.get("version").cloned().unwrap_or_default();
    meta.author = y.get("author").cloned().unwrap_or_default();
    meta.description = y.get("description").cloned().unwrap_or_default();
    meta.depends = yaml_list(text, "depends");
    meta.soft_depends = yaml_list(text, "softDepends");
    meta
}

/// Velocity: `velocity-plugin.json`.
pub fn parse_velocity_meta(json: &str) -> Option<ExtMeta> {
    let j = parse_json(json)?;
    if !truthy(&j) {
        return None;
    }

    let mut meta = empty_meta();
    meta.id = field_str(&j, "id").unwrap_or("").to_string();
    let name = field_str(&j, "name").unwrap_or("");
    meta.name = if name.is_empty() {
        meta.id.clone()
    } else {
        name.to_string()
    };
    meta.version = field_str(&j, "version").unwrap_or("").to_string();
    meta.author = pick_author(j.get("authors"));
    meta.description = pick_localized(j.get("description"));
    meta.side = ModSide::Server;

    if let Some(Value::Array(deps)) = j.get("dependencies") {
        for dep in deps {
            let Some(id) = dep.get("id").and_then(Value::as_str) else {
                continue;
            };
            let optional = dep.get("optional").map(truthy).unwrap_or(false);
            if optional {
                meta.soft_depends.push(id.to_string());
            } else {
                meta.depends.push(id.to_string());
            }
        }
    }

    Some(meta)
}

pub struct McdrDeps {
    pub hard: Vec<String>,
    pub ranges: HashMap<String, String>,
}

/// MCDR: `dependencies` is either an array of ids or a `{id: requirement}` map.
pub fn parse_mcdr_deps(raw_deps: Option<&Value>) -> McdrDeps {
    let mut hard = Vec::new();
    let mut ranges = HashMap::new();

    match raw_deps {
        Some(Value::Array(items)) => {
            for item in items {
                if let Value::String(s) = item {
                    hard.push(s.clone());
                }
            }
        }
        Some(Value::Object(map)) => {
            for (key, value) in map {
                hard.push(key.clone());
                match value {
                    Value::String(s) => {
                        ranges.insert(key.clone(), s.clone());
                    }
                    Value::Object(obj) => {
                        if let Some(predicate) = obj.get("predicate").and_then(Value::as_str) {
                            ranges.insert(key.clone(), predicate.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    // MCDReforged itself is not a plugin; its version is managed separately.
    hard.retain(|id| id != "mcdreforged");

    McdrDeps { hard, ranges }
}

fn detect_loaders(zip: &ZipReader) -> Vec<String> {
    let names: HashSet<String> = zip.list().into_iter().map(|n| n.to_lowercase()).collect();
    let mut out = Vec::new();
    if names.contains("fabric.mod.json") {
        out.push("fabric".to_string());
    }
    if names.contains("meta-inf/neoforge.mods.toml") {
        out.push("neoforge".to_string());
    }
    if names.contains("meta-inf/mods.toml") {
        out.push("forge".to_string());
    }
    if names.contains("plugin.yml")
        || names.contains("paper-plugin.yml")
        || names.contains("bukkit.yml")
    {
        out.push("bukkit".to_string());
    }
    if names.contains("bungee.yml") {
        out.push("bungee".to_string());
    }
    if names.contains("velocity-plugin.json") {
        out.push("velocity".to_string());
    }
    out
}

fn finish(mut meta: ExtMeta, detected: &[String], fallback: &[&str]) -> ExtMeta {
    meta.loaders = if detected.is_empty() {
        fallback.iter().map(|s| s.to_string()).collect()
    } else {
        detected.to_vec()
    };
    meta
}

const DEFAULT_LOADER_ORDER: [&str; 6] =
    ["velocity", "bungee", "bukkit", "fabric", "forge", "neoforge"];

/// Read metadata from a jar.
///
/// `preferred_loaders` decides which descriptor wins for mixed jars; leave it
/// empty to use the default (proxy first, then Bukkit, Fabric, Forge).
pub fn read_jar_meta(jar_path: &Path, preferred_loaders: &[String]) -> ExtMeta {
    let Some(mut zip) = ZipReader::open(jar_path) else {
        return ExtMeta {
            broken: true,
            ..empty_meta()
        };
    };

    if zip.list().is_empty() {
        // No central-directory entries: the download was likely truncated.
        return ExtMeta {
            broken: true,
            ..empty_meta()
        };
    }

    let detected = detect_loaders(&zip);
    let order: Vec<String> = if preferred_loaders.is_empty() {
        DEFAULT_LOADER_ORDER.iter().map(|s| s.to_string()).collect()
    } else {
        dedupe(preferred_loaders.to_vec())
    };
    let mut tried_mods_toml = false;

    for loader in &order {
        match loader.as_str() {
            "velocity" => {
                if let Some(text) = zip.read("velocity-plugin.json") {
                    if let Some(meta) = parse_velocity_meta(&text) {
                        return finish(meta, &detected, &["velocity"]);
                    }
                }
            }
            "bungee" | "bukkit" => {
                let files: &[&str] = if loader == "bungee" {
                    &["bungee.yml", "plugin.yml", "paper-plugin.yml", "bukkit.yml"]
                } else {
                    &["plugin.yml", "paper-plugin.yml", "bukkit.yml", "bungee.yml"]
                };
                for file in files {
                    if let Some(text) = zip.read(file) {
                        let meta = parse_bukkit_meta(&text);
                        return finish(meta, &detected, &[loader.as_str()]);
                    }
                }
            }
            "fabric" => {
                if let Some(text) = zip.read("fabric.mod.json") {
                    if let Some(mut meta) = parse_fabric_meta(&text) {
                        // Fabric API bundles dozens of small mods under
                        // META-INF/jars; every inner id counts as provided.
                        let mut nested = nested_ids(&mut zip, "META-INF/jars/");
                        meta.provides.append(&mut nested);
                        meta.provides = dedupe(meta.provides);
                        return finish(meta, &detected, &["fabric"]);
                    }
                }
            }
            "forge" | "neoforge" => {
                if !tried_mods_toml {
                    tried_mods_toml = true;
                    let files: &[&str] = if loader == "neoforge" {
                        &["META-INF/neoforge.mods.toml", "META-INF/mods.toml"]
                    } else {
                        &["META-INF/mods.toml", "META-INF/neoforge.mods.toml"]
                    };
                    for file in files {
                        if let Some(text) = zip.read(file) {
                            let mut meta = parse_mods_toml(&text);
                            meta.loaders = if detected.is_empty() {
                                vec![if file.to_lowercase().contains("neoforge") {
                                    "neoforge".to_string()
                                } else {
                                    "forge".to_string()
                                }]
                            } else {
                                detected.clone()
                            };
                            let mut nested = jar_jar_ids(&mut zip);
                            meta.provides.append(&mut nested);
                            meta.provides = dedupe(meta.provides);
                            return meta;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Legacy Forge metadata, but do not use it when a Fabric/proxy server is
    // asking for metadata.
    let want_legacy = preferred_loaders.is_empty()
        || preferred_loaders
            .iter()
            .any(|l| l == "forge" || l == "neoforge");
    if want_legacy {
        if let Some(text) = zip.read("mcmod.info") {
            if let Some(meta) = parse_mcmod_info(&text) {
                return finish(meta, &detected, &["forge"]);
            }
        }
    }

    let mut meta = empty_meta();
    meta.loaders = detected;
    meta
}

/// Read `META-INF/jars/*.jar`, returning each inner mod's id and provides.
fn nested_ids(zip: &mut ZipReader, prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    for name in zip.list() {
        if !name.starts_with(prefix) || !name.to_lowercase().ends_with(".jar") {
            continue;
        }
        let Some(buf) = zip.read_buffer(&name, 4 * 1024 * 1024) else {
            continue;
        };
        let Some(mut inner) = ZipReader::open_buffer(buf) else {
            continue;
        };
        let Some(json) = inner.read_with_limit("fabric.mod.json", 256 * 1024) else {
            continue;
        };
        if let Some(meta) = parse_fabric_meta(&json) {
            if !meta.id.is_empty() {
                out.push(meta.id);
                out.extend(meta.provides);
            }
        }
    }
    out
}

/// Forge / NeoForge JarJar: read nested mod ids listed in
/// `META-INF/jarjar/metadata.json`.
fn jar_jar_ids(zip: &mut ZipReader) -> Vec<String> {
    let Some(raw) = zip.read("META-INF/jarjar/metadata.json") else {
        return Vec::new();
    };
    // The original uses strict JSON here; keep that behaviour.
    let Ok(json) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let paths: Vec<String> = json
        .get("jars")
        .and_then(Value::as_array)
        .map(|jars| {
            jars.iter()
                .filter_map(|entry| entry.get("path").and_then(Value::as_str))
                .filter(|path| !path.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut out = Vec::new();
    for path in paths {
        let Some(buf) = zip.read_buffer(&path, 8 * 1024 * 1024) else {
            continue;
        };
        let Some(mut inner) = ZipReader::open_buffer(buf) else {
            continue;
        };
        for file in ["META-INF/neoforge.mods.toml", "META-INF/mods.toml"] {
            let Some(text) = inner.read_with_limit(file, 512 * 1024) else {
                continue;
            };
            let meta = parse_mods_toml(&text);
            if !meta.id.is_empty() {
                out.push(meta.id);
            }
            break;
        }
    }
    out
}

/// Read a mod/plugin icon from the jar and return it as a data URL.
///
/// Loaders disagree about where the icon lives: Fabric points at it from
/// `fabric.mod.json`, Forge uses `logoFile` in `mods.toml`, and plenty of
/// jars just ship `icon.png` at the root. Candidates are matched
/// case-insensitively because ZIP entry names are case-sensitive while
/// mod authors are not.
pub fn read_jar_icon(jar_path: &Path, id: &str) -> Option<String> {
    const MAX_ICON_BYTES: u64 = 128 * 1024;
    let mut zip = ZipReader::open(jar_path)?;
    let list = zip.list();
    let mut candidates: Vec<String> = Vec::new();

    for descriptor in ["fabric.mod.json", "quilt.mod.json"] {
        if let Some(text) = zip.read(descriptor) {
            if let Some(json) = parse_json(&text) {
                match json.get("icon") {
                    Some(Value::String(path)) => candidates.push(path.clone()),
                    Some(Value::Object(map)) => {
                        let mut best = map
                            .iter()
                            .filter_map(|(size, value)| {
                                value.as_str().map(|path| {
                                    (size.parse::<u32>().unwrap_or(0), path.to_string())
                                })
                            })
                            .collect::<Vec<_>>();
                        best.sort_by_key(|(size, _)| *size);
                        candidates.extend(best.into_iter().map(|(_, path)| path));
                    }
                    _ => {}
                }
            }
        }
    }

    if let Ok(re) = Regex::new(r#"(?i)logoFile\s*=\s*["']([^"']+)["']"#) {
        for descriptor in ["META-INF/mods.toml", "META-INF/neoforge.mods.toml"] {
            if let Some(text) = zip.read(descriptor) {
                candidates.extend(re.captures_iter(&text).map(|cap| cap[1].to_string()));
            }
        }
    }

    let id = id.trim().to_ascii_lowercase();
    for name in ["icon.png", "logo.png", "pack.png"] {
        candidates.push(name.into());
    }
    if !id.is_empty() {
        for name in ["icon.png", "logo.png", "icon.jpg", "logo.jpg", "icon.webp"] {
            candidates.push(format!("assets/{id}/{name}"));
        }
    }

    for candidate in candidates {
        let want = candidate
            .trim_start_matches(|c| c == '/' || c == '\\')
            .replace('\\', "/");
        if want.is_empty() {
            continue;
        }
        let Some(actual) = list.iter().find(|name| name.eq_ignore_ascii_case(&want)) else {
            continue;
        };
        let lower = actual.to_ascii_lowercase();
        let mime = if lower.ends_with(".png") {
            "image/png"
        } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
            "image/jpeg"
        } else if lower.ends_with(".gif") {
            "image/gif"
        } else if lower.ends_with(".webp") {
            "image/webp"
        } else {
            continue;
        };
        let Some(bytes) = zip.read_buffer(actual, MAX_ICON_BYTES) else {
            continue;
        };
        if bytes.is_empty() {
            continue;
        }
        return Some(format!("data:{mime};base64,{}", BASE64.encode(bytes)));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir();
        dir.join(format!(
            "craftdesk-extmeta-{}-{}-{}.jar",
            std::process::id(),
            tag,
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ))
    }

    fn zip_bytes(files: &[(&str, &str, ::zip::CompressionMethod)]) -> Vec<u8> {
        let mut writer = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content, method) in files {
            let options = ::zip::write::SimpleFileOptions::default().compression_method(*method);
            writer.start_file(*name, options).unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn write_jar(path: &PathBuf, files: &[(&str, &str, ::zip::CompressionMethod)]) {
        let bytes = zip_bytes(files);
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn fabric_parses_descriptor_fields() {
        let meta = parse_fabric_meta(
            r#"{
                "id":"architectury",
                "name":"Architectury",
                "version":"19.0.1",
                "authors":["shedaniel"],
                "description":{"zh_cn":"架构前置","en_us":"Architecture"},
                "depends":{"minecraft":"~1.21.11","fabricloader":">=0.15.4","fabric-api":">=0.127.0"},
                "recommends":{"cloth-config":"*"},
                "suggests":{"modmenu":"*"},
                "provides":["arch-api"],
                "breaks":{"optifabric":"<1.13.0"}
            }"#,
        )
        .unwrap();

        assert_eq!(meta.id, "architectury");
        assert_eq!(meta.version, "19.0.1");
        assert_eq!(meta.description, "架构前置");
        assert_eq!(meta.depends.len(), 3);
        assert_eq!(meta.soft_depends.len(), 2);
        assert!(!meta.soft_depends.contains(&"fabric-api".to_string()));
        assert_eq!(meta.ranges.get("fabric-api").map(String::as_str), Some(">=0.127.0"));
        assert!(meta.provides.contains(&"arch-api".to_string()));
        assert!(meta.breaks.contains(&"optifabric".to_string()));
        assert_eq!(meta.side, ModSide::Both);
    }

    #[test]
    fn mods_toml_separates_hard_and_optional() {
        let meta = parse_mods_toml(
            r#"
modLoader="javafml"
loaderVersion="[47,)"
license="MIT"

[[mods]]
modId="examplemod"
version="2.1.0"
displayName="Example Mod"
authors="someone"
description='''一个例子'''

[[dependencies.examplemod]]
    modId="minecraft"
    mandatory=true
    versionRange="[1.20.1,1.21)"

[[dependencies.examplemod]]
    modId="forge"
    mandatory=true
    versionRange="[47,)"

[[dependencies.examplemod]]
    modId="curios"
    mandatory=false
    versionRange="[5.2,)"
"#,
        );
        assert_eq!(meta.id, "examplemod");
        assert_eq!(meta.name, "Example Mod");
        assert_eq!(meta.version, "2.1.0");
        assert_eq!(meta.depends, vec!["minecraft", "forge"]);
        assert!(meta.soft_depends.contains(&"curios".to_string()));
        assert_eq!(
            meta.ranges.get("minecraft").map(String::as_str),
            Some("[1.20.1,1.21)")
        );
        assert_ne!(meta.id, "minecraft");
        assert_eq!(meta.side, ModSide::Unknown);
    }

    #[test]
    fn bukkit_bungee_velocity_and_mcdr() {
        let bukkit = parse_bukkit_meta(
            "name: MyPlugin\nversion: 1.2.3\nauthor: someone\ndepend: [Vault, PlaceholderAPI]\nsoftdepend:\n  - LuckPerms\nloadbefore: [ProtocolLib]\nprovides: [MyPluginAPI]\n",
        );
        assert_eq!(bukkit.depends, vec!["Vault", "PlaceholderAPI"]);
        assert_eq!(bukkit.soft_depends.len(), 2);
        assert!(bukkit.provides.contains(&"MyPluginAPI".to_string()));
        assert_eq!(bukkit.side, ModSide::Server);

        let bungee = parse_bungee_meta(
            "name: MyBungee\nmain: com.example.Main\nversion: 1.0\ndepends: [BungeeTabListPlus]\nsoftDepends: [LuckPerms]\n",
        );
        assert_eq!(bungee.depends[0], "BungeeTabListPlus");
        assert_eq!(bungee.soft_depends[0], "LuckPerms");

        let velocity = parse_velocity_meta(
            r#"{"id":"myproxy","name":"MyProxy","version":"1.0","authors":["someone"],"dependencies":[{"id":"velocity","optional":false},{"id":"luckperms","optional":true}]}"#,
        )
        .unwrap();
        assert_eq!(velocity.depends[0], "velocity");
        assert_eq!(velocity.soft_depends[0], "luckperms");
        assert_eq!(velocity.side, ModSide::Server);

        let raw = serde_json::json!({
            "mcdreforged": ">=2.0.0",
            "minecraft_data_api": ">=1.4.0",
            "player_list": { "predicate": ">=1.0" }
        });
        let deps = parse_mcdr_deps(Some(&raw));
        assert!(!deps.hard.contains(&"mcdreforged".to_string()));
        assert_eq!(deps.ranges.get("player_list").map(String::as_str), Some(">=1.0"));
    }

    #[test]
    fn bom_and_raw_control_characters_are_tolerated() {
        let bom = format!(
            "{}{}",
            '\u{feff}',
            r#"{"id":"bommod","version":"1.0","depends":{"minecraft":"*"}}"#
        );
        let meta = parse_fabric_meta(&bom).unwrap();
        assert_eq!(meta.id, "bommod");

        let raw = "{\"id\":\"rawmod\",\"version\":\"1.0\",\"description\":\"第一行\n第二行\",\"depends\":{\"fabric-api\":\"*\"}}";
        let meta = parse_fabric_meta(raw).unwrap();
        assert_eq!(meta.id, "rawmod");
        assert_eq!(meta.depends[0], "fabric-api");

        assert!(parse_fabric_meta("{\"id\": ").is_none());
    }

    #[test]
    fn nested_jars_contribute_provided_ids() {
        let inner = zip_bytes(&[(
            "fabric.mod.json",
            r#"{"id":"fabric-api-base","version":"1.0","provides":["base-api"]}"#,
            ::zip::CompressionMethod::Deflated,
        )]);
        let mut writer = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "fabric.mod.json",
                ::zip::write::SimpleFileOptions::default()
                    .compression_method(::zip::CompressionMethod::Deflated),
            )
            .unwrap();
        writer
            .write_all(r#"{"id":"fabric-api","version":"1.0","depends":{"minecraft":"*"}}"#.as_bytes())
            .unwrap();
        writer
            .start_file(
                "META-INF/jars/base.jar",
                ::zip::write::SimpleFileOptions::default()
                    .compression_method(::zip::CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(&inner).unwrap();
        let outer = writer.finish().unwrap().into_inner();

        let path = temp_path("nested");
        std::fs::write(&path, outer).unwrap();
        let meta = read_jar_meta(&path, &[]);
        let _ = std::fs::remove_file(&path);

        assert!(!meta.broken);
        assert_eq!(meta.id, "fabric-api");
        assert!(meta.provides.contains(&"fabric-api-base".to_string()));
        assert!(meta.provides.contains(&"base-api".to_string()));
        assert_eq!(meta.loaders, vec!["fabric"]);
    }

    #[test]
    fn broken_files_are_flagged() {
        let path = temp_path("broken");
        std::fs::write(&path, "this is not a jar at all").unwrap();
        let meta = read_jar_meta(&path, &[]);
        let _ = std::fs::remove_file(&path);
        assert!(meta.broken);

        let path = temp_path("truncated");
        let mut bytes = b"PK".to_vec();
        bytes.extend(std::iter::repeat_n(7u8, 200));
        std::fs::write(&path, bytes).unwrap();
        let meta = read_jar_meta(&path, &[]);
        let _ = std::fs::remove_file(&path);
        assert!(meta.broken);
    }

    #[test]
    fn preferred_loader_selects_the_right_descriptor() {
        let path = temp_path("dual");
        write_jar(
            &path,
            &[
                (
                    "fabric.mod.json",
                    r#"{"id":"dual-fabric","version":"1","depends":{"fabric-api":"*"}}"#,
                    ::zip::CompressionMethod::Stored,
                ),
                (
                    "META-INF/mods.toml",
                    "[[mods]]\nmodId=\"dual-forge\"\nversion=\"1\"\n[[dependencies.dual-forge]]\nmodId=\"forge\"\nmandatory=true\n",
                    ::zip::CompressionMethod::Stored,
                ),
            ],
        );

        let fabric = read_jar_meta(&path, &["fabric".to_string()]);
        assert_eq!(fabric.id, "dual-fabric");
        let forge = read_jar_meta(&path, &["forge".to_string()]);
        assert_eq!(forge.id, "dual-forge");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reads_fabric_icon_as_data_url() {
        let path = temp_path("icon");
        write_jar(
            &path,
            &[
                (
                    "fabric.mod.json",
                    r#"{"id":"demo","icon":"assets/demo/icon.png"}"#,
                    ::zip::CompressionMethod::Stored,
                ),
                (
                    "assets/demo/icon.png",
                    "fake-png",
                    ::zip::CompressionMethod::Stored,
                ),
            ],
        );
        let icon = read_jar_icon(&path, "demo").unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(icon.starts_with("data:image/png;base64,"));
        assert_eq!(icon, "data:image/png;base64,ZmFrZS1wbmc=");
    }

    #[test]
    fn icon_lookup_is_case_insensitive() {
        let path = temp_path("icon-case");
        write_jar(
            &path,
            &[(
                "ASSETS/Demo/Icon.PNG",
                "fake-png",
                ::zip::CompressionMethod::Stored,
            )],
        );
        let icon = read_jar_icon(&path, "demo").unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(icon.starts_with("data:image/png;base64,"));
    }
}
