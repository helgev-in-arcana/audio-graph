//! A deterministic CLAP test plugin implementation for integration testing `clap-host`.
//!
//! Exposes standard CLAP entry points and extensions (parameters, audio/note ports,
//! state save/restore, voice info, render mode, latency, and GUI) with predictable
//! numeric behavior to allow exact assertions in test fixtures:
//!
//! * `out = in * gain + offset`
//! * Sidechain input is added with a fixed gain factor ([`SIDECHAIN_GAIN`])
//! * Note-on events add a constant level ([`NOTE_LEVEL`])
//! * Auxiliary output carries scaled output ([`AUX_OUTPUT_GAIN`])
//! * Latency is configurable via parameter
//! * State serializes all parameter values into a binary blob

#![allow(clippy::missing_safety_doc)]

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::entry::clap_plugin_entry;
use clap_sys::events::{
    CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_NOTE_CHOKE, CLAP_EVENT_NOTE_OFF, CLAP_EVENT_NOTE_ON,
    CLAP_EVENT_PARAM_VALUE, clap_event_note, clap_event_param_value, clap_input_events,
    clap_output_events,
};
use clap_sys::ext::audio_ports::clap_host_audio_ports;
use clap_sys::ext::audio_ports::{
    CLAP_AUDIO_PORT_IS_MAIN, CLAP_EXT_AUDIO_PORTS, clap_audio_port_info, clap_plugin_audio_ports,
};
use clap_sys::ext::audio_ports_activation::{
    CLAP_EXT_AUDIO_PORTS_ACTIVATION, clap_plugin_audio_ports_activation,
};
use clap_sys::ext::gui::CLAP_EXT_GUI;
use clap_sys::ext::latency::{CLAP_EXT_LATENCY, clap_host_latency, clap_plugin_latency};
use clap_sys::ext::note_ports::clap_host_note_ports;
use clap_sys::ext::note_ports::{
    CLAP_EXT_NOTE_PORTS, CLAP_NOTE_DIALECT_CLAP, CLAP_NOTE_DIALECT_MIDI, clap_note_port_info,
    clap_plugin_note_ports,
};
use clap_sys::ext::params::{
    CLAP_EXT_PARAMS, CLAP_PARAM_IS_AUTOMATABLE, CLAP_PARAM_IS_MODULATABLE,
    CLAP_PARAM_IS_MODULATABLE_PER_NOTE_ID, CLAP_PARAM_IS_STEPPED, clap_param_info,
    clap_plugin_params,
};
use clap_sys::ext::render::{
    CLAP_EXT_RENDER, CLAP_RENDER_OFFLINE, CLAP_RENDER_REALTIME, clap_plugin_render,
    clap_plugin_render_mode,
};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_plugin_state};
use clap_sys::ext::voice_info::{
    CLAP_EXT_VOICE_INFO, CLAP_VOICE_INFO_SUPPORTS_OVERLAPPING_NOTES, clap_plugin_voice_info,
    clap_voice_info,
};
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::id::clap_id;
use clap_sys::plugin::{clap_plugin, clap_plugin_descriptor};
use clap_sys::process::{CLAP_PROCESS_CONTINUE, CLAP_PROCESS_ERROR, clap_process};
use clap_sys::stream::{clap_istream, clap_ostream};
use clap_sys::string_sizes::{CLAP_NAME_SIZE, CLAP_PATH_SIZE};
use clap_sys::version::CLAP_VERSION;

/// The identity a host records when it binds to this plugin.
pub const PLUGIN_ID: &CStr = c"dev.audio-graph.clap-test-plugin";

/// Parameter ids, which a test asserts against by number.
pub const PARAM_GAIN: clap_id = 0;
pub const PARAM_OFFSET: clap_id = 1;
pub const PARAM_MODE: clap_id = 2;
pub const PARAM_LATENCY: clap_id = 3;
/// Read-only, and the only way a test can see what the host switched off.
///
/// A bitmask of the ports still active: bit `i` is input port `i`, bit `8 + i`
/// is output port `i`. There is no other route — the host side of
/// `clap.audio-ports-activation` is a pure command, with nothing to read back.
pub const PARAM_ACTIVE_PORTS: clap_id = 4;
/// Write-only, and the only way a test can make the plugin call the host.
///
/// Tests use the values in [`ask`] to trigger host requests through the
/// same parameter path as a plugin edit.
pub const PARAM_ASK: clap_id = 5;
/// Read-only, and the only way a test can see which render mode the host
/// asked for.
///
/// 0 while nobody has said (which is also what CLAP's realtime mode is worth),
/// 1 once the host has switched this instance to offline. Like
/// [`PARAM_ACTIVE_PORTS`], `clap.render` is a pure command with nothing to
/// read back, so the fixture reports it as a parameter or not at all.
pub const PARAM_RENDER_MODE: clap_id = 6;
/// Read-only, and the only way a test can see that the host is watching the
/// descriptor the plugin gave it.
///
/// Counts the `on_fd` calls this instance has had. Linux only: elsewhere the
/// fixture registers nothing and this stays at zero, which is the honest answer
/// on a platform where `clap.posix-fd-support` does not exist.
pub const PARAM_FD_CALLS: clap_id = 7;
pub const PARAM_COUNT: u32 = 8;

/// Values for [`PARAM_ASK`].
pub mod ask {
    pub const NOTHING: f64 = 0.0;
    pub const RESTART: f64 = 1.0;
    pub const AUDIO_PORTS_RESCAN: f64 = 2.0;
    pub const NOTE_PORTS_RESCAN: f64 = 3.0;
    /// Say that the number [`PARAM_LATENCY`][super::PARAM_LATENCY] reports has
    /// moved. Set that one first, or the host is being told to re-read a value
    /// that has not changed and will rightly do nothing with it.
    pub const LATENCY_CHANGED: f64 = 4.0;
    /// Emit more events than the host's native output scratch can hold (2048).
    pub const OUTPUT_BURST: f64 = 5.0;
    pub const RESTART_ON_CALLBACK: f64 = 6.0;
    pub const CHANGE_LAYOUT: f64 = 7.0;
    pub const RENAME: f64 = 8.0;
    pub const FAIL_METADATA: f64 = 9.0;
    pub const REQUEUE_METADATA: f64 = 10.0;
    pub const PROCESS_ERROR: f64 = 11.0;
    pub const REQUEST_FLUSH: f64 = 12.0;
    pub const FAIL_SAVE: f64 = 13.0;
    pub const REPORT_TRANSPORT: f64 = 14.0;
}

const OVERSIZED_MODE: f64 = 3.0;

/// Bit positions in [`PARAM_ACTIVE_PORTS`].
pub const OUTPUT_PORT_BIT: u32 = 8;

/// How much of the sidechain input is mixed into the output.
///
/// Non-zero and not 1.0, so a test can tell "the sidechain was silent" apart
/// from both "it was not connected at all" and "it was copied verbatim".
pub const SIDECHAIN_GAIN: f32 = 0.5;

/// What one held note adds to every output sample.
pub const NOTE_LEVEL: f32 = 0.25;

/// Output scaling factor applied to the secondary (auxiliary) output bus.
///
/// This value (-0.75) is negative and not a power of two, so a host that read
/// the wrong bus cannot land on this value by accident.
pub const AUX_OUTPUT_GAIN: f32 = -0.75;

/// Counts live instances, so a test can prove `destroy` actually runs.
static LIVE_INSTANCES: AtomicU32 = AtomicU32::new(0);

