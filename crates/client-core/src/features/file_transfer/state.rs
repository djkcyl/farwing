//! File-transfer records, progress and commands shared by controller frontends.
use super::model::{FileEntry, FileInfo, PartialFile};
use crate::i18n::t;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::PathBuf, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Upload,
    Download,
}
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskState {
    Queued,
    Running,
    Paused,
    Failed,
    Done,
    Cancelled,
    Skipped,
}
impl TaskState {
    pub fn label(self) -> &'static str {
        let text = &t().features;
        match self {
            Self::Queued => text.transfer_state_queued,
            Self::Running => text.transfer_state_running,
            Self::Paused => text.transfer_state_paused,
            Self::Failed => text.transfer_state_failed,
            Self::Done => text.transfer_state_done,
            Self::Cancelled => text.transfer_cancelled,
            Self::Skipped => text.transfer_state_skipped,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub key: String,
    pub direction: Direction,
    pub source: String,
    pub destination: String,
    pub policy: i32,
    pub state: TaskState,
    pub error: Option<String>,
    pub total: u64,
    pub confirmed: u64,
    pub folder: String,
    pub files: Vec<FileInfo>,
    pub partial: Vec<PartialFile>,
    pub local_root: Option<PathBuf>,
    pub initialized: bool,
    pub started: bool,
}
impl Record {
    pub fn new(direction: Direction, source: String, destination: String, policy: i32) -> Self {
        Self {
            key: uuid::Uuid::new_v4().to_string(),
            direction,
            source,
            destination,
            policy,
            state: TaskState::Queued,
            error: None,
            total: 0,
            confirmed: 0,
            folder: String::new(),
            files: vec![],
            partial: vec![],
            local_root: None,
            initialized: false,
            started: false,
        }
    }
    pub fn completed_bytes(&self) -> u64 {
        if self.state == TaskState::Done {
            self.total
        } else {
            self.partial
                .iter()
                .filter(|p| p.done || p.skipped)
                .map(|p| p.info.size)
                .sum()
        }
    }
}
#[derive(Clone, Default)]
pub struct Progress {
    pub bytes: u64,
    pub speed: f64,
    sample: Option<(std::time::Instant, u64)>,
}
#[derive(Clone, Default)]
pub struct Listing {
    pub path: String,
    pub entries: Arc<Vec<FileEntry>>,
    pub busy: bool,
    pub error: Option<String>,
    pub revision: u64,
}
#[derive(Clone, Default)]
pub struct Snapshot {
    pub mutation: u64,
    pub connected: bool,
    pub connection_generation: u64,
    pub connecting: bool,
    pub error: Option<String>,
    pub local: Listing,
    pub remote: Listing,
    pub records: Vec<Arc<Record>>,
    pub progress: HashMap<String, Progress>,
    pub operation_busy: bool,
}
pub enum Command {
    Connect,
    Browse(bool, String),
    Add(Vec<Record>),
    Pause(String),
    Resume(String),
    Cancel(String),
    Remove(String),
    PauseAll,
    ResumeAll,
    ClearCompleted,
    Create(bool, String, String),
    Rename(bool, String, String),
    Delete(bool, String, bool),
}

impl Snapshot {
    /// The service publishes a change only after it persisted the record.
    pub fn saved(&mut self, record: &Record) {
        let completed = record.state == TaskState::Done
            && !self
                .records
                .iter()
                .any(|r| r.key == record.key && r.state == TaskState::Done);
        if let Some(item) = self.records.iter_mut().find(|r| r.key == record.key) {
            *item = Arc::new(record.clone());
        } else {
            self.records.push(Arc::new(record.clone()));
        }
        if completed {
            self.mutation = self.mutation.wrapping_add(1);
        }
    }

    pub fn update_progress(&mut self, key: &str, bytes: u64, finished: bool) {
        let p = self.progress.entry(key.into()).or_default();
        let now = std::time::Instant::now();
        if let Some((old, n)) = p.sample {
            let dt = now.duration_since(old).as_secs_f64();
            if dt >= 0.5 {
                p.speed = bytes.saturating_sub(n) as f64 / dt;
                p.sample = Some((now, bytes));
            }
        } else {
            p.sample = Some((now, bytes));
        }
        p.bytes = bytes;
        if finished {
            p.speed = 0.;
            p.sample = None;
        }
    }
}

pub fn join_remote(parent: &str, name: &str) -> String {
    let separator = if parent.contains('\\') || parent.as_bytes().get(1) == Some(&b':') {
        '\\'
    } else {
        '/'
    };
    format!(
        "{}{separator}{}",
        parent.trim_end_matches(['\\', '/']),
        name
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_completion_marks_a_directory_change() {
        let mut snapshot = Snapshot::default();
        let mut record = Record::new(Direction::Download, "/a".into(), "/b".into(), 0);
        snapshot.saved(&record);
        assert_eq!(snapshot.mutation, 0);
        snapshot.update_progress(&record.key, 512, false);
        assert_eq!(snapshot.progress[&record.key].bytes, 512);
        record.total = 1024;
        record.state = TaskState::Done;
        snapshot.update_progress(&record.key, record.total, true);
        snapshot.saved(&record);
        snapshot.saved(&record);
        assert_eq!(snapshot.records.len(), 1);
        assert_eq!(snapshot.mutation, 1);
        assert_eq!(snapshot.records[0].completed_bytes(), 1024);
        assert_eq!(snapshot.progress[&record.key].speed, 0.0);
    }
}
