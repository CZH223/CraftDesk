//! Detect an existing Minecraft server directory.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::layout::read_mcdr_config;
use crate::model::{is_content_dir_name, is_proxy_kind, ServerConfig};
use crate::properties;
use crate::proxy;
use crate::util;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedServer {
    pub dir: String,
    pub name: String,
    pub jars: Vec<String>,
    pub scripts: Vec<String>,
    pub kind: String,
    pub mc_version: String,
    pub suggested_jar: String,
    pub suggested_script: String,
    pub suggested_args: String,
    pub prefer_script: bool,
    pub core_dir: String,
    pub is_mcdr: bool,
    pub eula_accepted: bool,
    pub has_world: bool,
    pub port: Option<u16>,
    pub motd: Option<String>,
    pub size_bytes: u64,
}

pub fn classify_jar(file_name: &str) -> &'static str {
    let n = file_name.to_ascii_lowercase();
    if n.contains("velocity") {
        return "velocity";
    }
    if n.contains("waterfall") || n.contains("bungeecord") || n.contains("bungee") {
        return "unknown";
    }
    if n.contains("purpur") {
        return "purpur";
    }
    if n.contains("paper") {
        return "paper";
    }
    if n.contains("spigot") {
        return "spigot";
    }
    if n.contains("craftbukkit") || n.contains("bukkit") {
        return "bukkit";
    }
    if n.contains("neoforge") {
        return "neoforge";
    }
    if n.contains("forge") {
        return "forge";
    }
    if n.contains("fabric") {
        return "fabric";
    }
    if n.contains("minecraft_server") || n == "server.jar" || n.contains("vanilla") {
        return "vanilla";
    }
    "unknown"
}

pub fn kind_label(kind: &str) -> &'static str {
    match kind {
        "vanilla" => "原版",
        "paper" => "Paper",
        "purpur" => "Purpur",
        "spigot" => "Spigot",
        "fabric" => "Fabric",
        "forge" => "Forge",
        "neoforge" => "NeoForge",
        "bukkit" => "Bukkit",
        "velocity" => "Velocity",
        "bungeecord" => "BungeeCord",
        "waterfall" => "Waterfall",
        _ => "未知",
    }
}

pub fn kind_color(kind: &str) -> &'static str {
    match kind {
        "vanilla" => "#6b7280",
        "paper" => "#f59e0b",
        "purpur" => "#a855f7",
        "spigot" => "#eab308",
        "fabric" => "#dbb69b",
        "forge" => "#60a5fa",
        "neoforge" => "#f97316",
        "bukkit" => "#84cc16",
        "velocity" => "#06b6d4",
        "bungeecord" => "#0891b2",
        "waterfall" => "#22d3ee",
        _ => "#64748b",
    }
}

fn score_jar(name: &str, has_fabric_marker: bool) -> i32 {
    let lower = name.to_ascii_lowercase();
    if lower.contains("installer") || lower.contains("setup") {
        return -100;
    }
    if lower.contains("sources") || lower.contains("javadoc") {
        return -80;
    }
    if lower.contains("fabric-server-launch") || lower.contains("fabric-server-launcher") {
        return 120;
    }
    if lower.contains("fabric") && has_fabric_marker {
        return 115;
    }
    if lower == "server.jar" {
        return 100;
    }
    if lower.contains("velocity") {
        return 95;
    }
    if lower.contains("waterfall") || lower.contains("bungeecord") || lower.contains("bungee") {
        return -50;
    }
    if lower.contains("paper") || lower.contains("purpur") {
        return 90;
    }
    if lower.contains("neoforge") {
        return 88;
    }
    if lower.contains("forge") {
        return 86;
    }
    if lower.contains("spigot") {
        return 80;
    }
    if lower.contains("minecraft_server") {
        return 76;
    }
    if lower.starts_with("server") {
        return 60;
    }
    if classify_jar(name) == "unknown" {
        -50
    } else {
        40
    }
}