/// How many instances of this plugin currently exist in the process.
pub fn live_instances() -> u32 {
    LIVE_INSTANCES.load(Ordering::Acquire)
}

struct Params {
    gain: f64,
    offset: f64,
    mode: f64,
    latency: f64,
    /// Cleared as soon as it is acted on; see [`PARAM_ASK`].
    ask: f64,
}

impl Default for Params {
    fn default() -> Params {
        Params {
            gain: 1.0,
            offset: 0.0,
            mode: 0.0,
            ask: ask::NOTHING,
            latency: 0.0,
        }
    }
}

impl Params {
    fn get(&self, id: clap_id) -> Option<f64> {
        Some(match id {
            PARAM_GAIN => self.gain,
            PARAM_OFFSET => self.offset,
            PARAM_MODE => self.mode,
            PARAM_LATENCY => self.latency,
            PARAM_ASK => self.ask,
            _ => return None,
        })
    }

    fn set(&mut self, id: clap_id, value: f64) {
        match id {
            PARAM_GAIN => self.gain = value.clamp(0.0, 4.0),
            PARAM_OFFSET => self.offset = value.clamp(-1.0, 1.0),
            PARAM_MODE => self.mode = value.clamp(0.0, 2.0).round(),
            PARAM_LATENCY => self.latency = value.clamp(0.0, 512.0).round(),
            PARAM_ASK => self.ask = value.clamp(0.0, ask::REPORT_TRANSPORT).round(),
            _ => {}
        }
    }
}

mod gui;

pub(crate) struct Instance {
    wide_metadata: bool,
    renamed: bool,
    pending_metadata: bool,
    metadata_read: u8,
    pending_gui: bool,
    fail_save: bool,
    /// The struct handed to the host. First field so the pointer the host holds
    /// is also the pointer to this allocation, which `from_host` relies on.
    raw: clap_plugin,
    params: Params,
    /// Notes currently held, by key. Bounded by the array, which is all a
    /// fixture needs.
    held: [[Option<(i16, i32)>; 128]; 2],
    choked: Vec<clap_event_note>,
    /// Kept so the fixture can call back, which is the only way to exercise
    /// the host's side of `request_restart` and the rescan notifications.
    host: *const clap_host_ptr,
    active: bool,
    processing: bool,
    initialised: bool,
    /// The least `steady_time` the next `process` may carry within this
    /// activation. CLAP requires the counter to advance by at least the
    /// frames just processed, so a call below this is refused as an error.
    steady_floor: i64,
    /// Which ports the host left switched on. Every port starts active, which
    /// is what CLAP says a fresh instance looks like.
    active_ports: u32,
    /// The last mode the host set through `clap.render`; see
    /// [`PARAM_RENDER_MODE`]. Realtime is the value a fresh instance has,
    /// which is what CLAP says too.
    render_mode: i32,
    /// The host's answers to the descriptor the fixture registered; see
    /// [`PARAM_FD_CALLS`].
    fd_calls: u32,
    /// The descriptor itself; see [`fd`].
    fd: fd::Pipe,
    /// GUI state for the plugin instance. Declared last so it drops last, which is the wrong
    /// order on purpose — it verifies the host calls `gui.destroy` first. Cleaning it up
    /// automatically would hide lifecycle bugs.
    gui: gui::Gui,
}

impl Instance {
    /// # Safety
    /// `plugin` must be a pointer this plugin handed out and still owns.
    pub(crate) unsafe fn from_host<'a>(plugin: *const clap_plugin) -> Option<&'a mut Instance> {
        if plugin.is_null() {
            return None;
        }
        let data = unsafe { (*plugin).plugin_data };
        (!data.is_null()).then(|| unsafe { &mut *data.cast::<Instance>() })
    }
}

// --- descriptor -----------------------------------------------------------

/// Lets a table of raw pointers live in a `static`.
///
/// Every pointer here is to a string literal with `'static` lifetime, so
/// sharing it across threads is sound; Rust just has no way to see that.
#[repr(transparent)]
struct SyncArray<T>(T);

// SAFETY: the contents are immutable and point only at `'static` data.
unsafe impl<T> Sync for SyncArray<T> {}

static FEATURES: SyncArray<[*const c_char; 4]> = SyncArray([
    c"audio-effect".as_ptr(),
    c"stereo".as_ptr(),
    c"utility".as_ptr(),
    std::ptr::null(),
]);

static DESCRIPTOR: clap_plugin_descriptor = clap_plugin_descriptor {
    clap_version: CLAP_VERSION,
    id: PLUGIN_ID.as_ptr(),
    name: c"audio-graph CLAP test plugin".as_ptr(),
    vendor: c"audio-graph".as_ptr(),
    url: c"https://example.invalid/".as_ptr(),
    manual_url: c"".as_ptr(),
    support_url: c"".as_ptr(),
    version: c"1.0.0".as_ptr(),
    description: c"Deterministic gain/offset used to test the CLAP host backend".as_ptr(),
    features: FEATURES.0.as_ptr(),
};

// --- entry point ----------------------------------------------------------

/// The symbol a CLAP host looks for.
///
/// `no_mangle` and the exact name are the whole ABI contract.
#[unsafe(no_mangle)]
pub static clap_entry: clap_plugin_entry = clap_plugin_entry {
    clap_version: CLAP_VERSION,
    init: Some(entry_init),
    deinit: Some(entry_deinit),
    get_factory: Some(entry_get_factory),
};

/// Counts `init`/`deinit` invocations to verify balanced lifecycle initialization.
static ENTRY_DEPTH: AtomicU32 = AtomicU32::new(0);
static MIDI_PORT: AtomicU32 = AtomicU32::new(u32::MAX);
static SECOND_NATIVE_INPUT: AtomicBool = AtomicBool::new(false);
static OVERSIZED_AT_LOAD: AtomicBool = AtomicBool::new(false);
static OVERSIZED_ON_RESCAN: AtomicBool = AtomicBool::new(false);
static SINGLE_INPUT_UNTIL_RESCAN: AtomicBool = AtomicBool::new(false);
static REJECT_ACTIVATION: AtomicBool = AtomicBool::new(false);

/// How many times `clap_entry.init` has been called without a matching
/// `deinit`.
pub fn entry_depth() -> u32 {
    ENTRY_DEPTH.load(Ordering::Acquire)
}

unsafe extern "C" fn entry_init(path: *const c_char) -> bool {
    // Each test loads its own module copy, so layout faults stay local to that native module.
    let name = if path.is_null() {
        &[][..]
    } else {
        unsafe { CStr::from_ptr(path) }.to_bytes()
    };
    let midi_port = if name.ends_with(b".midi-only.clap") {
        0
    } else if name.ends_with(b".midi-input.clap") {
        1
    } else {
        u32::MAX
    };
    MIDI_PORT.store(midi_port, Ordering::Release);
    SECOND_NATIVE_INPUT.store(name.ends_with(b".two-notes.clap"), Ordering::Release);
    OVERSIZED_AT_LOAD.store(name.ends_with(b".oversized-layout.clap"), Ordering::Release);
    OVERSIZED_ON_RESCAN.store(name.ends_with(b".oversized-rescan.clap"), Ordering::Release);
    SINGLE_INPUT_UNTIL_RESCAN.store(name.ends_with(b".one-input.clap"), Ordering::Release);
    REJECT_ACTIVATION.store(
        name.ends_with(b".reject-activation.clap"),
        Ordering::Release,
    );
    ENTRY_DEPTH.fetch_add(1, Ordering::AcqRel);
    true
}

