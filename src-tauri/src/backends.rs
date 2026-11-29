//! Check whether each proxy backend is really ready for forwarding.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::forwarding::{find_proxy_mod, probe_proxy_ready, yaml_value_under};
use crate::layout::{resolve_layout, ServerLayout};
use crate::model::ServerConfig;
use crate::properties;
use crate::util;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendEntry {
    pub name: String,
    pub address: String,
    pub host: String,
    pub port: Option<u16>,
}

#[derive(Clone, Debug)]
pub struct BackendCheckOptions {
    pub proxy_secret: Option<String>,
    pub forwarding_mode: String,
    pub proxy_online_mode: bool,
    pub proxy_format: String,
    pub entries: Vec<BackendEntry>,
    pub managed: Vec<ServerConfig>,
    pub running_ids: HashSet<String>,
}

struct ManagedServer {
    cfg: ServerConfig,
    layout: ServerLayout,
    port: Option<u16>,
    online_mode: Option<bool>,
}

fn load_managed(servers: &[ServerConfig]) -> Vec<ManagedServer> {
    let mut out = Vec::new();
    for cfg in servers {
        let layout = resolve_layout(cfg);
        let props = properties::parse_properties_file(&layout.server_properties.to_string_lossy());
        let get = |key: &str| properties::get_property(&props, key);
        out.push(ManagedServer {
            cfg: cfg.clone(),
            layout,
            port: get("server-port").and_then(|value| value.parse().ok()),
            online_mode: get("online-mode").map(|value| value == "true"),
        });
    }
    out
}

