//! World-map rendering from region files, ported from `src/main/worldmap.ts`.
//!
//! Each region always renders to 512×512 pixels (one pixel per block). The
//! renderer picks the topmost non-air block per column, colours it from a
//! terrain palette, and hillshades the result from a smoothed height map.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::{GzDecoder, ZlibDecoder};
use serde_json::{json, Value};

use crate::nbt::{
    nbt_array, nbt_compound, nbt_number, parse_chunk_nbt, parse_nbt, unpack_longs, ChunkNbt,
    ChunkSectionNbt, NbtValue,
};
use crate::png::encode_png;

pub const REGION_PX: usize = 512;
const HEIGHT_BIAS: i32 = 128;

pub type Rgb = [u8; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapBounds {
    pub min_x: i64,
    pub max_x: i64,
    pub min_z: i64,
    pub max_z: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionRef {
    pub rx: i32,
    pub rz: i32,
}

struct DimensionDef {
    id: &'static str,
    label: &'static str,
    /// Candidates in priority order. 26.x uses dimensions/<ns>/<dim>/region.
    rels: &'static [&'static [&'static str]],
}

const DIMENSIONS: &[DimensionDef] = &[
    DimensionDef {
        id: "overworld",
        label: "主世界",
        rels: &[
            &["dimensions", "minecraft", "overworld", "region"],
            &["region"],
        ],
    },
    DimensionDef {
        id: "nether",
        label: "下界",
        rels: &[
            &["dimensions", "minecraft", "the_nether", "region"],
            &["DIM-1", "region"],
            &["world_nether", "region"],
        ],
    },
    DimensionDef {
        id: "end",
        label: "末地",
        rels: &[
            &["dimensions", "minecraft", "the_end", "region"],
            &["DIM1", "region"],
            &["world_the_end", "region"],
        ],
    },
];

fn join_rel(world_dir: &Path, rel: &[&str]) -> PathBuf {
    let mut path = world_dir.to_path_buf();
    for part in rel {
        path.push(part);
    }
    path
}

fn parse_signed_digits(text: &str) -> Option<i32> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<i32>().ok()
}

/// Match `^r\.(-?\d+)\.(-?\d+)\.mca$` case-insensitively without regex setup.
fn parse_region_name(name: &str) -> Option<(i32, i32)> {
    let rest = match name.strip_prefix('r').or_else(|| name.strip_prefix('R')) {
        Some(rest) => rest,
        None => return None,
    };
    let rest = rest.strip_prefix('.')?;
    let dot = rest.find('.')?;
    let rx = parse_signed_digits(&rest[..dot])?;
    let rest = &rest[dot + 1..];
    let dot = rest.find('.')?;
    let rz = parse_signed_digits(&rest[..dot])?;
    let ext = &rest[dot + 1..];
    if !ext.eq_ignore_ascii_case("mca") {
        return None;
    }
    Some((rx, rz))
}

fn scan_region_dir(dir: &Path) -> Vec<RegionRef> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some((rx, rz)) = parse_region_name(&name) {
            out.push(RegionRef { rx, rz });
        }
    }
    out.sort_by(|a, b| a.rz.cmp(&b.rz).then(a.rx.cmp(&b.rx)));
    out
}

fn overall_bounds(regions: &[RegionRef]) -> MapBounds {
    let mut min_rx = i64::MAX;
    let mut max_rx = i64::MIN;
    let mut min_rz = i64::MAX;
    let mut max_rz = i64::MIN;
    for r in regions {
        let (rx, rz) = (r.rx as i64, r.rz as i64);
        min_rx = min_rx.min(rx);
        max_rx = max_rx.max(rx);
        min_rz = min_rz.min(rz);
        max_rz = max_rz.max(rz);
    }
    MapBounds {
        min_x: min_rx * REGION_PX as i64,
        max_x: (max_rx + 1) * REGION_PX as i64 - 1,
        min_z: min_rz * REGION_PX as i64,
        max_z: (max_rz + 1) * REGION_PX as i64 - 1,
    }
}

/// Largest 8-connected region cluster (ties keep the first one).
fn largest_cluster_bounds(regions: &[RegionRef]) -> Option<MapBounds> {
    if regions.is_empty() {
        return None;
    }
    let set: HashSet<(i64, i64)> = regions.iter().map(|r| (r.rx as i64, r.rz as i64)).collect();
    let mut seen: HashSet<(i64, i64)> = HashSet::new();
    let mut best_len = 0usize;
    let mut best_bounds = None;

    for start in regions {
        let start_key = (start.rx as i64, start.rz as i64);
        if seen.contains(&start_key) {
            continue;
        }
        let mut stack = vec![start_key];
        seen.insert(start_key);
        let mut len = 0usize;
        let mut min_rx = i64::MAX;
        let mut max_rx = i64::MIN;
        let mut min_rz = i64::MAX;
        let mut max_rz = i64::MIN;

        while let Some((rx, rz)) = stack.pop() {
            len += 1;
            min_rx = min_rx.min(rx);
            max_rx = max_rx.max(rx);
            min_rz = min_rz.min(rz);
            max_rz = max_rz.max(rz);
            for dx in -1i64..=1 {
                for dz in -1i64..=1 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let key = (rx + dx, rz + dz);
                    if !set.contains(&key) || seen.contains(&key) {
                        continue;
                    }
                    seen.insert(key);
                    stack.push(key);
                }
            }
        }

        if len > best_len {
            best_len = len;
            best_bounds = Some(MapBounds {
                min_x: min_rx * REGION_PX as i64,
                max_x: (max_rx + 1) * REGION_PX as i64 - 1,
                min_z: min_rz * REGION_PX as i64,
                max_z: (max_rz + 1) * REGION_PX as i64 - 1,
            });
        }
    }
    best_bounds
}

fn read_gzip_file(path: &Path) -> Option<Vec<u8>> {
    let raw = fs::read(path).ok()?;
    let mut decoder = GzDecoder::new(&raw[..]);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).ok()?;
    Some(out)
}

