//! Ported from src/main/velocity.ts
//!
//! velocity.toml 的读写。
//!
//! 这个文件里注释比配置本身还长——序列化重写会把用户看得懂的说明全冲掉。
//! 所以按行解析，只替换值，注释和空行原样保留。

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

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
    section_re = r"^\[([^\]]+)\]$";
    kv_re = r#"^([A-Za-z0-9_."'-]+)\s*=\s*(.*)$"#;
    address_re = r"^(.*):(\d+)$";
    try_item_re = r#"["']([^"']+)["']"#;
    section_header_re = r"^\s*\[[^\]]+\]\s*$";
    bare_name_re = r"^[A-Za-z0-9_-]+$";
}

/// 一个可编辑字段。注释和行区间都保留，写回时靠它们定位。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TomlField {
    /// 所在的段，空字符串表示顶层
    pub section: String,
    pub key: String,
    /// 去掉引号后的值，用于界面展示与编辑
    pub value: String,
    /// 文件里的原始写法
    pub raw_value: String,
    #[serde(rename = "type")]
    pub value_type: String,
    /// 紧挨在这个键上方的注释
    pub comment: String,
    /// 在文件里占用的行区间，多行数组会跨行
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VelocityServerEntry {
    pub name: String,
    pub address: String,
    pub host: String,
    pub port: u16,
}

/// [forced-hosts] 的一条：域名 → 固定后端（按顺序尝试）。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyForcedHost {
    pub host: String,
    pub targets: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct VelocityParseResult {
    pub fields: Vec<TomlField>,
    pub servers: Vec<VelocityServerEntry>,
    pub try_list: Vec<String>,
    pub forced_hosts: Vec<ProxyForcedHost>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VelocityFile {
    pub path: String,
    pub exists: bool,
    pub format: String,
    pub fields: Vec<TomlField>,
    pub servers: Vec<VelocityServerEntry>,
    pub try_list: Vec<String>,
    pub forced_hosts: Vec<ProxyForcedHost>,
    /// forwarding.secret 的内容
    pub secret: Option<String>,
    pub secret_file: String,
    pub raw: String,
}

/// 界面传上来的字段更新。section 为空表示顶层。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VelocityUpdate {
    pub section: String,
    pub key: String,
    pub value: String,
    #[serde(rename = "type")]
    pub value_type: String,
}

/// 写回 [servers] 时使用的最小条目。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyServer {
    pub name: String,
    pub address: String,
}

fn split_lines(raw: &str) -> Vec<String> {
    raw.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect()
}

fn detect_type(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with('"') || t.starts_with('\'') {
        "string".into()
    } else if t == "true" || t == "false" {
        "boolean".into()
    } else if t.starts_with('[') {
        "array".into()
    } else {
        "number".into()
    }
}

fn unquote(raw: &str) -> String {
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

/// 把界面上的值还原成 TOML 字面量
fn to_raw(value: &str, value_type: &str) -> String {
    match value_type {
        "string" => {
            // 里面已经带引号就不要再套一层
            let t = value.trim();
            if t.len() >= 2 {
                let first = t.chars().next().unwrap_or('\0');
                let last = t.chars().last().unwrap_or('\0');
                if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
                    return t.to_string();
                }
            }
            toml_quote(value)
        }
        "boolean" => {
            if value == "true" {
                "true".into()
            } else {
                "false".into()
            }
        }
        "array" => {
            if value.trim().starts_with('[') {
                value.trim().to_string()
            } else {
                format!("[{value}]")
            }
        }
        _ => {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                if let Ok(n) = trimmed.parse::<f64>() {
                    if n.is_finite() {
                        return format!("{n}");
                    }
                }
            }
            value.to_string()
        }
    }
}

fn strip_comment_marker(trimmed: &str) -> String {
    let rest = trimmed.trim_start_matches('#');
    let rest = match rest.chars().next() {
        Some(ch) if ch.is_whitespace() => &rest[ch.len_utf8()..],
        _ => rest,
    };
    rest.to_string()
}

