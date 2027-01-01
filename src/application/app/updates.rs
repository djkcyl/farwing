//! Public release checks, silent background download, Ed25519 verification, and
//! zero-UAC update orchestration — independent of UU login and device sessions.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

#[cfg(windows)]
pub(crate) mod apply;
#[cfg(windows)]
mod download;
#[cfg(windows)]
pub(crate) mod package;
mod settings;
mod version;
use version::ReleaseVersion;

// Repository identity survives the OpenUUYC -> Farwing rename. Name-based API
// URLs return 301, while this client deliberately does not follow redirects.
// Windows and Linux publish to the same repository; their tags tell them apart
// (v<version> and v<version>-linux.<n>, see `version::ReleaseVersion`).
const LATEST_RELEASE: &str = "https://api.github.com/repositories/1364197594/releases/latest";
const RELEASE_LIST: &str = "https://api.github.com/repositories/1364197594/releases";
pub(super) const PROJECT: &str = "https://github.com/djkcyl/farwing";
pub(super) const RELEASES: &str = "https://github.com/djkcyl/farwing/releases";
const RETRY_INTERVAL: Duration = Duration::from_secs(10);
// On Windows boot, network interfaces and local proxy tools (e.g. Clash) often
// take 15-60s to come online. Keep the initial automatic retries silent so boot
// timing does not flash false-positive update errors, then continue quiet
// background recovery even after an error is surfaced.
const STARTUP_SILENT_RETRIES: u32 = 3;
const DOWNLOAD_SILENT_RETRIES: u32 = 3;
const CHECK_BACKOFF_SECS: &[u64] = &[10, 20, 40, 60, 120, 300, 900, 1800];
const DOWNLOAD_BACKOFF_SECS: &[u64] = &[10, 20, 40, 60, 120, 300, 900];
const RATE_LIMIT_DEFAULT_SECS: u64 = 900;
const RATE_LIMIT_MIN_SECS: u64 = 60;
const RATE_LIMIT_MAX_SECS: u64 = 3600;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CheckTrigger {
    #[default]
    Startup,
    AutoRetry,
    Manual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckFailureKind {
    Transient,
    RateLimited(Option<Duration>),
    Permanent,
}

#[derive(Debug)]
struct CheckFailure {
    message: String,
    kind: CheckFailureKind,
}

impl CheckFailure {
    fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: CheckFailureKind::Transient,
        }
    }

    fn rate_limited(message: impl Into<String>, retry_after: Option<Duration>) -> Self {
        Self {
            message: message.into(),
            kind: CheckFailureKind::RateLimited(retry_after),
        }
    }

    fn permanent(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: CheckFailureKind::Permanent,
        }
    }
}

fn check_retry_delay(attempt: u32) -> Duration {
    let index = attempt
        .saturating_sub(1)
        .min((CHECK_BACKOFF_SECS.len() - 1) as u32) as usize;
    Duration::from_secs(CHECK_BACKOFF_SECS[index])
}

fn download_retry_delay(attempt: u32) -> Duration {
    let index = attempt
        .saturating_sub(1)
        .min((DOWNLOAD_BACKOFF_SECS.len() - 1) as u32) as usize;
    Duration::from_secs(DOWNLOAD_BACKOFF_SECS[index])
}

fn rate_limit_retry_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    if let Some(delay) = retry_after {
        return delay.clamp(
            Duration::from_secs(RATE_LIMIT_MIN_SECS),
            Duration::from_secs(RATE_LIMIT_MAX_SECS),
        );
    }
    if attempt <= 1 {
        Duration::from_secs(RATE_LIMIT_DEFAULT_SECS)
    } else {
        Duration::from_secs((RATE_LIMIT_DEFAULT_SECS * 2).min(RATE_LIMIT_MAX_SECS))
    }
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let secs = raw.trim().parse::<u64>().ok()?;
    Some(Duration::from_secs(
        secs.clamp(RATE_LIMIT_MIN_SECS, RATE_LIMIT_MAX_SECS),
    ))
}

/// In-app signed package download & zero-UAC self-replacement is Windows-only;
/// Linux builds are installed and upgraded via distribution packages (deb / AUR).
pub(super) const SELF_UPDATE_SUPPORTED: bool = cfg!(windows);

pub(super) fn version_label() -> &'static str {
    let version = option_env!("OPENUUYC_RELEASE_TAG")
        .filter(|tag| !tag.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    version.strip_prefix('v').unwrap_or(version)
}

pub(crate) fn current_version_display() -> String {
    let label = version_label();
    let code = option_env!("OPENUUYC_BUILD_CODE").unwrap_or("");
    if code.is_empty() {
        format!("v{label}")
    } else {
        format!("v{label} ({code})")
    }
}

#[derive(Clone, Debug)]
pub(super) struct ReleaseInfo {
    pub version: String,
    pub url: String,
    pub notes: String,
    pub published: Option<String>,
    pub prerelease: bool,
    #[cfg(windows)]
    asset: Option<download::AssetSpec>,
}

