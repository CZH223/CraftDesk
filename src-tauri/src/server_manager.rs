//! Process lifecycle, log parsing, runtime status, ping polling and stats.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, Command};
use tokio::sync::Mutex as AsyncMutex;

use crate::files;
use crate::java;
use crate::layout;
use crate::model::{now_ms, LogLine, ServerConfig, ServerRuntime};
use crate::ping::{looks_like_player_names, ping_server};
use crate::store::Store;
use crate::util;

const UTF8_CONSOLE_FLAGS: &[&str] = &[
    "-Dfile.encoding=UTF-8",
    "-Dstdout.encoding=UTF-8",
    "-Dstderr.encoding=UTF-8",
    "-Dsun.stdout.encoding=UTF-8",
    "-Dsun.stderr.encoding=UTF-8",
];

#[derive(Clone, Debug, Serialize)]
pub struct ProcStat {
    pub mem: u64,
    pub cpu: f64,
}

struct ProcState {
    pid: Option<u32>,
    stdin: Option<Arc<AsyncMutex<ChildStdin>>>,
    status: String,
    started_at: Option<u64>,
    online: HashSet<String>,
    pinged: Option<u32>,
    ping_max: Option<u32>,
    port_alive: bool,
    max_players: u32,
    port: Option<u16>,
    tps: Option<f64>,
    exit_code: Option<i32>,
    issue: Option<String>,
    issue_detail: String,
    logs: Vec<LogLine>,
    intentional_stop: bool,
    log_cap: usize,
    backend_ports: Option<Vec<u16>>,
}

impl Default for ProcState {
    fn default() -> Self {
        Self {
            pid: None,
            stdin: None,
            status: "stopped".into(),
            started_at: None,
            online: HashSet::new(),
            pinged: None,
            ping_max: None,
            port_alive: false,
            max_players: 20,
            port: None,
            tps: None,
            exit_code: None,
            issue: None,
            issue_detail: String::new(),
            logs: Vec::new(),
            intentional_stop: false,
            log_cap: 4000,
            backend_ports: None,
        }
    }
}

#[derive(Default)]
struct Inner {
    procs: HashMap<String, ProcState>,
    last_stats: HashMap<String, ProcStat>,
    tick: u64,
}

#[derive(Clone)]
pub struct ServerManager {
    inner: Arc<Mutex<Inner>>,
    store: Arc<Mutex<Store>>,
    app: AppHandle,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn runtime_from(id: &str, p: &ProcState) -> ServerRuntime {
    let uptime = p
        .started_at
        .map(|started| (now_ms().saturating_sub(started)) / 1000)
        .unwrap_or(0);
    let mut online: Vec<String> = p.online.iter().cloned().collect();
    online.sort();
    ServerRuntime {
        id: id.into(),
        status: p.status.clone(),
        pid: p.pid,
        started_at: p.started_at,
        uptime,
        online_count: p.pinged.unwrap_or(online.len() as u32),
        online_players: online,
        max_players: p.ping_max.unwrap_or(p.max_players),
        external_running: p.pid.is_none() && p.port_alive,
        port: p.port,
        tps: p.tps,
        exit_code: p.exit_code,
        issue: p.issue.clone(),
        issue_detail: p.issue_detail.clone(),
    }
}

fn static_regex(pattern: &'static str) -> &'static Regex {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, &'static Regex>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(re) = guard.get(pattern) {
        return re;
    }
    let leaked: &'static Regex = Box::leak(Box::new(Regex::new(pattern).unwrap()));
    guard.insert(pattern, leaked);
    leaked
}

pub fn split_args(input: &str) -> Vec<String> {
    util::split_args(input)
}

pub fn parse_line(raw: &str) -> LogLine {
    let clean = util::strip_ansi(raw);
    let mut level = "info".to_string();
    let mut text = clean.clone();

    if let Some(caps) = static_regex(
        r"^\[\d{2}:\d{2}:\d{2}\]\s*\[([^\]]+)\](?:\s*\[([^\]]*\.[^\]]*)\])?:\s?(.*)$",
    )
    .captures(&clean)
    {
        let src = caps[1].to_string();
        text = caps[3].to_string();
        let lower = src.to_ascii_lowercase();
        level = if lower.contains("/fatal") || lower.contains("/error") {
            "error"
        } else if lower.contains("/warn") {
            "warn"
        } else if lower.contains("/debug") || lower.contains("trace") {
            "debug"
        } else {
            "info"
        }
        .into();
    } else if let Some(caps) = static_regex(
        r"^\[\d{2}:\d{2}:\d{2}\s?(INFO|WARN|ERROR|FATAL|DEBUG)?\]:?\s?(.*)$",
    )
    .captures(&clean)
    {
        let lv = caps
            .get(1)
            .map(|m| m.as_str().to_ascii_lowercase())
            .unwrap_or_else(|| "info".into());
        level = match lv.as_str() {
            "warn" | "error" | "debug" | "info" => lv,
            _ => "info".into(),
        };
        text = caps[2].to_string();
    }

    let mut line = LogLine {
        t: now_ms(),
        level,
        text: text.clone(),
        raw: clean,
        player: None,
    };
    if let Some(caps) = static_regex(r"^<([A-Za-z0-9_]{1,16})>\s?(.*)$").captures(&text) {
        line.level = "chat".into();
        line.player = Some(caps[1].to_string());
        line.text = caps[2].to_string();
    }
    line
}

fn decode_line(raw: &[u8]) -> String {
    let raw = raw.strip_suffix(b"\n").unwrap_or(raw);
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    util::read_text_lossy(raw)
}

async fn pump_reader<R: AsyncRead + Unpin>(reader: R, manager: ServerManager, id: String) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => break,
            Ok(_) => {
                if buf.len() > 1 << 20 {
                    manager.handle_line(&id, &util::read_text_lossy(&buf));
                    continue;
                }
                manager.handle_line(&id, &decode_line(&buf));
            }
            Err(_) => break,
        }
    }
    if !buf.is_empty() {
        manager.handle_line(&id, &decode_line(&buf));
    }
}