unsafe extern "C" fn entry_deinit() {
    ENTRY_DEPTH.fetch_sub(1, Ordering::AcqRel);
}

unsafe extern "C" fn entry_get_factory(id: *const c_char) -> *const c_void {
    if id.is_null() {
        return std::ptr::null();
    }
    if unsafe { CStr::from_ptr(id) } == CLAP_PLUGIN_FACTORY_ID {
        return (&raw const FACTORY).cast();
    }
    std::ptr::null()
}

static FACTORY: clap_plugin_factory = clap_plugin_factory {
    get_plugin_count: Some(factory_count),
    get_plugin_descriptor: Some(factory_descriptor),
    create_plugin: Some(factory_create),
};

unsafe extern "C" fn factory_count(_factory: *const clap_plugin_factory) -> u32 {
    1
}

unsafe extern "C" fn factory_descriptor(
    _factory: *const clap_plugin_factory,
    index: u32,
) -> *const clap_plugin_descriptor {
    if index == 0 {
        &raw const DESCRIPTOR
    } else {
        std::ptr::null()
    }
}

unsafe extern "C" fn factory_create(
    _factory: *const clap_plugin_factory,
    host: *const clap_host_ptr,
    id: *const c_char,
) -> *const clap_plugin {
    if id.is_null() || unsafe { CStr::from_ptr(id) } != PLUGIN_ID {
        return std::ptr::null();
    }

    let mut instance = Box::new(Instance {
        raw: clap_plugin {
            desc: &raw const DESCRIPTOR,
            plugin_data: std::ptr::null_mut(),
            init: Some(plugin_init),
            destroy: Some(plugin_destroy),
            activate: Some(plugin_activate),
            deactivate: Some(plugin_deactivate),
            start_processing: Some(plugin_start_processing),
            stop_processing: Some(plugin_stop_processing),
            reset: Some(plugin_reset),
            process: Some(plugin_process),
            get_extension: Some(plugin_get_extension),
            on_main_thread: Some(plugin_on_main_thread),
        },
        wide_metadata: false,
        renamed: false,
        pending_metadata: false,
        metadata_read: 0,
        pending_gui: false,
        fail_save: false,
        params: Params {
            mode: if OVERSIZED_AT_LOAD.load(Ordering::Acquire) {
                OVERSIZED_MODE
            } else {
                0.0
            },
            ..Params::default()
        },
        held: [[None; 128]; 2],
        choked: Vec::with_capacity(256),
        host,
        active: false,
        processing: false,
        initialised: false,
        steady_floor: 0,
        // CLAP says every port starts active.
        active_ports: u32::MAX,
        render_mode: CLAP_RENDER_REALTIME,
        fd_calls: 0,
        fd: fd::Pipe::default(),
        gui: gui::Gui::default(),
    });
    // Only once the box has its final address.
    instance.raw.plugin_data = (&raw mut *instance).cast::<c_void>();
    LIVE_INSTANCES.fetch_add(1, Ordering::AcqRel);
    &raw const Box::leak(instance).raw
}

use clap_sys::host::clap_host as clap_host_ptr;

// --- plugin ---------------------------------------------------------------

unsafe extern "C" fn plugin_init(plugin: *const clap_plugin) -> bool {
    match unsafe { Instance::from_host(plugin) } {
        Some(instance) => {
            instance.initialised = true;
            // At init rather than with the GUI: a test should not have to open
            // a window to find out whether the host polls.
            let host = instance.host;
            instance.fd.open(plugin, host);
            true
        }
        None => false,
    }
}

unsafe extern "C" fn plugin_destroy(plugin: *const clap_plugin) {
    let Some(instance) = (unsafe { Instance::from_host(plugin) }) else {
        return;
    };
    // Before the allocation goes: a descriptor the host is still watching would
    // be polled against a plugin that no longer exists.
    let host = instance.host;
    instance.fd.close(host);
    let owned = unsafe { Box::from_raw((&raw mut *instance).cast::<Instance>()) };
    drop(owned);
    LIVE_INSTANCES.fetch_sub(1, Ordering::AcqRel);
}

unsafe extern "C" fn plugin_activate(
    plugin: *const clap_plugin,
    sample_rate: f64,
    _min_frames: u32,
    _max_frames: u32,
) -> bool {
    let Some(instance) = (unsafe { Instance::from_host(plugin) }) else {
        return false;
    };
    // A child can reject activation after its ports have passed discovery.
    if sample_rate <= 0.0 || !instance.initialised || REJECT_ACTIVATION.load(Ordering::Acquire) {
        return false;
    }
    instance.active = true;
    instance.steady_floor = 0;
    if instance.params.latency != 0.0 {
        unsafe { instance.notify_latency() };
    }
    true
}

unsafe extern "C" fn plugin_deactivate(plugin: *const clap_plugin) {
    if let Some(instance) = unsafe { Instance::from_host(plugin) } {
        instance.active = false;
        instance.held.fill([None; 128]);
        instance.choked.clear();
        if instance.pending_metadata {
            instance.pending_metadata = false;
            instance.wide_metadata = !instance.wide_metadata;
            unsafe { instance.metadata_changed(true) };
        }
    }
}

unsafe extern "C" fn plugin_start_processing(plugin: *const clap_plugin) -> bool {
    match unsafe { Instance::from_host(plugin) } {
        Some(instance) if instance.active => {
            instance.processing = true;
            true
        }
        _ => false,
    }
}

unsafe extern "C" fn plugin_stop_processing(plugin: *const clap_plugin) {
    if let Some(instance) = unsafe { Instance::from_host(plugin) } {
        instance.processing = false;
    }
}

unsafe extern "C" fn plugin_reset(plugin: *const clap_plugin) {
    if let Some(instance) = unsafe { Instance::from_host(plugin) } {
        instance.held = [[None; 128]; 2];
        instance.choked.clear();
    }
}

unsafe extern "C" fn plugin_on_main_thread(plugin: *const clap_plugin) {
    if let Some(instance) = unsafe { Instance::from_host(plugin) } {
        unsafe { instance.answer_ask() };
    }
}

