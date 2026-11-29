//! 本地物品贴图查找：服务端 mods 里的 jar + 本机 Minecraft 资源。
//!
//! 原实现为每个物品逐个请求 CDN：断网或 CDN 慢时，一个潜影盒的 27 格
//! 要等好几秒；模组物品则完全找不到。这里先查本地，找不到才让调用方回退。

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;
use zip::ZipArchive;

use crate::util;

const MAX_PNG: usize = 2 * 1024 * 1024;
const PNG_HEAD: [u8; 4] = [0x89, 0x50, 0x4e, 0x47];

#[derive(Clone)]
struct Texture {
    jar: PathBuf,
    entry: String,
    rank: u8,
}

#[derive(Default)]
struct ModIndex {
    at: u64,
    /// "namespace:name" → 候选贴图（item / block 优先）
    by_name: HashMap<String, Vec<Texture>>,
    /// "namespace:item/name" → 贴图（去掉 .png）
    by_path: HashMap<String, Vec<Texture>>,
    /// "namespace:name" → item 模型 JSON
    models: HashMap<String, (PathBuf, String)>,
}

fn mod_cache() -> &'static Mutex<HashMap<String, Arc<ModIndex>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<ModIndex>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn dir_stamp(dir: &Path) -> u64 {
    fs::metadata(dir)
        .ok()
        .map(|meta| util::mtime_ms(&meta))
        .unwrap_or(0)
}

fn parse_asset_entry(name: &str) -> Option<(String, String, u8, bool)> {
    // assets/<ns>/textures/<...>.png 或 assets/<ns>/models/item/<name>.json
    let parts: Vec<&str> = name.split('/').collect();
    if parts.len() < 5 || parts[0] != "assets" {
        return None;
    }
    let ns = parts[1];
    if parts[2] == "textures" && name.ends_with(".png") {
        let rel = parts[3..].join("/");
        let stem = rel.rsplit('/').next()?.trim_end_matches(".png").to_string();
        let rank = if rel.starts_with("item/") {
            0
        } else if rel.starts_with("block/") {
            1
        } else {
            2
        };
        return Some((format!("{ns}:{stem}"), rel.trim_end_matches(".png").to_string(), rank, false));
    }
    if parts[2] == "models" && parts[3] == "item" && name.ends_with(".json") {
        let stem = parts.last()?.trim_end_matches(".json").to_string();
        return Some((format!("{ns}:{stem}"), String::new(), 0, true));
    }
    None
}

fn build_mod_index(dir: &Path) -> ModIndex {
    let mut index = ModIndex {
        at: dir_stamp(dir),
        ..Default::default()
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return index;
    };
    let mut jars: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("jar"))
                .unwrap_or(false)
        })
        .collect();
    jars.sort();

    for jar in jars {
        let Ok(file) = fs::File::open(&jar) else {
            continue;
        };
        let Ok(mut zip) = ZipArchive::new(file) else {
            continue;
        };
        for i in 0..zip.len() {
            let Ok(entry) = zip.by_index(i) else {
                continue;
            };
            let name = entry.name().to_string();
            let Some((id, path, rank, is_model)) = parse_asset_entry(&name) else {
                continue;
            };
            if is_model {
                index.models.insert(id, (jar.clone(), name));
                continue;
            }
            index.by_path.entry(format!("{}:{}", id.split(':').next().unwrap_or(""), path)).or_default().push(Texture {
                jar: jar.clone(),
                entry: name.clone(),
                rank,
            });
            index.by_name.entry(id).or_default().push(Texture {
                jar: jar.clone(),
                entry: name,
                rank,
            });
        }
    }
    for list in index.by_name.values_mut() {
        list.sort_by_key(|texture| texture.rank);
    }
    index
}

fn mod_index(dir: &Path) -> Arc<ModIndex> {
    let key = dir.to_string_lossy().to_string();
    let stamp = dir_stamp(dir);
    // 持锁构建，避免多个图标线程同时扫描几十个 jar
    let mut cache = mod_cache().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(index) = cache.get(&key) {
        if index.at == stamp {
            return index.clone();
        }
    }
    let index = Arc::new(build_mod_index(dir));
    cache.insert(key, index.clone());
    index
}

fn read_zip_entry(jar: &Path, entry: &str) -> Option<Vec<u8>> {
    let file = fs::File::open(jar).ok()?;
    let mut zip = ZipArchive::new(file).ok()?;
    let mut file = zip.by_name(entry).ok()?;
    let mut bytes = Vec::with_capacity(file.size().min(MAX_PNG as u64) as usize);
    file.by_ref()
        .take(MAX_PNG as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_PNG).then_some(bytes)
}

