//! Ported from src/main/network_join.ts
//!
//! 把一台服务端接入某个跨服网络（代理端）。
//!
//! 「加进代理端配置」只是第一步。真正能让玩家进去的，是后端也要知道
//! 自己在一个代理后面，并且用同一种转发方式和代理端说话：
//!
//!   BungeeCord / Waterfall   legacy 转发，没有密钥；Paper 系改 spigot.yml，
//!                            Fabric 装 Fabric-Bungeecord-Proxy，
//!                            Forge / NeoForge 装 ProxyCompatibleForge（LEGACY）
//!   Velocity                 modern 转发，需要 forwarding.secret；
//!                            Paper 改 paper-global.yml，Fabric 装 FabricProxy-Lite，
//!                            Forge / NeoForge 用 PCF（MODERN）
//!
//! 所有修改都尽量按行打补丁，保留用户自己的注释和配置项。能自动下载的
//! 桥接模组直接下进 mods/；下不到就退化成一条明确的警告，而不是让接入失败。
//!
//! 这个模块不依赖 Tauri / AppHandle：只做文件系统与进程操作，方便单独测试，
//! 也方便以后从命令层直接调用。

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};

use crate::downloader::{self, DownloadExpect};
use crate::files;
use crate::forwarding;
use crate::installers;
use crate::layout::{resolve_layout, ServerLayout};
use crate::model::{is_proxy_kind, PropertiesEntry, ServerConfig};
use crate::properties;
use crate::proxy_config;
use crate::registry;
use crate::util;
use crate::velocity::{ProxyServer, VelocityFile, VelocityUpdate};

macro_rules! regexes {
    ($($name:ident = $pat:expr;)*) => {
        $(
            fn $name() -> &'static Regex {
                static RE: OnceLock<Regex> = OnceLock::new();
                RE.get_or_init(|| Regex::new($pat).expect("valid regex"))
            }
        )*
    };
}

regexes! {
    yaml_kv_re = r"^([^:#][^:]*):\s*(.*)$";
    int_re = r"^-?\d+$";
    first_section_re = r"^\s*\[";
    loader_version_re = r"^\d+\.\d+\.\d+$";
    mc_version_re = r"^\d+\.\d+(?:\.\d+)?$";
    log_mc_re = r"(?i)Loading Minecraft\s+([0-9][^\s]*)\s+with Fabric Loader";
    class_path_re = r"(?i)^Class-Path:";
    loader_path_re = r"libraries/net/fabricmc/fabric-loader/([^/\s]+)/";
    fabric_lite_re = r"(?i)^fabricproxy[-_]?lite";
    fabric_bungee_re = r"(?i)^fabric[-_]?proxy";
    proxyforward_re = r"(?i)^proxyforward";
    proxyforward_fabric_re = r"(?i)^proxyforward-fabric-";
    pcf_re = r"(?i)proxy[-_]?compatible[-_]?forge";
    proxy_forward_mc_re = r"^(1\.21\.11|26\.1\.2|26\.2(?:\.\d+)?)$";
}

const FABRIC_INSTALLER_VERSION: &str = "1.1.2";
const FABRIC_INSTALLER_URL: &str = "https://maven.fabricmc.net/net/fabricmc/fabric-installer/1.1.2/fabric-installer-1.1.2.jar";
const PROXYFORWARD_MIN_LOADER: &str = "0.20.1";

/// 跑安装器 / 更新 Fabric Loader 用的运行环境。
#[derive(Clone, Debug, Default)]
pub struct JoinOptions {
    /// 跑安装器 / 更新 Fabric Loader 用的 Java
    pub java_path: Option<String>,
    /// 服务端是否正在运行（运行时不能改 Loader）
    pub running: bool,
}

/// 下载 / 安装进度回调：message, received, total。
pub type JoinProgress<'a> = Box<dyn FnMut(&str, u64, u64) + 'a>;

fn emit(progress: &mut Option<JoinProgress<'_>>, message: &str, received: u64, total: u64) {
    if let Some(callback) = progress.as_deref_mut() {
        callback(message, received, total);
    }
}

// ---------------------------------------------------------------- 基础工具

fn split_lines(raw: &str) -> Vec<String> {
    raw.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect()
}

fn eol_of(raw: &str) -> &'static str {
    if raw.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn indent_of(line: &str) -> usize {
    line.chars().take_while(|ch| ch.is_whitespace()).count()
}

fn is_blank_or_comment(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.starts_with('#')
}

fn leading_whitespace(line: &str) -> String {
    line.chars().take_while(|ch| ch.is_whitespace()).collect()
}

/// 把值写成 YAML 标量；布尔与整数裸写。
fn yaml_scalar(value: &str) -> String {
    if value == "true" || value == "false" {
        return value.to_string();
    }
    if int_re().is_match(value) {
        return value.to_string();
    }
    if value.is_empty() {
        return "''".to_string();
    }
    format!("'{}'", value.replace('\'', "''"))
}

fn yaml_key_of(line: &str) -> Option<(String, String)> {
    let body = line.trim();
    if body.is_empty() || body.starts_with('#') || body.starts_with("- ") {
        return None;
    }
    let caps = yaml_kv_re().captures(body)?;
    let rest = caps.get(2)?.as_str();
    let comment = match rest.find(" #") {
        Some(index) => rest[index..].trim().to_string(),
        None => String::new(),
    };
    let key = caps[1]
        .trim()
        .trim_matches(|ch| ch == '\'' || ch == '"')
        .to_string();
    Some((key, comment))
}

fn child_indent(lines: &[String], start: usize, end: usize, parent: i32) -> Option<usize> {
    let mut min = usize::MAX;
    for line in lines.iter().take(end).skip(start) {
        if is_blank_or_comment(line) {
            continue;
        }
        let indent = indent_of(line);
        if (indent as i32) > parent {
            min = min.min(indent);
        }
    }
    if min == usize::MAX {
        None
    } else {
        Some(min)
    }
}

fn block_end(lines: &[String], index: usize, indent: usize, hard_end: usize) -> usize {
    for (i, line) in lines.iter().enumerate().take(hard_end).skip(index + 1) {
        if is_blank_or_comment(line) {
            continue;
        }
        if indent_of(line) <= indent {
            return i;
        }
    }
    hard_end
}

/// 在一个 YAML 文件里按嵌套路径写一个标量。
/// 路径里缺的段会补出来；已有的段只换值，注释留在行尾。
pub fn set_yaml_path(raw: &str, keys: &[&str], value: &str) -> String {
    if keys.is_empty() {
        return raw.to_string();
    }
    let eol = eol_of(raw);
    let mut lines = split_lines(raw);
    let mut start = 0usize;
    let mut end = lines.len();
    let mut parent: i32 = -1;
    let mut missing: Option<usize> = None;

    for (k, key) in keys.iter().enumerate() {
        let ci = child_indent(&lines, start, end, parent);
        let mut found: Option<usize> = None;
        if let Some(ci) = ci {
            for i in start..end {
                if is_blank_or_comment(&lines[i]) || indent_of(&lines[i]) != ci {
                    continue;
                }
                if yaml_key_of(&lines[i])
                    .map(|(candidate, _)| candidate == *key)
                    .unwrap_or(false)
                {
                    found = Some(i);
                    break;
                }
            }
        }

        let Some(found) = found else {
            missing = Some(k);
            break;
        };

        if k == keys.len() - 1 {
            let indent = " ".repeat(ci.unwrap_or(0));
            let comment = yaml_key_of(&lines[found])
                .map(|(_, comment)| comment)
                .unwrap_or_default();
            let suffix = if comment.is_empty() {
                String::new()
            } else {
                format!(" {comment}")
            };
            lines[found] = format!("{indent}{}: {}{suffix}", keys[k], yaml_scalar(value));
            return lines.join(eol);
        }

        let found_indent = indent_of(&lines[found]);
        start = found + 1;
        end = block_end(&lines, found, ci.unwrap_or(found_indent), end);
        parent = ci.unwrap_or(found_indent) as i32;
    }

    let Some(missing) = missing else {
        return lines.join(eol);
    };

    let base_indent = child_indent(&lines, start, end, parent)
        .unwrap_or_else(|| if parent < 0 { 0 } else { (parent + 2) as usize });
    let mut at = end;
    while at > start && lines[at - 1].trim().is_empty() {
        at -= 1;
    }

    let mut block: Vec<String> = Vec::new();
    if at > 0 && !lines[at - 1].trim().is_empty() {
        block.push(String::new());
    }
    let mut indent = base_indent;
    for k in missing..keys.len() {
        let tail = if k == keys.len() - 1 {
            format!(" {}", yaml_scalar(value))
        } else {
            String::new()
        };
        block.push(format!("{}{}:{}", " ".repeat(indent), keys[k], tail));
        indent += 2;
    }
    for (offset, line) in block.into_iter().enumerate() {
        lines.insert(at + offset, line);
    }
    lines.join(eol)
}

