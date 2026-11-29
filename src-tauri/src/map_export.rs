//! Pure map-export planning, resampling and streaming PNG output.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const MIN_EXPORT_STEP: u32 = 1;
pub const MAX_EXPORT_STEP: u32 = 16;
pub const REGION_PX: u32 = 512;

const SIGNAL_RUN: u8 = 0;
const SIGNAL_PAUSE: u8 = 1;
const SIGNAL_CANCEL: u8 = 2;

/// 导出过程中由 UI 控制；暂停在 region 边界生效，取消会丢弃当前临时文件。
pub struct ExportControl {
    signal: AtomicU8,
}

impl ExportControl {
    pub const fn new() -> Self {
        Self {
            signal: AtomicU8::new(SIGNAL_RUN),
        }
    }

    pub fn reset(&self) {
        self.signal.store(SIGNAL_RUN, Ordering::SeqCst);
    }

    pub fn set(&self, action: &str) -> Result<(), String> {
        match action {
            "pause" => self.signal.store(SIGNAL_PAUSE, Ordering::SeqCst),
            "resume" => self.signal.store(SIGNAL_RUN, Ordering::SeqCst),
            "cancel" => self.signal.store(SIGNAL_CANCEL, Ordering::SeqCst),
            other => return Err(format!("未知的导出操作: {other}")),
        }
        Ok(())
    }

    /// 返回 false 表示已取消；暂停时阻塞，恢复后继续。
    pub fn wait(&self) -> bool {
        loop {
            match self.signal.load(Ordering::SeqCst) {
                SIGNAL_CANCEL => return false,
                SIGNAL_PAUSE => std::thread::sleep(Duration::from_millis(80)),
                _ => return true,
            }
        }
    }
}

impl Default for ExportControl {
    fn default() -> Self {
        Self::new()
    }
}

pub static EXPORT_CONTROL: ExportControl = ExportControl::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    Done,
    Canceled,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct RegionRef {
    pub rx: i64,
    pub rz: i64,
}

#[derive(Clone, Debug)]
pub struct ExportTile {
    pub size: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportTarget {
    pub key: String,
    pub label: String,
    pub regions: Vec<RegionRef>,
    pub min_rx: i64,
    pub max_rx: i64,
    pub min_rz: i64,
    pub max_rz: i64,
    pub step: u32,
    pub tile_size: u32,
    pub width: u32,
    pub height: u32,
}

fn bounds(regions: &[RegionRef]) -> (i64, i64, i64, i64) {
    let mut min_rx = i64::MAX;
    let mut max_rx = i64::MIN;
    let mut min_rz = i64::MAX;
    let mut max_rz = i64::MIN;
    for region in regions {
        min_rx = min_rx.min(region.rx);
        max_rx = max_rx.max(region.rx);
        min_rz = min_rz.min(region.rz);
        max_rz = max_rz.max(region.rz);
    }
    (min_rx, max_rx, min_rz, max_rz)
}

pub fn region_components(regions: &[RegionRef]) -> Vec<Vec<RegionRef>> {
    let set: HashSet<(i64, i64)> = regions.iter().map(|r| (r.rx, r.rz)).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for start in regions {
        if !seen.insert((start.rx, start.rz)) {
            continue;
        }
        let mut stack = vec![*start];
        let mut component = Vec::new();
        while let Some(cur) = stack.pop() {
            component.push(cur);
            for dx in -1..=1 {
                for dz in -1..=1 {
                    if dx == 0 && dz == 0 {
                        continue;
                    }
                    let next = (cur.rx + dx, cur.rz + dz);
                    if set.contains(&next) && seen.insert(next) {
                        stack.push(RegionRef {
                            rx: next.0,
                            rz: next.1,
                        });
                    }
                }
            }
        }
        component.sort_by_key(|r| (r.rz, r.rx));
        out.push(component);
    }
    out.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a[0].rz.cmp(&b[0].rz)).then_with(|| a[0].rx.cmp(&b[0].rx)));
    out
}

fn clamp_step(step: u32) -> u32 {
    step.clamp(MIN_EXPORT_STEP, MAX_EXPORT_STEP)
}

fn plan_size(cols: u32, rows: u32, step: u32) -> (u32, u32, u32) {
    let step = clamp_step(step);
    let tile_size = (REGION_PX + step - 1) / step;
    (tile_size, cols * tile_size, rows * tile_size)
}

