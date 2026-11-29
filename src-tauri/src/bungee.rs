//! Ported from src/main/bungee.ts
//!
//! BungeeCord / Waterfall 的 config.yml 读写。
//!
//! 和 velocity.toml 一样，这个文件里的注释是给用户看的（官方模板有几十行说明），
//! 整份序列化重写会把它们全冲掉。所以同样按行改：
//!   - 顶层标量（online_mode、ip_forward……）找列首的 `key:` 换值；
//!   - 监听器里的 host / motd / max_players 找第一个 listener 里的同名键；
//!   - 后端列表与 priorities 整段替换（这两段是机器维护的）。
//!
//! 只解析「一层」结构：YAML 的嵌套再深就不是配置文件该有的样子了，
//! 而且这里要保的是注释与顺序，不是做一个通用 YAML 库。
//!
//! 一个容易踩的坑：官方模板里 priorities 的列表项和 listener 的字段缩进相同
//!
//! ```text
//! listeners:
//! - query_port: 25577
//!   priorities:
//!   - lobby
//!   host: 0.0.0.0:25577
//! ```
//!
//! 只按「以 - 开头」找 listener 的边界，会在 priorities 的第一项就截断，
//! 后面的 host / max_players 全都读不到。所以边界只认「和第一个 listener
//! 项同缩进的 -」，缩进更深的都是 listener 内部的东西。

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::velocity::{ProxyServer, TomlField, VelocityFile, VelocityServerEntry};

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
    number_re = r"^-?\d+(\.\d+)?$";
    yaml_reserved_re = r"(?i)^(true|false|null|yes|no|on|off|~)$";
    yaml_special_first_re = r#"^[-?:,\[\]{}#&*!|>'"%@`]"#;
    yaml_colon_or_hash_re = r":\s|\s#";
    yaml_key_re = r"^[A-Za-z0-9_.-]+$";
    top_key_re = r"^[^\s#][^:]*:";
    kv_re = r"^([^:]+):\s*(.*)$";
    listeners_re = r"^listeners:\s*$";
    priorities_re = r"^priorities:\s*$";
    servers_re = r"^servers:\s*$";
    entry_re = r"^([^:]+):\s*(#.*)?$";
    address_start_re = r"^address:\s";
    address_strip_re = r"^address:\s*";
    priority_item_start_re = r"^\s*- ";
    priority_item_re = r"^\s*-\s?";
}

#[derive(Clone, Debug)]
struct Line {
    text: String,
    indent: usize,
    /// 去掉缩进后的内容
    body: String,
}

fn make_line(text: impl Into<String>) -> Line {
    let text = text.into();
    let indent = text.len() - text.trim_start().len();
    let body = text[indent..].to_string();
    Line {
        text,
        indent,
        body,
    }
}

fn split_lines(raw: &str) -> (Vec<Line>, &'static str) {
    let eol = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let lines = raw
        .split('\n')
        .map(|line| make_line(line.strip_suffix('\r').unwrap_or(line)))
        .collect();
    (lines, eol)
}

/// 判断一个值是什么类型（只为了让界面知道该用开关还是输入框）
fn detect_type(value: &str) -> String {
    let v = value.trim();
    if v == "true" || v == "false" {
        "boolean".into()
    } else if number_re().is_match(v) {
        "number".into()
    } else {
        "string".into()
    }
}

/// 去掉 YAML 里两边的引号（解析给人看的值）
fn unquote(raw: &str) -> String {
    let t = raw.trim();
    if t.len() >= 2 {
        let first = t.chars().next().unwrap_or('\0');
        let last = t.chars().last().unwrap_or('\0');
        if first == '\'' && last == '\'' {
            return t[1..t.len() - 1].replace("''", "'");
        }
        if first == '"' && last == '"' {
            return t[1..t.len() - 1].replace("\\\"", "\"");
        }
    }
    t.to_string()
}

