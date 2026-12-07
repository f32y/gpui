//! Per-second digest of frame pacing, emitted at info level while enabled.
//!
//! Collection is off until [`set_enabled`] turns it on, so a disabled run pays
//! one relaxed atomic load per recorded event and writes nothing. Hot paths
//! that would need a clock read check [`start_timer`] or [`enabled`] first.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use gpui_scheduler::Instant;

const REPORT_INTERVAL: Duration = Duration::from_secs(1);
const DEFAULT_VSYNC_INTERVAL_US: u64 = 16_667;

/// A frame interval past this multiple of the display's is visible as a stutter.
const LONG_FRAME_FACTOR: u32 = 3;

/// Sample count, total and maximum of one timing series, in microseconds.
#[derive(Clone, Copy)]
struct Series {
    count: u64,
    total_us: u64,
    max_us: u64,
}

impl Series {
    const EMPTY: Self = Self {
        count: 0,
        total_us: 0,
        max_us: 0,
    };

    fn add(&mut self, duration: Duration) {
        let us = duration.as_micros() as u64;
        self.count += 1;
        self.total_us += us;
        self.max_us = self.max_us.max(us);
    }

    fn avg_ms(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.total_us as f64 / self.count as f64 / 1000.0
        }
    }

    fn max_ms(&self) -> f64 {
        self.max_us as f64 / 1000.0
    }
}

struct Stats {
    window_started: Option<Instant>,
    last_present: Option<Instant>,
    armed_at: Option<Instant>,
    frames: u64,
    throttled: u64,
    long_frames: u64,
    redraws_requested: u64,
    vsync_ticks: u64,
    vsync_short_waits: u64,
    dirty_views: u64,
    refreshes: u64,
    primitives: u64,
    draw: Series,
    present: Series,
    gpu_wait: Series,
    interval: Series,
    arm_lag: Series,
    main_tasks: Series,
    window_msgs: Series,
}

impl Stats {
    const fn new() -> Self {
        Self {
            window_started: None,
            last_present: None,
            armed_at: None,
            frames: 0,
            throttled: 0,
            long_frames: 0,
            redraws_requested: 0,
            vsync_ticks: 0,
            vsync_short_waits: 0,
            dirty_views: 0,
            refreshes: 0,
            primitives: 0,
            draw: Series::EMPTY,
            present: Series::EMPTY,
            gpu_wait: Series::EMPTY,
            interval: Series::EMPTY,
            arm_lag: Series::EMPTY,
            main_tasks: Series::EMPTY,
            window_msgs: Series::EMPTY,
        }
    }

    fn restart(&mut self, now: Instant) {
        let last_present = self.last_present;
        let armed_at = self.armed_at;
        *self = Self::new();
        self.window_started = Some(now);
        self.last_present = last_present;
        self.armed_at = armed_at;
    }
}

static STATS: Mutex<Stats> = Mutex::new(Stats::new());
static ENABLED: AtomicBool = AtomicBool::new(false);
static VSYNC_INTERVAL_US: AtomicU64 = AtomicU64::new(DEFAULT_VSYNC_INTERVAL_US);

/// Turn collection and reporting on or off.
pub fn set_enabled(enabled: bool) {
    if ENABLED.swap(enabled, Ordering::Release) == enabled {
        return;
    }
    *STATS.lock() = Stats::new();
}

/// Whether runtime collection is currently enabled.
#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Clock state used by timed frame-statistics hooks.
pub type Timer = Instant;

/// Start a timer only while runtime collection is enabled.
#[inline]
pub fn start_timer() -> Option<Timer> {
    enabled().then(Instant::now)
}

/// Publish the display refresh interval so the digest can report the display
/// rate and classify long frames.
pub fn set_vsync_interval(interval: Duration) {
    VSYNC_INTERVAL_US.store((interval.as_micros() as u64).max(1), Ordering::Relaxed);
}

/// Record a frame request arming so the next frame can report scheduling lag.
pub fn record_frame_armed() {
    if !enabled() {
        return;
    }
    let now = Instant::now();
    STATS.lock().armed_at.get_or_insert(now);
}

/// Close out the latency of a serviced frame request.
pub fn record_request_serviced() {
    if !enabled() {
        return;
    }
    let now = Instant::now();
    let mut stats = STATS.lock();
    if let Some(armed_at) = stats.armed_at.take() {
        stats.arm_lag.add(now.saturating_duration_since(armed_at));
    }
}

/// Record one task run on the UI thread.
pub fn record_main_thread_task(duration: Duration) {
    if !enabled() {
        return;
    }
    STATS.lock().main_tasks.add(duration);
}