fn make_target(regions: &[RegionRef], key: &str, label: &str, step: u32) -> ExportTarget {
    let (min_rx, max_rx, min_rz, max_rz) = bounds(regions);
    let cols = (max_rx - min_rx + 1).max(1) as u32;
    let rows = (max_rz - min_rz + 1).max(1) as u32;
    let step = clamp_step(step);
    let (tile_size, width, height) = plan_size(cols, rows, step);
    ExportTarget {
        key: key.into(),
        label: label.into(),
        regions: regions.to_vec(),
        min_rx,
        max_rx,
        min_rz,
        max_rz,
        step,
        tile_size,
        width,
        height,
    }
}

pub fn make_export_targets(regions: &[RegionRef], mode: &str, step: u32) -> Vec<ExportTarget> {
    if regions.is_empty() {
        return vec![];
    }
    let step = clamp_step(step);
    if mode == "components" {
        region_components(regions)
            .into_iter()
            .enumerate()
            .map(|(index, component)| {
                make_target(
                    &component,
                    &format!("part-{}", index + 1),
                    &format!("区域 {}", index + 1),
                    step,
                )
            })
            .collect()
    } else {
        vec![make_target(regions, "all", "全图", step)]
    }
}

pub fn resample_tile(rgba: &[u8], size: u32, out_size: u32) -> Vec<u8> {
    if out_size == size || out_size == 0 {
        return rgba.to_vec();
    }
    let mut out = vec![0u8; (out_size * out_size * 4) as usize];
    for oy in 0..out_size {
        let y0 = (oy as u64 * size as u64 / out_size as u64) as u32;
        let y1 = (((oy + 1) as u64 * size as u64 / out_size as u64) as u32).max(y0 + 1);
        for ox in 0..out_size {
            let x0 = (ox as u64 * size as u64 / out_size as u64) as u32;
            let x1 = (((ox + 1) as u64 * size as u64 / out_size as u64) as u32).max(x0 + 1);
            let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
            for y in y0..y1.min(size) {
                for x in x0..x1.min(size) {
                    let index = ((y as usize * size as usize + x as usize) * 4) as usize;
                    if rgba.get(index + 3).copied().unwrap_or(0) == 0 {
                        continue;
                    }
                    r += rgba[index] as u64;
                    g += rgba[index + 1] as u64;
                    b += rgba[index + 2] as u64;
                    n += 1;
                }
            }
            if n == 0 {
                continue;
            }
            let index = ((oy as usize * out_size as usize + ox as usize) * 4) as usize;
            out[index] = (r / n) as u8;
            out[index + 1] = (g / n) as u8;
            out[index + 2] = (b / n) as u8;
            out[index + 3] = 255;
        }
    }
    out
}

pub fn estimate_export(targets: &[ExportTarget], step: u32) -> Value {
    let step = clamp_step(step);
    let list: Vec<Value> = targets
        .iter()
        .map(|target| {
            json!({
                "width": target.width,
                "height": target.height,
                "regions": target.regions.len()
            })
        })
        .collect();
    let mut total_pixels = 0u64;
    let mut largest = (0u32, 0u32, 0u64);
    for target in targets {
        let pixels = target.width as u64 * target.height as u64;
        total_pixels += pixels;
        if pixels > largest.2 {
            largest = (target.width, target.height, pixels);
        }
    }
    // 地图 PNG 大多是低饱和连续色块：步长越大，像素被平均得越平滑，
    // 压缩率越高。全透明虚空几乎不占空间，因此步长分档估算比统一比例更准。
    let (low_rate, high_rate) = match step {
        1 => (0.34, 0.98),
        2..=4 => (0.24, 0.76),
        _ => (0.14, 0.50),
    };
    let low = (total_pixels as f64 * low_rate) as u64 + targets.len() as u64 * 2048;
    let high = (total_pixels as f64 * high_rate) as u64 + targets.len() as u64 * 8192;
    let max_side = largest.0.max(largest.1);
    let warning = if max_side > 32768 {
        Some(format!(
            "输出尺寸 {}×{} px，长边超过 32768；导出可能耗时很久并占用数 GB 磁盘。",
            largest.0, largest.1
        ))
    } else if total_pixels > 16384u64 * 16384 {
        Some(format!(
            "总像素约 {:.0} 百万，文件可能达到数 GB。",
            total_pixels as f64 / 1_000_000.0
        ))
    } else {
        None
    };
    json!({
        "targets": list,
        "width": largest.0,
        "height": largest.1,
        "totalPixels": total_pixels,
        "step": step,
        "estimatedBytesLow": low,
        "estimatedBytesHigh": high,
        "warning": warning
    })
}