impl ReleaseInfo {
    pub fn can_self_update(&self) -> bool {
        #[cfg(windows)]
        {
            self.asset.is_some() && openuuyc_bootstrap::release::official_public_key().is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

#[derive(Debug)]
pub(super) enum State {
    Checking,
    Current,
    Ahead,
    Available {
        info: ReleaseInfo,
        download_error: Option<String>,
    },
    #[cfg_attr(
        not(windows),
        allow(
            dead_code,
            reason = "Only Windows downloads signed in-app update packages."
        )
    )]
    Downloading {
        info: ReleaseInfo,
        downloaded: u64,
        total: u64,
        bytes_per_sec: f64,
        verifying: bool,
        silent: bool,
    },
    #[cfg_attr(
        not(windows),
        allow(
            dead_code,
            reason = "Only Windows installs signed in-app update packages."
        )
    )]
    ReadyToInstall {
        info: ReleaseInfo,
        package_path: PathBuf,
        apply_error: Option<String>,
    },
    #[cfg_attr(
        not(windows),
        allow(
            dead_code,
            reason = "Only Windows applies signed in-app update packages."
        )
    )]
    Applying {
        info: ReleaseInfo,
        started: Instant,
    },
    NoRelease,
    Failed(String),
}

impl State {
    pub fn release_info(&self) -> Option<&ReleaseInfo> {
        match self {
            Self::Available { info, .. }
            | Self::Downloading { info, .. }
            | Self::ReadyToInstall { info, .. }
            | Self::Applying { info, .. } => Some(info),
            _ => None,
        }
    }
}

pub(super) struct UpdateCheck {
    pub state: State,
    pub dialog_open: bool,
    notified_version: Option<String>,
    #[cfg(windows)]
    notified_ready_version: Option<String>,
    pending: Option<Receiver<std::result::Result<State, CheckFailure>>>,
    cancel: Option<oneshot::Sender<()>>,
    check_trigger: CheckTrigger,
    check_retry_attempts: u32,
    check_retry_at: Option<Instant>,
    #[cfg(windows)]
    download_rx: Option<Receiver<download::DownloadEvent>>,
    #[cfg(windows)]
    download_cancel: Option<oneshot::Sender<()>>,
    download_retry_attempts: u32,
    download_retry_at: Option<Instant>,
    download_auto_retry_suppressed: bool,
    #[cfg(windows)]
    apply_rx: Option<Receiver<Result<apply::ApplyOutcome, String>>>,
    retry_at: Instant,
    settings: settings::Settings,
    pub settings_error: Option<String>,
}

impl UpdateCheck {
    pub fn start(ctx: &egui::Context) -> Self {
        #[cfg(windows)]
        std::thread::Builder::new()
            .name("update-cache-cleanup".into())
            .spawn(|| package::cleanup_old_downloads(env!("CARGO_PKG_VERSION")))
            .ok();
        let (settings, settings_error) = match settings::Settings::load() {
            Ok(settings) => (settings, None),
            Err(error) => (Default::default(), Some(format!("{error:#}"))),
        };
        let mut check = Self {
            state: State::Checking,
            dialog_open: false,
            notified_version: None,
            #[cfg(windows)]
            notified_ready_version: None,
            pending: None,
            cancel: None,
            check_trigger: CheckTrigger::Startup,
            check_retry_attempts: 0,
            check_retry_at: None,
            #[cfg(windows)]
            download_rx: None,
            #[cfg(windows)]
            download_cancel: None,
            download_retry_attempts: 0,
            download_retry_at: None,
            download_auto_retry_suppressed: false,
            #[cfg(windows)]
            apply_rx: None,
            retry_at: Instant::now(),
            settings,
            settings_error,
        };
        check.start_check(CheckTrigger::Startup, ctx);
        check
    }

    pub fn allow_prerelease(&self) -> bool {
        self.settings.allow_prerelease
    }

