//! Persistent multi-session terminal registry with `vt100` screen replay.
//!
//! Sessions live in a process-global `Store` (inside the GUI process in portable
//! mode, or inside `user_backend` in installed SYSTEM service mode) so detached
//! or disconnected terminals keep running and seamlessly replay their screen
//! state when reattached.

use super::conpty::{ConPtyProcess, discover_shells};
use crate::features::terminal::protocol::{
    DEFAULT_COLS, DEFAULT_ROWS, MAX_SESSIONS, NativeSessionMeta, SessionSummary, ShellOption,
    clamp_grid, normalize_session_name,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use tokio::sync::mpsc;

const REPLAY_SCROLLBACK: usize = 2000;
const RAW_HISTORY_CAP: usize = 512 * 1024;

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).expect("non-zero u16")
}

pub(crate) mod b64_bytes {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(crate) fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(d)?;
        STANDARD.decode(encoded).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum StoreEvent {
    Stdout {
        session_id: u32,
        #[serde(with = "b64_bytes")]
        data: Vec<u8>,
    },
    Exit {
        session_id: u32,
        exit_code: i32,
    },
    SessionsChanged,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct OpenResult {
    pub session_id: u32,
    pub code: i32,
    pub message: String,
    #[serde(with = "b64_bytes")]
    pub replay: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CodeResult {
    pub code: i32,
    pub message: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionState {
    Running,
    Exited(i32),
}

struct SessionEntry {
    id: u32,
    name: String,
    shell: String,
    shell_display: String,
    title: Option<String>,
    created_at_ms: i64,
    last_active_ms: i64,
    state: SessionState,
    cols: u16,
    rows: u16,
    parser: vt100::Parser,
    raw_history: VecDeque<u8>,
    history_wrapped: bool,
    attached_client: Option<u64>,
    pty_gen: u64,
    spawning: bool,
    pty: Option<Arc<ConPtyProcess>>,
}

impl SessionEntry {
    fn summary(&self) -> SessionSummary {
        SessionSummary {
            session_id: self.id,
            name: self.name.clone(),
            state: match self.state {
                SessionState::Running => "running".to_owned(),
                SessionState::Exited(_) => "exited".to_owned(),
            },
            shell: self.shell.clone(),
            last_active_ms: self.last_active_ms,
            created_at_ms: self.created_at_ms,
        }
    }

    fn native_meta(&self) -> NativeSessionMeta {
        NativeSessionMeta {
            session_id: self.id,
            title: self.title.clone(),
            shell_label: (!self.shell_display.is_empty()).then(|| self.shell_display.clone()),
            exit_code: match self.state {
                SessionState::Running => None,
                SessionState::Exited(code) => Some(code),
            },
        }
    }

    fn push_history(&mut self, chunk: &[u8]) {
        if chunk.len() >= RAW_HISTORY_CAP {
            self.raw_history.clear();
            self.raw_history
                .extend(&chunk[chunk.len() - RAW_HISTORY_CAP..]);
            self.history_wrapped = true;
            return;
        }
        let excess = (self.raw_history.len() + chunk.len()).saturating_sub(RAW_HISTORY_CAP);
        if excess > 0 {
            self.raw_history.drain(..excess);
            self.history_wrapped = true;
        }
        self.raw_history.extend(chunk);
    }

    fn build_native_replay(&self) -> Vec<u8> {
        if self.raw_history.is_empty() {
            return Vec::new();
        }
        let mut raw = Vec::with_capacity(self.raw_history.len() + 16);
        // Reset attributes/cursor cleanly before replaying full history stream.
        raw.extend_from_slice(b"\x1b[!p\x1b[2J\x1b[H");
        let (a, b) = self.raw_history.as_slices();
        let mut combined = Vec::with_capacity(a.len() + b.len());
        combined.extend_from_slice(a);
        combined.extend_from_slice(b);
        let start = if self.history_wrapped {
            combined
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(0, |pos| pos + 1)
        } else {
            0
        };
        raw.extend_from_slice(&combined[start..]);
        raw
    }
}

struct Inner {
    sessions: BTreeMap<u32, SessionEntry>,
    clients: HashMap<u64, mpsc::UnboundedSender<StoreEvent>>,
    next_id: u32,
    next_pty_gen: u64,
}

pub(crate) struct Store {
    inner: Arc<Mutex<Inner>>,
    next_client: AtomicU64,
}

impl Drop for Store {
    fn drop(&mut self) {
        self.kill_all();
    }
}

impl Store {
    pub(crate) fn global() -> &'static Self {
        static STORE: OnceLock<Store> = OnceLock::new();
        STORE.get_or_init(Store::new)
    }

    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                sessions: BTreeMap::new(),
                clients: HashMap::new(),
                next_id: 1,
                next_pty_gen: 1,
            })),
            next_client: AtomicU64::new(1),
        }
    }

    pub(crate) fn register_client(&self) -> (u64, mpsc::UnboundedReceiver<StoreEvent>) {
        let client_id = self.next_client.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.clients.insert(client_id, tx);
        (client_id, rx)
    }

    pub(crate) fn unregister_client(&self, client_id: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.clients.remove(&client_id);
        for entry in inner.sessions.values_mut() {
            if entry.attached_client == Some(client_id) {
                entry.attached_client = None;
            }
        }
    }

    pub(crate) fn list_sessions(&self) -> Vec<SessionSummary> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.sessions.values().map(SessionEntry::summary).collect()
    }

    pub(crate) fn list_native_meta(&self) -> Vec<NativeSessionMeta> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .sessions
            .values()
            .map(SessionEntry::native_meta)
            .collect()
    }

    pub(crate) fn available_shells(&self) -> Vec<ShellOption> {
        discover_shells()
    }

    pub(crate) fn open(
        &self,
        client_id: u64,
        requested_session_id: u32,
        cols: u16,
        rows: u16,
        shell: &str,
        requested_name: &str,
        native_replay: bool,
    ) -> OpenResult {
        let (cols, rows) = clamp_grid(
            if cols == 0 { DEFAULT_COLS } else { cols },
            if rows == 0 { DEFAULT_ROWS } else { rows },
        );
        let now_ms = chrono::Utc::now().timestamp_millis();

        if requested_session_id > 0 {
            // Attach to an existing running session, or recreate if exited.
            let recreate_info: Option<(String, u64)> = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = inner.sessions.get_mut(&requested_session_id) else {
                    return OpenResult {
                        session_id: requested_session_id,
                        code: 404,
                        message: "session_not_found".to_owned(),
                        replay: Vec::new(),
                    };
                };
                if entry.spawning {
                    return OpenResult {
                        session_id: requested_session_id,
                        code: 409,
                        message: "session_busy".to_owned(),
                        replay: Vec::new(),
                    };
                }
                match entry.state {
                    SessionState::Running => {
                        entry.attached_client = Some(client_id);
                        entry.last_active_ms = now_ms;
                        if entry.cols != cols || entry.rows != rows {
                            entry.cols = cols;
                            entry.rows = rows;
                            entry.parser.screen_mut().set_size(nz(rows), nz(cols));
                            if let Some(pty) = &entry.pty {
                                let _ = pty.resize(cols, rows);
                            }
                        }
                        let replay = if native_replay {
                            entry.build_native_replay()
                        } else {
                            entry.parser.screen().state_formatted().into_bytes()
                        };
                        return OpenResult {
                            session_id: entry.id,
                            code: 0,
                            message: "ok".to_owned(),
                            replay,
                        };
                    }
                    SessionState::Exited(_) => {
                        let sh = if shell.trim().is_empty() {
                            entry.shell.clone()
                        } else {
                            shell.to_owned()
                        };
                        entry.spawning = true;
                        let pty_gen = inner.next_pty_gen;
                        inner.next_pty_gen = inner.next_pty_gen.wrapping_add(1).max(1);
                        if let Some(entry) = inner.sessions.get_mut(&requested_session_id) {
                            entry.pty_gen = pty_gen;
                        }
                        Some((sh, pty_gen))
                    }
                }
            };

            if let Some((sh, pty_gen)) = recreate_info {
                let pty = match spawn_pty_for(&self.inner, requested_session_id, pty_gen, &sh, cols, rows) {
                    Ok(pty) => pty,
                    Err(error) => {
                        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(entry) = inner.sessions.get_mut(&requested_session_id) {
                            if entry.pty_gen == pty_gen {
                                entry.spawning = false;
                            }
                        }
                        return OpenResult {
                            session_id: requested_session_id,
                            code: 500,
                            message: format!("spawn_failed: {error:#}"),
                            replay: Vec::new(),
                        };
                    }
                };
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = inner.sessions.get_mut(&requested_session_id) else {
                    drop(inner);
                    pty.kill();
                    return OpenResult {
                        session_id: requested_session_id,
                        code: 404,
                        message: "session_not_found".to_owned(),
                        replay: Vec::new(),
                    };
                };
                if entry.pty_gen != pty_gen {
                    drop(inner);
                    pty.kill();
                    return OpenResult {
                        session_id: requested_session_id,
                        code: 409,
                        message: "session_replaced".to_owned(),
                        replay: Vec::new(),
                    };
                }
                entry.spawning = false;
                entry.shell = pty.shell_label().to_owned();
                entry.shell_display = pty.shell_display().to_owned();
                entry.title = None;
                entry.state = SessionState::Running;
                entry.cols = cols;
                entry.rows = rows;
                entry.last_active_ms = now_ms;
                entry.parser = vt100::Parser::new(nz(rows), nz(cols), REPLAY_SCROLLBACK);
                entry.raw_history.clear();
                entry.history_wrapped = false;
                entry.attached_client = Some(client_id);
                entry.pty = Some(pty);
                broadcast_changed(&mut inner);
                return OpenResult {
                    session_id: requested_session_id,
                    code: 0,
                    message: "ok".to_owned(),
                    replay: Vec::new(),
                };
            }
        }

        // Create a brand-new session.
        let (session_id, display_name, pty_gen) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.sessions.len() >= MAX_SESSIONS {
                return OpenResult {
                    session_id: 0,
                    code: 410,
                    message: "terminal_session_limit_reached".to_owned(),
                    replay: Vec::new(),
                };
            }
            let normalized = if requested_name.trim().is_empty() {
                None
            } else {
                match normalize_session_name(requested_name) {
                    Ok(n) => Some(n),
                    Err(_) => {
                        return OpenResult {
                            session_id: 0,
                            code: 400,
                            message: "invalid_session_name".to_owned(),
                            replay: Vec::new(),
                        };
                    }
                }
            };
            if let Some(ref norm) = normalized
                && inner
                    .sessions
                    .values()
                    .any(|s| s.name.eq_ignore_ascii_case(norm))
            {
                return OpenResult {
                    session_id: 0,
                    code: 409,
                    message: "session_name_conflict".to_owned(),
                    replay: Vec::new(),
                };
            }
            let Some(id) = allocate_id(&mut inner) else {
                return OpenResult {
                    session_id: 0,
                    code: 410,
                    message: "terminal_session_limit_reached".to_owned(),
                    replay: Vec::new(),
                };
            };
            let pty_gen = inner.next_pty_gen;
            inner.next_pty_gen = inner.next_pty_gen.wrapping_add(1).max(1);
            let name = match normalized {
                Some(norm) => norm,
                None => unique_default_name(&inner.sessions, id),
            };
            // Reserve slot immediately so concurrent opens cannot collide on id or name.
            inner.sessions.insert(
                id,
                SessionEntry {
                    id,
                    name: name.clone(),
                    shell: shell.to_owned(),
                    shell_display: String::new(),
                    title: None,
                    created_at_ms: now_ms,
                    last_active_ms: now_ms,
                    state: SessionState::Running,
                    cols,
                    rows,
                    parser: vt100::Parser::new(nz(rows), nz(cols), REPLAY_SCROLLBACK),
                    raw_history: VecDeque::new(),
                    history_wrapped: false,
                    attached_client: Some(client_id),
                    pty_gen,
                    spawning: true,
                    pty: None,
                },
            );
            (id, name, pty_gen)
        };

        let pty = match spawn_pty_for(&self.inner, session_id, pty_gen, shell, cols, rows) {
            Ok(pty) => pty,
            Err(error) => {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.sessions.remove(&session_id);
                return OpenResult {
                    session_id: 0,
                    code: 500,
                    message: format!("spawn_failed: {error:#}"),
                    replay: Vec::new(),
                };
            }
        };

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = inner.sessions.get_mut(&session_id) else {
            // Session was killed while spawn was in flight.
            drop(inner);
            pty.kill();
            return OpenResult {
                session_id: 0,
                code: 404,
                message: "session_not_found".to_owned(),
                replay: Vec::new(),
            };
        };
        entry.spawning = false;
        entry.name = display_name;
        entry.shell = pty.shell_label().to_owned();
        entry.shell_display = pty.shell_display().to_owned();
        entry.pty = Some(pty);
        broadcast_changed(&mut inner);

        OpenResult {
            session_id,
            code: 0,
            message: "ok".to_owned(),
            replay: Vec::new(),
        }
    }

    pub(crate) fn stdin(&self, session_id: u32, data: &[u8]) -> Result<(), (i32, String)> {
        let pty = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = inner.sessions.get_mut(&session_id) else {
                return Err((1001, "session_not_found".to_owned()));
            };
            entry.last_active_ms = chrono::Utc::now().timestamp_millis();
            entry.pty.clone()
        };
        let Some(pty) = pty else {
            return Err((1001, "session_not_running".to_owned()));
        };
        pty.write(data).map_err(|e| (1004, format!("{e:#}")))
    }

    pub(crate) fn resize(&self, session_id: u32, cols: u16, rows: u16) -> Result<(), (i32, String)> {
        let (cols, rows) = clamp_grid(cols, rows);
        let pty = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = inner.sessions.get_mut(&session_id) else {
                return Err((1001, "session_not_found".to_owned()));
            };
            entry.cols = cols;
            entry.rows = rows;
            entry.parser.screen_mut().set_size(nz(rows), nz(cols));
            entry.last_active_ms = chrono::Utc::now().timestamp_millis();
            entry.pty.clone()
        };
        if let Some(pty) = pty {
            pty.resize(cols, rows).map_err(|e| (1002, format!("{e:#}")))?;
        }
        Ok(())
    }

    pub(crate) fn signal(&self, session_id: u32, sig: &str) -> Result<(), (i32, String)> {
        let pty = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = inner.sessions.get_mut(&session_id) else {
                return Err((1001, "session_not_found".to_owned()));
            };
            entry.last_active_ms = chrono::Utc::now().timestamp_millis();
            entry.pty.clone()
        };
        let Some(pty) = pty else {
            return Err((1001, "session_not_running".to_owned()));
        };
        pty.send_signal(sig).map_err(|e| (1003, format!("{e:#}")))
    }

    pub(crate) fn detach(&self, client_id: u64, session_id: u32) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if session_id == 0 {
            for entry in inner.sessions.values_mut() {
                if entry.attached_client == Some(client_id) {
                    entry.attached_client = None;
                }
            }
        } else if let Some(entry) = inner.sessions.get_mut(&session_id) {
            if entry.attached_client == Some(client_id) {
                entry.attached_client = None;
            }
        }
    }

    pub(crate) fn close_session(&self, session_id: u32) -> Result<(), (i32, String)> {
        let pty = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = inner.sessions.remove(&session_id) else {
                return Err((1001, "session_not_found".to_owned()));
            };
            broadcast_changed(&mut inner);
            entry.pty
        };
        if let Some(pty) = pty {
            pty.kill();
        }
        Ok(())
    }

    pub(crate) fn kill_session(&self, session_id: u32) -> CodeResult {
        if session_id == 0 {
            return CodeResult {
                code: 400,
                message: "invalid_session_id".to_owned(),
            };
        }
        let pty = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = inner.sessions.remove(&session_id) else {
                return CodeResult {
                    code: 404,
                    message: "session_not_found".to_owned(),
                };
            };
            broadcast_changed(&mut inner);
            entry.pty
        };
        if let Some(pty) = pty {
            pty.kill();
        }
        CodeResult {
            code: 0,
            message: "ok".to_owned(),
        }
    }

    pub(crate) fn rename_session(&self, session_id: u32, raw_name: &str) -> CodeResult {
        if session_id == 0 {
            return CodeResult {
                code: 1,
                message: "invalid_rename_request".to_owned(),
            };
        }
        let Ok(name) = normalize_session_name(raw_name) else {
            return CodeResult {
                code: 1,
                message: "invalid_rename_request".to_owned(),
            };
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(current_state) = inner.sessions.get(&session_id).map(|s| s.state) else {
            return CodeResult {
                code: 2,
                message: "session_not_found".to_owned(),
            };
        };
        if matches!(current_state, SessionState::Exited(_)) {
            return CodeResult {
                code: 4,
                message: "session_ended".to_owned(),
            };
        }
        let conflict = inner
            .sessions
            .values()
            .any(|s| s.id != session_id && s.name.eq_ignore_ascii_case(&name));
        if conflict {
            return CodeResult {
                code: 3,
                message: "session_name_conflict".to_owned(),
            };
        }
        if let Some(entry) = inner.sessions.get_mut(&session_id) {
            entry.name = name;
            entry.last_active_ms = chrono::Utc::now().timestamp_millis();
        }
        broadcast_changed(&mut inner);
        CodeResult {
            code: 0,
            message: "ok".to_owned(),
        }
    }

    pub(crate) fn kill_all(&self) {
        let ptys: Vec<Arc<ConPtyProcess>> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for (_, entry) in std::mem::take(&mut inner.sessions) {
                if let Some(pty) = entry.pty {
                    out.push(pty);
                }
            }
            out
        };
        for pty in ptys {
            pty.kill();
        }
    }
}

