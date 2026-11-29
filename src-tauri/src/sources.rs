//! Extension download sources (ported from `src/main/sources.ts`).
//!
//! Every site exposes a different JSON shape; this module normalises them to
//! [`RegistryHit`] / [`RegistryVersion`] so the UI only ever sees one shape.
//!
//! Availability of each source:
//! - Modrinth    official v2 API, fully usable
//! - Hangar      official v1 API, platform/version filters, CDN download links
//! - SpigotMC    no official API, uses the third-party Spiget. Downloads are
//!               blocked by Cloudflare unless the resource is externally hosted
//! - CurseForge  official API, requires a user-supplied key

use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::registry::ModrinthHit;

pub(crate) const USER_AGENT: &str = "CraftDesk/1.0 (Minecraft server manager)";
const TIMEOUT_SECS: u64 = 25;
const CONNECT_TIMEOUT_SECS: u64 = 15;

// ---------------------------------------------------------------- HTTP

fn http_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .user_agent(USER_AGENT)
            .timeout_connect(Duration::from_secs(CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(TIMEOUT_SECS))
            // Honour ALL_PROXY / HTTPS_PROXY / HTTP_PROXY from the environment.
            .try_proxy_from_env(true)
            .build()
    })
}

fn call(
    url: &str,
    headers: &[(&str, &str)],
    accept: &str,
) -> Result<ureq::Response, String> {
    let mut request = http_agent().get(url).set("Accept", accept);
    for (key, value) in headers {
        request = request.set(key, value);
    }
    request.call().map_err(|err| match err {
        ureq::Error::Status(code, response) => {
            format!("HTTP {code} {}", response.status_text())
        }
        other => format!("请求失败: {other}"),
    })
}

/// Fetch a URL and parse it as JSON. `headers` override the defaults.
pub(crate) fn get_json_value(
    url: &str,
    headers: &[(&str, &str)],
) -> Result<Value, String> {
    let response = call(url, headers, "application/json")?;
    response
        .into_json::<Value>()
        .map_err(|err| format!("解析 JSON 失败: {err}"))
}

/// Fetch a URL as text. `headers` override the defaults.
pub(crate) fn get_text(url: &str, headers: &[(&str, &str)]) -> Result<String, String> {
    let response = call(url, headers, "*/*")?;
    response
        .into_string()
        .map_err(|err| format!("读取响应失败: {err}"))
}

/// Append path segments to an absolute URL, percent-encoding each segment.
pub(crate) fn url_with_segments(base: &str, segments: &[&str]) -> Result<Url, String> {
    let mut url = Url::parse(base).map_err(|err| format!("无效 URL: {err}"))?;
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| "无效 URL".to_string())?;
        for segment in segments {
            path.push(segment);
        }
    }
    Ok(url)
}

/// Convert Unix seconds to the same ISO-8601 shape as JS `toISOString()`.
pub(crate) fn iso_from_unix(secs: i64) -> String {
    if secs <= 0 {
        return String::new();
    }
    let days = secs.div_euclid(86_400);
    let seconds_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.000Z"
    )
}

/// Howard Hinnant's `civil_from_days` (proleptic Gregorian calendar).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 { y + 1 } else { y },
        m as u32,
        d as u32,
    )
}

// ---------------------------------------------------------------- shared model

/// Unified search / browse hit consumed by the renderer.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryHit {
    pub source: String,
    /// Source-local unique id: Modrinth projectId, Hangar owner/slug,
    /// Spigot resource id, CurseForge modId.
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub page_url: String,
    #[serde(default)]
    pub extra: Vec<String>,
    #[serde(default)]
    pub installable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    /// Modrinth's project type (`mod` / `plugin`); other sources are single-kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_type: Option<String>,
}

/// Unified installable version.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RegistryVersion {
    pub id: String,
    /// Version number / display name.
    #[serde(default)]
    pub name: String,
    /// `release` / `beta` / `alpha`.
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub file_name: String,
    #[serde(default)]
    pub file_url: String,
    #[serde(default)]
    pub file_size: u64,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    #[serde(default)]
    pub hits: Vec<RegistryHit>,
    #[serde(default)]
    pub total: u64,
}