fn patch_yaml_file(path: &Path, updates: &[(&[&str], &str)]) -> Result<(), String> {
    let mut next = fs::read(path)
        .map(|bytes| util::read_text_lossy(&bytes))
        .unwrap_or_default();
    for (keys, value) in updates {
        next = set_yaml_path(&next, keys, value);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| format!("创建目录失败：{err}"))?;
        }
    }
    let out = if next.ends_with('\n') {
        next
    } else {
        format!("{next}\n")
    };
    fs::write(path, out).map_err(|err| format!("写入 {} 失败：{err}", path.display()))
}

/// 补一条顶层 TOML 键；已有则换值，没有就插在第一个 [section] 之前。
pub fn set_toml_top_level(raw: &str, key: &str, value: &str) -> String {
    let eol = eol_of(raw);
    let mut lines = split_lines(raw);
    let first_section = lines
        .iter()
        .position(|line| first_section_re().is_match(line));
    let limit = first_section.unwrap_or(lines.len());

    if let Ok(re) = Regex::new(&format!(r"^(\s*){}\s*=", regex::escape(key))) {
        for i in 0..limit {
            let Some(caps) = re.captures(&lines[i]) else {
                continue;
            };
            if lines[i].trim_start().starts_with('#') {
                continue;
            }
            let indent = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            lines[i] = format!("{indent}{key} = {value}");
            return lines.join(eol);
        }
    }

    let at = first_section.unwrap_or(lines.len());
    lines.insert(at, format!("{key} = {value}"));
    lines.insert(at + 1, String::new());
    lines.join(eol)
}

/// 在指定的 [section] 里写键；段不存在就追加。
pub fn set_toml_section(raw: &str, section: &str, values: &[(&str, &str)]) -> String {
    let eol = eol_of(raw);
    let mut lines = split_lines(raw);
    let header = Regex::new(&format!(r"^\s*\[{}\]\s*$", regex::escape(section))).ok();
    let start = header
        .as_ref()
        .and_then(|re| lines.iter().position(|line| re.is_match(line)));

    let Some(start) = start else {
        if !lines.is_empty()
            && lines
                .last()
                .map(|line| !line.trim().is_empty())
                .unwrap_or(false)
        {
            lines.push(String::new());
        }
        lines.push(format!("[{section}]"));
        for (key, value) in values {
            lines.push(format!("{key} = {value}"));
        }
        return lines.join(eol);
    };

    let mut end = lines.len();
    for (i, line) in lines.iter().enumerate().skip(start + 1) {
        if first_section_re().is_match(line) {
            end = i;
            break;
        }
    }

    for (key, value) in values {
        let re = Regex::new(&format!(r"^\s*{}\s*=", regex::escape(key))).ok();
        let mut hit = None;
        if let Some(re) = re.as_ref() {
            for i in start + 1..end {
                if re.is_match(&lines[i]) && !lines[i].trim_start().starts_with('#') {
                    hit = Some(i);
                    break;
                }
            }
        }
        match hit {
            Some(hit) => {
                let indent = leading_whitespace(&lines[hit]);
                lines[hit] = format!("{indent}{key} = {value}");
            }
            None => {
                lines.insert(end, format!("{key} = {value}"));
                end += 1;
            }
        }
    }

    lines.join(eol)
}

fn patch_toml_top(path: &Path, values: &[(&str, &str)], template: &str) -> Result<(), String> {
    let mut next = fs::read(path)
        .map(|bytes| util::read_text_lossy(&bytes))
        .unwrap_or_else(|_| template.to_string());
    for (key, value) in values {
        next = set_toml_top_level(&next, key, value);
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| format!("创建目录失败：{err}"))?;
        }
    }
    fs::write(path, next).map_err(|err| format!("写入 {} 失败：{err}", path.display()))
}

fn patch_toml_section(
    path: &Path,
    section: &str,
    values: &[(&str, &str)],
    template: &str,
) -> Result<(), String> {
    let raw = fs::read(path)
        .map(|bytes| util::read_text_lossy(&bytes))
        .unwrap_or_else(|_| template.to_string());
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| format!("创建目录失败：{err}"))?;
        }
    }
    let out = set_toml_section(&raw, section, values);
    fs::write(path, out).map_err(|err| format!("写入 {} 失败：{err}", path.display()))
}

// ---------------------------------------------------------------- 端口

fn port_of(_cfg: &ServerConfig, layout: &ServerLayout) -> Result<u16, String> {
    let props = properties::parse_properties_file(&layout.server_properties.to_string_lossy());
    let from_props = properties::get_property(&props, "server-port")
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0);
    from_props
        .or(layout.configured_port.filter(|port| *port > 0))
        .ok_or_else(|| {
            "读不到这台服务端的端口。请先启动一次，或确认 server.properties 里的 server-port"
                .to_string()
        })
}

fn port_free(port: u16) -> bool {
    TcpListener::bind(("0.0.0.0", port)).is_ok()
}

fn configured_ports(servers: &[ServerConfig], exclude_id: &str) -> HashSet<u16> {
    let mut out = HashSet::new();
    for server in servers {
        if server.id == exclude_id {
            continue;
        }
        let layout = resolve_layout(server);
        let mut port = layout.configured_port.filter(|port| *port > 0);
        if port.is_none() {
            let props =
                properties::parse_properties_file(&layout.server_properties.to_string_lossy());
            port = properties::get_property(&props, "server-port")
                .and_then(|value| value.trim().parse::<u16>().ok())
                .filter(|port| *port > 0);
        }
        if let Some(port) = port {
            out.insert(port);
        }
    }
    out
}

fn pick_free_port(start: u16, avoid: &mut HashSet<u16>) -> Result<u16, String> {
    let start = start.max(1024) as u32;
    let mut candidates: Vec<u16> = Vec::new();
    for port in start..=65535 {
        candidates.push(port as u16);
    }
    for port in 1024..start {
        candidates.push(port as u16);
    }
    for port in candidates {
        if avoid.contains(&port) {
            continue;
        }
        if port_free(port) {
            avoid.insert(port);
            return Ok(port);
        }
    }
    Err("找不到空闲端口，请先关掉一些正在运行的服务器".to_string())
}

fn slug_alias(name: &str, existing: &[String], port: u16) -> String {
    let mapped: String = name
        .to_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    let mut collapsed = String::new();
    let mut last_dash = false;
    for ch in mapped.chars() {
        if ch == '-' {
            if !last_dash {
                collapsed.push(ch);
            }
            last_dash = true;
        } else {
            collapsed.push(ch);
            last_dash = false;
        }
    }
    let trimmed = collapsed.trim_matches('-');
    let mut base: String = trimmed.chars().take(24).collect();
    if base.is_empty() {
        base = format!("server-{port}");
    }
    if !existing.iter().any(|item| item == &base) {
        return base;
    }
    let mut index = 2;
    loop {
        let candidate = format!("{base}-{index}");
        if !existing.iter().any(|item| item == &candidate) {
            return candidate;
        }
        index += 1;
    }
}

// ---------------------------------------------------------------- 模组目录

fn mods_dir_of(layout: &ServerLayout) -> Result<PathBuf, String> {
    let dir = layout
        .mods_dir
        .clone()
        .unwrap_or_else(|| layout.core.join("mods"));
    fs::create_dir_all(&dir).map_err(|err| format!("创建 mods 目录失败：{err}"))?;
    Ok(dir)
}

fn list_jars(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.to_ascii_lowercase().ends_with(".jar") {
                Some(name)
            } else {
                None
            }
        })
        .collect()
}

fn is_fabric_nonlite(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("fabricproxy")
        && !lower.starts_with("fabricproxy-lite")
        && !lower.starts_with("fabricproxy_lite")
}

