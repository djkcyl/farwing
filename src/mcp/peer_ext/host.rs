//! Host-side `OUMCP01` dispatcher over `BINARY_DATA_CHANNEL`.
//!
//! Enforces every OpenUUYC host security boundary (`terminal_access`, `file_access`,
//! `clipboard`, `window_protection`, assistance temporary consent), publishes live
//! AI activity to the host status caption, and auto-reclaims session-bound ephemeral
//! virtual displays when the connection ends.

use super::host_uia::UiaCache;
use super::protocol::{
    HostCapabilities, McpPeerRequest, McpPeerResponse, PROTOCOL_VERSION, Reassembler,
    WireEnvelope, encode_chunks,
};
use crate::features::host::Lease;
use crate::features::host::displays::Session as DisplaySession;
use anyhow::Result;
use bytes::Bytes;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState};

const SEND_TIMEOUT: Duration = Duration::from_secs(20);
const BUFFER_LIMIT: usize = 8 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct HostBinding {
    incoming: mpsc::UnboundedSender<Vec<u8>>,
    cancel: CancellationToken,
}

impl HostBinding {
    pub(crate) fn receive(&self, data: &[u8]) {
        let _ = self.incoming.send(data.to_vec());
    }

    pub(crate) fn cancel(&self) {
        self.cancel.cancel();
    }
}

pub(crate) fn bind(
    channel: Arc<RTCDataChannel>,
    lease: Lease,
    connected: Arc<AtomicBool>,
    displays: Arc<DisplaySession>,
    parent_cancel: CancellationToken,
) -> HostBinding {
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = parent_cancel.child_token();
    let task_cancel = cancel.clone();

    crate::spawn_boxed(async move {
        run_host_worker(channel, rx, lease, connected, displays, task_cancel).await;
    });

    HostBinding {
        incoming: tx,
        cancel,
    }
}

fn running_as_system() -> bool {
    static IS_SYSTEM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IS_SYSTEM.get_or_init(|| {
        crate::platform::windows::host_service::vault::sid(std::process::id())
            .ok()
            .as_deref()
            == Some("S-1-5-18")
    })
}

fn interactive_desktop_available() -> bool {
    if running_as_system() {
        crate::platform::windows::host_service::user_backend::user_session_present()
    } else {
        crate::platform::windows::host_service::process::session(std::process::id()).ok() != Some(0)
    }
}

fn build_capabilities(lease: &Lease) -> HostCapabilities {
    let is_assistance = lease.is_assistance();
    let assist_temp_exec = lease.assist_temp_exec();
    let assist_temp_files = lease.assist_temp_files();
    let terminal_allowed = lease.terminal_access() || (is_assistance && assist_temp_exec);
    let file_access_allowed = lease.file_access() || (is_assistance && assist_temp_files);
    let display_virtual_allowed =
        !is_assistance && crate::platform::display::virtual_driver::Driver::device_instance().is_ok();
    let interactive_desktop = interactive_desktop_available();
    let clipboard_allowed = lease.clipboard_settings().enabled && interactive_desktop;

    let mut features = vec![
        "system_snapshot".to_owned(),
        "openuuyc_info".to_owned(),
    ];
    if interactive_desktop {
        features.push("snapshot".to_owned());
        features.push("wait_screen_change".to_owned());
        features.push("uia".to_owned());
        features.push("ocr".to_owned());
    }
    if clipboard_allowed {
        features.push("clipboard".to_owned());
    }
    if terminal_allowed {
        features.push("exec_process".to_owned());
    }
    if file_access_allowed {
        features.push("fs_text_rpc".to_owned());
    }
    if display_virtual_allowed {
        features.push("ephemeral_virtual_display".to_owned());
    }

    HostCapabilities {
        protocol_version: PROTOCOL_VERSION,
        openuuyc_version: env!("CARGO_PKG_VERSION").to_owned(),
        is_assistance,
        terminal_allowed,
        terminal_admin_allowed: lease.terminal_admin_access(),
        file_access_allowed,
        clipboard_allowed,
        display_virtual_allowed,
        window_protection_active: lease.window_protection().is_some(),
        assist_temp_exec,
        assist_temp_files,
        features,
    }
}

