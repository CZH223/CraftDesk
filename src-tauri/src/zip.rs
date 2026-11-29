//! Ported from src/main/zip.ts
//!
//! Read-only ZIP reader. We only need the central directory plus on-demand
//! decompression of a handful of small metadata files, so the `zip` crate is a
//! good fit: it handles stored/deflated entries, ZIP64 and nested archives for
//! us. Everything is best-effort — a corrupt or truncated jar yields `None`
//! instead of an error, which lets callers mark the file as `broken`.
//!
//! Nested jars (Fabric's `META-INF/jars/*.jar`, Forge's JarJar) are read into
//! memory and opened with [`ZipReader::open_buffer`].

use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek};
use std::path::Path;

use regex::Regex;

/// One central-directory entry. The archive index is kept alongside the name
/// because the underlying reader is only reachable through the archive.
struct EntryRef {
    name: String,
    index: usize,
}

enum Inner {
    File(::zip::ZipArchive<BufReader<File>>),
    Buffer(::zip::ZipArchive<Cursor<Vec<u8>>>),
}

/// Read-only ZIP archive over a file or an in-memory buffer.
pub struct ZipReader {
    inner: Inner,
    entries: Vec<EntryRef>,
}

impl ZipReader {
    /// Open a file on disk. Returns `None` for anything that is not a readable
    /// ZIP (truncated downloads included).
    pub fn open(file: &Path) -> Option<ZipReader> {
        let file = File::open(file).ok()?;
        let archive = ::zip::ZipArchive::new(BufReader::new(file)).ok()?;
        Some(Self::from_archive(Inner::File(archive)))
    }

    /// Open bytes already in memory (nested jars).
    pub fn open_buffer(buf: Vec<u8>) -> Option<ZipReader> {
        let archive = ::zip::ZipArchive::new(Cursor::new(buf)).ok()?;
        Some(Self::from_archive(Inner::Buffer(archive)))
    }

    fn from_archive(inner: Inner) -> ZipReader {
        let mut entries = Vec::new();
        let len = match &inner {
            Inner::File(archive) => archive.len(),
            Inner::Buffer(archive) => archive.len(),
        };
        for index in 0..len {
            let name = match &inner {
                Inner::File(archive) => archive.name_for_index(index),
                Inner::Buffer(archive) => archive.name_for_index(index),
            };
            if let Some(name) = name {
                entries.push(EntryRef {
                    name: name.to_string(),
                    index,
                });
            }
        }
        ZipReader { inner, entries }
    }

    /// All entry names, in central-directory order.
    pub fn list(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.name.clone()).collect()
    }

    /// Exact-name lookup (case sensitive, like the TypeScript reader).
    pub fn has(&self, name: &str) -> bool {
        self.entries.iter().any(|e| e.name == name)
    }

    /// Read an entry as UTF-8 text. Missing, oversized or corrupt entries
    /// return `None`; invalid UTF-8 is replaced lossily like Node's
    /// `Buffer.toString('utf-8')`.
    pub fn read(&mut self, name: &str) -> Option<String> {
        self.read_with_limit(name, 512 * 1024)
    }

    /// Same as [`read`](Self::read) with a caller-provided size cap.
    pub fn read_with_limit(&mut self, name: &str, max_bytes: u64) -> Option<String> {
        let bytes = self.read_buffer(name, max_bytes)?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Read raw bytes (used for nested jars).
    pub fn read_buffer(&mut self, name: &str, max_bytes: u64) -> Option<Vec<u8>> {
        let index = self
            .entries
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.index)?;
        match &mut self.inner {
            Inner::File(archive) => read_entry(archive, index, max_bytes),
            Inner::Buffer(archive) => read_entry(archive, index, max_bytes),
        }
    }
}

