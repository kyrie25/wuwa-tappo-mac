use block2::RcBlock;
use objc2::{
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
    MainThreadMarker,
};
use objc2_app_kit::{NSEvent, NSEventMask};
use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};
use serde::Serialize;
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    ffi::{c_char, c_void},
    ptr::NonNull,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tauri::{AppHandle, Emitter, Manager};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InputStatus {
    pub running: bool,
    #[serde(rename = "permissionRequired")]
    pub permission_required: bool,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct MousePosition {
    pub x: f64,
    pub y: f64,
    #[serde(rename = "memberId", skip_serializing_if = "Option::is_none")]
    pub member_id: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct MouseButton {
    button: &'static str,
    action: &'static str,
    #[serde(rename = "memberId", skip_serializing_if = "Option::is_none")]
    member_id: Option<u64>,
}

type MemberResolver = Arc<dyn Fn(f64, f64) -> Option<u64> + Send + Sync>;
type AuxiliaryHitTest = Arc<dyn Fn(f64, f64) -> bool + Send + Sync>;

const RECENT_TIMESTAMP_SLOTS: usize = 32;
const RECENT_TIMESTAMP_DEDUPE_NS: u64 = 2_000_000;

struct RecentTimestamps {
    last: AtomicU64,
    slots: [AtomicU64; RECENT_TIMESTAMP_SLOTS],
    index: AtomicUsize,
}

impl RecentTimestamps {
    fn new() -> Self {
        Self {
            last: AtomicU64::new(0),
            slots: std::array::from_fn(|_| AtomicU64::new(0)),
            index: AtomicUsize::new(0),
        }
    }

    fn record(&self, ns: u64) {
        if ns == 0 {
            return;
        }
        let prev = self.last.load(Ordering::Relaxed);
        if prev != 0 && ns.abs_diff(prev) < RECENT_TIMESTAMP_DEDUPE_NS {
            return;
        }
        self.last.store(ns, Ordering::Release);
        let slot = self.index.fetch_add(1, Ordering::Relaxed) % RECENT_TIMESTAMP_SLOTS;
        self.slots[slot].store(ns, Ordering::Release);
    }

    fn has_within(&self, target_ns: u64, window_ns: u64) -> bool {
        self.slots.iter().any(|slot| {
            let ts = slot.load(Ordering::Acquire);
            ts != 0 && ts.abs_diff(target_ns) <= window_ns
        })
    }
}

struct MonitorState {
    running: AtomicBool,
    stop: AtomicBool,
    scale: AtomicU64,
    window_listener_installed: AtomicBool,
    error: Mutex<Option<String>>,
    member_resolver: Mutex<Option<MemberResolver>>,
    auxiliary_hit_test: Mutex<Option<AuxiliaryHitTest>>,
    non_keyboard_times: RecentTimestamps,
}

impl MonitorState {
    fn error(&self, message: String) {
        if let Ok(mut error) = self.error.lock() {
            *error = Some(message);
        }
    }

    fn record_non_keyboard_event(&self, event: &NSEvent, now_ns: u64) {
        self.non_keyboard_times.record(now_ns);
        let ts_secs = event.timestamp();
        if ts_secs.is_finite() && ts_secs > 0.0 {
            let ts_ns = (ts_secs * 1_000_000_000.0) as u64;
            if ts_ns.abs_diff(now_ns) <= 500_000_000 {
                self.non_keyboard_times.record(ts_ns);
            }
        }
    }

    fn status(&self) -> InputStatus {
        let running = self.running.load(Ordering::Acquire);
        InputStatus {
            running,
            permission_required: false,
            error: if running {
                None
            } else {
                self.error
                    .lock()
                    .ok()
                    .and_then(|error| error.clone())
                    .or_else(|| Some("input_counter_not_running".into()))
            },
        }
    }
}

thread_local! {
    static MOUSE_MONITOR: RefCell<Option<MouseMonitor>> = const { RefCell::new(None) };
}

// AppKit owns the copied blocks; monitor tokens are removed on the main thread.
struct MouseMonitor {
    global: Retained<AnyObject>,
    local: Option<Retained<AnyObject>>,
}

impl Drop for MouseMonitor {
    fn drop(&mut self) {
        unsafe {
            NSEvent::removeMonitor(&self.global);
            if let Some(local) = &self.local {
                NSEvent::removeMonitor(local);
            }
        }
    }
}

fn mouse_input(kind: u32, button: i64, point: Point) -> Option<NativeInput> {
    match kind {
        1 | 2 | 3 | 4 | 25 | 26 => {
            let button = match kind {
                1 | 2 => "left",
                3 | 4 => "right",
                _ if button == 2 => "middle",
                _ => return None,
            };
            Some(NativeInput::Button {
                point,
                button,
                pressed: matches!(kind, 1 | 3 | 25),
            })
        }
        5 | 6 | 7 | 27 => Some(NativeInput::Move(point)),
        _ => None,
    }
}

fn observe_mouse(event: &NSEvent, sender: &mpsc::Sender<NativeInput>, state: &MonitorState) {
    if state.stop.load(Ordering::Acquire) {
        return;
    }
    state.record_non_keyboard_event(event, uptime_ns());
    let kind = event.r#type().0 as u32;
    if !matches!(kind, 1 | 2 | 3 | 4 | 5 | 6 | 7 | 25 | 26 | 27) {
        return;
    }
    let Some(cg_event) = event.CGEvent() else {
        return;
    };
    let point = unsafe { CGEventGetLocation(Retained::as_ptr(&cg_event).cast_mut().cast()) };
    let button = if matches!(kind, 25 | 26) {
        event.buttonNumber() as i64
    } else {
        0
    };
    if let Some(input) = mouse_input(kind, button, point) {
        if sender.send(input).is_err() {
            state.error("input_dispatch_disconnected".into());
            state.stop.store(true, Ordering::Release);
        }
    }
}

impl MouseMonitor {
    fn install(
        sender: mpsc::Sender<NativeInput>,
        state: Arc<MonitorState>,
    ) -> Result<Self, String> {
        let mask = NSEventMask::LeftMouseDown
            | NSEventMask::LeftMouseUp
            | NSEventMask::RightMouseDown
            | NSEventMask::RightMouseUp
            | NSEventMask::OtherMouseDown
            | NSEventMask::OtherMouseUp
            | NSEventMask::MouseMoved
            | NSEventMask::LeftMouseDragged
            | NSEventMask::RightMouseDragged
            | NSEventMask::OtherMouseDragged
            // Non-keyboard HID sources observed purely to stamp non_keyboard_times so
            // scroll, gesture, touch and media events do not trigger keyboard claps.
            // Modifier keys are tracked directly from CGEventSourceFlagsState on the
            // keyboard timer so they count in real time without suppressing fast chords.
            | NSEventMask::ScrollWheel
            | NSEventMask::SystemDefined
            | NSEventMask::Gesture
            | NSEventMask::Magnify
            | NSEventMask::Swipe
            | NSEventMask::Rotate
            | NSEventMask::SmartMagnify
            | NSEventMask::Pressure
            | NSEventMask::DirectTouch
            | NSEventMask::TabletPoint
            | NSEventMask::TabletProximity;
        let global_sender = sender.clone();
        let global_state = state.clone();
        let global = RcBlock::new(move |event: NonNull<NSEvent>| {
            observe_mouse(unsafe { event.as_ref() }, &global_sender, &global_state);
        });
        let global = NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &global)
            .ok_or("input_global_mouse_monitor_failed")?;
        let mut monitor = Self {
            global,
            local: None,
        };
        let local = RcBlock::new(move |event: NonNull<NSEvent>| {
            observe_mouse(unsafe { event.as_ref() }, &sender, &state);
            event.as_ptr()
        });
        monitor.local = Some(
            unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &local) }
                .ok_or("input_local_mouse_monitor_failed")?,
        );
        Ok(monitor)
    }
}

pub struct InputMonitor {
    state: Arc<MonitorState>,
    worker: Mutex<Option<JoinHandle<()>>>,
    stop_sender: Mutex<Option<mpsc::Sender<NativeInput>>>,
    keyboard_timer: Mutex<Option<KeyboardTimer>>,
}

impl Default for InputMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl InputMonitor {
    pub fn new() -> Self {
        Self {
            state: Arc::new(MonitorState {
                running: AtomicBool::new(false),
                stop: AtomicBool::new(false),
                scale: AtomicU64::new(1.0f64.to_bits()),
                window_listener_installed: AtomicBool::new(false),
                error: Mutex::new(None),
                member_resolver: Mutex::new(None),
                auxiliary_hit_test: Mutex::new(None),
                non_keyboard_times: RecentTimestamps::new(),
            }),
            worker: Mutex::new(None),
            stop_sender: Mutex::new(None),
            keyboard_timer: Mutex::new(None),
        }
    }

    pub fn note_non_keyboard_input(&self) {
        self.state.non_keyboard_times.record(uptime_ns());
    }

    pub fn set_member_resolver<F>(&self, resolver: F) -> Result<(), String>
    where
        F: Fn(f64, f64) -> Option<u64> + Send + Sync + 'static,
    {
        *self
            .state
            .member_resolver
            .lock()
            .map_err(|_| "input_router_lock_poisoned")? = Some(Arc::new(resolver));
        Ok(())
    }

    pub fn set_auxiliary_hit_test<F>(&self, hit_test: F) -> Result<(), String>
    where
        F: Fn(f64, f64) -> bool + Send + Sync + 'static,
    {
        *self
            .state
            .auxiliary_hit_test
            .lock()
            .map_err(|_| "input_auxiliary_hit_test_lock_poisoned")? = Some(Arc::new(hit_test));
        Ok(())
    }

