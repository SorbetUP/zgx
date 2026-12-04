#[cfg(debug_assertions)]
use std::io::Write;
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

use cef::{self, args::Args, *};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock, atomic::AtomicBool};
#[cfg(debug_assertions)]
use std::time::Instant;

pub(super) type PumpScheduler = Arc<dyn Fn(i64)>;

#[derive(Default)]
struct BrowserTracker {
    next_creation_id: u64,
    // The bool is true after the owning page was canceled. Keep canceled,
    // accepted creations in this set until CEF confirms creation or failure:
    // shutdown must not race a late `on_after_created` callback.
    pending_creations: HashMap<u64, bool>,
    pending_since: HashMap<u64, std::time::Instant>,
    open_ids: HashSet<i32>,
}

// Strong controllers for popup child pages, keyed by creation ID. The popup's
// Page only holds a weak reference (no reference cycle), so the child
// controller lives here until its browser closes. WebView is !Send: the CEF
// callbacks that touch it all run on the UI thread.
thread_local! {
    static CHILD_WEBS: std::cell::RefCell<HashMap<u64, zgx::web_view::WebView>> =
        std::cell::RefCell::new(HashMap::new());
}

static BROWSERS: OnceLock<Mutex<BrowserTracker>> = OnceLock::new();
#[cfg(debug_assertions)]
static OPEN_TRACE_EPOCH: OnceLock<Instant> = OnceLock::new();
#[cfg(debug_assertions)]
static FIRST_FRAME_TRACE_EVENTS: OnceLock<Mutex<Vec<(u64, String)>>> = OnceLock::new();
#[cfg(debug_assertions)]
static OPEN_TRACE_ENABLED: OnceLock<bool> = OnceLock::new();
#[cfg(debug_assertions)]
static OPEN_TRACE_MODE: OnceLock<String> = OnceLock::new();
#[cfg(debug_assertions)]
static CLOSE_RACE_DIAGNOSTIC_LOCK: Mutex<()> = Mutex::new(());
#[cfg(debug_assertions)]
// Keep enough history to cover the cold browser-create interval through its
// first main-frame LoadStart. A few hundred samples can be overwritten before
// that milestone because CEF's external pump is frequently rescheduled while
// Chromium starts; 2048 events still bounds diagnostic-only memory use.
const PUMP_TRACE_CAPACITY: usize = 2_048;
#[cfg(debug_assertions)]
static PUMP_TRACE: OnceLock<Mutex<PumpTraceBuffer>> = OnceLock::new();
#[cfg(debug_assertions)]
static PUMP_TRACE_DUMPED: AtomicBool = AtomicBool::new(false);

#[cfg(debug_assertions)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PumpTraceKind {
    CefRequest {
        delay_ms: i64,
    },
    ZgxEnqueue {
        sequence: u64,
        delay_ms: i64,
    },
    EventDelivered {
        sequence: u64,
    },
    Dispatch {
        sequence: u64,
        action: &'static str,
        deadline_delta_us: i128,
    },
    Work {
        elapsed_us: u128,
        thread_cpu_us: Option<u128>,
    },
    LoopStall {
        callback: &'static str,
        elapsed_us: u128,
        thread_cpu_us: Option<u128>,
    },
}

#[cfg(debug_assertions)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PumpTraceEvent {
    host_ns: u64,
    kind: PumpTraceKind,
}

#[cfg(debug_assertions)]
struct PumpTraceBuffer {
    events: VecDeque<PumpTraceEvent>,
    total: u64,
    dropped: u64,
}

#[cfg(debug_assertions)]
impl PumpTraceBuffer {
    fn new() -> Self {
        Self {
            events: VecDeque::with_capacity(PUMP_TRACE_CAPACITY),
            total: 0,
            dropped: 0,
        }
    }

    fn push(&mut self, event: PumpTraceEvent) {
        self.total = self.total.saturating_add(1);
        if self.events.len() == PUMP_TRACE_CAPACITY {
            self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.events.push_back(event);
    }
}

/// Read a CEF tuning variable under its generic `ZGX_CEF_*` name, falling
/// back to the legacy app-specific `POLYSCALE_CEF_*` name so existing
/// deployments keep working across the rename. The fork stays generic: new
/// code must only use the `ZGX_CEF_*` names.
fn cef_env(new: &str, legacy: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(new).or_else(|| std::env::var_os(legacy))
}

/// The embedding app's name, derived from the executable (bundle executables
/// are named after the app) instead of any hardcoded product name, so this
/// backend stays app-agnostic and cheap to rebase onto upstream ZGX.
fn app_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.file_stem().map(|stem| stem.to_string_lossy().into_owned()))
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "app".into())
}

#[cfg(debug_assertions)]
pub(super) fn trace_close_race_impl(message: &str) {
    let result = std::env::var_os("ZGX_CEF_STRESS_RESULT")
        .or_else(|| std::env::var_os("ZGX_CEF_CLOSE_RACE_RESULT"))
        .or_else(|| std::env::var_os("ZGX_CEF_POPUP_CLOSE_RACE_RESULT"))
        .or_else(|| std::env::var_os("ZGX_CEF_DRAG_RESULT"))
        .or_else(|| std::env::var_os("ZGX_CEF_INPUT_RESULT"))
        .or_else(|| std::env::var_os("ZGX_CEF_CRASH_RESULT"));
    let Some(path) = result.map(PathBuf::from) else {
        return;
    };
    let executable = std::env::current_exe().ok().and_then(|path| {
        path.file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    });
    let data_dir = cef_env("ZGX_CEF_DATA_DIR", "POLYSCALE_CEF_DATA_DIR").map(PathBuf::from);
    if !close_race_trace_allowed(
        executable.as_deref(),
        data_dir.as_deref(),
        path.parent(),
        &std::env::temp_dir(),
        std::env::var_os("ZGX_CEF_CLOSE_RACE_RESULT").is_some()
            || std::env::var_os("ZGX_CEF_POPUP_CLOSE_RACE_RESULT").is_some()
            || std::env::var_os("ZGX_CEF_STRESS_RESULT").is_some()
            || std::env::var_os("ZGX_CEF_DRAG_RESULT").is_some()
            || std::env::var_os("ZGX_CEF_INPUT_RESULT").is_some()
            || std::env::var_os("ZGX_CEF_CRASH_RESULT").is_some(),
    ) {
        return;
    }
    let _guard = CLOSE_RACE_DIAGNOSTIC_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let diagnostic = path.with_extension("diagnostic");
    // The 100-cycle stress fixture emits a small lifecycle record for every
    // browser. Keep the log bounded, but large enough to retain the full run.
    if std::fs::metadata(&diagnostic).is_ok_and(|metadata| metadata.len() >= 1024 * 1024) {
        return;
    }
    let message: String = message.chars().take(240).collect();
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(diagnostic)
        .and_then(|mut file| writeln!(file, "{message}"));
}

/// Emit stage timings for a manually reproduced cold-open trace. This is
/// debug-only and opt-in; it records stage names and durations, never URLs or
/// page contents.
#[cfg(debug_assertions)]
pub(super) fn trace_open_enabled() -> bool {
    *OPEN_TRACE_ENABLED.get_or_init(|| {
        std::env::var_os("ZGX_CEF_OPEN_TRACE").as_deref() == Some(std::ffi::OsStr::new("1"))
    })
}

#[cfg(debug_assertions)]
pub(super) fn trace_open_impl(message: &str) {
    if !trace_open_enabled() {
        return;
    }
    let mode = OPEN_TRACE_MODE.get_or_init(|| {
        std::env::var("ZGX_CEF_OPEN_TRACE_MODE").unwrap_or_else(|_| "verbose".into())
    });
    if !open_trace_message_enabled(mode, message) {
        return;
    }
    // Use the same host clock as zgx_gpu::present_log so CEF callbacks and
    // native/GPU presentation records can be merged without relying on
    // millisecond-resolution wall-clock timestamps or per-process epochs.
    let host_ns = zgx_gpu::present_log::now_ns();
    trace_open_impl_at(host_ns, message);
}

#[cfg(debug_assertions)]
fn trace_open_impl_at(host_ns: u64, message: &str) {
    if !trace_open_enabled() {
        return;
    }
    let mode = OPEN_TRACE_MODE.get_or_init(|| {
        std::env::var("ZGX_CEF_OPEN_TRACE_MODE").unwrap_or_else(|_| "verbose".into())
    });
    if !open_trace_message_enabled(mode, message) {
        return;
    }
    let elapsed = OPEN_TRACE_EPOCH.get_or_init(Instant::now).elapsed();
    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    let line = format!(
        "[CEF_OPEN pid={} tid={:?} host_ns={host_ns} unix_ms={unix_ms} +{:.3}ms] {message}",
        std::process::id(),
        std::thread::current().id(),
        elapsed.as_secs_f64() * 1000.
    );
    eprintln!("{line}");
    // LaunchServices does not reliably expose a GUI app's stderr to the
    // shell that started it. An opt-in per-process file lets an isolated
    // packaged fixture retain the same trace. One file per PID avoids
    // cross-process line interleaving when Chromium helpers emit callbacks.
    zgx_gpu::present_log::append_trace_record(&line);
}

/// Keep first-frame milestones in memory so the diagnostic file writes do
/// not run inside CEF's message-pump callback or delay the first composition.
#[cfg(debug_assertions)]
pub(super) fn buffer_first_frame_trace(message: impl Into<String>) {
    if !trace_open_enabled() {
        return;
    }
    FIRST_FRAME_TRACE_EVENTS
        .get_or_init(|| Mutex::new(Vec::with_capacity(8)))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .push((zgx_gpu::present_log::now_ns(), message.into()));
}

#[cfg(debug_assertions)]
pub(super) fn flush_first_frame_trace() {
    let Some(events) = FIRST_FRAME_TRACE_EVENTS.get() else {
        return;
    };
    let mut events = std::mem::take(&mut *events.lock().unwrap_or_else(|p| p.into_inner()));
    events.sort_by_key(|(host_ns, _)| *host_ns);
    for (host_ns, message) in events {
        trace_open_impl_at(host_ns, &message);
    }
}

#[cfg(not(debug_assertions))]
pub(super) fn buffer_first_frame_trace(_message: impl Into<String>) {}

#[cfg(not(debug_assertions))]
pub(super) fn flush_first_frame_trace() {}

#[cfg(debug_assertions)]
fn open_trace_mode() -> &'static str {
    OPEN_TRACE_MODE
        .get_or_init(|| {
            std::env::var("ZGX_CEF_OPEN_TRACE_MODE").unwrap_or_else(|_| "verbose".into())
        })
        .as_str()
}

#[cfg(debug_assertions)]
pub(super) fn diagnostic_pump_trace_enabled() -> bool {
    trace_open_enabled()
        && open_trace_mode() == "diagnostic"
        && !PUMP_TRACE_DUMPED.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(debug_assertions)]
pub(super) fn record_pump_trace(kind: PumpTraceKind) {
    if !diagnostic_pump_trace_enabled()
        || PUMP_TRACE_DUMPED.load(std::sync::atomic::Ordering::Acquire)
    {
        return;
    }
    let trace = PUMP_TRACE.get_or_init(|| Mutex::new(PumpTraceBuffer::new()));
    let mut trace = trace.lock().unwrap_or_else(|poison| poison.into_inner());
    // Stamp while holding the lock so buffer order and host-clock order agree
    // even if a CEF scheduling callback races the UI thread's pump callback.
    trace.push(PumpTraceEvent {
        host_ns: zgx_gpu::present_log::now_ns(),
        kind,
    });
}

