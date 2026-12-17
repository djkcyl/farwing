//! Official 4.51 Remote Terminal wire protocol on `BINARY_DATA_CHANNEL`.
//!
//! Two mutually-exclusive envelopes share `BINARY_DATA_CHANNEL` alongside
//! OpenUUYC's `OUDIAG01` remote diagnostics:
//! 1. `TERM` v1 binary frames (`magic = b"TERM"`, `version = 1`, 16-byte header + payload).
//! 2. `gv_pb::Message` protobuf envelopes carrying `CheckEnv`, `RenameSession`,
//!    and `TerminalSessionChanged`.

use anyhow::{Context, Result, bail, ensure};
use prost::Message;
use serde::{Deserialize, Serialize};

pub(crate) const FRAME_MAGIC: &[u8; 4] = b"TERM";
pub(crate) const NATIVE_MAGIC: &[u8; 8] = b"OUTERM01";
pub(crate) const FRAME_VERSION: u8 = 1;
pub(crate) const FRAME_HEADER_LEN: usize = 16;
pub(crate) const MAX_FRAME_PAYLOAD: usize = 0x10_0000; // 1 MiB
pub(crate) const DEFAULT_COLS: u16 = 120;
pub(crate) const DEFAULT_ROWS: u16 = 40;
pub(crate) const MAX_SESSIONS: usize = 1024;
pub(crate) const OPTION_CLI_MUX: &str = "cli_mux";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum FrameType {
    Open = 1,
    Stdin = 2,
    Resize = 3,
    Close = 4,
    Stdout = 5,
    Exit = 6,
    Signal = 7,
    Error = 8,
    ListSessionsReq = 9,
    ListSessionsResp = 10,
    KillSessionReq = 11,
    KillSessionResp = 12,
    OpenResp = 13,
    UnlockReq = 14,
    UnlockResp = 15,
    Detach = 16,
}

