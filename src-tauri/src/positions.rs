//! Online player positions from RCON or latest.log.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};

use crate::rcon::{read_rcon_config, RconClient};
use crate::util;

#[derive(Clone, Debug)]
pub struct LogOnline {
    pub name: String,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub z: Option<f64>,
}

pub fn normalize_dimension(raw: &str) -> String {
    let value = raw.strip_prefix("minecraft:").unwrap_or(raw);
    match value {
        "overworld" => "overworld",
        "the_nether" | "nether" => "nether",
        "the_end" | "end" => "end",
        other => other,
    }
    .to_string()
}

pub enum DataGet {
    Pos { name: String, x: f64, y: f64, z: f64 },
    Dimension { name: String, dimension: String },
}

pub fn parse_data_get_line(text: &str) -> Option<DataGet> {
    let clean = Regex::new(r"^\[[^\]]+\]:\s*")
        .ok()?
        .replace(text, "")
        .replace("§", "");
    let clean = Regex::new(r"§.")
        .ok()
        .map(|re| re.replace_all(&clean, "").to_string())
        .unwrap_or(clean)
        .trim()
        .to_string();
    let caps = Regex::new(r"^([A-Za-z0-9_]{1,16}) has the following entity data: (.+)$")
        .ok()?
        .captures(&clean)?;
    let name = caps[1].to_string();
    let rest = caps[2].trim();
    if rest.starts_with('[') {
        let inside = Regex::new(r"^\[([^\]]+)\]").ok()?.captures(rest)?[1].to_string();
        let nums: Vec<f64> = inside
            .split(',')
            .map(|value| value.trim().trim_end_matches('d').parse::<f64>())
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        if nums.len() < 3 {
            return None;
        }
        return Some(DataGet::Pos {
            name,
            x: nums[0],
            y: nums[1],
            z: nums[2],
        });
    }
    let dim = Regex::new(r#"^"?((?:[a-z0-9_.-]+:)?[a-z0-9_/.-]+)"?$"#)
        .ok()?
        .captures(rest)?[1]
        .to_string();
    Some(DataGet::Dimension {
        name,
        dimension: normalize_dimension(&dim),
    })
}

pub fn parse_list_output(text: &str) -> Vec<String> {
    let clean = Regex::new(r"§.")
        .ok()
        .map(|re| re.replace_all(text, "").to_string())
        .unwrap_or_else(|| text.to_string());
    let clean = clean.trim();
    let idx = clean
        .rfind(':')
        .or_else(|| clean.rfind('：'))
        .unwrap_or(0);
    clean[idx + 1..]
        .split(',')
        .map(str::trim)
        .filter(|name| {
            (1..=16).contains(&name.len())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .map(str::to_string)
        .collect()
}

pub fn parse_log_online(text: &str) -> Vec<LogOnline> {
    let mut online: HashMap<String, LogOnline> = HashMap::new();
    for line in text.lines() {
        if line.contains("Stopping server") || line.contains("Stopping the server") {
            online.clear();
            continue;
        }
        if let Some(caps) = Regex::new(
            r"([A-Za-z0-9_]{1,16})\[[^\]]*\] logged in with entity id \d+ at \(([-\d.]+), ([-\d.]+), ([-\d.]+)\)",
        )
        .ok()
        .and_then(|re| re.captures(line))
        {
            online.insert(
                caps[1].to_string(),
                LogOnline {
                    name: caps[1].to_string(),
                    x: caps[2].parse().ok(),
                    y: caps[3].parse().ok(),
                    z: caps[4].parse().ok(),
                },
            );
            continue;
        }
        if let Some(caps) = Regex::new(r": ([A-Za-z0-9_]{1,16}) joined the game")
            .ok()
            .and_then(|re| re.captures(line))
        {
            online
                .entry(caps[1].to_string())
                .or_insert_with(|| LogOnline {
                    name: caps[1].to_string(),
                    x: None,
                    y: None,
                    z: None,
                });
        }
        if let Some(caps) = Regex::new(r": ([A-Za-z0-9_]{1,16}) (?:left the game|lost connection)")
            .ok()
            .and_then(|re| re.captures(line))
        {
            online.remove(&caps[1]);
        }
        if let Some(caps) = Regex::new(r"Disconnecting ([A-Za-z0-9_]{1,16}) ")
            .ok()
            .and_then(|re| re.captures(line))
        {
            online.remove(&caps[1]);
        }
    }
    online.into_values().collect()
}

fn read_log_tail(core: &str) -> String {
    let text = util::read_tail(&Path::new(core).join("logs").join("latest.log"), 4 * 1024 * 1024);
    match text.rfind("Starting minecraft server version") {
        Some(index) => text[index..].to_string(),
        None => text,
    }
}

pub fn log_online_names(core: &str) -> Vec<String> {
    if core.is_empty() {
        return vec![];
    }
    parse_log_online(&read_log_tail(core))
        .into_iter()
        .map(|player| player.name)
        .collect()
}

fn read_uuid_map(players_dir: &str, names: &[String]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(bytes) = fs::read(Path::new(players_dir).join("usercache.json")) else {
        return out;
    };
    let Ok(list) = serde_json::from_slice::<Vec<Value>>(&bytes) else {
        return out;
    };
    let wanted: std::collections::HashSet<String> =
        names.iter().map(|name| name.to_ascii_lowercase()).collect();
    for entry in list {
        if let (Some(name), Some(uuid)) = (
            entry.get("name").and_then(Value::as_str),
            entry.get("uuid").and_then(Value::as_str),
        ) {
            if wanted.contains(&name.to_ascii_lowercase()) {
                out.insert(name.to_ascii_lowercase(), uuid.to_string());
            }
        }
    }
    out
}

fn position_json(
    name: &str,
    x: f64,
    y: f64,
    z: f64,
    dimension: &str,
    uuids: &HashMap<String, String>,
) -> Value {
    json!({
        "name": name,
        "uuid": uuids.get(&name.to_ascii_lowercase()),
        "x": x,
        "y": y,
        "z": z,
        "dimension": dimension
    })
}

pub fn poll_log_positions(core_dir: &str, players_dir: &str) -> Vec<Value> {
    if core_dir.is_empty() {
        return vec![];
    }
    let online = parse_log_online(&read_log_tail(core_dir));
    let names: Vec<String> = online.iter().map(|p| p.name.clone()).collect();
    let uuids = read_uuid_map(players_dir, &names);
    online
        .into_iter()
        .filter_map(|player| {
            Some(position_json(
                &player.name,
                player.x?,
                player.y?,
                player.z?,
                "overworld",
                &uuids,
            ))
        })
        .collect()
}

pub async fn poll_rcon_positions(properties_path: &str, players_dir: &str) -> Vec<Value> {
    let Some(config) = read_rcon_config(properties_path) else {
        return vec![];
    };
    let Ok(mut client) = RconClient::open(&config, Duration::from_secs(3)).await else {
        return vec![];
    };
    let Ok(list) = client.command("list").await else {
        return vec![];
    };
    let names = parse_list_output(&list);
    if names.is_empty() {
        return vec![];
    }
    let mut found: HashMap<String, (Option<(f64, f64, f64)>, Option<String>)> = HashMap::new();
    for name in &names {
        let pos = client.command(&format!("data get entity {name} Pos")).await;
        let dim = client.command(&format!("data get entity {name} Dimension")).await;
        for line in [pos.ok(), dim.ok()].into_iter().flatten() {
            if let Some(parsed) = parse_data_get_line(&line) {
                let entry = found.entry(match &parsed {
                    DataGet::Pos { name, .. } | DataGet::Dimension { name, .. } => name.clone(),
                }).or_default();
                match parsed {
                    DataGet::Pos { x, y, z, .. } => entry.0 = Some((x, y, z)),
                    DataGet::Dimension { dimension, .. } => entry.1 = Some(dimension),
                }
            }
        }
    }
    let uuids = read_uuid_map(players_dir, &names);
    let mut out = Vec::new();
    for name in names {
        let Some((Some((x, y, z)), Some(dimension))) = found.get(&name) else {
            continue;
        };
        out.push(position_json(&name, *x, *y, *z, dimension, &uuids));
    }
    out
}

// A tiny cache shared by the map IPC layer: 3 seconds, one in-flight request.
pub type PositionCache = std::sync::Mutex<HashMap<String, (Instant, Vec<Value>)>>;

pub fn cached(cache: &PositionCache, id: &str) -> Option<Vec<Value>> {
    let guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    guard
        .get(id)
        .filter(|(at, _)| at.elapsed() < Duration::from_secs(3))
        .map(|(_, list)| list.clone())
}

pub fn store(cache: &PositionCache, id: &str, list: Vec<Value>) {
    cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(id.into(), (Instant::now(), list));
}

pub fn forget(cache: &PositionCache, id: &str) {
    cache
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pos_and_dimension() {
        match parse_data_get_line("Steve has the following entity data: [-211.5d, 64.0d, 224.25d]").unwrap() {
            DataGet::Pos { x, y, z, .. } => {
                assert!((x + 211.5).abs() < 0.01);
                assert!((y - 64.0).abs() < 0.01);
                assert!((z - 224.25).abs() < 0.01);
            }
            _ => panic!("expected pos"),
        }
        match parse_data_get_line("Steve has the following entity data: \"minecraft:the_nether\"").unwrap() {
            DataGet::Dimension { dimension, .. } => assert_eq!(dimension, "nether"),
            _ => panic!("expected dimension"),
        }
    }

    #[test]
    fn parses_list_output() {
        assert_eq!(
            parse_list_output("There are 2 of a max of 20 players online: Steve, Alex"),
            vec!["Steve", "Alex"]
        );
    }

    #[test]
    fn replay_log_counts_join_and_leave() {
        let log = "Starting minecraft server version 1.21.1\n\
                   Steve[/127.0.0.1:1] logged in with entity id 1 at (1.0, 2.0, 3.0)\n\
                   System chat: Steve joined the game\n\
                   System chat: Alex joined the game\n\
                   System chat: Alex left the game\n";
        let online = parse_log_online(log);
        assert_eq!(online.len(), 1);
        assert_eq!(online[0].name, "Steve");
    }
}
