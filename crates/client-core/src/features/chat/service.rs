//! Chat requests, presence and message history. A frontend provides the
//! display and local storage hooks used by the signed-in account.
use super::cache::Cache;
use super::state::{Answer, ChatState, Connection, Entry, Notice};
use crate::account::client::AccountClient;
use crate::session::controller::connection::{ConnectionPeer, ServiceClient};
use anyhow::{Context, Result};
use farwing_net::chat::Ended;
use farwing_protocol::chat::{
    Attachment, AttachmentUpload, Dm, GroupState, Id, MediaToken, Message, MessagePage, Prefs,
    Status,
};
use farwing_protocol::realtime::Envelope;
use reqwest::Method;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

mod actions;
pub use actions::{GroupList, Search, SearchScope, invite_code, invite_link};

pub trait Frontend: Send + Sync + Sized + 'static {
    type Client: ServiceClient;
    type Image: Clone + Send + 'static;

    fn repaint(&self);
    fn cache(&self, _server: &str, _user: &str) -> Option<Cache> {
        None
    }
    fn destination(&self, name: &str) -> PathBuf;
    fn image(
        &self,
        key: &ImageKey,
        bytes: Vec<u8>,
    ) -> impl Future<Output = Option<Self::Image>> + Send;

    /// Voice observes pushes before the public chat snapshot changes.
    fn voice_push(&self, _chat: &ChatService<Self>, _kind: &str, _data: &Value) {}
    fn stopped(&self, _chat: &ChatService<Self>) {}
}

const PAGE: u32 = 50;
const IDLE_AFTER: Duration = Duration::from_secs(10 * 60);
const TYPING_EVERY: Duration = Duration::from_secs(4);
/// Largest image fetched for showing (thumbnails, avatars, full images).
const MAX_IMAGE: usize = 32 * 1024 * 1024;

pub(super) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// A file being attached in the composer.
#[derive(Clone, Debug)]
pub struct Upload {
    pub key: u64,
    pub name: String,
    pub done: Option<Attachment>,
    pub error: Option<String>,
}

/// An image to show.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ImageKey {
    Emoji(String),
    Avatar(String, String),
    Icon(Id, String),
    Thumb { channel: Id, attachment: Id },
    Full(Id, String),
}

impl ImageKey {
    fn path(&self, token: Option<&str>) -> Option<String> {
        if let Self::Emoji(key) = self {
            // The picker index supplies the key used for the on-disk filename.
            return key
                .split('-')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| format!("/emoji/{key}.png"));
        }
        let token = urlencode(token?);
        Some(match self {
            Self::Avatar(user, v) => format!("/media/avatars/{user}?v={v}&t={token}"),
            Self::Icon(group, v) => format!("/media/icons/{group}?v={v}&t={token}"),
            Self::Thumb { attachment, .. } => format!("/media/thumbs/{attachment}?t={token}"),
            Self::Full(id, name) => {
                format!("/media/attachments/{id}/{}?t={token}", urlencode(name))
            }
            Self::Emoji(_) => unreachable!(),
        })
    }
}

enum Slot<I> {
    WaitingForToken,
    Loading,
    Ready(I),
    Failed,
}

pub(super) struct Inner<B: Frontend> {
    pub(super) state: Mutex<Arc<ChatState>>,
    pub(super) client: Arc<B::Client>,
    pub(super) runtime: tokio::runtime::Handle,
    pub(super) frontend: B,
    pub(super) stop: CancellationToken,
    take_over: Notify,
    pub(super) outgoing: mpsc::UnboundedSender<Envelope>,
    cache: Mutex<Option<Cache>>,
    images: Mutex<HashMap<ImageKey, Slot<B::Image>>>,
    notices: Mutex<Vec<Notice>>,
    uploads: Mutex<HashMap<Id, Vec<Upload>>>,
    hidden: AtomicBool,
    idle: AtomicBool,
    last_input: Mutex<Instant>,
    typing_sent: Mutex<HashMap<Id, Instant>>,
    /// Groups whose member list is on its way (pages ask every frame).
    members_loading: Mutex<std::collections::HashSet<Id>>,
    counter: AtomicU64,
}

pub struct ChatService<B: Frontend> {
    pub(super) inner: Arc<Inner<B>>,
}

