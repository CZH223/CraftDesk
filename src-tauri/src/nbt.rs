//! Minimal read-only NBT parser, ported from `src/main/nbt.ts`.
//!
//! Only the tags that appear in region files are implemented: scalars,
//! strings, arrays, lists and compounds. No writing.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::OnceLock;

pub type NbtCompound = BTreeMap<String, NbtValue>;

#[derive(Clone, Debug, PartialEq)]
pub enum NbtValue {
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    ByteArray(Vec<u8>),
    String(String),
    List(Vec<NbtValue>),
    Compound(NbtCompound),
    IntArray(Vec<i32>),
    LongArray(Vec<i64>),
}

const TAG_END: u8 = 0;
const TAG_BYTE: u8 = 1;
const TAG_SHORT: u8 = 2;
const TAG_INT: u8 = 3;
const TAG_LONG: u8 = 4;
const TAG_FLOAT: u8 = 5;
const TAG_DOUBLE: u8 = 6;
const TAG_BYTE_ARRAY: u8 = 7;
const TAG_STRING: u8 = 8;
const TAG_LIST: u8 = 9;
const TAG_COMPOUND: u8 = 10;
const TAG_INT_ARRAY: u8 = 11;
const TAG_LONG_ARRAY: u8 = 12;

const MAX_DEPTH: usize = 256;
const MAX_LIST_LEN: i32 = 16 * 1024 * 1024;
const MAX_BYTE_ARRAY_LEN: i32 = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NbtError {
    pub message: String,
}

impl NbtError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for NbtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NbtError {}

pub type NbtResult<T> = Result<T, NbtError>;

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn need(&self, n: usize) -> NbtResult<()> {
        match self.pos.checked_add(n) {
            Some(end) if end <= self.buf.len() => Ok(()),
            _ => Err(NbtError::new("NBT data out of bounds")),
        }
    }

    fn advance(&mut self, n: usize) -> NbtResult<()> {
        self.need(n)?;
        self.pos += n;
        Ok(())
    }

    fn u8(&mut self) -> NbtResult<u8> {
        self.need(1)?;
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }

    fn i8(&mut self) -> NbtResult<i8> {
        Ok(self.u8()? as i8)
    }

    fn u16(&mut self) -> NbtResult<u16> {
        self.need(2)?;
        let v = u16::from_be_bytes([self.buf[self.pos], self.buf[self.pos + 1]]);
        self.pos += 2;
        Ok(v)
    }

    fn i16(&mut self) -> NbtResult<i16> {
        Ok(self.u16()? as i16)
    }

    fn i32(&mut self) -> NbtResult<i32> {
        self.need(4)?;
        let v = i32::from_be_bytes([
            self.buf[self.pos],
            self.buf[self.pos + 1],
            self.buf[self.pos + 2],
            self.buf[self.pos + 3],
        ]);
        self.pos += 4;
        Ok(v)
    }

    fn i64(&mut self) -> NbtResult<i64> {
        self.need(8)?;
        let mut b = [0u8; 8];
        b.copy_from_slice(&self.buf[self.pos..self.pos + 8]);
        self.pos += 8;
        Ok(i64::from_be_bytes(b))
    }

    fn f32(&mut self) -> NbtResult<f32> {
        Ok(f32::from_bits(self.i32()? as u32))
    }

    fn f64(&mut self) -> NbtResult<f64> {
        Ok(f64::from_bits(self.i64()? as u64))
    }

    fn string(&mut self) -> NbtResult<String> {
        let len = self.u16()? as usize;
        self.need(len)?;
        let s = String::from_utf8_lossy(&self.buf[self.pos..self.pos + len]).into_owned();
        self.pos += len;
        Ok(s)
    }

    fn bytes(&mut self, n: usize) -> NbtResult<&'a [u8]> {
        self.need(n)?;
        let b = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(b)
    }

    /// Skip a tag without allocating. Most of a chunk is entity/block-entity
    /// data the map never looks at.
    fn skip(&mut self, tag: u8, depth: usize) -> NbtResult<()> {
        if depth > MAX_DEPTH {
            return Err(NbtError::new("NBT nesting too deep"));
        }
        match tag {
            TAG_BYTE => self.advance(1)?,
            TAG_SHORT => self.advance(2)?,
            TAG_INT | TAG_FLOAT => self.advance(4)?,
            TAG_LONG | TAG_DOUBLE => self.advance(8)?,
            TAG_BYTE_ARRAY => {
                let n = self.i32()?;
                if n > 0 {
                    self.advance(n as usize)?;
                }
            }
            TAG_STRING => {
                let n = self.u16()? as usize;
                self.advance(n)?;
            }
            TAG_LIST => {
                let item_type = self.u8()?;
                let n = self.i32()?;
                for _ in 0..n.max(0) {
                    self.skip(item_type, depth + 1)?;
                }
            }
            TAG_COMPOUND => loop {
                let t = self.u8()?;
                if t == TAG_END {
                    break;
                }
                self.string()?;
                self.skip(t, depth + 1)?;
            },
            TAG_INT_ARRAY => {
                let n = self.i32()?;
                if n > 0 {
                    let n = (n as usize)
                        .checked_mul(4)
                        .ok_or_else(|| NbtError::new("NBT array length overflow"))?;
                    self.advance(n)?;
                }
            }
            TAG_LONG_ARRAY => {
                let n = self.i32()?;
                if n > 0 {
                    let n = (n as usize)
                        .checked_mul(8)
                        .ok_or_else(|| NbtError::new("NBT array length overflow"))?;
                    self.advance(n)?;
                }
            }
            _ => return Err(NbtError::new(format!("unknown NBT tag type {tag}"))),
        }
        Ok(())
    }
}