fn read_entry<R: Read + Seek>(
    archive: &mut ::zip::ZipArchive<R>,
    index: usize,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let file = archive.by_index(index).ok()?;
    if file.is_dir() || file.size() > max_bytes {
        return None;
    }
    // Even when the central directory claims a small size, cap the read so a
    // lying header cannot balloon memory.
    let mut buf = Vec::new();
    let mut limited = file.take(max_bytes.saturating_add(1));
    limited.read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    Some(buf)
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

/// Strip at most one leading and one trailing quote character, mirroring
/// `replace(/^["']|["']$/g, '')`.
fn strip_edge_quotes(value: &str) -> String {
    let mut out = value;
    if out.starts_with('"') || out.starts_with('\'') {
        out = &out[1..];
    }
    if out.ends_with('"') || out.ends_with('\'') {
        out = &out[..out.len() - 1];
    }
    out.to_string()
}

/// Parse the flat `key: value` subset of YAML used by `plugin.yml`.
///
/// Indented keys are intentionally ignored (only top-level keys matter here),
/// and a value wrapped in matching quotes loses them.
pub fn parse_simple_yaml(text: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let Ok(line_re) = Regex::new(r"^([A-Za-z_][\w.-]*)\s*:\s*(.*)$") else {
        return out;
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(caps) = line_re.captures(line) else {
            continue;
        };
        out.insert(caps[1].to_string(), unquote(&caps[2]));
    }
    out
}

/// Read a YAML key as a list. Handles all three spellings found in extension
/// descriptors:
///
/// ```text
/// depend: [Vault, PlaceholderAPI]
/// depend: Vault
/// depend:
///   - Vault
/// ```
pub fn yaml_list(text: &str, key: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let Ok(key_re) = Regex::new(r"^([A-Za-z_][\w.-]*)\s*:\s*(.*)$") else {
        return Vec::new();
    };
    let Ok(item_re) = Regex::new(r"^\s+-\s*(.+?)\s*$") else {
        return Vec::new();
    };

    for (i, line) in lines.iter().enumerate() {
        let Some(caps) = key_re.captures(line) else {
            continue;
        };
        if &caps[1] != key {
            continue;
        }
        let inline = caps[2].trim();
        if !inline.is_empty() {
            let body = inline
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(inline);
            return body
                .split(',')
                .map(|s| strip_edge_quotes(s.trim()))
                .filter(|s| !s.is_empty())
                .collect();
        }

        // Block list: only consume following, more-indented `- item` lines.
        let mut out = Vec::new();
        for next in lines.iter().skip(i + 1) {
            let trimmed = next.trim();
            if trimmed.is_empty() || next.trim_start().starts_with('#') {
                continue;
            }
            let Some(item) = item_re.captures(next) else {
                break;
            };
            out.push(strip_edge_quotes(item[1].trim()));
        }
        return out;
    }

    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_zip(files: &[(&str, &str, ::zip::CompressionMethod)]) -> Vec<u8> {
        let mut writer = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content, method) in files {
            let options = ::zip::write::SimpleFileOptions::default().compression_method(*method);
            writer.start_file(*name, options).unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn reads_stored_and_deflated_entries() {
        let bytes = make_zip(&[
            ("stored.txt", "hello", ::zip::CompressionMethod::Stored),
            ("deflated.txt", "world world world", ::zip::CompressionMethod::Deflated),
        ]);
        let mut zip = ZipReader::open_buffer(bytes).expect("zip should open");
        assert_eq!(zip.list(), vec!["stored.txt", "deflated.txt"]);
        assert!(zip.has("stored.txt"));
        assert_eq!(zip.read("stored.txt").as_deref(), Some("hello"));
        assert_eq!(
            zip.read("deflated.txt").as_deref(),
            Some("world world world")
        );
        assert!(zip.read("missing.txt").is_none());
    }

    #[test]
    fn oversized_entries_are_rejected() {
        let bytes = make_zip(&[("big.txt", "0123456789", ::zip::CompressionMethod::Stored)]);
        let mut zip = ZipReader::open_buffer(bytes).unwrap();
        assert!(zip.read_with_limit("big.txt", 4).is_none());
        assert_eq!(zip.read_with_limit("big.txt", 10).as_deref(), Some("0123456789"));
    }

    #[test]
    fn yaml_helpers_cover_all_list_styles() {
        let text = "name: MyPlugin\nversion: 1.2.3\nauthor: someone\ndepend: [Vault, PlaceholderAPI]\nsoftdepend:\n  - LuckPerms\nloadbefore: [ProtocolLib]\nprovides: [MyPluginAPI]\n";
        let y = parse_simple_yaml(text);
        assert_eq!(y.get("name").map(String::as_str), Some("MyPlugin"));
        assert_eq!(
            yaml_list(text, "depend"),
            vec!["Vault".to_string(), "PlaceholderAPI".to_string()]
        );
        assert_eq!(yaml_list(text, "softdepend"), vec!["LuckPerms".to_string()]);
        assert_eq!(
            yaml_list(text, "loadbefore"),
            vec!["ProtocolLib".to_string()]
        );
        assert_eq!(
            yaml_list(text, "provides"),
            vec!["MyPluginAPI".to_string()]
        );
        assert!(yaml_list(text, "absent").is_empty());
    }

    #[test]
    fn missing_entries_do_not_panic() {
        let bytes = make_zip(&[("a.txt", "a", ::zip::CompressionMethod::Stored)]);
        let mut zip = ZipReader::open_buffer(bytes).unwrap();
        assert!(zip.read_buffer("nope", 10).is_none());
    }
}
