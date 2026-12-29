//! A synchronous OLE read pumps messages. A second request for the same
//! format must not wait on itself or replace the offer under the first read.
use super::*;
use bytes::Bytes;
use std::sync::Condvar;
use std::thread::ThreadId;
use std::time::Instant;

thread_local! {
    static RENDERING: Cell<bool> = const { Cell::new(false) };
    static WAKE_AFTER_RENDER: Cell<bool> = const { Cell::new(false) };
}

pub(super) struct Rendering(bool);
impl Rendering {
    pub fn begin() -> Self {
        Self(RENDERING.with(|busy| busy.replace(true)))
    }
    pub fn busy() -> bool {
        RENDERING.with(Cell::get)
    }
    pub fn defer_wake() {
        WAKE_AFTER_RENDER.with(|wake| wake.set(true));
    }
}
impl Drop for Rendering {
    fn drop(&mut self) {
        RENDERING.with(|busy| busy.set(self.0));
        if !self.0
            && WAKE_AFTER_RENDER.with(|wake| wake.replace(false))
            && let Some(hwnd) = sta_hwnd()
        {
            let _ = unsafe { PostMessageW(Some(hwnd), WAKE, WPARAM(0), LPARAM(0)) };
        }
    }
}

#[derive(Default)]
pub(super) struct Reads {
    owners: Mutex<HashMap<u32, ThreadId>>,
    done: Condvar,
}

struct Reading<'a>(&'a Reads, u32);

impl Reads {
    fn enter(&self, id: u32) -> Result<Reading<'_>> {
        let me = std::thread::current().id();
        let mut active = lock(&self.owners);
        while let Some(owner) = active.get(&id) {
            ensure!(*owner != me, "{}", t().features.clipboard_worker_busy);
            active = self.done.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        active.insert(id, me);
        Ok(Reading(self, id))
    }
}
impl Drop for Reading<'_> {
    fn drop(&mut self) {
        lock(&self.0.owners).remove(&self.1);
        self.0.done.notify_all();
    }
}

#[derive(Clone)]
pub(super) struct Rendered {
    pub bytes: Bytes,
    at: Instant,
}

impl RemoteOffer {
    pub(super) fn enter_read(&self) -> Result<impl Drop + '_> {
        // Format zero is reserved for the file manifest and its stream cursors.
        let guard = self.reading.enter(0)?;
        self.valid()?;
        Ok(guard)
    }

    pub(super) fn fetch(&self, id: u32) -> Result<Bytes> {
        let _busy = self.reading.enter(id)?;
        self.valid()?;
        if let Some(entry) = lock(&self.cached).get_mut(&id) {
            entry.at = Instant::now();
            return Ok(entry.bytes.clone());
        }
        let format = self
            .formats
            .iter()
            .find(|f| f.local == id)
            .ok_or_else(|| anyhow!("{}", t().features.clipboard_format_not_offered))?;
        let bytes = Bytes::from(self.session.data(self.epoch, self.offer, &format.wire)?);
        self.valid()?;
        let mut cache = lock(&self.cached);
        if cache.values().map(|v| v.bytes.len()).sum::<usize>() + bytes.len() <= MAX_DATA {
            cache.insert(
                id,
                Rendered {
                    bytes: bytes.clone(),
                    at: Instant::now(),
                },
            );
        }
        Ok(bytes)
    }

    /// Some clipboard managers re-publish rendered pixels or text without the
    /// ownership marker. Compare only a recently rendered format, never a prefix.
    pub(super) fn echoed(&self, source: &LocalSource, ids: &[(u32, String)]) -> bool {
        if source.files {
            return false;
        }
        let has_image = ids.iter().any(|(id, name)| formats::image(*id, name));
        let (id, rendered) = {
            let cache = lock(&self.cached);
            let Some((id, entry)) = ids.iter().find_map(|(id, name)| {
                let relevant = if has_image {
                    formats::image(*id, name)
                } else {
                    *id == 13
                };
                cache
                    .get(id)
                    .filter(|entry| relevant && entry.at.elapsed() < ECHO_WINDOW)
                    .map(|entry| (*id, entry.clone()))
            }) else {
                return false;
            };
            (id, entry)
        };
        let Some(format) = self.formats.iter().find(|f| f.local == id) else {
            return false;
        };
        source
            .data(format)
            .is_ok_and(|bytes| same_content(id, &bytes, &rendered.bytes))
    }
}

fn same_content(id: u32, left: &[u8], right: &[u8]) -> bool {
    if id != 13 {
        return left == right;
    }
    let text = |bytes: &[u8]| {
        bytes
            .chunks_exact(2)
            .position(|unit| unit == [0, 0])
            .unwrap_or(bytes.len() / 2)
            * 2
    };
    left[..text(left)] == right[..text(right)]
}

impl RelaySource for RemoteOffer {
    fn valid(&self) -> bool {
        self.alive.load(Ordering::Acquire) && self.session.valid(self.epoch)
    }

    fn data(&self, format: &wire::Format) -> Result<Bytes> {
        let link = self
            .formats
            .iter()
            .find(|f| f.wire == *format)
            .ok_or_else(|| anyhow!("{}", t().features.clipboard_format_not_offered))?;
        self.fetch(link.local)
    }

    fn list(&self) -> Result<Vec<FileItem>> {
        RemoteOffer::list(self)
    }

    fn read(&self, index: u32, offset: u64, length: usize) -> Result<Vec<u8>> {
        let _busy = self.enter_read()?;
        let size = {
            let items = lock(&self.descriptors);
            let item = items
                .as_ref()
                .and_then(|v| v.get(index as usize))
                .ok_or_else(|| anyhow!("{}", t().features.clipboard_invalid_index))?;
            ensure!(
                item.attributes & 0x10 == 0,
                "{}",
                t().features.clipboard_directory_no_content
            );
            item.size
        };
        let count = size.saturating_sub(offset).min(length as u64) as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        self.session
            .read_file(self.epoch, self.offer, index, offset, count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_thread_reentrant_reads_fail_without_blocking_other_formats() -> Result<()> {
        let reads = Reads::default();
        let first = reads.enter(8)?;
        assert!(reads.enter(8).is_err());
        let file = reads.enter(0)?;
        assert!(reads.enter(0).is_err());
        drop(file);
        drop(first);
        assert!(reads.enter(8).is_ok());
        Ok(())
    }

    #[test]
    fn echoed_text_ignores_allocator_padding_and_images_compare_all_pixels() {
        assert!(same_content(13, &[65, 0, 0, 0], &[65, 0, 0, 0, 0, 0]));
        assert!(!same_content(13, &[65, 0, 0, 0], &[66, 0, 0, 0]));
        let image = vec![7; 128 * 1024];
        let mut changed = image.clone();
        changed[100_000] = 8;
        assert!(!same_content(8, &image, &changed));
        assert!(same_content(8, &image, &image));
    }
}
