//! Ported from src/main/python.ts
//!
//! Python 环境与 MCDReforged。
//!
//! MCDReforged 是个 Python 程序，不是 jar：装它 = 装 Python + 用 pip 装
//! mcdreforged，启动它 = `python -X utf8 -m mcdreforged`。所以 CraftDesk
//! 这边要做三件事：找到 Python、问出 mcdreforged 装了没、需要的时候用 pip 装上。
//!
//! 版本要求：MCDR 2.x 要 Python 3.8+（3.6/3.7 只能跑 1.x，早就不维护了）。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::java::run_capture;

const MCDR_MIN_MINOR: u32 = 8; // Python 3.8+

/// 一条 python 命令能跑通并报出自己的版本与 mcdreforged 状态
const PROBE: &str = "import json,sys
info={\"version\":\"%d.%d.%d\"%sys.version_info[:3],\"major\":sys.version_info[0],\"minor\":sys.version_info[1]}
try:
    from importlib.metadata import version
    info[\"mcdr\"]=version(\"mcdreforged\")
except Exception:
    info[\"mcdr\"]=None
print(json.dumps(info))";

/// 找得到的 Python 解释器，以及它里面 mcdreforged 的版本。
///
/// 与 `model::PythonInfo` 分开定义：这里多一个 `suitable`，界面靠它区分
/// 「版本太老」和「没装 mcdreforged」——两件事的处理方式完全不同。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PythonInfo {
    pub path: String,
    pub version: String,
    pub major: u32,
    pub minor: u32,
    /// 里面装的 mcdreforged 版本，没装是 null
    pub mcdr: Option<String>,
    /// 版本够新（MCDR 要 3.8+），装了也不一定能用
    pub suitable: bool,
    pub valid: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct ProbeResult {
    version: String,
    major: u32,
    minor: u32,
    #[serde(default)]
    mcdr: Option<String>,
}

fn suitable(major: u32, minor: u32) -> bool {
    major == 3 && minor >= MCDR_MIN_MINOR
}

/// 从 `py -0p` 的输出里挑出解释器路径。
///
/// 行形如：
/// ` -V:3.13 *        C:\Python313\python.exe`
/// ` -V:3.11          C:\Users\me\AppData\Local\Programs\Python\Python311\python.exe`
pub fn parse_py_launcher_list(stdout: &str) -> Vec<String> {
    let re = Regex::new(r"^\s*-V:(\S+)\s+\*?\s*(.+?)\s*$").expect("static regex");
    stdout
        .lines()
        .filter_map(|line| re.captures(line))
        .filter_map(|caps| caps.get(2).map(|m| m.as_str().trim().to_string()))
        .filter(|path| !path.is_empty())
        .collect()
}

/// 解析探测脚本最后一行 JSON。取最后一行是为了跳过解释器自己打印的警告。
pub fn parse_probe_output(stdout: &str, cmd: &str) -> Option<PythonInfo> {
    let line = stdout
        .lines()
        .rev()
        .find(|line| line.trim_start().starts_with('{'))?;
    let info: ProbeResult = serde_json::from_str(line.trim()).ok()?;
    Some(PythonInfo {
        path: cmd.to_string(),
        version: info.version,
        major: info.major,
        minor: info.minor,
        mcdr: info.mcdr,
        suitable: suitable(info.major, info.minor),
        valid: true,
    })
}

async fn probe_with(cmd: &str, args: &[String]) -> Option<PythonInfo> {
    let mut full_args: Vec<String> = args.to_vec();
    full_args.push("-c".into());
    full_args.push(PROBE.into());
    let result = run_capture(cmd, &full_args, None, Duration::from_secs(15)).await;
    if result.code != 0 {
        return None;
    }
    parse_probe_output(&result.stdout, cmd)
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

async fn collect_candidates() -> Vec<(String, Vec<String>)> {
    let mut candidates: Vec<(String, Vec<String>)> = Vec::new();

    // 1) Windows 的 py 启动器：`py -0p` 会列出所有版本和路径
    let list = run_capture("py", &["-0p".into()], None, Duration::from_secs(10)).await;
    if list.code == 0 {
        for path in parse_py_launcher_list(&list.stdout) {
            candidates.push((path, vec![]));
        }
    }

    // 2) PATH 里的 python / python3
    for name in ["python", "python3"] {
        let which = run_capture("where", &[name.into()], None, Duration::from_secs(8)).await;
        if which.code != 0 {
            continue;
        }
        for path in which
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            candidates.push((path.to_string(), vec![]));
        }
    }

    // 3) 常见安装目录
    let local = env_path("LOCALAPPDATA").or_else(|| {
        env_path("USERPROFILE").map(|home| home.join("AppData").join("Local"))
    });
    let program_files = env_path("ProgramFiles").unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));

    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(local) = &local {
        roots.push(local.join("Programs").join("Python"));
    }
    roots.push(PathBuf::from(r"C:\Python313"));
    roots.push(PathBuf::from(r"C:\Python312"));
    roots.push(PathBuf::from(r"C:\Python311"));
    roots.push(program_files.join("Python313"));
    roots.push(program_files.join("Python312"));

    for root in roots {
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                let exe = entry.path().join("python.exe");
                if exe.exists() {
                    candidates.push((exe.to_string_lossy().to_string(), vec![]));
                }
            }
        }
        let direct = root.join("python.exe");
        if direct.exists() {
            candidates.push((direct.to_string_lossy().to_string(), vec![]));
        }
    }

    candidates
}