fn read_zip_png(jar: &Path, entry: &str) -> Option<Vec<u8>> {
    let bytes = read_zip_entry(jar, entry)?;
    bytes.starts_with(&PNG_HEAD).then_some(bytes)
}

fn texture_from_ref(index: &ModIndex, model_ns: &str, value: &str) -> Option<Vec<u8>> {
    let (ns, path) = value.split_once(':').unwrap_or((model_ns, value));
    let key = format!("{ns}:{path}");
    for texture in index.by_path.get(&key).into_iter().flatten() {
        if let Some(bytes) = read_zip_png(&texture.jar, &texture.entry) {
            return Some(bytes);
        }
    }
    if ns != "minecraft" {
        let fallback = format!("minecraft:{path}");
        for texture in index.by_path.get(&fallback).into_iter().flatten() {
            if let Some(bytes) = read_zip_png(&texture.jar, &texture.entry) {
                return Some(bytes);
            }
        }
    }
    None
}

fn model_texture(index: &ModIndex, ns: &str, name: &str, depth: u8) -> Option<Vec<u8>> {
    if depth > 3 {
        return None;
    }
    let (jar, entry) = index.models.get(&format!("{ns}:{name}"))?;
    let bytes = read_zip_entry(jar, entry)?;
    let model: Value = serde_json::from_slice(&bytes).ok()?;
    if let Some(textures) = model.get("textures").and_then(Value::as_object) {
        for key in ["layer0", "layer1", "texture", "particle", "all", "side"] {
            if let Some(value) = textures.get(key).and_then(Value::as_str) {
                if let Some(bytes) = texture_from_ref(index, ns, value) {
                    return Some(bytes);
                }
            }
        }
        for value in textures.values().filter_map(Value::as_str) {
            if let Some(bytes) = texture_from_ref(index, ns, value) {
                return Some(bytes);
            }
        }
    }
    let parent = model.get("parent").and_then(Value::as_str)?;
    let (parent_ns, parent_name) = parent.split_once(':').unwrap_or(("minecraft", parent));
    model_texture(index, parent_ns, parent_name, depth + 1)
}

fn mod_icon(index: &ModIndex, ns: &str, name: &str) -> Option<Vec<u8>> {
    if let Some(bytes) = model_texture(index, ns, name, 0) {
        return Some(bytes);
    }
    for texture in index.by_name.get(&format!("{ns}:{name}")).into_iter().flatten() {
        if let Some(bytes) = read_zip_png(&texture.jar, &texture.entry) {
            return Some(bytes);
        }
    }
    None
}

// ---------------------------------------------------------------- 本机资源

struct VanillaIndex {
    at: u64,
    objects: HashMap<String, String>,
    root: PathBuf,
}

fn vanilla_cache() -> &'static Mutex<HashMap<String, Arc<VanillaIndex>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<VanillaIndex>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn minecraft_root() -> Option<PathBuf> {
    for key in ["APPDATA", "USERPROFILE", "HOME"] {
        if let Some(base) = std::env::var_os(key) {
            let root = PathBuf::from(base).join(".minecraft");
            if root.join("assets").is_dir() || root.join("versions").is_dir() {
                return Some(root);
            }
        }
    }
    None
}

fn index_path_for(root: &Path, version: &str) -> Option<PathBuf> {
    let direct = root.join("assets").join("indexes").join(format!("{version}.json"));
    if direct.is_file() {
        return Some(direct);
    }
    let version_json = root.join("versions").join(version).join(format!("{version}.json"));
    if let Ok(bytes) = fs::read(&version_json) {
        if let Ok(json) = serde_json::from_slice::<Value>(&bytes) {
            if let Some(id) = json
                .get("assetIndex")
                .and_then(|v| v.get("id"))
                .and_then(Value::as_str)
            {
                let path = root.join("assets").join("indexes").join(format!("{id}.json"));
                if path.is_file() {
                    return Some(path);
                }
            }
        }
    }
    let dir = root.join("assets").join("indexes");
    let mut candidates = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|e| e.to_str()) == Some("json")
                && path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|stem| stem.starts_with(version))
                    .unwrap_or(false)
        })
        .collect::<Vec<_>>();
    candidates.sort();
    candidates.pop()
}

