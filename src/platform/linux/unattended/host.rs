//! `OpenUUYC service host`：在登录界面上被控的子进程。
//!
//! 由 [`super::service`] 以同一个系统用户拉起，环境里只有登录界面的 `DISPLAY`。
//! 它就是 Windows resident 的精简版：恢复服务保存的账号、上线、断了按设备的
//! 退避重试，被踢下线就不再重试；SIGTERM 下线退出。登录界面给的授权由服务
//! 管：属主关掉这项功能时服务自己撤销，服务重启、控制中心暂时接管时留着。
use crate::account::client::AuthenticatedClient;
use crate::session::{
    device_session::DeviceRuntime,
    host_client::HostClient,
    presence::{ActivePresence, PresenceEvent, PresenceState},
};
use anyhow::{Context, Result, ensure};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub(crate) fn run() -> Result<()> {
    ensure!(
        crate::platform::host_service::resident::is_owner(),
        "登录界面被控子进程只能由服务启动"
    );
    // SAFETY: 只读当前进程的 uid。
    ensure!(
        unsafe { libc::geteuid() } == super::service::service_uid()?,
        "登录界面被控子进程只能以 {} 用户运行",
        super::USER
    );
    std::env::var("DISPLAY").context("没有登录界面的 DISPLAY")?;
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(serve());
    if let Err(error) = &result {
        tracing::warn!(error = %format!("{error:#}"), "登录界面被控结束");
    }
    result
}

async fn serve() -> Result<()> {
    let stop = CancellationToken::new();
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let stop = stop.clone();
        tokio::spawn(async move {
            tokio::select! { _ = terminate.recv() => (), _ = interrupt.recv() => () }
            stop.cancel();
        });
    }
    // 没有同步过来的身份时绝不能启动：DeviceRuntime 会新建一个，等于凭空多注册
    // 一台设备。
    ensure!(
        crate::account::auth::unattended::present()?,
        "服务还没有可用的账号"
    );
    let device = DeviceRuntime::start()?;
    let result = host(&device, &stop).await;
    device.close().await;
    result
}

/// seat0 now shows a user's session rather than the login screen.
fn user_logged_in() -> bool {
    super::logind::seat0_active()
        .ok()
        .flatten()
        .is_some_and(|session| session.class == "user")
}

async fn host(device: &DeviceRuntime, stop: &CancellationToken) -> Result<()> {
    while !stop.is_cancelled() {
        let client = HostClient::from(Arc::new(
            AuthenticatedClient::from_saved_session_with_device(device.handle())
                .context("无法恢复服务保存的账号")?,
        ));
        let preparation = CancellationToken::new();
        let preparing = {
            let host = client.host.clone();
            let cancelled = preparation.clone();
            tokio::spawn(async move { host.prepare_startup(cancelled).await })
        };
        let presence = ActivePresence::start(client.clone());
        let mut kicked = false;
        loop {
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(200)) => (),
            }
            while let Ok(event) = presence.events.try_recv() {
                match event {
                    PresenceEvent::State(state) => tracing::info!(
                        state = match state {
                            PresenceState::Connecting => "正在连接",
                            PresenceState::Online => "在线",
                            PresenceState::Reconnecting => "正在重连",
                            PresenceState::Offline => "离线",
                        },
                        "登录界面在线状态"
                    ),
                    PresenceEvent::Warning(error) => tracing::warn!(%error, "登录界面在线"),
                    _ => (),
                }
            }
            if presence.task.is_finished() {
                break;
            }
        }
        // Stopped because someone logged in: the connection cannot follow to
        // the desktop (another process, another display), so tell the
        // controller the session changed; OpenUUYC controllers then wait for
        // the desktop's control center and rejoin by themselves.
        if stop.is_cancelled() && user_logged_in() {
            client.host.announce_session_change().await;
        }
        preparation.cancel();
        let _ = preparing.await;
        client.host.retire();
        if presence.task.is_finished() {
            let result = presence
                .task
                .await
                .unwrap_or_else(|error| Err(error.into()));
            kicked = result
                .as_ref()
                .err()
                .and_then(|e| e.downcast_ref::<crate::transport::signal::SignalFailure>())
                .is_some_and(|e| matches!(e, crate::transport::signal::SignalFailure::Kicked));
            if let Err(error) = &result {
                tracing::warn!(error = %format!("{error:#}"), "登录界面在线中断");
            }
        } else {
            presence.close().await;
        }
        client.close().await;
        // 同一台设备在别处上线（控制中心抢先了）时不要和它互踢，等服务来停。
        if kicked {
            tracing::info!("登录界面的在线被别处接替，等待服务处理");
            stop.cancelled().await;
            break;
        }
        if stop.is_cancelled() {
            break;
        }
        let delay = device.handle().startup_retry_delay().await?;
        tokio::select! {
            _ = stop.cancelled() => break,
            _ = tokio::time::sleep(delay) => (),
        }
    }
    Ok(())
}