    pub fn status(&self) -> InputStatus {
        self.state.status()
    }

    pub fn start(&self, app: AppHandle) -> Result<InputStatus, String> {
        let result = self.start_inner(app.clone());
        if let Err(error) = &result {
            self.state.error(error.clone());
        }
        let status = self.status();
        app.emit("mac-input-status", &status)
            .map_err(|error| format!("input_status_delivery_failed: {error}"))?;
        result.map(|_| status)
    }

    fn start_inner(&self, app: AppHandle) -> Result<(), String> {
        MainThreadMarker::new().ok_or("Input counters must start on the main thread")?;
        let mut worker = self
            .worker
            .lock()
            .map_err(|_| "input_worker_lock_poisoned")?;
        if self.state.running.load(Ordering::Acquire) {
            return Ok(());
        }
        self.state.stop.store(true, Ordering::Release);
        self.keyboard_timer
            .lock()
            .map_err(|_| "input_keyboard_timer_lock_poisoned")?
            .take();
        if let Some(sender) = self
            .stop_sender
            .lock()
            .map_err(|_| "input_stop_sender_lock_poisoned")?
            .take()
        {
            let _ = sender.send(NativeInput::Stop);
        }
        if let Some(previous) = worker.take() {
            previous.join().map_err(|_| "input_worker_panicked")?;
        }
        MOUSE_MONITOR.with(|slot| slot.borrow_mut().take());
        let window = app
            .get_webview_window("main")
            .ok_or("main_window_missing")?;
        self.state.scale.store(
            window
                .scale_factor()
                .map_err(|error| format!("input_window_scale_failed: {error}"))?
                .to_bits(),
            Ordering::Release,
        );
        if !self
            .state
            .window_listener_installed
            .swap(true, Ordering::AcqRel)
        {
            let state = self.state.clone();
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::ScaleFactorChanged { scale_factor, .. } = event {
                    state.scale.store(scale_factor.to_bits(), Ordering::Release);
                }
            });
        }
        *self
            .state
            .error
            .lock()
            .map_err(|_| "input_status_lock_poisoned")? = None;
        self.state.stop.store(false, Ordering::Release);
        let (sender, receiver) = mpsc::channel();
        let mouse = MouseMonitor::install(sender.clone(), self.state.clone())?;
        let timer = KeyboardTimer::start(app.clone(), self.state.clone(), sender.clone())?;
        let state = self.state.clone();
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        *worker = Some(
            thread::Builder::new()
                .name("wuwatappo-input".into())
                .spawn(move || {
                    run_monitor(app, state, receiver, ready_sender);
                })
                .map_err(|error| format!("input_worker_spawn_failed: {error}"))?,
        );
        *self
            .stop_sender
            .lock()
            .map_err(|_| "input_stop_sender_lock_poisoned")? = Some(sender);
        *self
            .keyboard_timer
            .lock()
            .map_err(|_| "input_keyboard_timer_lock_poisoned")? = Some(timer);
        MOUSE_MONITOR.with(|slot| *slot.borrow_mut() = Some(mouse));
        ready_receiver
            .recv()
            .map_err(|_| "input_worker_initialization_failed".to_string())
    }

    pub fn stop(&self) -> Result<(), String> {
        self.state.stop.store(true, Ordering::Release);
        self.keyboard_timer
            .lock()
            .map_err(|_| "input_keyboard_timer_lock_poisoned")?
            .take();
        if let Some(sender) = self
            .stop_sender
            .lock()
            .map_err(|_| "input_stop_sender_lock_poisoned")?
            .take()
        {
            let _ = sender.send(NativeInput::Stop);
        }
        if MainThreadMarker::new().is_some() {
            MOUSE_MONITOR.with(|slot| slot.borrow_mut().take());
        }
        if let Some(worker) = self
            .worker
            .lock()
            .map_err(|_| "input_worker_lock_poisoned")?
            .take()
        {
            worker.join().map_err(|_| "input_worker_panicked")?;
        }
        Ok(())
    }
}

impl Drop for InputMonitor {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            self.state.error(error);
        }
    }
}

pub fn start(app: AppHandle) -> Result<InputStatus, String> {
    app.state::<InputMonitor>().start(app.clone())
}

#[tauri::command]
pub fn get_input_status(app: AppHandle) -> InputStatus {
    app.state::<InputMonitor>().status()
}

#[tauri::command]
pub fn resume_input_monitor(app: AppHandle) -> Result<InputStatus, String> {
    start(app)
}

#[tauri::command]
pub fn request_input_access(app: AppHandle) -> Result<InputStatus, String> {
    // Preserve the existing command; no system permission is requested.
    start(app)
}

