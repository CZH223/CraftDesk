//! Small shared helpers: paths, encoding, text reads, file sizes.

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::net::ToSocketAddrs;
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn mtime_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Lexically normalise a path without touching the filesystem.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Resolve `rel` inside `root`; return `None` for traversal attempts.
pub fn safe_join(root: &str, rel: &str) -> Option<PathBuf> {
    if root.is_empty() {
        return None;
    }
    let base = normalize_path(Path::new(root));
    let full = normalize_path(&base.join(rel));
    let inside = |base: &Path, candidate: &Path| {
        let base_s = base.to_string_lossy().to_lowercase();
        let full_s = candidate.to_string_lossy().to_lowercase();
        full_s == base_s
            || full_s.starts_with(&format!("{base_s}\\"))
            || full_s.starts_with(&format!("{base_s}/"))
    };
    if !inside(&base, &full) {
        return None;
    }

    // Lexical checks catch "../", but a junction/symlink inside the server
    // directory can still point outside. Canonicalise existing targets (or
    // their parent for new files) as a second gate.
    if let Ok(canon_base) = base.canonicalize() {
        if let Ok(canon_full) = full.canonicalize() {
            if !inside(&canon_base, &canon_full) {
                return None;
            }
        } else if let Some(parent) = full.parent() {
            if let Ok(canon_parent) = parent.canonicalize() {
                if !inside(&canon_base, &canon_parent) {
                    return None;
                }
            }
        }
    }
    Some(full)
}

/// Reject non-HTTP(S) and loopback/private download targets. Registry
/// responses are external data; they should not become an SSRF primitive.
pub fn safe_download_url(raw: &str) -> Result<(), String> {
    let url = url::Url::parse(raw).map_err(|_| "下载地址不合法".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("下载地址协议不正确".into());
    }
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if host.is_empty() || host == "localhost" || host.ends_with(".localhost") {
        return Err("不允许下载本机地址".into());
    }
    fn blocked(ip: std::net::IpAddr) -> bool {
        match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
            }
            std::net::IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return blocked(std::net::IpAddr::V4(v4));
                }
                let first = v6.segments()[0];
                let first_byte = (first >> 8) as u8;
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (first_byte & 0xfe) == 0xfc // fc00::/7
                    || (first & 0xffc0) == 0xfe80 // fe80::/10
                    || first_byte == 0xff // multicast
            }
        }
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        if blocked(ip) {
            return Err("不允许下载内网地址".into());
        }
    } else if let Ok(mut addresses) = (host.as_str(), 80u16).to_socket_addrs() {
        if addresses.any(|address| blocked(address.ip())) {
            return Err("不允许下载内网地址".into());
        }
    }
    Ok(())
}

/// A single file name safe to join under a directory. Rejects separators,
/// drive prefixes, traversal and control characters.
pub fn safe_file_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        return None;
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c as u32 == 92 || matches!(c, '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return None;
    }
    Some(trimmed.to_string())
}

pub fn to_rel(root: &str, full: &Path) -> String {
    let root = normalize_path(Path::new(root));
    match full.strip_prefix(&root) {
        Ok(rest) => rest.to_string_lossy().replace('\\', "/"),
        Err(_) => full.to_string_lossy().replace('\\', "/"),
    }
}

pub fn path_exists(path: &Path) -> bool {
    path.exists()
}

pub fn read_text_lossy(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let (cow, _, _) = encoding_rs::GBK.decode(bytes);
            cow.into_owned()
        }
    }
}

pub fn strip_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

pub const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;

pub struct ReadText {
    pub content: String,
    pub size: u64,
    pub truncated: bool,
    pub binary: bool,
}

pub fn read_text_file(root: &str, rel: &str) -> ReadText {
    let Some(full) = safe_join(root, rel) else {
        return ReadText {
            content: String::new(),
            size: 0,
            truncated: false,
            binary: false,
        };
    };
    let Ok(meta) = fs::metadata(&full) else {
        return ReadText {
            content: String::new(),
            size: 0,
            truncated: false,
            binary: false,
        };
    };
    let truncated = meta.len() > MAX_TEXT_BYTES;
    let file = match fs::File::open(&full) {
        Ok(file) => file,
        Err(_) => {
            return ReadText {
                content: String::new(),
                size: meta.len(),
                truncated,
                binary: false,
            }
        }
    };
    let mut buf = Vec::with_capacity(meta.len().min(MAX_TEXT_BYTES) as usize);
    if file.take(MAX_TEXT_BYTES).read_to_end(&mut buf).is_err() {
        return ReadText {
            content: String::new(),
            size: meta.len(),
            truncated,
            binary: false,
        };
    }
    let probe = &buf[..buf.len().min(8192)];
    if probe.contains(&0) {
        return ReadText {
            content: String::new(),
            size: meta.len(),
            truncated,
            binary: true,
        };
    }
    let mut content = String::from_utf8_lossy(&buf).into_owned();
    let bad = content.matches('\u{fffd}').count();
    if bad > 2 {
        let (gbk, _, _) = encoding_rs::GBK.decode(&buf);
        let gbk = gbk.into_owned();
        if gbk.matches('\u{fffd}').count() < bad {
            content = gbk;
        }
    }
    ReadText {
        content: strip_bom(&content).to_string(),
        size: meta.len(),
        truncated,
        binary: false,
    }
}

