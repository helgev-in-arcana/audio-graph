//! Host implementation and extension vtables provided to hosted CLAP plugins.
//!
//! Provides the `clap_host` struct and static extension tables (`clap_host_params`,
//! `clap_host_gui`, `clap_host_latency`, etc.) required by plugins, forwarding notifications
//! and restart requests to [`plugin_host_api::HostContext`].

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::thread::ThreadId;
use std::time::Duration;

use clap_sys::ext::audio_ports::{CLAP_EXT_AUDIO_PORTS, clap_host_audio_ports};
use clap_sys::ext::gui::{CLAP_EXT_GUI, clap_host_gui};
use clap_sys::ext::latency::{CLAP_EXT_LATENCY, clap_host_latency};
use clap_sys::ext::log::{
    CLAP_EXT_LOG, CLAP_LOG_DEBUG, CLAP_LOG_ERROR, CLAP_LOG_FATAL, CLAP_LOG_HOST_MISBEHAVING,
    CLAP_LOG_INFO, CLAP_LOG_PLUGIN_MISBEHAVING, CLAP_LOG_WARNING, clap_host_log, clap_log_severity,
};
use clap_sys::ext::note_ports::{
    CLAP_EXT_NOTE_PORTS, CLAP_NOTE_DIALECT_CLAP, CLAP_NOTE_DIALECT_MIDI, clap_host_note_ports,
    clap_note_dialect,
};
use clap_sys::ext::params::{
    CLAP_EXT_PARAMS, clap_host_params, clap_param_clear_flags, clap_param_rescan_flags,
};
#[cfg(all(unix, not(target_os = "macos")))]
use clap_sys::ext::posix_fd_support::{
    CLAP_EXT_POSIX_FD_SUPPORT, CLAP_POSIX_FD_ERROR, CLAP_POSIX_FD_READ, CLAP_POSIX_FD_WRITE,
    clap_host_posix_fd_support, clap_plugin_posix_fd_support, clap_posix_fd_flags,
};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_host_state};
use clap_sys::ext::tail::{CLAP_EXT_TAIL, clap_host_tail};
use clap_sys::ext::thread_check::{CLAP_EXT_THREAD_CHECK, clap_host_thread_check};
use clap_sys::ext::timer_support::{
    CLAP_EXT_TIMER_SUPPORT, clap_host_timer_support, clap_plugin_timer_support,
};
use clap_sys::ext::voice_info::{CLAP_EXT_VOICE_INFO, clap_host_voice_info};
use clap_sys::host::clap_host;
use clap_sys::id::{CLAP_INVALID_ID, clap_id};
use clap_sys::plugin::clap_plugin;
use clap_sys::version::CLAP_VERSION;
use host_window::watch::TimerWheel;
#[cfg(all(unix, not(target_os = "macos")))]
use host_window::watch::{FdWatch, Interest, Readiness};
use plugin_host_api::HostContext;