    #[cfg_attr(
        not(windows),
        allow(dead_code, reason = "Silent download setting is Windows-only.")
    )]
    pub fn auto_download(&self) -> bool {
        self.settings.auto_download
    }

    pub fn is_applying(&self) -> bool {
        matches!(self.state, State::Applying { .. })
    }

    pub fn is_check_in_flight(&self) -> bool {
        self.pending.is_some()
    }

    pub fn next_check_retry_wait(&self) -> Option<u64> {
        let at = self.check_retry_at?;
        Some(
            at.saturating_duration_since(Instant::now())
                .as_secs_f64()
                .ceil()
                .max(1.0) as u64,
        )
    }

    pub fn release_label(&self) -> &'static str {
        if self.allow_prerelease() {
            "可用版本"
        } else {
            "正式版"
        }
    }

    pub fn set_allow_prerelease(&mut self, allow: bool, ctx: &egui::Context) -> Result<()> {
        if allow == self.allow_prerelease() {
            return Ok(());
        }
        let next = settings::Settings {
            allow_prerelease: allow,
            ..self.settings
        };
        if let Err(error) = next.save() {
            self.settings_error = Some(format!("{error:#}"));
            return Err(error);
        }
        self.change_channel(next);
        self.request(ctx);
        Ok(())
    }

    #[cfg_attr(
        not(windows),
        allow(dead_code, reason = "Silent download setting is Windows-only.")
    )]
    pub fn set_auto_download(&mut self, enabled: bool, ctx: &egui::Context) -> Result<()> {
        if enabled == self.auto_download() {
            return Ok(());
        }
        let next = settings::Settings {
            auto_download: enabled,
            ..self.settings
        };
        if let Err(error) = next.save() {
            self.settings_error = Some(format!("{error:#}"));
            return Err(error);
        }
        self.settings = next;
        self.settings_error = None;
        if !enabled {
            self.clear_download_retry();
        } else {
            self.download_auto_retry_suppressed = false;
            if let State::Available { info, .. } = &self.state
                && info.can_self_update()
            {
                self.start_download(true, ctx);
            }
        }
        Ok(())
    }

    fn clear_download_retry(&mut self) {
        self.download_retry_attempts = 0;
        self.download_retry_at = None;
    }

    fn change_channel(&mut self, next: settings::Settings) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        self.cancel_download_task();
        self.clear_download_retry();
        self.download_auto_retry_suppressed = false;
        self.pending = None;
        self.check_retry_attempts = 0;
        self.check_retry_at = None;
        self.settings = next;
        self.settings_error = None;
        self.dialog_open = false;
        self.notified_version = None;
        #[cfg(windows)]
        {
            self.notified_ready_version = None;
        }
        self.state = State::Checking;
        self.retry_at = Instant::now();
    }

    fn cancel_download_task(&mut self) {
        #[cfg(windows)]
        {
            if let Some(cancel) = self.download_cancel.take() {
                let _ = cancel.send(());
            }
            self.download_rx = None;
        }
    }

    pub fn request(&mut self, ctx: &egui::Context) {
        self.start_check(CheckTrigger::Manual, ctx);
    }

    fn start_check(&mut self, trigger: CheckTrigger, ctx: &egui::Context) {
        if self.pending.is_some() || self.is_applying() {
            return;
        }
        if trigger == CheckTrigger::Manual && Instant::now() < self.retry_at {
            return;
        }
        self.check_retry_at = None;
        match trigger {
            CheckTrigger::Manual => {
                self.cancel_download_task();
                self.clear_download_retry();
                self.download_auto_retry_suppressed = false;
                self.check_retry_attempts = 0;
                self.retry_at = Instant::now() + RETRY_INTERVAL;
            }
            CheckTrigger::Startup => {
                self.check_retry_attempts = 0;
                self.retry_at = Instant::now() + RETRY_INTERVAL;
            }
            CheckTrigger::AutoRetry => {
                // Keep manual check responsive and avoid clearing State::Failed
                // during silent retries so error notices never re-popup.
            }
        }
        let (tx, rx) = mpsc::channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let ctx = ctx.clone();
        let allow_prerelease = self.allow_prerelease();
        let worker = std::thread::Builder::new()
            .name("release-check".into())
            .spawn(move || {
                let result = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        let result = runtime.block_on(async {
                            tokio::select! {
                                biased;
                                _ = cancel_rx => None,
                                result = tokio::time::timeout(Duration::from_secs(25), latest(allow_prerelease)) =>
                                    Some(match result {
                                        Ok(inner) => inner,
                                        Err(_) => Err(CheckFailure::transient("更新检查超时")),
                                    }),
                            }
                        });
                        runtime.shutdown_background();
                        result
                    }
                    Err(error) => Some(Err(CheckFailure::permanent(format!(
                        "无法启动更新检查：{error}"
                    )))),
                };
                if let Some(result) = result {
                    let _ = tx.send(result);
                    ctx.request_repaint();
                }
            });
        match worker {
            Ok(_) => {
                self.pending = Some(rx);
                self.cancel = Some(cancel_tx);
                self.check_trigger = trigger;
                if trigger != CheckTrigger::AutoRetry {
                    self.state = State::Checking;
                }
            }
            Err(error) => {
                if trigger != CheckTrigger::AutoRetry || !matches!(self.state, State::Failed(_)) {
                    self.state = State::Failed(format!("无法启动更新检查：{error}"));
                }
            }
        }
    }

    #[cfg(windows)]
    pub fn start_download(&mut self, silent: bool, ctx: &egui::Context) {
        self.start_download_internal(silent, true, ctx);
    }

    #[cfg(windows)]
    fn start_download_internal(&mut self, silent: bool, reset_retries: bool, ctx: &egui::Context) {
        let info = match &self.state {
            State::Available { info, .. } => info.clone(),
            _ => return,
        };
        if reset_retries {
            self.clear_download_retry();
            self.download_auto_retry_suppressed = false;
        } else {
            self.download_retry_at = None;
        }
        let Some(asset) = info.asset.clone() else {
            self.state = State::Available {
                info,
                download_error: Some(
                    "该版本未提供 Windows x86_64 安装包，请使用浏览器查看。".into(),
                ),
            };
            return;
        };
        // Fast path: already downloaded and signature-verified in cache.
        if let Ok(cached) = package::cached_package_path(&info.version)
            && cached.is_file()
            && package::verify_signed_package(&cached, Some(env!("CARGO_PKG_VERSION")))
                .is_ok_and(|env| env.version == info.version)
        {
            self.clear_download_retry();
            let version = info.version.clone();
            self.state = State::ReadyToInstall {
                info,
                package_path: cached,
                apply_error: None,
            };
            if !silent {
                self.notified_ready_version = Some(version);
                self.dialog_open = true;
            } else {
                self.notify_ready_once(&version);
            }
            return;
        }
        self.cancel_download_task();
        let total = asset.size;
        match download::spawn_download(asset, silent, ctx.clone()) {
            Ok((rx, cancel)) => {
                self.download_rx = Some(rx);
                self.download_cancel = Some(cancel);
                self.state = State::Downloading {
                    info,
                    downloaded: 0,
                    total,
                    bytes_per_sec: 0.0,
                    verifying: false,
                    silent,
                };
            }
            Err(error) => {
                self.state = State::Available {
                    info,
                    download_error: Some(format!("{error:#}")),
                };
            }
        }
    }

    #[cfg(not(windows))]
    pub fn start_download(&mut self, _silent: bool, _ctx: &egui::Context) {}

    pub fn cancel_download(&mut self) {
        self.cancel_download_task();
        self.clear_download_retry();
        self.download_auto_retry_suppressed = true;
        if let State::Downloading { info, .. } = &self.state {
            self.state = State::Available {
                info: info.clone(),
                download_error: None,
            };
        }
    }

    #[cfg(windows)]
    pub fn start_apply(&mut self, ctx: &egui::Context) {
        let (info, package_path) = match &self.state {
            State::ReadyToInstall {
                info, package_path, ..
            } => (info.clone(), package_path.clone()),
            _ => return,
        };
        self.dialog_open = false;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let apply_path = package_path.clone();
        let worker = std::thread::Builder::new()
            .name("release-apply".into())
            .spawn(move || {
                let res = apply::apply_verified_package(&apply_path).map_err(|e| format!("{e:#}"));
                let _ = tx.send(res);
                ctx.request_repaint();
            });
        match worker {
            Ok(_) => {
                self.apply_rx = Some(rx);
                self.state = State::Applying {
                    info,
                    started: Instant::now(),
                };
            }
            Err(error) => {
                self.state = State::ReadyToInstall {
                    info,
                    package_path,
                    apply_error: Some(format!("无法启动更新安装线程：{error}")),
                };
                self.dialog_open = true;
            }
        }
    }

    #[cfg(not(windows))]
    pub fn start_apply(&mut self, _ctx: &egui::Context) {}

    fn notify_once(&mut self, version: &str) {
        if self.notified_version.as_deref() != Some(version) {
            self.notified_version = Some(version.to_owned());
            self.dialog_open = true;
        }
    }

    #[cfg(windows)]
    fn notify_ready_once(&mut self, version: &str) {
        if self.notified_ready_version.as_deref() != Some(version) {
            self.notified_ready_version = Some(version.to_owned());
            self.notified_version = Some(version.to_owned());
            self.dialog_open = true;
        }
    }

    #[cfg(windows)]
    pub fn fail_apply(&mut self, error: String) {
        if let State::Applying { info, .. } = &self.state {
            let info = info.clone();
            let path = package::cached_package_path(&info.version).unwrap_or_default();
            self.apply_rx = None;
            self.state = State::ReadyToInstall {
                info,
                package_path: path,
                apply_error: Some(error),
            };
            self.dialog_open = true;
        }
    }

    #[cfg(not(windows))]
    pub fn fail_apply(&mut self, _error: String) {}

    fn handle_check_failure(&mut self, failure: CheckFailure) {
        match failure.kind {
            CheckFailureKind::Permanent => {
                tracing::warn!(
                    error = %failure.message,
                    trigger = ?self.check_trigger,
                    "release check failed permanently"
                );
                self.check_retry_at = None;
                if !matches!(
                    (self.check_trigger, &self.state),
                    (CheckTrigger::AutoRetry, State::Failed(_))
                ) {
                    self.state = State::Failed(failure.message);
                }
            }
            CheckFailureKind::RateLimited(retry_after) => {
                self.check_retry_attempts = self.check_retry_attempts.saturating_add(1);
                let delay = rate_limit_retry_delay(self.check_retry_attempts, retry_after);
                self.check_retry_at = Some(Instant::now() + delay);
                tracing::warn!(
                    error = %failure.message,
                    trigger = ?self.check_trigger,
                    attempt = self.check_retry_attempts,
                    retry_in_secs = delay.as_secs(),
                    "release check rate-limited; scheduling background retry"
                );
                if !matches!(
                    (self.check_trigger, &self.state),
                    (CheckTrigger::AutoRetry, State::Failed(_))
                ) {
                    self.state = State::Failed(failure.message);
                }
            }
            CheckFailureKind::Transient => {
                self.check_retry_attempts = self.check_retry_attempts.saturating_add(1);
                let delay = check_retry_delay(self.check_retry_attempts);
                self.check_retry_at = Some(Instant::now() + delay);
                let keep_silent_checking = matches!(
                    self.check_trigger,
                    CheckTrigger::Startup | CheckTrigger::AutoRetry
                ) && matches!(self.state, State::Checking)
                    && self.check_retry_attempts <= STARTUP_SILENT_RETRIES;
                tracing::warn!(
                    error = %failure.message,
                    trigger = ?self.check_trigger,
                    attempt = self.check_retry_attempts,
                    retry_in_secs = delay.as_secs(),
                    silent_grace = keep_silent_checking,
                    "release check failed; scheduling automatic retry"
                );
                if !keep_silent_checking
                    && !matches!(
                        (self.check_trigger, &self.state),
                        (CheckTrigger::AutoRetry, State::Failed(_))
                    )
                {
                    self.state = State::Failed(failure.message);
                }
            }
        }
    }

    #[cfg(windows)]
    fn handle_download_failure(
        &mut self,
        info: ReleaseInfo,
        silent: bool,
        message: String,
        retryable: bool,
    ) {
        let version = info.version.clone();
        if retryable && self.auto_download() && !self.download_auto_retry_suppressed {
            self.download_retry_attempts = self.download_retry_attempts.saturating_add(1);
            let delay = download_retry_delay(self.download_retry_attempts);
            self.download_retry_at = Some(Instant::now() + delay);
            let suppress_dialog = silent && self.download_retry_attempts <= DOWNLOAD_SILENT_RETRIES;
            tracing::warn!(
                version = %version,
                silent,
                attempt = self.download_retry_attempts,
                retry_in_secs = delay.as_secs(),
                suppress_dialog,
                error = %message,
                "release download failed; scheduling automatic retry"
            );
            if suppress_dialog {
                self.state = State::Available {
                    info,
                    download_error: None,
                };
                return;
            }
        } else {
            self.download_retry_at = None;
        }
        self.state = State::Available {
            info,
            download_error: Some(message),
        };
        if silent {
            // Silent download exhausted initial quiet retries (or hit a permanent/signature
            // failure): notify user once so they can retry or use browser download.
            self.notify_once(&version);
        } else {
            self.dialog_open = true;
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        // 1. Poll release check
        if let Some(rx) = &self.pending {
            let received = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err(CheckFailure::transient("更新检查未完成")))
                }
            };
            if let Some(result) = received {
                self.pending = None;
                self.cancel = None;
                match result {
                    Ok(next_state) => {
                        self.check_retry_attempts = 0;
                        self.check_retry_at = None;
                        self.clear_download_retry();
                        self.download_auto_retry_suppressed = false;
                        self.state = next_state;
                        match &self.state {
                            #[cfg(windows)]
                            State::ReadyToInstall { info, .. } => {
                                let version = info.version.clone();
                                self.notify_ready_once(&version);
                            }
                            State::Available { info, .. } => {
                                let can_self_update = info.can_self_update();
                                let version = info.version.clone();
                                if self.auto_download() && can_self_update {
                                    self.start_download(true, ctx);
                                } else {
                                    self.notify_once(&version);
                                }
                            }
                            _ => {}
                        }
                    }
                    Err(failure) => {
                        self.handle_check_failure(failure);
                    }
                }
            }
        }

        #[cfg(windows)]
        // 2. Poll active download
        if let Some(rx) = self.download_rx.take() {
            let mut keep = true;
            loop {
                match rx.try_recv() {
                    Ok(download::DownloadEvent::Progress {
                        downloaded,
                        total,
                        bytes_per_sec,
                    }) => {
                        if let State::Downloading {
                            downloaded: d,
                            total: t,
                            bytes_per_sec: speed,
                            ..
                        } = &mut self.state
                        {
                            *d = downloaded;
                            if total > 0 {
                                *t = total;
                            }
                            *speed = bytes_per_sec;
                        }
                    }
                    Ok(download::DownloadEvent::Verifying) => {
                        if let State::Downloading { verifying, .. } = &mut self.state {
                            *verifying = true;
                        }
                    }
                    Ok(download::DownloadEvent::Ready { path }) => {
                        keep = false;
                        self.download_cancel = None;
                        self.clear_download_retry();
                        self.download_auto_retry_suppressed = false;
                        if let State::Downloading { info, silent, .. } = &self.state {
                            let info = info.clone();
                            let silent = *silent;
                            let version = info.version.clone();
                            self.state = State::ReadyToInstall {
                                info,
                                package_path: path,
                                apply_error: None,
                            };
                            if !silent {
                                self.notified_ready_version = Some(version.clone());
                                self.notified_version = Some(version);
                                self.dialog_open = true;
                            } else {
                                self.notify_ready_once(&version);
                            }
                        }
                        break;
                    }
                    Ok(download::DownloadEvent::Cancelled) => {
                        keep = false;
                        self.download_cancel = None;
                        if let State::Downloading { info, .. } = &self.state {
                            self.state = State::Available {
                                info: info.clone(),
                                download_error: None,
                            };
                        }
                        break;
                    }
                    Ok(download::DownloadEvent::Failed { message, retryable }) => {
                        keep = false;
                        self.download_cancel = None;
                        if let State::Downloading { info, silent, .. } = &self.state {
                            let info = info.clone();
                            let silent = *silent;
                            self.handle_download_failure(info, silent, message, retryable);
                        }
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        keep = false;
                        self.download_cancel = None;
                        if let State::Downloading { info, silent, .. } = &self.state {
                            let info = info.clone();
                            let silent = *silent;
                            self.handle_download_failure(
                                info,
                                silent,
                                "下载任务意外中断，请重试。".into(),
                                true,
                            );
                        }
                        break;
                    }
                }
            }
            if keep {
                self.download_rx = Some(rx);
            }
        }

        #[cfg(windows)]
        // 3. Poll apply result
        if let Some(rx) = &self.apply_rx {
            let received = match rx.try_recv() {
                Ok(res) => Some(res),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err("更新启动任务意外中断".into())),
            };
            if let Some(result) = received {
                self.apply_rx = None;
                match result {
                    Ok(apply::ApplyOutcome::ExitForUpdate) => {
                        super::instance::mark_update_exit();
                        let _ = crate::ui::window_manager::send(
                            crate::ui::window_manager::Request::Exit,
                        );
                    }
                    Ok(apply::ApplyOutcome::ElevatedInstallerLaunched) => {
                        // Keep the local "正在更新" overlay visible until the elevated
                        // installer sends ExitForUpdate to close this GUI cleanly.
                    }
                    Err(error) => {
                        if let State::Applying { info, .. } = &self.state {
                            let info = info.clone();
                            let path =
                                package::cached_package_path(&info.version).unwrap_or_default();
                            self.state = State::ReadyToInstall {
                                info,
                                package_path: path,
                                apply_error: Some(error),
                            };
                            self.dialog_open = true;
                        }
                    }
                }
            }
        }

        // 4. Fire due automatic retries (release check and background download).
        let now = Instant::now();
        if self.pending.is_none()
            && !self.is_applying()
            && self.check_retry_at.is_some_and(|at| now >= at)
        {
            self.start_check(CheckTrigger::AutoRetry, ctx);
        }
        #[cfg(windows)]
        if self.download_rx.is_none()
            && self.pending.is_none()
            && !self.is_applying()
            && !self.dialog_open
            && self.auto_download()
            && !self.download_auto_retry_suppressed
            && self.download_retry_at.is_some_and(|at| now >= at)
            && matches!(&self.state, State::Available { info, .. } if info.asset.is_some())
            && openuuyc_bootstrap::release::official_public_key().is_some()
        {
            self.start_download_internal(true, false, ctx);
        }
    }

    pub fn retry_wait(&self) -> u64 {
        self.retry_at
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            .ceil() as u64
    }
}

