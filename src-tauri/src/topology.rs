//! Build the proxy/backend topology graph.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::forwarding::{probe_forwarding, probe_proxy_ready};
use crate::layout::{resolve_layout, ServerLayout};
use crate::model::{is_proxy_kind, ServerConfig, ServerRuntime};
use crate::properties;
use crate::proxy_config::read_proxy_file;

struct Managed {
    cfg: ServerConfig,
    layout: ServerLayout,
    port: Option<u16>,
}

fn runtime_port(_config: &ServerConfig, layout: &ServerLayout, runtime: &ServerRuntime) -> Option<u16> {
    runtime
        .port
        .or_else(|| {
            let props = properties::parse_properties_file(&layout.server_properties.to_string_lossy());
            properties::get_property(&props, "server-port").and_then(|value| value.parse().ok())
        })
        .or(layout.configured_port)
}

fn node_json(
    cfg: &ServerConfig,
    port: Option<u16>,
    runtime: &ServerRuntime,
    shared_port: bool,
) -> Value {
    let running = !matches!(runtime.status.as_str(), "stopped" | "crashed") || runtime.external_running;
    json!({
        "id": cfg.id,
        "name": cfg.name,
        "kind": cfg.kind,
        "managed": true,
        "running": running,
        "status": if runtime.external_running { "external" } else if running { runtime.status.as_str() } else { "stopped" },
        "port": port,
        "address": cfg.dir,
        "onlinePlayers": if running { runtime.online_count } else { 0 },
        "maxPlayers": runtime.max_players,
        "sharedPort": shared_port
    })
}

fn external_node(name: &str, address: &str, port: Option<u16>) -> Value {
    json!({
        "id": format!("external:{address}"),
        "name": name,
        "kind": "",
        "managed": false,
        "running": false,
        "status": "unknown",
        "port": port,
        "address": address,
        "onlinePlayers": 0,
        "maxPlayers": 0,
        "sharedPort": false
    })
}