#[cfg(debug_assertions)]
fn is_loop_stall(elapsed_us: u128) -> bool {
    elapsed_us >= 1_000
}

#[cfg(debug_assertions)]
pub(super) fn event_loop_thread_cpu_time_ns() -> Option<u128> {
    #[cfg(target_os = "macos")]
    {
        thread_cpu_time_ns()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(debug_assertions)]
pub(super) fn record_event_loop_turn(
    callback: &'static str,
    elapsed_us: u128,
    cpu_started_ns: Option<u128>,
) {
    if !is_loop_stall(elapsed_us) {
        return;
    }
    let thread_cpu_us = cpu_started_ns
        .zip(event_loop_thread_cpu_time_ns())
        .map(|(start, end)| end.saturating_sub(start) / 1_000);
    record_pump_trace(PumpTraceKind::LoopStall {
        callback,
        elapsed_us,
        thread_cpu_us,
    });
}

#[cfg(debug_assertions)]
fn format_pump_trace(events: &[PumpTraceEvent], total: u64, dropped: u64) -> String {
    format!(
        "CEF_PUMP_DIAGNOSTIC count={total} retained={} dropped={dropped} events={events:?}",
        events.len()
    )
}

#[cfg(debug_assertions)]
pub(super) fn dump_pump_trace_at_first_load_start() {
    use std::sync::atomic::Ordering;

    if !diagnostic_pump_trace_enabled() || PUMP_TRACE_DUMPED.swap(true, Ordering::AcqRel) {
        return;
    }
    let (events, total, dropped) = {
        let mut trace = PUMP_TRACE
            .get_or_init(|| Mutex::new(PumpTraceBuffer::new()))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        (
            std::mem::take(&mut trace.events)
                .into_iter()
                .collect::<Vec<_>>(),
            trace.total,
            trace.dropped,
        )
    };
    // One append at the milestone avoids the per-pump file I/O that would
    // perturb the scheduling interval being diagnosed.
    trace_open_impl(&format_pump_trace(&events, total, dropped));
}

fn open_trace_message_enabled(mode: &str, message: &str) -> bool {
    // Exactly one pump record is emitted for the pump which delivered the
    // selected browser's first visible OnPaint. Unlike logging every pump,
    // this gives a direct callback-to-work correlation with negligible I/O.
    if message.starts_with("FIRST_FRAME_CONTAINING_PUMP ") {
        return true;
    }
    if message.starts_with("CEF_CHILD_PROCESS_PRE_LAUNCH ") {
        return true;
    }
    if mode == "diagnostic" {
        // These events are captured as fixed-size records in memory and
        // emitted once at first main-frame LoadStart.
        return ![
            "PUMP_CEF_REQUEST",
            "PUMP_ZGX_ENQUEUE",
            "PUMP_EVENT_DELIVER",
            "PUMP_ZGX_DISPATCH",
            "PUMP_WORK_BEGIN",
            "PUMP_WORK_END",
            "PUMP_REENTRANT",
        ]
        .iter()
        .any(|prefix| message.starts_with(prefix));
    }
    if mode != "milestones" {
        return true;
    }

    // CEF can request an immediate external-pump wakeup many times per
    // second. Logging each request and each do_message_loop_work call
    // perturbs the very scheduling and CPU behavior the fixture measures.
    // Keep non-immediate deadlines and unusually slow pump calls visible.
    if message.starts_with("PUMP_WORK_BEGIN") {
        return false;
    }
    if let Some(elapsed) = message.strip_prefix("PUMP_WORK_END elapsed_us=") {
        return elapsed
            .parse::<u128>()
            .is_ok_and(|elapsed| elapsed >= 2_000);
    }
    if let Some(delay) = message.strip_prefix("PUMP_CEF_REQUEST delay_ms=") {
        let millis = delay
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok());
        return millis.is_some_and(|millis| millis > 0 && millis != 33);
    }
    if let Some(delay) = message.strip_prefix("PUMP_ZGX_ENQUEUE ") {
        let millis = delay
            .split_whitespace()
            .find_map(|field| field.strip_prefix("delay_ms=")?.parse::<u64>().ok());
        return millis.is_some_and(|millis| millis > 0 && millis != 33);
    }
    if message.starts_with("PUMP_EVENT_DELIVER ") {
        return false;
    }
    if let Some(dispatch) = message.strip_prefix("PUMP_ZGX_DISPATCH ") {
        let late_us = dispatch
            .split_whitespace()
            .find_map(|field| field.strip_prefix("deadline_delta_us=")?.parse::<i128>().ok());
        // Ordinary frame/event-loop jitter is frequent and logging it makes
        // the diagnostic itself dominate CPU, stderr and disk I/O. Keep only
        // genuinely missed scheduling deadlines in milestone mode; the
        // bounded diagnostic ring retains the full event stream separately.
        return late_us.is_some_and(|delta| delta <= -20_000);
    }
    true
}

#[cfg(debug_assertions)]
pub(super) fn close_race_fixture_enabled() -> bool {
    let Some(path) = std::env::var_os("ZGX_CEF_CLOSE_RACE_RESULT").map(PathBuf::from) else {
        return false;
    };
    let executable = std::env::current_exe().ok().and_then(|path| {
        path.file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    });
    let data_dir = cef_env("ZGX_CEF_DATA_DIR", "POLYSCALE_CEF_DATA_DIR").map(PathBuf::from);
    close_race_trace_allowed(
        executable.as_deref(),
        data_dir.as_deref(),
        path.parent(),
        &std::env::temp_dir(),
        true,
    )
}

#[cfg(not(debug_assertions))]
#[inline(always)]
pub(super) fn close_race_fixture_enabled() -> bool {
    false
}

#[cfg(debug_assertions)]
fn close_race_trace_allowed(
    executable: Option<&str>,
    data_dir: Option<&std::path::Path>,
    diagnostic_parent: Option<&std::path::Path>,
    temp_dir: &std::path::Path,
    fixture_flag: bool,
) -> bool {
    if !fixture_flag
        || executable != Some("cef_web_view")
        || !mock_keychain_allowed(executable, data_dir, temp_dir, true)
    {
        return false;
    }
    let (Some(parent), Ok(temp_dir)) = (diagnostic_parent, temp_dir.canonicalize()) else {
        return false;
    };
    parent
        .canonicalize()
        .is_ok_and(|parent| parent.starts_with(temp_dir))
}

fn browsers() -> &'static Mutex<BrowserTracker> {
    BROWSERS.get_or_init(|| Mutex::new(BrowserTracker::default()))
}

thread_local! {
    static RUNTIME: RefCell<Option<Runtime>> = const { RefCell::new(None) };
    static SCHEDULER: RefCell<Option<PumpScheduler>> = const { RefCell::new(None) };
    static PUMPING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PUMP_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    #[cfg(debug_assertions)]
    static PUMP_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    // Non-zero only while cef::do_message_loop_work is executing on this
    // thread. CEF callbacks can read this to prove whether they ran inside a
    // particular pump call instead of inferring it from nearby timestamps.
    #[cfg(debug_assertions)]
    static ACTIVE_PUMP_ID: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(debug_assertions)]
    static ACTIVE_PUMP_START_NS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    #[cfg(debug_assertions)]
    static ACTIVE_PUMP_CPU_START_NS: std::cell::Cell<Option<u128>> = const { std::cell::Cell::new(None) };
    #[cfg(debug_assertions)]
    static ACTIVE_PUMP_FIRST_FRAME_BROWSER: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static PROCESSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    #[cfg(target_os = "windows")]
    static WINDOWS_MAIN_ARGS: RefCell<Option<cef::MainArgs>> = const { RefCell::new(None) };
    #[cfg(target_os = "windows")]
    static WINDOWS_SANDBOX_INFO: std::cell::Cell<*mut u8> = const { std::cell::Cell::new(std::ptr::null_mut()) };
    #[cfg(target_os = "macos")]
    static LIBRARY: RefCell<Option<cef::library_loader::LibraryLoader>> = const { RefCell::new(None) };
}
static SHUTDOWN_COMPLETE: AtomicBool = AtomicBool::new(false);

struct Runtime {
    contexts: HashMap<String, RequestContext>,
    permissions: HashMap<String, PermissionStoreHandle>,
    /// Visited-origin registries of persistent profiles, loaded from disk
    /// when the profile opens. Ephemeral registries live only in their page
    /// and popup owners, so they drop with the last browser using them.
    origins: HashMap<String, OriginStoreHandle>,
    browsers: HashMap<i32, Browser>,
    deferred_browser_closes: VecDeque<Browser>,
    shutting_down: bool,
}

pub(super) type PermissionStoreHandle = Rc<RefCell<SitePermissionStore>>;

pub(super) struct SitePermissionStore {
    decisions: HashMap<String, bool>,
    path: Option<PathBuf>,
}

impl SitePermissionStore {
    pub(super) fn decision(&self, origin: &str, permission: &str) -> Option<bool> {
        self.decisions
            .get(&permission_key(origin, permission))
            .copied()
    }

    pub(super) fn remember(
        &mut self,
        origin: &str,
        permission: &str,
        allowed: bool,
    ) -> Result<(), String> {
        self.decisions
            .insert(permission_key(origin, permission), allowed);
        self.persist()
    }

    pub(super) fn forget_origin(&mut self, origin: &str) -> Result<(), String> {
        let prefix = format!("{origin}\n");
        self.decisions.retain(|key, _| !key.starts_with(&prefix));
        self.persist()
    }

    fn persist(&self) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(&self.decisions)
            .map_err(|error| format!("cannot encode website permissions: {error}"))?;
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, bytes)
            .map_err(|error| format!("cannot write website permissions: {error}"))?;
        #[cfg(target_os = "windows")]
        if path.exists() {
            std::fs::remove_file(path)
                .map_err(|error| format!("cannot replace website permissions: {error}"))?;
        }
        std::fs::rename(&temporary, path)
            .map_err(|error| format!("cannot save website permissions: {error}"))
    }
}

fn permission_key(origin: &str, permission: &str) -> String {
    format!("{origin}\n{permission}")
}

wrap_browser_process_handler! {
    struct PumpHandler { schedule: Arc<dyn Fn(i64)> }
    impl BrowserProcessHandler {
    fn on_before_child_process_launch(&self, command_line: Option<&mut CommandLine>) {
        // Opt-in development trace only. Do not log argv or user data: only the
        // CEF child process type and the browser-process monotonic timestamp.
        #[cfg(debug_assertions)]
        if super::trace_open_enabled() {
            let process_type = command_line
                .and_then(|line| {
                    let name = CefString::from("type");
                    if line.has_switch(Some(&name)) == 0 {
                        return None;
                    }
                    let value = line.switch_value(Some(&name));
                    Some(CefString::from(&value).to_string())
                })
                .filter(|value| {
                    matches!(
                        value.as_str(),
                        "renderer" | "gpu-process" | "utility" | "zygote"
                    )
                })
                .unwrap_or_else(|| "other".to_owned());
            super::cef_open_trace!(&format!(
                "CEF_CHILD_PROCESS_PRE_LAUNCH process_type={process_type} pid={} host_ns={}",
                std::process::id(),
                zgx_gpu::present_log::now_ns(),
            ));
        }
    }

    fn on_schedule_message_pump_work(&self, delay_ms: i64) {
        #[cfg(debug_assertions)]
        record_pump_trace(PumpTraceKind::CefRequest { delay_ms });
        super::cef_open_trace!(&format!(
            "PUMP_CEF_REQUEST delay_ms={delay_ms} pid={}",
            std::process::id()
        ));
        schedule_while_running(
            SHUTDOWN_COMPLETE.load(std::sync::atomic::Ordering::Acquire),
            Some(&self.schedule),
            delay_ms,
        );
    }
    }
}