fn spawn_pty_for(
    inner: &Arc<Mutex<Inner>>,
    session_id: u32,
    pty_gen: u64,
    shell: &str,
    cols: u16,
    rows: u16,
) -> anyhow::Result<Arc<ConPtyProcess>> {
    let weak_out: Weak<Mutex<Inner>> = Arc::downgrade(inner);
    let weak_exit: Weak<Mutex<Inner>> = Arc::downgrade(inner);
    ConPtyProcess::spawn(
        shell,
        cols,
        rows,
        move |chunk| {
            if let Some(shared) = weak_out.upgrade() {
                handle_output(&shared, session_id, pty_gen, chunk);
            }
        },
        move |exit_code| {
            if let Some(shared) = weak_exit.upgrade() {
                handle_exit(&shared, session_id, pty_gen, exit_code);
            }
        },
    )
}

fn handle_output(shared: &Mutex<Inner>, session_id: u32, pty_gen: u64, chunk: Vec<u8>) {
    if chunk.is_empty() {
        return;
    }
    let mut inner = shared.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = inner.sessions.get_mut(&session_id) else {
        return;
    };
    if entry.pty_gen != pty_gen {
        return;
    }
    entry.parser.process(&chunk);
    entry.push_history(&chunk);
    let title_changed = if let Some(new_title) = extract_latest_osc_title(&chunk) {
        if entry.title.as_deref() != Some(new_title.as_str()) {
            entry.title = Some(new_title);
            true
        } else {
            false
        }
    } else {
        false
    };
    entry.last_active_ms = chrono::Utc::now().timestamp_millis();
    if let Some(client_id) = entry.attached_client {
        if let Some(tx) = inner.clients.get(&client_id) {
            let _ = tx.send(StoreEvent::Stdout {
                session_id,
                data: chunk,
            });
        }
    }
    if title_changed {
        broadcast_changed(&mut inner);
    }
}

