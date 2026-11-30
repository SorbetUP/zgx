//! `ZGX_PRESENT_LOG=1`: a line on stderr for each presentation event (the
//! surface a frame used, layer hand-offs, trims, focus), stamped with the
//! host clock (`CLOCK_UPTIME_RAW`, as ScreenCaptureKit and Core Media stamp
//! frames; on Windows the performance counter, as DXGI and DWM stamp them;
//! on Linux `CLOCK_MONOTONIC`, as Wayland's presentation feedback stamps
//! them), to line a screen recording's frames up with what happened.
use std::sync::{Mutex, OnceLock};

static TRACE_FILE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| zgx::env::var_os("ZGX_PRESENT_LOG").is_some_and(|v| v != "0"))
}

/// Whether the opt-in presentation trace has an output sink.  The CEF open
/// trace uses the same file so GPU-view markers can be correlated with CEF
/// callbacks without enabling stderr logging for every presentation.
pub(crate) fn trace_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| enabled() || zgx::env::var_os("ZGX_CEF_OPEN_TRACE_FILE").is_some())
}

/// Nanoseconds on the host clock.
pub fn now_ns() -> u64 {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: as `<time.h>` declares it (`clockid_t` is a 32-bit enum).
        unsafe extern "C" {
            fn clock_gettime_nsec_np(clock: u32) -> u64;
        }
        // SAFETY: takes a clock id and returns its time, 0 for an unknown
        // clock; 8 is CLOCK_UPTIME_RAW.
        unsafe { clock_gettime_nsec_np(8) }
    }
    #[cfg(windows)]
    {
        crate::dxgi::now_ns()
    }
    // 64-bit Linux, whose `timespec` is two 64-bit fields.
    #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
    {
        #[repr(C)]
        struct Timespec {
            sec: i64,
            nsec: i64,
        }
        // SAFETY: as `<time.h>` declares it (`clockid_t` is an int).
        unsafe extern "C" {
            fn clock_gettime(clock: i32, out: *mut Timespec) -> i32;
        }
        let mut t = Timespec { sec: 0, nsec: 0 };
        // SAFETY: CLOCK_MONOTONIC (1), into a timespec of the size it writes.
        if unsafe { clock_gettime(1, &mut t) } != 0 {
            return 0;
        }
        t.sec as u64 * 1_000_000_000 + t.nsec as u64
    }
    #[cfg(not(any(
        target_os = "macos",
        windows,
        all(target_os = "linux", target_pointer_width = "64")
    )))]
    {
        0
    }
}

/// Logs `what` when `ZGX_PRESENT_LOG` is set; costs one load otherwise.
pub fn log(what: impl FnOnce() -> String) {
    if enabled() {
        let host_ns = now_ns();
        let what = what();
        eprintln!("PRESENT {:.6} {what}", host_ns as f64 / 1e9);
        append_trace_record(&format!(
            "[PRESENT pid={} tid={:?} host_ns={host_ns}] {what}",
            std::process::id(),
            std::thread::current().id(),
        ));
    }
}

/// Append a low-volume correlation marker when either presentation tracing or
/// the CEF open trace is enabled.  Unlike `log`, this also writes markers to
/// the CEF trace file when stderr presentation logging is disabled.
pub fn trace(what: impl FnOnce() -> String) {
    if !trace_enabled() {
        return;
    }
    let host_ns = now_ns();
    let what = what();
    if enabled() {
        eprintln!("PRESENT {:.6} {what}", host_ns as f64 / 1e9);
    }
    append_trace_record(&format!(
        "[PRESENT pid={} tid={:?} host_ns={host_ns}] {what}",
        std::process::id(),
        std::thread::current().id(),
    ));
}

#[cfg(test)]
mod tests {
    #[test]
    fn trace_gating_requires_an_opt_in_sink() {
        assert!(!super::trace_enabled_for_test(false, false));
        assert!(super::trace_enabled_for_test(true, false));
        assert!(super::trace_enabled_for_test(false, true));
    }
}

#[cfg(test)]
pub(crate) fn trace_enabled_for_test(present: bool, cef_file: bool) -> bool {
    present || cef_file
}

/// Append an opt-in native-presentation record to the same per-process file
/// used by CEF open tracing. This lets a packaged GUI fixture correlate CEF,
/// wgpu, and Core Animation handoffs when LaunchServices captures no stderr.
pub fn append_trace_record(line: &str) {
    let Some(base) = zgx::env::var_os("ZGX_CEF_OPEN_TRACE_FILE") else {
        return;
    };
    let _guard = TRACE_FILE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let base = std::path::PathBuf::from(base);
    let name = base
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "cef-open".into());
    let path = base.with_file_name(format!("{name}.{}.log", std::process::id()));
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| {
            std::io::Write::write_all(&mut file, line.as_bytes())?;
            std::io::Write::write_all(&mut file, b"\n")
        });
}
