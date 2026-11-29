//! Tauri IPC bridge.
//!
//! One generic `api_invoke` command keeps the Electron preload shape. Handlers
//! are migrated in groups; anything not ported yet returns `ok:false` so the
//! renderer shows a clear error instead of silently pretending it worked.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use uuid::Uuid;

use crate::layout;
use crate::model::{ServerConfig, ServerRuntime};
use crate::{
    avatars, backends, backups, configs, downloader, files, icons, images, importer, java,
    map_export, map_service, mcdr, mcmod, mod_sources, network, network_join, player_details, players, plugins, server_icon,
    positions, properties, proxy_config, python, registry, removal, rcon, sources, startscript,
    topology, util, worldmap,
};
use crate::AppState;

fn ok(value: Value) -> Value {
    json!({ "ok": true, "data": value })
}

fn fail(message: impl Into<String>) -> Value {
    json!({ "ok": false, "error": message.into() })
}

fn arg<'a>(args: &'a [Value], index: usize, name: &str) -> Result<&'a Value, Value> {
    args.get(index)
        .ok_or_else(|| fail(format!("缺少参数: {name}")))
}

fn str_arg<'a>(args: &'a [Value], index: usize, name: &str) -> Result<&'a str, Value> {
    arg(args, index, name)?
        .as_str()
        .ok_or_else(|| fail(format!("{name} 需要字符串")))
}

fn main_window(app: &AppHandle) -> Result<tauri::WebviewWindow, Value> {
    app.get_webview_window("main")
        .ok_or_else(|| fail("主窗口不存在"))
}

fn emit_changed(app: &AppHandle) {
    let _ = app.emit("servers:changed", Vec::<Value>::new());
}

fn server_config(state: &AppState, id: &str) -> Result<ServerConfig, Value> {
    state
        .store
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .server_config(id)
        .ok_or_else(|| fail("服务器不存在"))
}

fn layout_json(layout: &layout::ServerLayout) -> Value {
    let (min, max) = layout
        .mcdr_start_command
        .as_deref()
        .map(layout::parse_memory_from_command)
        .unwrap_or((None, None));
    json!({
        "coreRel": layout.core_rel,
        "isMcdr": layout.is_mcdr,
        "mcdrStartCommand": layout.mcdr_start_command,
        "mcdrMemory": { "min": min, "max": max },
        "mcdrPluginsDir": layout.mcdr_plugins_dir.as_ref().map(|p| layout::to_root_rel(layout, p)).unwrap_or_default(),
        "mcdrConfigDir": layout.mcdr_config_dir.as_ref().map(|p| layout::to_root_rel(layout, p)).unwrap_or_default(),
        "mcPluginsDir": layout.mc_plugins_dir.as_ref().map(|p| layout::to_root_rel(layout, p)).unwrap_or_default(),
        "modsDir": layout.mods_dir.as_ref().map(|p| layout::to_root_rel(layout, p)).unwrap_or_default(),
        "configDir": layout.config_dir.as_ref().map(|p| layout::to_root_rel(layout, p)).unwrap_or_default(),
        "isProxy": layout.is_proxy,
        "proxyConfigFile": layout.proxy_config_file.as_ref().map(|p| layout::to_root_rel(layout, p)).unwrap_or_default(),
        "configuredPort": layout.configured_port
    })
}

// ---------------------------------------------------------------- images

const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const IMAGE_EXTS: &str = "png / jpg / jpeg / webp / gif / bmp";

fn image_mime(path: &Path) -> Result<&'static str, String> {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "png" => Ok("image/png"),
        "jpg" | "jpeg" => Ok("image/jpeg"),
        "webp" => Ok("image/webp"),
        "gif" => Ok("image/gif"),
        "bmp" => Ok("image/bmp"),
        other => Err(format!(
            "不支持的图片格式：{}，请用 {IMAGE_EXTS}",
            if other.is_empty() { "(没有扩展名)" } else { other }
        )),
    }
}

fn read_data_url(path: &Path) -> Result<Value, String> {
    let mime = image_mime(path)?;
    let metadata = fs::metadata(path).map_err(|_| "找不到这个文件")?;
    if !metadata.is_file() {
        return Err("选中的不是文件".into());
    }
    if metadata.len() == 0 {
        return Err("这个文件是空的".into());
    }
    if metadata.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "图片太大了（{:.1} MB），请换一张 {} MB 以内的",
            metadata.len() as f64 / 1024.0 / 1024.0,
            MAX_IMAGE_BYTES / 1024 / 1024
        ));
    }
    let bytes = fs::read(path).map_err(|err| format!("读取文件失败: {err}"))?;
    let data_url = format!("data:{mime};base64,{}", BASE64.encode(&bytes));
    Ok(json!({ "dataUrl": data_url, "bytes": bytes.len() }))
}

fn safe_icon_name(name: &str) -> bool {
    let len = name.chars().count();
    !name.is_empty()
        && name != "."
        && len <= 120
        && !name.contains("..")
        && !name
            .chars()
            .any(|c| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

#[cfg(windows)]
fn total_memory_bytes() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{
        GetPhysicallyInstalledSystemMemory, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };
    let mut kb: u64 = 0;
    if unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) } != 0 && kb > 0 {
        return kb.saturating_mul(1024);
    }
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 {
        status.ullTotalPhys
    } else {
        0
    }
}

#[cfg(not(windows))]
fn total_memory_bytes() -> u64 {
    0
}

fn app_info(app: &AppHandle, state: &AppState) -> Value {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let home = app
        .path()
        .home_dir()
        .unwrap_or_else(|_| PathBuf::from(""))
        .to_string_lossy()
        .to_string();
    json!({
        "version": format!("release {}", env!("CARGO_PKG_VERSION")),
        "electron": "Tauri 2",
        "node": "Rust",
        "chrome": "WebView2",
        "platform": "win32 x64",
        "userData": state.data_dir.dir.to_string_lossy(),
        "portable": state.data_dir.portable,
        "dataNote": state.data_dir.reason,
        "home": home,
        "cpus": cpus,
        "totalMem": total_memory_bytes(),
        "startedAt": state.started_at
    })
}

#[tauri::command]
pub async fn api_invoke(
    app: AppHandle,
    state: State<'_, AppState>,
    channel: String,
    args: Vec<Value>,
) -> Result<Value, String> {
    Ok(dispatch(app, &state, channel, args).await)
}