fn handle_exit(shared: &Mutex<Inner>, session_id: u32, pty_gen: u64, exit_code: i32) {
    let mut inner = shared.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = inner.sessions.get_mut(&session_id) else {
        return;
    };
    if entry.pty_gen != pty_gen || matches!(entry.state, SessionState::Exited(_)) {
        return;
    }
    entry.state = SessionState::Exited(exit_code);
    entry.spawning = false;
    entry.pty = None;
    entry.last_active_ms = chrono::Utc::now().timestamp_millis();
    let attached = entry.attached_client;
    if let Some(client_id) = attached {
        if let Some(tx) = inner.clients.get(&client_id) {
            let _ = tx.send(StoreEvent::Exit {
                session_id,
                exit_code,
            });
        }
    }
    broadcast_changed(&mut inner);
}

fn extract_latest_osc_title(chunk: &[u8]) -> Option<String> {
    let mut i = 0;
    let mut latest: Option<String> = None;
    while i + 4 <= chunk.len() {
        if chunk[i] == 0x1B
            && chunk[i + 1] == b']'
            && matches!(chunk[i + 2], b'0' | b'2')
            && chunk[i + 3] == b';'
        {
            let start = i + 4;
            let mut end = start;
            while end < chunk.len() {
                if chunk[end] == 0x07 {
                    break;
                }
                if chunk[end] == 0x1B && end + 1 < chunk.len() && chunk[end + 1] == b'\\' {
                    break;
                }
                end += 1;
            }
            if end < chunk.len() && end > start {
                let raw = String::from_utf8_lossy(&chunk[start..end]);
                let trimmed = raw.trim();
                if !trimmed.is_empty() && trimmed.chars().count() <= 128 {
                    latest = Some(trimmed.to_owned());
                }
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    latest
}

fn allocate_id(inner: &mut Inner) -> Option<u32> {
    for _ in 0..=MAX_SESSIONS {
        let id = inner.next_id;
        inner.next_id = if id >= u32::MAX - 1 { 1 } else { id + 1 };
        if id > 0 && !inner.sessions.contains_key(&id) {
            return Some(id);
        }
    }
    None
}

fn unique_default_name(sessions: &BTreeMap<u32, SessionEntry>, id: u32) -> String {
    let mut candidate = format!("终端 {id}");
    let mut suffix = 2u32;
    while sessions
        .values()
        .any(|s| s.name.eq_ignore_ascii_case(&candidate))
    {
        candidate = format!("终端 {id}-{suffix}");
        suffix += 1;
    }
    candidate
}

fn broadcast_changed(inner: &mut Inner) {
    inner
        .clients
        .retain(|_, tx| tx.send(StoreEvent::SessionsChanged).is_ok());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn store_detach_and_reattach_replays_screen() {
        let store = Store::new();
        let (c1, mut rx1) = store.register_client();
        let opened = store.open(c1, 0, 100, 30, "cmd", "replay-test", false);
        assert_eq!(opened.code, 0);
        let sid = opened.session_id;
        assert!(sid > 0);

        store
            .stdin(sid, b"echo REATTACH_MARKER_9911\r\n")
            .expect("stdin");

        let deadline = Instant::now() + Duration::from_secs(8);
        let mut saw = false;
        while Instant::now() < deadline {
            if let Ok(StoreEvent::Stdout { data, .. }) = rx1.try_recv() {
                if String::from_utf8_lossy(&data).contains("REATTACH_MARKER_9911") {
                    saw = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(saw, "expected stdout marker");

        // Detach c1 and attach c2: replay must contain our marker.
        store.detach(c1, sid);
        let (c2, _rx2) = store.register_client();
        let reattached = store.open(c2, sid, 100, 30, "", "", true);
        assert_eq!(reattached.code, 0);
        let replay_text = String::from_utf8_lossy(&reattached.replay);
        assert!(
            replay_text.contains("REATTACH_MARKER_9911"),
            "replay missing marker: {replay_text:?}"
        );

        let renamed = store.rename_session(sid, "renamed-shell");
        assert_eq!(renamed.code, 0);
        assert_eq!(store.list_sessions()[0].name, "renamed-shell");

        let killed = store.kill_session(sid);
        assert_eq!(killed.code, 0);
        assert!(store.list_sessions().is_empty());
        store.unregister_client(c1);
        store.unregister_client(c2);
    }
}
