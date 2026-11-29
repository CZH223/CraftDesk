//! server.properties parser that preserves comments and order.

use std::fs;

use crate::model::PropertiesEntry;
use crate::util;

const IMPORTANT_KEYS: &[&str] = &[
    "motd",
    "server-port",
    "server-ip",
    "max-players",
    "online-mode",
    "difficulty",
    "gamemode",
    "force-gamemode",
    "level-name",
    "level-seed",
    "level-type",
    "pvp",
    "white-list",
    "enforce-whitelist",
    "spawn-protection",
    "view-distance",
    "simulation-distance",
    "player-idle-timeout",
    "allow-flight",
    "allow-nether",
    "hardcore",
    "enable-command-block",
    "enable-rcon",
    "rcon.port",
    "rcon.password",
    "query.port",
    "resource-pack",
    "require-resource-pack",
    "max-world-size",
    "op-permission-level",
    "network-compression-threshold",
];

pub fn parse_properties_file(path: &str) -> Vec<PropertiesEntry> {
    match fs::read(path) {
        Ok(bytes) => parse_properties(&util::read_text_lossy(&bytes)),
        Err(_) => vec![],
    }
}

pub fn parse_properties(raw: &str) -> Vec<PropertiesEntry> {
    let mut entries = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for line in raw.split(['\r', '\n']) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            pending.clear();
            continue;
        }
        if trimmed.starts_with('#') || trimmed.starts_with('!') {
            pending.push(trimmed.to_string());
            continue;
        }
        let (key, value) = match trimmed.find('=') {
            Some(index) => (
                trimmed[..index].trim().to_string(),
                trimmed[index + 1..].to_string(),
            ),
            None => (trimmed.to_string(), String::new()),
        };
        entries.push(PropertiesEntry {
            important: IMPORTANT_KEYS.contains(&key.as_str()),
            key,
            value,
            comment: if pending.is_empty() {
                None
            } else {
                Some(pending.join("\n"))
            },
        });
        pending.clear();
    }
    entries
}

pub fn serialize_properties(entries: &[PropertiesEntry]) -> String {
    let mut lines = Vec::new();
    for entry in entries {
        if let Some(comment) = &entry.comment {
            lines.extend(comment.split('\n').map(str::to_string));
        }
        lines.push(format!("{}={}", entry.key, entry.value));
    }
    format!("{}\n", lines.join("\n"))
}

pub fn write_properties(path: &str, entries: &[PropertiesEntry]) -> Result<(), String> {
    fs::write(path, serialize_properties(entries)).map_err(|err| format!("写入失败: {err}"))
}

pub fn get_property<'a>(entries: &'a [PropertiesEntry], key: &str) -> Option<&'a str> {
    entries
        .iter()
        .find(|entry| entry.key == key)
        .map(|entry| entry.value.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_stay_attached_and_roundtrip() {
        let raw = "# a\nmotd=Hello\n# b\nserver-port=25565\n";
        let entries = parse_properties(raw);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].key, "motd");
        assert_eq!(entries[0].comment.as_deref(), Some("# a"));
        assert_eq!(entries[1].value, "25565");
        assert_eq!(serialize_properties(&entries), "# a\nmotd=Hello\n# b\nserver-port=25565\n");
    }

    #[test]
    fn important_keys_are_marked() {
        let entries = parse_properties("motd=x\nfoo=bar\n");
        assert!(entries[0].important);
        assert!(!entries[1].important);
    }
}