/// 把不适用于当前代理端格式的转发模组改成 .jar.disabled。
///
/// FabricProxy-Lite 与 Fabric-Bungeecord-Proxy 都会改登录握手：两个同时启用时，
/// Lite 会先用自己的逻辑处理连接，BungeeCord 玩家会被它的 disconnectMessage
/// 直接踢掉。接入时只保留对当前代理端有效的那一个。
fn disable_jar<F: Fn(&str) -> bool>(
    dir: &Path,
    matcher: F,
    reason: &str,
    changes: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    for name in list_jars(dir) {
        if !matcher(&name) {
            continue;
        }
        let from = dir.join(&name);
        let mut disabled = from.as_os_str().to_os_string();
        disabled.push(".disabled");
        let to = PathBuf::from(disabled);
        match fs::rename(&from, &to) {
            Ok(()) => changes.push(format!("已禁用 {name}（{reason}）")),
            Err(err) => warnings.push(format!(
                "无法禁用 {name}（{reason}）：{err}。请手动把它改名成 .disabled。"
            )),
        }
    }
}

// ---------------------------------------------------------------- 下载

fn download_asset(
    url: &str,
    dest: &Path,
    file_name: &str,
    size: u64,
    progress: &mut Option<JoinProgress<'_>>,
) -> Result<(), String> {
    let safe_name = util::safe_file_name(file_name)
        .ok_or_else(|| format!("下载文件名不合法：{file_name}"))?;
    let dest = dest
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(&safe_name);
    let file_name = safe_name.as_str();
    let expect = if size > 0 {
        Some(DownloadExpect {
            size: Some(size),
            checksum: None,
        })
    } else {
        None
    };
    emit(progress, &format!("正在下载 {file_name}"), 0, size);
    match progress.as_deref_mut() {
        Some(callback) => {
            let label = format!("正在下载 {file_name}");
            downloader::download_file(
                url,
                &dest,
                Some(&mut |received: u64, total: u64| callback(&label, received, total)),
                expect.as_ref(),
            )
        }
        None => downloader::download_file(url, &dest, None, expect.as_ref()),
    }
}

fn github_asset(release: &Value, matcher: impl Fn(&str) -> bool) -> Option<(String, u64, String)> {
    let assets = release.get("assets")?.as_array()?;
    assets.iter().find_map(|asset| {
        let name = asset.get("name")?.as_str()?.to_string();
        if !matcher(&name) {
            return None;
        }
        let url = asset.get("browser_download_url")?.as_str()?.to_string();
        let size = asset.get("size").and_then(Value::as_u64).unwrap_or(0);
        Some((name, size, url))
    })
}

fn install_from_modrinth(
    layout: &ServerLayout,
    slug: &str,
    loader: &str,
    mc_version: &str,
    matcher: impl Fn(&str) -> bool,
    progress: &mut Option<JoinProgress<'_>>,
) -> Result<Option<String>, String> {
    let dir = mods_dir_of(layout)?;
    if let Some(existing) = list_jars(&dir).into_iter().find(|name| matcher(name)) {
        return Ok(Some(existing));
    }

    let mut versions = if !mc_version.is_empty() {
        registry::modrinth_versions(
            slug,
            &registry::ModrinthVersionFilter {
                game_version: Some(mc_version.to_string()),
                loader: Some(loader.to_string()),
            },
        )?
    } else {
        Vec::new()
    };
    if versions.is_empty() {
        versions = registry::modrinth_versions(
            slug,
            &registry::ModrinthVersionFilter {
                game_version: None,
                loader: Some(loader.to_string()),
            },
        )?;
    }

    let Some(version) = versions
        .iter()
        .find(|version| !version.file_url.is_empty() && !version.file_name.is_empty())
    else {
        return Ok(None);
    };
    download_asset(
        &version.file_url,
        &dir.join(&version.file_name),
        &version.file_name,
        version.file_size,
        progress,
    )?;
    Ok(Some(version.file_name.clone()))
}

/// Fabric 的 BungeeCord 桥接没有发在 Modrinth，从它自己的 GitHub Releases 取。
fn install_fabric_bungee(
    layout: &ServerLayout,
    progress: &mut Option<JoinProgress<'_>>,
) -> Result<Option<String>, String> {
    let dir = mods_dir_of(layout)?;
    // 注意排除 Lite：它只支持 Velocity，不能因为装了它就跳过 Bungee 桥接
    let existing = list_jars(&dir).into_iter().find(|name| {
        fabric_bungee_re().is_match(name) && !name.to_ascii_lowercase().contains("lite")
    });
    if let Some(existing) = existing {
        return Ok(Some(existing));
    }

    let release = downloader::get_json(
        "https://api.github.com/repos/disymayufei/Fabric-Bungeecord-Proxy/releases/latest",
    )?;
    let Some((name, size, url)) = github_asset(&release, |name| {
        let lower = name.to_ascii_lowercase();
        lower.ends_with(".jar") && !lower.contains("sources") && !lower.contains("javadoc")
    }) else {
        return Ok(None);
    };
    download_asset(&url, &dir.join(&name), &name, size, progress)?;
    Ok(Some(name))
}

/// ProxyForward 目前只发布了三个 Minecraft 版本的构建。
fn proxy_forward_supported(mc_version: &str) -> bool {
    proxy_forward_mc_re().is_match(mc_version)
}

fn install_proxy_forward(
    layout: &ServerLayout,
    mc_version: &str,
    mode: &str,
    secret: Option<&str>,
    progress: &mut Option<JoinProgress<'_>>,
) -> Result<Option<String>, String> {
    let dir = mods_dir_of(layout)?;
    let mut file = list_jars(&dir)
        .into_iter()
        .find(|name| proxyforward_re().is_match(name));

    if file.is_none() {
        let release = downloader::get_json(
            "https://api.github.com/repos/jirmjahu/proxyforward/releases/latest",
        )?;
        let targets: Vec<String> = if mc_version.starts_with("26.2") {
            vec!["26.2".to_string(), mc_version.to_string()]
        } else {
            vec![mc_version.to_string()]
        };
        let asset = github_asset(&release, |name| {
            if !proxyforward_fabric_re().is_match(name)
                || !name.to_ascii_lowercase().ends_with(".jar")
            {
                return false;
            }
            targets
                .iter()
                .any(|target| name.contains(&format!("+{target}")))
        });
        let Some((name, size, url)) = asset else {
            return Ok(None);
        };
        download_asset(&url, &dir.join(&name), &name, size, progress)?;
        file = Some(name);
    }

    let config_dir = layout
        .config_dir
        .clone()
        .unwrap_or_else(|| layout.core.join("config"));
    let secret_text = secret.unwrap_or("");
    let mode_value = format!("\"{mode}\"");
    let secret_value = format!("\"{secret_text}\"");
    let template = format!(
        "# \"bungee\" or \"velocity\" (use \"bungee\" for velocity legacy forwarding)\n\
         forwarding_mode = \"{mode}\"\n\n\
         # Only needed when forwarding_mode = \"velocity\"\n\
         velocity_secret = \"{secret_text}\"\n"
    );
    patch_toml_top(
        &config_dir.join("proxyforward.toml"),
        &[
            ("forwarding_mode", mode_value.as_str()),
            ("velocity_secret", secret_value.as_str()),
        ],
        &template,
    )?;
    Ok(file)
}

// ---------------------------------------------------------------- Fabric Loader

/// 从 zip 里读一个文件（Fabric 启动 jar 的 MANIFEST.MF）。
fn manifest_from_jar(jar: &[u8]) -> Option<String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(jar)).ok()?;
    let mut entry = archive.by_name("META-INF/MANIFEST.MF").ok()?;
    let mut manifest = String::new();
    entry.read_to_string(&mut manifest).ok()?;
    Some(manifest)
}

/// 从 Fabric 启动 jar 的 manifest 里读 Class-Path 指定的 Loader 版本。
pub fn fabric_loader_from_launcher(jar: &[u8]) -> Option<String> {
    let manifest = manifest_from_jar(jar)?;
    let mut lines: Vec<String> = Vec::new();
    for raw in manifest.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.starts_with(' ') && !lines.is_empty() {
            if let Some(last) = lines.last_mut() {
                last.push_str(&line[1..]);
            }
        } else {
            lines.push(line.to_string());
        }
    }
    let class_path = lines.iter().find(|line| class_path_re().is_match(line))?;
    let hit = loader_path_re().captures(class_path)?;
    Some(hit[1].to_string())
}

