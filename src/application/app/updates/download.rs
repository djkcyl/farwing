//! Streaming HTTPS release downloader with strict redirect allowlist, idle timeout,
//! GitHub SHA-256 digest verification, and embedded Ed25519 signature verification.
use super::package;
use anyhow::{Context, Result};
use openuuyc_bootstrap::release::MAX_PACKAGE_BYTES;
use sha2::{Digest, Sha256};
use std::{
    fs::OpenOptions,
    io::Write,
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    sync::mpsc::Sender,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

const ALLOWED_DOWNLOAD_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];
const MAX_REDIRECTS: usize = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(25);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(120);
const MANUAL_RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub(super) struct AssetSpec {
    pub version: String,
    pub file_name: String,
    pub download_url: String,
    pub size: u64,
    pub sha256_digest: Option<String>,
}

pub(super) enum DownloadEvent {
    Progress {
        downloaded: u64,
        total: u64,
        bytes_per_sec: f64,
    },
    Verifying,
    Ready {
        path: PathBuf,
    },
    Failed {
        message: String,
        retryable: bool,
    },
    Cancelled,
}

#[derive(Debug)]
enum DownloadError {
    Retryable(anyhow::Error),
    Permanent(anyhow::Error),
    Cancelled,
}

impl DownloadError {
    fn retryable(error: impl Into<anyhow::Error>) -> Self {
        Self::Retryable(error.into())
    }

    fn permanent(error: impl Into<anyhow::Error>) -> Self {
        Self::Permanent(error.into())
    }
}

fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

fn classify_request_error(error: reqwest::Error, context: &'static str) -> DownloadError {
    // Custom redirect policy rejections (too many redirects / disallowed host)
    // must not be retried blindly.
    if error.is_redirect() {
        DownloadError::permanent(anyhow::Error::new(error).context(context))
    } else {
        DownloadError::retryable(anyhow::Error::new(error).context(context))
    }
}

pub(super) fn is_allowed_download_url(url: &url::Url) -> bool {
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    ALLOWED_DOWNLOAD_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

pub(super) fn spawn_download(
    spec: AssetSpec,
    silent: bool,
    ctx: egui::Context,
) -> Result<(
    std::sync::mpsc::Receiver<DownloadEvent>,
    oneshot::Sender<()>,
)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (cancel_tx, cancel_rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("release-download".into())
        .spawn(move || {
            let outcome = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => {
                    let res = runtime.block_on(async {
                        tokio::select! {
                            biased;
                            _ = cancel_rx => Err(DownloadError::Cancelled),
                            res = download_with_manual_retry(&spec, silent, &tx, &ctx) => res,
                        }
                    });
                    runtime.shutdown_background();
                    res
                }
                Err(error) => Err(DownloadError::permanent(
                    anyhow::Error::new(error).context("无法启动更新下载任务"),
                )),
            };
            match outcome {
                Ok(path) => {
                    let _ = tx.send(DownloadEvent::Ready { path });
                }
                Err(DownloadError::Cancelled) => {
                    let _ = tx.send(DownloadEvent::Cancelled);
                }
                Err(DownloadError::Retryable(error)) => {
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        retryable = true,
                        "release download failed"
                    );
                    let _ = tx.send(DownloadEvent::Failed {
                        message: format!("{error:#}"),
                        retryable: true,
                    });
                }
                Err(DownloadError::Permanent(error)) => {
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        retryable = false,
                        "release download failed"
                    );
                    let _ = tx.send(DownloadEvent::Failed {
                        message: format!("{error:#}"),
                        retryable: false,
                    });
                }
            }
            ctx.request_repaint();
        })
        .context("无法创建更新下载线程")?;
    Ok((rx, cancel_tx))
}