thread_local! {
    /// Non-zero while this thread is inside a CLAP audio-thread entry point.
    ///
    /// Tracks recursion depth so nested process calls do not prematurely clear the audio thread mark.
    static AUDIO_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Marks the calling thread as the audio thread for as long as it lives.
pub(crate) struct AudioThreadGuard;

impl AudioThreadGuard {
    pub(crate) fn enter() -> AudioThreadGuard {
        AUDIO_DEPTH.with(|d| d.set(d.get() + 1));
        AudioThreadGuard
    }
}

impl Drop for AudioThreadGuard {
    fn drop(&mut self) {
        AUDIO_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

fn on_audio_thread() -> bool {
    AUDIO_DEPTH.with(|d| d.get()) > 0
}

/// What the plugin has asked for since the owner last looked.
///
/// Requests are recorded rather than acted on, because almost all of them
/// arrive at moments where acting is illegal — `request_restart` during
/// `process`, `params.rescan` from inside a parameter read. The owner drains
/// this at a point of its own choosing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingRequests {
    pub metadata: MetadataRequests,
    /// The plugin wants `on_main_thread` called.
    pub callback: bool,
    pub flush: bool,
    pub dirty: bool,
    /// The plugin wants processing started again after a `Sleep`.
    pub process: bool,
    /// Its reported latency changed.
    pub latency: bool,
    /// Its voice count or capacity changed.
    pub voice_info: bool,
}

/// Refreshing descriptors must not run a second round of callbacks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MetadataRequests {
    pub restart: bool,
    pub param_rescan: u32,
    pub audio_ports: u32,
    pub note_ports: u32,
}

/// The host object one plugin instance is given.
///
/// Must never be moved once a plugin has been handed a pointer to it, which is
/// why every owner keeps it in a `Box` and hands out only `&HostShim`.
pub(crate) struct HostShim {
    /// The struct the plugin sees. `host_data` points back at this `HostShim`,
    /// so every callback can find its way home.
    raw: clap_host,
    /// Kept alive because `raw` holds borrowed pointers into them.
    _strings: HostStrings,

    _context: Arc<dyn HostContext>,

    /// Set once the instance exists, so a callback that needs to ask the plugin
    /// something (its new latency, its new size) can.
    plugin: AtomicPtr<clap_plugin>,

    /// The thread the instance was created on. CLAP's `[main-thread]`
    /// annotation means this thread and no other.
    main_thread: ThreadId,

    restart: AtomicBool,
    callback: AtomicBool,
    flush: AtomicBool,
    pub(crate) dirty: Arc<AtomicBool>,
    process: AtomicBool,
    param_rescan: AtomicU32,
    latency: AtomicBool,
    audio_ports: AtomicU32,
    note_ports: AtomicU32,
    voice_info: AtomicBool,
    /// Packed `(width << 32) | height`, or `NO_RESIZE` for "nothing pending".
    gui_resize: AtomicU64,
    gui_closed: AtomicU8,

    /// Timers the plugin asked the host to run.
    ///
    /// The ceiling, the floor on the period, and the rule about never calling a
    /// plugin back with the list locked all live in `host_window::watch` — the
    /// VST3 backend is asked for the same thing under another name, and two
    /// copies of a rule like that is one copy to forget it in.
    timers: TimerWheel<clap_id>,
    /// Handed out in order and never reused, so that a stale
    /// `unregister_timer` cannot cancel somebody else's.
    next_timer: AtomicU32,
    /// Descriptors the plugin asked the host to watch.
    ///
    /// Linux only: a plugin's toolkit reaches its X connection this way, and
    /// there is no equivalent question to answer on the other platforms. Keyed
    /// by the descriptor, which is what CLAP unregisters by.
    #[cfg(all(unix, not(target_os = "macos")))]
    fds: FdWatch<()>,
}

/// Sentinel for "no resize pending" in the packed size.
///
/// `u64::MAX` cannot collide with a real request: it would mean a window
/// 4294967295 pixels wide.
const NO_RESIZE: u64 = u64::MAX;

// A stronger close notification must win even if another thread reports
// an ordinary close later. Zero is reserved for an editor with no request.
const GUI_CLOSED: u8 = 1;
const GUI_DESTROYED: u8 = 2;

/// The host's own identity strings, owned so `raw` can borrow them.
struct HostStrings {
    name: CString,
    vendor: CString,
    url: CString,
    version: CString,
}

impl HostShim {
    /// Build the host object for one instance.
    ///
    /// Boxed because the plugin is handed `&raw` and CLAP gives the host no way
    /// to say the pointer moved.
    pub(crate) fn new(context: Arc<dyn HostContext>) -> Box<HostShim> {
        // A plugin that finds an interior nul in our own name has been given a
        // broken host, so the fallbacks here are for our bug, not the user's.
        let strings = HostStrings {
            name: CString::new(context.host_name()).unwrap_or_else(|_| c"audio-graph".into()),
            vendor: c"audio-graph".into(),
            url: c"https://github.com/".into(),
            version: CString::new(env!("CARGO_PKG_VERSION")).unwrap_or_else(|_| c"0".into()),
        };

        let mut shim = Box::new(HostShim {
            raw: clap_host {
                clap_version: CLAP_VERSION,
                host_data: std::ptr::null_mut(),
                name: strings.name.as_ptr(),
                vendor: strings.vendor.as_ptr(),
                url: strings.url.as_ptr(),
                version: strings.version.as_ptr(),
                get_extension: Some(get_extension),
                request_restart: Some(request_restart),
                request_process: Some(request_process),
                request_callback: Some(request_callback),
            },
            _strings: strings,
            _context: context,
            plugin: AtomicPtr::new(std::ptr::null_mut()),
            main_thread: std::thread::current().id(),
            restart: AtomicBool::new(false),
            callback: AtomicBool::new(false),
            flush: AtomicBool::new(false),
            dirty: Arc::default(),
            process: AtomicBool::new(false),
            param_rescan: AtomicU32::new(0),
            latency: AtomicBool::new(false),
            audio_ports: AtomicU32::new(0),
            note_ports: AtomicU32::new(0),
            voice_info: AtomicBool::new(false),
            gui_resize: AtomicU64::new(NO_RESIZE),
            gui_closed: AtomicU8::new(0),
            timers: TimerWheel::default(),
            next_timer: AtomicU32::new(0),
            #[cfg(all(unix, not(target_os = "macos")))]
            fds: FdWatch::default(),
        });
        // Only now, once the box has its final address.
        let back = (&raw mut *shim).cast::<c_void>();
        shim.raw.host_data = back;
        shim
    }

    /// The pointer to hand to `create_plugin` and to every extension call.
    pub(crate) fn raw(&self) -> *const clap_host {
        &raw const self.raw
    }

    /// Record the instance, so callbacks that need to ask it something can.
    pub(crate) fn set_plugin(&self, plugin: *const clap_plugin) {
        self.plugin.store(plugin.cast_mut(), Ordering::Release);
    }

    /// GUI requests live only between one create and destroy pair. In
    /// particular, destroy can itself call closed before the next tick.
    pub(crate) fn begin_gui(&self) {
        self.gui_resize.store(NO_RESIZE, Ordering::Release);
        self.gui_closed.store(0, Ordering::Release);
    }

    pub(crate) fn gui_closed(&self) -> bool {
        self.gui_closed.load(Ordering::Acquire) != 0
    }

    pub(crate) fn gui_destroyed(&self) -> bool {
        self.gui_closed.load(Ordering::Acquire) == GUI_DESTROYED
    }

    pub(crate) fn take_gui_resize(&self) -> Option<(u32, u32)> {
        let packed = self.gui_resize.swap(NO_RESIZE, Ordering::AcqRel);
        (packed != NO_RESIZE).then_some(((packed >> 32) as u32, packed as u32))
    }

    pub(crate) fn take_requests(&self) -> PendingRequests {
        PendingRequests {
            metadata: self.take_metadata_requests(),
            callback: self.callback.swap(false, Ordering::AcqRel),
            flush: self.flush.swap(false, Ordering::AcqRel),
            dirty: self.dirty.swap(false, Ordering::AcqRel),
            process: self.process.swap(false, Ordering::AcqRel),
            latency: self.latency.swap(false, Ordering::AcqRel),
            voice_info: self.voice_info.swap(false, Ordering::AcqRel),
        }
    }

    pub(crate) fn take_metadata_requests(&self) -> MetadataRequests {
        MetadataRequests {
            restart: self.restart.swap(false, Ordering::AcqRel),
            param_rescan: self.param_rescan.swap(0, Ordering::AcqRel),
            audio_ports: self.audio_ports.swap(0, Ordering::AcqRel),
            note_ports: self.note_ports.swap(0, Ordering::AcqRel),
        }
    }

    /// Fire any timer whose period has elapsed.
    ///
    /// Called from the owner's UI tick, on the main thread. Plugins use these
    /// to repaint and to poll their own worker threads, so an editor that never
    /// gets them looks frozen.
    pub(crate) fn tick_timers(&self) {
        let plugin = self.plugin.load(Ordering::Acquire);
        if plugin.is_null() {
            return;
        }
        let ext = unsafe { (*plugin).get_extension }
            .map(|get| unsafe { get(plugin, CLAP_EXT_TIMER_SUPPORT.as_ptr()) })
            .unwrap_or(std::ptr::null());
        if ext.is_null() {
            return;
        }
        let Some(on_timer) = (unsafe { (*ext.cast::<clap_plugin_timer_support>()).on_timer })
        else {
            return;
        };

        self.timers.dispatch(|id| unsafe { on_timer(plugin, id) });
    }

    /// Tell the plugin about every descriptor it is waiting on that is ready.
    ///
    /// Called from the owner's UI tick, on the main thread, beside the timers.
    /// Linux only — see [`HOST_POSIX_FD_SUPPORT`].
    #[cfg(all(unix, not(target_os = "macos")))]
    pub(crate) fn tick_fds(&self) {
        let plugin = self.plugin.load(Ordering::Acquire);
        if plugin.is_null() {
            return;
        }
        let ext = unsafe { (*plugin).get_extension }
            .map(|get| unsafe { get(plugin, CLAP_EXT_POSIX_FD_SUPPORT.as_ptr()) })
            .unwrap_or(std::ptr::null());
        if ext.is_null() {
            return;
        }
        let Some(on_fd) = (unsafe { (*ext.cast::<clap_plugin_posix_fd_support>()).on_fd }) else {
            return;
        };

        self.fds.dispatch(|(), fd, readiness| {
            unsafe { on_fd(plugin, fd, clap_flags(readiness)) };
        });
    }
}

/// What CLAP calls a readiness, from what the watcher calls it.
#[cfg(all(unix, not(target_os = "macos")))]
fn clap_flags(readiness: Readiness) -> clap_posix_fd_flags {
    let mut flags = 0;
    if readiness.read {
        flags |= CLAP_POSIX_FD_READ;
    }
    if readiness.write {
        flags |= CLAP_POSIX_FD_WRITE;
    }
    if readiness.error {
        flags |= CLAP_POSIX_FD_ERROR;
    }
    flags
}

/// And the same the other way, for what the plugin asked to hear about.
#[cfg(all(unix, not(target_os = "macos")))]
fn interest(flags: clap_posix_fd_flags) -> Interest {
    Interest {
        read: flags & CLAP_POSIX_FD_READ != 0,
        write: flags & CLAP_POSIX_FD_WRITE != 0,
    }
}

// SAFETY: every field is either immutable after construction or an atomic /
// mutex. CLAP requires the host object to be reachable from both threads —
// `request_restart` and friends are `[thread-safe]` — so this is the format's
// requirement rather than a convenience.
unsafe impl Send for HostShim {}
unsafe impl Sync for HostShim {}

/// Recover the shim from the pointer a plugin was handed.
///
/// # Safety
/// `host` must be a pointer this crate created and still owns.
unsafe fn shim<'a>(host: *const clap_host) -> Option<&'a HostShim> {
    if host.is_null() {
        return None;
    }
    let data = unsafe { (*host).host_data };
    (!data.is_null()).then(|| unsafe { &*data.cast::<HostShim>() })
}

// --- clap_host ------------------------------------------------------------

unsafe extern "C" fn get_extension(host: *const clap_host, id: *const c_char) -> *const c_void {
    if id.is_null() {
        return std::ptr::null();
    }
    let id = unsafe { CStr::from_ptr(id) };

    // Compared by name against the constants rather than by a table, because
    // the set is small and a table would still be a linear scan.
    let ptr: *const c_void = if id == CLAP_EXT_LOG {
        (&raw const HOST_LOG).cast()
    } else if id == CLAP_EXT_THREAD_CHECK {
        (&raw const HOST_THREAD_CHECK).cast()
    } else if id == CLAP_EXT_PARAMS {
        (&raw const HOST_PARAMS).cast()
    } else if id == CLAP_EXT_LATENCY {
        (&raw const HOST_LATENCY).cast()
    } else if id == CLAP_EXT_STATE {
        (&raw const HOST_STATE).cast()
    } else if id == CLAP_EXT_GUI {
        (&raw const HOST_GUI).cast()
    } else if let Some(ptr) = platform_extension(id) {
        ptr
    } else if id == CLAP_EXT_TIMER_SUPPORT {
        (&raw const HOST_TIMER_SUPPORT).cast()
    } else if id == CLAP_EXT_AUDIO_PORTS {
        (&raw const HOST_AUDIO_PORTS).cast()
    } else if id == CLAP_EXT_NOTE_PORTS {
        (&raw const HOST_NOTE_PORTS).cast()
    } else if id == CLAP_EXT_TAIL {
        (&raw const HOST_TAIL).cast()
    } else if id == CLAP_EXT_VOICE_INFO {
        (&raw const HOST_VOICE_INFO).cast()
    } else {
        std::ptr::null()
    };

    // Answering an extension we do not implement is worse than refusing it: a
    // plugin will call straight through the null members it finds.
    let _ = unsafe { shim(host) };
    ptr
}

unsafe extern "C" fn request_restart(host: *const clap_host) {
    if let Some(shim) = unsafe { shim(host) } {
        shim.restart.store(true, Ordering::Release);
    }
}

unsafe extern "C" fn request_process(host: *const clap_host) {
    if let Some(shim) = unsafe { shim(host) } {
        shim.process.store(true, Ordering::Release);
    }
}

unsafe extern "C" fn request_callback(host: *const clap_host) {
    if let Some(shim) = unsafe { shim(host) } {
        shim.callback.store(true, Ordering::Release);
    }
}

// --- clap.log -------------------------------------------------------------

static HOST_LOG: clap_host_log = clap_host_log { log: Some(log_) };

unsafe extern "C" fn log_(
    _host: *const clap_host,
    severity: clap_log_severity,
    msg: *const c_char,
) {
    let text = unsafe { crate::util::from_cstr(msg) };
    match severity {
        CLAP_LOG_DEBUG => log::debug!("clap: {text}"),
        CLAP_LOG_INFO => log::info!("clap: {text}"),
        CLAP_LOG_WARNING => log::warn!("clap: {text}"),
        CLAP_LOG_ERROR | CLAP_LOG_FATAL => log::error!("clap: {text}"),
        // The two "misbehaving" levels are a plugin telling us who it blames.
        // Kept at warn either way: the user cannot act on it, and a plugin that
        // thinks the host is wrong is usually worth reading while debugging.
        CLAP_LOG_HOST_MISBEHAVING => log::warn!("clap says the host misbehaved: {text}"),
        CLAP_LOG_PLUGIN_MISBEHAVING => log::warn!("clap plugin misbehaved: {text}"),
        _ => log::info!("clap: {text}"),
    }
}

// --- clap.thread-check ----------------------------------------------------

static HOST_THREAD_CHECK: clap_host_thread_check = clap_host_thread_check {
    is_main_thread: Some(is_main_thread),
    is_audio_thread: Some(is_audio_thread),
};

unsafe extern "C" fn is_main_thread(host: *const clap_host) -> bool {
    match unsafe { shim(host) } {
        // A symbolic audio-thread call excludes the main-thread role even when
        // both roles use the same OS thread, as an offline renderer permits.
        Some(shim) => !on_audio_thread() && std::thread::current().id() == shim.main_thread,
        None => false,
    }
}

unsafe extern "C" fn is_audio_thread(_host: *const clap_host) -> bool {
    on_audio_thread()
}

// --- clap.params ----------------------------------------------------------

static HOST_PARAMS: clap_host_params = clap_host_params {
    rescan: Some(params_rescan),
    clear: Some(params_clear),
    request_flush: Some(params_request_flush),
};

unsafe extern "C" fn params_rescan(host: *const clap_host, flags: clap_param_rescan_flags) {
    let Some(shim) = (unsafe { shim(host) }) else {
        return;
    };
    shim.param_rescan.fetch_or(flags, Ordering::AcqRel);
}

unsafe extern "C" fn params_clear(
    _host: *const clap_host,
    _param_id: clap_id,
    _flags: clap_param_clear_flags,
) {
    // No-op: the host manages parameter values directly.
}

unsafe extern "C" fn params_request_flush(host: *const clap_host) {
    if let Some(shim) = unsafe { shim(host) } {
        shim.flush.store(true, Ordering::Release);
    }
}

// --- clap.latency ---------------------------------------------------------

static HOST_LATENCY: clap_host_latency = clap_host_latency {
    changed: Some(latency_changed),
};

unsafe extern "C" fn latency_changed(host: *const clap_host) {
    if let Some(shim) = unsafe { shim(host) } {
        shim.latency.store(true, Ordering::Release);
    }
}

// --- clap.state -----------------------------------------------------------

static HOST_STATE: clap_host_state = clap_host_state {
    mark_dirty: Some(mark_dirty),
};

unsafe extern "C" fn mark_dirty(host: *const clap_host) {
    if let Some(shim) = unsafe { shim(host) } {
        shim.dirty.store(true, Ordering::Release);
    }
}

// --- clap.gui -------------------------------------------------------------

static HOST_GUI: clap_host_gui = clap_host_gui {
    resize_hints_changed: Some(gui_resize_hints_changed),
    request_resize: Some(gui_request_resize),
    request_show: Some(gui_request_show),
    request_hide: Some(gui_request_hide),
    closed: Some(gui_closed),
};

unsafe extern "C" fn gui_resize_hints_changed(_host: *const clap_host) {
    // Only affects whether the user may drag the window edge, which the
    // container re-reads on the next tick anyway.
}

unsafe extern "C" fn gui_request_resize(host: *const clap_host, width: u32, height: u32) -> bool {
    let Some(shim) = (unsafe { shim(host) }) else {
        return false;
    };
    shim.gui_resize.store(
        (u64::from(width) << 32) | u64::from(height),
        Ordering::Release,
    );
    // True means "the host will honour it", which it will on the next tick.
    // Answering false here makes plugins that scale their own layout give up
    // and draw at the old size.
    true
}

unsafe extern "C" fn gui_request_show(_host: *const clap_host) -> bool {
    // The window is already open by the time a plugin can ask; a plugin that
    // wants to open its editor unprompted is asking the user's question for
    // them.
    false
}

unsafe extern "C" fn gui_request_hide(_host: *const clap_host) -> bool {
    false
}

unsafe extern "C" fn gui_closed(host: *const clap_host, was_destroyed: bool) {
    if let Some(shim) = unsafe { shim(host) } {
        let reason = if was_destroyed {
            GUI_DESTROYED
        } else {
            GUI_CLOSED
        };
        shim.gui_closed.fetch_max(reason, Ordering::Release);
    }
}

/// Extensions that exist on one platform and have no meaning on the others.
#[cfg(all(unix, not(target_os = "macos")))]
fn platform_extension(id: &CStr) -> Option<*const c_void> {
    (id == CLAP_EXT_POSIX_FD_SUPPORT).then(|| (&raw const HOST_POSIX_FD_SUPPORT).cast())
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
fn platform_extension(_id: &CStr) -> Option<*const c_void> {
    None
}

// --- clap.posix-fd-support ------------------------------------------------

/// Watching a plugin's file descriptors, which on Linux is how it draws.
///
/// A plugin's toolkit has an X connection of its own and no event loop to wait
/// on it with: the host owns the loop. So it hands the host the descriptor and
/// is called back when there is something to read. Without this a plugin that
/// does not also run a timer never repaints.
///
/// Offered on Linux only. The other platforms deliver a plugin's events through
/// its own window and have nothing to ask for here.
#[cfg(all(unix, not(target_os = "macos")))]
static HOST_POSIX_FD_SUPPORT: clap_host_posix_fd_support = clap_host_posix_fd_support {
    register_fd: Some(register_fd),
    modify_fd: Some(modify_fd),
    unregister_fd: Some(unregister_fd),
};

#[cfg(all(unix, not(target_os = "macos")))]
unsafe extern "C" fn register_fd(
    host: *const clap_host,
    fd: i32,
    flags: clap_posix_fd_flags,
) -> bool {
    match unsafe { shim(host) } {
        Some(shim) => shim.fds.watch((), fd, interest(flags)),
        None => false,
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
unsafe extern "C" fn modify_fd(
    host: *const clap_host,
    fd: i32,
    flags: clap_posix_fd_flags,
) -> bool {
    match unsafe { shim(host) } {
        Some(shim) => shim.fds.modify(fd, interest(flags)),
        None => false,
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
unsafe extern "C" fn unregister_fd(host: *const clap_host, fd: i32) -> bool {
    match unsafe { shim(host) } {
        Some(shim) => shim.fds.forget(fd),
        None => false,
    }
}

// --- clap.timer-support ---------------------------------------------------

static HOST_TIMER_SUPPORT: clap_host_timer_support = clap_host_timer_support {
    register_timer: Some(register_timer),
    unregister_timer: Some(unregister_timer),
};

unsafe extern "C" fn register_timer(
    host: *const clap_host,
    period_ms: u32,
    timer_id: *mut clap_id,
) -> bool {
    if timer_id.is_null() {
        return false;
    }
    unsafe { *timer_id = CLAP_INVALID_ID };
    let Some(shim) = (unsafe { shim(host) }) else {
        return false;
    };
    let id = shim.next_timer.fetch_add(1, Ordering::Relaxed);
    if id == CLAP_INVALID_ID {
        return false;
    }
    if !shim
        .timers
        .arm(id, Duration::from_millis(u64::from(period_ms)))
    {
        return false;
    }
    unsafe { *timer_id = id };
    true
}

unsafe extern "C" fn unregister_timer(host: *const clap_host, timer_id: clap_id) -> bool {
    match unsafe { shim(host) } {
        Some(shim) => shim.timers.disarm(timer_id),
        None => false,
    }
}

// --- clap.audio-ports -----------------------------------------------------

static HOST_AUDIO_PORTS: clap_host_audio_ports = clap_host_audio_ports {
    is_rescan_flag_supported: Some(audio_ports_flag_supported),
    rescan: Some(audio_ports_rescan),
};

unsafe extern "C" fn audio_ports_flag_supported(_host: *const clap_host, _flag: u32) -> bool {
    // Names can be refreshed in place. A layout change waits for deactivation.
    true
}

unsafe extern "C" fn audio_ports_rescan(host: *const clap_host, flags: u32) {
    if let Some(shim) = unsafe { shim(host) } {
        shim.audio_ports.fetch_or(flags, Ordering::Release);
    }
}

// --- clap.note-ports ------------------------------------------------------

static HOST_NOTE_PORTS: clap_host_note_ports = clap_host_note_ports {
    supported_dialects: Some(note_supported_dialects),
    rescan: Some(note_ports_rescan),
};

unsafe extern "C" fn note_supported_dialects(_host: *const clap_host) -> clap_note_dialect {
    // Both CLAP note dialect (with note IDs) and raw MIDI dialect are supported.
    CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI
}

unsafe extern "C" fn note_ports_rescan(host: *const clap_host, flags: u32) {
    if let Some(shim) = unsafe { shim(host) } {
        shim.note_ports.fetch_or(flags, Ordering::Release);
    }
}

// --- clap.voice-info ------------------------------------------------------

static HOST_VOICE_INFO: clap_host_voice_info = clap_host_voice_info {
    changed: Some(voice_info_changed),
};

unsafe extern "C" fn voice_info_changed(host: *const clap_host) {
    if let Some(shim) = unsafe { shim(host) } {
        // Re-read on the next tick rather than here: the plugin may call this
        // from anywhere, and asking it a question back inside its own callback
        // is the shape of every reentrancy bug in this crate.
        shim.voice_info.store(true, Ordering::Release);
    }
}

// --- clap.tail ------------------------------------------------------------

static HOST_TAIL: clap_host_tail = clap_host_tail {
    changed: Some(tail_changed),
};

unsafe extern "C" fn tail_changed(_host: *const clap_host) {
    // The graph never trims a tail: a plugin node runs whenever the program
    // reaches it, so the length of its ring-out changes nothing the host has to
    // recompute.
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Non-parameter edits are coalesced per instance until the owner drains them.
    #[test]
    fn state_extension_records_one_pending_change() {
        struct Host;
        impl HostContext for Host {
            fn host_name(&self) -> &str {
                "test"
            }
            fn request_restart(&self, _: plugin_host_api::RestartReason) {}
        }

        let host = HostShim::new(Arc::new(Host));
        assert!(!host.take_requests().dirty);
        unsafe {
            let state =
                get_extension(host.raw(), CLAP_EXT_STATE.as_ptr()).cast::<clap_host_state>();
            let notify = state.as_ref().unwrap().mark_dirty.unwrap();
            notify(host.raw());
            notify(host.raw());
        }
        assert!(host.take_requests().dirty);
        assert!(!host.take_requests().dirty);
    }
}
