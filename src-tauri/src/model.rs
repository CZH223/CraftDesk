//! Shared data model.
//!
//! Field names stay camelCase because the renderer and the existing
//! `craftdesk.json` both use that shape. Internal Rust code can use these
//! structs while `Store` keeps unknown fields in `serde_json::Value`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub dir: String,
    #[serde(default = "default_jar")]
    pub jar: String,
    #[serde(default)]
    pub start_script: String,
    #[serde(default)]
    pub launch_args: String,
    #[serde(default)]
    pub python_path: String,
    #[serde(default)]
    pub java_path: String,
    #[serde(default = "default_memory_min")]
    pub memory_min: u64,
    #[serde(default = "default_memory_max")]
    pub memory_max: u64,
    #[serde(default)]
    pub jvm_args: String,
    #[serde(default = "default_server_args")]
    pub server_args: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    #[serde(default)]
    pub mc_version: String,
    #[serde(default)]
    pub core_dir: String,
    #[serde(default)]
    pub mcdr: bool,
    #[serde(default)]
    pub plugins_dir: String,
    #[serde(default)]
    pub mods_dir: String,
    #[serde(default)]
    pub auto_restart: bool,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub last_started_at: u64,
    #[serde(default)]
    pub total_uptime: u64,
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub order: i64,
    #[serde(default)]
    pub network_id: String,
    #[serde(default)]
    pub network_alias: String,
}

fn default_jar() -> String {
    "server.jar".into()
}
fn default_memory_min() -> u64 {
    1024
}
fn default_memory_max() -> u64 {
    4096
}
fn default_server_args() -> String {
    "nogui".into()
}
fn default_kind() -> String {
    "unknown".into()
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "新服务器".into(),
            dir: String::new(),
            jar: default_jar(),
            start_script: String::new(),
            launch_args: String::new(),
            python_path: String::new(),
            java_path: String::new(),
            memory_min: default_memory_min(),
            memory_max: default_memory_max(),
            jvm_args: String::new(),
            server_args: default_server_args(),
            kind: default_kind(),
            mc_version: String::new(),
            core_dir: String::new(),
            mcdr: false,
            plugins_dir: String::new(),
            mods_dir: String::new(),
            auto_restart: false,
            created_at: 0,
            last_started_at: 0,
            total_uptime: 0,
            color: String::new(),
            icon: String::new(),
            note: String::new(),
            order: 0,
            network_id: String::new(),
            network_alias: String::new(),
        }
    }
}

impl ServerConfig {
    pub fn from_value(value: &Value) -> Result<Self, String> {
        serde_json::from_value(value.clone()).map_err(|err| format!("服务器配置格式不正确: {err}"))
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }

    pub fn is_proxy(&self) -> bool {
        is_proxy_kind(&self.kind)
    }

    pub fn is_enabled_proxy(&self) -> bool {
        self.kind == "velocity"
    }
}

pub fn is_proxy_kind(kind: &str) -> bool {
    matches!(kind, "velocity" | "bungeecord" | "waterfall")
}

pub fn is_content_dir_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "mods"
            | "plugins"
            | "config"
            | "configs"
            | "defaultconfigs"
            | "default-configs"
            | "world"
            | "world_nether"
            | "world_the_end"
            | "logs"
            | "crash-reports"
            | "backups"
            | "backup"
            | "saves"
            | "resourcepacks"
            | "datapacks"
            | "shaderpacks"
            | "screenshots"
            | "cache"
            | "libraries"
            | "versions"
            | "local"
            | "data"
            | "kubejs"
            | "scripts"
            | "assets"
            | "bin"
            | "tmp"
            | "temp"
            | "node_modules"
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppSettings {
    #[serde(default)]
    pub java_path: String,
    #[serde(default)]
    pub java_list: Vec<Value>,
    #[serde(default)]
    pub python_path: String,
    #[serde(default)]
    pub python_list: Vec<Value>,
    #[serde(default = "default_memory_min")]
    pub default_memory_min: u64,
    #[serde(default = "default_memory_max")]
    pub default_memory_max: u64,
    #[serde(default = "default_jvm_args")]
    pub default_jvm_args: String,
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    #[serde(default = "default_true")]
    pub stop_on_exit: bool,
    #[serde(default = "default_max_log_lines")]
    pub max_log_lines: usize,
    #[serde(default)]
    pub curseforge_api_key: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_accent")]
    pub accent_color: String,
    #[serde(default = "default_theme_transition")]
    pub theme_transition_ms: u32,
    #[serde(default = "default_side_width")]
    pub side_width: u32,
    #[serde(default = "default_panel_width")]
    pub panel_width: u32,
    #[serde(default)]
    pub background_image: String,
    #[serde(default = "default_one")]
    pub background_opacity: f64,
    #[serde(default = "default_surface_opacity")]
    pub surface_opacity: f64,
}

