//! Ported from src/main/mcdr.ts
//!
//! 把一台服务端安进 MCDReforged 里。
//!
//! MCDReforged 是套在外面的包装层：它自己是个 Python 程序，服务端核心放在
//! `server/` 子目录，根目录只放它自己的配置和插件。所以「用 MCDR 建服」=
//!   1. 核心装进 <服务器目录>/server/
//!   2. 根目录写一份 config.yml，告诉 MCDR 用什么命令起服务端
//!   3. 写一个启动脚本（python -X utf8 -m mcdreforged）
//!
//! config.yml 的字段照抄一份能跑的实例，尤其是 handler：MCDR 靠它解析服务端
//! 的输出，选错了玩家进服/聊天都认不出来。

use std::fs;
use std::path::Path;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::java::run_capture;
use crate::util;

/// 与 startscript.rs 保持一致：让 JVM 用 UTF-8 往控制台 / 管道写字。
/// MCDR 按 UTF-8 解服务端的输出，Java 默认用系统编码（GBK），
/// 目录名里有中文时它会直接抛 UnicodeDecodeError 把那行输出丢掉。
const UTF8_CONSOLE_FLAGS: &[&str] = &[
    "-Dfile.encoding=UTF-8",
    "-Dstdout.encoding=UTF-8",
    "-Dstderr.encoding=UTF-8",
    "-Dsun.stdout.encoding=UTF-8",
    "-Dsun.stderr.encoding=UTF-8",
];

const PERMISSION_TEMPLATE: &str = r#"# This is the permission config and storage file of MCDReforged
# It is used to storage permission level stuffs of MCDR
# See the document https://docs.mcdreforged.com/en/latest/permission.html for more details
#
# Available levels (top to down):
# - owner
# - admin
# - helper
# - user
# - guest


default_level: user

owner:
admin:
helper:
user:
guest:
"#;

fn needs_bukkit14(mc_version: &str) -> bool {
    if let Some(caps) = Regex::new(r"^1\.(\d+)")
        .expect("static regex")
        .captures(mc_version)
    {
        if let Some(minor) = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok()) {
            return minor >= 14;
        }
    }
    if let Some(caps) = Regex::new(r"^(\d+)")
        .expect("static regex")
        .captures(mc_version)
    {
        if let Some(major) = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok()) {
            return major >= 26;
        }
    }
    true
}