/// Spawn point from level.dat: old `SpawnX`/`SpawnZ`, or 26.x `spawn.pos`.
fn read_spawn(world_dir: &Path) -> Option<(f64, f64)> {
    let raw = read_gzip_file(&world_dir.join("level.dat"))?;
    let root = parse_nbt(&raw).ok()?;
    let empty = NbtValue::Compound(Default::default());
    let data = nbt_compound(root.get("Data").unwrap_or(&empty));

    let old_x = data.get("SpawnX").map(nbt_number).unwrap_or(f64::NAN);
    let old_z = data.get("SpawnZ").map(nbt_number).unwrap_or(f64::NAN);
    if old_x.is_finite() && old_z.is_finite() {
        return Some((old_x, old_z));
    }

    let spawn = nbt_compound(data.get("spawn").unwrap_or(&empty));
    let pos = nbt_array(spawn.get("pos").unwrap_or(&empty));
    let x = pos.first().map(nbt_number).unwrap_or(f64::NAN);
    let z = pos.get(2).map(nbt_number).unwrap_or(f64::NAN);
    if x.is_finite() && z.is_finite() {
        return Some((x, z));
    }
    None
}

fn json_num(value: f64) -> Value {
    if !value.is_finite() {
        return Value::Null;
    }
    if value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// First `level-name` in server.properties, using the same trimming rules as
/// the properties parser (comments/blank lines skipped, value not trimmed).
fn read_level_name(path: &Path) -> Option<String> {
    let raw = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&raw);
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
            continue;
        }
        let (key, value) = match trimmed.find('=') {
            Some(eq) => (trimmed[..eq].trim(), trimmed[eq + 1..].to_string()),
            None => (trimmed, String::new()),
        };
        if key == "level-name" {
            return Some(value);
        }
    }
    None
}

/// Locate the world and its dimensions. Directory scan only; no chunk parsing.
pub fn inspect_world(core: impl AsRef<Path>, properties_path: impl AsRef<Path>) -> Value {
    let mut level_name = "world".to_string();
    if let Some(value) = read_level_name(properties_path.as_ref()) {
        if !value.is_empty() {
            level_name = value;
        }
    }

    let core = core.as_ref();
    let mut world_dir = crate::util::safe_join(&core.to_string_lossy(), &level_name)
        .unwrap_or_else(|| core.join("world"));
    if !world_dir.exists() {
        world_dir = core.join("world");
    }

    let mut dimensions: Vec<Value> = Vec::new();
    for def in DIMENSIONS {
        let mut region_dir: Option<PathBuf> = None;
        let mut regions = Vec::new();
        for rel in def.rels {
            let candidate = join_rel(&world_dir, rel);
            let found = scan_region_dir(&candidate);
            if !found.is_empty() {
                region_dir = Some(candidate);
                regions = found;
                break;
            }
        }
        if regions.is_empty() {
            continue;
        }

        let overall = overall_bounds(&regions);
        let core_bounds = largest_cluster_bounds(&regions).unwrap_or(overall);
        let region_dir = region_dir.unwrap_or_default();
        dimensions.push(json!({
            "id": def.id,
            "label": def.label,
            "regionDir": region_dir.to_string_lossy(),
            "regions": regions.iter().map(|r| json!({"rx": r.rx, "rz": r.rz})).collect::<Vec<_>>(),
            "minX": overall.min_x,
            "maxX": overall.max_x,
            "minZ": overall.min_z,
            "maxZ": overall.max_z,
            "coreBounds": {
                "minX": core_bounds.min_x,
                "maxX": core_bounds.max_x,
                "minZ": core_bounds.min_z,
                "maxZ": core_bounds.max_z,
            },
        }));
    }

    let spawn = read_spawn(&world_dir);
    let spawn_json = match spawn {
        Some((x, z)) => json!({"x": json_num(x), "z": json_num(z)}),
        None => Value::Null,
    };
    json!({
        "exists": !dimensions.is_empty(),
        "worldDir": world_dir.to_string_lossy(),
        "levelName": level_name,
        "spawn": spawn_json,
        "dimensions": dimensions,
    })
}

// ---------------------------------------------------------------- colours

type ColorF = [f64; 3];