/// 找机器上的 Python。
///
/// 顺序有讲究：先问 py 启动器（它知道所有装在标准位置的 Python），
/// 再看 PATH，最后扫安装目录。同一个解释器可能被多条路径指到，
/// 所以按字符串去重即可（python.exe 和它的软链接会给出不同写法，宽松一点）。
pub async fn detect_python() -> Vec<PythonInfo> {
    let candidates = collect_candidates().await;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<PythonInfo> = Vec::new();
    for (cmd, args) in candidates {
        let key = cmd.to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        // 明显的路径候选先确认文件在，省一次进程启动
        if args.is_empty() && (cmd.contains('\\') || cmd.contains('/')) && !Path::new(&cmd).exists() {
            continue;
        }
        if let Some(info) = probe_with(&cmd, &args).await {
            out.push(info);
        }
    }

    // 能装 MCDR 的排前面，同档按版本号从高到低
    out.sort_by(|a, b| {
        b.suitable
            .cmp(&a.suitable)
            .then_with(|| b.minor.cmp(&a.minor))
            .then_with(|| b.major.cmp(&a.major))
    });
    out
}

/// 单独问一个解释器（用户在设置里手动指定时用）
pub async fn probe_python(path: &str) -> Option<PythonInfo> {
    probe_with(path, &[]).await
}

/// 装 / 升级 mcdreforged。
///
/// `crate::java::run_capture` 没有流式输出，所以这里在 pip 结束后
/// 把结果一次性返回；失败时把最后三行塞进错误里。
pub async fn install_mcdr(python_path: &str) -> Result<(), String> {
    let args: Vec<String> = ["-m", "pip", "install", "--upgrade", "mcdreforged"]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
    let result = run_capture(python_path, &args, None, Duration::from_secs(10 * 60)).await;
    if result.code == 0 {
        return Ok(());
    }
    if result.stderr.contains("No module named pip") {
        return Err(
            "这个 Python 没有带 pip。用官方安装包装一次（勾上 pip），或者执行 python -m ensurepip 之后再试。"
                .into(),
        );
    }
    let combined = format!("{}\n{}", result.stderr, result.stdout);
    let lines: Vec<&str> = combined
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let tail = lines
        .iter()
        .rev()
        .take(3)
        .rev()
        .copied()
        .collect::<Vec<&str>>()
        .join(" ");
    Err(format!("pip 退出码 {}：{}", result.code, tail))
}

/// MCDR 能不能用：Python 够新 + mcdreforged 装了
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McdrReadiness {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl McdrReadiness {
    fn ok() -> Self {
        Self {
            ok: true,
            reason: None,
        }
    }

    fn no(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            reason: Some(reason.into()),
        }
    }
}

pub fn mcdr_ready(info: Option<&PythonInfo>) -> McdrReadiness {
    let Some(info) = info else {
        return McdrReadiness::no("没有找到 Python");
    };
    if !info.suitable {
        return McdrReadiness::no(format!(
            "MCDReforged 需要 Python 3.{MCDR_MIN_MINOR} 及以上，这个是 {}",
            info.version
        ));
    }
    if info.mcdr.as_deref().unwrap_or("").is_empty() {
        return McdrReadiness::no("这个 Python 里没有装 mcdreforged");
    }
    McdrReadiness::ok()
}

/// 给设置页 / 创建流程用：探测结果直接变成 JSON。
pub fn python_info_json(info: &PythonInfo) -> Value {
    serde_json::to_value(info).unwrap_or_else(|_| Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_launcher_list_is_parsed() {
        let output = " -V:3.13 *        C:\\Python313\\python.exe\r\n -V:3.11          C:\\Users\\me\\AppData\\Local\\Programs\\Python\\Python311\\python.exe\r\n";
        let parsed = parse_py_launcher_list(output);
        assert_eq!(
            parsed,
            vec![
                r"C:\Python313\python.exe",
                r"C:\Users\me\AppData\Local\Programs\Python\Python311\python.exe"
            ]
        );
    }

    #[test]
    fn probe_output_is_parsed_from_last_json_line() {
        let stdout = "some warning\n{\"version\":\"3.13.1\",\"major\":3,\"minor\":13,\"mcdr\":\"2.14.0\"}\n";
        let info = parse_probe_output(stdout, "C:\\Python313\\python.exe").unwrap();
        assert_eq!(info.version, "3.13.1");
        assert_eq!(info.major, 3);
        assert_eq!(info.minor, 13);
        assert_eq!(info.mcdr.as_deref(), Some("2.14.0"));
        assert!(info.suitable);
        assert!(info.valid);
    }

    #[test]
    fn old_python_is_valid_but_not_suitable() {
        let stdout = "{\"version\":\"3.7.9\",\"major\":3,\"minor\":7,\"mcdr\":null}";
        let info = parse_probe_output(stdout, "python").unwrap();
        assert!(info.valid);
        assert!(!info.suitable);
        assert!(info.mcdr.is_none());
    }

    #[test]
    fn readiness_reports_each_failure_reason() {
        assert!(mcdr_ready(None).reason.is_some());

        let old = PythonInfo {
            path: "x".into(),
            version: "3.7.9".into(),
            major: 3,
            minor: 7,
            mcdr: Some("2.0".into()),
            suitable: false,
            valid: true,
        };
        assert!(!mcdr_ready(Some(&old)).ok);

        let no_mcdr = PythonInfo {
            path: "x".into(),
            version: "3.13.0".into(),
            major: 3,
            minor: 13,
            mcdr: None,
            suitable: true,
            valid: true,
        };
        assert!(!mcdr_ready(Some(&no_mcdr)).ok);

        let ready = PythonInfo {
            mcdr: Some("2.14.0".into()),
            ..no_mcdr
        };
        assert!(mcdr_ready(Some(&ready)).ok);
        assert!(mcdr_ready(Some(&ready)).reason.is_none());
    }
}
