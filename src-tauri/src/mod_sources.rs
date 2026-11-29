//! Download sources other than Modrinth (ported from `src/main/mod_sources.ts`).
//!
//! MC百科 mod pages hide CurseForge / GitHub / Modrinth project links inside
//! base64 redirect links. When Modrinth has no build for the current server we
//! follow those links:
//!
//! - CurseForge: use api.cfwidget.com's public data to get file id / name /
//!   versions, then build a forgecdn direct link (no API key, no scraping).
//! - GitHub: read the Releases API and pick an asset whose name contains the
//!   current MC version / loader.
//!
//! Both sources refuse to return a file unless the version actually matches;
//! returning `None` is better than installing an incompatible jar.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::mcmod::{McmodDownloadFile, McmodExternalLink};
use crate::sources::{get_json_value, url_with_segments, RegistryVersion};
use crate::util::now_ms;

const CACHE_TTL_MS: u64 = 20 * 60 * 1000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalResolution {
    /// `curseforge` or `github`
    pub source: String,
    pub version: RegistryVersion,
    pub page_url: String,
}

// ---------------------------------------------------------------- cfwidget model

fn de_opt_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|float| float as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }))
}

fn de_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_f64().map(|float| float.max(0.0) as u64)),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }))
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct CfFile {
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub id: Option<i64>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub display: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "type", default)]
    pub file_type: Option<String>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub filesize: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub downloads: Option<u64>,
    #[serde(default)]
    pub uploaded_at: Option<String>,
    #[serde(default)]
    pub versions: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct CfWidgetData {
    files: Vec<CfFile>,
    versions: HashMap<String, Vec<CfFile>>,
}

// ---------------------------------------------------------------- loader matching

fn loader_tokens(kind: &str) -> Vec<&'static str> {
    match kind {
        "forge" => vec!["Forge"],
        "neoforge" => vec!["NeoForge", "Forge"],
        "fabric" => vec!["Fabric"],
        "paper" | "purpur" | "spigot" | "bukkit" => vec!["Paper", "Spigot", "Bukkit"],
        "velocity" => vec!["Velocity"],
        "waterfall" | "bungeecord" => vec!["BungeeCord", "Waterfall"],
        _ => vec![],
    }
}

fn has_loader(versions: &[String], kind: &str) -> bool {
    let wanted = loader_tokens(kind);
    if wanted.is_empty() {
        return true;
    }
    versions.iter().any(|version| {
        wanted
            .iter()
            .any(|candidate| version.eq_ignore_ascii_case(*candidate))
    })
}

fn has_game_version(versions: &[String], mc_version: &str) -> bool {
    mc_version.is_empty()
        || versions
            .iter()
            .any(|version| version.as_str() == mc_version)
}

fn is_server_file(versions: &[String]) -> bool {
    let has_client = versions
        .iter()
        .any(|version| version.eq_ignore_ascii_case("client"));
    let has_server = versions
        .iter()
        .any(|version| version.eq_ignore_ascii_case("server"));
    !has_client || has_server
}

// ---------------------------------------------------------------- CurseForge

/// `/minecraft/mc-mods/slug` from a CurseForge project URL.
pub fn curseforge_api_path(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    if !parsed
        .host_str()
        .unwrap_or("")
        .to_lowercase()
        .ends_with("curseforge.com")
    {
        return None;
    }
    let parts: Vec<&str> = parsed
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect();
    if parts.first().copied() != Some("minecraft") || parts.len() < 3 {
        return None;
    }
    Some(format!("/minecraft/{}/{}", parts[1], parts[2]))
}

fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
        )
}

/// Equivalent to JS `encodeURIComponent`.
fn encode_uri_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        if is_unreserved(byte) {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out.replace("%2B", "+")
}