fn score_script(name: &str) -> i32 {
    let n = name.to_ascii_lowercase();
    if ["install", "update", "setup", "安装", "更新", "卸载", "uninstall"]
        .iter()
        .any(|word| n.contains(word))
    {
        return -100;
    }
    let mut score = 0;
    if ["start", "run", "launch", "boot"].iter().any(|word| n.contains(word)) {
        score += 60;
    }
    if ["启动", "开服", "运行", "开始"].iter().any(|word| name.contains(word)) {
        score += 60;
    }
    if name.starts_with('[') {
        score += 10;
    }
    if n.contains("mcdr") || n.contains("mcdreforged") {
        score += 15;
    }
    score
}

fn compare_build(a: &str, b: &str) -> std::cmp::Ordering {
    let pa: Vec<u64> = a
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect();
    let pb: Vec<u64> = b
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse().ok())
        .collect();
    for i in 0..pa.len().max(pb.len()) {
        match pa.get(i).unwrap_or(&0).cmp(pb.get(i).unwrap_or(&0)) {
            std::cmp::Ordering::Equal => {}
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

pub fn find_args_file(core_dir: &Path) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["win_args.txt", "unix_args.txt"]
    } else {
        &["unix_args.txt", "win_args.txt"]
    };
    for root in [
        "libraries/net/minecraftforge/forge",
        "libraries/net/neoforged/neoforge",
    ] {
        let base = root.split('/').fold(core_dir.to_path_buf(), |p, part| p.join(part));
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        let mut versions: Vec<String> = entries
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        versions.sort_by(|a, b| compare_build(b, a));
        for version in versions {
            for name in names {
                let path = base.join(&version).join(name);
                if path.exists() {
                    return Some(path);
                }
            }
        }
    }
    None
}

pub fn find_universal_jar(core_dir: &Path) -> Option<PathBuf> {
    let mut hits: Vec<PathBuf> = fs::read_dir(core_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            (name.starts_with("forge-")
                && name.ends_with(".jar")
                && !name.contains("installer"))
            .then(|| entry.path())
        })
        .collect();
    hits.sort();
    hits.pop()
}

#[derive(Default)]
struct ScanResult {
    jars: Vec<String>,
    scripts: Vec<String>,
    fabric: bool,
    forge: bool,
    neoforge: bool,
    paper: bool,
    purpur: bool,
}

