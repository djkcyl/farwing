//! Linux desktop text exchange using the shared clipboard protocol.
use super::*;
use arboard::SetExtLinux as _;

// One active connection drives the local clipboard. Keep the X11 selection
// owner alive even after a viewer disconnects.
static DESKTOP: Mutex<Option<arboard::Clipboard>> = Mutex::new(None);
static OWNER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const UNICODE_TEXT: Format = Format {
    id: 13,
    name: String::new(),
};

impl Clipboard {
    pub(crate) async fn run_desktop(self) {
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut active = None;
        let mut owner = None;
        loop {
            interval.tick().await;
            let epoch = self.epoch();
            if !self.0.valid(epoch) || !self.0.auto.load(Ordering::Acquire) {
                active = None;
                owner = None;
                continue;
            }
            if owner.is_none() {
                let Ok(lock) = OWNER.try_lock() else {
                    continue;
                };
                owner = Some(lock);
            }
            let mut sync = active
                .take()
                .filter(|s: &Sync| s.epoch == epoch)
                .unwrap_or(Sync {
                    epoch,
                    local: None,
                    remote: None,
                });
            let clipboard = self.clone();
            let result = tokio::task::spawn_blocking(move || {
                let result = sync.tick(&clipboard);
                (sync, result)
            })
            .await;
            let Ok((sync, result)) = result else {
                break;
            };
            if self.0.valid(epoch) {
                *lock(&self.0.error) = result.err().map(|error| error.to_string());
            }
            active = Some(sync);
        }
    }
}

struct Sync {
    epoch: u64,
    /// `None` before the first read; `Some(None)` when there is no text.
    local: Option<Option<String>>,
    remote: Option<u32>,
}

impl Sync {
    fn tick(&mut self, clipboard: &Clipboard) -> Result<()> {
        let inner = &clipboard.0;
        if !inner.valid(self.epoch) {
            return Ok(());
        }
        let store = clipboard.store()?;
        let mut desktop = lock(&DESKTOP);
        let desktop = match desktop.as_mut() {
            Some(desktop) => desktop,
            None => desktop.insert(arboard::Clipboard::new()?),
        };
        let local = system_text(desktop)?;
        let offered = store.latest_offer(self.epoch);
        if self
            .local
            .as_ref()
            .is_some_and(|previous| *previous != local)
        {
            if let Some(text) = &local {
                clipboard.memory_offer_at(
                    self.epoch,
                    vec![(UNICODE_TEXT, encode_text(text)?)],
                    Vec::new(),
                )?;
            }
            self.local = Some(local);
            self.remote = offered.map(|(id, _)| id);
            return Ok(());
        }
        if self.local.is_none() {
            self.local = Some(local.clone());
        }
        let Some((offer, formats)) = offered.filter(|(id, _)| Some(*id) != self.remote) else {
            return Ok(());
        };
        self.remote = Some(offer);
        let text = if formats.contains(&UNICODE_TEXT) {
            Some(decode_text(&inner.data(
                self.epoch,
                offer,
                &UNICODE_TEXT,
            )?)?)
        } else if formats.is_empty() {
            None
        } else {
            // A non-text offer leaves the Linux clipboard unchanged.
            return Ok(());
        };
        // A slow Fetch must not overwrite a newer remote offer or a local copy
        // made while the response was in flight.
        if !inner.valid(self.epoch)
            || store
                .latest_offer(self.epoch)
                .is_none_or(|(id, _)| id != offer)
            || system_text(desktop)? != local
        {
            return Ok(());
        }
        if text != local {
            if let Some(text) = &text {
                desktop.set().exclude_from_history().text(text.clone())?;
            } else {
                desktop.clear()?;
            }
        }
        // Read-back after this write is not a new local copy.
        self.local = Some(text);
        Ok(())
    }
}

fn system_text(desktop: &mut arboard::Clipboard) -> Result<Option<String>> {
    match desktop.get_text() {
        Ok(text) => Ok(Some(text)),
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn encode_text(text: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for (i, ch) in text.char_indices() {
        if ch == '\n' && (i == 0 || text.as_bytes()[i - 1] != b'\r') {
            bytes.extend_from_slice(&u16::from(b'\r').to_le_bytes());
        }
        for unit in ch.encode_utf16(&mut [0; 2]) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        ensure!(
            bytes.len() < MAX_DATA,
            "{}",
            t().features.clipboard_send_over_budget
        );
    }
    bytes.extend_from_slice(&[0, 0]);
    Ok(bytes)
}

fn decode_text(bytes: &[u8]) -> Result<String> {
    let units: Vec<_> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|unit| *unit != 0)
        .collect();
    Ok(String::from_utf16(&units)?.replace("\r\n", "\n"))
}
