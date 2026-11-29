//! Ported from src/main/installers.ts
//!
//! Forge / NeoForge 的版本表、安装器地址，以及装完之后的启动入口查找。
//!
//! 这两家都不提供「下载一个 jar 就能跑」的服务端：官方给的是一个安装器，
//! 它要联网拉一堆运行库，再生成启动用的参数文件。所以这里的流程是
//! 「下安装器 → 让它自己装 → 找它生成的启动入口」。
//!
//! 启动入口有两种形态，得都认：
//! - 1.17 以后：不靠 -jar 启动，而是 `java @libraries/.../win_args.txt`
//! - 更早的版本：安装器直接产出一个 `forge-<mc>-<版本>.jar`，可以 -jar

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const UA: &str = "CraftDesk/1.0 (Minecraft server manager)";

pub const FORGE_MAVEN: &str = "https://maven.minecraftforge.net/net/minecraftforge/forge";
pub const NEOFORGE_MAVEN: &str = "https://maven.neoforged.net/releases/net/neoforged/neoforge";
/// 1.20.1 的 NeoForge 还挂在 net.neoforged:forge 这个旧坐标下面
pub const NEOFORGE_LEGACY_MAVEN: &str =
    "https://maven.neoforged.net/releases/net/neoforged/forge";

fn http_error(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, resp) => format!("HTTP {} {}", code, resp.status_text()),
        ureq::Error::Transport(err) => format!("网络错误：{err}"),
    }
}

fn get_text(url: &str, timeout: Duration) -> Result<String, String> {
    let agent = ureq::AgentBuilder::new().timeout(timeout).build();
    let resp = agent
        .get(url)
        .set("User-Agent", UA)
        .set("Accept", "application/json")
        .call()
        .map_err(http_error)?;
    resp.into_string()
        .map_err(|err| format!("读取响应失败：{err}"))
}

