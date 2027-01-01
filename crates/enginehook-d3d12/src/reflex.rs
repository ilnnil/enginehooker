//! NVIDIA Reflex (low latency mode) through `nvapi64.dll` directly — no
//! Streamline interposer required.
//!
//! Calls `NvAPI_D3D_SetSleepMode`, `NvAPI_D3D_Sleep`, and
//! `NvAPI_D3D_SetLatencyMarker` using the documented NVAPI function IDs
//! (after Darner's `reflex.rs`, GPL-3.0-or-later).
//!
//! - When frame generation is OFF: `NvAPI_D3D_Sleep` paces the tick start
//!   right before input is read, with `low_latency = 1`, `boost = 1`,
//!   `markers = 1`, and `least_queue_time = 1` (falling back to `0` if the
//!   driver refuses `least_queue_time`).
//! - When `apart.rs` frame generation is ON: `apart.rs` presents two pictures
//!   per game frame on its own high-priority queue (`window_queue`), so
//!   `NvAPI_D3D_Sleep` sees double presents and would desync with our host
//!   frame pacer / `ROOM = 1` backpressure. We therefore keep
//!   `NvAPI_D3D_SetSleepMode(low_latency = 1, boost = 1, markers = 1)` active
//!   for GPU clock boost + low-latency scheduling and emit all Reflex markers
//!   on real game frames, while skipping `NvAPI_D3D_Sleep` (unless
//!   `ENGINEHOOK_REFLEX_FG_SLEEP=1`).
//!
//! Enabled automatically on NVIDIA GPUs unless `ENGINEHOOK_REFLEX=0`.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{Interface, PCSTR, w};

const ID_INITIALIZE: u32 = 0x0150_E828;
const ID_SET_SLEEP_MODE: u32 = 0xac1c_a9e0;
const ID_SLEEP: u32 = 0x852c_d1d2;
const ID_SET_LATENCY_MARKER: u32 = 0xd998_4c05;
const ID_GET_LATENCY: u32 = 0x1a58_7f9c;

/// `NV_SET_SLEEP_MODE_PARAMS_V1`.
#[repr(C)]
struct SleepMode {
    version: u32,
    low_latency: u8,
    boost: u8,
    /// Minimum frame interval in microseconds (`0` = no driver FPS limit).
    least_us: u32,
    markers: u8,
    least_queue_time: u8,
    rest: [u8; 30],
}

/// `NV_LATENCY_MARKER_PARAMS_V1`.
#[repr(C)]
struct Marker {
    version: u32,
    frame: u64,
    kind: u32,
    rest: [u64; 8],
}

/// One frame of `NV_LATENCY_RESULT_PARAMS_V1` (`NvAPI_D3D_GetLatency`).
#[repr(C)]
#[derive(Clone, Copy)]
struct FrameReport {
    frame_id: u64,
    input_sample_time: u64,
    sim_start_time: u64,
    sim_end_time: u64,
    render_submit_start_time: u64,
    render_submit_end_time: u64,
    present_start_time: u64,
    present_end_time: u64,
    driver_start_time: u64,
    driver_end_time: u64,
    os_render_queue_start_time: u64,
    os_render_queue_end_time: u64,
    gpu_render_start_time: u64,
    gpu_render_end_time: u64,
    gpu_active_render_time_us: u32,
    gpu_frame_time_us: u32,
    camera_constructed_time: u64,
    cross_adapter_copy_time_us: u32,
    ai_frame_time_us: u32,
    rsvd: [u8; 104],
}

/// `NV_LATENCY_RESULT_PARAMS_V1` (`NvAPI_D3D_GetLatency`).
#[repr(C)]
struct LatencyResult {
    version: u32,
    frame_report: [FrameReport; 64],
    rsvd: [u8; 32],
}

const _: () = assert!(size_of::<SleepMode>() == 44 && size_of::<Marker>() == 88);
const _: () = assert!(size_of::<FrameReport>() == 240);
const _: () = assert!(size_of::<LatencyResult>() == 15400);

const fn nv_version<T>() -> u32 {
    (size_of::<T>() as u32) | (1 << 16)
}

/// `NV_LATENCY_MARKER_TYPE`.
#[derive(Clone, Copy)]
#[repr(u32)]
enum Kind {
    SimulationStart = 0,
    SimulationEnd = 1,
    RenderSubmitStart = 2,
    SubmitEnd = 3,
    PresentStart = 4,
    PresentEnd = 5,
}