/// 按行解析，每段值都记住自己在文件里的行区间
pub fn parse_velocity_toml(raw: &str) -> VelocityParseResult {
    let lines = split_lines(raw);
    let mut fields: Vec<TomlField> = Vec::new();
    let mut section = String::new();
    let mut pending_comments: Vec<String> = Vec::new();

    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();

        if trimmed.is_empty() {
            pending_comments.clear();
            i += 1;
            continue;
        }
        if trimmed.starts_with('#') {
            pending_comments.push(strip_comment_marker(trimmed));
            i += 1;
            continue;
        }

        if let Some(caps) = section_re().captures(trimmed) {
            section = caps[1].to_string();
            pending_comments.clear();
            i += 1;
            continue;
        }

        let Some(caps) = kv_re().captures(trimmed) else {
            pending_comments.clear();
            i += 1;
            continue;
        };

        let key = unquote(&caps[1]);
        let start_line = i;
        let mut end_line = i;
        let mut value_text = caps[2].to_string();

        // 多行数组：一直读到收尾的 ]
        if value_text.trim().starts_with('[') && !value_text.contains(']') {
            let mut parts = vec![value_text.clone()];
            let mut j = i + 1;
            while j < lines.len() {
                parts.push(lines[j].clone());
                if lines[j].contains(']') {
                    break;
                }
                j += 1;
            }
            value_text = parts.join("\n");
            end_line = j;
            i = j; // 跳掉已消费的行
        }

        let value_type = detect_type(&value_text);
        let value = if value_type == "array" {
            value_text.clone()
        } else {
            unquote(&value_text)
        };
        fields.push(TomlField {
            section: section.clone(),
            key,
            value,
            raw_value: value_text,
            value_type,
            comment: pending_comments.join("\n"),
            start_line,
            end_line,
        });
        pending_comments.clear();
        i += 1;
    }

    let mut servers: Vec<VelocityServerEntry> = Vec::new();
    for field in &fields {
        if field.section != "servers" || (field.key == "try" && field.value_type == "array") {
            continue;
        }
        if field.value_type != "string" {
            continue;
        }
        let (host, port) = match address_re().captures(&field.value) {
            Some(caps) => (
                caps[1].to_string(),
                caps[2].parse::<u16>().unwrap_or(0),
            ),
            None => (field.value.clone(), 0),
        };
        servers.push(VelocityServerEntry {
            name: field.key.clone(),
            address: field.value.clone(),
            host,
            port,
        });
    }

    let forced_hosts = fields
        .iter()
        .filter(|field| field.section == "forced-hosts" && field.value_type == "array")
        .map(|field| ProxyForcedHost {
            host: field.key.clone(),
            targets: try_item_re()
                .captures_iter(&field.value)
                .map(|caps| caps[1].to_string())
                .collect(),
        })
        .collect::<Vec<_>>();

    let try_list = fields
        .iter()
        .find(|field| field.section == "servers" && field.key == "try")
        .map(|field| {
            try_item_re()
                .captures_iter(&field.value)
                .map(|caps| caps[1].to_string())
                .collect()
        })
        .unwrap_or_default();

    VelocityParseResult {
        fields,
        servers,
        try_list,
        forced_hosts,
    }
}

