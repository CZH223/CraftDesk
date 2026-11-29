//! Player profile: premium lookup, playerdata NBT, skin and item icons.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use flate2::read::GzDecoder;
use md5::{Digest as Md5Digest, Md5};
use rayon::prelude::*;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha1::Sha1;

use crate::layout::ServerLayout;
use crate::model::ServerConfig;
use crate::nbt::{nbt_array, nbt_compound, nbt_number, nbt_string, parse_nbt, NbtCompound, NbtValue};
use crate::positions::normalize_dimension;
use crate::properties;
use crate::util;

const UA: &str = "CraftDesk/1.2 (Minecraft server manager)";
const PREMIUM_TTL: u64 = 7 * 24 * 60 * 60 * 1000;
const PREMIUM_MISS_TTL: u64 = 60 * 60 * 1000;
const PREMIUM_ERROR_TTL: u64 = 5 * 60 * 1000;
const IMAGE_TTL: u64 = 7 * 24 * 60 * 60 * 1000;
const IMAGE_MISS_TTL: u64 = 60 * 60 * 1000;
const ICON_MISS_TTL: u64 = 10 * 60 * 1000;
const MAX_ITEM_ICONS: usize = 200;

#[derive(Clone)]
struct PremiumLookup {
    at: u64,
    premium: Option<bool>,
    uuid: Option<String>,
    name: Option<String>,
    ttl: u64,
}

fn premium_cache() -> &'static Mutex<HashMap<String, PremiumLookup>> {
    static CACHE: OnceLock<Mutex<HashMap<String, PremiumLookup>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn icon_memory() -> &'static Mutex<HashMap<String, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn skin_memory() -> &'static Mutex<HashMap<String, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn valid_name(name: &str) -> Option<&str> {
    if (1..=16).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        Some(name)
    } else {
        None
    }
}

fn data_url(bytes: &[u8]) -> String {
    format!("data:image/png;base64,{}", BASE64.encode(bytes))
}

fn is_png(bytes: &[u8]) -> bool {
    bytes.len() > 100 && bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47])
}

fn dashed(uuid: &str) -> String {
    let clean: String = uuid
        .chars()
        .filter(|c| *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if clean.len() != 32 || !clean.chars().all(|c| c.is_ascii_hexdigit()) {
        return uuid.to_string();
    }
    format!(
        "{}-{}-{}-{}-{}",
        &clean[..8],
        &clean[8..12],
        &clean[12..16],
        &clean[16..20],
        &clean[20..]
    )
}

pub fn offline_uuid(name: &str) -> String {
    let mut hash = Md5::digest(format!("OfflinePlayer:{name}").as_bytes()).to_vec();
    hash[6] = (hash[6] & 0x0f) | 0x30;
    hash[8] = (hash[8] & 0x3f) | 0x80;
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn uuid_from_ints(values: &[NbtValue]) -> Option<String> {
    if values.len() != 4 {
        return None;
    }
    let hex: String = values
        .iter()
        .map(|value| format!("{:08x}", nbt_number(value) as u32))
        .collect();
    if hex.len() != 32 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// 图标 / 皮肤大量走同一批 CDN，复用连接池能把首包时间压掉一大截。
fn http_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(15))
            .timeout_connect(Duration::from_secs(4))
            .build()
    })
}

fn http_bytes(url: &str, timeout: Duration) -> Result<(u16, Vec<u8>), String> {
    let response = http_agent()
        .get(url)
        .set("User-Agent", UA)
        .timeout(timeout)
        .call();
    match response {
        Ok(response) => {
            let reader = response.into_reader();
            let mut bytes = Vec::new();
            reader
                .take(16 * 1024 * 1024)
                .read_to_end(&mut bytes)
                .map_err(|err| err.to_string())?;
            Ok((200, bytes))
        }
        Err(ureq::Error::Status(code, _)) => Ok((code, vec![])),
        Err(err) => Err(err.to_string()),
    }
}

