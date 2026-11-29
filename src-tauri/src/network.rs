//! Ported from src/main/network.ts
//!
//! 导入一整个跨服网络：代理端 + 它配置里列的后端。
//!
//! 代理端（Velocity / BungeeCord）自己不是「一台服务器」，它是一组服务器的入口：
//! `[servers]` 里每一行都指向另一个服务端目录。按普通服务端那样导入，只能得到
//! 一台没有世界、没有 EULA 的代理端，剩下的后端得用户自己挨个找、挨个导 ——
//! 而它们通常就躺在隔壁目录里。
//!
//! 这里做的事：把代理端配置里的后端读出来，逐个在磁盘上找对应的目录，
//! 让用户勾选要导入哪些。全程只读。
//!
//! 找目录靠两条线：
//! 1. **端口**：目录里的 server.properties 写着 server-port，和配置里的端口对上就是它。
//!    这是唯一可靠的依据 —— 别名和目录名完全可能是两回事，端口才对得上。
//! 2. **名字**：别名与目录名互相包含（`lobby` ↔ `Lobby`），端口对不上时才用，且会标注「猜的」。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};

use crate::importer;
use crate::layout;
use crate::model::{self, ServerConfig};
use crate::properties;
use crate::velocity::{self, VelocityServerEntry};

/// 候选目录的搜索范围：代理端所在目录的父目录，往下两层
const SEARCH_DEPTH: usize = 2;
const MAX_CANDIDATES: usize = 60;

fn servers_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^servers\s*:\s*$").expect("valid regex"))
}

fn kv_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^([^:]+):\s*(.*)$").expect("valid regex"))
}

fn is_enabled_proxy_kind(kind: &str) -> bool {
    kind == "velocity"
}

/// 名字比较用：小写、去掉空格与常见分隔符
fn norm_name(value: &str) -> String {
    value
        .trim()
        .to_lowercase()
        .chars()
        .filter(|ch| !(ch.is_whitespace() || matches!(ch, '_' | '-' | '.')))
        .collect()
}

fn parse_port(text: &str) -> u16 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value > 0.0 && *value <= u16::MAX as f64)
        .map(|value| value as u16)
        .unwrap_or(0)
}

fn split_address(address: &str) -> (String, u16) {
    let Some(idx) = address.rfind(':') else {
        return (address.trim().to_string(), 0);
    };
    let mut host = address[..idx].to_string();
    if host.starts_with('[') {
        host.remove(0);
    }
    if host.ends_with(']') {
        host.pop();
    }
    (host.trim().to_string(), parse_port(&address[idx + 1..]))
}

fn unquote_yaml(raw: &str) -> String {
    let t = raw.trim();
    if t.len() >= 2 {
        let first = t.chars().next().unwrap_or('\0');
        let last = t.chars().last().unwrap_or('\0');
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            return t[1..t.len() - 1].to_string();
        }
    }
    t.to_string()
}

/// BungeeCord / Waterfall 的后端写在 config.yml 里：
///
///   servers:
///     lobby:
///       address: localhost:25566
///       restricted: false
///
/// 缩进表达层级：先记住 `lobby:`，再在同一层级更深处找它的 address。
pub fn parse_bungee_servers(text: &str) -> Vec<VelocityServerEntry> {
    let mut out: Vec<VelocityServerEntry> = Vec::new();
    let mut in_servers = false;
    let mut alias = String::new();
    let mut alias_indent = 0usize;

    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim();

        if servers_re().is_match(trimmed) {
            in_servers = true;
            alias.clear();
            continue;
        }
        if !in_servers {
            continue;
        }
        // 回到顶层说明 servers 段结束了
        if indent == 0 {
            in_servers = false;
            continue;
        }

        let Some(caps) = kv_re().captures(trimmed) else {
            continue;
        };
        let key = caps[1]
            .trim()
            .trim_matches(|ch| ch == '"' || ch == '\'')
            .to_string();
        let value = caps[2].trim().to_string();

        if value.is_empty() {
            alias = key;
            alias_indent = indent;
            continue;
        }
        if key == "address" && !alias.is_empty() && indent > alias_indent {
            let clean = unquote_yaml(&value);
            let (host, port) = split_address(&clean);
            out.push(VelocityServerEntry {
                name: alias.clone(),
                address: clean,
                host,
                port,
            });
        }
    }

    out
}