#[derive(Clone, Debug, Default)]
pub struct SearchOptions {
    pub query: String,
    /// Target server MC version.
    pub game_version: Option<String>,
    /// `fabric` / `paper` / `velocity` ...
    pub loader: Option<String>,
    /// `mod` or `plugin`.
    pub kind: String,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    /// CurseForge only.
    pub api_key: Option<String>,
}

impl SearchOptions {
    pub fn new(query: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            kind: kind.into(),
            ..Default::default()
        }
    }
}

// ---------------------------------------------------------------- Hangar

const HANGAR: &str = "https://hangar.papermc.io/api/v1";

/// Map a CraftDesk server kind to a Hangar platform identifier.
pub fn hangar_platform(kind: &str) -> String {
    match kind {
        "velocity" => "VELOCITY",
        "waterfall" => "WATERFALL",
        "bungeecord" => "BUNGEECORD",
        _ => "PAPER",
    }
    .to_string()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HangarProject {
    name: String,
    namespace: HangarNamespace,
    description: String,
    stats: HangarStats,
    category: Option<String>,
    #[serde(rename = "avatarUrl")]
    avatar_url: Option<String>,
    #[serde(rename = "lastUpdated")]
    last_updated: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HangarNamespace {
    owner: String,
    slug: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HangarStats {
    downloads: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HangarSearchResponse {
    pagination: HangarPagination,
    result: Vec<HangarProject>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HangarPagination {
    count: u64,
}

pub fn search_hangar(opts: &SearchOptions, platform: &str) -> Result<SearchResult, String> {
    let mut url = Url::parse(&format!("{HANGAR}/projects"))
        .map_err(|err| format!("无效 URL: {err}"))?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("q", &opts.query)
            .append_pair("limit", &opts.limit.unwrap_or(20).to_string())
            .append_pair("offset", &opts.offset.unwrap_or(0).to_string())
            .append_pair("platform", platform);
        // Hangar sorts by relevance when a query is present; an explicit
        // `-relevance` is rejected with 400. Only browsing needs `sort`.
        if opts.query.trim().is_empty() {
            query.append_pair("sort", "-downloads");
        }
        if let Some(version) = opts.game_version.as_deref() {
            if !version.is_empty() {
                query.append_pair("version", version);
            }
        }
    }

    let value = get_json_value(url.as_str(), &[])?;
    let data: HangarSearchResponse =
        serde_json::from_value(value).map_err(|err| format!("Hangar 返回格式异常: {err}"))?;

    let hits = data
        .result
        .into_iter()
        .map(|project| {
            let id = format!("{}/{}", project.namespace.owner, project.namespace.slug);
            let page_url = format!(
                "https://hangar.papermc.io/{}/{}",
                project.namespace.owner, project.namespace.slug
            );
            RegistryHit {
                source: "hangar".into(),
                id,
                name: project.name,
                description: project.description,
                authors: vec![project.namespace.owner],
                downloads: project.stats.downloads.unwrap_or(0),
                icon_url: project.avatar_url,
                categories: project.category.into_iter().collect(),
                page_url,
                extra: vec![],
                installable: true,
                blocked_reason: None,
                project_type: Some("plugin".into()),
            }
        })
        .collect();

    Ok(SearchResult {
        hits,
        total: data.pagination.count,
    })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HangarVersion {
    name: String,
    channel: Option<HangarChannel>,
    #[serde(rename = "createdAt")]
    created_at: Option<String>,
    #[serde(rename = "platformDependencies")]
    platform_dependencies: std::collections::HashMap<String, Vec<String>>,
    downloads: std::collections::HashMap<String, HangarDownload>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HangarChannel {
    name: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HangarDownload {
    #[serde(rename = "fileInfo")]
    file_info: Option<HangarFileInfo>,
    #[serde(rename = "downloadUrl")]
    download_url: Option<String>,
    #[serde(rename = "externalUrl")]
    external_url: Option<String>,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
struct HangarFileInfo {
    name: String,
    #[serde(rename = "sizeBytes")]
    size_bytes: u64,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HangarVersionsResponse {
    result: Vec<HangarVersion>,
}

pub fn hangar_versions(
    id: &str,
    platform: &str,
    game_version: Option<&str>,
) -> Result<Vec<RegistryVersion>, String> {
    let mut url = Url::parse(&format!("{HANGAR}/projects/{id}/versions"))
        .map_err(|err| format!("无效 URL: {err}"))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("limit", "25").append_pair("platform", platform);
        if let Some(version) = game_version {
            if !version.is_empty() {
                query.append_pair("platformVersion", version);
            }
        }
    }

    let value = get_json_value(url.as_str(), &[])?;
    let data: HangarVersionsResponse =
        serde_json::from_value(value).map_err(|err| format!("Hangar 返回格式异常: {err}"))?;

    Ok(data
        .result
        .into_iter()
        .filter_map(|version| {
            let download = version.downloads.get(platform)?;
            let file_url = download
                .download_url
                .clone()
                .or_else(|| download.external_url.clone())
                .filter(|url| !url.is_empty())?;
            let file_info = download.file_info.clone().unwrap_or_default();
            Some(RegistryVersion {
                id: version.name.clone(),
                name: version.name.clone(),
                channel: version
                    .channel
                    .map(|channel| channel.name.to_lowercase())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| "release".into()),
                file_name: file_info.name,
                file_url,
                file_size: file_info.size_bytes,
                downloads: 0,
                published_at: version.created_at.unwrap_or_default(),
                game_versions: version
                    .platform_dependencies
                    .get(platform)
                    .cloned()
                    .unwrap_or_default(),
                loaders: vec![platform.to_lowercase()],
            })
        })
        .collect())
}

// ---------------------------------------------------------------- SpigotMC (Spiget)

const SPIGET: &str = "https://api.spiget.org/v2";

#[derive(Deserialize, Default)]
#[serde(default)]
struct SpigetResource {
    id: u64,
    name: String,
    tag: Option<String>,
    description: Option<String>,
    external: Option<bool>,
    premium: Option<bool>,
    downloads: Option<u64>,
    file: Option<SpigetFile>,
    author: Option<SpigetAuthor>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SpigetFile {
    #[serde(rename = "type")]
    file_type: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SpigetAuthor {
    name: Option<String>,
}

fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

pub fn search_spigot(opts: &SearchOptions) -> Result<SearchResult, String> {
    let size = opts.limit.unwrap_or(20).max(1);
    let page = (opts.offset.unwrap_or(0) / size) + 1;

    let query = opts.query.trim();
    let mut url = Url::parse(SPIGET).map_err(|err| format!("无效 URL: {err}"))?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| "无效 URL".to_string())?;
        if query.is_empty() {
            segments.push("resources");
        } else {
            segments.extend(["search", "resources", query]);
        }
    }
    {
        let mut params = url.query_pairs_mut();
        params
            .append_pair("size", &size.to_string())
            .append_pair("page", &page.to_string())
            .append_pair("sort", "-downloads");
        if query.is_empty() {
            params.append_pair("fields", "id,name,tag,external,premium,downloads,file,rating");
        }
    }

    let value = get_json_value(url.as_str(), &[])?;
    let list: Vec<SpigetResource> =
        serde_json::from_value(value).map_err(|err| format!("Spiget 返回格式异常: {err}"))?;

    let hits = list
        .iter()
        .map(|resource| {
            // SpigotMC downloads sit behind Cloudflare. Only `external`
            // resources (hosted on GitHub etc.) can be fetched programmatically.
            let premium = resource.premium.unwrap_or(false);
            let external = resource.external.unwrap_or(false);
            let blocked = if premium {
                Some("付费资源，需要到 SpigotMC 购买".to_string())
            } else if external {
                None
            } else {
                Some(
                    "SpigotMC 的下载有 Cloudflare 保护，无法自动下载，请点「主页」手动下载"
                        .to_string(),
                )
            };

            let description = resource
                .description
                .as_deref()
                .map(strip_html_tags)
                .map(|text| {
                    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    truncate_chars(&collapsed, 200)
                })
                .unwrap_or_default();

            let mut extra = Vec::new();
            extra.push(if external { "外部托管" } else { "Spigot 托管" }.to_string());
            if premium {
                extra.push("付费".to_string());
            }

            RegistryHit {
                source: "spigot".into(),
                id: resource.id.to_string(),
                name: resource.name.clone(),
                description,
                authors: resource
                    .author
                    .as_ref()
                    .and_then(|author| author.name.clone())
                    .filter(|name| !name.is_empty())
                    .into_iter()
                    .collect(),
                downloads: resource.downloads.unwrap_or(0),
                icon_url: None,
                categories: resource.tag.clone().into_iter().collect(),
                page_url: format!("https://www.spigotmc.org/resources/{}/", resource.id),
                extra,
                installable: blocked.is_none(),
                blocked_reason: blocked,
                project_type: Some("plugin".into()),
            }
        })
        .collect();

    // Spiget has no reliable total; mirror the TypeScript heuristic.
    let count = list.len() as u64;
    let total = count
        .saturating_add(opts.offset.unwrap_or(0) as u64)
        .saturating_add(if count == size as u64 { size as u64 } else { 0 });

    Ok(SearchResult { hits, total })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SpigetLatestVersion {
    id: u64,
    name: String,
    #[serde(rename = "releaseDate")]
    release_date: Option<i64>,
    downloads: Option<u64>,
}

/// Spiget only exposes the latest version, which is enough for plugins.
pub fn spigot_versions(id: &str) -> Result<Vec<RegistryVersion>, String> {
    let url = format!("{SPIGET}/resources/{id}/versions/latest");
    let value = get_json_value(&url, &[])?;
    let version: SpigetLatestVersion =
        serde_json::from_value(value).map_err(|err| format!("Spiget 返回格式异常: {err}"))?;

    Ok(vec![RegistryVersion {
        id: version.id.to_string(),
        name: version.name.clone(),
        channel: "release".into(),
        // The real filename is only visible in the download response headers.
        file_name: format!("spigot-{id}-{}.jar", version.name),
        // Spiget's download endpoint 302s to the real URL; ureq follows it.
        file_url: format!("{SPIGET}/resources/{id}/download"),
        file_size: 0,
        downloads: version.downloads.unwrap_or(0),
        published_at: version
            .release_date
            .map(iso_from_unix)
            .unwrap_or_default(),
        game_versions: vec![],
        loaders: vec![],
    }])
}

// ---------------------------------------------------------------- CurseForge

const CF: &str = "https://api.curseforge.com/v1";
const CF_GAME_ID: u32 = 432; // Minecraft

/// Map a loader name to CurseForge's loader enum.
pub fn cf_loader(loader: Option<&str>) -> Option<u32> {
    match loader {
        Some("forge") => Some(1),
        Some("fabric") => Some(4),
        Some("quilt") => Some(5),
        Some("neoforge") => Some(6),
        _ => None,
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CfMod {
    id: u64,
    name: String,
    slug: String,
    summary: String,
    #[serde(rename = "downloadCount")]
    download_count: u64,
    logo: Option<CfLogo>,
    authors: Vec<CfAuthor>,
    categories: Vec<CfCategory>,
    links: Option<CfLinks>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CfLogo {
    #[serde(rename = "thumbnailUrl")]
    thumbnail_url: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CfAuthor {
    name: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CfCategory {
    name: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CfLinks {
    #[serde(rename = "websiteUrl")]
    website_url: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CfSearchResponse {
    data: Vec<CfMod>,
    pagination: CfPagination,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CfPagination {
    #[serde(rename = "totalCount")]
    total_count: u64,
}

pub fn search_curseforge(opts: &SearchOptions) -> Result<SearchResult, String> {
    let api_key = opts
        .api_key
        .as_deref()
        .filter(|key| !key.is_empty())
        .ok_or_else(|| "CurseForge 需要 API Key，请到「设置」里填写".to_string())?;

    let mut url = Url::parse(&format!("{CF}/mods/search"))
        .map_err(|err| format!("无效 URL: {err}"))?;
    {
        let mut params = url.query_pairs_mut();
        params
            .append_pair("gameId", &CF_GAME_ID.to_string())
            .append_pair("searchFilter", &opts.query)
            .append_pair("pageSize", &opts.limit.unwrap_or(20).to_string())
            .append_pair("index", &opts.offset.unwrap_or(0).to_string())
            // 2 = popularity, 6 = total downloads
            .append_pair("sortField", if opts.query.is_empty() { "6" } else { "2" })
            .append_pair("sortOrder", "desc");
        if let Some(version) = opts.game_version.as_deref() {
            if !version.is_empty() {
                params.append_pair("gameVersion", version);
            }
        }
        if let Some(loader) = cf_loader(opts.loader.as_deref()) {
            params.append_pair("modLoaderType", &loader.to_string());
        }
    }

    let value = get_json_value(url.as_str(), &[("x-api-key", api_key)])?;
    let data: CfSearchResponse =
        serde_json::from_value(value).map_err(|err| format!("CurseForge 返回格式异常: {err}"))?;

    let hits = data
        .data
        .into_iter()
        .map(|item| {
            let page_url = item
                .links
                .and_then(|links| links.website_url)
                .filter(|url| !url.is_empty())
                .unwrap_or_else(|| {
                    format!(
                        "https://www.curseforge.com/minecraft/mc-mods/{}",
                        item.slug
                    )
                });
            RegistryHit {
                source: "curseforge".into(),
                id: item.id.to_string(),
                name: item.name,
                description: item.summary,
                authors: item
                    .authors
                    .into_iter()
                    .map(|author| author.name)
                    .filter(|name| !name.is_empty())
                    .collect(),
                downloads: item.download_count,
                icon_url: item.logo.and_then(|logo| logo.thumbnail_url),
                categories: item
                    .categories
                    .into_iter()
                    .map(|category| category.name)
                    .collect(),
                page_url,
                extra: vec![],
                installable: true,
                blocked_reason: None,
                project_type: Some("mod".into()),
            }
        })
        .collect();

    Ok(SearchResult {
        hits,
        total: data.pagination.total_count,
    })
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CfFileEntry {
    id: u64,
    #[serde(rename = "displayName")]
    display_name: String,
    #[serde(rename = "fileName")]
    file_name: String,
    #[serde(rename = "fileLength")]
    file_length: u64,
    #[serde(rename = "downloadUrl")]
    download_url: Option<String>,
    #[serde(rename = "fileDate")]
    file_date: Option<String>,
    #[serde(rename = "releaseType")]
    release_type: u32,
    #[serde(rename = "downloadCount")]
    download_count: Option<u64>,
    #[serde(rename = "gameVersions")]
    game_versions: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CfFilesResponse {
    data: Vec<CfFileEntry>,
}

pub fn curseforge_versions(
    id: &str,
    api_key: Option<&str>,
    game_version: Option<&str>,
    loader: Option<&str>,
) -> Result<Vec<RegistryVersion>, String> {
    let api_key = api_key
        .filter(|key| !key.is_empty())
        .ok_or_else(|| "CurseForge 需要 API Key".to_string())?;

    let mut url = Url::parse(&format!("{CF}/mods/{id}/files"))
        .map_err(|err| format!("无效 URL: {err}"))?;
    {
        let mut params = url.query_pairs_mut();
        params.append_pair("pageSize", "25");
        if let Some(version) = game_version {
            if !version.is_empty() {
                params.append_pair("gameVersion", version);
            }
        }
        if let Some(loader) = cf_loader(loader) {
            params.append_pair("modLoaderType", &loader.to_string());
        }
    }

    let value = get_json_value(url.as_str(), &[("x-api-key", api_key)])?;
    let data: CfFilesResponse =
        serde_json::from_value(value).map_err(|err| format!("CurseForge 返回格式异常: {err}"))?;

    // releaseType: 1=release 2=beta 3=alpha
    let channels = ["release", "release", "beta", "alpha"];

    Ok(data
        .data
        .into_iter()
        .filter_map(|file| {
            let file_url = file.download_url.filter(|url| !url.is_empty())?;
            Some(RegistryVersion {
                id: file.id.to_string(),
                name: file.display_name,
                channel: channels
                    .get(file.release_type as usize)
                    .copied()
                    .unwrap_or("release")
                    .to_string(),
                file_name: file.file_name,
                file_url,
                file_size: file.file_length,
                downloads: file.download_count.unwrap_or(0),
                published_at: file.file_date.unwrap_or_default(),
                game_versions: file.game_versions,
                loaders: vec![],
            })
        })
        .collect())
}

// ---------------------------------------------------------------- Modrinth adapter

pub fn modrinth_hit_to_registry(hit: &ModrinthHit) -> RegistryHit {
    let client_only = hit.server_side == "unsupported";
    RegistryHit {
        source: "modrinth".into(),
        id: hit.project_id.clone(),
        name: hit.title.clone(),
        description: hit.description.clone(),
        authors: vec![hit.author.clone()],
        downloads: hit.downloads,
        icon_url: hit.icon_url.clone(),
        categories: hit.categories.clone(),
        page_url: format!("https://modrinth.com/project/{}", hit.slug),
        extra: if client_only {
            vec!["仅客户端".into()]
        } else {
            vec![]
        },
        installable: !client_only,
        blocked_reason: if client_only {
            Some("这个项目只支持客户端，装到服务端不会生效".into())
        } else {
            None
        },
        project_type: Some(hit.project_type.clone()),
    }
}

// ---------------------------------------------------------------- source list

#[derive(Clone, Debug)]
pub struct SourceInfo {
    pub key: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
}

pub const SOURCES: [SourceInfo; 5] = [
    SourceInfo {
        key: "modrinth",
        label: "Modrinth",
        hint: "模组与插件，API 最完整",
    },
    SourceInfo {
        key: "hangar",
        label: "Hangar",
        hint: "Paper 官方插件站",
    },
    SourceInfo {
        key: "spigot",
        label: "SpigotMC",
        hint: "老牌插件站，Spigot 自托管的资源无法自动下载",
    },
    SourceInfo {
        key: "curseforge",
        label: "CurseForge",
        hint: "模组为主，需要自备 API Key",
    },
    SourceInfo {
        key: "mcdr",
        label: "MCDR 插件",
        hint: "MCDReforged 的 Python 插件",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modrinth_hit_maps_to_registry_shape() {
        let hit = ModrinthHit {
            source: "modrinth".into(),
            project_id: "abc123".into(),
            slug: "sodium".into(),
            title: "Sodium".into(),
            description: "Fast renderer".into(),
            author: "jellysquid3".into(),
            downloads: 12_345,
            follows: 42,
            categories: vec!["optimization".into()],
            game_versions: vec!["1.21.1".into()],
            icon_url: Some("https://cdn.modrinth.com/x.png".into()),
            project_type: "mod".into(),
            license: "LGPL-3.0".into(),
            updated_at: "2025-01-01T00:00:00Z".into(),
            server_side: "required".into(),
            client_side: "required".into(),
        };
        let registry = modrinth_hit_to_registry(&hit);
        assert_eq!(registry.source, "modrinth");
        assert_eq!(registry.id, "abc123");
        assert_eq!(registry.page_url, "https://modrinth.com/project/sodium");
        assert!(registry.installable);
        assert!(registry.blocked_reason.is_none());
        assert!(registry.extra.is_empty());

        let client_only = ModrinthHit {
            server_side: "unsupported".into(),
            ..hit
        };
        let registry = modrinth_hit_to_registry(&client_only);
        assert!(!registry.installable);
        assert_eq!(registry.extra, vec!["仅客户端"]);
        assert!(registry.blocked_reason.is_some());
    }

    #[test]
    fn iso_epoch_matches_js_shape() {
        assert_eq!(iso_from_unix(0), "");
        assert_eq!(iso_from_unix(1_700_000_000), "2023-11-14T22:13:20.000Z");
        assert_eq!(iso_from_unix(1_767_225_600), "2026-01-01T00:00:00.000Z");
    }

    #[test]
    fn loader_mappings_match_ts() {
        assert_eq!(hangar_platform("velocity"), "VELOCITY");
        assert_eq!(hangar_platform("waterfall"), "WATERFALL");
        assert_eq!(hangar_platform("bungeecord"), "BUNGEECORD");
        assert_eq!(hangar_platform("paper"), "PAPER");
        assert_eq!(cf_loader(Some("forge")), Some(1));
        assert_eq!(cf_loader(Some("fabric")), Some(4));
        assert_eq!(cf_loader(Some("quilt")), Some(5));
        assert_eq!(cf_loader(Some("neoforge")), Some(6));
        assert_eq!(cf_loader(Some("paper")), None);
    }
}