type QueryInterfaceFn = unsafe extern "C" fn(u32) -> *mut c_void;
type InitializeFn = unsafe extern "C" fn() -> i32;
type SetSleepModeFn = unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32;
type SleepFn = unsafe extern "C" fn(*mut c_void) -> i32;
type SetMarkerFn = unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32;
type GetLatencyFn = unsafe extern "C" fn(*mut c_void, *mut LatencyResult) -> i32;

struct Api {
    device: usize,
    set_sleep_mode: SetSleepModeFn,
    sleep: SleepFn,
    marker: SetMarkerFn,
    get_latency: Option<GetLatencyFn>,
}

// SAFETY: `device` is the process-lifetime D3D12 device pointer and NVAPI
// Reflex entry points are thread-safe per NVIDIA Reflex SDK documentation.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

static API: OnceLock<Result<Api, &'static str>> = OnceLock::new();
static ACTIVE: AtomicBool = AtomicBool::new(false);
static FG_APART: AtomicBool = AtomicBool::new(false);
static NEXT_FRAME: AtomicU64 = AtomicU64::new(0);
static TICK_FRAME: AtomicU64 = AtomicU64::new(0);
static SUBMIT_QUEUE: Mutex<VecDeque<u64>> = Mutex::new(VecDeque::new());
static SUBMIT_STARTED: AtomicU64 = AtomicU64::new(0);
static LAST_LEAST_US: AtomicU32 = AtomicU32::new(0);
static MIN_QUEUE: AtomicBool = AtomicBool::new(false);
static BOOST: AtomicBool = AtomicBool::new(false);

/// How NVIDIA Reflex runs; `ENGINEHOOK_REFLEX` and `ENGINEHOOK_REFLEX_BOOST`
/// override the configured mode when explicitly set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    Off,
    #[default]
    On,
    Boost,
}

impl Mode {
    const fn bits(self) -> u8 {
        match self {
            Mode::Off => 0,
            Mode::On => 1,
            Mode::Boost => 2,
        }
    }

    const fn from_bits(bits: u8) -> Mode {
        match bits {
            0 => Mode::Off,
            2 => Mode::Boost,
            _ => Mode::On,
        }
    }
}

static MODE: AtomicU8 = AtomicU8::new(Mode::On.bits());

/// Sets the configured Reflex mode before [`enable`].
pub fn set_mode(mode: Mode) {
    MODE.store(mode.bits(), Ordering::Release);
}

pub(crate) fn wanted_in(env: Option<&str>, mode: Mode) -> bool {
    match env {
        Some(value) => parse_env_on(Some(value)),
        None => mode != Mode::Off,
    }
}

/// Whether NVIDIA Reflex is enabled (`ENGINEHOOK_REFLEX=0` turns it off).
pub fn wanted() -> bool {
    let env = std::env::var("ENGINEHOOK_REFLEX").ok();
    wanted_in(env.as_deref(), Mode::from_bits(MODE.load(Ordering::Acquire)))
}

fn parse_env_on(value: Option<&str>) -> bool {
    value.is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
}

fn fg_sleep_override() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| {
        std::env::var("ENGINEHOOK_REFLEX_FG_SLEEP")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
    });
    *ON
}

fn parse_env_true(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
}

pub(crate) fn boost_wanted_in(env: Option<&str>, mode: Mode) -> bool {
    match env {
        Some(value) => parse_env_true(Some(value)),
        None => mode == Mode::Boost,
    }
}

fn boost_wanted() -> bool {
    let env = std::env::var("ENGINEHOOK_REFLEX_BOOST").ok();
    boost_wanted_in(env.as_deref(), Mode::from_bits(MODE.load(Ordering::Acquire)))
}

fn load(device: &ID3D12Device) -> Result<Api, &'static str> {
    // SAFETY: loading NVIDIA's system driver library from System32 and looking
    // up documented NVAPI function IDs, null-checking every pointer before use.
    unsafe {
        let dll = LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .map_err(|_| "reflex-no-nvapi")?;
        let qi_raw = GetProcAddress(dll, PCSTR::from_raw(c"nvapi_QueryInterface".as_ptr().cast()))
            .ok_or("reflex-no-query-interface")?;
        let qi: QueryInterfaceFn = std::mem::transmute(qi_raw);

        let init_raw = qi(ID_INITIALIZE);
        let set_raw = qi(ID_SET_SLEEP_MODE);
        let sleep_raw = qi(ID_SLEEP);
        let marker_raw = qi(ID_SET_LATENCY_MARKER);
        let latency_raw = qi(ID_GET_LATENCY);
        if init_raw.is_null() || set_raw.is_null() || sleep_raw.is_null() || marker_raw.is_null() {
            return Err("reflex-exports-missing");
        }
        let init: InitializeFn = std::mem::transmute(init_raw);
        if init() != 0 {
            return Err("reflex-nvapi-init-failed");
        }
        let get_latency: Option<GetLatencyFn> = if latency_raw.is_null() {
            None
        } else {
            Some(std::mem::transmute(latency_raw))
        };
        Ok(Api {
            device: device.as_raw() as usize,
            set_sleep_mode: std::mem::transmute(set_raw),
            sleep: std::mem::transmute(sleep_raw),
            marker: std::mem::transmute(marker_raw),
            get_latency,
        })
    }
}

