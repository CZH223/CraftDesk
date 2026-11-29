//! Map info, region tiles and height lookup.
//!
//! This is a synchronous, in-memory-cached adaptation of the Electron version.
//! The expensive region parsing still happens in `worldmap`; the cache avoids
//! reparsing the same region on every pan.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::{json, Value};

use crate::layout;
use crate::model::ServerConfig;
use crate::worldmap::{self, REGION_PX};

fn info_cache() -> &'static Mutex<HashMap<String, (Instant, Value)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Value)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn height_cache() -> &'static Mutex<HashMap<String, (Instant, Vec<u16>)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Vec<u16>)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn tile_cache() -> &'static Mutex<HashMap<String, (Instant, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn data_url(png: &[u8]) -> String {
    format!("data:image/png;base64,{}", BASE64.encode(png))
}

fn remember_heights(key: String, heights: Vec<u16>) {
    let mut cache = height_cache().lock().unwrap_or_else(|p| p.into_inner());
    cache.remove(&key);
    cache.insert(key, (Instant::now(), heights));
    while cache.len() > 8 {
        let oldest = cache
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(key, _)| key.clone());
        match oldest {
            Some(key) => {
                cache.remove(&key);
            }
            None => break,
        }
    }
}

fn remember_tile(key: String, url: String) {
    let mut cache = tile_cache().lock().unwrap_or_else(|p| p.into_inner());
    cache.remove(&key);
    cache.insert(key, (Instant::now(), url));
    while cache.len() > 96 {
        let oldest = cache
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(key, _)| key.clone());
        match oldest {
            Some(key) => {
                cache.remove(&key);
            }
            None => break,
        }
    }
}

pub fn get_map_info(cfg: &ServerConfig) -> Value {
    {
        let cache = info_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, info)) = cache.get(&cfg.id) {
            if at.elapsed() < Duration::from_secs(5) {
                return info.clone();
            }
        }
    }
    let layout = layout::resolve_layout(cfg);
    let info = worldmap::inspect_world(&layout.core, &layout.server_properties);
    info_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(cfg.id.clone(), (Instant::now(), info.clone()));
    info
}

fn dimension<'a>(info: &'a Value, dim_id: &str) -> Option<&'a Value> {
    info.get("dimensions")?
        .as_array()?
        .iter()
        .find(|dim| dim.get("id").and_then(Value::as_str) == Some(dim_id))
}

fn region_path(dim: &Value, rx: i64, rz: i64) -> Option<std::path::PathBuf> {
    let dir = dim.get("regionDir").and_then(Value::as_str)?;
    let path = Path::new(dir).join(format!("r.{rx}.{rz}.mca"));
    path.exists().then_some(path)
}

pub fn get_tile(cfg: &ServerConfig, dim_id: &str, rx: i64, rz: i64, step: u32) -> Result<Value, String> {
    let info = get_map_info(cfg);
    let dim = dimension(&info, dim_id).ok_or_else(|| "这个维度没有区块数据".to_string())?;
    let path = region_path(dim, rx, rz).ok_or_else(|| "这个区域还没有生成".to_string())?;
    let step = step.clamp(1, 64);
    let key = format!("{}:{}:{}:{}", cfg.id, dim_id, rx, rz);
    let cache_key = format!("{key}:{step}");
    {
        let mut cache = tile_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, url)) = cache.get_mut(&cache_key) {
            *at = Instant::now();
            return Ok(json!({
                "png": url,
                "ms": 0,
                "cached": true,
                "explored": 0,
                "step": step,
                "size": (REGION_PX as u32 + step - 1) / step
            }));
        }
    }
    let started = Instant::now();
    let render = worldmap::render_region_file(&path, step).map_err(|err| format!("渲染地图失败: {err}"))?;
    let url = data_url(&render.png);
    remember_tile(cache_key, url.clone());
    remember_heights(
        format!("{}:{}", cfg.id, path.to_string_lossy()),
        render.heights,
    );
    Ok(json!({
        "png": url,
        "ms": started.elapsed().as_millis() as u64,
        "cached": false,
        "explored": render.explored,
        "step": step,
        "size": (REGION_PX as u32 + step - 1) / step
    }))
}

pub fn get_height(cfg: &ServerConfig, dim_id: &str, x: i64, z: i64) -> Option<i64> {
    let info = get_map_info(cfg);
    let dim = dimension(&info, dim_id)?;
    let rx = x.div_euclid(REGION_PX as i64);
    let rz = z.div_euclid(REGION_PX as i64);
    let path = region_path(dim, rx, rz)?;
    // 带上服务器 id，清理时只失效这一台服务器的数据
    let key = format!("{}:{}", cfg.id, path.to_string_lossy());
    let lx = x.rem_euclid(REGION_PX as i64) as usize;
    let lz = z.rem_euclid(REGION_PX as i64) as usize;
    let value = {
        let mut cache = height_cache().lock().unwrap_or_else(|p| p.into_inner());
        if !cache.contains_key(&key) {
            let render = worldmap::render_region_file(&path, 1).ok()?;
            cache.insert(key.clone(), (Instant::now(), render.heights));
            while cache.len() > 8 {
                let oldest = cache
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(key, _)| key.clone());
                match oldest {
                    Some(oldest) => {
                        cache.remove(&oldest);
                    }
                    None => break,
                }
            }
        }
        let (at, heights) = cache.get_mut(&key)?;
        *at = Instant::now();
        *heights.get(lz * REGION_PX + lx)?
    };
    (value != 0).then_some(value as i64 - 128)
}

pub fn clear(id: &str) {
    info_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(id);
    height_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retain(|key, _| !key.starts_with(&format!("{id}:")));
    tile_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .retain(|key, _| !key.starts_with(&format!("{id}:")));
}
