//! Player avatar fetching.
//!
//! Ported from `src/main/avatars.ts`. Avatars come from mc-heads / Minotar /
//! Crafatar (plus Mineatar), with a disk cache keyed by name + UUID:
//! successful lookups live for 7 days, misses for 1 hour. Fetches are limited
//! to 4 concurrent requests with an 8 second timeout.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::util;

const UA: &str = "CraftDesk/1.0 (Minecraft server manager)";

const TTL: u64 = 7 * 24 * 60 * 60 * 1000;
const MISS_TTL: u64 = 60 * 60 * 1000;
const MAX_PLAYERS: usize = 200;
const CONCURRENCY: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AvatarPlayer {
    pub name: String,
    #[serde(default)]
    pub uuid: Option<String>,
}

fn valid_name(name: &str) -> Option<&str> {
    if name.is_empty() || name.len() > 16 {
        return None;
    }
    if name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        Some(name)
    } else {
        None
    }
}

fn valid_uuid(uuid: Option<&str>) -> Option<String> {
    let uuid = uuid?;
    let clean: String = uuid.chars().filter(|c| *c != '-').collect();
    if clean.len() == 32 && clean.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(clean.to_ascii_lowercase())
    } else {
        None
    }
}

fn data_url(png: &[u8]) -> String {
    format!("data:image/png;base64,{}", BASE64.encode(png))
}

fn cache_hash(name: &str, uuid: Option<&str>) -> String {
    let mut hasher = Sha1::new();
    hasher.update(name.to_lowercase());
    hasher.update(b"|");
    hasher.update(uuid.unwrap_or(""));
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn fetch_head(agent: &ureq::Agent, name: &str, uuid: Option<&str>) -> Option<Vec<u8>> {
    let mut urls = vec![
        format!("https://mc-heads.net/avatar/{name}/64"),
        format!("https://minotar.net/helm/{name}/64.png"),
    ];
    if let Some(uuid) = uuid {
        urls.push(format!(
            "https://api.mineatar.io/head/{uuid}?scale=8&overlay=true"
        ));
        urls.push(format!("https://crafatar.com/avatars/{uuid}?size=64&overlay"));
        urls.push(format!("https://minotar.net/helm/{uuid}/64.png"));
    }

    for url in urls {
        let Ok(response) = agent.get(&url).set("User-Agent", UA).call() else {
            continue;
        };
        let mut buf = Vec::new();
        if response
            .into_reader()
            .take(1024 * 1024 + 1)
            .read_to_end(&mut buf)
            .is_err()
        {
            continue;
        }
        // Only accept a real PNG; error pages must not be cached as avatars.
        if buf.len() < 100 || buf.len() > 1024 * 1024 {
            continue;
        }
        if buf[0..4] != [0x89, 0x50, 0x4e, 0x47] {
            continue;
        }
        return Some(buf);
    }
    None
}

fn one(
    user_data: &Path,
    agent: &ureq::Agent,
    name: &str,
    uuid: Option<&str>,
) -> Option<String> {
    let dir = user_data.join("avatars");
    let hash = cache_hash(name, uuid);
    let png = dir.join(format!("{hash}.png"));
    let miss = dir.join(format!("{hash}.miss"));
    let now = util::now_ms();

    if let Ok(meta) = fs::metadata(&png) {
        if now.saturating_sub(util::mtime_ms(&meta)) < TTL {
            if let Ok(bytes) = fs::read(&png) {
                return Some(data_url(&bytes));
            }
        }
    }
    if let Ok(meta) = fs::metadata(&miss) {
        if now.saturating_sub(util::mtime_ms(&meta)) < MISS_TTL {
            return None;
        }
    }

    let buf = fetch_head(agent, name, uuid);
    if fs::create_dir_all(&dir).is_ok() {
        match &buf {
            Some(bytes) => {
                let _ = fs::write(&png, bytes);
                let _ = fs::remove_file(&miss);
            }
            None => {
                let _ = fs::write(&miss, []);
            }
        }
    }
    buf.map(|bytes| data_url(&bytes))
}

/// Fetch avatars for up to 200 players. Returns a map keyed by player name with
/// either a PNG data URL or `None` when no provider had one.
pub fn get_avatars(
    user_data: &Path,
    players: &[AvatarPlayer],
) -> BTreeMap<String, Option<String>> {
    let mut unique: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for player in players.iter().take(MAX_PLAYERS) {
        let Some(name) = valid_name(&player.name) else {
            continue;
        };
        unique.insert(
            name.to_lowercase(),
            (name.to_string(), valid_uuid(player.uuid.as_deref())),
        );
    }

    let items: Vec<(String, Option<String>)> = unique.into_values().collect();
    let index = AtomicUsize::new(0);
    let results: Mutex<Vec<(String, Option<String>)>> = Mutex::new(Vec::new());

    let workers = CONCURRENCY.min(items.len());
    if workers > 0 {
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).build();
                    loop {
                        let i = index.fetch_add(1, Ordering::SeqCst);
                        if i >= items.len() {
                            break;
                        }
                        let (name, uuid) = &items[i];
                        let value = one(user_data, &agent, name, uuid.as_deref());
                        results
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .push((name.clone(), value));
                    }
                });
            }
        });
    }

    results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .into_iter()
        .collect()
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
            "craftdesk-avatars-{tag}-{}-{stamp}",
            std::process::id()
        ))
    }

    fn player(name: &str) -> AvatarPlayer {
        AvatarPlayer {
            name: name.into(),
            uuid: None,
        }
    }

    #[test]
    fn name_and_uuid_validation() {
        assert_eq!(valid_name("Steve"), Some("Steve"));
        assert_eq!(valid_name("a_1"), Some("a_1"));
        assert!(valid_name("").is_none());
        assert!(valid_name("name-with-dash").is_none());
        assert!(valid_name("abcdefghijklmnopq").is_none());

        assert_eq!(
            valid_uuid(Some("550E8400-E29B-41D4-A716-446655440000")),
            Some("550e8400e29b41d4a716446655440000".into())
        );
        assert!(valid_uuid(None).is_none());
        assert!(valid_uuid(Some("nope")).is_none());
    }

    #[test]
    fn fresh_disk_cache_avoids_the_network() {
        let dir = temp_dir("hit");
        let avatars = dir.join("avatars");
        fs::create_dir_all(&avatars).unwrap();
        let name = "Steve";
        let hash = cache_hash(name, None);
        let png = avatars.join(format!("{hash}.png"));
        let mut bytes = vec![0x89, 0x50, 0x4e, 0x47];
        bytes.extend(std::iter::repeat_n(0, 120));
        fs::write(&png, &bytes).unwrap();

        let out = get_avatars(&dir, &[player(name)]);
        let value = out.get(name).expect("keyed by player name");
        assert!(value
            .as_ref()
            .expect("cached avatar")
            .starts_with("data:image/png;base64,"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn fresh_miss_cache_returns_none_without_the_network() {
        let dir = temp_dir("miss");
        let avatars = dir.join("avatars");
        fs::create_dir_all(&avatars).unwrap();
        let name = "Alex";
        let hash = cache_hash(name, None);
        fs::write(avatars.join(format!("{hash}.miss")), []).unwrap();

        let out = get_avatars(&dir, &[player(name)]);
        assert_eq!(out.get(name), Some(&None));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_names_are_ignored() {
        let dir = temp_dir("invalid");
        let out = get_avatars(&dir, &[player("bad name!"), player("")]);
        assert!(out.is_empty());
    }
}
