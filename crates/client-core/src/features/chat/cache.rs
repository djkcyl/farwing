//! The local cache of chat (`docs/protocol/chat-design.md` §12.1): each
//! channel's latest messages, shown at once when it opens and replaced by
//! the server's answer. The application supplies local protection. A failed
//! encryption or decryption never falls back to plaintext.
use super::state::ChannelMessages;
use farwing_protocol::chat::{Id, Message};
use std::borrow::Borrow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Messages kept per channel.
pub const PER_CHANNEL: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Record {
    History(Id),
    Thumbnail { channel: Id, attachment: Id },
}

// Stable associated data for protection providers. Existing history files
// use the decimal channel ID; previews also bind the attachment identity.
impl std::fmt::Display for Record {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::History(channel) => write!(f, "{channel}"),
            Self::Thumbnail {
                channel,
                attachment,
            } => write!(f, "{channel}:thumb:{attachment}"),
        }
    }
}

type Protect = dyn Fn(Record, &[u8], bool) -> anyhow::Result<Vec<u8>> + Send + Sync;

#[derive(Clone)]
pub struct Cache {
    dir: PathBuf,
    protect: Arc<Protect>,
}

impl Cache {
    /// The cache of `user` on `server` under `profile_dir`.
    pub fn new(
        profile_dir: &Path,
        server: &str,
        user: &str,
        protect: fn(&[u8], bool) -> anyhow::Result<Vec<u8>>,
    ) -> Self {
        Self::with_channel_protection(profile_dir, server, user, move |_, bytes, encrypt| {
            protect(bytes, encrypt)
        })
    }

    /// Authenticate each record in the server and account's local cache.
    pub fn with_channel_protection(
        profile_dir: &Path,
        server: &str,
        user: &str,
        protect: impl Fn(Record, &[u8], bool) -> anyhow::Result<Vec<u8>> + Send + Sync + 'static,
    ) -> Self {
        use sha2::{Digest, Sha256};
        let key: String = Sha256::digest(format!("{server}\n{user}"))[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Self {
            protect: Arc::new(protect),
            dir: profile_dir.join("cache").join("chat").join(key),
        }
    }

    pub fn file(&self, channel: Id) -> PathBuf {
        self.dir.join(format!("{channel}.bin"))
    }

    pub fn load(&self, channel: Id) -> Option<Vec<Message>> {
        let plain = self.open(Record::History(channel))?;
        serde_json::from_slice(&plain).ok()
    }

    pub fn store(&self, channel: Id, messages: &[Message]) {
        let start = messages.len().saturating_sub(PER_CHANNEL);
        self.write(channel, &messages[start..]);
    }

    pub(super) fn store_history(&self, channel: Id, history: &ChannelMessages) {
        if history.newer {
            return;
        }
        let mut recent: Vec<_> = latest(history).collect();
        recent.reverse();
        self.write(channel, &recent);
    }

    fn write(&self, channel: Id, messages: &[impl Borrow<Message> + serde::Serialize]) {
        if let Ok(json) = serde_json::to_vec(messages) {
            self.seal(Record::History(channel), &json);
        }
        // Keep previews only as long as their parent messages, including withdrawals.
        let Ok(files) = std::fs::read_dir(self.dir.join(channel.to_string())) else {
            return;
        };
        let keep: HashSet<_> = messages
            .iter()
            .flat_map(|m| &m.borrow().attachments)
            .filter(|a| a.thumb)
            .map(|a| a.id)
            .collect();
        for file in files.flatten() {
            if let Some(id) = file
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".thumb"))
                .and_then(|n| n.parse::<Id>().ok())
                && !keep.contains(&id)
            {
                let _ = std::fs::remove_file(file.path());
            }
        }
    }

    pub(super) fn thumbnail(&self, channel: Id, attachment: Id) -> Option<Vec<u8>> {
        self.open(Record::Thumbnail {
            channel,
            attachment,
        })
    }

    pub(super) fn store_thumbnail(
        &self,
        channel: Id,
        attachment: Id,
        history: &ChannelMessages,
        bytes: &[u8],
    ) {
        // The download can outlive the message, or come from a jump into older history.
        if !history.newer
            && latest(history).any(|m| m.attachments.iter().any(|a| a.id == attachment && a.thumb))
        {
            self.seal(
                Record::Thumbnail {
                    channel,
                    attachment,
                },
                bytes,
            );
        }
    }

    fn path(&self, key: Record) -> PathBuf {
        match key {
            Record::History(channel) => self.file(channel),
            Record::Thumbnail {
                channel,
                attachment,
            } => self
                .dir
                .join(channel.to_string())
                .join(format!("{attachment}.thumb")),
        }
    }

    fn open(&self, key: Record) -> Option<Vec<u8>> {
        let bytes = std::fs::read(self.path(key)).ok()?;
        (self.protect)(key, &bytes, false).ok()
    }

    fn seal(&self, key: Record, bytes: &[u8]) {
        let Ok(sealed) = (self.protect)(key, bytes, true) else {
            return;
        };
        let path = self.path(key);
        let tmp = path.with_extension("tmp");
        if std::fs::create_dir_all(path.parent().unwrap()).is_ok()
            && std::fs::write(&tmp, sealed).is_ok()
        {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    /// Remove every account's chat cache under `profile_dir`.
    pub fn clear_all(profile_dir: &Path) {
        let _ = std::fs::remove_dir_all(profile_dir.join("cache").join("chat"));
    }
}

fn latest(history: &ChannelMessages) -> impl Iterator<Item = &Message> {
    history
        .list
        .iter()
        .rev()
        .filter(|e| !e.sending && e.failed.is_none())
        .take(PER_CHANNEL)
        .map(|e| &e.message)
}

#[cfg(test)]
#[test]
fn cache_protection_failure_never_writes_plaintext() {
    let dir = std::env::temp_dir().join(format!("farwing-cache-{}", uuid::Uuid::new_v4()));
    let cache = Cache::new(&dir, "https://example", "user", |_, _| {
        anyhow::bail!("no protected storage")
    });
    cache.store(
        Id(7),
        &[Message {
            content: "private text".into(),
            ..Default::default()
        }],
    );
    assert!(!cache.file(Id(7)).exists());
}