/// Record one non-paint window message handled on the UI thread.
pub fn record_window_message(duration: Duration) {
    if !enabled() {
        return;
    }
    STATS.lock().window_msgs.add(duration);
}

/// Record one `Window::draw` duration along with how many views were dirty.
pub fn record_draw(duration: Duration, dirty_views: usize) {
    if !enabled() {
        return;
    }
    let mut stats = STATS.lock();
    stats.draw.add(duration);
    stats.dirty_views += dirty_views as u64;
}

/// Record a draw that ran with every view cache bypassed.
pub fn record_refresh() {
    if !enabled() {
        return;
    }
    STATS.lock().refreshes += 1;
}

/// Record one present (scene submission plus swapchain present) and emit a
/// digest when the reporting interval elapses.
pub fn record_present(duration: Duration, primitives: usize) {
    if !enabled() {
        return;
    }
    let now = Instant::now();
    let mut stats = STATS.lock();
    stats.present.add(duration);
    stats.frames += 1;
    stats.primitives += primitives as u64;

    if let Some(last) = stats.last_present.replace(now) {
        let interval = now.duration_since(last);
        stats.interval.add(interval);
        let vsync_us = VSYNC_INTERVAL_US.load(Ordering::Relaxed);
        if interval.as_micros() as u64 > vsync_us * LONG_FRAME_FACTOR as u64 {
            stats.long_frames += 1;
        }
    }

    report_if_due(&mut stats, now);
}

/// Record a frame dropped by request-frame throttling.
pub fn record_throttled() {
    if !enabled() {
        return;
    }
    STATS.lock().throttled += 1;
}

/// Record time spent waiting on the compositor frame-latency handle.
pub fn record_gpu_wait(duration: Duration) {
    if !enabled() {
        return;
    }
    STATS.lock().gpu_wait.add(duration);
}

/// Record one vsync tick observed by the platform frame pump.
pub fn record_vsync_tick(short_wait: bool) {
    if !enabled() {
        return;
    }
    let now = Instant::now();
    let mut stats = STATS.lock();
    stats.vsync_ticks += 1;
    if short_wait {
        stats.vsync_short_waits += 1;
    }
    report_if_due(&mut stats, now);
}

/// Record redraws requested from armed windows on one tick.
pub fn record_redraws_requested(count: usize) {
    if !enabled() {
        return;
    }
    STATS.lock().redraws_requested += count as u64;
}

fn report_if_due(stats: &mut Stats, now: Instant) {
    let Some(started) = stats.window_started else {
        stats.window_started = Some(now);
        return;
    };

    let elapsed = now.duration_since(started);
    if elapsed < REPORT_INTERVAL {
        return;
    }

    let seconds = elapsed.as_secs_f64();
    let vsync_hz = 1_000_000.0 / VSYNC_INTERVAL_US.load(Ordering::Relaxed) as f64;

    log::info!(
        target: "frame_stats",
        "frames {:.1}/s (display {:.1}Hz) | vsync {:.1}/s (short {}) | req {:.1}/s | \
         draw avg {:.2}ms max {:.2}ms | present avg {:.2}ms max {:.2}ms | \
         gpu-wait avg {:.2}ms max {:.2}ms | interval avg {:.2}ms max {:.2}ms | \
         arm-lag avg {:.2}ms max {:.2}ms (n {}) | \
         main-busy tasks {:.0}ms/s (n {}) msgs {:.0}ms/s (n {}) | \
         long {} | throttled {} | views/frame {:.1} | refreshes {} | prims/frame {}",
        stats.frames as f64 / seconds,
        vsync_hz,
        stats.vsync_ticks as f64 / seconds,
        stats.vsync_short_waits,
        stats.redraws_requested as f64 / seconds,
        stats.draw.avg_ms(),
        stats.draw.max_ms(),
        stats.present.avg_ms(),
        stats.present.max_ms(),
        stats.gpu_wait.avg_ms(),
        stats.gpu_wait.max_ms(),
        stats.interval.avg_ms(),
        stats.interval.max_ms(),
        stats.arm_lag.avg_ms(),
        stats.arm_lag.max_ms(),
        stats.arm_lag.count,
        stats.main_tasks.total_us as f64 / 1000.0 / seconds,
        stats.main_tasks.count,
        stats.window_msgs.total_us as f64 / 1000.0 / seconds,
        stats.window_msgs.count,
        stats.long_frames,
        stats.throttled,
        stats.dirty_views as f64 / stats.frames.max(1) as f64,
        stats.refreshes,
        stats.primitives / stats.frames.max(1),
    );

    stats.restart(now);
}