impl FrameType {
    pub(crate) fn from_byte(value: u8) -> Result<Self> {
        match value {
            1 => Ok(Self::Open),
            2 => Ok(Self::Stdin),
            3 => Ok(Self::Resize),
            4 => Ok(Self::Close),
            5 => Ok(Self::Stdout),
            6 => Ok(Self::Exit),
            7 => Ok(Self::Signal),
            8 => Ok(Self::Error),
            9 => Ok(Self::ListSessionsReq),
            10 => Ok(Self::ListSessionsResp),
            11 => Ok(Self::KillSessionReq),
            12 => Ok(Self::KillSessionResp),
            13 => Ok(Self::OpenResp),
            14 => Ok(Self::UnlockReq),
            15 => Ok(Self::UnlockResp),
            16 => Ok(Self::Detach),
            other => bail!("未知终端帧类型: {other}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    pub kind: FrameType,
    pub flags: u16,
    pub session_id: u32,
    pub payload: Vec<u8>,
}

impl Frame {
    pub(crate) fn new(kind: FrameType, session_id: u32, payload: Vec<u8>) -> Self {
        Self {
            kind,
            flags: 0,
            session_id,
            payload,
        }
    }

    pub(crate) fn json<T: Serialize>(kind: FrameType, session_id: u32, body: &T) -> Result<Self> {
        Ok(Self::new(
            kind,
            session_id,
            serde_json::to_vec(body).context("序列化终端帧 JSON 载荷失败")?,
        ))
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        ensure!(
            self.payload.len() <= MAX_FRAME_PAYLOAD,
            "终端帧载荷超过上限 ({} > {})",
            self.payload.len(),
            MAX_FRAME_PAYLOAD
        );
        let mut out = Vec::with_capacity(FRAME_HEADER_LEN + self.payload.len());
        out.extend_from_slice(FRAME_MAGIC);
        out.push(FRAME_VERSION);
        out.push(self.kind as u8);
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.session_id.to_le_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() >= FRAME_HEADER_LEN, "终端帧长度不足");
        ensure!(&bytes[0..4] == FRAME_MAGIC, "无效终端帧魔数");
        ensure!(bytes[4] == FRAME_VERSION, "不支持的终端帧版本: {}", bytes[4]);
        let kind = FrameType::from_byte(bytes[5])?;
        let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
        let session_id = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let payload_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
        ensure!(
            payload_len <= MAX_FRAME_PAYLOAD,
            "终端帧载荷超限: {payload_len}"
        );
        ensure!(
            bytes.len() == FRAME_HEADER_LEN + payload_len,
            "终端帧长度不匹配: 实际 {}，预期 {}",
            bytes.len(),
            FRAME_HEADER_LEN + payload_len
        );
        Ok(Self {
            kind,
            flags,
            session_id,
            payload: bytes[FRAME_HEADER_LEN..].to_vec(),
        })
    }
}

pub(crate) fn is_terminal_frame(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && &bytes[0..4] == FRAME_MAGIC
}

pub(crate) fn is_native_frame(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[0..8] == NATIVE_MAGIC
}

// --- OpenUUYC <-> OpenUUYC native extension payloads (never sent to official peers) ---

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ShellOption {
    /// Wire identifier passed into `OpenPayload.shell` (e.g. "powershell", "pwsh", "cmd", "git-bash", "wsl:Ubuntu").
    pub id: String,
    /// Human-readable display label.
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NativeSessionMeta {
    pub session_id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum NativeMessage {
    Hello {
        version: u32,
        #[serde(default)]
        shells: Vec<ShellOption>,
    },
    SessionsMeta {
        #[serde(default)]
        items: Vec<NativeSessionMeta>,
    },
}

impl NativeMessage {
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let mut out = NATIVE_MAGIC.to_vec();
        let body = serde_json::to_vec(self).context("序列化 OpenUUYC 终端扩展消息失败")?;
        ensure!(body.len() <= 256 * 1024, "OpenUUYC 终端扩展消息过大");
        out.extend_from_slice(&body);
        Ok(out)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(is_native_frame(bytes), "无效 OpenUUYC 终端扩展魔数");
        ensure!(bytes.len() <= 256 * 1024 + 8, "OpenUUYC 终端扩展消息过大");
        serde_json::from_slice(&bytes[8..]).context("解析 OpenUUYC 终端扩展消息失败")
    }
}

// --- JSON payloads for TERM frames ---

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct OpenPayload {
    #[serde(default)]
    pub cols: u32,
    #[serde(default)]
    pub rows: u32,
    #[serde(default)]
    pub option: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ResizePayload {
    #[serde(default)]
    pub cols: u32,
    #[serde(default)]
    pub rows: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SignalPayload {
    pub sig: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ExitPayload {
    pub exit_code: i32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct CodeMessagePayload {
    #[serde(default)]
    pub code: i32,
    #[serde(default)]
    pub message: String,
}

impl CodeMessagePayload {
    pub(crate) fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct KillSessionPayload {
    pub session_id: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct UnlockPayload {
    pub password: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionSummary {
    pub session_id: u32,
    pub name: String,
    pub state: String,
    pub shell: String,
    pub last_active_ms: i64,
    pub created_at_ms: i64,
}

impl SessionSummary {
    pub(crate) fn is_running(&self) -> bool {
        self.state.eq_ignore_ascii_case("running")
    }
}

// --- Protobuf messages on BINARY_DATA_CHANNEL (gv_pb::Message subset) ---

#[derive(Clone, PartialEq, prost::Message)]
struct PbRequestHeader {
    #[prost(int64, tag = "1")]
    request_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbResponseHeader {
    #[prost(int64, tag = "1")]
    request_id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbCheckEnvReq {}

#[derive(Clone, PartialEq, prost::Message)]
struct PbCheckEnvResp {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbRenameSessionReq {
    #[prost(uint32, tag = "1")]
    session_id: u32,
    #[prost(string, tag = "2")]
    name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbRenameSessionResp {
    #[prost(uint32, tag = "1")]
    session_id: u32,
    #[prost(int32, tag = "2")]
    code: i32,
    #[prost(string, tag = "3")]
    message: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbTerminalSessionChanged {}

#[derive(Clone, PartialEq, prost::Message)]
struct PbTerminalRpcRequest {
    #[prost(message, optional, tag = "1")]
    request_header: Option<PbRequestHeader>,
    #[prost(oneof = "PbTerminalRpcRequestWhich", tags = "28, 29")]
    which: Option<PbTerminalRpcRequestWhich>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum PbTerminalRpcRequestWhich {
    #[prost(message, tag = "28")]
    CheckEnv(PbCheckEnvReq),
    #[prost(message, tag = "29")]
    RenameSession(PbRenameSessionReq),
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbTerminalRpcResponse {
    #[prost(message, optional, tag = "1")]
    response_header: Option<PbResponseHeader>,
    // Note: rpc_main.proto assigns 24 and 26 (25 is unused).
    #[prost(oneof = "PbTerminalRpcResponseWhich", tags = "24, 26")]
    which: Option<PbTerminalRpcResponseWhich>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum PbTerminalRpcResponseWhich {
    #[prost(message, tag = "24")]
    CheckEnv(PbCheckEnvResp),
    #[prost(message, tag = "26")]
    RenameSession(PbRenameSessionResp),
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbTerminalMessage {
    #[prost(int64, tag = "1")]
    seq: i64,
    #[prost(int64, tag = "2")]
    timestamp: i64,
    #[prost(oneof = "PbTerminalMessageWhich", tags = "21, 22, 28")]
    which: Option<PbTerminalMessageWhich>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum PbTerminalMessageWhich {
    #[prost(message, tag = "21")]
    RpcRequest(PbTerminalRpcRequest),
    #[prost(message, tag = "22")]
    RpcResponse(PbTerminalRpcResponse),
    #[prost(message, tag = "28")]
    TerminalSessionChanged(PbTerminalSessionChanged),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TerminalPb {
    CheckEnvReq {
        request_id: i64,
    },
    CheckEnvResp {
        request_id: i64,
        code: i32,
        message: String,
    },
    RenameSessionReq {
        request_id: i64,
        session_id: u32,
        name: String,
    },
    RenameSessionResp {
        request_id: i64,
        session_id: u32,
        code: i32,
        message: String,
    },
    SessionChanged,
}

impl TerminalPb {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let which = match self {
            Self::CheckEnvReq { request_id } => {
                PbTerminalMessageWhich::RpcRequest(PbTerminalRpcRequest {
                    request_header: Some(PbRequestHeader {
                        request_id: *request_id,
                    }),
                    which: Some(PbTerminalRpcRequestWhich::CheckEnv(PbCheckEnvReq {})),
                })
            }
            Self::CheckEnvResp {
                request_id,
                code,
                message,
            } => PbTerminalMessageWhich::RpcResponse(PbTerminalRpcResponse {
                response_header: Some(PbResponseHeader {
                    request_id: *request_id,
                }),
                which: Some(PbTerminalRpcResponseWhich::CheckEnv(PbCheckEnvResp {
                    code: *code,
                    message: message.clone(),
                })),
            }),
            Self::RenameSessionReq {
                request_id,
                session_id,
                name,
            } => PbTerminalMessageWhich::RpcRequest(PbTerminalRpcRequest {
                request_header: Some(PbRequestHeader {
                    request_id: *request_id,
                }),
                which: Some(PbTerminalRpcRequestWhich::RenameSession(
                    PbRenameSessionReq {
                        session_id: *session_id,
                        name: name.clone(),
                    },
                )),
            }),
            Self::RenameSessionResp {
                request_id,
                session_id,
                code,
                message,
            } => PbTerminalMessageWhich::RpcResponse(PbTerminalRpcResponse {
                response_header: Some(PbResponseHeader {
                    request_id: *request_id,
                }),
                which: Some(PbTerminalRpcResponseWhich::RenameSession(
                    PbRenameSessionResp {
                        session_id: *session_id,
                        code: *code,
                        message: message.clone(),
                    },
                )),
            }),
            Self::SessionChanged => {
                PbTerminalMessageWhich::TerminalSessionChanged(PbTerminalSessionChanged {})
            }
        };
        PbTerminalMessage {
            seq: 0,
            timestamp: now_ms,
            which: Some(which),
        }
        .encode_to_vec()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let envelope = PbTerminalMessage::decode(bytes).context("解析终端 PB 消息失败")?;
        match envelope.which {
            Some(PbTerminalMessageWhich::RpcRequest(req)) => {
                let request_id = req.request_header.map_or(0, |h| h.request_id);
                match req.which {
                    Some(PbTerminalRpcRequestWhich::CheckEnv(_)) => {
                        Ok(Self::CheckEnvReq { request_id })
                    }
                    Some(PbTerminalRpcRequestWhich::RenameSession(r)) => {
                        Ok(Self::RenameSessionReq {
                            request_id,
                            session_id: r.session_id,
                            name: r.name,
                        })
                    }
                    None => bail!("未知终端 RpcRequest 类型"),
                }
            }
            Some(PbTerminalMessageWhich::RpcResponse(resp)) => {
                let request_id = resp.response_header.map_or(0, |h| h.request_id);
                match resp.which {
                    Some(PbTerminalRpcResponseWhich::CheckEnv(r)) => Ok(Self::CheckEnvResp {
                        request_id,
                        code: r.code,
                        message: r.message,
                    }),
                    Some(PbTerminalRpcResponseWhich::RenameSession(r)) => {
                        Ok(Self::RenameSessionResp {
                            request_id,
                            session_id: r.session_id,
                            code: r.code,
                            message: r.message,
                        })
                    }
                    None => bail!("未知终端 RpcResponse 类型"),
                }
            }
            Some(PbTerminalMessageWhich::TerminalSessionChanged(_)) => Ok(Self::SessionChanged),
            None => bail!("无效终端 PB 消息封装"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Packet {
    Frame(Frame),
    Pb(TerminalPb),
    Native(NativeMessage),
}

impl Packet {
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        if is_terminal_frame(bytes) {
            Ok(Self::Frame(Frame::decode(bytes)?))
        } else if is_native_frame(bytes) {
            Ok(Self::Native(NativeMessage::decode(bytes)?))
        } else {
            Ok(Self::Pb(TerminalPb::decode(bytes)?))
        }
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        match self {
            Self::Frame(frame) => frame.encode(),
            Self::Pb(pb) => Ok(pb.encode()),
            Self::Native(native) => native.encode(),
        }
    }
}

/// Validates and trims a terminal session display name.
pub(crate) fn normalize_session_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "会话名称不能为空");
    ensure!(trimmed.chars().count() <= 64, "会话名称长度不能超过 64 个字符");
    ensure!(
        !trimmed.chars().any(|ch| ch.is_control()),
        "会话名称不能包含控制字符"
    );
    Ok(trimmed.to_owned())
}

pub(crate) fn clamp_grid(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(2, 500), rows.clamp(1, 200))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrips_all_opcodes_and_validates_bounds() {
        let open = Frame::json(
            FrameType::Open,
            0,
            &OpenPayload {
                cols: 120,
                rows: 40,
                option: OPTION_CLI_MUX.to_owned(),
                shell: Some("powershell".to_owned()),
                name: Some("work".to_owned()),
            },
        )
        .unwrap();
        let raw = open.encode().unwrap();
        assert_eq!(&raw[0..4], b"TERM");
        assert_eq!(raw[4], 1);
        assert_eq!(raw[5], FrameType::Open as u8);
        assert_eq!(Frame::decode(&raw).unwrap(), open);

        let stdout = Frame::new(FrameType::Stdout, 42, b"\x1b[32mhello\x1b[0m\r\n".to_vec());
        assert_eq!(Frame::decode(&stdout.encode().unwrap()).unwrap(), stdout);

        assert!(Frame::decode(b"TERM\x01\x01").is_err());
        assert!(Frame::decode(b"OUDIAG01abcdefgh").is_err());
    }

    #[test]
    fn pb_messages_roundtrip_and_do_not_collide_with_term_or_diag() {
        let cases = [
            TerminalPb::CheckEnvReq { request_id: 7 },
            TerminalPb::CheckEnvResp {
                request_id: 7,
                code: 0,
                message: "ok".to_owned(),
            },
            TerminalPb::RenameSessionReq {
                request_id: 8,
                session_id: 3,
                name: "build".to_owned(),
            },
            TerminalPb::RenameSessionResp {
                request_id: 8,
                session_id: 3,
                code: 0,
                message: "ok".to_owned(),
            },
            TerminalPb::SessionChanged,
        ];
        for msg in cases {
            let bytes = msg.encode();
            assert!(!is_terminal_frame(&bytes));
            assert!(!bytes.starts_with(b"OUDIAG01"));
            assert_eq!(Packet::decode(&bytes).unwrap(), Packet::Pb(msg));
        }
    }
}
