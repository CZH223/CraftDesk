//! Ported from src/main/downloader.ts
//!
//! 下载器 + 版本清单 + 新建服务器。
//!
//! 下载用 ureq 流式写入临时文件：**字节计数在复制循环里做**，不在源流上另挂
//! 监听。TypeScript 版曾经在源流上挂 'data' 来数进度，那个监听会让流立刻进入
//! flowing 模式，而 pipeline 还没把写入端接上，中间挤出来的数据块直接丢了：
//! 文件少几 KB，进度却照样显示 100%。Paper 的 jar 少 4 KB 就是
//! 「Invalid or corrupt jarfile」。Rust 这边不存在两种流模式，但同样的规则
//! 照样成立：读多少、写多少、数多少，都在同一个循环里。
//!
//! 落盘之后核对 size / sha1 / sha256 / md5（接口给了就核）。
//! 失败一律删掉临时文件，不留半截东西让用户去猜。

use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::installers;
use crate::model::{is_proxy_kind, PropertiesEntry};
use crate::properties::serialize_properties;
use crate::util;

const UA: &str = "CraftDesk/1.0 (Minecraft server manager)";
const JSON_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------- HTTP

fn http_error(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, resp) => format!("HTTP {} {}", code, resp.status_text()),
        ureq::Error::Transport(err) => format!("网络错误：{err}"),
    }
}

/// GET 一个 JSON 接口。与 TS 版一样：非 2xx 直接报错，30 秒超时。
pub(crate) fn get_json(url: &str) -> Result<Value, String> {
    let agent = ureq::AgentBuilder::new().timeout(JSON_TIMEOUT).build();
    let resp = agent
        .get(url)
        .set("User-Agent", UA)
        .set("Accept", "application/json")
        .call()
        .map_err(http_error)?;
    let text = resp
        .into_string()
        .map_err(|err| format!("读取响应失败：{err}"))?;
    serde_json::from_str(&text).map_err(|err| format!("解析 JSON 失败：{err}"))
}

// ---------------------------------------------------------------- 下载器

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Checksum {
    pub algo: String,
    pub value: String,
}

/// 下载完之后用来核对的东西。
/// 能给出 size / checksum 的接口就尽量给——校验一次比事后让用户猜
/// 「为什么服务器起不来」便宜太多。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadExpect {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<Checksum>,
}

enum Hasher {
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
    Md5(md5::Md5),
}

fn new_hasher(algo: &str) -> Result<Hasher, String> {
    match algo.to_ascii_lowercase().as_str() {
        "sha1" => Ok(Hasher::Sha1(Default::default())),
        "sha256" => Ok(Hasher::Sha256(Default::default())),
        "md5" => Ok(Hasher::Md5(Default::default())),
        other => Err(format!("不支持的校验算法：{other}")),
    }
}

fn bytes_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

impl Hasher {
    fn update(&mut self, data: &[u8]) {
        use sha2::Digest;
        match self {
            Hasher::Sha1(hasher) => hasher.update(data),
            Hasher::Sha256(hasher) => hasher.update(data),
            Hasher::Md5(hasher) => hasher.update(data),
        }
    }

    fn finish_hex(self) -> String {
        use sha2::Digest;
        match self {
            Hasher::Sha1(hasher) => bytes_hex(&hasher.finalize()),
            Hasher::Sha256(hasher) => bytes_hex(&hasher.finalize()),
            Hasher::Md5(hasher) => bytes_hex(&hasher.finalize()),
        }
    }
}

/// content-length 对得上「传输了多少」，对不上「写到磁盘的有多少」：
/// 响应带 gzip / br 时它记的是压缩后的大小，而读取端会自动解压，
/// 落到磁盘的是解压后的字节。拿它去核对会得出假的「下载不完整」。
/// 所以有 content-encoding 时就不用这个头，改用接口给的 size。
///
/// 返回 (进度用的 total, 落盘后要核对的 want；0 表示不核对)。
fn expected_sizes(encoding: Option<&str>, header_len: u64, expect_size: Option<u64>) -> (u64, u64) {
    let encoded = encoding
        .map(|value| !value.is_empty() && !value.eq_ignore_ascii_case("identity"))
        .unwrap_or(false);
    let header_len = if encoded { 0 } else { header_len };
    let total = if header_len > 0 {
        header_len
    } else {
        expect_size.unwrap_or(0)
    };
    let want = expect_size.unwrap_or(header_len);
    (total, want)
}

fn temp_path(dest: &Path) -> PathBuf {
    let mut raw = dest.as_os_str().to_os_string();
    raw.push(".part");
    PathBuf::from(raw)
}

fn cleanup(path: &Path) {
    let _ = fs::remove_file(path);
}

/// 支持重定向与进度回调的文件下载。
///
/// 先写到 `dest.part`，核对通过再改名成 `dest`：任何一步失败都只删临时文件，
/// 不会把一个坏文件留在正式路径上。
pub fn download_file(
    url: &str,
    dest: &Path,
    mut on_progress: Option<&mut dyn FnMut(u64, u64)>,
    expect: Option<&DownloadExpect>,
) -> Result<(), String> {
    crate::util::safe_download_url(url)?;
    let agent = ureq::AgentBuilder::new()
        // 与 TS 版一样给整次下载 10 分钟上限；单次读再给 60 秒
        .timeout(Duration::from_secs(10 * 60))
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(Duration::from_secs(60))
        .build();
    let resp = agent
        .get(url)
        .set("User-Agent", UA)
        // 主动要明文：size 校验的前提是「传输的字节 = 文件字节」。
        // 万一服务端仍然压缩，下面的 content-encoding 分支会退回到接口给的 size。
        .set("Accept-Encoding", "identity")
        .call()
        .map_err(http_error)?;

    let header_len = resp
        .header("content-length")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let encoding = resp.header("content-encoding").map(str::to_string);
    let (total, want) = expected_sizes(
        encoding.as_deref(),
        header_len,
        expect.and_then(|item| item.size),
    );

    let mut hasher = match expect.and_then(|item| item.checksum.as_ref()) {
        Some(checksum) => Some(new_hasher(&checksum.algo)?),
        None => None,
    };

    let Some(parent) = dest.parent() else {
        return Err("下载目标没有上级目录".into());
    };
    fs::create_dir_all(parent).map_err(|err| format!("创建目录失败：{err}"))?;
    let tmp = temp_path(dest);
    cleanup(&tmp);

    let file = fs::File::create(&tmp).map_err(|err| format!("创建临时文件失败：{err}"))?;
    let mut writer = BufWriter::new(file);
    let mut reader = resp.into_reader();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut received: u64 = 0;
    let mut last_emit = Instant::now();

    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) => {
                drop(writer);
                cleanup(&tmp);
                return Err(format!("下载中断：{err}"));
            }
        };
        received += read as u64;
        if let Some(hasher) = hasher.as_mut() {
            hasher.update(&buffer[..read]);
        }
        if let Err(err) = writer.write_all(&buffer[..read]) {
            drop(writer);
            cleanup(&tmp);
            return Err(format!("写入文件失败：{err}"));
        }
        if let Some(callback) = on_progress.as_mut() {
            if last_emit.elapsed() > Duration::from_millis(120) {
                last_emit = Instant::now();
                callback(received, total);
            }
        }
    }

    if let Err(err) = writer.flush() {
        drop(writer);
        cleanup(&tmp);
        return Err(format!("写入文件失败：{err}"));
    }
    drop(writer);

    if let Some(callback) = on_progress.as_mut() {
        callback(received, if total > 0 { total } else { received });
    }

    // 落盘之后就核对。宁可在这里报错重来，也不要留一个坏文件让用户去猜。
    if want > 0 && received != want {
        cleanup(&tmp);
        return Err(format!(
            "下载不完整：期望 {want} 字节，实际 {received} 字节。已删除这个文件，请重试"
        ));
    }
    if let (Some(hasher), Some(checksum)) = (hasher, expect.and_then(|item| item.checksum.as_ref())) {
        let got = hasher.finish_hex();
        if !got.eq_ignore_ascii_case(checksum.value.trim()) {
            cleanup(&tmp);
            return Err(format!(
                "文件校验失败：期望 {} {}，实际 {got}。已删除这个文件，请重试",
                checksum.algo, checksum.value
            ));
        }
    }

    // Windows 上 rename 不能覆盖已有文件，先删掉旧的。
    if dest.exists() {
        fs::remove_file(dest).map_err(|err| format!("替换旧文件失败：{err}"))?;
    }
    fs::rename(&tmp, dest).map_err(|err| {
        cleanup(&tmp);
        format!("保存文件失败：{err}")
    })
}