impl<B: Frontend> Clone for ChatService<B> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<B: Frontend> ChatService<B> {
    pub fn start(client: Arc<B::Client>, runtime: tokio::runtime::Handle, frontend: B) -> Self {
        let (outgoing, rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            state: Mutex::new(Arc::new(ChatState::default())),
            client,
            runtime: runtime.clone(),
            frontend,
            stop: CancellationToken::new(),
            take_over: Notify::new(),
            outgoing,
            cache: Mutex::new(None),
            images: Mutex::new(HashMap::new()),
            notices: Mutex::new(Vec::new()),
            uploads: Mutex::new(HashMap::new()),
            hidden: AtomicBool::new(false),
            idle: AtomicBool::new(false),
            last_input: Mutex::new(Instant::now()),
            typing_sent: Mutex::new(HashMap::new()),
            members_loading: Mutex::new(std::collections::HashSet::new()),
            counter: AtomicU64::new(1),
        });
        // Opening the local keyring can prompt for an unlock. Neither the window
        // loop nor the chat connection should wait for an optional cache.
        if let Some(server) = inner.client.account().server_config() {
            let server = server.url("/");
            let inner = Arc::clone(&inner);
            runtime.spawn_blocking(move || {
                let cache = inner.frontend.cache(&server, inner.client.account().user_id());
                let mut slot = lock(&inner.cache);
                if !inner.stop.is_cancelled() {
                    *slot = cache;
                }
            });
        }
        runtime.spawn(run(Arc::clone(&inner), rx));
        runtime.spawn(tick(Arc::clone(&inner)));
        runtime.spawn({
            let inner = Arc::clone(&inner);
            async move {
                if let Ok(bytes) = inner
                    .client
                    .account()
                    .media_get("/emoji/index.json", 4 << 20)
                    .await
                    && let Ok(list) = serde_json::from_slice::<Vec<super::emoji::Entry>>(&bytes)
                {
                    update(&inner, |s| s.emoji = Arc::new(list));
                }
            }
        });
        Self { inner }
    }

    pub fn frontend(&self) -> &B {
        &self.inner.frontend
    }
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.inner.runtime
    }
    pub fn is_stopped(&self) -> bool {
        self.inner.stop.is_cancelled()
    }
    pub fn stop(&self) {
        self.inner.stop.cancel();
        // Wait for an in-flight write and prevent late replies from refilling a cleared cache.
        lock(&self.inner.cache).take();
        self.inner.frontend.stopped(self);
    }

    /// The server's address (invite links).
    pub fn server_base(&self) -> String {
        self.inner
            .client
            .account()
            .server_config()
            .map(|s| s.url("/").trim_end_matches('/').to_owned())
            .unwrap_or_default()
    }

    /// The state as of now (cheap: shared until it changes).
    pub fn view(&self) -> Arc<ChatState> {
        Arc::clone(&lock(&self.inner.state))
    }

    pub fn take_notices(&self) -> Vec<Notice> {
        std::mem::take(&mut *lock(&self.inner.notices))
    }

    pub fn take_errors(&self) -> Vec<String> {
        let mut out = Vec::new();
        update(&self.inner, |s| out = std::mem::take(&mut s.errors));
        out
    }

    pub fn uploads(&self, channel: Id) -> Vec<Upload> {
        lock(&self.inner.uploads)
            .get(&channel)
            .cloned()
            .unwrap_or_default()
    }

    pub fn remove_upload(&self, channel: Id, key: u64) {
        if let Some(list) = lock(&self.inner.uploads).get_mut(&channel) {
            list.retain(|u| u.key != key);
        }
    }

    /// The window is minimized or behind others (notifications then show
    /// for the open channel too).
    pub fn set_hidden(&self, hidden: bool) {
        self.inner.hidden.store(hidden, Ordering::Relaxed);
    }

    /// The user did something: not idle.
    pub fn activity(&self) {
        *lock(&self.inner.last_input) = Instant::now();
        if self.inner.idle.swap(false, Ordering::Relaxed) {
            let _ = self
                .inner
                .outgoing
                .send(Envelope::new("chat.idle", json!({"idle": false})));
        }
    }

    pub fn take_over(&self) {
        self.inner.take_over.notify_one();
    }

    pub fn set_focus(&self, channel: Option<Id>) {
        if self.view().focus != channel {
            update(&self.inner, |s| s.focus = channel);
        }
    }

    pub fn jump(&self, channel: Id, message: Id) {
        update(&self.inner, |s| {
            s.jump = Some((channel, message, Instant::now()))
        });
        self.load_around(channel, message);
    }

    fn spawn<F>(&self, f: impl FnOnce(Arc<Inner<B>>) -> F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.inner.runtime.spawn(f(Arc::clone(&self.inner)));
    }

    // -------------------------------------------------------------- messages

    pub fn load_latest(&self, channel: Id) {
        let view = self.view();
        if view.messages.get(&channel).is_some_and(|b| b.loading) {
            return;
        }
        let cached = if view.messages.contains_key(&channel) {
            None
        } else {
            lock(&self.inner.cache).as_ref().and_then(|c| c.load(channel))
        };
        update(&self.inner, |s| {
            let b = s.messages.entry(channel).or_default();
            if let Some(list) = cached {
                b.list = list.into_iter().map(entry).collect();
                b.cached = true;
            }
            b.loading = true;
        });
        self.spawn(move |inner| async move {
            let path = format!("/api/v2/chat/channels/{channel}/messages?limit={PAGE}");
            match get::<MessagePage, _>(&inner, &path).await {
                Ok(page) => {
                    let full = page.messages.len() == PAGE as usize;
                    update(&inner, |s| {
                        let b = s.messages.entry(channel).or_default();
                        let pending: Vec<Entry> = b
                            .list
                            .drain(..)
                            .filter(|e| e.sending || e.failed.is_some())
                            .collect();
                        b.list = page.messages.into_iter().map(entry).collect();
                        b.list.extend(pending);
                        b.older = full;
                        b.newer = false;
                        b.loading = false;
                        b.cached = false;
                        s.changed_history = Some(channel);
                    });
                }
                Err(e) => update(&inner, |s| {
                    if let Some(b) = s.messages.get_mut(&channel) {
                        b.loading = false;
                    }
                    s.errors.push(e);
                }),
            }
        });
    }

    pub fn load_older(&self, channel: Id) {
        let view = self.view();
        let Some(b) = view.messages.get(&channel) else {
            return;
        };
        let Some(first) = b.list.iter().find(|e| !e.sending).map(|e| e.message.id) else {
            return;
        };
        if b.loading || !b.older || b.cached {
            return;
        }
        update(&self.inner, |s| {
            s.messages.entry(channel).or_default().loading = true
        });
        self.spawn(move |inner| async move {
            let path =
                format!("/api/v2/chat/channels/{channel}/messages?before={first}&limit={PAGE}");
            let result = get::<MessagePage, _>(&inner, &path).await;
            update(&inner, |s| {
                let b = s.messages.entry(channel).or_default();
                b.loading = false;
                match result {
                    Ok(page) => {
                        b.older = page.messages.len() == PAGE as usize;
                        let mut list: Vec<Entry> = page.messages.into_iter().map(entry).collect();
                        list.append(&mut b.list);
                        b.list = list;
                    }
                    Err(e) => s.errors.push(e),
                }
            });
        });
    }

    pub fn load_newer(&self, channel: Id) {
        let view = self.view();
        let Some(b) = view.messages.get(&channel) else {
            return;
        };
        let Some(last) = b
            .list
            .iter()
            .rev()
            .find(|e| !e.sending)
            .map(|e| e.message.id)
        else {
            return;
        };
        if b.loading || !b.newer {
            return;
        }
        update(&self.inner, |s| {
            s.messages.entry(channel).or_default().loading = true
        });
        self.spawn(move |inner| async move {
            let path =
                format!("/api/v2/chat/channels/{channel}/messages?after={last}&limit={PAGE}");
            let result = get::<MessagePage, _>(&inner, &path).await;
            update(&inner, |s| {
                let b = s.messages.entry(channel).or_default();
                b.loading = false;
                match result {
                    Ok(page) => {
                        b.newer = page.messages.len() == PAGE as usize;
                        b.list.extend(page.messages.into_iter().map(entry));
                    }
                    Err(e) => s.errors.push(e),
                }
            });
        });
    }

    pub fn load_around(&self, channel: Id, id: Id) {
        if self
            .view()
            .messages
            .get(&channel)
            .is_some_and(|b| b.list.iter().any(|e| e.message.id == id))
        {
            return;
        }
        update(&self.inner, |s| {
            s.messages.entry(channel).or_default().loading = true
        });
        self.spawn(move |inner| async move {
            let path = format!("/api/v2/chat/channels/{channel}/messages?around={id}&limit={PAGE}");
            let result = get::<MessagePage, _>(&inner, &path).await;
            update(&inner, |s| {
                let last = s.channel(channel).and_then(|(c, _, _)| c.last_message_id);
                let b = s.messages.entry(channel).or_default();
                b.loading = false;
                match result {
                    Ok(page) => {
                        let newest = page.messages.last().map(|m| m.id);
                        b.newer = matches!((newest, last), (Some(n), Some(l)) if n < l);
                        b.older = true;
                        b.cached = false;
                        b.list = page.messages.into_iter().map(entry).collect();
                    }
                    Err(e) => s.errors.push(e),
                }
            });
        });
    }

    /// Send a message: shown at once, confirmed by the server's answer.
    pub fn send(
        &self,
        channel: Id,
        content: String,
        reply: Option<Message>,
        mention_reply: bool,
        attachments: Vec<Id>,
    ) {
        let Some(me) = self.view().snap.as_ref().map(|s| s.me.clone()) else {
            return;
        };
        let n = self.inner.counter.fetch_add(1, Ordering::Relaxed);
        let nonce = format!(
            "n{}{n}",
            farwing_protocol::chat::Id::EPOCH_MS ^ chrono::Utc::now().timestamp_millis()
        );
        let local = Message {
            id: Id(i64::MAX - 1_000_000 + n as i64),
            channel_id: channel,
            author: me,
            content: content.clone(),
            reply: reply.as_ref().map(|r| farwing_protocol::chat::Reply {
                id: r.id,
                author: r.author.clone(),
                content: r.content.chars().take(120).collect(),
                deleted: false,
                attachments: 0,
            }),
            created_at: chrono::Utc::now().timestamp_millis(),
            nonce: nonce.clone(),
            ..Default::default()
        };
        update(&self.inner, |s| {
            s.messages.entry(channel).or_default().list.push(Entry {
                message: local,
                sending: true,
                failed: None,
            })
        });
        let body = json!({
            "content": content,
            "reply_to": reply.map(|r| r.id),
            "mention_reply": mention_reply,
            "attachments": attachments,
            "nonce": nonce,
        });
        self.spawn(move |inner| async move {
            let path = format!("/api/v2/chat/channels/{channel}/messages");
            match call::<Message, _>(&inner, Method::POST, &path, Some(body)).await {
                Ok(mut sent) => {
                    sent.nonce = nonce.clone();
                    let hidden = inner.hidden.load(Ordering::Relaxed);
                    update(&inner, |s| {
                        s.add_message(sent, hidden);
                    });
                }
                Err(e) => update(&inner, |s| {
                    if let Some(b) = s.messages.get_mut(&channel) {
                        for x in &mut b.list {
                            if x.sending && x.message.nonce == nonce {
                                x.sending = false;
                                x.failed = Some(e.clone());
                            }
                        }
                    }
                }),
            }
        });
    }

    pub fn resend(&self, channel: Id, failed: &Entry) {
        let nonce = failed.message.nonce.clone();
        update(&self.inner, |s| {
            if let Some(b) = s.messages.get_mut(&channel) {
                b.list
                    .retain(|x| x.message.nonce != nonce || !x.failed.is_some());
            }
        });
        self.send(
            channel,
            failed.message.content.clone(),
            None,
            false,
            Vec::new(),
        );
    }

    pub fn discard(&self, channel: Id, failed: &Entry) {
        let nonce = failed.message.nonce.clone();
        update(&self.inner, |s| {
            if let Some(b) = s.messages.get_mut(&channel) {
                b.list
                    .retain(|x| x.message.nonce != nonce || x.failed.is_none());
            }
        });
    }

    pub fn edit(&self, message: Id, content: String) {
        self.fire(
            Method::PATCH,
            format!("/api/v2/chat/messages/{message}"),
            Some(json!({"content": content})),
        );
    }

    pub fn delete(&self, message: Id) {
        self.fire(
            Method::DELETE,
            format!("/api/v2/chat/messages/{message}"),
            None,
        );
    }

    pub fn pin(&self, message: Id, pinned: bool) {
        let method = if pinned { Method::PUT } else { Method::DELETE };
        self.fire(
            method,
            format!("/api/v2/chat/messages/{message}/pin"),
            pinned.then(|| json!({})),
        );
    }

    /// A request whose effect arrives as a push; failures are shown.
    pub fn fire(&self, method: Method, path: String, body: Option<Value>) {
        self.spawn(move |inner| async move {
            if let Err(e) = call::<Value, _>(&inner, method, &path, body).await {
                update(&inner, |s| s.errors.push(e));
            }
        });
    }

    /// A request whose answer the page waits for, under `key`.
    pub fn ask(&self, key: &str, method: Method, path: String, body: Option<Value>) {
        let key = key.to_owned();
        update(&self.inner, |s| {
            s.answers.insert(key.clone(), Answer::Waiting);
        });
        self.spawn(move |inner| async move {
            let result = call::<Value, _>(&inner, method, &path, body).await;
            update(&inner, |s| {
                // A group or DM in the answer is the newest state of it.
                if let Ok(v) = &result {
                    absorb(s, v);
                }
                s.answers.insert(
                    key,
                    match result {
                        Ok(v) => Answer::Done(v),
                        Err(e) => Answer::Failed(e),
                    },
                );
            });
        });
    }

    pub fn forget(&self, key: &str) {
        if self.view().answers.contains_key(key) {
            update(&self.inner, |s| {
                s.answers.remove(key);
            });
        }
    }

    /// Read up to the newest message of `channel`.
    pub fn mark_read(&self, channel: Id) {
        let view = self.view();
        let Some((c, _, _)) = view.channel(channel) else {
            return;
        };
        let Some(last) = c.last_message_id else {
            return;
        };
        let read = view.reads.get(&channel);
        if read.is_some_and(|r| r.last_read_id >= last && r.mentions == 0) {
            return;
        }
        update(&self.inner, |s| {
            s.reads.insert(
                channel,
                farwing_protocol::chat::ReadState {
                    channel_id: channel,
                    last_read_id: last,
                    mentions: 0,
                },
            );
        });
        self.spawn(move |inner| async move {
            let _ = call::<Value, _>(
                &inner,
                Method::POST,
                &format!("/api/v2/chat/channels/{channel}/read"),
                Some(json!({"message_id": last})),
            )
            .await;
        });
    }

    pub fn typing(&self, channel: Id) {
        let mut sent = lock(&self.inner.typing_sent);
        if sent
            .get(&channel)
            .is_some_and(|t| t.elapsed() < TYPING_EVERY)
        {
            return;
        }
        sent.insert(channel, Instant::now());
        let _ = self
            .inner
            .outgoing
            .send(Envelope::new("chat.typing", json!({"channel_id": channel})));
    }

    pub fn load_members(&self, group: Id) {
        if !lock(&self.inner.members_loading).insert(group) {
            return;
        }
        self.spawn(move |inner| async move {
            let all = load_member_pages(&inner, group).await;
            lock(&inner.members_loading).remove(&group);
            if let Some(all) = all {
                update(&inner, |s| {
                    s.members.insert(group, all);
                });
            }
        });
    }

    pub fn set_status(&self, status: Status) {
        update(&self.inner, |s| {
            if let Some(snap) = &mut s.snap {
                snap.status = status;
            }
        });
        self.fire(
            Method::PUT,
            "/api/v2/me/status".into(),
            Some(json!({"status": status})),
        );
    }

    pub fn save_prefs(&self, prefs: Prefs) {
        update(&self.inner, |s| {
            if let Some(snap) = &mut s.snap {
                snap.prefs = prefs.clone();
            }
        });
        self.fire(
            Method::PUT,
            "/api/v2/chat/prefs".into(),
            Some(serde_json::to_value(&prefs).unwrap_or_default()),
        );
    }

    /// An avatar or group icon from an image file's bytes.
    pub fn upload_square(&self, path: String, bytes: Vec<u8>) {
        self.spawn(move |inner| async move {
            if let Err(e) = inner
                .client
                .account()
                .chat_bytes(Method::PUT, &path, bytes::Bytes::from(bytes))
                .await
                .map_err(|e| error_text(&e))
            {
                update(&inner, |s| s.errors.push(e));
            }
        });
    }

    /// Attach files (name, bytes) to the composer of `channel`.
    pub fn attach(&self, channel: Id, files: Vec<(String, Vec<u8>)>) {
        let limit = self
            .view()
            .snap
            .as_ref()
            .map_or(10, |s| s.limits.max_attachments as usize);
        let max = self
            .view()
            .snap
            .as_ref()
            .map_or(u64::MAX, |s| s.limits.max_attachment_bytes);
        for (name, bytes) in files {
            {
                let uploads = lock(&self.inner.uploads);
                if uploads.get(&channel).map_or(0, Vec::len) >= limit {
                    update(&self.inner, |s| {
                        s.errors.push((crate::i18n::t().chat.too_many_files)(limit))
                    });
                    break;
                }
            }
            if bytes.len() as u64 > max {
                update(&self.inner, |s| {
                    s.errors.push((crate::i18n::t().chat.too_large)(&name))
                });
                continue;
            }
            let key = self.inner.counter.fetch_add(1, Ordering::Relaxed);
            lock(&self.inner.uploads)
                .entry(channel)
                .or_default()
                .push(Upload {
                    key,
                    name: name.clone(),
                    done: None,
                    error: None,
                });
            self.spawn(move |inner| async move {
                let result = upload(&inner, channel, &name, bytes).await;
                if let Some(u) = lock(&inner.uploads)
                    .get_mut(&channel)
                    .and_then(|l| l.iter_mut().find(|u| u.key == key))
                {
                    match result {
                        Ok(a) => u.done = Some(a),
                        Err(e) => u.error = Some(e),
                    }
                }
                inner.frontend.repaint();
            });
        }
    }

    pub fn take_uploads(&self, channel: Id) -> Option<Vec<Id>> {
        let mut uploads = lock(&self.inner.uploads);
        let list = uploads.get(&channel)?;
        if list.iter().any(|u| u.done.is_none() && u.error.is_none()) {
            return None;
        }
        let ids = list
            .iter()
            .filter_map(|u| u.done.as_ref().map(|a| a.id))
            .collect();
        uploads.remove(&channel);
        Some(ids)
    }

    /// Save an attachment to the Downloads folder.
    pub fn download(&self, a: &Attachment) {
        let token = self.view().token.clone();
        let (id, name) = (a.id, a.name.clone());
        self.spawn(move |inner| async move {
            let Some(token) = token else { return };
            let dest = inner.frontend.destination(&attachment_name(&name));
            let path = format!(
                "/media/attachments/{id}/{}?download=1&t={}",
                urlencode(&name),
                urlencode(&token.token)
            );
            let message = match inner.client.account().media_download(&path, &dest).await {
                Ok(()) => (crate::i18n::t().chat.saved_to)(&dest.display().to_string()),
                Err(e) => error_text(&e),
            };
            update(&inner, |s| s.errors.push(message));
        });
    }

    /// The texture of an image, starting to fetch it if needed.
    pub fn image(&self, key: &ImageKey) -> Option<B::Image> {
        let mut images = lock(&self.inner.images);
        match images.get(key) {
            Some(Slot::Ready(t)) => return Some(t.clone()),
            Some(Slot::WaitingForToken) if self.view().token.is_some() => {}
            Some(_) => return None,
            None => {}
        }
        // A cached thumbnail is available even before the media token arrives.
        let path = key.path(self.view().token.as_ref().map(|t| t.token.as_str()));
        if path.is_none() && !matches!(key, ImageKey::Thumb { .. }) {
            return None;
        }
        images.insert(key.clone(), Slot::Loading);
        drop(images);
        let key = key.clone();
        self.spawn(move |inner| async move {
            let slot = match fetch_image(&inner, &key, path.as_deref()).await {
                Some(t) => Slot::Ready(t),
                None if path.is_none() => Slot::WaitingForToken,
                None => Slot::Failed,
            };
            lock(&inner.images).insert(key, slot);
            inner.frontend.repaint();
        });
        None
    }
}