/// 读 velocity.toml + forwarding.secret
pub fn read_velocity_file(dir: &str) -> VelocityFile {
    let path = Path::new(dir).join("velocity.toml");
    let (raw, exists) = match fs::read(&path) {
        Ok(bytes) => (crate::util::read_text_lossy(&bytes), true),
        Err(_) => (String::new(), false),
    };

    let parsed = parse_velocity_toml(&raw);

    let mut secret_file = "forwarding.secret".to_string();
    if let Some(field) = parsed
        .fields
        .iter()
        .find(|field| field.section.is_empty() && field.key == "forwarding-secret-file")
    {
        if !field.value.is_empty() {
            secret_file = field.value.clone();
        }
    }

    // forwarding.secret 里就是裸密钥，可能有换行
    let secret = fs::read(Path::new(dir).join(&secret_file))
        .ok()
        .map(|bytes| crate::util::read_text_lossy(&bytes).trim().to_string())
        .filter(|value| !value.is_empty());

    VelocityFile {
        path: path.to_string_lossy().to_string(),
        exists,
        format: "velocity".into(),
        fields: parsed.fields,
        servers: parsed.servers,
        try_list: parsed.try_list,
        forced_hosts: parsed.forced_hosts,
        secret,
        secret_file,
        raw,
    }
}

/// 与前端 types.ts 的 VelocityFile 对齐的 JSON。
pub fn read_velocity_value(dir: &str) -> Value {
    serde_json::to_value(read_velocity_file(dir)).unwrap_or_else(|_| json!({}))
}

fn leading_whitespace(line: &str) -> String {
    line.chars().take_while(|ch| ch.is_whitespace()).collect()
}

/// 批量写回字段。先重新解析一次拿到最新的行号，避免界面上的行号与磁盘错位。
pub fn write_velocity_fields_into_text(raw: &str, updates: &[VelocityUpdate]) -> String {
    let mut lines = split_lines(raw);
    let parsed = parse_velocity_toml(raw);

    let mut targets: Vec<(&VelocityUpdate, &TomlField)> = Vec::new();
    for update in updates {
        if let Some(field) = parsed
            .fields
            .iter()
            .find(|field| field.section == update.section && field.key == update.key)
        {
            targets.push((update, field));
        }
    }

    // 从后往前改，前面的行号才不会被打乱
    targets.sort_by(|a, b| b.1.start_line.cmp(&a.1.start_line));

    for (update, field) in targets {
        let raw_value = to_raw(&update.value, &update.value_type);
        let indent = lines
            .get(field.start_line)
            .map(|line| leading_whitespace(line))
            .unwrap_or_default();
        let start = field.start_line.min(lines.len());
        let end = (field.end_line + 1).min(lines.len());
        if start >= end {
            continue;
        }
        // 多行数组压成一行，比保留原来的缩进写法更不容易出错
        lines.splice(
            start..end,
            [format!("{indent}{} = {}", field.key, raw_value)],
        );
    }

    lines.join("\n")
}

pub fn write_velocity_file(dir: &str, updates: &[VelocityUpdate]) -> Result<(), String> {
    let path = Path::new(dir).join("velocity.toml");
    let raw = fs::read(&path)
        .map(|bytes| crate::util::read_text_lossy(&bytes))
        .map_err(|err| format!("读取 velocity.toml 失败: {err}"))?;
    let out = write_velocity_fields_into_text(&raw, updates);
    fs::write(&path, out).map_err(|err| format!("写入 velocity.toml 失败: {err}"))
}