async fn dispatch(app: AppHandle, state: &AppState, channel: String, args: Vec<Value>) -> Value {
    match channel.as_str() {
        // ---------------------------------------------------------- 应用 / 设置
        "app:info" => ok(app_info(&app, state)),
        "settings:get" => match state.store.lock() {
            Ok(store) => ok(store.settings()),
            Err(_) => fail("配置锁已损坏"),
        },
        "settings:patch" => {
            let patch = match arg(&args, 0, "patch") {
                Ok(value) => value,
                Err(err) => return err,
            };
            let mut store = match state.store.lock() {
                Ok(store) => store,
                Err(_) => return fail("配置锁已损坏"),
            };
            match store.settings_patch(patch) {
                Ok(settings) => {
                    drop(store);
                    emit_changed(&app);
                    ok(settings)
                }
                Err(err) => fail(err),
            }
        }

        // ---------------------------------------------------------- 服务器列表
        "servers:list" => ok(Value::Array(
            state.manager.list().into_iter().map(|v| v.to_json()).collect(),
        )),
        "servers:stats" => ok(serde_json::to_value(state.manager.get_stats()).unwrap_or_else(|_| json!({}))),
        "servers:detect" => {
            let dir = match str_arg(&args, 0, "dir") {
                Ok(dir) => dir,
                Err(err) => return err,
            };
            ok(serde_json::to_value(importer::detect_server(dir, false)).unwrap_or_else(|_| json!({})))
        }
        "servers:add" => {
            let payload = match arg(&args, 0, "payload") {
                Ok(value) => value,
                Err(err) => return err,
            };
            let dir = payload.get("dir").and_then(Value::as_str).unwrap_or("");
            if !Path::new(dir).exists() {
                return fail("目录不存在");
            }
            let partial = payload.get("config").cloned().unwrap_or_else(|| json!({}));
            let detected = importer::detect_server(dir, true);
            let mut cfg = importer::server_from_detected(&detected, &partial);
            cfg.id = Uuid::new_v4().to_string();
            let settings = match state.store.lock() {
                Ok(store) => store.settings_typed(),
                Err(_) => return fail("配置锁已损坏"),
            };
            if cfg.java_path.is_empty() {
                cfg.java_path = settings.java_path.clone();
            }
            if partial.get("memoryMin").is_none() {
                cfg.memory_min = settings.default_memory_min;
            }
            if partial.get("memoryMax").is_none() {
                cfg.memory_max = settings.default_memory_max;
            }
            if cfg.mcdr && cfg.python_path.is_empty() {
                cfg.python_path = settings.python_path.clone();
            }
            let layout = layout::resolve_layout(&cfg);
            cfg.plugins_dir = layout
                .mc_plugins_dir
                .as_ref()
                .map(|p| layout::to_root_rel(&layout, p))
                .unwrap_or_default();
            cfg.mods_dir = layout
                .mods_dir
                .as_ref()
                .map(|p| layout::to_root_rel(&layout, p))
                .unwrap_or_default();
            let id = cfg.id.clone();
            let mut store = match state.store.lock() {
                Ok(store) => store,
                Err(_) => return fail("配置锁已损坏"),
            };
            if let Err(err) = store.add_server_value(cfg.to_value()) {
                return fail(err);
            }
            drop(store);
            emit_changed(&app);
            match state.manager.get_server(&id) {
                Some(view) => ok(view.to_json()),
                None => fail("服务器已添加，但读取失败"),
            }
        }
        "servers:update" => {
            let id = match str_arg(&args, 0, "id") {
                Ok(id) => id,
                Err(err) => return err,
            };
            let patch = match arg(&args, 1, "patch") {
                Ok(value) => value,
                Err(err) => return err,
            };
            let mut store = match state.store.lock() {
                Ok(store) => store,
                Err(_) => return fail("配置锁已损坏"),
            };
            match store.update_server_value(id, patch) {
                Ok(Some(value)) => {
                    drop(store);
                    emit_changed(&app);
                    ok(value)
                }
                Ok(None) => fail("服务器不存在"),
                Err(err) => fail(err),
            }
        }
        "server:minecraftIcon" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let cfg = match server_config(&state, id) { Ok(v) => v, Err(e) => return e };
            let layout = layout::resolve_layout(&cfg);
            match server_icon::read(&layout.core) {
                Some(data) => ok(json!(data)),
                None => ok(Value::Null),
            }
        }
        "server:setMinecraftIcon" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let source = match str_arg(&args, 1, "path") { Ok(v) => v, Err(e) => return e };
            let cfg = match server_config(&state, id) { Ok(v) => v, Err(e) => return e };
            let layout = layout::resolve_layout(&cfg);
            if layout.is_proxy {
                return fail("代理端没有服务器列表图标");
            }
            match server_icon::write(&layout.core, Path::new(source)) {
                Ok(path) => ok(json!({
                    "path": path.to_string_lossy(),
                    "dir": util::to_rel(&cfg.dir, &path)
                })),
                Err(err) => fail(err),
            }
        }
        "servers:delete" => {
            let id = match str_arg(&args, 0, "id") {
                Ok(id) => id,
                Err(err) => return err,
            };
            let mode = args.get(1).and_then(Value::as_str).unwrap_or("link");
            let confirm = args.get(2).and_then(Value::as_str).unwrap_or("");
            if state.manager.is_running(id) {
                return fail("请先停止服务器再删除");
            }
            let cfg = match server_config(&state, id) {
                Ok(cfg) => cfg,
                Err(err) => return err,
            };
            if mode == "files" {
                if confirm.trim() != cfg.name {
                    return fail("输入的服务器名称不一致，已取消删除");
                }
                let protected = vec![
                    state.data_dir.dir.clone(),
                    std::env::var_os("USERPROFILE")
                        .map(PathBuf::from)
                        .unwrap_or_default(),
                ];
                if let Some(why) = removal::why_not_deletable(&cfg.dir, &protected) {
                    return fail(format!("出于安全考虑没有删除：{why}"));
                }
                if let Err(err) = removal::trash_directory(&cfg.dir) {
                    return fail(err);
                }
            }
            let mut store = match state.store.lock() {
                Ok(store) => store,
                Err(_) => return fail("配置锁已损坏"),
            };
            match store.remove_server(id) {
                Ok(_) => {
                    drop(store);
                    state.manager.forget(id);
                    let _ = icons::remove_other_icons(&state.data_dir.dir, id, "");
                    emit_changed(&app);
                    ok(json!({ "mode": mode, "removed": true }))
                }
                Err(err) => fail(err),
            }
        }
        "servers:reorder" => {
            let ids = match arg(&args, 0, "ids").and_then(|value| {
                value.as_array().ok_or_else(|| fail("ids 需要数组"))
            }) {
                Ok(values) => values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
                Err(err) => return err,
            };
            let mut store = match state.store.lock() {
                Ok(store) => store,
                Err(_) => return fail("配置锁已损坏"),
            };
            match store.reorder(&ids) {
                Ok(()) => {
                    drop(store);
                    emit_changed(&app);
                    ok(json!(true))
                }
                Err(err) => fail(err),
            }
        }
        "servers:ports" => {
            let configs = match state.store.lock() {
                Ok(store) => store.server_configs(),
                Err(_) => return fail("配置锁已损坏"),
            };
            let mut out = serde_json::Map::new();
            for cfg in configs {
                out.insert(
                    cfg.id.clone(),
                    json!(layout::resolve_server_port(&cfg)),
                );
            }
            ok(Value::Object(out))
        }
        "layout:get" => {
            let id = match str_arg(&args, 0, "id") {
                Ok(id) => id,
                Err(err) => return err,
            };
            match server_config(&state, id) {
                Ok(cfg) => ok(layout_json(&layout::resolve_layout(&cfg))),
                Err(err) => err,
            }
        }

        // ---------------------------------------------------------- 进程
        "server:start" => {
            let id = match str_arg(&args, 0, "id") {
                Ok(id) => id,
                Err(err) => return err,
            };
            match state.manager.start(id).await {
                Ok(value) => ok(json!(value)),
                Err(err) => fail(err),
            }
        }
        "server:stop" => {
            let id = match str_arg(&args, 0, "id") {
                Ok(id) => id,
                Err(err) => return err,
            };
            let force = args.get(1).and_then(Value::as_bool).unwrap_or(false);
            state.manager.stop(id, force).await;
            ok(json!(true))
        }
        "server:restart" => {
            let id = match str_arg(&args, 0, "id") {
                Ok(id) => id,
                Err(err) => return err,
            };
            state.manager.restart(id).await;
            ok(json!(true))
        }
        "server:command" => {
            let id = match str_arg(&args, 0, "id") {
                Ok(id) => id,
                Err(err) => return err,
            };
            let cmd = match str_arg(&args, 1, "cmd") {
                Ok(cmd) => cmd,
                Err(err) => return err,
            };
            if state.manager.send_command(id, cmd).await {
                ok(json!(true))
            } else {
                fail("服务器未运行或指令发送失败")
            }
        }
        "server:logs" => {
            let id = match str_arg(&args, 0, "id") {
                Ok(id) => id,
                Err(err) => return err,
            };
            ok(serde_json::to_value(state.manager.logs(id)).unwrap_or_else(|_| json!([])))
        }
        "server:clearLogs" => {
            let id = match str_arg(&args, 0, "id") {
                Ok(id) => id,
                Err(err) => return err,
            };
            state.manager.clear_logs(id);
            ok(json!(true))
        }
        "server:acceptEula" => {
            let id = match str_arg(&args, 0, "id") {
                Ok(id) => id,
                Err(err) => return err,
            };
            if state.manager.accept_eula(id) {
                ok(json!(true))
            } else {
                fail("写入 eula.txt 失败")
            }
        }
        "server:writeStartScript" => {
            let id = match str_arg(&args, 0, "id") {
                Ok(id) => id,
                Err(err) => return err,
            };
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    match startscript::write_start_script(&cfg, &layout) {
                        Ok(result) => ok(serde_json::to_value(result).unwrap_or_else(|_| json!({}))),
                        Err(err) => fail(err),
                    }
                }
                Err(err) => err,
            }
        }

        // ---------------------------------------------------------- 环境探测
        "java:detect" => {
            let list = java::detect_java().await;
            let value = serde_json::to_value(&list).unwrap_or_else(|_| json!([]));
            if let Ok(mut store) = state.store.lock() {
                let mut patch = json!({ "javaList": value });
                let current = store.settings_typed().java_path;
                if current.is_empty() {
                    if let Some(first) = list.first() {
                        patch["javaPath"] = json!(first.path);
                    }
                }
                let _ = store.settings_patch(&patch);
            }
            ok(value)
        }
        "java:probe" => {
            let path = match str_arg(&args, 0, "path") {
                Ok(path) => path,
                Err(err) => return err,
            };
            ok(serde_json::to_value(java::probe_java(path).await).unwrap_or_else(|_| json!({})))
        }
        "server:create" => {
            let req = args.get(0).cloned().unwrap_or_else(|| json!({}));
            let name = req.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
            let dir = req.get("dir").and_then(Value::as_str).unwrap_or("");
            if name.is_empty() {
                return fail("请填写服务器名称");
            }
            if dir.is_empty() {
                return fail("请选择安装目录");
            }
            let target_dir = Path::new(dir).join(&name);
            if target_dir.exists() {
                if let Ok(entries) = fs::read_dir(&target_dir) {
                    if entries.flatten().next().is_some() {
                        return fail(format!("目录已存在且不为空：{}", target_dir.display()));
                    }
                }
            }
            let kind = req.get("kind").and_then(Value::as_str).unwrap_or("vanilla");
            let mc_version = req.get("mcVersion").and_then(Value::as_str).unwrap_or("");
            let wrap = req.get("mcdr").and_then(Value::as_bool).unwrap_or(false);
            let core_dir = if wrap { "server" } else { "" };
            let install_dir = if wrap { target_dir.join("server") } else { target_dir.clone() };

            let settings = match state.store.lock() {
                Ok(store) => store.settings_typed(),
                Err(_) => return fail("配置锁已损坏"),
            };
            let mut python_path = String::new();
            if wrap {
                let python = if let Some(path) = req.get("pythonPath").and_then(Value::as_str).filter(|p| !p.trim().is_empty()) {
                    python::probe_python(path.trim()).await
                } else {
                    python::detect_python().await.into_iter().next()
                };
                let ready = python::mcdr_ready(python.as_ref());
                if !ready.ok {
                    return fail(format!(
                        "{}。可以在设置里检测并安装 MCDReforged，或者先不勾选它，装完再加。",
                        ready.reason.unwrap_or_else(|| "MCDReforged 环境不可用".into())
                    ));
                }
                python_path = python.map(|info| info.path).unwrap_or_default();
            }

            let task_id = format!("create-{}", util::now_ms());
            let options = downloader::InstallOptions {
                motd: req.get("motd").and_then(Value::as_str).unwrap_or("").into(),
                port: req.get("port").and_then(Value::as_u64).and_then(|p| u16::try_from(p).ok()).unwrap_or(25565),
                max_players: 20,
                accept_eula: req.get("acceptEula").and_then(Value::as_bool).unwrap_or(false),
                online_mode: req.get("onlineMode").and_then(Value::as_bool).unwrap_or(true),
                build: req.get("build").and_then(Value::as_str).map(str::to_string),
                java_path: (!settings.java_path.is_empty()).then(|| settings.java_path.clone()),
            };
            let app_for_progress = app.clone();
            let mut emit = |progress: downloader::DownloadProgress| {
                let _ = app_for_progress.emit("download:progress", vec![
                    serde_json::to_value(progress).unwrap_or_else(|_| json!({}))
                ]);
            };
            let result = match downloader::install_server(
                &install_dir.to_string_lossy(),
                kind,
                mc_version,
                &options,
                &task_id,
                &mut emit,
            ).await {
                Ok(result) => result,
                Err(err) => return fail(err),
            };

            let need = if crate::model::is_proxy_kind(kind) {
                java::proxy_java_major(kind, mc_version)
            } else {
                java::required_java_major(mc_version)
            };
            let java_path = pick_java_path(&settings, need);

            let in_root = |rel: &str| {
                if core_dir.is_empty() { rel.to_string() } else { format!("{core_dir}/{rel}") }
            };
            let mut cfg = ServerConfig {
                id: Uuid::new_v4().to_string(),
                name: name.clone(),
                dir: target_dir.to_string_lossy().to_string(),
                jar: if result.jar.is_empty() { String::new() } else { in_root(&result.jar) },
                launch_args: result.launch_args.as_deref().map(in_root).unwrap_or_default(),
                start_script: String::new(),
                kind: kind.to_string(),
                mc_version: mc_version.to_string(),
                java_path,
                memory_min: req.get("memoryMin").and_then(Value::as_u64).unwrap_or(settings.default_memory_min),
                memory_max: req.get("memoryMax").and_then(Value::as_u64).unwrap_or(settings.default_memory_max),
                jvm_args: settings.default_jvm_args.clone(),
                server_args: if crate::model::is_proxy_kind(kind) { String::new() } else { "nogui".into() },
                core_dir: core_dir.to_string(),
                mcdr: wrap,
                python_path,
                icon: crate::importer::kind_label(kind).to_string(),
                color: crate::importer::kind_color(kind).to_string(),
                created_at: util::now_ms(),
                ..Default::default()
            };

            if wrap {
                let setup = mcdr::McdrSetup {
                    root: target_dir.to_string_lossy().to_string(),
                    core_dir: core_dir.to_string(),
                    jar: result.jar.clone(),
                    launch_args: result.launch_args.clone(),
                    kind: kind.to_string(),
                    mc_version: mc_version.to_string(),
                    memory_min: cfg.memory_min,
                    memory_max: cfg.memory_max,
                    python_path: cfg.python_path.clone(),
                    is_proxy: crate::model::is_proxy_kind(kind),
                };
                if let Err(err) = mcdr::init_mcdr_environment(&setup.root, &setup.python_path).await {
                    return fail(err);
                }
                if let Err(err) = mcdr::write_mcdr_config(&setup) {
                    return fail(err);
                }
                let _ = mcdr::write_mcdr_start_script(&setup);
            }

            let layout = layout::resolve_layout(&cfg);
            cfg.plugins_dir = layout.mc_plugins_dir.as_ref().map(|p| layout::to_root_rel(&layout, p)).unwrap_or_default();
            cfg.mods_dir = layout.mods_dir.as_ref().map(|p| layout::to_root_rel(&layout, p)).unwrap_or_default();
            let id = cfg.id.clone();
            {
                let mut store = match state.store.lock() {
                    Ok(store) => store,
                    Err(_) => return fail("配置锁已损坏"),
                };
                if let Err(err) = store.add_server_value(cfg.to_value()) {
                    return fail(err);
                }
            }
            if !wrap {
                let _ = startscript::write_start_script(&cfg, &layout);
            }
            emit_changed(&app);
            match state.manager.get_server(&id) {
                Some(view) => ok(view.to_json()),
                None => fail("服务器已创建，但读取失败"),
            }
        }

        // ---------------------------------------------------------- 文件
        "fs:list" => {
            let root = match str_arg(&args, 0, "root") { Ok(v) => v, Err(e) => return e };
            let rel = args.get(1).and_then(Value::as_str).unwrap_or("");
            ok(serde_json::to_value(files::list_dir(root, rel)).unwrap_or_else(|_| json!([])))
        }
        "fs:read" => {
            let root = match str_arg(&args, 0, "root") { Ok(v) => v, Err(e) => return e };
            let rel = args.get(1).and_then(Value::as_str).unwrap_or("");
            let Some(full) = util::safe_join(root, rel) else { return fail("路径越界") };
            if !full.is_file() {
                return fail("文件不存在");
            }
            let result = util::read_text_file(root, rel);
            ok(json!({
                "content": result.content,
                "size": result.size,
                "truncated": result.truncated,
                "binary": result.binary
            }))
        }
        "fs:write" => {
            let root = match str_arg(&args, 0, "root") { Ok(v) => v, Err(e) => return e };
            let rel = match str_arg(&args, 1, "rel") { Ok(v) => v, Err(e) => return e };
            let content = match str_arg(&args, 2, "content") { Ok(v) => v, Err(e) => return e };
            match util::write_text_file(root, rel, content) {
                Ok(()) => ok(json!(true)),
                Err(err) => fail(err),
            }
        }
        "fs:mkdir" => {
            let root = match str_arg(&args, 0, "root") { Ok(v) => v, Err(e) => return e };
            let rel = match str_arg(&args, 1, "rel") { Ok(v) => v, Err(e) => return e };
            match files::create_dir(root, rel) {
                Ok(()) => ok(json!(true)),
                Err(err) => fail(err),
            }
        }
        "fs:rename" => {
            let root = match str_arg(&args, 0, "root") { Ok(v) => v, Err(e) => return e };
            let rel = match str_arg(&args, 1, "rel") { Ok(v) => v, Err(e) => return e };
            let name = match str_arg(&args, 2, "newName") { Ok(v) => v, Err(e) => return e };
            match files::rename_path(root, rel, name) {
                Ok(()) => ok(json!(true)),
                Err(err) => fail(err),
            }
        }
        "fs:delete" => {
            let root = match str_arg(&args, 0, "root") { Ok(v) => v, Err(e) => return e };
            let rel = match str_arg(&args, 1, "rel") { Ok(v) => v, Err(e) => return e };
            match files::delete_path(root, rel) {
                Ok(how) => ok(json!({ "how": how })),
                Err(err) => fail(err),
            }
        }
        "fs:reveal" => {
            let root = match str_arg(&args, 0, "root") { Ok(v) => v, Err(e) => return e };
            let rel = args.get(1).and_then(Value::as_str).unwrap_or("");
            let Some(full) = util::safe_join(root, rel) else { return fail("路径越界") };
            match util::shell_reveal(&full.to_string_lossy()) {
                Ok(()) => ok(json!(true)),
                Err(err) => fail(err),
            }
        }
        "fs:dirSize" => {
            let root = match str_arg(&args, 0, "root") { Ok(v) => v, Err(e) => return e };
            let rel = args.get(1).and_then(Value::as_str).unwrap_or("");
            let Some(full) = util::safe_join(root, rel) else { return fail("路径越界") };
            let size = util::dir_size(&full, 3000);
            ok(json!({ "bytes": size.bytes, "files": size.files, "partial": size.partial }))
        }
        "fs:openPath" => {
            let root = match str_arg(&args, 0, "root") { Ok(v) => v, Err(e) => return e };
            let rel = args.get(1).and_then(Value::as_str).unwrap_or("");
            let Some(full) = util::safe_join(root, rel) else { return fail("路径越界") };
            match util::shell_open(&full.to_string_lossy()) {
                Ok(()) => ok(json!(true)),
                Err(err) => fail(err),
            }
        }

        // ---------------------------------------------------------- server.properties
        "props:read" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    let path = layout.server_properties.to_string_lossy().to_string();
                    if !Path::new(&path).exists() {
                        ok(Value::Null)
                    } else {
                        ok(serde_json::to_value(properties::parse_properties_file(&path)).unwrap_or_else(|_| json!([])))
                    }
                }
                Err(err) => err,
            }
        }
        "props:write" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let entries_value = match arg(&args, 1, "entries") { Ok(v) => v, Err(e) => return e };
            let entries: Vec<crate::model::PropertiesEntry> = match serde_json::from_value(entries_value.clone()) {
                Ok(entries) => entries,
                Err(err) => return fail(format!("属性格式不正确: {err}")),
            };
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    match properties::write_properties(&layout.server_properties.to_string_lossy(), &entries) {
                        Ok(()) => ok(json!(true)),
                        Err(err) => fail(err),
                    }
                }
                Err(err) => err,
            }
        }

        // ---------------------------------------------------------- 玩家
        "players:list" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let (cfg, online) = match state.manager.get_server(id) {
                Some(view) => (view.config, view.runtime.online_players),
                None => return fail("服务器不存在"),
            };
            let layout = layout::resolve_layout(&cfg);
            let list = players::list_players(&layout.players_dir.to_string_lossy(), &online);
            ok(serde_json::to_value(list).unwrap_or_else(|_| json!([])))
        }
        "players:setOp" | "players:setWhitelist" | "players:setBanned" => {
            let channel_name = channel.clone();
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let name = match str_arg(&args, 1, "name") { Ok(v) => v, Err(e) => return e };
            let value = args.get(2).and_then(Value::as_bool).unwrap_or(false);
            let cfg = match server_config(&state, id) { Ok(v) => v, Err(e) => return e };
            let layout = layout::resolve_layout(&cfg);
            let dir = layout.players_dir.to_string_lossy().to_string();
            let result = if channel_name == "players:setOp" {
                players::set_op(&dir, name, value)
            } else if channel_name == "players:setWhitelist" {
                players::set_whitelist(&dir, name, value)
            } else {
                players::set_banned(&dir, name, value)
            };
            if let Err(err) = result {
                return fail(err);
            }
            let command = match (channel_name.as_str(), value) {
                ("players:setOp", true) => Some(format!("op {name}")),
                ("players:setOp", false) => Some(format!("deop {name}")),
                ("players:setWhitelist", true) => Some(format!("whitelist add {name}")),
                ("players:setWhitelist", false) => Some(format!("whitelist remove {name}")),
                ("players:setBanned", true) => Some(format!("ban {name}")),
                ("players:setBanned", false) => Some(format!("pardon {name}")),
                _ => None,
            };
            if let Some(command) = command {
                let _ = state.manager.send_command(id, &command).await;
            }
            ok(json!(true))
        }
        "players:avatars" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let list = args.get(1).and_then(Value::as_array).cloned().unwrap_or_default();
            let players: Vec<avatars::AvatarPlayer> = list.into_iter().filter_map(|entry| {
                Some(avatars::AvatarPlayer {
                    name: entry.get("name")?.as_str()?.to_string(),
                    uuid: entry.get("uuid").and_then(Value::as_str).map(str::to_string),
                })
            }).collect();
            let _ = id;
            ok(serde_json::to_value(avatars::get_avatars(&state.data_dir.dir, &players)).unwrap_or_else(|_| json!({})))
        }
        "players:detail" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let name = match str_arg(&args, 1, "name") { Ok(v) => v, Err(e) => return e };
            let uuid = args.get(2).and_then(Value::as_str);
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    match player_details::get_player_profile(&cfg, &layout, name, uuid, &state.data_dir.dir) {
                        Ok(profile) => ok(profile),
                        Err(err) => fail(err),
                    }
                }
                Err(err) => err,
            }
        }
        "players:itemIcons" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let ids: Vec<String> = args.get(1).and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            let cfg = match server_config(&state, id) { Ok(v) => v, Err(e) => return e };
            let layout = layout::resolve_layout(&cfg);
            ok(player_details::get_item_icons(
                &cfg.mc_version,
                &ids,
                &state.data_dir.dir,
                layout.mods_dir.as_deref(),
            ))
        }

        // ---------------------------------------------------------- 系统对话框
        "app:pickDirectory" => {
            let title = args.get(0).and_then(Value::as_str).unwrap_or("选择文件夹");
            match app
                .dialog()
                .file()
                .set_title(title)
                .blocking_pick_folder()
                .and_then(|path| path.into_path().ok())
            {
                Some(path) => ok(json!(path.to_string_lossy())),
                None => ok(json!("")),
            }
        }
        "app:pickFile" => {
            let title = args.get(0).and_then(Value::as_str).unwrap_or("选择文件");
            let kind = args.get(1).and_then(Value::as_str).unwrap_or("");
            let mut builder = app.dialog().file().set_title(title);
            if kind == "image" {
                builder = builder.add_filter("Images", &["png", "jpg", "jpeg", "webp", "gif", "bmp"]);
            } else if kind == "png" {
                builder = builder.add_filter("PNG", &["png"]);
            }
            match builder
                .blocking_pick_file()
                .and_then(|path| path.into_path().ok())
            {
                Some(path) => ok(json!(path.to_string_lossy())),
                None => ok(json!("")),
            }
        }
        "app:openExternal" => {
            let url = match str_arg(&args, 0, "url") { Ok(v) => v, Err(e) => return e };
            let lower = url.to_ascii_lowercase();
            if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                return fail("只允许打开 http(s) 链接");
            }
            match util::shell_open(url) {
                Ok(()) => ok(json!(true)),
                Err(err) => fail(err),
            }
        }
        "shell:openFolder" => {
            let dir = match str_arg(&args, 0, "dir") { Ok(v) => v, Err(e) => return e };
            match util::shell_open(&dir) {
                Ok(()) => ok(json!(true)),
                Err(err) => fail(err),
            }
        }
        "app:revealUserData" => {
            let dir = state.data_dir.dir.clone();
            let _ = util::shell_open(&dir.to_string_lossy());
            ok(json!(dir.to_string_lossy()))
        }

        // ---------------------------------------------------------- 图片 / 图标
        "app:readImage" => {
            let path = match str_arg(&args, 0, "path") { Ok(v) => v, Err(e) => return e };
            match read_data_url(Path::new(path)) {
                Ok(data) => ok(data),
                Err(err) => fail(err),
            }
        }
        "app:readIcon" => {
            let name = match str_arg(&args, 0, "name") { Ok(v) => v, Err(e) => return e };
            if !safe_icon_name(name) {
                return fail("非法图标文件名");
            }
            let path = state.data_dir.dir.join("icons").join(name);
            match read_data_url(&path) {
                Ok(data) => ok(data),
                Err(err) => fail(err),
            }
        }
        "app:fetchImage" => {
            let url = match str_arg(&args, 0, "url") { Ok(v) => v, Err(e) => return e };
            match images::fetch_image_data_url(url) {
                Ok(data) => ok(serde_json::to_value(data).unwrap_or_else(|_| json!({}))),
                Err(err) => fail(err),
            }
        }
        "app:importIcon" => {
            let server_id = match str_arg(&args, 0, "serverId") { Ok(v) => v, Err(e) => return e };
            let src = match str_arg(&args, 1, "srcPath") { Ok(v) => v, Err(e) => return e };
            match icons::import_icon(&state.data_dir.dir, server_id, Path::new(src)) {
                Ok(imported) => ok(json!({ "name": imported.name, "bytes": imported.bytes })),
                Err(err) => fail(err),
            }
        }

        // ---------------------------------------------------------- 拓扑 / 配置 / 备份
        "topology:get" => {
            let configs = match state.store.lock() {
                Ok(store) => store.server_configs(),
                Err(_) => return fail("配置锁已损坏"),
            };
            let manager = state.manager.clone();
            let topo = topology::build_topology(&configs, &|id| {
                manager
                    .get_server(id)
                    .map(|view| view.runtime)
                    .unwrap_or_else(|| ServerRuntime::stopped(id))
            });
            ok(topo)
        }
        "configs:list" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    ok(serde_json::to_value(configs::list_configs(&layout)).unwrap_or_else(|_| json!([])))
                }
                Err(err) => err,
            }
        }
        "plugins:counts" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    let plugins = count_ext(layout.mcdr_plugins_dir.as_deref(), &[".mcdr", ".pyz", ".py"])
                        + count_ext(layout.mc_plugins_dir.as_deref(), &[".jar"]);
                    let mods = count_ext(layout.mods_dir.as_deref(), &[".jar"]);
                    ok(json!({ "plugins": plugins, "mods": mods }))
                }
                Err(err) => err,
            }
        }
        "plugins:list" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    ok(Value::Array(plugins::list_plugins(&layout, Some(&cfg.kind))))
                }
                Err(err) => err,
            }
        }
        "plugins:toggle" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let rel = match str_arg(&args, 1, "relPath") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    let full = match plugins::resolve_extension_file(&layout, rel) {
                        Ok(path) => path,
                        Err(err) => return fail(err),
                    };
                    let rel = util::to_rel(&cfg.dir, &full);
                    match plugins::toggle_plugin(&cfg.dir, &rel) {
                        Ok(path) => ok(json!(path)),
                        Err(err) => fail(err),
                    }
                }
                Err(err) => err,
            }
        }
        "plugins:setEnabled" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let paths: Vec<String> = args.get(1).and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            let enabled = args.get(2).and_then(Value::as_bool).unwrap_or(false);
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    let safe_paths: Result<Vec<String>, String> = paths
                        .iter()
                        .map(|path| {
                            plugins::resolve_extension_file(&layout, path)
                                .map(|full| util::to_rel(&cfg.dir, &full))
                        })
                        .collect();
                    match safe_paths {
                        Ok(paths) => ok(plugins::set_plugins_enabled(&cfg.dir, &paths, enabled)),
                        Err(err) => fail(err),
                    }
                }
                Err(err) => err,
            }
        }
        "plugins:delete" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let rel = match str_arg(&args, 1, "relPath") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    let full = match plugins::resolve_extension_file(&layout, rel) {
                        Ok(path) => path,
                        Err(err) => return fail(err),
                    };
                    let rel = util::to_rel(&cfg.dir, &full);
                    match files::delete_path(&cfg.dir, &rel) {
                        Ok(how) => ok(json!({ "how": how })),
                        Err(err) => fail(err),
                    }
                }
                Err(err) => err,
            }
        }
        "backups:list" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => ok(serde_json::to_value(backups::list_backups(Path::new(&cfg.dir))).unwrap_or_else(|_| json!([]))),
                Err(err) => err,
            }
        }
        "backups:create" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let label = args.get(1).and_then(Value::as_str).unwrap_or("");
            match server_config(&state, id) {
                Ok(cfg) => match backups::create_backup(Path::new(&cfg.dir), label) {
                    Ok(info) => ok(serde_json::to_value(info).unwrap_or_else(|_| json!({}))),
                    Err(err) => fail(err),
                },
                Err(err) => err,
            }
        }
        "backups:delete" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let rel = match str_arg(&args, 1, "relPath") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => match backups::delete_backup(Path::new(&cfg.dir), rel) {
                    Ok(()) => ok(json!(true)),
                    Err(err) => fail(err),
                },
                Err(err) => err,
            }
        }
        "backups:restore" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let rel = match str_arg(&args, 1, "relPath") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => match backups::restore_backup(Path::new(&cfg.dir), rel) {
                    Ok(path) => ok(json!(path)),
                    Err(err) => fail(err),
                },
                Err(err) => err,
            }
        }

        // ---------------------------------------------------------- 代理端
        "proxy:read" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) if cfg.is_proxy() => ok(proxy_config::read_proxy_file(&cfg)),
                Ok(_) => fail("这台服务器不是代理端"),
                Err(err) => err,
            }
        }
        "proxy:write" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let updates: Vec<crate::velocity::VelocityUpdate> = match serde_json::from_value(
                args.get(1).cloned().unwrap_or_else(|| json!([])),
            ) {
                Ok(value) => value,
                Err(err) => return fail(format!("代理端字段格式不正确: {err}")),
            };
            match server_config(&state, id) {
                Ok(cfg) if cfg.is_proxy() => match proxy_config::write_proxy_fields(&cfg, &updates, false) {
                    Ok(()) => ok(json!(true)),
                    Err(err) => fail(err),
                },
                Ok(_) => fail("这台服务器不是代理端"),
                Err(err) => err,
            }
        }
        "proxy:writeForcedHosts" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let mut hosts: Vec<crate::velocity::ProxyForcedHost> = match serde_json::from_value(
                args.get(1).cloned().unwrap_or_else(|| json!([])),
            ) {
                Ok(value) => value,
                Err(err) => return fail(format!("强制主机名格式不正确: {err}")),
            };
            let mut seen = std::collections::HashSet::new();
            for host in &mut hosts {
                host.host = host.host.trim().to_ascii_lowercase();
                host.targets = host
                    .targets
                    .iter()
                    .map(|target| target.trim().to_string())
                    .filter(|target| !target.is_empty())
                    .collect();
                let valid_host = !host.host.is_empty()
                    && host.host.len() <= 253
                    && host
                        .host
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '*' | '_' | ':'))
                    && !host.host.contains("..");
                if !valid_host {
                    return fail(format!("主机名不合法：{}", host.host));
                }
                if host.targets.is_empty() {
                    return fail(format!("{} 还没有选择后端", host.host));
                }
                if host.targets.iter().any(|t| t.len() > 64 || t.chars().any(char::is_control)) {
                    return fail(format!("{} 的后端名称不合法", host.host));
                }
                if !seen.insert(host.host.clone()) {
                    return fail(format!("主机名重复：{}", host.host));
                }
            }
            match server_config(&state, id) {
                Ok(cfg) if cfg.is_proxy() => {
                    if cfg.kind != "velocity" {
                        return fail("强制主机名目前只支持 Velocity");
                    }
                    let known: std::collections::HashSet<String> =
                        crate::velocity::read_velocity_file(&cfg.dir)
                            .servers
                            .into_iter()
                            .map(|server| server.name)
                            .collect();
                    for host in &hosts {
                        if let Some(missing) = host.targets.iter().find(|t| !known.contains(*t)) {
                            return fail(format!(
                                "{} 指向的后端 {} 不在 [servers] 里，请先添加这个后端",
                                host.host, missing
                            ));
                        }
                    }
                    match crate::velocity::write_velocity_forced_hosts(&cfg.dir, &hosts) {
                        Ok(()) => ok(json!(true)),
                        Err(err) => fail(err),
                    }
                }
                Ok(_) => fail("这台服务器不是代理端"),
                Err(err) => err,
            }
        }
        "proxy:writeServers" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let servers: Vec<crate::velocity::ProxyServer> = match serde_json::from_value(
                args.get(1).cloned().unwrap_or_else(|| json!([])),
            ) {
                Ok(value) => value,
                Err(err) => return fail(format!("后端列表格式不正确: {err}")),
            };
            let try_list: Vec<String> = args.get(2).and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            match server_config(&state, id) {
                Ok(cfg) if cfg.is_proxy() => match proxy_config::write_proxy_servers(&cfg, &servers, &try_list) {
                    Ok(()) => ok(json!(true)),
                    Err(err) => fail(err),
                },
                Ok(_) => fail("这台服务器不是代理端"),
                Err(err) => err,
            }
        }
        "proxy:checkBackends" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let cfg = match server_config(&state, id) { Ok(v) => v, Err(e) => return e };
            if !cfg.is_proxy() {
                return fail("这台服务器不是代理端");
            }
            let file = proxy_config::read_proxy_file(&cfg);
            let format = file.get("format").and_then(Value::as_str).unwrap_or("velocity");
            let proxy_format = if format == "bungee" { "bungee" } else { "velocity" };
            let secret = file.get("secret").and_then(Value::as_str).map(str::to_string);
            let entries: Vec<backends::BackendEntry> = file
                .get("servers")
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(|entry| {
                    Some(backends::BackendEntry {
                        name: entry.get("name")?.as_str()?.to_string(),
                        address: entry.get("address")?.as_str()?.to_string(),
                        host: entry.get("host").and_then(Value::as_str).unwrap_or("").to_string(),
                        port: entry.get("port").and_then(Value::as_u64).map(|p| p as u16),
                    })
                }).collect())
                .unwrap_or_default();
            let forwarding_mode = file.get("fields").and_then(Value::as_array)
                .and_then(|fields| fields.iter().find(|field| {
                    field.get("section").and_then(Value::as_str) == Some("")
                        && field.get("key").and_then(Value::as_str) == Some("player-info-forwarding-mode")
                }))
                .and_then(|field| field.get("value")).and_then(Value::as_str)
                .unwrap_or(if proxy_format == "bungee" { "legacy" } else { "none" })
                .to_string();
            let online_mode = file.get("fields").and_then(Value::as_array)
                .and_then(|fields| fields.iter().find(|field| {
                    field.get("section").and_then(Value::as_str) == Some("")
                        && matches!(field.get("key").and_then(Value::as_str), Some("online-mode") | Some("online_mode"))
                }))
                .and_then(|field| field.get("value")).and_then(Value::as_str)
                .map(|value| value == "true").unwrap_or(true);
            let managed = match state.store.lock() {
                Ok(store) => store.server_configs(),
                Err(_) => return fail("配置锁已损坏"),
            };
            let running_ids: HashSet<String> = state.manager.list().into_iter()
                .filter(|view| matches!(view.runtime.status.as_str(), "running" | "starting" | "stopping") || view.runtime.external_running)
                .map(|view| view.config.id)
                .collect();
            ok(Value::Array(backends::check_backends(&backends::BackendCheckOptions {
                proxy_secret: secret,
                forwarding_mode,
                proxy_online_mode: online_mode,
                proxy_format: proxy_format.to_string(),
                entries,
                managed,
                running_ids,
            })))
        }
        "servers:scanNetwork" => {
            let dir = match str_arg(&args, 0, "dir") { Ok(v) => v, Err(e) => return e };
            let managed = match state.store.lock() {
                Ok(store) => store.server_configs(),
                Err(_) => return fail("配置锁已损坏"),
            };
            match network::scan_network_import(dir, &managed) {
                Ok(result) => ok(result),
                Err(err) => fail(err),
            }
        }
        "network:status" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let cfg = match server_config(&state, id) { Ok(v) => v, Err(e) => return e };
            let servers = match state.store.lock() {
                Ok(store) => store.server_configs(),
                Err(_) => return fail("配置锁已损坏"),
            };
            if let Some(found) = network_join::find_joined_network(&cfg, &servers) {
                let proxy_id = found.get("proxy").and_then(|p| p.get("id")).and_then(Value::as_str).unwrap_or("");
                let alias = found.get("alias").and_then(Value::as_str).unwrap_or("");
                if let Ok(mut store) = state.store.lock() {
                    let _ = store.update_server_value(id, &json!({ "networkId": proxy_id, "networkAlias": alias }));
                }
                emit_changed(&app);
                return ok(json!({ "proxyId": proxy_id, "alias": alias }));
            }
            if !cfg.network_id.is_empty() {
                if let Ok(mut store) = state.store.lock() {
                    let _ = store.update_server_value(id, &json!({ "networkId": "", "networkAlias": "" }));
                }
                emit_changed(&app);
            }
            ok(Value::Null)
        }
        "network:join" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let proxy_id = match str_arg(&args, 1, "proxyId") { Ok(v) => v, Err(e) => return e };
            let (cfg, proxy, servers, java_path, running) = {
                let store = match state.store.lock() { Ok(store) => store, Err(_) => return fail("配置锁已损坏") };
                let cfg = match store.server_config(id) { Some(cfg) => cfg, None => return fail("服务器不存在") };
                let proxy = match store.server_config(proxy_id) { Some(cfg) => cfg, None => return fail("代理端不存在") };
                let servers = store.server_configs();
                let java = if cfg.java_path.is_empty() { store.settings_typed().java_path } else { cfg.java_path.clone() };
                (cfg, proxy, servers, java, state.manager.is_running(id))
            };
            if cfg.id == proxy.id {
                return fail("服务器不能加入自己");
            }
            if !cfg.network_id.is_empty() && cfg.network_id != proxy.id {
                if let Some(old) = servers.iter().find(|server| server.id == cfg.network_id) {
                    let _ = network_join::leave_network(&cfg, old);
                }
            }
            let task_id = format!("network-{}", util::now_ms());
            let app_for_progress = app.clone();
            let task_for_progress = task_id.clone();
            let progress: network_join::JoinProgress<'_> = Box::new(move |message, received, total| {
                let percent = if total > 0 { ((received as f64 / total as f64) * 100.0).min(100.0) as u32 } else { 0 };
                let _ = app_for_progress.emit("download:progress", vec![json!({
                    "taskId": task_for_progress,
                    "stage": "download",
                    "message": message,
                    "received": received,
                    "total": total,
                    "percent": percent
                })]);
            });
            let result = match network_join::join_server_to_network(
                &cfg,
                &proxy,
                Some(&servers),
                &network_join::JoinOptions { java_path: (!java_path.is_empty()).then_some(java_path), running },
                Some(progress),
            ) {
                Ok(result) => result,
                Err(err) => return fail(err),
            };
            let _ = app.emit("download:progress", vec![json!({
                "taskId": task_id, "stage": "done", "message": "跨服接入完成",
                "received": 0, "total": 0, "percent": 100
            })]);
            let alias = result.get("alias").and_then(Value::as_str).unwrap_or("");
            let mut patch = json!({ "networkId": proxy.id, "networkAlias": alias });
            if let Some(version) = result.get("mcVersion").and_then(Value::as_str).filter(|v| !v.is_empty()) {
                patch["mcVersion"] = json!(version);
            }
            if let Ok(mut store) = state.store.lock() {
                let _ = store.update_server_value(id, &patch);
            }
            emit_changed(&app);
            ok(result)
        }
        "network:leave" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let (cfg, servers) = {
                let store = match state.store.lock() { Ok(store) => store, Err(_) => return fail("配置锁已损坏") };
                let cfg = match store.server_config(id) { Some(cfg) => cfg, None => return fail("服务器不存在") };
                (cfg, store.server_configs())
            };
            let proxy = if !cfg.network_id.is_empty() {
                servers.iter().find(|server| server.id == cfg.network_id).cloned()
            } else {
                network_join::find_joined_network(&cfg, &servers)
                    .and_then(|found| serde_json::from_value(found.get("proxy")?.clone()).ok())
            };
            let Some(proxy) = proxy else { return fail("这台服务器没有写在任何代理端的服务器列表里") };
            match network_join::leave_network(&cfg, &proxy) {
                Ok(result) => {
                    if let Ok(mut store) = state.store.lock() {
                        let _ = store.update_server_value(id, &json!({ "networkId": "", "networkAlias": "" }));
                    }
                    emit_changed(&app);
                    ok(result)
                }
                Err(err) => fail(err),
            }
        }

        // ---------------------------------------------------------- 世界地图
        "map:info" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => ok(map_service::get_map_info(&cfg)),
                Err(err) => err,
            }
        }
        "map:tile" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let dim = match str_arg(&args, 1, "dim") { Ok(v) => v, Err(e) => return e };
            let rx = args.get(2).and_then(Value::as_i64).unwrap_or(0);
            let rz = args.get(3).and_then(Value::as_i64).unwrap_or(0);
            let step = args.get(4).and_then(Value::as_u64).unwrap_or(1) as u32;
            match server_config(&state, id) {
                Ok(cfg) => match map_service::get_tile(&cfg, dim, rx, rz, step) {
                    Ok(tile) => ok(tile),
                    Err(err) => fail(err),
                },
                Err(err) => err,
            }
        }
        "map:height" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let dim = match str_arg(&args, 1, "dim") { Ok(v) => v, Err(e) => return e };
            let x = args.get(2).and_then(Value::as_i64).unwrap_or(0);
            let z = args.get(3).and_then(Value::as_i64).unwrap_or(0);
            match server_config(&state, id) {
                Ok(cfg) => ok(json!(map_service::get_height(&cfg, dim, x, z))),
                Err(err) => err,
            }
        }
        "map:clear" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            map_service::clear(id);
            ok(json!(true))
        }
        "map:enableRcon" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    let entries = properties::parse_properties_file(&layout.server_properties.to_string_lossy());
                    if entries.is_empty() {
                        return fail("读不到 server.properties");
                    }
                    let result = rcon::with_rcon_enabled(&entries);
                    let new_entries: Vec<crate::model::PropertiesEntry> = match serde_json::from_value(
                        result.get("entries").cloned().unwrap_or_else(|| json!([])),
                    ) {
                        Ok(value) => value,
                        Err(err) => return fail(format!("属性格式不正确: {err}")),
                    };
                    match properties::write_properties(&layout.server_properties.to_string_lossy(), &new_entries) {
                        Ok(()) => ok(json!({
                            "port": result["port"],
                            "generatedPassword": result["generatedPassword"]
                        })),
                        Err(err) => fail(err),
                    }
                }
                Err(err) => err,
            }
        }
        "map:players" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            match server_config(&state, id) {
                Ok(cfg) => {
                    let layout = layout::resolve_layout(&cfg);
                    let properties = layout.server_properties.to_string_lossy().to_string();
                    let players_dir = layout.players_dir.to_string_lossy().to_string();
                    if rcon::read_rcon_config(&properties).is_some() {
                        return ok(Value::Array(
                            positions::poll_rcon_positions(&properties, &players_dir).await,
                        ));
                    }
                    if state.manager.is_running(id) {
                        let names = state.manager.get_server(id)
                            .map(|view| view.runtime.online_players)
                            .unwrap_or_default();
                        if names.is_empty() {
                            return ok(json!([]));
                        }
                        let start = state.manager.logs(id).len();
                        for name in &names {
                            let _ = state.manager.send_command(id, &format!("data get entity {name} Pos")).await;
                            let _ = state.manager.send_command(id, &format!("data get entity {name} Dimension")).await;
                        }
                        tokio::time::sleep(Duration::from_millis(900)).await;
                        let logs = state.manager.logs(id);
                        let mut found: std::collections::HashMap<String, (Option<(f64, f64, f64)>, Option<String>)> = std::collections::HashMap::new();
                        for line in logs.iter().skip(start) {
                            if let Some(parsed) = positions::parse_data_get_line(&line.text) {
                                match parsed {
                                    positions::DataGet::Pos { name, x, y, z } => {
                                        found.entry(name).or_default().0 = Some((x, y, z));
                                    }
                                    positions::DataGet::Dimension { name, dimension } => {
                                        found.entry(name).or_default().1 = Some(dimension);
                                    }
                                }
                            }
                        }
                        let out: Vec<Value> = found.into_iter().filter_map(|(name, (pos, dim))| {
                            let (x, y, z) = pos?;
                            Some(json!({
                                "name": name,
                                "x": x, "y": y, "z": z,
                                "dimension": dim.unwrap_or_else(|| "overworld".into())
                            }))
                        }).collect();
                        if !out.is_empty() {
                            return ok(Value::Array(out));
                        }
                    }
                    ok(Value::Array(positions::poll_log_positions(
                        &layout.core.to_string_lossy(),
                        &players_dir,
                    )))
                }
                Err(err) => err,
            }
        }
        "map:exportEstimate" => {
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let dim = match str_arg(&args, 1, "dim") { Ok(v) => v, Err(e) => return e };
            let mode = args.get(2).and_then(Value::as_str).unwrap_or("all");
            let step = args.get(3).and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()).unwrap_or(4);
            match server_config(&state, id) {
                Ok(cfg) => {
                    let info = map_service::get_map_info(&cfg);
                    match map_targets(&info, dim, mode, step) {
                        Ok((_, _, targets)) => ok(map_export::estimate_export(&targets, step)),
                        Err(err) => fail(err),
                    }
                }
                Err(err) => err,
            }
        }
        "map:exportControl" => {
            let action = match str_arg(&args, 0, "action") { Ok(v) => v, Err(e) => return e };
            match map_export::EXPORT_CONTROL.set(action) {
                Ok(()) => ok(json!(true)),
                Err(err) => fail(err),
            }
        }
        "map:export" => {
            map_export::EXPORT_CONTROL.reset();
            let id = match str_arg(&args, 0, "id") { Ok(v) => v, Err(e) => return e };
            let dim = match str_arg(&args, 1, "dim") { Ok(v) => v, Err(e) => return e };
            let mode = args.get(2).and_then(Value::as_str).unwrap_or("all");
            let step = args.get(3).and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok()).unwrap_or(4);
            let cfg = match server_config(&state, id) { Ok(v) => v, Err(e) => return e };
            let info = map_service::get_map_info(&cfg);
            let (region_dir, label, targets) = match map_targets(&info, dim, mode, step) {
                Ok(value) => value,
                Err(err) => return fail(err),
            };
            let Some(folder) = app.dialog().file().set_title("选择地图导出目录").blocking_pick_folder()
                .and_then(|path| path.into_path().ok())
            else {
                return ok(json!({ "canceled": true, "files": [], "components": 0, "failures": 0, "ms": 0 }));
            };
            let started = std::time::Instant::now();
            let total: usize = targets.iter().map(|target| target.regions.len()).sum();
            let mut done = 0usize;
            let mut failures = 0usize;
            let mut files = Vec::new();
            let mut canceled = false;
            let stamp = util::now_ms();
            let safe_name: String = cfg.name.chars()
                .filter(|c| !matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
                .take(48).collect();
            for target in &targets {
                if !map_export::EXPORT_CONTROL.wait() {
                    canceled = true;
                    break;
                }
                let file = folder.join(format!("{}-{}-{}-{stamp}.png", if safe_name.is_empty() { "server" } else { &safe_name }, label, target.label));
                let tmp = file.with_extension("png.tmp");
                let region_dir = region_dir.clone();
                let mut on_region = |region: &map_export::RegionRef, ok: bool| {
                    done += 1;
                    if !ok { failures += 1; }
                    let _ = app.emit("map:export-progress", vec![json!({
                        "serverId": id, "dim": dim, "done": done, "total": total, "label": target.label
                    })]);
                    let _ = region;
                };
                match map_export::write_target_png(
                    target,
                    &tmp,
                    |region| {
                        let buf = fs::read(Path::new(&region_dir).join(format!("r.{}.{}.mca", region.rx, region.rz))).ok()?;
                        let rendered = worldmap::render_region_from_buffer(&buf, target.step);
                        Some(map_export::ExportTile { size: rendered.width, rgba: rendered.rgba })
                    },
                    &map_export::EXPORT_CONTROL,
                    Some(&mut on_region),
                ) {
                    Ok(map_export::WriteOutcome::Done) => {}
                    Ok(map_export::WriteOutcome::Canceled) => {
                        let _ = fs::remove_file(&tmp);
                        canceled = true;
                        break;
                    }
                    Err(err) => {
                        let _ = fs::remove_file(&tmp);
                        return fail(err);
                    }
                }
                if let Err(err) = fs::rename(&tmp, &file) {
                    let _ = fs::remove_file(&tmp);
                    return fail(format!("写入导出文件失败: {err}"));
                }
                files.push(json!({
                    "path": file.to_string_lossy(),
                    "width": target.width,
                    "height": target.height,
                    "regions": target.regions.len()
                }));
            }
            ok(json!({
                "canceled": canceled,
                "dir": folder.to_string_lossy(),
                "files": files,
                "components": if mode == "components" { targets.len() } else { 1 },
                "failures": failures,
                "ms": started.elapsed().as_millis() as u64
            }))
        }

        // ---------------------------------------------------------- 扩展下载源
        "registry:search" => {
            let source = match str_arg(&args, 0, "source") { Ok(v) => v, Err(e) => return e };
            let opts = args.get(1).cloned().unwrap_or_else(|| json!({}));
            let query = opts.get("query").and_then(Value::as_str).unwrap_or("");
            let kind = opts.get("kind").and_then(Value::as_str).unwrap_or("mod");
            let game_version = opts.get("gameVersion").and_then(Value::as_str).map(str::to_string);
            let loader = opts.get("loader").and_then(Value::as_str).map(str::to_string);
            let limit = opts.get("limit").and_then(Value::as_u64).map(|v| v as u32);
            let offset = opts.get("offset").and_then(Value::as_u64).map(|v| v as u32);
            let server_kind = opts.get("serverKind").and_then(Value::as_str).unwrap_or("");
            let result = match source {
                "modrinth" => {
                    let options = registry::ModrinthSearchOptions {
                        query: query.to_string(),
                        project_type: if kind == "plugin" { "plugin".into() } else { "mod".into() },
                        game_version,
                        loader,
                        limit,
                        offset,
                        index: Some(if query.trim().is_empty() { "downloads".into() } else { "relevance".into() }),
                        ..Default::default()
                    };
                    registry::search_modrinth(&options).map(|result| {
                        json!({
                            "total": result.total,
                            "hits": result.hits.iter().map(registry::modrinth_hit_as_registry).collect::<Vec<_>>()
                        })
                    })
                }
                "hangar" => {
                    let options = sources::SearchOptions { query: query.into(), game_version, loader, kind: kind.into(), limit, offset, api_key: None };
                    sources::search_hangar(&options, &sources::hangar_platform(server_kind)).and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
                }
                "spigot" => {
                    let options = sources::SearchOptions { query: query.into(), game_version, loader, kind: kind.into(), limit, offset, api_key: None };
                    sources::search_spigot(&options).and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
                }
                "curseforge" => {
                    let api_key = state.store.lock().ok().and_then(|store| Some(store.settings_typed().curseforge_api_key)).filter(|key| !key.is_empty());
                    let options = sources::SearchOptions { query: query.into(), game_version, loader, kind: kind.into(), limit, offset, api_key };
                    sources::search_curseforge(&options).and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
                }
                _ => Err(format!("未知的下载源：{source}")),
            };
            match result {
                Ok(value) => ok(value),
                Err(err) => fail(err),
            }
        }
        "registry:versions" => {
            let source = match str_arg(&args, 0, "source") { Ok(v) => v, Err(e) => return e };
            let id = match str_arg(&args, 1, "id") { Ok(v) => v, Err(e) => return e };
            let filter = args.get(2).cloned().unwrap_or_else(|| json!({}));
            let game_version = filter.get("gameVersion").and_then(Value::as_str);
            let loader = filter.get("loader").and_then(Value::as_str);
            let server_kind = filter.get("serverKind").and_then(Value::as_str).unwrap_or("");
            let result = match source {
                "modrinth" => registry::modrinth_versions(id, &registry::ModrinthVersionFilter {
                    game_version: game_version.map(str::to_string),
                    loader: loader.map(str::to_string),
                }).map(|list| list.iter().map(registry::version_for_registry).collect::<Vec<_>>()),
                "hangar" => sources::hangar_versions(id, &sources::hangar_platform(server_kind), game_version),
                "spigot" => sources::spigot_versions(id),
                "curseforge" => {
                    let key = state.store.lock().ok().and_then(|store| Some(store.settings_typed().curseforge_api_key)).filter(|key| !key.is_empty());
                    sources::curseforge_versions(id, key.as_deref(), game_version, loader)
                }
                _ => Err(format!("未知的下载源：{source}")),
            };
            match result {
                Ok(list) => ok(serde_json::to_value(list).unwrap_or_else(|_| json!([]))),
                Err(err) => fail(err),
            }
        }
        "registry:mcdrList" => {
            let force = args.get(0).and_then(Value::as_bool).unwrap_or(false);
            match registry::list_mcdr_plugins(&state.data_dir.dir.join("cache"), force) {
                Ok(list) => ok(serde_json::to_value(list).unwrap_or_else(|_| json!([]))),
                Err(err) => fail(err),
            }
        }
        "registry:mcdrReleases" => {
            let repository = match str_arg(&args, 0, "repository") { Ok(v) => v, Err(e) => return e };
            match registry::mcdr_releases_from_github(repository) {
                Ok(list) => ok(serde_json::to_value(list).unwrap_or_else(|_| json!([]))),
                Err(err) => fail(err),
            }
        }
        "mcmod:search" => {
            let query = match str_arg(&args, 0, "query") { Ok(v) => v, Err(e) => return e };
            ok(serde_json::to_value(mcmod::search_mcmod_classes(query)).unwrap_or_else(|_| json!([])))
        }
        "mcmod:downloads" => {
            let class_id = match str_arg(&args, 0, "classId") { Ok(v) => v, Err(e) => return e };
            match mcmod::lookup_mcmod_downloads(class_id) {
                Some(list) => {
                    let files = mcmod::lookup_mcmod_page(class_id)
                        .map(|page| page.links)
                        .unwrap_or_default();
                    let files = mod_sources::attach_download_urls(list.files.clone(), &files);
                    ok(json!({ "classId": list.class_id, "title": list.title, "files": files }))
                }
                None => ok(Value::Null),
            }
        }
        "mcmod:relations" => {
            let req = args.get(0).cloned().unwrap_or_else(|| json!({}));
            let request: mcmod::McmodRelationRequest = match serde_json::from_value(req) {
                Ok(value) => value,
                Err(err) => return fail(format!("百科查询参数不正确: {err}")),
            };
            ok(serde_json::to_value(mcmod::lookup_mcmod_relations(&request)).unwrap_or_else(|_| Value::Null))
        }
        "registry:latest" => {
            let server_id = match str_arg(&args, 0, "serverId") { Ok(v) => v, Err(e) => return e };
            let req = args.get(1).cloned().unwrap_or_else(|| json!({}));
            let cfg = match server_config(&state, server_id) { Ok(v) => v, Err(e) => return e };
            let id = req.get("id").and_then(Value::as_str).unwrap_or("");
            let name = req.get("name").and_then(Value::as_str);
            let kind = req.get("kind").and_then(Value::as_str).unwrap_or("mod");
            let project = registry::resolve_modrinth_project(&registry::WantedProject {
                id: id.into(), name: name.map(str::to_string), kind: kind.into()
            });
            let Some(project) = project else { return ok(Value::Null) };
            let versions = registry::modrinth_versions(&project.project_id, &registry::ModrinthVersionFilter {
                game_version: (!cfg.mc_version.is_empty()).then(|| cfg.mc_version.clone()),
                loader: {
                    let loader = registry::modrinth_loader_for_kind(&cfg.kind);
                    (!loader.is_empty()).then_some(loader)
                },
            });
            match versions {
                Ok(list) => {
                    if let Some(version) = registry::latest_version(&list) {
                        ok(json!({
                            "projectId": project.project_id,
                            "slug": project.slug,
                            "title": project.title,
                            "source": "modrinth",
                            "version": registry::version_for_registry(&version)
                        }))
                    } else {
                        ok(Value::Null)
                    }
                }
                Err(err) => fail(err),
            }
        }
        "registry:compat" => {
            let server_id = match str_arg(&args, 0, "serverId") { Ok(v) => v, Err(e) => return e };
            let items = args.get(1).and_then(Value::as_array).cloned().unwrap_or_default();
            let cfg = match server_config(&state, server_id) { Ok(v) => v, Err(e) => return e };
            let filter = registry::ModrinthVersionFilter {
                game_version: (!cfg.mc_version.is_empty()).then(|| cfg.mc_version.clone()),
                loader: {
                    let loader = registry::modrinth_loader_for_kind(&cfg.kind);
                    (!loader.is_empty()).then_some(loader)
                },
            };
            let mut out = serde_json::Map::new();
            for item in items {
                let key = item.get("key").and_then(Value::as_str).unwrap_or("");
                let wanted = registry::WantedProject {
                    id: item.get("id").and_then(Value::as_str).unwrap_or("").into(),
                    name: item.get("name").and_then(Value::as_str).map(str::to_string),
                    kind: item.get("kind").and_then(Value::as_str).unwrap_or("mod").into(),
                };
                let value = match registry::modrinth_compatibility(&wanted, &filter) {
                    registry::ModCompat::Ok => "ok",
                    registry::ModCompat::Bad => "bad",
                    registry::ModCompat::Unknown => "unknown",
                };
                out.insert(key.into(), json!(value));
            }
            ok(Value::Object(out))
        }
        "registry:install" => {
            let req = args.get(0).cloned().unwrap_or_else(|| json!({}));
            let server_id = req.get("serverId").and_then(Value::as_str).unwrap_or("");
            let url = req.get("url").and_then(Value::as_str).unwrap_or("");
            let file_name = req.get("fileName").and_then(Value::as_str).unwrap_or("");
            let target = req.get("target").and_then(Value::as_str).unwrap_or("mod");
            let file_size = req.get("fileSize").and_then(Value::as_u64);
            if url.is_empty() || file_name.is_empty() {
                return fail("这个版本没有可用的下载地址");
            }
            let lower_url = url.to_ascii_lowercase();
            if !(lower_url.starts_with("https://") || lower_url.starts_with("http://")) {
                return fail("下载地址协议不正确");
            }
            let file_name = match util::safe_file_name(file_name) {
                Some(name) => name,
                None => return fail("下载文件名不合法"),
            };
            let cfg = match server_config(&state, server_id) { Ok(v) => v, Err(e) => return e };
            let layout = layout::resolve_layout(&cfg);
            let dir = match target {
                "plugin" => layout.mc_plugins_dir.clone().unwrap_or_else(|| layout.core.join("plugins")),
                "mcdr" => layout.mcdr_plugins_dir.clone().unwrap_or_else(|| layout.root.join("plugins")),
                _ => layout.mods_dir.clone().unwrap_or_else(|| layout.core.join("mods")),
            };
            if fs::create_dir_all(&dir).is_err() {
                return fail("创建扩展目录失败");
            }
            let dest = dir.join(&file_name);
            let task_id = format!("install-{}", util::now_ms());
            let mut progress = |received: u64, total: u64| {
                let percent = if total > 0 { ((received as f64 / total as f64) * 100.0).min(100.0) as u32 } else { 0 };
                let _ = app.emit("download:progress", vec![json!({
                    "taskId": task_id, "stage": "download",
                    "message": format!("正在下载 {file_name}"),
                    "received": received, "total": total, "percent": percent
                })]);
            };
            let expect = downloader::DownloadExpect { size: file_size, checksum: None };
            if let Err(err) = downloader::download_file(url, &dest, Some(&mut progress), Some(&expect)) {
                return fail(err);
            }
            let _ = app.emit("download:progress", vec![json!({
                "taskId": task_id, "stage": "done", "message": "安装完成",
                "received": 0, "total": 0, "percent": 100
            })]);
            let bytes = fs::metadata(&dest).map(|meta| meta.len()).unwrap_or(0);
            ok(json!({
                "path": dest.to_string_lossy(),
                "relPath": util::to_rel(&cfg.dir, &dest),
                "bytes": bytes,
                "dir": util::to_rel(&cfg.dir, &dir)
            }))
        }

        // ---------------------------------------------------------- 环境 / 版本
        "python:detect" => {
            let path = args.get(0).and_then(Value::as_str);
            let list = if let Some(path) = path {
                python::probe_python(path).await.into_iter().collect::<Vec<_>>()
            } else {
                let list = python::detect_python().await;
                if let Ok(mut store) = state.store.lock() {
                    let value = serde_json::to_value(&list).unwrap_or_else(|_| json!([]));
                    let mut patch = json!({ "pythonList": value });
                    if store.settings_typed().python_path.is_empty() {
                        if let Some(first) = list.first() {
                            patch["pythonPath"] = json!(first.path);
                        }
                    }
                    let _ = store.settings_patch(&patch);
                }
                list
            };
            ok(Value::Array(list.iter().map(python::python_info_json).collect()))
        }
        "python:installMcdr" => {
            let path = match str_arg(&args, 0, "path") { Ok(v) => v, Err(e) => return e };
            if path.trim().is_empty() {
                return fail("请先选择一个 Python");
            }
            if python::probe_python(path.trim()).await.is_none() {
                return fail("这个路径不是能用的 python.exe");
            }
            if let Err(err) = python::install_mcdr(path.trim()).await {
                return fail(err);
            }
            let after = python::probe_python(path.trim()).await;
            if let Ok(mut store) = state.store.lock() {
                let mut patch = json!({ "pythonPath": path.trim() });
                if let Some(info) = &after {
                    patch["pythonList"] = json!([python::python_info_json(info)]);
                }
                let _ = store.settings_patch(&patch);
            }
            let _ = app.emit("download:progress", vec![json!({
                "taskId": "mcdr-install", "stage": "done",
                "message": "MCDReforged 安装完成",
                "received": 0, "total": 0, "percent": 100
            })]);
            ok(after.as_ref().map(python::python_info_json).unwrap_or(Value::Null))
        }
        "versions:list" => {
            let kind = match str_arg(&args, 0, "kind") { Ok(v) => v, Err(e) => return e };
            match downloader::list_versions(kind) {
                Ok(list) => ok(Value::Array(list)),
                Err(err) => fail(err),
            }
        }
        // ---------------------------------------------------------- 窗口
        "window:minimize" => match main_window(&app) {
            Ok(window) => match window.minimize() {
                Ok(()) => ok(json!(true)),
                Err(err) => fail(err.to_string()),
            },
            Err(err) => err,
        },
        "window:maximize" => match main_window(&app) {
            Ok(window) => {
                let maximized = window.is_maximized().unwrap_or(false);
                let result = if maximized { window.unmaximize() } else { window.maximize() };
                match result {
                    Ok(()) => ok(json!(window.is_maximized().unwrap_or(false))),
                    Err(err) => fail(err.to_string()),
                }
            }
            Err(err) => err,
        },
        "window:close" => match main_window(&app) {
            Ok(window) => match window.close() {
                Ok(()) => ok(json!(true)),
                Err(err) => fail(err.to_string()),
            },
            Err(err) => err,
        },
        "window:isMaximized" => match main_window(&app) {
            Ok(window) => ok(json!(window.is_maximized().unwrap_or(false))),
            Err(err) => err,
        },

        other => fail(format!("未知的 IPC 通道: {other}")),
    }
}