async fn download_with_manual_retry(
    spec: &AssetSpec,
    silent: bool,
    tx: &Sender<DownloadEvent>,
    ctx: &egui::Context,
) -> std::result::Result<PathBuf, DownloadError> {
    // Silent background downloads rely on UpdateCheck's timer-driven backoff so
    // no worker thread stays parked between attempts. Manual downloads perform
    // one quick in-flight retry to smooth over transient proxy/network resets.
    let max_attempts = if silent { 1 } else { 2 };
    for attempt in 1..=max_attempts {
        match download_and_verify(spec, tx, ctx).await {
            Ok(path) => return Ok(path),
            Err(DownloadError::Retryable(error)) if attempt < max_attempts => {
                tracing::warn!(
                    attempt,
                    error = %format!("{error:#}"),
                    "manual release download hit transient error; retrying shortly"
                );
                let _ = tx.send(DownloadEvent::Progress {
                    downloaded: 0,
                    total: spec.size,
                    bytes_per_sec: 0.0,
                });
                ctx.request_repaint();
                tokio::time::sleep(MANUAL_RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("max_attempts is always >= 1")
}

fn build_download_client() -> Result<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("更新下载重定向次数过多");
        }
        if !is_allowed_download_url(attempt.url()) {
            return attempt.error("更新下载重定向目标不在允许的白名单域名内");
        }
        attempt.follow()
    });
    crate::transport::http_client()
        .https_only(true)
        .redirect(policy)
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(concat!("OpenUUYC/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("无法创建更新下载连接")
}

async fn download_and_verify(
    spec: &AssetSpec,
    tx: &Sender<DownloadEvent>,
    ctx: &egui::Context,
) -> std::result::Result<PathBuf, DownloadError> {
    if !package::is_valid_update_filename(&spec.file_name) {
        return Err(DownloadError::permanent(anyhow::anyhow!(
            "更新包文件名无效"
        )));
    }
    let parsed_url = url::Url::parse(&spec.download_url)
        .context("更新包下载地址无效")
        .map_err(DownloadError::permanent)?;
    if !is_allowed_download_url(&parsed_url) {
        return Err(DownloadError::permanent(anyhow::anyhow!(
            "更新包下载地址不在受信任域名内"
        )));
    }
    let max_bytes = MAX_PACKAGE_BYTES + 16384;
    if spec.size > max_bytes {
        return Err(DownloadError::permanent(anyhow::anyhow!(
            "更新包体积超出允许上限"
        )));
    }

    let dir = package::updates_dir().map_err(DownloadError::permanent)?;
    std::fs::create_dir_all(&dir)
        .context("无法创建更新缓存目录")
        .map_err(DownloadError::permanent)?;
    let final_path = dir.join(&spec.file_name);

    // Reuse an already-downloaded, fully signature-verified package on disk.
    if final_path.is_file()
        && let Ok(env) =
            package::verify_signed_package(&final_path, Some(env!("CARGO_PKG_VERSION")))
        && env.version == spec.version
    {
        return Ok(final_path);
    }

    let partial_path = dir.join(format!(
        "OpenUUYC-v{}-{}.partial",
        spec.version,
        uuid::Uuid::new_v4().simple()
    ));
    let _cleanup = PartialGuard(partial_path.clone());

    let client = build_download_client().map_err(DownloadError::retryable)?;
    let mut response = tokio::time::timeout(
        CONNECT_TIMEOUT + Duration::from_secs(15),
        client
            .get(parsed_url)
            .header("Accept", "application/octet-stream")
            .send(),
    )
    .await
    .map_err(|_| DownloadError::retryable(anyhow::anyhow!("连接更新服务器超时，请检查网络后重试")))?
    .map_err(|error| {
        classify_request_error(
            error,
            "无法连接 GitHub 下载更新包，请检查网络或使用浏览器下载",
        )
    })?;

    if !response.status().is_success() {
        let status = response.status();
        let error = anyhow::anyhow!("下载更新包失败（HTTP {status}）");
        return Err(if is_retryable_status(status) {
            DownloadError::retryable(error)
        } else {
            DownloadError::permanent(error)
        });
    }
    if let Some(len) = response.content_length() {
        if len > max_bytes {
            return Err(DownloadError::permanent(anyhow::anyhow!(
                "更新包响应体积超出允许上限"
            )));
        }
        if spec.size > 0 && len != spec.size {
            return Err(DownloadError::permanent(anyhow::anyhow!(
                "更新包体积与发布信息不一致"
            )));
        }
    }
    let total = if spec.size > 0 {
        spec.size
    } else {
        response.content_length().unwrap_or(0)
    };

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&partial_path)
        .context("无法创建更新下载临时文件")
        .map_err(DownloadError::permanent)?;

    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let started = Instant::now();
    let mut last_report = Instant::now() - PROGRESS_INTERVAL;

    while let Some(chunk) = tokio::time::timeout(CHUNK_IDLE_TIMEOUT, response.chunk())
        .await
        .map_err(|_| {
            DownloadError::retryable(anyhow::anyhow!("下载更新包超时（网络长时间无响应）"))
        })?
        .map_err(|error| {
            DownloadError::retryable(anyhow::Error::new(error).context("读取更新包数据流失败"))
        })?
    {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > max_bytes {
            return Err(DownloadError::permanent(anyhow::anyhow!(
                "更新包大小超出允许上限"
            )));
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .context("写入更新包缓存失败")
            .map_err(DownloadError::permanent)?;
        if last_report.elapsed() >= PROGRESS_INTERVAL {
            let elapsed = started.elapsed().as_secs_f64().max(0.05);
            let _ = tx.send(DownloadEvent::Progress {
                downloaded,
                total,
                bytes_per_sec: downloaded as f64 / elapsed,
            });
            ctx.request_repaint();
            last_report = Instant::now();
        }
    }
    file.sync_all()
        .context("刷盘更新包缓存失败")
        .map_err(DownloadError::permanent)?;
    drop(file);

    if spec.size > 0 && downloaded != spec.size {
        return Err(DownloadError::retryable(anyhow::anyhow!(
            "更新包下载不完整，请重试"
        )));
    }
    let actual_sha256 = format!("{:x}", hasher.finalize());
    if let Some(expected_digest) = &spec.sha256_digest
        && !actual_sha256.eq_ignore_ascii_case(expected_digest)
    {
        return Err(DownloadError::permanent(anyhow::anyhow!(
            "更新包 SHA-256 校验失败，文件可能已损坏"
        )));
    }

    let _ = tx.send(DownloadEvent::Verifying);
    ctx.request_repaint();

    let envelope = package::verify_signed_package(&partial_path, Some(env!("CARGO_PKG_VERSION")))
        .context("更新包签名校验未通过（仅支持官方已签名发布包的自动更新，可改用浏览器手动下载）")
        .map_err(DownloadError::permanent)?;
    if envelope.version != spec.version {
        return Err(DownloadError::permanent(anyhow::anyhow!(
            "更新包签名版本（v{}）与目标版本（v{}）不匹配",
            envelope.version,
            spec.version
        )));
    }

    move_replace(&partial_path, &final_path)
        .context("保存已校验更新包失败")
        .map_err(DownloadError::permanent)?;
    Ok(final_path)
}

struct PartialGuard(PathBuf);
impl Drop for PartialGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

fn move_replace(from: &Path, to: &Path) -> Result<()> {
    use windows::{
        Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        },
        core::PCWSTR,
    };
    let from_w: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to_w: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        MoveFileExW(
            PCWSTR(from_w.as_ptr()),
            PCWSTR(to_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )?;
    }
    Ok(())
}
