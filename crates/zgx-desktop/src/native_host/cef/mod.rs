mod bridge;
mod browser;
mod client;
pub(crate) mod permissions;
mod rendering;
mod runtime;

use zgx::web_view::PageViews;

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
