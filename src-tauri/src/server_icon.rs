//! Minecraft 服务器列表图标（`server-icon.png`）。
//!
//! 官方要求：PNG、正好 64×64、放在服务器根目录（`server.properties` 旁边）。
//! 用户选的文件通常叫 `icon.png`，尺寸也不一定是 64×64；这里统一解码后
//! 缩放到 64×64 再写成 `server-icon.png`，客户端重启后即可看到。

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use crate::images::{self, ImageData};

pub const ICON_SIZE: u32 = 64;
const MAX_SOURCE_BYTES: u64 = 16 * 1024 * 1024;

pub fn icon_path(core: &Path) -> PathBuf {
    core.join("server-icon.png")
}

/// 读取已有的服务器图标，供设置弹窗预览。
pub fn read(core: &Path) -> Option<ImageData> {
    let path = icon_path(core);
    if !path.is_file() {
        return None;
    }
    images::read_image_data_url(&path).ok()
}

/// 把任意尺寸的 PNG 转成 64×64 的 `server-icon.png`。
pub fn write(core: &Path, source: &Path) -> Result<PathBuf, String> {
    let meta = fs::metadata(source).map_err(|_| "找不到这个图片文件".to_string())?;
    if !meta.is_file() {
        return Err("选中的不是文件".into());
    }
    if meta.len() > MAX_SOURCE_BYTES {
        return Err("图片太大了（最大 16 MB）".into());
    }
    let data = fs::read(source).map_err(|err| format!("读取图片失败: {err}"))?;
    let (width, height, rgba) = decode_png(&data)?;
    let scaled = resize_square(&rgba, width, height, ICON_SIZE);

    let mut encoded = Vec::new();
    {
        let mut encoder = ::png::Encoder::new(&mut encoded, ICON_SIZE, ICON_SIZE);
        encoder.set_color(::png::ColorType::Rgba);
        encoder.set_depth(::png::BitDepth::Eight);
        encoder.set_compression(::png::Compression::High);
        let mut writer = encoder
            .write_header()
            .map_err(|err| format!("生成 PNG 失败: {err}"))?;
        writer
            .write_image_data(&scaled)
            .map_err(|err| format!("写入 PNG 失败: {err}"))?;
    }

    let path = icon_path(core);
    let tmp = path.with_extension("png.tmp");
    fs::write(&tmp, &encoded).map_err(|err| format!("写入 server-icon.png 失败: {err}"))?;
    fs::rename(&tmp, &path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        format!("保存 server-icon.png 失败: {err}")
    })?;
    Ok(path)
}

fn decode_png(data: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let mut decoder = ::png::Decoder::new(Cursor::new(data));
    decoder.set_transformations(
        ::png::Transformations::EXPAND | ::png::Transformations::STRIP_16,
    );
    let mut reader = decoder
        .read_info()
        .map_err(|err| format!("请选择 PNG 格式的图片（{err}）"))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| "PNG 解码缓冲区过大".to_string())?;
    let mut buffer = vec![0; size];
    let info = reader
        .next_frame(&mut buffer)
        .map_err(|err| format!("解码 PNG 失败: {err}"))?;
    let (color, depth) = reader.output_color_type();
    if depth != ::png::BitDepth::Eight {
        return Err("只支持 8 位深的 PNG".into());
    }
    let source = &buffer[..info.buffer_size()];
    let mut rgba = Vec::with_capacity((info.width * info.height * 4) as usize);
    match color {
        ::png::ColorType::Rgba => rgba.extend_from_slice(source),
        ::png::ColorType::Rgb => {
            for px in source.chunks_exact(3) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        ::png::ColorType::Grayscale => {
            for value in source {
                rgba.extend_from_slice(&[*value, *value, *value, 255]);
            }
        }
        ::png::ColorType::GrayscaleAlpha => {
            for px in source.chunks_exact(2) {
                rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
        }
        ::png::ColorType::Indexed => return Err("不支持调色板 PNG".into()),
    }
    Ok((info.width, info.height, rgba))
}

/// 面积平均缩放；透明像素也参与平均，避免边缘出现黑边。
fn resize_square(rgba: &[u8], width: u32, height: u32, size: u32) -> Vec<u8> {
    if width == size && height == size {
        return rgba.to_vec();
    }
    let mut out = vec![0u8; (size * size * 4) as usize];
    for oy in 0..size {
        let y0 = (oy as u64 * height as u64 / size as u64) as u32;
        let y1 = (((oy + 1) as u64 * height as u64 / size as u64) as u32).max(y0 + 1);
        for ox in 0..size {
            let x0 = (ox as u64 * width as u64 / size as u64) as u32;
            let x1 = (((ox + 1) as u64 * width as u64 / size as u64) as u32).max(x0 + 1);
            let (mut r, mut g, mut b, mut a, mut n) = (0u64, 0u64, 0u64, 0u64, 0u64);
            for y in y0..y1.min(height) {
                for x in x0..x1.min(width) {
                    let i = ((y as usize * width as usize + x as usize) * 4) as usize;
                    r += rgba[i] as u64;
                    g += rgba[i + 1] as u64;
                    b += rgba[i + 2] as u64;
                    a += rgba[i + 3] as u64;
                    n += 1;
                }
            }
            if n == 0 {
                continue;
            }
            let i = ((oy as usize * size as usize + ox as usize) * 4) as usize;
            out[i] = (r / n) as u8;
            out[i + 1] = (g / n) as u8;
            out[i + 2] = (b / n) as u8;
            out[i + 3] = (a / n) as u8;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = ::png::Encoder::new(&mut out, width, height);
        encoder.set_color(::png::ColorType::Rgba);
        encoder.set_depth(::png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(rgba).unwrap();
        drop(writer);
        out
    }

    #[test]
    fn resizes_any_png_to_64_square() {
        let dir = std::env::temp_dir().join(format!(
            "craftdesk-server-icon-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let source = dir.join("icon.png");
        let pixels = vec![200u8; 128 * 96 * 4];
        fs::write(&source, encode(128, 96, &pixels)).unwrap();

        let out = write(&dir, &source).unwrap();
        assert!(out.ends_with("server-icon.png"));
        let bytes = fs::read(&out).unwrap();
        let decoded = ::png::Decoder::new(Cursor::new(bytes))
            .read_info()
            .unwrap();
        assert_eq!((decoded.info().width, decoded.info().height), (64, 64));

        let _ = fs::remove_dir_all(&dir);
    }
}