unsafe extern "C" fn plugin_process(
    plugin: *const clap_plugin,
    process: *const clap_process,
) -> i32 {
    let Some(instance) = (unsafe { Instance::from_host(plugin) }) else {
        return CLAP_PROCESS_ERROR;
    };
    if process.is_null() || !instance.processing {
        return CLAP_PROCESS_ERROR;
    }
    let data = unsafe { &*process };
    // -1 is how a host says it keeps no counter.
    if data.steady_time >= 0 {
        if data.steady_time < instance.steady_floor {
            return CLAP_PROCESS_ERROR;
        }
        instance.steady_floor = data.steady_time + i64::from(data.frames_count);
    }
    unsafe { instance.emit_gui(data.out_events) };

    // Events first, at offset 0 only: a fixture that honoured sample offsets
    // would be testing its own scheduler rather than the host's translation.
    // End choked voices one block later to distinguish the request from its acknowledgement.
    if !data.out_events.is_null()
        && let Some(push) = unsafe { (*data.out_events).try_push }
    {
        for note in instance.choked.drain(..) {
            unsafe { push(data.out_events, &note.header) };
        }
    }
    unsafe { apply_events(instance, data.in_events, data.out_events) };
    let report_transport = instance.params.ask == ask::REPORT_TRANSPORT;
    if report_transport {
        instance.params.ask = ask::NOTHING;
    }
    if instance.params.ask == ask::PROCESS_ERROR {
        instance.params.ask = ask::NOTHING;
        return CLAP_PROCESS_ERROR;
    }
    if instance.params.ask == ask::RESTART {
        instance.params.ask = ask::NOTHING;
        if let Some(request) = unsafe { (*instance.host).request_restart } {
            unsafe { request(instance.host) };
        }
    }
    if instance.params.ask == ask::CHANGE_LAYOUT {
        instance.params.ask = ask::NOTHING;
        instance.pending_metadata = true;
        if let Some(request) = unsafe { (*instance.host).request_restart } {
            unsafe { request(instance.host) };
        }
    } else if (instance.params.ask == ask::LATENCY_CHANGED || instance.params.ask >= ask::RENAME)
        && let Some(request) = unsafe { (*instance.host).request_callback }
    {
        unsafe { request(instance.host) };
    }

    if instance.params.ask == ask::OUTPUT_BURST && !data.out_events.is_null() {
        instance.params.ask = ask::NOTHING;
        if let Some(push) = unsafe { (*data.out_events).try_push } {
            let event = clap_event_param_value {
                header: clap_sys::events::clap_event_header {
                    size: size_of::<clap_event_param_value>() as u32,
                    time: 0,
                    space_id: CLAP_CORE_EVENT_SPACE_ID,
                    type_: CLAP_EVENT_PARAM_VALUE,
                    flags: 0,
                },
                param_id: PARAM_GAIN,
                cookie: std::ptr::null_mut(),
                note_id: -1,
                port_index: -1,
                channel: -1,
                key: -1,
                value: instance.params.gain,
            };
            for _ in 0..2049 {
                unsafe { push(data.out_events, &event.header) };
            }
        }
    }

    let frames = data.frames_count as usize;
    let note_sum = instance.held.iter().flatten().flatten().count() as f32 * NOTE_LEVEL;
    let gain = instance.params.gain as f32;
    let offset = instance.params.offset as f32;

    if data.audio_outputs_count == 0 || data.audio_outputs.is_null() {
        return CLAP_PROCESS_ERROR;
    }
    let out = unsafe { &*data.audio_outputs };
    let aux_out = unsafe { bus(data.audio_outputs, data.audio_outputs_count, 1) };
    let main_in = unsafe { bus(data.audio_inputs, data.audio_inputs_count, 0) };
    let side_in = unsafe { bus(data.audio_inputs, data.audio_inputs_count, 1) };

    for channel in 0..out.channel_count as usize {
        let dst = unsafe { *out.data32.add(channel) };
        if dst.is_null() {
            return CLAP_PROCESS_ERROR;
        }
        let src = unsafe { channel_ptr(main_in, channel) };
        let side = unsafe { channel_ptr(side_in, channel) };
        for frame in 0..frames {
            let dry = src.map_or(0.0, |p| unsafe { *p.add(frame) });
            let sc = side.map_or(0.0, |p| unsafe { *p.add(frame) });
            unsafe { *dst.add(frame) = dry * gain + offset + sc * SIDECHAIN_GAIN + note_sum };
        }

        // The second bus, written whether or not anybody asked for it: a host
        // that binds it to the wrong memory should be caught by the memory it
        // corrupts, not spared because the fixture was tactful.
        let Some(aux) = aux_out else { continue };
        if channel >= aux.channel_count as usize || aux.data32.is_null() {
            continue;
        }
        let aux_dst = unsafe { *aux.data32.add(channel) };
        if aux_dst.is_null() {
            return CLAP_PROCESS_ERROR;
        }
        for frame in 0..frames {
            unsafe { *aux_dst.add(frame) = *dst.add(frame) * AUX_OUTPUT_GAIN };
        }
    }

    if report_transport && frames >= 3 && !data.transport.is_null() {
        let transport = unsafe { &*data.transport };
        for (index, value) in [
            transport.song_pos_seconds,
            transport.song_pos_beats,
            transport.bar_start,
        ]
        .into_iter()
        .enumerate()
        {
            unsafe { *(*out.data32).add(index) = (value as f64 / 2147483648.0) as f32 };
        }
    }
    CLAP_PROCESS_CONTINUE
}

/// # Safety
/// `buses` must be null or an array of at least `count` entries.
unsafe fn bus<'a>(
    buses: *const clap_audio_buffer,
    count: u32,
    index: u32,
) -> Option<&'a clap_audio_buffer> {
    (!buses.is_null() && index < count).then(|| unsafe { &*buses.add(index as usize) })
}

/// # Safety
/// `bus` must be a live descriptor whose `data32` has `channel_count` entries.
unsafe fn channel_ptr(bus: Option<&clap_audio_buffer>, channel: usize) -> Option<*const f32> {
    let bus = bus?;
    if bus.data32.is_null() || channel >= bus.channel_count as usize {
        return None;
    }
    let p = unsafe { *bus.data32.add(channel) };
    (!p.is_null()).then_some(p as *const f32)
}

/// # Safety
/// `events` must be null or a live input event list.
unsafe fn apply_events(
    instance: &mut Instance,
    events: *const clap_input_events,
    output: *const clap_output_events,
) {
    if events.is_null() {
        return;
    }
    let (Some(size), Some(get)) = (unsafe { ((*events).size, (*events).get) }) else {
        return;
    };
    for index in 0..unsafe { size(events) } {
        let header = unsafe { get(events, index) };
        if header.is_null() {
            continue;
        }
        let h = unsafe { *header };
        if h.space_id != CLAP_CORE_EVENT_SPACE_ID {
            continue;
        }
        match h.type_ {
            CLAP_EVENT_PARAM_VALUE => {
                let e = unsafe { *header.cast::<clap_event_param_value>() };
                instance.params.set(e.param_id, e.value);
            }
            clap_sys::events::CLAP_EVENT_MIDI => {
                let e = unsafe { *header.cast::<clap_sys::events::clap_event_midi>() };
                let [status, key, velocity] = e.data;
                if u32::from(e.port_index) == MIDI_PORT.load(Ordering::Acquire)
                    && let Some(held) = instance
                        .held
                        .get_mut(usize::from(e.port_index))
                        .and_then(|keys| keys.get_mut(usize::from(key)))
                {
                    match status & 0xf0 {
                        0x90 => *held = (velocity != 0).then_some((i16::from(status & 15), -1)),
                        0x80 => *held = None,
                        _ => {}
                    }
                }
            }
            CLAP_EVENT_NOTE_ON => {
                let e = unsafe { *header.cast::<clap_event_note>() };
                if (e.port_index != 0
                    && !(e.port_index == 1 && SECOND_NATIVE_INPUT.load(Ordering::Acquire)))
                    || MIDI_PORT.load(Ordering::Acquire) == 0
                {
                    continue;
                }
                if let Some(slot) = usize::try_from(e.key)
                    .ok()
                    .and_then(|k| instance.held.get_mut(e.port_index as usize)?.get_mut(k))
                {
                    *slot = Some((e.channel, e.note_id));
                }
            }
            CLAP_EVENT_NOTE_CHOKE => {
                let e = unsafe { *header.cast::<clap_event_note>() };
                if let Some(keys) = instance.held.get_mut(e.port_index as usize) {
                    for (key, held) in keys.iter_mut().enumerate() {
                        if let Some((channel, note_id)) = held.take()
                            && instance.choked.len() < instance.choked.capacity()
                        {
                            let mut end = e;
                            end.header.type_ = clap_sys::events::CLAP_EVENT_NOTE_END;
                            end.header.time = 0;
                            end.channel = channel;
                            end.key = key as i16;
                            end.note_id = note_id;
                            instance.choked.push(end);
                        }
                    }
                }
            }
            CLAP_EVENT_NOTE_OFF => {
                let mut e = unsafe { *header.cast::<clap_event_note>() };
                if let Some(slot) = usize::try_from(e.key)
                    .ok()
                    .and_then(|k| instance.held.get_mut(e.port_index as usize)?.get_mut(k))
                {
                    *slot = None;
                }
                if !output.is_null()
                    && let Some(push) = unsafe { (*output).try_push }
                {
                    e.header.type_ = clap_sys::events::CLAP_EVENT_NOTE_END;
                    unsafe { push(output, &e.header) };
                }
            }
            _ => {}
        }
    }
}

