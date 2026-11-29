//! Local image validation and remote image fetching.
//!
//! Ported from `src/main/images.ts`. Everything here is filesystem/synchronous
//! HTTP only — no Tauri or `AppHandle` involvement.

use std::collections::VecDeque;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use url::Url;

const UA: &str = "CraftDesk/1.0 (Minecraft server manager)";

/// Extensions that are accepted as images, without the leading dot.
pub const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "bmp"];

pub const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

const MAX_REMOTE_ICON_BYTES: u64 = 5 * 1024 * 1024;
const REMOTE_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum number of remote images kept in the in-memory LRU.
pub const REMOTE_CACHE_MAX: usize = 120;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageMeta {
    /// MIME type, serialized as `type` to match the TS shape.
    #[serde(rename = "type")]
    pub mime: String,
    /// Extension including the leading dot, e.g. `.png`.
    pub ext: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageData {
    pub data_url: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchedImage {
    pub data_url: String,
    pub bytes: u64,
    pub cached: bool,
}

fn mime_for_ext(ext: &str) -> Option<&'static str> {
    match ext {
        ".png" => Some("image/png"),
        ".jpg" | ".jpeg" => Some("image/jpeg"),
        ".webp" => Some("image/webp"),
        ".gif" => Some("image/gif"),
        ".bmp" => Some("image/bmp"),
        _ => None,
    }
}

fn lower_ext(file: &Path) -> String {
    file.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .unwrap_or_default()
}

/// MIME type for a path, or a user-facing error for unsupported extensions.
pub fn image_mime(file: &Path) -> Result<&'static str, String> {
    let ext = lower_ext(file);
    mime_for_ext(&ext).ok_or_else(|| {
        let shown = if ext.is_empty() {
            "(没有扩展名)".to_string()
        } else {
            ext
        };
        format!("不支持的图片格式：{shown}，请用 {}", IMAGE_EXTS.join(" / "))
    })
}

/// Validate an image file: allowed extension, regular file, non-empty, <= 32 MB.
pub fn validate_image(file: &Path) -> Result<ImageMeta, String> {
    let ext = lower_ext(file);
    let mime = mime_for_ext(&ext).ok_or_else(|| {
        let shown = if ext.is_empty() {
            "(没有扩展名)".to_string()
        } else {
            ext.clone()
        };
        format!("不支持的图片格式：{shown}，请用 {}", IMAGE_EXTS.join(" / "))
    })?;

    let meta = fs::metadata(file).map_err(|_| "找不到这个文件".to_string())?;
    if !meta.is_file() {
        return Err("选中的不是文件".into());
    }
    if meta.len() == 0 {
        return Err("这个文件是空的".into());
    }
    if meta.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "图片太大了（{:.1} MB），请换一张 {} MB 以内的",
            meta.len() as f64 / 1024.0 / 1024.0,
            MAX_IMAGE_BYTES / 1024 / 1024
        ));
    }
    Ok(ImageMeta {
        mime: mime.to_string(),
        ext,
        bytes: meta.len(),
    })
}

/// Read a validated image as a base64 data URL.
pub fn read_image_data_url(file: &Path) -> Result<ImageData, String> {
    let meta = validate_image(file)?;
    let bytes = fs::read(file).map_err(|err| format!("读取文件失败: {err}"))?;
    Ok(ImageData {
        data_url: format!("data:{};base64,{}", meta.mime, BASE64.encode(&bytes)),
        bytes: bytes.len() as u64,
    })
}

// ---------------------------------------------------------------- 网络图片

/// Only `https:` image URLs are accepted. This is intentionally pure so it can
/// be asserted offline.
pub fn assert_remote_image_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| {
        format!(
            "图片地址不合法：{}",
            if raw.is_empty() { "(空)" } else { raw }
        )
    })?;
    if url.scheme() != "https" {
        return Err(format!(
            "只允许 https 图片地址，收到的是 {}:",
            url.scheme()
        ));
    }
    Ok(url)
}

struct RemoteCache {
    /// Front = least recently used, back = most recently used.
    entries: VecDeque<(String, ImageData)>,
}

fn cache() -> &'static Mutex<RemoteCache> {
    static CACHE: OnceLock<Mutex<RemoteCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(RemoteCache {
            entries: VecDeque::new(),
        })
    })
}

fn lock_cache() -> std::sync::MutexGuard<'static, RemoteCache> {
    cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cache_get(key: &str) -> Option<ImageData> {
    let mut guard = lock_cache();
    let pos = guard.entries.iter().position(|(k, _)| k == key)?;
    let entry = guard.entries.remove(pos)?;
    let value = entry.1.clone();
    guard.entries.push_back(entry);
    Some(value)
}

fn cache_put(key: String, data: ImageData) {
    let mut guard = lock_cache();
    if let Some(pos) = guard.entries.iter().position(|(k, _)| *k == key) {
        guard.entries.remove(pos);
    }
    guard.entries.push_back((key, data));
    while guard.entries.len() > REMOTE_CACHE_MAX {
        guard.entries.pop_front();
    }
}

