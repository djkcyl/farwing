//! Native diagnostic transfer over the existing low-priority BINARY channel.
//! No remote paths or arbitrary file requests are accepted.
mod controller;
mod host;
pub(crate) mod service;
use super::bundle;
use anyhow::{Result, ensure};
use bytes::Bytes;
pub(crate) use controller::{Controller, Phase, Snapshot};
pub(crate) use host::{Binding as HostBinding, bind as bind_host};
use serde::Serialize;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::RTCDataChannel;

pub(crate) const CHANNEL: &str = "BINARY_DATA_CHANNEL";
const MAGIC: &[u8; 8] = b"OUDIAG01";

pub(crate) fn is_packet(data: &[u8]) -> bool {
    data.starts_with(MAGIC)
}
const CHUNK: usize = 32 * 1024;
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
type Id = [u8; 16];
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Message {
    Hello {
        allowed: bool,
    },
    Request,
    Progress(bundle::Progress),
    Begin {
        size: u64,
        sha256: String,
        logs: usize,
        warnings: usize,
    },
    Ack {
        offset: u64,
    },
    Finish,
    Cancel,
    Error {
        message: String,
    },
}

impl Message {
    fn from_json_slice(bytes: &[u8]) -> Result<Self> {
        let mut obj = match serde_json::from_slice::<serde_json::Value>(bytes)? {
            serde_json::Value::Object(map) => map,
            _ => anyhow::bail!("无效诊断消息"),
        };
        let kind = obj
            .remove("type")
            .and_then(|v| match v {
                serde_json::Value::String(s) => Some(s),
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("诊断消息缺少 type"))?;
        let take_u64 = |m: &mut serde_json::Map<String, serde_json::Value>, k: &str| {
            m.remove(k)
                .and_then(|v| v.as_u64())
                .ok_or_else(|| anyhow::anyhow!("诊断消息缺少 {k}"))
        };
        let take_str = |m: &mut serde_json::Map<String, serde_json::Value>, k: &str| {
            m.remove(k)
                .and_then(|v| match v {
                    serde_json::Value::String(s) => Some(s),
                    _ => None,
                })
                .ok_or_else(|| anyhow::anyhow!("诊断消息缺少 {k}"))
        };
        match kind.as_str() {
            "hello" => Ok(Self::Hello {
                allowed: obj
                    .remove("allowed")
                    .and_then(|v| v.as_bool())
                    .ok_or_else(|| anyhow::anyhow!("诊断消息缺少 allowed"))?,
            }),
            "request" => Ok(Self::Request),
            "progress" => Ok(Self::Progress(serde_json::from_value(
                serde_json::Value::Object(obj),
            )?)),
            "begin" => Ok(Self::Begin {
                size: take_u64(&mut obj, "size")?,
                sha256: take_str(&mut obj, "sha256")?,
                logs: usize::try_from(take_u64(&mut obj, "logs")?)?,
                warnings: usize::try_from(take_u64(&mut obj, "warnings")?)?,
            }),
            "ack" => Ok(Self::Ack {
                offset: take_u64(&mut obj, "offset")?,
            }),
            "finish" => Ok(Self::Finish),
            "cancel" => Ok(Self::Cancel),
            "error" => Ok(Self::Error {
                message: take_str(&mut obj, "message")?,
            }),
            _ => anyhow::bail!("未知诊断消息类型"),
        }
    }
}
enum Packet {
    Control(Id, Message),
    Data(Id, u64, Vec<u8>),
}
fn decode(data: &[u8]) -> Result<Packet> {
    ensure!(
        data.len() >= 25 && data.len() <= CHUNK + 1024 && &data[..8] == MAGIC,
        "无效诊断消息"
    );
    let id = data[8..24].try_into().unwrap();
    match data[24] {
        0 => Ok(Packet::Control(id, Message::from_json_slice(&data[25..])?)),
        1 => {
            ensure!(
                data.len() > 33 && data.len() <= CHUNK + 33,
                "无效诊断数据块"
            );
            Ok(Packet::Data(
                id,
                u64::from_le_bytes(data[25..33].try_into().unwrap()),
                data[33..].to_vec(),
            ))
        }
        _ => anyhow::bail!("未知诊断消息"),
    }
}
fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|e| e.into_inner())
}
async fn send(channel: &RTCDataChannel, id: Id, message: Message) -> Result<()> {
    let mut bytes = MAGIC.to_vec();
    bytes.extend(id);
    bytes.push(0);
    bytes.extend(serde_json::to_vec(&message)?);
    // Vendored SCTP reserves the whole message before assigning its sequence;
    // cancellation while waiting for capacity cannot leave a reliable SSN gap.
    tokio::time::timeout(TIMEOUT, channel.send(&Bytes::from(bytes))).await??;
    Ok(())
}
async fn send_data(channel: &RTCDataChannel, id: Id, offset: u64, data: &[u8]) -> Result<()> {
    let mut bytes = MAGIC.to_vec();
    bytes.extend(id);
    bytes.push(1);
    bytes.extend(offset.to_le_bytes());
    bytes.extend(data);
    tokio::time::timeout(TIMEOUT, channel.send(&Bytes::from(bytes))).await??;
    Ok(())
}
async fn next(
    rx: &mut tokio::sync::mpsc::Receiver<Packet>,
    cancel: &CancellationToken,
) -> Result<Packet> {
    tokio::select! {
        _=cancel.cancelled()=>anyhow::bail!("诊断连接已关闭"),
        packet=tokio::time::timeout(TIMEOUT, rx.recv())=>packet?.ok_or_else(||anyhow::anyhow!("诊断通道已关闭")),
    }
}
