//! marklore patch (vendor/PATCHES.md): which display refresh each present
//! reached, read from the swap chain's frame statistics right after it, so an
//! app can tell frames shown late or twice from frames drawn late.

use std::cell::RefCell;
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, Ordering},
};

use windows::Win32::Graphics::Dxgi::{DXGI_FRAME_STATISTICS, IDXGISwapChain1};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// One present: the swap chain's present count right after it, and the
/// statistics of the last present that reached the screen (its present
/// count and the refresh it was shown on), or `None` when unavailable.
#[derive(Clone, Copy, Debug)]
pub struct PresentSample {
    pub last_present_count: u32,
    pub shown_present_count: u32,
    pub shown_refresh: u32,
    pub ok: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct FrameTiming {
    pub present_count: u32,
    pub input_qpc: i64,
    pub frame_begin_qpc: i64,
    pub present_begin_qpc: i64,
    pub present_end_qpc: i64,
    pub os_msg_age_ms: u32,
    pub shown_present_count: u32,
    pub shown_refresh: u32,
    pub sync_qpc: i64,
    pub stats_ok: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct LiveStats {
    pub last_present_count: u32,
    pub shown_present_count: u32,
    pub shown_refresh: u32,
    pub sync_qpc: i64,
    pub ok: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct DwmTiming {
    pub refresh_count: u64,
    pub vblank_qpc: i64,
    pub refresh_period_qpc: i64,
}

/// Why the Windows frame scheduler (or another caller) triggered the current frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DrawReason {
    /// Outside `WindowsWindowInner::draw_window` (e.g. scripted `simulate_next_frame`).
    Other = 0,
    /// Paced by the VSync worker (`DwmFlush` or its interval fallback sleep).
    Paced = 1,
    /// Scheduler skipped `DwmFlush` and invalidated immediately (idle wake / input).
    Immediate = 2,
    /// `draw_window` ran without a VSync-worker invalidation (OS `WM_PAINT`, show, or forced refresh).
    Refresh = 3,
}

impl DrawReason {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Paced,
            2 => Self::Immediate,
            3 => Self::Refresh,
            _ => Self::Other,
        }
    }
}

static SAMPLES: Mutex<Vec<PresentSample>> = Mutex::new(Vec::new());
static TIMINGS: Mutex<Vec<FrameTiming>> = Mutex::new(Vec::new());
static LIVE_TRACKING: AtomicBool = AtomicBool::new(false);
static PENDING_INPUT_QPC: AtomicI64 = AtomicI64::new(0);
static PENDING_MSG_AGE_MS: AtomicU32 = AtomicU32::new(0);
static LAST_FRAME_INPUT_QPC: AtomicI64 = AtomicI64::new(0);
static LAST_FRAME_BEGIN_QPC: AtomicI64 = AtomicI64::new(0);
static LAST_FRAME_MSG_AGE_MS: AtomicU32 = AtomicU32::new(0);
static LAST_PRESENT_COUNT: AtomicU32 = AtomicU32::new(0);
static PENDING_DRAW_REASON: AtomicU8 = AtomicU8::new(0);
static ACTIVE_DRAW_REASON: AtomicU8 = AtomicU8::new(0);

thread_local! {
    static LIVE_SWAP_CHAIN: RefCell<Option<IDXGISwapChain1>> = const { RefCell::new(None) };
}

pub fn qpc_now() -> i64 {
    let mut now = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut now);
    }
    now
}

pub fn qpc_frequency() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut freq = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        freq.max(1)
    })
}

pub fn qpc_to_ms(delta_ticks: i64) -> f64 {
    (delta_ticks as f64) * 1000.0 / (qpc_frequency() as f64)
}

pub fn note_input(input_qpc: i64, os_msg_age_ms: u32) {
    if input_qpc <= 0 {
        return;
    }
    if PENDING_INPUT_QPC
        .compare_exchange(0, input_qpc, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        PENDING_MSG_AGE_MS.store(os_msg_age_ms, Ordering::Release);
    }
}

pub fn note_scheduled_draw(reason: DrawReason) {
    let code = reason as u8;
    if code == 0 {
        return;
    }
    let _ = PENDING_DRAW_REASON.compare_exchange(0, code, Ordering::AcqRel, Ordering::Acquire);
}

pub fn note_frame_begin(qpc: i64, force_render: bool) {
    let scheduled = PENDING_DRAW_REASON.swap(0, Ordering::AcqRel);
    let active = if force_render {
        DrawReason::Refresh
    } else {
        match DrawReason::from_u8(scheduled) {
            DrawReason::Paced => DrawReason::Paced,
            DrawReason::Immediate => DrawReason::Immediate,
            DrawReason::Refresh | DrawReason::Other => DrawReason::Refresh,
        }
    };
    ACTIVE_DRAW_REASON.store(active as u8, Ordering::Release);
    let input_qpc = PENDING_INPUT_QPC.swap(0, Ordering::AcqRel);
    let age_ms = if input_qpc != 0 {
        PENDING_MSG_AGE_MS.swap(0, Ordering::AcqRel)
    } else {
        0
    };
    LAST_FRAME_INPUT_QPC.store(input_qpc, Ordering::Release);
    LAST_FRAME_MSG_AGE_MS.store(age_ms, Ordering::Release);
    LAST_FRAME_BEGIN_QPC.store(qpc, Ordering::Release);
}

pub fn note_frame_end() {
    ACTIVE_DRAW_REASON.store(DrawReason::Other as u8, Ordering::Release);
}

pub fn active_draw_reason() -> DrawReason {
    DrawReason::from_u8(ACTIVE_DRAW_REASON.load(Ordering::Acquire))
}