fn activity_label(req: &McpPeerRequest) -> Option<&'static str> {
    match req {
        McpPeerRequest::Hello { .. } | McpPeerRequest::OpenuuycHostInfo => None,
        McpPeerRequest::CaptureSnapshot { .. } => Some("正在截取画面"),
        McpPeerRequest::WaitScreenChange { .. } => Some("正在等待画面变化"),
        McpPeerRequest::ExecProcess { .. } => Some("正在执行命令"),
        McpPeerRequest::ClipboardGet | McpPeerRequest::ClipboardSet { .. } => Some("正在访问剪贴板"),
        McpPeerRequest::UiListWindows { .. }
        | McpPeerRequest::UiInspectTree { .. }
        | McpPeerRequest::UiFindElements { .. } => Some("正在识别界面控件"),
        McpPeerRequest::UiOcr { .. } => Some("正在识别界面文字"),
        McpPeerRequest::UiFocusWindow { .. } | McpPeerRequest::UiInvoke { .. } => {
            Some("正在操作窗口控件")
        }
        McpPeerRequest::FsReadText { .. }
        | McpPeerRequest::FsSearch { .. }
        | McpPeerRequest::FsStat { .. } => Some("正在读取文件"),
        McpPeerRequest::FsWriteText { .. } => Some("正在写入文件"),
        McpPeerRequest::SystemSnapshot { .. } => Some("正在采集系统状态"),
        McpPeerRequest::CreateEphemeralVirtualDisplay { .. }
        | McpPeerRequest::RemoveEphemeralVirtualDisplay { .. } => Some("正在调整虚拟显示器"),
    }
}

struct ActivityGuard {
    req_id: u64,
    active: Arc<Mutex<Vec<(u64, &'static str)>>>,
    lease: Lease,
}

impl ActivityGuard {
    fn enter(
        req_id: u64,
        label: Option<&'static str>,
        active: &Arc<Mutex<Vec<(u64, &'static str)>>>,
        lease: &Lease,
    ) -> Option<Self> {
        let text = label?;
        {
            let mut list = active.lock().unwrap_or_else(|e| e.into_inner());
            list.push((req_id, text));
        }
        lease.set_mcp_activity(Some(text.to_owned()));
        Some(Self {
            req_id,
            active: Arc::clone(active),
            lease: lease.clone(),
        })
    }
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        let next = {
            let mut list = self.active.lock().unwrap_or_else(|e| e.into_inner());
            list.retain(|(id, _)| *id != self.req_id);
            list.last().map(|(_, s)| (*s).to_owned())
        };
        self.lease.set_mcp_activity(next);
    }
}

async fn run_host_worker(
    channel: Arc<RTCDataChannel>,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    lease: Lease,
    connected: Arc<AtomicBool>,
    displays: Arc<DisplaySession>,
    cancel: CancellationToken,
) {
    let reassembler = Arc::new(Mutex::new(Reassembler::default()));
    let send_lock = Arc::new(tokio::sync::Mutex::new(()));
    let uia_cache = Arc::new(UiaCache::default());
    let user_proxy: Arc<tokio::sync::Mutex<Option<super::host_agent::UserProxy>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let active_activities: Arc<Mutex<Vec<(u64, &'static str)>>> =
        Arc::new(Mutex::new(Vec::new()));
    // Track ephemeral virtual displays created by this MCP session: screen_id -> identity.
    let ephemeral_displays: Arc<tokio::sync::Mutex<HashMap<i32, String>>> =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));

    loop {
        let raw = tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            msg = rx.recv() => match msg {
                Some(m) => m,
                None => break,
            }
        };

        let parsed = {
            let mut r = reassembler.lock().unwrap_or_else(|e| e.into_inner());
            r.push(&raw)
        };
        let Ok(Some((req_id, WireEnvelope::Request(request)))) = parsed else {
            continue;
        };