fn get_json(url: &str, timeout: Duration) -> Result<Value, String> {
    let text = get_text(url, timeout)?;
    serde_json::from_str(&text).map_err(|err| format!("解析 JSON 失败：{err}"))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallerOption {
    /// Minecraft 版本
    pub id: String,
    /// 要装的构建号，例如 Forge 的 47.2.0、NeoForge 的 21.1.209
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_build: Option<String>,
    /// recommended / latest / beta，给界面做提示
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl InstallerOption {
    fn new(id: impl Into<String>, latest_build: Option<String>, note: Option<&str>) -> Self {
        Self {
            id: id.into(),
            latest_build,
            note: note.map(str::to_string),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallerFile {
    pub url: String,
    pub name: String,
    /// 官方没给 size/sha256 时至少能对一下 sha1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum_file: Option<String>,
}

// ---------------------------------------------------------------- 版本比较

fn numeric_parts(version: &str, separators: &[char]) -> Vec<u64> {
    version
        .split(separators)
        .map(|part| part.trim().parse::<u64>().unwrap_or(0))
        .collect()
}

fn compare_parts(a: &[u64], b: &[u64]) -> Ordering {
    let len = a.len().max(b.len());
    for index in 0..len {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        match left.cmp(&right) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    Ordering::Equal
}

/// MC 版本比较：1.7.10 / 1.20.1 / 26.3 混在一起也能排对
pub fn compare_mc(a: &str, b: &str) -> Ordering {
    compare_parts(&numeric_parts(a, &['.']), &numeric_parts(b, &['.']))
}

/// 构建号比较：21.1.9 和 21.1.10 不能按字符串比
pub fn compare_build(a: &str, b: &str) -> Ordering {
    compare_parts(
        &numeric_parts(a, &['.', '-', '+']),
        &numeric_parts(b, &['.', '-', '+']),
    )
}

// ---------------------------------------------------------------- Forge

/// Forge 的版本表。
/// 官方在 files 站上直接放了一份 promotions_slim.json：
/// 每个 MC 版本给出 recommended 和 latest 两条（老版本可能只有 latest）。
pub fn list_forge_versions() -> Result<Vec<InstallerOption>, String> {
    let data = get_json(
        "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json",
        Duration::from_secs(30),
    )?;
    Ok(parse_forge_promos(&data))
}

/// 把 promotions 的扁平表分组成「一个 MC 版本一条」。
pub fn parse_forge_promos(data: &Value) -> Vec<InstallerOption> {
    let re = Regex::new(r"^(.+)-(recommended|latest)$").expect("static regex");
    let mut by_mc: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    if let Some(promos) = data.get("promos").and_then(Value::as_object) {
        for (key, value) in promos {
            let Some(caps) = re.captures(key) else { continue };
            let mc = caps
                .get(1)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default();
            let Some(version) = value.as_str() else { continue };
            if !by_mc.iter().any(|(name, _, _)| *name == mc) {
                by_mc.push((mc.clone(), None, None));
            }
            let slot = by_mc
                .iter_mut()
                .find(|(name, _, _)| *name == mc)
                .expect("just inserted");
            if caps.get(2).map(|m| m.as_str()) == Some("recommended") {
                slot.1 = Some(version.to_string());
            } else {
                slot.2 = Some(version.to_string());
            }
        }
    }

    let mut out: Vec<InstallerOption> = by_mc
        .into_iter()
        .filter(|(_, rec, latest)| rec.is_some() || latest.is_some())
        .map(|(mc, rec, latest)| {
            let note = if rec.is_some() { "recommended" } else { "latest" };
            InstallerOption::new(mc, rec.or(latest), Some(note))
        })
        .collect();
    out.sort_by(|a, b| compare_mc(&b.id, &a.id));
    out
}

pub fn forge_installer(mc_version: &str, build: &str) -> InstallerFile {
    let full = format!("{mc_version}-{build}");
    let name = format!("forge-{full}-installer.jar");
    InstallerFile {
        url: format!("{FORGE_MAVEN}/{full}/{name}"),
        name: name.clone(),
        checksum_file: Some(format!("{FORGE_MAVEN}/{full}/{name}.sha1")),
    }
}

// ---------------------------------------------------------------- NeoForge

/// NeoForge 的版本表。
///
/// 版本号就是 MC 版本的前缀 + 构建号，但有两套历史：
/// - 1.20.2 起：20.4.237 对应 1.20.4，21.1.209 对应 1.21.1；
/// - 1.20.1：47.1.106，放在旧的 net.neoforged:forge 坐标里；
/// - 26.x 换了新 MC 版本号：26.1.2.126 对应 26.1.2，前缀要保留三段。
///
/// 它没有 Forge 那种 promotions 文件，只能把 maven 上的全量版本拉下来自己分组。
pub fn list_neoforge_versions() -> Result<Vec<InstallerOption>, String> {
    let modern = get_json(
        "https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/neoforge",
        Duration::from_secs(30),
    )?;
    let legacy = get_json(
        "https://maven.neoforged.net/api/maven/versions/releases/net/neoforged/forge",
        Duration::from_secs(30),
    )
    .unwrap_or_else(|_| json!({ "versions": [] }));

    let modern_list: Vec<String> = modern
        .get("versions")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let legacy_list: Vec<String> = legacy
        .get("versions")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    Ok(parse_neoforge_versions(&modern_list, &legacy_list))
}

fn group_insert(groups: &mut Vec<(String, Vec<String>)>, key: String, value: String) {
    if let Some((_, list)) = groups.iter_mut().find(|(name, _)| *name == key) {
        list.push(value);
    } else {
        groups.push((key, vec![value]));
    }
}

/// 把 maven 的全量版本号分组成「一个 MC 版本一条」。
///
/// 单独拆出来是为了能离线测试：26.1 / 26.1.1 / 26.1.2 必须各自成条，
/// 1.20.1 的 47.1.x 也必须能从旧坐标里找回来。
pub fn parse_neoforge_versions(modern: &[String], legacy: &[String]) -> Vec<InstallerOption> {
    let modern_re = Regex::new(r"^(\d+\.\d+(?:\.\d+)?)\.").expect("static regex");
    let legacy_re = Regex::new(r"^(\d+\.\d+(?:\.\d+)?)-(.+)$").expect("static regex");
    let pre_release_re = Regex::new(r"(?i)-(?:beta|alpha)").expect("static regex");

    let mut out: Vec<InstallerOption> = Vec::new();

    let mut by_prefix: Vec<(String, Vec<String>)> = Vec::new();
    for version in modern {
        let Some(caps) = modern_re.captures(version) else { continue };
        let prefix = caps
            .get(1)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        group_insert(&mut by_prefix, prefix, version.clone());
    }

    for (prefix, list) in by_prefix {
        // 有正式版就用正式版，只有 beta 的时候才用 beta（新版刚出时经常如此）
        let stable: Vec<&String> = list.iter().filter(|v| !v.contains('-')).collect();
        let pool: Vec<&String> = if stable.is_empty() {
            list.iter().collect()
        } else {
            stable
        };
        let Some(pick) = pool.into_iter().max_by(|a, b| compare_build(a, b)) else {
            continue;
        };
        out.push(InstallerOption::new(
            mc_from_neo_prefix(&prefix),
            Some(pick.clone()),
            Some(if pick.contains('-') { "beta" } else { "stable" }),
        ));
    }

    // 旧坐标里的条目形如 1.20.1-47.1.106，MC 版本在第一个 "-" 前面
    let mut legacy_by_mc: Vec<(String, Vec<String>)> = Vec::new();
    for version in legacy {
        let Some(caps) = legacy_re.captures(version) else { continue };
        let mc = caps
            .get(1)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default();
        group_insert(&mut legacy_by_mc, mc, version.clone());
    }

    for (mc, list) in legacy_by_mc {
        // 旧坐标里 "-" 是 MC 和构建号的分隔符，稳定性只看后缀里的 beta/alpha
        let suffix_of = |v: &String| -> String { v.get(mc.len() + 1..).unwrap_or("").to_string() };
        let stable: Vec<&String> = list
            .iter()
            .filter(|v| !pre_release_re.is_match(&suffix_of(v)))
            .collect();
        let pool: Vec<&String> = if stable.is_empty() {
            list.iter().collect()
        } else {
            stable
        };
        let Some(pick) = pool
            .into_iter()
            .max_by(|a, b| compare_build(&suffix_of(a), &suffix_of(b)))
        else {
            continue;
        };
        out.push(InstallerOption::new(
            mc.clone(),
            Some(pick.clone()),
            Some(if pre_release_re.is_match(&suffix_of(pick)) {
                "beta"
            } else {
                "legacy"
            }),
        ));
    }

    out.sort_by(|a, b| compare_mc(&b.id, &a.id));
    out
}

/// 21.1 → 1.21.1；21.0 → 1.21；47.1 → 1.20.1（旧坐标）。
/// 26.x 的 artifact 会在 MC 版本后面补一个 ".0"：26.3.0 → MC 26.3，
/// 而 26.1.2 → MC 26.1.2；不能一律照抄，也不能一律砍掉最后一段。
pub fn mc_from_neo_prefix(prefix: &str) -> String {
    let parts: Vec<u64> = prefix
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect();
    let a = parts.first().copied().unwrap_or(0);
    let b = parts.get(1).copied();
    let c = parts.get(2).copied();
    // 47.x 是 NeoForge 最早的 1.20.1 版本号，数字上比 26 大，必须先判断
    if a == 47 && b == Some(1) {
        return "1.20.1".into();
    }
    if a >= 26 {
        if parts.len() >= 3 && c == Some(0) {
            return format!("{a}.{}", b.unwrap_or(0));
        }
        return prefix.to_string();
    }
    if b.unwrap_or(0) == 0 {
        return format!("1.{a}");
    }
    format!("1.{a}.{}", b.unwrap_or(0))
}

pub fn neoforge_installer(build: &str) -> InstallerFile {
    // 1.20.1 的构建号形如 1.20.1-47.1.106；现代版本的 "-beta" 不能当成旧坐标
    if build.starts_with("1.20.1-") {
        let name = format!("forge-{build}-installer.jar");
        return InstallerFile {
            url: format!("{NEOFORGE_LEGACY_MAVEN}/{build}/{name}"),
            name: name.clone(),
            checksum_file: Some(format!("{NEOFORGE_LEGACY_MAVEN}/{build}/{name}.sha1")),
        };
    }
    let name = format!("neoforge-{build}-installer.jar");
    InstallerFile {
        url: format!("{NEOFORGE_MAVEN}/{build}/{name}"),
        name: name.clone(),
        checksum_file: Some(format!("{NEOFORGE_MAVEN}/{build}/{name}.sha1")),
    }
}

/// maven 会同时放一个 .sha1，下载完顺手核对（几十 MB 的安装器，值得）
pub fn fetch_sha1(checksum_url: &str) -> Option<String> {
    let text = get_text(checksum_url, Duration::from_secs(15)).ok()?;
    let text = text.trim();
    if Regex::new(r"(?i)^[0-9a-f]{40}$")
        .expect("static regex")
        .is_match(text)
    {
        Some(text.to_string())
    } else {
        None
    }
}

// ---------------------------------------------------------------- 装完之后的启动入口

/// 找安装器生成的启动参数文件。
///
/// 位置是 `libraries/net/minecraftforge/forge/<mc>-<forge>/win_args.txt`
/// （NeoForge 是把 forge 换成 neoforged/neoforge），但版本号和目录层级
/// 官方改过几次，所以直接扫，别硬拼路径。
pub fn find_args_file(core_dir: &Path) -> Option<PathBuf> {
    let windows = cfg!(windows);
    let names: &[&str] = if windows {
        &["win_args.txt", "unix_args.txt"]
    } else {
        &["unix_args.txt", "win_args.txt"]
    };

    for root in [
        "libraries/net/minecraftforge/forge",
        "libraries/net/neoforged/neoforge",
    ] {
        let base = core_dir.join(root.replace('/', std::path::MAIN_SEPARATOR_STR));
        let Ok(entries) = fs::read_dir(&base) else { continue };
        let mut versions: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        // 同一个目录下可能留着好几个版本的运行库，用最新的那个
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

/// 1.17 以前没有参数文件，安装器直接给一个可以 -jar 的 jar
pub fn find_universal_jar(core_dir: &Path) -> Option<PathBuf> {
    let jar_re = Regex::new(r"(?i)^forge-.*\.jar$").expect("static regex");
    let installer_re = Regex::new(r"(?i)installer").expect("static regex");
    let entries = fs::read_dir(core_dir).ok()?;
    let mut hits: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().map(|ft| ft.is_file()).unwrap_or(false))
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .filter(|name| jar_re.is_match(name) && !installer_re.is_match(name))
        .collect();
    hits.sort();
    hits.last().map(|name| core_dir.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mc_versions_compare_numerically() {
        assert_eq!(compare_mc("1.20.1", "1.9"), Ordering::Greater);
        assert_eq!(compare_mc("26.1.2", "26.1"), Ordering::Greater);
        assert_eq!(compare_mc("1.20.1", "1.20.1"), Ordering::Equal);
    }

    #[test]
    fn build_numbers_compare_numerically() {
        assert_eq!(compare_build("21.1.10", "21.1.9"), Ordering::Greater);
        assert_eq!(compare_build("47.2.0", "47.1.106"), Ordering::Greater);
        assert_eq!(
            compare_build("1.20.1-47.1.106", "1.20.1-47.1.9"),
            Ordering::Greater
        );
    }

    #[test]
    fn neo_prefix_maps_back_to_mc_version() {
        assert_eq!(mc_from_neo_prefix("21.1"), "1.21.1");
        assert_eq!(mc_from_neo_prefix("21.0"), "1.21");
        assert_eq!(mc_from_neo_prefix("20.4"), "1.20.4");
        assert_eq!(mc_from_neo_prefix("26.3"), "26.3");
        assert_eq!(mc_from_neo_prefix("26.3.0"), "26.3");
        assert_eq!(mc_from_neo_prefix("26.1.2"), "26.1.2");
        assert_eq!(mc_from_neo_prefix("47.1"), "1.20.1");
    }

    #[test]
    fn forge_installer_url_is_well_formed() {
        let file = forge_installer("1.20.1", "47.2.0");
        assert_eq!(file.name, "forge-1.20.1-47.2.0-installer.jar");
        assert_eq!(
            file.url,
            "https://maven.minecraftforge.net/net/minecraftforge/forge/1.20.1-47.2.0/forge-1.20.1-47.2.0-installer.jar"
        );
        assert_eq!(
            file.checksum_file.as_deref(),
            Some("https://maven.minecraftforge.net/net/minecraftforge/forge/1.20.1-47.2.0/forge-1.20.1-47.2.0-installer.jar.sha1")
        );
    }

    #[test]
    fn neoforge_installer_urls_cover_both_coordinates() {
        let modern = neoforge_installer("21.1.209");
        assert_eq!(modern.name, "neoforge-21.1.209-installer.jar");
        assert_eq!(
            modern.url,
            "https://maven.neoforged.net/releases/net/neoforged/neoforge/21.1.209/neoforge-21.1.209-installer.jar"
        );

        let legacy = neoforge_installer("1.20.1-47.1.106");
        assert_eq!(legacy.name, "forge-1.20.1-47.1.106-installer.jar");
        assert_eq!(
            legacy.url,
            "https://maven.neoforged.net/releases/net/neoforged/forge/1.20.1-47.1.106/forge-1.20.1-47.1.106-installer.jar"
        );

        let beta = neoforge_installer("21.1.0-beta");
        assert!(beta.url.contains("/neoforged/neoforge/"));
    }

    #[test]
    fn forge_promos_are_grouped_and_sorted() {
        let data = json!({
            "promos": {
                "1.20.1-recommended": "47.2.0",
                "1.20.1-latest": "47.3.0",
                "1.12.2-latest": "14.23.5.2860",
                "1.21-latest": "51.0.1"
            }
        });
        let out = parse_forge_promos(&data);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].id, "1.21");
        let f1201 = out.iter().find(|o| o.id == "1.20.1").unwrap();
        assert_eq!(f1201.latest_build.as_deref(), Some("47.2.0"));
        assert_eq!(f1201.note.as_deref(), Some("recommended"));
    }

    #[test]
    fn neoforge_maven_versions_are_grouped() {
        let modern: Vec<String> = [
            "21.1.209",
            "21.1.10",
            "21.1.9",
            "26.3.0.12",
            "26.1.2.126",
            "26.1.1.101",
            "26.1.100",
            "21.2.0-beta",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let legacy: Vec<String> = ["1.20.1-47.1.106", "1.20.1-47.1.9"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let out = parse_neoforge_versions(&modern, &legacy);

        let by_id = |id: &str| out.iter().find(|o| o.id == id).cloned();
        assert_eq!(
            by_id("1.21.1").unwrap().latest_build.as_deref(),
            Some("21.1.209")
        );
        assert_eq!(
            by_id("1.21.2").unwrap().latest_build.as_deref(),
            Some("21.2.0-beta")
        );
        assert_eq!(by_id("1.21.2").unwrap().note.as_deref(), Some("beta"));
        assert_eq!(
            by_id("26.3").unwrap().latest_build.as_deref(),
            Some("26.3.0.12")
        );
        assert_eq!(
            by_id("26.1.2").unwrap().latest_build.as_deref(),
            Some("26.1.2.126")
        );
        assert_eq!(
            by_id("1.20.1").unwrap().latest_build.as_deref(),
            Some("1.20.1-47.1.106")
        );
        assert_eq!(by_id("1.20.1").unwrap().note.as_deref(), Some("legacy"));
        // 从新到旧，且没有重复
        let ids: Vec<&str> = out.iter().map(|o| o.id.as_str()).collect();
        let mut sorted = ids.clone();
        sorted.sort_by(|a, b| compare_mc(b, a));
        assert_eq!(ids, sorted);
    }

    #[test]
    fn empty_directories_do_not_invent_an_entrypoint() {
        let dir = std::env::temp_dir().join("craftdesk-installer-empty-test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert!(find_args_file(&dir).is_none());
        assert!(find_universal_jar(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