fn pick_java_path(settings: &crate::model::AppSettings, need: u32) -> String {
    let mut usable: Vec<crate::model::JavaInfo> = settings.java_list.iter()
        .filter_map(|value| serde_json::from_value(value.clone()).ok())
        .filter(|info: &crate::model::JavaInfo| info.valid && info.major >= need)
        .collect();
    usable.sort_by_key(|info| info.major);
    if let Some(current) = settings.java_list.iter()
        .filter_map(|value| serde_json::from_value::<crate::model::JavaInfo>(value.clone()).ok())
        .find(|info| info.path == settings.java_path && info.major >= need)
    {
        return current.path;
    }
    usable.first().map(|info| info.path.clone()).unwrap_or_else(|| settings.java_path.clone())
}

fn count_ext(dir: Option<&Path>, exts: &[&str]) -> usize {
    let Some(dir) = dir else { return 0 };
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with('.') {
                return false;
            }
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                return true;
            }
            let lower = name.strip_suffix(".disabled").unwrap_or(&name);
            exts.iter().any(|ext| lower.ends_with(ext))
        })
        .count()
}

fn map_targets(
    info: &Value,
    dim_id: &str,
    mode: &str,
    step: u32,
) -> Result<(String, String, Vec<map_export::ExportTarget>), String> {
    let dim = info.get("dimensions").and_then(Value::as_array)
        .and_then(|list| list.iter().find(|item| item.get("id").and_then(Value::as_str) == Some(dim_id)))
        .ok_or_else(|| "这个维度还没有可导出的区域".to_string())?;
    let region_dir = dim.get("regionDir").and_then(Value::as_str).unwrap_or("").to_string();
    let label = dim.get("label").and_then(Value::as_str).unwrap_or(dim_id).to_string();
    let regions: Vec<map_export::RegionRef> = dim.get("regions").and_then(Value::as_array)
        .map(|list| list.iter().filter_map(|region| {
            Some(map_export::RegionRef {
                rx: region.get("rx")?.as_i64()?,
                rz: region.get("rz")?.as_i64()?,
            })
        }).collect())
        .unwrap_or_default();
    if regions.is_empty() {
        return Err("这个维度还没有可导出的区域".into());
    }
    Ok((region_dir, label, map_export::make_export_targets(&regions, mode, step)))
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
            "craftdesk-api-{tag}-{}-{stamp}",
            std::process::id()
        ))
    }

    #[test]
    fn icon_names_follow_the_same_whitelist_as_electron() {
        assert!(safe_icon_name("abc-DEF_1.png"));
        assert!(!safe_icon_name(""));
        assert!(!safe_icon_name("."));
        assert!(!safe_icon_name(".."));
        assert!(!safe_icon_name("C:foo"));
        assert!(!safe_icon_name("a/b.png"));
        assert!(!safe_icon_name("a\\b.png"));
        assert!(!safe_icon_name("a..b"));
        assert!(!safe_icon_name(&"a".repeat(121)));
    }

    #[test]
    fn image_extension_whitelist_rejects_non_images() {
        assert_eq!(image_mime(Path::new("a.PNG")).unwrap(), "image/png");
        assert_eq!(image_mime(Path::new("a.jpeg")).unwrap(), "image/jpeg");
        assert!(image_mime(Path::new("secrets.env")).is_err());
        assert!(image_mime(Path::new("a.svg")).is_err());
        assert!(image_mime(Path::new("noext")).is_err());
    }

    #[test]
    fn read_data_url_rejects_empty_and_non_image_files() {
        let dir = temp_dir("reject");
        fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.png");
        fs::write(&empty, []).unwrap();
        assert!(read_data_url(&empty).is_err());
        let text = dir.join("secret.txt");
        fs::write(&text, b"not an image").unwrap();
        assert!(read_data_url(&text).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn read_data_url_accepts_a_real_image_extension() {
        let dir = temp_dir("accept");
        fs::create_dir_all(&dir).unwrap();
        let png = dir.join("icon.png");
        fs::write(&png, b"\x89PNG\r\n\x1a\nfake").unwrap();
        let result = read_data_url(&png).expect("png should be accepted");
        assert!(result["dataUrl"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        let _ = fs::remove_dir_all(dir);
    }
}