fn entry(m: Message) -> Entry {
    Entry {
        message: m,
        sending: false,
        failed: None,
    }
}

/// A group or direct message in a call's answer updates the state at once.
fn absorb(s: &mut ChatState, v: &Value) {
    if let Ok(g) = serde_json::from_value::<GroupState>(v.clone())
        && g.group.id.0 != 0
    {
        let _ = s.apply(farwing_protocol::chat::types::GROUP, v.clone(), false);
    } else if let Ok(dm) = serde_json::from_value::<Dm>(v.clone())
        && dm.channel.id.0 != 0
    {
        let _ = s.apply(farwing_protocol::chat::types::DM, v.clone(), false);
    } else if let Some(joined) = v.get("joined").filter(|j| !j.is_null()) {
        let _ = s.apply(farwing_protocol::chat::types::GROUP, joined.clone(), false);
    }
}

pub(super) fn update<B: Frontend>(inner: &Inner<B>, f: impl FnOnce(&mut ChatState)) {
    update_state(&inner.state, &inner.cache, f);
    inner.frontend.repaint();
}

fn update_state(
    state: &Mutex<Arc<ChatState>>,
    cache: &Mutex<Option<Cache>>,
    f: impl FnOnce(&mut ChatState),
) {
    let changed = {
        let mut guard = lock(state);
        let state = Arc::make_mut(&mut guard);
        f(state);
        state.changed_history.take()
    };
    if let Some(channel) = changed
        && let Some(cache) = lock(cache).as_ref()
    {
        // Read the current snapshot after serializing writers so concurrent
        // pushes and send responses cannot write an older view last.
        let state = Arc::clone(&lock(state));
        if let Some(history) = state.messages.get(&channel) {
            cache.store_history(channel, history);
        }
    }
}

