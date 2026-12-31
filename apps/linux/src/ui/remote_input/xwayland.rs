//! KWin can forward a second copy of modified keys to XWayland even when
//! Wayland shortcuts are inhibited. Only winit's original keys go to the host.
use std::{os::fd::AsFd, time::Duration};
use tokio::io::unix::AsyncFd;
use tokio_util::sync::{CancellationToken, DropGuard};
use x11rb::{
    connection::Connection as _,
    protocol::xproto::{ConnectionExt as _, GrabMode, GrabStatus},
    rust_connection::RustConnection,
};

pub(super) fn capture() -> Option<DropGuard> {
    let display = std::env::var_os("DISPLAY")?;
    if !display.as_encoded_bytes().starts_with(b":") {
        return None;
    }
    let stop = CancellationToken::new();
    let guard = stop.clone().drop_guard();
    tokio::spawn(async move {
        let _ = stop.run_until_cancelled(serve(&stop)).await;
    });
    Some(guard)
}

async fn serve(stop: &CancellationToken) {
    const FIRST_RETRY: Duration = Duration::from_millis(250);
    let mut delay = FIRST_RETRY;
    while let Err(error) = capture_once(stop.clone()).await {
        if delay == FIRST_RETRY {
            tracing::warn!(%error, "XWayland shortcut capture unavailable, retrying");
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(5));
    }
}

async fn capture_once(stop: CancellationToken) -> anyhow::Result<()> {
    let Some(conn) = tokio::task::spawn_blocking(move || grab(stop)).await?? else {
        return Ok(());
    };
    // The dedicated connection owns the grab. Dropping it releases the keyboard.
    let socket = AsyncFd::new(conn.stream().as_fd())?;
    loop {
        let mut ready = socket.readable().await?;
        while conn.poll_for_event()?.is_some() {}
        ready.clear_ready();
    }
}

fn grab(stop: CancellationToken) -> anyhow::Result<Option<RustConnection>> {
    let (conn, screen) = x11rb::connect(None)?;
    // Focus may have moved while the X server was answering.
    if !conn.query_extension(b"XWAYLAND")?.reply()?.present || stop.is_cancelled() {
        return Ok(None);
    }
    let root = conn.setup().roots[screen].root;
    let status = conn
        .grab_keyboard(
            false,
            root,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )?
        .reply()?
        .status;
    anyhow::ensure!(
        status == GrabStatus::SUCCESS,
        "XGrabKeyboard returned {status:?}"
    );
    Ok(Some(conn))
}