fn default_jvm_args() -> String {
    "-XX:+UseG1GC -XX:+ParallelRefProcEnabled -XX:MaxGCPauseMillis=200".into()
}
fn default_true() -> bool {
    true
}
fn default_max_log_lines() -> usize {
    4000
}
fn default_theme() -> String {
    "dark".into()
}
fn default_accent() -> String {
    "#3ddc73".into()
}
fn default_theme_transition() -> u32 {
    200
}
fn default_side_width() -> u32 {
    300
}
fn default_panel_width() -> u32 {
    360
}
fn default_one() -> f64 {
    1.0
}
fn default_surface_opacity() -> f64 {
    0.86
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            java_path: String::new(),
            java_list: vec![],
            python_path: String::new(),
            python_list: vec![],
            default_memory_min: default_memory_min(),
            default_memory_max: default_memory_max(),
            default_jvm_args: default_jvm_args(),
            close_to_tray: true,
            stop_on_exit: true,
            max_log_lines: default_max_log_lines(),
            curseforge_api_key: String::new(),
            theme: default_theme(),
            accent_color: default_accent(),
            theme_transition_ms: default_theme_transition(),
            side_width: default_side_width(),
            panel_width: default_panel_width(),
            background_image: String::new(),
            background_opacity: 1.0,
            surface_opacity: default_surface_opacity(),
        }
    }
}

impl AppSettings {
    pub fn from_value(value: &Value) -> Result<Self, String> {
        serde_json::from_value(value.clone()).map_err(|err| format!("设置格式不正确: {err}"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerRuntime {
    pub id: String,
    pub status: String,
    pub pid: Option<u32>,
    pub started_at: Option<u64>,
    pub uptime: u64,
    pub online_players: Vec<String>,
    pub online_count: u32,
    pub max_players: u32,
    pub external_running: bool,
    pub port: Option<u16>,
    pub tps: Option<f64>,
    pub exit_code: Option<i32>,
    pub issue: Option<String>,
    pub issue_detail: String,
}

impl ServerRuntime {
    pub fn stopped(id: &str) -> Self {
        Self {
            id: id.into(),
            status: "stopped".into(),
            pid: None,
            started_at: None,
            uptime: 0,
            online_players: vec![],
            online_count: 0,
            max_players: 20,
            external_running: false,
            port: None,
            tps: None,
            exit_code: None,
            issue: None,
            issue_detail: String::new(),
        }
    }
}

pub fn server_view(config: &ServerConfig, runtime: &ServerRuntime) -> Value {
    let mut out = config.to_value();
    if let Value::Object(map) = &mut out {
        map.insert(
            "runtime".into(),
            serde_json::to_value(runtime).unwrap_or_else(|_| json!({})),
        );
    }
    out
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogLine {
    pub t: u64,
    pub level: String,
    pub text: String,
    pub raw: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub player: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: u64,
    pub ext: String,
    pub hidden: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PropertiesEntry {
    pub key: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default)]
    pub important: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaInfo {
    pub path: String,
    pub version: String,
    pub major: u32,
    pub vendor: String,
    pub valid: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PythonInfo {
    pub path: String,
    pub version: String,
    pub major: u32,
    pub minor: u32,
    pub mcdr: String,
    pub valid: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayerRecord {
    pub name: String,
    pub online: bool,
    pub op: bool,
    pub whitelisted: bool,
    pub banned: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInfo {
    pub name: String,
    pub id: String,
    pub version: String,
    pub file: String,
    pub rel_path: String,
    pub kind: String,
    pub enabled: bool,
    pub description: String,
    pub authors: Vec<String>,
    pub side: String,
    pub provides: Vec<String>,
    pub depends: Vec<String>,
    pub soft_depends: Vec<String>,
    pub depends_on: Vec<String>,
    pub missing: Vec<String>,
    pub disabled_deps: Vec<String>,
    pub broken: bool,
    pub bytes: u64,
    pub icon: Option<String>,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
