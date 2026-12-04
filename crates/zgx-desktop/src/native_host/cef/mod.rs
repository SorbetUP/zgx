mod bridge;
mod browser;
mod client;
pub(crate) mod permissions;
mod rendering;
mod runtime;

use zgx::web_view::PageViews;

#[cfg(debug_assertions)]
static FIRST_FRAME_TRACE_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[cfg(debug_assertions)]
static FIRST_FRAME_PUMP_TRACE_TARGET: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[cfg(debug_assertions)]
pub(crate) fn first_frame_trace_pending() -> bool {
    FIRST_FRAME_TRACE_PENDING.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(not(debug_assertions))]
pub(crate) fn first_frame_trace_pending() -> bool {
    false
}

#[cfg(debug_assertions)]
pub(crate) fn mark_first_frame_trace_pending() {
    FIRST_FRAME_TRACE_PENDING.store(
        trace_open_enabled(),
        std::sync::atomic::Ordering::Release,
    );
}

#[cfg(not(debug_assertions))]
pub(crate) fn mark_first_frame_trace_pending() {}

#[cfg(debug_assertions)]
pub(crate) fn clear_first_frame_trace_pending() {
    FIRST_FRAME_TRACE_PENDING.store(false, std::sync::atomic::Ordering::Release);
}

#[cfg(not(debug_assertions))]
pub(crate) fn clear_first_frame_trace_pending() {}

/// Arm a one-record message-pump trace for this browser's first visible paint.
/// The record is emitted only after that exact CEF pump returns, avoiding
/// per-tick logging while still correlating the callback and full call cost.
#[cfg(debug_assertions)]
pub(crate) fn arm_first_frame_pump_trace(browser_id: u64) {
    FIRST_FRAME_PUMP_TRACE_TARGET.store(
        if trace_open_enabled() { browser_id } else { 0 },
        std::sync::atomic::Ordering::Release,
    );
}

#[cfg(not(debug_assertions))]
pub(crate) fn arm_first_frame_pump_trace(_browser_id: u64) {}

#[cfg(debug_assertions)]
pub(crate) fn first_frame_pump_trace_targets(browser_id: u64) -> bool {
    FIRST_FRAME_PUMP_TRACE_TARGET.load(std::sync::atomic::Ordering::Acquire) == browser_id
}

#[cfg(debug_assertions)]
pub(crate) fn first_frame_trace_target_armed() -> bool {
    FIRST_FRAME_PUMP_TRACE_TARGET.load(std::sync::atomic::Ordering::Acquire) != 0
}

#[cfg(not(debug_assertions))]
pub(crate) fn first_frame_pump_trace_targets(_browser_id: u64) -> bool {
    false
}

#[cfg(not(debug_assertions))]
pub(crate) fn first_frame_trace_target_armed() -> bool {
    false
}

#[cfg(debug_assertions)]
pub(crate) fn clear_first_frame_pump_trace(browser_id: u64) {
    let _ = FIRST_FRAME_PUMP_TRACE_TARGET.compare_exchange(
        browser_id,
        0,
        std::sync::atomic::Ordering::AcqRel,
        std::sync::atomic::Ordering::Acquire,
    );
}

#[cfg(not(debug_assertions))]
pub(crate) fn clear_first_frame_pump_trace(_browser_id: u64) {}

#[cfg(debug_assertions)]
macro_rules! cef_trace {
    ($message:expr $(,)?) => {
        $crate::native_host::cef::trace_close_race($message)
    };
}
#[cfg(not(debug_assertions))]
macro_rules! cef_trace {
    ($message:expr $(,)?) => {};
}
pub(crate) use cef_trace;

#[cfg(debug_assertions)]
macro_rules! cef_open_trace {
    ($message:expr $(,)?) => {
        if $crate::native_host::cef::trace_open_enabled() {
            $crate::native_host::cef::trace_open_impl($message)
        }
    };
}
#[cfg(not(debug_assertions))]
macro_rules! cef_open_trace {
    ($message:expr $(,)?) => {};
}
pub(crate) use cef_open_trace;

#[cfg(debug_assertions)]
pub(crate) fn trace_open_impl(message: &str) {
    runtime::trace_open_impl(message);
}

#[cfg(debug_assertions)]
pub(crate) fn trace_open_enabled() -> bool {
    runtime::trace_open_enabled()
}