/// 各核心类型对应的 MCDR 处理器。
pub fn handler_for(kind: &str, mc_version: &str) -> String {
    match kind {
        "vanilla" | "fabric" => "vanilla_handler".into(),
        "paper" | "purpur" | "spigot" | "bukkit" => {
            if needs_bukkit14(mc_version) {
                "bukkit14_handler".into()
            } else {
                "bukkit_handler".into()
            }
        }
        "forge" | "neoforge" => "forge_handler".into(),
        "bungeecord" => "bungeecord_handler".into(),
        "waterfall" => "waterfall_handler".into(),
        "velocity" => "velocity_handler".into(),
        _ => "vanilla_handler".into(),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McdrSetup {
    /// MCDR 根目录
    pub root: String,
    /// 核心所在的子目录名（相对根目录）
    pub core_dir: String,
    /// 核心 jar 相对 coreDir 的文件名
    pub jar: String,
    /// Forge / NeoForge 的参数文件，相对 coreDir。有它就按 `java @文件` 启动
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_args: Option<String>,
    pub kind: String,
    pub mc_version: String,
    pub memory_min: u64,
    pub memory_max: u64,
    /// 跑 MCDR 的 python.exe
    pub python_path: String,
    /// 代理端不接受 nogui
    pub is_proxy: bool,
}

/// 拼出 MCDR 要执行的那行启动命令
pub fn build_start_command(setup: &McdrSetup) -> String {
    let tail = if setup.is_proxy { "" } else { " nogui" };
    // Forge / NeoForge 1.17+ 没有可 -jar 的核心，参数在参数文件里
    let target = match setup.launch_args.as_deref().filter(|args| !args.is_empty()) {
        Some(args) => format!("@{args}{tail}"),
        None => format!(
            "-jar{}{tail}",
            if setup.jar.is_empty() {
                String::new()
            } else {
                format!(" {}", setup.jar)
            }
        ),
    };
    format!(
        "java {} -Xms{}M -Xmx{}M {}",
        UTF8_CONSOLE_FLAGS.join(" "),
        setup.memory_min,
        setup.memory_max,
        target
    )
}

/// 兜底用的最小配置：init 没跑成（或者版本太老不认识 init）时写这份
fn fallback_config(setup: &McdrSetup, start_command: &str) -> String {
    let handler = handler_for(&setup.kind, &setup.mc_version);
    let core_dir = if setup.core_dir.is_empty() {
        "server"
    } else {
        setup.core_dir.as_str()
    };
    format!(
        "# 由 CraftDesk 生成
# 启动命令。不要删掉 -Dfile.encoding=UTF-8，否则中文输出会乱码。
# 注意：CraftDesk 里改内存不会同步到这里，MCDR 用的是这一行命令。
start_command: |-
  {start_command}

# 处理器，用于解析服务端的标准输出以及服务器控制的正确命令
# vanilla_handler  -> Vanilla / Fabric / Carpet
# bukkit14_handler -> 1.14 及以上的 Bukkit / Spigot / Paper 系
# bukkit_handler   -> 1.14 以下的 Bukkit 系
# forge_handler    -> Forge / NeoForge
# velocity_handler / bungeecord_handler / waterfall_handler -> 各类代理端
handler: {handler}

# 插件目录（相对本目录）
plugin_directories:
- plugins

# RCON 设置
rcon:
  enable: false
  address: 127.0.0.1
  port: 25575
  password: password

language: zh_cn
# 服务端核心所在目录，MCDR 会切进去再执行上面的启动命令
working_directory: {core_dir}
encoding: utf8
decoding: utf8
check_update: true
# 简易控制台。CraftDesk 是从界面进程里把它拉起来的，这个进程没有 Windows
# 控制台，prompt_toolkit 那套高级控制台会一路报 NoConsoleScreenBufferError；
# 换成简易控制台照样能收 CraftDesk 通过 stdin 发过去的命令。
advanced_console: false
disable_console_thread: false
disable_console_color: false
custom_handlers:
custom_info_reactors:
watchdog_threshold: 10
debug:
  all: false
  mcdr: false
  handler: false
  reactor: false
  plugin: false
  permission: false
  command: false
  task_executor: false
  telemetry: false
  process: false
"
    )
}

fn set_key(lines: &mut [String], key: &str, value: &str) -> bool {
    let prefix = format!("{key}:");
    if let Some(index) = lines.iter().position(|line| line.starts_with(&prefix)) {
        lines[index] = format!("{key}: {value}");
        true
    } else {
        false
    }
}

/// 在官方模板上改四个键；有一个对不上就返回 None，交给兜底模板。
///
/// 只动我们关心的键，其余原样保留：配置项跟着用户装的 MCDR 版本走。
/// 整份替换成手写的那份，新版本每加一个选项启动时就会刷一排
/// "Option 'xxx' missing, use default value" 的警告。
pub(crate) fn patch_official_config(
    text: &str,
    setup: &McdrSetup,
    start_command: &str,
) -> Option<String> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect();

    // start_command 要用块标量：命令里带空格，直接写一行会被 YAML 当纯量读掉
    let index = lines.iter().position(|line| line.starts_with("start_command:"))?;
    // 如果模板里已经是块标量，把它的缩进正文一起换掉，避免留下旧命令
    let mut end = index + 1;
    while end < lines.len() && (lines[end].starts_with(' ') || lines[end].starts_with('\t')) {
        end += 1;
    }
    lines.splice(
        index..end,
        [
            "start_command: |-".to_string(),
            format!("  {start_command}"),
        ],
    );

    if !set_key(
        &mut lines,
        "handler",
        &handler_for(&setup.kind, &setup.mc_version),
    ) {
        return None;
    }

    let core_dir = if setup.core_dir.is_empty() {
        "server"
    } else {
        setup.core_dir.as_str()
    };
    if !set_key(&mut lines, "working_directory", core_dir) {
        return None;
    }

    // 这两个不是硬性要求：模板里没有就算了，MCDR 会用默认值
    let _ = set_key(&mut lines, "language", "zh_cn");
    let _ = set_key(&mut lines, "advanced_console", "false");

    Some(format!(
        "# 由 CraftDesk 生成：启动命令与处理器会随服务器的设置更新\n{}",
        lines.join(eol)
    ))
}

/// 写 config.yml。
///
/// 优先「改」而不是「换」：目录里已经有一份 MCDR 自己的模板时（init 生成的），
/// 只动我们关心的四个键，其余保留。
pub fn write_mcdr_config(setup: &McdrSetup) -> Result<String, String> {
    let path = Path::new(&setup.root).join("config.yml");
    let start_command = build_start_command(setup);

    let existing = fs::read(&path)
        .ok()
        .map(|bytes| util::read_text_lossy(&bytes))
        .unwrap_or_default();

    if !existing.is_empty() && !existing.contains("由 CraftDesk 生成") {
        if let Some(patched) = patch_official_config(&existing, setup, &start_command) {
            fs::write(&path, patched).map_err(|err| format!("写入 config.yml 失败：{err}"))?;
            return Ok(path.to_string_lossy().to_string());
        }
    }

    fs::write(&path, fallback_config(setup, &start_command))
        .map_err(|err| format!("写入 config.yml 失败：{err}"))?;
    Ok(path.to_string_lossy().to_string())
}

/// 初始化 MCDR 的运行环境。
///
/// 这一步不能省：MCDR 启动时会检查 permission.yml，缺了就直接退出，
/// 界面上只会看到一句「启动失败」，日志里写的是
/// "Permission file 'permission.yml' is missing / Looks like MCDR is not
/// initialized at current directory"。官方给了 `mcdreforged init` 干这件事，
/// 那就用它——生成的 permission.yml 跟着用户装的 MCDR 版本走，比自己抄一份可靠。
pub async fn init_mcdr_environment(root: &str, python_path: &str) -> Result<(), String> {
    let args: Vec<String> = ["-X", "utf8", "-m", "mcdreforged", "init"]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
    let result = run_capture(
        python_path,
        &args,
        Some(Path::new(root)),
        Duration::from_secs(2 * 60),
    )
    .await;

    if result.code == 0 && Path::new(root).join("permission.yml").exists() {
        return Ok(());
    }

    // 退路：init 跑不动（老版本没有这个子命令、或者输出被什么东西吃了），
    // 至少把 MCDR 必需的文件补齐，剩下的交给它自己去补默认值
    prepare_mcdr_dirs(root)?;
    fs::write(Path::new(root).join("permission.yml"), PERMISSION_TEMPLATE)
        .map_err(|err| format!("写入 permission.yml 失败：{err}"))
}

/// 写启动脚本。
///
/// 内容只用 ASCII：cmd 按当前代码页解析 .bat，中文注释会变乱码把命令吃掉。
/// 和 CraftDesk 生成的那种 start.bat 一样，双击就能在窗口里看到 MCDR 的输出。
pub fn write_mcdr_start_script(setup: &McdrSetup) -> Result<String, String> {
    let windows = cfg!(windows);
    let file = if windows { "start.bat" } else { "start.sh" };
    let command = format!("\"{}\" -X utf8 -m mcdreforged", setup.python_path);
    let content = if windows {
        [
            "@echo off",
            "rem Generated by CraftDesk. Starts MCDReforged in this folder.",
            "chcp 65001 >nul",
            "cd /d \"%~dp0\"",
            command.as_str(),
            "echo.",
            "echo MCDReforged exited with code %ERRORLEVEL%.",
            "pause",
        ]
        .join("\r\n")
            + "\r\n"
    } else {
        let unquoted = command.trim_matches('"');
        [
            "#!/bin/sh",
            "# Generated by CraftDesk. Starts MCDReforged in this folder.",
            "cd \"$(dirname \"$0\")\" || exit 1",
            unquoted,
            "echo \"MCDReforged exited with code $?\"",
        ]
        .join("\n")
            + "\n"
    };

    let path = Path::new(&setup.root).join(file);
    fs::write(&path, content).map_err(|err| format!("写入启动脚本失败：{err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(&path) {
            let mut permissions = meta.permissions();
            permissions.set_mode(0o755);
            let _ = fs::set_permissions(&path, permissions);
        }
    }
    Ok(file.to_string())
}

/// MCDR 要的目录：插件目录和配置目录，先建出来省得面板显示「没有」
pub fn prepare_mcdr_dirs(root: &str) -> Result<(), String> {
    for rel in ["plugins", "config"] {
        fs::create_dir_all(Path::new(root).join(rel))
            .map_err(|err| format!("创建 MCDR 目录 {rel} 失败：{err}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> McdrSetup {
        McdrSetup {
            root: std::env::temp_dir().join("craftdesk-mcdr-test").to_string_lossy().to_string(),
            core_dir: "server".into(),
            jar: "server.jar".into(),
            launch_args: None,
            kind: "fabric".into(),
            mc_version: "1.21.1".into(),
            memory_min: 2048,
            memory_max: 2048,
            python_path: r"C:\Python313\python.exe".into(),
            is_proxy: false,
        }
    }

    #[test]
    fn handlers_follow_the_core_family() {
        let cases = [
            ("vanilla", "1.20.1", "vanilla_handler"),
            ("fabric", "1.21.1", "vanilla_handler"),
            ("paper", "1.20.1", "bukkit14_handler"),
            ("paper", "1.12.2", "bukkit_handler"),
            ("purpur", "1.21", "bukkit14_handler"),
            ("forge", "1.20.1", "forge_handler"),
            ("neoforge", "1.21.1", "forge_handler"),
            ("velocity", "3.3.0", "velocity_handler"),
            ("bungeecord", "1.20", "bungeecord_handler"),
            ("waterfall", "1.20", "waterfall_handler"),
            ("unknown", "1.20", "vanilla_handler"),
        ];
        for (kind, mc, expected) in cases {
            assert_eq!(handler_for(kind, mc), expected, "{kind} {mc}");
        }
    }

    #[test]
    fn start_command_has_memory_encoding_and_jar() {
        let command = build_start_command(&setup());
        assert!(command.contains("-Xms2048M"));
        assert!(command.contains("-Xmx2048M"));
        assert!(command.contains("-Dfile.encoding=UTF-8"));
        assert!(command.contains("-Dstdout.encoding=UTF-8"));
        assert!(command.contains("-Dstderr.encoding=UTF-8"));
        assert!(command.contains("-jar server.jar nogui"));
    }

    #[test]
    fn start_command_uses_args_file_and_drops_nogui_for_proxies() {
        let mut forge = setup();
        forge.kind = "neoforge".into();
        forge.jar = String::new();
        forge.launch_args =
            Some("libraries/net/neoforged/neoforge/21.1.252/win_args.txt".into());
        let command = build_start_command(&forge);
        assert!(command.contains("@libraries/net/neoforged/neoforge/21.1.252/win_args.txt"));
        assert!(command.ends_with("win_args.txt nogui"));
        assert!(!command.contains("-jar"));

        let mut velocity = setup();
        velocity.kind = "velocity".into();
        velocity.jar = "velocity.jar".into();
        velocity.is_proxy = true;
        let proxy_command = build_start_command(&velocity);
        assert!(!proxy_command.contains("nogui"));
        assert!(proxy_command.contains("-jar velocity.jar"));
    }

    #[test]
    fn official_template_is_patched_without_losing_other_keys() {
        let template = "# The configuration file for MCDReforged\r\n\
start_command: 'echo Hello world'\r\n\
handler: vanilla_handler\r\n\
handler_detection:\r\n\
  enabled: true\r\n\
plugin_directories:\r\n\
- plugins\r\n\
working_directory: .\r\n\
language: en\r\n\
advanced_console: true\r\n";

        let patched = patch_official_config(template, &setup(), "java -jar server.jar nogui")
            .expect("official template is patchable");
        assert!(patched.contains("由 CraftDesk 生成"));
        assert!(patched.contains("handler_detection"));
        assert!(patched.contains("  java -jar server.jar nogui"));
        assert!(!patched.contains("echo Hello world"));
        assert!(patched.contains("handler: vanilla_handler"));
        assert!(patched.contains("working_directory: server"));
        assert!(patched.contains("language: zh_cn"));
        assert!(patched.contains("advanced_console: false"));
        // start_command 必须是块标量，否则空格会被 YAML 当纯量读掉
        assert!(patched.contains("start_command: |-\r\n  java -jar server.jar nogui"));
        // 原来的 CRLF 要保留
        assert!(patched.contains("\r\n"));
    }

    #[test]
    fn template_without_required_keys_falls_back() {
        let template = "start_command: x\nlanguage: en\n";
        assert!(patch_official_config(template, &setup(), "java -jar x.jar").is_none());
    }

    #[test]
    fn fallback_config_contains_the_contract_keys() {
        let mut forge = setup();
        forge.kind = "neoforge".into();
        forge.mc_version = "1.21.1".into();
        forge.jar = String::new();
        forge.launch_args =
            Some("libraries/net/neoforged/neoforge/21.1.252/win_args.txt".into());
        let text = fallback_config(&forge, &build_start_command(&forge));
        assert!(text.contains("由 CraftDesk 生成"));
        assert!(text.contains("handler: forge_handler"));
        assert!(text.contains("working_directory: server"));
        assert!(text.contains("language: zh_cn"));
        assert!(text.contains("advanced_console: false"));
        assert!(text.contains("-Xms2048M"));
        assert!(text.contains("@libraries/net/neoforged/neoforge/21.1.252/win_args.txt nogui"));
    }
}
