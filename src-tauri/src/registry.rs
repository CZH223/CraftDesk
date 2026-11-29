//! Extension download sources that have their own dedicated flow
//! (ported from `src/main/registry.ts`).
//!
//! - Modrinth: official v2 API.
//! - MCDReforged: no public API. The official PluginCatalogue repository
//!   publishes `full-zh_cn.md` on its `catalogue` branch; that single file
//!   contains every plugin with Chinese names, descriptions, translated labels,
//!   dependencies and direct download links per release.

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::sources::{
    get_json_value, get_text, url_with_segments, RegistryHit, RegistryVersion,
};
use crate::util::now_ms;

const MCDR_CATALOGUE_URL: &str =
    "https://raw.githubusercontent.com/MCDReforged/PluginCatalogue/catalogue/full-zh_cn.md";
const MCDR_CACHE_TTL_MS: u64 = 12 * 60 * 60 * 1000;

// ---------------------------------------------------------------- Modrinth

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthHit {
    pub source: String,
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub author: String,
    pub downloads: u64,
    pub follows: u64,
    pub categories: Vec<String>,
    pub game_versions: Vec<String>,
    pub icon_url: Option<String>,
    pub project_type: String,
    pub license: String,
    pub updated_at: String,
    /// required / optional / unsupported / unknown
    pub server_side: String,
    pub client_side: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthVersion {
    pub id: String,
    pub name: String,
    pub version_number: String,
    pub version_type: String,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    pub published_at: String,
    pub downloads: u64,
    pub file_name: String,
    pub file_url: String,
    pub file_size: u64,
    pub required_dependencies: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ModrinthSearchOptions {
    pub query: String,
    /// mod / plugin / datapack
    pub project_type: String,
    pub game_version: Option<String>,
    /// fabric / forge / neoforge / paper / spigot ...
    pub loader: Option<String>,
    pub category: Option<String>,
    /// relevance / downloads / follows / newest / updated
    pub index: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

impl ModrinthSearchOptions {
    pub fn new(query: impl Into<String>, project_type: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            project_type: project_type.into(),
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthSearchResult {
    #[serde(default)]
    pub hits: Vec<ModrinthHit>,
    #[serde(default)]
    pub total: u64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ModrinthHitJson {
    project_id: String,
    slug: String,
    title: String,
    description: String,
    author: String,
    downloads: u64,
    follows: u64,
    categories: Vec<String>,
    display_categories: Option<Vec<String>>,
    versions: Vec<String>,
    icon_url: Option<String>,
    project_type: String,
    license: String,
    date_modified: String,
    server_side: Option<String>,
    client_side: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ModrinthSearchResponse {
    hits: Vec<ModrinthHitJson>,
    total_hits: u64,
}

pub fn search_modrinth(
    opts: &ModrinthSearchOptions,
) -> Result<ModrinthSearchResult, String> {
    // Facets are arrays of arrays: outer AND, inner OR.
    let mut facets: Vec<Vec<String>> = vec![vec![format!(
        "project_type:{}",
        opts.project_type
    )]];
    if let Some(version) = opts.game_version.as_deref() {
        if !version.is_empty() {
            facets.push(vec![format!("versions:{version}")]);
        }
    }
    if let Some(loader) = opts.loader.as_deref() {
        if !loader.is_empty() {
            facets.push(vec![format!("categories:{loader}")]);
        }
    }
    if let Some(category) = opts.category.as_deref() {
        if !category.is_empty() {
            facets.push(vec![format!("categories:{category}")]);
        }
    }

    let facets_json = serde_json::to_string(&facets)
        .map_err(|err| format!("生成 facets 失败: {err}"))?;
    let mut url = Url::parse("https://api.modrinth.com/v2/search")
        .map_err(|err| format!("无效 URL: {err}"))?;
    url.query_pairs_mut()
        .append_pair("query", &opts.query)
        .append_pair("limit", &opts.limit.unwrap_or(20).to_string())
        .append_pair("offset", &opts.offset.unwrap_or(0).to_string())
        .append_pair(
            "index",
            opts.index.as_deref().unwrap_or("relevance"),
        )
        .append_pair("facets", &facets_json);

    let value = get_json_value(url.as_str(), &[])?;
    let data: ModrinthSearchResponse =
        serde_json::from_value(value).map_err(|err| format!("Modrinth 返回格式异常: {err}"))?;

    let hits = data
        .hits
        .into_iter()
        .map(|hit| ModrinthHit {
            source: "modrinth".into(),
            project_id: hit.project_id,
            slug: hit.slug,
            title: hit.title,
            description: hit.description,
            author: hit.author,
            downloads: hit.downloads,
            follows: hit.follows,
            categories: hit.display_categories.unwrap_or(hit.categories),
            game_versions: hit.versions,
            icon_url: hit.icon_url,
            project_type: hit.project_type,
            license: hit.license,
            updated_at: hit.date_modified,
            server_side: hit.server_side.unwrap_or_default(),
            client_side: hit.client_side.unwrap_or_default(),
        })
        .collect();

    Ok(ModrinthSearchResult {
        hits,
        total: data.total_hits,
    })
}

#[derive(Clone, Debug, Default)]
pub struct ModrinthVersionFilter {
    pub game_version: Option<String>,
    pub loader: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ModrinthDependencyJson {
    project_id: Option<String>,
    dependency_type: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ModrinthFileJson {
    url: String,
    filename: String,
    size: u64,
    primary: bool,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ModrinthVersionJson {
    id: String,
    name: String,
    version_number: String,
    version_type: String,
    game_versions: Vec<String>,
    loaders: Vec<String>,
    date_published: String,
    downloads: u64,
    dependencies: Vec<ModrinthDependencyJson>,
    files: Vec<ModrinthFileJson>,
}

/// Fetch a project's versions filtered by game version / loader.
pub fn modrinth_versions(
    project_id: &str,
    filter: &ModrinthVersionFilter,
) -> Result<Vec<ModrinthVersion>, String> {
    let mut url = url_with_segments(
        "https://api.modrinth.com/v2/project",
        &[project_id, "version"],
    )?;
    {
        let mut params = url.query_pairs_mut();
        if let Some(version) = filter.game_version.as_deref() {
            if !version.is_empty() {
                params.append_pair(
                    "game_versions",
                    &serde_json::to_string(&[version]).unwrap_or_default(),
                );
            }
        }
        if let Some(loader) = filter.loader.as_deref() {
            if !loader.is_empty() {
                params.append_pair(
                    "loaders",
                    &serde_json::to_string(&[loader]).unwrap_or_default(),
                );
            }
        }
    }

    let value = get_json_value(url.as_str(), &[])?;
    let list: Vec<ModrinthVersionJson> =
        serde_json::from_value(value).map_err(|err| format!("Modrinth 返回格式异常: {err}"))?;

    Ok(list
        .into_iter()
        .map(|version| {
            let primary = version
                .files
                .iter()
                .find(|file| file.primary)
                .or_else(|| version.files.first());
            let required_dependencies = version
                .dependencies
                .into_iter()
                .filter(|dep| dep.dependency_type == "required")
                .filter_map(|dep| dep.project_id)
                .collect();
            ModrinthVersion {
                id: version.id,
                name: version.name,
                version_number: version.version_number,
                version_type: version.version_type,
                game_versions: version.game_versions,
                loaders: version.loaders,
                published_at: version.date_published,
                downloads: version.downloads,
                file_name: primary.map(|file| file.filename.clone()).unwrap_or_default(),
                file_url: primary.map(|file| file.url.clone()).unwrap_or_default(),
                file_size: primary.map(|file| file.size).unwrap_or(0),
                required_dependencies,
            }
        })
        .collect())
}

/// Map a server kind to Modrinth's loader identifier.
pub fn modrinth_loader_for_kind(kind: &str) -> String {
    match kind {
        "fabric" => "fabric",
        "forge" => "forge",
        "neoforge" => "neoforge",
        "paper" | "purpur" | "spigot" | "bukkit" => "paper",
        "velocity" => "velocity",
        "waterfall" => "waterfall",
        "bungeecord" => "bungeecord",
        _ => "",
    }
    .to_string()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthProjectRef {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub project_type: String,
}

#[derive(Clone, Debug, Default)]
pub struct WantedProject {
    /// Dependency-declared id, usually a Modrinth slug.
    pub id: String,
    pub name: Option<String>,
    /// `mod` or `plugin`.
    pub kind: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ModrinthProjectJson {
    id: String,
    slug: String,
    title: String,
    project_type: String,
}

fn normalize_project_name(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '_' && *ch != '-')
        .collect()
}

/// Resolve a dependency id / name to a Modrinth project.
///
/// Slugs and project ids are tried directly first; only when that fails do we
/// search, and search results must actually match the slug / title. Installing
/// a similarly-named mod is worse than installing nothing.
pub fn resolve_modrinth_project(wanted: &WantedProject) -> Option<ModrinthProjectRef> {
    let id = wanted.id.trim();
    let name = wanted.name.as_deref().unwrap_or("").trim();
    let mut candidates: Vec<&str> = Vec::new();
    if !id.is_empty() {
        candidates.push(id);
    }
    if !name.is_empty() {
        candidates.push(name);
    }

    for candidate in candidates {
        let url = match url_with_segments(
            "https://api.modrinth.com/v2/project",
            &[candidate],
        ) {
            Ok(url) => url,
            Err(_) => continue,
        };
        if let Ok(value) = get_json_value(url.as_str(), &[]) {
            if let Ok(project) = serde_json::from_value::<ModrinthProjectJson>(value) {
                if project.project_type == "mod" || project.project_type == "plugin" {
                    return Some(ModrinthProjectRef {
                        project_id: project.id,
                        slug: project.slug,
                        title: project.title,
                        project_type: project.project_type,
                    });
                }
            }
        }
    }

    let wanted_id = id.to_lowercase();
    let wanted_name = normalize_project_name(name);
    let matches = |hit: &ModrinthHit| -> bool {
        (!wanted_id.is_empty()
            && (hit.slug.to_lowercase() == wanted_id || hit.project_id == id))
            || (!wanted_name.is_empty() && normalize_project_name(&hit.title) == wanted_name)
            || (!wanted_name.is_empty() && normalize_project_name(&hit.slug) == wanted_name)
    };

    // Modrinth tokenises queries: hyphens can become spaces, and a trailing
    // `api` is often glued to the name (yungsapi -> yungs). Variants only
    // match if the slug / title lines up afterwards.
    let mut queries: Vec<String> = Vec::new();
    let push_unique = |queries: &mut Vec<String>, value: String| {
        if !value.is_empty() && !queries.contains(&value) {
            queries.push(value);
        }
    };
    push_unique(&mut queries, id.to_string());
    push_unique(&mut queries, replace_runs(id, &['_', '-'], " "));
    let id_lower = id.to_lowercase();
    if id_lower.ends_with("api") && id.chars().count() > 4 {
        let stripped = &id[..id.len() - 3];
        push_unique(&mut queries, stripped.to_string());
    }
    if !name.is_empty() && name != id {
        push_unique(&mut queries, name.to_string());
    }

    for query in queries {
        let opts = ModrinthSearchOptions {
            query,
            project_type: wanted.kind.clone(),
            limit: Some(10),
            index: Some("relevance".into()),
            ..Default::default()
        };
        if let Ok(search) = search_modrinth(&opts) {
            if let Some(hit) = search.hits.iter().find(|hit| matches(hit)) {
                return Some(ModrinthProjectRef {
                    project_id: hit.project_id.clone(),
                    slug: hit.slug.clone(),
                    title: hit.title.clone(),
                    project_type: hit.project_type.clone(),
                });
            }
        }
    }
    None
}

fn replace_runs(text: &str, chars: &[char], replacement: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for ch in text.chars() {
        if chars.contains(&ch) {
            if !in_run {
                out.push_str(replacement);
                in_run = true;
            }
        } else {
            in_run = false;
            out.push(ch);
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModCompat {
    Ok,
    Bad,
    Unknown,
}

/// Result shape for the star-graph "download / fill missing" flow.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatestModResult {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub version: Option<RegistryVersion>,
    /// Which source produced `version`: modrinth / curseforge / github.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// External page, useful for a manual fallback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
}

/// Decide whether a mod is installable on the current server version / loader.
pub fn modrinth_compatibility(
    wanted: &WantedProject,
    filter: &ModrinthVersionFilter,
) -> ModCompat {
    let id = wanted.id.trim();
    let name = wanted
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(id);
    let wanted_id = normalize_project_name(id);
    let wanted_name = normalize_project_name(name);
    let matches = |hit: &ModrinthHit| -> bool {
        (!wanted_id.is_empty()
            && (hit.project_id == id || normalize_project_name(&hit.slug) == wanted_id))
            || (!wanted_name.is_empty()
                && normalize_project_name(&hit.title) == wanted_name)
            || (!wanted_name.is_empty()
                && normalize_project_name(&hit.slug) == wanted_name)
    };

    let opts = ModrinthSearchOptions {
        query: name.to_string(),
        project_type: wanted.kind.clone(),
        game_version: filter.game_version.clone(),
        loader: filter.loader.clone(),
        limit: Some(10),
        index: Some("relevance".into()),
        ..Default::default()
    };
    if let Ok(search) = search_modrinth(&opts) {
        if search.hits.iter().any(matches) {
            return ModCompat::Ok;
        }
    }

    let Some(project) = resolve_modrinth_project(wanted) else {
        return ModCompat::Unknown;
    };
    match modrinth_versions(&project.project_id, filter) {
        Ok(versions) => {
            if latest_version(&versions).is_some() {
                ModCompat::Ok
            } else {
                ModCompat::Bad
            }
        }
        Err(_) => ModCompat::Unknown,
    }
}

/// Newest version with an actual download; Modrinth returns newest first, but
/// sort defensively.
pub fn latest_version(list: &[ModrinthVersion]) -> Option<ModrinthVersion> {
    let mut best: Option<&ModrinthVersion> = None;
    for version in list
        .iter()
        .filter(|version| !version.file_url.is_empty() && !version.file_name.is_empty())
    {
        if best.map_or(true, |current| version.published_at > current.published_at) {
            best = Some(version);
        }
    }
    best.cloned()
}

// ---------------------------------------------------------------- MCDReforged

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McdrRelease {
    pub version: String,
    pub file_name: String,
    pub size: u64,
    pub downloads: u64,
    pub uploaded_at: String,
    /// Direct `.mcdr` / `.pyz` link.
    pub url: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McdrDependency {
    pub id: String,
    pub requirement: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McdrPlugin {
    pub source: String,
    pub id: String,
    /// Catalogue gives the Chinese name; falls back to the id.
    pub name: String,
    pub version: String,
    pub authors: Vec<String>,
    pub description: String,
    /// Translated Chinese labels such as 「管理」「工具」.
    pub labels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub downloads: Option<u64>,
    pub repository: String,
    pub dependencies: Vec<McdrDependency>,
    /// Installable releases in catalogue order.
    pub releases: Vec<McdrRelease>,
}

fn heading_text(line: &str, level: usize) -> Option<&str> {
    let bytes = line.as_bytes();
    if bytes.len() <= level {
        return None;
    }
    if bytes[..level].iter().any(|byte| *byte != b'#') {
        return None;
    }
    // "####" must not be mistaken for a level-3 heading.
    if bytes[level] == b'#' {
        return None;
    }
    let rest = &line[level..];
    if !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    Some(rest.trim())
}

fn is_plugin_id(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn collect_sections(lines: &[&str]) -> std::collections::HashMap<String, String> {
    let mut sections = std::collections::HashMap::new();
    let mut current: Option<String> = None;
    let mut buffer = String::new();
    for line in lines {
        if let Some(title) = heading_text(line, 3) {
            if let Some(previous) = current.take() {
                sections.insert(previous, std::mem::take(&mut buffer));
            }
            current = Some(title.to_string());
            buffer.push_str(line);
            buffer.push('\n');
        } else if current.is_some() {
            buffer.push_str(line);
            buffer.push('\n');
        }
    }
    if let Some(previous) = current {
        sections.insert(previous, buffer);
    }
    sections
}

/// `- label: value` from a section; returns the trimmed value.
fn pick_value(section: &str, label: &str) -> String {
    for line in section.lines() {
        let line = line.trim_start();
        let Some(rest) = line.strip_prefix('-') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix(label) else {
            continue;
        };
        let rest = rest.trim_start();
        let rest = rest
            .strip_prefix(':')
            .or_else(|| rest.strip_prefix('：'))
            .unwrap_or("");
        let value = rest.trim();
        if !value.is_empty() {
            return value.to_string();
        }
    }
    String::new()
}

fn strip_md_emphasis(text: &str) -> String {
    text.chars()
        .filter(|ch| *ch != '`' && *ch != '*')
        .collect::<String>()
        .trim()
        .to_string()
}

fn is_dashes(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|ch| ch == '-')
}

fn parse_size(text: &str) -> u64 {
    static SIZE_RE: OnceLock<Regex> = OnceLock::new();
    let regex = SIZE_RE.get_or_init(|| {
        Regex::new(r"(?i)^([\d.]+)\s*(B|KB|MB|GB)?$").expect("valid size regex")
    });
    let Some(caps) = regex.captures(text.trim()) else {
        return 0;
    };
    let value = caps
        .get(1)
        .and_then(|m| m.as_str().parse::<f64>().ok())
        .unwrap_or(0.0);
    let unit = caps
        .get(2)
        .map(|m| m.as_str().to_ascii_uppercase())
        .unwrap_or_else(|| "B".into());
    let scale: u64 = match unit.as_str() {
        "GB" => 1 << 30,
        "MB" => 1 << 20,
        "KB" => 1 << 10,
        _ => 1,
    };
    (value * scale as f64).round() as u64
}

fn parse_links(line: &str) -> Vec<(String, String)> {
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    let regex = LINK_RE
        .get_or_init(|| Regex::new(r"\[([^\]]*)\]\(([^)]+)\)").expect("valid link regex"));
    regex
        .captures_iter(line)
        .map(|caps| {
            (
                caps.get(1).map(|m| m.as_str().trim()).unwrap_or("").to_string(),
                caps.get(2).map(|m| m.as_str().trim()).unwrap_or("").to_string(),
            )
        })
        .collect()
}

fn extract_digits(text: &str) -> u64 {
    let digits: String = text.chars().filter(|ch| ch.is_ascii_digit()).collect();
    digits.parse::<u64>().unwrap_or(0)
}

/// Does the segment starting at `start` (up to the next level-2 heading)
/// declare a plugin id? README bodies contain headings such as `## Usage` /
/// `## Config`; those must not cut the surrounding plugin block.
fn segment_declares_plugin(lines: &[&str], start: usize) -> bool {
    for (offset, line) in lines[start..].iter().enumerate() {
        if offset > 0 && heading_text(line, 2).is_some() {
            break;
        }
        if line.contains("插件 ID") {
            return true;
        }
    }
    false
}

/// Parse `full-zh_cn.md`.
///
/// Each plugin starts with a `## {id}` block and is split into `### section`
/// parts. Only 「基本信息」, 「插件依赖」 and 「下载」 are read; the long
/// README-style description section is skipped. The `- 插件 ID:` field is
/// used to confirm a block really is a plugin, so README headings cannot
/// truncate the block (the real download table comes after the description).
pub fn parse_mcdr_catalogue(markdown: &str) -> Vec<McdrPlugin> {
    struct Block<'a> {
        id: Option<String>,
        lines: Vec<&'a str>,
    }

    let lines: Vec<&str> = markdown.lines().collect();
    let mut blocks: Vec<Block<'_>> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if let Some(title) = heading_text(line, 2) {
            if is_plugin_id(title) && segment_declares_plugin(&lines, index) {
                blocks.push(Block {
                    id: Some(title.to_string()),
                    lines: vec![line],
                });
                continue;
            }
        }
        if let Some(current) = blocks.last_mut() {
            current.lines.push(line);
        }
    }

    let mut plugins = Vec::new();
    for block in blocks {
        let Some(id) = block.id else {
            continue;
        };
        let sections = collect_sections(&block.lines);

        let basic = sections.get("基本信息").map(String::as_str).unwrap_or("");
        let declared_id = strip_md_emphasis(&pick_value(basic, "插件 ID"));
        if !declared_id.is_empty() && declared_id != id {
            continue;
        }
        if !basic.contains("插件 ID") {
            continue;
        }

        let name = pick_value(basic, "插件名");
        let version = pick_value(basic, "版本");
        let downloads_raw = pick_value(basic, "总下载量");
        let repository = pick_value(basic, "仓库");
        let description = pick_value(basic, "描述");

        let authors = parse_links(&pick_value(basic, "作者"))
            .into_iter()
            .map(|(text, _)| text)
            .filter(|text| !text.is_empty())
            .collect();

        let labels = parse_links(&pick_value(basic, "标签"))
            .into_iter()
            .map(|(text, _)| strip_md_emphasis(&text))
            .filter(|text| !text.is_empty())
            .collect();

        // Dependency table: the first column is the plugin id.
        let mut dependencies = Vec::new();
        let dependency_section = sections
            .get("插件依赖")
            .map(String::as_str)
            .unwrap_or("");
        for line in dependency_section.lines() {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            if cells.len() < 4 {
                continue;
            }
            let link_id = parse_links(cells[1])
                .first()
                .map(|(text, _)| text.clone())
                .unwrap_or_else(|| cells[1].to_string());
            let dependency_id = strip_md_emphasis(&link_id);
            if dependency_id.is_empty()
                || dependency_id == "插件 ID"
                || is_dashes(&dependency_id)
            {
                continue;
            }
            dependencies.push(McdrDependency {
                id: dependency_id,
                requirement: cells[2].to_string(),
            });
        }

        // Download table: file | version | time | size | downloads | [下载](url)
        let mut releases = Vec::new();
        let download_section = sections.get("下载").map(String::as_str).unwrap_or("");
        for line in download_section.lines() {
            if !line.starts_with('|') {
                continue;
            }
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            if cells.len() < 7 {
                continue;
            }
            let file_name = parse_links(cells[1])
                .first()
                .map(|(text, _)| text.clone())
                .unwrap_or_else(|| cells[1].to_string());
            let release_version = cells[2];
            if file_name.is_empty() || file_name == "文件" || is_dashes(&file_name) {
                continue;
            }
            let action_links = parse_links(cells[6]);
            let url = action_links
                .iter()
                .find(|(text, _)| text == "下载")
                .or_else(|| action_links.first())
                .map(|(_, url)| url.clone())
                .unwrap_or_default();
            if url.is_empty() {
                continue;
            }

            releases.push(McdrRelease {
                version: release_version.to_string(),
                file_name,
                size: parse_size(cells[4]),
                downloads: extract_digits(cells[5]),
                uploaded_at: cells[3].to_string(),
                url,
            });
        }

        let downloads = extract_digits(&downloads_raw);
        plugins.push(McdrPlugin {
            source: "mcdr".into(),
            id: id.clone(),
            name: if name.is_empty() { id } else { name },
            version,
            authors,
            description,
            labels,
            downloads: if downloads > 0 { Some(downloads) } else { None },
            repository,
            dependencies,
            releases,
        });
    }
    plugins
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McdrCacheFile {
    fetched_at: u64,
    plugins: Vec<McdrPlugin>,
}

/// Fetch the MCDR plugin catalogue, with a 12-hour disk cache.
pub fn list_mcdr_plugins(cache_dir: &Path, force: bool) -> Result<Vec<McdrPlugin>, String> {
    let file = cache_dir.join("mcdr-catalogue.json");

    if !force {
        if let Ok(text) = std::fs::read_to_string(&file) {
            if let Ok(cached) = serde_json::from_str::<McdrCacheFile>(&text) {
                if now_ms().saturating_sub(cached.fetched_at) < MCDR_CACHE_TTL_MS
                    && !cached.plugins.is_empty()
                {
                    return Ok(cached.plugins);
                }
            }
        }
    }

    let markdown = get_text(MCDR_CATALOGUE_URL, &[])?;
    let plugins = parse_mcdr_catalogue(&markdown);
    if plugins.is_empty() {
        return Err("MCDReforged 插件目录解析为空，上游格式可能变了".into());
    }

    if std::fs::create_dir_all(cache_dir).is_ok() {
        if let Ok(json) = serde_json::to_string(&McdrCacheFile {
            fetched_at: now_ms(),
            plugins: plugins.clone(),
        }) {
            let _ = std::fs::write(&file, json);
        }
    }

    Ok(plugins)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GithubReleaseLite {
    tag_name: String,
    published_at: Option<String>,
    draft: bool,
    assets: Vec<GithubAssetLite>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GithubAssetLite {
    name: String,
    browser_download_url: String,
    size: u64,
    download_count: u64,
}

/// Fallback for catalogue plugins without release rows (e.g.
/// MirrorServerReforged): read the plugin's own GitHub Releases.
pub fn mcdr_releases_from_github(repository: &str) -> Result<Vec<McdrRelease>, String> {
    static REPO_RE: OnceLock<Regex> = OnceLock::new();
    let regex = REPO_RE.get_or_init(|| {
        Regex::new(r"(?i)github\.com/([^/]+)/([^/#?]+)").expect("valid repo regex")
    });
    let Some(caps) = regex.captures(repository) else {
        return Err("这个插件没有提供 GitHub 仓库地址，需要手动安装".into());
    };
    let owner = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let repo_raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
    let repo = repo_raw.strip_suffix(".git").unwrap_or(repo_raw);

    let mut url = url_with_segments(
        "https://api.github.com/repos",
        &[owner, repo, "releases"],
    )?;
    url.query_pairs_mut().append_pair("per_page", "15");

    let value = get_json_value(url.as_str(), &[])?;
    let list: Vec<GithubReleaseLite> =
        serde_json::from_value(value).map_err(|err| format!("GitHub 返回格式异常: {err}"))?;

    Ok(list
        .into_iter()
        .filter(|release| !release.draft)
        .filter_map(|release| {
            // MCDR only recognises .mcdr and .pyz packages.
            let asset = release
                .assets
                .iter()
                .find(|asset| asset.name.ends_with(".mcdr"))
                .or_else(|| {
                    release
                        .assets
                        .iter()
                        .find(|asset| asset.name.ends_with(".pyz"))
                })?;
            (!asset.browser_download_url.is_empty()).then(|| McdrRelease {
                version: release.tag_name,
                file_name: asset.name.clone(),
                size: asset.size,
                downloads: asset.download_count,
                uploaded_at: release.published_at.unwrap_or_default(),
                url: asset.browser_download_url.clone(),
            })
        })
        .collect())
}

/// Convenience wrapper used by the Modrinth adapter tests / callers.
pub fn modrinth_hit_as_registry(hit: &ModrinthHit) -> RegistryHit {
    crate::sources::modrinth_hit_to_registry(hit)
}

/// Kept for parity with the TypeScript module's exported types.
pub type ModrinthVersionList = Vec<ModrinthVersion>;

/// A compact view used by callers that only need the first file of a version.
pub fn version_for_registry(version: &ModrinthVersion) -> RegistryVersion {
    RegistryVersion {
        id: version.id.clone(),
        name: version.version_number.clone(),
        channel: version.version_type.clone(),
        file_name: version.file_name.clone(),
        file_url: version.file_url.clone(),
        file_size: version.file_size,
        downloads: version.downloads,
        published_at: version.published_at.clone(),
        game_versions: version.game_versions.clone(),
        loaders: version.loaders.clone(),
    }
}

/// Search helper that filters out values already seen while keeping order.
fn unique(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| !value.is_empty() && seen.insert(value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(id: &str, published: &str) -> ModrinthVersion {
        ModrinthVersion {
            id: id.into(),
            name: id.into(),
            version_number: id.into(),
            version_type: "release".into(),
            game_versions: vec!["1.21.1".into()],
            loaders: vec!["fabric".into()],
            published_at: published.into(),
            downloads: 0,
            file_name: "mod.jar".into(),
            file_url: "https://example.invalid/mod.jar".into(),
            file_size: 1,
            required_dependencies: vec![],
        }
    }

    #[test]
    fn latest_version_sorts_and_skips_empty_files() {
        let newest = latest_version(&[
            version("old", "2024-01-01T00:00:00Z"),
            version("new", "2025-06-01T00:00:00Z"),
            version("middle", "2024-09-01T00:00:00Z"),
        ])
        .unwrap();
        assert_eq!(newest.id, "new");

        let usable = latest_version(&[
            ModrinthVersion {
                file_url: String::new(),
                ..version("no-file", "2025-09-01T00:00:00Z")
            },
            ModrinthVersion {
                file_name: String::new(),
                ..version("no-name", "2025-08-01T00:00:00Z")
            },
            version("usable", "2024-01-01T00:00:00Z"),
        ])
        .unwrap();
        assert_eq!(usable.id, "usable");
        assert!(latest_version(&[]).is_none());
    }

    #[test]
    fn latest_version_does_not_mutate_input() {
        let list = vec![
            version("a", "2024-01-01T00:00:00Z"),
            version("b", "2025-01-01T00:00:00Z"),
        ];
        let _ = latest_version(&list);
        assert_eq!(list[0].id, "a");
    }

    #[test]
    fn loader_mapping_matches_ts() {
        let cases = [
            ("fabric", "fabric"),
            ("forge", "forge"),
            ("neoforge", "neoforge"),
            ("paper", "paper"),
            ("purpur", "paper"),
            ("velocity", "velocity"),
            ("bungeecord", "bungeecord"),
            ("vanilla", ""),
            ("unknown", ""),
        ];
        for (kind, expected) in cases {
            assert_eq!(modrinth_loader_for_kind(kind), expected);
        }
    }

    #[test]
    fn parses_mcdr_catalogue_blocks() {
        let markdown = r#"## sample_plugin

### 基本信息
- 插件 ID: `sample_plugin`
- 插件名: 示例插件
- 版本: v1.2.3
- 总下载量: 1,234
- 作者: [Alice](https://github.com/alice)
- 标签: [`管理`](https://example.com/tag), [`工具`](https://example.com/tool)
- 仓库: https://github.com/alice/sample
- 描述: 一个示例插件

### 插件依赖
| 插件 ID | 版本 |
| --- | --- |
| `dependency` | >=1.0 |

### 介绍
# SamplePlugin

Some description.

## Config

README heading that must not cut the plugin block.

### 下载
| 文件 | 版本 | 时间 | 大小 | 下载数 | 下载 |
| --- | --- | --- | --- | --- | --- |
| [plugin-1.2.3.mcdr](https://example.com/plugin-1.2.3.mcdr) | 1.2.3 | 2025-01-01 | 2.46KB | 1,234 | [下载](https://example.com/plugin-1.2.3.mcdr) |

## second_plugin

### 基本信息
- 插件 ID: `second_plugin`
- 插件名: 第二个插件
"#;
        let plugins = parse_mcdr_catalogue(markdown);
        assert_eq!(plugins.len(), 2);
        let plugin = &plugins[0];
        assert_eq!(plugin.id, "sample_plugin");
        assert_eq!(plugin.source, "mcdr");
        assert_eq!(plugin.name, "示例插件");
        assert_eq!(plugin.version, "v1.2.3");
        assert_eq!(plugin.authors, vec!["Alice"]);
        assert_eq!(plugin.labels, vec!["管理", "工具"]);
        assert_eq!(plugin.downloads, Some(1234));
        assert_eq!(plugin.repository, "https://github.com/alice/sample");
        assert_eq!(plugin.dependencies.len(), 1);
        assert_eq!(plugin.dependencies[0].id, "dependency");
        assert_eq!(plugin.dependencies[0].requirement, ">=1.0");
        assert_eq!(plugin.releases.len(), 1);
        assert_eq!(plugin.releases[0].file_name, "plugin-1.2.3.mcdr");
        assert_eq!(plugin.releases[0].size, 2519);
        assert_eq!(plugin.releases[0].downloads, 1234);
        assert_eq!(plugin.releases[0].uploaded_at, "2025-01-01");
        assert_eq!(plugin.releases[0].url, "https://example.com/plugin-1.2.3.mcdr");
        assert_eq!(plugins[1].id, "second_plugin");
        assert_eq!(plugins[1].name, "第二个插件");
    }

    #[test]
    fn rejects_blocks_with_mismatched_declared_id() {
        let markdown = r#"## real_plugin

### 基本信息
- 插件 ID: `other_plugin`
- 插件名: Wrong
"#;
        assert!(parse_mcdr_catalogue(markdown).is_empty());
    }

    #[test]
    fn size_parser_handles_units() {
        assert_eq!(parse_size("439024"), 439_024);
        assert_eq!(parse_size("2.46KB"), 2519);
        assert_eq!(parse_size("1.2MB"), 1_258_291);
        assert_eq!(parse_size("1GB"), 1_073_741_824);
        assert_eq!(parse_size("bad"), 0);
    }

    #[test]
    fn unique_filters_empty_and_duplicates() {
        assert_eq!(
            unique(vec!["a".into(), "".into(), "a".into(), "b".into()]),
            vec!["a", "b"]
        );
    }
}