unsafe extern "C" fn plugin_get_extension(
    _plugin: *const clap_plugin,
    id: *const c_char,
) -> *const c_void {
    if id.is_null() {
        return std::ptr::null();
    }
    let id = unsafe { CStr::from_ptr(id) };
    if id == CLAP_EXT_PARAMS {
        (&raw const EXT_PARAMS).cast()
    } else if id == CLAP_EXT_AUDIO_PORTS {
        (&raw const EXT_AUDIO_PORTS).cast()
    } else if id == CLAP_EXT_NOTE_PORTS {
        (&raw const EXT_NOTE_PORTS).cast()
    } else if id == CLAP_EXT_STATE {
        (&raw const EXT_STATE).cast()
    } else if id == CLAP_EXT_LATENCY {
        (&raw const EXT_LATENCY).cast()
    } else if id == CLAP_EXT_GUI {
        (&raw const gui::EXT_GUI).cast()
    } else if id == CLAP_EXT_AUDIO_PORTS_ACTIVATION {
        (&raw const EXT_PORTS_ACTIVATION).cast()
    } else if id == CLAP_EXT_RENDER {
        (&raw const EXT_RENDER).cast()
    } else if id == CLAP_EXT_VOICE_INFO {
        (&raw const EXT_VOICE_INFO).cast()
    } else if let Some(ptr) = fd::extension(id) {
        ptr
    } else {
        std::ptr::null()
    }
}

/// The fixture's side of `clap.posix-fd-support`.
///
/// A Linux plugin's toolkit waits on descriptors it cannot poll itself, and the
/// host promising to poll them is the only thing that makes an editor repaint.
/// The fixture stands in for that toolkit with a pipe: it registers the read
/// end, writes a byte, and counts the answers in [`PARAM_FD_CALLS`]. Nothing
/// else in this crate can tell whether the host is really watching.
#[cfg(all(unix, not(target_os = "macos")))]
mod fd {
    use std::ffi::{CStr, c_void};

    use clap_sys::ext::posix_fd_support::{
        CLAP_EXT_POSIX_FD_SUPPORT, CLAP_POSIX_FD_READ, clap_host_posix_fd_support,
        clap_plugin_posix_fd_support, clap_posix_fd_flags,
    };
    use clap_sys::host::clap_host as clap_host_ptr;
    use clap_sys::plugin::clap_plugin;

    use crate::Instance;

    static EXT: clap_plugin_posix_fd_support = clap_plugin_posix_fd_support { on_fd: Some(on_fd) };

    pub(crate) fn extension(id: &CStr) -> Option<*const c_void> {
        (id == CLAP_EXT_POSIX_FD_SUPPORT).then(|| (&raw const EXT).cast())
    }

    /// The pipe the fixture asks the host to watch.
    #[derive(Default)]
    pub(crate) struct Pipe {
        read: Option<i32>,
        write: Option<i32>,
    }

    impl Pipe {
        /// Open a pipe, register the read end, and put a byte in it.
        ///
        /// The byte is what makes the descriptor ready: a host that never polls
        /// leaves it there and `on_fd` is never called.
        pub(crate) fn open(&mut self, plugin: *const clap_plugin, host: *const clap_host_ptr) {
            if self.read.is_some() || host.is_null() {
                return;
            }
            let ext = unsafe { (*host).get_extension }
                .map(|get| unsafe { get(host, CLAP_EXT_POSIX_FD_SUPPORT.as_ptr()) })
                .unwrap_or(std::ptr::null());
            if ext.is_null() {
                return;
            }
            let Some(register) =
                (unsafe { (*ext.cast::<clap_host_posix_fd_support>()).register_fd })
            else {
                return;
            };

            let mut ends = [0i32; 2];
            if unsafe { libc::pipe(ends.as_mut_ptr()) } != 0 {
                return;
            }
            let [read, write] = ends;
            if !unsafe { register(host, read, CLAP_POSIX_FD_READ) } {
                unsafe {
                    libc::close(read);
                    libc::close(write);
                }
                return;
            }
            self.read = Some(read);
            self.write = Some(write);
            let _ = plugin;
            self.poke();
        }

        /// Make the descriptor readable again, so the next turn calls back too.
        pub(crate) fn poke(&self) {
            if let Some(write) = self.write {
                let byte = 1u8;
                unsafe { libc::write(write, (&raw const byte).cast(), 1) };
            }
        }

        pub(crate) fn close(&mut self, host: *const clap_host_ptr) {
            let Some(read) = self.read.take() else { return };
            if !host.is_null()
                && let Some(ext) = unsafe { (*host).get_extension }
                    .map(|get| unsafe { get(host, CLAP_EXT_POSIX_FD_SUPPORT.as_ptr()) })
                    .filter(|p| !p.is_null())
                && let Some(unregister) =
                    unsafe { (*ext.cast::<clap_host_posix_fd_support>()).unregister_fd }
            {
                unsafe { unregister(host, read) };
            }
            unsafe { libc::close(read) };
            if let Some(write) = self.write.take() {
                unsafe { libc::close(write) };
            }
        }
    }

    unsafe extern "C" fn on_fd(plugin: *const clap_plugin, fd: i32, _flags: clap_posix_fd_flags) {
        let Some(instance) = (unsafe { Instance::from_host(plugin) }) else {
            return;
        };
        // Drained, or the descriptor stays ready and every turn calls back —
        // which would be true but would say nothing about the host.
        let mut byte = 0u8;
        unsafe { libc::read(fd, (&raw mut byte).cast(), 1) };
        instance.fd_calls = instance.fd_calls.saturating_add(1);
        // Made ready again, so the count keeps rising for as long as the host
        // keeps polling. One answer would only prove it polled once.
        instance.fd.poke();
    }
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
mod fd {
    use std::ffi::{CStr, c_void};

    pub(crate) fn extension(_id: &CStr) -> Option<*const c_void> {
        None
    }

    /// Nothing to watch where the extension does not exist.
    ///
    /// Braces rather than a unit struct: the instance is built by one
    /// expression for every platform, and `Pipe::default()` on a unit struct
    /// is a lint error on exactly the platforms that get this one.
    #[derive(Default)]
    pub(crate) struct Pipe {}

