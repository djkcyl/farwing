//! Observable connection state, without a reference to a native window.
use crate::i18n::t;
use std::sync::Arc;
use std::time::Instant;

pub type ConnectionProgressReporter = Arc<dyn Fn(ConnectionProgress) + Send + Sync>;

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WallpaperSource {
    pub device_id: String,
    pub url: String,
}
impl WallpaperSource {
    pub fn new(device_id: &str, url: &str) -> Self {
        Self {
            device_id: device_id.into(),
            url: url.into(),
        }
    }
}
impl std::fmt::Debug for WallpaperSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WallpaperSource").finish_non_exhaustive()
    }
}

const CONNECTION_PROGRESS_STEPS: u8 = 13;

#[derive(Clone, Debug)]
pub enum ConnectionProgressState {
    Working,
    Updating(Instant),
    Ready,
    Failed,
}

#[derive(Clone, Debug)]
pub struct ConnectionProgress {
    pub step: u8,
    pub title: String,
    pub detail: String,
    pub state: ConnectionProgressState,
    /// The other side ended the session (rather than it failing).
    pub ended: bool,
    pub background: Option<WallpaperSource>,
    /// An automatic reconnection is waiting; the user may skip the wait.
    pub retry: Option<RetryNow>,
}

/// Ends the current wait of an automatic reconnection ("Retry now").
#[derive(Clone, Debug, Default)]
pub struct RetryNow(std::sync::Arc<tokio::sync::Notify>);

impl RetryNow {
    pub fn trigger(&self) {
        self.0.notify_one();
    }
    pub async fn requested(&self) {
        self.0.notified().await;
    }
}

impl ConnectionProgress {
    pub fn updating(started: Instant) -> Self {
        Self {
            state: ConnectionProgressState::Updating(started),
            ..Self::working(
                1,
                t().session.waiting_for_update,
                t().session.waiting_for_update_detail,
            )
        }
    }

    pub fn working(step: u8, title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            step,
            title: title.into(),
            detail: detail.into(),
            state: ConnectionProgressState::Working,
            ended: false,
            background: None,
            retry: None,
        }
    }

    pub fn ready(detail: impl Into<String>) -> Self {
        Self {
            step: CONNECTION_PROGRESS_STEPS,
            title: t().session.connected.to_owned(),
            detail: detail.into(),
            state: ConnectionProgressState::Ready,
            ended: false,
            background: None,
            retry: None,
        }
    }

    /// The other side ended the session; `reason` says why.
    pub fn ended(reason: impl Into<String>) -> Self {
        Self {
            title: t().session.connection_ended.to_owned(),
            ended: true,
            ..Self::failed(reason)
        }
    }

    pub fn failed(detail: impl Into<String>) -> Self {
        Self {
            step: 0,
            title: t().session.cannot_connect.to_owned(),
            detail: detail.into(),
            state: ConnectionProgressState::Failed,
            ended: false,
            background: None,
            retry: None,
        }
    }

    /// Offer "Retry now" while this progress is shown.
    pub fn with_retry(mut self, retry: &RetryNow) -> Self {
        self.retry = Some(retry.clone());
        self
    }

    /// A failure.
    pub fn from_error(error: &anyhow::Error) -> Self {
        Self::failed(format!("{error:#}"))
    }
}

impl ConnectionProgress {
    pub fn target(device_id: &str, url: &str) -> Self {
        Self::background(WallpaperSource::new(device_id, url))
    }

    pub fn background(source: WallpaperSource) -> Self {
        Self {
            background: Some(source),
            ..Self::working(0, "", "")
        }
    }
}

pub fn report_progress(
    reporter: Option<&ConnectionProgressReporter>,
    step: u8,
    title: impl Into<String>,
    detail: impl Into<String>,
) {
    if let Some(reporter) = reporter {
        reporter(ConnectionProgress::working(step, title, detail));
    }
}