pub fn write_target_png(
    target: &ExportTarget,
    file: &Path,
    get_tile: impl Fn(&RegionRef) -> Option<ExportTile>,
    control: &ExportControl,
    mut on_region: Option<&mut dyn FnMut(&RegionRef, bool)>,
) -> Result<WriteOutcome, String> {
    let file = File::create(file).map_err(|err| format!("创建导出文件失败: {err}"))?;
    let writer = BufWriter::with_capacity(1024 * 1024, file);
    let mut encoder = ::png::Encoder::new(writer, target.width, target.height);
    encoder.set_color(::png::ColorType::Rgba);
    encoder.set_depth(::png::BitDepth::Eight);
    // 自适应滤波 + 更高压缩等级：导出文件明显更小，代价是写入稍慢
    encoder.set_compression(::png::Compression::High);
    let mut png_writer = encoder.write_header().map_err(|err| format!("写 PNG 头失败: {err}"))?;
    let mut stream = png_writer
        .stream_writer()
        .map_err(|err| format!("写 PNG 失败: {err}"))?;

    let mut by_row: HashMap<i64, Vec<RegionRef>> = HashMap::new();
    for region in &target.regions {
        by_row.entry(region.rz).or_default().push(*region);
    }
    let row_bytes = (target.width * 4) as usize;
    let tile_bytes = (target.tile_size * 4) as usize;

    for rz in target.min_rz..=target.max_rz {
        let regions = by_row.get(&rz).cloned().unwrap_or_default();
        let mut strip = vec![0u8; row_bytes * target.tile_size as usize];
        for region in regions {
            // 每个 region 渲染前检查一次：暂停会停在这里，取消会立即退出
            if !control.wait() {
                return Ok(WriteOutcome::Canceled);
            }
            let tile = get_tile(&region);
            let ok = tile.is_some();
            if let Some(tile) = tile {
                let rgba = resample_tile(&tile.rgba, tile.size, target.tile_size);
                let ox = ((region.rx - target.min_rx) * target.tile_size as i64) as usize;
                if ox + tile_bytes / 4 <= target.width as usize {
                    for y in 0..target.tile_size as usize {
                        let src = y * tile_bytes;
                        let dest = y * row_bytes + ox * 4;
                        strip[dest..dest + tile_bytes].copy_from_slice(&rgba[src..src + tile_bytes]);
                    }
                }
            }
            if let Some(callback) = on_region.as_mut() {
                callback(&region, ok);
            }
        }
        for y in 0..target.tile_size as usize {
            let start = y * row_bytes;
            stream
                .write_all(&strip[start..start + row_bytes])
                .map_err(|err| format!("写 PNG 行失败: {err}"))?;
        }
    }
    stream.finish().map_err(|err| format!("结束 PNG 写入失败: {err}"))?;
    png_writer
        .finish()
        .map_err(|err| format!("结束 PNG 文件失败: {err}"))?;
    Ok(WriteOutcome::Done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(rx: i64, rz: i64) -> RegionRef {
        RegionRef { rx, rz }
    }

    #[test]
    fn components_use_eight_neighbours() {
        let groups = region_components(&[
            region(0, 0),
            region(1, 1),
            region(5, 5),
            region(6, 6),
        ]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].len(), 2);
        assert_eq!(groups[1].len(), 2);
    }

    #[test]
    fn resample_keeps_transparency() {
        let mut rgba = vec![0u8; 4 * 4 * 4];
        rgba[0] = 255;
        rgba[3] = 255;
        let out = resample_tile(&rgba, 4, 2);
        assert!(out.iter().any(|v| *v == 255));
        assert_eq!(out.len(), 2 * 2 * 4);
    }

    #[test]
    fn planning_uses_selected_step() {
        let targets = make_export_targets(&[region(0, 0)], "all", 4);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].step, 4);
        assert_eq!(targets[0].tile_size, 128);
        assert_eq!(targets[0].width, 128);
    }

    #[test]
    fn control_can_cancel_and_reset() {
        let control = ExportControl::new();
        assert!(control.set("pause").is_ok());
        assert!(control.set("unknown").is_err());
        assert!(control.set("cancel").is_ok());
        assert!(!control.wait());
        control.reset();
        assert!(control.wait());
    }

    #[test]
    fn estimate_scales_with_step() {
        let regions: Vec<RegionRef> = (0..2)
            .flat_map(|rz| (0..2).map(move |rx| region(rx, rz)))
            .collect();
        let fine = estimate_export(&make_export_targets(&regions, "all", 1), 1);
        let coarse = estimate_export(&make_export_targets(&regions, "all", 16), 16);
        assert_eq!(fine["step"], 1);
        assert_eq!(coarse["step"], 16);
        assert!(
            coarse["estimatedBytesHigh"].as_u64().unwrap()
                < fine["estimatedBytesLow"].as_u64().unwrap()
        );
    }
}
