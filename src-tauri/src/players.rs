//! ops.json / whitelist.json / banned-players.json / usercache.json.

use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use crate::model::PlayerRecord;

fn read_json_array(path: &Path) -> Vec<Value> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
}

fn write_json_array(path: &Path, data: &[Value]) -> Result<(), String> {
    let text = serde_json::to_string_pretty(data).map_err(|err| err.to_string())?;
    fs::write(path, text).map_err(|err| format!("写入失败: {err}"))
}

fn entry_name(entry: &Value) -> Option<&str> {
    entry.get("name").and_then(Value::as_str)
}

pub fn list_players(dir: &str, online: &[String]) -> Vec<PlayerRecord> {
    if dir.is_empty() {
        return vec![];
    }
    let base = Path::new(dir);
    let ops = read_json_array(&base.join("ops.json"));
    let whitelist = read_json_array(&base.join("whitelist.json"));
    let banned = read_json_array(&base.join("banned-players.json"));
    let cache = read_json_array(&base.join("usercache.json"));

    let mut map: std::collections::HashMap<String, PlayerRecord> = std::collections::HashMap::new();
    fn ensure<'a>(
        map: &'a mut std::collections::HashMap<String, PlayerRecord>,
        name: &str,
    ) -> &'a mut PlayerRecord {
        map.entry(name.to_string()).or_insert_with(|| PlayerRecord {
            name: name.to_string(),
            online: false,
            op: false,
            whitelisted: false,
            banned: false,
            uuid: None,
        })
    }

    for entry in &cache {
        if let Some(name) = entry_name(entry) {
            let record = ensure(&mut map, name);
            record.uuid = entry.get("uuid").and_then(Value::as_str).map(str::to_string);
        }
    }
    for entry in &whitelist {
        if let Some(name) = entry_name(entry) {
            ensure(&mut map, name).whitelisted = true;
        }
    }
    for entry in &banned {
        if let Some(name) = entry_name(entry) {
            ensure(&mut map, name).banned = true;
        }
    }
    for entry in &ops {
        if let Some(name) = entry_name(entry) {
            ensure(&mut map, name).op = true;
        }
    }
    for name in online {
        ensure(&mut map, name).online = true;
    }

    let mut list: Vec<PlayerRecord> = map.into_values().collect();
    list.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| b.op.cmp(&a.op))
            .then_with(|| b.whitelisted.cmp(&a.whitelisted))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    list
}

fn lookup_uuid(dir: &Path, name: &str) -> String {
    read_json_array(&dir.join("usercache.json"))
        .iter()
        .find(|entry| {
            entry_name(entry)
                .map(|n| n.eq_ignore_ascii_case(name))
                .unwrap_or(false)
        })
        .and_then(|entry| entry.get("uuid").and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

fn toggle(dir: &str, name: &str, file: &str, value: bool, make: impl Fn(&str, &str) -> Value) -> Result<(), String> {
    let base = Path::new(dir);
    let path = base.join(file);
    let mut list = read_json_array(&path);
    let index = list.iter().position(|entry| {
        entry_name(entry)
            .map(|n| n.eq_ignore_ascii_case(name))
            .unwrap_or(false)
    });
    match (value, index) {
        (true, None) => {
            let uuid = lookup_uuid(base, name);
            list.push(make(name, &uuid));
        }
        (false, Some(index)) => {
            list.remove(index);
        }
        _ => {}
    }
    write_json_array(&path, &list)
}

pub fn set_op(dir: &str, name: &str, value: bool) -> Result<(), String> {
    toggle(dir, name, "ops.json", value, |name, uuid| {
        json!({ "uuid": uuid, "name": name, "level": 4, "bypassesPlayerLimit": false })
    })
}

pub fn set_whitelist(dir: &str, name: &str, value: bool) -> Result<(), String> {
    toggle(dir, name, "whitelist.json", value, |name, uuid| {
        json!({ "uuid": uuid, "name": name })
    })
}

pub fn set_banned(dir: &str, name: &str, value: bool) -> Result<(), String> {
    toggle(dir, name, "banned-players.json", value, |name, uuid| {
        json!({
            "uuid": uuid,
            "name": name,
            "created": "",
            "source": "CraftDesk",
            "expires": "forever",
            "reason": "手动封禁"
        })
    })
}