/// Build a forgecdn direct URL from a numeric file id and filename.
pub fn forge_cdn_file_url(file: &CfFile) -> Option<String> {
    let id = file.id?;
    if id <= 0 {
        return None;
    }
    let name = file.name.as_deref()?.trim();
    if name.is_empty() {
        return None;
    }
    let id_text = id.to_string();
    if id_text.len() < 4 {
        return None;
    }
    let split = id_text.len() - 3;
    let dir = &id_text[..split];
    let tail = &id_text[split..];
    let encoded = encode_uri_component(name);
    Some(format!(
        "https://edge.forgecdn.net/files/{dir}/{tail}/{encoded}"
    ))
}

/// Pick the newest file usable on the current server (pure, easy to test).
pub fn pick_curseforge_file(
    files: &[CfFile],
    kind: &str,
    mc_version: &str,
) -> Option<CfFile> {
    let mut matched: Vec<&CfFile> = files
        .iter()
        .filter(|file| {
            let versions = file.versions.as_deref().unwrap_or(&[]);
            has_loader(versions, kind)
                && has_game_version(versions, mc_version)
                && is_server_file(versions)
                && file.name.as_deref().map_or(false, |name| !name.is_empty())
                && file.url.as_deref().map_or(false, |url| !url.is_empty())
        })
        .collect();
    matched.sort_by(|a, b| {
        let a_time = a.uploaded_at.as_deref().unwrap_or("");
        let b_time = b.uploaded_at.as_deref().unwrap_or("");
        b_time
            .cmp(a_time)
            .then_with(|| b.id.unwrap_or(0).cmp(&a.id.unwrap_or(0)))
    });
    matched.first().map(|file| (*file).clone())
}

fn fetch_cf_widget(slug_path: &str) -> Option<CfWidgetData> {
    let url = format!("https://api.cfwidget.com{slug_path}");
    let value = get_json_value(
        &url,
        &[("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.6")],
    )
    .ok()?;
    serde_json::from_value(value).ok()
}

fn from_curseforge(
    links: &[McmodExternalLink],
    kind: &str,
    mc_version: &str,
) -> Option<ExternalResolution> {
    let wanted = loader_tokens(kind);
    let cf_links: Vec<&McmodExternalLink> = links
        .iter()
        .filter(|link| link.provider == "curseforge")
        .collect();
    let link = cf_links
        .iter()
        .find(|link| {
            link.loaders.as_ref().map_or(false, |loaders| {
                loaders.iter().any(|name| {
                    wanted.iter().any(|wanted_name| {
                        name.to_lowercase()
                            .contains(&wanted_name.to_lowercase())
                    })
                })
            })
        })
        .copied()
        .or_else(|| {
            cf_links
                .iter()
                .find(|link| link.loaders.as_ref().map_or(true, |l| l.is_empty()))
                .copied()
        })
        .or_else(|| cf_links.first().copied())?;
    let slug_path = curseforge_api_path(&link.url)?;

    let key = format!("cf|{slug_path}|{kind}|{mc_version}");
    if let Some(cached) = cache_get(external_cache(), &key, CACHE_TTL_MS) {
        return cached;
    }

    let value = (|| -> Option<ExternalResolution> {
        let data = fetch_cf_widget(&slug_path)?;
        let CfWidgetData { files, versions } = data;
        let mut raw = files;
        for (_, mut list) in versions {
            raw.append(&mut list);
        }

        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for file in raw {
            let Some(id) = file.id else {
                continue;
            };
            if seen.insert(id) {
                files.push(file);
            }
        }

        let file = pick_curseforge_file(&files, kind, mc_version)?;
        let file_url = forge_cdn_file_url(&file)?;
        let versions = file.versions.clone().unwrap_or_default();
        let file_id = file.id?;
        let name = file.name.clone().unwrap_or_default();
        let channel = file
            .file_type
            .clone()
            .filter(|channel| !channel.is_empty())
            .unwrap_or_else(|| "release".into());
        let display = file
            .display
            .clone()
            .filter(|display| !display.is_empty())
            .or_else(|| (!name.is_empty()).then_some(name.clone()))
            .unwrap_or_else(|| format!("#{file_id}"));

        Some(ExternalResolution {
            source: "curseforge".into(),
            page_url: file
                .url
                .clone()
                .filter(|url| !url.is_empty())
                .unwrap_or_else(|| link.url.clone()),
            version: RegistryVersion {
                id: format!("cf-{file_id}"),
                name: display,
                channel,
                file_name: name,
                file_url,
                file_size: file.filesize.unwrap_or(0),
                downloads: file.downloads.unwrap_or(0),
                published_at: file.uploaded_at.clone().unwrap_or_default(),
                game_versions: versions
                    .iter()
                    .filter(|version| version.starts_with(|ch: char| ch.is_ascii_digit()))
                    .cloned()
                    .collect(),
                loaders: versions
                    .iter()
                    .filter(|version| {
                        version.chars().any(|ch| ch.is_ascii_alphabetic())
                            && !version.eq_ignore_ascii_case("client")
                            && !version.eq_ignore_ascii_case("server")
                    })
                    .cloned()
                    .collect(),
            },
        })
    })();

    cache_put(external_cache(), key, value.clone());
    value
}