fn block_color(name: &str) -> Option<ColorF> {
    Some(match name {
        "grass_block" => [116.0, 164.0, 78.0],
        "dirt" => [134.0, 96.0, 67.0],
        "coarse_dirt" => [119.0, 85.0, 59.0],
        "rooted_dirt" => [124.0, 89.0, 62.0],
        "podzol" => [91.0, 62.0, 38.0],
        "mycelium" => [111.0, 98.0, 101.0],
        "farmland" => [104.0, 74.0, 43.0],
        "dirt_path" => [148.0, 124.0, 82.0],
        "moss_block" => [90.0, 125.0, 53.0],
        "mud" => [60.0, 56.0, 55.0],
        "clay" => [160.0, 166.0, 182.0],
        "gravel" => [139.0, 134.0, 126.0],
        "sand" => [219.0, 211.0, 160.0],
        "suspicious_sand" => [213.0, 204.0, 154.0],
        "red_sand" => [190.0, 102.0, 33.0],
        "sandstone" => [216.0, 203.0, 155.0],
        "stone" => [136.0, 136.0, 136.0],
        "smooth_stone" => [158.0, 158.0, 158.0],
        "cobblestone" => [122.0, 122.0, 122.0],
        "mossy_cobblestone" => [104.0, 120.0, 86.0],
        "deepslate" => [80.0, 80.0, 84.0],
        "cobbled_deepslate" => [88.0, 88.0, 92.0],
        "tuff" => [108.0, 109.0, 102.0],
        "calcite" => [223.0, 224.0, 220.0],
        "dripstone_block" => [134.0, 107.0, 92.0],
        "andesite" => [136.0, 136.0, 136.0],
        "diorite" => [188.0, 188.0, 190.0],
        "granite" => [154.0, 110.0, 92.0],
        "bedrock" => [85.0, 85.0, 85.0],
        "obsidian" => [35.0, 30.0, 48.0],
        "crying_obsidian" => [45.0, 27.0, 80.0],
        "netherrack" => [111.0, 54.0, 52.0],
        "nether_bricks" => [44.0, 22.0, 26.0],
        "soul_sand" => [82.0, 62.0, 50.0],
        "soul_soil" => [75.0, 57.0, 46.0],
        "basalt" => [73.0, 72.0, 77.0],
        "blackstone" => [42.0, 36.0, 40.0],
        "end_stone" => [219.0, 222.0, 158.0],
        "purpur_block" => [169.0, 125.0, 169.0],
        "obsidian_pillar" => [46.0, 40.0, 63.0],
        "snow" => [242.0, 247.0, 247.0],
        "snow_block" => [242.0, 247.0, 247.0],
        "powder_snow" => [238.0, 244.0, 246.0],
        "ice" => [155.0, 197.0, 235.0],
        "packed_ice" => [141.0, 180.0, 220.0],
        "blue_ice" => [116.0, 167.0, 226.0],
        "frosted_ice" => [160.0, 196.0, 230.0],
        "water" => [56.0, 108.0, 208.0],
        "lava" => [226.0, 96.0, 28.0],
        "magma_block" => [142.0, 60.0, 30.0],
        "oak_leaves" => [58.0, 94.0, 45.0],
        "birch_leaves" => [94.0, 128.0, 64.0],
        "spruce_leaves" => [48.0, 82.0, 54.0],
        "jungle_leaves" => [62.0, 120.0, 38.0],
        "acacia_leaves" => [104.0, 116.0, 46.0],
        "dark_oak_leaves" => [48.0, 78.0, 36.0],
        "mangrove_leaves" => [70.0, 108.0, 50.0],
        "cherry_leaves" => [206.0, 150.0, 186.0],
        "azalea_leaves" => [84.0, 120.0, 58.0],
        "oak_log" => [110.0, 86.0, 52.0],
        "birch_log" => [200.0, 196.0, 180.0],
        "spruce_log" => [78.0, 58.0, 38.0],
        "jungle_log" => [100.0, 80.0, 48.0],
        "acacia_log" => [110.0, 90.0, 58.0],
        "dark_oak_log" => [66.0, 48.0, 30.0],
        "mossy_stone_bricks" => [110.0, 120.0, 94.0],
        "stone_bricks" => [122.0, 122.0, 122.0],
        "bricks" => [150.0, 96.0, 76.0],
        "terracotta" => [152.0, 94.0, 67.0],
        "white_terracotta" => [209.0, 178.0, 161.0],
        "orange_terracotta" => [161.0, 83.0, 37.0],
        "yellow_terracotta" => [186.0, 133.0, 35.0],
        "brown_terracotta" => [77.0, 51.0, 35.0],
        "red_terracotta" => [143.0, 61.0, 46.0],
        "light_gray_terracotta" => [135.0, 107.0, 98.0],
        "black_terracotta" => [37.0, 23.0, 16.0],
        "oak_planks" => [162.0, 130.0, 78.0],
        "spruce_planks" => [114.0, 84.0, 48.0],
        "birch_planks" => [196.0, 178.0, 123.0],
        "jungle_planks" => [160.0, 115.0, 80.0],
        "acacia_planks" => [168.0, 90.0, 50.0],
        "dark_oak_planks" => [66.0, 43.0, 20.0],
        "bookshelf" => [158.0, 126.0, 76.0],
        "crafting_table" => [124.0, 95.0, 60.0],
        "furnace" => [110.0, 110.0, 110.0],
        "glass" => [180.0, 210.0, 220.0],
        "white_wool" => [233.0, 236.0, 236.0],
        "orange_wool" => [240.0, 118.0, 19.0],
        "magenta_wool" => [189.0, 68.0, 179.0],
        "light_blue_wool" => [58.0, 175.0, 217.0],
        "yellow_wool" => [248.0, 198.0, 39.0],
        "lime_wool" => [112.0, 185.0, 25.0],
        "pink_wool" => [237.0, 141.0, 172.0],
        "gray_wool" => [62.0, 68.0, 71.0],
        "light_gray_wool" => [142.0, 142.0, 134.0],
        "cyan_wool" => [21.0, 137.0, 145.0],
        "purple_wool" => [121.0, 42.0, 172.0],
        "blue_wool" => [53.0, 57.0, 157.0],
        "brown_wool" => [114.0, 71.0, 40.0],
        "green_wool" => [84.0, 109.0, 27.0],
        "red_wool" => [161.0, 39.0, 34.0],
        "black_wool" => [20.0, 21.0, 25.0],
        "short_grass" => [108.0, 156.0, 70.0],
        "tall_grass" => [102.0, 150.0, 66.0],
        "fern" => [96.0, 144.0, 62.0],
        "large_fern" => [92.0, 138.0, 58.0],
        "dandelion" => [230.0, 214.0, 74.0],
        "poppy" => [214.0, 62.0, 52.0],
        "blue_orchid" => [74.0, 156.0, 209.0],
        "sunflower" => [232.0, 198.0, 62.0],
        "wheat" => [188.0, 170.0, 84.0],
        "hay_block" => [178.0, 150.0, 54.0],
        "pumpkin" => [198.0, 120.0, 24.0],
        "melon" => [108.0, 164.0, 36.0],
        "sugar_cane" => [146.0, 180.0, 92.0],
        "cactus" => [84.0, 132.0, 58.0],
        "bamboo" => [150.0, 180.0, 66.0],
        "lily_pad" => [56.0, 116.0, 50.0],
        "sea_pickle" => [110.0, 132.0, 66.0],
        "seagrass" => [64.0, 130.0, 70.0],
        "kelp" => [56.0, 112.0, 64.0],
        "coral_block" => [204.0, 90.0, 90.0],
        "sponge" => [202.0, 196.0, 84.0],
        "nether_portal" => [122.0, 42.0, 190.0],
        "beacon" => [120.0, 220.0, 220.0],
        "slime_block" => [112.0, 190.0, 92.0],
        _ => return None,
    })
}

fn dye_base(name: &str) -> Option<ColorF> {
    Some(match name {
        "white" => [233.0, 236.0, 236.0],
        "orange" => [240.0, 118.0, 19.0],
        "magenta" => [189.0, 68.0, 179.0],
        "light_blue" => [58.0, 175.0, 217.0],
        "yellow" => [248.0, 198.0, 39.0],
        "lime" => [112.0, 185.0, 25.0],
        "pink" => [237.0, 141.0, 172.0],
        "gray" => [62.0, 68.0, 71.0],
        "light_gray" => [142.0, 142.0, 134.0],
        "cyan" => [21.0, 137.0, 145.0],
        "purple" => [121.0, 42.0, 172.0],
        "blue" => [53.0, 57.0, 157.0],
        "brown" => [114.0, 71.0, 40.0],
        "green" => [84.0, 109.0, 27.0],
        "red" => [161.0, 39.0, 34.0],
        "black" => [20.0, 21.0, 25.0],
        _ => return None,
    })
}