fn read_proxy_mod_config(path: Option<&Path>) -> (Option<String>, Option<bool>) {
    let Some(path) = path else {
        return (None, None);
    };
    let Some(text) = fs::read(path)
        .ok()
        .map(|bytes| util::read_text_lossy(&bytes))
    else {
        return (None, None);
    };
    let secret = Regex::new(r#"(?m)^\s*(?:velocity_secret|secret)\s*=\s*["']([^"']*)["']"#)
        .ok()
        .and_then(|re| re.captures(&text))
        .map(|caps| caps[1].to_string());
    let hack = Regex::new(r"(?m)^\s*hackOnlineMode\s*=\s*(true|false)")
        .ok()
        .and_then(|re| re.captures(&text))
        .map(|caps| &caps[1] == "true");
    (secret, hack)
}

fn issue(level: &str, text: impl Into<String>) -> Value {
    json!({ "level": level, "text": text.into() })
}

pub fn check_backends(opts: &BackendCheckOptions) -> Vec<Value> {
    let managed = load_managed(&opts.managed);
    let mut by_port: HashMap<u16, Vec<&ManagedServer>> = HashMap::new();
    for server in &managed {
        if let Some(port) = server.port {
            by_port.entry(port).or_default().push(server);
        }
    }

    let pick_for = |port: u16| -> Option<&ManagedServer> {
        let list = by_port.get(&port)?;
        if list.len() == 1 {
            return Some(list[0]);
        }
        list.iter()
            .copied()
            .find(|server| {
                probe_proxy_ready(
                    &server.layout,
                    &server.cfg.kind,
                    if opts.proxy_format == "bungee" { "bungee" } else { "velocity" },
                )
                .ready
            })
            .or_else(|| list.first().copied())
    };

    let mut results = Vec::new();
    for entry in &opts.entries {
        let mut issues: Vec<Value> = Vec::new();
        let matched = entry.port.and_then(pick_for);

        let mut check = json!({
            "name": entry.name,
            "address": entry.address,
            "host": entry.host,
            "port": entry.port,
            "managedId": matched.map(|m| m.cfg.id.clone()),
            "managedName": matched.map(|m| m.cfg.name.clone()),
            "managedRunning": matched.map(|m| opts.running_ids.contains(&m.cfg.id)).unwrap_or(false),
            "proxyMod": null,
            "proxyModFile": null,
            "managedDir": matched.map(|m| m.layout.root.to_string_lossy().to_string()),
            "proxyConfigPath": null,
            "proxyConfigRel": null,
            "backendSecret": null,
            "secretOk": null,
            "backendOnlineMode": matched.and_then(|m| m.online_mode),
            "hackOnlineMode": null,
            "issues": issues.clone()
        });

        let Some(matched) = matched else {
            results.push(check);
            continue;
        };

        let proxy_format = if opts.proxy_format == "bungee" { "bungee" } else { "velocity" };
        let module = find_proxy_mod(&matched.layout, Some(proxy_format));
        let ready = probe_proxy_ready(&matched.layout, &matched.cfg.kind, proxy_format);

        if ready.ready && ready.via_kind == Some("mod") {
            if let Some(module) = module.as_ref() {
                check["proxyMod"] = json!(module.name);
                check["proxyModFile"] = json!(module.file);
                check["proxyConfigPath"] = json!(module
                    .config_path
                    .as_ref()
                    .map(|path| path.to_string_lossy().to_string()));
                check["proxyConfigRel"] = json!(module
                    .config_path
                    .as_ref()
                    .map(|path| util::to_rel(&matched.layout.root.to_string_lossy(), path)));
                if module.config_path.is_none() {
                    issues.push(issue(
                        "warn",
                        format!("装了 {} 但找不到它的配置文件，多半是服务器还没启动过一次。", module.name),
                    ));
                    check["issues"] = json!(issues);
                    results.push(check);
                    continue;
                }
                let (secret, hack) = read_proxy_mod_config(module.config_path.as_deref());
                check["backendSecret"] = json!(secret);
                check["hackOnlineMode"] = json!(hack);

                if proxy_format != "bungee" {
                    match (&secret, &opts.proxy_secret) {
                        (None, _) => issues.push(issue(
                            "warn",
                            format!("{} 的配置里没有填 secret。", module.name),
                        )),
                        (_, None) => issues.push(issue(
                            "warn",
                            "代理端的 forwarding.secret 读不到，无法比对密钥。",
                        )),
                        (Some(backend), Some(proxy)) if backend != proxy => {
                            check["secretOk"] = json!(false);
                            issues.push(issue(
                                "error",
                                format!("密钥不一致：后端是 \"{backend}\"，代理端是 \"{proxy}\"。玩家会被拒绝登录。"),
                            ));
                        }
                        _ => check["secretOk"] = json!(true),
                    }
                }
                if proxy_format != "bungee" && opts.forwarding_mode != "modern" {
                    issues.push(issue(
                        "error",
                        format!(
                            "玩家信息转发模式是 \"{}\"，但 {} 需要 modern 模式。到「基础设置」里把 player-info-forwarding-mode 改成 modern。",
                            opts.forwarding_mode, module.name
                        ),
                    ));
                }
            }
        } else if ready.ready && ready.via_kind == Some("paper") && proxy_format != "bungee" {
            check["proxyMod"] = json!(ready.via);
            let path = matched.layout.core.join("config").join("paper-global.yml");
            let text = fs::read(&path)
                .ok()
                .map(|bytes| util::read_text_lossy(&bytes))
                .unwrap_or_default();
            let secret = yaml_value_under(&text, &["proxies", "velocity", "secret"]);
            check["proxyConfigPath"] = json!(path.to_string_lossy());
            check["proxyConfigRel"] = json!("config/paper-global.yml");
            check["backendSecret"] = json!(secret);
            match (&secret, &opts.proxy_secret) {
                (None, _) => issues.push(issue("warn", "Paper 的 proxies.velocity.secret 是空的。")),
                (_, None) => issues.push(issue(
                    "warn",
                    "代理端的 forwarding.secret 读不到，无法比对密钥。",
                )),
                (Some(backend), Some(proxy)) if backend != proxy => {
                    check["secretOk"] = json!(false);
                    issues.push(issue(
                        "error",
                        format!("密钥不一致：Paper 后端是 \"{backend}\"，代理端是 \"{proxy}\"。玩家会被拒绝登录。"),
                    ));
                }
                _ => check["secretOk"] = json!(true),
            }
        } else if ready.ready && ready.via_kind == Some("bungee") {
            check["proxyMod"] = json!(ready.via);
            check["proxyConfigRel"] = json!("spigot.yml");
        } else if proxy_format == "bungee"
            && module.as_ref().map(|m| m.name == "FabricProxy-Lite").unwrap_or(false)
        {
            let text = module
                .as_ref()
                .and_then(|m| m.config_path.as_ref())
                .and_then(|path| fs::read(path).ok())
                .map(|bytes| util::read_text_lossy(&bytes))
                .unwrap_or_default();
            let custom = Regex::new(r#"(?m)^\s*disconnectMessage\s*=\s*["']([^"']*)["']"#)
                .ok()
                .and_then(|re| re.captures(&text))
                .map(|caps| caps[1].to_string())
                .unwrap_or_default();
            issues.push(issue(
                "error",
                format!(
                    "FabricProxy-Lite 只支持 Velocity 的 modern 转发，BungeeCord / Waterfall 的玩家会被它踢掉{}。建议直接用 Velocity 作为代理端；或者把后端换成 Paper / Purpur 并打开 spigot.yml 的 settings.bungeecord；模组服也可以换用支持 BungeeCord 的 FabricProxy 分支（如 FabricProxy-Legacy）。",
                    if custom.is_empty() {
                        String::new()
                    } else {
                        format!("，踢出文案就是它配置里的「{custom}」")
                    }
                ),
            ));
            check["issues"] = json!(issues);
            results.push(check);
            continue;
        } else {
            issues.push(issue(
                "error",
                if proxy_format == "bungee" {
                    "后端还没打开 BungeeCord 转发。Paper / Purpur 后端在 spigot.yml 里把 settings.bungeecord 改成 true；Fabric 后端要装完整版 FabricProxy（FabricProxy-Lite 不支持 BungeeCord）。"
                } else {
                    "后端还没打开 Velocity 转发。Paper / Purpur 后端在 config/paper-global.yml 里把 proxies.velocity.enabled 改成 true；Fabric 后端要装 FabricProxy 或 FabricProxy-Lite。"
                },
            ));
            check["issues"] = json!(issues);
            results.push(check);
            continue;
        }

        if check["backendOnlineMode"] == json!(true) && check["hackOnlineMode"] == json!(false) {
            issues.push(issue(
                "warn",
                "后端 server.properties 里 online-mode=true，而模组的 hackOnlineMode=false。这种组合下代理端转发的玩家会因为验证失败被踢，建议把后端改成 online-mode=false，或把 hackOnlineMode 打开。",
            ));
        }
        if check["backendOnlineMode"] == json!(false) && check["hackOnlineMode"] == json!(true) {
            issues.push(issue(
                "warn",
                "后端 online-mode=false 但 hackOnlineMode=true，模组的在线模式伪装会覆盖服务端设置，确认这是你想要的。",
            ));
        }
        if opts.proxy_online_mode && check["backendOnlineMode"] == json!(false) {
            issues.push(issue(
                "info",
                "代理端开了正版验证，后端关着——这是 Velocity modern 转发的常见搭配，正常。",
            ));
        }

        check["issues"] = json!(issues);
        results.push(check);
    }
    results
}