/// Turns NVIDIA Reflex on for `device`. `fg_apart` is true when EngineHook's
/// direct-NGX `apart.rs` frame generation is active for this run.
pub fn enable(device: &ID3D12Device, fg_apart: bool) -> Result<(), &'static str> {
    if !wanted() {
        tracing::info!("reflex: off (settings mode off or ENGINEHOOK_REFLEX=0)");
        return Ok(());
    }
    let api = match API.get_or_init(|| load(device)) {
        Ok(api) => api,
        Err(why) => return Err(why),
    };
    let boost = boost_wanted();
    let mut mode = SleepMode {
        version: nv_version::<SleepMode>(),
        low_latency: 1,
        boost: u8::from(boost),
        least_us: 0,
        markers: 1,
        least_queue_time: u8::from(!fg_apart),
        rest: [0; 30],
    };
    // SAFETY: live D3D12 device and versioned `NV_SET_SLEEP_MODE_PARAMS_V1`.
    let mut status = unsafe { (api.set_sleep_mode)(api.device as *mut c_void, &mut mode) };
    if status != 0 && mode.least_queue_time != 0 {
        mode.least_queue_time = 0;
        // SAFETY: fallback without `bUseMinQueueTime` if driver rejects it.
        status = unsafe { (api.set_sleep_mode)(api.device as *mut c_void, &mut mode) };
    }
    if status != 0 {
        tracing::warn!(status, "reflex: NvAPI_D3D_SetSleepMode refused");
        return Err("reflex-set-sleep-mode-refused");
    }
    BOOST.store(boost, Ordering::Release);
    MIN_QUEUE.store(mode.least_queue_time != 0, Ordering::Release);
    LAST_LEAST_US.store(0, Ordering::Release);
    FG_APART.store(fg_apart, Ordering::Release);
    ACTIVE.store(true, Ordering::Release);
    tracing::info!(
        boost,
        fg_apart,
        min_queue = mode.least_queue_time != 0,
        "reflex: NVIDIA Reflex on (direct NVAPI)"
    );
    Ok(())
}

/// Whether direct NVAPI Reflex is currently active.
#[inline]
pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

fn mark(api: &Api, frame: u64, kind: Kind) {
    let mut m = Marker {
        version: nv_version::<Marker>(),
        frame,
        kind: kind as u32,
        rest: [0; 8],
    };
    // SAFETY: live device and versioned `NV_LATENCY_MARKER_PARAMS_V1`.
    let _ = unsafe { (api.marker)(api.device as *mut c_void, &mut m) };
}

fn push_submit(frame: u64) {
    let mut queue = SUBMIT_QUEUE.lock().unwrap_or_else(PoisonError::into_inner);
    if queue.len() >= 8 {
        queue.pop_front();
    }
    queue.push_back(frame);
}

fn pop_submit() -> Option<u64> {
    SUBMIT_QUEUE.lock().unwrap_or_else(PoisonError::into_inner).pop_front()
}

fn limit_wanted() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| parse_env_on(std::env::var("ENGINEHOOK_REFLEX_LIMIT").ok().as_deref()));
    *ON
}

fn period_to_least_us(period_ns: Option<i64>) -> u32 {
    period_ns
        .filter(|&ns| ns > 0)
        .map_or(0, |ns| ((ns as u64 + 500) / 1000).min(1_000_000) as u32)
}

fn set_least_us(api: &Api, least_us: u32) -> i32 {
    let mut mode = SleepMode {
        version: nv_version::<SleepMode>(),
        low_latency: 1,
        boost: u8::from(BOOST.load(Ordering::Relaxed)),
        least_us,
        markers: 1,
        least_queue_time: u8::from(MIN_QUEUE.load(Ordering::Relaxed)),
        rest: [0; 30],
    };
    // SAFETY: live D3D12 device and versioned `NV_SET_SLEEP_MODE_PARAMS_V1`.
    unsafe { (api.set_sleep_mode)(api.device as *mut c_void, &mut mode) }
}

