//! Wire protocol and typed RPC payloads for OpenUUYC <-> OpenUUYC `OUMCP01` extension.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) const MAGIC: &[u8; 8] = b"OUMCP01\0";
pub(crate) const PROTOCOL_VERSION: u32 = 1;
/// Keep every SCTP datagram safely below 256 KiB.
pub(crate) const CHUNK_PAYLOAD_MAX: usize = 192 * 1024;
/// Upper bound for a single reassembled RPC message (16 MiB).
pub(crate) const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn is_packet(data: &[u8]) -> bool {
    data.len() >= 8 && &data[..8] == MAGIC
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct HostCapabilities {
    pub protocol_version: u32,
    pub openuuyc_version: String,
    pub is_assistance: bool,
    pub terminal_allowed: bool,
    pub terminal_admin_allowed: bool,
    pub file_access_allowed: bool,
    pub clipboard_allowed: bool,
    pub display_virtual_allowed: bool,
    pub window_protection_active: bool,
    pub assist_temp_exec: bool,
    pub assist_temp_files: bool,
    pub features: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(crate) struct CropRegion {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum McpPeerRequest {
    Hello {
        protocol_version: u32,
    },
    /// Fast single-frame host snapshot without starting video RTP encoding.
    CaptureSnapshot {
        #[serde(default)]
        screen_id: Option<i32>,
        #[serde(default)]
        hwnd: Option<u64>,
        #[serde(default)]
        region: Option<CropRegion>,
        #[serde(default)]
        max_width: Option<u32>,
        /// "jpeg" or "png"
        #[serde(default)]
        format: String,
        #[serde(default)]
        quality: u8,
        #[serde(default)]
        grid_overlay: bool,
    },
    /// Host-side pixel-diff waiting: zero network traffic until frame actually changes.
    WaitScreenChange {
        #[serde(default)]
        screen_id: Option<i32>,
        #[serde(default)]
        region: Option<CropRegion>,
        #[serde(default)]
        threshold: f64,
        #[serde(default)]
        timeout_ms: u64,
        #[serde(default)]
        max_width: Option<u32>,
        #[serde(default)]
        format: String,
        #[serde(default)]
        quality: u8,
        #[serde(default)]
        grid_overlay: bool,
    },
    /// Structured direct process execution without ConPTY scraping.
    ExecProcess {
        #[serde(default)]
        program: Option<String>,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        command: Option<String>,
        #[serde(default)]
        shell: Option<String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        timeout_secs: u64,
        #[serde(default)]
        elevated: bool,
        #[serde(default)]
        max_output_bytes: usize,
    },
    /// Direct remote clipboard read without modifying controller clipboard.
    ClipboardGet,
    /// Direct remote clipboard write without modifying controller clipboard.
    ClipboardSet {
        text: String,
    },
    /// Enumerate visible top-level windows via Win32 + DWM.
    UiListWindows {
        #[serde(default)]
        include_minimized: bool,
    },
    /// Focus, restore, minimize, maximize, or close a window by HWND.
    UiFocusWindow {
        hwnd: u64,
        /// "focus" | "restore" | "minimize" | "maximize" | "close"
        action: String,
    },
    /// Inspect UI Automation control tree for a target window (or foreground window).
    UiInspectTree {
        #[serde(default)]
        hwnd: Option<u64>,
        #[serde(default)]
        max_depth: u32,
        #[serde(default)]
        max_nodes: usize,
    },
    /// Invoke, select, toggle, expand, collapse, scroll, or set value on a UIA element.
    UiInvoke {
        element_id: String,
        /// "invoke" | "set_value" | "focus" | "select" | "toggle" | "expand" | "collapse" | "scroll_into_view" | "default"
        action: String,
        #[serde(default)]
        value: Option<String>,
    },
    /// Fast UIA descendant search (`FindAll` + `CacheRequest`), penetrating deep Chromium/Electron shells.
    UiFindElements {
        #[serde(default)]
        hwnd: Option<u64>,
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        control_type: Option<String>,
        #[serde(default)]
        interactive_only: bool,
        #[serde(default)]
        max_results: usize,
    },
    /// Host-side Windows native OCR (`Windows.Media.Ocr`) returning structured text + coordinates with zero image transfer.
    UiOcr {
        #[serde(default)]
        hwnd: Option<u64>,
        #[serde(default)]
        screen_id: Option<i32>,
        #[serde(default)]
        region: Option<CropRegion>,
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        language: Option<String>,
    },
    /// Lightweight remote UTF-8 text file reading (line slice / tail).
    FsReadText {
        path: String,
        #[serde(default)]
        start_line: Option<usize>,
        #[serde(default)]
        max_lines: Option<usize>,
        #[serde(default)]
        tail_lines: Option<usize>,
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    /// Lightweight remote UTF-8 text file writing / appending.
    FsWriteText {
        path: String,
        content: String,
        #[serde(default)]
        append: bool,
        #[serde(default)]
        create_dirs: bool,
    },
    /// Fast host-side file / content search.
    FsSearch {
        root: String,
        #[serde(default)]
        name_pattern: Option<String>,
        #[serde(default)]
        content_regex: Option<String>,
        #[serde(default)]
        max_depth: usize,
        #[serde(default)]
        max_results: usize,
    },
    /// Remote file/dir stat + optional SHA256.
    FsStat {
        path: String,
        #[serde(default)]
        compute_sha256: bool,
    },
    /// Zero-shell structured host system snapshot.
    SystemSnapshot {
        #[serde(default)]
        include_processes: bool,
        #[serde(default)]
        include_ports: bool,
    },
    /// OpenUUYC host version, resident service, drivers, and capabilities.
    OpenuuycHostInfo,
    /// Create a session-bound virtual display (auto-removed when MCP session ends).
    CreateEphemeralVirtualDisplay {
        width: u32,
        height: u32,
    },
    /// Remove a previously created ephemeral virtual display.
    RemoveEphemeralVirtualDisplay {
        screen_id: i32,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SnapshotPayload {
    pub screen_id: i32,
    pub screen_name: String,
    pub frame_width: u32,
    pub frame_height: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub crop_origin: [u32; 2],
    pub crop_size: [u32; 2],
    pub mime_type: String,
    pub base64_data: String,
    pub masked_regions: usize,
    #[serde(default)]
    pub changed: Option<bool>,
    #[serde(default)]
    pub diff_ratio: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ExecProcessResult {
    pub program: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WindowInfo {
    pub hwnd: u64,
    pub title: String,
    pub class_name: String,
    pub process_name: String,
    pub pid: u32,
    pub screen_id: i32,
    pub rect: [i32; 4],
    pub norm_rect: [f64; 4],
    pub foreground: bool,
    pub minimized: bool,
    pub maximized: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct UiaNode {
    pub element_id: String,
    pub control_type: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub automation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub enabled: bool,
    pub focused: bool,
    pub rect: [i32; 4],
    pub norm_rect: [f64; 4],
    pub norm_center: [f64; 2],
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<UiaNode>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct UiaElementMatch {
    pub element_id: String,
    pub control_type: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub automation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    pub enabled: bool,
    pub focused: bool,
    pub screen_id: i32,
    pub rect: [i32; 4],
    pub norm_rect: [f64; 4],
    pub norm_center: [f64; 2],
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patterns: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct OcrLine {
    pub text: String,
    pub rect: [i32; 4],
    pub norm_rect: [f64; 4],
    pub norm_center: [f64; 2],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct OcrResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<u64>,
    pub screen_id: i32,
    pub language: String,
    pub total_lines: usize,
    pub matched_lines: usize,
    pub masked_regions: usize,
    pub lines: Vec<OcrLine>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FileReadResult {
    pub path: String,
    pub total_bytes: u64,
    pub total_lines: usize,
    pub start_line: usize,
    pub returned_lines: usize,
    pub truncated: bool,
    pub sha256: String,
    pub content: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FileSearchMatch {
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_number: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_preview: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FileStatResult {
    pub path: String,
    pub exists: bool,
    pub is_file: bool,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub readonly: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum McpPeerResponse {
    HelloAck {
        capabilities: HostCapabilities,
    },
    Snapshot(SnapshotPayload),
    Exec(ExecProcessResult),
    ClipboardText {
        text: String,
        length: usize,
    },
    Ok {
        #[serde(default)]
        data: serde_json::Value,
    },
    Windows {
        windows: Vec<WindowInfo>,
        foreground_hwnd: u64,
    },
    UiaTree {
        hwnd: u64,
        title: String,
        screen_id: i32,
        node_count: usize,
        truncated: bool,
        root: UiaNode,
    },
    UiaElements {
        hwnd: u64,
        title: String,
        screen_id: i32,
        total_scanned: usize,
        truncated: bool,
        elements: Vec<UiaElementMatch>,
    },
    Ocr(OcrResult),
    FileRead(FileReadResult),
    FileSearch {
        root: String,
        matches: Vec<FileSearchMatch>,
        truncated: bool,
    },
    FileStat(FileStatResult),
    Json {
        data: serde_json::Value,
    },
    Error {
        code: String,
        message: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum WireEnvelope {
    Request(McpPeerRequest),
    Response(McpPeerResponse),
}

/// Encodes a serialized payload into 1 or more `OUMCP01` SCTP chunks.
/// Frame layout:
///   [0..8]   MAGIC (`b"OUMCP01\0"`)
///   [8..16]  req_id (u64 LE)
///   [16..20] chunk_index (u32 LE)
///   [20..24] total_chunks (u32 LE, >= 1)
///   [24..]   payload slice
pub(crate) fn encode_chunks(req_id: u64, envelope: &WireEnvelope) -> Result<Vec<Vec<u8>>> {
    let raw = serde_json::to_vec(envelope).context("序列化 OUMCP01 消息失败")?;
    ensure!(
        raw.len() <= MAX_MESSAGE_BYTES,
        "OUMCP01 消息体积超限 ({} > {})",
        raw.len(),
        MAX_MESSAGE_BYTES
    );
    let total_chunks = raw.len().div_ceil(CHUNK_PAYLOAD_MAX).max(1) as u32;
    let mut frames = Vec::with_capacity(total_chunks as usize);
    for idx in 0..total_chunks {
        let start = idx as usize * CHUNK_PAYLOAD_MAX;
        let end = ((idx as usize + 1) * CHUNK_PAYLOAD_MAX).min(raw.len());
        let slice = if start < raw.len() {
            &raw[start..end]
        } else {
            &[]
        };
        let mut frame = Vec::with_capacity(24 + slice.len());
        frame.extend_from_slice(MAGIC);
        frame.extend_from_slice(&req_id.to_le_bytes());
        frame.extend_from_slice(&idx.to_le_bytes());
        frame.extend_from_slice(&total_chunks.to_le_bytes());
        frame.extend_from_slice(slice);
        frames.push(frame);
    }
    Ok(frames)
}

pub(crate) struct DecodedChunk<'a> {
    pub req_id: u64,
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub payload: &'a [u8],
}

pub(crate) fn decode_chunk(data: &[u8]) -> Result<DecodedChunk<'_>> {
    ensure!(data.len() >= 24 && &data[..8] == MAGIC, "无效 OUMCP01 帧头");
    let req_id = u64::from_le_bytes(data[8..16].try_into().unwrap());
    let chunk_index = u32::from_le_bytes(data[16..20].try_into().unwrap());
    let total_chunks = u32::from_le_bytes(data[20..24].try_into().unwrap());
    ensure!(
        total_chunks >= 1 && chunk_index < total_chunks && total_chunks <= 128,
        "无效 OUMCP01 分片参数 ({chunk_index}/{total_chunks})"
    );
    Ok(DecodedChunk {
        req_id,
        chunk_index,
        total_chunks,
        payload: &data[24..],
    })
}

/// Reassembles multi-chunk `OUMCP01` messages per `req_id`.
#[derive(Default)]
pub(crate) struct Reassembler {
    inflight: std::collections::HashMap<u64, PartialMessage>,
}

struct PartialMessage {
    total: u32,
    received: u32,
    chunks: Vec<Option<Vec<u8>>>,
    bytes: usize,
    created: std::time::Instant,
}

impl Reassembler {
    pub(crate) fn push(&mut self, data: &[u8]) -> Result<Option<(u64, WireEnvelope)>> {
        // Evict stale partial messages older than 60s.
        let now = std::time::Instant::now();
        self.inflight
            .retain(|_, p| now.saturating_duration_since(p.created).as_secs() < 60);

        let chunk = decode_chunk(data)?;
        if chunk.total_chunks == 1 {
            let env: WireEnvelope = serde_json::from_slice(chunk.payload)
                .context("解析 OUMCP01 消息失败")?;
            return Ok(Some((chunk.req_id, env)));
        }

        let entry = self.inflight.entry(chunk.req_id).or_insert_with(|| {
            PartialMessage {
                total: chunk.total_chunks,
                received: 0,
                chunks: vec![None; chunk.total_chunks as usize],
                bytes: 0,
                created: now,
            }
        });
        if entry.total != chunk.total_chunks {
            self.inflight.remove(&chunk.req_id);
            bail!("OUMCP01 分片总数不一致");
        }
        let slot = &mut entry.chunks[chunk.chunk_index as usize];
        if slot.is_none() {
            entry.bytes += chunk.payload.len();
            if entry.bytes > MAX_MESSAGE_BYTES {
                self.inflight.remove(&chunk.req_id);
                bail!("OUMCP01 重组消息超限");
            }
            *slot = Some(chunk.payload.to_vec());
            entry.received += 1;
        }
        if entry.received < entry.total {
            return Ok(None);
        }

        let done = self.inflight.remove(&chunk.req_id).unwrap();
        let mut combined = Vec::with_capacity(done.bytes);
        for part in done.chunks {
            if let Some(p) = part {
                combined.extend_from_slice(&p);
            }
        }
        let env: WireEnvelope =
            serde_json::from_slice(&combined).context("解析 OUMCP01 重组消息失败")?;
        Ok(Some((chunk.req_id, env)))
    }
}