fn lookup_premium(name: &str) -> PremiumLookup {
    let key = name.to_ascii_lowercase();
    {
        let cache = premium_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(hit) = cache.get(&key) {
            if now_ms().saturating_sub(hit.at) < hit.ttl {
                return hit.clone();
            }
        }
    }

    let url = format!(
        "https://api.mojang.com/users/profiles/minecraft/{}",
        urlencoding(name)
    );
    let result = match http_bytes(&url, Duration::from_secs(8)) {
        Ok((200, bytes)) => {
            let body: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
            PremiumLookup {
                at: now_ms(),
                premium: Some(body.get("id").and_then(Value::as_str).is_some()),
                uuid: body
                    .get("id")
                    .and_then(Value::as_str)
                    .map(dashed),
                name: body.get("name").and_then(Value::as_str).map(str::to_string),
                ttl: PREMIUM_TTL,
            }
        }
        Ok((404, _)) => PremiumLookup {
            at: now_ms(),
            premium: Some(false),
            uuid: None,
            name: None,
            ttl: PREMIUM_MISS_TTL,
        },
        _ => PremiumLookup {
            at: now_ms(),
            premium: None,
            uuid: None,
            name: None,
            ttl: PREMIUM_ERROR_TTL,
        },
    };
    premium_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key, result.clone());
    result
}

fn urlencoding(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn read_usercache_uuids(players_dir: &Path, name: &str) -> Vec<String> {
    let Ok(bytes) = fs::read(players_dir.join("usercache.json")) else {
        return vec![];
    };
    let Ok(list) = serde_json::from_slice::<Vec<Value>>(&bytes) else {
        return vec![];
    };
    list.iter()
        .filter(|entry| {
            entry
                .get("name")
                .and_then(Value::as_str)
                .map(|n| n.eq_ignore_ascii_case(name))
                .unwrap_or(false)
        })
        .filter_map(|entry| entry.get("uuid").and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn world_dir_of(layout: &ServerLayout) -> PathBuf {
    let props = properties::parse_properties_file(&layout.server_properties.to_string_lossy());
    let level_name = properties::get_property(&props, "level-name").unwrap_or("world");
    let candidate = util::safe_join(&layout.core.to_string_lossy(), level_name)
        .unwrap_or_else(|| layout.core.join("world"));
    if candidate.is_dir() {
        candidate
    } else {
        layout.core.join("world")
    }
}

struct PlayerData {
    file: PathBuf,
    uuid: String,
    saved_at: u64,
    root: NbtCompound,
}

fn find_player_data(layout: &ServerLayout, candidates: &[String]) -> Option<PlayerData> {
    let world = world_dir_of(layout);
    let dirs = [
        world.join("players"),
        world.join("players").join("data"),
        world.join("playerdata"),
        world.join("DIM-1").join("playerdata"),
        world.join("DIM1").join("playerdata"),
        world.join("dimensions").join("minecraft").join("overworld").join("playerdata"),
        world.join("dimensions").join("minecraft").join("the_nether").join("playerdata"),
        world.join("dimensions").join("minecraft").join("the_end").join("playerdata"),
    ];

    let ids: Vec<String> = candidates
        .iter()
        .map(|uuid| dashed(uuid))
        .filter(|uuid| uuid.len() == 36)
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();

    let mut best: Option<(PathBuf, String, u64)> = None;
    for dir in &dirs {
        for uuid in &ids {
            for suffix in [".dat", ".dat_old"] {
                let file = dir.join(format!("{uuid}{suffix}"));
                if let Ok(meta) = fs::metadata(&file) {
                    let saved = util::mtime_ms(&meta);
                    if best.as_ref().map(|(_, _, at)| saved > *at).unwrap_or(true) {
                        best = Some((file, uuid.clone(), saved));
                    }
                }
            }
        }
    }
    let (file, fallback_uuid, saved_at) = best?;
    let raw = fs::read(&file).ok()?;
    let decompressed = {
        let mut out = Vec::new();
        GzDecoder::new(&raw[..]).read_to_end(&mut out).ok().map(|_| out)
    };
    let root = parse_nbt(decompressed.as_deref().unwrap_or(&raw)).ok()?;
    let actual = uuid_from_ints(nbt_array(root.get("UUID").unwrap_or(&NbtValue::Compound(NbtCompound::new()))))
        .unwrap_or(fallback_uuid);
    Some(PlayerData {
        file,
        uuid: actual,
        saved_at,
        root,
    })
}

fn get_num(map: &NbtCompound, key: &str) -> f64 {
    map.get(key).map(nbt_number).unwrap_or(0.0)
}

fn get_str(map: &NbtCompound, key: &str) -> String {
    map.get(key)
        .map(|value| nbt_string(value).to_string())
        .unwrap_or_default()
}

fn get_arr<'a>(map: &'a NbtCompound, key: &str) -> &'a [NbtValue] {
    map.get(key).map(nbt_array).unwrap_or(&[])
}

fn get_comp<'a>(map: &'a NbtCompound, key: &str) -> Option<&'a NbtCompound> {
    map.get(key).map(nbt_compound)
}

