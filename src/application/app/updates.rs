//! Public release checks, silent background download, Ed25519 verification, and
//! zero-UAC update orchestration — independent of UU login and device sessions.
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

pub(crate) mod apply;
mod download;
pub(crate) mod package;
mod settings;

// Repository identity survives the OpenUUYC -> Farwing rename. Name-based API
// URLs return 301, while this client deliberately does not follow redirects.
const LATEST_RELEASE: &str = "https://api.github.com/repositories/1364197594/releases/latest";
const RELEASE_LIST: &str = "https://api.github.com/repositories/1364197594/releases";
const RELEASES: &str = "https://github.com/djkcyl/farwing/releases";
const RETRY_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub(super) struct ReleaseInfo {
    pub version: String,
    pub url: String,
    pub notes: String,
    pub published: Option<String>,
    pub prerelease: bool,
    asset: Option<download::AssetSpec>,
}

impl ReleaseInfo {
    pub fn has_asset(&self) -> bool {
        self.asset.is_some()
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
    Downloading {
        info: ReleaseInfo,
        downloaded: u64,
        total: u64,
        bytes_per_sec: f64,
        verifying: bool,
        silent: bool,
    },
    ReadyToInstall {
        info: ReleaseInfo,
        package_path: PathBuf,
        apply_error: Option<String>,
    },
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
    notified_ready_version: Option<String>,
    pending: Option<Receiver<Result<State>>>,
    cancel: Option<oneshot::Sender<()>>,
    download_rx: Option<Receiver<download::DownloadEvent>>,
    download_cancel: Option<oneshot::Sender<()>>,
    apply_rx: Option<Receiver<Result<apply::ApplyOutcome, String>>>,
    retry_at: Instant,
    settings: settings::Settings,
    pub settings_error: Option<String>,
}

impl UpdateCheck {
    pub fn start(ctx: &egui::Context) -> Self {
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
            notified_ready_version: None,
            pending: None,
            cancel: None,
            download_rx: None,
            download_cancel: None,
            apply_rx: None,
            retry_at: Instant::now(),
            settings,
            settings_error,
        };
        check.request(ctx);
        check
    }

    pub fn allow_prerelease(&self) -> bool {
        self.settings.allow_prerelease
    }

    pub fn auto_download(&self) -> bool {
        self.settings.auto_download
    }

    pub fn is_applying(&self) -> bool {
        matches!(self.state, State::Applying { .. })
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
        if enabled
            && let State::Available { info, .. } = &self.state
            && info.asset.is_some()
            && openuuyc_bootstrap::release::official_public_key().is_some()
        {
            self.start_download(true, ctx);
        }
        Ok(())
    }

    fn change_channel(&mut self, next: settings::Settings) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        self.cancel_download_task();
        self.pending = None;
        self.settings = next;
        self.settings_error = None;
        self.dialog_open = false;
        self.notified_version = None;
        self.notified_ready_version = None;
        self.state = State::Checking;
        self.retry_at = Instant::now();
    }

    fn cancel_download_task(&mut self) {
        if let Some(cancel) = self.download_cancel.take() {
            let _ = cancel.send(());
        }
        self.download_rx = None;
    }

    pub fn request(&mut self, ctx: &egui::Context) {
        if self.pending.is_some() || self.is_applying() || Instant::now() < self.retry_at {
            return;
        }
        self.cancel_download_task();
        self.retry_at = Instant::now() + RETRY_INTERVAL;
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
                                    Some(result.context("更新检查超时").and_then(|r| r)),
                            }
                        });
                        runtime.shutdown_background();
                        result
                    }
                    Err(error) => Some(Err(error).context("无法启动更新检查")),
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
                self.state = State::Checking;
            }
            Err(error) => self.state = State::Failed(format!("无法启动更新检查：{error}")),
        }
    }

    pub fn start_download(&mut self, silent: bool, ctx: &egui::Context) {
        let info = match &self.state {
            State::Available { info, .. } => info.clone(),
            _ => return,
        };
        let Some(asset) = info.asset.clone() else {
            self.state = State::Available {
                info,
                download_error: Some("该版本未提供 Windows x86_64 安装包，请使用浏览器查看。".into()),
            };
            return;
        };
        // Fast path: already downloaded and signature-verified in cache.
        if let Ok(cached) = package::cached_package_path(&info.version)
            && cached.is_file()
            && package::verify_signed_package(&cached, Some(env!("CARGO_PKG_VERSION")))
                .is_ok_and(|env| env.version == info.version)
        {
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
        match download::spawn_download(asset, ctx.clone()) {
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

    pub fn cancel_download(&mut self) {
        self.cancel_download_task();
        if let State::Downloading { info, .. } = &self.state {
            self.state = State::Available {
                info: info.clone(),
                download_error: None,
            };
        }
    }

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
                let res =
                    apply::apply_verified_package(&apply_path).map_err(|e| format!("{e:#}"));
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

    fn notify_once(&mut self, version: &str) {
        if self.notified_version.as_deref() != Some(version) {
            self.notified_version = Some(version.to_owned());
            self.dialog_open = true;
        }
    }

    fn notify_ready_once(&mut self, version: &str) {
        if self.notified_ready_version.as_deref() != Some(version) {
            self.notified_ready_version = Some(version.to_owned());
            self.notified_version = Some(version.to_owned());
            self.dialog_open = true;
        }
    }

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

    pub fn poll(&mut self, ctx: &egui::Context) {
        // 1. Poll release check
        if let Some(rx) = &self.pending {
            let received = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("更新检查未完成"))),
            };
            if let Some(result) = received {
                self.pending = None;
                self.cancel = None;
                let next_state = result.unwrap_or_else(|error| {
                    tracing::warn!(error = %format!("{error:#}"), "release check failed");
                    State::Failed(format!("{error:#}"))
                });
                self.state = next_state;
                match &self.state {
                    State::ReadyToInstall { info, .. } => {
                        let version = info.version.clone();
                        self.notify_ready_once(&version);
                    }
                    State::Available { info, .. } => {
                        let has_asset = info.asset.is_some();
                        let version = info.version.clone();
                        if self.auto_download()
                            && has_asset
                            && openuuyc_bootstrap::release::official_public_key().is_some()
                        {
                            self.start_download(true, ctx);
                        } else {
                            self.notify_once(&version);
                        }
                    }
                    _ => {}
                }
            }
        }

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
                    Ok(download::DownloadEvent::Failed(message)) => {
                        keep = false;
                        self.download_cancel = None;
                        if let State::Downloading { info, silent, .. } = &self.state {
                            let info = info.clone();
                            let silent = *silent;
                            let version = info.version.clone();
                            self.state = State::Available {
                                info,
                                download_error: Some(message),
                            };
                            if silent {
                                // Silent download failed (e.g. GitHub network or unsigned build):
                                // still notify user once so they can retry or use browser download.
                                self.notify_once(&version);
                            } else {
                                self.dialog_open = true;
                            }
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
                            let version = info.version.clone();
                            self.state = State::Available {
                                info,
                                download_error: Some("下载任务意外中断，请重试。".into()),
                            };
                            if silent {
                                self.notify_once(&version);
                            } else {
                                self.dialog_open = true;
                            }
                        }
                        break;
                    }
                }
            }
            if keep {
                self.download_rx = Some(rx);
            }
        }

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
                            let path = package::cached_package_path(&info.version)
                                .unwrap_or_default();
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
        if let Some(cancel) = self.download_cancel.take() {
            let _ = cancel.send(());
        }
    }
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    size: u64,
    browser_download_url: String,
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