/// 下载，主地址不通就跟备选地址。
pub(crate) fn download_with_fallback(
    urls: &[String],
    dest: &Path,
    mut on_progress: Option<&mut dyn FnMut(u64, u64)>,
    expect: Option<&DownloadExpect>,
) -> Result<(), String> {
    let mut last_error = String::from("没有可用的下载地址");
    for (index, url) in urls.iter().enumerate() {
        let result = match on_progress.as_mut() {
            Some(callback) => download_file(url, dest, Some(*callback), expect),
            None => download_file(url, dest, None, expect),
        };
        match result {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_error = err;
                if index + 1 >= urls.len() {
                    break;
                }
            }
        }
    }
    Err(last_error)
}

// ---------------------------------------------------------------- 版本清单

/// 原版：Mojang 官方版本清单，只取正式版。
pub fn list_vanilla_versions() -> Result<Vec<Value>, String> {
    let data = get_json("https://piston-meta.mojang.com/mc/game/version_manifest_v2.json")?;
    Ok(parse_vanilla_versions(&data))
}

pub fn parse_vanilla_versions(data: &Value) -> Vec<Value> {
    data.get("versions")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("release"))
                .filter_map(|item| item.get("id").and_then(Value::as_str))
                .map(|id| json!({ "id": id }))
                .collect()
        })
        .unwrap_or_default()
}

/// PaperMC 系的版本表（Paper / Velocity / Waterfall）。
///
/// v2 接口已经被官方 sunset 了（返回 `{"ok":false,"error":"sunset"}`），
/// 所以先走新的 fill v3，失败再退回 v2 —— 万一哪天 v2 又被谁代理起来了，
/// 至少还能用。
fn paper_versions(project: &str) -> Result<Vec<Value>, String> {
    match get_json(&format!(
        "https://fill.papermc.io/v3/projects/{project}"
    )) {
        Ok(data) => Ok(flatten_paper_versions(
            data.get("versions").unwrap_or(&Value::Null),
        )),
        Err(_) => {
            let data = get_json(&format!("https://api.papermc.io/v2/projects/{project}"))?;
            // v2 的列表是旧的在前，反过来之后才是新的在前
            Ok(data
                .get("versions")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .rev()
                        .filter_map(Value::as_str)
                        .map(|id| json!({ "id": id }))
                        .collect()
                })
                .unwrap_or_default())
        }
    }
}

/// fill v3 把版本按大版本分组返回，例如 Velocity：
/// `{ "4.0.0": ["4.2.1-SNAPSHOT", "4.2.0", ...], "3.0.0": [...] }`。
///
/// 顺序上把正式版排在快照前面：默认选中第一个，谁都不想一上来就装快照。
/// 组内保持接口给的顺序（新版本在前）。
pub fn flatten_paper_versions(versions: &Value) -> Vec<Value> {
    let snapshot_re = Regex::new(r"(?i)snapshot|pre|rc|beta").expect("static regex");
    let mut all: Vec<&str> = Vec::new();
    if let Some(groups) = versions.as_object() {
        // serde_json 默认把对象键排成字典序（3.0.0 会跑到 4.0.0 前面），
        // 这里按版本号从新到旧排回来，等价于 JSON 里「新版本在前」的顺序。
        let mut entries: Vec<(&String, &Value)> = groups.iter().collect();
        entries.sort_by(|a, b| crate::installers::compare_mc(b.0, a.0));
        for (_, list) in entries {
            if let Some(items) = list.as_array() {
                all.extend(items.iter().filter_map(Value::as_str));
            }
        }
    }
    let (snapshots, stable): (Vec<&str>, Vec<&str>) = all
        .into_iter()
        .partition(|version| snapshot_re.is_match(version));
    stable
        .into_iter()
        .chain(snapshots)
        .map(|id| json!({ "id": id }))
        .collect()
}

pub fn list_paper_versions() -> Result<Vec<Value>, String> {
    paper_versions("paper")
}

/// Velocity（代理端）
pub fn list_velocity_versions() -> Result<Vec<Value>, String> {
    paper_versions("velocity")
}

/// Waterfall（代理端，BungeeCord 的下游分支）
pub fn list_waterfall_versions() -> Result<Vec<Value>, String> {
    paper_versions("waterfall")
}

/// BungeeCord 没有「版本」这个概念，官方只按构建号发。
///
/// 版本表给最近若干个成功的构建号（构建号就是个数字），最新的排前面。
/// 取不到就退回「latest」一个选项。
pub fn list_bungee_versions() -> Vec<Value> {
    let fallback = vec![json!({ "id": "latest" })];
    let Ok(data) = get_json(
        "https://ci.md-5.net/job/BungeeCord/api/json?tree=builds%5Bnumber,result%5D",
    ) else {
        return fallback;
    };
    let builds = parse_bungee_builds(&data);
    if builds.is_empty() {
        fallback
    } else {
        builds
    }
}

pub fn parse_bungee_builds(data: &Value) -> Vec<Value> {
    let Some(items) = data.get("builds").and_then(Value::as_array) else {
        return vec![];
    };
    items
        .iter()
        .filter(|item| item.get("result").and_then(Value::as_str) == Some("SUCCESS"))
        .filter_map(|item| item.get("number"))
        .filter_map(|number| {
            let id = match number {
                Value::Number(number) => number.as_u64().map(|n| n.to_string()),
                Value::String(text) => Some(text.clone()),
                _ => None,
            }?;
            Some(json!({ "id": id, "latestBuild": id }))
        })
        .take(20)
        .collect()
}