fn read_payload(r: &mut Reader, tag: u8, depth: usize) -> NbtResult<NbtValue> {
    if depth > MAX_DEPTH {
        return Err(NbtError::new("NBT nesting too deep"));
    }
    let value = match tag {
        TAG_BYTE => NbtValue::Byte(r.i8()?),
        TAG_SHORT => NbtValue::Short(r.i16()?),
        TAG_INT => NbtValue::Int(r.i32()?),
        TAG_LONG => NbtValue::Long(r.i64()?),
        TAG_FLOAT => NbtValue::Float(r.f32()?),
        TAG_DOUBLE => NbtValue::Double(r.f64()?),
        TAG_BYTE_ARRAY => {
            let n = r.i32()?;
            if !(0..=MAX_BYTE_ARRAY_LEN).contains(&n) {
                return Err(NbtError::new("invalid NBT byte-array length"));
            }
            NbtValue::ByteArray(r.bytes(n as usize)?.to_vec())
        }
        TAG_STRING => NbtValue::String(r.string()?),
        TAG_LIST => {
            let item_type = r.u8()?;
            let n = r.i32()?;
            if !(0..=MAX_LIST_LEN).contains(&n) {
                return Err(NbtError::new("invalid NBT list length"));
            }
            let mut out = Vec::with_capacity(n as usize);
            for _ in 0..n {
                out.push(read_payload(r, item_type, depth + 1)?);
            }
            NbtValue::List(out)
        }
        TAG_COMPOUND => {
            let mut out = NbtCompound::new();
            loop {
                let t = r.u8()?;
                if t == TAG_END {
                    break;
                }
                let name = r.string()?;
                out.insert(name, read_payload(r, t, depth + 1)?);
            }
            NbtValue::Compound(out)
        }
        TAG_INT_ARRAY => {
            let n = r.i32()?;
            if !(0..=MAX_LIST_LEN).contains(&n) {
                return Err(NbtError::new("invalid NBT int-array length"));
            }
            let mut out = Vec::with_capacity(n as usize);
            for _ in 0..n {
                out.push(r.i32()?);
            }
            NbtValue::IntArray(out)
        }
        TAG_LONG_ARRAY => {
            let n = r.i32()?;
            if !(0..=MAX_LIST_LEN).contains(&n) {
                return Err(NbtError::new("invalid NBT long-array length"));
            }
            let mut out = Vec::with_capacity(n as usize);
            for _ in 0..n {
                out.push(r.i64()?);
            }
            NbtValue::LongArray(out)
        }
        _ => return Err(NbtError::new(format!("unknown NBT tag type {tag}"))),
    };
    Ok(value)
}

/// Parse a complete NBT document. The root tag must be a compound.
pub fn parse_nbt(buf: &[u8]) -> NbtResult<NbtCompound> {
    let mut r = Reader::new(buf);
    let tag = r.u8()?;
    if tag != TAG_COMPOUND {
        return Err(NbtError::new("NBT root tag is not a compound"));
    }
    r.string()?; // root name is usually empty
    match read_payload(&mut r, TAG_COMPOUND, 0)? {
        NbtValue::Compound(c) => Ok(c),
        _ => unreachable!(),
    }
}

pub fn nbt_number(v: &NbtValue) -> f64 {
    match v {
        NbtValue::Byte(n) => *n as f64,
        NbtValue::Short(n) => *n as f64,
        NbtValue::Int(n) => *n as f64,
        NbtValue::Long(n) => *n as f64,
        NbtValue::Float(n) => *n as f64,
        NbtValue::Double(n) => *n,
        _ => f64::NAN,
    }
}

