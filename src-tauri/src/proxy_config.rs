//! Ported from src/main/proxy_config.ts
//!
//! 代理端配置的统一入口。
//!
//! 三种代理端有两种格式：Velocity 用 TOML（velocity.toml），
//! BungeeCord 与 Waterfall 用 YAML（config.yml）。界面和「网络拓扑」都只关心
//! 「有哪些字段、有哪些后端」，不关心文件格式，所以在这里按类型分流一次。

use serde_json::Value;

use crate::bungee::{self, BungeeUpdate};
use crate::model::ServerConfig;
use crate::velocity::{self, ProxyServer, VelocityUpdate};

pub fn proxy_config_name(kind: &str) -> &'static str {
    if kind == "velocity" {
        "velocity.toml"
    } else {
        "config.yml"
    }
}

pub fn read_proxy_file(cfg: &ServerConfig) -> Value {
    if cfg.kind == "velocity" {
        velocity::read_velocity_value(&cfg.dir)
    } else {
        bungee::read_bungee_value(&cfg.dir)
    }
}

/// 写回字段。
///
/// 界面传上来的 key 一律当作顶层键或监听器键；Velocity 的字段还带段名（section），
/// 所以这里按格式分开处理，而不是硬塞进同一个形状。
pub fn write_proxy_fields(
    cfg: &ServerConfig,
    updates: &[VelocityUpdate],
    // 找不到的键要不要补一条（只对顶层布尔开关用，避免乱加未知项）
    ensure: bool,
) -> Result<(), String> {
    if cfg.kind == "velocity" {
        return velocity::write_velocity_file(&cfg.dir, updates);
    }
    // YAML 里的值都按字符串写，类型只影响界面用哪种控件
    let bungee_updates: Vec<BungeeUpdate> = updates
        .iter()
        .filter(|update| update.section.is_empty() || update.section == "listener")
        .map(|update| BungeeUpdate {
            section: update.section.clone(),
            key: update.key.clone(),
            value: update.value.clone(),
            value_type: Some(update.value_type.clone()),
        })
        .collect();
    bungee::write_bungee_fields(&cfg.dir, &bungee_updates, ensure)
}

pub fn write_proxy_servers(
    cfg: &ServerConfig,
    servers: &[ProxyServer],
    try_list: &[String],
) -> Result<(), String> {
    if cfg.kind == "velocity" {
        return velocity::write_velocity_servers(&cfg.dir, servers, try_list);
    }
    bungee::write_bungee_servers(&cfg.dir, servers, try_list)
}