    impl Pipe {
        pub(crate) fn open(
            &mut self,
            _plugin: *const clap_sys::plugin::clap_plugin,
            _host: *const clap_sys::host::clap_host,
        ) {
        }
        pub(crate) fn close(&mut self, _host: *const clap_sys::host::clap_host) {}
    }
}

// --- clap.params ----------------------------------------------------------

static EXT_PARAMS: clap_plugin_params = clap_plugin_params {
    count: Some(params_count),
    get_info: Some(params_get_info),
    get_value: Some(params_get_value),
    value_to_text: Some(params_value_to_text),
    text_to_value: Some(params_text_to_value),
    flush: Some(params_flush),
};

unsafe extern "C" fn params_count(plugin: *const clap_plugin) -> u32 {
    PARAM_COUNT - u32::from(unsafe { Instance::from_host(plugin) }.is_some_and(|i| i.wide_metadata))
}

unsafe extern "C" fn params_get_info(
    plugin: *const clap_plugin,
    index: u32,
    info: *mut clap_param_info,
) -> bool {
    if info.is_null() || index >= PARAM_COUNT {
        return false;
    }
    let Some(instance) = (unsafe { Instance::from_host(plugin) }) else {
        return false;
    };
    if instance.metadata_read == 1 {
        return false;
    }
    if instance.metadata_read == 2 {
        instance.metadata_read = 0;
        unsafe { instance.metadata_changed(false) };
    }
    let index = if instance.wide_metadata && index >= 1 {
        index + 1
    } else {
        index
    };
    let (name, module, min, max, default, flags) = match index {
        0 => (
            if instance.renamed { "Level" } else { "Gain" },
            "",
            0.0,
            if instance.wide_metadata { 4.0 } else { 2.0 },
            1.0,
            CLAP_PARAM_IS_AUTOMATABLE | CLAP_PARAM_IS_MODULATABLE,
        ),
        1 => (
            "Offset",
            "Tone",
            -1.0,
            1.0,
            0.0,
            // Per-note modulation exists on exactly one parameter, so a test
            // can tell `Capabilities::poly_modulation` apart from `modulation`.
            CLAP_PARAM_IS_AUTOMATABLE
                | CLAP_PARAM_IS_MODULATABLE
                | CLAP_PARAM_IS_MODULATABLE_PER_NOTE_ID,
        ),
        2 => (
            "Mode",
            "Tone",
            0.0,
            2.0,
            0.0,
            CLAP_PARAM_IS_AUTOMATABLE | CLAP_PARAM_IS_STEPPED,
        ),
        3 => ("Latency", "", 0.0, 512.0, 0.0, CLAP_PARAM_IS_STEPPED),
        // Neither of the last two is automatable or modulatable: one reports,
        // the other commands, and neither belongs on an automation lane.
        4 => (
            "Active Ports",
            "",
            0.0,
            65535.0,
            65535.0,
            CLAP_PARAM_IS_STEPPED,
        ),
        5 => (
            "Ask Host",
            "",
            0.0,
            ask::REPORT_TRANSPORT,
            0.0,
            CLAP_PARAM_IS_STEPPED,
        ),
        6 => ("Render Mode", "", 0.0, 1.0, 0.0, CLAP_PARAM_IS_STEPPED),
        _ => (
            "FD Calls",
            "",
            0.0,
            f64::from(u32::MAX),
            0.0,
            CLAP_PARAM_IS_STEPPED,
        ),
    };

    let out = unsafe { &mut *info };
    *out = clap_param_info {
        id: index,
        flags,
        cookie: std::ptr::null_mut(),
        name: [0; CLAP_NAME_SIZE],
        module: [0; CLAP_PATH_SIZE],
        min_value: min,
        max_value: max,
        default_value: default,
    };
    write_chars(&mut out.name, name);
    write_chars(&mut out.module, module);
    true
}

fn write_chars(dst: &mut [c_char], text: &str) {
    let bytes = text.as_bytes();
    let n = bytes.len().min(dst.len().saturating_sub(1));
    for (slot, &b) in dst.iter_mut().zip(&bytes[..n]) {
        *slot = b as c_char;
    }
    dst[n] = 0;
}

unsafe extern "C" fn params_get_value(
    plugin: *const clap_plugin,
    id: clap_id,
    out: *mut f64,
) -> bool {
    let (Some(instance), false) = (unsafe { Instance::from_host(plugin) }, out.is_null()) else {
        return false;
    };
    if id == PARAM_FD_CALLS {
        unsafe { *out = f64::from(instance.fd_calls) };
        return true;
    }
    if id == PARAM_RENDER_MODE {
        // Reported rather than stored with the rest, for the same reason as
        // the ports below: the host set it, not the user.
        unsafe { *out = f64::from(instance.render_mode) };
        return true;
    }
    if id == PARAM_ACTIVE_PORTS {
        // Reported rather than stored with the rest: this one is the host's
        // doing, not the user's.
        unsafe { *out = f64::from(instance.active_ports & 0xffff) };
        return true;
    }
    match instance.params.get(id) {
        Some(value) => {
            unsafe { *out = value };
            true
        }
        None => false,
    }
}

unsafe extern "C" fn params_value_to_text(
    _plugin: *const clap_plugin,
    id: clap_id,
    value: f64,
    out: *mut c_char,
    capacity: u32,
) -> bool {
    if out.is_null() || capacity == 0 || id >= PARAM_COUNT {
        return false;
    }
    // Units on purpose: `param_to_text` exists so the *plugin* formats, and a
    // test that only saw a bare number could not tell whether it had.
    let text = match id {
        PARAM_GAIN => format!("{value:.2} x"),
        PARAM_OFFSET => format!("{value:+.3}"),
        PARAM_MODE => ["Off", "Half", "Full"][(value.round() as usize).min(2)].to_string(),
        _ => format!("{} smp", value.round() as i64),
    };
    let dst = unsafe { std::slice::from_raw_parts_mut(out, capacity as usize) };
    write_chars(dst, &text);
    true
}

unsafe extern "C" fn params_text_to_value(
    _plugin: *const clap_plugin,
    id: clap_id,
    text: *const c_char,
    out: *mut f64,
) -> bool {
    if text.is_null() || out.is_null() || id >= PARAM_COUNT {
        return false;
    }
    let text = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    let head: String = text
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-' || *c == '+')
        .collect();
    match head.parse::<f64>() {
        Ok(value) => {
            unsafe { *out = value };
            true
        }
        Err(_) => false,
    }
}

unsafe extern "C" fn params_flush(
    plugin: *const clap_plugin,
    in_: *const clap_input_events,
    _out: *const clap_output_events,
) {
    if let Some(instance) = unsafe { Instance::from_host(plugin) } {
        unsafe { instance.emit_gui(_out) };
        unsafe { apply_events(instance, in_, std::ptr::null()) };
        // Tests can also simulate a plugin that signals latency outside activation.
        unsafe { instance.answer_ask() };
    }
}

impl Instance {
    unsafe fn emit_gui(&mut self, output: *const clap_output_events) {
        if !self.pending_gui || output.is_null() {
            return;
        }
        self.params.gain = 0.375;
        let mut event: clap_event_param_value = unsafe { std::mem::zeroed() };
        event.header.size = std::mem::size_of::<clap_event_param_value>() as u32;
        event.header.type_ = CLAP_EVENT_PARAM_VALUE;
        event.header.space_id = CLAP_CORE_EVENT_SPACE_ID;
        event.param_id = PARAM_GAIN;
        event.note_id = -1;
        event.port_index = -1;
        event.channel = -1;
        event.key = -1;
        event.value = self.params.gain;
        if let Some(push) = unsafe { (*output).try_push } {
            self.pending_gui = !unsafe { push(output, &event.header) };
        }
    }

