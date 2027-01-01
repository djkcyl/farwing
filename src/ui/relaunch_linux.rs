//! 系统唤醒后让控制中心原地重启一次。
//!
//! NVIDIA 驱动在一次睡眠之后，睡前建好的 GPU 设备再也写不快（见
//! `platform::graphics::resume_invalidates_device`）：控制中心和它所有观看窗口
//! 共用这个设备，唤醒后界面和视频都只剩几帧。新进程不受影响，而 egui 不保留
//! 贴图像素，没法在进程里换一个设备再把字体、缩略图、壁纸重新传上去，所以
//! 唤醒后走和托盘「退出」同一条收尾路径，再用同一个程序重新执行自己。
//!
//! 睡眠时所有连接本来就已经结束（`platform::suspend`），重启不会多断掉什么；
//! 被控在线会在新进程里几秒后恢复。窗口原来开着的话，新进程照样打开它。
use std::sync::atomic::{AtomicBool, Ordering};

/// 唤醒后请求过一次重启，事件循环退出后由 `main` 执行。
static REQUESTED: AtomicBool = AtomicBool::new(false);
/// 退出时主窗口是否开着：开着的话，重启后的进程不带 `--background`。
static VISIBLE: AtomicBool = AtomicBool::new(false);

/// 控制中心启动时登记：之后每次唤醒，若界面用的是会被睡眠拖慢的设备就重启。
pub(super) fn install() {
    crate::platform::suspend::on_resume(|| {
        if !crate::platform::graphics::resume_invalidates_device()
            || REQUESTED.swap(true, Ordering::AcqRel)
        {
            return;
        }
        tracing::info!("系统已唤醒，重启控制中心以换用新的 GPU 设备");
        if super::window_manager::send(super::window_manager::Request::Exit).is_err() {
            REQUESTED.store(false, Ordering::Release);
            tracing::warn!("控制中心没有接受退出请求，唤醒后不重启");
        }
    });
}

/// 退出请求到达时记下主窗口是否开着。
pub(super) fn note_visible(visible: bool) {
    if REQUESTED.load(Ordering::Acquire) {
        VISIBLE.store(visible, Ordering::Release);
    }
}

/// 事件循环退出后：要重启时给出新进程的参数。
pub(crate) fn take() -> Option<Vec<&'static str>> {
    if !REQUESTED.swap(false, Ordering::AcqRel) {
        return None;
    }
    Some(if VISIBLE.load(Ordering::Acquire) {
        vec!["gui"]
    } else {
        vec!["gui", "--background"]
    })
}