const DYES: [&str; 16] = [
    "white",
    "orange",
    "magenta",
    "light_blue",
    "yellow",
    "lime",
    "pink",
    "light_gray",
    "gray",
    "cyan",
    "purple",
    "blue",
    "brown",
    "green",
    "red",
    "black",
];

fn scale_color(c: ColorF, f: f64) -> ColorF {
    // Clamp before the u8 conversion: white glass at 1.12× would overflow.
    [
        (c[0] * f).min(255.0),
        (c[1] * f).min(255.0),
        (c[2] * f).min(255.0),
    ]
}

fn dye_color(name: &str) -> Option<ColorF> {
    for dye in DYES {
        let Some(rest) = name.strip_prefix(dye) else {
            continue;
        };
        let Some(kind) = rest.strip_prefix('_') else {
            continue;
        };
        if kind.is_empty() {
            continue;
        }
        let base = dye_base(dye)?;
        return match kind {
            "concrete" | "wool" | "carpet" | "bed" | "shulker_box" => Some(base),
            "concrete_powder" => Some(scale_color(base, 1.08)),
            "terracotta" | "glazed_terracotta" => Some(scale_color(base, 0.78)),
            "stained_glass" | "stained_glass_pane" => Some(scale_color(base, 1.12)),
            "banner" | "candle" => Some(base),
            _ => None,
        };
    }
    None
}

fn hash2(x: i32, z: i32) -> u32 {
    // Mirrors JS (h * 31 + code) >>> 0 and Math.imul (low 32 bits).
    let mut h = (x as i64 * 374_761_393 + z as i64 * 668_265_263) as i32;
    let u = h as u32;
    h = ((u ^ (u >> 13)) as i32).wrapping_mul(1_274_126_177);
    let u = h as u32;
    u ^ (u >> 16)
}

fn fallback_color(name: &str) -> ColorF {
    let mut h: u32 = 0;
    for unit in name.encode_utf16() {
        h = h.wrapping_mul(31).wrapping_add(unit as u32);
    }
    let hue = (h % 360) as f64;
    let sat = 0.16 + ((h >> 8) % 14) as f64 / 100.0;
    let light = 0.36 + ((h >> 16) % 18) as f64 / 100.0;
    let c = (1.0 - (2.0 * light - 1.0).abs()) * sat;
    let x = c * (1.0 - (((hue / 60.0) % 2.0) - 1.0).abs());
    let m = light - c / 2.0;
    let (r, g, b) = if hue < 60.0 {
        (c, x, 0.0)
    } else if hue < 120.0 {
        (x, c, 0.0)
    } else if hue < 180.0 {
        (0.0, c, x)
    } else if hue < 240.0 {
        (0.0, x, c)
    } else if hue < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    [
        ((r + m) * 255.0).round(),
        ((g + m) * 255.0).round(),
        ((b + m) * 255.0).round(),
    ]
}

fn color_of(raw_name: &str, x: i32, z: i32) -> ColorF {
    let name = raw_name.strip_prefix("minecraft:").unwrap_or(raw_name);
    if let Some(exact) = block_color(name) {
        if name.ends_with("_leaves") || name == "short_grass" || name == "tall_grass" {
            let f = 0.94 + (hash2(x, z) % 13) as f64 / 100.0;
            return scale_color(exact, f);
        }
        return exact;
    }
    if name.ends_with("_leaves") {
        let base = [58.0, 94.0, 45.0];
        let f = 0.93 + (hash2(x, z) % 15) as f64 / 100.0;
        return scale_color(base, f);
    }
    if name.ends_with("_log") || name.ends_with("_wood") {
        return [104.0, 82.0, 52.0];
    }
    if name.ends_with("_planks") {
        return [162.0, 130.0, 78.0];
    }
    if let Some(dye) = dye_color(name) {
        return dye;
    }
    fallback_color(name)
}

fn is_air(name: &str) -> bool {
    matches!(
        name,
        "air" | "cave_air" | "void_air" | "light" | "barrier" | "structure_void" | "moving_piston"
    )
}

// ---------------------------------------------------------------- region parsing

/// Decode a section's 4096 block indices (YZX order).
///
/// `block_states` pack `floor(64 / bits)` values per long with zero padding —
/// not continuously. At 4 bits both schemes agree, which is why a small
/// palette test would pass even if this called the continuous unpacker.
pub fn decode_section_indices(palette_length: usize, data: &[i64], count: usize) -> Vec<u16> {
    if palette_length <= 1 || data.is_empty() {
        return vec![0u16; count];
    }
    let bits = ((usize::BITS - (palette_length - 1).leading_zeros()) as u32).max(4);
    unpack_longs(data, bits, count, false)
}

#[derive(Clone, Debug)]
struct ColumnSurface {
    name: String,
    y: i32,
    depth: u8,
}

fn surface_of_chunk(chunk: &ChunkNbt) -> Vec<Option<ColumnSurface>> {
    let mut sections: Vec<&ChunkSectionNbt> = chunk
        .sections
        .iter()
        .filter(|sec| !sec.palette.iter().all(|name| is_air(name)))
        .collect();
    sections.sort_by(|a, b| b.y.cmp(&a.y));

    let mut out: Vec<Option<ColumnSurface>> = vec![None; 256];
    let mut resolved = 0usize;

    // Heightmaps are 9-bit values, 7 per long (zero-padded), not continuous.
    let surface_hm = chunk
        .motion
        .as_ref()
        .map(|longs| unpack_longs(longs, 9, 256, false));
    let floor_hm = chunk
        .floor
        .as_ref()
        .map(|longs| unpack_longs(longs, 9, 256, false));

    for sec in sections {
        if resolved >= 256 {
            break;
        }
        let indices = decode_section_indices(sec.palette.len(), &sec.data, 4096);
        let base_y = sec.y * 16;
        for ly in (0..16usize).rev() {
            let y = base_y + ly as i32;
            for z in 0..16usize {
                let row = ly * 256 + z * 16;
                for x in 0..16usize {
                    let col = z * 16 + x;
                    if out[col].is_some() {
                        continue;
                    }
                    let idx = indices[row + x] as usize;
                    let name = sec.palette.get(idx).map(String::as_str).unwrap_or("air");
                    if is_air(name) {
                        continue;
                    }
                    let mut depth = 0u8;
                    if name == "water" {
                        // Heightmap values are "top block + 1"; the off-by-one
                        // does not change the perceived water depth.
                        let s = surface_hm
                            .as_ref()
                            .map(|hm| hm[col] as i32 - 1)
                            .unwrap_or(y);
                        let f = floor_hm
                            .as_ref()
                            .map(|hm| hm[col] as i32 - 1)
                            .unwrap_or(y - 1);
                        depth = (s - f).clamp(1, 64) as u8;
                    }
                    out[col] = Some(ColumnSurface {
                        name: name.to_string(),
                        y,
                        depth,
                    });
                    resolved += 1;
                }
            }
        }
    }
    out
}