fn scan_dir(rel: &str, abs_dir: &Path) -> ScanResult {
    let mut out = ScanResult::default();
    let Ok(entries) = fs::read_dir(abs_dir) else {
        return out;
    };
    let entries: Vec<_> = entries.flatten().collect();
    let prefix = if rel.is_empty() {
        String::new()
    } else {
        format!("{rel}/")
    };
    for entry in &entries {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let ext = Path::new(&name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if ext == "jar" {
            out.jars.push(format!("{prefix}{name}"));
        } else if matches!(ext.as_str(), "bat" | "sh" | "cmd") {
            out.scripts.push(format!("{prefix}{name}"));
        }
    }
    let has = |name: &str| {
        entries
            .iter()
            .any(|entry| entry.file_name().to_string_lossy().to_ascii_lowercase() == name)
    };
    if has("fabric-server-launch.jar") || has("fabric-server-launcher.properties") {
        out.fabric = true;
    }
    if abs_dir.join("libraries/net/fabricmc").exists() {
        out.fabric = true;
    }
    out.forge = abs_dir.join("libraries/net/minecraftforge").exists();
    out.neoforge = abs_dir.join("libraries/net/neoforged").exists();
    out.paper = abs_dir.join("bukkit.yml").exists() || abs_dir.join("spigot.yml").exists();
    out.purpur = abs_dir.join("purpur.yml").exists();
    out
}

fn detect_mc_version(root: &Path, core: &Path) -> String {
    let mut dirs = vec![core.to_path_buf()];
    if core != root {
        dirs.push(root.to_path_buf());
    }
    for dir in dirs {
        let log = util::read_tail(&dir.join("logs/latest.log"), 262144);
        if let Some(caps) = regex::Regex::new(r"Loading Minecraft\s+([0-9][^\s]*)\s+with Fabric Loader")
            .ok()
            .and_then(|re| re.captures(&log))
        {
            return caps[1].replace(|c: char| !c.is_ascii_digit() && c != '.', "");
        }
        if let Some(caps) = regex::Regex::new(
            r"(?:Starting minecraft server version\s+([0-9][^\s]*))|(?:This server is running .*?version\s+([0-9][^\s]+))",
        )
        .ok()
        .and_then(|re| re.captures(&log))
        {
            let raw = caps.get(1).or_else(|| caps.get(2)).map(|m| m.as_str()).unwrap_or("");
            return raw.replace(|c: char| !c.is_ascii_digit() && c != '.', "");
        }

        if let Ok(entries) = fs::read_dir(dir.join("libraries/net/fabricmc/intermediary")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if regex::Regex::new(r"^\d+\.\d+(?:\.\d+)?$")
                    .map(|re| re.is_match(&name))
                    .unwrap_or(false)
                {
                    return name;
                }
            }
        }
        for file in ["version.json", "META-INF/version.json"] {
            if let Ok(text) = fs::read_to_string(dir.join(file)) {
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(v) = json.get("name").or_else(|| json.get("id")).or_else(|| json.get("version")) {
                        if !v.is_null() {
                            return v.as_str().unwrap_or(&v.to_string()).to_string();
                        }
                    }
                }
            }
        }
        for lib in [
            "libraries/net/minecraftforge/forge",
            "libraries/net/neoforged/neoforge",
        ] {
            if let Ok(entries) = fs::read_dir(dir.join(lib)) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if let Some(caps) = regex::Regex::new(r"^(1\.\d+(?:\.\d+)?)")
                        .ok()
                        .and_then(|re| re.captures(&name))
                    {
                        return caps[1].to_string();
                    }
                }
            }
        }
        if let Ok(entries) = fs::read_dir(dir.join("mods")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(caps) = regex::Regex::new(r"(1\.\d{1,2}(?:\.\d{1,2})?)")
                    .ok()
                    .and_then(|re| re.captures(&name))
                {
                    return caps[1].to_string();
                }
            }
        }
        if let Ok(entries) = fs::read_dir(dir.join("versions")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if regex::Regex::new(r"^1\.\d{1,2}(?:\.\d{1,2})?$")
                    .map(|re| re.is_match(&name))
                    .unwrap_or(false)
                {
                    return name;
                }
            }
        }
        if let Ok(text) = fs::read_to_string(dir.join("fabric-server-launcher.properties")) {
            if let Some(caps) = regex::Regex::new(r"serverJar\s*=\s*.*?(1\.\d{1,2}(?:\.\d{1,2})?)")
                .ok()
                .and_then(|re| re.captures(&text))
            {
                return caps[1].to_string();
            }
        }
    }
    String::new()
}

const NESTED_NAMES: &[&str] = &[
    "server",
    "core",
    "server_core",
    "mcserver",
    "minecraft",
    "服务器",
    "服务端",
    "核心",
    "服务端核心",
];