/// 重写 [servers] 段。这一段是机器管理的，整段替换，但段头上方那段给用户看的说明注释保留下来。
pub fn write_velocity_servers_into_text(
    raw: &str,
    servers: &[ProxyServer],
    try_list: &[String],
) -> Result<String, String> {
    let mut lines = split_lines(raw);

    let section_start = lines
        .iter()
        .position(|line| line.trim() == "[servers]")
        .ok_or_else(|| "velocity.toml 里没有 [servers] 段".to_string())?;

    // 找到下一个段头或文件末尾
    let mut section_end = lines.len();
    for (i, line) in lines.iter().enumerate().skip(section_start + 1) {
        if section_header_re().is_match(line) {
            section_end = i;
            break;
        }
    }

    // 保留段头之后、第一个键之前的那段说明注释
    let mut leading_comments: Vec<String> = Vec::new();
    for line in lines
        .iter()
        .take(section_end)
        .skip(section_start + 1)
    {
        if line.trim().starts_with('#') {
            leading_comments.push(line.clone());
        } else {
            break;
        }
    }

    // 名称带特殊字符时要用引号包起来，否则 Velocity 解析会出错
    let write_name = |name: &str| {
        if bare_name_re().is_match(name) {
            name.to_string()
        } else {
            format!("\"{name}\"")
        }
    };

    let mut body: Vec<String> = vec![String::new()];
    body.extend(leading_comments);
    body.push(String::new());
    for server in servers {
        body.push(format!("{} = \"{}\"", write_name(&server.name), server.address));
    }
    body.push(String::new());
    body.push(String::new());
    body.push(
        "# In what order we should try servers when a player logs in or is kicked from a server."
            .into(),
    );
    body.push("try = [".into());
    // TOML 数组的每个元素都必须用逗号分隔；Velocity 的解析器会直接报
    // Invalid separator '"' in array，然后拒绝启动。末尾留逗号是合法的。
    for name in try_list {
        body.push(format!("    \"{name}\","));
    }
    body.push("]".into());
    body.push(String::new());

    let start = section_start + 1;
    let end = section_end.min(lines.len());
    lines.splice(start..end, body);
    Ok(lines.join("\n"))
}

pub fn write_velocity_servers(
    dir: &str,
    servers: &[ProxyServer],
    try_list: &[String],
) -> Result<(), String> {
    let path = Path::new(dir).join("velocity.toml");
    let raw = fs::read(&path)
        .map(|bytes| crate::util::read_text_lossy(&bytes))
        .map_err(|err| format!("读取 velocity.toml 失败: {err}"))?;
    let out = write_velocity_servers_into_text(&raw, servers, try_list)?;
    fs::write(&path, out).map_err(|err| format!("写入 velocity.toml 失败: {err}"))
}

