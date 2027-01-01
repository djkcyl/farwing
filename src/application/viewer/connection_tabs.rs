// The tab bar, its commands and failure states belong to the shared device
// window, which only Windows offers (`ViewerWindowMode::SHARED_AVAILABLE`);
// Linux keeps one tab per window and uses only its bookkeeping.
#![cfg_attr(not(windows), allow(dead_code))]
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConnectionTabState {
    Connecting { detail: String },
    Ready,
    Failed { detail: String },
}

impl ConnectionTabState {
    fn ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ConnectionTabCommand {
    Select(String),
    Close(String),
    Detach(String, Option<winit::dpi::PhysicalPosition<i32>>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConnectionTab {
    pub key: String,
    pub alias: String,
    pub state: ConnectionTabState,
}

#[derive(Default)]
struct ConnectionTabsState {
    tabs: Vec<ConnectionTab>,
    active: Option<String>,
    commands: VecDeque<ConnectionTabCommand>,
    dragging: Option<String>,
}

/// Shared model for the device tabs rendered by the UI thread.
///
/// The event-loop owner and the active player can both reach this model. The
/// lock is deliberately small-lived: no renderer or network operation is
/// performed while holding it.
#[derive(Clone, Default)]
pub(crate) struct ConnectionTabs {
    state: Arc<Mutex<ConnectionTabsState>>,
}

impl std::fmt::Debug for ConnectionTabs {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConnectionTabs")
            .field("tabs", &self.snapshot())
            .field("active", &self.active_key())
            .finish()
    }
}

impl ConnectionTabs {
    pub fn add(&self, key: impl Into<String>, alias: impl Into<String>) -> bool {
        let key = key.into();
        let alias = alias.into();
        let mut state = self.lock();
        if let Some(tab) = state.tabs.iter_mut().find(|tab| tab.key == key) {
            tab.alias = alias;
            return false;
        }
        if state.active.is_none() {
            state.active = Some(key.clone());
        }
        state.tabs.push(ConnectionTab {
            key,
            alias,
            state: ConnectionTabState::Connecting {
                detail: "正在连接".to_owned(),
            },
        });
        true
    }

    pub fn set_ready(&self, key: &str) -> bool {
        let mut state = self.lock();
        let Some(tab) = state.tabs.iter_mut().find(|tab| tab.key == key) else {
            return false;
        };
        tab.state = ConnectionTabState::Ready;
        if state.active.is_none() {
            state.active = Some(key.to_owned());
        }
        true
    }

    pub fn set_alias(&self, key: &str, alias: impl Into<String>) -> bool {
        let mut state = self.lock();
        let Some(tab) = state.tabs.iter_mut().find(|tab| tab.key == key) else {
            return false;
        };
        tab.alias = alias.into();
        true
    }

    pub fn set_progress(&self, key: &str, detail: impl Into<String>) -> bool {
        let mut state = self.lock();
        let Some(tab) = state.tabs.iter_mut().find(|tab| tab.key == key) else {
            return false;
        };
        tab.state = ConnectionTabState::Connecting {
            detail: detail.into(),
        };
        true
    }

    pub fn set_failed(&self, key: &str, detail: impl Into<String>) -> bool {
        let mut state = self.lock();
        let Some(tab) = state.tabs.iter_mut().find(|tab| tab.key == key) else {
            return false;
        };
        tab.state = ConnectionTabState::Failed {
            detail: detail.into(),
        };
        true
    }

    pub fn select(&self, key: &str) -> bool {
        let mut state = self.lock();
        if state.tabs.iter().find(|tab| tab.key == key).is_some() {
            state.active = Some(key.to_owned());
            true
        } else {
            false
        }
    }

    pub fn request_close(&self, key: impl Into<String>) {
        self.lock()
            .commands
            .push_back(ConnectionTabCommand::Close(key.into()));
    }

    pub fn remove(&self, key: &str) -> Option<String> {
        let mut state = self.lock();
        let index = state.tabs.iter().position(|tab| tab.key == key)?;
        let was_active = state.active.as_deref() == Some(key);
        state.tabs.remove(index);
        if !was_active {
            return state.active.clone();
        }
        let nearest_ready = state
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, tab)| tab.state.ready())
            .min_by_key(|(candidate, _)| {
                (candidate.abs_diff(index), usize::from(*candidate < index))
            })
            .map(|(_, tab)| tab.key.clone());
        let next = nearest_ready.or_else(|| {
            state
                .tabs
                .get(index)
                .or_else(|| {
                    index
                        .checked_sub(1)
                        .and_then(|previous| state.tabs.get(previous))
                })
                .map(|tab| tab.key.clone())
        });
        state.active = next.clone();
        next
    }

    pub fn active_key(&self) -> Option<String> {
        self.lock().active.clone()
    }

    pub fn snapshot(&self) -> Vec<ConnectionTab> {
        self.lock().tabs.clone()
    }

    pub fn len(&self) -> usize {
        self.lock().tabs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().tabs.is_empty()
    }

    pub fn take_command(&self) -> Option<ConnectionTabCommand> {
        self.lock().commands.pop_front()
    }

    pub fn request_select(&self, key: impl Into<String>) {
        self.lock()
            .commands
            .push_back(ConnectionTabCommand::Select(key.into()));
    }

    pub fn request_detach(
        &self,
        key: impl Into<String>,
        at: Option<winit::dpi::PhysicalPosition<i32>>,
    ) {
        self.lock()
            .commands
            .push_back(ConnectionTabCommand::Detach(key.into(), at));
    }
    pub fn insert(&self, tab: ConnectionTab) {
        let mut state = self.lock();
        if state.active.is_none() {
            state.active = Some(tab.key.clone());
        }
        state.tabs.push(tab);
    }

    pub fn set_dragging(&self, key: Option<String>) {
        self.lock().dragging = key;
    }

    /// Clears a tracked tab drag and returns true when Win32 mouse capture must
    /// be released because the pointer was released, tab count dropped to <= 1,
    /// or the dragged tab disappeared mid-drag.
    pub fn release_stale_drag(&self, primary_down: bool) -> bool {
        let mut state = self.lock();
        let Some(dragged) = state.dragging.as_deref() else {
            return false;
        };
        if !primary_down
            || state.tabs.len() <= 1
            || !state.tabs.iter().any(|tab| tab.key == dragged)
        {
            state.dragging = None;
            true
        } else {
            false
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ConnectionTabsState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}
