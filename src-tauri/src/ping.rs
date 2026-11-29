//! Minecraft Server List Ping (status protocol).

use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PingResult {
    pub online: u32,
    pub max: u32,
    pub sample: Vec<String>,
    pub version: String,
    pub motd: String,
}

fn write_varint(value: i32, out: &mut Vec<u8>) {
    let mut v = value as u32;
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

fn read_varint(buf: &[u8], offset: usize) -> Option<(u32, usize)> {
    let mut value = 0u32;
    let mut size = 0usize;
    while offset + size < buf.len() {
        let byte = buf[offset + size];
        value |= ((byte & 0x7f) as u32) << (7 * size);
        size += 1;
        if size > 5 {
            return None;
        }
        if byte & 0x80 == 0 {
            return Some((value, size));
        }
    }
    None
}

fn mc_string(value: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let bytes = value.as_bytes();
    write_varint(bytes.len() as i32, &mut out);
    out.extend_from_slice(bytes);
    out
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint(body.len() as i32, &mut out);
    out.extend_from_slice(body);
    out
}

fn flatten_motd(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(obj) => {
            let mut out = String::new();
            if let Some(text) = obj.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
            if let Some(extra) = obj.get("extra").and_then(Value::as_array) {
                for part in extra {
                    out.push_str(&flatten_motd(part));
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn parse_status(buf: &[u8]) -> Option<PingResult> {
    let (len, len_size) = read_varint(buf, 0)?;
    if buf.len() < len_size + len as usize {
        return None;
    }
    let body = &buf[len_size..len_size + len as usize];
    let (packet_id, id_size) = read_varint(body, 0)?;
    if packet_id != 0 {
        return None;
    }
    let (str_len, str_size) = read_varint(body, id_size)?;
    let start = id_size + str_size;
    let json = std::str::from_utf8(body.get(start..start + str_len as usize)?).ok()?;
    let data: Value = serde_json::from_str(json).ok()?;
    let players = data.get("players");
    Some(PingResult {
        online: players
            .and_then(|p| p.get("online"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        max: players
            .and_then(|p| p.get("max"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        sample: players
            .and_then(|p| p.get("sample"))
            .and_then(Value::as_array)
            .map(|sample| {
                sample
                    .iter()
                    .filter_map(|entry| entry.get("name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        version: data
            .get("version")
            .and_then(|v| v.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        motd: data
            .get("description")
            .map(flatten_motd)
            .unwrap_or_default(),
    })
}

pub async fn ping_server(host: &str, port: u16, timeout_ms: u64) -> Option<PingResult> {
    let address = format!("{host}:{port}");
    let stream = tokio::time::timeout(Duration::from_millis(timeout_ms), TcpStream::connect(address))
        .await
        .ok()?
        .ok()?;
    let mut stream = stream;

    let mut handshake = Vec::new();
    write_varint(0x00, &mut handshake);
    write_varint(-1, &mut handshake);
    handshake.extend_from_slice(&mc_string(host));
    handshake.extend_from_slice(&port.to_be_bytes());
    write_varint(1, &mut handshake);

    let mut request = Vec::new();
    write_varint(0x00, &mut request);

    let mut payload = frame(&handshake);
    payload.extend_from_slice(&frame(&request));
    tokio::time::timeout(Duration::from_millis(timeout_ms), stream.write_all(&payload))
        .await
        .ok()?
        .ok()?;

    let mut buf = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let mut chunk = [0u8; 4096];
        let read = tokio::time::timeout_at(deadline, stream.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        if buf.len() > 1 << 20 {
            return None;
        }
        if let Some(result) = parse_status(&buf) {
            return Some(result);
        }
    }
}

pub fn looks_like_player_names(names: &[String]) -> bool {
    !names.is_empty()
        && names.iter().all(|name| {
            (1..=16).contains(&name.len())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}