wrap_app! {
    struct CEFApplication { handler: BrowserProcessHandler, renderer: RenderProcessHandler, mock_keychain: bool, disable_gpu: bool }
    impl App {
        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> { Some(self.handler.clone()) }
        fn render_process_handler(&self) -> Option<RenderProcessHandler> { Some(self.renderer.clone()) }
        fn on_before_command_line_processing(
            &self,
            process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            let _ = process_type;
            if let Some(command_line) = command_line {
                #[cfg(target_os = "macos")]
                if self.mock_keychain {
                    let switch: CefString = "use-mock-keychain".into();
                    command_line.append_switch(Some(&switch));
                }
                // Headless machines without a usable GPU device make Chromium's
                // GPU process abort the browser ("GPU process isn't usable");
                // automated fixtures can opt into software rendering there.
                if self.disable_gpu {
                    for name in ["disable-gpu", "no-sandbox"] {
                        let switch: CefString = name.into();
                        command_line.append_switch(Some(&switch));
                    }
                }
            }
        }
    }
}

pub(super) fn set_scheduler(schedule: PumpScheduler) {
    if !SHUTDOWN_COMPLETE.load(std::sync::atomic::Ordering::Acquire) {
        SCHEDULER.with(|slot| *slot.borrow_mut() = Some(schedule));
    }
}

pub(super) fn schedule_work(delay_ms: i64) {
    SCHEDULER.with(|slot| {
        schedule_while_running(
            SHUTDOWN_COMPLETE.load(std::sync::atomic::Ordering::Acquire),
            slot.borrow().as_ref(),
            delay_ms,
        );
    });
}

fn schedule_while_running(
    shutdown_complete: bool,
    scheduler: Option<&PumpScheduler>,
    delay_ms: i64,
) -> bool {
    if shutdown_complete {
        return false;
    }
    let Some(scheduler) = scheduler else {
        return false;
    };
    scheduler(delay_ms);
    true
}

/// Must run before ZGX or application data are initialized. A non-negative
/// result means CEF owns this process as a renderer/GPU/helper process.
pub(super) fn execute_process() -> Result<Option<i32>, String> {
    if PROCESSED.with(std::cell::Cell::get) {
        return Ok(None);
    }
    #[cfg(target_os = "windows")]
    if WINDOWS_MAIN_ARGS.with(|args| args.borrow().is_none()) {
        return Err("CEF on Windows must be launched through its sandbox bootstrap".into());
    }
    execute_process_with_args(Args::new(), std::ptr::null_mut())
}

#[cfg(target_os = "windows")]
pub(super) fn execute_process_with_windows_context(
    instance: cef::sys::HINSTANCE,
    sandbox_info: *mut u8,
) -> Result<Option<i32>, String> {
    if sandbox_info.is_null() {
        return Err("CEF Windows bootstrap did not provide sandbox information".into());
    }
    let main_args = cef::MainArgs { instance };
    WINDOWS_MAIN_ARGS.with(|args| *args.borrow_mut() = Some(main_args.clone()));
    WINDOWS_SANDBOX_INFO.with(|stored| stored.set(sandbox_info));
    execute_process_with_args(Args::from(main_args), sandbox_info)
}

fn execute_process_with_args(args: Args, sandbox_info: *mut u8) -> Result<Option<i32>, String> {
    if PROCESSED.with(std::cell::Cell::get) {
        return Ok(None);
    }
    #[cfg(target_os = "macos")]
    LIBRARY.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            let exe = std::env::current_exe().map_err(|error| error.to_string())?;
            let loader = cef::library_loader::LibraryLoader::new(&exe, false);
            if !loader.load() {
                return Err("CEF framework failed to load".to_owned());
            }
            *slot = Some(loader);
        }
        Ok::<(), String>(())
    })?;
    let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
    let handler = PumpHandler::new(Arc::new(|_| {}));
    let renderer = super::bridge::render_process_handler();
    let mut app = CEFApplication::new(handler, renderer, use_mock_keychain(), use_disable_gpu());
    super::cef_open_trace!(&format!("EXECUTE_PROCESS_START pid={}", std::process::id()));
    let code = cef::execute_process(Some(args.as_main_args()), Some(&mut app), sandbox_info);
    PROCESSED.with(|done| done.set(true));
    let result = (code >= 0).then_some(code);
    super::cef_open_trace!(&format!(
        "EXECUTE_PROCESS_RETURN pid={} helper={} code={code}",
        std::process::id(),
        result.is_some()
    ));
    Ok(result)
}

/// Run the bundled helper executable with the same renderer-process
/// integration as the browser process. CEF requires the App to be supplied to
/// `execute_process` in renderers; passing `None` silently disables the V8
/// message bridge.
pub(super) fn execute_helper_process() -> Result<Option<i32>, String> {
    let args = Args::new();
    #[cfg(target_os = "macos")]
    let _sandbox = {
        let mut sandbox = cef::sandbox::Sandbox::new();
        sandbox.initialize(args.as_main_args());
        sandbox
    };
    #[cfg(target_os = "macos")]
    LIBRARY.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            let exe = std::env::current_exe().map_err(|error| error.to_string())?;
            let loader = cef::library_loader::LibraryLoader::new(&exe, true);
            if !loader.load() {
                return Err("CEF framework failed to load in helper".to_owned());
            }
            *slot = Some(loader);
        }
        Ok::<(), String>(())
    })?;
    let _ = cef::api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
    let handler = PumpHandler::new(Arc::new(|_| {}));
    let renderer = super::bridge::render_process_handler();
    let mut app = CEFApplication::new(handler, renderer, use_mock_keychain(), use_disable_gpu());
    let code = cef::execute_process(
        Some(args.as_main_args()),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    Ok((code >= 0).then_some(code))
}

fn runtime_dir() -> Result<PathBuf, String> {
    if let Some(path) = cef_env("ZGX_CEF_DIR", "POLYSCALE_CEF_DIR") {
        return Ok(PathBuf::from(path));
    }
    std::env::current_exe()
        .map_err(|error| format!("cannot locate executable: {error}"))?
        .parent()
        .map(PathBuf::from)
        .ok_or_else(|| "executable has no parent directory".into())
}

fn initialize_inner() -> Result<Runtime, String> {
    super::cef_open_trace!("INITIALIZE_INNER_BEGIN");
    if !PROCESSED.with(std::cell::Cell::get) {
        return Err("CEF execute_process() must run before ZGX application initialization".into());
    }
    #[cfg(target_os = "windows")]
    let args = Args::from(
        WINDOWS_MAIN_ARGS
            .with(|args| args.borrow().clone())
            .ok_or("CEF Windows main args were not provided by the sandbox bootstrap")?,
    );
    #[cfg(not(target_os = "windows"))]
    let args = Args::new();
    let root = runtime_dir()?;
    let app_name = app_name();
    #[cfg(not(target_os = "windows"))]
    let helper_name = cef_env("ZGX_CEF_HELPER_APP", "POLYSCALE_CEF_HELPER_APP")
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_else(|| format!("{app_name} Helper"));
    #[cfg(target_os = "macos")]
    let framework = root.join("../Frameworks/Chromium Embedded Framework.framework");
    #[cfg(target_os = "macos")]
    let helper = root.join(format!(
        "../Frameworks/{helper_name}.app/Contents/MacOS/{helper_name}"
    ));
    #[cfg(target_os = "macos")]
    let resources = framework.join("Resources");
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let helper = root.join(if cfg!(target_os = "windows") {
        format!("{helper_name}.exe")
    } else {
        helper_name
    });
    #[cfg(not(target_os = "macos"))]
    let resources = root.clone();
    let cache_root = data_root()?;
    std::fs::create_dir_all(&cache_root)
        .map_err(|error| format!("cannot create CEF cache root: {error}"))?;
    let log_file = cef_env("ZGX_CEF_LOG", "POLYSCALE_CEF_LOG").map(PathBuf::from);
    let settings = Settings {
        windowless_rendering_enabled: 1,
        external_message_pump: 1,
        no_sandbox: 0,
        #[cfg(not(target_os = "windows"))]
        browser_subprocess_path: helper.to_string_lossy().as_ref().into(),
        #[cfg(target_os = "macos")]
        framework_dir_path: framework.to_string_lossy().as_ref().into(),
        resources_dir_path: resources.to_string_lossy().as_ref().into(),
        locales_dir_path: resources.join("locales").to_string_lossy().as_ref().into(),
        root_cache_path: cache_root.to_string_lossy().as_ref().into(),
        log_file: log_file
            .as_ref()
            .map(|path| path.to_string_lossy().as_ref().into())
            .unwrap_or_default(),
        log_severity: LogSeverity::WARNING,
        ..Default::default()
    };
    super::cef_open_trace!("INITIALIZE_SETTINGS_READY");
    let schedule = SCHEDULER
        .with(|slot| slot.borrow().clone())
        .ok_or("CEF message pump was not connected to the ZGX event loop")?;
    let handler = PumpHandler::new(schedule);
    let mut app = CEFApplication::new(
        handler,
        super::bridge::render_process_handler(),
        use_mock_keychain(),
        use_disable_gpu(),
    );
    #[cfg(target_os = "windows")]
    let sandbox_info = WINDOWS_SANDBOX_INFO.with(std::cell::Cell::get);
    #[cfg(not(target_os = "windows"))]
    let sandbox_info = std::ptr::null_mut();
    #[cfg(debug_assertions)]
    let diagnostic_init_timing = diagnostic_pump_trace_enabled();
    #[cfg(debug_assertions)]
    let init_cpu_started_ns = diagnostic_init_timing
        .then(event_loop_thread_cpu_time_ns)
        .flatten();
    #[cfg(debug_assertions)]
    let init_started = std::time::Instant::now();
    super::cef_open_trace!("CEF_INITIALIZE_CALL_BEGIN");
    let initialized = cef::initialize(
        Some(args.as_main_args()),
        Some(&settings),
        Some(&mut app),
        sandbox_info,
    );
    #[cfg(debug_assertions)]
    if diagnostic_init_timing {
        let thread_cpu_us = init_cpu_started_ns
            .zip(event_loop_thread_cpu_time_ns())
            .map(|(start, end)| end.saturating_sub(start) / 1_000);
        super::cef_open_trace!(&format!(
            "CEF_INITIALIZE_CALL_TIMING wall_us={} thread_cpu_us={thread_cpu_us:?}",
            init_started.elapsed().as_micros()
        ));
    }
    super::cef_open_trace!(&format!(
        "CEF_INITIALIZE_CALL_RETURN initialized={}",
        initialized != 0
    ));
    if initialized == 0 {
        return Err("CEF initialization failed (sandbox is required)".into());
    }
    Ok(Runtime {
        contexts: HashMap::new(),
        permissions: HashMap::new(),
        origins: HashMap::new(),
        browsers: HashMap::new(),
        deferred_browser_closes: VecDeque::new(),
        shutting_down: false,
    })
}