/// 写回 YAML 时用的字面量。
///
/// 布尔与数字按界面上的字段类型裸写：BungeeCord 用 getBoolean / getInt 读，
/// 写成 `online_mode: 'true'` 会变成字符串，启动时直接报类型错误。
/// 其余值带特殊字符就加单引号。
pub(crate) fn yaml_value(value: &str, value_type: Option<&str>) -> String {
    if value_type == Some("boolean") {
        return if value == "true" { "true" } else { "false" }.into();
    }
    let trimmed = value.trim();
    if value_type == Some("number") && number_re().is_match(trimmed) {
        return trimmed.to_string();
    }
    if value.is_empty() {
        return "''".into();
    }

    let leading_space = value.chars().next().map(|c| c.is_whitespace()).unwrap_or(false);
    let trailing_space = value.chars().last().map(|c| c.is_whitespace()).unwrap_or(false);
    // YAML 的 plain scalar 不能以特殊字符开头、不能含「冒号+空格」或「空格+井号」；
    // 地址里的冒号后面直接跟数字，不用加引号（官方模板也是裸写 0.0.0.0:25577）。
    let needs_quote = leading_space
        || trailing_space
        || yaml_special_first_re().is_match(value)
        || yaml_colon_or_hash_re().is_match(value)
        || yaml_reserved_re().is_match(value)
        || number_re().is_match(value);
    if needs_quote {
        return format!("'{}'", value.replace('\'', "''"));
    }
    value.to_string()
}

/// 键名同样可能要加引号
fn yaml_key(name: &str) -> String {
    if yaml_key_re().is_match(name) {
        name.to_string()
    } else {
        format!("'{}'", name.replace('\'', "''"))
    }
}

/// 行是不是一个顶层键（顶格、形如 key:）
fn is_top_level_key(line: &Line) -> bool {
    line.indent == 0 && top_key_re().is_match(&line.text)
}

/// 从一行里拆出 key 与值（不处理列表项）
fn split_key(body: &str) -> Option<(String, String)> {
    if body.starts_with("- ") || body == "-" {
        return None;
    }
    let caps = kv_re().captures(body)?;
    Some((unquote(caps[1].trim()), caps[2].trim().to_string()))
}

#[derive(Clone, Copy)]
struct ListenerRange {
    start: usize,
    end: usize,
    /// 第一个 listener 项（`- `）的缩进；同缩进的 `- ` 才是另一个 listener
    indent: usize,
}

/// 找第一个 listeners 项的行范围；没有 listeners 段时返回 None
fn find_first_listener(lines: &[Line]) -> Option<ListenerRange> {
    let idx = lines
        .iter()
        .position(|line| line.indent == 0 && listeners_re().is_match(&line.body))?;

    let mut start: Option<usize> = None;
    let mut indent = 0usize;
    for (i, line) in lines.iter().enumerate().skip(idx + 1) {
        if line.text.trim().is_empty() {
            continue;
        }
        let is_item = line.body == "-" || line.body.starts_with("- ");
        let Some(start_index) = start else {
            if is_item {
                start = Some(i);
                indent = line.indent;
                continue;
            }
            // listeners: 下面不是列表项，说明这份配置不是我们认识的形状
            return None;
        };

        // 缩进比 listener 浅 → 段结束
        if line.indent < indent {
            return Some(ListenerRange {
                start: start_index,
                end: i,
                indent,
            });
        }
        // 同缩进：`- ` 是第二个 listener，别的键说明已经出了 listeners 段
        if line.indent == indent {
            return Some(ListenerRange {
                start: start_index,
                end: i,
                indent,
            });
        }
    }

    start.map(|start| ListenerRange {
        start,
        end: lines.len(),
        indent,
    })
}

fn strip_item_prefix(body: &str) -> String {
    match body.strip_prefix('-') {
        Some(rest) => rest.trim_start().to_string(),
        None => body.to_string(),
    }
}

fn push_field(fields: &mut Vec<TomlField>, section: &str, key: &str, value: &str, line: usize) {
    if value.is_empty() {
        return;
    }
    fields.push(TomlField {
        section: section.to_string(),
        key: key.to_string(),
        value: unquote(value),
        raw_value: value.to_string(),
        value_type: detect_type(value),
        comment: String::new(),
        start_line: line,
        end_line: line,
    });
}

#[derive(Clone, Debug)]
pub struct BungeeParsed {
    pub fields: Vec<TomlField>,
    pub servers: Vec<VelocityServerEntry>,
    pub try_list: Vec<String>,
}