fn vanilla_index(version: &str) -> Option<Arc<VanillaIndex>> {
    let root = minecraft_root()?;
    let path = index_path_for(&root, version)?;
    let key = path.to_string_lossy().to_string();
    let stamp = dir_stamp(&path);
    let mut cache = vanilla_cache().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(index) = cache.get(&key) {
        if index.at == stamp {
            return Some(index.clone());
        }
    }
    let bytes = fs::read(&path).ok()?;
    let json: Value = serde_json::from_slice(&bytes).ok()?;
    let mut objects = HashMap::new();
    if let Some(map) = json.get("objects").and_then(Value::as_object) {
        for (name, item) in map {
            if !name.starts_with("minecraft/textures/") {
                continue;
            }
            if let Some(hash) = item.get("hash").and_then(Value::as_str) {
                objects.insert(name.clone(), hash.to_string());
            }
        }
    }
    let index = Arc::new(VanillaIndex {
        at: stamp,
        objects,
        root,
    });
    cache.insert(key, index.clone());
    Some(index)
}

fn client_jar(root: &Path, version: &str) -> Option<PathBuf> {
    let jar = root.join("versions").join(version).join(format!("{version}.jar"));
    jar.is_file().then_some(jar)
}

fn vanilla_texture(version: &str, name: &str) -> Option<Vec<u8>> {
    let index = vanilla_index(version);
    let root = index.as_ref().map(|i| i.root.clone()).or_else(minecraft_root)?;
    let candidates = [
        format!("minecraft/textures/item/{name}.png"),
        format!("minecraft/textures/block/{name}.png"),
        format!("minecraft/textures/block/{name}_top.png"),
        format!("minecraft/textures/block/{name}_side.png"),
        format!("minecraft/textures/block/{name}_front.png"),
    ];
    if let Some(index) = &index {
        for candidate in &candidates {
            if let Some(hash) = index.objects.get(candidate) {
                let object = index
                    .root
                    .join("assets")
                    .join("objects")
                    .join(&hash[..2.min(hash.len())])
                    .join(hash);
                if let Ok(bytes) = fs::read(object) {
                    if bytes.starts_with(&PNG_HEAD) && bytes.len() <= MAX_PNG {
                        return Some(bytes);
                    }
                }
            }
        }
    }
    // 只有客户端 jar、没有 objects 时直接从 jar 里取
    if let Some(jar) = client_jar(&root, version) {
        for candidate in &candidates {
            if let Some(bytes) = read_zip_png(&jar, &format!("assets/{candidate}")) {
                return Some(bytes);
            }
        }
    }
    None
}

/// 按优先级查本地贴图：模组 jar → 本机 Minecraft 资源。
pub fn lookup(version: &str, mods_dir: Option<&Path>, id: &str) -> Option<Vec<u8>> {
    let (ns, name) = id.split_once(':').unwrap_or(("minecraft", id));
    if name.is_empty() || name.contains("..") {
        return None;
    }
    if ns != "minecraft" {
        let dir = mods_dir?;
        let index = mod_index(dir);
        return mod_icon(&index, ns, name);
    }
    vanilla_texture(version, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn reads_mod_texture_and_model() {
        let dir = std::env::temp_dir().join(format!("craftdesk-item-assets-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("testmod.jar");
        {
            let mut zip = zip::ZipWriter::new(fs::File::create(&jar).unwrap());
            let png: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
            zip.start_file("assets/testmod/textures/item/widget.png", SimpleFileOptions::default())
                .unwrap();
            zip.write_all(png).unwrap();
            zip.start_file("assets/testmod/models/item/widget.json", SimpleFileOptions::default())
                .unwrap();
            zip.write_all(br#"{"parent":"item/generated","textures":{"layer0":"testmod:item/widget"}}"#)
                .unwrap();
            zip.finish().unwrap();
        }
        let bytes = lookup("1.21.4", Some(&dir), "testmod:widget").expect("mod icon");
        assert!(bytes.starts_with(&PNG_HEAD));
        assert!(lookup("1.21.4", Some(&dir), "testmod:missing").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_asset_paths() {
        let texture = parse_asset_entry("assets/create/textures/item/brass_ingot.png").unwrap();
        assert_eq!(texture.0, "create:brass_ingot");
        assert_eq!(texture.2, 0);
        assert!(!texture.3);
        let model = parse_asset_entry("assets/create/models/item/brass_ingot.json").unwrap();
        assert_eq!(model.0, "create:brass_ingot");
        assert!(model.3);
        assert!(parse_asset_entry("assets/create/textures/gui/widgets.png").is_some());
        assert!(parse_asset_entry("data/create/foo.png").is_none());
    }
}