fn use_mock_keychain() -> bool {
    // Explicit override wins: ZGX_CEF_KEYCHAIN=mock|system (legacy POLYSCALE_CEF_KEYCHAIN still honored).
    if let Some(mode) = cef_env("ZGX_CEF_KEYCHAIN", "POLYSCALE_CEF_KEYCHAIN") {
        return mode.to_string_lossy().eq_ignore_ascii_case("mock");
    }
    let executable = std::env::current_exe().ok().and_then(|path| {
        path.file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    });
    let data_dir = cef_env("ZGX_CEF_DATA_DIR", "POLYSCALE_CEF_DATA_DIR").map(PathBuf::from);
    if mock_keychain_allowed(
        executable.as_deref(),
        data_dir.as_deref(),
        &std::env::temp_dir(),
        mock_keychain_requested(|name| std::env::var_os(name).is_some()),
    ) {
        return true;
    }
    // A properly Developer-ID-signed build may use the real login keychain
    // (macOS then asks once and "Always Allow" persists for that signature).
    // Ad-hoc-signed or unsigned local builds would be prompted on EVERY
    // launch because the signature changes each build — use the mock
    // keychain there so dev builds never nag for the admin password.
    #[cfg(target_os = "macos")]
    {
        static SIGNED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        return *SIGNED.get_or_init(|| !developer_id_signed());
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// True when the running executable carries a Developer ID (trusted)
/// signature, i.e. not an ad-hoc (`-`) or unsigned binary.
#[cfg(target_os = "macos")]
fn developer_id_signed() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let Ok(output) = std::process::Command::new("codesign")
        .args(["-dv", "--verbose=4"])
        .arg(&exe)
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stderr);
    text.lines()
        .find(|line| line.starts_with("Authority="))
        .is_some_and(|line| {
            let authority = line.trim_start_matches("Authority=");
            !authority.is_empty() && authority != "-" && !authority.starts_with("adhoc")
        })
}

/// Whether an automated fixture asked for software rendering (a machine with
/// no usable GPU device would otherwise abort Chromium's GPU process).
fn use_disable_gpu() -> bool {
    std::env::var_os("ZGX_CEF_DISABLE_GPU").is_some() && use_mock_keychain()
}

fn mock_keychain_allowed(
    executable: Option<&str>,
    data_dir: Option<&std::path::Path>,
    temp_dir: &std::path::Path,
    fixture_flag: bool,
) -> bool {
    if !fixture_flag || !matches!(executable, Some("cef_web_view" | "browser_profile_fixture")) {
        return false;
    }
    let (Some(data_dir), Ok(temp_dir)) = (data_dir, temp_dir.canonicalize()) else {
        return false;
    };
    data_dir
        .canonicalize()
        .is_ok_and(|data_dir| data_dir.starts_with(temp_dir))
}

fn mock_keychain_requested(mut present: impl FnMut(&str) -> bool) -> bool {
    [
        "ZGX_CEF_TEST_FIXTURE",
        "ZGX_CEF_PROFILE_FIXTURE",
        "ZGX_CEF_EVAL_RESULT",
        "ZGX_CEF_EVENT_RESULT",
        "ZGX_CEF_DOWNLOAD_RESULT",
        "ZGX_CEF_INPUT_RESULT",
        "ZGX_CEF_SITE_DATA_RESULT",
        "ZGX_CEF_LATE_LOAD_RESULT",
        "ZGX_CEF_CLOSE_RACE_RESULT",
        "ZGX_CEF_POPUP_CLOSE_RACE_RESULT",
        "ZGX_CEF_STRESS_RESULT",
        "ZGX_CEF_NAV_EVAL_RACE_RESULT",
        "ZGX_CEF_POPUP_RESULT",
    ]
    .iter()
    .any(|name| present(name))
}

/// Initialize CEF once on the UI thread. The caller must run
/// `execute_process()` before constructing the ZGX app to handle helper
/// processes without starting SQLite, Luau or a window.
pub(super) fn initialize() -> Result<(), String> {
    RUNTIME.with(|runtime| {
        if runtime.borrow().is_some() {
            return Ok(());
        }
        super::cef_open_trace!("RUNTIME_INIT_START");
        *runtime.borrow_mut() = Some(initialize_inner()?);
        super::cef_open_trace!("RUNTIME_INIT_DONE");
        Ok(())
    })
}

pub(super) fn request_context(profile: &str, persistent: bool) -> Result<RequestContext, String> {
    initialize()?;
    RUNTIME.with(|runtime| {
        let mut runtime = runtime.borrow_mut();
        let runtime = runtime.as_mut().expect("runtime initialized");
        if persistent {
            if let Some(context) = runtime.contexts.get(profile) {
                super::cef_open_trace!("REQUEST_CONTEXT_CACHE_HIT persistent=true");
                return Ok(context.clone());
            }
        }
        super::cef_open_trace!(&format!(
            "REQUEST_CONTEXT_CREATE_START persistent={persistent}"
        ));
        let mut settings = RequestContextSettings::default();
        if persistent {
            let root = data_root()?;
            std::fs::create_dir_all(&root)
                .map_err(|error| format!("cannot create CEF profile store: {error}"))?;
            let cache_path = root.join(profile_component(profile)?);
            std::fs::create_dir_all(&cache_path)
                .map_err(|error| format!("cannot create CEF profile store: {error}"))?;
            settings.cache_path = cache_path.to_string_lossy().as_ref().into();
        }
        let context = {
            super::cef_open_trace!(&format!(
                "REQUEST_CONTEXT_CALL_BEGIN persistent={persistent}"
            ));
            #[cfg(debug_assertions)]
            let diagnostic_context_timing = diagnostic_pump_trace_enabled();
            #[cfg(debug_assertions)]
            let cpu_started_ns = diagnostic_context_timing
                .then(event_loop_thread_cpu_time_ns)
                .flatten();
            #[cfg(debug_assertions)]
            let started = std::time::Instant::now();
            let context = cef::request_context_create_context(Some(&settings), None);
            #[cfg(debug_assertions)]
            if diagnostic_context_timing {
                let thread_cpu_us = cpu_started_ns
                    .zip(event_loop_thread_cpu_time_ns())
                    .map(|(start, end)| end.saturating_sub(start) / 1_000);
                super::cef_open_trace!(&format!(
                    "REQUEST_CONTEXT_CALL_TIMING wall_us={} thread_cpu_us={thread_cpu_us:?}",
                    started.elapsed().as_micros()
                ));
            }
            context
        }
        .ok_or_else(|| format!("CEF could not create request context for profile `{profile}`"))?;
        super::cef_open_trace!(&format!(
            "REQUEST_CONTEXT_CALL_RETURN persistent={persistent}"
        ));
        super::cef_open_trace!(&format!(
            "REQUEST_CONTEXT_CREATE_DONE persistent={persistent}"
        ));
        if persistent {
            runtime.contexts.insert(profile.to_owned(), context.clone());
        }
        Ok(context)
    })
}

pub(super) fn permission_store(
    profile: &str,
    persistent: bool,
) -> Result<PermissionStoreHandle, String> {
    initialize()?;
    RUNTIME.with(|runtime| {
        let mut runtime = runtime.borrow_mut();
        let runtime = runtime.as_mut().expect("runtime initialized");
        if persistent {
            if let Some(store) = runtime.permissions.get(profile) {
                return Ok(store.clone());
            }
        }
        let path = if persistent {
            let directory = data_root()?.join(profile_component(profile)?);
            std::fs::create_dir_all(&directory)
                .map_err(|error| format!("cannot create website permission store: {error}"))?;
            Some(directory.join("site-permissions.json"))
        } else {
            None
        };
        let decisions = match path.as_ref().filter(|path| path.is_file()) {
            Some(path) => {
                let bytes = std::fs::read(path)
                    .map_err(|error| format!("cannot read website permissions: {error}"))?;
                serde_json::from_slice(&bytes)
                    .map_err(|error| format!("invalid website permission store: {error}"))?
            }
            _ => HashMap::new(),
        };
        let store = Rc::new(RefCell::new(SitePermissionStore { decisions, path }));
        if persistent {
            runtime
                .permissions
                .insert(profile.to_owned(), store.clone());
        }
        Ok(store)
    })
}

fn data_root() -> Result<PathBuf, String> {
    if let Some(path) = cef_env("ZGX_CEF_DATA_DIR", "POLYSCALE_CEF_DATA_DIR") {
        return Ok(PathBuf::from(path));
    }
    let app_dir = app_name();
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is not set")?
        .join(format!("Library/Application Support/{app_dir}/Chromium"));
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or("LOCALAPPDATA is not set")?
        .join(format!("{app_dir}/Chromium"));
    #[cfg(target_os = "linux")]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .ok_or("no user data directory is set")?
        .join(format!("{}/chromium", app_dir.to_lowercase()));
    Ok(base)
}

fn profile_component(profile: &str) -> Result<String, String> {
    if profile.is_empty() || profile.len() > 512 {
        return Err("CEF profile ID must contain 1 to 512 bytes".into());
    }
    let mut encoded = String::from("p-");
    for byte in profile.bytes() {
        encoded.push_str(&format!("{byte:02x}"));
    }
    Ok(encoded)
}

pub(super) fn pump() {
    let pump_started = std::time::Instant::now();
    #[cfg(debug_assertions)]
    let cpu_started_ns = diagnostic_pump_trace_enabled()
        .then(event_loop_thread_cpu_time_ns)
        .flatten();
    #[cfg(debug_assertions)]
    let pump_number = PUMP_CALLS.with(|count| {
        let next = count.get().saturating_add(1);
        count.set(next);
        next
    });
    #[cfg(debug_assertions)]
    let mut first_frame_pump_measurement = None;
    #[cfg(debug_assertions)]
    if pump_number <= 32 {
        super::cef_trace!(&format!("PUMP begin n={pump_number}"));
    }
    if !PUMPING.with(enter_pump) {
        super::cef_open_trace!("PUMP_REENTRANT deferred=true");
        super::cef_trace!("PUMP reentrant deferred");
        // CEF may enter a nested native message loop while work is running.
        // Record the request; do not schedule into the nested loop, which
        // could otherwise spin before the active call returns.
        PUMP_DEFERRED.with(defer_pump);
        return;
    }
    RUNTIME.with(|runtime| {
        let initialized = runtime.borrow().is_some();
        if initialized {
            #[cfg(debug_assertions)]
            {
                ACTIVE_PUMP_ID.with(|active| active.set(pump_number));
                ACTIVE_PUMP_START_NS.with(|start| start.set(zgx_gpu::present_log::now_ns()));
                ACTIVE_PUMP_FIRST_FRAME_BROWSER.with(|browser| browser.set(0));
                #[cfg(target_os = "macos")]
                let trace_armed = super::first_frame_trace_target_armed();
                #[cfg(target_os = "macos")]
                ACTIVE_PUMP_CPU_START_NS.with(|start| {
                    start.set(trace_armed.then(thread_cpu_time_ns).flatten())
                });
            }
            #[cfg(debug_assertions)]
            let cef_call_started = std::time::Instant::now();
            cef::do_message_loop_work();
            #[cfg(debug_assertions)]
            {
                let first_frame_browser =
                    ACTIVE_PUMP_FIRST_FRAME_BROWSER.with(std::cell::Cell::get);
                if first_frame_browser != 0 {
                    let start_ns = ACTIVE_PUMP_START_NS.with(std::cell::Cell::get);
                    let elapsed_us = cef_call_started.elapsed().as_micros();
                    let end_ns = zgx_gpu::present_log::now_ns();
                    #[cfg(target_os = "macos")]
                    let thread_cpu_elapsed_us = ACTIVE_PUMP_CPU_START_NS
                        .with(std::cell::Cell::get)
                        .zip(thread_cpu_time_ns())
                        .map(|(start, end)| end.saturating_sub(start) / 1_000);
                    #[cfg(not(target_os = "macos"))]
                    let thread_cpu_elapsed_us: Option<u128> = None;
                    first_frame_pump_measurement = Some((
                        first_frame_browser,
                        start_ns,
                        end_ns,
                        elapsed_us,
                        thread_cpu_elapsed_us,
                    ));
                }
                ACTIVE_PUMP_ID.with(|active| active.set(0));
                ACTIVE_PUMP_START_NS.with(|start| start.set(0));
                ACTIVE_PUMP_CPU_START_NS.with(|start| start.set(None));
                ACTIVE_PUMP_FIRST_FRAME_BROWSER.with(|browser| browser.set(0));
            }
        }
    });
    #[cfg(debug_assertions)]
    if let Some((browser_id, start_ns, end_ns, elapsed_us, thread_cpu_elapsed_us)) =
        first_frame_pump_measurement
    {
        buffer_first_frame_trace(format!(
            "FIRST_FRAME_CONTAINING_PUMP id={pump_number} browser_id={browser_id} start_host_ns={start_ns} end_host_ns={end_ns} elapsed_us={elapsed_us} thread_cpu_us={thread_cpu_elapsed_us:?}"
        ));
    }
    let elapsed_us = pump_started.elapsed().as_micros();
    #[cfg(debug_assertions)]
    let thread_cpu_us = cpu_started_ns
        .zip(event_loop_thread_cpu_time_ns())
        .map(|(start, end)| end.saturating_sub(start) / 1_000);
    #[cfg(debug_assertions)]
    record_pump_trace(PumpTraceKind::Work {
        elapsed_us,
        thread_cpu_us,
    });
    PUMPING.with(|pumping| pumping.set(false));
    if PUMP_DEFERRED.with(take_deferred_pump) {
        super::cef_trace!("PUMP deferred request scheduled after return");
        schedule_work(0);
    }
}