#[derive(Debug)]
enum NativeInput {
    Move(Point),
    Button {
        point: Point,
        button: &'static str,
        pressed: bool,
    },
    Stop,
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct Point {
    x: f64,
    y: f64,
}

const KEYBOARD_ACTIVITY_OPTIONS: NSActivityOptions =
    NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
        .union(NSActivityOptions::LatencyCritical);

const CLOCK_UPTIME_RAW: i32 = 8;
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
const DISPATCH_TIMER_STRICT: usize = 1;
const DISPATCH_TIME_NOW: u64 = 0;
const K_IO_MAIN_PORT_DEFAULT: u32 = 0;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;

const KEYBOARD_POLL_INTERVAL_NS: u64 = 8_000_000;
const HID_EVENT_ADVANCE_MIN_NS: u64 = 2_000_000;
const CANDIDATE_SETTLE_NS: u64 = 16_000_000;
const MODIFIER_MATCH_WINDOW_NS: u64 = 25_000_000;
const MODIFIER_TOKEN_EXPIRE_NS: u64 = 40_000_000;
const NON_KEYBOARD_MATCH_WINDOW_NS: u64 = 45_000_000;
const NON_COALESCED_RISE_WINDOW_NS: u64 = 25_000_000;
const COUNTER_POLL_INTERVAL_NS: u64 = 50_000_000;
const REPEAT_PARAMS_REFRESH_NS: u64 = 2_000_000_000;
const DEFAULT_INITIAL_REPEAT_NS: u64 = 500_000_000;
const DEFAULT_REPEAT_INTERVAL_NS: u64 = 83_333_333;
const MIN_INITIAL_REPEAT_NS: u64 = 100_000_000;
const MAX_INITIAL_REPEAT_NS: u64 = 3_000_000_000;
const MIN_REPEAT_INTERVAL_NS: u64 = 15_000_000;
const MAX_REPEAT_INTERVAL_NS: u64 = 1_000_000_000;
const INITIAL_REPEAT_TOLERANCE_NS: u64 = 16_000_000;
const REPEAT_INTERVAL_TOLERANCE_NS: u64 = 14_000_000;
const REPEAT_DOUBLE_TOLERANCE_NS: u64 = 18_000_000;
const TRACKPAD_HEARTBEAT_NS: u64 = 255_000_000;
const TRACKPAD_HEARTBEAT_TOLERANCE_NS: u64 = 8_000_000;
const TRACKPAD_GESTURE_MIN_DELTA: u32 = 3;
const TRACKPAD_GESTURE_SUPPRESS_NS: u64 = 650_000_000;
const OPTIMISTIC_EXPIRE_NS: u64 = 650_000_000;
const UNCONFIRMED_QUIET_RESET_NS: u64 = 400_000_000;
const MAX_UNCONFIRMED_STREAK: u32 = 2;
const MAX_PENDING_CANDIDATES: usize = 64;
const MAX_COUNTER_GAP_NS: u64 = 2_000_000_000;

const CG_EVENT_KEY_DOWN: u32 = 10;
const CG_EVENT_KEY_UP: u32 = 11;
const CG_EVENT_GESTURE: u32 = 29;
const CG_EVENT_SOURCE_STATE_HID: i32 = 1;

// Public CoreGraphics / IOKit modifier and event flag masks (CGEventTypes.h / IOLLEvent.h).
const CG_FLAG_ALPHA_SHIFT: u64 = 0x0001_0000;
const CG_FLAG_SHIFT: u64 = 0x0002_0000;
const CG_FLAG_CONTROL: u64 = 0x0004_0000;
const CG_FLAG_ALTERNATE: u64 = 0x0008_0000;
const CG_FLAG_COMMAND: u64 = 0x0010_0000;
const CG_FLAG_NUMERIC_PAD: u64 = 0x0020_0000;
const CG_FLAG_SECONDARY_FN: u64 = 0x0080_0000;
const CG_FLAG_NON_COALESCED: u64 = 0x0000_0100;

const NX_DEVICE_LCTL: u64 = 0x0000_0001;
const NX_DEVICE_RCTL: u64 = 0x0000_2000;
const NX_DEVICE_LSHIFT: u64 = 0x0000_0002;
const NX_DEVICE_RSHIFT: u64 = 0x0000_0004;
const NX_DEVICE_LCMD: u64 = 0x0000_0008;
const NX_DEVICE_RCMD: u64 = 0x0000_0010;
const NX_DEVICE_LALT: u64 = 0x0000_0020;
const NX_DEVICE_RALT: u64 = 0x0000_0040;

struct ProcessActivity {
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl ProcessActivity {
    fn begin() -> Self {
        let reason = NSString::from_str("Poll global keyboard counter without App Nap throttling");
        let token = NSProcessInfo::processInfo()
            .beginActivityWithOptions_reason(KEYBOARD_ACTIVITY_OPTIONS, &reason);
        Self { token }
    }
}

impl Drop for ProcessActivity {
    fn drop(&mut self) {
        unsafe {
            NSProcessInfo::processInfo().endActivity(&self.token);
        }
    }
}

fn uptime_ns() -> u64 {
    unsafe { clock_gettime_nsec_np(CLOCK_UPTIME_RAW) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CgSample {
    key_down: u32,
    key_up: u32,
    gesture: u32,
    flags: u64,
}

fn cg_sample() -> CgSample {
    // HID events only; Apple excludes autorepeat from the KeyDown cumulative counter.
    unsafe {
        CgSample {
            key_down: CGEventSourceCounterForEventType(CG_EVENT_SOURCE_STATE_HID, CG_EVENT_KEY_DOWN),
            key_up: CGEventSourceCounterForEventType(CG_EVENT_SOURCE_STATE_HID, CG_EVENT_KEY_UP),
            gesture: CGEventSourceCounterForEventType(CG_EVENT_SOURCE_STATE_HID, CG_EVENT_GESTURE),
            flags: CGEventSourceFlagsState(CG_EVENT_SOURCE_STATE_HID),
        }
    }
}

fn counter_delta(previous: u32, current: u32, elapsed: Duration) -> u32 {
    let delta = current.wrapping_sub(previous);
    // Reset after sleep/long suspension or a Window Server counter reset.
    if elapsed > Duration::from_secs(2) || delta > 4096 {
        0
    } else {
        delta
    }
}

fn count_paired_modifier_presses(
    prev: u64,
    curr: u64,
    generic: u64,
    left: u64,
    right: u64,
) -> u32 {
    let device_bits = left | right;
    if ((prev | curr) & device_bits) != 0 {
        let rising = curr & !prev;
        u32::from((rising & left) != 0) + u32::from((rising & right) != 0)
    } else {
        u32::from(((curr & !prev) & generic) != 0)
    }
}

fn count_modifier_presses(prev: u64, curr: u64) -> u32 {
    let mut presses = 0u32;
    presses += count_paired_modifier_presses(
        prev,
        curr,
        CG_FLAG_SHIFT,
        NX_DEVICE_LSHIFT,
        NX_DEVICE_RSHIFT,
    );
    presses += count_paired_modifier_presses(
        prev,
        curr,
        CG_FLAG_CONTROL,
        NX_DEVICE_LCTL,
        NX_DEVICE_RCTL,
    );
    presses += count_paired_modifier_presses(
        prev,
        curr,
        CG_FLAG_ALTERNATE,
        NX_DEVICE_LALT,
        NX_DEVICE_RALT,
    );
    presses += count_paired_modifier_presses(
        prev,
        curr,
        CG_FLAG_COMMAND,
        NX_DEVICE_LCMD,
        NX_DEVICE_RCMD,
    );
    // Caps Lock toggles its AlphaShift flag on every physical press (on and off).
    if ((prev ^ curr) & CG_FLAG_ALPHA_SHIFT) != 0 {
        presses += 1;
    }
    // Physical Fn / Globe key press (exclude numeric-pad synthetic Fn bits on arrows/nav keys).
    if ((curr & !prev) & CG_FLAG_SECONDARY_FN) != 0 && (curr & CG_FLAG_NUMERIC_PAD) == 0 {
        presses += 1;
    }
    presses
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RepeatParams {
    initial_delay_ns: u64,
    interval_ns: u64,
}

impl Default for RepeatParams {
    fn default() -> Self {
        Self {
            initial_delay_ns: DEFAULT_INITIAL_REPEAT_NS,
            interval_ns: DEFAULT_REPEAT_INTERVAL_NS,
        }
    }
}

impl RepeatParams {
    fn sanitized(initial_delay_ns: u64, interval_ns: u64) -> Self {
        Self {
            initial_delay_ns: if (MIN_INITIAL_REPEAT_NS..=MAX_INITIAL_REPEAT_NS)
                .contains(&initial_delay_ns)
            {
                initial_delay_ns
            } else {
                0
            },
            interval_ns: if (MIN_REPEAT_INTERVAL_NS..=MAX_REPEAT_INTERVAL_NS).contains(&interval_ns)
            {
                interval_ns
            } else {
                0
            },
        }
    }

    fn matches_initial_delay(self, gap_ns: u64) -> bool {
        self.initial_delay_ns > 0
            && gap_ns.abs_diff(self.initial_delay_ns) <= INITIAL_REPEAT_TOLERANCE_NS
    }

    fn matches_repeat_step(self, since_repeat_ns: u64) -> bool {
        if self.interval_ns == 0 {
            return false;
        }
        since_repeat_ns.abs_diff(self.interval_ns) <= REPEAT_INTERVAL_TOLERANCE_NS
            || since_repeat_ns.abs_diff(self.interval_ns.saturating_mul(2))
                <= REPEAT_DOUBLE_TOLERANCE_NS
    }
}

unsafe fn cf_number_i64(value: *const c_void) -> Option<i64> {
    if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
        return None;
    }
    let mut out: i64 = 0;
    if CFNumberGetValue(
        value,
        K_CF_NUMBER_SINT64_TYPE,
        std::ptr::addr_of_mut!(out).cast(),
    ) {
        Some(out)
    } else {
        None
    }
}

// Reads public IOKit IOHIDSystem properties ("HIDIdleTime" and "HIDParameters" key repeat
// intervals). No Input Monitoring or Accessibility permission is requested or used.
struct HidIdleReader {
    service: u32,
    idle_key: *const c_void,
    params_key: *const c_void,
    initial_repeat_key: *const c_void,
    repeat_interval_key: *const c_void,
}

unsafe impl Send for HidIdleReader {}

impl HidIdleReader {
    fn open() -> Option<Self> {
        unsafe {
            let matching = IOServiceMatching(c"IOHIDSystem".as_ptr());
            if matching.is_null() {
                return None;
            }
            let service = IOServiceGetMatchingService(K_IO_MAIN_PORT_DEFAULT, matching);
            if service == 0 {
                return None;
            }
            let idle_key = CFStringCreateWithCString(
                std::ptr::null(),
                c"HIDIdleTime".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let params_key = CFStringCreateWithCString(
                std::ptr::null(),
                c"HIDParameters".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let initial_repeat_key = CFStringCreateWithCString(
                std::ptr::null(),
                c"HIDInitialKeyRepeat".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let repeat_interval_key = CFStringCreateWithCString(
                std::ptr::null(),
                c"HIDKeyRepeat".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if idle_key.is_null()
                || params_key.is_null()
                || initial_repeat_key.is_null()
                || repeat_interval_key.is_null()
            {
                for key in [
                    idle_key,
                    params_key,
                    initial_repeat_key,
                    repeat_interval_key,
                ] {
                    if !key.is_null() {
                        CFRelease(key.cast_mut());
                    }
                }
                IOObjectRelease(service);
                return None;
            }
            Some(Self {
                service,
                idle_key,
                params_key,
                initial_repeat_key,
                repeat_interval_key,
            })
        }
    }

    fn idle_ns(&self) -> Option<u64> {
        unsafe {
            let value =
                IORegistryEntryCreateCFProperty(self.service, self.idle_key, std::ptr::null(), 0);
            if value.is_null() {
                return None;
            }
            let idle = cf_number_i64(value);
            CFRelease(value.cast_mut());
            idle.and_then(|v| (v >= 0).then_some(v as u64))
        }
    }

    fn repeat_params(&self) -> Option<RepeatParams> {
        unsafe {
            let dict = IORegistryEntryCreateCFProperty(
                self.service,
                self.params_key,
                std::ptr::null(),
                0,
            );
            if dict.is_null() {
                return None;
            }
            let result = if CFGetTypeID(dict) == CFDictionaryGetTypeID() {
                let initial =
                    cf_number_i64(CFDictionaryGetValue(dict, self.initial_repeat_key))
                        .and_then(|v| (v >= 0).then_some(v as u64));
                let interval =
                    cf_number_i64(CFDictionaryGetValue(dict, self.repeat_interval_key))
                        .and_then(|v| (v >= 0).then_some(v as u64));
                match (initial, interval) {
                    (Some(i), Some(r)) => Some(RepeatParams::sanitized(i, r)),
                    _ => None,
                }
            } else {
                None
            };
            CFRelease(dict.cast_mut());
            result
        }
    }
}

impl Drop for HidIdleReader {
    fn drop(&mut self) {
        unsafe {
            CFRelease(self.idle_key.cast_mut());
            CFRelease(self.params_key.cast_mut());
            CFRelease(self.initial_repeat_key.cast_mut());
            CFRelease(self.repeat_interval_key.cast_mut());
            IOObjectRelease(self.service);
        }
    }
}

// Combines real-time permission-free IOHIDSystem HIDIdleTime advances, real-time
// CGEventSourceFlagsState modifier/keyboard-source tracking, live HIDParameters
// autorepeat suppression, observed NSEvent/gamepad timestamps and authoritative
// CGEventSourceCounterForEventType reconciliation.
struct KeyboardTracker {
    last_tick_ns: u64,
    last_hid_event_ns: Option<u64>,
    last_hid_change_ns: u64,
    last_key_hid_ns: Option<u64>,
    prev_cg_key_down: u32,
    prev_cg_key_up: u32,
    prev_cg_gesture: u32,
    prev_cg_flags: u64,
    last_cg_poll_ns: u64,
    last_non_coalesced_rise_ns: u64,
    non_coalesced_enabled: bool,
    ever_saw_non_coalesced: bool,
    cg_keys_held: u32,
    in_autorepeat: bool,
    repeat_base_ns: u64,
    trackpad_gesture_suppress_until: u64,
    modifier_press_times: VecDeque<u64>,
    pending_candidates: VecDeque<u64>,
    unmatched_optimistic: VecDeque<u64>,
    unconfirmed_streak: u32,
}

impl KeyboardTracker {
    fn new(now_ns: u64, initial_idle_ns: Option<u64>, initial_cg: CgSample) -> Self {
        let saw_non_coalesced = (initial_cg.flags & CG_FLAG_NON_COALESCED) != 0;
        Self {
            last_tick_ns: now_ns,
            last_hid_event_ns: initial_idle_ns.map(|idle| now_ns.saturating_sub(idle)),
            last_hid_change_ns: now_ns,
            last_key_hid_ns: None,
            prev_cg_key_down: initial_cg.key_down,
            prev_cg_key_up: initial_cg.key_up,
            prev_cg_gesture: initial_cg.gesture,
            prev_cg_flags: initial_cg.flags,
            last_cg_poll_ns: now_ns,
            last_non_coalesced_rise_ns: 0,
            non_coalesced_enabled: true,
            ever_saw_non_coalesced: saw_non_coalesced,
            cg_keys_held: 0,
            in_autorepeat: false,
            repeat_base_ns: 0,
            trackpad_gesture_suppress_until: 0,
            modifier_press_times: VecDeque::new(),
            pending_candidates: VecDeque::new(),
            unmatched_optimistic: VecDeque::new(),
            unconfirmed_streak: 0,
        }
    }

    fn consume_matching_modifier(&mut self, cand_ns: u64) -> bool {
        if let Some(pos) = self
            .modifier_press_times
            .iter()
            .position(|&ts| ts.abs_diff(cand_ns) <= MODIFIER_MATCH_WINDOW_NS)
        {
            self.modifier_press_times.remove(pos);
            true
        } else {
            false
        }
    }

    fn step(
        &mut self,
        now_ns: u64,
        idle_ns: Option<u64>,
        cg: CgSample,
        repeat_params: RepeatParams,
        non_keyboard_times: &RecentTimestamps,
    ) -> u32 {
        if now_ns.saturating_sub(self.last_tick_ns) > MAX_COUNTER_GAP_NS {
            self.last_tick_ns = now_ns;
            self.last_hid_event_ns = idle_ns.map(|idle| now_ns.saturating_sub(idle));
            self.last_hid_change_ns = now_ns;
            self.last_key_hid_ns = None;
            self.prev_cg_key_down = cg.key_down;
            self.prev_cg_key_up = cg.key_up;
            self.prev_cg_gesture = cg.gesture;
            self.prev_cg_flags = cg.flags;
            self.last_cg_poll_ns = now_ns;
            self.last_non_coalesced_rise_ns = 0;
            self.cg_keys_held = 0;
            self.in_autorepeat = false;
            self.repeat_base_ns = 0;
            self.trackpad_gesture_suppress_until = 0;
            self.modifier_press_times.clear();
            self.pending_candidates.clear();
            self.unmatched_optimistic.clear();
            self.unconfirmed_streak = 0;
            return 0;
        }
        self.last_tick_ns = now_ns;

        let mut emitted = 0u32;

        // Track real-time modifier presses and the CoreGraphics NonCoalesced keyboard flag.
        let curr_non_coalesced = (cg.flags & CG_FLAG_NON_COALESCED) != 0;
        let prev_non_coalesced = (self.prev_cg_flags & CG_FLAG_NON_COALESCED) != 0;
        if curr_non_coalesced {
            self.ever_saw_non_coalesced = true;
            if !prev_non_coalesced {
                self.last_non_coalesced_rise_ns = now_ns;
                self.trackpad_gesture_suppress_until = 0;
            }
        }
        let mod_presses = count_modifier_presses(self.prev_cg_flags, cg.flags);
        if mod_presses > 0 {
            emitted = emitted.saturating_add(mod_presses);
            self.trackpad_gesture_suppress_until = 0;
            for _ in 0..mod_presses {
                if self.modifier_press_times.len() < MAX_PENDING_CANDIDATES {
                    self.modifier_press_times.push_back(now_ns);
                }
            }
        }
        self.prev_cg_flags = cg.flags;

        while let Some(&oldest_mod_ns) = self.modifier_press_times.front() {
            if now_ns.saturating_sub(oldest_mod_ns) > MODIFIER_TOKEN_EXPIRE_NS {
                self.modifier_press_times.pop_front();
            } else {
                break;
            }
        }

        if self.unconfirmed_streak > 0
            && now_ns.saturating_sub(self.last_hid_change_ns) >= UNCONFIRMED_QUIET_RESET_NS
        {
            self.unconfirmed_streak = 0;
        }

        if let Some(idle_ns) = idle_ns {
            let event_ns = now_ns.saturating_sub(idle_ns);
            match self.last_hid_event_ns {
                Some(prev) if event_ns > prev.saturating_add(HID_EVENT_ADVANCE_MIN_NS) => {
                    self.last_hid_event_ns = Some(event_ns);
                    self.last_hid_change_ns = now_ns;
                    if self.pending_candidates.len() < MAX_PENDING_CANDIDATES {
                        self.pending_candidates.push_back(event_ns);
                    }
                }
                Some(prev) if event_ns < prev.saturating_sub(50_000_000) => {
                    self.last_hid_event_ns = Some(event_ns);
                }
                None => {
                    self.last_hid_event_ns = Some(event_ns);
                }
                _ => {}
            }
        }

        while let Some(&cand_ns) = self.pending_candidates.front() {
            if now_ns.saturating_sub(cand_ns) < CANDIDATE_SETTLE_NS {
                break;
            }
            self.pending_candidates.pop_front();

            // 1. Consume 1:1 HIDIdleTime drops already counted as modifier key presses.
            if self.consume_matching_modifier(cand_ns) {
                continue;
            }

            // 2. When pointer/trackpad was the active HID source (NonCoalesced == 0),
            //    ongoing trackpad moves/scrolls/pinches/swipes/rests cannot be key presses.
            if self.non_coalesced_enabled && !curr_non_coalesced {
                continue;
            }

            // 3. Filter NSEvent mouse/scroll/media and gamepad timestamps unless
            //    NonCoalesced just flipped 0 -> 1 specifically for this key press.
            let just_switched_to_keyboard = self.last_non_coalesced_rise_ns != 0
                && self.last_non_coalesced_rise_ns.abs_diff(cand_ns) <= NON_COALESCED_RISE_WINDOW_NS;
            if !just_switched_to_keyboard
                && non_keyboard_times.has_within(cand_ns, NON_KEYBOARD_MATCH_WINDOW_NS)
            {
                continue;
            }

            // 4. Suppress optimistic emits while CG reports active trackpad gestures.
            if now_ns < self.trackpad_gesture_suppress_until {
                continue;
            }

            // 5. Suppress the 255 ms trackpad HIDIdleTime heartbeat while an earlier
            //    optimistic candidate is still unconfirmed by CG KeyDown.
            if !self.unmatched_optimistic.is_empty()
                && self.last_key_hid_ns.is_some_and(|prev| {
                    cand_ns
                        .saturating_sub(prev)
                        .abs_diff(TRACKPAD_HEARTBEAT_NS)
                        <= TRACKPAD_HEARTBEAT_TOLERANCE_NS
                })
            {
                self.last_key_hid_ns = Some(cand_ns);
                continue;
            }

            // 6. Suppress held-key kernel autorepeat matching live IOHIDSystem HIDParameters.
            if self.in_autorepeat {
                let since_repeat = cand_ns.saturating_sub(self.repeat_base_ns);
                if repeat_params.matches_repeat_step(since_repeat) {
                    self.repeat_base_ns = cand_ns;
                    self.last_key_hid_ns = Some(cand_ns);
                    continue;
                }
                self.in_autorepeat = false;
            } else if self.last_key_hid_ns.is_some_and(|prev| {
                repeat_params.matches_initial_delay(cand_ns.saturating_sub(prev))
            }) {
                self.in_autorepeat = true;
                self.repeat_base_ns = cand_ns;
                self.last_key_hid_ns = Some(cand_ns);
                continue;
            }

            // 7. Emit optimistically unless repeated unconfirmed HID resets triggered backoff.
            let held_unconfirmed = self.cg_keys_held > 0 && self.unconfirmed_streak >= 1;
            if self.unconfirmed_streak < MAX_UNCONFIRMED_STREAK && !held_unconfirmed {
                emitted = emitted.saturating_add(1);
                self.unmatched_optimistic.push_back(cand_ns);
                self.last_key_hid_ns = Some(cand_ns);
            }
        }

        if now_ns.saturating_sub(self.last_cg_poll_ns) >= COUNTER_POLL_INTERVAL_NS {
            let elapsed = Duration::from_nanos(now_ns.saturating_sub(self.last_cg_poll_ns));
            let kd_delta = counter_delta(self.prev_cg_key_down, cg.key_down, elapsed);
            let ku_delta = counter_delta(self.prev_cg_key_up, cg.key_up, elapsed);
            let gs_delta = counter_delta(self.prev_cg_gesture, cg.gesture, elapsed);
            self.prev_cg_key_down = cg.key_down;
            self.prev_cg_key_up = cg.key_up;
            self.prev_cg_gesture = cg.gesture;
            self.last_cg_poll_ns = now_ns;

            self.cg_keys_held = self
                .cg_keys_held
                .saturating_add(kd_delta)
                .saturating_sub(ku_delta);

            if kd_delta > 0 {
                if !self.ever_saw_non_coalesced
                    && !curr_non_coalesced
                    && !non_keyboard_times.has_within(now_ns, 1_000_000_000)
                {
                    self.non_coalesced_enabled = false;
                }
                let matched = kd_delta.min(self.unmatched_optimistic.len() as u32);
                for _ in 0..matched {
                    self.unmatched_optimistic.pop_front();
                }
                self.unconfirmed_streak = 0;
                self.trackpad_gesture_suppress_until = 0;
                if kd_delta > matched {
                    self.in_autorepeat = false;
                }
                emitted = emitted.saturating_add(kd_delta - matched);
            } else if gs_delta >= TRACKPAD_GESTURE_MIN_DELTA {
                self.trackpad_gesture_suppress_until =
                    now_ns.saturating_add(TRACKPAD_GESTURE_SUPPRESS_NS);
            }

            while let Some(&oldest_ns) = self.unmatched_optimistic.front() {
                if now_ns.saturating_sub(oldest_ns) >= OPTIMISTIC_EXPIRE_NS {
                    self.unmatched_optimistic.pop_front();
                    self.unconfirmed_streak = self.unconfirmed_streak.saturating_add(1);
                } else {
                    break;
                }
            }
        }

        emitted
    }
}

struct KeyboardTimerContext {
    app: AppHandle,
    state: Arc<MonitorState>,
    stop_sender: mpsc::Sender<NativeInput>,
    hid_reader: Option<HidIdleReader>,
    repeat_params: RepeatParams,
    last_repeat_refresh_ns: u64,
    tracker: KeyboardTracker,
    done: Option<mpsc::SyncSender<()>>,
}

extern "C" fn keyboard_timer_tick(context: *mut c_void) {
    let ctx = unsafe { &mut *context.cast::<KeyboardTimerContext>() };
    if ctx.state.stop.load(Ordering::Acquire) {
        return;
    }
    let now_ns = uptime_ns();
    if now_ns.saturating_sub(ctx.last_repeat_refresh_ns) >= REPEAT_PARAMS_REFRESH_NS {
        ctx.last_repeat_refresh_ns = now_ns;
        if let Some(params) = ctx
            .hid_reader
            .as_ref()
            .and_then(HidIdleReader::repeat_params)
        {
            ctx.repeat_params = params;
        }
    }
    let idle_ns = ctx.hid_reader.as_ref().and_then(HidIdleReader::idle_ns);
    let emitted = ctx.tracker.step(
        now_ns,
        idle_ns,
        cg_sample(),
        ctx.repeat_params,
        &ctx.state.non_keyboard_times,
    );
    for _ in 0..emitted {
        if let Err(error) = ctx.app.emit("global-clap-mouse", ()) {
            ctx.state
                .error(format!("input_count_delivery_failed: {error}"));
            ctx.state.stop.store(true, Ordering::Release);
            let _ = ctx.stop_sender.send(NativeInput::Stop);
            break;
        }
    }
}

extern "C" fn keyboard_timer_cancel(context: *mut c_void) {
    let mut ctx = unsafe { Box::from_raw(context.cast::<KeyboardTimerContext>()) };
    if let Some(done) = ctx.done.take() {
        let _ = done.send(());
    }
}

struct KeyboardTimer {
    source: *mut c_void,
    queue: *mut c_void,
    done: mpsc::Receiver<()>,
}

unsafe impl Send for KeyboardTimer {}

impl KeyboardTimer {
    fn start(
        app: AppHandle,
        state: Arc<MonitorState>,
        stop_sender: mpsc::Sender<NativeInput>,
    ) -> Result<Self, String> {
        let hid_reader = HidIdleReader::open();
        let now_ns = uptime_ns();
        let initial_idle = hid_reader.as_ref().and_then(HidIdleReader::idle_ns);
        let repeat_params = hid_reader
            .as_ref()
            .and_then(HidIdleReader::repeat_params)
            .unwrap_or_default();
        let tracker = KeyboardTracker::new(now_ns, initial_idle, cg_sample());
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let ctx = Box::new(KeyboardTimerContext {
            app,
            state,
            stop_sender,
            hid_reader,
            repeat_params,
            last_repeat_refresh_ns: now_ns,
            tracker,
            done: Some(done_tx),
        });
        unsafe {
            let attr = dispatch_queue_attr_make_with_qos_class(
                std::ptr::null(),
                QOS_CLASS_USER_INTERACTIVE,
                0,
            );
            let queue = dispatch_queue_create(c"io.github.kyrie25.wuwatappo.keyboard".as_ptr(), attr);
            if queue.is_null() {
                return Err("input_keyboard_queue_failed".into());
            }
            let source = dispatch_source_create(
                std::ptr::addr_of!(_dispatch_source_type_timer).cast(),
                0,
                DISPATCH_TIMER_STRICT,
                queue,
            );
            if source.is_null() {
                dispatch_release(queue);
                return Err("input_keyboard_timer_failed".into());
            }
            dispatch_set_context(source, Box::into_raw(ctx).cast());
            dispatch_source_set_event_handler_f(source, keyboard_timer_tick);
            dispatch_source_set_cancel_handler_f(source, keyboard_timer_cancel);
            dispatch_source_set_timer(source, DISPATCH_TIME_NOW, KEYBOARD_POLL_INTERVAL_NS, 0);
            dispatch_resume(source);
            Ok(Self {
                source,
                queue,
                done: done_rx,
            })
        }
    }
}

impl Drop for KeyboardTimer {
    fn drop(&mut self) {
        unsafe {
            dispatch_source_cancel(self.source);
        }
        let _ = self.done.recv();
        unsafe {
            dispatch_release(self.source);
            dispatch_release(self.queue);
        }
    }
}

fn dispatch_mouse(
    app: &AppHandle,
    state: &MonitorState,
    routing: &mut MouseRouting,
    input: NativeInput,
) -> Result<(), String> {
    match route_event(input, routing, state)? {
        Some(RoutedInput::Move(position)) => app.emit("mouse-move", position),
        Some(RoutedInput::Leave) => app.emit_to("main", "mouse-leave", ()),
        Some(RoutedInput::Button { position, button }) => app
            .emit("mouse-move", position)
            .and_then(|_| app.emit("mouse-button", button)),
        None => return Ok(()),
    }
    .map_err(|error| format!("input_event_delivery_failed: {error}"))
}

fn run_monitor(
    app: AppHandle,
    state: Arc<MonitorState>,
    receiver: mpsc::Receiver<NativeInput>,
    ready: mpsc::SyncSender<()>,
) {
    let _activity = ProcessActivity::begin();
    let mut routing = MouseRouting::default();
    state.running.store(true, Ordering::Release);
    if ready.send(()).is_err() {
        state.stop.store(true, Ordering::Release);
    }
    while !state.stop.load(Ordering::Acquire) {
        match receiver.recv() {
            Ok(NativeInput::Stop) | Err(_) => break,
            Ok(input) => {
                if let Err(error) = dispatch_mouse(&app, &state, &mut routing, input) {
                    state.error(error);
                    state.stop.store(true, Ordering::Release);
                    break;
                }
            }
        }
    }
    state.running.store(false, Ordering::Release);
    if let Err(error) = app.emit("mac-input-status", state.status()) {
        state.error(format!("input_status_delivery_failed: {error}"));
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceCounterForEventType(state: i32, event_type: u32) -> u32;
    fn CGEventSourceFlagsState(state: i32) -> u64;
    fn CGEventGetLocation(event: *mut c_void) -> Point;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingService(main_port: u32, matching: *mut c_void) -> u32;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: *const c_void,
        allocator: *const c_void,
        options: u32,
    ) -> *const c_void;
    fn IOObjectRelease(object: u32) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFGetTypeID(cf: *const c_void) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(
        number: *const c_void,
        the_type: isize,
        value_ptr: *mut c_void,
    ) -> bool;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFRelease(value: *mut c_void);
}

unsafe extern "C" {
    static _dispatch_source_type_timer: u8;
    fn clock_gettime_nsec_np(clock_id: i32) -> u64;
    fn dispatch_queue_attr_make_with_qos_class(
        attr: *const c_void,
        qos_class: u32,
        relative_priority: i32,
    ) -> *const c_void;
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_source_create(
        source_type: *const c_void,
        handle: usize,
        mask: usize,
        queue: *mut c_void,
    ) -> *mut c_void;
    fn dispatch_set_context(object: *mut c_void, context: *mut c_void);
    fn dispatch_source_set_event_handler_f(
        source: *mut c_void,
        handler: extern "C" fn(*mut c_void),
    );
    fn dispatch_source_set_cancel_handler_f(
        source: *mut c_void,
        handler: extern "C" fn(*mut c_void),
    );
    fn dispatch_source_set_timer(source: *mut c_void, start: u64, interval: u64, leeway: u64);
    fn dispatch_resume(object: *mut c_void);
    fn dispatch_source_cancel(source: *mut c_void);
    fn dispatch_release(object: *mut c_void);
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MouseTarget {
    Main,
    Auxiliary,
}

#[derive(Default)]
struct MouseRouting {
    pressed: BTreeMap<&'static str, MouseTarget>,
    pointing_at_main: bool,
}

impl MouseRouting {
    fn button(&mut self, button: &'static str, pressed: bool, over_auxiliary: bool) -> bool {
        if pressed {
            if self.pressed.contains_key(button) {
                return false;
            }
            let target = if over_auxiliary {
                MouseTarget::Auxiliary
            } else {
                MouseTarget::Main
            };
            self.pressed.insert(button, target);
            target == MouseTarget::Main
        } else {
            self.pressed.remove(button) == Some(MouseTarget::Main)
        }
    }

    fn movement(&self, over_auxiliary: bool) -> bool {
        self.pressed
            .values()
            .any(|target| *target == MouseTarget::Main)
            || (self.pressed.is_empty() && !over_auxiliary)
    }
}

#[derive(Debug)]
enum RoutedInput {
    Move(MousePosition),
    Leave,
    Button {
        position: MousePosition,
        button: MouseButton,
    },
}

fn route_event(
    event: NativeInput,
    routing: &mut MouseRouting,
    state: &MonitorState,
) -> Result<Option<RoutedInput>, String> {
    match event {
        NativeInput::Move(point) => {
            let point = physical_mouse_point(point, state);
            let over_auxiliary = over_auxiliary_window(point, state)?;
            if !routing.movement(over_auxiliary) {
                return Ok(
                    std::mem::take(&mut routing.pointing_at_main).then_some(RoutedInput::Leave)
                );
            }
            routing.pointing_at_main = true;
            Ok(Some(RoutedInput::Move(resolve_mouse_position(
                point, state,
            )?)))
        }
        NativeInput::Button {
            point,
            button,
            pressed,
        } => {
            let point = physical_mouse_point(point, state);
            // The first down owns the complete gesture. A main-origin drag keeps its
            // up event over an auxiliary window; an auxiliary-origin gesture never
            // reaches the main frontend or its synthetic DOM routing.
            let over_auxiliary = if pressed {
                over_auxiliary_window(point, state)?
            } else {
                false
            };
            if !routing.button(button, pressed, over_auxiliary) {
                return Ok(None);
            }
            routing.pointing_at_main = true;
            let position = resolve_mouse_position(point, state)?;
            Ok(Some(RoutedInput::Button {
                position,
                button: MouseButton {
                    button,
                    action: if pressed { "press" } else { "release" },
                    member_id: position.member_id,
                },
            }))
        }
        NativeInput::Stop => Ok(None),
    }
}

fn physical_mouse_point(point: Point, state: &MonitorState) -> Point {
    let scale = f64::from_bits(state.scale.load(Ordering::Acquire));
    let (x, y) = target_window_physical_point(point.x, point.y, scale);
    Point { x, y }
}

fn over_auxiliary_window(point: Point, state: &MonitorState) -> Result<bool, String> {
    let hit_test = state
        .auxiliary_hit_test
        .lock()
        .map_err(|_| "input_auxiliary_hit_test_lock_poisoned")?
        .clone();
    Ok(hit_test.is_some_and(|hit_test| hit_test(point.x, point.y)))
}

fn resolve_mouse_position(point: Point, state: &MonitorState) -> Result<MousePosition, String> {
    let resolver = state
        .member_resolver
        .lock()
        .map_err(|_| "input_router_lock_poisoned")?
        .clone();
    Ok(MousePosition {
        x: point.x,
        y: point.y,
        member_id: resolver.and_then(|resolve| resolve(point.x, point.y)),
    })
}

fn target_window_physical_point(x: f64, y: f64, scale: f64) -> (f64, f64) {
    // Tao's macOS inner_position is the entire logical global origin multiplied by
    // the target window's backing scale. The frontend subtracts that position and
    // divides by the same scale, including when the window is on a secondary display.
    (x * scale, y * scale)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn auxiliary_test_state() -> Arc<MonitorState> {
        let state = InputMonitor::new().state.clone();
        *state.auxiliary_hit_test.lock().unwrap() = Some(Arc::new(|x, _| x >= 100.0 && x < 200.0));
        *state.member_resolver.lock().unwrap() = Some(Arc::new(|_, _| Some(7)));
        state
    }

    #[test]
    fn cumulative_counters_preserve_bursts_without_replaying_baselines() {
        let sample = Duration::from_millis(50);
        assert_eq!(counter_delta(100, 103, sample), 3);
        assert_eq!(counter_delta(103, 103, sample), 0);
        assert_eq!(counter_delta(u32::MAX - 2, 1, sample), 4);
        assert_eq!(counter_delta(103, 0, sample), 0);
        assert_eq!(counter_delta(103, 110, Duration::from_secs(3)), 0);
    }

    #[test]
    fn keyboard_activity_prevents_app_nap_without_blocking_system_sleep() {
        assert!(KEYBOARD_ACTIVITY_OPTIONS
            .contains(NSActivityOptions::UserInitiatedAllowingIdleSystemSleep));
        assert!(KEYBOARD_ACTIVITY_OPTIONS.contains(NSActivityOptions::LatencyCritical));
        assert!(!KEYBOARD_ACTIVITY_OPTIONS.contains(NSActivityOptions::IdleSystemSleepDisabled));
        assert!(!KEYBOARD_ACTIVITY_OPTIONS.contains(NSActivityOptions::IdleDisplaySleepDisabled));
        let activity = ProcessActivity::begin();
        drop(activity);
    }

    #[test]
    fn hid_idle_reader_opens_and_reads_system_idle_time_and_repeat_params() {
        let reader =
            HidIdleReader::open().expect("IOHIDSystem should be readable without permissions");
        assert!(reader.idle_ns().is_some());
        let params = reader
            .repeat_params()
            .expect("IOHIDSystem HIDParameters should expose key repeat timings");
        assert!(params.initial_delay_ns > 0 || params.interval_ns == 0);
    }

    #[test]
    fn modifier_press_counting_handles_left_right_caps_lock_fn_and_fallback() {
        let base = CG_FLAG_NON_COALESCED;
        // Left Shift down -> +1; Right Shift down while Left held -> +1; releases -> 0.
        let lshift = base | CG_FLAG_SHIFT | NX_DEVICE_LSHIFT;
        let both_shift = lshift | NX_DEVICE_RSHIFT;
        assert_eq!(count_modifier_presses(base, lshift), 1);
        assert_eq!(count_modifier_presses(lshift, both_shift), 1);
        assert_eq!(count_modifier_presses(both_shift, lshift), 0);
        assert_eq!(count_modifier_presses(lshift, base), 0);

        // Command, Option, Control press/release.
        let lcmd = base | CG_FLAG_COMMAND | NX_DEVICE_LCMD;
        let lopt = base | CG_FLAG_ALTERNATE | NX_DEVICE_LALT;
        let lctl = base | CG_FLAG_CONTROL | NX_DEVICE_LCTL;
        assert_eq!(count_modifier_presses(base, lcmd), 1);
        assert_eq!(count_modifier_presses(lcmd, base), 0);
        assert_eq!(count_modifier_presses(base, lopt), 1);
        assert_eq!(count_modifier_presses(base, lctl), 1);

        // Generic-only Shift fallback (keyboards without device-dependent L/R bits).
        assert_eq!(count_modifier_presses(base, base | CG_FLAG_SHIFT), 1);
        assert_eq!(count_modifier_presses(base | CG_FLAG_SHIFT, base), 0);

        // Caps Lock counts on every toggle (both on and off).
        let caps = base | CG_FLAG_ALPHA_SHIFT;
        assert_eq!(count_modifier_presses(base, caps), 1);
        assert_eq!(count_modifier_presses(caps, base), 1);

        // Physical Fn counts on press only; synthetic NumericPad+Fn (arrow/nav) does not.
        let fn_key = base | CG_FLAG_SECONDARY_FN;
        assert_eq!(count_modifier_presses(base, fn_key), 1);
        assert_eq!(count_modifier_presses(fn_key, base), 0);
        assert_eq!(
            count_modifier_presses(base, base | CG_FLAG_SECONDARY_FN | CG_FLAG_NUMERIC_PAD),
            0
        );

        // NonCoalesced bit flip alone is not a modifier press.
        assert_eq!(count_modifier_presses(0, CG_FLAG_NON_COALESCED), 0);
        assert_eq!(count_modifier_presses(CG_FLAG_NON_COALESCED, 0), 0);
    }

    #[test]
    fn keyboard_tracker_emits_real_time_claps_and_reconciles_500ms_counter_batches() {
        let ms = |v: u64| v * 1_000_000;
        let non_kb = RecentTimestamps::new();
        let repeat = RepeatParams::default();
        let mut cg = CgSample {
            key_down: 100,
            key_up: 100,
            gesture: 0,
            flags: CG_FLAG_NON_COALESCED,
        };
        let mut tracker = KeyboardTracker::new(ms(1_000), Some(ms(500)), cg);
        let mut emitted = Vec::new();
        let mut last_hid_event = ms(500);

        // Simulate 3 keystrokes at 1054ms, 1142ms, 1230ms, reported in one CG batch at 1504ms.
        for t in (1_008..=1_600).step_by(8) {
            if matches!(t, 1_056 | 1_144 | 1_232) {
                last_hid_event = ms(t - 2);
            }
            if t >= 1_504 {
                cg.key_down = 103;
                cg.key_up = 103;
            }
            let idle = ms(t).saturating_sub(last_hid_event);
            let n = tracker.step(ms(t), Some(idle), cg, repeat, &non_kb);
            if n > 0 {
                emitted.push((t, n));
            }
        }
        assert_eq!(emitted.len(), 3);
        assert!(emitted.iter().all(|&(_, n)| n == 1));
        // Each clap emitted within ~24ms of keystroke, not delayed to 1504ms.
        assert!(emitted[0].0 <= 1_080);
        assert!(emitted[1].0 <= 1_168);
        assert!(emitted[2].0 <= 1_256);
        assert!(tracker.unmatched_optimistic.is_empty());
    }

    #[test]
    fn keyboard_tracker_counts_modifiers_in_real_time_without_double_counting_or_blocking_chords() {
        let ms = |v: u64| v * 1_000_000;
        let non_kb = RecentTimestamps::new();
        let repeat = RepeatParams::default();
        let mut cg = CgSample {
            key_down: 10,
            key_up: 10,
            gesture: 0,
            flags: 0,
        };
        let mut tracker = KeyboardTracker::new(ms(1_000), Some(ms(500)), cg);
        let mut last_hid_event = ms(500);
        let mut emitted = Vec::new();

        // Sequence from diag.log:
        // - 1040ms: Left Shift pressed (HID drops at 1038ms, cgFlags rises at 1048ms).
        // - 1056ms: Ordinary key 'A' pressed 18ms later while Shift held (HID drops at 1054ms).
        // - 1200ms: Left Shift released (no HID drop).
        // - 1400ms: Caps Lock toggled ON (HID drops at 1398ms, cgFlags toggles AlphaShift at 1408ms).
        // - 1600ms: Caps Lock toggled OFF (HID drops at 1598ms, cgFlags toggles AlphaShift off at 1608ms).
        for t in (1_008..=2_100).step_by(8) {
            if t == 1_040 {
                last_hid_event = ms(1_038);
            }
            if t == 1_048 {
                cg.flags = CG_FLAG_NON_COALESCED | CG_FLAG_SHIFT | NX_DEVICE_LSHIFT;
            }
            if t == 1_056 {
                last_hid_event = ms(1_054);
            }
            if t == 1_200 {
                cg.flags = CG_FLAG_NON_COALESCED;
            }
            if t == 1_400 {
                last_hid_event = ms(1_398);
            }
            if t == 1_408 {
                cg.flags = CG_FLAG_NON_COALESCED | CG_FLAG_ALPHA_SHIFT;
            }
            if t == 1_504 {
                cg.key_down = 11;
                cg.key_up = 11;
            }
            if t == 1_600 {
                last_hid_event = ms(1_598);
            }
            if t == 1_608 {
                cg.flags = CG_FLAG_NON_COALESCED;
            }
            let idle = ms(t).saturating_sub(last_hid_event);
            let n = tracker.step(ms(t), Some(idle), cg, repeat, &non_kb);
            if n > 0 {
                emitted.push((t, n));
            }
        }
        // Expected: Shift (+1 at 1048), 'A' (+1 at ~1072), Caps ON (+1 at 1408), Caps OFF (+1 at 1608) = 4 total.
        let total: u32 = emitted.iter().map(|&(_, n)| n).sum();
        assert_eq!(total, 4, "emitted={emitted:?}");
        assert!(emitted[0].0 == 1_048);
        assert!(emitted[1].0 <= 1_080);
        assert!(emitted[2].0 == 1_408);
        assert!(emitted[3].0 == 1_608);
    }

    #[test]
    fn keyboard_tracker_suppresses_held_key_autorepeat_from_first_repeat_tick() {
        let ms = |v: u64| v * 1_000_000;
        let non_kb = RecentTimestamps::new();
        let repeat = RepeatParams::sanitized(500_000_000, 83_333_333);
        let mut cg = CgSample {
            key_down: 50,
            key_up: 50,
            gesture: 0,
            flags: 0,
        };
        let mut tracker = KeyboardTracker::new(ms(1_000), Some(ms(500)), cg);
        let mut last_hid_event = ms(500);
        let mut emitted = Vec::new();

        // Replay exact diag.log held-key pattern:
        // - Press at 1100ms (cgFlags 0 -> 0x100)
        // - CG confirms dKD=1, dKU=0 at 1504ms
        // - Autorepeat #1 at 1601ms (gap=501ms == HIDInitialKeyRepeat)
        // - 20 repeats every 83.33ms until 3268ms
        // - Key released at 3300ms (CG dKU=1 at 3504ms)
        // - New key pressed at 3700ms (must emit immediately!)
        let mut next_repeat_ns = ms(1_100) + 501_000_000;
        let mut repeat_count = 0u32;
        for t in (1_008..=4_200).step_by(8) {
            let t_ns = ms(t);
            if t == 1_104 {
                last_hid_event = ms(1_100);
                cg.flags = CG_FLAG_NON_COALESCED;
            }
            if t >= 1_504 {
                cg.key_down = 51;
            }
            if repeat_count < 21 && t_ns >= next_repeat_ns {
                last_hid_event = next_repeat_ns;
                repeat_count += 1;
                next_repeat_ns += 83_333_333;
            }
            if t >= 3_504 {
                cg.key_up = 51;
            }
            if t == 3_704 {
                last_hid_event = ms(3_700);
            }
            if t >= 4_000 {
                cg.key_down = 52;
                cg.key_up = 52;
            }
            let idle = t_ns.saturating_sub(last_hid_event);
            let n = tracker.step(t_ns, Some(idle), cg, repeat, &non_kb);
            if n > 0 {
                emitted.push((t, n));
            }
        }
        // Exactly 2 claps total: initial held press at ~1120ms and subsequent press at ~3720ms. Zero repeats!
        assert_eq!(emitted.len(), 2, "emitted={emitted:?}");
        assert_eq!(emitted[0].1, 1);
        assert!(emitted[0].0 <= 1_128);
        assert_eq!(emitted[1].1, 1);
        assert!(emitted[1].0 <= 3_728);
    }

    #[test]
    fn keyboard_tracker_suppresses_trackpad_move_scroll_pinch_and_swipe() {
        let ms = |v: u64| v * 1_000_000;
        let non_kb = RecentTimestamps::new();
        let repeat = RepeatParams::default();
        // Pointer/trackpad active: NonCoalesced is 0.
        let mut cg = CgSample {
            key_down: 10,
            key_up: 10,
            gesture: 0,
            flags: 0,
        };
        let mut tracker = KeyboardTracker::new(ms(1_000), Some(ms(500)), cg);
        let mut last_hid_event = ms(500);
        let mut total_emitted = 0u32;

        // Trackpad moves, scrolls, pinches, 3-finger swipes emit HIDIdleTime resets every 255ms
        // with zero NSEvent for pinch/swipe, while cgFlags & 0x100 == 0 -> must emit 0 claps.
        for t in (1_008..=3_500).step_by(8) {
            if (t - 1_000) % 256 == 0 {
                last_hid_event = ms(t - 2);
            }
            if t % 504 == 0 {
                cg.gesture += 31;
            }
            let idle = ms(t).saturating_sub(last_hid_event);
            total_emitted += tracker.step(ms(t), Some(idle), cg, repeat, &non_kb);
        }
        assert_eq!(total_emitted, 0);

        // Pressing a real key right after mouse movement flips cgFlags 0 -> 0x100 and emits immediately
        // even when MouseMoved stamped non_keyboard_times 8ms earlier.
        non_kb.record(ms(3_504));
        let mut key_emit_t = None;
        for t in (3_508..=4_100).step_by(8) {
            if t == 3_516 {
                last_hid_event = ms(3_512);
                cg.flags = CG_FLAG_NON_COALESCED;
            }
            if t >= 4_004 {
                cg.key_down = 11;
                cg.key_up = 11;
            }
            let idle = ms(t).saturating_sub(last_hid_event);
            let n = tracker.step(ms(t), Some(idle), cg, repeat, &non_kb);
            if n > 0 {
                total_emitted += n;
                key_emit_t.get_or_insert(t);
            }
        }
        assert_eq!(total_emitted, 1);
        assert!(key_emit_t.unwrap() <= 3_540);
    }

    #[test]
    fn keyboard_tracker_suppresses_ongoing_trackpad_gestures_even_when_non_coalesced_is_set() {
        let ms = |v: u64| v * 1_000_000;
        let non_kb = RecentTimestamps::new();
        let repeat = RepeatParams::default();
        // Right after typing: NonCoalesced is still 0x100, then user rests/pinches on trackpad.
        let mut cg = CgSample {
            key_down: 10,
            key_up: 10,
            gesture: 0,
            flags: CG_FLAG_NON_COALESCED,
        };
        let mut tracker = KeyboardTracker::new(ms(1_000), Some(ms(500)), cg);
        let mut last_hid_event = ms(500);
        let mut total_emitted = 0u32;

        // First touch at 1050ms, 255ms heartbeat at 1305ms, CG dGS=17 at 1504ms, more touches until 2500ms.
        for t in (1_008..=2_500).step_by(8) {
            if matches!(t, 1_056 | 1_312 | 1_568 | 1_824 | 2_080 | 2_336) {
                last_hid_event = ms(t - 2);
            }
            if matches!(t, 1_504 | 2_008 | 2_504) {
                cg.gesture += 17;
            }
            let idle = ms(t).saturating_sub(last_hid_event);
            total_emitted += tracker.step(ms(t), Some(idle), cg, repeat, &non_kb);
        }
        // Only the irreducible initial touch at 1050ms fires; heartbeat + dGS suppress all 5 follow-ups.
        assert_eq!(total_emitted, 1);
    }

    #[test]
    fn keyboard_tracker_backs_off_on_unknown_unconfirmed_hid_activity_and_recovers() {
        let ms = |v: u64| v * 1_000_000;
        let non_kb = RecentTimestamps::new();
        let repeat = RepeatParams::sanitized(0, 0);
        let cg = CgSample {
            key_down: 50,
            key_up: 50,
            gesture: 0,
            flags: CG_FLAG_NON_COALESCED,
        };
        let mut tracker = KeyboardTracker::new(ms(1_000), Some(ms(500)), cg);
        let mut last_hid_event = ms(500);
        let mut late_emits = 0u32;

        // Simulate unconfirmed HID resets every 80ms for 2 seconds with repeat params disabled.
        for t in (1_008..=3_000).step_by(8) {
            if (t - 1_000) % 80 == 0 {
                last_hid_event = ms(t - 1);
            }
            let idle = ms(t).saturating_sub(last_hid_event);
            let n = tracker.step(ms(t), Some(idle), cg, repeat, &non_kb);
            if t >= 2_000 {
                late_emits += n;
            }
        }
        assert_eq!(late_emits, 0);

        // After 450ms of HID quiet, real-time detection resumes immediately for a new key press.
        let mut resumed_emit = 0u32;
        for t in (3_008..=3_600).step_by(8) {
            if t == 3_504 {
                last_hid_event = ms(3_500);
            }
            let idle = ms(t).saturating_sub(last_hid_event);
            resumed_emit += tracker.step(ms(t), Some(idle), cg, repeat, &non_kb);
        }
        assert_eq!(resumed_emit, 1);
    }

    #[test]
    fn keyboard_tracker_falls_back_to_authoritative_counter_when_hid_idle_is_unavailable() {
        let ms = |v: u64| v * 1_000_000;
        let non_kb = RecentTimestamps::new();
        let repeat = RepeatParams::default();
        let mut cg = CgSample {
            key_down: 20,
            key_up: 20,
            gesture: 0,
            flags: CG_FLAG_NON_COALESCED,
        };
        let mut tracker = KeyboardTracker::new(ms(1_000), None, cg);
        cg.key_down = 23;
        cg.key_up = 23;
        assert_eq!(tracker.step(ms(1_040), None, cg, repeat, &non_kb), 0);
        assert_eq!(tracker.step(ms(1_056), None, cg, repeat, &non_kb), 3);
        assert_eq!(tracker.step(ms(1_112), None, cg, repeat, &non_kb), 0);
    }

    #[test]
    fn counting_does_not_require_a_permission_or_claim_one_is_granted() {
        let monitor = InputMonitor::new();
        let status = serde_json::to_value(monitor.status()).unwrap();
        assert_eq!(status["permissionRequired"], false);
        assert!(status.get("granted").is_none());
        monitor.state.running.store(true, Ordering::Release);
        assert!(monitor.status().running);
        assert_eq!(monitor.status().error, None);
    }

    #[test]
    fn mouse_callbacks_count_supported_buttons_once_and_ignore_scroll_and_extra_buttons() {
        let point = Point { x: 20., y: 30. };
        for (kind, button) in [(1, "left"), (3, "right"), (25, "middle")] {
            assert!(
                matches!(mouse_input(kind, 2, point), Some(NativeInput::Button { button: observed, pressed: true, .. }) if observed == button)
            );
            assert!(
                matches!(mouse_input(kind + 1, 2, point), Some(NativeInput::Button { button: observed, pressed: false, .. }) if observed == button)
            );
        }
        assert!(mouse_input(25, 3, point).is_none());
        assert!(mouse_input(22, 0, point).is_none());
    }

    fn route_button(
        routing: &mut MouseRouting,
        state: &MonitorState,
        x: f64,
        button: &'static str,
        pressed: bool,
    ) -> Option<RoutedInput> {
        route_event(
            NativeInput::Button {
                point: Point { x, y: 50.0 },
                button,
                pressed,
            },
            routing,
            state,
        )
        .unwrap()
    }

    #[test]
    fn panel_dom_clap_is_the_only_count_for_an_auxiliary_click() {
        let state = auxiliary_test_state();
        let mut routing = MouseRouting::default();
        let main_events = [
            route_button(&mut routing, &state, 150.0, "left", true),
            route_button(&mut routing, &state, 150.0, "left", false),
        ];
        let main_press_count = main_events
            .into_iter()
            .flatten()
            .filter(|event| {
                matches!(
                    event,
                    RoutedInput::Button {
                        button: MouseButton {
                            action: "press",
                            ..
                        },
                        ..
                    }
                )
            })
            .count();
        let panel_dom_pet_clap_count = 1; // Original panel onMousedownCapture emits pet-clap once.
        assert_eq!(main_press_count + panel_dom_pet_clap_count, 1);
        assert!(routing.pressed.is_empty());
    }

    #[test]
    fn auxiliary_origin_release_stays_suppressed_outside_auxiliary_window() {
        let state = auxiliary_test_state();
        let mut routing = MouseRouting::default();
        assert!(route_button(&mut routing, &state, 150.0, "left", true).is_none());
        assert!(route_event(
            NativeInput::Move(Point { x: 50.0, y: 50.0 }),
            &mut routing,
            &state
        )
        .unwrap()
        .is_none());
        assert!(route_button(&mut routing, &state, 50.0, "left", false).is_none());
        assert!(routing.pressed.is_empty());
        assert!(matches!(
            route_event(
                NativeInput::Move(Point { x: 50.0, y: 50.0 }),
                &mut routing,
                &state
            )
            .unwrap(),
            Some(RoutedInput::Move(_))
        ));
    }

    #[test]
    fn main_origin_drag_keeps_move_and_release_over_auxiliary_window() {
        let state = auxiliary_test_state();
        let mut routing = MouseRouting::default();
        assert!(matches!(
            route_button(&mut routing, &state, 50.0, "left", true),
            Some(RoutedInput::Button {
                button: MouseButton {
                    action: "press",
                    ..
                },
                ..
            })
        ));
        assert!(matches!(
            route_event(
                NativeInput::Move(Point { x: 150.0, y: 50.0 }),
                &mut routing,
                &state
            )
            .unwrap(),
            Some(RoutedInput::Move(_))
        ));
        assert!(matches!(
            route_button(&mut routing, &state, 150.0, "left", false),
            Some(RoutedInput::Button {
                button: MouseButton {
                    action: "release",
                    ..
                },
                ..
            })
        ));
        assert!(routing.pressed.is_empty());
        assert!(matches!(
            route_event(
                NativeInput::Move(Point { x: 150.0, y: 50.0 }),
                &mut routing,
                &state
            )
            .unwrap(),
            Some(RoutedInput::Leave)
        ));
        assert!(route_event(
            NativeInput::Move(Point { x: 150.0, y: 50.0 }),
            &mut routing,
            &state
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn covered_pet_hover_does_not_resolve_members_or_dispatch_main_dom_input() {
        let state = auxiliary_test_state();
        *state.member_resolver.lock().unwrap() =
            Some(Arc::new(|_, _| panic!("covered pet must not be resolved")));
        let mut routing = MouseRouting::default();
        assert!(route_event(
            NativeInput::Move(Point { x: 150.0, y: 50.0 }),
            &mut routing,
            &state
        )
        .unwrap()
        .is_none());
        assert!(route_button(&mut routing, &state, 150.0, "left", true).is_none());
        assert!(route_button(&mut routing, &state, 50.0, "left", false).is_none());
    }

    #[test]
    fn auxiliary_filter_receives_main_physical_coordinates() {
        let state = auxiliary_test_state();
        state.scale.store(2.0f64.to_bits(), Ordering::Release);
        let mut routing = MouseRouting::default();
        assert!(route_button(&mut routing, &state, 75.0, "left", true).is_none());
        assert!(route_button(&mut routing, &state, 25.0, "left", false).is_none());
    }

    #[test]
    fn simultaneous_buttons_keep_separate_press_owners() {
        let state = auxiliary_test_state();
        let mut routing = MouseRouting::default();
        assert!(route_button(&mut routing, &state, 150.0, "left", true).is_none());
        assert!(route_button(&mut routing, &state, 50.0, "right", true).is_some());
        assert!(route_event(
            NativeInput::Move(Point { x: 150.0, y: 50.0 }),
            &mut routing,
            &state
        )
        .unwrap()
        .is_some());
        assert!(route_button(&mut routing, &state, 150.0, "right", false).is_some());
        assert!(route_button(&mut routing, &state, 50.0, "left", false).is_none());
        assert!(routing.pressed.is_empty());
    }

    #[test]
    fn unobserved_releases_and_duplicate_presses_cannot_create_main_clicks() {
        let state = auxiliary_test_state();
        let mut routing = MouseRouting::default();
        assert!(route_button(&mut routing, &state, 50.0, "left", false).is_none());
        assert!(route_button(&mut routing, &state, 50.0, "left", true).is_some());
        assert!(route_button(&mut routing, &state, 50.0, "left", true).is_none());
        assert!(route_button(&mut routing, &state, 150.0, "left", false).is_some());
    }

    #[test]
    fn physical_coordinates_follow_target_window_scale_on_mixed_dpi() {
        let pointer = (1590.0, 100.0);
        let window_logical_origin = (1512.0, 20.0);
        for scale in [1.0, 2.0] {
            let physical = target_window_physical_point(pointer.0, pointer.1, scale);
            let relative = (
                (physical.0 - window_logical_origin.0 * scale) / scale,
                (physical.1 - window_logical_origin.1 * scale) / scale,
            );
            assert_eq!(relative, (78.0, 80.0));
        }
        assert_eq!(
            target_window_physical_point(-200.0, -20.0, 2.0),
            (-400.0, -40.0)
        );
    }

    #[test]
    fn mouse_payloads_preserve_numeric_members_and_no_extra_coordinate_fields() {
        let movement = serde_json::to_value(MousePosition {
            x: 10.0,
            y: 20.0,
            member_id: Some(5),
        })
        .unwrap();
        assert_eq!(movement["memberId"].as_u64(), Some(5));
        assert_eq!(movement["x"].as_f64(), Some(10.0));
        let button = serde_json::to_value(MouseButton {
            button: "left",
            action: "press",
            member_id: None,
        })
        .unwrap();
        assert_eq!(
            button,
            serde_json::json!({"button":"left","action":"press"})
        );
    }
}
