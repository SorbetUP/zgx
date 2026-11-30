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
static FIRST_FRAME_PUMP_TRACE_REMAINING: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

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

/// Arm a bounded message-pump trace for the first browser being opened.
/// Logging every external-pump tick is noisy and perturbs scheduling; 128
/// iterations are enough to span normal local first-frame latency and cap the
/// diagnostic overhead for failures.
#[cfg(debug_assertions)]
pub(crate) fn arm_first_frame_pump_trace() {
    FIRST_FRAME_PUMP_TRACE_REMAINING.store(
        if trace_open_enabled() { 128 } else { 0 },
        std::sync::atomic::Ordering::Release,
    );
}

#[cfg(not(debug_assertions))]
pub(crate) fn arm_first_frame_pump_trace() {}

#[cfg(debug_assertions)]
pub(crate) fn take_first_frame_pump_trace_slot() -> bool {
    FIRST_FRAME_PUMP_TRACE_REMAINING
        .fetch_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |remaining| remaining.checked_sub(1),
        )
        .is_ok()
}

#[cfg(not(debug_assertions))]
pub(crate) fn take_first_frame_pump_trace_slot() -> bool {
    false
}

#[cfg(debug_assertions)]
pub(crate) fn clear_first_frame_pump_trace() {
    FIRST_FRAME_PUMP_TRACE_REMAINING.store(0, std::sync::atomic::Ordering::Release);
}

#[cfg(not(debug_assertions))]
pub(crate) fn clear_first_frame_pump_trace() {}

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

pub(crate) fn pump() {
    runtime::pump();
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