// ---------------------------------------------------------------- GitHub

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct GhRelease {
    tag_name: String,
    name: String,
    html_url: Option<String>,
    prerelease: bool,
    draft: bool,
    published_at: Option<String>,
    assets: Vec<GhAsset>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct GhAsset {
    id: Option<i64>,
    name: String,
    size: u64,
    browser_download_url: String,
}

fn github_repo(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    if !parsed
        .host_str()
        .unwrap_or("")
        .eq_ignore_ascii_case("github.com")
    {
        return None;
    }
    let parts: Vec<&str> = parsed
        .path_segments()?
        .filter(|part| !part.is_empty())
        .collect();
    // Only the repository root counts; /wiki, /tree/... are not release pages.
    if parts.len() != 2 {
        return None;
    }
    Some(format!("{}/{}", parts[0], parts[1]))
}

fn name_matches_version(name: &str, mc_version: &str) -> bool {
    if mc_version.is_empty() {
        return true;
    }
    let pattern = format!(
        r"(?i)(?:^|[^0-9]){}(?:[^0-9]|$)",
        regex::escape(mc_version)
    );
    Regex::new(&pattern)
        .map(|regex| regex.is_match(name))
        .unwrap_or_else(|_| name.contains(mc_version))
}

fn contains_word_ascii(haystack: &str, needle: &str) -> bool {
    fn is_word(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || byte == b'_'
    }
    if needle.is_empty() {
        return false;
    }
    let lower = haystack.to_lowercase();
    let needle = needle.to_lowercase();
    let bytes = lower.as_bytes();
    let mut start = 0;
    while let Some(offset) = lower[start..].find(&needle) {
        let index = start + offset;
        let before_ok = index == 0 || !is_word(bytes[index - 1]);
        let end = index + needle.len();
        let after_ok = end >= bytes.len() || !is_word(bytes[end]);
        if before_ok && after_ok {
            return true;
        }
        start = index + needle.len().max(1);
    }
    false
}

fn name_matches_loader(name: &str, kind: &str) -> bool {
    let tokens = loader_tokens(kind);
    if tokens.is_empty() {
        return true;
    }
    let lower = name.to_lowercase();
    if tokens
        .iter()
        .any(|token| lower.contains(&token.to_lowercase()))
    {
        return true;
    }
    contains_word_ascii(name, "all") || contains_word_ascii(name, "universal")
}

fn fetch_github_releases(repo: &str) -> Option<Vec<GhRelease>> {
    let mut parts = repo.splitn(2, '/');
    let owner = parts.next()?;
    let name = parts.next()?;
    let mut url = url_with_segments(
        "https://api.github.com/repos",
        &[owner, name, "releases"],
    )
    .ok()?;
    url.query_pairs_mut().append_pair("per_page", "20");
    let value = get_json_value(url.as_str(), &[]).ok()?;
    serde_json::from_value(value).ok()
}

fn from_github(
    links: &[McmodExternalLink],
    kind: &str,
    mc_version: &str,
) -> Option<ExternalResolution> {
    let link = links.iter().find(|link| link.provider == "github")?;
    let repo = github_repo(&link.url)?;

    let key = format!("gh|{repo}|{kind}|{mc_version}");
    if let Some(cached) = cache_get(external_cache(), &key, CACHE_TTL_MS) {
        return cached;
    }

    let value = (|| -> Option<ExternalResolution> {
        let releases = fetch_github_releases(&repo)?;
        for release in releases {
            if release.draft {
                continue;
            }
            for asset in &release.assets {
                let name = asset.name.as_str();
                if !name.to_lowercase().ends_with(".jar") {
                    continue;
                }
                if Regex::new(r"(?i)(?:sources|javadoc|dev|api)\.jar$")
                    .map(|regex| regex.is_match(name))
                    .unwrap_or(false)
                {
                    continue;
                }
                if asset.browser_download_url.is_empty() {
                    continue;
                }
                if !name_matches_version(name, mc_version) {
                    continue;
                }
                if !name_matches_loader(name, kind) {
                    continue;
                }
                let page_url = release
                    .html_url
                    .clone()
                    .filter(|url| !url.is_empty())
                    .unwrap_or_else(|| link.url.clone());
                return Some(ExternalResolution {
                    source: "github".into(),
                    page_url,
                    version: RegistryVersion {
                        id: format!(
                            "gh-{}",
                            asset.id.map(|id| id.to_string()).unwrap_or_else(|| name.to_string())
                        ),
                        name: if !release.tag_name.is_empty() {
                            release.tag_name.clone()
                        } else if !release.name.is_empty() {
                            release.name.clone()
                        } else {
                            name.to_string()
                        },
                        channel: if release.prerelease {
                            "beta".into()
                        } else {
                            "release".into()
                        },
                        file_name: name.to_string(),
                        file_url: asset.browser_download_url.clone(),
                        file_size: asset.size,
                        downloads: 0,
                        published_at: release.published_at.clone().unwrap_or_default(),
                        game_versions: if mc_version.is_empty() {
                            vec![]
                        } else {
                            vec![mc_version.to_string()]
                        },
                        loaders: loader_tokens(kind)
                            .into_iter()
                            .map(str::to_string)
                            .collect(),
                    },
                });
            }
        }
        None
    })();

    cache_put(external_cache(), key, value.clone());
    value
}

// ---------------------------------------------------------------- file lists

#[derive(Clone, Debug, Default)]
struct ExternalFile {
    name: String,
    url: String,
    size: u64,
    page_url: String,
}

fn get_cf_data(slug_path: &str) -> Option<CfWidgetData> {
    let key = format!("cfdata|{slug_path}");
    if let Some(cached) = cache_get(cf_data_cache(), &key, CACHE_TTL_MS) {
        return cached;
    }
    let value = fetch_cf_widget(slug_path);
    cache_put(cf_data_cache(), key, value.clone());
    value
}

fn get_github_files(repo: &str) -> Vec<ExternalFile> {
    let key = format!("ghfiles|{repo}");
    if let Some(cached) = cache_get(gh_files_cache(), &key, CACHE_TTL_MS) {
        return cached;
    }
    let mut out = Vec::new();
    if let Some(releases) = fetch_github_releases(repo) {
        for release in releases {
            if release.draft {
                continue;
            }
            for asset in release.assets {
                if asset.name.is_empty() || asset.browser_download_url.is_empty() {
                    continue;
                }
                if !asset.name.to_lowercase().ends_with(".jar") {
                    continue;
                }
                out.push(ExternalFile {
                    name: asset.name,
                    url: asset.browser_download_url,
                    size: asset.size,
                    page_url: release.html_url.clone().unwrap_or_default(),
                });
            }
        }
    }
    cache_put(gh_files_cache(), key, out.clone());
    out
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ModrinthVersionFiles {
    id: String,
    files: Vec<ModrinthFileEntry>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ModrinthFileEntry {
    filename: String,
    url: String,
    size: u64,
}

fn get_modrinth_files(slug: &str) -> Vec<ExternalFile> {
    let key = format!("mrfile|{slug}");
    if let Some(cached) = cache_get(modrinth_files_cache(), &key, CACHE_TTL_MS) {
        return cached;
    }
    let mut out = Vec::new();
    if let Ok(url) = url_with_segments(
        "https://api.modrinth.com/v2/project",
        &[slug, "version"],
    ) {
        if let Ok(value) = get_json_value(url.as_str(), &[]) {
            if let Ok(list) = serde_json::from_value::<Vec<ModrinthVersionFiles>>(value) {
                for version in list {
                    for file in version.files {
                        if file.filename.is_empty() || file.url.is_empty() {
                            continue;
                        }
                        out.push(ExternalFile {
                            name: file.filename,
                            url: file.url,
                            size: file.size,
                            page_url: format!(
                                "https://modrinth.com/project/{slug}/version/{}",
                                version.id
                            ),
                        });
                    }
                }
            }
        }
    }
    cache_put(modrinth_files_cache(), key, out.clone());
    out
}

/// Match MC百科 download rows to same-named files on CurseForge / GitHub /
/// Modrinth. MC百科's own download button needs a captcha, so only its file
/// list is used; filenames uniquely identify the same jar on the other sites.
pub fn attach_download_urls(
    files: Vec<McmodDownloadFile>,
    links: &[McmodExternalLink],
) -> Vec<McmodDownloadFile> {
    if files.is_empty() || links.is_empty() {
        return files;
    }

    // name (lowercase) -> (url, size, source), first wins
    let mut by_name: HashMap<String, (String, u64, String)> = HashMap::new();

    for link in links {
        match link.provider.as_str() {
            "curseforge" => {
                let Some(slug_path) = curseforge_api_path(&link.url) else {
                    continue;
                };
                let Some(data) = get_cf_data(&slug_path) else {
                    continue;
                };
                let CfWidgetData { files, versions } = data;
                let mut raw = files;
                for (_, mut list) in versions {
                    raw.append(&mut list);
                }
                for file in raw {
                    let Some(url) = forge_cdn_file_url(&file) else {
                        continue;
                    };
                    let Some(name) = file.name.as_deref().filter(|name| !name.is_empty()) else {
                        continue;
                    };
                    by_name.entry(name.to_lowercase()).or_insert((
                        url,
                        file.filesize.unwrap_or(0),
                        "curseforge".into(),
                    ));
                }
            }
            "github" => {
                let Some(repo) = github_repo(&link.url) else {
                    continue;
                };
                for file in get_github_files(&repo) {
                    by_name.entry(file.name.to_lowercase()).or_insert((
                        file.url,
                        file.size,
                        "github".into(),
                    ));
                }
            }
            "modrinth" => {
                let Ok(parsed) = Url::parse(&link.url) else {
                    continue;
                };
                let slug = parsed
                    .path_segments()
                    .and_then(|segments| segments.filter(|part| !part.is_empty()).last())
                    .unwrap_or("")
                    .to_string();
                if slug.is_empty() {
                    continue;
                }
                for file in get_modrinth_files(&slug) {
                    by_name.entry(file.name.to_lowercase()).or_insert((
                        file.url,
                        file.size,
                        "modrinth".into(),
                    ));
                }
            }
            _ => {}
        }
    }

    files
        .into_iter()
        .map(|mut file| {
            if let Some((url, size, source)) = by_name.get(&file.file_name.to_lowercase()) {
                file.url = Some(url.clone());
                file.source = Some(source.clone());
                if *size != 0 {
                    file.size = *size;
                }
            }
            file
        })
        .collect()
}

/// Pick the newest already-matched MC百科 file for the current server.
pub fn pick_mcmod_download_file(
    files: &[McmodDownloadFile],
    kind: &str,
    mc_version: &str,
) -> Option<McmodDownloadFile> {
    let wanted = loader_tokens(kind);
    let mut matched: Vec<&McmodDownloadFile> = files
        .iter()
        .filter(|file| {
            if file.url.as_deref().map_or(true, str::is_empty) {
                return false;
            }
            let loader_ok = wanted.is_empty()
                || file.loaders.is_empty()
                || file.loaders.iter().any(|loader| {
                    wanted
                        .iter()
                        .any(|candidate| loader.eq_ignore_ascii_case(*candidate))
                });
            let version_ok = mc_version.is_empty()
                || file.mc_versions.is_empty()
                || file
                    .mc_versions
                    .iter()
                    .any(|version| version.as_str() == mc_version);
            loader_ok && version_ok
        })
        .collect();
    matched.sort_by(|a, b| {
        b.uploaded_at
            .cmp(&a.uploaded_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    matched.first().map(|file| (*file).clone())
}

/// Try CurseForge first, then GitHub.
pub fn resolve_external_download(
    links: &[McmodExternalLink],
    kind: &str,
    mc_version: &str,
) -> Option<ExternalResolution> {
    if links.is_empty() {
        return None;
    }
    from_curseforge(links, kind, mc_version)
        .or_else(|| from_github(links, kind, mc_version))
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

fn external_cache(
) -> &'static Mutex<HashMap<String, Timed<Option<ExternalResolution>>>> {
    static CACHE: OnceLock<
        Mutex<HashMap<String, Timed<Option<ExternalResolution>>>>,
    > = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cf_data_cache() -> &'static Mutex<HashMap<String, Timed<Option<CfWidgetData>>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Timed<Option<CfWidgetData>>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn gh_files_cache() -> &'static Mutex<HashMap<String, Timed<Vec<ExternalFile>>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Timed<Vec<ExternalFile>>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn modrinth_files_cache() -> &'static Mutex<HashMap<String, Timed<Vec<ExternalFile>>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Timed<Vec<ExternalFile>>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clear all in-memory caches (used by tests).
pub fn clear_external_source_cache() {
    if let Ok(mut guard) = external_cache().lock() {
        guard.clear();
    }
    if let Ok(mut guard) = cf_data_cache().lock() {
        guard.clear();
    }
    if let Ok(mut guard) = gh_files_cache().lock() {
        guard.clear();
    }
    if let Ok(mut guard) = modrinth_files_cache().lock() {
        guard.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cf_file(id: i64, name: &str, url: &str, versions: &[&str], uploaded: &str) -> CfFile {
        CfFile {
            id: Some(id),
            name: Some(name.into()),
            url: Some(url.into()),
            versions: Some(versions.iter().map(|v| v.to_string()).collect()),
            uploaded_at: Some(uploaded.into()),
            ..Default::default()
        }
    }

    #[test]
    fn curseforge_path_is_limited_to_projects() {
        assert_eq!(
            curseforge_api_path("https://www.curseforge.com/minecraft/mc-mods/yungs-api")
                .as_deref(),
            Some("/minecraft/mc-mods/yungs-api")
        );
        assert!(curseforge_api_path("https://example.com/minecraft/mc-mods/x").is_none());
        assert!(curseforge_api_path("https://www.curseforge.com/minecraft").is_none());
    }

    #[test]
    fn forgecdn_url_splits_file_id() {
        let file = cf_file(
            8_850_510,
            "YungsApi-26.1.2-NeoForge-6.1.3.jar",
            "https://www.curseforge.com/minecraft/mc-mods/yungs-api/files/8850510",
            &["Client", "NeoForge", "Server", "26.1.1", "26.1.2"],
            "2026-09-10T12:48:09Z",
        );
        assert_eq!(
            forge_cdn_file_url(&file).as_deref(),
            Some(
                "https://edge.forgecdn.net/files/8850/510/YungsApi-26.1.2-NeoForge-6.1.3.jar"
            )
        );
    }

    #[test]
    fn selects_matching_curseforge_file() {
        let files = vec![
            cf_file(
                8_850_510,
                "YungsApi-26.1.2-NeoForge-6.1.3.jar",
                "https://www.curseforge.com/minecraft/mc-mods/yungs-api/files/8850510",
                &["Client", "NeoForge", "Server", "26.1.1", "26.1.2"],
                "2026-09-10T12:48:09Z",
            ),
            cf_file(
                8_894_735,
                "YungsApi-1.21.1-Forge-5.1.9-all.jar",
                "https://www.curseforge.com/minecraft/mc-mods/yungs-api/files/8894735",
                &["1.21", "Client", "Forge", "1.21.1", "Server"],
                "2026-09-16T11:24:28Z",
            ),
        ];
        assert_eq!(
            pick_curseforge_file(&files, "neoforge", "26.1.2").map(|file| file.id),
            Some(Some(8_850_510))
        );
        assert_eq!(
            pick_curseforge_file(&files, "forge", "1.21.1").map(|file| file.id),
            Some(Some(8_894_735))
        );
        assert!(pick_curseforge_file(&files, "fabric", "1.21.1").is_none());
    }

    #[test]
    fn picks_mcmod_download_file_by_loader_and_version() {
        let files = vec![
            McmodDownloadFile {
                id: "8850510".into(),
                file_name: "YungsApi-26.1.2-NeoForge-6.1.3.jar".into(),
                mc_versions: vec!["26.1.2".into(), "26.1.1".into()],
                loaders: vec!["NeoForge".into()],
                size: 439_024,
                uploaded_at: "2026-09-10 12:48:09".into(),
                url: Some("https://example.invalid/0.jar".into()),
                source: Some("curseforge".into()),
                page_url: "https://www.mcmod.cn/download/3372.html".into(),
            },
            McmodDownloadFile {
                id: "8894735".into(),
                file_name: "YungsApi-1.21.1-Forge-5.1.9-all.jar".into(),
                mc_versions: vec!["1.21.1".into()],
                loaders: vec!["Forge".into()],
                size: 1_054_561,
                uploaded_at: "2026-01-01 00:00:00".into(),
                url: Some("https://example.invalid/1.jar".into()),
                source: Some("github".into()),
                page_url: "https://www.mcmod.cn/download/3372.html".into(),
            },
        ];
        assert_eq!(
            pick_mcmod_download_file(&files, "neoforge", "26.1.2")
                .map(|file| file.file_name),
            Some("YungsApi-26.1.2-NeoForge-6.1.3.jar".into())
        );
        assert!(pick_mcmod_download_file(&files, "fabric", "26.1.2").is_none());
        // An empty mcVersion accepts any version.
        assert!(pick_mcmod_download_file(&files, "neoforge", "").is_some());
    }

    #[test]
    fn version_and_loader_name_matching() {
        assert!(name_matches_version("mod-1.21.1-forge.jar", "1.21.1"));
        assert!(name_matches_version("mod-1.21.1.jar", "1.21"));
        assert!(!name_matches_version("mod-1.21.1.jar", "1.22"));
        assert!(name_matches_loader("mod-1.21.1-all.jar", "forge"));
        assert!(name_matches_loader("mod-1.21.1-forge.jar", "forge"));
        assert!(!name_matches_loader("mod-1.21.1-fabric.jar", "forge"));
    }

    #[test]
    fn github_repo_only_accepts_roots() {
        assert_eq!(
            github_repo("https://github.com/yungnickyoung/YUNGs-API").as_deref(),
            Some("yungnickyoung/YUNGs-API")
        );
        assert_eq!(
            github_repo("https://github.com/yungnickyoung/YUNGs-API/").as_deref(),
            Some("yungnickyoung/YUNGs-API")
        );
        assert!(github_repo("https://github.com/yungnickyoung/YUNGs-API/tree/main").is_none());
        assert!(github_repo("https://gitlab.com/a/b").is_none());
    }

    #[test]
    fn encode_uri_component_matches_js_behavior_for_jar_names() {
        assert_eq!(
            encode_uri_component("YungsApi-26.1.2-NeoForge-6.1.3.jar"),
            "YungsApi-26.1.2-NeoForge-6.1.3.jar"
        );
        assert_eq!(encode_uri_component("a b+c.jar"), "a%20b+c.jar");
        assert_eq!(encode_uri_component("中文.jar"), "%E4%B8%AD%E6%96%87.jar");
    }
}