impl Drop for UpdateCheck {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        #[cfg(windows)]
        if let Some(cancel) = self.download_cancel.take() {
            let _ = cancel.send(());
        }
    }
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    #[cfg(windows)]
    size: u64,
    #[cfg(windows)]
    browser_download_url: String,
    #[cfg(windows)]
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    body: Option<String>,
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[cfg(target_os = "linux")]
fn has_linux_assets(assets: &[ReleaseAsset]) -> bool {
    assets.iter().any(|asset| {
        let name = asset.name.as_str();
        name.ends_with(".deb") || name.ends_with("-linux.tar.zst")
    })
}

#[cfg(not(target_os = "linux"))]
fn has_linux_assets(_assets: &[ReleaseAsset]) -> bool {
    false
}

async fn latest(allow_prerelease: bool) -> std::result::Result<State, CheckFailure> {
    let client = crate::transport::http_client()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(12))
        .user_agent(concat!("OpenUUYC/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("无法创建更新检查连接")
        .map_err(|error| CheckFailure::transient(format!("{error:#}")))?;
    // The repository's latest release is the Windows one (Linux releases are
    // published with make_latest off), so Linux always reads the list.
    if !allow_prerelease && !cfg!(target_os = "linux") {
        return match fetch(&client, LATEST_RELEASE, 512 * 1024).await? {
            Some(body) => release_state(&body, version_label())
                .map_err(|error| CheckFailure::transient(format!("{error:#}"))),
            None => Ok(State::NoRelease),
        };
    }
    let mut releases = Vec::new();
    let mut total_bytes = 0usize;
    for page in 1..=10 {
        let url = format!("{RELEASE_LIST}?per_page=100&page={page}");
        let Some(body) = fetch(&client, &url, 2 * 1024 * 1024).await? else {
            if page == 1 {
                return Ok(State::NoRelease);
            }
            return Err(CheckFailure::transient("GitHub 版本列表读取不完整，请重试"));
        };
        total_bytes += body.len();
        if total_bytes > 8 * 1024 * 1024 {
            return Err(CheckFailure::permanent("GitHub 版本列表过大"));
        }
        let batch: Vec<Release> = serde_json::from_slice(&body)
            .context("无法解析 GitHub 版本列表")
            .map_err(|error| CheckFailure::transient(format!("{error:#}")))?;
        let complete = batch.len() < 100;
        releases.extend(batch);
        if complete {
            return select_release(releases, version_label(), allow_prerelease)
                .map_err(|error| CheckFailure::permanent(format!("{error:#}")));
        }
    }
    Err(CheckFailure::permanent("GitHub 版本列表过长，未完成检查"))
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    maximum_bytes: usize,
) -> std::result::Result<Option<Vec<u8>>, CheckFailure> {
    let mut response = crate::transport::http::send(
        crate::transport::http::Operation::Update,
        client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10"),
    )
    .await
    .context("无法连接 GitHub，请检查网络后重试")
    .map_err(|error| CheckFailure::transient(format!("{error:#}")))?;
    match response.status() {
        reqwest::StatusCode::NOT_FOUND => return Ok(None),
        reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::TOO_MANY_REQUESTS => {
            return Err(CheckFailure::rate_limited(
                "GitHub 暂时限制请求，请稍后重试",
                parse_retry_after(response.headers()),
            ));
        }
        status if status == reqwest::StatusCode::REQUEST_TIMEOUT || status.is_server_error() => {
            let msg = match response
                .error_for_status_ref()
                .context("GitHub 更新检查失败")
            {
                Ok(_) => format!("GitHub 更新接口返回 HTTP {status}"),
                Err(error) => format!("{error:#}"),
            };
            return Err(CheckFailure::transient(msg));
        }
        status if !status.is_success() => {
            let msg = match response
                .error_for_status_ref()
                .context("GitHub 更新检查失败")
            {
                Ok(_) => format!("GitHub 更新接口返回意外 HTTP 状态：{status}"),
                Err(error) => format!("{error:#}"),
            };
            return Err(CheckFailure::permanent(msg));
        }
        _ => {}
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("读取版本信息失败")
        .map_err(|error| CheckFailure::transient(format!("{error:#}")))?
    {
        if body.len() + chunk.len() > maximum_bytes {
            return Err(CheckFailure::permanent("GitHub 版本信息过大"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

fn select_release(releases: Vec<Release>, current: &str, allow_prerelease: bool) -> Result<State> {
    let selected = releases
        .into_iter()
        .filter_map(|release| {
            if release.draft || release.published_at.is_none() {
                return None;
            }
            let version = ReleaseVersion::parse_for_platform(
                &release.tag_name,
                cfg!(target_os = "linux"),
                has_linux_assets(&release.assets),
            )
            .ok()?;
            if !allow_prerelease && (release.prerelease || !version.base.pre.is_empty()) {
                return None;
            }
            Some((version, release))
        })
        .max_by(|(a, ra), (b, rb)| {
            a.cmp_precedence(b)
                .then_with(|| rb.prerelease.cmp(&ra.prerelease))
        });
    match selected {
        Some((version, release)) => state_for_release(release, version, current),
        None => Ok(State::NoRelease),
    }
}

fn release_state(body: &[u8], current: &str) -> Result<State> {
    let release: Release = serde_json::from_slice(body).context("无法解析 GitHub 版本信息")?;
    ensure!(
        !release.draft && !release.prerelease,
        "GitHub 未返回正式版本"
    );
    let version = ReleaseVersion::parse_for_platform(
        &release.tag_name,
        cfg!(target_os = "linux"),
        has_linux_assets(&release.assets),
    )
    .context("GitHub 正式版本号格式不正确")?;
    ensure!(version.base.pre.is_empty(), "GitHub 最新版本不是正式版本");
    state_for_release(release, version, current)
}

#[cfg(windows)]
fn match_windows_asset(version: &str, assets: Vec<ReleaseAsset>) -> Option<download::AssetSpec> {
    let expected_name = package::package_filename(version);
    let asset = assets
        .into_iter()
        .find(|a| a.name.eq_ignore_ascii_case(&expected_name))?;
    let parsed_url = url::Url::parse(&asset.browser_download_url).ok()?;
    if !download::is_allowed_download_url(&parsed_url) {
        return None;
    }
    let sha256_digest = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase);
    Some(download::AssetSpec {
        version: version.to_owned(),
        file_name: expected_name,
        download_url: asset.browser_download_url,
        size: asset.size,
        sha256_digest,
    })
}

fn state_for_release(release: Release, version: ReleaseVersion, current: &str) -> Result<State> {
    let current_ver = ReleaseVersion::current(current, cfg!(target_os = "linux"))
        .context("当前程序版本号格式不正确")?;
    match version.cmp_precedence(&current_ver) {
        std::cmp::Ordering::Equal => Ok(State::Current),
        std::cmp::Ordering::Less => Ok(State::Ahead),
        std::cmp::Ordering::Greater => {
            let mut url = url::Url::parse(RELEASES)?;
            url.path_segments_mut()
                .expect("GitHub base URL")
                .push("tag")
                .push(&release.tag_name);
            let version_str = release
                .tag_name
                .strip_prefix('v')
                .unwrap_or(&release.tag_name)
                .to_owned();
            #[cfg(windows)]
            let asset = match_windows_asset(&version_str, release.assets);
            let info = ReleaseInfo {
                prerelease: release.prerelease || !version.base.pre.is_empty(),
                version: version_str.clone(),
                url: url.to_string(),
                notes: release.body.unwrap_or_default(),
                published: release.published_at.and_then(|value| {
                    chrono::DateTime::parse_from_rfc3339(&value)
                        .ok()
                        .map(|date| date.format("%Y-%m-%d").to_string())
                }),
                #[cfg(windows)]
                asset,
            };
            // If this exact release was already silently downloaded & verified in cache,
            // transition directly to ReadyToInstall without re-downloading.
            #[cfg(windows)]
            if let Ok(cached) = package::cached_package_path(&version_str)
                && cached.is_file()
                && package::verify_signed_package(&cached, Some(current))
                    .is_ok_and(|env| env.version == version_str)
            {
                return Ok(State::ReadyToInstall {
                    info,
                    package_path: cached,
                    apply_error: None,
                });
            }
            Ok(State::Available {
                info,
                download_error: None,
            })
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn release(tag: &str, prerelease: bool) -> Release {
        Release {
            tag_name: tag.to_owned(),
            draft: false,
            prerelease,
            body: Some("release notes".into()),
            published_at: Some("2026-10-31T00:00:00Z".into()),
            assets: Vec::new(),
        }
    }

    fn unified_release(tag: &str, prerelease: bool) -> Release {
        Release {
            tag_name: tag.to_owned(),
            draft: false,
            prerelease,
            body: Some("release notes".into()),
            published_at: Some("2026-10-31T00:00:00Z".into()),
            assets: vec![ReleaseAsset {
                name: format!("openuuyc_{}_amd64.deb", tag.trim_start_matches('v')),
            }],
        }
    }

    #[test]
    fn unified_all_platform_release_updates_linux_when_linux_assets_present() {
        let state = select_release(
            vec![
                unified_release("v1.0.2-beta.27", true),
                release("v1.0.2-beta.28", true), // Windows-only (no Linux assets)
            ],
            "1.0.2-beta.25-linux.1",
            true,
        )
        .unwrap();
        let State::Available { info, .. } = state else {
            panic!("expected unified Linux update");
        };
        assert_eq!(info.version, "1.0.2-beta.27");
        assert!(matches!(
            select_release(
                vec![unified_release("v1.0.2-beta.27", true)],
                "1.0.2-beta.27",
                true,
            )
            .unwrap(),
            State::Current
        ));
    }

    #[test]
    fn same_linux_build_does_not_prompt_to_update() {
        let state = select_release(
            vec![release("v1.0.2-beta.5-linux.10", true)],
            "1.0.2-beta.5-linux.10",
            true,
        )
        .unwrap();
        assert!(matches!(state, State::Current));
    }

    #[test]
    fn next_linux_build_is_selected_numerically() {
        let state = select_release(
            vec![
                release("v1.0.2-beta.5-linux.10", true),
                release("v1.0.2-beta.5-linux.9", true),
                release("v9.0.0", false),
            ],
            "1.0.2-beta.5-linux.9",
            true,
        )
        .unwrap();
        let State::Available { info, .. } = state else {
            panic!("expected a Linux update");
        };
        assert_eq!(info.version, "1.0.2-beta.5-linux.10");
        assert_eq!(
            info.url,
            "https://github.com/djkcyl/farwing/releases/tag/v1.0.2-beta.5-linux.10"
        );
        assert!(info.prerelease);
    }

    #[test]
    fn stable_linux_release_is_available_on_stable_channel() {
        let state = select_release(
            vec![release("v1.0.3-linux.1", false)],
            "1.0.2-beta.5-linux.10",
            false,
        )
        .unwrap();
        assert!(matches!(
            state,
            State::Available {
                info: ReleaseInfo {
                    prerelease: false,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn stable_endpoint_accepts_linux_build_suffix() {
        let body = br#"{"tag_name":"v1.0.3-linux.1","draft":false,"prerelease":false,"published_at":"2026-10-31T00:00:00Z"}"#;
        assert!(matches!(
            release_state(body, "1.0.2-beta.5-linux.10").unwrap(),
            State::Available {
                info: ReleaseInfo {
                    prerelease: false,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn stable_channel_excludes_linux_betas() {
        let state = select_release(
            vec![release("v1.0.3-beta.1-linux.1", true)],
            "1.0.2-linux.1",
            false,
        )
        .unwrap();
        assert!(matches!(state, State::NoRelease));
    }

    #[test]
    fn older_linux_build_does_not_request_a_downgrade() {
        let state = select_release(
            vec![release("v1.0.2-beta.5-linux.9", true)],
            "1.0.2-beta.5-linux.10",
            true,
        )
        .unwrap();
        assert!(matches!(state, State::Ahead));
    }
}