pub fn nbt_string(v: &NbtValue) -> &str {
    match v {
        NbtValue::String(s) => s,
        _ => "",
    }
}

pub fn nbt_array(v: &NbtValue) -> &[NbtValue] {
    match v {
        NbtValue::List(items) => items,
        _ => &[],
    }
}

static EMPTY_COMPOUND: OnceLock<NbtCompound> = OnceLock::new();

pub fn nbt_compound(v: &NbtValue) -> &NbtCompound {
    match v {
        NbtValue::Compound(c) => c,
        _ => EMPTY_COMPOUND.get_or_init(NbtCompound::new),
    }
}

/// Unpack fixed-width indices from signed 64-bit words.
///
/// Modern chunk `block_states` pack `floor(64 / bits)` values per long with
/// zero padding (never crossing a long). Older data packed continuously.
/// Both modes are supported. `bits` is capped at 32, like the TS original.
pub fn unpack_longs(longs: &[i64], bits: u32, count: usize, continuous: bool) -> Vec<u16> {
    let mut out = vec![0u16; count];
    if longs.is_empty() || bits == 0 || bits > 32 {
        return out;
    }
    let mask: u64 = (1u64 << bits) - 1;

    // 4/8/16/32 divide 64, so the continuous mode can split each long into
    // two u32 halves and avoid per-value 64-bit shifts.
    if continuous && 64 % bits == 0 {
        let per = (64 / bits) as usize;
        let half = per / 2;
        let mut o = 0usize;
        'outer: for &v in longs {
            let lo = v as u32;
            let hi = ((v as u64) >> 32) as u32;
            for j in 0..half {
                if o >= count {
                    break 'outer;
                }
                out[o] = (((lo >> (j * bits as usize)) as u64) & mask) as u16;
                o += 1;
            }
            for j in 0..half {
                if o >= count {
                    break 'outer;
                }
                out[o] = (((hi >> (j * bits as usize)) as u64) & mask) as u16;
                o += 1;
            }
        }
        return out;
    }

    if continuous {
        let needed = bits as u128 * count as u128;
        if needed > longs.len() as u128 * 64 {
            return out;
        }
        for i in 0..count {
            let start = i * bits as usize;
            let li = start / 64;
            let off = start % 64;
            if li >= longs.len() {
                break;
            }
            let v = if off + bits as usize <= 64 {
                ((longs[li] as u64) >> off) & mask
            } else {
                // Crossing a long: use logical shifts. Arithmetic right shift
                // would sign-extend and turn a 5-bit 15 into 31.
                if li + 1 >= longs.len() {
                    break;
                }
                let hi = (longs[li] as u64) >> off;
                let lo = (longs[li + 1] as u64) << (64 - off);
                (hi | lo) & mask
            };
            out[i] = v as u16;
        }
        return out;
    }

    let per_long = (64 / bits) as usize;
    if per_long == 0 {
        return out;
    }
    for i in 0..count {
        let li = i / per_long;
        if li >= longs.len() {
            break;
        }
        let off = (i % per_long) * bits as usize;
        out[i] = (((longs[li] as u64) >> off) & mask) as u16;
    }
    out
}

