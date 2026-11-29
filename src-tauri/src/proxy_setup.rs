//! Ported from src/main/proxy_setup.ts
//!
//! 代理端的初始配置。
//!
//! 代理端（Velocity / Waterfall / BungeeCord）和普通服务端不一样：
//! 没有世界、没有 EULA、没有 server.properties，端口写在它自己的配置里。
//! 所以「下载完就能用」这件事得由这里补上 —— 否则用户下完一个 Velocity，
//! 启动后看到的是 25577 端口，而不是他新建时填的那个。
//!
//! 两家的做法不同：
//!
//!   Velocity         官方 jar 里自带 `default-velocity.toml`，我们把它取出来，
//!                    只改 bind / motd / online-mode。用官方模板的好处是
//!                    `config-version` 一定对得上那个版本 —— 手写一个版本号
//!                    写新了它会拒绝启动，写旧了要跑一遍迁移。
//!   BungeeCord 系    jar 里没有任何 yml（默认配置写在代码里），
//!                    所以用一份内置的最小模板：写进去的键会被采用，
//!                    没写的键 BungeeCord 自己按默认值补全。

use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyKind {
    Velocity,
    Bungeecord,
    Waterfall,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxySetupInput {
    pub kind: ProxyKind,
    pub port: u16,
    pub motd: String,
    /// 正版验证。后端是离线服的话，代理这边也要关掉，否则进不去
    pub online_mode: bool,
}

/// TOML 基础字符串：引号和反斜杠要转义，否则用户填个引号就把配置写坏了
pub fn toml_string(value: &str) -> String {
    format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

/// YAML 单引号字符串：里面的单引号写两遍
pub fn yaml_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub fn proxy_config_name(kind: ProxyKind) -> &'static str {
    match kind {
        ProxyKind::Velocity => "velocity.toml",
        _ => "config.yml",
    }
}

fn first_section_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\[").expect("valid regex"))
}

/// 改 Velocity 的配置。
///
/// 只动三行，其余原样保留（官方模板里那几百行注释是给用户看的，
/// 整份重写会把它们全弄丢）。找不到键时插到第一个 `[section]` 之前 ——
/// 顶层键写到段后面就变成那个段的键了，Velocity 会解析成完全不同的意思。
pub fn patch_velocity_toml(template: &str, input: &ProxySetupInput) -> String {
    let eol = if template.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = template
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect();

    let mut set_key = |key: &str, value: &str| {
        let pattern = format!(r"^\s*{}\s*=", regex::escape(key));
        let Ok(re) = Regex::new(&pattern) else {
            return;
        };
        let hit = lines
            .iter()
            .position(|line| re.is_match(line) && !line.trim_start().starts_with('#'));
        if let Some(hit) = hit {
            lines[hit] = format!("{key} = {value}");
            return;
        }
        let first_section = lines
            .iter()
            .position(|line| first_section_re().is_match(line));
        let at = first_section.unwrap_or(lines.len());
        lines.splice(
            at..at,
            [format!("{key} = {value}"), String::new()],
        );
    };

    set_key("bind", &toml_string(&format!("0.0.0.0:{}", input.port)));
    set_key(
        "motd",
        &toml_string(if input.motd.is_empty() {
            "A Minecraft Server"
        } else {
            input.motd.as_str()
        }),
    );
    set_key("online-mode", if input.online_mode { "true" } else { "false" });

    lines.join(eol)
}

/// BungeeCord / Waterfall 的 config.yml。
///
/// 这是照官方默认配置写的：一个监听端口、一个占位的 lobby 后端、
/// 几条常用权限。`lobby` 只是个占位地址，装完要改成真正的后端 ——
/// 界面上的提示里会写清楚，拓扑扫描也能直接读到它。
pub fn bungee_config_yaml(input: &ProxySetupInput) -> String {
    let kind = match input.kind {
        ProxyKind::Waterfall => "Waterfall",
        _ => "BungeeCord",
    };
    let motd = yaml_string(if input.motd.is_empty() {
        "A Minecraft Server"
    } else {
        input.motd.as_str()
    });
    let online_mode = if input.online_mode { "true" } else { "false" };
    format!(
        r#"# {kind} 配置（由 CraftDesk 生成）
# 后端服务器写在 servers: 下面，名字要和 listeners.priorities 里的一致。
# 改完之后重启代理端生效。

listeners:
- query_port: {port}
  motd: {motd}
  tab_list: GLOBAL_PING
  query_enabled: false
  proxy_protocol: false
  ping_passthrough: false
  priorities:
  - lobby
  bind_local_address: true
  host: 0.0.0.0:{port}
  max_players: 1
  tab_size: 60
  force_default_server: false
online_mode: {online_mode}
servers:
  lobby:
    address: 127.0.0.1:25566
    motd: '默认入口，请在 CraftDesk 里改成真实的后端地址'
    restricted: false
permissions:
  default:
  - bungeecord.command.list
  - bungeecord.command.server
  admin:
  - bungeecord.command.alert
  - bungeecord.command.end
  - bungeecord.command.ip
  - bungeecord.command.reload
  - bungeecord.command.kick
# 默认打开：后端才能拿到玩家的真实 IP 与 UUID（配合后端的转发支持）
ip_forward: true
# 默认打开：允许 Forge / NeoForge 客户端通过代理端连接
forge_support: true
network_compression_threshold: 256
connection_throttle: 4000
connection_throttle_limit: 3
log_commands: false
"#,
        port = input.port,
    )
}

/// 兜底用的最小 Velocity 配置。
///
/// 正常路径是从官方 jar 里取 `default-velocity.toml`，取不到（jar 结构变了、
/// 或者被人换过核心）才用这份。config-version 取一个偏旧的版本：
/// Velocity 的迁移是单向的，旧版本号只会让它补全新键，不会拒绝启动。
pub fn fallback_velocity_toml(input: &ProxySetupInput) -> String {
    let bind = toml_string(&format!("0.0.0.0:{}", input.port));
    let motd = toml_string(if input.motd.is_empty() {
        "A Minecraft Server"
    } else {
        input.motd.as_str()
    });
    let online_mode = if input.online_mode { "true" } else { "false" };
    format!(
        r#"# Velocity 配置（CraftDesk 生成的兜底版本）
# 没取到核心里的官方模板，这里只写了必须的几项，其余项 Velocity 会自己补全。

config-version = "1.0.0"
bind = {bind}
motd = {motd}
show-max-players = 500
online-mode = {online_mode}
prevent-client-proxy-connections = false
player-info-forwarding-mode = "NONE"
announce-forge = false
kick-existing-players = false
ping-passthrough = "DISABLED"

[servers]
# 后端服务器写在这里，例如： lobby = "127.0.0.1:25566"
try = []
"#
    )
}

/// 把配置写到磁盘时用的内容（Velocity 会从 jar 里取官方模板，这里只做兜底）
pub fn proxy_config_text(input: &ProxySetupInput, official_template: Option<&str>) -> String {
    match input.kind {
        ProxyKind::Velocity => match official_template {
            Some(template) => patch_velocity_toml(template, input),
            None => fallback_velocity_toml(input),
        },
        _ => bungee_config_yaml(input),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bungee::parse_bungee_config;
    use crate::network::parse_bungee_servers;
    use crate::velocity::parse_velocity_toml;

    /// 一份「像官方模板」的 velocity.toml：注释比配置多，正是我们要保住的东西
    const TEMPLATE: &str = r#"# This is the main configuration file for Velocity.
# Comments here must survive our patching.

config-version = "2.7"

# What port should the proxy be bound to?
bind = "0.0.0.0:25577"

# What should be the MOTD?
motd = "<#09add3>A Velocity Server"

# How many players can be on the proxy at once?
show-max-players = 500

# Should we authenticate players with Mojang?
online-mode = true

# Whether to use the modern forwarding
player-info-forwarding-mode = "NONE"

[servers]
# Define your servers here.
try = []
"#;

    fn input(kind: ProxyKind) -> ProxySetupInput {
        ProxySetupInput {
            kind,
            port: 25566,
            motd: "我的跨服入口".into(),
            online_mode: true,
        }
    }

    fn field<'a>(parsed: &'a crate::velocity::VelocityParseResult, key: &str) -> Option<&'a str> {
        parsed
            .fields
            .iter()
            .find(|field| field.key == key)
            .map(|field| field.value.as_str())
    }

    #[test]
    fn patches_official_velocity_template() {
        let patched = patch_velocity_toml(TEMPLATE, &input(ProxyKind::Velocity));
        assert!(patched.contains("bind = \"0.0.0.0:25566\""));
        assert!(!patched.contains("25577"));
        assert!(patched.contains("motd = \"我的跨服入口\""));
        assert!(patched.contains("show-max-players = 500"));
        assert!(patched.contains("config-version = \"2.7\""));
        assert_eq!(
            patched.matches("\n#").count() + usize::from(patched.starts_with('#')),
            TEMPLATE.matches("\n#").count() + usize::from(TEMPLATE.starts_with('#'))
        );

        let parsed = parse_velocity_toml(&patched);
        assert_eq!(field(&parsed, "bind"), Some("0.0.0.0:25566"));
        assert_eq!(field(&parsed, "motd"), Some("我的跨服入口"));
        assert_eq!(
            parsed
                .fields
                .iter()
                .find(|field| field.key == "bind")
                .map(|field| field.section.as_str()),
            Some("")
        );
    }

    #[test]
    fn escapes_quotes_and_backslashes() {
        let nasty = patch_velocity_toml(
            TEMPLATE,
            &ProxySetupInput {
                motd: "He said \"hi\"\\end".into(),
                ..input(ProxyKind::Velocity)
            },
        );
        assert!(nasty.contains("motd = \"He said \\\"hi\\\"\\\\end\""));

        let yaml = bungee_config_yaml(&ProxySetupInput {
            motd: "It's mine".into(),
            ..input(ProxyKind::Waterfall)
        });
        assert!(yaml.contains("motd: 'It''s mine'"));
    }

    #[test]
    fn inserts_missing_keys_before_first_section() {
        let no_keys = "config-version = \"2.7\"\n\n[servers]\ntry = []\n";
        let added = patch_velocity_toml(no_keys, &input(ProxyKind::Velocity));
        assert!(added.contains("bind = \"0.0.0.0:25566\""));
        assert!(added.contains("online-mode = true"));
        assert!(
            added.find("bind =").unwrap() < added.find("[servers]").unwrap(),
            "missing keys must be inserted before the first section"
        );
    }

    #[test]
    fn ignores_commented_keys_and_keeps_crlf() {
        let commented = "# bind = \"0.0.0.0:25577\"\nbind = \"0.0.0.0:25577\"\n";
        let fixed = patch_velocity_toml(commented, &input(ProxyKind::Velocity));
        assert!(fixed.starts_with("# bind = \"0.0.0.0:25577\""));
        assert!(fixed.contains("\nbind = \"0.0.0.0:25566\""));

        let crlf = patch_velocity_toml(&TEMPLATE.replace('\n', "\r\n"), &input(ProxyKind::Velocity));
        assert!(crlf.contains("\r\n"));
        assert!(!crlf.replace("\r\n", "").contains('\n'));
        assert!(crlf.contains("bind = \"0.0.0.0:25566\""));
    }

    #[test]
    fn generates_parseable_bungee_config() {
        let yaml = bungee_config_yaml(&input(ProxyKind::Bungeecord));
        assert!(yaml.contains("host: 0.0.0.0:25566"));
        assert!(yaml.contains("query_port: 25566"));
        assert!(yaml.contains("\nonline_mode: true\n"));
        assert!(yaml.contains("\n  lobby:\n"));

        let servers = parse_bungee_servers(&yaml);
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].name, "lobby");
        assert_eq!(servers[0].address, "127.0.0.1:25566");

        let parsed = parse_bungee_config(&yaml);
        let listener_host = parsed
            .fields
            .iter()
            .find(|field| field.section == "listener" && field.key == "host")
            .map(|field| field.value.as_str());
        assert_eq!(listener_host, Some("0.0.0.0:25566"));
        assert_eq!(parsed.try_list, vec!["lobby"]);

        let offline = bungee_config_yaml(&ProxySetupInput {
            online_mode: false,
            ..input(ProxyKind::Bungeecord)
        });
        assert!(offline.contains("\nonline_mode: false\n"));
    }

    #[test]
    fn fallback_uses_old_config_version_and_parses() {
        let fallback = fallback_velocity_toml(&input(ProxyKind::Velocity));
        assert!(fallback.contains("config-version = \"1.0.0\""));
        assert!(fallback.contains("[servers]"));
        let parsed = parse_velocity_toml(&fallback);
        assert!(parsed.fields.len() >= 5);
        assert_eq!(field(&parsed, "bind"), Some("0.0.0.0:25566"));
        assert_eq!(field(&parsed, "motd"), Some("我的跨服入口"));
    }

    #[test]
    fn dispatches_by_kind() {
        assert_eq!(proxy_config_name(ProxyKind::Velocity), "velocity.toml");
        assert_eq!(proxy_config_name(ProxyKind::Bungeecord), "config.yml");
        assert_eq!(proxy_config_name(ProxyKind::Waterfall), "config.yml");
        assert!(proxy_config_text(&input(ProxyKind::Velocity), Some(TEMPLATE))
            .contains("config-version = \"2.7\""));
        assert!(proxy_config_text(&input(ProxyKind::Velocity), None)
            .contains("config-version = \"1.0.0\""));
        assert!(
            proxy_config_text(&input(ProxyKind::Bungeecord), Some(TEMPLATE))
                .contains("listeners:")
        );
    }
}