pub(super) fn is_pumping() -> bool {
    PUMPING.with(std::cell::Cell::get)
}

/// Diagnostic-only CEF runtime initialization. It deliberately creates no
/// RequestContext or browser; callers must invoke it on the application UI
/// thread, after execute_process and outside a CEF callback.
pub(super) fn warmup() -> Result<bool, String> {
    let already_initialized = RUNTIME.with(|runtime| runtime.borrow().is_some());
    initialize()?;
    Ok(!already_initialized)
}

#[cfg(target_os = "macos")]
fn thread_cpu_time_ns() -> Option<u128> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // CLOCK_THREAD_CPUTIME_ID is supported by Darwin and measures CPU
    // consumed by the calling thread, letting the trace distinguish CEF work
    // from time descheduled while inside the external-pump call.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    (result == 0).then(|| {
        (time.tv_sec.max(0) as u128) * 1_000_000_000 + time.tv_nsec.max(0) as u128
    })
}

/// Return the ID of the CEF message-loop invocation currently executing on
/// this thread. `None` means this callback was delivered outside the explicit
/// external-pump call (or this is a non-debug build).
pub(super) fn active_pump_id() -> Option<usize> {
    #[cfg(debug_assertions)]
    {
        return ACTIVE_PUMP_ID.with(|active| match active.get() {
            0 => None,
            id => Some(id),
        });
    }
    #[cfg(not(debug_assertions))]
    None
}

/// Correlate the first visible paint with the exact explicit CEF pump that
/// delivered it. The browser ID must be the currently armed trace target.
#[cfg(debug_assertions)]
pub(super) fn mark_first_frame_in_active_pump(browser_id: u64) {
    if active_pump_id().is_some() && super::first_frame_pump_trace_targets(browser_id) {
        ACTIVE_PUMP_FIRST_FRAME_BROWSER.with(|active| active.set(browser_id));
    }
}

#[cfg(not(debug_assertions))]
pub(super) fn mark_first_frame_in_active_pump(_browser_id: u64) {}

fn enter_pump(pumping: &std::cell::Cell<bool>) -> bool {
    if pumping.get() {
        false
    } else {
        pumping.set(true);
        true
    }
}

fn defer_pump(deferred: &std::cell::Cell<bool>) {
    deferred.set(true);
}

fn take_deferred_pump(deferred: &std::cell::Cell<bool>) -> bool {
    deferred.replace(false)
}

pub(super) fn browser_creation_started() -> u64 {
    let mut tracker = browsers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    tracker.next_creation_id = tracker
        .next_creation_id
        .checked_add(1)
        .expect("CEF browser creation ID exhausted");
    let id = tracker.next_creation_id;
    assert!(
        tracker.pending_creations.insert(id, false).is_none(),
        "CEF browser creation ID was reused"
    );
    assert!(
        tracker
            .pending_since
            .insert(id, std::time::Instant::now())
            .is_none(),
        "CEF browser creation timestamp was reused"
    );
    super::cef_trace!(&format!("CREATE_START id={id}"));
    super::cef_open_trace!(&format!("CREATE_START id={id}"));
    id
}

/// Keeps a popup's child controller alive until the child browser closes.
pub(super) fn retain_child_web(creation_id: u64, web: zgx::web_view::WebView) {
    CHILD_WEBS.with(|webs| webs.borrow_mut().insert(creation_id, web));
}

/// Drops a popup's child controller (creation aborted or browser closed).
pub(super) fn release_child_web(creation_id: u64) {
    CHILD_WEBS.with(|webs| {
        webs.borrow_mut().remove(&creation_id);
    });
}

/// Drops a popup's child controller on a later event-loop turn. Dropping the
/// last strong `WebView` can run `CefWebView`'s Drop, which asks CEF to close
/// the browser — so it must never run while a CEF callback (on_before_close,
/// on_before_popup_aborted, ...) is still on the stack.
pub(super) fn release_child_web_deferred(creation_id: u64) {
    zgx::native_view::post(move || release_child_web(creation_id));
}

pub(super) fn browser_creation_failed(creation_id: u64) -> bool {
    release_child_web(creation_id);
    let mut tracker = browsers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let removed = tracker.pending_creations.remove(&creation_id).is_some();
    tracker.pending_since.remove(&creation_id);
    super::cef_trace!(&format!(
        "CREATE_REJECTED id={creation_id} tracked={removed}"
    ));
    removed
}

/// Marks an accepted asynchronous creation as unwanted without releasing it
/// from the shutdown barrier. CEF may still complete the request; its callback
/// must then close the browser and keep it tracked until `on_before_close`.
pub(super) fn browser_creation_cancelled(creation_id: u64) -> bool {
    let mut tracker = browsers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let Some(cancelled) = tracker.pending_creations.get_mut(&creation_id) else {
        return false;
    };
    if *cancelled {
        super::cef_trace!(&format!("CREATE_CANCEL_DUPLICATE id={creation_id}"));
        return false;
    }
    *cancelled = true;
    super::cef_trace!(&format!("CREATE_CANCEL id={creation_id}"));
    true
}

/// Records every browser CEF actually creates, even if its creation token was
/// already canceled. The return value tells the caller whether this browser
/// still belongs to a live creation request; late browsers must be closed.
pub(super) fn browser_created(creation_id: u64, identifier: i32) -> bool {
    let mut tracker = browsers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let creation_was_pending = tracker.pending_creations.remove(&creation_id) == Some(false);
    tracker.pending_since.remove(&creation_id);
    super::cef_trace!(&format!(
        "ON_AFTER_CREATED id={creation_id} browser={identifier} active={creation_was_pending}"
    ));
    super::cef_open_trace!(&format!(
        "AFTER_CREATED id={creation_id} browser={identifier} active={creation_was_pending}"
    ));
    assert!(
        tracker.open_ids.insert(identifier),
        "CEF reused a browser ID while the previous browser was still open"
    );
    creation_was_pending
}

pub(super) fn register_browser(browser: &Browser) -> Result<(), String> {
    let identifier = browser.identifier();
    let mut failure = None;
    RUNTIME.with(|runtime| {
        let mut runtime = runtime.borrow_mut();
        let Some(runtime) = runtime.as_mut() else {
            failure = Some("CEF browser arrived after runtime shutdown".to_owned());
            return;
        };
        if runtime.browsers.contains_key(&identifier) {
            failure = Some(format!(
                "CEF reused browser identifier {identifier} while it is still tracked"
            ));
            return;
        }
        if runtime.shutting_down {
            failure = Some("CEF is shutting down".to_owned());
            return;
        }
        runtime.browsers.insert(identifier, browser.clone());
    });
    failure.map_or(Ok(()), Err)
}

/// Queue a browser close requested from `on_after_created` or another CEF
/// callback. CEF 158 on macOS can re-enter browser teardown from
/// `CloseBrowser` while `do_message_loop_work` is still creating the browser;
/// keep the real browser tracked, then close it on the next ZGX event-loop
/// turn, after the active CEF pump has returned.
pub(super) fn defer_browser_close(browser: Browser, _reason: &str) {
    let identifier = browser.identifier();
    let queued = RUNTIME.with(|runtime| {
        let mut runtime = runtime.borrow_mut();
        let Some(runtime) = runtime.as_mut() else {
            return false;
        };
        runtime
            .browsers
            .entry(identifier)
            .or_insert_with(|| browser.clone());
        runtime.deferred_browser_closes.push_back(browser);
        true
    });
    #[cfg(debug_assertions)]
    super::cef_trace!(&format!(
        "CLOSE_REQUEST_DEFERRED reason={_reason} browser={identifier} queued={queued}"
    ));
    if queued {
        schedule_work(0);
    }
}

/// Execute callback-originated close requests only from a later event-loop
/// turn. Call before entering the next CEF pump, never from a CEF callback.
pub(super) fn close_deferred_browsers() {
    if PUMPING.with(std::cell::Cell::get) {
        super::cef_trace!("CLOSE_REQUEST_DISPATCH_DEFERRED_ACTIVE_PUMP");
        PUMP_DEFERRED.with(defer_pump);
        return;
    }
    let pending = RUNTIME.with(|runtime| {
        let mut runtime = runtime.borrow_mut();
        runtime
            .as_mut()
            .map(|runtime| std::mem::take(&mut runtime.deferred_browser_closes))
            .unwrap_or_default()
    });
    for browser in pending {
        #[cfg(debug_assertions)]
        let identifier = browser.identifier();
        #[cfg(debug_assertions)]
        super::cef_trace!(&format!("CLOSE_REQUEST_DISPATCHED browser={identifier}"));
        if let Some(host) = browser.host() {
            host.close_browser(1);
        } else {
            #[cfg(debug_assertions)]
            super::cef_trace!(&format!("CLOSE_REQUEST_NO_HOST browser={identifier}"));
        }
    }
}

pub(super) fn is_shutting_down() -> bool {
    RUNTIME.with(|runtime| {
        runtime
            .borrow()
            .as_ref()
            .is_none_or(|runtime| runtime.shutting_down)
    })
}

