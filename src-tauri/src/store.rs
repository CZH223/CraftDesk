//! craftdesk.json 的极简持久化。
//!
//! 骨架阶段刻意保持与 Electron 版相同的磁盘格式：`version / servers / settings`。
//! 读写使用 serde_json::Value，未知字段原样保留，后续逐模块迁移时不会丢用户配置。

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use uuid::Uuid;

pub fn default_settings() -> Value {
    json!({
        "javaPath": "",
        "javaList": [],
        "pythonPath": "",
        "pythonList": [],
        "defaultMemoryMin": 1024,
        "defaultMemoryMax": 4096,
        "defaultJvmArgs": "-XX:+UseG1GC -XX:+ParallelRefProcEnabled -XX:MaxGCPauseMillis=200",
        "closeToTray": true,
        "stopOnExit": true,
        "maxLogLines": 4000,
        "curseforgeApiKey": "",
        "theme": "dark",
        "accentColor": "#3ddc73",
        "themeTransitionMs": 200,
        "sideWidth": 300,
        "panelWidth": 360,
        "backgroundImage": "",
        "backgroundOpacity": 1.0,
        "surfaceOpacity": 0.86
    })
}

pub fn default_server() -> Value {
    json!({
        "id": "",
        "name": "新服务器",
        "dir": "",
        "jar": "server.jar",
        "startScript": "",
        "launchArgs": "",
        "pythonPath": "",
        "javaPath": "",
        "memoryMin": 1024,
        "memoryMax": 4096,
        "jvmArgs": "",
        "serverArgs": "nogui",
        "kind": "unknown",
        "mcVersion": "",
        "coreDir": "",
        "mcdr": false,
        "pluginsDir": "",
        "modsDir": "",
        "autoRestart": false,
        "createdAt": 0,
        "lastStartedAt": 0,
        "totalUptime": 0,
        "color": "",
        "icon": "",
        "note": "",
        "order": 0,
        "networkId": "",
        "networkAlias": ""
    })
}

fn default_data() -> Value {
    json!({
        "version": 1,
        "servers": [],
        "settings": default_settings()
    })
}