pub fn write_text_file(root: &str, rel: &str, content: &str) -> Result<(), String> {
    let full = safe_join(root, rel).ok_or_else(|| "路径越界".to_string())?;
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("创建目录失败: {err}"))?;
    }
    fs::write(&full, content).map_err(|err| format!("写入文件失败: {err}"))
}

pub struct DirSize {
    pub bytes: u64,
    pub files: u64,
    pub partial: bool,
}

pub fn dir_size(abs_dir: &Path, budget_ms: u64) -> DirSize {
    let deadline = Instant::now() + std::time::Duration::from_millis(budget_ms);
    let mut bytes = 0u64;
    let mut files = 0u64;
    let mut partial = false;
    let mut stack = vec![abs_dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        if Instant::now() > deadline {
            partial = true;
            break;
        }
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let p = entry.path();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    bytes = bytes.saturating_add(meta.len());
                    files += 1;
                }
            }
        }
    }
    DirSize {
        bytes,
        files,
        partial,
    }
}

pub fn read_tail(path: &Path, bytes: u64) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return String::new();
    };
    if meta.len() == 0 {
        return String::new();
    }
    let start = meta.len().saturating_sub(bytes);
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    read_text_lossy(&buf)
}

/// Split a command line into args, respecting single/double quotes.
pub fn split_args(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub fn strip_ansi(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            while let Some(&next) = chars.peek() {
                chars.next();
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

pub fn is_probably_text(name: &str) -> bool {
    const TEXT_EXT: &[&str] = &[
        "txt", "log", "json", "yml", "yaml", "properties", "toml", "conf", "cfg", "ini", "md",
        "sh", "bat", "cmd", "html", "css", "js", "ts", "xml", "csv", "env", "gitignore",
    ];
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(name);
    if matches!(
        base,
        "eula.txt" | "banned-ips.json" | "server.properties" | "README" | "LICENSE"
    ) {
        return true;
    }
    Path::new(base)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| TEXT_EXT.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}


/// 用系统默认程序打开链接、文件夹或文件。
#[cfg(windows)]
pub fn shell_open(target: &str) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let op: Vec<u16> = std::ffi::OsStr::new("open")
        .encode_wide()
        .chain(Some(0))
        .collect();
    let file: Vec<u16> = std::ffi::OsStr::new(target)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize > 32 {
        Ok(())
    } else {
        Err(format!("无法打开：{target}"))
    }
}

#[cfg(not(windows))]
pub fn shell_open(target: &str) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(target)
        .spawn()
        .map(|_| ())
        .map_err(|err| err.to_string())
}

/// 在资源管理器中选中文件；传入目录时直接打开它。
#[cfg(windows)]
pub fn shell_reveal(path: &str) -> Result<(), String> {
    if Path::new(path).is_dir() {
        return shell_open(path);
    }
    std::process::Command::new("explorer.exe")
        .arg(format!("/select,{path}"))
        .spawn()
        .map(|_| ())
        .map_err(|err| err.to_string())
}

#[cfg(not(windows))]
pub fn shell_reveal(path: &str) -> Result<(), String> {
    let parent = Path::new(path).parent().unwrap_or(Path::new(path));
    shell_open(&parent.to_string_lossy())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_join_blocks_traversal() {
        let root = if cfg!(windows) { "C:\\srv\\a" } else { "/srv/a" };
        assert!(safe_join(root, "server.properties").is_some());
        assert!(safe_join(root, "../secret").is_none());
        assert!(safe_join(root, "..\\secret").is_none());
    }

    #[test]
    fn split_args_handles_quotes() {
        assert_eq!(
            split_args(r#"-Xmx4G "-Dfoo=a b" nogui"#),
            vec!["-Xmx4G", "-Dfoo=a b", "nogui"]
        );
    }

    #[test]
    fn gbk_falls_back() {
        let (gbk, _, _) = encoding_rs::GBK.encode("服务器");
        assert_eq!(read_text_lossy(&gbk), "服务器");
    }

    #[test]
    fn ansi_is_removed() {
        assert_eq!(strip_ansi("\u{1b}[32mOK\u{1b}[0m"), "OK");
    }
}