pub fn detect_server(dir: &str, skip_size: bool) -> DetectedServer {
    let root = PathBuf::from(dir);
    let mut result = DetectedServer {
        dir: dir.to_string(),
        name: root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string(),
        ..Default::default()
    };
    if dir.is_empty() || !root.exists() {
        return result;
    }

    let root_scan = scan_dir("", &root);
    let root_is_server = !root_scan.jars.is_empty()
        || root_scan.fabric
        || root_scan.forge
        || root_scan.neoforge
        || root_scan.paper
        || root_scan.purpur
        || root.join("server.properties").exists()
        || root.join("eula.txt").exists();

    let mut core_rel = String::new();
    let mut core = None;
    if !root_is_server {
        let mut candidates: Vec<String> = fs::read_dir(&root)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|name| !name.starts_with('.'))
                    .collect()
            })
            .unwrap_or_default();
        candidates.sort_by_key(|name| {
            let known = NESTED_NAMES.contains(&name.to_ascii_lowercase().as_str());
            (!known, name.clone())
        });
        for sub in candidates {
            if is_content_dir_name(&sub) {
                continue;
            }
            let scanned = scan_dir(&sub, &root.join(&sub));
            if scanned.jars.is_empty() {
                continue;
            }
            let has_marker = scanned.fabric || scanned.forge || scanned.neoforge || scanned.paper || scanned.purpur;
            let best = scanned
                .jars
                .iter()
                .map(|jar| score_jar(Path::new(jar).file_name().and_then(|s| s.to_str()).unwrap_or(""), scanned.fabric))
                .max()
                .unwrap_or(-100);
            if has_marker || best >= 60 {
                core_rel = sub;
                core = Some(scanned);
                break;
            }
        }
    }
    let core = core.unwrap_or(root_scan);

    result.jars = core.jars.clone();
    result.scripts = core.scripts.iter().cloned().collect();
    result.core_dir = core_rel.clone();

    let core_abs = root.join(&core_rel);
    if let Some(args) = find_args_file(&core_abs) {
        result.suggested_args = util::to_rel(dir, &args);
    }

    let mut kind = "unknown";
    if core.fabric {
        kind = "fabric";
    } else if core.neoforge {
        kind = "neoforge";
    } else if core.forge {
        kind = "forge";
    } else if core.purpur {
        kind = "purpur";
    } else if core.paper {
        kind = "paper";
    }

    let mut scored: Vec<(String, i32)> = core
        .jars
        .iter()
        .map(|name| {
            (
                name.clone(),
                score_jar(Path::new(name).file_name().and_then(|s| s.to_str()).unwrap_or(""), core.fabric),
            )
        })
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1));
    if kind == "unknown" {
        if let Some((name, _)) = scored.first() {
            kind = classify_jar(Path::new(name).file_name().and_then(|s| s.to_str()).unwrap_or(""));
        }
    }
    result.kind = kind.to_string();
    if kind == "fabric" {
        result.suggested_jar = scored
            .iter()
            .find(|(name, _)| name.to_ascii_lowercase().contains("fabric-server-launch"))
            .map(|(name, _)| name.clone())
            .or_else(|| scored.first().map(|(name, _)| name.clone()))
            .unwrap_or_default();
    } else {
        result.suggested_jar = scored
            .iter()
            .find(|(_, score)| *score > 0)
            .map(|(name, _)| name.clone())
            .unwrap_or_default();
    }

    let mut ranked: Vec<(String, i32)> = result
        .scripts
        .iter()
        .map(|name| {
            (
                name.clone(),
                score_script(Path::new(name).file_name().and_then(|s| s.to_str()).unwrap_or("")),
            )
        })
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    result.suggested_script = ranked
        .first()
        .filter(|(_, score)| *score > 0)
        .map(|(name, _)| name.clone())
        .unwrap_or_default();
    result.prefer_script = !result.suggested_script.is_empty()
        && !result.suggested_script.contains('/')
        && !core_rel.is_empty();

    if !core_rel.is_empty() {
        let mcdr = read_mcdr_config(&root);
        let has_plugin_pack = fs::read_dir(root.join("plugins"))
            .ok()
            .map(|entries| {
                entries.flatten().any(|entry| {
                    entry.file_type().map(|t| t.is_file()).unwrap_or(false)
                        && regex::Regex::new(r"\.(mcdr|pyz)(\.disabled)?$")
                            .map(|re| re.is_match(&entry.file_name().to_string_lossy()))
                            .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        result.is_mcdr = mcdr.is_mcdr
            || root.join("config/mcdreforged").exists()
            || has_plugin_pack;
    }

    if is_proxy_kind(kind) {
        let meta = proxy::read_proxy_meta(&core_abs, kind);
        result.port = meta.port;
        result.motd = meta.motd;
        result.eula_accepted = true;
        result.has_world = false;
        result.mc_version = meta.version;
        if !skip_size {
            result.size_bytes = util::dir_size(&root, 1500).bytes;
        }
        return result;
    }

    let eula_dirs = if core_rel.is_empty() {
        vec![root.clone()]
    } else {
        vec![core_abs.clone(), root.clone()]
    };
    for dir in &eula_dirs {
        if let Ok(bytes) = fs::read(dir.join("eula.txt")) {
            let text = util::read_text_lossy(&bytes);
            result.eula_accepted = regex::Regex::new(r"(?im)^\s*eula\s*=\s*true")
                .map(|re| re.is_match(&text))
                .unwrap_or(false);
            break;
        }
    }

    let mut props = Vec::new();
    for dir in &eula_dirs {
        props = properties::parse_properties_file(&dir.join("server.properties").to_string_lossy());
        if !props.is_empty() {
            break;
        }
    }
    if !props.is_empty() {
        result.port = properties::get_property(&props, "server-port").and_then(|v| v.parse().ok());
        result.motd = properties::get_property(&props, "motd").map(str::to_string);
        let level = properties::get_property(&props, "level-name").unwrap_or("world");
        result.has_world = core_abs.join(level).join("level.dat").exists();
    } else {
        result.has_world = core_abs.join("world/level.dat").exists();
    }
    result.mc_version = detect_mc_version(&root, &core_abs);
    if !skip_size {
        result.size_bytes = util::dir_size(&root, 1500).bytes;
    }
    result
}

pub fn server_from_detected(detected: &DetectedServer, partial: &serde_json::Value) -> ServerConfig {
    let get_str = |key: &str| partial.get(key).and_then(|v| v.as_str()).unwrap_or("");
    let kind = if !get_str("kind").is_empty() {
        get_str("kind")
    } else {
        &detected.kind
    };
    let mut cfg = ServerConfig {
        name: if get_str("name").is_empty() {
            detected.name.clone()
        } else {
            get_str("name").to_string()
        },
        dir: detected.dir.clone(),
        jar: if get_str("jar").is_empty() {
            detected.suggested_jar.clone()
        } else {
            get_str("jar").to_string()
        },
        launch_args: if get_str("launchArgs").is_empty() {
            detected.suggested_args.clone()
        } else {
            get_str("launchArgs").to_string()
        },
        start_script: get_str("startScript").to_string(),
        python_path: get_str("pythonPath").to_string(),
        note: get_str("note").to_string(),
        network_id: get_str("networkId").to_string(),
        network_alias: get_str("networkAlias").to_string(),
        kind: kind.to_string(),
        mc_version: if get_str("mcVersion").is_empty() {
            detected.mc_version.clone()
        } else {
            get_str("mcVersion").to_string()
        },
        core_dir: detected.core_dir.clone(),
        mcdr: detected.is_mcdr,
        icon: if get_str("icon").is_empty() {
            kind_label(kind).to_string()
        } else {
            get_str("icon").to_string()
        },
        color: kind_color(kind).to_string(),
        ..Default::default()
    };
    if let Some(value) = partial.get("javaPath").and_then(|v| v.as_str()) {
        cfg.java_path = value.to_string();
    }
    if let Some(value) = partial.get("memoryMin").and_then(|v| v.as_u64()) {
        cfg.memory_min = value;
    }
    if let Some(value) = partial.get("memoryMax").and_then(|v| v.as_u64()) {
        cfg.memory_max = value;
    }
    if let Some(value) = partial.get("jvmArgs").and_then(|v| v.as_str()) {
        cfg.jvm_args = value.to_string();
    }
    if let Some(value) = partial.get("serverArgs").and_then(|v| v.as_str()) {
        cfg.server_args = value.to_string();
    } else if is_proxy_kind(kind) {
        cfg.server_args = String::new();
    }
    cfg
}

pub fn detected_to_json(detected: &DetectedServer) -> serde_json::Value {
    serde_json::to_value(detected).unwrap_or_else(|_| json!({}))
}
