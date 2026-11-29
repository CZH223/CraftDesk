//! Minimal Source RCON client.

use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::model::PropertiesEntry;
use crate::properties;
use crate::util;

#[derive(Clone, Debug)]
pub struct RconConfig {
    pub host: String,
    pub port: u16,
    pub password: String,
}

pub fn read_rcon_config(properties_path: &str) -> Option<RconConfig> {
    let props = properties::parse_properties_file(properties_path);
    let get = |key: &str| properties::get_property(&props, key).unwrap_or("");
    if get("enable-rcon") != "true" {
        return None;
    }
    let password = get("rcon.password");
    if password.is_empty() {
        return None;
    }
    let port: u16 = get("rcon.port").parse().unwrap_or(25575);
    if port == 0 {
        return None;
    }
    let ip = get("server-ip");
    let host = if ip.is_empty() || ip == "0.0.0.0" || ip == "::" {
        "127.0.0.1"
    } else {
        ip
    };
    Some(RconConfig {
        host: host.into(),
        port,
        password: password.into(),
    })
}

pub fn encode_packet(id: i32, packet_type: i32, body: &str) -> Vec<u8> {
    let payload = body.as_bytes();
    let mut out = Vec::with_capacity(14 + payload.len());
    out.extend_from_slice(&((payload.len() + 10) as i32).to_le_bytes());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&packet_type.to_le_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&[0, 0]);
    out
}

pub struct RconPacket {
    pub id: i32,
    pub packet_type: i32,
    pub body: String,
}

pub fn decode_packets(buf: &[u8]) -> (Vec<RconPacket>, Vec<u8>) {
    let mut packets = Vec::new();
    let mut offset = 0;
    while buf.len().saturating_sub(offset) >= 4 {
        let len = i32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap());
        if !(10..=1024 * 1024).contains(&len) {
            break;
        }
        if buf.len() - offset < 4 + len as usize {
            break;
        }
        let id = i32::from_le_bytes(buf[offset + 4..offset + 8].try_into().unwrap());
        let packet_type = i32::from_le_bytes(buf[offset + 8..offset + 12].try_into().unwrap());
        let body_end = offset + 4 + len as usize - 2;
        let body = util::read_text_lossy(&buf[offset + 12..body_end]);
        packets.push(RconPacket {
            id,
            packet_type,
            body,
        });
        offset += 4 + len as usize;
    }
    (packets, buf[offset..].to_vec())
}

pub struct RconClient {
    stream: TcpStream,
    next_id: i32,
    buffer: Vec<u8>,
}

impl RconClient {
    pub async fn open(config: &RconConfig, timeout: Duration) -> Result<Self, String> {
        let stream = tokio::time::timeout(
            timeout,
            TcpStream::connect((config.host.as_str(), config.port)),
        )
        .await
        .map_err(|_| format!("连接 RCON 超时（{}:{}）", config.host, config.port))?
        .map_err(|err| format!("RCON 连接失败: {err}"))?;
        let mut client = Self {
            stream,
            next_id: 2,
            buffer: Vec::new(),
        };
        let response = client
            .send_raw(1, 3, &config.password)
            .await
            .map_err(|err| format!("RCON 登录失败: {err}"))?;
        if response.id == -1 {
            return Err("RCON 密码错误".into());
        }
        Ok(client)
    }

    async fn send_raw(&mut self, id: i32, packet_type: i32, body: &str) -> Result<RconPacket, String> {
        self.stream
            .write_all(&encode_packet(id, packet_type, body))
            .await
            .map_err(|err| format!("RCON 写入失败: {err}"))?;
        self.read_packet(Duration::from_secs(3)).await
    }

    async fn read_packet(&mut self, timeout: Duration) -> Result<RconPacket, String> {
        loop {
            let (packets, rest) = decode_packets(&self.buffer);
            if let Some(packet) = packets.into_iter().next() {
                self.buffer = rest;
                return Ok(packet);
            }
            let mut chunk = [0u8; 4096];
            let read = tokio::time::timeout(timeout, self.stream.read(&mut chunk))
                .await
                .map_err(|_| "RCON 响应超时".to_string())?
                .map_err(|err| format!("RCON 读取失败: {err}"))?;
            if read == 0 {
                return Err("RCON 连接已关闭".into());
            }
            self.buffer.extend_from_slice(&chunk[..read]);
        }
    }

    pub async fn command(&mut self, command: &str) -> Result<String, String> {
        let id = self.next_id;
        self.next_id += 1;
        let first = self.send_raw(id, 2, command).await?;
        let mut body = first.body;
        // Large `list` responses may arrive in more than one packet.
        while let Ok(packet) = self.read_packet(Duration::from_millis(30)).await {
            body.push_str(&packet.body);
        }
        Ok(body
            .trim_matches(|c: char| c == '\0' || c.is_whitespace())
            .to_string())
    }
}

pub async fn run_rcon_commands(
    config: &RconConfig,
    commands: &[String],
) -> Result<Vec<String>, String> {
    let mut client = RconClient::open(config, Duration::from_secs(3)).await?;
    let mut out = Vec::new();
    for command in commands {
        out.push(client.command(command).await?);
    }
    Ok(out)
}

pub fn with_rcon_enabled(entries: &[PropertiesEntry]) -> Value {
    let mut out = entries.to_vec();
    let set = |entries: &mut Vec<PropertiesEntry>, key: &str, value: &str| {
        if let Some(index) = entries.iter().position(|entry| entry.key == key) {
            entries[index].value = value.into();
        } else {
            entries.push(PropertiesEntry {
                key: key.into(),
                value: value.into(),
                comment: None,
                important: false,
            });
        }
    };

    let old_password = out
        .iter()
        .find(|entry| entry.key == "rcon.password")
        .map(|entry| entry.value.clone())
        .unwrap_or_default();
    let generated_password = old_password.is_empty();
    set(&mut out, "enable-rcon", "true");
    if generated_password {
        let password = uuid::Uuid::new_v4().as_simple().to_string()[..16].to_string();
        set(&mut out, "rcon.password", &password);
    }
    let server_port: u16 = out
        .iter()
        .find(|entry| entry.key == "server-port")
        .and_then(|entry| entry.value.parse().ok())
        .unwrap_or(0);
    let mut port: u16 = out
        .iter()
        .find(|entry| entry.key == "rcon.port")
        .and_then(|entry| entry.value.parse().ok())
        .unwrap_or(0);
    if port == 0 || port == server_port {
        port = 25575;
        set(&mut out, "rcon.port", "25575");
    }
    set(&mut out, "broadcast-rcon-to-ops", "false");
    json!({ "entries": out, "port": port, "generatedPassword": generated_password })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_roundtrip() {
        let packet = encode_packet(7, 2, "list");
        let (packets, rest) = decode_packets(&packet);
        assert!(rest.is_empty());
        assert_eq!(packets[0].id, 7);
        assert_eq!(packets[0].packet_type, 2);
        assert_eq!(packets[0].body, "list");
    }

    #[test]
    fn rcon_updates_entries_and_port() {
        let entries = vec![PropertiesEntry {
            key: "server-port".into(),
            value: "25565".into(),
            comment: None,
            important: true,
        }];
        let result = with_rcon_enabled(&entries);
        assert_eq!(result["port"], 25575);
        assert_eq!(result["generatedPassword"], true);
        let values = result["entries"].as_array().unwrap();
        assert!(values
            .iter()
            .any(|entry| entry["key"] == "enable-rcon" && entry["value"] == "true"));
        assert!(values.iter().any(|entry| entry["key"] == "rcon.password"));
    }
}