fn fabric_loader_version(layout: &ServerLayout) -> Option<String> {
    if let Ok(bytes) = fs::read(layout.core.join("fabric-server-launch.jar")) {
        if let Some(version) = fabric_loader_from_launcher(&bytes) {
            return Some(version);
        }
    }

    let base = layout
        .core
        .join("libraries")
        .join("net")
        .join("fabricmc")
        .join("fabric-loader");
    let entries = fs::read_dir(base).ok()?;
    let mut versions: Vec<(String, u64)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !loader_version_re().is_match(&name) {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            versions.push((name, util::mtime_ms(&meta)));
        }
    }
    versions.sort_by(|a, b| match a.1.cmp(&b.1) {
        std::cmp::Ordering::Equal => installers::compare_mc(&a.0, &b.0),
        other => other,
    });
    versions.last().map(|(version, _)| version.clone())
}

/// ProxyForward 的 class tweaker 是 v2，Loader 0.19 之前读不了。
pub fn loader_supports_proxy_forward(version: &str) -> bool {
    let mut parts = version.split('.');
    let major = parts
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|part| part.parse::<u32>().ok())
        .unwrap_or(0);
    major > 0 || minor >= 19
}

/// 安装器是独立 Java 进程，不会继承 Electron / 浏览器的代理设置。
/// 这里至少把环境变量里的代理转换成 JVM 参数；没有配置时退回系统代理探测。
fn env_proxy_info() -> Option<downloader::ProxyInfo> {
    const KEYS: &[&str] = &[
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];
    KEYS.iter()
        .filter_map(|key| std::env::var(key).ok())
        .find_map(|value| downloader::parse_proxy_url(&value))
}

fn run_process(command_name: &str, args: &[String], timeout: Duration) -> Result<(), String> {
    let mut command = Command::new(command_name);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("启动进程失败：{err}"))?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return Ok(());
                }
                let code = status
                    .code()
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "未知".to_string());
                return Err(format!("进程退出码 {code}"));
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("安装器超时".to_string());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(err) => return Err(format!("等待进程失败：{err}")),
        }
    }
}

/// 自动把 Fabric Loader 升到 ProxyForward 能读的版本。
///
/// ProxyForward 用了 classTweaker v2，Loader 0.19 之前会在启动时直接报
/// "Unsupported class tweaker format: v2"。这一步用官方安装器原地升级，
/// 只在后端停止时执行；失败不吞掉，转成一条可操作的警告。
fn ensure_fabric_loader(
    layout: &ServerLayout,
    mc_version: &str,
    opts: &JoinOptions,
    changes: &mut Vec<String>,
    warnings: &mut Vec<String>,
    progress: &mut Option<JoinProgress<'_>>,
) {
    let Some(before) = fabric_loader_version(layout) else {
        return;
    };
    if loader_supports_proxy_forward(&before) {
        return;
    }

    if opts.running {
        warnings.push(format!(
            "Fabric Loader {before} 太旧，ProxyForward 需要 0.19 以上。\
             服务端正在运行，停止后重新点一次「加入网络」即可自动更新。"
        ));
        return;
    }

    // 不是 CraftDesk 启动的服务器不会出现在 manager.isRunning 里；端口还在监听就说明它在跑
    let props = properties::parse_properties_file(&layout.server_properties.to_string_lossy());
    let port = properties::get_property(&props, "server-port")
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .or(layout.configured_port.filter(|port| *port > 0));
    if let Some(port) = port {
        if !port_free(port) {
            warnings.push(format!(
                "服务端端口 {port} 仍在监听，可能正在运行。为避免改坏运行中的实例，\
                 没有自动更新 Fabric Loader {before}；停止后重新点一次「加入网络」即可。"
            ));
            return;
        }
    }

    if !files::path_exists(
        &layout
            .core
            .join("server.jar")
            .to_string_lossy()
            .to_string(),
    ) {
        warnings.push(format!(
            "Fabric Loader {before} 太旧，但 core/server.jar 不存在，无法自动运行安装器。\
             请手动把 Fabric Loader 更新到 0.19 以上。"
        ));
        return;
    }

    let installer = std::env::temp_dir().join(format!(
        "craftdesk-fabric-installer-{FABRIC_INSTALLER_VERSION}.jar"
    ));
    if !installer.exists() {
        emit(progress, "正在下载 Fabric 安装器…", 0, 0);
        if let Err(err) = downloader::download_file(FABRIC_INSTALLER_URL, &installer, None, None) {
            warnings.push(format!(
                "Fabric Loader 自动更新失败：{err}。当前是 {before}，请手动更新到 0.19 以上。"
            ));
            return;
        }
    }

    emit(
        progress,
        &format!("正在更新 Fabric Loader {before} → {PROXYFORWARD_MIN_LOADER}…"),
        0,
        0,
    );
    let mut args: Vec<String> = downloader::proxy_jvm_args(env_proxy_info().as_ref());
    args.extend([
        "-jar".to_string(),
        installer.to_string_lossy().to_string(),
        "server".to_string(),
        "-dir".to_string(),
        layout.core.to_string_lossy().to_string(),
        "-mcversion".to_string(),
        mc_version.to_string(),
        "-loader".to_string(),
        PROXYFORWARD_MIN_LOADER.to_string(),
    ]);

    let java = opts
        .java_path
        .clone()
        .unwrap_or_else(|| "java".to_string());
    match run_process(&java, &args, Duration::from_secs(300)) {
        Ok(()) => match fabric_loader_version(layout) {
            Some(after) if loader_supports_proxy_forward(&after) => {
                changes.push(format!("Fabric Loader 已自动更新：{before} → {after}"));
            }
            other => warnings.push(format!(
                "Fabric Loader 自动更新后仍是 {}，请手动更新到 0.19 以上；\
                 否则 ProxyForward 启动会报 \"Unsupported class tweaker format: v2\"。",
                other.unwrap_or_else(|| "未知".to_string())
            )),
        },
        Err(err) => warnings.push(format!(
            "Fabric Loader 自动更新失败：{err}。当前是 {before}，请手动更新到 0.19 以上。"
        )),
    }
}

/// 实际安装的 Minecraft 版本。
///
/// 不能只信导入时记下的 `cfg.mcVersion`：Fabric 服务端经常被按 mods 目录里
/// 某个模组的文件名识别成旧版本。intermediary 目录名是 Fabric 自己写的，
/// 和启动日志里的 "Loading Minecraft x with Fabric Loader" 一样可靠。
pub fn detect_installed_mc_version(layout: &ServerLayout) -> Option<String> {
    let base = layout
        .core
        .join("libraries")
        .join("net")
        .join("fabricmc")
        .join("intermediary");
    if let Ok(entries) = fs::read_dir(base) {
        let mut versions: Vec<String> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                if mc_version_re().is_match(&name) {
                    Some(name)
                } else {
                    None
                }
            })
            .collect();
        if !versions.is_empty() {
            versions.sort_by(|a, b| installers::compare_mc(a, b));
            return versions.pop();
        }
    }

    let text = util::read_tail(&layout.core.join("logs").join("latest.log"), 262144);
    let hit = log_mc_re().captures(&text)?;
    Some(hit[1].to_string())
}

// ---------------------------------------------------------------- 后端配置

fn set_online_mode_off(
    layout: &ServerLayout,
    changes: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let path = layout.server_properties.to_string_lossy().to_string();
    let mut entries = properties::parse_properties_file(&path);
    if entries.is_empty() {
        entries.push(PropertiesEntry {
            key: "online-mode".to_string(),
            value: "false".to_string(),
            comment: None,
            important: true,
        });
        warnings.push(
            "没有读到 server.properties，只写入了 online-mode=false，首次启动后请再检查一次。"
                .to_string(),
        );
    } else if let Some(hit) = entries.iter_mut().find(|entry| entry.key == "online-mode") {
        hit.value = "false".to_string();
    } else {
        entries.push(PropertiesEntry {
            key: "online-mode".to_string(),
            value: "false".to_string(),
            comment: None,
            important: true,
        });
    }
    properties::write_properties(&path, &entries)?;
    changes.push("server.properties：online-mode=false".to_string());
    Ok(())
}

fn configure_paper(
    layout: &ServerLayout,
    format: &str,
    secret: Option<&str>,
    changes: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    if format == "bungee" {
        let path = layout.core.join("spigot.yml");
        patch_yaml_file(&path, &[(&["settings", "bungeecord"][..], "true")])?;
        changes.push("spigot.yml：settings.bungeecord=true".to_string());
        return Ok(());
    }

    let path = layout.core.join("config").join("paper-global.yml");
    let secret_owned = secret.map(str::to_string);
    let mut updates: Vec<(&[&str], &str)> = vec![
        (&["proxies", "velocity", "enabled"][..], "true"),
        (&["proxies", "velocity", "online-mode"][..], "false"),
    ];
    if let Some(value) = secret_owned.as_deref() {
        updates.push((&["proxies", "velocity", "secret"][..], value));
    }
    patch_yaml_file(&path, &updates)?;
    changes.push("paper-global.yml：proxies.velocity.enabled=true".to_string());
    if secret.is_none() {
        warnings.push(
            "代理端没有转发密钥，Paper 的 proxies.velocity.secret 暂时是空的。".to_string(),
        );
    }
    Ok(())
}

