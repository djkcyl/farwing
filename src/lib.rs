//! OpenUUYC: UU protocol interoperability and Windows application composition.

#[cfg(not(windows))]
compile_error!("OpenUUYC currently supports Windows only");

pub const APP_NAME: &str = "OpenUUYC";
pub(crate) const VIEWER_TITLE_PREFIX: &str = "OpenUUYC — ";

/// Erase the future type before passing to Tokio spawn/JoinSet so all spawns
/// with the same output type share a single `tokio::runtime::task::Harness`
/// monomorphization and unwind table (~2 MB smaller binary, hotter L1i).
#[inline]
pub fn box_fut<T, F>(future: F) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>
where
    F: std::future::Future<Output = T> + Send + 'static,
{
    Box::pin(future)
}

#[inline]
pub fn spawn_boxed<T, F>(future: F) -> tokio::task::JoinHandle<T>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    tokio::spawn(box_fut(future))
}

/// Type-erased `tokio::task::spawn_blocking`: collapses all blocking tasks
/// into a single `BlockingTask` harness + unwind table regardless of closure
/// or return type (~0.9 MB smaller binary).
#[inline]
pub async fn spawn_blocking_erased<T, F>(f: F) -> Result<T, tokio::task::JoinError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let boxed: Box<dyn FnOnce() -> Box<dyn std::any::Any + Send> + Send> =
        Box::new(move || Box::new(f()));
    let raw = tokio::task::spawn_blocking(boxed).await?;
    Ok(*raw
        .downcast::<T>()
        .expect("spawn_blocking_erased type mismatch"))
}

/// Type-erased `tokio::task::spawn_blocking` returning a `JoinHandle<T>` for
/// callers that hold or abort the handle instead of immediately awaiting it.
#[inline]
pub fn spawn_blocking_boxed<T, F>(f: F) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let boxed: Box<dyn FnOnce() -> T + Send> = Box::new(f);
    tokio::task::spawn_blocking(boxed)
}

/// Build a bounded multi-thread Tokio runtime (2..=4 workers) for async I/O
/// orchestration. Media capture, encode, decode, render, and audio run on
/// dedicated OS threads, so spawning 16-20 Tokio workers wastes RAM and startup.
pub fn build_io_runtime(thread_name: &'static str) -> std::io::Result<tokio::runtime::Runtime> {
    let workers = std::thread::available_parallelism()
        .map_or(2, |n| n.get().clamp(2, 4));
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_name(thread_name)
        .enable_all()
        .build()
}

pub mod account;
pub mod application;
pub mod diagnostics;
pub mod features;
mod lifecycle;
pub mod mcp;
pub mod media;
pub mod protocol;
pub mod session;
pub(crate) mod storage;
pub mod transport;

pub mod plugins;
mod ui;

mod platform;
