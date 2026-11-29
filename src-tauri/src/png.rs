//! Minimal RGBA8 PNG encoder/decoder, ported from `src/main/png.ts`.
//!
//! The encoder writes colour type 6, no interlace, Sub-filtered rows, and
//! zlib level 3 — the map cares more about generation speed than size.

use std::fmt;
use std::io::{Read, Write};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;

pub const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    for (n, slot) in table.iter_mut().enumerate() {
        let mut c = n as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *slot = c;
    }
    table
}

fn crc32(buf: &[u8]) -> u32 {
    let table = crc_table();
    let mut c = 0xffff_ffffu32;
    for &b in buf {
        c = table[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    c ^ 0xffff_ffff
}

fn make_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[4..4 + 4 + data.len()]);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

/// Wrap a payload as a complete PNG chunk (length + type + data + CRC).
pub fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    make_chunk(kind, data)
}

/// RGBA8 IHDR payload.
pub fn png_ihdr(width: u32, height: u32) -> [u8; 13] {
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // RGBA
    ihdr
}

pub fn encode_png(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let stride = width as usize * 4;
    let mut raw = Vec::with_capacity((stride + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(1); // filter: Sub
        let src = y * stride;
        for x in 0..stride {
            let v = rgba.get(src + x).copied().unwrap_or(0);
            let left = if x >= 4 {
                rgba.get(src + x - 4).copied().unwrap_or(0)
            } else {
                0
            };
            raw.push(v.wrapping_sub(left));
        }
    }

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(3));
    encoder.write_all(&raw).expect("zlib write to Vec");
    let idat = encoder.finish().expect("zlib finish");

    let mut out = Vec::new();
    out.extend_from_slice(&PNG_SIGNATURE);
    out.extend_from_slice(&make_chunk(b"IHDR", &png_ihdr(width, height)));
    out.extend_from_slice(&make_chunk(b"IDAT", &idat));
    out.extend_from_slice(&make_chunk(b"IEND", &[]));
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PngError {
    pub message: String,
}

impl PngError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for PngError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PngError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedPng {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i32 + b as i32 - c as i32;
    let pa = (p - a as i32).abs();
    let pb = (p - b as i32).abs();
    let pc = (p - c as i32).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Decode an RGBA8, non-interlaced PNG (all five standard row filters).
pub fn decode_png(png: &[u8]) -> Result<DecodedPng, PngError> {
    if png.len() < 8 || png[0..8] != PNG_SIGNATURE[..] {
        return Err(PngError::new("not a PNG file"));
    }

    let mut width = 0u32;
    let mut height = 0u32;
    let mut bit_depth = 0u8;
    let mut color_type = 0u8;
    let mut interlace = 0u8;
    let mut idat: Vec<u8> = Vec::new();

    let mut off = 8usize;
    while off + 12 <= png.len() {
        let len = u32::from_be_bytes([png[off], png[off + 1], png[off + 2], png[off + 3]]) as usize;
        if off + 12 + len > png.len() {
            return Err(PngError::new("truncated PNG chunk"));
        }
        let kind = &png[off + 4..off + 8];
        let data = &png[off + 8..off + 8 + len];
        off += 12 + len;
        match kind {
            b"IHDR" => {
                if data.len() < 13 {
                    return Err(PngError::new("incomplete PNG IHDR"));
                }
                width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                bit_depth = data[8];
                color_type = data[9];
                interlace = data[12];
            }
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
    }

    if width == 0 || height == 0 {
        return Err(PngError::new("PNG is missing IHDR"));
    }
    if bit_depth != 8 || color_type != 6 || interlace != 0 {
        return Err(PngError::new("only RGBA8 non-interlaced PNG is supported"));
    }
    if width as u64 * height as u64 > 64 * 1024 * 1024 {
        return Err(PngError::new("PNG dimensions too large"));
    }
    if idat.is_empty() {
        return Err(PngError::new("PNG has no IDAT"));
    }

    let mut decoder = ZlibDecoder::new(&idat[..]);
    let mut raw = Vec::new();
    decoder
        .read_to_end(&mut raw)
        .map_err(|e| PngError::new(format!("PNG zlib error: {e}")))?;

    let stride = width as usize * 4;
    if raw.len() < (stride + 1) * height as usize {
        return Err(PngError::new("incomplete PNG pixel data"));
    }

    let mut rgba = vec![0u8; stride * height as usize];
    for y in 0..height as usize {
        let row_start = y * (stride + 1);
        let filter = raw[row_start];
        let src = row_start + 1;
        let dst = y * stride;
        let prev = if y > 0 { dst - stride } else { 0 };
        for x in 0..stride {
            let v = raw[src + x];
            let left = if x >= 4 { rgba[dst + x - 4] } else { 0 };
            let up = if y > 0 { rgba[prev + x] } else { 0 };
            let up_left = if y > 0 && x >= 4 {
                rgba[prev + x - 4]
            } else {
                0
            };
            let out = match filter {
                0 => v,
                1 => v.wrapping_add(left),
                2 => v.wrapping_add(up),
                3 => v.wrapping_add(((left as u16 + up as u16) / 2) as u8),
                4 => v.wrapping_add(paeth(left, up, up_left)),
                other => {
                    return Err(PngError::new(format!("unknown PNG row filter {other}")));
                }
            };
            rgba[dst + x] = out;
        }
    }

    Ok(DecodedPng {
        width,
        height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_roundtrip_preserves_rgba() {
        let rgba = vec![
            255, 0, 0, 255, // red
            0, 255, 0, 255, // green
            0, 0, 255, 255, // blue
            255, 255, 255, 0, // transparent white
        ];
        let png = encode_png(&rgba, 2, 2);
        let decoded = decode_png(&png).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 2));
        assert_eq!(decoded.rgba, rgba);
    }

    #[test]
    fn rejects_non_png_data() {
        assert!(decode_png(b"definitely not a png").is_err());
    }
}