    unsafe fn metadata_changed(&self, structural: bool) {
        let Some(get) = (unsafe { (*self.host).get_extension }) else {
            return;
        };
        let params = unsafe { get(self.host, CLAP_EXT_PARAMS.as_ptr()) }
            .cast::<clap_sys::ext::params::clap_host_params>();
        if !params.is_null()
            && let Some(rescan) = unsafe { (*params).rescan }
        {
            let flags = if structural {
                clap_sys::ext::params::CLAP_PARAM_RESCAN_ALL
            } else {
                clap_sys::ext::params::CLAP_PARAM_RESCAN_INFO
            };
            unsafe { rescan(self.host, flags) };
        }
        let ports = unsafe { get(self.host, CLAP_EXT_AUDIO_PORTS.as_ptr()) }
            .cast::<clap_host_audio_ports>();
        if !ports.is_null()
            && let Some(rescan) = unsafe { (*ports).rescan }
        {
            let flags = if structural {
                clap_sys::ext::audio_ports::CLAP_AUDIO_PORTS_RESCAN_CHANNEL_COUNT
            } else {
                clap_sys::ext::audio_ports::CLAP_AUDIO_PORTS_RESCAN_NAMES
            };
            unsafe { rescan(self.host, flags) };
        }
    }

    /// Make the calls [`PARAM_ASK`] was set to, then forget it was set.
    ///
    /// # Safety
    /// Main thread, and `self.host` must still be live.
    unsafe fn answer_ask(&mut self) {
        let ask = std::mem::replace(&mut self.params.ask, ask::NOTHING);
        if self.host.is_null() {
            return;
        }
        let get = match unsafe { (*self.host).get_extension } {
            Some(get) => get,
            None => return,
        };
        match ask {
            ask::FAIL_SAVE => self.fail_save = true,
            ask::REQUEST_FLUSH => {
                self.pending_gui = true;
                let params = unsafe { get(self.host, CLAP_EXT_PARAMS.as_ptr()) }
                    .cast::<clap_sys::ext::params::clap_host_params>();
                if !params.is_null()
                    && let Some(flush) = unsafe { (*params).request_flush }
                {
                    unsafe { flush(self.host) };
                }
            }
            ask::CHANGE_LAYOUT if self.active => {
                self.pending_metadata = true;
                if let Some(request) = unsafe { (*self.host).request_restart } {
                    unsafe { request(self.host) };
                }
            }
            ask::CHANGE_LAYOUT => {
                self.wide_metadata = !self.wide_metadata;
                unsafe { self.metadata_changed(true) };
            }
            ask::RENAME | ask::FAIL_METADATA | ask::REQUEUE_METADATA => {
                self.metadata_read = if ask == ask::FAIL_METADATA {
                    1
                } else if ask == ask::REQUEUE_METADATA {
                    2
                } else {
                    0
                };
                if ask == ask::RENAME {
                    self.renamed = !self.renamed;
                }
                unsafe { self.metadata_changed(false) };
            }
            ask::RESTART_ON_CALLBACK => {
                self.params.ask = ask::RESTART;
                if let Some(request) = unsafe { (*self.host).request_callback } {
                    unsafe { request(self.host) };
                }
            }
            ask::RESTART => {
                if let Some(request) = unsafe { (*self.host).request_restart } {
                    unsafe { request(self.host) };
                }
            }
            ask::AUDIO_PORTS_RESCAN => {
                let ext = unsafe { get(self.host, CLAP_EXT_AUDIO_PORTS.as_ptr()) }
                    .cast::<clap_host_audio_ports>();
                if !ext.is_null()
                    && let Some(rescan) = unsafe { (*ext).rescan }
                {
                    unsafe {
                        rescan(
                            self.host,
                            clap_sys::ext::audio_ports::CLAP_AUDIO_PORTS_RESCAN_CHANNEL_COUNT,
                        )
                    };
                }
            }
            ask::NOTE_PORTS_RESCAN => {
                let ext = unsafe { get(self.host, CLAP_EXT_NOTE_PORTS.as_ptr()) }
                    .cast::<clap_host_note_ports>();
                if !ext.is_null()
                    && let Some(rescan) = unsafe { (*ext).rescan }
                {
                    unsafe {
                        rescan(
                            self.host,
                            clap_sys::ext::note_ports::CLAP_NOTE_PORTS_RESCAN_ALL,
                        )
                    };
                }
            }
            ask::LATENCY_CHANGED => unsafe { self.notify_latency() },
            _ => {}
        }
    }