/// Drop the in-memory remote image cache. Mostly useful for tests.
pub fn clear_remote_cache() {
    lock_cache().entries.clear();
}

/// Download a remote image (https only, <= 5 MB) and return it as a data URL.
pub fn fetch_image_data_url(raw: &str) -> Result<FetchedImage, String> {
    let url = assert_remote_image_url(raw)?;
    let key = url.as_str().to_string();

    if let Some(hit) = cache_get(&key) {
        return Ok(FetchedImage {
            data_url: hit.data_url,
            bytes: hit.bytes,
            cached: true,
        });
    }

    let agent = ureq::AgentBuilder::new().timeout(REMOTE_TIMEOUT).build();
    let response = match agent
        .get(&key)
        .set("User-Agent", UA)
        .call()
    {
        Ok(response) => response,
        Err(ureq::Error::Status(code, _)) => {
            return Err(format!("图片下载失败：HTTP {code}"));
        }
        Err(err) => return Err(format!("图片下载失败：{err}")),
    };

    let content_type = response
        .header("content-type")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if !content_type.starts_with("image/") {
        return Err(format!(
            "这个地址返回的不是图片（{}）",
            if content_type.is_empty() {
                "没有 content-type"
            } else {
                &content_type
            }
        ));
    }

    let declared = response
        .header("content-length")
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    if declared > MAX_REMOTE_ICON_BYTES {
        return Err(format!(
            "图片太大（{:.1} MB），已跳过",
            declared as f64 / 1024.0 / 1024.0
        ));
    }

    let mut buf = Vec::new();
    response
        .into_reader()
        .take(MAX_REMOTE_ICON_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| format!("图片下载失败：{err}"))?;
    if buf.len() as u64 > MAX_REMOTE_ICON_BYTES {
        return Err(format!(
            "图片太大（{:.1} MB），已跳过",
            buf.len() as f64 / 1024.0 / 1024.0
        ));
    }

    let data = ImageData {
        data_url: format!("data:{content_type};base64,{}", BASE64.encode(&buf)),
        bytes: buf.len() as u64,
    };
    cache_put(key, data.clone());
    Ok(FetchedImage {
        data_url: data.data_url,
        bytes: data.bytes,
        cached: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "craftdesk-images-{tag}-{}-{stamp}",
            std::process::id()
        ))
    }

    #[test]
    fn extension_whitelist_and_validation() {
        let dir = temp_dir("validate");
        fs::create_dir_all(&dir).unwrap();

        let png = dir.join("a.PNG");
        fs::write(&png, b"\x89PNG\r\n\x1a\nfake").unwrap();
        let meta = validate_image(&png).expect("png accepted");
        assert_eq!(meta.mime, "image/png");
        assert_eq!(meta.ext, ".png");

        let empty = dir.join("empty.jpg");
        fs::write(&empty, []).unwrap();
        assert!(validate_image(&empty).is_err());

        let bad = dir.join("secrets.env");
        fs::write(&bad, b"x").unwrap();
        assert!(validate_image(&bad).is_err());

        let noext = dir.join("noext");
        fs::write(&noext, b"x").unwrap();
        assert!(validate_image(&noext).is_err());

        assert!(validate_image(&dir.join("missing.png")).is_err());
        assert!(validate_image(&dir).is_err());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn read_image_data_url_matches_mime() {
        let dir = temp_dir("dataurl");
        fs::create_dir_all(&dir).unwrap();
        let gif = dir.join("icon.gif");
        fs::write(&gif, b"GIF89a").unwrap();
        let data = read_image_data_url(&gif).unwrap();
        assert!(data.data_url.starts_with("data:image/gif;base64,"));
        assert_eq!(data.bytes, 6);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn remote_urls_must_be_https() {
        assert!(assert_remote_image_url("https://example.com/a.png").is_ok());
        assert!(assert_remote_image_url("http://example.com/a.png").is_err());
        assert!(assert_remote_image_url("file:///etc/passwd").is_err());
        assert!(assert_remote_image_url("data:image/png;base64,AAAA").is_err());
        assert!(assert_remote_image_url("").is_err());
        assert!(assert_remote_image_url("not a url").is_err());
    }

    #[test]
    fn cache_is_an_lru_of_at_most_120_entries() {
        clear_remote_cache();
        for i in 0..REMOTE_CACHE_MAX {
            cache_put(
                format!("k{i}"),
                ImageData {
                    data_url: format!("data:{i}"),
                    bytes: i as u64,
                },
            );
        }
        // Touch k0 so the next insertion must evict k1, not k0.
        assert!(cache_get("k0").is_some());
        cache_put(
            "fresh".into(),
            ImageData {
                data_url: "data:fresh".into(),
                bytes: 0,
            },
        );
        assert!(cache_get("k0").is_some(), "recently used entry stays");
        assert!(cache_get("k1").is_none(), "least recently used is evicted");
        assert!(cache_get("fresh").is_some());
        assert_eq!(lock_cache().entries.len(), REMOTE_CACHE_MAX);
        clear_remote_cache();
    }
}