fn downsample_side(step: u32) -> usize {
    let s = step.clamp(1, REGION_PX as u32) as usize;
    (REGION_PX + s - 1) / s
}

/// Box-average a 512×512 RGBA tile by `step`; transparent cells stay transparent.
pub fn downsample_region(rgba: &[u8], step: u32) -> Vec<u8> {
    let s = step.clamp(1, REGION_PX as u32) as usize;
    if s == 1 {
        return rgba.to_vec();
    }
    let size = (REGION_PX + s - 1) / s;
    let mut out = vec![0u8; size * size * 4];
    for sy in 0..size {
        for sx in 0..size {
            let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
            for dz in 0..s {
                let y = sy * s + dz;
                if y >= REGION_PX {
                    break;
                }
                for dx in 0..s {
                    let x = sx * s + dx;
                    if x >= REGION_PX {
                        break;
                    }
                    let i = (y * REGION_PX + x) * 4;
                    if i + 3 >= rgba.len() || rgba[i + 3] == 0 {
                        continue;
                    }
                    r += rgba[i] as u64;
                    g += rgba[i + 1] as u64;
                    b += rgba[i + 2] as u64;
                    n += 1;
                }
            }
            if n == 0 {
                continue;
            }
            let o = (sy * size + sx) * 4;
            out[o] = (r as f64 / n as f64).round() as u8;
            out[o + 1] = (g as f64 / n as f64).round() as u8;
            out[o + 2] = (b as f64 / n as f64).round() as u8;
            out[o + 3] = 255;
        }
    }
    out
}

fn read_region_location(buf: &[u8], index: usize) -> Option<u64> {
    if index + 3 > buf.len() {
        return None;
    }
    let value =
        ((buf[index] as u64) << 16) | ((buf[index + 1] as u64) << 8) | buf[index + 2] as u64;
    Some(value * 4096)
}

fn read_u32_be(buf: &[u8], offset: usize) -> Option<u32> {
    if offset.checked_add(4)? > buf.len() {
        return None;
    }
    Some(u32::from_be_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ]))
}

fn decompress_chunk(compression: u8, data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    match compression {
        1 => {
            GzDecoder::new(data).read_to_end(&mut out).ok()?;
        }
        2 => {
            ZlibDecoder::new(data).read_to_end(&mut out).ok()?;
        }
        3 => out.extend_from_slice(data),
        _ => return None, // LZ4 and other uncommon compressions
    }
    Some(out)
}

fn chunk_data_at(buf: &[u8], lx: usize, lz: usize) -> Option<ChunkNbt> {
    let loc_index = (lz * 32 + lx) * 4;
    let offset = usize::try_from(read_region_location(buf, loc_index)?).ok()?;
    if offset == 0 {
        return None;
    }
    if offset.checked_add(5)? > buf.len() {
        return None;
    }
    let length = read_u32_be(buf, offset)? as usize;
    if length < 2 {
        return None;
    }
    let end = offset.checked_add(4)?.checked_add(length)?;
    if end > buf.len() {
        return None;
    }
    let compression = buf[offset + 4];
    let data = &buf[offset + 5..end];
    let raw = decompress_chunk(compression, data)?;
    parse_chunk_nbt(&raw).ok()
}

fn smooth_heights(heights: &[u16]) -> Vec<u16> {
    let mut smooth = vec![0u16; REGION_PX * REGION_PX];
    for z in 0..REGION_PX {
        for x in 0..REGION_PX {
            let mut sum = 0u32;
            let mut n = 0u32;
            for dz in -1i32..=1 {
                let zz = z as i32 + dz;
                if !(0..REGION_PX as i32).contains(&zz) {
                    continue;
                }
                for dx in -1i32..=1 {
                    let xx = x as i32 + dx;
                    if !(0..REGION_PX as i32).contains(&xx) {
                        continue;
                    }
                    let v = heights[zz as usize * REGION_PX + xx as usize];
                    if v == 0 {
                        continue;
                    }
                    sum += v as u32;
                    n += 1;
                }
            }
            smooth[z * REGION_PX + x] = if n > 0 { (sum / n) as u16 } else { 0 };
        }
    }
    smooth
}

/// Average colour of a region, sampling 16 of the 1024 chunks.
pub fn region_average_from_buffer(buf: &[u8]) -> Option<Rgb> {
    if buf.len() < 8192 {
        return None;
    }
    let (mut r, mut g, mut b, mut n) = (0f64, 0f64, 0f64, 0u64);
    let step = 8;
    for lz in (0..32).step_by(step) {
        for lx in (0..32).step_by(step) {
            let Some(chunk) = chunk_data_at(buf, lx, lz) else {
                continue;
            };
            let cols = surface_of_chunk(&chunk);
            for i in 0..256 {
                let Some(surf) = cols[i].as_ref() else {
                    continue;
                };
                let c = color_of(
                    &surf.name,
                    (lx * 16 + (i & 15)) as i32,
                    (lz * 16 + (i >> 4)) as i32,
                );
                r += c[0];
                g += c[1];
                b += c[2];
                n += 1;
            }
        }
    }
    if n == 0 {
        return None;
    }
    Some([
        (r / n as f64).round() as u8,
        (g / n as f64).round() as u8,
        (b / n as f64).round() as u8,
    ])
}

#[derive(Clone, Debug)]
pub struct RenderResult {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub heights: Vec<u16>,
    pub explored: usize,
    pub chunks: usize,
    pub avg: Option<Rgb>,
}