/// 候选目录：从起点往下最多 SEARCH_DEPTH 层，跳过代理端自己与已托管的目录
fn collect_candidates(root: &Path, skip: &[String]) -> Vec<String> {
    let skip_abs: HashSet<String> = skip.iter().map(|path| path.to_lowercase()).collect();
    let mut out: Vec<String> = Vec::new();
    walk_candidates(root, 1, &skip_abs, &mut out);
    out
}

fn walk_candidates(
    dir: &Path,
    depth: usize,
    skip_abs: &HashSet<String>,
    out: &mut Vec<String>,
) {
    if out.len() >= MAX_CANDIDATES || depth > SEARCH_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_CANDIDATES {
            return;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let full: PathBuf = dir.join(&name);
        let full_text = full.to_string_lossy().to_string();
        if skip_abs.contains(&full_text.to_lowercase()) {
            continue;
        }
        out.push(full_text);
        if out.len() >= MAX_CANDIDATES {
            return;
        }
        walk_candidates(&full, depth + 1, skip_abs, out);
    }
}

/// 读目录里 server.properties 的 server-port（核心在 server/ 时也认）
fn read_port(dir: &Path) -> Option<u16> {
    for path in [
        dir.join("server.properties"),
        dir.join("server").join("server.properties"),
    ] {
        let props = properties::parse_properties_file(&path.to_string_lossy());
        if let Some(raw) = properties::get_property(&props, "server-port") {
            if !raw.is_empty() {
                if let Ok(port) = raw.trim().parse::<u16>() {
                    return Some(port);
                }
            }
        }
    }
    None
}

/// 已经在 CraftDesk 里的服务器各自监听哪个端口
fn managed_ports(managed: &[ServerConfig]) -> HashMap<u16, ServerConfig> {
    let mut out: HashMap<u16, ServerConfig> = HashMap::new();
    for cfg in managed {
        let layout = layout::resolve_layout(cfg);
        let props = properties::parse_properties_file(&layout.server_properties.to_string_lossy());
        let Some(raw) = properties::get_property(&props, "server-port") else {
            continue;
        };
        let Ok(port) = raw.trim().parse::<u16>() else {
            continue;
        };
        if port > 0 {
            out.insert(port, cfg.clone());
        }
    }
    out
}