/// Purpur
pub fn list_purpur_versions() -> Result<Vec<Value>, String> {
    let data = get_json("https://api.purpurmc.org/v2/purpur")?;
    Ok(parse_purpur_versions(&data))
}

pub fn parse_purpur_versions(data: &Value) -> Vec<Value> {
    data.get("versions")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .rev()
                .filter_map(Value::as_str)
                .map(|id| json!({ "id": id }))
                .collect()
        })
        .unwrap_or_default()
}

/// Fabric：只列稳定版游戏版本
pub fn list_fabric_versions() -> Result<Vec<Value>, String> {
    let data = get_json("https://meta.fabricmc.net/v2/versions/game")?;
    Ok(parse_fabric_versions(&data))
}

pub fn parse_fabric_versions(data: &Value) -> Vec<Value> {
    data.as_array()
        .map(|items| {
            items
                .iter()
                .filter(|item| item.get("stable").and_then(Value::as_bool) == Some(true))
                .filter_map(|item| item.get("version").and_then(Value::as_str))
                .map(|id| json!({ "id": id }))
                .collect()
        })
        .unwrap_or_default()
}

fn installer_options_to_values(options: Vec<installers::InstallerOption>) -> Vec<Value> {
    options
        .into_iter()
        .map(|option| serde_json::to_value(option).unwrap_or_else(|_| json!({})))
        .collect()
}

/// 某一类服务端可选的版本 / 构建。
///
/// 形状：`{id, latestBuild?, note?}`（Forge / NeoForge 带后两个字段）。
pub fn list_versions(kind: &str) -> Result<Vec<Value>, String> {
    match kind {
        "vanilla" => list_vanilla_versions(),
        "paper" => list_paper_versions(),
        "purpur" => list_purpur_versions(),
        "fabric" => list_fabric_versions(),
        // 代理端：本身不加载世界，只有版本 / 构建号之分
        "velocity" => list_velocity_versions(),
        // Waterfall / BungeeCord 暂时关闭下载，只保留 Velocity
        "waterfall" | "bungeecord" => {
            Err("Waterfall / BungeeCord 下载已暂时关闭，目前只支持 Velocity".into())
        }
        // 这两家官方只给安装器，版本表也从官方接口拿
        "forge" => Ok(installer_options_to_values(
            installers::list_forge_versions()?,
        )),
        "neoforge" => Ok(installer_options_to_values(
            installers::list_neoforge_versions()?,
        )),
        _ => Err("该服务端类型需要手动安装后导入".into()),
    }
}

/// 给界面统一成 `RemoteVersion`：`{id, kind, builds?}`。
///
/// `latestBuild` 是「默认选中的构建号」，`builds` 是「可选构建号的列表」。
/// 目前只有 Forge / NeoForge 有构建号概念，其余类型只返回 `{id, kind}`。
pub fn list_remote_versions(kind: &str) -> Result<Vec<Value>, String> {
    let options = list_versions(kind)?;
    Ok(options
        .into_iter()
        .map(|option| {
            let id = option
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            match option.get("latestBuild").and_then(Value::as_str) {
                Some(build) => json!({ "id": id, "kind": kind, "builds": [build] }),
                None => json!({ "id": id, "kind": kind }),
            }
        })
        .collect())
}

// ---------------------------------------------------------------- 各类型的下载

/// 各类型的下载信息。参数能拿到校验值就一起带回来，下载完当场核对。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedDownload {
    pub url: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<Checksum>,
    /// 主地址失败时按顺序再试的镜像地址
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallbacks: Vec<String>,
}

fn optional_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

fn resolve_vanilla_url(mc_version: &str) -> Result<ResolvedDownload, String> {
    let manifest = get_json("https://piston-meta.mojang.com/mc/game/version_manifest_v2.json")?;
    let entry = manifest
        .get("versions")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|item| item.get("id").and_then(Value::as_str) == Some(mc_version))
        })
        .ok_or_else(|| format!("找不到原版版本 {mc_version}"))?;
    let detail_url = entry
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("找不到原版版本 {mc_version} 的详情地址"))?;
    let detail = get_json(detail_url)?;
    let server = detail
        .get("downloads")
        .and_then(|downloads| downloads.get("server"))
        .ok_or_else(|| format!("{mc_version} 没有服务端下载（可能是太老的版本）"))?;
    let url = server
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{mc_version} 没有服务端下载（可能是太老的版本）"))?;
    Ok(ResolvedDownload {
        url: url.to_string(),
        name: format!("minecraft_server.{mc_version}.jar"),
        size: optional_u64(server.get("size")),
        checksum: server
            .get("sha1")
            .and_then(Value::as_str)
            .map(|value| Checksum {
                algo: "sha1".into(),
                value: value.to_string(),
            }),
        fallbacks: vec![],
    })
}

fn resolve_paper_url(mc_version: &str) -> Result<ResolvedDownload, String> {
    // 先试 v2（注意：v2 已被官方 sunset，正常会直接失败落到下面）
    let legacy = (|| -> Result<ResolvedDownload, String> {
        let data = get_json(&format!(
            "https://api.papermc.io/v2/projects/paper/versions/{mc_version}/builds"
        ))?;
        let builds = data
            .get("builds")
            .and_then(Value::as_array)
            .ok_or_else(|| "没有可用构建".to_string())?;
        let usable: Vec<&Value> = builds
            .iter()
            .filter(|build| {
                matches!(
                    build.get("channel").and_then(Value::as_str),
                    Some("default") | Some("STABLE")
                )
            })
            .collect();
        let list: Vec<&Value> = if usable.is_empty() {
            builds.iter().collect()
        } else {
            usable
        };
        let latest = list.last().ok_or_else(|| "没有可用构建".to_string())?;
        let app = latest
            .get("downloads")
            .and_then(|downloads| downloads.get("application"))
            .ok_or_else(|| "没有可用构建".to_string())?;
        let app_name = app
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "没有可用构建".to_string())?;
        let build = latest
            .get("build")
            .and_then(Value::as_u64)
            .ok_or_else(|| "没有可用构建".to_string())?;
        Ok(ResolvedDownload {
            url: format!(
                "https://api.papermc.io/v2/projects/paper/versions/{mc_version}/builds/{build}/downloads/{app_name}"
            ),
            name: app_name.to_string(),
            size: optional_u64(app.get("size")),
            checksum: app
                .get("sha256")
                .and_then(Value::as_str)
                .map(|value| Checksum {
                    algo: "sha256".into(),
                    value: value.to_string(),
                }),
            fallbacks: vec![],
        })
    })();

    match legacy {
        Ok(resolved) => Ok(resolved),
        Err(legacy_err) => {
            // 新版 fill API：带 size 和 sha256，正好用来核对下载
            let builds = get_json(&format!(
                "https://fill.papermc.io/v3/projects/paper/versions/{mc_version}/builds"
            ))?;
            let items = builds.as_array().ok_or_else(|| {
                format!("无法获取 Paper {mc_version} 下载地址：{legacy_err}")
            })?;
            let usable: Vec<&Value> = items
                .iter()
                .filter(|build| build.get("channel").and_then(Value::as_str) == Some("STABLE"))
                .collect();
            let list: Vec<&Value> = if usable.is_empty() {
                items.iter().collect()
            } else {
                usable
            };
            let latest = list.first().ok_or_else(|| {
                format!("无法获取 Paper {mc_version} 下载地址：{legacy_err}")
            })?;
            let download = latest
                .get("downloads")
                .and_then(|downloads| downloads.get("server:default"))
                .ok_or_else(|| format!("无法获取 Paper {mc_version} 下载地址：{legacy_err}"))?;
            let url = download
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("无法获取 Paper {mc_version} 下载地址：{legacy_err}"))?;
            let name = download
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("无法获取 Paper {mc_version} 下载地址：{legacy_err}"))?;
            Ok(ResolvedDownload {
                url: url.to_string(),
                name: name.to_string(),
                size: optional_u64(download.get("size")),
                checksum: download
                    .get("checksums")
                    .and_then(|checksums| checksums.get("sha256"))
                    .and_then(Value::as_str)
                    .map(|value| Checksum {
                        algo: "sha256".into(),
                        value: value.to_string(),
                    }),
                fallbacks: vec![],
            })
        }
    }
}

