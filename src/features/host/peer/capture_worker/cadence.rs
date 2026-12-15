//! Admission clock for the latest unencoded image, with high-resolution
//! downsampling on high-refresh monitors and VSync pass-through at native FPS.
use std::time::{Duration, Instant};

/// Snap tolerance when downsampling a high-refresh source (e.g. 540Hz -> 60fps).
/// Avoids rejecting a frame 0.1-0.5ms early and overshooting by 1-2ms on `AcquireNextFrame(1)`.
const DOWNSAMPLE_SNAP: Duration = Duration::from_micros(600);
/// Wake slightly before `next` so `AcquireNextFrame` captures the latest accumulated
/// DWM present right on the cadence boundary instead of burning GPU copies mid-interval.
const WAIT_LEAD: Duration = Duration::from_micros(500);
/// Cap any single pre-capture sleep so cancel/keyframe/settings changes stay responsive.
const MAX_WAIT_SLICE: Duration = Duration::from_millis(16);

#[cfg(target_os = "windows")]
struct WaitTimer(Option<windows::Win32::Foundation::HANDLE>);

#[cfg(target_os = "windows")]
impl Default for WaitTimer {
    fn default() -> Self {
        use windows::Win32::System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW,
            SYNCHRONIZATION_SYNCHRONIZE, TIMER_MODIFY_STATE,
        };
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_MODIFY_STATE.0 | SYNCHRONIZATION_SYNCHRONIZE.0,
            )
        }
        .ok();
        Self(handle)
    }
}

#[cfg(target_os = "windows")]
impl WaitTimer {
    fn sleep(&self, duration: Duration) {
        use windows::Win32::System::Threading::{
            INFINITE, SetWaitableTimerEx, WaitForSingleObject,
        };
        if duration.is_zero() {
            return;
        }
        let Some(handle) = self.0 else {
            std::thread::sleep(duration);
            return;
        };
        let ticks = duration
            .as_nanos()
            .div_ceil(100)
            .clamp(1, i64::MAX as u128) as i64;
        let due = -ticks;
        let ok = unsafe { SetWaitableTimerEx(handle, &due, 0, None, None, None, 0).is_ok() };
        if ok {
            unsafe {
                let _ = WaitForSingleObject(handle, INFINITE);
            }
        } else {
            std::thread::sleep(duration);
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WaitTimer {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(handle);
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
#[derive(Default)]
struct WaitTimer;

#[cfg(not(target_os = "windows"))]
impl WaitTimer {
    fn sleep(&self, duration: Duration) {
        if !duration.is_zero() {
            std::thread::sleep(duration);
        }
    }
}

#[derive(Default)]
pub(super) struct Cadence {
    fps: u32,
    source_fps: u32,
    next: Option<Instant>,
    timer: WaitTimer,
}

impl Cadence {
    pub fn reset(&mut self) {
        self.next = None;
    }

    pub fn configure(&mut self, fps: u32, source_fps: u32) {
        let fps = fps.max(1);
        self.source_fps = source_fps;
        if self.fps != fps {
            self.fps = fps;
            self.reset();
        }
    }

    fn period(&self) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.fps.max(1)))
    }

    fn native_vsync(&self) -> bool {
        self.source_fps > 0 && self.fps >= self.source_fps
    }

    /// When downsampling a higher-refresh monitor (e.g. 540Hz -> 60fps), sleep
    /// on a high-resolution timer until right before the next admission deadline
    /// so DXGI Desktop Duplication coalesces intermediate DWM presents without
    /// wasting 8-9 full-frame GPU copies per encoded frame.
    pub fn wait_before_capture(&self, now: Instant, pending: bool, keyframe_due: bool) {
        if pending || keyframe_due || self.native_vsync() {
            return;
        }
        let Some(next) = self.next else {
            return;
        };
        let target = next.checked_sub(WAIT_LEAD).unwrap_or(next);
        let remaining = target.saturating_duration_since(now);
        if remaining >= Duration::from_micros(300) {
            self.timer.sleep(remaining.min(MAX_WAIT_SLICE));
        }
    }

    /// Acquire the newest image while waiting, but wake in time to deliver a
    /// pending image even if the desktop does not present another one.
    pub fn timeout(&self, now: Instant, pending: bool, idle: Option<Instant>) -> u32 {
        let due = if pending {
            Some(self.next.unwrap_or(now))
        } else {
            idle.map(|at| self.next.map_or(at, |next| next.max(at)))
        };
        due.map_or(50, |due| {
            due.saturating_duration_since(now)
                .as_nanos()
                .div_ceil(1_000_000)
                .min(50) as u32
        })
    }

    pub fn take(&mut self, now: Instant) -> bool {
        let period = self.period();
        let snap = if self.native_vsync() {
            // Let monitor VSync pace directly without beat-frequency double-waits,
            // while still rejecting sub-quarter-period duplicate presents.
            period / 4
        } else {
            DOWNSAMPLE_SNAP
        };
        if self.next.is_some_and(|at| now + snap < at) {
            return false;
        }
        self.next = Some(if self.native_vsync() {
            now + period
        } else {
            match self.next {
                Some(at) if at + period > now + snap => at + period,
                _ => now + period,
            }
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downsample_snaps_near_deadline_without_overshoot() {
        let mut cadence = Cadence::default();
        cadence.configure(60, 540);
        let t0 = Instant::now();
        assert!(cadence.take(t0));
        // Mid-interval (8ms) is rejected.
        assert!(!cadence.take(t0 + Duration::from_millis(8)));
        // 0.4ms early (16.26ms vs 16.67ms) snaps cleanly without forcing AcquireNextFrame(1).
        let t1 = t0 + Duration::from_micros(16_260);
        assert!(cadence.take(t1));
        // Phase stays locked to the 16.67ms grid (next is ~33.33ms, not shifted early).
        assert!(!cadence.take(t0 + Duration::from_millis(32)));
        assert!(cadence.take(t0 + Duration::from_micros(32_900)));
    }

    #[test]
    fn native_vsync_avoids_beat_double_wait() {
        let mut cadence = Cadence::default();
        cadence.configure(60, 60);
        let t0 = Instant::now();
        assert!(cadence.take(t0));
        // Duplicate present 5ms later is rejected.
        assert!(!cadence.take(t0 + Duration::from_millis(5)));
        // VSync jitter arriving 1.5ms early (15.2ms) passes straight through.
        assert!(cadence.take(t0 + Duration::from_micros(15_200)));
    }
}
