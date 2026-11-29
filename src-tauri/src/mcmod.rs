//! MC百科 (mcmod.cn) page / class / download / relation parsing
//! (ported from `src/main/mcmod.ts`).
//!
//! MC百科 renders relations into the page and exposes the full graph as a
//! static JSON file behind the 「打开星图」 button:
//!
//!   /static/public/json/relation/class/<data-id>.json
//!
//! Only the centre and its direct neighbours are kept, so the UI never has to
//! pull a 200+ node graph. Parsers are deliberately tolerant: the site is not
//! an API and markup changes; on parse failure they return `None`.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::sources::{get_text, url_with_segments};
use crate::util::now_ms;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) CraftDesk/1.0";
const CACHE_TTL_MS: u64 = 30 * 60 * 1000;
const FAIL_TTL_MS: u64 = 5 * 60 * 1000;

fn request_headers() -> [(&'static str, &'static str); 3] {
    [
        ("User-Agent", UA),
        (
            "Accept",
            "text/html,application/json;q=0.9,*/*;q=0.8",
        ),
        ("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.6"),
    ]
}

// ---------------------------------------------------------------- model

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McmodSearchHit {
    pub class_id: String,
    pub title: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McmodExternalLink {
    /// curseforge / github / modrinth / other
    pub provider: String,
    pub url: String,
    pub label: String,
    /// e.g. `CurseForge: NeoForge/Forge` -> `["NeoForge", "Forge"]`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loaders: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum McmodRelationCategory {
    Required,
    Extends,
    Linked,
    #[default]
    Center,
}

impl McmodRelationCategory {
    fn rank(self) -> u8 {
        match self {
            McmodRelationCategory::Required => 0,
            McmodRelationCategory::Linked => 1,
            McmodRelationCategory::Extends => 2,
            McmodRelationCategory::Center => 3,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McmodRelationNode {
    pub id: i64,
    pub class_id: Option<String>,
    /// Display name, usually 「中文名 (English Name)」.
    pub name: String,
    pub english_name: String,
    pub category: McmodRelationCategory,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McmodRelationLink {
    pub from: i64,
    pub to: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McmodRelations {
    pub class_id: String,
    pub title: String,
    pub page_url: String,
    pub center_id: i64,
    /// Centre + direct relations.
    pub nodes: Vec<McmodRelationNode>,
    /// Only links touching the centre.
    pub links: Vec<McmodRelationLink>,
    pub external_links: Vec<McmodExternalLink>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McmodRelationRequest {
    /// Local mod id, usually the Modrinth slug.
    pub id: String,
    /// Local display name.
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McmodDownloadFile {
    pub id: String,
    pub file_name: String,
    pub mc_versions: Vec<String>,
    pub loaders: Vec<String>,
    pub size: u64,
    pub uploaded_at: String,
    /// Direct link once matched against CurseForge / GitHub / Modrinth.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// External project page / MC百科 download page when no direct link exists.
    pub page_url: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McmodDownloadList {
    pub class_id: String,
    pub title: String,
    pub page_url: String,
    pub files: Vec<McmodDownloadFile>,
}

#[derive(Clone, Debug, Default)]
pub struct McmodPage {
    pub class_id: String,
    pub title: String,
    pub page_url: String,
    pub chart_id: Option<String>,
    pub links: Vec<McmodExternalLink>,
}

#[derive(Clone, Debug, Default)]
pub struct McmodRelationsOptions {
    pub class_id: String,
    pub title: String,
    pub page_url: String,
    pub external_links: Vec<McmodExternalLink>,
}

// ---------------------------------------------------------------- text helpers

fn decode_entities(text: &str) -> String {
    static DEC_RE: OnceLock<Regex> = OnceLock::new();
    static HEX_RE: OnceLock<Regex> = OnceLock::new();
    let dec = DEC_RE
        .get_or_init(|| Regex::new(r"&#(\d+);").expect("valid decimal entity regex"));
    let hex = HEX_RE
        .get_or_init(|| Regex::new(r"(?i)&#x([0-9a-f]+);").expect("valid hex entity regex"));

    let text = dec
        .replace_all(text, |caps: &regex::Captures| {
            caps.get(1)
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .and_then(char::from_u32)
                .map(|ch| ch.to_string())
                .unwrap_or_else(|| {
                    caps.get(0)
                        .map(|m| m.as_str().to_string())
                        .unwrap_or_default()
                })
        })
        .into_owned();
    let text = hex
        .replace_all(&text, |caps: &regex::Captures| {
            caps.get(1)
                .and_then(|m| u32::from_str_radix(m.as_str(), 16).ok())
                .and_then(char::from_u32)
                .map(|ch| ch.to_string())
                .unwrap_or_else(|| {
                    caps.get(0)
                        .map(|m| m.as_str().to_string())
                        .unwrap_or_default()
                })
        })
        .into_owned();
    text.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_tags(html: &str) -> String {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let tag = TAG_RE.get_or_init(|| Regex::new(r"<[^>]+>").expect("valid tag regex"));
    let stripped = tag.replace_all(html, "");
    collapse_whitespace(&decode_entities(&stripped))
}

/// Lowercase and drop everything that is not a letter or number.
pub fn mcmod_normalize(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .collect()
}

/// 「YUNG 的矿井优化 (YUNG's Better Mineshafts)」→ YUNG's Better Mineshafts
pub fn mcmod_english_name(name: &str) -> String {
    static NAME_RE: OnceLock<Regex> = OnceLock::new();
    let regex = NAME_RE.get_or_init(|| {
        Regex::new(r"\(([^()]*)\)\s*$").expect("valid english name regex")
    });
    let trimmed = name.trim();
    if let Some(caps) = regex.captures(trimmed) {
        if let Some(inner) = caps.get(1) {
            let inner = inner.as_str().trim();
            if inner.chars().any(|ch| ch.is_ascii_alphabetic()) {
                return inner.to_string();
            }
        }
    }
    trimmed.to_string()
}

// ---------------------------------------------------------------- search page

/// Parse the server-rendered search page. `/class/<digits>.html` is a mod
/// entry; categories and users also appear in results and must be filtered.
pub fn parse_mcmod_search_all(html: &str) -> Vec<McmodSearchHit> {
    static HIT_RE: OnceLock<Regex> = OnceLock::new();
    let regex = HIT_RE.get_or_init(|| {
        Regex::new(
            r#"(?s)href="(?:https?://www\.mcmod\.cn)?/class/(\d+)\.html"[^>]*>(.*?)</a>"#,
        )
        .expect("valid search hit regex")
    });

    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    for block in html.split("class=\"result-item\"").skip(1) {
        let Some(caps) = regex.captures(block) else {
            continue;
        };
        let class_id = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
        let title = strip_tags(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
        if title.is_empty() || !seen.insert(class_id.clone()) {
            continue;
        }
        hits.push(McmodSearchHit { class_id, title });
    }
    hits
}

pub fn parse_mcmod_search(html: &str, query: &str) -> Option<McmodSearchHit> {
    let hits = parse_mcmod_search_all(html);
    if hits.is_empty() {
        return None;
    }
    let wanted = mcmod_normalize(query);
    let mut best = 0usize;
    let mut best_score = -1i32;
    for (index, hit) in hits.iter().enumerate() {
        let title = mcmod_normalize(&hit.title);
        let score = if title == wanted {
            4
        } else if title.contains(&wanted) || wanted.contains(&title) {
            2
        } else {
            1
        };
        if score > best_score {
            best = index;
            best_score = score;
        }
    }
    Some(hits[best].clone())
}

/// Find the 「打开星图」 button's `data-id`.
pub fn parse_mcmod_chart_id(html: &str) -> Option<String> {
    static DIRECT_RE: OnceLock<Regex> = OnceLock::new();
    static REVERSED_RE: OnceLock<Regex> = OnceLock::new();
    let direct = DIRECT_RE.get_or_init(|| {
        Regex::new(r#"id="class-relation-chart-btn"[^>]*data-id="([^"]+)""#)
            .expect("valid chart id regex")
    });
    let reversed = REVERSED_RE.get_or_init(|| {
        Regex::new(r#"data-id="([^"]+)"[^>]*id="class-relation-chart-btn""#)
            .expect("valid reversed chart id regex")
    });
    if let Some(caps) = direct.captures(html) {
        return caps.get(1).map(|m| m.as_str().to_string());
    }
    reversed
        .captures(html)
        .and_then(|caps| caps.get(1).map(|m| m.as_str().to_string()))
}

pub fn parse_mcmod_title(html: &str, fallback: &str) -> String {
    static TITLE_RE: OnceLock<Regex> = OnceLock::new();
    static SUFFIX_RE: OnceLock<Regex> = OnceLock::new();
    let title_re = TITLE_RE
        .get_or_init(|| Regex::new(r"(?is)<title>(.*?)</title>").expect("valid title regex"));
    let suffix_re = SUFFIX_RE.get_or_init(|| {
        Regex::new(r"(?i)\s*-\s*MC百科.*$").expect("valid title suffix regex")
    });
    let Some(caps) = title_re.captures(html) else {
        return fallback.to_string();
    };
    let title = strip_tags(caps.get(1).map(|m| m.as_str()).unwrap_or(""));
    let title = suffix_re.replace_all(&title, "");
    let title = title.trim();
    if title.is_empty() {
        fallback.to_string()
    } else {
        title.to_string()
    }
}

/// Parse 「相关链接」. MC百科 hides the real address in a redirect link:
/// `//link.mcmod.cn/target/<base64>`.
pub fn parse_mcmod_external_links(html: &str) -> Vec<McmodExternalLink> {
    static ANCHOR_RE: OnceLock<Regex> = OnceLock::new();
    static HREF_RE: OnceLock<Regex> = OnceLock::new();
    static TARGET_RE: OnceLock<Regex> = OnceLock::new();
    static ORIGINAL_TITLE_RE: OnceLock<Regex> = OnceLock::new();
    static TITLE_RE: OnceLock<Regex> = OnceLock::new();
    static LOADER_RE: OnceLock<Regex> = OnceLock::new();

    let anchor = ANCHOR_RE
        .get_or_init(|| Regex::new(r"(?i)<a\b([^>]*)>").expect("valid anchor regex"));
    let href_re =
        HREF_RE.get_or_init(|| Regex::new(r#"(?i)href="([^"]+)""#).expect("valid href regex"));
    let target_re = TARGET_RE.get_or_init(|| {
        Regex::new(r"(?i)link\.mcmod\.cn/target/([A-Za-z0-9+/=]+)")
            .expect("valid target regex")
    });
    let original_title_re = ORIGINAL_TITLE_RE.get_or_init(|| {
        Regex::new(r#"(?i)data-original-title="([^"]*)""#)
            .expect("valid original title regex")
    });
    let title_re =
        TITLE_RE.get_or_init(|| Regex::new(r#"(?i)title="([^"]*)""#).expect("valid title regex"));
    let loader_re = LOADER_RE.get_or_init(|| {
        Regex::new(r"(?i)CurseForge:\s*(.+)$").expect("valid loader regex")
    });

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for caps in anchor.captures_iter(html) {
        let attrs = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let href = href_re
            .captures(attrs)
            .and_then(|caps| caps.get(1).map(|m| m.as_str()))
            .unwrap_or("");
        let Some(target) = target_re
            .captures(href)
            .and_then(|caps| caps.get(1).map(|m| m.as_str()))
        else {
            continue;
        };
        let Ok(bytes) = BASE64.decode(target) else {
            continue;
        };
        let url = String::from_utf8_lossy(&bytes).to_string();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            continue;
        }
        let Ok(parsed) = Url::parse(&url) else {
            continue;
        };
        let host = parsed.host_str().unwrap_or("").to_lowercase();
        let provider = if host.ends_with("curseforge.com") {
            "curseforge"
        } else if host == "github.com" || host.ends_with(".github.com") {
            "github"
        } else if host.ends_with("modrinth.com") {
            "modrinth"
        } else {
            continue;
        };

        let raw_label = original_title_re
            .captures(attrs)
            .and_then(|caps| caps.get(1).map(|m| m.as_str()))
            .or_else(|| {
                title_re
                    .captures(attrs)
                    .and_then(|caps| caps.get(1).map(|m| m.as_str()))
            })
            .unwrap_or(provider);
        let label = collapse_whitespace(&decode_entities(raw_label));
        let label = if label.is_empty() {
            provider.to_string()
        } else {
            label
        };

        let loaders = loader_re.captures(&label).and_then(|caps| {
            let text = caps.get(1)?.as_str();
            let parsed: Vec<String> = text
                .split(|ch| ch == '/' || ch == ',' || ch == '，')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect();
            (!parsed.is_empty()).then_some(parsed)
        });

        let key = format!("{provider}:{url}");
        if !seen.insert(key) {
            continue;
        }
        out.push(McmodExternalLink {
            provider: provider.to_string(),
            url,
            label,
            loaders,
        });
    }
    out
}

// ---------------------------------------------------------------- download page

fn is_ascii_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// ASCII-only word-boundary search, matching JavaScript's `\b` behaviour.
/// Rust's regex `\b` uses Unicode word characters, so 「版NeoForge」 has no
/// boundary in front of `NeoForge`; JS considers 版 a non-word char.
fn contains_word_ascii(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let lower = haystack.to_lowercase();
    let needle = needle.to_lowercase();
    let bytes = lower.as_bytes();
    let mut start = 0;
    while let Some(offset) = lower[start..].find(&needle) {
        let index = start + offset;
        let before_ok = index == 0 || !is_ascii_word(bytes[index - 1]);
        let end = index + needle.len();
        let after_ok = end >= bytes.len() || !is_ascii_word(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        start = index + needle.len().max(1);
    }
    false
}

fn data_attr(attrs: &str, name: &str) -> String {
    let pattern = format!(
        r#"(?i)data-{}=(?:"([^"]*)"|'([^']*)')"#,
        regex::escape(name)
    );
    let Ok(regex) = Regex::new(&pattern) else {
        return String::new();
    };
    regex
        .captures(attrs)
        .and_then(|caps| caps.get(1).or_else(|| caps.get(2)))
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

/// Parse the 「Mod下载」 file table. MC百科's own download button requires a
/// captcha, so only metadata is read here; callers match filenames against
/// CurseForge / GitHub / Modrinth.
pub fn parse_mcmod_downloads(html: &str, page_url: &str) -> Vec<McmodDownloadFile> {
    static ROW_RE: OnceLock<Regex> = OnceLock::new();
    static SIZE_RE: OnceLock<Regex> = OnceLock::new();
    static DATE_RE: OnceLock<Regex> = OnceLock::new();
    let row_re = ROW_RE.get_or_init(|| {
        // data-head embeds <span>, so the attribute value itself can contain ">".
        Regex::new(r#"(?is)<tr\b((?:"[^"]*"|'[^']*'|[^>"'])*)>(.*?)</tr>"#)
            .expect("valid row regex")
    });
    let size_re = SIZE_RE.get_or_init(|| {
        Regex::new(r#"(?i)data-original-title="(\d+)\s*bytes""#)
            .expect("valid size regex")
    });
    let date_re = DATE_RE.get_or_init(|| {
        Regex::new(r"(20\d\d-\d\d-\d\d(?:\s+\d\d:\d\d:\d\d)?)")
            .expect("valid date regex")
    });

    const LOADER_POOL: [&str; 10] = [
        "NeoForge",
        "Forge",
        "Fabric",
        "Quilt",
        "Paper",
        "Spigot",
        "Bukkit",
        "Velocity",
        "BungeeCord",
        "Waterfall",
    ];

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for caps in row_re.captures_iter(html) {
        let attrs = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let body = caps.get(2).map(|m| m.as_str()).unwrap_or("");

        let id = data_attr(attrs, "id").trim().to_string();
        let base_name = data_attr(attrs, "filename").trim().to_string();
        if id.is_empty() || base_name.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        let suffix = data_attr(attrs, "suffix").trim().to_string();
        let file_name = if !suffix.is_empty()
            && !base_name
                .to_lowercase()
                .ends_with(&format!(".{}", suffix.to_lowercase()))
        {
            format!("{base_name}.{suffix}")
        } else {
            base_name
        };

        // The TypeScript code decodes once and then stripTags decodes again.
        let head = strip_tags(&decode_entities(&data_attr(attrs, "head")));
        let loaders = LOADER_POOL
            .iter()
            .filter(|loader| contains_word_ascii(&head, loader))
            .map(|loader| loader.to_string())
            .collect();

        let mc_versions: Vec<String> = data_attr(attrs, "version")
            .split('/')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(str::to_string)
            .collect();

        let size = size_re
            .captures(body)
            .and_then(|caps| caps.get(1))
            .and_then(|m| m.as_str().parse::<u64>().ok())
            .unwrap_or(0);
        let uploaded_at = date_re
            .captures(body)
            .and_then(|caps| caps.get(1).map(|m| m.as_str().to_string()))
            .unwrap_or_default();

        out.push(McmodDownloadFile {
            id,
            file_name,
            mc_versions,
            loaders,
            size,
            uploaded_at,
            url: None,
            source: None,
            page_url: page_url.to_string(),
        });
    }
    out
}

// ---------------------------------------------------------------- relations JSON

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawCategory {
    name: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawNode {
    id: Option<i64>,
    #[serde(rename = "classID")]
    class_id: Option<Value>,
    name: Option<String>,
    category: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawLink {
    source: Option<i64>,
    target: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawRelations {
    categories: Vec<RawCategory>,
    nodes: Vec<RawNode>,
    links: Vec<RawLink>,
}

fn category_from_name(name: Option<&str>) -> Option<McmodRelationCategory> {
    let name = name?;
    if name.contains("前置") {
        Some(McmodRelationCategory::Required)
    } else if name.contains("拓展") || name.contains("扩展") {
        Some(McmodRelationCategory::Extends)
    } else if name.contains("联动") {
        Some(McmodRelationCategory::Linked)
    } else {
        None
    }
}

fn class_id_from_value(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn cat_name(categories: &[RawCategory], index: Option<i64>) -> Option<String> {
    let index = index?;
    if index < 0 {
        return None;
    }
    categories
        .get(index as usize)
        .and_then(|category| category.name.clone())
}

/// Parse the static relation JSON, keeping only the centre and its direct
/// neighbours. Edge direction is irrelevant: each node's category already says
/// whether it is a prerequisite, an extension or an integration.
pub fn parse_mcmod_relations_json(
    raw: &str,
    opts: McmodRelationsOptions,
) -> Option<McmodRelations> {
    let data: RawRelations = serde_json::from_str(raw).ok()?;
    if data.nodes.is_empty() {
        return None;
    }

    // Mirror JS `Map`: duplicate ids keep their first position but the last
    // value wins.
    let mut nodes = HashMap::new();
    let mut order = Vec::new();
    for node in &data.nodes {
        if let Some(id) = node.id {
            if nodes.insert(id, node).is_none() {
                order.push(id);
            }
        }
    }
    let ordered: Vec<&RawNode> = order
        .iter()
        .filter_map(|id| nodes.get(id).copied())
        .collect();
    if ordered.is_empty() {
        return None;
    }

    let center_category_index = data.categories.iter().position(|category| {
        category
            .name
            .as_deref()
            .map(str::is_empty)
            .unwrap_or(true)
    });
    let center = center_category_index
        .and_then(|index| {
            ordered
                .iter()
                .find(|node| node.category == Some(index as i64))
                .copied()
        })
        .or_else(|| {
            ordered
                .iter()
                .find(|node| {
                    mcmod_normalize(node.name.as_deref().unwrap_or(""))
                        == mcmod_normalize(&opts.title)
                })
                .copied()
        })
        .or_else(|| ordered.iter().find(|node| node.id == Some(0)).copied())
        .or_else(|| ordered.first().copied())?;
    let center_id = center.id?;

    let category_of = |node: &RawNode| -> McmodRelationCategory {
        category_from_name(cat_name(&data.categories, node.category).as_deref())
            .unwrap_or(McmodRelationCategory::Center)
    };

    let mut direct_links = Vec::new();
    let mut neighbour_ids = Vec::new();
    let mut neighbour_set = HashSet::new();
    for link in &data.links {
        let (Some(source), Some(target)) = (link.source, link.target) else {
            continue;
        };
        if source != center_id && target != center_id {
            continue;
        }
        let other = if source == center_id { target } else { source };
        if other == center_id {
            continue;
        }
        if neighbour_set.insert(other) {
            neighbour_ids.push(other);
        }
        direct_links.push(McmodRelationLink {
            from: if source == center_id { center_id } else { other },
            to: if source == center_id { other } else { center_id },
        });
    }

    let mut direct = Vec::new();
    for id in neighbour_ids {
        let Some(node) = nodes.get(&id) else {
            continue;
        };
        let name = node.name.clone().unwrap_or_else(|| format!("#{id}"));
        direct.push(McmodRelationNode {
            id,
            class_id: class_id_from_value(node.class_id.as_ref()),
            english_name: mcmod_english_name(&name),
            name,
            category: category_of(node),
        });
    }
    // Prerequisites first, then integrations, then extensions, so truncating
    // still keeps the genuinely required dependencies.
    direct.sort_by(|a, b| {
        a.category
            .rank()
            .cmp(&b.category.rank())
            .then_with(|| a.name.cmp(&b.name))
    });

    let center_name = center
        .name
        .clone()
        .unwrap_or_else(|| opts.title.clone());
    let center_node = McmodRelationNode {
        id: center_id,
        class_id: class_id_from_value(center.class_id.as_ref()),
        english_name: mcmod_english_name(&center_name),
        name: center_name,
        category: category_of(center),
    };

    let mut all_nodes = Vec::with_capacity(direct.len() + 1);
    all_nodes.push(center_node);
    all_nodes.extend(direct);

    Some(McmodRelations {
        class_id: opts.class_id,
        title: opts.title,
        page_url: opts.page_url,
        center_id,
        nodes: all_nodes,
        links: direct_links,
        external_links: opts.external_links,
    })
}

// ---------------------------------------------------------------- cache

#[derive(Clone)]
struct Timed<T> {
    at: u64,
    value: T,
}

fn cache_get<T: Clone>(
    map: &Mutex<HashMap<String, Timed<T>>>,
    key: &str,
    ttl: u64,
) -> Option<T> {
    let guard = map.lock().ok()?;
    let entry = guard.get(key)?;
    (now_ms().saturating_sub(entry.at) < ttl).then(|| entry.value.clone())
}

fn cache_put<T>(map: &Mutex<HashMap<String, Timed<T>>>, key: String, value: T) {
    if let Ok(mut guard) = map.lock() {
        guard.insert(
            key,
            Timed {
                at: now_ms(),
                value,
            },
        );
    }
}

fn cache_get_optional<T: Clone>(
    map: &Mutex<HashMap<String, Timed<Option<T>>>>,
    key: &str,
) -> Option<Option<T>> {
    let guard = map.lock().ok()?;
    let entry = guard.get(key)?;
    let ttl = if entry.value.is_some() {
        CACHE_TTL_MS
    } else {
        FAIL_TTL_MS
    };
    (now_ms().saturating_sub(entry.at) < ttl).then(|| entry.value.clone())
}

fn search_all_cache() -> &'static Mutex<HashMap<String, Timed<Vec<McmodSearchHit>>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Timed<Vec<McmodSearchHit>>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn class_cache() -> &'static Mutex<HashMap<String, Timed<Option<McmodSearchHit>>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Timed<Option<McmodSearchHit>>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn page_cache() -> &'static Mutex<HashMap<String, Timed<Option<McmodPage>>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Timed<Option<McmodPage>>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn download_cache() -> &'static Mutex<HashMap<String, Timed<Option<McmodDownloadList>>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Timed<Option<McmodDownloadList>>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn relations_cache() -> &'static Mutex<HashMap<String, Timed<Option<McmodRelations>>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Timed<Option<McmodRelations>>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

// ---------------------------------------------------------------- live lookups

/// Search and return multiple candidates (used by the download page).
pub fn search_mcmod_classes(query: &str) -> Vec<McmodSearchHit> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    let key = query.to_lowercase();
    if let Some(cached) = cache_get(search_all_cache(), &key, CACHE_TTL_MS) {
        return cached;
    }
    let mut url = match Url::parse("https://www.mcmod.cn/s") {
        Ok(url) => url,
        Err(_) => return Vec::new(),
    };
    url.query_pairs_mut().append_pair("key", query);
    let hits = match get_text(url.as_str(), &request_headers()) {
        Ok(html) => parse_mcmod_search_all(&html),
        Err(_) => Vec::new(),
    };
    cache_put(search_all_cache(), key, hits.clone());
    hits
}

/// Read a mod's download page (file table only; no captcha downloads).
pub fn lookup_mcmod_downloads(class_id: &str) -> Option<McmodDownloadList> {
    let key = class_id.trim().to_string();
    if key.is_empty() {
        return None;
    }
    if let Some(cached) = cache_get(download_cache(), &key, CACHE_TTL_MS) {
        return cached;
    }
    let page_url = {
        let file = format!("{key}.html");
        url_with_segments("https://www.mcmod.cn/download", &[file.as_str()])
            .ok()
            .map(|url| url.to_string())
    };
    let value = page_url.and_then(|page_url| {
        let html = get_text(&page_url, &request_headers()).ok()?;
        Some(McmodDownloadList {
            class_id: key.clone(),
            title: parse_mcmod_title(&html, &format!("#{key}")),
            page_url: page_url.clone(),
            files: parse_mcmod_downloads(&html, &page_url),
        })
    });
    cache_put(download_cache(), key, value.clone());
    value
}

/// Read a mod page and cache its title, chart id and external links.
pub fn lookup_mcmod_page(class_id: &str) -> Option<McmodPage> {
    let key = class_id.trim().to_string();
    if key.is_empty() {
        return None;
    }
    if let Some(cached) = cache_get(page_cache(), &key, CACHE_TTL_MS) {
        return cached;
    }
    let page_url = {
        let file = format!("{key}.html");
        url_with_segments("https://www.mcmod.cn/class", &[file.as_str()])
            .ok()
            .map(|url| url.to_string())
    };
    let value = page_url.and_then(|page_url| {
        let html = get_text(&page_url, &request_headers()).ok()?;
        Some(McmodPage {
            class_id: key.clone(),
            title: parse_mcmod_title(&html, &format!("#{key}")),
            page_url,
            chart_id: parse_mcmod_chart_id(&html),
            links: parse_mcmod_external_links(&html),
        })
    });
    cache_put(page_cache(), key, value.clone());
    value
}

fn search_class(query: &str) -> Option<McmodSearchHit> {
    if query.trim().is_empty() {
        return None;
    }
    let mut url = Url::parse("https://www.mcmod.cn/s").ok()?;
    url.query_pairs_mut().append_pair("key", query.trim());
    let html = get_text(url.as_str(), &request_headers()).ok()?;
    parse_mcmod_search(&html, query)
}

/// Look up an MC百科 entry by name / dependency id.
pub fn lookup_mcmod_class(query: &str) -> Option<McmodSearchHit> {
    let key = query.trim().to_lowercase();
    if key.is_empty() {
        return None;
    }
    if let Some(cached) = cache_get_optional(class_cache(), &key) {
        return cached;
    }
    let value = search_class(query);
    cache_put(class_cache(), key, value.clone());
    value
}

/// Look up a mod's relations; `None` on failure so the UI can decide.
pub fn lookup_mcmod_relations(req: &McmodRelationRequest) -> Option<McmodRelations> {
    let key = format!("{} {}", req.id, req.name).to_lowercase();
    if let Some(cached) = cache_get_optional(relations_cache(), &key) {
        return cached;
    }

    let value = (|| -> Option<McmodRelations> {
        // Search by display name first, then by mod id.
        let found = lookup_mcmod_class(&req.name)
            .or_else(|| lookup_mcmod_class(&req.id))?;
        let page = lookup_mcmod_page(&found.class_id)?;
        let chart_id = page.chart_id.clone()?;
        let file = format!("{chart_id}.json");
        let url = url_with_segments(
            "https://www.mcmod.cn",
            &[
                "static",
                "public",
                "json",
                "relation",
                "class",
                file.as_str(),
            ],
        )
        .ok()?;
        let json = get_text(url.as_str(), &request_headers()).ok()?;
        parse_mcmod_relations_json(
            &json,
            McmodRelationsOptions {
                class_id: found.class_id,
                title: if page.title.is_empty() {
                    found.title
                } else {
                    page.title
                },
                page_url: page.page_url,
                external_links: page.links,
            },
        )
    })();

    cache_put(relations_cache(), key, value.clone());
    value
}

/// Clear all in-memory caches (used by tests).
pub fn clear_mcmod_cache() {
    if let Ok(mut guard) = search_all_cache().lock() {
        guard.clear();
    }
    if let Ok(mut guard) = class_cache().lock() {
        guard.clear();
    }
    if let Ok(mut guard) = page_cache().lock() {
        guard.clear();
    }
    if let Ok(mut guard) = download_cache().lock() {
        guard.clear();
    }
    if let Ok(mut guard) = relations_cache().lock() {
        guard.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_normalisation() {
        assert_eq!(
            mcmod_english_name("YUNG 的矿井优化 (YUNG's Better Mineshafts)"),
            "YUNG's Better Mineshafts"
        );
        assert_eq!(mcmod_english_name("YUNG's Extras"), "YUNG's Extras");
        assert_eq!(mcmod_normalize("YUNG's API"), "yungsapi");
        assert_eq!(mcmod_normalize("联动模组"), "联动模组");
    }

    #[test]
    fn parses_search_page() {
        let search_html = r#"
<div class="result-item"><div class="head"><div class="class-category"><ul>
<li><a class="c_7" href="//www.mcmod.cn/class/category/7-1.html" target="_blank"></a></li>
</ul></div><a target="_blank" href="https://www.mcmod.cn/class/3372.html"><em>YUNG</em>'s <em>API</em></a></div>
<div class="body">由 Nick Young 制作的前置库</div></div>
<div class="result-item"><div class="head"><a href="/class/9384.html">YUNG 的下界要塞优化</a></div></div>"#;
        let hit = parse_mcmod_search(search_html, "YUNG's API").unwrap();
        assert_eq!(hit.class_id, "3372");
        assert_eq!(hit.title, "YUNG's API");
        assert_eq!(
            parse_mcmod_search(search_html, "YUNG 的下界要塞优化")
                .unwrap()
                .class_id,
            "9384"
        );
        assert!(parse_mcmod_search("<div>无结果</div>", "x").is_none());
    }

    #[test]
    fn parses_page_metadata() {
        let page_html = r#"<title>YUNG's API - MC百科|最大的Minecraft中文MOD百科</title>
<button type="button" id="class-relation-chart-btn" data-id="wwbjlTitrWNTjUvn">打开星图</button>"#;
        assert_eq!(
            parse_mcmod_chart_id(page_html).as_deref(),
            Some("wwbjlTitrWNTjUvn")
        );
        assert_eq!(
            parse_mcmod_chart_id(
                r#"<button data-id="abc" id="class-relation-chart-btn">x</button>"#
            )
            .as_deref(),
            Some("abc")
        );
        assert_eq!(
            parse_mcmod_title(page_html, "fallback"),
            "YUNG's API"
        );
        assert!(parse_mcmod_chart_id("<div>nothing</div>").is_none());
    }

    #[test]
    fn parses_relations_json() {
        let raw = r#"{
  "categories": [
    { "name": "前置模组" },
    { "name": "拓展模组" },
    { "name": "联动模组" },
    { "name": null }
  ],
  "nodes": [
    { "id": 0, "name": "Center", "category": 3 },
    { "id": 1, "classID": "100", "name": "前置 (Required Mod)", "category": 0 },
    { "id": 2, "classID": "101", "name": "拓展 (Extends Mod)", "category": 1 },
    { "id": 3, "classID": "102", "name": "联动 (Linked Mod)", "category": 2 },
    { "id": 4, "classID": "103", "name": "不相连 (Far Away)", "category": 1 }
  ],
  "links": [
    { "source": 0, "target": 1 },
    { "source": 0, "target": 2 },
    { "source": 0, "target": 3 }
  ]
}"#;
        let rel = parse_mcmod_relations_json(
            raw,
            McmodRelationsOptions {
                class_id: "3372".into(),
                title: "Center".into(),
                page_url: "https://www.mcmod.cn/class/3372.html".into(),
                external_links: vec![],
            },
        )
        .unwrap();
        assert_eq!(rel.nodes.len(), 4);
        assert!(!rel.nodes.iter().any(|node| node.class_id.as_deref() == Some("103")));
        assert_eq!(
            rel.nodes
                .iter()
                .find(|node| node.class_id.as_deref() == Some("100"))
                .unwrap()
                .category,
            McmodRelationCategory::Required
        );
        assert_eq!(
            rel.nodes
                .iter()
                .find(|node| node.class_id.as_deref() == Some("101"))
                .unwrap()
                .category,
            McmodRelationCategory::Extends
        );
        assert_eq!(
            rel.nodes
                .iter()
                .find(|node| node.class_id.as_deref() == Some("102"))
                .unwrap()
                .category,
            McmodRelationCategory::Linked
        );
        assert_eq!(
            rel.nodes
                .iter()
                .find(|node| node.class_id.as_deref() == Some("102"))
                .unwrap()
                .english_name,
            "Linked Mod"
        );
        assert_eq!(rel.center_id, 0);
        assert_eq!(rel.links.len(), 3);
        assert!(parse_mcmod_relations_json(
            "{oops",
            McmodRelationsOptions {
                class_id: "x".into(),
                title: "x".into(),
                page_url: "x".into(),
                external_links: vec![],
            }
        )
        .is_none());
    }

    #[test]
    fn parses_download_table() {
        let download_html = r#"<table><tr data-id="8850510" data-head='<span title="JAVA版">JAVA版</span><span title="NeoForge">NeoForge</span>' data-version="26.1.2/26.1.1" data-filename="YungsApi-26.1.2-NeoForge-6.1.3" data-suffix="jar"><td>YungsApi-26.1.2-NeoForge-6.1.3.jar</td><td>26.1.2/26.1.1</td><td data-original-title="439024 bytes">439 KB</td><td data-original-title="上传于: 1月前&amp;lt;br/&amp;gt;(2026-09-10 12:48:09)">2026-09-10 12:48:09</td></tr>
<tr data-id="8894735" data-head='<span title="Forge">Forge</span>' data-version="1.21.1/1.21" data-filename="YungsApi-1.21.1-Forge-5.1.9-all" data-suffix="jar"><td>YungsApi-1.21.1-Forge-5.1.9-all.jar</td><td data-original-title="1054561 bytes">1.01 MiB</td></tr></table>"#;
        let downloads =
            parse_mcmod_downloads(download_html, "https://www.mcmod.cn/download/3372.html");
        assert_eq!(downloads.len(), 2);
        assert_eq!(
            downloads[0].file_name,
            "YungsApi-26.1.2-NeoForge-6.1.3.jar"
        );
        assert_eq!(downloads[0].mc_versions, vec!["26.1.2", "26.1.1"]);
        assert!(downloads[0].loaders.contains(&"NeoForge".to_string()));
        assert_eq!(downloads[0].size, 439_024);
        assert_eq!(downloads[0].uploaded_at, "2026-09-10 12:48:09");
        assert_eq!(
            downloads[1].file_name,
            "YungsApi-1.21.1-Forge-5.1.9-all.jar"
        );
    }

    #[test]
    fn parses_external_links() {
        let encode = |text: &str| BASE64.encode(text.as_bytes());
        let link_html = format!(
            r#"
<a data-original-title="CurseForge: NeoForge/Forge" target="_blank" href="//link.mcmod.cn/target/{}"><svg></svg></a>
<a data-original-title="GitHub" target="_blank" href="//link.mcmod.cn/target/{}"><svg></svg></a>
<a href="https://github.com/Ahrwing/mcmod/issues/">意见反馈</a>"#,
            encode("https://www.curseforge.com/minecraft/mc-mods/yungs-api"),
            encode("https://github.com/yungnickyoung/YUNGs-API")
        );
        let links = parse_mcmod_external_links(&link_html);
        assert!(links.iter().any(|link| link.provider == "curseforge"));
        assert!(links.iter().any(|link| link.provider == "github"));
        assert_eq!(links.len(), 2);
        let curseforge = links
            .iter()
            .find(|link| link.provider == "curseforge")
            .unwrap();
        assert!(curseforge
            .loaders
            .as_ref()
            .unwrap()
            .contains(&"NeoForge".to_string()));
    }

    #[test]
    fn entity_decoding_is_tolerant() {
        // `&amp;` is decoded before `&lt;`, matching the TypeScript order, so
        // a double-encoded `&amp;lt;` ends up as `<`.
        assert_eq!(decode_entities("&amp;lt;"), "<");
        assert_eq!(decode_entities("a&#32;b"), "a b");
        assert_eq!(decode_entities("x&#x4e2d;y"), "x中y");
    }

    #[test]
    fn ascii_word_boundaries_ignore_cjk() {
        assert!(contains_word_ascii("JAVA版NeoForge", "NeoForge"));
        assert!(!contains_word_ascii("NeoForgeX", "NeoForge"));
        assert!(!contains_word_ascii("NeoForge", "Forge"));
    }
}