fn configure_fabric(
    layout: &ServerLayout,
    format: &str,
    secret: Option<&str>,
    mc_version: &str,
    opts: &JoinOptions,
    changes: &mut Vec<String>,
    warnings: &mut Vec<String>,
    progress: &mut Option<JoinProgress<'_>>,
) -> Result<(), String> {
    let config_dir = layout
        .config_dir
        .clone()
        .unwrap_or_else(|| layout.core.join("config"));
    fs::create_dir_all(&config_dir).map_err(|err| format!("创建 config 目录失败：{err}"))?;
    let mods = mods_dir_of(layout)?;

    if format == "bungee" {
        // 1.21.11 / 26.x 上 Fabric-Bungeecord-Proxy 的 mixin 已经对不上，
        // 会以 UserCacheMixin 找不到字段直接让服务端起不来，改用 ProxyForward。
        if proxy_forward_supported(mc_version) {
            let mut proxy_forward: Option<String> = None;
            match install_proxy_forward(layout, mc_version, "bungee", None, progress) {
                Ok(value) => proxy_forward = value,
                Err(err) => warnings.push(format!("自动下载 ProxyForward 失败：{err}")),
            }
            disable_jar(
                &mods,
                |name| fabric_lite_re().is_match(name),
                "BungeeCord 网络下 FabricProxy-Lite 会踢掉玩家",
                changes,
                warnings,
            );
            disable_jar(
                &mods,
                is_fabric_nonlite,
                "这个版本上 Fabric-Bungeecord-Proxy 与服务端不兼容",
                changes,
                warnings,
            );
            if let Some(file) = proxy_forward {
                changes.push(format!(
                    "已安装 {file}，并写入 config/proxyforward.toml（forwarding_mode=\"bungee\"）"
                ));
                ensure_fabric_loader(layout, mc_version, opts, changes, warnings, progress);
            } else {
                warnings.push(
                    "ProxyForward 没有装上。这个版本的旧桥接会让服务端崩溃，所以没有自动安装；\
                     玩家仍然能连接，但拿不到真实 UUID / 皮肤。可以手动从 GitHub Releases \
                     下载对应版本的 proxyforward-fabric。"
                        .to_string(),
                );
            }
            return Ok(());
        }

        let mut file: Option<String> = None;
        match install_fabric_bungee(layout, progress) {
            Ok(value) => file = value,
            Err(err) => warnings.push(format!("自动下载 Fabric-Bungeecord-Proxy 失败：{err}")),
        }
        // 无论桥接有没有装上，Lite 都必须停用：它接 Bungee 会直接踢人
        disable_jar(
            &mods,
            |name| fabric_lite_re().is_match(name),
            "BungeeCord 网络下 FabricProxy-Lite 会踢掉玩家",
            changes,
            warnings,
        );
        let Some(file) = file else {
            warnings.push(
                "没有自动装上 Fabric-Bungeecord-Proxy。请手动把支持 BungeeCord 的 Fabric 桥接模组放进 mods/，\
                 否则玩家会以离线身份进入。FabricProxy-Lite 只支持 Velocity，不能用于 BungeeCord。"
                    .to_string(),
            );
            return Ok(());
        };
        patch_toml_top(
            &config_dir.join("FabricProxy.toml"),
            &[
                ("BungeeCord", "true"),
                ("alwaysOfficialUUID", "false"),
                ("allowBypassProxy", "false"),
                ("secret", "''"),
            ],
            "BungeeCord = true\nalwaysOfficialUUID = false\nallowBypassProxy = false\nsecret = ''\n",
        )?;
        changes.push(format!(
            "已安装 {file}，并写入 config/FabricProxy.toml（BungeeCord=true）"
        ));
        return Ok(());
    }

    let mut file: Option<String> = None;
    match install_from_modrinth(
        layout,
        "fabricproxy-lite",
        "fabric",
        mc_version,
        |name| fabric_lite_re().is_match(name),
        progress,
    ) {
        Ok(value) => file = value,
        Err(err) => warnings.push(format!("自动下载 FabricProxy-Lite 失败：{err}")),
    }
    let Some(file) = file else {
        warnings.push(
            "没有自动装上 FabricProxy-Lite。请从 Modrinth 手动下载并放进 mods/，\
             再在 config/FabricProxy-Lite.toml 里填入代理端的 secret。"
                .to_string(),
        );
        return Ok(());
    };
    // Velocity 下保留 Lite，停用只支持 Bungee 的完整版桥接，避免两个模组抢握手
    disable_jar(
        &mods,
        is_fabric_nonlite,
        "Velocity 网络下应使用 FabricProxy-Lite",
        changes,
        warnings,
    );
    disable_jar(
        &mods,
        |name| proxyforward_re().is_match(name),
        "Velocity 网络下已使用 FabricProxy-Lite",
        changes,
        warnings,
    );
    let secret_text = secret.unwrap_or("");
    let secret_value = format!("\"{secret_text}\"");
    let template = format!(
        "secret = \"{secret_text}\"\nhackOnlineMode = true\nhackEarlySend = false\n\
         hackMessageChain = false\ndisconnectMessage = \"This server requires you to connect with Velocity.\"\n"
    );
    patch_toml_top(
        &config_dir.join("FabricProxy-Lite.toml"),
        &[("secret", secret_value.as_str()), ("hackOnlineMode", "true")],
        &template,
    )?;
    changes.push(format!(
        "已安装 {file}，并写入 config/FabricProxy-Lite.toml"
    ));
    Ok(())
}

fn configure_forge(
    layout: &ServerLayout,
    format: &str,
    secret: Option<&str>,
    mc_version: &str,
    loader: &str,
    changes: &mut Vec<String>,
    warnings: &mut Vec<String>,
    progress: &mut Option<JoinProgress<'_>>,
) -> Result<(), String> {
    let mut file: Option<String> = None;
    match install_from_modrinth(
        layout,
        "proxy-compatible-forge",
        loader,
        mc_version,
        |name| pcf_re().is_match(name),
        progress,
    ) {
        Ok(value) => file = value,
        Err(err) => warnings.push(format!("自动下载 ProxyCompatibleForge 失败：{err}")),
    }
    let Some(file) = file else {
        warnings.push(
            "没有自动装上 ProxyCompatibleForge。Forge / NeoForge 需要桥接模组才能接代理端：\
             可从 Modrinth 下载 Proxy Compatible Forge 放进 mods/，再配置 \
             config/proxy-compatible-forge.toml。"
                .to_string(),
        );
        return Ok(());
    };

    let config_dir = layout
        .config_dir
        .clone()
        .unwrap_or_else(|| layout.core.join("config"));
    let mode = if format == "bungee" {
        "\"LEGACY\""
    } else {
        "\"MODERN\""
    };
    let secret_value = format!("\"{}\"", secret.unwrap_or(""));
    let template = format!(
        "[forwarding]\nenabled = true\nmode = {mode}\nsecret = {secret_value}\n\
         approvedProxyHosts = []\n\n[crossStitch]\nenabled = true\n\
         forceWrappedArguments = []\nforceWrapVanillaArguments = false\n\n\
         [debug]\nenabled = false\n"
    );
    patch_toml_section(
        &config_dir.join("proxy-compatible-forge.toml"),
        "forwarding",
        &[
            ("enabled", "true"),
            ("mode", mode),
            ("secret", secret_value.as_str()),
        ],
        &template,
    )?;
    changes.push(format!(
        "已安装 {file}，并写入 config/proxy-compatible-forge.toml（{}）",
        if format == "bungee" {
            "LEGACY"
        } else {
            "MODERN"
        }
    ));

    let parts: Vec<u32> = mc_version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0))
        .collect();
    let major = parts.first().copied().unwrap_or(0);
    let minor = parts.get(1).copied().unwrap_or(0);
    if major == 1 && minor > 0 && minor < 14 {
        warnings.push(
            "这个 Forge 版本较老，PCF 可能还需要 MixinBootstrap / MixinBooter 等前置，\
             请按它的说明补装。"
                .to_string(),
        );
    }
    Ok(())
}