impl ServerManager {
    pub fn new(store: Arc<Mutex<Store>>, app: AppHandle) -> Self {
        let manager = Self {
            inner: Arc::new(Mutex::new(Inner::default())),
            store,
            app,
        };
        let players = manager.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(6)).await;
                players.poll_players().await;
            }
        });
        let stats = manager.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                stats.poll_stats().await;
            }
        });
        manager
    }

    fn emit_status(&self, id: &str, runtime: &ServerRuntime) {
        let payload = serde_json::to_value(runtime).unwrap_or_else(|_| json!({}));
        let _ = self.app.emit("status", vec![json!(id), payload]);
    }

    fn emit_log(&self, id: &str, line: &LogLine) {
        let payload = serde_json::to_value(line).unwrap_or_else(|_| json!({}));
        let _ = self.app.emit("log", vec![json!(id), payload]);
    }

    fn emit_servers_changed(&self) {
        let _ = self.app.emit("servers:changed", Vec::<Value>::new());
    }

    pub fn list(&self) -> Vec<ServerView> {
        let configs = lock(&self.store).server_configs();
        let inner = lock(&self.inner);
        configs
            .into_iter()
            .map(|cfg| {
                let p = inner.procs.get(&cfg.id);
                let runtime = p
                    .map(|p| runtime_from(&cfg.id, p))
                    .unwrap_or_else(|| ServerRuntime::stopped(&cfg.id));
                ServerView { config: cfg, runtime }
            })
            .collect()
    }

    pub fn get_server(&self, id: &str) -> Option<ServerView> {
        let cfg = lock(&self.store).server_config(id)?;
        let inner = lock(&self.inner);
        let runtime = inner
            .procs
            .get(id)
            .map(|p| runtime_from(id, p))
            .unwrap_or_else(|| ServerRuntime::stopped(id));
        Some(ServerView { config: cfg, runtime })
    }

    pub fn logs(&self, id: &str) -> Vec<LogLine> {
        lock(&self.inner)
            .procs
            .get(id)
            .map(|p| p.logs.clone())
            .unwrap_or_default()
    }

    pub fn forget(&self, id: &str) {
        let mut inner = lock(&self.inner);
        if inner.procs.get(id).map(|p| p.pid.is_none()).unwrap_or(false) {
            inner.procs.remove(id);
        }
    }

    pub fn clear_logs(&self, id: &str) {
        if let Some(p) = lock(&self.inner).procs.get_mut(id) {
            p.logs.clear();
        }
    }

    pub fn get_stats(&self) -> HashMap<String, ProcStat> {
        lock(&self.inner).last_stats.clone()
    }

    pub fn is_running(&self, id: &str) -> bool {
        let inner = lock(&self.inner);
        inner
            .procs
            .get(id)
            .map(|p| matches!(p.status.as_str(), "running" | "starting" | "stopping"))
            .unwrap_or(false)
    }

    /// Boxed so the auto-restart path in `on_exit` can call back into `start`
    /// without creating a recursive opaque async type cycle.
    pub fn start<'a>(
        &'a self,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<bool, String>> + Send + 'a>> {
        Box::pin(async move { self.start_inner(id).await })
    }

    async fn start_inner(&self, id: &str) -> Result<bool, String> {
        let (cfg, settings, all) = {
            let store = lock(&self.store);
            let cfg = store.server_config(id).ok_or_else(|| "服务器不存在".to_string())?;
            (cfg, store.settings_typed(), store.server_configs())
        };
        if self.is_running(id) {
            return Err("服务器已在运行".into());
        }
        if cfg.dir.is_empty() || !PathBuf::from(&cfg.dir).exists() {
            return Err(format!("服务器目录不存在：{}", cfg.dir));
        }
        let layout = layout::resolve_layout(&cfg);
        let my_port = layout::resolve_server_port(&cfg);

        if let Some(port) = my_port {
            for other in &all {
                if other.id == id || !self.is_running(&other.id) {
                    continue;
                }
                if layout::resolve_server_port(other) == Some(port) {
                    let msg = format!("端口 {port} 已被「{}」占用，两个服务器不能同时启动", other.name);
                    {
                        let mut inner = lock(&self.inner);
                        let p = inner.procs.entry(id.into()).or_default();
                        p.issue = Some("port-in-use".into());
                        p.issue_detail = msg.clone();
                    }
                    self.emit_status_for(id);
                    return Err(msg);
                }
            }
            if ping_server("127.0.0.1", port, 1200).await.is_some() {
                let msg = format!(
                    "端口 {port} 上已经有服务端在响应了（不是 CraftDesk 启动的）。先把它关掉再启动，否则会撞端口。"
                );
                {
                    let mut inner = lock(&self.inner);
                    let p = inner.procs.entry(id.into()).or_default();
                    p.issue = Some("port-in-use".into());
                    p.issue_detail = msg.clone();
                }
                self.emit_status_for(id);
                return Err(msg);
            }
        }

        if layout.is_mcdr {
            let log_file = PathBuf::from(&cfg.dir).join("logs").join("MCDR.log");
            if let Some((true, size)) = files::file_lock_info(&log_file) {
                let extra = if size > 1 << 30 {
                    format!("（它现在已经 {:.1} GB，建议关掉后清理旧日志）", size as f64 / 1024.0 / 1024.0 / 1024.0)
                } else {
                    String::new()
                };
                let msg = format!(
                    "这个目录里已经有一个 MCDReforged 在跑了，它占着 logs/MCDR.log{extra}。先把它关掉再启动。"
                );
                {
                    let mut inner = lock(&self.inner);
                    let p = inner.procs.entry(id.into()).or_default();
                    p.issue = Some("mcdr-running".into());
                    p.issue_detail = msg.clone();
                }
                self.emit_status_for(id);
                return Err(msg);
            }
        }

        let java_path = if cfg.java_path.is_empty() {
            settings.java_path.clone()
        } else {
            cfg.java_path.clone()
        };
        if cfg.start_script.is_empty() && java_path.is_empty() {
            let msg = "没有配置 Java 路径，请在设置里选择 java.exe".to_string();
            {
                let mut inner = lock(&self.inner);
                let p = inner.procs.entry(id.into()).or_default();
                p.issue = Some("java-missing".into());
                p.issue_detail = msg.clone();
            }
            self.emit_status_for(id);
            return Err(msg);
        }
        if cfg.start_script.is_empty() && !cfg.jar.is_empty() {
            let jar = PathBuf::from(&cfg.dir).join(&cfg.jar);
            if !jar.exists() {
                return Err(format!("找不到服务端核心：{}", cfg.jar));
            }
        }
        if cfg.start_script.is_empty() && !cfg.launch_args.is_empty() {
            let args = PathBuf::from(&cfg.dir).join(&cfg.launch_args);
            if !args.exists() {
                return Err(format!("找不到启动参数文件：{}", cfg.launch_args));
            }
        }

        let mut command;
        if !cfg.start_script.is_empty() {
            let script = PathBuf::from(&cfg.dir).join(&cfg.start_script);
            command = Command::new("cmd.exe");
            command.args(["/c", &script.to_string_lossy()]);
            self.sys_log(id, &format!("> cmd /c {}", cfg.start_script));
        } else if cfg.mcdr && !cfg.python_path.is_empty() {
            command = Command::new(&cfg.python_path);
            command.args(["-X", "utf8", "-m", "mcdreforged"]);
            self.sys_log(id, &format!("> {} -X utf8 -m mcdreforged", cfg.python_path));
        } else {
            command = Command::new(&java_path);
            let mut args = Vec::new();
            if cfg.memory_min > 0 {
                args.push(format!("-Xms{}M", cfg.memory_min));
            }
            if cfg.memory_max > 0 {
                args.push(format!("-Xmx{}M", cfg.memory_max));
            }
            args.extend(split_args(&cfg.jvm_args));
            args.extend(UTF8_CONSOLE_FLAGS.iter().map(|s| s.to_string()));
            if !cfg.launch_args.is_empty() {
                args.push(format!("@{}", PathBuf::from(&cfg.dir).join(&cfg.launch_args).to_string_lossy()));
                args.extend(split_args(&cfg.server_args));
            } else {
                args.push("-jar".into());
                args.push(cfg.jar.clone());
                let mut extra = split_args(&cfg.server_args);
                if layout.is_proxy {
                    extra.retain(|arg| arg.to_ascii_lowercase() != "nogui");
                }
                args.extend(extra);
            }
            self.sys_log(id, &format!("> {} {}", java_path, args.join(" ")));
            command.args(args);
        }
        command
            .current_dir(&cfg.dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            command.creation_flags(0x08000000);
        }

        let mut child = command.spawn().map_err(|err| format!("启动失败: {err}"))?;
        let pid = child.id();
        let stdin = child.stdin.take().map(|stdin| Arc::new(AsyncMutex::new(stdin)));
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        {
            let mut inner = lock(&self.inner);
            let p = inner.procs.entry(id.into()).or_default();
            p.pid = pid;
            p.stdin = stdin;
            p.status = "starting".into();
            p.started_at = Some(now_ms());
            p.online.clear();
            p.pinged = None;
            p.ping_max = None;
            p.port_alive = false;
            p.tps = None;
            p.exit_code = None;
            p.issue = None;
            p.issue_detail = String::new();
            p.intentional_stop = false;
            p.port = layout.configured_port;
            p.log_cap = settings.max_log_lines.max(100);
        }
        {
            let mut store = lock(&self.store);
            let patch = json!({ "lastStartedAt": now_ms() });
            let _ = store.update_server_value(id, &patch);
        }
        self.emit_servers_changed();
        self.emit_status_for(id);
        self.sys_log(id, &format!("正在启动 {} …", cfg.name));

        if let Some(stdout) = stdout {
            let manager = self.clone();
            let id = id.to_string();
            tauri::async_runtime::spawn(async move {
                pump_reader(stdout, manager, id).await;
            });
        }
        if let Some(stderr) = stderr {
            let manager = self.clone();
            let id = id.to_string();
            tauri::async_runtime::spawn(async move {
                pump_reader(stderr, manager, id).await;
            });
        }

        let manager = self.clone();
        let id = id.to_string();
        let cfg_for_exit = cfg.clone();
        tauri::async_runtime::spawn(async move {
            let code = child
                .wait()
                .await
                .ok()
                .and_then(|status| status.code())
                .unwrap_or(-1);
            manager.on_exit(&id, code, &cfg_for_exit).await;
        });

        Ok(true)
    }

    fn emit_status_for(&self, id: &str) {
        let inner = lock(&self.inner);
        if let Some(p) = inner.procs.get(id) {
            let runtime = runtime_from(id, p);
            drop(inner);
            self.emit_status(id, &runtime);
        }
    }

    fn sys_log(&self, id: &str, text: &str) {
        let line = LogLine {
            t: now_ms(),
            level: "system".into(),
            text: text.into(),
            raw: text.into(),
            player: None,
        };
        self.push_log(id, line);
    }

    fn push_log(&self, id: &str, line: LogLine) {
        {
            let mut inner = lock(&self.inner);
            let p = inner.procs.entry(id.into()).or_default();
            p.logs.push(line.clone());
            if p.logs.len() > p.log_cap {
                let drain = p.logs.len() - p.log_cap;
                p.logs.drain(0..drain);
            }
        }
        self.emit_log(id, &line);
    }

    fn handle_line(&self, id: &str, raw: &str) {
        if raw.trim().is_empty() {
            return;
        }
        let line = parse_line(raw);
        let text = line.text.clone();
        let mut status_changed = false;

        {
            let mut inner = lock(&self.inner);
            let p = inner.procs.entry(id.into()).or_default();

            if let Some(caps) = static_regex(r"^([A-Za-z0-9_]{1,16})(?:\[[^\]]*\])? joined the game").captures(&text) {
                p.online.insert(caps[1].to_string());
                status_changed = true;
            } else if let Some(caps) = static_regex(
                r"^\[connected player\]\s+([A-Za-z0-9_]{1,16})\s+\([^)]*\)\s+has connected",
            )
            .captures(&text)
            {
                p.online.insert(caps[1].to_string());
                status_changed = true;
            } else if let Some(caps) = static_regex(
                r"^\[connected player\]\s+([A-Za-z0-9_]{1,16})\s+\([^)]*\)\s+has disconnected",
            )
            .captures(&text)
            {
                p.online.remove(&caps[1].to_string());
                status_changed = true;
            } else if let Some(caps) = static_regex(r"^([A-Za-z0-9_]{1,16}) left the game").captures(&text) {
                p.online.remove(&caps[1].to_string());
                status_changed = true;
            } else if line.level == "chat" {
                if let Some(player) = &line.player {
                    p.online.insert(player.clone());
                }
            }

            if static_regex(r"Done \(\d[\d.,]*s\)!").is_match(&text) && p.status != "running" {
                p.status = "running".into();
                if p.started_at.is_none() {
                    p.started_at = Some(now_ms());
                }
                status_changed = true;
            }
            if let Some(caps) = static_regex(r"Starting Minecraft server on \S*?:(\d+)").captures(&text) {
                p.port = caps[1].parse().ok();
                status_changed = true;
            } else if let Some(caps) = static_regex(r"Listening on /[\d.]+:(\d+)").captures(&text) {
                p.port = caps[1].parse().ok();
                status_changed = true;
            }
            if let Some(caps) = static_regex(r"There are (\d+) of a max of (\d+) players online").captures(&text) {
                p.max_players = caps[2].parse().unwrap_or(20);
                status_changed = true;
            }
            if let Some(caps) = static_regex(r"TPS from last 1m, 5m, 15m:\s*([\d.]+)").captures(&text) {
                p.tps = caps[1].parse().ok();
                status_changed = true;
            }

            if static_regex(r"You need to agree to the EULA|Go to https://aka\.ms/minecrafteula").is_match(&text) {
                p.issue = Some("eula".into());
                p.issue_detail = "需要先同意 Minecraft EULA 才能启动服务器".into();
            } else if static_regex(r"FAILED TO BIND TO PORT|Address already in use|Perhaps a server is already running").is_match(&text) {
                p.issue = Some("port-in-use".into());
                p.issue_detail = "端口被占用，请修改 server.properties 中的 server-port".into();
            } else if static_regex(r"UnsupportedClassVersionError|class file version").is_match(&text) {
                p.issue = Some("java-missing".into());
                p.issue_detail = "Java 版本过低，请换用更高版本的 Java".into();
            } else if let Some(caps) = static_regex(r"requires running the server with Java (\d+)").captures(&text) {
                p.issue = Some("java-missing".into());
                p.issue_detail = format!("这个服务端要求 Java {} 或更高。到「启动配置 → Java 运行环境」里换一个够用的 java.exe。", &caps[1]);
            } else if static_regex(r"Invalid or corrupt jarfile|zip END header not found|invalid LOC header|Error opening zip file").is_match(&text) {
                p.issue = Some("crash".into());
                p.issue_detail = "服务端 jar 打不开：文件损坏或不完整。删掉它重新下载一次。".into();
            } else if static_regex(r"Unable to access jarfile").is_match(&text) {
                p.issue = Some("crash".into());
                p.issue_detail = "找不到服务端 jar。检查「服务端核心」指向的文件是否还在。".into();
            } else if let Some(caps) = static_regex(r"unable to connect to server ([A-Za-z0-9_-]+)").captures(&text) {
                p.issue = Some("backend-down".into());
                p.issue_detail = format!("有玩家连不上后端「{}」：那个地址上没有服务端在跑。先把后端开起来。", &caps[1]);
            }

            if status_changed {
                let runtime = runtime_from(id, p);
                p.logs.push(line.clone());
                if p.logs.len() > p.log_cap {
                    let drain = p.logs.len() - p.log_cap;
                    p.logs.drain(0..drain);
                }
                drop(inner);
                self.emit_status(id, &runtime);
                self.emit_log(id, &line);
                return;
            }
            p.logs.push(line.clone());
            if p.logs.len() > p.log_cap {
                let drain = p.logs.len() - p.log_cap;
                p.logs.drain(0..drain);
            }
        }
        self.emit_log(id, &line);
    }

    pub async fn stop(&self, id: &str, force: bool) {
        let (pid, stdin) = {
            let mut inner = lock(&self.inner);
            let Some(p) = inner.procs.get_mut(id) else { return };
            if p.pid.is_none() {
                return;
            }
            p.intentional_stop = true;
            if force {
                (p.pid, None)
            } else {
                p.status = "stopping".into();
                (p.pid, p.stdin.clone())
            }
        };
        self.emit_status_for(id);
        if force {
            self.kill_tree(pid).await;
            return;
        }
        if let Some(stdin) = stdin {
            self.sys_log(id, "正在发送 stop 指令，等待服务器保存世界…");
            let mut guard = stdin.lock().await;
            if guard.write_all(b"stop\n").await.is_err() {
                drop(guard);
                self.kill_tree(pid).await;
                return;
            }
        }
        let manager = self.clone();
        let id = id.to_string();
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            if manager.is_running(&id) {
                manager.sys_log(&id, "服务器 30 秒未响应，强制结束");
                let pid = lock(&manager.inner).procs.get(&id).and_then(|p| p.pid);
                manager.kill_tree(pid).await;
            }
        });
    }

    pub async fn restart(&self, id: &str) {
        self.stop(id, false).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(35);
        while self.is_running(id) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let _ = self.start(id).await;
    }

    pub async fn send_command(&self, id: &str, command: &str) -> bool {
        let stdin = {
            let inner = lock(&self.inner);
            let Some(p) = inner.procs.get(id) else { return false };
            if p.pid.is_none() || matches!(p.status.as_str(), "stopped" | "crashed") {
                return false;
            }
            p.stdin.clone()
        };
        let Some(stdin) = stdin else { return false };
        let mut guard = stdin.lock().await;
        let payload = if command.ends_with('\n') {
            command.to_string()
        } else {
            format!("{command}\n")
        };
        if guard.write_all(payload.as_bytes()).await.is_err() {
            return false;
        }
        self.sys_log(id, &format!("> {command}"));
        true
    }

    pub async fn kill_tree(&self, pid: Option<u32>) {
        let Some(pid) = pid else { return };
        let _ = java::run_capture(
            "taskkill",
            &["/PID".into(), pid.to_string(), "/T".into(), "/F".into()],
            None,
            Duration::from_secs(10),
        )
        .await;
    }

    async fn on_exit(&self, id: &str, code: i32, cfg: &ServerConfig) {
        let (intentional, was_uptime, status) = {
            let mut inner = lock(&self.inner);
            let Some(p) = inner.procs.get_mut(id) else { return };
            let intentional = p.intentional_stop;
            let was_uptime = p
                .started_at
                .map(|started| now_ms().saturating_sub(started) / 1000)
                .unwrap_or(0);
            p.pid = None;
            p.stdin = None;
            p.started_at = None;
            p.online.clear();
            p.exit_code = Some(code);
            p.pinged = None;
            p.ping_max = None;
            p.port_alive = false;
            let status = if intentional || code == 0 {
                p.status = "stopped".into();
                "stopped"
            } else {
                p.status = "crashed".into();
                if p.issue.is_none() {
                    p.issue = Some("crash".into());
                    p.issue_detail = format!("服务器异常退出，退出码 {code}");
                }
                "crashed"
            };
            (intentional, was_uptime, status.to_string())
        };

        if was_uptime > 0 {
            let mut store = lock(&self.store);
            if let Some(value) = store.server_value(id) {
                let total = value.get("totalUptime").and_then(Value::as_u64).unwrap_or(0);
                let _ = store.update_server_value(id, &json!({ "totalUptime": total + was_uptime }));
            }
            self.emit_servers_changed();
        }
        self.sys_log(
            id,
            &if status == "stopped" {
                format!("服务器已停止（退出码 {code}）")
            } else {
                format!("服务器异常退出，退出码 {code}")
            },
        );
        self.emit_status_for(id);

        if !intentional && cfg.auto_restart {
            self.sys_log(id, "检测到异常退出，5 秒后自动重启…");
            let manager = self.clone();
            let id = id.to_string();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                if !manager.is_running(&id) {
                    let _ = manager.start(&id).await;
                }
            });
        }
    }

    async fn poll_players(&self) {
        let (configs, tick, running) = {
            let store = lock(&self.store).server_configs();
            let mut inner = lock(&self.inner);
            inner.tick += 1;
            let running: HashMap<String, bool> = inner
                .procs
                .iter()
                .map(|(id, p)| (id.clone(), p.pid.is_some()))
                .collect();
            (store, inner.tick, running)
        };

        let sweep_stopped = running.values().any(|v| *v) || tick == 1 || tick % 4 == 0;
        let mut groups: HashMap<u16, Vec<String>> = HashMap::new();
        for cfg in &configs {
            let running_this = running.get(&cfg.id).copied().unwrap_or(false);
            if !running_this && !sweep_stopped {
                continue;
            }
            let port = {
                let inner = lock(&self.inner);
                let p = inner.procs.get(&cfg.id);
                p.and_then(|p| p.port)
                    .or_else(|| layout::resolve_server_port(cfg))
            };
            if let Some(port) = port {
                groups.entry(port).or_default().push(cfg.id.clone());
            }
        }

        for (port, ids) in groups {
            let res = ping_server("127.0.0.1", port, 1500).await;
            let owners = if let Some(res) = &res {
                if ids.len() == 1 {
                    ids.clone()
                } else {
                    let matched: Vec<String> = ids
                        .iter()
                        .filter(|id| {
                            configs
                                .iter()
                                .find(|cfg| &cfg.id == *id)
                                .map(|cfg| ping_looks_like(cfg, res))
                                .unwrap_or(false)
                        })
                        .cloned()
                        .collect();
                    if matched.len() == 1 {
                        matched
                    } else {
                        vec![]
                    }
                }
            } else {
                vec![]
            };

            for id in ids {
                let changed = {
                    let mut inner = lock(&self.inner);
                    let Some(p) = inner.procs.get_mut(&id) else { continue };
                    let before = (p.pinged, p.ping_max, p.port_alive);
                    if let Some(res) = &res {
                        if owners.contains(&id) {
                            p.port_alive = true;
                            p.pinged = Some(res.online);
                            p.ping_max = (res.max > 0).then_some(res.max);
                            if res.sample.len() as u32 == res.online && looks_like_player_names(&res.sample) {
                                p.online = res.sample.iter().cloned().collect();
                            }
                        } else {
                            p.port_alive = false;
                            p.pinged = None;
                            p.ping_max = None;
                        }
                    } else {
                        p.port_alive = false;
                        p.pinged = None;
                        p.ping_max = None;
                    }
                    before != (p.pinged, p.ping_max, p.port_alive)
                };
                if changed {
                    self.emit_status_for(&id);
                }
            }
        }
    }

    async fn poll_stats(&self) {
        let pids: Vec<(String, u32)> = {
            let inner = lock(&self.inner);
            inner
                .procs
                .iter()
                .filter_map(|(id, p)| p.pid.map(|pid| (id.clone(), pid)))
                .collect()
        };
        if pids.is_empty() {
            let had = !lock(&self.inner).last_stats.is_empty();
            if had {
                lock(&self.inner).last_stats.clear();
                let _ = self.app.emit("stats", vec![json!({})]);
            }
            return;
        }

        let script = format!(
            "$targets = @({}); $all = Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,WorkingSetSize,KernelModeTime,UserModeTime; $map = @{{}}; foreach ($p in $all) {{ $map[[int]$p.ProcessId] = $p }}; foreach ($t in $targets) {{ $mem = 0; $cpu = 0; $queue = New-Object System.Collections.Queue; $queue.Enqueue([int]$t); while ($queue.Count -gt 0) {{ $cur = $queue.Dequeue(); $p = $map[$cur]; if ($p -eq $null) {{ continue }}; $mem += $p.WorkingSetSize; $cpu += ($p.KernelModeTime + $p.UserModeTime); foreach ($c in $all) {{ if ([int]$c.ParentProcessId -eq $cur) {{ $queue.Enqueue([int]$c.ProcessId) }} }} }}; \"$t|$mem|$($cpu / 10000000)\" }}",
            pids.iter().map(|(_, pid)| pid.to_string()).collect::<Vec<_>>().join(",")
        );
        let out = java::run_capture(
            "powershell",
            &["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script],
            None,
            Duration::from_secs(12),
        )
        .await;
        let mut by_pid = HashMap::new();
        for row in out.stdout.lines() {
            let parts: Vec<&str> = row.trim().split('|').collect();
            if parts.len() < 3 {
                continue;
            }
            if let (Ok(pid), Ok(mem), Ok(cpu)) = (
                parts[0].parse::<u32>(),
                parts[1].parse::<u64>(),
                parts[2].parse::<f64>(),
            ) {
                by_pid.insert(pid, ProcStat { mem, cpu });
            }
        }
        let mut stats = HashMap::new();
        for (id, pid) in pids {
            if let Some(stat) = by_pid.get(&pid) {
                stats.insert(id, stat.clone());
            }
        }
        lock(&self.inner).last_stats = stats.clone();
        let _ = self.app.emit("stats", vec![json!(stats)]);
    }

    pub fn accept_eula(&self, id: &str) -> bool {
        let cfg = lock(&self.store).server_config(id);
        let Some(cfg) = cfg else { return false };
        let path = PathBuf::from(&cfg.dir).join("eula.txt");
        let content = "# 由 CraftDesk 生成，同意后即表示你接受 Minecraft EULA (https://aka.ms/MinecraftEULA)\neula=true\n";
        if std::fs::write(path, content).is_err() {
            return false;
        }
        {
            let mut inner = lock(&self.inner);
            if let Some(p) = inner.procs.get_mut(id) {
                p.issue = None;
                p.issue_detail.clear();
            }
        }
        self.emit_status_for(id);
        true
    }

    pub async fn dispose(&self) {
        // Ask servers to save their worlds first; only force-kill what is
        // still alive after a short grace period.
        let ids: Vec<String> = {
            let inner = lock(&self.inner);
            inner.procs.iter()
                .filter(|(_, p)| p.pid.is_some())
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in &ids {
            self.stop(id, false).await;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        while tokio::time::Instant::now() < deadline
            && ids.iter().any(|id| self.is_running(id))
        {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let pids: Vec<u32> = {
            let inner = lock(&self.inner);
            inner.procs.values().filter_map(|p| p.pid).collect()
        };
        for pid in pids {
            self.kill_tree(Some(pid)).await;
        }
    }
}

fn ping_looks_like(cfg: &ServerConfig, res: &crate::ping::PingResult) -> bool {
    let version = res.version.to_ascii_lowercase();
    if cfg.kind != "unknown" && version.contains(&cfg.kind.to_ascii_lowercase()) {
        return true;
    }
    if !cfg.mc_version.is_empty() && version.contains(&cfg.mc_version.to_ascii_lowercase()) {
        return true;
    }
    let motd = static_regex(r"[§&].").replace_all(&res.motd, "").to_ascii_lowercase();
    !cfg.name.is_empty() && motd.contains(&cfg.name.to_ascii_lowercase())
}

/// Small adapter used by the IPC layer: config + runtime serialisation.
pub struct ServerView {
    pub config: ServerConfig,
    pub runtime: ServerRuntime,
}

impl ServerView {
    pub fn to_json(&self) -> Value {
        crate::model::server_view(&self.config, &self.runtime)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modern_log_levels() {
        let line = parse_line("[12:00:00] [Server thread/WARN]: something");
        assert_eq!(line.level, "warn");
        assert_eq!(line.text, "something");
    }

    #[test]
    fn parses_chat() {
        let line = parse_line("[12:00:00] [Server thread/INFO]: <Steve> hi");
        assert_eq!(line.level, "chat");
        assert_eq!(line.player.as_deref(), Some("Steve"));
        assert_eq!(line.text, "hi");
    }

    #[test]
    fn splits_args() {
        assert_eq!(split_args("-Xmx4G \"-Dfoo=a b\""), vec!["-Xmx4G", "-Dfoo=a b"]);
    }
}