fn parse_port(text: Option<&str>) -> u16 {
    let Some(text) = text else {
        return 0;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0;
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0 && *value <= u16::MAX as f64)
        .map(|value| value as u16)
        .unwrap_or(0)
}

/// 解析 config.yml。
///
/// fields 里 section 为 '' 的是顶层键，section 为 'listener' 的是第一个监听器的键。
/// 只收标量：`disabled_commands`、`forced_hosts` 这类列表 / 映射不暴露成可编辑字段
/// （界面直接编辑原文件更合适）。
pub fn parse_bungee_config(raw: &str) -> BungeeParsed {
    let (lines, _eol) = split_lines(raw);
    let mut fields: Vec<TomlField> = Vec::new();
    let mut servers: Vec<VelocityServerEntry> = Vec::new();
    let mut try_list: Vec<String> = Vec::new();

    // ---- 第一个 listeners 项
    if let Some(range) = find_first_listener(&lines) {
        let mut in_priorities = false;
        // 当前跳过的子段（forced_hosts 之类）的键缩进
        let mut section_indent: Option<usize> = None;

        for i in range.start..range.end.min(lines.len()) {
            let line = &lines[i];
            let is_item = line.body == "-" || line.body.starts_with("- ");
            let body = if i == range.start {
                strip_item_prefix(&line.body)
            } else {
                line.body.clone()
            };
            let indent = if i == range.start {
                range.indent
            } else {
                line.indent
            };

            if let Some(sub_indent) = section_indent {
                if indent > sub_indent {
                    continue;
                }
                if indent == sub_indent && is_item {
                    continue;
                }
                section_indent = None;
            }

            // priorities 是个列表：`priorities:` 之后跟若干 `- 名字`
            if priorities_re().is_match(&body) {
                in_priorities = true;
                continue;
            }
            if in_priorities {
                if let Some(rest) = body.strip_prefix("- ") {
                    let name = unquote(rest);
                    if !name.is_empty() {
                        try_list.push(name);
                    }
                    continue;
                }
                in_priorities = false;
            }

            let Some((key, value)) = split_key(&body) else {
                continue;
            };
            // 值为空的是子段 / 列表，跳过它下面的内容
            if value.is_empty() {
                section_indent = Some(indent);
                continue;
            }
            push_field(&mut fields, "listener", &key, &value, i);
        }
    }

    // ---- 顶层标量
    for (i, line) in lines.iter().enumerate() {
        if !is_top_level_key(line) {
            continue;
        }
        let Some((key, value)) = split_key(&line.body) else {
            continue;
        };
        // servers / listeners 由各自的解析器处理；其余空值键是段
        if value.is_empty() || key == "servers" {
            continue;
        }
        push_field(&mut fields, "", &key, &value, i);
    }

    // ---- servers 段
    let mut in_servers = false;
    let mut entry_indent: Option<usize> = None;
    let mut current: Option<(String, String)> = None;

    let flush = |current: &mut Option<(String, String)>, servers: &mut Vec<VelocityServerEntry>| {
        if let Some((name, address)) = current.take() {
            if !name.is_empty() {
                let mut parts = address.split(':');
                let host = parts.next().unwrap_or("").to_string();
                let port = parse_port(parts.next());
                servers.push(VelocityServerEntry {
                    name,
                    address,
                    host,
                    port,
                });
            }
        }
    };

    for line in &lines {
        if line.indent == 0 && is_top_level_key(line) {
            let key = split_key(&line.body).map(|(key, _)| key);
            in_servers = key.as_deref() == Some("servers");
            entry_indent = None;
            if !in_servers {
                flush(&mut current, &mut servers);
            }
            continue;
        }
        if !in_servers || line.text.trim().is_empty() || line.body.starts_with('#') {
            continue;
        }
        // `  lobby:` —— 一个后端。缩进由第一项决定，2 格 4 格都行
        if !line.body.starts_with('-') {
            if let Some(caps) = entry_re().captures(&line.body) {
                if entry_indent.is_none() {
                    entry_indent = Some(line.indent);
                }
                if Some(line.indent) == entry_indent {
                    flush(&mut current, &mut servers);
                    current = Some((unquote(caps[1].trim()), String::new()));
                    continue;
                }
            }
        }
        if let Some((key, value)) = split_key(&line.body) {
            if key == "address" {
                if let Some((_, address)) = current.as_mut() {
                    *address = unquote(&value);
                }
            }
        }
    }
    flush(&mut current, &mut servers);

    // 去重：同一个名字只留最后一条（YAML 里后者覆盖前者），位置沿用第一次出现的
    let mut deduped: Vec<VelocityServerEntry> = Vec::new();
    for server in servers {
        if let Some(index) = deduped.iter().position(|entry| entry.name == server.name) {
            deduped[index] = server;
        } else {
            deduped.push(server);
        }
    }

    BungeeParsed {
        fields,
        servers: deduped,
        try_list,
    }
}