/// 代理端已接入的后端里是否有 Forge / NeoForge。
///
/// BungeeCord / Waterfall 的 `forge_support` 是一个全局开关：只要有一台 Forge
/// 后端就必须开；纯 Fabric 网络开着它，代理端会注入 FML 握手（legacy:fml|hs），
/// 干扰 Fabric 的注册表同步，表现为客户端被踢回「需要安装 Fabric API」。
fn proxy_forge_state(
    proxy_file: &VelocityFile,
    cfg: &ServerConfig,
    all_servers: Option<&[ServerConfig]>,
) -> (bool, bool) {
    if cfg.kind == "forge" || cfg.kind == "neoforge" {
        return (true, false);
    }
    if proxy_file.servers.is_empty() {
        return (false, false);
    }
    let Some(all_servers) = all_servers else {
        return (false, true);
    };
    if all_servers.is_empty() {
        return (false, true);
    }

    let mut kinds_by_port: HashMap<u16, String> = HashMap::new();
    for server in all_servers {
        if server.id == cfg.id || is_proxy_kind(&server.kind) {
            continue;
        }
        let layout = resolve_layout(server);
        if let Ok(port) = port_of(server, &layout) {
            kinds_by_port.insert(port, server.kind.clone());
        }
    }

    let mut has_forge = false;
    let mut unknown = false;
    for entry in &proxy_file.servers {
        if is_placeholder_proxy_entry(proxy_file, entry) {
            continue;
        }
        match kinds_by_port.get(&entry.port) {
            Some(kind) => {
                if kind == "forge" || kind == "neoforge" {
                    has_forge = true;
                }
            }
            None => unknown = true,
        }
    }
    (has_forge, unknown)
}

/// CraftDesk 新建 BungeeCord / Waterfall 时写入的占位 lobby。
fn is_placeholder_proxy_entry(
    proxy_file: &VelocityFile,
    entry: &crate::velocity::VelocityServerEntry,
) -> bool {
    proxy_file.format != "velocity"
        && entry.name == "lobby"
        && entry.address == "127.0.0.1:25566"
        && proxy_file
            .raw
            .contains("默认入口，请在 CraftDesk 里改成真实的后端地址")
}

fn configure_backend(
    cfg: &ServerConfig,
    layout: &ServerLayout,
    format: &str,
    secret: Option<&str>,
    mc_version: &str,
    opts: &JoinOptions,
    changes: &mut Vec<String>,
    warnings: &mut Vec<String>,
    progress: &mut Option<JoinProgress<'_>>,
) -> Result<(), String> {
    set_online_mode_off(layout, changes, warnings)?;

    match cfg.kind.as_str() {
        "paper" | "purpur" | "spigot" | "bukkit" => {
            configure_paper(layout, format, secret, changes, warnings)
        }
        "fabric" => configure_fabric(
            layout, format, secret, mc_version, opts, changes, warnings, progress,
        ),
        "forge" | "neoforge" => configure_forge(
            layout,
            format,
            secret,
            mc_version,
            if cfg.kind == "neoforge" {
                "neoforge"
            } else {
                "forge"
            },
            changes,
            warnings,
            progress,
        ),
        "vanilla" => {
            warnings.push(
                "原版服务端不支持代理端转发。玩家能进来，但拿不到真实 IP / UUID；\
                 需要转发的话请换成 Paper / Purpur，或安装 Fabric / Forge 的桥接模组。"
                    .to_string(),
            );
            Ok(())
        }
        other => {
            warnings.push(format!(
                "还不认识 {other} 类型的转发方式，只关闭了 online-mode，请手动检查后端的转发配置。"
            ));
            Ok(())
        }
    }
}

fn read_proxy(cfg: &ServerConfig) -> VelocityFile {
    if cfg.kind == "velocity" {
        crate::velocity::read_velocity_file(&cfg.dir)
    } else {
        crate::bungee::read_bungee_file(&cfg.dir)
    }
}

// ---------------------------------------------------------------- 入口