fn toml_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 重写 [forced-hosts]。整段由界面管理：删掉一条就是删掉一行，
/// 而不是像普通字段那样只能改成空值。
pub fn write_velocity_forced_hosts_into_text(
    raw: &str,
    hosts: &[ProxyForcedHost],
) -> String {
    let mut lines = split_lines(raw);
    let existing = lines
        .iter()
        .position(|line| line.trim() == "[forced-hosts]");

    let section_end = existing
        .map(|start| {
            lines
                .iter()
                .enumerate()
                .skip(start + 1)
                .find(|(_, line)| section_header_re().is_match(line))
                .map(|(i, _)| i)
                .unwrap_or(lines.len())
        })
        .unwrap_or(lines.len());
    // 段头下方的说明注释是给整段看的，不能跟着第一条一起被删
    let leading: Vec<String> = existing
        .map(|start| {
            lines
                .iter()
                .take(section_end)
                .skip(start + 1)
                .take_while(|line| line.trim().starts_with('#'))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let leading_set: std::collections::HashSet<String> = leading
        .iter()
        .map(|line| line.trim_start_matches('#').trim().to_string())
        .collect();

    // 保留每条上面原有的说明注释（按域名匹配）；删掉条目时注释一起删。
    let comments: HashMap<String, String> = parse_velocity_toml(raw)
        .fields
        .iter()
        .filter(|field| field.section == "forced-hosts" && !field.comment.is_empty())
        .map(|field| (field.key.to_ascii_lowercase(), field.comment.clone()))
        .collect();

    let body = {
        let mut body: Vec<String> = vec![String::new()];
        for host in hosts {
            if let Some(comment) = comments.get(&host.host.trim().to_ascii_lowercase()) {
                for line in comment.lines() {
                    if !leading_set.contains(line.trim()) {
                        body.push(format!("# {line}"));
                    }
                }
            }
            let targets = host
                .targets
                .iter()
                .map(|target| toml_quote(target))
                .collect::<Vec<_>>()
                .join(", ");
            body.push(format!("{} = [{}]", toml_quote(host.host.trim()), targets));
        }
        body.push(String::new());
        body
    };

    if let Some(start) = existing {
        let mut replacement = leading;
        replacement.extend(body);
        lines.splice(start + 1..section_end, replacement);
    } else if !hosts.is_empty() {
        if lines.last().map(|line| !line.trim().is_empty()).unwrap_or(false) {
            lines.push(String::new());
        }
        lines.push("[forced-hosts]".into());
        lines.push("# 玩家使用这些主机名连接时，固定转发到指定后端。".into());
        lines.extend(body);
    }
    lines.join("\n")
}

pub fn write_velocity_forced_hosts(
    dir: &str,
    hosts: &[ProxyForcedHost],
) -> Result<(), String> {
    let path = Path::new(dir).join("velocity.toml");
    let raw = fs::read(&path)
        .map(|bytes| crate::util::read_text_lossy(&bytes))
        .map_err(|err| format!("读取 velocity.toml 失败: {err}"))?;
    let out = write_velocity_forced_hosts_into_text(&raw, hosts);
    fs::write(&path, out).map_err(|err| format!("写入 velocity.toml 失败: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field<'a>(parsed: &'a VelocityParseResult, key: &str) -> Option<&'a TomlField> {
        parsed.fields.iter().find(|field| field.key == key)
    }

    #[test]
    fn parses_multiline_arrays() {
        let raw = "bind = \"0.0.0.0:25577\"\n[servers]\ntry = [\n    \"lobby\",\n    \"parkour\",\n]\n";
        let parsed = parse_velocity_toml(raw);

        let try_field = field(&parsed, "try").expect("try field");
        assert_eq!(try_field.value_type, "array");
        assert_eq!(try_field.start_line, 2);
        assert_eq!(try_field.end_line, 5);
        assert_eq!(parsed.try_list, vec!["lobby", "parkour"]);
    }

    #[test]
    fn round_trips_fields_and_preserves_comments() {
        let raw = "# bind comment\nbind = \"0.0.0.0:25577\"\n# motd comment\nmotd = \"Hello\"\nshow-max-players = 500\nonline-mode = true\n[servers]\ntry = [\n    \"lobby\",\n]\n";
        let updates = vec![
            VelocityUpdate {
                section: String::new(),
                key: "bind".into(),
                value: "0.0.0.0:25566".into(),
                value_type: "string".into(),
            },
            VelocityUpdate {
                section: String::new(),
                key: "motd".into(),
                value: "我的跨服入口".into(),
                value_type: "string".into(),
            },
            VelocityUpdate {
                section: String::new(),
                key: "show-max-players".into(),
                value: "1000".into(),
                value_type: "number".into(),
            },
            VelocityUpdate {
                section: String::new(),
                key: "online-mode".into(),
                value: "false".into(),
                value_type: "boolean".into(),
            },
            VelocityUpdate {
                section: "servers".into(),
                key: "try".into(),
                value: "[\"lobby\", \"survival\"]".into(),
                value_type: "array".into(),
            },
        ];

        let out = write_velocity_fields_into_text(raw, &updates);
        assert!(out.contains("# bind comment"));
        assert!(out.contains("bind = \"0.0.0.0:25566\""));
        assert!(out.contains("show-max-players = 1000"));
        assert!(out.contains("online-mode = false"));

        let parsed = parse_velocity_toml(&out);
        assert_eq!(field(&parsed, "bind").unwrap().value, "0.0.0.0:25566");
        assert_eq!(field(&parsed, "motd").unwrap().value, "我的跨服入口");
        assert_eq!(field(&parsed, "show-max-players").unwrap().value, "1000");
        assert_eq!(field(&parsed, "online-mode").unwrap().value, "false");
        assert_eq!(parsed.try_list, vec!["lobby", "survival"]);
    }

    #[test]
    fn parses_and_rewrites_forced_hosts() {
        let raw = "bind = \"0.0.0.0:25577\"

[forced-hosts]
# Configure your forced hosts here.
\"lobby.example.com\" = [\"lobby\"]
\"factions.example.com\" = [\"factions\", \"lobby\"]

[servers]
try = [\"lobby\"]
";
        let parsed = parse_velocity_toml(raw);
        assert_eq!(parsed.forced_hosts.len(), 2);
        assert_eq!(parsed.forced_hosts[1].targets, vec!["factions", "lobby"]);

        let out = write_velocity_forced_hosts_into_text(
            raw,
            &[
                ProxyForcedHost {
                    host: "play.example.com".into(),
                    targets: vec!["survival".into()],
                },
                ProxyForcedHost {
                    host: "mini.example.com".into(),
                    targets: vec!["mini".into()],
                },
            ],
        );
        assert!(out.contains("# Configure your forced hosts here."));
        assert!(out.contains("\"play.example.com\" = [\"survival\"]"));
        assert!(!out.contains("lobby.example.com"));
        assert!(out.contains("[servers]"));

        let removed = write_velocity_forced_hosts_into_text(&out, &[]);
        assert!(!removed.contains("play.example.com"));
        assert!(removed.contains("[forced-hosts]"));
    }

    #[test]
    fn creates_forced_hosts_section_when_missing() {
        let raw = "bind = \"0.0.0.0:25577\"
";
        let out = write_velocity_forced_hosts_into_text(
            raw,
            &[ProxyForcedHost {
                host: "lobby.example.com".into(),
                targets: vec!["lobby".into()],
            }],
        );
        assert!(out.contains("[forced-hosts]"));
        assert!(out.contains("\"lobby.example.com\" = [\"lobby\"]"));
    }

    #[test]
    fn writes_velocity_servers_with_commas() {
        let raw = "# head\n[servers]\n# Define your servers here.\ntry = []\n";
        let out = write_velocity_servers_into_text(
            raw,
            &[
                ProxyServer {
                    name: "lobby".into(),
                    address: "127.0.0.1:25570".into(),
                },
                ProxyServer {
                    name: "parkour".into(),
                    address: "127.0.0.1:25571".into(),
                },
            ],
            &["lobby".into(), "parkour".into()],
        )
        .expect("rewrite");

        assert!(out.contains("# Define your servers here."));
        assert!(out.contains("\"lobby\","));
        assert!(out.contains("\"parkour\","));

        let parsed = parse_velocity_toml(&out);
        assert_eq!(parsed.try_list, vec!["lobby", "parkour"]);
        assert_eq!(parsed.servers.len(), 2);
        assert_eq!(parsed.servers[0].port, 25570);
    }

    #[test]
    fn reads_secret_file_and_round_trips_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "craftdesk-velocity-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).unwrap();
        let raw = "bind = \"0.0.0.0:25577\"\nforwarding-secret-file = \"custom.secret\"\n[servers]\ntry = []\n";
        fs::write(dir.join("velocity.toml"), raw).unwrap();
        fs::write(dir.join("custom.secret"), "  abc123 \r\n").unwrap();

        let file = read_velocity_file(dir.to_str().unwrap());
        assert!(file.exists);
        assert_eq!(file.format, "velocity");
        assert_eq!(file.secret_file, "custom.secret");
        assert_eq!(file.secret.as_deref(), Some("abc123"));

        write_velocity_file(
            dir.to_str().unwrap(),
            &[VelocityUpdate {
                section: String::new(),
                key: "bind".into(),
                value: "0.0.0.0:25566".into(),
                value_type: "string".into(),
            }],
        )
        .unwrap();
        let reread = read_velocity_file(dir.to_str().unwrap());
        assert_eq!(reread.fields[0].value, "0.0.0.0:25566");

        let _ = fs::remove_dir_all(&dir);
    }
}