fn show_path(search_root: &Path, path: &str) -> String {
    if let Ok(rel) = Path::new(path).strip_prefix(search_root) {
        let text = rel.to_string_lossy().replace('\\', "/");
        if !text.is_empty() && !text.starts_with("..") {
            return text;
        }
    }
    path.to_string()
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct NetworkBackendPlan {
    alias: String,
    address: String,
    host: String,
    port: u16,
    managed_id: Option<String>,
    managed_name: Option<String>,
    dir: Option<String>,
    display_dir: String,
    detected: Option<Value>,
    status: String,
    found_by: String,
    note: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NetworkPlan {
    proxy: Value,
    proxy_port: Option<u16>,
    backends: Vec<NetworkBackendPlan>,
    scanned: usize,
    search_root: String,
}

/// 扫一个代理端目录，给出「能导入什么」。
/// 不写配置、不改磁盘，用户勾完之后再走正常的导入流程。
pub fn scan_network_import(dir: &str, managed: &[ServerConfig]) -> Result<Value, String> {
    let proxy = importer::detect_server(dir, false);
    // Waterfall / BungeeCord 暂时关闭识别，只接受 Velocity 网络
    if !model::is_proxy_kind(&proxy.kind) || !is_enabled_proxy_kind(&proxy.kind) {
        return Err(
            "这个目录不像 Velocity 代理端。跨服网络入口当前只支持 Velocity，\
             目录里应该有 velocity.toml，以及 Velocity 的 jar。"
                .into(),
        );
    }

    // Velocity 的后端列表在 velocity.toml 的 [servers] 里
    let entries: Vec<VelocityServerEntry> = velocity::read_velocity_file(dir).servers;

    let parent = Path::new(dir).parent().filter(|path| !path.as_os_str().is_empty());
    let search_root: PathBuf = parent
        .map(|path| path.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let known = managed_ports(managed);
    let mut skip: Vec<String> = vec![dir.to_string()];
    skip.extend(managed.iter().map(|cfg| cfg.dir.clone()));
    let candidates = collect_candidates(&search_root, &skip);

    // 候选目录的端口先读一遍：读一个 properties 比完整识别一个目录便宜得多
    let mut ports: HashMap<String, Option<u16>> = HashMap::new();
    for candidate in &candidates {
        ports.insert(candidate.clone(), read_port(Path::new(candidate)));
    }

    let mut backends: Vec<NetworkBackendPlan> = Vec::new();
    let mut used: HashSet<String> = HashSet::new();

    for entry in &entries {
        let (host, port) = split_address(&entry.address);
        let mut plan = NetworkBackendPlan {
            alias: entry.name.clone(),
            address: entry.address.clone(),
            host,
            port,
            managed_id: None,
            managed_name: None,
            dir: None,
            display_dir: String::new(),
            detected: None,
            status: "address-only".into(),
            found_by: String::new(),
            note: String::new(),
        };

        // 1) 已经在 CraftDesk 里：按端口对（同一个端口就是同一台）
        if port > 0 {
            if let Some(already) = known.get(&port) {
                plan.managed_id = Some(already.id.clone());
                plan.managed_name = Some(already.name.clone());
                plan.dir = Some(already.dir.clone());
                plan.display_dir = show_path(&search_root, &already.dir);
                plan.status = "managed".into();
                plan.found_by = "port".into();
                plan.note = "已经在列表里".into();
                backends.push(plan);
                continue;
            }
        }

        // 2) 磁盘上按端口找
        let mut hit: Option<String> = None;
        if port > 0 {
            hit = candidates
                .iter()
                .find(|candidate| ports.get(*candidate).and_then(|value| *value) == Some(port))
                .cloned();
        }
        let mut found_by = "port";

        // 3) 端口对不上再按名字猜
        if hit.is_none() {
            let wanted = norm_name(&entry.name);
            if wanted.chars().count() >= 3 {
                hit = candidates
                    .iter()
                    .find(|candidate| {
                        !used.contains(&candidate.to_lowercase())
                            && norm_name(
                                Path::new(candidate.as_str())
                                    .file_name()
                                    .and_then(|name| name.to_str())
                                    .unwrap_or(""),
                            )
                            .contains(&wanted)
                    })
                    .cloned();
                if hit.is_some() {
                    found_by = "name";
                }
            }
        }

        let Some(hit) = hit else {
            plan.note = if port > 0 {
                format!("附近没有监听 {port} 的目录（可能在别的机器上，或者还没建）")
            } else {
                "配置里的地址没写端口".to_string()
            };
            backends.push(plan);
            continue;
        };

        let detected = importer::detect_server(&hit, true);
        plan.dir = Some(hit.clone());
        plan.display_dir = show_path(&search_root, &hit);
        used.insert(hit.to_lowercase());

        if detected.kind == "unknown" {
            plan.status = "not-a-server".into();
            plan.note = "目录里的内容不像服务端".into();
            backends.push(plan);
            continue;
        }

        plan.detected = Some(importer::detected_to_json(&detected));
        plan.status = "found".into();
        plan.found_by = found_by.into();
        plan.note = if found_by == "port" {
            format!("端口 {port} 与配置一致")
        } else {
            "按目录名猜的，导入前建议核对一下".into()
        };
        backends.push(plan);
    }

    let plan = NetworkPlan {
        proxy_port: proxy.port,
        proxy: importer::detected_to_json(&proxy),
        backends,
        scanned: candidates.len(),
        search_root: search_root.to_string_lossy().to_string(),
    };
    Ok(serde_json::to_value(plan).unwrap_or_else(|_| json!({})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("craftdesk-{tag}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn parses_bungee_servers() {
        let yml = r#"
# 注释行
listeners:
- query_port: 25577
  motd: '&1Another Bungee server'
  host: 0.0.0.0:25577
servers:
  lobby:
    address: localhost:25566
    restricted: false
    motd: '&1Just another BungeeCord - Forced Host'
  survival:
    address: 127.0.0.1:25565
    restricted: false
ip_forward: true
"#;
        let list = parse_bungee_servers(yml);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "lobby");
        assert_eq!(list[0].host, "localhost");
        assert_eq!(list[0].port, 25566);
        assert_eq!(list[1].name, "survival");
        assert_eq!(list[1].host, "127.0.0.1");
        assert_eq!(list[1].port, 25565);
        assert!(!list.iter().any(|server| server.port == 25577));

        let empty = parse_bungee_servers("listeners:\n- host: 0.0.0.0:25577\n");
        assert!(empty.is_empty());
    }

    #[test]
    fn scan_finds_backends_by_port() {
        let root = unique_dir("network-scan");
        let proxy_dir = root.join("proxy");
        let lobby_dir = root.join("lobby");
        fs::create_dir_all(&proxy_dir).unwrap();
        fs::create_dir_all(&lobby_dir).unwrap();

        fs::write(proxy_dir.join("velocity.jar"), b"jar").unwrap();
        fs::write(
            proxy_dir.join("velocity.toml"),
            "bind = \"0.0.0.0:25577\"\n[servers]\nlobby = \"127.0.0.1:25566\"\ntry = [\"lobby\"]\n",
        )
        .unwrap();
        fs::write(lobby_dir.join("paper.jar"), b"jar").unwrap();
        fs::write(lobby_dir.join("server.properties"), "server-port=25566\nmotd=Lobby\n").unwrap();

        let result = scan_network_import(proxy_dir.to_str().unwrap(), &[]).expect("scan");
        assert_eq!(result["proxy"]["kind"], "velocity");
        assert_eq!(result["proxyPort"], 25577);
        assert_eq!(result["scanned"], 1);
        assert_eq!(result["backends"][0]["alias"], "lobby");
        assert_eq!(result["backends"][0]["status"], "found");
        assert_eq!(result["backends"][0]["foundBy"], "port");
        assert_eq!(result["backends"][0]["port"], 25566);
        assert!(result["backends"][0]["detected"].is_object());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_marks_managed_backends() {
        let root = unique_dir("network-managed");
        let proxy_dir = root.join("proxy");
        fs::create_dir_all(&proxy_dir).unwrap();
        fs::write(proxy_dir.join("velocity.jar"), b"jar").unwrap();
        fs::write(
            proxy_dir.join("velocity.toml"),
            "bind = \"0.0.0.0:25577\"\n[servers]\nlobby = \"127.0.0.1:25566\"\ntry = [\"lobby\"]\n",
        )
        .unwrap();

        let managed = vec![ServerConfig {
            id: "managed-1".into(),
            name: "大厅".into(),
            dir: root.join("existing").to_string_lossy().to_string(),
            ..Default::default()
        }];
        let existing = root.join("existing");
        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join("server.properties"), "server-port=25566\n").unwrap();

        let result = scan_network_import(proxy_dir.to_str().unwrap(), &managed).expect("scan");
        assert_eq!(result["backends"][0]["status"], "managed");
        assert_eq!(result["backends"][0]["managedId"], "managed-1");
        assert_eq!(result["backends"][0]["managedName"], "大厅");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_non_velocity_proxy() {
        let dir = unique_dir("network-not-proxy");
        fs::create_dir_all(&dir).unwrap();
        let err = scan_network_import(dir.to_str().unwrap(), &[]).unwrap_err();
        assert!(err.contains("不像 Velocity 代理端"));
        let _ = fs::remove_dir_all(&dir);
    }
}