fn reset_least_us() {
    if LAST_LEAST_US.load(Ordering::Acquire) == 0 {
        return;
    }
    if let Some(Ok(api)) = API.get() {
        let _ = set_least_us(api, 0);
    }
    LAST_LEAST_US.store(0, Ordering::Release);
}

fn pcl_from_reports(reports: &[FrameReport]) -> Option<f32> {
    let mut total = 0.0f64;
    let mut count = 0u32;
    for report in reports.iter().rev() {
        if report.frame_id == 0 || report.gpu_render_end_time <= report.sim_start_time {
            continue;
        }
        total += (report.gpu_render_end_time - report.sim_start_time) as f64;
        count += 1;
        if count >= 16 {
            break;
        }
    }
    if count == 0 {
        return None;
    }
    let ms = total / f64::from(count) / 1000.0;
    (0.5..=500.0).contains(&ms).then_some(ms as f32)
}

/// Called right before the title reads input for a game tick.
pub fn tick_start() {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let Some(Ok(api)) = API.get() else { return };
    let do_sleep = !FG_APART.load(Ordering::Acquire) || fg_sleep_override();
    if do_sleep {
        let since = Instant::now();
        // SAFETY: live device pointer.
        let _ = unsafe { (api.sleep)(api.device as *mut c_void) };
        crate::present::record::held(since.elapsed().as_micros() as u64);
    }
    let frame = NEXT_FRAME.fetch_add(1, Ordering::Relaxed) + 1;
    TICK_FRAME.store(frame, Ordering::Relaxed);
    push_submit(frame);
    mark(api, frame, Kind::SimulationStart);
}

/// Called when the title's in-game tick finishes.
pub fn tick_end() {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let frame = TICK_FRAME.swap(0, Ordering::Relaxed);
    if frame == 0 {
        return;
    }
    if let Some(Ok(api)) = API.get() {
        mark(api, frame, Kind::SimulationEnd);
        mark(api, frame, Kind::RenderSubmitStart);
        SUBMIT_STARTED.store(frame, Ordering::Relaxed);
    }
}

/// Called right before DXGI `Present`. Generated frames (`made == true`) do not
/// emit Reflex present markers so driver latency tracking stays locked 1:1 to
/// real game frames.
pub fn present_begin(made: bool) -> u64 {
    if made || !ACTIVE.load(Ordering::Acquire) {
        return 0;
    }
    let Some(Ok(api)) = API.get() else { return 0 };
    let frame = pop_submit().unwrap_or_else(|| NEXT_FRAME.fetch_add(1, Ordering::Relaxed) + 1);
    if SUBMIT_STARTED.swap(0, Ordering::Relaxed) != frame {
        mark(api, frame, Kind::RenderSubmitStart);
    }
    mark(api, frame, Kind::SubmitEnd);
    mark(api, frame, Kind::PresentStart);
    frame
}

/// Called right after DXGI `Present` for the frame returned by [`present_begin`].
pub fn present_end(frame: u64) {
    if frame == 0 || !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    if let Some(Ok(api)) = API.get() {
        mark(api, frame, Kind::PresentEnd);
    }
}

/// Average PC latency in milliseconds from the newest valid Reflex frame
/// reports, or `None` when the driver cannot report it.
pub fn pcl_ms() -> Option<f32> {
    if !ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    let api = API.get()?.as_ref().ok()?;
    let get_latency = api.get_latency?;
    // SAFETY: `LatencyResult` is plain integer/array data and valid when zeroed.
    let mut result: LatencyResult = unsafe { std::mem::zeroed() };
    result.version = nv_version::<LatencyResult>();
    // SAFETY: live D3D12 device and versioned `NV_LATENCY_RESULT_PARAMS_V1`.
    let status = unsafe { get_latency(api.device as *mut c_void, &mut result) };
    if status != 0 {
        return None;
    }
    pcl_from_reports(&result.frame_report)
}