/// Parse one region file and produce the (optionally downsampled) tile.
pub fn render_region_from_buffer(buf: &[u8], step: u32) -> RenderResult {
    let mut rgba = vec![0u8; REGION_PX * REGION_PX * 4];
    let mut heights = vec![0u16; REGION_PX * REGION_PX];
    let mut depths = vec![0u8; REGION_PX * REGION_PX];
    let mut explored = 0usize;
    let mut chunks = 0usize;
    let side = downsample_side(step) as u32;

    if buf.len() < 8192 {
        return RenderResult {
            rgba: if step > 1 {
                downsample_region(&rgba, step)
            } else {
                rgba
            },
            width: side,
            height: side,
            heights,
            explored,
            chunks,
            avg: None,
        };
    }

    for lz in 0..32 {
        for lx in 0..32 {
            let Some(chunk) = chunk_data_at(buf, lx, lz) else {
                continue;
            };
            chunks += 1;
            let cols = surface_of_chunk(&chunk);
            for z in 0..16 {
                for x in 0..16 {
                    let Some(surf) = cols[z * 16 + x].as_ref() else {
                        continue;
                    };
                    let px = lx * 16 + x;
                    let py = lz * 16 + z;
                    let i = py * REGION_PX + px;
                    heights[i] = (surf.y + HEIGHT_BIAS) as u16;
                    depths[i] = surf.depth.min(255);
                    let c = color_of(&surf.name, px as i32, py as i32);
                    rgba[i * 4] = c[0].min(255.0) as u8;
                    rgba[i * 4 + 1] = c[1].min(255.0) as u8;
                    rgba[i * 4 + 2] = c[2].min(255.0) as u8;
                    rgba[i * 4 + 3] = 255;
                    explored += 1;
                }
            }
        }
    }

    // Hillshade from a 3×3-smoothed height map (north-west light).
    let smooth = smooth_heights(&heights);
    for z in 0..REGION_PX {
        for x in 0..REGION_PX {
            let i = z * REGION_PX + x;
            if rgba[i * 4 + 3] == 0 {
                continue;
            }
            let h = heights[i] as f64;
            let xm = smooth[if x > 0 { i - 1 } else { i }] as f64;
            let xp = smooth[if x < REGION_PX - 1 { i + 1 } else { i }] as f64;
            let zm = smooth[if z > 0 { i - REGION_PX } else { i }] as f64;
            let zp = smooth[if z < REGION_PX - 1 { i + REGION_PX } else { i }] as f64;
            // 0 means "no data": do not let the edge pull the shade down.
            let gx = if xm != 0.0 && xp != 0.0 { xp - xm } else { 0.0 };
            let gz = if zm != 0.0 && zp != 0.0 { zp - zm } else { 0.0 };
            let mut shade = (1.0 - gx * 0.045 - gz * 0.045).max(0.68).min(1.32);

            let is_water = rgba[i * 4] == 56 && rgba[i * 4 + 1] == 108 && rgba[i * 4 + 2] == 208;
            if is_water {
                shade *= 1.0 - depths[i].min(24) as f64 * 0.018;
            }
            let high = (h - HEIGHT_BIAS as f64 - 64.0) * 0.0006;
            shade *= 1.0 + high.max(-0.06).min(0.08);

            rgba[i * 4] = (rgba[i * 4] as f64 * shade).max(0.0).min(255.0) as u8;
            rgba[i * 4 + 1] = (rgba[i * 4 + 1] as f64 * shade).max(0.0).min(255.0) as u8;
            rgba[i * 4 + 2] = (rgba[i * 4 + 2] as f64 * shade).max(0.0).min(255.0) as u8;
        }
    }

    let (mut ar, mut ag, mut ab, mut an) = (0u64, 0u64, 0u64, 0u64);
    for i in (0..rgba.len()).step_by(4) {
        if rgba[i + 3] == 0 {
            continue;
        }
        ar += rgba[i] as u64;
        ag += rgba[i + 1] as u64;
        ab += rgba[i + 2] as u64;
        an += 1;
    }
    let avg = if an > 0 {
        Some([
            (ar as f64 / an as f64).round() as u8,
            (ag as f64 / an as f64).round() as u8,
            (ab as f64 / an as f64).round() as u8,
        ])
    } else {
        None
    };

    let rgba = if step > 1 {
        downsample_region(&rgba, step)
    } else {
        rgba
    };
    RenderResult {
        rgba,
        width: side,
        height: side,
        heights,
        explored,
        chunks,
        avg,
    }
}

#[derive(Clone, Debug)]
pub struct RegionRender {
    pub png: Vec<u8>,
    pub heights: Vec<u16>,
    pub explored: usize,
    pub chunks: usize,
    pub avg: Option<Rgb>,
}

pub fn render_region_file(path: impl AsRef<Path>, step: u32) -> std::io::Result<RegionRender> {
    let buf = fs::read(path)?;
    let result = render_region_from_buffer(&buf, step);
    let d = step.max(1) as u64;
    let px = ((REGION_PX as u64 + d - 1) / d) as u32;
    Ok(RegionRender {
        png: encode_png(&result.rgba, px, px),
        heights: result.heights,
        explored: result.explored,
        chunks: result.chunks,
        avg: result.avg,
    })
}

#[derive(Clone, Debug)]
pub struct AllStepsRender {
    /// step → PNG, all four produced from a single parse.
    pub pngs: BTreeMap<u32, Vec<u8>>,
    pub heights: Vec<u16>,
    pub explored: usize,
    pub chunks: usize,
    pub avg: Option<Rgb>,
}