async fn latest(allow_prerelease: bool) -> Result<State> {
    let client = crate::transport::http_client()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(12))
        .user_agent(concat!("OpenUUYC/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("无法创建更新检查连接")?;
    if !allow_prerelease {
        return match fetch(&client, LATEST_RELEASE, 512 * 1024).await? {
            Some(body) => release_state(&body, env!("CARGO_PKG_VERSION")),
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
            bail!("GitHub 版本列表读取不完整，请重试");
        };
        total_bytes += body.len();
        ensure!(total_bytes <= 8 * 1024 * 1024, "GitHub 版本列表过大");
        let batch: Vec<Release> =
            serde_json::from_slice(&body).context("无法解析 GitHub 版本列表")?;
        let complete = batch.len() < 100;
        releases.extend(batch);
        if complete {
            return select_release(releases, env!("CARGO_PKG_VERSION"));
        }
    }
    bail!("GitHub 版本列表过长，未完成检查")
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    maximum_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    let mut response = crate::transport::http::send(
        crate::transport::http::Operation::Update,
        client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2026-03-10"),
    )
    .await
    .context("无法连接 GitHub，请检查网络后重试")?;
    match response.status() {
        reqwest::StatusCode::NOT_FOUND => return Ok(None),
        reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::TOO_MANY_REQUESTS => {
            bail!("GitHub 暂时限制请求，请稍后重试")
        }
        _ => {
            response
                .error_for_status_ref()
                .context("GitHub 更新检查失败")?;
            ensure!(
                response.status().is_success(),
                "GitHub 更新接口返回意外 HTTP 状态：{}",
                response.status()
            );
        }
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.context("读取版本信息失败")? {
        ensure!(
            body.len() + chunk.len() <= maximum_bytes,
            "GitHub 版本信息过大"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

fn select_release(releases: Vec<Release>, current: &str) -> Result<State> {
    let selected = releases
        .into_iter()
        .filter_map(|release| {
            if release.draft || release.published_at.is_none() {
                return None;
            }
            let version = semver::Version::parse(
                release
                    .tag_name
                    .strip_prefix('v')
                    .unwrap_or(&release.tag_name),
            )
            .ok()?;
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
    let version = semver::Version::parse(
        release
            .tag_name
            .strip_prefix('v')
            .unwrap_or(&release.tag_name),
    )
    .context("GitHub 正式版本号格式不正确")?;
    ensure!(version.pre.is_empty(), "GitHub 最新版本不是正式版本");
    state_for_release(release, version, current)
}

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

fn state_for_release(release: Release, version: semver::Version, current: &str) -> Result<State> {
    let current_ver = semver::Version::parse(current).context("当前程序版本号格式不正确")?;
    match version.cmp_precedence(&current_ver) {
        std::cmp::Ordering::Equal => Ok(State::Current),
        std::cmp::Ordering::Less => Ok(State::Ahead),
        std::cmp::Ordering::Greater => {
            let mut url = url::Url::parse(RELEASES)?;
            url.path_segments_mut()
                .expect("GitHub base URL")
                .push("tag")
                .push(&release.tag_name);
            let version_str = version.to_string();
            let asset = match_windows_asset(&version_str, release.assets);
            let info = ReleaseInfo {
                prerelease: release.prerelease || !version.pre.is_empty(),
                version: version_str.clone(),
                url: url.to_string(),
                notes: release.body.unwrap_or_default(),
                published: release.published_at.and_then(|value| {
                    chrono::DateTime::parse_from_rfc3339(&value)
                        .ok()
                        .map(|date| date.format("%Y-%m-%d").to_string())
                }),
                asset,
            };
            // If this exact release was already silently downloaded & verified in cache,
            // transition directly to ReadyToInstall without re-downloading.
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