/// Sets the driver's minimum frame interval for the plain (non-FG) frame cap.
/// Always returns `false` while frame generation is apart or Reflex is off, and
/// clears any previous interval in that case.
pub fn limit(period_ns: Option<i64>) -> bool {
    if !ACTIVE.load(Ordering::Acquire) || FG_APART.load(Ordering::Acquire) || !limit_wanted() {
        reset_least_us();
        return false;
    }
    let want_us = period_to_least_us(period_ns);
    if want_us == LAST_LEAST_US.load(Ordering::Acquire) {
        return want_us != 0;
    }
    let Some(Ok(api)) = API.get() else {
        LAST_LEAST_US.store(0, Ordering::Release);
        return false;
    };
    let status = set_least_us(api, want_us);
    if status == 0 {
        LAST_LEAST_US.store(want_us, Ordering::Release);
        want_us != 0
    } else {
        LAST_LEAST_US.store(0, Ordering::Release);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvapi_reflex_structures_match_driver_abi() {
        assert_eq!(nv_version::<SleepMode>(), 0x0001_002c);
        assert_eq!(nv_version::<Marker>(), 0x0001_0058);
        assert_eq!(std::mem::offset_of!(SleepMode, least_us), 8);
        assert_eq!(std::mem::offset_of!(SleepMode, markers), 12);
        assert_eq!(std::mem::offset_of!(SleepMode, least_queue_time), 13);
        assert_eq!(std::mem::offset_of!(Marker, frame), 8);
        assert_eq!(std::mem::offset_of!(Marker, kind), 16);
    }

    #[test]
    fn nvapi_get_latency_structures_match_driver_abi() {
        assert_eq!(size_of::<FrameReport>(), 240);
        assert_eq!(size_of::<LatencyResult>(), 15400);
        assert_eq!(std::mem::offset_of!(LatencyResult, frame_report), 8);
        assert_eq!(ID_GET_LATENCY, 0x1a58_7f9c);
    }

    #[test]
    fn submit_queue_keeps_two_ticks_before_present_in_order() {
        SUBMIT_QUEUE.lock().unwrap_or_else(PoisonError::into_inner).clear();
        push_submit(41);
        push_submit(42);
        assert_eq!(pop_submit(), Some(41));
        assert_eq!(pop_submit(), Some(42));
        assert_eq!(pop_submit(), None);
        for frame in 1..=10 {
            push_submit(frame);
        }
        assert_eq!(pop_submit(), Some(3), "the oldest entries past the cap of 8 are dropped");
        while pop_submit().is_some() {}
    }

    #[test]
    fn pcl_from_reports_averages_newest_sixteen_valid_frames() {
        let zero: FrameReport = unsafe { std::mem::zeroed() };
        let mut reports = [zero; 64];
        for i in 0..18u64 {
            reports[40 + i as usize] = FrameReport {
                frame_id: 100 + i,
                sim_start_time: 1_000,
                gpu_render_end_time: 1_000 + 20_000 + i * 1_000,
                ..zero
            };
        }
        reports[58].frame_id = 0;
        reports[59] = FrameReport { frame_id: 999, sim_start_time: 50_000, gpu_render_end_time: 49_999, ..zero };
        let pcl = pcl_from_reports(&reports).expect("valid frames");
        assert!((pcl - 29.5).abs() < 0.01, "{pcl}");
        assert_eq!(pcl_from_reports(&[zero; 64]), None);
    }

    #[test]
    fn period_to_least_us_rounds_and_clamps() {
        assert_eq!(period_to_least_us(None), 0);
        assert_eq!(period_to_least_us(Some(0)), 0);
        assert_eq!(period_to_least_us(Some(-5)), 0);
        assert_eq!(period_to_least_us(Some(33_333_333)), 33_333);
        assert_eq!(period_to_least_us(Some(16_666_667)), 16_667);
        assert_eq!(period_to_least_us(Some(i64::MAX)), 1_000_000);
    }

    #[test]
    fn reflex_is_enabled_unless_explicitly_disabled() {
        assert!(parse_env_on(None));
        assert!(parse_env_on(Some("1")));
        assert!(parse_env_on(Some("on")));
        assert!(!parse_env_on(Some("0")));
        assert!(!parse_env_on(Some("off")));
        assert!(!parse_env_on(Some("false")));
    }

    #[test]
    fn reflex_boost_is_opt_in_only_for_truthy_values() {
        assert!(!parse_env_true(None));
        assert!(!parse_env_true(Some("")));
        assert!(!parse_env_true(Some("0")));
        assert!(!parse_env_true(Some("off")));
        assert!(!parse_env_true(Some("false")));
        assert!(parse_env_true(Some("1")));
        assert!(parse_env_true(Some("on")));
        assert!(parse_env_true(Some(" TRUE ")));
        assert_eq!(Kind::RenderSubmitStart as u32, 2);
    }
}