fn resolve_purpur_url(mc_version: &str) -> Result<ResolvedDownload, String> {
    let data = get_json(&format!("https://api.purpurmc.org/v2/purpur/{mc_version}"))?;
    let build = data
        .get("builds")
        .and_then(|builds| builds.get("latest"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Purpur {mc_version} 没有可用构建"))?;
    // Purpur 的构建详情里有 md5，多一次请求换一次校验，值
    let md5 = get_json(&format!(
        "https://api.purpurmc.org/v2/purpur/{mc_version}/{build}"
    ))
    .ok()
    .and_then(|detail| {
        detail
            .get("md5")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    Ok(ResolvedDownload {
        url: format!("https://api.purpurmc.org/v2/purpur/{mc_version}/{build}/download"),
        name: format!("purpur-{mc_version}-{build}.jar"),
        size: None,
        checksum: md5.map(|value| Checksum {
            algo: "md5".into(),
            value,
        }),
        fallbacks: vec![],
    })
}

fn resolve_fabric_url(mc_version: &str) -> Result<ResolvedDownload, String> {
    let loaders = get_json("https://meta.fabricmc.net/v2/versions/loader")?;
    let installers = get_json("https://meta.fabricmc.net/v2/versions/installer")?;
    let pick = |data: &Value| -> Option<String> {
        let items = data.as_array()?;
        items
            .iter()
            .find(|item| item.get("stable").and_then(Value::as_bool) == Some(true))
            .or_else(|| items.first())
            .and_then(|item| item.get("version").and_then(Value::as_str))
            .map(str::to_string)
    };
    let loader = pick(&loaders).ok_or_else(|| "无法获取 Fabric 加载器版本".to_string())?;
    let installer = pick(&installers).ok_or_else(|| "无法获取 Fabric 加载器版本".to_string())?;
    Ok(ResolvedDownload {
        url: format!(
            "https://meta.fabricmc.net/v2/versions/loader/{mc_version}/{loader}/{installer}/server/jar"
        ),
        name: format!("fabric-server-mc{mc_version}-loader{loader}.jar"),
        size: None,
        checksum: None,
        fallbacks: vec![],
    })
}

pub fn resolve_download_url(kind: &str, mc_version: &str) -> Result<ResolvedDownload, String> {
    match kind {
        "vanilla" => resolve_vanilla_url(mc_version),
        "paper" => resolve_paper_url(mc_version),
        "purpur" => resolve_purpur_url(mc_version),
        "fabric" => resolve_fabric_url(mc_version),
        "velocity" => resolve_paper_like_url("velocity", mc_version),
        // Waterfall / BungeeCord 暂时关闭下载，只保留 Velocity
        "waterfall" | "bungeecord" => {
            Err("Waterfall / BungeeCord 下载已暂时关闭，目前只支持 Velocity".into())
        }
        _ => Err("该服务端类型暂不支持自动下载，请手动安装后导入".into()),
    }
}

fn download_from_download_entry(entry: &Value) -> Option<ResolvedDownload> {
    let url = entry.get("url").and_then(Value::as_str)?;
    let name = entry.get("name").and_then(Value::as_str)?;
    Some(ResolvedDownload {
        url: url.to_string(),
        name: name.to_string(),
        size: optional_u64(entry.get("size")),
        checksum: entry
            .get("checksums")
            .and_then(|checksums| checksums.get("sha256"))
            .and_then(Value::as_str)
            .map(|value| Checksum {
                algo: "sha256".into(),
                value: value.to_string(),
            }),
        fallbacks: vec![],
    })
}

/// PaperMC 系（Paper / Velocity / Waterfall）的下载地址。
///
/// 只取 STABLE 通道里最新的那个构建，并且只认 `server:default` 这一项 ——
/// Waterfall 的构建里还有一堆 `module:*`（拆分出来的小模块），
/// 拿错了会下回一个几 KB 的东西。
fn resolve_paper_like_url(project: &str, version: &str) -> Result<ResolvedDownload, String> {
    let modern = get_json(&format!(
        "https://fill.papermc.io/v3/projects/{project}/versions/{version}/builds"
    ));
    if let Ok(builds) = modern {
        if let Some(items) = builds.as_array() {
            let stable: Vec<&Value> = items
                .iter()
                .filter(|build| build.get("channel").and_then(Value::as_str) == Some("STABLE"))
                .collect();
            let list: Vec<&Value> = if stable.is_empty() {
                items.iter().collect()
            } else {
                stable
            };
            // fill v3 的列表是新的在前
            if let Some(build) = list.first() {
                if let Some(entry) = build
                    .get("downloads")
                    .and_then(|downloads| downloads.get("server:default"))
                {
                    if let Some(resolved) = download_from_download_entry(entry) {
                        return Ok(resolved);
                    }
                }
            }
            return Err(format!("没有找到 {project} {version} 的下载文件"));
        }
    }

    // 老接口兜底：字段名不一样，单独映射一次
    let legacy_err = match get_json(&format!(
        "https://api.papermc.io/v2/projects/{project}/versions/{version}/builds"
    )) {
        Ok(data) => {
            let items = data
                .get("builds")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let usable: Vec<&Value> = items
                .iter()
                .filter(|build| build.get("channel").and_then(Value::as_str) == Some("default"))
                .collect();
            let list: Vec<&Value> = if usable.is_empty() {
                items.iter().collect()
            } else {
                usable
            };
            let Some(latest) = list.last() else {
                return Err(format!("没有找到 {project} {version} 的可用构建"));
            };
            let build = latest
                .get("build")
                .and_then(Value::as_u64)
                .ok_or_else(|| format!("没有找到 {project} {version} 的可用构建"))?;
            let app = latest
                .get("downloads")
                .and_then(|downloads| downloads.get("application"))
                .ok_or_else(|| format!("没有找到 {project} {version} 的可用构建"))?;
            let name = app
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("没有找到 {project} {version} 的可用构建"))?;
            Ok(ResolvedDownload {
                url: format!(
                    "https://api.papermc.io/v2/projects/{project}/versions/{version}/builds/{build}/downloads/{name}"
                ),
                name: name.to_string(),
                size: optional_u64(app.get("size")),
                checksum: app
                    .get("sha256")
                    .and_then(Value::as_str)
                    .map(|value| Checksum {
                        algo: "sha256".into(),
                        value: value.to_string(),
                    }),
                fallbacks: vec![],
            })
        }
        Err(err) => Err(err),
    };
    legacy_err
}

// ---------------------------------------------------------------- 新建服务器

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub task_id: String,
    pub stage: String,
    pub message: String,
    pub received: u64,
    pub total: u64,
    pub percent: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateResult {
    /// 可以 -jar 启动时的核心；Forge 1.17+ 这类没有，就是空字符串
    pub jar: String,
    pub jar_path: String,
    /// Forge / NeoForge 的参数文件（相对服务器目录），有它就按 `java @文件` 启动
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_args: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InstallOptions {
    pub motd: String,
    pub port: u16,
    pub max_players: u32,
    pub accept_eula: bool,
    pub online_mode: bool,
    /// Forge / NeoForge 要装的构建号
    pub build: Option<String>,
    /// 官方安装器本身也是 java 程序，得用配置好的 Java 去跑
    pub java_path: Option<String>,
}

fn emit_progress<F: FnMut(DownloadProgress)>(
    emit: &mut F,
    task_id: &str,
    stage: &str,
    message: &str,
    received: u64,
    total: u64,
) {
    let percent = if total > 0 {
        ((received as f64 / total as f64) * 100.0).round().min(100.0) as u32
    } else {
        0
    };
    emit(DownloadProgress {
        task_id: task_id.to_string(),
        stage: stage.to_string(),
        message: message.to_string(),
        received,
        total,
        percent,
    });
}

fn expect_from(resolved: &ResolvedDownload) -> DownloadExpect {
    DownloadExpect {
        size: resolved.size,
        checksum: resolved.checksum.clone(),
    }
}

/// 新建一台服务器（只负责目录里的东西，不写配置档案）。
pub async fn install_server<F>(
    dir: &str,
    kind: &str,
    mc_version: &str,
    options: &InstallOptions,
    task_id: &str,
    emit: &mut F,
) -> Result<CreateResult, String>
where
    F: FnMut(DownloadProgress) + Send,
{
    let dir_path = PathBuf::from(dir);
    fs::create_dir_all(&dir_path).map_err(|err| format!("创建服务器目录失败：{err}"))?;

    // 代理端：下个 jar + 生成它自己的那份配置，没有 EULA 和 server.properties
    if is_proxy_kind(kind) {
        emit_progress(
            emit,
            task_id,
            "meta",
            &format!("正在解析 {kind} {mc_version} 的下载地址…"),
            0,
            0,
        );
        let resolved = resolve_download_url(kind, mc_version)?;
        let jar_path = dir_path.join(&resolved.name);
        emit_progress(
            emit,
            task_id,
            "download",
            &format!("正在下载 {}", resolved.name),
            0,
            resolved.size.unwrap_or(0),
        );

        let mut urls = vec![resolved.url.clone()];
        urls.extend(resolved.fallbacks.iter().cloned());
        let expect = expect_from(&resolved);
        let message = format!("正在下载 {}", resolved.name);
        {
            let mut callback = |received: u64, total: u64| {
                emit_progress(emit, task_id, "download", &message, received, total);
            };
            download_with_fallback(&urls, &jar_path, Some(&mut callback), Some(&expect))?;
        }

        emit_progress(
            emit,
            task_id,
            "extract",
            &format!("正在生成 {}…", proxy_config_name(kind)),
            0,
            0,
        );
        write_proxy_config(&dir_path, kind, &jar_path, options)?;
        emit_progress(emit, task_id, "done", "安装完成", 0, 0);
        return Ok(CreateResult {
            jar: resolved.name,
            jar_path: jar_path.to_string_lossy().to_string(),
            launch_args: None,
        });
    }

    // Forge / NeoForge 没有「下个 jar 就能跑」这回事，交给官方安装器
    if kind == "forge" || kind == "neoforge" {
        let installed =
            install_with_official_installer(&dir_path, kind, mc_version, options, task_id, emit)
                .await?;
        emit_progress(emit, task_id, "extract", "正在写入配置文件…", 0, 0);
        write_base_config(&dir_path, options)?;
        emit_progress(emit, task_id, "done", "安装完成", 0, 0);
        return Ok(installed);
    }

    emit_progress(
        emit,
        task_id,
        "meta",
        &format!("正在解析 {kind} {mc_version} 的下载地址…"),
        0,
        0,
    );
    let resolved = resolve_download_url(kind, mc_version)?;
    let jar_path = dir_path.join(&resolved.name);
    emit_progress(
        emit,
        task_id,
        "download",
        &format!("正在下载 {}", resolved.name),
        0,
        resolved.size.unwrap_or(0),
    );

    // 带上接口给的 size / 校验和：坏文件必须在这里就被拦下，
    // 而不是等用户点了启动、看到一句「Invalid or corrupt jarfile」
    let expect = expect_from(&resolved);
    let message = format!("正在下载 {}", resolved.name);
    {
        let mut callback = |received: u64, total: u64| {
            emit_progress(emit, task_id, "download", &message, received, total);
        };
        download_with_fallback(
            std::slice::from_ref(&resolved.url),
            &jar_path,
            Some(&mut callback),
            Some(&expect),
        )?;
    }

    emit_progress(emit, task_id, "extract", "正在写入配置文件…", 0, 0);
    write_base_config(&dir_path, options)?;
    emit_progress(emit, task_id, "done", "安装完成", 0, 0);
    Ok(CreateResult {
        jar: resolved.name,
        jar_path: jar_path.to_string_lossy().to_string(),
        launch_args: None,
    })
}

// ---------------------------------------------------------------- 安装器的代理设置

/// Electron 版是从 Chromium 的 `resolveProxy` 拿代理；Rust 这边没有那套，
/// 只保留有实际意义的退路：环境变量。安装器是独立 Java 进程，不显式传
/// JVM 参数它就会直连 Maven，代理网络里会失败在一句含糊的
/// "There was an error during installation" 上。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProxyInfo {
    pub socks: bool,
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub pass: Option<String>,
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && bytes[index + 1].is_ascii_hexdigit()
            && bytes[index + 2].is_ascii_hexdigit()
        {
            let hex = &input[index + 1..index + 3];
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn parse_proxy_url(raw: &str) -> Option<ProxyInfo> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    let host = parsed.host_str()?.to_string();
    let port = parsed.port().or_else(|| {
        if parsed.scheme().eq_ignore_ascii_case("https") {
            Some(443)
        } else {
            Some(80)
        }
    })?;
    if port == 0 {
        return None;
    }
    let user = if parsed.username().is_empty() {
        None
    } else {
        Some(percent_decode(parsed.username()))
    };
    let pass = parsed.password().map(percent_decode);
    Some(ProxyInfo {
        socks: parsed.scheme().starts_with("socks"),
        host,
        port,
        user,
        pass,
    })
}

fn env_proxy() -> Option<ProxyInfo> {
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
        .find_map(|value| parse_proxy_url(&value))
}

pub(crate) fn proxy_jvm_args(proxy: Option<&ProxyInfo>) -> Vec<String> {
    let mut args = vec![
        "-Djava.net.useSystemProxies=true".to_string(),
        "-Dhttp.nonProxyHosts=localhost|127.*|[::1]".to_string(),
    ];
    let Some(proxy) = proxy else {
        return args;
    };
    if proxy.socks {
        args.push(format!("-DsocksProxyHost={}", proxy.host));
        args.push(format!("-DsocksProxyPort={}", proxy.port));
        if let Some(user) = &proxy.user {
            args.push(format!("-Djava.net.socks.username={user}"));
            if let Some(pass) = &proxy.pass {
                args.push(format!("-Djava.net.socks.password={pass}"));
            }
        }
        return args;
    }
    args.push(format!("-Dhttp.proxyHost={}", proxy.host));
    args.push(format!("-Dhttp.proxyPort={}", proxy.port));
    args.push(format!("-Dhttps.proxyHost={}", proxy.host));
    args.push(format!("-Dhttps.proxyPort={}", proxy.port));
    if let Some(user) = &proxy.user {
        args.push(format!("-Dhttp.proxyUser={user}"));
        args.push(format!("-Dhttps.proxyUser={user}"));
        if let Some(pass) = &proxy.pass {
            args.push(format!("-Dhttp.proxyPassword={pass}"));
            args.push(format!("-Dhttps.proxyPassword={pass}"));
        }
    }
    args
}

/// 用官方安装器装 Forge / NeoForge。
///
/// 流程：下安装器 → 跑 `--installServer`（它会联网拉一两百 MB 运行库，
/// 慢是正常的）→ 找它生成的启动入口。
/// 1.17 之后没有可 -jar 的核，启动入口是一个参数文件，只能 `java @文件`。
///
/// 注意：`crate::java::run_capture` 目前只在进程结束后一次性返回输出，
/// 没有 onChunk 回调，所以安装器的实时输出没法逐行转出去；这里在结束时
/// 把最后一行补发一次，界面上至少能看到卡在哪一步。
async fn install_with_official_installer<F>(
    dir: &Path,
    kind: &str,
    mc_version: &str,
    options: &InstallOptions,
    task_id: &str,
    emit: &mut F,
) -> Result<CreateResult, String>
where
    F: FnMut(DownloadProgress) + Send,
{
    let build = options.build.as_deref().map(str::trim).unwrap_or("");
    if build.is_empty() {
        return Err(if kind == "forge" {
            "没有指定要装的 Forge 构建号。回到上一步重新选一次版本。".into()
        } else {
            "没有指定要装的 NeoForge 构建号。回到上一步重新选一次版本。".into()
        });
    }
    let java = options.java_path.as_deref().map(str::trim).unwrap_or("");
    if java.is_empty() {
        return Err("安装 Forge / NeoForge 需要 Java，请先在设置里配好 Java 路径".into());
    }

    let file = if kind == "forge" {
        installers::forge_installer(mc_version, build)
    } else {
        installers::neoforge_installer(build)
    };
    let installer_path = dir.join(&file.name);

    emit_progress(
        emit,
        task_id,
        "download",
        &format!("正在下载 {}", file.name),
        0,
        0,
    );
    let mut expect = DownloadExpect::default();
    if let Some(checksum_file) = &file.checksum_file {
        if let Some(sha1) = installers::fetch_sha1(checksum_file) {
            expect.checksum = Some(Checksum {
                algo: "sha1".into(),
                value: sha1,
            });
        }
    }
    let message = format!("正在下载 {}", file.name);
    {
        let mut callback = |received: u64, total: u64| {
            emit_progress(emit, task_id, "download", &message, received, total);
        };
        download_file(&file.url, &installer_path, Some(&mut callback), Some(&expect))?;
    }

    emit_progress(
        emit,
        task_id,
        "extract",
        "正在运行官方安装器（要下载一两百 MB 运行库，第一次会慢）",
        0,
        0,
    );
    // 安装器是独立 Java 进程，不会用主程序代理设置；不显式传 JVM 参数就会直连 Maven
    let mut args = proxy_jvm_args(env_proxy().as_ref());
    args.push("-Djava.awt.headless=true".into());
    args.push("-jar".into());
    args.push(installer_path.to_string_lossy().to_string());
    args.push("--installServer".into());
    args.push(dir.to_string_lossy().to_string());
    let result = crate::java::run_capture(
        java,
        &args,
        Some(dir),
        Duration::from_secs(30 * 60),
    )
    .await;

    if result.code != 0 {
        let combined = format!("{}\n{}", result.stderr, result.stdout);
        let lines: Vec<&str> = combined
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        let tail = lines
            .iter()
            .rev()
            .take(4)
            .rev()
            .copied()
            .collect::<Vec<&str>>()
            .join(" ");
        let tail: String = tail.chars().take(400).collect();
        return Err(format!("安装器退出码 {}：{}", result.code, tail));
    }

    // run_capture 没有流式输出，装完补发最后一行，至少让界面知道走到哪了
    let combined = format!("{}\n{}", result.stdout, result.stderr);
    if let Some(line) = combined
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .last()
    {
        let line: String = line.chars().take(160).collect();
        emit_progress(emit, task_id, "extract", &line, 0, 0);
    }

    if let Some(args_file) = installers::find_args_file(dir) {
        let rel = util::to_rel(&dir.to_string_lossy(), &args_file);
        return Ok(CreateResult {
            jar: String::new(),
            jar_path: String::new(),
            launch_args: Some(rel),
        });
    }

    // 1.17 以前：安装器给出一个可以 -jar 的通用 jar
    if let Some(universal) = installers::find_universal_jar(dir) {
        return Ok(CreateResult {
            jar: universal
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default(),
            jar_path: universal.to_string_lossy().to_string(),
            launch_args: None,
        });
    }

    Err(
        "安装器跑完了，但既没有参数文件也没有找到可启动的 jar。\
         打开服务器目录看一下，或者用「导入已有服务端」把这个目录加进来。"
            .into(),
    )
}

/// EULA 和 server.properties：所有类型都写同一份，端口得先定下来
fn write_base_config(dir: &Path, options: &InstallOptions) -> Result<(), String> {
    let eula = if options.accept_eula {
        "# 由 CraftDesk 生成\neula=true\n".to_string()
    } else {
        "eula=false\n".to_string()
    };
    fs::write(dir.join("eula.txt"), eula).map_err(|err| format!("写入 eula.txt 失败：{err}"))?;

    let props = vec![
        ("motd", if options.motd.is_empty() { "A Minecraft Server".to_string() } else { options.motd.clone() }),
        ("server-port", options.port.to_string()),
        ("max-players", options.max_players.to_string()),
        ("online-mode", options.online_mode.to_string()),
        ("level-name", "world".into()),
        ("gamemode", "survival".into()),
        ("difficulty", "easy".into()),
        ("view-distance", "10".into()),
        ("simulation-distance", "10".into()),
        ("enable-command-block", "true".into()),
        ("spawn-protection", "16".into()),
    ];
    let entries: Vec<PropertiesEntry> = props
        .into_iter()
        .map(|(key, value)| PropertiesEntry {
            key: key.into(),
            value,
            comment: None,
            important: false,
        })
        .collect();
    let text = format!(
        "#Minecraft server properties\n#由 CraftDesk 生成\n{}\n",
        serialize_properties(&entries)
    );
    fs::write(dir.join("server.properties"), text)
        .map_err(|err| format!("写入 server.properties 失败：{err}"))
}

fn proxy_config_name(kind: &str) -> &'static str {
    crate::proxy::proxy_config_name(kind)
}

/// 写代理端的初始配置。
///
/// 先保证「下完就能用」：
///
/// Velocity 的模板从**官方核心里取**（jar 根目录的 default-velocity.toml）：
/// 那是它第一次启动时会自己复制出来的同一份文件，`config-version` 一定对得上
/// 这个版本 —— 手写版本号写新了它会拒绝启动。取不到就用内置的兜底模板。
///
/// 目录里已经有配置文件就不动：用户改过的配置比我们的默认值重要
/// （重新创建一台服务器时也不该覆盖已有配置）。
fn write_proxy_config(
    dir: &Path,
    kind: &str,
    jar_path: &Path,
    options: &InstallOptions,
) -> Result<(), String> {
    let target = dir.join(proxy_config_name(kind));
    if target.exists() {
        return Ok(());
    }

    let official = if kind == "velocity" {
        read_jar_text(jar_path, "default-velocity.toml")
    } else {
        None
    };

    let text = proxy_config_text(
        kind,
        options.port,
        &options.motd,
        options.online_mode,
        official.as_deref(),
    );
    fs::write(&target, text).map_err(|err| format!("写入代理端配置失败：{err}"))
}

fn toml_string(value: &str) -> String {
    format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

fn yaml_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Velocity：只动 bind / motd / online-mode 三行，其余原样保留。
fn patch_velocity_toml(template: &str, port: u16, motd: &str, online_mode: bool) -> String {
    let eol = if template.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = template
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect();

    let set_key = |lines: &mut Vec<String>, key: &str, value: String| {
        let prefix = format!("{key}");
        let hit = lines.iter().position(|line| {
            let trimmed = line.trim_start();
            !trimmed.starts_with('#')
                && (trimmed == prefix
                    || trimmed
                        .strip_prefix(&prefix)
                        .map(|rest| rest.trim_start().starts_with('='))
                        .unwrap_or(false))
        });
        if let Some(index) = hit {
            lines[index] = format!("{key} = {value}");
            return;
        }
        // 顶层键写到段后面就变成那个段的键了，插到第一个 [section] 之前
        let first_section = lines.iter().position(|line| line.trim_start().starts_with('['));
        let at = first_section.unwrap_or(lines.len());
        lines.insert(at, format!("{key} = {value}"));
        lines.insert(at + 1, String::new());
    };

    set_key(&mut lines, "bind", toml_string(&format!("0.0.0.0:{port}")));
    set_key(
        &mut lines,
        "motd",
        toml_string(if motd.is_empty() { "A Minecraft Server" } else { motd }),
    );
    set_key(&mut lines, "online-mode", online_mode.to_string());
    lines.join(eol)
}

fn fallback_velocity_toml(port: u16, motd: &str, online_mode: bool) -> String {
    format!(
        "# Velocity 配置（CraftDesk 生成的兜底版本）\n\
# 没取到核心里的官方模板，这里只写了必须的几项，其余项 Velocity 会自己补全。\n\
\n\
config-version = \"1.0.0\"\n\
bind = {}\n\
motd = {}\n\
show-max-players = 500\n\
online-mode = {}\n\
prevent-client-proxy-connections = false\n\
player-info-forwarding-mode = \"NONE\"\n\
announce-forge = false\n\
kick-existing-players = false\n\
ping-passthrough = \"DISABLED\"\n\
\n\
[servers]\n\
# 后端服务器写在这里，例如： lobby = \"127.0.0.1:25566\"\n\
try = []\n",
        toml_string(&format!("0.0.0.0:{port}")),
        toml_string(if motd.is_empty() { "A Minecraft Server" } else { motd }),
        online_mode
    )
}

fn minimal_bungee_yaml(kind: &str, port: u16, motd: &str, online_mode: bool) -> String {
    format!(
        "# {} 配置（由 CraftDesk 生成）\n\
# 后端服务器写在 servers: 下面，名字要和 listeners.priorities 里的一致。\n\
# 改完之后重启代理端生效。\n\
\n\
listeners:\n\
- query_port: {port}\n\
  motd: {motd}\n\
  tab_list: GLOBAL_PING\n\
  query_enabled: false\n\
  proxy_protocol: false\n\
  ping_passthrough: false\n\
  priorities:\n\
  - lobby\n\
  bind_local_address: true\n\
  host: 0.0.0.0:{port}\n\
  max_players: 1\n\
  tab_size: 60\n\
  force_default_server: false\n\
online_mode: {online_mode}\n\
servers:\n\
  lobby:\n\
    address: 127.0.0.1:25566\n\
    motd: '默认入口，请在 CraftDesk 里改成真实的后端地址'\n\
    restricted: false\n\
ip_forward: true\n\
forge_support: true\n\
network_compression_threshold: 256\n\
connection_throttle: 4000\n\
connection_throttle_limit: 3\n\
log_commands: false\n",
        if kind == "waterfall" { "Waterfall" } else { "BungeeCord" },
        motd = yaml_string(if motd.is_empty() { "A Minecraft Server" } else { motd }),
    )
}

fn proxy_config_text(
    kind: &str,
    port: u16,
    motd: &str,
    online_mode: bool,
    official_template: Option<&str>,
) -> String {
    if kind == "velocity" {
        return match official_template {
            Some(template) => patch_velocity_toml(template, port, motd, online_mode),
            None => fallback_velocity_toml(port, motd, online_mode),
        };
    }
    minimal_bungee_yaml(kind, port, motd, online_mode)
}

/// 从 jar 里读一个文本文件（代理端的官方配置模板）
fn read_jar_text(jar_path: &Path, name: &str) -> Option<String> {
    let file = fs::File::open(jar_path).ok()?;
    let mut archive = zip::ZipArchive::new(BufReader::new(file)).ok()?;
    let names: Vec<String> = (0..archive.len())
        .filter_map(|index| archive.by_index(index).ok().map(|entry| entry.name().to_string()))
        .collect();
    let entry = if names.iter().any(|candidate| candidate == name) {
        name.to_string()
    } else {
        names
            .into_iter()
            .find(|candidate| candidate.ends_with(&format!("/{name}")))?
    };
    let mut entry = archive.by_name(&entry).ok()?;
    let mut buffer = Vec::new();
    entry.read_to_end(&mut buffer).ok()?;
    Some(String::from_utf8_lossy(&buffer).to_string())
}

// ---------------------------------------------------------------- 单元测试

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoded_responses_ignore_content_length() {
        // gzip 时 content-length 记的是压缩后的大小，不能拿来核对
        let (total, want) = expected_sizes(Some("gzip"), 1234, Some(9999));
        assert_eq!(total, 9999);
        assert_eq!(want, 9999);
        let (total, want) = expected_sizes(Some("gzip"), 1234, None);
        assert_eq!(total, 0);
        assert_eq!(want, 0);
        // identity 或无编码时照常用
        let (total, want) = expected_sizes(Some("identity"), 1234, None);
        assert_eq!(total, 1234);
        assert_eq!(want, 1234);
        let (total, want) = expected_sizes(None, 1234, Some(1000));
        assert_eq!(total, 1234);
        assert_eq!(want, 1000);
    }

    #[test]
    fn paper_versions_put_stable_first() {
        let data = json!({
            "4.0.0": ["4.2.1-SNAPSHOT", "4.2.0"],
            "3.0.0": ["3.3.0", "3.4.0-pre1"]
        });
        let out = flatten_paper_versions(&data);
        let ids: Vec<&str> = out
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["4.2.0", "3.3.0", "4.2.1-SNAPSHOT", "3.4.0-pre1"]);
    }

    #[test]
    fn vanilla_list_only_has_releases() {
        let data = json!({
            "versions": [
                {"id": "1.21.4", "type": "release"},
                {"id": "25w01a", "type": "snapshot"},
                {"id": "1.20.1", "type": "release"}
            ]
        });
        let out = parse_vanilla_versions(&data);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["id"], "1.21.4");
    }

    #[test]
    fn fabric_list_only_has_stable_versions() {
        let data = json!([
            {"version": "1.21.4", "stable": true},
            {"version": "25w01a", "stable": false}
        ]);
        let out = parse_fabric_versions(&data);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["id"], "1.21.4");
    }

    #[test]
    fn purpur_versions_are_newest_first() {
        let data = json!({"versions": ["1.20.1", "1.21.1", "1.21.4"]});
        let out = parse_purpur_versions(&data);
        let ids: Vec<&str> = out
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .collect();
        assert_eq!(ids, vec!["1.21.4", "1.21.1", "1.20.1"]);
    }

    #[test]
    fn bungee_builds_skip_failures_and_cap_at_twenty() {
        let mut builds = vec![json!({"number": 1, "result": "FAILURE"})];
        for number in 2..30 {
            builds.push(json!({"number": number, "result": "SUCCESS"}));
        }
        let out = parse_bungee_builds(&json!({ "builds": builds }));
        assert_eq!(out.len(), 20);
        assert_eq!(out[0]["id"], "2");
        assert_eq!(out[0]["latestBuild"], "2");
    }

    #[test]
    fn checksum_algorithms_are_recognised() {
        assert!(new_hasher("sha1").is_ok());
        assert!(new_hasher("SHA256").is_ok());
        assert!(new_hasher("md5").is_ok());
        assert!(new_hasher("crc32").is_err());
    }

    #[test]
    fn proxy_urls_are_parsed_for_the_installer() {
        let http = parse_proxy_url("http://user:p%40ss@127.0.0.1:7890").unwrap();
        assert!(!http.socks);
        assert_eq!(http.host, "127.0.0.1");
        assert_eq!(http.port, 7890);
        assert_eq!(http.user.as_deref(), Some("user"));
        assert_eq!(http.pass.as_deref(), Some("p@ss"));

        let https_default = parse_proxy_url("https://proxy.example.com").unwrap();
        assert_eq!(https_default.port, 443);

        let socks = parse_proxy_url("socks5://10.0.0.2:1080").unwrap();
        assert!(socks.socks);
        assert_eq!(socks.port, 1080);

        assert!(parse_proxy_url("not a url").is_none());
    }

    #[test]
    fn proxy_jvm_args_match_the_java_conventions() {
        let direct = proxy_jvm_args(None);
        assert!(direct.iter().any(|arg| arg == "-Djava.net.useSystemProxies=true"));
        assert!(!direct.iter().any(|arg| arg.contains("proxyHost")));

        let proxy = parse_proxy_url("http://example.com:8080").unwrap();
        let args = proxy_jvm_args(Some(&proxy));
        assert!(args.contains(&"-Dhttp.proxyHost=example.com".to_string()));
        assert!(args.contains(&"-Dhttps.proxyPort=8080".to_string()));

        let socks = parse_proxy_url("socks5://10.0.0.2:1080").unwrap();
        let args = proxy_jvm_args(Some(&socks));
        assert!(args.contains(&"-DsocksProxyHost=10.0.0.2".to_string()));
        assert!(!args.iter().any(|arg| arg.contains("-Dhttp.proxyHost")));
    }

    #[test]
    fn velocity_template_keeps_comments_and_sets_three_keys() {
        let template = "# 官方模板\nconfig-version = \"3.3.0\"\nbind = \"0.0.0.0:25577\"\nmotd = \"old\"\nonline-mode = true\n\n[servers]\ntry = []\n";
        let patched = patch_velocity_toml(template, 25566, "新的 MOTD", false);
        assert!(patched.contains("# 官方模板"));
        assert!(patched.contains("bind = \"0.0.0.0:25566\""));
        assert!(patched.contains("motd = \"新的 MOTD\""));
        assert!(patched.contains("online-mode = false"));
        assert!(patched.contains("[servers]"));
        assert!(patched.contains("config-version = \"3.3.0\""));
    }

    #[test]
    fn velocity_patch_inserts_missing_keys_before_first_section() {
        let template = "config-version = \"3.3.0\"\n\n[servers]\ntry = []\n";
        let patched = patch_velocity_toml(template, 25566, "hi", true);
        let bind_at = patched.find("bind =").expect("bind inserted");
        let section_at = patched.find("[servers]").expect("section kept");
        assert!(bind_at < section_at, "顶层键必须插在第一个段之前");
        assert!(patched.contains("online-mode = true"));
    }
}