    unsafe fn notify_latency(&self) {
        if let Some(get) = unsafe { self.host.as_ref() }.and_then(|host| host.get_extension) {
            let ext =
                unsafe { get(self.host, CLAP_EXT_LATENCY.as_ptr()) }.cast::<clap_host_latency>();
            if let Some(changed) = unsafe { ext.as_ref() }.and_then(|ext| ext.changed) {
                unsafe { changed(self.host) };
            }
        }
    }
}

// --- clap.audio-ports -----------------------------------------------------

static EXT_AUDIO_PORTS: clap_plugin_audio_ports = clap_plugin_audio_ports {
    count: Some(audio_ports_count),
    get: Some(audio_ports_get),
};

unsafe extern "C" fn audio_ports_count(plugin: *const clap_plugin, is_input: bool) -> u32 {
    let Some(instance) = (unsafe { Instance::from_host(plugin) }) else {
        return 0;
    };
    // While active, only the names of already known ports can be queried.
    if instance.active {
        return 0;
    }
    if is_input
        && (instance.params.mode == OVERSIZED_MODE
            || (instance.wide_metadata && OVERSIZED_ON_RESCAN.load(Ordering::Acquire)))
    {
        // The final ordinal is one greater than a stored u16 bus identifier can represent.
        u32::from(u16::MAX) + 2
    } else if is_input
        && SINGLE_INPUT_UNTIL_RESCAN.load(Ordering::Acquire)
        && !instance.wide_metadata
    {
        1
    } else {
        2
    }
}

unsafe extern "C" fn audio_ports_get(
    plugin: *const clap_plugin,
    index: u32,
    is_input: bool,
    info: *mut clap_audio_port_info,
) -> bool {
    if info.is_null() {
        return false;
    }
    let name = match (is_input, index) {
        (true, 0) if unsafe { Instance::from_host(plugin) }.is_some_and(|i| i.renamed) => "Signal",
        (true, 0) | (false, 0) => "Main",
        (true, 1) => "Sidechain",
        (false, 1) => "Aux Out",
        (true, index) if index < unsafe { audio_ports_count(plugin, true) } => "Aux",
        _ => return false,
    };
    let out = unsafe { &mut *info };
    *out = clap_audio_port_info {
        id: index,
        name: [0; CLAP_NAME_SIZE],
        flags: if index == 0 {
            CLAP_AUDIO_PORT_IS_MAIN
        } else {
            0
        },
        channel_count: if index == 0
            && unsafe { Instance::from_host(plugin) }.is_some_and(|i| i.wide_metadata)
        {
            1
        } else {
            2
        },
        port_type: std::ptr::null(),
        in_place_pair: clap_sys::id::CLAP_INVALID_ID,
    };
    write_chars(&mut out.name, name);
    true
}

// --- clap.note-ports ------------------------------------------------------

static EXT_NOTE_PORTS: clap_plugin_note_ports = clap_plugin_note_ports {
    count: Some(note_ports_count),
    get: Some(note_ports_get),
};

unsafe extern "C" fn note_ports_count(plugin: *const clap_plugin, is_input: bool) -> u32 {
    if is_input && unsafe { Instance::from_host(plugin) }.is_some_and(|i| !i.active) {
        1 + u32::from(
            MIDI_PORT.load(Ordering::Acquire) == 1 || SECOND_NATIVE_INPUT.load(Ordering::Acquire),
        )
    } else {
        0
    }
}

unsafe extern "C" fn note_ports_get(
    _plugin: *const clap_plugin,
    index: u32,
    is_input: bool,
    info: *mut clap_note_port_info,
) -> bool {
    if info.is_null() || !is_input {
        return false;
    }
    let out = unsafe { &mut *info };
    if index == MIDI_PORT.load(Ordering::Acquire) {
        *out = clap_note_port_info {
            id: 27,
            supported_dialects: CLAP_NOTE_DIALECT_MIDI,
            preferred_dialect: CLAP_NOTE_DIALECT_MIDI,
            name: [0; CLAP_NAME_SIZE],
        };
        write_chars(&mut out.name, "MIDI");
        return true;
    }
    if index != 0 && !(index == 1 && SECOND_NATIVE_INPUT.load(Ordering::Acquire)) {
        return false;
    }
    *out = clap_note_port_info {
        id: index,
        supported_dialects: CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI,
        preferred_dialect: CLAP_NOTE_DIALECT_CLAP,
        name: [0; CLAP_NAME_SIZE],
    };
    write_chars(&mut out.name, "Notes");
    true
}

// --- clap.state -----------------------------------------------------------

static EXT_STATE: clap_plugin_state = clap_plugin_state {
    save: Some(state_save),
    load: Some(state_load),
};

/// The blob is the four values as little-endian doubles, in id order.
const STATE_SIZE: usize = 4 * 8;

unsafe extern "C" fn state_save(plugin: *const clap_plugin, stream: *const clap_ostream) -> bool {
    let (Some(instance), false) = (unsafe { Instance::from_host(plugin) }, stream.is_null()) else {
        return false;
    };
    if std::mem::take(&mut instance.fail_save) {
        return false;
    }
    let Some(write) = (unsafe { (*stream).write }) else {
        return false;
    };
    let mut blob = [0u8; STATE_SIZE];
    for (index, value) in [
        instance.params.gain,
        instance.params.offset,
        instance.params.mode,
        instance.params.latency,
    ]
    .into_iter()
    .enumerate()
    {
        blob[index * 8..(index + 1) * 8].copy_from_slice(&value.to_le_bytes());
    }

    // Written in two calls on purpose: a host that assumed one write per save
    // would pass a single-call test and fail against a real plugin.
    let mut at = 0usize;
    while at < blob.len() {
        let chunk = (blob.len() - at).min(16);
        let n = unsafe { write(stream, blob[at..].as_ptr().cast(), chunk as u64) };
        if n <= 0 {
            return false;
        }
        at += n as usize;
    }
    true
}

unsafe extern "C" fn state_load(plugin: *const clap_plugin, stream: *const clap_istream) -> bool {
    let (Some(instance), false) = (unsafe { Instance::from_host(plugin) }, stream.is_null()) else {
        return false;
    };
    let Some(read) = (unsafe { (*stream).read }) else {
        return false;
    };
    let mut blob = [0u8; STATE_SIZE];
    let mut at = 0usize;
    while at < blob.len() {
        let n = unsafe {
            read(
                stream,
                blob[at..].as_mut_ptr().cast(),
                (blob.len() - at) as u64,
            )
        };
        if n < 0 {
            return false;
        }
        if n == 0 {
            // Short blob: refuse rather than load half a preset.
            return false;
        }
        at += n as usize;
    }

    let value =
        |index: usize| f64::from_le_bytes(blob[index * 8..(index + 1) * 8].try_into().unwrap());
    instance.params.gain = value(0);
    instance.params.offset = value(1);
    instance.params.mode = value(2);
    instance.wide_metadata = instance.params.mode == 2.0;
    instance.params.latency = value(3);
    true
}

// --- clap.audio-ports-activation ------------------------------------------

static EXT_PORTS_ACTIVATION: clap_plugin_audio_ports_activation =
    clap_plugin_audio_ports_activation {
        can_activate_while_processing: Some(ports_can_activate_while_processing),
        set_active: Some(ports_set_active),
    };

/// False on purpose, so the host has to do this at the one moment CLAP always
/// allows it — while the plugin is deactivated. A fixture that said yes would
/// let a host that got the timing wrong pass.
unsafe extern "C" fn ports_can_activate_while_processing(_plugin: *const clap_plugin) -> bool {
    false
}

unsafe extern "C" fn ports_set_active(
    plugin: *const clap_plugin,
    is_input: bool,
    port_index: u32,
    is_active: bool,
    sample_size: u32,
) -> bool {
    let Some(instance) = (unsafe { Instance::from_host(plugin) }) else {
        return false;
    };
    // The two things a host most easily gets wrong, refused rather than
    // absorbed: switching a port while running, and naming a sample size for a
    // port being switched off.
    if instance.active {
        return false;
    }
    let expected = if is_active { 32 } else { 0 };
    if sample_size != expected {
        return false;
    }

    let limit = 2;
    if port_index >= limit {
        return false;
    }
    let bit = if is_input {
        port_index
    } else {
        OUTPUT_PORT_BIT + port_index
    };
    if is_active {
        instance.active_ports |= 1 << bit;
    } else {
        instance.active_ports &= !(1 << bit);
    }
    true
}

// --- clap.voice-info ------------------------------------------------------

/// What the fixture claims. Distinct numbers, and not round ones, so a host
/// that reports a default or swaps the two fields is visible in the assert.
pub const VOICE_COUNT: u32 = 3;
pub const VOICE_CAPACITY: u32 = 7;

static EXT_VOICE_INFO: clap_plugin_voice_info = clap_plugin_voice_info {
    get: Some(voice_info_get),
};

unsafe extern "C" fn voice_info_get(
    _plugin: *const clap_plugin,
    out: *mut clap_voice_info,
) -> bool {
    if out.is_null() {
        return false;
    }
    unsafe {
        *out = clap_voice_info {
            voice_count: VOICE_COUNT,
            voice_capacity: VOICE_CAPACITY,
            flags: CLAP_VOICE_INFO_SUPPORTS_OVERLAPPING_NOTES,
        }
    };
    true
}

// --- clap.render ----------------------------------------------------------

static EXT_RENDER: clap_plugin_render = clap_plugin_render {
    has_hard_realtime_requirement: Some(render_has_hard_realtime_requirement),
    set: Some(render_set),
};

/// False, so the host is expected to switch this fixture to offline. A plugin
/// that said yes may never be switched, and then the check below could not
/// tell "the host respected the requirement" from "the host never called".
unsafe extern "C" fn render_has_hard_realtime_requirement(_plugin: *const clap_plugin) -> bool {
    false
}

unsafe extern "C" fn render_set(plugin: *const clap_plugin, mode: clap_plugin_render_mode) -> bool {
    let Some(instance) = (unsafe { Instance::from_host(plugin) }) else {
        return false;
    };
    // A mode nobody defined is refused rather than stored: CLAP has exactly
    // two, and a host that invented a third should hear about it.
    if mode != CLAP_RENDER_REALTIME && mode != CLAP_RENDER_OFFLINE {
        return false;
    }
    instance.render_mode = mode;
    true
}

// --- clap.latency ---------------------------------------------------------

static EXT_LATENCY: clap_plugin_latency = clap_plugin_latency {
    get: Some(latency_get),
};

unsafe extern "C" fn latency_get(plugin: *const clap_plugin) -> u32 {
    match unsafe { Instance::from_host(plugin) } {
        Some(instance) => instance.params.latency as u32,
        None => 0,
    }
}