pub fn last_present_count() -> u32 {
    LAST_PRESENT_COUNT.load(Ordering::Acquire)
}

pub fn set_live_tracking(on: bool) {
    LIVE_TRACKING.store(on, Ordering::Release);
    if !on {
        clear_live_swap_chain();
    }
}

pub fn clear_live_swap_chain() {
    LIVE_SWAP_CHAIN.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

pub fn poll_live_stats() -> Option<LiveStats> {
    LIVE_SWAP_CHAIN.with(|cell| {
        let sc = cell.borrow();
        let swap_chain = sc.as_ref()?;
        let mut stats = DXGI_FRAME_STATISTICS::default();
        let ok = unsafe { swap_chain.GetFrameStatistics(&mut stats) }.is_ok();
        let last_present_count = unsafe { swap_chain.GetLastPresentCount() }.unwrap_or(0);
        Some(LiveStats {
            last_present_count,
            shown_present_count: stats.PresentCount,
            shown_refresh: stats.PresentRefreshCount,
            sync_qpc: stats.SyncQPCTime,
            ok,
        })
    })
}

pub(crate) fn record(
    swap_chain: &IDXGISwapChain1,
    present_begin_qpc: i64,
    present_end_qpc: i64,
) {
    if LIVE_TRACKING.load(Ordering::Acquire) {
        LIVE_SWAP_CHAIN.with(|cell| {
            *cell.borrow_mut() = Some(swap_chain.clone());
        });
    }
    let mut stats = DXGI_FRAME_STATISTICS::default();
    let ok = unsafe { swap_chain.GetFrameStatistics(&mut stats) }.is_ok();
    let last = unsafe { swap_chain.GetLastPresentCount() }.unwrap_or(0);
    LAST_PRESENT_COUNT.store(last, Ordering::Release);
    if let Ok(mut s) = SAMPLES.lock() {
        if s.len() >= 4096 {
            s.drain(..2048);
        }
        s.push(PresentSample {
            last_present_count: last,
            shown_present_count: stats.PresentCount,
            shown_refresh: stats.PresentRefreshCount,
            ok,
        });
    }
    if LIVE_TRACKING.load(Ordering::Acquire)
        && let Ok(mut t) = TIMINGS.lock()
    {
        if t.len() >= 4096 {
            t.drain(..2048);
        }
        t.push(FrameTiming {
            present_count: last,
            input_qpc: LAST_FRAME_INPUT_QPC.swap(0, Ordering::AcqRel),
            frame_begin_qpc: LAST_FRAME_BEGIN_QPC.load(Ordering::Acquire),
            present_begin_qpc,
            present_end_qpc,
            os_msg_age_ms: LAST_FRAME_MSG_AGE_MS.swap(0, Ordering::AcqRel),
            shown_present_count: stats.PresentCount,
            shown_refresh: stats.PresentRefreshCount,
            sync_qpc: stats.SyncQPCTime,
            stats_ok: ok,
        });
    }
}

/// The samples since the last call.
pub fn take() -> Vec<PresentSample> {
    SAMPLES.lock().map(|mut s| std::mem::take(&mut *s)).unwrap_or_default()
}

pub fn take_timings() -> Vec<FrameTiming> {
    TIMINGS.lock().map(|mut t| std::mem::take(&mut *t)).unwrap_or_default()
}

pub fn dwm_timing() -> Option<DwmTiming> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
    let mut info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut info) }.ok()?;
    let period_qpc = if info.qpcRefreshPeriod >= 1000 {
        info.qpcRefreshPeriod as i64
    } else if info.rateRefresh.uiNumerator > 0 {
        ((info.rateRefresh.uiDenominator as f64 / info.rateRefresh.uiNumerator as f64)
            * qpc_frequency() as f64)
            .round() as i64
    } else {
        0
    };
    Some(DwmTiming {
        refresh_count: info.cRefresh,
        vblank_qpc: info.qpcVBlank as i64,
        refresh_period_qpc: period_qpc,
    })
}

/// marklore patch: the sync interval of every present. Upstream presents with
/// 0, which lets a frame that arrives in the same refresh as the one before
/// replace it, and the next refresh then repeats a frame: an uneven glide.
/// 1 shows each present on its own refresh, in order, as Chromium's
/// DirectComposition presenter does. `MARKLORE_PRESENT_SYNC=0` restores 0.
pub fn sync_interval() -> u32 {
    use std::sync::OnceLock;
    static SYNC: OnceLock<u32> = OnceLock::new();
    *SYNC.get_or_init(|| match std::env::var("MARKLORE_PRESENT_SYNC").as_deref() {
        Ok("0") => 0,
        _ => 1,
    })
}

/// marklore patch: the display's refresh period from DWM's composition
/// timing, or `None` when DWM gives no usable timing. An animation steps by
/// whole refreshes (frames reach the screen one refresh apart, while frame
/// callbacks run a few milliseconds early or late), as Chromium steps by its
/// frame times (`BeginFrameArgs`).
pub fn refresh_period() -> Option<std::time::Duration> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DWM_TIMING_INFO, DwmGetCompositionTimingInfo};
    use windows::Win32::System::Performance::QueryPerformanceFrequency;
    let mut info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut info) }.ok()?;
    let mut freq = 0i64;
    unsafe { QueryPerformanceFrequency(&mut freq) }.ok()?;
    let period = info.qpcRefreshPeriod as f64 / freq as f64;
    let rate = info.rateRefresh.uiDenominator as f64 / info.rateRefresh.uiNumerator as f64;
    // A period of 60 ticks has been seen (as `vsync.rs` notes): use the rate.
    [period, rate]
        .into_iter()
        .find(|p| p.is_finite() && (0.002..0.1).contains(p))
        .map(std::time::Duration::from_secs_f64)
}