pub(super) fn begin_shutdown() {
    let open = RUNTIME.with(|runtime| {
        let mut runtime = runtime.borrow_mut();
        let Some(runtime) = runtime.as_mut() else {
            return Vec::new();
        };
        runtime.shutting_down = true;
        runtime.browsers.values().cloned().collect::<Vec<_>>()
    });
    #[cfg(debug_assertions)]
    let (pending, browsers) = {
        let tracker = browsers()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        (tracker.pending_creations.len(), tracker.open_ids.len())
    };
    #[cfg(debug_assertions)]
    super::cef_trace!(&format!("SHUTDOWN_BEGIN pending={pending} open={browsers}"));
    super::cef_open_trace!(&format!("CEF_SHUTDOWN_BEGIN pending={pending} open={browsers}"));
    for browser in open {
        if let Some(host) = browser.host() {
            #[cfg(debug_assertions)]
            super::cef_trace!(&format!(
                "SHUTDOWN_CLOSE_REQUEST browser={}",
                browser.identifier()
            ));
            super::cef_open_trace!(&format!(
                "CEF_SHUTDOWN_CLOSE_REQUEST browser={}",
                browser.identifier()
            ));
            host.close_browser(1);
        }
    }
}

pub(super) fn browser_closed(identifier: i32) {
    let removed = browsers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .open_ids
        .remove(&identifier);
    assert!(
        removed,
        "CEF closed an unknown or already-closed browser ID"
    );
    super::cef_open_trace!(&format!("CEF_ON_BEFORE_CLOSE browser={identifier}"));
    super::cef_trace!(&format!("ON_BEFORE_CLOSE browser={identifier}"));
    RUNTIME.with(|runtime| {
        if let Some(runtime) = runtime.borrow_mut().as_mut() {
            runtime.browsers.remove(&identifier);
        }
    });
    schedule_work(0);
}

/// Whether CEF still tracks this browser as open (a permission prompt whose
/// browser closed must not call back into it).
/// The most origins one profile's registry keeps: past the bound the oldest
/// are dropped, so a long-lived profile cannot grow it without end.
const MAX_VISITED_ORIGINS: usize = 10_000;

pub(super) type OriginStoreHandle = Rc<RefCell<VisitedOriginStore>>;

fn ephemeral_origin_store() -> Result<OriginStoreHandle, String> {
    Ok(Rc::new(RefCell::new(VisitedOriginStore::load(None)?)))
}

/// The HTTP(S) origins a profile has committed navigations to, oldest first.
/// Persistent profiles write the registry to `visited-origins.json` under the
/// profile's data directory (atomically), so site-data removal still knows
/// the site's origins after a restart; ephemeral profiles keep theirs in RAM
/// only (`path` is `None`), never leaking into a disk registry.
pub(super) struct VisitedOriginStore {
    order: VecDeque<String>,
    seen: HashSet<String>,
    path: Option<PathBuf>,
}

impl VisitedOriginStore {
    fn load(path: Option<PathBuf>) -> Result<Self, String> {
        let mut store = Self {
            order: VecDeque::new(),
            seen: HashSet::new(),
            path,
        };
        let Some(path) = &store.path else {
            return Ok(store);
        };
        if path.is_file() {
            let bytes = std::fs::read(path)
                .map_err(|error| format!("cannot read visited origins: {error}"))?;
            let origins: Vec<String> = serde_json::from_slice(&bytes)
                .map_err(|error| format!("invalid visited-origin registry: {error}"))?;
            for origin in origins.into_iter().take(MAX_VISITED_ORIGINS) {
                store.record_in_memory(origin);
            }
        }
        Ok(store)
    }

    fn record_in_memory(&mut self, origin: String) {
        if self.seen.insert(origin.clone()) {
            self.order.push_back(origin);
            while self.order.len() > MAX_VISITED_ORIGINS {
                let Some(oldest) = self.order.pop_front() else {
                    break;
                };
                self.seen.remove(&oldest);
            }
        }
    }

    /// Record a committed HTTP(S) origin, persisting the registry and
    /// dropping the oldest origins past the bound.
    fn record(&mut self, origin: String) -> Result<(), String> {
        if self.seen.contains(&origin) {
            return Ok(());
        }
        self.record_in_memory(origin);
        self.persist()
    }

    fn persist(&self) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(&self.order)
            .map_err(|error| format!("cannot encode visited origins: {error}"))?;
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, bytes)
            .map_err(|error| format!("cannot write visited origins: {error}"))?;
        #[cfg(target_os = "windows")]
        if path.exists() {
            std::fs::remove_file(path)
                .map_err(|error| format!("cannot replace visited origins: {error}"))?;
        }
        std::fs::rename(&temporary, path)
            .map_err(|error| format!("cannot save visited origins: {error}"))
    }
}

/// The registrable domain (eTLD+1) a host belongs to, from the Public Suffix
/// List: `example.co.uk` for `a.b.example.co.uk`, `example.com` for
/// `app.example.com`. IP addresses and `localhost` (with any subdomain, all
/// loopback per RFC 6761) are their own site: the host itself. A host that is
/// itself a public suffix or has no dot falls back to the exact host, so
/// clearing it can never match another site's origins (matching is by
/// equality of registrable domains).
pub(super) fn registrable_domain(host: &str) -> Option<String> {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return Some(host);
    }
    if host == "localhost" || host.ends_with(".localhost") {
        return Some("localhost".to_owned());
    }
    Some(psl::domain_str(&host).unwrap_or(&host).to_owned())
}

/// The profile's visited-origin registry, loaded from disk the first time a
/// persistent profile opens and kept in RAM only for ephemeral ones.
pub(super) fn origin_store(profile: &str, persistent: bool) -> Result<OriginStoreHandle, String> {
    initialize()?;
    if !persistent {
        // Ephemeral contexts are created per controller, so they do not need
        // a runtime-wide registry. Page and popup callbacks keep this Rc alive
        // only while the corresponding browser tree exists.
        return ephemeral_origin_store();
    }
    RUNTIME.with(|runtime| {
        let mut runtime = runtime.borrow_mut();
        let runtime = runtime.as_mut().expect("runtime initialized");
        if let Some(store) = runtime.origins.get(profile) {
            return Ok(store.clone());
        }
        let directory = data_root()?.join(profile_component(profile)?);
        std::fs::create_dir_all(&directory)
            .map_err(|error| format!("cannot create visited-origin registry: {error}"))?;
        let path = Some(directory.join("visited-origins.json"));
        let store = Rc::new(RefCell::new(VisitedOriginStore::load(path)?));
        runtime.origins.insert(profile.to_owned(), store.clone());
        Ok(store)
    })
}

pub(super) fn record_visited_origin(store: &OriginStoreHandle, origin: String) {
    if let Err(error) = store.borrow_mut().record(origin) {
        super::cef_trace!(&format!("VISITED_ORIGIN_NOT_SAVED: {error}"));
    }
}

/// Every origin known for the profile (persisted and this session) whose host
/// belongs to `site` — the registrable domain — plus `extra` (the URL's own
/// origin), so site-data removal covers the whole site: sibling subdomains
/// and all ports, not just the host asked for.
pub(super) fn site_origins(store: &OriginStoreHandle, site: &str, extra: &str) -> Vec<String> {
    let mut origins = vec![extra.to_owned()];
    let store = store.borrow();
    for origin in &store.order {
        let Some(host) = zgx::web_view::site_host(origin) else {
            continue;
        };
        if registrable_domain(&host).as_deref() == Some(site) && !origins.contains(origin) {
            origins.push(origin.clone());
        }
    }
    origins
}

pub(super) fn browser_is_open(identifier: i32) -> bool {
    browsers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .open_ids
        .contains(&identifier)
}

pub(super) fn has_browsers() -> bool {
    let tracker = browsers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    !tracker.pending_creations.is_empty() || !tracker.open_ids.is_empty()
}

pub(super) fn has_recent_pending_creation(max_age: std::time::Duration) -> bool {
    let now = std::time::Instant::now();
    browsers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .pending_since
        .values()
        .any(|started| pending_creation_is_recent(*started, now, max_age))
}

fn pending_creation_is_recent(
    started: std::time::Instant,
    now: std::time::Instant,
    max_age: std::time::Duration,
) -> bool {
    now.saturating_duration_since(started) <= max_age
}

#[cfg(debug_assertions)]
pub(super) fn diagnostic_counts() -> (usize, usize, usize) {
    let contexts = RUNTIME.with(|runtime| {
        runtime
            .borrow()
            .as_ref()
            .map_or(0, |runtime| runtime.contexts.len())
    });
    let tracker = browsers()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    (contexts, tracker.pending_creations.len(), tracker.open_ids.len())
}

pub(super) fn ensure_accepting_browsers() -> Result<(), String> {
    if is_shutting_down() {
        Err("CEF is shutting down and cannot create another browser".into())
    } else {
        Ok(())
    }
}

/// The persistent cache key used for a web profile in every CEF store, if the
/// profile is persistent (ephemeral profiles have none).
pub(super) fn persistent_profile_key(profile: &zgx::web_view::WebProfile) -> Option<String> {
    use zgx::web_view::WebProfile;
    match profile {
        WebProfile::Default => Some("default".to_owned()),
        WebProfile::Named(id) => Some(format!("named:{id}")),
        WebProfile::Ephemeral => None,
    }
}

/// Prepare only the CEF runtime (no profile context, no stores, no browser,
/// no page), so a later `warmup_profile`/first page skips `cef_initialize`
/// (~60-95 ms cold) on its critical path. Must run on the UI thread, like
/// `initialize`. Returns Ok(true) when this call performed the CEF
/// initialization itself (false when the runtime was already up).
pub(super) fn warmup_runtime() -> Result<bool, String> {
    let already_initialized = RUNTIME.with(|runtime| runtime.borrow().is_some());
    initialize()?;
    ensure_accepting_browsers()?;
    super::cef_open_trace!("WARMUP_RUNTIME_DONE");
    Ok(!already_initialized)
}

/// Prepare CEF and one persistent profile's context and stores WITHOUT
/// creating any browser or loading any page. Called once the app's UI is
/// ready, so the first click does not pay runtime init + context creation on
/// its critical path (measured 60-95 ms). Must run on the UI thread, like
/// `initialize`. Returns Ok(true) when this call performed the CEF
/// initialization itself (false when the runtime was already up).
pub(super) fn warmup_profile(profile: &zgx::web_view::WebProfile) -> Result<bool, String> {
    let key = persistent_profile_key(profile).ok_or("CEF warmup needs a persistent profile")?;
    // Validate the key before starting CEF: a bad profile name must never
    // launch the runtime.
    profile_component(&key)?;
    let already_initialized = RUNTIME.with(|runtime| runtime.borrow().is_some());
    initialize()?;
    ensure_accepting_browsers()?;
    request_context(&key, true)?;
    permission_store(&key, true)?;
    origin_store(&key, true)?;
    super::cef_open_trace!("WARMUP_PROFILE_DONE");
    Ok(!already_initialized)
}