        let ch = Arc::clone(&channel);
        let sl = Arc::clone(&send_lock);
        let lease_c = lease.clone();
        let conn_c = Arc::clone(&connected);
        let disp_c = Arc::clone(&displays);
        let eph_c = Arc::clone(&ephemeral_displays);
        let uia_c = Arc::clone(&uia_cache);
        let proxy_c = Arc::clone(&user_proxy);
        let act_c = Arc::clone(&active_activities);
        let req_cancel = cancel.child_token();

        crate::spawn_boxed(async move {
            let _activity_guard =
                ActivityGuard::enter(req_id, activity_label(&request), &act_c, &lease_c);
            let resp = dispatch_request(
                request,
                &lease_c,
                &conn_c,
                &disp_c,
                &eph_c,
                &uia_c,
                &proxy_c,
                req_cancel,
            )
            .await;
            drop(_activity_guard);
            let _ = send_response(&ch, &sl, req_id, resp).await;
        });
    }

    // Session ended: clear MCP activity indicator, close user proxy, and auto-reclaim ephemeral virtual displays!
    lease.set_mcp_activity(None);
    if let Some(proxy) = user_proxy.lock().await.take() {
        let _ = crate::spawn_blocking_erased(move || proxy.close()).await;
    }
    let to_remove: Vec<String> = ephemeral_displays
        .lock()
        .await
        .drain()
        .map(|(_, identity)| identity)
        .collect();
    for identity in to_remove {
        tracing::info!(%identity, "auto-reclaiming MCP ephemeral virtual display on disconnect");
        if let Err(err) = displays.remove(identity).await {
            tracing::warn!(%err, "failed to auto-reclaim MCP ephemeral virtual display");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_request(
    request: McpPeerRequest,
    lease: &Lease,
    connected: &Arc<AtomicBool>,
    displays: &Arc<DisplaySession>,
    ephemeral_displays: &Arc<tokio::sync::Mutex<HashMap<i32, String>>>,
    uia_cache: &Arc<UiaCache>,
    user_proxy: &Arc<tokio::sync::Mutex<Option<super::host_agent::UserProxy>>>,
    cancel: CancellationToken,
) -> McpPeerResponse {
    if !lease.requested() || !connected.load(Ordering::Acquire) {
        return McpPeerResponse::Error {
            code: "SESSION_INACTIVE".into(),
            message: "被控会话未处于活动连接状态".into(),
        };
    }

    // When running inside the privileged SYSTEM resident service, check all authorization
    // boundaries here first, then delegate user-desktop / user-token operations to the
    // active logged-in user's `user_backend` (`Role::McpPeerExt`) so nothing accidentally
    // executes as SYSTEM or against a non-interactive desktop.
    if running_as_system() && is_user_session_request(&request) {
        if let Some(denied) = check_request_permission(&request, lease) {
            return denied;
        }
        let wp = lease.window_protection();
        let iwp = lease.input_window_protection();
        let res = match &request {
            McpPeerRequest::ExecProcess { timeout_secs, .. } => {
                let timeout = Duration::from_secs((*timeout_secs).clamp(1, 600) + 10);
                super::host_agent::call_dedicated(request, wp, iwp, timeout, cancel).await
            }
            McpPeerRequest::WaitScreenChange { timeout_ms, .. } => {
                let timeout = Duration::from_millis((*timeout_ms).clamp(200, 60_000) + 5_000);
                super::host_agent::call_dedicated(request, wp, iwp, timeout, cancel).await
            }
            _ => {
                super::host_agent::call_persistent(
                    Arc::clone(user_proxy),
                    request,
                    wp,
                    iwp,
                    Duration::from_secs(30),
                    cancel,
                )
                .await
            }
        };
        return match res {
            Ok(resp) => resp,
            Err(err) => err_resp("USER_BACKEND_FAILED", err),
        };
    }

    match request {
        McpPeerRequest::Hello { .. } => McpPeerResponse::HelloAck {
            capabilities: build_capabilities(lease),
        },
        McpPeerRequest::CaptureSnapshot { .. }
        | McpPeerRequest::WaitScreenChange { .. }
        | McpPeerRequest::ClipboardGet
        | McpPeerRequest::ClipboardSet { .. }
        | McpPeerRequest::UiListWindows { .. }
        | McpPeerRequest::UiFocusWindow { .. }
        | McpPeerRequest::UiInspectTree { .. }
        | McpPeerRequest::UiFindElements { .. }
        | McpPeerRequest::UiOcr { .. }
        | McpPeerRequest::UiInvoke { .. }
            if !interactive_desktop_available() =>
        {
            McpPeerResponse::Error {
                code: "NO_INTERACTIVE_DESKTOP".into(),
                message: "当前无可用交互式桌面会话，请回退到视频帧采集或官方剪贴板同步通道".into(),
            }
        }
        McpPeerRequest::CaptureSnapshot {
            screen_id,
            hwnd,
            region,
            max_width,
            format,
            quality,
            grid_overlay,
        } => {
            let policy = lease.window_protection();
            match super::host_capture::handle_snapshot(
                screen_id,
                hwnd,
                region,
                max_width,
                format,
                quality,
                grid_overlay,
                policy,
            )
            .await
            {
                Ok(snap) => McpPeerResponse::Snapshot(snap),
                Err(err) => err_resp("CAPTURE_FAILED", err),
            }
        }
        McpPeerRequest::WaitScreenChange {
            screen_id,
            region,
            threshold,
            timeout_ms,
            max_width,
            format,
            quality,
            grid_overlay,
        } => {
            let policy = lease.window_protection();
            match super::host_capture::handle_wait_screen_change(
                screen_id,
                region,
                threshold,
                timeout_ms,
                max_width,
                format,
                quality,
                grid_overlay,
                policy,
                cancel,
            )
            .await
            {
                Ok(snap) => McpPeerResponse::Snapshot(snap),
                Err(err) => err_resp("WAIT_CHANGE_FAILED", err),
            }
        }
        McpPeerRequest::ExecProcess {
            program,
            args,
            command,
            shell,
            cwd,
            env,
            timeout_secs,
            elevated,
            max_output_bytes,
        } => {
            let allowed = if lease.is_assistance() {
                lease.assist_temp_exec()
            } else {
                lease.terminal_access()
            };
            if !allowed {
                return McpPeerResponse::Error {
                    code: "PERMISSION_DENIED".into(),
                    message: if lease.is_assistance() {
                        "被协助方尚未开启本次临时诊断命令授权（可在被控端控制中心临时勾选开启）"
                            .into()
                    } else {
                        "被控端未开启「允许远程终端」".into()
                    },
                };
            }
            if elevated {
                return McpPeerResponse::Error {
                    code: "USE_CONPTY_ELEVATED".into(),
                    message: "提权命令请走标准远程终端（ConPTY elevated）通道".into(),
                };
            }
            match super::host_exec::handle_exec(
                program,
                args,
                command,
                shell,
                cwd,
                env,
                timeout_secs,
                max_output_bytes,
                cancel,
            )
            .await
            {
                Ok(res) => McpPeerResponse::Exec(res),
                Err(err) => err_resp("EXEC_FAILED", err),
            }
        }
        McpPeerRequest::ClipboardGet => {
            if !lease.clipboard_settings().enabled {
                return McpPeerResponse::Error {
                    code: "CLIPBOARD_DISABLED".into(),
                    message: "被控端已关闭剪贴板同步".into(),
                };
            }
            match super::host_clipboard::handle_clipboard_get(lease.window_protection()).await {
                Ok(text) => {
                    let length = text.chars().count();
                    McpPeerResponse::ClipboardText { text, length }
                }
                Err(err) => err_resp("CLIPBOARD_FAILED", err),
            }
        }
        McpPeerRequest::ClipboardSet { text } => {
            if !lease.clipboard_settings().enabled {
                return McpPeerResponse::Error {
                    code: "CLIPBOARD_DISABLED".into(),
                    message: "被控端已关闭剪贴板同步".into(),
                };
            }
            match super::host_clipboard::handle_clipboard_set(text, lease.window_protection()).await
            {
                Ok(length) => McpPeerResponse::Ok {
                    data: serde_json::json!({ "ok": true, "length": length }),
                },
                Err(err) => err_resp("CLIPBOARD_FAILED", err),
            }
        }
        McpPeerRequest::UiListWindows { include_minimized } => {
            match super::host_uia::handle_list_windows(include_minimized, lease.window_protection())
                .await
            {
                Ok((windows, foreground_hwnd)) => McpPeerResponse::Windows {
                    windows,
                    foreground_hwnd,
                },
                Err(err) => err_resp("UIA_FAILED", err),
            }
        }
        McpPeerRequest::UiFocusWindow { hwnd, action } => {
            let policy = lease.input_window_protection();
            match super::host_uia::handle_focus_window(hwnd, action, policy).await {
                Ok(data) => McpPeerResponse::Ok { data },
                Err(err) => err_resp("UIA_FAILED", err),
            }
        }
        McpPeerRequest::UiInspectTree {
            hwnd,
            max_depth,
            max_nodes,
        } => {
            match super::host_uia::handle_inspect_tree(
                hwnd,
                max_depth,
                max_nodes,
                lease.window_protection(),
                Arc::clone(uia_cache),
            )
            .await
            {
                Ok((hwnd, title, screen_id, node_count, truncated, root)) => {
                    McpPeerResponse::UiaTree {
                        hwnd,
                        title,
                        screen_id,
                        node_count,
                        truncated,
                        root,
                    }
                }
                Err(err) => err_resp("UIA_FAILED", err),
            }
        }
        McpPeerRequest::UiInvoke {
            element_id,
            action,
            value,
        } => {
            let policy = lease.input_window_protection();
            match super::host_uia::handle_invoke(
                element_id,
                action,
                value,
                policy,
                Arc::clone(uia_cache),
            )
            .await
            {
                Ok(data) => McpPeerResponse::Ok { data },
                Err(err) => err_resp("UIA_FAILED", err),
            }
        }
        McpPeerRequest::UiFindElements {
            hwnd,
            query,
            control_type,
            interactive_only,
            max_results,
        } => {
            match super::host_uia::handle_find_elements(
                hwnd,
                query,
                control_type,
                interactive_only,
                max_results,
                lease.window_protection(),
                Arc::clone(uia_cache),
            )
            .await
            {
                Ok((hwnd, title, screen_id, total_scanned, truncated, elements)) => {
                    McpPeerResponse::UiaElements {
                        hwnd,
                        title,
                        screen_id,
                        total_scanned,
                        truncated,
                        elements,
                    }
                }
                Err(err) => err_resp("UIA_FAILED", err),
            }
        }
        McpPeerRequest::UiOcr {
            hwnd,
            screen_id,
            region,
            query,
            language,
        } => {
            match super::host_ocr::handle_ocr(
                hwnd,
                screen_id,
                region,
                query,
                language,
                lease.window_protection(),
            )
            .await
            {
                Ok(res) => McpPeerResponse::Ocr(res),
                Err(err) => err_resp("OCR_FAILED", err),
            }
        }
        McpPeerRequest::FsReadText {
            path,
            start_line,
            max_lines,
            tail_lines,
            max_bytes,
        } => {
            if !file_rpc_allowed(lease) {
                return file_denied_resp(lease);
            }
            match super::host_fs::handle_read_text(
                path,
                start_line,
                max_lines,
                tail_lines,
                max_bytes,
            )
            .await
            {
                Ok(res) => McpPeerResponse::FileRead(res),
                Err(err) => err_resp("FS_FAILED", err),
            }
        }
        McpPeerRequest::FsWriteText {
            path,
            content,
            append,
            create_dirs,
        } => {
            if !file_rpc_allowed(lease) {
                return file_denied_resp(lease);
            }
            match super::host_fs::handle_write_text(path, content, append, create_dirs).await {
                Ok(data) => McpPeerResponse::Ok { data },
                Err(err) => err_resp("FS_FAILED", err),
            }
        }
        McpPeerRequest::FsSearch {
            root,
            name_pattern,
            content_regex,
            max_depth,
            max_results,
        } => {
            if !file_rpc_allowed(lease) {
                return file_denied_resp(lease);
            }
            match super::host_fs::handle_search(
                root.clone(),
                name_pattern,
                content_regex,
                max_depth,
                max_results,
            )
            .await
            {
                Ok((matches, truncated)) => McpPeerResponse::FileSearch {
                    root,
                    matches,
                    truncated,
                },
                Err(err) => err_resp("FS_FAILED", err),
            }
        }
        McpPeerRequest::FsStat {
            path,
            compute_sha256,
        } => {
            if !file_rpc_allowed(lease) {
                return file_denied_resp(lease);
            }
            match super::host_fs::handle_stat(path, compute_sha256).await {
                Ok(res) => McpPeerResponse::FileStat(res),
                Err(err) => err_resp("FS_FAILED", err),
            }
        }
        McpPeerRequest::SystemSnapshot {
            include_processes,
            include_ports,
        } => {
            match super::host_sysinfo::handle_system_snapshot(
                include_processes,
                include_ports,
                lease.clone(),
            )
            .await
            {
                Ok(data) => McpPeerResponse::Json { data },
                Err(err) => err_resp("SYSINFO_FAILED", err),
            }
        }
        McpPeerRequest::OpenuuycHostInfo => {
            match super::host_sysinfo::handle_openuuyc_info(lease.clone()).await {
                Ok(data) => McpPeerResponse::Json { data },
                Err(err) => err_resp("HOSTINFO_FAILED", err),
            }
        }
        McpPeerRequest::CreateEphemeralVirtualDisplay { width, height } => {
            if lease.is_assistance() {
                return McpPeerResponse::Error {
                    code: "PERMISSION_DENIED".into(),
                    message: "远程协助模式下不开放虚拟显示器创建".into(),
                };
            }
            let w = width.clamp(800, 3840);
            let h = height.clamp(600, 2160);
            match displays.create(vec![(w, h)]).await {
                Ok(screen) => {
                    if let Some(identity) = screen.identity.clone() {
                        ephemeral_displays.lock().await.insert(screen.id, identity);
                    }
                    McpPeerResponse::Ok {
                        data: serde_json::json!({
                            "screen_id": screen.id,
                            "label": screen.label(),
                            "width": screen.width,
                            "height": screen.height,
                            "ephemeral": true,
                            "auto_reclaim_on_disconnect": true,
                        }),
                    }
                }
                Err(err) => err_resp("VIRTUAL_DISPLAY_FAILED", err),
            }
        }
        McpPeerRequest::RemoveEphemeralVirtualDisplay { screen_id } => {
            let identity = ephemeral_displays.lock().await.remove(&screen_id);
            let Some(identity) = identity else {
                return McpPeerResponse::Error {
                    code: "NOT_FOUND".into(),
                    message: format!("未找到由当前 MCP 会话创建的临时虚拟屏 screen_id={screen_id}"),
                };
            };
            match displays.remove(identity).await {
                Ok(()) => McpPeerResponse::Ok {
                    data: serde_json::json!({
                        "removed": true,
                        "screen_id": screen_id,
                    }),
                },
                Err(err) => err_resp("VIRTUAL_DISPLAY_FAILED", err),
            }
        }
    }
}

fn file_rpc_allowed(lease: &Lease) -> bool {
    if lease.is_assistance() {
        lease.assist_temp_files()
    } else {
        lease.file_access()
    }
}

fn file_denied_resp(lease: &Lease) -> McpPeerResponse {
    McpPeerResponse::Error {
        code: "PERMISSION_DENIED".into(),
        message: if lease.is_assistance() {
            "被协助方尚未开启本次临时文件读写授权（可在被控端控制中心临时勾选开启）".into()
        } else {
            "被控端未开启「允许文件传输」".into()
        },
    }
}

fn is_user_session_request(req: &McpPeerRequest) -> bool {
    matches!(
        req,
        McpPeerRequest::CaptureSnapshot { .. }
            | McpPeerRequest::WaitScreenChange { .. }
            | McpPeerRequest::ExecProcess { .. }
            | McpPeerRequest::ClipboardGet
            | McpPeerRequest::ClipboardSet { .. }
            | McpPeerRequest::UiListWindows { .. }
            | McpPeerRequest::UiFocusWindow { .. }
            | McpPeerRequest::UiInspectTree { .. }
            | McpPeerRequest::UiFindElements { .. }
            | McpPeerRequest::UiOcr { .. }
            | McpPeerRequest::UiInvoke { .. }
            | McpPeerRequest::FsReadText { .. }
            | McpPeerRequest::FsWriteText { .. }
            | McpPeerRequest::FsSearch { .. }
            | McpPeerRequest::FsStat { .. }
    )
}

fn check_request_permission(req: &McpPeerRequest, lease: &Lease) -> Option<McpPeerResponse> {
    match req {
        McpPeerRequest::ExecProcess { elevated, .. } => {
            let allowed = if lease.is_assistance() {
                lease.assist_temp_exec()
            } else {
                lease.terminal_access()
            };
            if !allowed {
                return Some(McpPeerResponse::Error {
                    code: "PERMISSION_DENIED".into(),
                    message: if lease.is_assistance() {
                        "被协助方尚未开启本次临时诊断命令授权（可在被控端控制中心临时勾选开启）"
                            .into()
                    } else {
                        "被控端未开启「允许远程终端」".into()
                    },
                });
            }
            if *elevated {
                return Some(McpPeerResponse::Error {
                    code: "USE_CONPTY_ELEVATED".into(),
                    message: "提权命令请走标准远程终端（ConPTY elevated）通道".into(),
                });
            }
            None
        }
        McpPeerRequest::ClipboardGet | McpPeerRequest::ClipboardSet { .. } => {
            if !lease.clipboard_settings().enabled {
                return Some(McpPeerResponse::Error {
                    code: "CLIPBOARD_DISABLED".into(),
                    message: "被控端已关闭剪贴板同步".into(),
                });
            }
            None
        }
        McpPeerRequest::FsReadText { .. }
        | McpPeerRequest::FsWriteText { .. }
        | McpPeerRequest::FsSearch { .. }
        | McpPeerRequest::FsStat { .. } => {
            if !file_rpc_allowed(lease) {
                return Some(file_denied_resp(lease));
            }
            None
        }
        _ => None,
    }
}

fn err_resp(code: &str, err: anyhow::Error) -> McpPeerResponse {
    McpPeerResponse::Error {
        code: code.to_owned(),
        message: format!("{err:#}"),
    }
}

async fn send_response(
    channel: &Arc<RTCDataChannel>,
    send_lock: &Arc<tokio::sync::Mutex<()>>,
    req_id: u64,
    resp: McpPeerResponse,
) -> Result<()> {
    let frames = encode_chunks(req_id, &WireEnvelope::Response(resp))?;
    tokio::time::timeout(SEND_TIMEOUT, async {
        let _guard = send_lock.lock().await;
        for frame in frames {
            while channel.buffered_amount().await + frame.len() > BUFFER_LIMIT {
                if channel.ready_state() != RTCDataChannelState::Open {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            if channel.ready_state() != RTCDataChannelState::Open {
                return Ok(());
            }
            channel.send(&Bytes::from(frame)).await?;
        }
        Ok(())
    })
    .await??;
    Ok(())
}