#[cfg(debug_assertions)]
pub(crate) fn trace_pump_zyg_enqueue(sequence: u64, delay_ms: i64) {
    runtime::record_pump_trace(runtime::PumpTraceKind::ZgxEnqueue { sequence, delay_ms });
}

#[cfg(debug_assertions)]
pub(crate) fn trace_pump_event_delivered(sequence: u64) {
    runtime::record_pump_trace(runtime::PumpTraceKind::EventDelivered { sequence });
}

#[cfg(debug_assertions)]
pub(crate) fn trace_pump_dispatch(sequence: u64, action: &'static str, deadline_delta_us: i128) {
    runtime::record_pump_trace(runtime::PumpTraceKind::Dispatch {
        sequence,
        action,
        deadline_delta_us,
    });
}

#[cfg(debug_assertions)]
pub(crate) fn event_loop_thread_cpu_time_ns() -> Option<u128> {
    runtime::event_loop_thread_cpu_time_ns()
}

#[cfg(debug_assertions)]
pub(crate) fn diagnostic_pump_trace_enabled() -> bool {
    runtime::diagnostic_pump_trace_enabled()
}

#[cfg(debug_assertions)]
pub(crate) fn record_event_loop_turn(
    callback: &'static str,
    elapsed_us: u128,
    cpu_started_ns: Option<u128>,
) {
    runtime::record_event_loop_turn(callback, elapsed_us, cpu_started_ns);
}

pub(crate) fn page_views(
    dialogs: crate::FileDialogs,
    tasks: crate::TaskSpawner,
    windows: crate::WindowFactory,
) -> PageViews {
    PageViews::new(move |web| {
        Some(browser::page_view(
            web,
            dialogs.clone(),
            tasks.clone(),
            windows.clone(),
        ))
    })
}

/// Prepare the CEF runtime and one persistent profile's context/stores without
/// creating any browser (see `runtime::warmup_profile`). UI thread only.
pub(crate) fn warmup_profile(profile: &zgx::web_view::WebProfile) -> Result<bool, String> {
    runtime::warmup_profile(profile)
}

/// Prepare the CEF runtime only (see `runtime::warmup_runtime`). UI thread only.
pub(crate) fn warmup_runtime() -> Result<bool, String> {
    runtime::warmup_runtime()
}

pub(crate) fn pump() {
    runtime::pump();
}
#[cfg(all(target_os = "macos", debug_assertions))]
pub(crate) fn warmup_runtime() -> Result<bool, String> {
    runtime::warmup()
}
#[cfg(all(target_os = "macos", debug_assertions))]
pub(crate) fn warmup_diagnostic_counts() -> (usize, usize, usize) {
    runtime::diagnostic_counts()
}
#[cfg(all(target_os = "macos", debug_assertions))]
pub(crate) fn is_pumping() -> bool {
    runtime::is_pumping()
}
#[cfg(not(all(target_os = "macos", debug_assertions)))]
pub(crate) fn is_pumping() -> bool {
    false
}
pub(crate) fn close_deferred_browsers() {
    runtime::close_deferred_browsers();
}
pub(crate) fn shutdown() -> Result<(), String> {
    runtime::shutdown()
}
pub(crate) fn begin_shutdown() {
    runtime::begin_shutdown();
}
pub(crate) fn execute_process() -> Result<Option<i32>, String> {
    runtime::execute_process()
}
pub(crate) fn execute_helper_process() -> Result<Option<i32>, String> {
    runtime::execute_helper_process()
}
#[cfg(target_os = "windows")]
pub(crate) fn execute_process_with_windows_context(
    instance: cef::sys::HINSTANCE,
    sandbox_info: *mut u8,
) -> Result<Option<i32>, String> {
    runtime::execute_process_with_windows_context(instance, sandbox_info)
}
pub(crate) fn set_scheduler(schedule: std::sync::Arc<dyn Fn(i64)>) {
    runtime::set_scheduler(schedule);
}
pub(crate) fn schedule_work(delay_ms: i64) {
    runtime::schedule_work(delay_ms);
}
#[cfg(debug_assertions)]
pub(crate) fn trace_close_race(message: &str) {
    runtime::trace_close_race_impl(message);
}
pub(crate) fn has_browsers() -> bool {
    runtime::has_browsers()
}
pub(crate) fn has_recent_pending_creation(max_age: std::time::Duration) -> bool {
    runtime::has_recent_pending_creation(max_age)
}