/// 把一台服务端接入某个代理端。
///
/// `all_servers` 用于挑一个真正没被占用的后端端口；`opts` 提供 Java 路径
/// 与运行状态。下载失败只会写进 warnings，不会让整个接入失败。
pub fn join_server_to_network(
    cfg: &ServerConfig,
    proxy_cfg: &ServerConfig,
    all_servers: Option<&[ServerConfig]>,
    opts: &JoinOptions,
    mut progress: Option<JoinProgress<'_>>,
) -> Result<Value, String> {
    if is_proxy_kind(&cfg.kind) {
        return Err("代理端不能再加入另一个代理端".to_string());
    }
    if !forwarding::may_have_backends(&proxy_cfg.kind) {
        return Err("目标不是代理端".to_string());
    }

    let backend_layout = resolve_layout(cfg);
    let proxy_layout = resolve_layout(proxy_cfg);
    let proxy_file = read_proxy(proxy_cfg);
    if !proxy_file.exists {
        let name = if proxy_cfg.kind == "velocity" {
            "velocity.toml"
        } else {
            "config.yml"
        };
        return Err(format!("代理端还没有生成 {name}。请先启动一次代理端。"));
    }

    let format = if proxy_file.format == "bungee" {
        "bungee"
    } else {
        "velocity"
    };
    let mut changes: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let proxy_online_mode: Option<bool>;
    let mut secret: Option<String> = proxy_file.secret.clone();

    /*
     * 后端不能和代理端（或其它服务器）用同一个端口。
     *
     * 这是最隐蔽的一种「进不去」：代理端先启动就占住端口，后端启动失败；
     * 后端先启动则代理端绑定失败。配置看起来一切正常，玩家只是连不上。
     */
    let mut port = port_of(cfg, &backend_layout)?;
    let original_address = format!("127.0.0.1:{port}");
    let mut used = match all_servers {
        Some(servers) => configured_ports(servers, &cfg.id),
        None => HashSet::new(),
    };
    if let Some(proxy_port) = proxy_layout.configured_port {
        used.insert(proxy_port);
    }
    if used.contains(&port) {
        let next = pick_free_port(port.saturating_add(1), &mut used)?;
        let properties_path = backend_layout
            .server_properties
            .to_string_lossy()
            .to_string();
        let mut props = properties::parse_properties_file(&properties_path);
        if let Some(hit) = props.iter_mut().find(|entry| entry.key == "server-port") {
            hit.value = next.to_string();
        } else {
            props.push(PropertiesEntry {
                key: "server-port".to_string(),
                value: next.to_string(),
                comment: None,
                important: true,
            });
        }
        properties::write_properties(&properties_path, &props)?;
        changes.push(format!(
            "后端端口 {port} 与代理端或其它服务器冲突，已自动改为 {next}"
        ));
        warnings.push("端口改了，需要重启这台后端才生效。".to_string());
        port = next;
    }
    let address = format!("127.0.0.1:{port}");

    // ---- 1. 代理端的 servers + 默认入口
    // 认已有条目时按别名、旧地址、新地址依次找：端口被自动改过时不能又加一条
    let same_address = proxy_file
        .servers
        .iter()
        .find(|server| !cfg.network_alias.is_empty() && server.name == cfg.network_alias)
        .or_else(|| {
            proxy_file
                .servers
                .iter()
                .find(|server| server.address == original_address)
        })
        .or_else(|| {
            proxy_file
                .servers
                .iter()
                .find(|server| server.address == address)
        })
        .cloned();
    let alias = match &same_address {
        Some(server) => server.name.clone(),
        None => {
            let existing: Vec<String> = proxy_file
                .servers
                .iter()
                .map(|server| server.name.clone())
                .collect();
            slug_alias(&cfg.name, &existing, port)
        }
    };
    let mut servers: Vec<ProxyServer> = proxy_file
        .servers
        .iter()
        .map(|server| ProxyServer {
            name: server.name.clone(),
            address: if server.name == alias {
                address.clone()
            } else {
                server.address.clone()
            },
        })
        .collect();
    if same_address.is_none() {
        servers.push(ProxyServer {
            name: alias.clone(),
            address: address.clone(),
        });
    }
    // 新后端也放进 try：原来那个默认入口不可用时，玩家还能落到这一台上
    let mut try_list = proxy_file.try_list.clone();
    if !try_list.contains(&alias) {
        try_list.push(alias.clone());
    }
    if proxy_file.try_list.is_empty() {
        warnings.push(format!(
            "代理端原本没有默认入口，已把 {alias} 设为玩家登录后的第一个服务器。"
        ));
    }
    proxy_config::write_proxy_servers(proxy_cfg, &servers, &try_list)?;
    changes.push(format!(
        "代理端 {}：已写入 {} → {}",
        if proxy_cfg.kind == "velocity" {
            "[servers]"
        } else {
            "servers:"
        },
        alias,
        address
    ));

    // ---- 2. 代理端开关
    if format == "bungee" {
        let mut updates = vec![
            VelocityUpdate {
                section: String::new(),
                key: "online_mode".to_string(),
                value: "false".to_string(),
                value_type: "boolean".to_string(),
            },
            VelocityUpdate {
                section: String::new(),
                key: "ip_forward".to_string(),
                value: "true".to_string(),
                value_type: "boolean".to_string(),
            },
        ];
        let mut applied = vec![
            "online_mode=false".to_string(),
            "ip_forward=true".to_string(),
        ];
        let (has_forge, unknown) = proxy_forge_state(&proxy_file, cfg, all_servers);

        if cfg.kind == "forge" || cfg.kind == "neoforge" {
            updates.push(VelocityUpdate {
                section: String::new(),
                key: "forge_support".to_string(),
                value: "true".to_string(),
                value_type: "boolean".to_string(),
            });
            applied.push("forge_support=true".to_string());
        } else if cfg.kind == "fabric" {
            if has_forge {
                // 全局开关无法同时满足 Forge 与 Fabric；不要偷偷改掉现有值，留给用户决定
                warnings.push(
                    "这个 BungeeCord / Waterfall 网络里还有 Forge 后端，forge_support 只能全局开启。\
                     Forge 与 Fabric 混在同一张 Bungee 网络里时，Fabric 可能因 FML 握手注入而注册表同步失败。\
                     建议把 Fabric 后端接到一个单独的 Velocity 网络。"
                        .to_string(),
                );
            } else if unknown {
                warnings.push(
                    "代理端里还有未导入 CraftDesk 的服务器，无法确认其中是否有 Forge，因此没有自动修改 \
                     forge_support。如果网络里全是 Fabric，请手动把 config.yml 的 forge_support 设为 false；\
                     有 Forge 的话应保持 true，并考虑把 Fabric 拆到 Velocity。"
                        .to_string(),
                );
            } else {
                updates.push(VelocityUpdate {
                    section: String::new(),
                    key: "forge_support".to_string(),
                    value: "false".to_string(),
                    value_type: "boolean".to_string(),
                });
                applied.push("forge_support=false（纯 Fabric 网络）".to_string());
                changes.push(
                    "检测到网络中没有 Forge 后端，已关闭 forge_support，避免 Waterfall 注入 FML 握手干扰 Fabric 客户端。"
                        .to_string(),
                );
            }
        }

        proxy_config::write_proxy_fields(proxy_cfg, &updates, true)?;
        proxy_online_mode = Some(false);
        changes.push(format!("代理端 config.yml：{}", applied.join("、")));
    } else {
        if secret.is_none() {
            let generated = uuid::Uuid::new_v4().simple().to_string();
            let secret_name = if proxy_file.secret_file.is_empty() {
                "forwarding.secret"
            } else {
                proxy_file.secret_file.as_str()
            };
            let secret_path = proxy_layout.core.join(secret_name);
            if let Some(parent) = secret_path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)
                        .map_err(|err| format!("创建转发密钥目录失败：{err}"))?;
                }
            }
            fs::write(&secret_path, format!("{generated}\n"))
                .map_err(|err| format!("写入转发密钥失败：{err}"))?;
            changes.push(format!("生成了代理端转发密钥：{secret_name}"));
            secret = Some(generated);
        }
        proxy_config::write_proxy_fields(
            proxy_cfg,
            &[
                VelocityUpdate {
                    section: String::new(),
                    key: "online-mode".to_string(),
                    value: "false".to_string(),
                    value_type: "boolean".to_string(),
                },
                VelocityUpdate {
                    section: String::new(),
                    key: "player-info-forwarding-mode".to_string(),
                    value: "modern".to_string(),
                    value_type: "string".to_string(),
                },
            ],
            false,
        )?;
        proxy_online_mode = Some(false);
        changes.push(
            "代理端 velocity.toml：online-mode=false、player-info-forwarding-mode=modern".to_string(),
        );
    }

    // ---- 3. 后端
    let mc_version =
        detect_installed_mc_version(&backend_layout).unwrap_or_else(|| cfg.mc_version.clone());
    configure_backend(
        cfg,
        &backend_layout,
        format,
        secret.as_deref(),
        &mc_version,
        opts,
        &mut changes,
        &mut warnings,
        &mut progress,
    )?;

    Ok(json!({
        "proxyId": proxy_cfg.id.clone(),
        "proxyName": proxy_cfg.name.clone(),
        "proxyKind": proxy_cfg.kind.clone(),
        "alias": alias,
        "address": address,
        "backendPort": port,
        "mcVersion": mc_version,
        "changes": changes,
        "warnings": warnings,
        "proxyOnlineMode": proxy_online_mode,
    }))
}

/// 在现有代理端配置里找这台服务器。
///
/// 有些服务器是在这个功能之前手动接进代理端的，`networkId` 还是空的；
/// 按端口扫一遍代理端的 servers 列表，用户仍然能看到「已加入」并且移出。
pub fn find_joined_network(cfg: &ServerConfig, servers: &[ServerConfig]) -> Option<Value> {
    if is_proxy_kind(&cfg.kind) {
        return None;
    }
    let layout = resolve_layout(cfg);
    let port = port_of(cfg, &layout).ok()?;

    for proxy in servers {
        if proxy.id == cfg.id || !is_proxy_kind(&proxy.kind) {
            continue;
        }
        let file = read_proxy(proxy);
        if !file.exists {
            continue;
        }
        if let Some(hit) = file.servers.iter().find(|server| server.port == port) {
            let proxy_value = serde_json::to_value(proxy).ok()?;
            return Some(json!({
                "proxy": proxy_value,
                "alias": hit.name.clone(),
            }));
        }
    }
    None
}