/// Parse a region once and emit the 1/2/3/4 downsample levels.
pub fn render_region_all_steps(buf: &[u8]) -> AllStepsRender {
    let base = render_region_from_buffer(buf, 1);
    let RenderResult {
        rgba,
        heights,
        explored,
        chunks,
        avg,
        ..
    } = base;
    let mut pngs = BTreeMap::new();
    pngs.insert(1u32, encode_png(&rgba, REGION_PX as u32, REGION_PX as u32));
    for step in 2u32..=4 {
        let scaled = downsample_region(&rgba, step);
        let px = ((REGION_PX as u32 + step - 1) / step) as u32;
        pngs.insert(step, encode_png(&scaled, px, px));
    }
    AllStepsRender {
        pngs,
        heights,
        explored,
        chunks,
        avg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::png::decode_png;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let mut path = std::env::temp_dir();
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            path.push(format!(
                "craftdesk-wm-{}-{}-{}",
                tag,
                std::process::id(),
                nanos
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn pack_padded(values: &[u16], bits: u32) -> Vec<i64> {
        let per = (64 / bits) as usize;
        let mut out = Vec::new();
        let mut i = 0;
        while i < values.len() {
            let mut v = 0u64;
            for j in 0..per {
                if i + j >= values.len() {
                    break;
                }
                v |= (values[i + j] as u64) << (j * bits as usize);
            }
            out.push(v as i64);
            i += per;
        }
        out
    }

    #[test]
    fn section_five_bit_indices_use_padded_unpacking() {
        let values: Vec<u16> = (0..4096).map(|i| ((i * 7) % 32) as u16).collect();
        let data = pack_padded(&values, 5);
        assert_eq!(decode_section_indices(32, &data, 4096), values);
    }

    #[test]
    fn downsample_averages_and_keeps_transparency() {
        let mut full = vec![0u8; REGION_PX * REGION_PX * 4];
        let mut put = |x: usize, y: usize, r: u8, g: u8, b: u8| {
            let i = (y * REGION_PX + x) * 4;
            full[i] = r;
            full[i + 1] = g;
            full[i + 2] = b;
            full[i + 3] = 255;
        };
        put(0, 0, 255, 0, 0);
        put(1, 0, 0, 255, 0);
        put(0, 1, 0, 0, 255);
        put(1, 1, 255, 255, 255);

        let half = downsample_region(&full, 2);
        assert_eq!(half.len(), 256 * 256 * 4);
        assert_eq!(&half[0..4], &[128, 128, 128, 255]);
        assert_eq!(half[4 * (256 + 1) + 3], 0); // empty cell stays transparent
        assert_eq!(downsample_region(&full, 3).len(), 171 * 171 * 4);
        assert_eq!(downsample_region(&full, 4).len(), 128 * 128 * 4);
    }

    #[test]
    fn empty_region_is_transparent() {
        let scaled = render_region_from_buffer(&[], 4);
        assert_eq!(scaled.rgba.len(), 128 * 128 * 4);
        assert_eq!((scaled.width, scaled.height), (128, 128));
        assert_eq!(scaled.avg, None);
        assert_eq!(scaled.explored, 0);

        let empty = render_region_from_buffer(&[], 1);
        assert_eq!(empty.explored, 0);
        assert_eq!(empty.chunks, 0);

        let tiny = render_region_from_buffer(&vec![0u8; 9000], 1);
        assert_eq!(tiny.explored, 0);
        assert_eq!(tiny.chunks, 0);
    }

    #[test]
    fn all_steps_empty_region_has_four_pngs() {
        let all = render_region_all_steps(&[]);
        assert_eq!(
            all.pngs.keys().copied().collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        for step in 1u32..=4 {
            let decoded = decode_png(&all.pngs[&step]).unwrap();
            let side = (REGION_PX as u32 + step - 1) / step;
            assert_eq!((decoded.width, decoded.height), (side, side));
        }
        assert_eq!(all.heights.len(), REGION_PX * REGION_PX);
    }

    // ---- NBT writers for synthetic chunks / level.dat ----

    fn nbt_name(out: &mut Vec<u8>, name: &str) {
        out.extend_from_slice(&(name.len() as u16).to_be_bytes());
        out.extend_from_slice(name.as_bytes());
    }

    fn nbt_tag(out: &mut Vec<u8>, kind: u8, name: &str) {
        out.push(kind);
        nbt_name(out, name);
    }

    fn nbt_end(out: &mut Vec<u8>) {
        out.push(0);
    }

    fn nbt_int(out: &mut Vec<u8>, name: &str, value: i32) {
        nbt_tag(out, 3, name);
        out.extend_from_slice(&value.to_be_bytes());
    }

    fn nbt_long_array(out: &mut Vec<u8>, name: &str, data: &[i64]) {
        nbt_tag(out, 12, name);
        out.extend_from_slice(&(data.len() as i32).to_be_bytes());
        for value in data {
            out.extend_from_slice(&value.to_be_bytes());
        }
    }

    fn nbt_string(out: &mut Vec<u8>, name: &str, value: &str) {
        nbt_tag(out, 8, name);
        nbt_name(out, value);
    }

    fn build_chunk() -> Vec<u8> {
        let mut indices = vec![0u16; 4096];
        // Top layer (ly = 15), z = 0, x = 0 → stone at y = 15.
        indices[15 * 256] = 1;

        let mut out = Vec::new();
        nbt_tag(&mut out, 10, ""); // root
        nbt_int(&mut out, "DataVersion", 3700);

        // sections: list of one compound
        nbt_tag(&mut out, 9, "sections");
        out.push(10); // item type
        out.extend_from_slice(&1i32.to_be_bytes());
        nbt_tag(&mut out, 1, "Y");
        out.push(0);
        nbt_tag(&mut out, 10, "block_states");
        nbt_tag(&mut out, 9, "palette");
        out.push(10);
        out.extend_from_slice(&2i32.to_be_bytes());
        for name in ["minecraft:air", "minecraft:stone"] {
            nbt_string(&mut out, "Name", name);
            nbt_end(&mut out);
        }
        nbt_long_array(&mut out, "data", &pack_padded(&indices, 4));
        nbt_end(&mut out); // block_states
        nbt_end(&mut out); // section

        // Heightmaps
        nbt_tag(&mut out, 10, "Heightmaps");
        let mut motion = vec![0u16; 256];
        motion[0] = 16;
        nbt_long_array(&mut out, "MOTION_BLOCKING", &pack_padded(&motion, 9));
        let floor = vec![0u16; 256];
        nbt_long_array(&mut out, "OCEAN_FLOOR", &pack_padded(&floor, 9));
        nbt_end(&mut out); // Heightmaps

        nbt_end(&mut out); // root
        out
    }

    fn build_region(chunk_nbt: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(3));
        encoder.write_all(chunk_nbt).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut buf = vec![0u8; 8192];
        // Location entry (0, 0): sector offset 2, one sector.
        buf[2] = 2;
        buf[3] = 1;

        buf.extend_from_slice(&((compressed.len() + 1) as u32).to_be_bytes());
        buf.push(2); // zlib
        buf.extend_from_slice(&compressed);
        buf
    }

    #[test]
    fn parses_synthetic_chunk_and_renders_one_column() {
        let chunk_nbt = build_chunk();
        let chunk = parse_chunk_nbt(&chunk_nbt).unwrap();
        assert_eq!(chunk.data_version, 3700);
        assert_eq!(chunk.sections.len(), 1);
        assert_eq!(chunk.sections[0].palette, vec!["air", "stone"]);
        assert_eq!(chunk.motion.as_ref().unwrap().len(), 37);
        assert_eq!(chunk.floor.as_ref().unwrap().len(), 37);

        let region = build_region(&chunk_nbt);
        let rendered = render_region_from_buffer(&region, 1);
        assert_eq!(rendered.chunks, 1);
        assert_eq!(rendered.explored, 1);
        assert_eq!(rendered.heights[0], (15 + HEIGHT_BIAS) as u16);
        assert_eq!(rendered.rgba[3], 255);
        assert!(rendered.avg.is_some());
        assert!(region_average_from_buffer(&region).is_some());
    }

    fn find_dimension<'a>(info: &'a Value, id: &str) -> Option<&'a Value> {
        info["dimensions"]
            .as_array()?
            .iter()
            .find(|dim| dim["id"].as_str() == Some(id))
    }

    #[test]
    fn inspects_legacy_world_layout_and_cluster() {
        let tmp = TempDir::new("scan");
        let world = tmp.path.join("world");
        fs::create_dir_all(world.join("region")).unwrap();
        fs::create_dir_all(world.join("DIM-1").join("region")).unwrap();
        fs::write(tmp.path.join("server.properties"), "level-name=world\n").unwrap();
        for name in ["r.0.0.mca", "r.1.0.mca", "r.0.1.mca", "r.40.40.mca"] {
            fs::write(world.join("region").join(name), b"").unwrap();
        }
        fs::write(world.join("DIM-1").join("region").join("r.0.0.mca"), b"").unwrap();

        let info = inspect_world(&tmp.path, tmp.path.join("server.properties"));
        assert_eq!(info["exists"].as_bool(), Some(true));
        assert_eq!(
            find_dimension(&info, "overworld").unwrap()["regions"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        assert_eq!(
            find_dimension(&info, "nether").unwrap()["regions"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(find_dimension(&info, "end").is_none());

        let core = &find_dimension(&info, "overworld").unwrap()["coreBounds"];
        assert_eq!(
            [
                core["minX"].as_i64().unwrap(),
                core["maxX"].as_i64().unwrap(),
                core["minZ"].as_i64().unwrap(),
                core["maxZ"].as_i64().unwrap(),
            ],
            [0, 1023, 0, 1023]
        );
        assert!(info["spawn"].is_null());
    }

    #[test]
    fn inspects_26x_dimension_layout() {
        let tmp = TempDir::new("scan-new");
        let overworld = tmp
            .path
            .join("world")
            .join("dimensions")
            .join("minecraft")
            .join("overworld")
            .join("region");
        let nether = tmp
            .path
            .join("world")
            .join("dimensions")
            .join("minecraft")
            .join("the_nether")
            .join("region");
        fs::create_dir_all(&overworld).unwrap();
        fs::create_dir_all(&nether).unwrap();
        fs::write(tmp.path.join("server.properties"), "level-name=world\n").unwrap();
        fs::write(overworld.join("r.0.0.mca"), b"").unwrap();
        fs::write(overworld.join("r.1.0.mca"), b"").unwrap();
        fs::write(nether.join("r.0.0.mca"), b"").unwrap();

        let info = inspect_world(&tmp.path, tmp.path.join("server.properties"));
        assert_eq!(
            find_dimension(&info, "overworld").unwrap()["regions"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            find_dimension(&info, "nether").unwrap()["regions"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    fn write_gzipped_nbt(path: &Path, nbt: &[u8]) {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(nbt).unwrap();
        let compressed = encoder.finish().unwrap();
        fs::write(path, compressed).unwrap();
    }

    fn level_dat_with_old_spawn() -> Vec<u8> {
        let mut nbt = Vec::new();
        nbt_tag(&mut nbt, 10, "");
        nbt_tag(&mut nbt, 10, "Data");
        nbt_int(&mut nbt, "SpawnX", 123);
        nbt_int(&mut nbt, "SpawnZ", -45);
        nbt_end(&mut nbt); // Data
        nbt_end(&mut nbt); // root
        nbt
    }

    #[test]
    fn reads_spawn_from_legacy_level_dat() {
        let tmp = TempDir::new("spawn-old");
        let world = tmp.path.join("world");
        fs::create_dir_all(&world).unwrap();
        fs::write(tmp.path.join("server.properties"), "level-name=world\n").unwrap();
        write_gzipped_nbt(&world.join("level.dat"), &level_dat_with_old_spawn());

        let info = inspect_world(&tmp.path, tmp.path.join("server.properties"));
        assert_eq!(info["spawn"]["x"].as_i64(), Some(123));
        assert_eq!(info["spawn"]["z"].as_i64(), Some(-45));
    }

    #[test]
    fn reads_spawn_from_26x_pos() {
        let tmp = TempDir::new("spawn-new");
        let world = tmp.path.join("world");
        fs::create_dir_all(&world).unwrap();
        fs::write(tmp.path.join("server.properties"), "level-name=world\n").unwrap();

        let mut nbt = Vec::new();
        nbt_tag(&mut nbt, 10, "");
        nbt_tag(&mut nbt, 10, "Data");
        nbt_tag(&mut nbt, 10, "spawn");
        nbt_tag(&mut nbt, 9, "pos");
        nbt.push(6); // item type: double
        nbt.extend_from_slice(&3i32.to_be_bytes());
        for value in [10.5f64, 64.0, -3.25] {
            nbt.extend_from_slice(&value.to_be_bytes());
        }
        nbt_end(&mut nbt); // spawn
        nbt_end(&mut nbt); // Data
        nbt_end(&mut nbt); // root
        write_gzipped_nbt(&world.join("level.dat"), &nbt);

        let info = inspect_world(&tmp.path, tmp.path.join("server.properties"));
        assert_eq!(info["spawn"]["x"].as_f64(), Some(10.5));
        assert_eq!(info["spawn"]["z"].as_f64(), Some(-3.25));
    }
}