// ---------------------------------------------------------------- chunk parser

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkSectionNbt {
    pub y: i32,
    pub palette: Vec<String>,
    pub data: Vec<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkNbt {
    pub data_version: i32,
    pub sections: Vec<ChunkSectionNbt>,
    pub motion: Option<Vec<i64>>,
    pub floor: Option<Vec<i64>>,
}

fn read_long_array(r: &mut Reader) -> NbtResult<Vec<i64>> {
    let n = r.i32()?;
    if !(0..=MAX_LIST_LEN).contains(&n) {
        return Err(NbtError::new("invalid NBT long-array length"));
    }
    let mut out = Vec::with_capacity(n as usize);
    for _ in 0..n {
        out.push(r.i64()?);
    }
    Ok(out)
}

fn read_palette(r: &mut Reader) -> NbtResult<Vec<String>> {
    let item_type = r.u8()?;
    let n = r.i32()?;
    let mut out = Vec::new();
    for _ in 0..n.max(0) {
        if item_type != TAG_COMPOUND {
            r.skip(item_type, 0)?;
            continue;
        }
        let mut name = String::new();
        loop {
            let t = r.u8()?;
            if t == TAG_END {
                break;
            }
            let key = r.string()?;
            if key == "Name" && t == TAG_STRING {
                name = r.string()?;
            } else {
                r.skip(t, 0)?;
            }
        }
        out.push(name.strip_prefix("minecraft:").unwrap_or(&name).to_string());
    }
    Ok(out)
}

fn read_block_states(r: &mut Reader) -> NbtResult<(Vec<String>, Vec<i64>)> {
    let mut palette = Vec::new();
    let mut data = Vec::new();
    loop {
        let t = r.u8()?;
        if t == TAG_END {
            break;
        }
        let key = r.string()?;
        if key == "palette" && t == TAG_LIST {
            palette = read_palette(r)?;
        } else if key == "data" && t == TAG_LONG_ARRAY {
            data = read_long_array(r)?;
        } else {
            r.skip(t, 0)?;
        }
    }
    Ok((palette, data))
}

fn read_section(r: &mut Reader) -> NbtResult<Option<ChunkSectionNbt>> {
    let mut y: Option<i32> = None;
    let mut palette = Vec::new();
    let mut data = Vec::new();
    let mut legacy_palette = Vec::new();
    let mut legacy_data = Vec::new();
    loop {
        let t = r.u8()?;
        if t == TAG_END {
            break;
        }
        let key = r.string()?;
        if key == "Y" && t == TAG_BYTE {
            y = Some(r.i8()? as i32);
        } else if key == "block_states" && t == TAG_COMPOUND {
            let (p, d) = read_block_states(r)?;
            palette = p;
            data = d;
        } else if key == "Palette" && t == TAG_LIST {
            legacy_palette = read_palette(r)?;
        } else if key == "BlockStates" && t == TAG_LONG_ARRAY {
            legacy_data = read_long_array(r)?;
        } else {
            r.skip(t, 0)?;
        }
    }
    let has_modern_palette = !palette.is_empty();
    let pal = if has_modern_palette {
        palette
    } else {
        legacy_palette
    };
    let Some(y) = y else {
        return Ok(None);
    };
    if pal.is_empty() {
        return Ok(None);
    }
    let data = if has_modern_palette {
        data
    } else {
        legacy_data
    };
    Ok(Some(ChunkSectionNbt {
        y,
        palette: pal,
        data,
    }))
}

fn read_heightmaps(r: &mut Reader) -> NbtResult<(Option<Vec<i64>>, Option<Vec<i64>>)> {
    let mut motion = None;
    let mut floor = None;
    loop {
        let t = r.u8()?;
        if t == TAG_END {
            break;
        }
        let key = r.string()?;
        if key == "MOTION_BLOCKING" && t == TAG_LONG_ARRAY {
            motion = Some(read_long_array(r)?);
        } else if key == "OCEAN_FLOOR" && t == TAG_LONG_ARRAY {
            floor = Some(read_long_array(r)?);
        } else {
            r.skip(t, 0)?;
        }
    }
    Ok((motion, floor))
}

fn read_sections_list(r: &mut Reader, sections: &mut Vec<ChunkSectionNbt>) -> NbtResult<()> {
    let item_type = r.u8()?;
    let n = r.i32()?;
    for _ in 0..n.max(0) {
        if item_type != TAG_COMPOUND {
            r.skip(item_type, 0)?;
            continue;
        }
        if let Some(sec) = read_section(r)? {
            sections.push(sec);
        }
    }
    Ok(())
}

/// Parse only what the map needs: DataVersion, sections and heightmaps.
///
/// Everything else (`entities`, `block_entities`, `structures`, …) is skipped
/// rather than materialised into NBT values.
pub fn parse_chunk_nbt(buf: &[u8]) -> NbtResult<ChunkNbt> {
    let mut r = Reader::new(buf);
    let tag = r.u8()?;
    if tag != TAG_COMPOUND {
        return Err(NbtError::new("NBT root tag is not a compound"));
    }
    r.string()?;

    let mut data_version = 0i32;
    let mut sections = Vec::new();
    let mut motion = None;
    let mut floor = None;

    loop {
        let t = r.u8()?;
        if t == TAG_END {
            break;
        }
        let key = r.string()?;
        if key == "DataVersion" && t == TAG_INT {
            data_version = r.i32()?;
        } else if key == "sections" && t == TAG_LIST {
            read_sections_list(&mut r, &mut sections)?;
        } else if key == "Heightmaps" && t == TAG_COMPOUND {
            let (m, f) = read_heightmaps(&mut r)?;
            motion = m;
            floor = f;
        } else if key == "Level" && t == TAG_COMPOUND {
            // 1.17 and earlier keep chunk data under Level.
            loop {
                let lt = r.u8()?;
                if lt == TAG_END {
                    break;
                }
                let lk = r.string()?;
                if lk == "Sections" && lt == TAG_LIST {
                    read_sections_list(&mut r, &mut sections)?;
                } else if lk == "Heightmaps" && lt == TAG_COMPOUND {
                    let (m, f) = read_heightmaps(&mut r)?;
                    motion = m;
                    floor = f;
                } else {
                    r.skip(lt, 0)?;
                }
            }
        } else {
            r.skip(t, 0)?;
        }
    }

    Ok(ChunkNbt {
        data_version,
        sections,
        motion,
        floor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    impl NbtValue {
        fn as_int(&self) -> i32 {
            match self {
                NbtValue::Int(n) => *n,
                _ => panic!("not an int"),
            }
        }
    }

    fn pack(values: &[u16], bits: u32, padded: bool) -> Vec<i64> {
        if padded {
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
            return out;
        }
        let total_bits = values.len() * bits as usize;
        let words = (total_bits + 63) / 64;
        let mut out = vec![0u64; words];
        for (i, value) in values.iter().enumerate() {
            let bit = i * bits as usize;
            let word = bit / 64;
            let off = bit % 64;
            let v = *value as u64;
            out[word] |= v << off;
            if off + bits as usize > 64 && word + 1 < out.len() {
                out[word + 1] |= v >> (64 - off);
            }
        }
        out.into_iter().map(|w| w as i64).collect()
    }

    #[test]
    fn unpack_four_bits_continuous() {
        let values: Vec<u16> = (0..32).map(|i| i % 16).collect();
        assert_eq!(
            unpack_longs(&pack(&values, 4, false), 4, values.len(), true),
            values
        );
    }

    #[test]
    fn unpack_five_bits_continuous_and_padded() {
        let values: Vec<u16> = (0..40).map(|i| (i * 7) % 32).collect();
        assert_eq!(
            unpack_longs(&pack(&values, 5, false), 5, values.len(), true),
            values
        );
        assert_eq!(
            unpack_longs(&pack(&values, 5, true), 5, values.len(), false),
            values
        );
    }

    #[test]
    fn unpack_six_and_seven_bits_padded() {
        for (bits, count) in [(6u32, 50usize), (7, 40)] {
            let values: Vec<u16> = (0..count)
                .map(|i| ((i * 13 + 5) as u16) & ((1u16 << bits) - 1))
                .collect();
            assert_eq!(
                unpack_longs(&pack(&values, bits, true), bits, count, false),
                values,
                "bits={bits}"
            );
        }
    }

    #[test]
    fn unpack_does_not_overrun_short_input() {
        assert_eq!(unpack_longs(&[1i64 << 60], 8, 16, true).len(), 16);
    }

    #[test]
    fn unpack_nine_bit_heightmap_padded() {
        let hm: Vec<u16> = (0..256).map(|i| 40 + (i % 30)).collect();
        let longs = pack(&hm, 9, true);
        assert_eq!(longs.len(), 37); // 7 values per long
        assert_eq!(unpack_longs(&longs, 9, 256, false), hm);
    }

    #[test]
    fn parse_minimal_compound_and_accessors() {
        let mut buf = Vec::new();
        buf.push(TAG_COMPOUND);
        buf.extend(0u16.to_be_bytes()); // root name
        buf.push(TAG_INT);
        buf.extend(3u16.to_be_bytes());
        buf.extend(b"num");
        buf.extend(42i32.to_be_bytes());
        buf.push(TAG_STRING);
        buf.extend(1u16.to_be_bytes());
        buf.extend(b"s");
        buf.extend(5u16.to_be_bytes());
        buf.extend(b"hello");
        buf.push(TAG_LIST);
        buf.extend(3u16.to_be_bytes());
        buf.extend(b"arr");
        buf.push(TAG_INT);
        buf.extend(2i32.to_be_bytes());
        buf.extend(1i32.to_be_bytes());
        buf.extend(2i32.to_be_bytes());
        buf.push(TAG_END);

        let root = parse_nbt(&buf).unwrap();
        assert_eq!(nbt_number(&root["num"]), 42.0);
        assert_eq!(nbt_string(&root["s"]), "hello");
        assert_eq!(nbt_array(&root["arr"]).len(), 2);
        assert_eq!(nbt_array(&root["arr"])[1].as_int(), 2);
        let non_list = NbtValue::Int(1);
        assert_eq!(nbt_array(&non_list).len(), 0);
        assert!(nbt_compound(&non_list).is_empty());
    }
}