fn container_of(raw: &NbtCompound, depth: usize) -> Option<Vec<Value>> {
    if depth > 3 {
        return None;
    }
    if let Some(components) = get_comp(raw, "components") {
        let component_container = get_arr(components, "minecraft:container");
        if !component_container.is_empty() {
            let mut out = Vec::new();
            for (index, entry) in component_container.iter().enumerate() {
                let entry = nbt_compound(entry);
                let empty_item = NbtValue::Compound(NbtCompound::new());
                let item = entry.get("item").unwrap_or(&empty_item);
                if let Some(item) = parse_item(
                    item,
                    depth + 1,
                    Some(Some(get_num(entry, "slot") as i64).filter(|v| *v != 0).unwrap_or(index as i64)),
                ) {
                    out.push(item);
                }
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
        let bundle = get_arr(components, "minecraft:bundle_contents");
        if !bundle.is_empty() {
            let mut out = Vec::new();
            for (index, item) in bundle.iter().enumerate() {
                if let Some(item) = parse_item(item, depth + 1, Some(index as i64)) {
                    out.push(item);
                }
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
    }
    if let Some(tag) = get_comp(raw, "tag") {
        let block_entity = get_comp(tag, "BlockEntityTag");
        let legacy = block_entity
            .map(|entity| get_arr(entity, "Items"))
            .filter(|items| !items.is_empty())
            .unwrap_or_else(|| get_arr(tag, "Items"));
        if !legacy.is_empty() {
            let mut out = Vec::new();
            for entry in legacy {
                if let Some(item) = parse_item(entry, depth + 1, None) {
                    out.push(item);
                }
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
    }
    None
}

fn parse_item(raw: &NbtValue, depth: usize, slot_override: Option<i64>) -> Option<Value> {
    if depth > 3 {
        return None;
    }
    let item = nbt_compound(raw);
    let id = get_str(item, "id");
    if id.is_empty() || id == "minecraft:air" || id == "air" {
        return None;
    }
    let count = get_num(item, "count")
        .max(get_num(item, "Count"))
        .max(1.0);
    let slot = slot_override.unwrap_or_else(|| get_num(item, "Slot") as i64);
    let container = container_of(item, depth);
    Some(json!({
        "slot": slot,
        "id": id.trim_start_matches("minecraft:"),
        "count": count.round().min(9999.0) as u64,
        "container": container
    }))
}

fn parse_items(raw: &[NbtValue]) -> Vec<Value> {
    raw.iter()
        .filter_map(|entry| parse_item(entry, 0, None))
        .collect()
}

fn inventory_from(root: &NbtCompound) -> Value {
    let items = parse_items(get_arr(root, "Inventory"));
    let mut by_slot: HashMap<i64, Value> = HashMap::new();
    for item in &items {
        by_slot.insert(
            item.get("slot").and_then(Value::as_i64).unwrap_or(0),
            item.clone(),
        );
    }
    let inventory: Vec<Value> = items
        .iter()
        .filter(|item| {
            let slot = item.get("slot").and_then(Value::as_i64).unwrap_or(0);
            (0..=35).contains(&slot)
        })
        .cloned()
        .collect();

    let mut armor = Vec::new();
    for slot in [100, 101, 102, 103] {
        if let Some(item) = by_slot.get(&slot) {
            armor.push(item.clone());
        }
    }
    let equipment = get_comp(root, "equipment");
    for (key, slot) in [("head", 100), ("chest", 101), ("legs", 102), ("feet", 103)] {
        if by_slot.contains_key(&slot) {
            continue;
        }
        if let Some(item) = equipment
            .and_then(|eq| eq.get(key))
            .and_then(|value| parse_item(value, 0, Some(slot)))
        {
            armor.push(item);
        }
    }
    armor.sort_by_key(|item| item.get("slot").and_then(Value::as_i64).unwrap_or(0));

    let offhand = by_slot.get(&-106).cloned().or_else(|| {
        equipment
            .and_then(|eq| eq.get("offhand"))
            .and_then(|value| parse_item(value, 0, Some(-106)))
    });

    let mut ender_items: Vec<Value> = parse_items(get_arr(root, "EnderItems"))
        .into_iter()
        .filter(|item| {
            let slot = item.get("slot").and_then(Value::as_i64).unwrap_or(0);
            (0..=26).contains(&slot)
        })
        .collect();
    ender_items.sort_by_key(|item| item.get("slot").and_then(Value::as_i64).unwrap_or(0));

    json!({
        "inventory": inventory,
        "armor": armor,
        "offhand": offhand,
        "enderItems": ender_items,
        "selectedSlot": get_num(root, "SelectedItemSlot") as i64
    })
}

enum PngFetch {
    Found(Vec<u8>),
    /// 所有候选地址都明确 404：这个物品/皮肤确实不存在，可以缓存 miss
    Missing,
    /// 网络错误 / 超时：不要写 miss，下次还要重试
    Failed,
}

fn fetch_png(urls: &[String], timeout: Duration) -> PngFetch {
    // 多个候选地址共享同一个总超时。旧逻辑是每个地址各等一次，
    // 断网时要串行等满 5 个 6 秒，玩家面板就会一直转圈。
    let deadline = Instant::now() + timeout;
    let mut network_error = false;
    for url in urls {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            network_error = true;
            break;
        }
        match http_bytes(url, left.min(Duration::from_secs(5))) {
            Ok((200, bytes)) => {
                if is_png(&bytes) && bytes.len() <= 8 * 1024 * 1024 {
                    return PngFetch::Found(bytes);
                }
                // 200 但不是 PNG（CDN 错误页）：可重试
                network_error = true;
            }
            // 只有明确的「不存在」才算 miss；403/429/5xx 都是临时问题
            Ok((404 | 410, _)) => {}
            Ok(_) => network_error = true,
            Err(_) => network_error = true,
        }
    }
    if network_error {
        PngFetch::Failed
    } else {
        PngFetch::Missing
    }
}

fn skin_for(user_data: &Path, name: &str, premium_uuid: Option<&str>, server_uuid: &str) -> Option<String> {
    let key = format!(
        "{}|{}|{}",
        name.to_ascii_lowercase(),
        premium_uuid.unwrap_or(""),
        server_uuid
    );
    {
        let cache = skin_memory().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(hit) = cache.get(&key) {
            return hit.clone();
        }
    }
    let dir = user_data.join("skins");
    let hash: String = Sha1::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let png_path = dir.join(format!("{hash}.png"));
    let miss_path = dir.join(format!("{hash}.miss"));

    if let Ok(meta) = fs::metadata(&png_path) {
        if now_ms().saturating_sub(util::mtime_ms(&meta)) < IMAGE_TTL {
            if let Ok(bytes) = fs::read(&png_path) {
                let url = data_url(&bytes);
                skin_memory()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(key, Some(url.clone()));
                return Some(url);
            }
        }
    }
    if let Ok(meta) = fs::metadata(&miss_path) {
        if now_ms().saturating_sub(util::mtime_ms(&meta)) < IMAGE_MISS_TTL {
            skin_memory()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key, None);
            return None;
        }
    }

    let mut urls = Vec::new();
    if let Some(uuid) = premium_uuid {
        urls.push(format!("https://api.mineatar.io/body/full/{uuid}?scale=8&overlay=true"));
    }
    urls.push(format!("https://mc-heads.net/body/{}/256", urlencoding(name)));
    if !server_uuid.is_empty() {
        urls.push(format!("https://api.mineatar.io/body/full/{server_uuid}?scale=8&overlay=true"));
        urls.push(format!("https://crafatar.com/renders/body/{server_uuid}?scale=8&overlay"));
    }
    let _ = fs::create_dir_all(&dir);
    match fetch_png(&urls, Duration::from_secs(10)) {
        PngFetch::Found(bytes) => {
            let _ = fs::write(&png_path, &bytes);
            let _ = fs::remove_file(&miss_path);
            let url = data_url(&bytes);
            skin_memory()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key, Some(url.clone()));
            Some(url)
        }
        PngFetch::Missing => {
            let _ = fs::write(&miss_path, b"");
            skin_memory()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(key, None);
            None
        }
        // 网络问题不写 miss，也不进内存缓存：下次打开面板还会重试
        PngFetch::Failed => None,
    }
}

pub fn get_player_profile(
    _cfg: &ServerConfig,
    layout: &ServerLayout,
    raw_name: &str,
    uuid_hint: Option<&str>,
    user_data: &Path,
) -> Result<Value, String> {
    let name = valid_name(raw_name).ok_or_else(|| "玩家名格式不正确".to_string())?;
    let mut candidates = Vec::new();
    if let Some(uuid) = uuid_hint {
        candidates.push(uuid.to_string());
    }
    candidates.push(offline_uuid(name));
    candidates.extend(read_usercache_uuids(&layout.players_dir, name));

    let premium = lookup_premium(name);
    let mut data = find_player_data(layout, &candidates);
    if data.is_none() {
        if let Some(uuid) = &premium.uuid {
            data = find_player_data(layout, std::slice::from_ref(uuid));
        }
    }
    let server_uuid = data
        .as_ref()
        .map(|d| d.uuid.clone())
        .or_else(|| uuid_hint.map(dashed))
        .unwrap_or_else(|| offline_uuid(name));
    let skin = skin_for(user_data, name, premium.uuid.as_deref(), &server_uuid);
    let empty = NbtCompound::new();
    let root = data.as_ref().map(|d| &d.root).unwrap_or(&empty);
    let inv = inventory_from(root);
    Ok(json!({
        "name": name,
        "uuid": server_uuid,
        "premium": premium.premium,
        "premiumUuid": premium.uuid,
        "skin": skin,
        "xpLevel": get_num(root, "XpLevel") as i64,
        "xpTotal": get_num(root, "XpTotal") as i64,
        "health": get_num(root, "Health"),
        "food": get_num(root, "foodLevel") as i64,
        "dimension": normalize_dimension(&get_str(root, "Dimension")),
        "savedAt": data.as_ref().map(|d| d.saved_at),
        "inventory": inv["inventory"],
        "armor": inv["armor"],
        "offhand": inv["offhand"],
        "enderItems": inv["enderItems"],
        "selectedSlot": inv["selectedSlot"]
    }))
}

fn assets_tag(version: &str) -> &str {
    if Regex::new(r"^\d+\.\d+(?:\.\d+)?$")
        .map(|re| re.is_match(version))
        .unwrap_or(false)
    {
        version
    } else {
        "master"
    }
}

enum IconResult {
    Url(String),
    /// 明确不存在（含原版资产里没有的模组物品）
    Missing,
    /// 网络错误：不缓存，允许重试
    Failed,
}

fn fetch_icon(
    tag: &str,
    id: &str,
    cache_dir: &Path,
    mc_version: &str,
    mods_dir: Option<&Path>,
) -> IconResult {
    let safe: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .collect();
    if safe.is_empty() || safe.contains("..") {
        return IconResult::Missing;
    }
    // 模组命名空间会带 ':'，换成 '-' 并补短哈希，避免不同命名空间撞文件
    let cache_stem = if id.contains(':') {
        let hash: String = Sha1::digest(id.as_bytes())
            .iter()
            .take(4)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("{safe}-{hash}")
    } else {
        safe.clone()
    };
    let cache_key = format!("{tag}:{id}");
    {
        let cache = icon_memory().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(hit) = cache.get(&cache_key) {
            return match hit {
                Some(url) => IconResult::Url(url.clone()),
                None => IconResult::Missing,
            };
        }
    }
    let png_path = cache_dir.join(format!("{cache_stem}.png"));
    let miss_path = cache_dir.join(format!("{cache_stem}.miss"));
    if let Ok(meta) = fs::metadata(&png_path) {
        if now_ms().saturating_sub(util::mtime_ms(&meta)) < IMAGE_TTL {
            if let Ok(bytes) = fs::read(&png_path) {
                let url = data_url(&bytes);
                icon_memory()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(cache_key, Some(url.clone()));
                return IconResult::Url(url);
            }
        }
    }
    if let Ok(meta) = fs::metadata(&miss_path) {
        // 模组物品不读旧 miss：加了模组之后应该能重新找到
        if !id.contains(':') && now_ms().saturating_sub(util::mtime_ms(&meta)) < ICON_MISS_TTL {
            icon_memory()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(cache_key, None);
            return IconResult::Missing;
        }
    }

    let _ = fs::create_dir_all(cache_dir);
    if let Some(bytes) = crate::item_assets::lookup(mc_version, mods_dir, id) {
        let _ = fs::write(&png_path, &bytes);
        let _ = fs::remove_file(&miss_path);
        let url = data_url(&bytes);
        icon_memory()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(cache_key, Some(url.clone()));
        return IconResult::Url(url);
    }
    // 模组物品只认本地资源，不再去原版 CDN 碰运气
    if id.contains(':') {
        // 不写 miss、不缓存 None：重新打开面板或补上模组后还能重试
        return IconResult::Missing;
    }

    let base = format!(
        "https://cdn.jsdelivr.net/gh/InventivetalentDev/minecraft-assets@{tag}/assets/minecraft/textures"
    );
    let mut urls = Vec::new();
    match safe.as_str() {
        "shield" => urls.push(format!("{base}/entity/shield_base.png")),
        "ender_chest" => urls.push(format!("{base}/entity/chest/ender.png")),
        "chest" | "trapped_chest" => urls.push(format!("{base}/entity/chest/normal.png")),
        "crossbow" => urls.push(format!("{base}/item/crossbow_standby.png")),
        "clock" => urls.push(format!("{base}/item/clock_00.png")),
        "compass" => urls.push(format!("{base}/item/compass_00.png")),
        "recovery_compass" => urls.push(format!("{base}/item/recovery_compass_00.png")),
        "enchanted_golden_apple" => urls.push(format!("{base}/item/golden_apple.png")),
        _ => {}
    }
    if safe.ends_with("_banner") {
        urls.push(format!("{base}/entity/banner_base.png"));
    }
    urls.extend([
        format!("{base}/item/{safe}.png"),
        format!("{base}/block/{safe}.png"),
        format!("{base}/block/{safe}_side.png"),
        format!("{base}/block/{safe}_top.png"),
        format!("{base}/block/{safe}_front.png"),
    ]);
    match fetch_png(&urls, Duration::from_secs(3)) {
        PngFetch::Found(bytes) => {
            let _ = fs::write(&png_path, &bytes);
            let _ = fs::remove_file(&miss_path);
            let url = data_url(&bytes);
            icon_memory()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(cache_key, Some(url.clone()));
            IconResult::Url(url)
        }
        PngFetch::Missing => {
            let _ = fs::write(&miss_path, b"");
            icon_memory()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(cache_key, None);
            IconResult::Missing
        }
        // 断网 / 超时：不写 miss、不缓存，渲染层 60 秒后重试
        PngFetch::Failed => IconResult::Failed,
    }
}

pub fn get_item_icons(
    mc_version: &str,
    ids: &[String],
    user_data: &Path,
    mods_dir: Option<&Path>,
) -> Value {
    let tag = assets_tag(mc_version).to_string();
    let cache_dir = user_data.join("itemicons").join(&tag);
    let unique: Vec<String> = ids
        .iter()
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 80
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | ':'))
        })
        .take(MAX_ITEM_ICONS)
        .cloned()
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();

    let results: Vec<(String, IconResult)> = unique
        .par_iter()
        .map(|id| (id.clone(), fetch_icon(&tag, id, &cache_dir, mc_version, mods_dir)))
        .collect();
    let mut out = Map::new();
    for (id, result) in results {
        match result {
            IconResult::Url(url) => out.insert(id, Value::String(url)),
            IconResult::Missing => out.insert(id, Value::Null),
            // 临时失败不返回 key，前端据此判断「值得重试」
            IconResult::Failed => continue,
        };
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_uuid_is_version_3() {
        let uuid = offline_uuid("Steve");
        assert_eq!(&uuid[14..15], "3");
        assert_eq!(uuid.len(), 36);
    }

    #[test]
    fn dashes_and_normalizes_uuids() {
        assert_eq!(
            dashed("069a79f444e94726a5befca90e38aaf5"),
            "069a79f4-44e9-4726-a5be-fca90e38aaf5"
        );
    }
}