pub(super) fn shutdown() -> Result<(), String> {
    if has_browsers() {
        super::cef_open_trace!("CEF_SHUTDOWN_BLOCKED browser_or_creation_pending");
        super::cef_trace!("SHUTDOWN_BLOCKED browser_or_creation_pending");
        return Err("CEF shutdown requested while browser creation or closure is pending".into());
    }
    super::cef_open_trace!("CEF_SHUTDOWN_CALL_BEGIN");
    flush_first_frame_trace();
    super::cef_trace!("CEF_SHUTDOWN");
    SHUTDOWN_COMPLETE.store(true, std::sync::atomic::Ordering::Release);
    SCHEDULER.with(|scheduler| {
        scheduler.borrow_mut().take();
    });
    RUNTIME.with(|runtime| {
        if runtime.borrow_mut().take().is_some() {
            cef::shutdown();
        }
    });
    super::cef_open_trace!("CEF_SHUTDOWN_COMPLETE");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn persistent_profile_keys_map_like_browser_creation() {
        use zgx::web_view::WebProfile;
        assert_eq!(
            super::persistent_profile_key(&WebProfile::Default),
            Some("default".to_owned())
        );
        assert_eq!(
            super::persistent_profile_key(&WebProfile::Named("polyscale-browser-v2-default".into())),
            Some("named:polyscale-browser-v2-default".to_owned())
        );
        assert_eq!(super::persistent_profile_key(&WebProfile::Ephemeral), None);
    }

    use super::{
        OriginStoreHandle, VisitedOriginStore, browser_closed, browser_created,
        browser_creation_cancelled, browser_creation_failed, browser_creation_started,
        close_race_trace_allowed, has_browsers, mock_keychain_allowed, mock_keychain_requested,
        record_visited_origin, registrable_domain, schedule_while_running, site_origins,
    };
    use std::{cell::RefCell, collections::HashMap, fs, path::Path, rc::Rc, time::SystemTime};

    #[test]
    fn pending_creation_fast_pump_window_expires() {
        let started = std::time::Instant::now();
        let age = std::time::Duration::from_millis(250);
        assert!(super::pending_creation_is_recent(started, started, age));
        assert!(super::pending_creation_is_recent(
            started,
            started + std::time::Duration::from_millis(250),
            age
        ));
        assert!(!super::pending_creation_is_recent(
            started,
            started + std::time::Duration::from_millis(251),
            age
        ));
    }

    #[test]
    fn milestone_trace_suppresses_hot_pump_noise_but_keeps_scheduling_outliers() {
        assert!(super::open_trace_message_enabled(
            "milestones",
            "FIRST_FRAME_CONTAINING_PUMP id=7 browser_id=4 elapsed_us=600"
        ));
        assert!(!super::open_trace_message_enabled(
            "milestones",
            "PUMP_WORK_BEGIN runtime_initialized=true"
        ));
        assert!(!super::open_trace_message_enabled(
            "milestones",
            "PUMP_CEF_REQUEST delay_ms=0 pid=42"
        ));
        assert!(!super::open_trace_message_enabled(
            "milestones",
            "PUMP_WORK_END elapsed_us=120"
        ));
        assert!(super::open_trace_message_enabled(
            "milestones",
            "PUMP_CEF_REQUEST delay_ms=12 pid=42"
        ));
        assert!(!super::open_trace_message_enabled(
            "milestones",
            "PUMP_CEF_REQUEST delay_ms=33 pid=42"
        ));
        assert!(!super::open_trace_message_enabled(
            "milestones",
            "PUMP_ZGX_ENQUEUE sequence=7 delay_ms=0"
        ));
        assert!(!super::open_trace_message_enabled(
            "milestones",
            "PUMP_ZGX_ENQUEUE sequence=7 delay_ms=33"
        ));
        assert!(!super::open_trace_message_enabled(
            "milestones",
            "PUMP_EVENT_DELIVER sequence=7"
        ));
        assert!(!super::open_trace_message_enabled(
            "milestones",
            "PUMP_ZGX_DISPATCH sequence=7 action=PumpNow deadline_delta_us=-500"
        ));
        assert!(!super::open_trace_message_enabled(
            "milestones",
            "PUMP_ZGX_DISPATCH sequence=7 action=PumpNow deadline_delta_us=-1500"
        ));
        assert!(super::open_trace_message_enabled(
            "milestones",
            "PUMP_ZGX_DISPATCH sequence=7 action=PumpNow deadline_delta_us=-20000"
        ));
        assert!(super::open_trace_message_enabled(
            "milestones",
            "PUMP_WORK_END elapsed_us=2000"
        ));
        assert!(super::open_trace_message_enabled(
            "milestones",
            "AFTER_CREATED id=7"
        ));
        assert!(super::open_trace_message_enabled(
            "milestones",
            "CEF_CHILD_PROCESS_PRE_LAUNCH process_type=renderer pid=42 host_ns=10"
        ));
        assert!(super::open_trace_message_enabled(
            "verbose",
            "PUMP_WORK_BEGIN runtime_initialized=true"
        ));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn diagnostic_trace_is_bounded_and_formats_timing_fields() {
        let mut buffer = super::PumpTraceBuffer::new();
        for host_ns in 0..(super::PUMP_TRACE_CAPACITY as u64 + 3) {
            buffer.push(super::PumpTraceEvent {
                host_ns,
                kind: super::PumpTraceKind::Work {
                    elapsed_us: host_ns as u128,
                    thread_cpu_us: Some(host_ns as u128 / 2),
                },
            });
        }

        assert_eq!(buffer.events.len(), super::PUMP_TRACE_CAPACITY);
        assert_eq!(buffer.total, super::PUMP_TRACE_CAPACITY as u64 + 3);
        assert_eq!(buffer.dropped, 3);
        assert_eq!(buffer.events.front().map(|event| event.host_ns), Some(3));
        let last = (super::PUMP_TRACE_CAPACITY + 2) as u64;
        assert_eq!(buffer.events.back().map(|event| event.host_ns), Some(last));
        let events = buffer.events.iter().copied().collect::<Vec<_>>();
        let formatted = super::format_pump_trace(&events, buffer.total, buffer.dropped);
        assert!(formatted.starts_with(&format!(
            "CEF_PUMP_DIAGNOSTIC count={} retained={} dropped=3 events=",
            super::PUMP_TRACE_CAPACITY + 3,
            super::PUMP_TRACE_CAPACITY
        )));
        assert!(formatted.contains(&format!(
            "Work {{ elapsed_us: {last}, thread_cpu_us: Some({}) }}",
            last / 2
        )));
        assert!(!super::is_loop_stall(999));
        assert!(super::is_loop_stall(1_000));
        let stall = super::PumpTraceEvent {
            host_ns: 259,
            kind: super::PumpTraceKind::LoopStall {
                callback: "about_to_wait",
                elapsed_us: 4_200,
                thread_cpu_us: Some(3_100),
            },
        };
        assert!(super::format_pump_trace(&[stall], 1, 0).contains(
            "LoopStall { callback: \"about_to_wait\", elapsed_us: 4200, thread_cpu_us: Some(3100) }"
        ));
        assert!(!formatted.contains("https://"));
    }

    #[cfg(debug_assertions)]
    #[test]
    fn diagnostic_trace_filters_per_pump_lines_but_keeps_milestones() {
        for message in [
            "PUMP_CEF_REQUEST delay_ms=0 pid=42",
            "PUMP_ZGX_ENQUEUE sequence=7 delay_ms=12",
            "PUMP_EVENT_DELIVER sequence=7",
            "PUMP_ZGX_DISPATCH sequence=7 action=PumpNow deadline_delta_us=-1500",
            "PUMP_WORK_BEGIN runtime_initialized=true",
            "PUMP_WORK_END elapsed_us=42",
            "PUMP_REENTRANT deferred=true",
        ] {
            assert!(
                !super::open_trace_message_enabled("diagnostic", message),
                "diagnostic mode should buffer {message}"
            );
        }
        assert!(super::open_trace_message_enabled(
            "diagnostic",
            "MAIN_LOAD_START id=7"
        ));
        assert!(super::open_trace_message_enabled(
            "diagnostic",
            "CEF_PUMP_DIAGNOSTIC count=0 retained=0 dropped=0 records="
        ));
        assert!(super::open_trace_message_enabled(
            "diagnostic",
            "FIRST_FRAME_CONTAINING_PUMP id=7 browser_id=4 elapsed_us=600"
        ));
        // Existing milestone mode contract remains unchanged.
        assert!(!super::open_trace_message_enabled(
            "milestones",
            "PUMP_WORK_BEGIN runtime_initialized=true"
        ));
        assert!(super::open_trace_message_enabled(
            "milestones",
            "AFTER_CREATED id=7"
        ));
    }

    fn session_store() -> OriginStoreHandle {
        super::ephemeral_origin_store().unwrap()
    }

    #[test]
    fn registrable_domain_uses_the_public_suffix_list() {
        assert_eq!(
            registrable_domain("example.co.uk").as_deref(),
            Some("example.co.uk")
        );
        assert_eq!(
            registrable_domain("a.b.example.co.uk").as_deref(),
            Some("example.co.uk")
        );
        assert_eq!(
            registrable_domain("EXAMPLE.COM").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            registrable_domain("app.example.com").as_deref(),
            Some("example.com")
        );
        // A lookalike suffix is its own site, not the site under it.
        assert_eq!(
            registrable_domain("evil-example.com").as_deref(),
            Some("evil-example.com")
        );
        assert_eq!(
            registrable_domain("example.com.evil.test").as_deref(),
            Some("evil.test")
        );
        // IPs and localhost are exact hosts.
        assert_eq!(
            registrable_domain("127.0.0.1").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(registrable_domain("::1").as_deref(), Some("::1"));
        assert_eq!(
            registrable_domain("localhost").as_deref(),
            Some("localhost")
        );
        assert_eq!(
            registrable_domain("sub.localhost").as_deref(),
            Some("localhost")
        );
        // A public suffix alone still names itself, never a wider site.
        assert_eq!(registrable_domain("co.uk").as_deref(), Some("co.uk"));
        assert_eq!(registrable_domain("com").as_deref(), Some("com"));
        assert_eq!(registrable_domain("."), None);
        assert_eq!(registrable_domain(""), None);
    }

    #[test]
    fn ephemeral_origin_registry_is_owned_by_its_page_tree() {
        let first = session_store();
        let second = session_store();
        assert!(!Rc::ptr_eq(&first, &second));
        record_visited_origin(&first, "https://ephemeral-one.example/".into());
        assert!(
            first
                .borrow()
                .seen
                .contains("https://ephemeral-one.example/")
        );
        assert!(
            !second
                .borrow()
                .seen
                .contains("https://ephemeral-one.example/")
        );
        assert!(first.borrow().path.is_none());
        assert!(second.borrow().path.is_none());
    }

    #[test]
    fn site_origins_cover_the_registrable_domain_and_its_subdomains() {
        let store = session_store();
        record_visited_origin(&store, "https://example.com/".into());
        record_visited_origin(&store, "https://app.example.com/".into());
        record_visited_origin(&store, "https://example.com:8443/".into());
        record_visited_origin(&store, "https://evil-example.com/".into());
        record_visited_origin(&store, "https://example.com.evil.test/".into());
        record_visited_origin(&store, "https://other.example.co.uk/".into());
        let origins = site_origins(&store, "example.com", "https://example.com/page");
        assert!(origins.contains(&"https://example.com/page".to_owned()));
        assert!(origins.contains(&"https://example.com/".to_owned()));
        assert!(origins.contains(&"https://app.example.com/".to_owned()));
        // Another port of the same host is the same site.
        assert!(origins.contains(&"https://example.com:8443/".to_owned()));
        assert!(!origins.contains(&"https://evil-example.com/".to_owned()));
        assert!(!origins.contains(&"https://example.com.evil.test/".to_owned()));
        assert!(!origins.contains(&"https://other.example.co.uk/".to_owned()));
        // co.uk-style suffixes: the whole registrable domain matches.
        let store = session_store();
        record_visited_origin(&store, "https://a.b.example.co.uk/".into());
        record_visited_origin(&store, "https://example.co.uk/".into());
        record_visited_origin(&store, "https://example.uk/".into());
        let origins = site_origins(&store, "example.co.uk", "https://example.co.uk/x");
        assert!(origins.contains(&"https://a.b.example.co.uk/".to_owned()));
        assert!(origins.contains(&"https://example.co.uk/".to_owned()));
        assert!(!origins.contains(&"https://example.uk/".to_owned()));
        // IPs and localhost match only themselves.
        let store = session_store();
        record_visited_origin(&store, "http://127.0.0.1:8080/".into());
        record_visited_origin(&store, "http://localhost:8080/".into());
        record_visited_origin(&store, "http://sub.localhost:8080/".into());
        let origins = site_origins(&store, "127.0.0.1", "http://127.0.0.1:9000/");
        assert_eq!(
            origins,
            vec![
                "http://127.0.0.1:9000/".to_owned(),
                "http://127.0.0.1:8080/".to_owned()
            ]
        );
        let origins = site_origins(&store, "localhost", "http://localhost:9000/");
        assert!(origins.contains(&"http://localhost:8080/".to_owned()));
        assert!(origins.contains(&"http://sub.localhost:8080/".to_owned()));
        assert!(!origins.contains(&"http://127.0.0.1:8080/".to_owned()));
        // A different profile's visits do not leak in.
        let other = session_store();
        let origins = site_origins(&other, "example.com", "https://example.com/");
        assert_eq!(origins, vec!["https://example.com/".to_owned()]);
    }

    #[test]
    fn visited_origins_persist_across_a_reload_and_are_bounded() {
        let root = std::env::temp_dir().join(format!(
            "zgx-cef-origins-test-{}-{:?}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("visited-origins.json");

        let store = Rc::new(RefCell::new(
            VisitedOriginStore::load(Some(path.clone())).unwrap(),
        ));
        for index in 0..super::MAX_VISITED_ORIGINS + 25 {
            record_visited_origin(&store, format!("https://host-{index:05}.example.com/"));
        }
        {
            let store = store.borrow();
            assert_eq!(store.order.len(), super::MAX_VISITED_ORIGINS);
            // The oldest were dropped (the last MAX were kept).
            assert!(!store.seen.contains("https://host-00000.example.com/"));
            assert!(!store.seen.contains("https://host-00024.example.com/"));
            assert!(store.seen.contains("https://host-00025.example.com/"));
            assert!(store.seen.contains(&format!(
                "https://host-{:05}.example.com/",
                super::MAX_VISITED_ORIGINS + 24
            )));
        }
        // Re-recording a known origin changes nothing.
        record_visited_origin(&store, "https://host-00025.example.com/".into());
        assert_eq!(store.borrow().order.len(), super::MAX_VISITED_ORIGINS);

        // A fresh store over the same file sees the persisted registry.
        let reloaded = Rc::new(RefCell::new(
            VisitedOriginStore::load(Some(path.clone())).unwrap(),
        ));
        let origins = site_origins(&reloaded, "example.com", "https://example.com/");
        assert!(origins.contains(&"https://host-00025.example.com/".to_owned()));
        assert_eq!(origins.len(), super::MAX_VISITED_ORIGINS + 1);

        // A session (ephemeral) store never writes anything to disk.
        let session = session_store();
        record_visited_origin(&session, "https://ephemeral.example/".into());
        assert!(session.borrow().path.is_none());
        assert!(session.borrow().seen.contains("https://ephemeral.example/"));
        let on_disk: Vec<String> = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(!on_disk.contains(&"https://ephemeral.example/".to_owned()));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_reentrant_cef_pump_is_deferred_until_the_active_call_returns() {
        let pumping = std::cell::Cell::new(false);
        let deferred = std::cell::Cell::new(false);
        let calls = std::cell::Cell::new(0);
        assert!(super::enter_pump(&pumping));
        calls.set(calls.get() + 1);
        if super::enter_pump(&pumping) {
            calls.set(calls.get() + 1);
        } else {
            super::defer_pump(&deferred);
        }
        assert_eq!(calls.get(), 1, "a nested event cannot call CEF immediately");
        assert!(super::take_deferred_pump(&deferred));
        assert!(!super::take_deferred_pump(&deferred));
        pumping.set(false);
        assert!(super::enter_pump(&pumping));
    }

    #[test]
    fn every_automated_fixture_uses_the_mock_keychain() {
        for fixture in [
            "ZGX_CEF_TEST_FIXTURE",
            "ZGX_CEF_PROFILE_FIXTURE",
            "ZGX_CEF_EVAL_RESULT",
            "ZGX_CEF_EVENT_RESULT",
            "ZGX_CEF_DOWNLOAD_RESULT",
            "ZGX_CEF_INPUT_RESULT",
            "ZGX_CEF_SITE_DATA_RESULT",
            "ZGX_CEF_LATE_LOAD_RESULT",
            "ZGX_CEF_CLOSE_RACE_RESULT",
            "ZGX_CEF_STRESS_RESULT",
            "ZGX_CEF_NAV_EVAL_RACE_RESULT",
            "ZGX_CEF_POPUP_RESULT",
        ] {
            assert!(mock_keychain_requested(|name| name == fixture), "{fixture}");
        }
        assert!(!mock_keychain_requested(|_| false));
    }

    #[test]
    fn mock_keychain_requires_a_fixture_binary_and_temporary_profile_data() {
        let temp_root = std::env::temp_dir();
        let profile = temp_root.join(format!(
            "zgx-cef-keychain-test-{}-{:?}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&profile).unwrap();

        assert!(mock_keychain_allowed(
            Some("cef_web_view"),
            Some(&profile),
            &temp_root,
            true,
        ));
        assert!(mock_keychain_allowed(
            Some("browser_profile_fixture"),
            Some(&profile),
            &temp_root,
            true,
        ));
        assert!(!mock_keychain_allowed(
            Some("some_app"),
            Some(&profile),
            &temp_root,
            true,
        ));
        assert!(!mock_keychain_allowed(
            Some("cef_web_view"),
            Some(Path::new("/")),
            &temp_root,
            true,
        ));
        assert!(!mock_keychain_allowed(
            Some("cef_web_view"),
            Some(&profile),
            &temp_root,
            false,
        ));

        fs::remove_dir_all(profile).unwrap();
    }

    #[test]
    fn close_race_diagnostics_are_limited_to_temporary_fixture_runs() {
        let temp_root = std::env::temp_dir();
        let directory = temp_root.join(format!(
            "zgx-cef-close-trace-test-{}-{:?}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data_dir = directory.join("data");
        let output_dir = directory.join("logs");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&output_dir).unwrap();

        assert!(close_race_trace_allowed(
            Some("cef_web_view"),
            Some(&data_dir),
            Some(&output_dir),
            &temp_root,
            true,
        ));
        assert!(!close_race_trace_allowed(
            Some("some_app"),
            Some(&data_dir),
            Some(&output_dir),
            &temp_root,
            true,
        ));
        assert!(!close_race_trace_allowed(
            Some("cef_web_view"),
            Some(Path::new("/")),
            Some(&output_dir),
            &temp_root,
            true,
        ));
        assert!(!close_race_trace_allowed(
            Some("cef_web_view"),
            Some(&data_dir),
            Some(Path::new("/")),
            &temp_root,
            true,
        ));
        assert!(!close_race_trace_allowed(
            Some("cef_web_view"),
            Some(&data_dir),
            Some(&output_dir),
            &temp_root,
            false,
        ));

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pump_scheduler_is_silent_after_cef_shutdown() {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        let scheduler: super::PumpScheduler = std::sync::Arc::new(move |_| {
            observed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        });

        assert!(!schedule_while_running(true, Some(&scheduler), 0));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(schedule_while_running(false, Some(&scheduler), 12));
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn permission_decisions_are_origin_and_profile_scoped_and_persisted() {
        let root = std::env::temp_dir().join(format!(
            "zgx-cef-permission-test-{}-{:?}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("site-permissions.json");
        let mut first = super::SitePermissionStore {
            decisions: Default::default(),
            path: Some(path.clone()),
        };
        assert_eq!(first.decision("https://meet.example", "camera"), None);
        first
            .remember("https://meet.example", "camera", true)
            .unwrap();
        first
            .remember("https://other.example", "notifications", false)
            .unwrap();
        assert_eq!(first.decision("https://meet.example", "camera"), Some(true));
        assert_eq!(first.decision("https://meet.example", "microphone"), None);
        assert_eq!(first.decision("https://other.example", "camera"), None);

        let restored: HashMap<String, bool> =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut restored = super::SitePermissionStore {
            decisions: restored,
            path: Some(path.clone()),
        };
        assert_eq!(
            restored.decision("https://meet.example", "camera"),
            Some(true)
        );
        restored.forget_origin("https://meet.example").unwrap();
        assert_eq!(restored.decision("https://meet.example", "camera"), None);
        assert_eq!(
            restored.decision("https://other.example", "notifications"),
            Some(false)
        );
        let other_profile = super::SitePermissionStore {
            decisions: Default::default(),
            path: None,
        };
        assert_eq!(
            other_profile.decision("https://meet.example", "camera"),
            None
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn permission_grants_do_not_cross_origin_or_capability_boundaries() {
        let mut store = super::SitePermissionStore {
            decisions: Default::default(),
            path: None,
        };
        store
            .remember("https://meet.example", "camera", true)
            .unwrap();

        assert_eq!(store.decision("https://meet.example", "camera"), Some(true));
        assert_eq!(
            store.decision("https://meet.example.evil", "camera"),
            None,
            "a lookalike host must not inherit another origin's grant"
        );
        assert_eq!(
            store.decision("http://meet.example", "camera"),
            None,
            "HTTP and HTTPS are distinct origins"
        );
        assert_eq!(
            store.decision("https://meet.example:8443", "camera"),
            None,
            "a different port is a different origin"
        );
        assert_eq!(
            store.decision("https://meet.example", "microphone"),
            None,
            "camera approval must not authorize microphone access"
        );
    }

    #[test]
    fn tracks_pending_creations_and_actual_browser_ids() {
        assert!(!has_browsers());
        let creation = browser_creation_started();
        assert!(
            has_browsers(),
            "an accepted creation must keep shutdown alive"
        );

        assert!(browser_created(creation, 9_314_159));
        assert!(has_browsers(), "the actual CEF ID must stay tracked");
        assert!(
            super::shutdown().is_err(),
            "shutdown must wait for on_before_close"
        );
        browser_closed(9_314_159);
        assert!(!has_browsers(), "only on_before_close releases the browser");

        let failed = browser_creation_started();
        assert!(browser_creation_failed(failed));
        assert!(
            !browser_creation_failed(failed),
            "failure is accounted once"
        );
        assert!(
            !has_browsers(),
            "rejected creation must release its pending slot"
        );
        let creation = browser_creation_started();
        assert!(browser_creation_cancelled(creation));
        assert!(
            has_browsers(),
            "canceled accepted creation still awaits CEF"
        );
        assert!(!browser_creation_cancelled(creation));
        assert!(
            super::shutdown().is_err(),
            "CEF cannot shut down while a canceled request can still callback"
        );

        assert!(
            !browser_created(creation, 9_314_160),
            "a late browser must be identified as belonging to a canceled creation"
        );
        assert!(
            has_browsers(),
            "even a late browser must prevent CEF shutdown until it closes"
        );
        assert!(!browser_creation_cancelled(creation));
        browser_closed(9_314_160);
        assert!(!has_browsers());
    }
}