/// A failure in the interface's words (a server's failure is translated by
/// its code and reason, never its message).
fn error_text(e: &anyhow::Error) -> String {
    match e.downcast_ref::<crate::account::api::ApiFailure>() {
        Some(failure) => failure.to_string(),
        None => e.to_string(),
    }
}

async fn call<T: serde::de::DeserializeOwned, B: Frontend>(
    inner: &Inner<B>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<T, String> {
    let v = inner
        .client
        .account()
        .chat(method, path, body)
        .await
        .map_err(|e| error_text(&e))?;
    serde_json::from_value(v).map_err(|e| e.to_string())
}

async fn get<T: serde::de::DeserializeOwned, B: Frontend>(
    inner: &Inner<B>,
    path: &str,
) -> Result<T, String> {
    call(inner, Method::GET, path, None).await
}

async fn upload<B: Frontend>(
    inner: &Inner<B>,
    channel: Id,
    name: &str,
    bytes: Vec<u8>,
) -> Result<Attachment, String> {
    let mime = mime_of(name);
    let slot: AttachmentUpload = call(
        inner,
        Method::POST,
        "/api/v2/chat/attachments",
        Some(json!({"channel_id": channel, "name": name, "mime": mime, "size": bytes.len()})),
    )
    .await?;
    let v = inner
        .client
        .account()
        .media_put(&slot.upload, bytes::Bytes::from(bytes))
        .await
        .map_err(|e| error_text(&e))?;
    serde_json::from_value(v).map_err(|e| e.to_string())
}

/// Pass one file name to the application. The request still uses the original name.
fn attachment_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| {
            if "\\/:*?\"<>|".contains(c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    match clean.as_str() {
        "" | "." | ".." => "attachment".into(),
        _ => clean,
    }
}

pub fn mime_of(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "txt" | "log" | "md" => "text/plain",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        _ => "application/octet-stream",
    }
}

async fn fetch_image<B: Frontend>(
    inner: &Inner<B>,
    key: &ImageKey,
    path: Option<&str>,
) -> Option<B::Image> {
    // Emoji images are public and kept on disk.
    let disk = match key {
        ImageKey::Emoji(k) => <<B::Client as ServiceClient>::Peer as ConnectionPeer>::network()
            .data_dir()
            .ok()
            .map(|d| d.join("cache").join("emoji").join(format!("{k}.png"))),
        _ => None,
    };
    let cached = match key {
        ImageKey::Thumb { channel, attachment } => lock(&inner.cache)
            .as_ref()
            .and_then(|cache| cache.thumbnail(*channel, *attachment)),
        _ => disk.as_ref().and_then(|p| std::fs::read(p).ok()),
    };
    let bytes = match cached {
        Some(b) => b,
        None => {
            let b = inner
                .client
                .account()
                .media_get(path?, MAX_IMAGE)
                .await
                .ok()?
                .to_vec();
            if let Some(p) = &disk {
                let _ = std::fs::create_dir_all(p.parent()?);
                let _ = std::fs::write(p, &b);
            } else if let ImageKey::Thumb { channel, attachment } = key
                && let Some(cache) = lock(&inner.cache).as_ref()
            {
                let state = Arc::clone(&lock(&inner.state));
                if let Some(history) = state.messages.get(channel) {
                    cache.store_thumbnail(*channel, *attachment, history, &b);
                }
            }
            b
        }
    };
    inner.frontend.image(key, bytes).await
}

pub fn urlencode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// Idle reports, typing expiry, the media token.
async fn tick<B: Frontend>(inner: Arc<Inner<B>>) {
    let mut every = tokio::time::interval(Duration::from_secs(2));
    let mut token_at: Option<Instant> = None;
    loop {
        tokio::select! {
            _ = inner.stop.cancelled() => return,
            _ = every.tick() => {}
        }
        let idle = lock(&inner.last_input).elapsed() > IDLE_AFTER;
        if idle && !inner.idle.swap(true, Ordering::Relaxed) {
            let _ = inner
                .outgoing
                .send(Envelope::new("chat.idle", json!({"idle": true})));
        }
        let view = Arc::clone(&lock(&inner.state));
        if !view.typing.is_empty() {
            update(&inner, |s| s.expire_typing());
        }
        let stale = token_at.is_none_or(|t| t.elapsed() > Duration::from_secs(12 * 3600));
        if view.connection == Connection::Ready && stale {
            if let Ok(token) = inner
                .client
                .account()
                .chat(Method::POST, "/api/v2/chat/media-token", None)
                .await
                && let Ok(token) = serde_json::from_value::<MediaToken>(token)
            {
                token_at = Some(Instant::now());
                update(&inner, |s| s.token = Some(token));
            }
        }
    }
}

/// The chat connection, reconnecting until stopped.
async fn run<B: Frontend>(inner: Arc<Inner<B>>, mut outgoing: mpsc::UnboundedReceiver<Envelope>) {
    let mut delay = Duration::from_secs(1);
    loop {
        if inner.stop.is_cancelled() {
            return;
        }
        update(&inner, |s| {
            s.connection = if s.snap.is_some() {
                Connection::Offline
            } else {
                Connection::Connecting
            }
        });
        match connect(&inner, &mut outgoing, &mut delay).await {
            Ok(Ended::Superseded) => {
                update(&inner, |s| s.connection = Connection::Elsewhere);
                tokio::select! {
                    _ = inner.stop.cancelled() => return,
                    _ = inner.take_over.notified() => continue,
                }
            }
            Ok(Ended::Retry) => {}
            Err(e) => tracing::debug!(error = %format!("{e:#}"), "chat connection failed"),
        }
        tokio::select! {
            _ = inner.stop.cancelled() => return,
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}

fn install_snapshot(s: &mut ChatState, snap: farwing_protocol::chat::Snapshot) {
    s.presences = snap
        .presences
        .iter()
        .map(|p| (p.user_id.clone(), p.status))
        .collect();
    s.presences.insert(snap.me.user_id.clone(), snap.status);
    s.reads = snap
        .read_states
        .iter()
        .map(|r| (r.channel_id, *r))
        .collect();
    // Loaded channels may have missed messages: they load again.
    s.messages.retain(|_, b| b.cached);
    s.members.clear();
    s.snap = Some(snap);
    s.connection = Connection::Ready;
}

async fn connect<B: Frontend>(
    inner: &Arc<Inner<B>>,
    outgoing: &mut mpsc::UnboundedReceiver<Envelope>,
    delay: &mut Duration,
) -> Result<Ended> {
    let ticket = inner
        .client
        .account()
        .chat(Method::POST, "/api/v2/chat/ticket", None)
        .await?;
    let code = ticket["ticket"].as_str().context("chat ticket")?.to_owned();
    let endpoint = ticket["endpoints"][0]
        .as_str()
        .context("chat endpoint")?
        .to_owned();
    let server = inner
        .client
        .account()
        .server_config()
        .context("no server")?;
    let (connection, snap) =
        farwing_net::chat::connect(&endpoint, &code, server.tls(false)?, || {
            inner.idle.load(Ordering::Relaxed)
        })
        .await?;
    *delay = Duration::from_secs(1);
    update(inner, |s| install_snapshot(s, snap));
    tracing::info!("chat connected");
    let service = ChatService {
        inner: Arc::clone(inner),
    };
    connection
        .run(&inner.stop, outgoing, |env| {
            let kind = env.kind.as_str();
            if kind.starts_with("voice.") || kind.starts_with("call.") {
                inner.frontend.voice_push(&service, kind, &env.data);
            }
            let hidden = inner.hidden.load(Ordering::Relaxed);
            update(inner, |s| {
                if let Some(notice) = s.apply(kind, env.data, hidden) {
                    lock(&inner.notices).push(notice);
                }
            });
        })
        .await
}

/// Every page of a group's members.
async fn load_member_pages<B: Frontend>(
    inner: &Arc<Inner<B>>,
    group: Id,
) -> Option<Vec<farwing_protocol::chat::Member>> {
    let mut all = Vec::new();
    let mut after = String::new();
    loop {
        let path = format!("/api/v2/chat/groups/{group}/members?limit=1000&after={after}");
        let page = get::<farwing_protocol::chat::MemberPage, _>(inner, &path)
            .await
            .ok()?;
        let n = page.members.len();
        after = page
            .members
            .last()
            .map(|m| m.user.user_id.clone())
            .unwrap_or_default();
        all.extend(page.members);
        if n < 1000 {
            return Some(all);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use farwing_protocol::chat::{Presence, ReadState, Snapshot};

    #[test]
    fn cache_tracks_confirmations_and_pushes_only_for_the_latest_history() {
        use farwing_protocol::chat::types;

        let channel = Id(7);
        let state = Arc::new(Mutex::new(Arc::new(ChatState::default())));
        let writes = Arc::new(AtomicU64::new(0));
        let dir = std::env::temp_dir().join(format!("farwing-history-{}", uuid::Uuid::new_v4()));
        let disk = Cache::with_channel_protection(&dir, "https://example", "user", {
            let state = state.clone();
            let writes = writes.clone();
            move |_, bytes, encrypt| {
                assert!(state.try_lock().is_ok());
                if encrypt {
                    writes.fetch_add(1, Ordering::Relaxed);
                }
                Ok(bytes.to_vec())
            }
        });
        let cache = Mutex::new(Some(disk.clone()));
        let message = |id| Message {
            id: Id(id),
            channel_id: channel,
            ..Default::default()
        };
        update_state(&state, &cache, |s| {
            let rows = &mut s.messages.entry(channel).or_default().list;
            rows.extend((1..=200).map(|id| entry(message(id))));
            rows.push(Entry {
                sending: true,
                ..entry(message(999))
            });
            rows.push(Entry {
                failed: Some("failed".into()),
                ..entry(message(998))
            });
        });
        let mut sent = message(201);
        sent.content = "confirmed".into();
        sent.attachments.push(Attachment {
            id: Id(9),
            thumb: true,
            ..Default::default()
        });
        update_state(&state, &cache, |s| {
            s.add_message(sent.clone(), false);
        });
        let rows = disk.load(channel).unwrap();
        assert_eq!(rows.len(), 200);
        assert_eq!(rows[0].id, Id(2));
        assert_eq!(rows.last(), Some(&sent));
        let save_preview = || {
            let current = Arc::clone(&lock(&state));
            disk.store_thumbnail(channel, Id(9), &current.messages[&channel], b"preview");
        };
        save_preview();
        assert_eq!(disk.thumbnail(channel, Id(9)).unwrap(), b"preview");

        let push = |kind, data| {
            update_state(&state, &cache, |s| {
                s.apply(kind, data, false);
            });
        };
        let before = writes.load(Ordering::Relaxed);
        push(types::MESSAGE, json!(sent));
        push(types::MESSAGE, json!({"channel_id": "8", "id": "1"}));
        assert_eq!(writes.load(Ordering::Relaxed), before);
        push(types::MESSAGE, json!(message(202)));
        assert_eq!(disk.load(channel).unwrap().last().unwrap().id, Id(202));
        sent.content = "edited".into();
        push(types::MESSAGE_UPDATED, json!(sent));
        assert!(disk.load(channel).unwrap().contains(&sent));
        assert_eq!(disk.thumbnail(channel, Id(9)).unwrap(), b"preview");
        push(types::MESSAGE_DELETED, json!({"channel_id": "7", "id": "201"}));
        let rows = disk.load(channel).unwrap();
        let deleted = rows.iter().find(|m| m.id == sent.id).unwrap();
        assert!(deleted.deleted && deleted.content.is_empty() && deleted.attachments.is_empty());
        save_preview(); // A download that finished after the withdrawal.
        assert!(disk.thumbnail(channel, Id(9)).is_none());

        update_state(&state, &cache, |s| {
            s.messages.get_mut(&channel).unwrap().newer = true;
        });
        push(types::MESSAGE_UPDATED, json!(sent));
        save_preview();
        assert_eq!(disk.load(channel).unwrap(), rows);
        assert!(disk.thumbnail(channel, Id(9)).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reconnect_keeps_cached_rows_and_replaces_presence_and_reads() {
        let mut state = ChatState::default();
        state.messages.entry(Id(1)).or_default().cached = true;
        state.messages.entry(Id(2)).or_default();
        state.members.insert(Id(2), Vec::new());
        state.presences.insert("gone".into(), Status::Online);
        state.reads.insert(Id(2), ReadState::default());
        let mut snap = Snapshot::default();
        snap.me.user_id = "me".into();
        snap.status = Status::Dnd;
        snap.presences.push(Presence {
            user_id: "other".into(),
            status: Status::Idle,
        });
        snap.read_states.push(ReadState {
            channel_id: Id(1),
            last_read_id: Id(85),
            mentions: 2,
        });
        install_snapshot(&mut state, snap);
        assert_eq!(state.connection, Connection::Ready);
        assert!(state.messages[&Id(1)].cached);
        assert!(!state.messages.contains_key(&Id(2)));
        assert!(state.members.is_empty());
        assert_eq!(state.presences["me"], Status::Dnd);
        assert_eq!(state.presences["other"], Status::Idle);
        assert!(!state.presences.contains_key("gone"));
        assert_eq!(state.reads[&Id(1)].last_read_id, Id(85));
        assert!(!state.reads.contains_key(&Id(2)));
    }

    #[test]
    fn media_urls_and_local_names_are_separate() {
        let name = "目录/a\\b?.txt";
        assert_eq!(attachment_name(name), "目录_a_b_.txt");
        assert_eq!(attachment_name(".."), "attachment");
        let key = ImageKey::Full(Id(5), name.into());
        assert!(key.path(None).is_none());
        assert!(
            key.path(Some("a+b"))
                .unwrap()
                .ends_with("%2Fa%5Cb%3F.txt?t=a%2Bb")
        );
        assert_eq!(
            ImageKey::Emoji("1f1e8-1f1f3".into()).path(None).as_deref(),
            Some("/emoji/1f1e8-1f1f3.png")
        );
        assert!(ImageKey::Emoji("../avatar".into()).path(None).is_none());
    }
}