fn overlay(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(base_map), Value::Object(patch_map)) => {
            for (key, value) in patch_map {
                match base_map.get_mut(key) {
                    Some(slot) if slot.is_object() && value.is_object() => overlay(slot, value),
                    Some(slot) => *slot = value.clone(),
                    None => {
                        base_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (slot, value) => *slot = value.clone(),
    }
}

pub fn normalize_server(server: &Value) -> Value {
    let mut merged = default_server();
    overlay(&mut merged, server);
    if merged
        .get("id")
        .and_then(Value::as_str)
        .map(str::is_empty)
        .unwrap_or(true)
    {
        if let Some(obj) = merged.as_object_mut() {
            // 与 Electron 的 defaultServer() 一样用 UUID，避免缺 id 的旧条目互相撞车。
            obj.insert("id".into(), Value::String(Uuid::new_v4().to_string()));
        }
    }
    merged
}

fn normalize(mut data: Value) -> Value {
    let mut out = default_data();
    overlay(&mut out, &data);

    if let Some(servers) = data.get_mut("servers").and_then(Value::as_array_mut) {
        let normalized: Vec<Value> = servers
            .iter_mut()
            .map(|server| normalize_server(server))
            .collect();
        if let Some(obj) = out.as_object_mut() {
            obj.insert("servers".into(), Value::Array(normalized));
        }
    }

    if !out.get("settings").map(Value::is_object).unwrap_or(false) {
        if let Some(obj) = out.as_object_mut() {
            obj.insert("settings".into(), default_settings());
        }
    }

    out
}

pub struct Store {
    file: PathBuf,
    data: Value,
}

impl Store {
    pub fn load(dir: &Path) -> Result<Self, String> {
        let file = dir.join("craftdesk.json");
        let data = match fs::read_to_string(&file) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(parsed) => normalize(parsed),
                Err(_) => default_data(),
            },
            Err(_) => default_data(),
        };

        let store = Self { file, data };
        if !store.file.exists() {
            // 首次运行写不出来时不要让整个应用崩掉：先以只读状态运行，
            // 设置页仍然能打开，用户也能看到数据目录在哪。
            let _ = store.save_now();
        }
        Ok(store)
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    pub fn settings(&self) -> Value {
        self.data
            .get("settings")
            .cloned()
            .unwrap_or_else(default_settings)
    }

    pub fn settings_patch(&mut self, patch: &Value) -> Result<Value, String> {
        if !patch.is_object() {
            return Err("settings:patch 需要对象".into());
        }
        if let Some(settings) = self.data.get_mut("settings") {
            overlay(settings, patch);
        } else if let Some(obj) = self.data.as_object_mut() {
            let mut settings = default_settings();
            overlay(&mut settings, patch);
            obj.insert("settings".into(), settings);
        }
        let settings = self.settings();
        self.save_now()?;
        Ok(settings)
    }

    pub fn servers(&self) -> Vec<Value> {
        let mut servers: Vec<Value> = self
            .data
            .get("servers")
            .and_then(Value::as_array)
            .map(|list| list.iter().map(normalize_server).collect::<Vec<Value>>())
            .unwrap_or_default();

        servers.sort_by_key(|server| {
            server
                .get("order")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX)
        });
        servers
    }

    pub fn server_value(&self, id: &str) -> Option<Value> {
        self.servers()
            .into_iter()
            .find(|server| server.get("id").and_then(Value::as_str) == Some(id))
    }

    pub fn server_config(&self, id: &str) -> Option<crate::model::ServerConfig> {
        self.server_value(id)
            .and_then(|value| crate::model::ServerConfig::from_value(&value).ok())
    }

    pub fn server_configs(&self) -> Vec<crate::model::ServerConfig> {
        self.servers()
            .into_iter()
            .filter_map(|value| crate::model::ServerConfig::from_value(&value).ok())
            .collect()
    }

    pub fn settings_typed(&self) -> crate::model::AppSettings {
        let value = self.settings();
        crate::model::AppSettings::from_value(&value).unwrap_or_default()
    }

    pub fn update_server_value(&mut self, id: &str, patch: &Value) -> Result<Option<Value>, String> {
        let Some(servers) = self.data.get_mut("servers").and_then(Value::as_array_mut) else {
            return Ok(None);
        };
        for server in servers.iter_mut() {
            if server.get("id").and_then(Value::as_str) != Some(id) {
                continue;
            }
            overlay(server, patch);
            if let Some(obj) = server.as_object_mut() {
                obj.insert("id".into(), Value::String(id.to_string()));
            }
            let updated = normalize_server(server);
            self.save_now()?;
            return Ok(Some(updated));
        }
        Ok(None)
    }

    pub fn add_server_value(&mut self, mut value: Value) -> Result<Value, String> {
        let order = self
            .data
            .get("servers")
            .and_then(Value::as_array)
            .map(|list| list.len() as i64)
            .unwrap_or(0);
        if let Some(obj) = value.as_object_mut() {
            obj.insert("order".into(), json!(order));
        }
        let normalized = normalize_server(&value);
        let Some(servers) = self.data.get_mut("servers").and_then(Value::as_array_mut) else {
            return Err("配置里的 servers 不是数组".into());
        };
        servers.push(normalized.clone());
        self.save_now()?;
        Ok(normalized)
    }

    pub fn remove_server(&mut self, id: &str) -> Result<bool, String> {
        let Some(servers) = self.data.get_mut("servers").and_then(Value::as_array_mut) else {
            return Ok(false);
        };
        let before = servers.len();
        servers.retain(|server| server.get("id").and_then(Value::as_str) != Some(id));
        for (index, server) in servers.iter_mut().enumerate() {
            if let Some(obj) = server.as_object_mut() {
                obj.insert("order".into(), json!(index as i64));
            }
        }
        let removed = servers.len() != before;
        if removed {
            self.save_now()?;
        }
        Ok(removed)
    }

    pub fn reorder(&mut self, ids: &[String]) -> Result<(), String> {
        let Some(servers) = self.data.get_mut("servers").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        for (index, id) in ids.iter().enumerate() {
            for server in servers.iter_mut() {
                let matches = server
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|value| value == id)
                    .unwrap_or(false);
                if matches {
                    if let Some(obj) = server.as_object_mut() {
                        obj.insert("order".into(), json!(index as i64));
                    }
                }
            }
        }
        self.save_now()
    }

    pub fn save_now(&self) -> Result<(), String> {
        if let Some(parent) = self.file.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("创建配置目录失败: {err}"))?;
        }
        let text = serde_json::to_string_pretty(&self.data)
            .map_err(|err| format!("序列化配置失败: {err}"))?;
        let tmp = self.file.with_extension("json.tmp");
        fs::write(&tmp, text).map_err(|err| format!("写入临时配置失败: {err}"))?;
        fs::rename(&tmp, &self.file).map_err(|err| {
            let _ = fs::remove_file(&tmp);
            format!("替换配置文件失败: {err}")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "craftdesk-store-{tag}-{}-{stamp}",
            std::process::id()
        ))
    }

    #[test]
    fn first_load_creates_the_file_with_defaults() {
        let dir = temp_dir("create");
        let store = Store::load(&dir).expect("load");
        assert!(store.file().exists());
        assert_eq!(store.settings()["sideWidth"], 300);
        assert_eq!(store.servers().len(), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_server_fields_are_filled_without_losing_unknown_fields() {
        let dir = temp_dir("merge");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("craftdesk.json"),
            r#"{"version":1,"servers":[{"id":"a","name":"生存服","dir":"D:/srv","order":0,"futureField":true}],"settings":{"sideWidth":420}}"#,
        )
        .unwrap();

        let store = Store::load(&dir).expect("load");
        let server = &store.servers()[0];
        assert_eq!(server["name"], "生存服");
        assert_eq!(server["futureField"], true);
        assert_eq!(server["memoryMax"], 4096);
        assert_eq!(store.settings()["sideWidth"], 420);
        assert_eq!(store.settings()["panelWidth"], 360);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn patch_settings_persists_and_reloads() {
        let dir = temp_dir("patch");
        let mut store = Store::load(&dir).expect("load");
        let settings = store
            .settings_patch(&json!({ "sideWidth": 333, "backgroundOpacity": 0.5 }))
            .expect("patch");
        assert_eq!(settings["sideWidth"], 333);

        let reloaded = Store::load(&dir).expect("reload");
        assert_eq!(reloaded.settings()["sideWidth"], 333);
        assert_eq!(reloaded.settings()["backgroundOpacity"], 0.5);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_ids_get_distinct_fallbacks() {
        let dir = temp_dir("ids");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("craftdesk.json"),
            r#"{"version":1,"servers":[{"name":"A"},{"name":"B"},{"id":"","name":"C"}],"settings":{}}"#,
        )
        .unwrap();
        let store = Store::load(&dir).expect("load");
        let ids = store
            .servers()
            .iter()
            .map(|server| server["id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 3);
        assert!(ids.iter().all(|id| !id.is_empty()));
        assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), 3);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn reorder_updates_order() {
        let dir = temp_dir("reorder");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("craftdesk.json"),
            r#"{"version":1,"servers":[{"id":"a","name":"A","order":0},{"id":"b","name":"B","order":1}],"settings":{}}"#,
        )
        .unwrap();
        let mut store = Store::load(&dir).expect("load");
        store.reorder(&["b".into(), "a".into()]).expect("reorder");
        let servers = store.servers();
        assert_eq!(servers[0]["id"], "b");
        assert_eq!(servers[1]["id"], "a");
        let _ = fs::remove_dir_all(dir);
    }
}