/// 从代理端配置里摘掉这台服务器；后端自己的文件保持原样。
pub fn leave_network(cfg: &ServerConfig, proxy_cfg: &ServerConfig) -> Result<Value, String> {
    let layout = resolve_layout(cfg);
    let port = port_of(cfg, &layout)?;
    let address = format!("127.0.0.1:{port}");
    let proxy_file = read_proxy(proxy_cfg);
    if !proxy_file.exists {
        return Ok(json!({
            "removed": false,
            "alias": "",
            "remaining": 0,
        }));
    }

    let hit = proxy_file
        .servers
        .iter()
        .find(|server| !cfg.network_alias.is_empty() && server.name == cfg.network_alias)
        .or_else(|| {
            proxy_file
                .servers
                .iter()
                .find(|server| server.address == address)
        })
        .cloned();
    let Some(hit) = hit else {
        return Ok(json!({
            "removed": false,
            "alias": "",
            "remaining": proxy_file.servers.len(),
        }));
    };

    let servers: Vec<ProxyServer> = proxy_file
        .servers
        .iter()
        .filter(|server| server.name != hit.name)
        .map(|server| ProxyServer {
            name: server.name.clone(),
            address: server.address.clone(),
        })
        .collect();
    let try_list: Vec<String> = proxy_file
        .try_list
        .iter()
        .filter(|name| **name != hit.name)
        .cloned()
        .collect();
    proxy_config::write_proxy_servers(proxy_cfg, &servers, &try_list)?;
    Ok(json!({
        "removed": true,
        "alias": hit.name,
        "remaining": servers.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "craftdesk-network-join-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_manifest_jar(manifest: &str) -> Vec<u8> {
        let mut buffer = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buffer);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            writer
                .start_file("META-INF/MANIFEST.MF", options)
                .unwrap();
            writer.write_all(manifest.as_bytes()).unwrap();
            writer.finish().unwrap();
        }
        buffer.into_inner()
    }

    #[test]
    fn patches_nested_yaml_paths() {
        let y1 = set_yaml_path(
            "proxies:\n  velocity:\n    enabled: false\n    online-mode: true\n",
            &["proxies", "velocity", "enabled"],
            "true",
        );
        assert!(y1.contains("    enabled: true"));

        let y2 = set_yaml_path(
            "settings:\n  bungeecord: false\n",
            &["settings", "bungeecord"],
            "true",
        );
        assert!(y2.contains("  bungeecord: true"));

        let y3 = set_yaml_path("", &["proxies", "velocity", "secret"], "a'b");
        assert!(y3.contains("proxies:\n  velocity:\n    secret:"));
        assert!(y3.contains("a''b"));

        let y4 = set_yaml_path(
            "proxies:\n  velocity:\n    enabled: true\nother: 1\n",
            &["proxies", "velocity", "secret"],
            "abc",
        );
        assert!(y4.contains("    secret: 'abc'\nother: 1"));
    }

    #[test]
    fn patches_toml_top_level_and_sections() {
        let t1 = set_toml_top_level("secret = \"\"\nhackOnlineMode = false\n", "secret", "\"x\"");
        assert!(t1.contains("secret = \"x\""));

        let t2 = set_toml_top_level("[forwarding]\nmode = \"MODERN\"\n", "secret", "\"s\"");
        assert!(t2.find("secret = \"s\"").unwrap() < t2.find("[forwarding]").unwrap());

        let t3 = set_toml_section(
            "[forwarding]\nmode = \"MODERN\"\n",
            "forwarding",
            &[("mode", "\"LEGACY\""), ("enabled", "true")],
        );
        assert!(t3.contains("mode = \"LEGACY\""));
        assert!(t3.contains("enabled = true"));
    }

    #[test]
    fn reads_fabric_loader_from_launcher_manifest() {
        let manifest = "Manifest-Version: 1.0\r\n\
             Main-Class: net.fabricmc.loader.impl.launch.server.FabricServerLauncher\r\n\
             Class-Path: libraries/org/ow2/asm/asm/9.10.1/asm-9.10.1.jar \
             libraries/net/fabricmc/fabric-lo\r\n\
             \x20ader/0.20.1/fabric-loader-0.20.1.jar\r\n";
        let jar = make_manifest_jar(manifest);
        assert_eq!(
            fabric_loader_from_launcher(&jar),
            Some("0.20.1".to_string())
        );
    }

    #[test]
    fn gates_proxy_forward_on_loader_version() {
        assert!(!loader_supports_proxy_forward("0.18.6"));
        assert!(loader_supports_proxy_forward("0.19.0"));
        assert!(loader_supports_proxy_forward("0.20.1"));
        assert!(loader_supports_proxy_forward("1.0.0"));
    }

    #[test]
    fn joins_paper_backend_and_maintains_priorities() {
        use crate::proxy_setup::{ProxyKind, ProxySetupInput};

        let proxy_dir = temp_dir("proxy");
        let paper_dir = temp_dir("paper");
        let config = crate::proxy_setup::bungee_config_yaml(&ProxySetupInput {
            kind: ProxyKind::Bungeecord,
            port: 45123,
            motd: "test".to_string(),
            online_mode: true,
        });
        fs::write(proxy_dir.join("config.yml"), config).unwrap();
        fs::write(
            paper_dir.join("server.properties"),
            "server-port=25666\nonline-mode=true\nmotd=keep me\n",
        )
        .unwrap();
        fs::write(
            paper_dir.join("spigot.yml"),
            "settings:\n  bungeecord: false\n  save-user-cache-on-stop-only: false\n",
        )
        .unwrap();

        let proxy = ServerConfig {
            id: "proxy".to_string(),
            name: "入口".to_string(),
            dir: proxy_dir.to_string_lossy().to_string(),
            kind: "bungeecord".to_string(),
            ..Default::default()
        };
        let paper = ServerConfig {
            id: "paper".to_string(),
            name: "Survival".to_string(),
            dir: paper_dir.to_string_lossy().to_string(),
            kind: "paper".to_string(),
            mc_version: "1.20.1".to_string(),
            ..Default::default()
        };

        let result =
            join_server_to_network(&paper, &proxy, None, &JoinOptions::default(), None)
                .expect("join");

        assert_eq!(result["alias"].as_str(), Some("survival"));
        assert_eq!(result["address"].as_str(), Some("127.0.0.1:25666"));
        assert_eq!(result["backendPort"].as_u64(), Some(25666));

        let parsed = crate::bungee::read_bungee_file(&proxy.dir);
        assert!(parsed
            .servers
            .iter()
            .any(|server| server.name == "survival" && server.address == "127.0.0.1:25666"));
        assert_eq!(
            parsed.try_list,
            vec!["lobby".to_string(), "survival".to_string()]
        );

        let spigot = fs::read_to_string(paper_dir.join("spigot.yml")).unwrap();
        assert!(spigot.contains("  bungeecord: true"));
        assert!(spigot.contains("save-user-cache-on-stop-only: false"));

        let props = fs::read_to_string(paper_dir.join("server.properties")).unwrap();
        assert!(props.contains("online-mode=false"));
        assert!(props.contains("motd=keep me"));

        let proxy_text = fs::read_to_string(proxy_dir.join("config.yml")).unwrap();
        assert!(proxy_text.contains("online_mode: false"));
        assert!(proxy_text.contains("ip_forward: true"));
        assert!(proxy_text.contains("- survival"));

        let _ = fs::remove_dir_all(&proxy_dir);
        let _ = fs::remove_dir_all(&paper_dir);
    }

    #[test]
    fn leave_removes_alias_and_priorities() {
        let proxy_dir = temp_dir("leave-proxy");
        let backend_dir = temp_dir("leave-backend");
        let config = "online_mode: true\n\
                      servers:\n\
                      \x20 lobby:\n\
                      \x20   address: localhost:25565\n\
                      \x20 survival:\n\
                      \x20   address: 127.0.0.1:25666\n\
                      listeners:\n\
                      - query_port: 25577\n\
                      \x20 priorities:\n\
                      \x20 - lobby\n\
                      \x20 - survival\n\
                      \x20 host: 0.0.0.0:25577\n";
        fs::write(proxy_dir.join("config.yml"), config).unwrap();
        fs::write(backend_dir.join("server.properties"), "server-port=25666\n").unwrap();

        let proxy = ServerConfig {
            id: "proxy".to_string(),
            name: "入口".to_string(),
            dir: proxy_dir.to_string_lossy().to_string(),
            kind: "bungeecord".to_string(),
            ..Default::default()
        };
        let backend = ServerConfig {
            id: "paper".to_string(),
            name: "Survival".to_string(),
            dir: backend_dir.to_string_lossy().to_string(),
            kind: "paper".to_string(),
            network_alias: "survival".to_string(),
            ..Default::default()
        };

        let result = leave_network(&backend, &proxy).expect("leave");
        assert_eq!(result["removed"], true);
        assert_eq!(result["alias"].as_str(), Some("survival"));
        assert_eq!(result["remaining"].as_u64(), Some(1));

        let parsed = crate::bungee::read_bungee_file(&proxy.dir);
        assert_eq!(parsed.servers.len(), 1);
        assert_eq!(parsed.try_list, vec!["lobby".to_string()]);
        assert!(parsed.servers.iter().all(|server| server.name != "survival"));

        let _ = fs::remove_dir_all(&proxy_dir);
        let _ = fs::remove_dir_all(&backend_dir);
    }

    #[test]
    fn detects_installed_mc_version_from_intermediary() {
        let dir = temp_dir("intermediary");
        let intermediary = dir
            .join("libraries")
            .join("net")
            .join("fabricmc")
            .join("intermediary");
        fs::create_dir_all(intermediary.join("1.21.5")).unwrap();
        fs::create_dir_all(intermediary.join("1.21.11")).unwrap();
        let layout = ServerLayout {
            root: dir.clone(),
            core: dir.clone(),
            core_rel: String::new(),
            is_mcdr: false,
            mcdr_start_command: None,
            mcdr_plugins_dir: None,
            mcdr_config_dir: None,
            mcdr_config_file: None,
            mc_plugins_dir: None,
            mods_dir: None,
            config_dir: None,
            server_properties: dir.join("server.properties"),
            players_dir: dir.clone(),
            is_proxy: false,
            proxy_config_file: None,
            configured_port: None,
        };
        assert_eq!(
            detect_installed_mc_version(&layout),
            Some("1.21.11".to_string())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_supports_proxy_forward_on_listed_mc_versions() {
        assert!(proxy_forward_supported("1.21.11"));
        assert!(proxy_forward_supported("26.1.2"));
        assert!(proxy_forward_supported("26.2"));
        assert!(proxy_forward_supported("26.2.1"));
        assert!(!proxy_forward_supported("1.20.1"));
        assert!(!proxy_forward_supported("1.21.5"));
    }
}