/// 读取并解析配置；文件不存在时 exists=false
pub fn read_bungee_file(dir: &str) -> VelocityFile {
    let path = Path::new(dir).join("config.yml");
    let Ok(bytes) = fs::read(&path) else {
        return VelocityFile {
            path: path.to_string_lossy().to_string(),
            exists: false,
            format: "bungee".into(),
            fields: vec![],
            servers: vec![],
            try_list: vec![],
            forced_hosts: vec![],
            secret: None,
            secret_file: String::new(),
            raw: String::new(),
        };
    };
    let raw = crate::util::read_text_lossy(&bytes);
    let parsed = parse_bungee_config(&raw);
    VelocityFile {
        path: path.to_string_lossy().to_string(),
        exists: true,
        format: "bungee".into(),
        fields: parsed.fields,
        servers: parsed.servers,
        try_list: parsed.try_list,
        forced_hosts: vec![],
        secret: None,
        secret_file: String::new(),
        raw,
    }
}

pub fn read_bungee_value(dir: &str) -> Value {
    serde_json::to_value(read_bungee_file(dir)).unwrap_or_else(|_| json!({}))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BungeeUpdate {
    pub section: String,
    pub key: String,
    pub value: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub value_type: Option<String>,
}

/// 按行改几个标量值。
///
/// 找不到的键不追加：BungeeCord 的配置项极多，乱加一个不存在的键会被当成未知项；
/// 而且真正缺的项第一次启动时它自己会补全。
pub fn patch_bungee_config(raw: &str, updates: &[BungeeUpdate], ensure: bool) -> String {
    let (mut lines, eol) = split_lines(raw);
    let range = find_first_listener(&lines);

    for update in updates {
        if update.section == "listener" {
            let Some(range) = range else {
                continue;
            };
            for i in range.start..range.end.min(lines.len()) {
                let line = &lines[i];
                let body = if i == range.start {
                    strip_item_prefix(&line.body)
                } else {
                    line.body.clone()
                };
                // 只改 listener 自己的字段，别钻进 nested 的 forced_hosts
                if i != range.start && line.indent != range.indent + 2 {
                    continue;
                }
                let Some((key, _)) = split_key(&body) else {
                    continue;
                };
                if key != update.key {
                    continue;
                }
                let prefix = line.text[..line.text.len() - line.body.len()].to_string();
                let leading = if i == range.start { "- " } else { "" };
                lines[i] = make_line(format!(
                    "{prefix}{leading}{}: {}",
                    update.key,
                    yaml_value(&update.value, update.value_type.as_deref())
                ));
                break;
            }
            continue;
        }

        let idx = lines.iter().position(|line| {
            if !is_top_level_key(line) {
                return false;
            }
            match split_key(&line.body) {
                Some((key, value)) => key == update.key && !value.is_empty(),
                None => false,
            }
        });
        if let Some(idx) = idx {
            lines[idx] = make_line(format!(
                "{}: {}",
                update.key,
                yaml_value(&update.value, update.value_type.as_deref())
            ));
        } else if ensure && update.section.is_empty() {
            // 只给已知的顶层开关补键；追加在末尾，顶格的键仍然属于顶层
            lines.push(make_line(format!(
                "{}: {}",
                update.key,
                yaml_value(&update.value, update.value_type.as_deref())
            )));
        }
    }

    lines
        .into_iter()
        .map(|line| line.text)
        .collect::<Vec<_>>()
        .join(eol)
}

/// servers: 段的行。
///
/// 新加的后端写全 address / motd / restricted；已经有同名条目的，保留它原来的
/// 写法（用户自己加的 motd、restricted 之类不该因为我们加一台后端就被冲掉）。
fn servers_block_lines(servers: &[ProxyServer], indent: &str) -> Vec<Line> {
    let mut out = Vec::new();
    out.push(make_line("servers:"));
    for server in servers {
        out.push(make_line(format!("{indent}{}:", yaml_key(&server.name))));
        out.push(make_line(format!(
            "{indent}  address: {}",
            yaml_value(&server.address, None)
        )));
        out.push(make_line(format!(
            "{indent}  motd: {}",
            yaml_value(&server.name, None)
        )));
        out.push(make_line(format!("{indent}  restricted: false")));
    }
    out
}

fn save_entry(
    name: &mut String,
    body: &mut Vec<Line>,
    entries: &mut HashMap<String, Vec<Line>>,
) {
    if name.is_empty() {
        body.clear();
        return;
    }
    entries.insert(std::mem::take(name), std::mem::take(body));
}

/// 把现有 servers 段按名字切成条目（含条目里的注释与空行）
fn parse_server_entries(
    lines: &[Line],
    start: usize,
    end: usize,
) -> HashMap<String, Vec<Line>> {
    let mut entries: HashMap<String, Vec<Line>> = HashMap::new();
    // 条目名的缩进由块里第一层决定；嵌套的 motd / address 缩进更深，不能当成条目
    let entry_indent = lines[start..end]
        .iter()
        .filter(|line| !line.text.trim().is_empty() && !line.body.starts_with('#'))
        .map(|line| line.indent)
        .min()
        .unwrap_or(2);

    let mut name = String::new();
    let mut body: Vec<Line> = Vec::new();

    for line in &lines[start..end] {
        let caps = if line.indent == entry_indent && !line.body.starts_with('#') {
            entry_re().captures(&line.body)
        } else {
            None
        };
        if let Some(caps) = caps {
            save_entry(&mut name, &mut body, &mut entries);
            name = unquote(caps[1].trim());
            body = vec![line.clone()];
            continue;
        }
        if !name.is_empty() {
            body.push(line.clone());
        }
    }
    save_entry(&mut name, &mut body, &mut entries);
    entries
}

/// 把条目里的 address 换成新值；没有 address 行就保持原样
fn with_address(lines: Vec<Line>, address: &str) -> Vec<Line> {
    let Some(idx) = lines
        .iter()
        .position(|line| !line.body.starts_with('#') && address_start_re().is_match(&line.body))
    else {
        return lines;
    };
    let current = unquote(address_strip_re().replace(&lines[idx].body, "").trim());
    if current == address {
        return lines;
    }
    let indent = lines[idx].text[..lines[idx].text.len() - lines[idx].body.len()].to_string();
    let mut out = lines;
    out[idx] = make_line(format!("{indent}address: {}", yaml_value(address, None)));
    out
}

/// 整段重写 servers: 与第一个监听器的 priorities。
///
/// priorities 引用不存在的后端时 BungeeCord 会直接拒绝启动，所以两边必须一起改：
/// 原来排在前面、这次还在的保留顺序，新加的接在后面，删掉的从列表里去掉。
pub fn write_bungee_servers_into_text(
    raw: &str,
    servers: &[ProxyServer],
    try_list: &[String],
) -> String {
    let (mut lines, eol) = split_lines(raw);
    let names: std::collections::HashSet<&str> =
        servers.iter().map(|server| server.name.as_str()).collect();
    let kept_try: Vec<String> = try_list
        .iter()
        .filter(|name| names.contains(name.as_str()))
        .cloned()
        .collect();
    let final_try = if kept_try.is_empty() {
        servers
            .first()
            .map(|server| vec![server.name.clone()])
            .unwrap_or_default()
    } else {
        kept_try
    };

    // ---- 替换 servers: 段
    let servers_idx = lines
        .iter()
        .position(|line| line.indent == 0 && servers_re().is_match(&line.body));
    match servers_idx {
        None => {
            // 没有这一段：顶格追加在末尾（顶格即新的顶层键）
            if lines
                .last()
                .map(|line| !line.text.trim().is_empty())
                .unwrap_or(false)
            {
                lines.push(make_line(""));
            }
            lines.extend(servers_block_lines(servers, "  "));
        }
        Some(servers_idx) => {
            let mut end = lines.len();
            for (i, line) in lines.iter().enumerate().skip(servers_idx + 1) {
                if line.indent == 0 && !line.text.trim().is_empty() && !line.body.starts_with('#') {
                    end = i;
                    break;
                }
            }

            // 现有条目的缩进（官方模板是两格）
            let first = lines[servers_idx + 1..end]
                .iter()
                .find(|line| !line.text.trim().is_empty() && !line.body.starts_with('#'));
            let indent = first
                .map(|line| " ".repeat(line.indent))
                .unwrap_or_else(|| "  ".to_string());
            let old_entries = parse_server_entries(&lines, servers_idx + 1, end);

            let mut block: Vec<Line> = vec![make_line("servers:")];
            for server in servers {
                if let Some(old) = old_entries.get(&server.name) {
                    block.extend(with_address(old.clone(), &server.address));
                } else {
                    let mut entry = servers_block_lines(std::slice::from_ref(server), &indent);
                    entry.remove(0); // 去掉重复的 servers: 行
                    block.extend(entry);
                }
            }
            lines.splice(servers_idx..end, block);
        }
    }

    // ---- 第一个监听器里的 priorities（必须在 servers 改完之后重新定位）
    if let Some(range) = find_first_listener(&lines) {
        let p_idx = (range.start..range.end.min(lines.len()))
            .find(|&i| priorities_re().is_match(&lines[i].body));
        if let Some(p_idx) = p_idx {
            let key_indent = lines[p_idx].indent;
            // 列表项通常和键同缩进（官方模板就是这样），也可能多两格，两种都吃掉
            let item_indent = lines
                .get(p_idx + 1)
                .filter(|line| priority_item_start_re().is_match(&line.text))
                .map(|line| line.indent)
                .unwrap_or(key_indent);

            let mut p_end = p_idx + 1;
            while p_end < range.end
                && p_end < lines.len()
                && (priority_item_re().is_match(&lines[p_end].text)
                    || lines[p_end].text.trim().is_empty())
            {
                if lines[p_end].text.trim().is_empty() {
                    break;
                }
                p_end += 1;
            }

            let mut replacement: Vec<Line> =
                vec![make_line(format!("{}priorities:", " ".repeat(key_indent)))];
            for name in &final_try {
                replacement.push(make_line(format!(
                    "{}- {}",
                    " ".repeat(item_indent),
                    yaml_value(name, None)
                )));
            }
            lines.splice(p_idx..p_end, replacement);
        }
    }

    lines
        .into_iter()
        .map(|line| line.text)
        .collect::<Vec<_>>()
        .join(eol)
}

pub fn write_bungee_fields(
    dir: &str,
    updates: &[BungeeUpdate],
    ensure: bool,
) -> Result<(), String> {
    let path = Path::new(dir).join("config.yml");
    let raw = fs::read(&path)
        .map(|bytes| crate::util::read_text_lossy(&bytes))
        .map_err(|err| format!("读取 config.yml 失败: {err}"))?;
    let out = patch_bungee_config(&raw, updates, ensure);
    fs::write(&path, out).map_err(|err| format!("写入 config.yml 失败: {err}"))
}

pub fn write_bungee_servers(
    dir: &str,
    servers: &[ProxyServer],
    try_list: &[String],
) -> Result<(), String> {
    let path = Path::new(dir).join("config.yml");
    let raw = fs::read(&path)
        .map(|bytes| crate::util::read_text_lossy(&bytes))
        .map_err(|err| format!("读取 config.yml 失败: {err}"))?;
    let out = write_bungee_servers_into_text(&raw, servers, try_list);
    fs::write(&path, out).map_err(|err| format!("写入 config.yml 失败: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 官方 BungeeCord 生成器的 config.yml，字段顺序与缩进都照抄
    const OFFICIAL: &str = r#"# This is the main configuration file for BungeeCord.
# 注释必须原样保留。

server_connect_timeout: 5000
remote_ping_cache: -1
network_compression_threshold: 256
enforce_linkage: false
permissions:
  default:
  - bungeecord.command.server
  - bungeecord.command.list
  admin:
  - bungeecord.command.alert
servers:
  lobby:
    motd: '&1Just another BungeeCord - Forced Host'
    address: localhost:25565
    restricted: false
  survival:
    address: 127.0.0.1:25566
    restricted: false
timeout: 30000
online_mode: true
disabled_commands:
- disabledcommandhere
log_pings: true
ip_forward: true
connection_throttle: 4000
connection_throttle_limit: 3
listeners:
- query_port: 25577
  motd: '&1Another Bungee server'
  tab_list: GLOBAL_PING
  query_enabled: false
  proxy_protocol: false
  forced_hosts:
    pvp.md-5.net: pvp
  ping_passthrough: false
  priorities:
  - lobby
  bind_local_address: true
  host: 0.0.0.0:25577
  max_players: 1
  tab_size: 60
  force_default_server: false
"#;

    fn field<'a>(parsed: &'a BungeeParsed, section: &str, key: &str) -> Option<&'a str> {
        parsed
            .fields
            .iter()
            .find(|field| field.section == section && field.key == key)
            .map(|field| field.value.as_str())
    }

    #[test]
    fn parses_listener_across_nested_priorities() {
        let parsed = parse_bungee_config(OFFICIAL);

        assert_eq!(field(&parsed, "listener", "query_port"), Some("25577"));
        assert_eq!(field(&parsed, "listener", "motd"), Some("&1Another Bungee server"));
        assert_eq!(field(&parsed, "listener", "max_players"), Some("1"));
        assert_eq!(field(&parsed, "listener", "bind_local_address"), Some("true"));
        assert_eq!(field(&parsed, "listener", "host"), Some("0.0.0.0:25577"));
        assert_eq!(field(&parsed, "", "online_mode"), Some("true"));
        assert_eq!(field(&parsed, "", "ip_forward"), Some("true"));
        assert_eq!(field(&parsed, "", "timeout"), Some("30000"));
        assert_eq!(parsed.try_list, vec!["lobby"]);

        assert!(!parsed
            .fields
            .iter()
            .any(|field| field.key.contains("bungeecord")));
        assert!(!parsed.fields.iter().any(|field| field.key == "pvp.md-5.net"));
        assert!(!parsed.fields.iter().any(|field| field.key == "servers"));

        assert_eq!(parsed.servers.len(), 2);
        assert_eq!(parsed.servers[0].name, "lobby");
        assert_eq!(parsed.servers[0].host, "localhost");
        assert_eq!(parsed.servers[0].port, 25565);
        assert_eq!(parsed.servers[1].host, "127.0.0.1");
        assert_eq!(parsed.servers[1].port, 25566);
    }

    #[test]
    fn writes_bare_booleans_and_numbers() {
        let patched = patch_bungee_config(
            OFFICIAL,
            &[
                BungeeUpdate {
                    section: String::new(),
                    key: "online_mode".into(),
                    value: "false".into(),
                    value_type: Some("boolean".into()),
                },
                BungeeUpdate {
                    section: String::new(),
                    key: "ip_forward".into(),
                    value: "true".into(),
                    value_type: Some("boolean".into()),
                },
                BungeeUpdate {
                    section: "listener".into(),
                    key: "max_players".into(),
                    value: "200".into(),
                    value_type: Some("number".into()),
                },
                BungeeUpdate {
                    section: "listener".into(),
                    key: "host".into(),
                    value: "0.0.0.0:25578".into(),
                    value_type: Some("string".into()),
                },
            ],
            false,
        );

        assert!(patched.contains("online_mode: false"));
        assert!(!patched.contains("online_mode: 'false'"));
        assert!(patched.contains("max_players: 200"));
        assert!(!patched.contains("'200'"));
        assert!(patched.contains("host: 0.0.0.0:25578"));
        assert!(patched.contains("query_port: 25577"));
        assert!(patched.contains("connection_throttle: 4000"));
        assert!(patched.contains("tab_size: 60"));
        assert_eq!(
            (patched.matches("\n#").count() + usize::from(patched.starts_with('#'))),
            (OFFICIAL.matches("\n#").count() + usize::from(OFFICIAL.starts_with('#')))
        );

        let reread = parse_bungee_config(&patched);
        assert_eq!(field(&reread, "", "online_mode"), Some("false"));
        assert_eq!(field(&reread, "listener", "max_players"), Some("200"));
        assert_eq!(field(&reread, "listener", "host"), Some("0.0.0.0:25578"));
    }

    #[test]
    fn handles_indented_listeners() {
        let indented = "listeners:\n  - query_port: 25577\n    motd: 'indented'\n    priorities:\n    - lobby\n    host: 0.0.0.0:25580\n    max_players: 10\nservers:\n  lobby:\n    address: localhost:25565\n";
        let parsed = parse_bungee_config(indented);
        assert_eq!(field(&parsed, "listener", "host"), Some("0.0.0.0:25580"));
        assert_eq!(field(&parsed, "listener", "max_players"), Some("10"));

        let patched = patch_bungee_config(
            indented,
            &[BungeeUpdate {
                section: "listener".into(),
                key: "max_players".into(),
                value: "20".into(),
                value_type: Some("number".into()),
            }],
            false,
        );
        assert!(patched.contains("    max_players: 20"));
        assert!(!patched.contains("\nmax_players:"));
    }

    #[test]
    fn round_trips_servers_and_preserves_existing_fields() {
        let added = write_bungee_servers_into_text(
            OFFICIAL,
            &[
                ProxyServer {
                    name: "lobby".into(),
                    address: "localhost:25565".into(),
                },
                ProxyServer {
                    name: "survival".into(),
                    address: "127.0.0.1:25566".into(),
                },
                ProxyServer {
                    name: "minigame".into(),
                    address: "127.0.0.1:25568".into(),
                },
            ],
            &["lobby".into()],
        );

        let parsed = parse_bungee_config(&added);
        assert_eq!(
            parsed.servers.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["lobby", "survival", "minigame"]
        );
        assert_eq!(parsed.servers[2].port, 25568);
        assert!(added.contains("motd: '&1Just another BungeeCord - Forced Host'"));
        assert!(added.contains("restricted: false"));
        assert_eq!(parsed.try_list, vec!["lobby"]);
        assert!(added.contains("tab_list: GLOBAL_PING"));
        assert!(added.contains("host: 0.0.0.0:25577"));

        let edited = write_bungee_servers_into_text(
            OFFICIAL,
            &[
                ProxyServer {
                    name: "lobby".into(),
                    address: "127.0.0.1:25570".into(),
                },
                ProxyServer {
                    name: "minigame".into(),
                    address: "127.0.0.1:25568".into(),
                },
            ],
            &["lobby".into(), "survival".into()],
        );
        let edited_parsed = parse_bungee_config(&edited);
        assert!(!edited_parsed
            .servers
            .iter()
            .any(|server| server.name == "survival"));
        assert_eq!(edited_parsed.servers[0].address, "127.0.0.1:25570");
        assert_eq!(edited_parsed.try_list, vec!["lobby"]);
        assert!(edited_parsed
            .servers
            .iter()
            .any(|server| server.name == "minigame"));
    }

    #[test]
    fn appends_servers_when_section_missing() {
        let no_servers = "online_mode: true\nlisteners:\n- host: 0.0.0.0:25577\n";
        let appended = write_bungee_servers_into_text(
            no_servers,
            &[ProxyServer {
                name: "main".into(),
                address: "127.0.0.1:25565".into(),
            }],
            &["main".into()],
        );
        let parsed = parse_bungee_config(&appended);
        assert_eq!(parsed.servers.len(), 1);
        assert_eq!(parsed.servers[0].name, "main");
        assert_eq!(parsed.servers[0].port, 25565);
        assert!(appended.contains("online_mode: true"));
    }

    #[test]
    fn keeps_crlf_on_patch() {
        let crlf = OFFICIAL.replace('\n', "\r\n");
        let out = patch_bungee_config(
            &crlf,
            &[BungeeUpdate {
                section: "listener".into(),
                key: "tab_size".into(),
                value: "80".into(),
                value_type: Some("number".into()),
            }],
            false,
        );
        assert!(out.contains("\r\n"));
        assert!(!out.replace("\r\n", "").contains('\n'));
        assert!(parse_bungee_config(&out)
            .fields
            .iter()
            .any(|field| field.key == "tab_size" && field.value == "80"));
    }
}