fn field_value(file: &Value, key: &str) -> String {
    file.get("fields")
        .and_then(Value::as_array)
        .and_then(|fields| {
            fields.iter().find(|field| {
                field.get("section").and_then(Value::as_str) == Some("")
                    && field.get("key").and_then(Value::as_str) == Some(key)
            })
        })
        .and_then(|field| field.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn network_counts(proxies: &[Value], standalone: &[Value]) -> (u32, u32) {
    let mut online = 0u32;
    let mut max = 0u32;
    for proxy in proxies {
        let node = &proxy["node"];
        if node.get("running").and_then(Value::as_bool).unwrap_or(false) {
            online += node.get("onlinePlayers").and_then(Value::as_u64).unwrap_or(0) as u32;
            max = max.max(node.get("maxPlayers").and_then(Value::as_u64).unwrap_or(0) as u32);
            continue;
        }
        for backend in proxy
            .get("backends")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if backend.get("running").and_then(Value::as_bool).unwrap_or(false) {
                online += backend.get("onlinePlayers").and_then(Value::as_u64).unwrap_or(0) as u32;
            }
        }
    }
    for node in standalone {
        if node.get("running").and_then(Value::as_bool).unwrap_or(false) {
            online += node.get("onlinePlayers").and_then(Value::as_u64).unwrap_or(0) as u32;
            max = max.max(node.get("maxPlayers").and_then(Value::as_u64).unwrap_or(0) as u32);
        }
    }
    (online, max)
}

pub fn build_topology(
    servers: &[ServerConfig],
    runtime_of: &dyn Fn(&str) -> ServerRuntime,
) -> Value {
    let mut managed: HashMap<String, Managed> = HashMap::new();
    for cfg in servers {
        let layout = resolve_layout(cfg);
        let runtime = runtime_of(&cfg.id);
        let port = runtime_port(cfg, &layout, &runtime);
        managed.insert(cfg.id.clone(), Managed {
            cfg: cfg.clone(),
            layout,
            port,
        });
    }

    let mut by_port: HashMap<u16, Vec<&Managed>> = HashMap::new();
    for server in managed.values() {
        if let Some(port) = server.port {
            by_port.entry(port).or_default().push(server);
        }
    }

    let mut proxies: Vec<Value> = Vec::new();
    let mut claimed: HashSet<String> = HashSet::new();

    for server in managed.values() {
        if !is_proxy_kind(&server.cfg.kind) {
            continue;
        }
        let file = read_proxy_file(&server.cfg);
        let format = file
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("velocity");
        let proxy_format = if format == "bungee" { "bungee" } else { "velocity" };
        let try_list: Vec<String> = file
            .get("tryList")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let secret = file
            .get("secret")
            .and_then(Value::as_str)
            .map(str::to_string);
        let forwarding_mode = match field_value(&file, "player-info-forwarding-mode").as_str() {
            "" => "none".to_string(),
            value => value.to_string(),
        };

        let mut backends: Vec<Value> = Vec::new();
        let mut edges: Vec<Value> = Vec::new();
        for entry in file
            .get("servers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
            let address = entry.get("address").and_then(Value::as_str).unwrap_or("");
            let port = entry.get("port").and_then(Value::as_u64).map(|p| p as u16);
            let targets = port
                .and_then(|port| by_port.get(&port).cloned())
                .unwrap_or_default();

            let mut ready = Vec::new();
            for target in &targets {
                let judge = probe_proxy_ready(&target.layout, &target.cfg.kind, proxy_format);
                if !judge.ready {
                    continue;
                }
                let (module, secret) = probe_forwarding(&target.layout, Some(proxy_format));
                ready.push((*target, module, secret));
            }

            if ready.is_empty() {
                backends.push(external_node(name, address, port));
                edges.push(json!({
                    "proxyId": server.cfg.id,
                    "backendId": format!("external:{address}"),
                    "alias": name,
                    "address": address,
                    "isTry": try_list.iter().any(|item| item == name),
                    "proxyMod": null,
                    "secretOk": null
                }));
                continue;
            }

            for (target, module, backend_secret) in ready {
                claimed.insert(target.cfg.id.clone());
                let node = node_json(
                    &target.cfg,
                    target.port,
                    &runtime_of(&target.cfg.id),
                    targets.len() > 1,
                );
                let secret_ok = module.as_ref().and_then(|_| {
                    backend_secret.as_ref().and_then(|backend| {
                        secret
                            .as_ref()
                            .map(|proxy| backend == proxy)
                    })
                });
                backends.push(node.clone());
                edges.push(json!({
                    "proxyId": server.cfg.id,
                    "backendId": node["id"],
                    "alias": name,
                    "address": address,
                    "isTry": try_list.iter().any(|item| item == name),
                    "proxyMod": module,
                    "secretOk": secret_ok
                }));
            }
        }

        proxies.push(json!({
            "node": node_json(&server.cfg, server.port, &runtime_of(&server.cfg.id), false),
            "backends": backends,
            "edges": edges,
            "forwardingMode": forwarding_mode,
            "secret": secret
        }));
    }

    let mut standalone: Vec<Value> = Vec::new();
    for (id, server) in &managed {
        if claimed.contains(id) || proxies.iter().any(|p| p["node"]["id"] == id.as_str()) {
            continue;
        }
        let shared = server
            .port
            .and_then(|port| by_port.get(&port).map(|list| list.len() > 1))
            .unwrap_or(false);
        standalone.push(node_json(
            &server.cfg,
            server.port,
            &runtime_of(&server.cfg.id),
            shared,
        ));
    }
    standalone.sort_by(|a, b| {
        let rank = |node: &Value| {
            matches!(
                node["kind"].as_str().unwrap_or(""),
                "velocity" | "bungeecord" | "waterfall"
            )
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or("")))
    });

    let (network_online, network_max) = network_counts(&proxies, &standalone);
    json!({
        "proxies": proxies,
        "standalone": standalone,
        "networkOnline": network_online,
        "networkMax": network_max
    })
}
