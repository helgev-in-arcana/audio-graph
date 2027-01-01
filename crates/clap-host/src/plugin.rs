//! Instantiating a CLAP plugin and driving it.
//!
//! The lifecycle is short next to VST3's, and the format states it plainly:
//!
//! ```text
//! create_plugin(factory, host, id) -> init() -> [read extensions]
//!   -> activate(rate, min, max) -> start_processing() -> process...
//!   -> stop_processing() -> deactivate() -> destroy()
//! ```
//!
//! CLAP audio ports have fixed widths until a rescan. Keep the native order
//! so that activation and processing address the same buses.

use std::cell::Cell;
use std::ffi::{CString, c_char};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::ext::audio_ports::{
    CLAP_AUDIO_PORT_IS_MAIN, CLAP_EXT_AUDIO_PORTS, clap_audio_port_info, clap_plugin_audio_ports,
};
use clap_sys::ext::audio_ports_activation::{
    CLAP_EXT_AUDIO_PORTS_ACTIVATION, CLAP_EXT_AUDIO_PORTS_ACTIVATION_COMPAT,
    clap_plugin_audio_ports_activation,
};
use clap_sys::ext::gui::{CLAP_EXT_GUI, clap_plugin_gui};
use clap_sys::ext::latency::{CLAP_EXT_LATENCY, clap_plugin_latency};
use clap_sys::ext::note_ports::{
    CLAP_EXT_NOTE_PORTS, CLAP_NOTE_DIALECT_CLAP, CLAP_NOTE_DIALECT_MIDI,
    CLAP_NOTE_DIALECT_MIDI_MPE, CLAP_NOTE_DIALECT_MIDI2, clap_note_port_info,
    clap_plugin_note_ports,
};
use clap_sys::ext::params::{
    CLAP_EXT_PARAMS, CLAP_PARAM_IS_AUTOMATABLE, CLAP_PARAM_IS_BYPASS, CLAP_PARAM_IS_HIDDEN,
    CLAP_PARAM_IS_MODULATABLE, CLAP_PARAM_IS_MODULATABLE_PER_CHANNEL,
    CLAP_PARAM_IS_MODULATABLE_PER_KEY, CLAP_PARAM_IS_MODULATABLE_PER_NOTE_ID,
    CLAP_PARAM_IS_PERIODIC, CLAP_PARAM_IS_READONLY, CLAP_PARAM_IS_STEPPED, CLAP_PARAM_RESCAN_ALL,
    CLAP_PARAM_RESCAN_INFO, CLAP_PARAM_RESCAN_TEXT, CLAP_PARAM_RESCAN_VALUES, clap_param_info,
    clap_plugin_params,
};
use clap_sys::ext::render::{
    CLAP_EXT_RENDER, CLAP_RENDER_OFFLINE, CLAP_RENDER_REALTIME, clap_plugin_render,
};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_plugin_state};
use clap_sys::ext::voice_info::{
    CLAP_EXT_VOICE_INFO, CLAP_VOICE_INFO_SUPPORTS_OVERLAPPING_NOTES, clap_plugin_voice_info,
    clap_voice_info,
};
use clap_sys::plugin::clap_plugin;
use clap_sys::process::{
    CLAP_PROCESS_ERROR, CLAP_PROCESS_SLEEP, clap_process, clap_process_status,
};
use clap_sys::string_sizes::CLAP_NAME_SIZE;
use plugin_host_api::{
    AudioBuffers, AudioConfig, BusInfo, Capabilities, Event, EventSink, HostContext, HostError,
    IoLayout, MainThread, NoteDialects, NoteEvent, NoteInput, ParamFlags, ParamId, ParamInfo,
    ParamInterpolation, ParamSnapshot, ParamValue, ProcessStatus, Processor, RestartReason, Result,
    SubPluginMain, SubPluginProcessor, TimeContext, VoiceInfo, reclaim_main_thread,
};

use crate::events::{InputEvents, OutputEvents, to_transport};
use crate::gui::ClapEditor;
use crate::host::{AudioThreadGuard, HostShim, MetadataRequests, PendingRequests};
use crate::module::{ClassInfo, Module, ModuleInner};
use crate::stream::{InStream, OutStream};
use crate::util::from_char_array;

/// Ceilings for the pre-allocated event buffers the host fills on its own
/// account: the plugin's output, and the main thread's edits queued for the
/// next block. What a caller hands `process` is sized by the caller, through
/// [`AudioConfig::max_input_events`].
const MAX_EVENTS_PER_BLOCK: usize = 2048;

/// How long a parameter's formatted text may be.
///
/// CLAP leaves it to the host; every plugin in practice writes far less, and a
/// value that needs more than this to display is not one a knob can show.
const PARAM_TEXT_CAPACITY: usize = 256;

/// Each wider scan includes the narrower ones, so requests can coalesce
/// without losing a structural change to a subsequent rename.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rescan {
    None,
    Parameters,
    AudioNames,
    All,
}

/// Where one declared port's audio comes from, or goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Binding {
    /// Channels start at this offset in the caller's flat region.
    Caller(usize),
    /// Even a deactivated port needs a buffer. The plugin may ignore the
    /// constant mask, so every input sample must contain silence.
    Scratch(usize),
}

/// A loaded, initialised CLAP plugin instance. Main thread only.
pub struct ClapPlugin {
    instance: Arc<MainThread<ClapInstance>>,

    class: ClassInfo,
    params: Vec<ParamInfo>,
    ports: IoLayout,
    rescan: Rescan,

    ext_params: *const clap_plugin_params,
    ext_state: *const clap_plugin_state,
    ext_latency: *const clap_plugin_latency,
    ext_gui: *const clap_plugin_gui,
    /// Optional. Lets the host say whether this is a live take or an offline
    /// bounce; see `set_render_mode`.
    ext_render: *const clap_plugin_render,
    /// Optional, and instruments only in practice.
    ext_voice_info: *const clap_plugin_voice_info,
    /// Optional. Lets the host tell a plugin that a port is not worth
    /// computing; see `set_port_activation`.
    ext_ports_activation: *const clap_plugin_audio_ports_activation,

    /// The plugin's embedded GUI editor instance, if open.
    editor: Option<ClapEditor>,

    latency: u32,
    /// Last answer from `clap.voice-info`, re-read when the plugin says it
    /// changed. `None` when the plugin does not implement the extension.
    voices: Option<VoiceInfo>,
    /// Main-thread edits waiting for the processor, exactly as the VST3 backend
    /// keeps them: CLAP delivers values only through events, so an edit made
    /// while audio is running has to ride the next block.
    pending_edits: Arc<Mutex<Vec<(ParamId, f64)>>>,
    /// Event buffers for a main-thread `params.flush`, which is the inactive
    /// path for the same edits.
    flush_input: InputEvents,
    flush_output: OutputEvents,
    /// Values already handed over by `flush`, kept so `activate` can hand them
    /// over a second time as ordinary events.
    ///
    /// CLAP says a flush is enough and most plugins agree, but Surge XT Effects
    /// takes the value into what `get_value` reports and not into its DSP, so a
    /// preset set while the plugin was inactive is silently lost. Re-sending on
    /// the first block costs one event per edited parameter and makes the
    /// difference invisible from outside.
    ///
    /// Dropped by `load_state`, so whichever of the two happened last wins, and
    /// emptied by the activate that replays it, so a value the audio thread has
    /// since changed is not undone by a later activate.
    flushed: Vec<(ParamId, f64)>,
    context: Arc<dyn HostContext>,
}

impl ClapPlugin {
    /// Create and fully initialise the plugin `id` from `module`.
    pub fn create(module: &Module, id: &str, context: Arc<dyn HostContext>) -> Result<ClapPlugin> {
        let index = module
            .descriptors()
            .iter()
            .position(|c| c.id == id)
            .ok_or_else(|| HostError::ClassNotFound(format!("{id} is not in this module")))?;
        Self::create_at(module, index, context)
    }

    /// The index belongs to this handle's filtered descriptor list, never to a saved project.
    pub fn create_at(
        module: &Module,
        index: usize,
        context: Arc<dyn HostContext>,
    ) -> Result<ClapPlugin> {
        let class = module
            .descriptors()
            .get(index)
            .ok_or_else(|| HostError::ClassNotFound(format!("no descriptor at index {index}")))?
            .clone();
        let id = class.id.as_str();
        let host = HostShim::new(Arc::clone(&context));
        let c_id = CString::new(id)
            .map_err(|_| HostError::ClassNotFound("plugin id has an interior nul".into()))?;

        let factory = module.factory();
        let create = unsafe { (*factory).create_plugin }
            .ok_or_else(|| HostError::NoFactory("factory cannot create plugins".into()))?;
        let plugin = unsafe { create(factory, host.raw(), c_id.as_ptr()) };
        if plugin.is_null() {
            return Err(HostError::ClassNotFound(format!(
                "create_plugin returned null for {id}"
            )));
        }
        host.set_plugin(plugin);

        // A failed init still requires destroy while the host and module are alive.
        let instance = ClapInstance {
            plugin,
            active: Cell::new(false),
            host,
            _module: module.handle(),
        };
        if let Some(init) = unsafe { (*plugin).init }
            && !unsafe { init(plugin) }
        {
            return Err(HostError::ModuleLoad(format!(
                "clap_plugin::init returned false for {id}"
            )));
        }

        // Extensions are only valid to ask for after `init`, and the pointers a
        // plugin returns are stable for its lifetime — so they are read once
        // here rather than on every call.
        let ext_params = unsafe { extension::<clap_plugin_params>(plugin, CLAP_EXT_PARAMS) };
        let ext_state = unsafe { extension::<clap_plugin_state>(plugin, CLAP_EXT_STATE) };
        let ext_latency = unsafe { extension::<clap_plugin_latency>(plugin, CLAP_EXT_LATENCY) };
        let ext_gui = unsafe { extension::<clap_plugin_gui>(plugin, CLAP_EXT_GUI) };
        let ext_render = unsafe { extension::<clap_plugin_render>(plugin, CLAP_EXT_RENDER) };
        let ext_voice_info =
            unsafe { extension::<clap_plugin_voice_info>(plugin, CLAP_EXT_VOICE_INFO) };
        // Both spellings: the id gained a version suffix when the extension
        // left draft, and plugins in the wild answer to either.
        let mut ext_ports_activation = unsafe {
            extension::<clap_plugin_audio_ports_activation>(plugin, CLAP_EXT_AUDIO_PORTS_ACTIVATION)
        };
        if ext_ports_activation.is_null() {
            ext_ports_activation = unsafe {
                extension::<clap_plugin_audio_ports_activation>(
                    plugin,
                    CLAP_EXT_AUDIO_PORTS_ACTIVATION_COMPAT,
                )
            };
        }

        let instance = Arc::new(MainThread::new(instance));
        let params = unsafe { read_params(plugin, ext_params) }?;
        let ports = unsafe { read_layout(plugin) }?;

        Ok(ClapPlugin {
            instance,
            class,
            params,
            ports,
            rescan: Rescan::None,
            ext_params,
            ext_state,
            ext_latency,
            ext_gui,
            ext_render,
            ext_voice_info,
            ext_ports_activation,
            editor: None,
            latency: 0,
            voices: None,
            pending_edits: Arc::new(Mutex::new(Vec::with_capacity(MAX_EVENTS_PER_BLOCK))),
            flush_input: InputEvents::new(MAX_EVENTS_PER_BLOCK),
            flush_output: OutputEvents::new(MAX_EVENTS_PER_BLOCK),
            flushed: Vec::new(),
            context,
        })
    }

    pub fn class(&self) -> &ClassInfo {
        &self.class
    }

    /// Which of the extensions we know the names of this instance answers to.
    ///
    /// Purely diagnostic — nothing in the host branches on this. It exists so
    /// `host-cli info` can say what a module actually implements, which is the
    /// cheapest way to find out whether a real plugin exercises a code path we
    /// have only ever run against `clap-test-plugin`.
    ///
    /// The list is deliberately wider than what this backend supports: an
    /// extension we do *not* implement is the interesting result, because it
    /// names work a plugin is asking for and not getting.
    pub fn extensions(&self) -> Vec<&'static str> {
        KNOWN_EXTENSIONS
            .iter()
            .filter(|id| {
                // Safety: the instance is live for as long as `self` is, and
                // `get_extension` is a main-thread call, which this is.
                !unsafe { extension::<()>(self.instance.get().plugin, id) }.is_null()
            })
            .map(|id| id.to_str().expect("the ids are ASCII literals"))
            .collect()
    }

    pub fn params(&self) -> &[ParamInfo] {
        &self.params
    }

    /// The plugin's declared audio buses and note capability.
    pub fn io_layout(&self) -> &IoLayout {
        &self.ports
    }

    /// Whether the plugin offers an editor at all.
    pub fn has_editor(&self) -> bool {
        !self.ext_gui.is_null()
    }

    /// Whether the open editor can be resized by the user.
    pub fn editor_can_resize(&self) -> bool {
        !self.instance.get().host.gui_closed()
            && self.editor.as_ref().is_some_and(ClapEditor::can_resize)
    }

    /// Open the plugin's own editor in a top-level window.
    ///
    /// `owner` is the window it should float above: the DAW's root window when
    /// running as a plugin, null when standalone.
    // `owner` is a window handle, not memory: it is passed straight to the
    // platform's window creation call and never read by this crate. Clippy
    // cannot see the difference, and making the function `unsafe` would put the
    // obligation on every caller for a pointer none of them dereference either.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn open_editor(&mut self, owner: *mut std::ffi::c_void) -> std::result::Result<(), String> {
        if self.editor.is_some() {
            if !self.instance.get().host.gui_closed() {
                return Ok(());
            }
            self.close_editor();
        }
        if self.ext_gui.is_null() {
            return Err("this plugin has no editor".into());
        }
        let instance = self.instance.get();
        instance.host.begin_gui();
        // SAFETY: both pointers belong to this instance, and `self.editor` is
        // dropped in `Drop` before `destroy` runs.
        let editor =
            unsafe { ClapEditor::open(instance.plugin, self.ext_gui, &self.class.name, owner) }?;
        self.editor = Some(editor);
        Ok(())
    }

    pub fn close_editor(&mut self) {
        if let Some(editor) = self.editor.take()
            && !self.instance.get().host.gui_destroyed()
        {
            editor.hide();
        }
    }

    pub fn editor_is_open(&self) -> bool {
        self.editor.is_some()
    }

    /// The container window of the open editor, for a harness that needs to
    /// pump messages itself.
    pub fn editor_window(&self) -> Option<&host_window::ContainerWindow> {
        self.editor.as_ref().map(ClapEditor::window)
    }

    /// Drive one UI tick: run the plugin's main-thread callbacks and timers,
    /// apply anything it asked for, and close the editor if the user did.
    ///
    /// Call from the host's UI thread. This is the CLAP half of what
    /// `subhost-adapter` calls on every frame, and skipping it makes an editor
    /// look frozen — plugins repaint from a timer, not from a paint message.
    pub fn tick(&mut self) {
        let requests = self.instance.get().host.take_requests();
        self.apply(requests);
        self.instance.get().host.tick_timers();
        // Beside the timers, and for the same reason: on Linux a plugin's
        // toolkit waits on descriptors the host has to poll for it.
        #[cfg(all(unix, not(target_os = "macos")))]
        self.instance.get().host.tick_fds();

        if let Some(editor) = self.editor.as_mut() {
            let host = &self.instance.get().host;
            if host.gui_closed() || editor.close_requested() {
                self.close_editor();
            } else if let Some((width, height)) = host.take_gui_resize() {
                editor.apply_requested_resize(width, height);
            } else {
                editor.sync_size();
            }
        }
    }

    /// Act on everything the plugin asked for since the last tick.
    fn apply(&mut self, requests: PendingRequests) {
        if requests.dirty {
            self.context.state_changed();
        }
        if requests.flush {
            // A processor returned on another thread still appears active until reclaimed.
            reclaim_main_thread();
            self.flush_params(true);
        }
        if requests.callback
            && let Some(on_main_thread) = unsafe { (*self.instance.get().plugin).on_main_thread }
        {
            unsafe { on_main_thread(self.instance.get().plugin) };
        }

        self.apply_metadata(requests.metadata);

        if requests.voice_info && self.instance.get().active.get() {
            self.voices =
                unsafe { read_voice_info(self.instance.get().plugin, self.ext_voice_info) };
        }

        // CLAP permits latency.get only during activation or while active.
        // Some plugins also signal changes mid-run instead of requesting a restart.
        if requests.latency && self.instance.get().active.get() {
            let latency = unsafe { read_latency(self.instance.get().plugin, self.ext_latency) };
            if self.latency != latency {
                self.latency = latency;
                self.context.latency_changed(latency);
            }
        }
    }

    fn apply_metadata(&mut self, requests: MetadataRequests) {
        if requests == MetadataRequests::default() {
            return;
        }
        let scan = if requests.restart
            || requests.param_rescan & CLAP_PARAM_RESCAN_ALL != 0
            || requests.audio_ports & !clap_sys::ext::audio_ports::CLAP_AUDIO_PORTS_RESCAN_NAMES
                != 0
            || requests.note_ports & !clap_sys::ext::note_ports::CLAP_NOTE_PORTS_RESCAN_NAMES != 0
        {
            Rescan::All
        } else if requests.audio_ports != 0 {
            Rescan::AudioNames
        } else if requests.param_rescan & !CLAP_PARAM_RESCAN_VALUES != 0 {
            Rescan::Parameters
        } else {
            // Note port names are not cached.
            Rescan::None
        };
        self.rescan = self.rescan.max(scan);
        for (flags, reason) in [
            (CLAP_PARAM_RESCAN_ALL, RestartReason::ParamList),
            (
                CLAP_PARAM_RESCAN_TEXT | CLAP_PARAM_RESCAN_INFO,
                RestartReason::ParamTitles,
            ),
            (CLAP_PARAM_RESCAN_VALUES, RestartReason::ParamValues),
        ] {
            if requests.param_rescan & flags != 0 {
                self.context.request_restart(reason);
            }
        }
        if requests.restart || requests.audio_ports != 0 || requests.note_ports != 0 {
            self.context.request_restart(RestartReason::IoConfig);
        }
    }

    /// Deactivation lets the plugin skip work on unwired ports. Apply both
    /// states while the plugin is inactive so a port disabled for one layout
    /// can be used by the next, even without live reconfiguration support.
    fn set_port_activation(&self, plan: &BindingPlan) {
        if self.ext_ports_activation.is_null() {
            return;
        }
        let Some(set_active) = (unsafe { (*self.ext_ports_activation).set_active }) else {
            return;
        };

        let apply = |is_input: bool, bindings: &[(u16, Binding)]| {
            for (index, (_, binding)) in bindings.iter().enumerate() {
                let active = matches!(binding, Binding::Caller(_));
                // CLAP uses zero for an unspecified sample size.
                let sample_size = if active { 32 } else { 0 };
                let ok = unsafe {
                    set_active(
                        self.instance.get().plugin,
                        is_input,
                        index as u32,
                        active,
                        sample_size,
                    )
                };
                if !ok {
                    // Refusing is allowed, and means the port stays as it was.
                    // Nothing downstream depends on the answer: the buffers are
                    // bound either way.
                    log::debug!(
                        "{}: refused to set {} port {index} {}",
                        self.class.name,
                        if is_input { "input" } else { "output" },
                        if active { "active" } else { "inactive" },
                    );
                }
            }
        };

        apply(true, &plan.inputs);
        apply(false, &plan.outputs);
    }

    /// Tell the plugin whether this is a live take or an offline bounce.
    ///
    /// The VST3 side has always said so — `processMode` is part of the setup
    /// struct — and a plugin that is told will often spend the extra cycles it
    /// would never risk in a live take: longer FFTs, more oversampling, a
    /// smoother interpolator.
    ///
    /// Set at every activate rather than once, and set explicitly in both
    /// directions: the mode is a property of the instance, not of the run, so
    /// an instance bounced offline and then played live would otherwise stay
    /// in offline mode.
    ///
    /// A plugin with a hard realtime requirement — an analog modelling plugin
    /// tied to wall-clock, a hardware bridge — is left alone. CLAP says such a
    /// plugin cannot be used offline at all; that is the caller's problem to
    /// have, and refusing to switch it is the least surprising thing to do.
    fn set_render_mode(&self, offline: bool) {
        if self.ext_render.is_null() {
            return;
        }
        let Some(set) = (unsafe { (*self.ext_render).set }) else {
            return;
        };
        if offline
            && let Some(hard) = unsafe { (*self.ext_render).has_hard_realtime_requirement }
            && unsafe { hard(self.instance.get().plugin) }
        {
            log::debug!(
                "{}: has a hard realtime requirement; left in realtime mode",
                self.class.name
            );
            return;
        }

        let mode = if offline {
            CLAP_RENDER_OFFLINE
        } else {
            CLAP_RENDER_REALTIME
        };
        if !unsafe { set(self.instance.get().plugin, mode) } {
            // Refusing is allowed and costs nothing: the plugin simply renders
            // the way it always does.
            log::debug!("{}: refused render mode {mode}", self.class.name);
        }
    }

    /// Deliver queued main-thread edits without a process call.
    ///
    /// The inactive half of `set_param`. While audio is running the processor
    /// drains the same queue, so this must not be called then — CLAP says
    /// `flush` and `process` may never overlap.
    fn flush_params(&mut self, requested: bool) {
        if self.ext_params.is_null() || self.instance.get().active.get() {
            return;
        }
        let Some(flush) = (unsafe { (*self.ext_params).flush }) else {
            return;
        };
        let Ok(mut pending) = self.pending_edits.lock() else {
            return;
        };
        if pending.is_empty() && !requested {
            return;
        }
        self.flush_input.clear();
        self.flush_output.clear();
        for (id, plain) in pending.drain(..) {
            self.flush_input.push_param(id, plain, 0);
            self.flushed.retain(|(existing, _)| *existing != id);
            self.flushed.push((id, plain));
        }
        drop(pending);
        let in_raw = self.flush_input.as_raw();
        let out_raw = self.flush_output.as_raw();
        unsafe { flush(self.instance.get().plugin, in_raw, out_raw) };
        let snapshot = self.flush_output.overflowed().then(|| self.snapshot());
        let mut notify = |id, value: f64, recordable: bool| {
            self.flushed
                .retain(|(old, plain)| *old != id || *plain == value);
            if recordable
                && value.is_finite()
                && self
                    .params
                    .iter()
                    .any(|p| p.id == id && !p.flags.contains(ParamFlags::READONLY))
            {
                self.context.param_edited(id, value);
            }
        };
        if let Some(snapshot) = snapshot {
            for value in snapshot.values {
                notify(value.id, value.plain, true);
            }
        } else {
            for (event, recordable) in self.flush_output.decoded() {
                if let Event::Param(plugin_host_api::ParamEvent::SetValue {
                    id,
                    value,
                    target: plugin_host_api::Target::Global,
                    ..
                }) = event
                {
                    notify(id, value, recordable);
                }
            }
        }
        self.flush_output.clear();
    }
}

impl SubPluginMain for ClapPlugin {
    fn tick(&mut self) {
        ClapPlugin::tick(self);
    }

    fn refresh_metadata(&mut self) -> Result<plugin_host_api::MetadataUpdate> {
        use plugin_host_api::MetadataUpdate;
        reclaim_main_thread();
        self.apply_metadata(self.instance.get().host.take_metadata_requests());
        let scan = self.rescan;
        if scan == Rescan::None {
            return Ok(MetadataUpdate::Unchanged);
        }
        if scan == Rescan::All && self.instance.get().active.get() {
            return Ok(MetadataUpdate::NeedsDeactivation);
        }
        let plugin = self.instance.get().plugin;
        let params = unsafe { read_params(plugin, self.ext_params) }?;
        let mapping_changed = params.len() != self.params.len()
            || params.iter().zip(&self.params).any(|(a, b)| {
                (a.id, a.min, a.max, a.default, a.flags) != (b.id, b.min, b.max, b.default, b.flags)
            });
        if mapping_changed && self.instance.get().active.get() {
            self.rescan = Rescan::All;
            return Ok(MetadataUpdate::NeedsDeactivation);
        }
        let ports = match scan {
            Rescan::All => Some(unsafe { read_layout(plugin) }?),
            Rescan::AudioNames => Some(unsafe { read_ports(plugin, Some(&self.ports)) }?),
            _ => None,
        };
        self.rescan = Rescan::None;
        self.apply_metadata(self.instance.get().host.take_metadata_requests());
        if self.rescan != Rescan::None {
            self.rescan = self.rescan.max(scan);
            return Err(HostError::InvalidState(
                "metadata changed during refresh; retry".into(),
            ));
        }
        self.params = params;
        if let Some(mut ports) = ports {
            if scan == Rescan::AudioNames {
                ports.note_inputs = std::mem::take(&mut self.ports.note_inputs);
                ports.emits_notes = self.ports.emits_notes;
            }
            self.ports = ports;
        }
        Ok(MetadataUpdate::Refreshed)
    }

    fn params(&self) -> &[ParamInfo] {
        &self.params
    }

    fn io_layout(&self) -> &IoLayout {
        ClapPlugin::io_layout(self)
    }

    fn voice_info(&self) -> Option<VoiceInfo> {
        self.voices
    }

    fn capabilities(&self) -> Capabilities {
        // Probed based on parameters and port dialects.
        let any = |flag: ParamFlags| self.params.iter().any(|p| p.flags.contains(flag));
        Capabilities {
            modulation: any(ParamFlags::MODULATABLE),
            poly_modulation: any(ParamFlags::POLY_MODULATABLE),
            // CLAP note expressions ride the plugin's note input, and only the
            // CLAP dialect carries them; a MIDI-only port cannot.
            note_expression: self
                .ports
                .note_inputs
                .iter()
                .any(NoteInput::reports_note_end),
            // CLAP plugins may add and remove parameters and tell the host
            // through `clap.params`, which `tick` acts on.
            dynamic_params: true,
            param_interpolation: ParamInterpolation::Hold,
        }
    }

    fn snapshot(&self) -> ParamSnapshot {
        if self.ext_params.is_null() {
            return ParamSnapshot::default();
        }
        let Some(get_value) = (unsafe { (*self.ext_params).get_value }) else {
            return ParamSnapshot::default();
        };
        ParamSnapshot {
            values: self
                .params
                .iter()
                .filter_map(|p| {
                    let mut value = 0.0;
                    unsafe { get_value(self.instance.get().plugin, p.id.0, &mut value) }.then_some(
                        ParamValue {
                            id: p.id,
                            plain: value,
                        },
                    )
                })
                .collect(),
        }
    }

    fn param_to_text(&self, id: ParamId, plain: f64) -> Option<String> {
        if self.ext_params.is_null() {
            return None;
        }
        let to_text = unsafe { (*self.ext_params).value_to_text }?;
        let mut buf = vec![0 as c_char; PARAM_TEXT_CAPACITY];
        unsafe {
            to_text(
                self.instance.get().plugin,
                id.0,
                plain,
                buf.as_mut_ptr(),
                buf.len() as u32,
            )
        }
        .then(|| from_char_array(&buf))
    }

    fn param_from_text(&self, id: ParamId, text: &str) -> Option<f64> {
        if self.ext_params.is_null() {
            return None;
        }
        let from_text = unsafe { (*self.ext_params).text_to_value }?;
        let c_text = CString::new(text).ok()?;
        let mut value = 0.0;
        unsafe {
            from_text(
                self.instance.get().plugin,
                id.0,
                c_text.as_ptr(),
                &mut value,
            )
        }
        .then_some(value)
    }

    fn set_param(&mut self, id: ParamId, plain: f64) -> Result<()> {
        if !self.params.iter().any(|p| p.id == id) {
            return Err(HostError::InvalidState("no such parameter".into()));
        }
        // CLAP has no setter: a value reaches the plugin only as an event, and
        // the only question is whether it rides a `flush` or the next block.
        let mut pending = self
            .pending_edits
            .lock()
            .map_err(|_| HostError::InvalidState("parameter queue poisoned".into()))?;
        if pending.len() == pending.capacity()
            && !pending.iter().any(|(existing, _)| *existing == id)
        {
            return Err(HostError::InvalidState("parameter queue full".into()));
        }
        pending.retain(|(existing, _)| *existing != id);
        pending.push((id, plain));
        drop(pending);
        self.flush_params(false);
        Ok(())
    }

    fn save_state(&self) -> Result<Vec<u8>> {
        if self.ext_state.is_null() {
            // A plugin with nothing to save is not an error; the wrapper stores
            // an empty blob and hands it back unchanged.
            return Ok(Vec::new());
        }
        let save = unsafe { (*self.ext_state).save }
            .ok_or_else(|| HostError::State("the plugin's state extension has no save".into()))?;
        let mut stream = OutStream::new();
        let raw = stream.as_raw();
        if !unsafe { save(self.instance.get().plugin, raw) } {
            return Err(HostError::State("clap_plugin_state::save failed".into()));
        }
        Ok(stream.into_bytes())
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        reclaim_main_thread();
        if self.instance.get().active.get() {
            return Err(HostError::InvalidState(
                "state restoration requires an inactive plugin".into(),
            ));
        }
        self.tick();
        if self.ext_state.is_null() {
            return if data.is_empty() {
                Ok(())
            } else {
                Err(HostError::State(
                    "the plugin has no state extension to load into".into(),
                ))
            };
        }
        let load = unsafe { (*self.ext_state).load }
            .ok_or_else(|| HostError::State("the plugin's state extension has no load".into()))?;
        let mut stream = InStream::new(data);
        let raw = stream.as_raw();
        self.rescan = Rescan::All;
        if !unsafe { load(self.instance.get().plugin, raw) } {
            return Err(HostError::State("clap_plugin_state::load failed".into()));
        }
        // The blob is newer than any edit made before it, so nothing may be
        // replayed over the top of it.
        self.flushed.clear();
        if let Ok(mut pending) = self.pending_edits.lock() {
            pending.clear();
        }
        self.refresh_metadata()?;
        Ok(())
    }

    fn latency_samples(&self) -> u32 {
        self.latency
    }

    fn activate_with_note_inputs(
        &mut self,
        config: AudioConfig,
        ports: Option<&[u16]>,
    ) -> Result<Processor> {
        config.validate()?;
        reclaim_main_thread();
        self.tick();
        if self.rescan != Rescan::None {
            return Err(HostError::InvalidState(
                "refresh metadata before activation".into(),
            ));
        }
        if self.instance.get().active.get() {
            return Err(HostError::InvalidState("plugin is already active".into()));
        }
        // Anything queued while inactive has to reach the plugin before it
        // starts, or the first block renders with the old values.
        self.flush_params(false);
        // And again on the first block, for a plugin that took the flush into
        // its parameter cache but not into its DSP. See `flushed`.
        {
            // Drained, not copied: this is a one-shot. Once the plugin has been
            // run, a value that arrived as an ordinary event during `process`
            // is newer than anything flushed before it, and replaying the old
            // one on the next activate would undo the user's last edit.
            let flushed = &mut self.flushed;
            if !flushed.is_empty()
                && let Ok(mut pending) = self.pending_edits.lock()
            {
                let additional = flushed
                    .iter()
                    .filter(|(id, _)| !pending.iter().any(|(queued, _)| queued == id))
                    .count();
                if additional > pending.capacity() - pending.len() {
                    return Err(HostError::InvalidState(
                        "activation parameter queue full".into(),
                    ));
                }
                for (id, plain) in flushed.drain(..) {
                    pending.retain(|(existing, _)| *existing != id);
                    if pending.len() < pending.capacity() {
                        pending.push((id, plain));
                    }
                }
            }
        }

        // A callback or flush may have requested a restart. Leave any new
        // callbacks queued until the next main-thread turn.
        self.apply_metadata(self.instance.get().host.take_metadata_requests());
        if self.rescan != Rescan::None {
            return Err(HostError::InvalidState(
                "refresh metadata before activation".into(),
            ));
        }
        let note_inputs = NoteInputs::bind(&self.ports.note_inputs, ports)?;
        let plan = bind_ports(&self.ports, &config)?;
        // Before `activate`, which is when CLAP allows it unconditionally.
        self.set_port_activation(&plan);
        self.set_render_mode(config.offline);

        let activate = unsafe { (*self.instance.get().plugin).activate }.ok_or_else(|| {
            HostError::Backend {
                context: "clap_plugin::activate is null".into(),
                code: 0,
            }
        })?;
        // Activate with minimum block size of 1 frame up to max_block_size.
        if !unsafe {
            activate(
                self.instance.get().plugin,
                config.sample_rate,
                1,
                config.max_block_size,
            )
        } {
            return Err(HostError::UnsupportedBusConfig(format!(
                "the plugin refused {} Hz with blocks up to {} frames",
                config.sample_rate, config.max_block_size
            )));
        }
        self.instance.get().active.set(true);

        // Voice counts often are not knowable until the plugin has a patch and
        // a sample rate — Surge XT answers `false` before that — so this is
        // re-read here as well as when the plugin says it changed.
        self.voices = unsafe { read_voice_info(self.instance.get().plugin, self.ext_voice_info) };

        // Latency is only meaningful once activated, which is why it is read
        // here rather than at construction.
        let latency = unsafe { read_latency(self.instance.get().plugin, self.ext_latency) };

        let started = match unsafe { (*self.instance.get().plugin).start_processing } {
            Some(start) => {
                let _guard = AudioThreadGuard::enter();
                unsafe { start(self.instance.get().plugin) }
            }
            None => true,
        };
        if !started {
            unsafe {
                if let Some(deactivate) = (*self.instance.get().plugin).deactivate {
                    deactivate(self.instance.get().plugin);
                }
            }
            self.instance.get().active.set(false);
            return Err(HostError::Backend {
                context: "clap_plugin::start_processing".into(),
                code: 0,
            });
        }

        self.latency = latency;
        self.context.latency_changed(latency);

        Ok(Processor::new(ClapProcessor::new(
            self.instance.get().plugin,
            config,
            plan,
            note_inputs,
            Ranges::of(&self.params),
            Arc::clone(&self.pending_edits),
            Arc::clone(&self.instance),
        )))
    }
}

impl Drop for ClapPlugin {
    fn drop(&mut self) {
        self.close_editor();
    }
}

struct ClapInstance {
    plugin: *const clap_plugin,
    active: Cell<bool>,
    host: Box<HostShim>,
    // The host callback and native instance must be gone before their code is unloaded.
    _module: Rc<ModuleInner>,
}

impl ClapInstance {
    fn deactivate(&self) {
        if self.active.get() {
            unsafe {
                {
                    let _guard = AudioThreadGuard::enter();
                    if let Some(stop) = (*self.plugin).stop_processing {
                        stop(self.plugin);
                    }
                }
                if let Some(deactivate) = (*self.plugin).deactivate {
                    deactivate(self.plugin);
                }
            }
            self.active.set(false);
        }
    }
}

impl Drop for ClapInstance {
    fn drop(&mut self) {
        self.deactivate();
        unsafe {
            if let Some(destroy) = (*self.plugin).destroy {
                destroy(self.plugin);
            }
        }
    }
}

/// How every declared port is wired for one activation.
#[derive(Debug)]
struct BindingPlan {
    inputs: Vec<(u16, Binding)>,
    outputs: Vec<(u16, Binding)>,
    /// Channels of silence needed for unwired input ports.
    silence_channels: usize,
    /// Channels of discard buffer needed for unused output ports.
    scratch_channels: usize,
}

/// Match the caller's requested configuration against what the plugin declares.
///
/// CLAP cannot be argued with — a port is the width it says it is — so a
/// mismatch on a bus the graph actually uses is refused here rather than
/// papered over. Silently adapting a width is how a compressor ends up ducking
/// against half a sidechain.
fn bind_ports(ports: &IoLayout, config: &AudioConfig) -> Result<BindingPlan> {
    let bind = |ports: &[BusInfo], main: u32, aux: plugin_host_api::AuxBuses, direction: &str| {
        let mut bindings = Vec::with_capacity(ports.len());
        let mut caller = 0;
        let mut scratch = 0;
        let mut widths = std::iter::once(main).chain(aux.iter().map(u32::from));
        for (index, port) in ports.iter().enumerate() {
            let wanted = widths.next().unwrap_or(0);
            // CLAP keeps the full port array even when the graph skips a bus.
            let binding = if wanted == 0 {
                let offset = scratch;
                scratch += usize::from(port.channels);
                Binding::Scratch(offset)
            } else if wanted == u32::from(port.channels) {
                let offset = caller;
                caller += usize::from(port.channels);
                Binding::Caller(offset)
            } else {
                return Err(HostError::UnsupportedBusConfig(format!(
                    "{direction} port {index} ({}) is {} channels, not {wanted}",
                    port.name, port.channels
                )));
            };
            bindings.push((port.channels, binding));
        }
        Ok((bindings, scratch))
    };

    let (inputs, silence_channels) = bind(
        &ports.inputs,
        config.input_channels,
        config.aux_inputs,
        "input",
    )?;
    if config.aux_inputs.len() > ports.inputs.len().saturating_sub(1) {
        return Err(HostError::UnsupportedBusConfig(format!(
            "the graph wired more aux inputs than the plugin's {} input port(s)",
            ports.inputs.len()
        )));
    }
    let (outputs, scratch_channels) = bind(
        &ports.outputs,
        config.output_channels,
        config.aux_outputs,
        "output",
    )?;
    if config.aux_outputs.len() > ports.outputs.len().saturating_sub(1) {
        return Err(HostError::UnsupportedBusConfig(format!(
            "the graph read more output buses than the plugin's {} output port(s)",
            ports.outputs.len()
        )));
    }

    // An effect the graph routed audio into that declares no output at all
    // cannot contribute anything, and every buffer below would be empty.
    if config.output_channels > 0 && ports.outputs.is_empty() {
        return Err(HostError::UnsupportedBusConfig(
            "the plugin declares no audio output port".into(),
        ));
    }

    Ok(BindingPlan {
        inputs,
        outputs,
        silence_channels,
        scratch_channels,
    })
}

/// CLAP requires a buffer for every declared port, including unwired ones.
/// Scratch storage supplies silence on input and discards unused output.
struct PortBuffers {
    bindings: Vec<(u16, Binding)>,
    buffers: Vec<clap_audio_buffer>,
    pointers: Vec<*mut f32>,
    scratch: Vec<f32>,
}

impl PortBuffers {
    fn new(bindings: Vec<(u16, Binding)>, scratch_channels: usize, frames: usize) -> Self {
        let channels = bindings.iter().map(|(width, _)| usize::from(*width)).sum();
        Self {
            buffers: bindings
                .iter()
                .map(|(width, _)| empty_buffer(*width))
                .collect(),
            bindings,
            pointers: vec![std::ptr::null_mut(); channels],
            scratch: vec![0.0; scratch_channels * frames],
        }
    }

    fn attach(&mut self, caller: *mut f32, frames: usize, is_input: bool) {
        let mut at = 0;
        for (&(width, binding), buffer) in self.bindings.iter().zip(&mut self.buffers) {
            let width = usize::from(width);
            let (base, offset) = match binding {
                Binding::Caller(offset) => (caller, offset),
                Binding::Scratch(offset) => (self.scratch.as_mut_ptr(), offset),
            };
            let channels = &mut self.pointers[at..at + width];
            for (channel, pointer) in channels.iter_mut().enumerate() {
                *pointer = base.wrapping_add((offset + channel) * frames);
            }
            buffer.data32 = channels.as_mut_ptr();
            // Inactive inputs must advertise constant silence. Output masks
            // belong to the plugin and may still describe the previous block.
            buffer.constant_mask = if is_input && matches!(binding, Binding::Scratch(_)) {
                every_channel(width)
            } else {
                0
            };
            at += width;
        }
    }
}

/// The audio thread only tries to lock the edit queue. Changes in the opposite
/// direction share one atomic flag with the main thread.
pub struct ClapProcessor {
    plugin: *const clap_plugin,
    config: AudioConfig,

    inputs: PortBuffers,
    outputs: PortBuffers,

    note_inputs: NoteInputs,
    in_events: InputEvents,
    out_events: OutputEvents,
    dirty: Arc<AtomicBool>,
    pending_edits: Arc<Mutex<Vec<(ParamId, f64)>>>,

    /// Samples processed since activation, which is what CLAP's `steady_time`
    /// means. `-1` would mean "the host does not know", and we do.
    steady_time: i64,
    /// Each parameter's range, for normalized values; see [`Ranges`].
    ranges: Ranges,
    instance: Arc<MainThread<ClapInstance>>,
}

// SAFETY: CLAP designates `process` as the audio-thread call; the whole point
// of splitting the main-thread and processor halves into two traits is that
// only this half crosses to that thread, and it is never shared with the
// main thread while it lives.
unsafe impl Send for ClapProcessor {}

impl ClapProcessor {
    fn new(
        plugin: *const clap_plugin,
        config: AudioConfig,
        plan: BindingPlan,
        note_inputs: NoteInputs,
        ranges: Ranges,
        pending_edits: Arc<Mutex<Vec<(ParamId, f64)>>>,
        instance: Arc<MainThread<ClapInstance>>,
    ) -> ClapProcessor {
        let frames = config.max_block_size as usize;
        ClapProcessor {
            plugin,
            config,
            note_inputs,
            inputs: PortBuffers::new(plan.inputs, plan.silence_channels, frames),
            outputs: PortBuffers::new(plan.outputs, plan.scratch_channels, frames),
            // The caller's stream, and room for the queued edits that go in
            // ahead of it.
            in_events: InputEvents::new(config.max_input_events as usize + MAX_EVENTS_PER_BLOCK),
            out_events: OutputEvents::new(MAX_EVENTS_PER_BLOCK),
            dirty: Arc::clone(&instance.get().host.dirty),
            pending_edits,
            steady_time: 0,
            ranges,
            instance,
        }
    }
}

/// Every parameter's declared range, sorted by id, taken at activate.
///
/// CLAP events carry plain values only, so a normalized one is mapped here, on
/// the audio thread: linearly across the range, and to the nearest step for a
/// stepped parameter, which is what a CLAP host's automation lane does.
struct Ranges(Vec<(ParamId, f64, f64, ParamFlags)>);

impl Ranges {
    fn of(params: &[ParamInfo]) -> Ranges {
        let mut ranges: Vec<_> = params
            .iter()
            .map(|p| (p.id, p.min, p.max, p.flags))
            .collect();
        ranges.sort_unstable_by_key(|r| r.0);
        Ranges(ranges)
    }

    fn writable(&self, id: ParamId) -> bool {
        self.0
            .binary_search_by_key(&id, |r| r.0)
            .is_ok_and(|index| !self.0[index].3.contains(ParamFlags::READONLY))
    }

    /// The plain value `normalized` stands for, or `None` for an id the
    /// plugin did not declare or a value that is not a number.
    fn plain(&self, id: ParamId, normalized: f64) -> Option<f64> {
        let index = self.0.binary_search_by_key(&id, |r| r.0).ok()?;
        let (_, min, max, flags) = self.0[index];
        if !normalized.is_finite() {
            return None;
        }
        let plain = min + normalized.clamp(0.0, 1.0) * (max - min);
        Some(if flags.contains(ParamFlags::STEPPED) {
            plain.round()
        } else {
            plain
        })
    }
}

impl Drop for ClapProcessor {
    fn drop(&mut self) {
        self.instance.get().deactivate();
    }
}

impl SubPluginProcessor for ClapProcessor {
    fn process(
        &mut self,
        buffers: &mut AudioBuffers<'_>,
        events: &[Event],
        context: &TimeContext,
        out_events: &mut EventSink,
    ) -> ProcessStatus {
        let events = match buffers.prepare_input(&self.config, events) {
            std::ops::ControlFlow::Continue(events) => events.as_slice(),
            std::ops::ControlFlow::Break(status) => return status,
        };
        let frames = buffers.frame_count();

        self.in_events.clear();
        self.out_events.clear();
        if !events.is_empty() {
            self.note_inputs.begin_batch();
        }

        // Main-thread edits go in first, at offset 0, so this block's own
        // event stream still overrides them.
        let mut pending = self.pending_edits.try_lock().ok();
        if let Some(pending) = pending.as_ref() {
            for &(id, plain) in pending.iter() {
                self.in_events.push_param(id, plain, 0);
            }
        }
        for event in events {
            match *event {
                Event::Param(plugin_host_api::ParamEvent::SetNormalized {
                    id,
                    target,
                    value,
                    sample_offset,
                }) => {
                    if let Some(value) = self.ranges.plain(id, value) {
                        self.in_events
                            .push(&Event::Param(plugin_host_api::ParamEvent::SetValue {
                                id,
                                target,
                                value,
                                sample_offset,
                            }));
                    }
                }
                Event::Note(note) => {
                    if self.note_inputs.push(note, &mut self.in_events).is_err() {
                        buffers.clear_output();
                        return ProcessStatus::Error;
                    }
                }
                _ => self.in_events.push(event),
            }
        }
        if self.in_events.overflowed {
            buffers.clear_output();
            return ProcessStatus::Error;
        }
        if let Some(pending) = pending.as_mut() {
            pending.clear();
        }
        drop(pending);

        let frame_len = frames as usize;
        self.inputs
            .attach(buffers.raw_input().as_ptr().cast_mut(), frame_len, true);
        self.outputs
            .attach(buffers.raw_output_mut().as_mut_ptr(), frame_len, false);

        let transport = to_transport(context, self.config.sample_rate);
        let in_raw = self.in_events.as_raw();
        let out_raw = self.out_events.as_raw();
        let data = clap_process {
            steady_time: self.steady_time,
            frames_count: frames,
            transport: &transport,
            audio_inputs: self.inputs.buffers.as_ptr(),
            audio_outputs: self.outputs.buffers.as_mut_ptr(),
            audio_inputs_count: self.inputs.buffers.len() as u32,
            audio_outputs_count: self.outputs.buffers.len() as u32,
            in_events: in_raw,
            out_events: out_raw,
        };

        let Some(process) = (unsafe { (*self.plugin).process }) else {
            buffers.clear_output();
            return ProcessStatus::Error;
        };
        let status: clap_process_status = {
            // Marks the thread for `clap.thread-check` for exactly the duration
            // of the call, which is what the format's annotation means.
            let _guard = AudioThreadGuard::enter();
            unsafe { process(self.plugin, &data) }
        };

        self.steady_time += i64::from(frames);
        if status != CLAP_PROCESS_ERROR && !events.is_empty() {
            self.note_inputs.commit_batch();
        }
        if self
            .out_events
            .drain_into(out_events, |id| self.ranges.writable(id))
        {
            self.dirty.store(true, Ordering::Release);
        }

        match status {
            CLAP_PROCESS_ERROR => {
                buffers.clear_output();
                ProcessStatus::Error
            }
            // Sleep indicates the plugin has completed rendering all audio tails.
            CLAP_PROCESS_SLEEP => ProcessStatus::Silent,
            _ => ProcessStatus::Continue,
        }
    }

    fn reset(&mut self) {
        // Unlike VST3, the format has a call for exactly this.
        if let Some(reset) = unsafe { (*self.plugin).reset } {
            let _guard = AudioThreadGuard::enter();
            unsafe { reset(self.plugin) };
        }
        self.note_inputs.reset();
        // `steady_time` keeps counting: CLAP requires it to advance by at
        // least the frames of every call, reset or not.
    }
}

/// A `constant_mask` naming every channel of a port `width` wide.
///
/// The mask has 64 bits and a port may declare more channels than that; the
/// ones past bit 63 cannot be marked, and a plain shift would overflow.
fn every_channel(width: usize) -> u64 {
    u32::try_from(width)
        .ok()
        .and_then(|width| 1u64.checked_shl(width))
        .map_or(u64::MAX, |bit| bit - 1)
}

fn empty_buffer(channels: u16) -> clap_audio_buffer {
    clap_audio_buffer {
        data32: std::ptr::null_mut(),
        // 32-bit float audio buffers. The graph's own buffers are f32, so offering
        // 64-bit would only add a conversion.
        data64: std::ptr::null_mut(),
        channel_count: u32::from(channels),
        latency: 0,
        constant_mask: 0,
    }
}

/// Every extension id `clap-sys` knows a name for, draft aliases included.
///
/// Taken from the bindings rather than written out here, so the spelling —
/// including the version suffixes CLAP puts in some ids, like
/// `clap.surround/4` — cannot drift from what plugins actually answer to.
///
/// Host-side ids are in the list too. A plugin has no reason to answer
/// `clap.log`, so if one ever does, that is worth seeing rather than hiding.
const KNOWN_EXTENSIONS: [&std::ffi::CStr; 46] = [
    clap_sys::ext::ambisonic::CLAP_EXT_AMBISONIC,
    clap_sys::ext::ambisonic::CLAP_EXT_AMBISONIC_COMPAT,
    clap_sys::ext::audio_ports::CLAP_EXT_AUDIO_PORTS,
    clap_sys::ext::audio_ports_activation::CLAP_EXT_AUDIO_PORTS_ACTIVATION,
    clap_sys::ext::audio_ports_activation::CLAP_EXT_AUDIO_PORTS_ACTIVATION_COMPAT,
    clap_sys::ext::audio_ports_config::CLAP_EXT_AUDIO_PORTS_CONFIG,
    clap_sys::ext::audio_ports_config::CLAP_EXT_AUDIO_PORTS_CONFIG_INFO,
    clap_sys::ext::audio_ports_config::CLAP_EXT_AUDIO_PORTS_CONFIG_INFO_COMPAT,
    clap_sys::ext::configurable_audio_ports::CLAP_EXT_CONFIGURABLE_AUDIO_PORTS,
    clap_sys::ext::configurable_audio_ports::CLAP_EXT_CONFIGURABLE_AUDIO_PORTS_COMPAT,
    clap_sys::ext::context_menu::CLAP_EXT_CONTEXT_MENU,
    clap_sys::ext::context_menu::CLAP_EXT_CONTEXT_MENU_COMPAT,
    clap_sys::ext::draft::extensible_audio_ports::CLAP_EXT_EXTENSIBLE_AUDIO_PORTS,
    clap_sys::ext::draft::resource_directory::CLAP_EXT_RESOURCE_DIRECTORY,
    clap_sys::ext::draft::transport_control::CLAP_EXT_TRANSPORT_CONTROL,
    clap_sys::ext::draft::triggers::CLAP_EXT_TRIGGERS,
    clap_sys::ext::draft::tuning::CLAP_EXT_TUNING,
    clap_sys::ext::draft::undo::CLAP_EXT_UNDO,
    clap_sys::ext::draft::undo::CLAP_EXT_UNDO_CONTEXT,
    clap_sys::ext::draft::undo::CLAP_EXT_UNDO_DELTA,
    clap_sys::ext::event_registry::CLAP_EXT_EVENT_REGISTRY,
    clap_sys::ext::gui::CLAP_EXT_GUI,
    clap_sys::ext::latency::CLAP_EXT_LATENCY,
    clap_sys::ext::log::CLAP_EXT_LOG,
    clap_sys::ext::note_name::CLAP_EXT_NOTE_NAME,
    clap_sys::ext::note_ports::CLAP_EXT_NOTE_PORTS,
    clap_sys::ext::param_indication::CLAP_EXT_PARAM_INDICATION,
    clap_sys::ext::param_indication::CLAP_EXT_PARAM_INDICATION_COMPAT,
    clap_sys::ext::params::CLAP_EXT_PARAMS,
    clap_sys::ext::posix_fd_support::CLAP_EXT_POSIX_FD_SUPPORT,
    clap_sys::ext::preset_load::CLAP_EXT_PRESET_LOAD,
    clap_sys::ext::preset_load::CLAP_EXT_PRESET_LOAD_COMPAT,
    clap_sys::ext::remote_controls::CLAP_EXT_REMOTE_CONTROLS,
    clap_sys::ext::remote_controls::CLAP_EXT_REMOTE_CONTROLS_COMPAT,
    clap_sys::ext::render::CLAP_EXT_RENDER,
    clap_sys::ext::state::CLAP_EXT_STATE,
    clap_sys::ext::state_context::CLAP_EXT_STATE_CONTEXT,
    clap_sys::ext::surround::CLAP_EXT_SURROUND,
    clap_sys::ext::surround::CLAP_EXT_SURROUND_COMPAT,
    clap_sys::ext::tail::CLAP_EXT_TAIL,
    clap_sys::ext::thread_check::CLAP_EXT_THREAD_CHECK,
    clap_sys::ext::thread_pool::CLAP_EXT_THREAD_POOL,
    clap_sys::ext::timer_support::CLAP_EXT_TIMER_SUPPORT,
    clap_sys::ext::track_info::CLAP_EXT_TRACK_INFO,
    clap_sys::ext::track_info::CLAP_EXT_TRACK_INFO_COMPAT,
    clap_sys::ext::voice_info::CLAP_EXT_VOICE_INFO,
];

/// Fetch one extension, or null.
///
/// # Safety
/// `plugin` must be a live, initialised instance.
unsafe fn extension<T>(plugin: *const clap_plugin, id: &std::ffi::CStr) -> *const T {
    match unsafe { (*plugin).get_extension } {
        Some(get) => unsafe { get(plugin, id.as_ptr()) }.cast::<T>(),
        None => std::ptr::null(),
    }
}

/// # Safety
/// `plugin` must be live; `ext` may be null.
unsafe fn read_latency(plugin: *const clap_plugin, ext: *const clap_plugin_latency) -> u32 {
    if ext.is_null() {
        return 0;
    }
    match unsafe { (*ext).get } {
        Some(get) => unsafe { get(plugin) },
        None => 0,
    }
}

/// Ask an instrument how many voices it has, if it will say.
///
/// # Safety
/// `plugin` must be live; `ext` may be null.
unsafe fn read_voice_info(
    plugin: *const clap_plugin,
    ext: *const clap_plugin_voice_info,
) -> Option<VoiceInfo> {
    if ext.is_null() {
        return None;
    }
    let get = unsafe { (*ext).get }?;
    let mut info = clap_voice_info {
        voice_count: 0,
        voice_capacity: 0,
        flags: 0,
    };
    // A plugin is allowed to answer "not right now" — Surge XT does while it
    // has no patch — and that is not the same as not implementing this.
    if !unsafe { get(plugin, &mut info) } {
        return None;
    }
    Some(VoiceInfo {
        count: info.voice_count,
        capacity: info.voice_capacity,
        overlapping_notes: info.flags & CLAP_VOICE_INFO_SUPPORTS_OVERLAPPING_NOTES != 0,
    })
}

/// Read the plugin's parameter list into the host parameter model.
///
/// # Safety
/// `plugin` must be live; `ext` may be null.
unsafe fn read_params(
    plugin: *const clap_plugin,
    ext: *const clap_plugin_params,
) -> Result<Vec<ParamInfo>> {
    if ext.is_null() {
        return Ok(Vec::new());
    }
    let (Some(count), Some(get_info)) = (unsafe { ((*ext).count, (*ext).get_info) }) else {
        return Err(HostError::InvalidState(
            "incomplete parameter extension".into(),
        ));
    };

    let total = unsafe { count(plugin) };
    let mut out = Vec::with_capacity(total as usize);
    for index in 0..total {
        let mut raw: clap_param_info = unsafe { std::mem::zeroed() };
        if !unsafe { get_info(plugin, index, &mut raw) } {
            return Err(HostError::InvalidState(
                "parameter enumeration failed".into(),
            ));
        }

        let mut flags = ParamFlags::NONE;
        flags.set(ParamFlags::STEPPED, raw.flags & CLAP_PARAM_IS_STEPPED != 0);
        flags.set(
            ParamFlags::PERIODIC,
            raw.flags & CLAP_PARAM_IS_PERIODIC != 0,
        );
        flags.set(ParamFlags::HIDDEN, raw.flags & CLAP_PARAM_IS_HIDDEN != 0);
        flags.set(
            ParamFlags::READONLY,
            raw.flags & CLAP_PARAM_IS_READONLY != 0,
        );
        flags.set(ParamFlags::BYPASS, raw.flags & CLAP_PARAM_IS_BYPASS != 0);
        // Map parameter automation and modulation flags.
        flags.set(
            ParamFlags::AUTOMATABLE,
            raw.flags & CLAP_PARAM_IS_AUTOMATABLE != 0,
        );
        flags.set(
            ParamFlags::MODULATABLE,
            raw.flags & CLAP_PARAM_IS_MODULATABLE != 0,
        );
        flags.set(
            ParamFlags::POLY_MODULATABLE,
            raw.flags
                & (CLAP_PARAM_IS_MODULATABLE_PER_NOTE_ID
                    | CLAP_PARAM_IS_MODULATABLE_PER_KEY
                    | CLAP_PARAM_IS_MODULATABLE_PER_CHANNEL)
                != 0,
        );

        out.push(ParamInfo {
            id: ParamId(raw.id),
            name: from_char_array(&raw.name),
            module: from_char_array(&raw.module),
            min: raw.min_value,
            max: raw.max_value,
            default: raw.default_value,
            flags,
        });
    }
    Ok(out)
}

/// # Safety
/// `plugin` must be live.
/// An active plugin permits only name updates on previously scanned ports.
unsafe fn read_ports(plugin: *const clap_plugin, known: Option<&IoLayout>) -> Result<IoLayout> {
    let ext = unsafe { extension::<clap_plugin_audio_ports>(plugin, CLAP_EXT_AUDIO_PORTS) };
    if ext.is_null() {
        return Ok(IoLayout::default());
    }
    let (Some(count), Some(get)) = (unsafe { ((*ext).count, (*ext).get) }) else {
        return Err(HostError::InvalidState(
            "incomplete audio port extension".into(),
        ));
    };

    let side = |is_input: bool, existing: Option<&[BusInfo]>| -> Result<Vec<BusInfo>> {
        let total = existing.map_or_else(
            || unsafe { count(plugin, is_input) },
            |ports| ports.len() as u32,
        );
        (0..total)
            .map(|index| {
                let mut raw: clap_audio_port_info = unsafe { std::mem::zeroed() };
                if !unsafe { get(plugin, index, is_input, &mut raw) } {
                    return Err(HostError::InvalidState(
                        "audio port enumeration failed".into(),
                    ));
                }
                let name = from_char_array(&raw.name[..CLAP_NAME_SIZE]);
                if let Some(ports) = existing {
                    return Ok(BusInfo {
                        name,
                        ..ports[index as usize]
                    });
                }
                Ok(BusInfo {
                    name,
                    channels: raw.channel_count.min(u32::from(u16::MAX)) as u16,
                    is_aux: raw.flags & CLAP_AUDIO_PORT_IS_MAIN == 0,
                })
            })
            .collect()
    };

    Ok(IoLayout {
        inputs: side(true, known.map(|ports| ports.inputs.as_slice()))?,
        outputs: side(false, known.map(|ports| ports.outputs.as_slice()))?,
        ..Default::default()
    })
}

/// # Safety
/// `plugin` must be live and inactive while its input and output lists are queried.
unsafe fn read_layout(plugin: *const clap_plugin) -> Result<IoLayout> {
    let mut layout = unsafe { read_ports(plugin, None) }?;
    let ext = unsafe { extension::<clap_plugin_note_ports>(plugin, CLAP_EXT_NOTE_PORTS) };
    if ext.is_null() {
        return Ok(layout);
    }
    let (Some(count), Some(get)) = (unsafe { ((*ext).count, (*ext).get) }) else {
        return Err(HostError::InvalidState(
            "incomplete note port extension".into(),
        ));
    };
    layout.emits_notes = unsafe { count(plugin, false) } != 0;
    for index in 0..unsafe { count(plugin, true) } {
        let mut raw: clap_note_port_info = unsafe { std::mem::zeroed() };
        if !unsafe { get(plugin, index, true, &mut raw) } {
            return Err(HostError::InvalidState(
                "note port enumeration failed".into(),
            ));
        }
        let supported = dialects(raw.supported_dialects);
        let preferred = dialects(raw.preferred_dialect);
        layout.note_inputs.push(NoteInput {
            id: Some(raw.id),
            channels: None,
            supported,
            preferred,
            routable: i16::try_from(index).is_ok()
                && (supported.contains(NoteDialects::CLAP)
                    || supported.contains(NoteDialects::MIDI)),
        });
    }
    Ok(layout)
}

#[derive(Clone, Copy, Default)]
struct NoteRoute {
    dialects: NoteDialects,
    // A native choke stops voices, but does not reset MIDI controllers.
    // One bit per channel for sustain and sostenuto, including half-pedaling.
    delivered: [u16; 2],
    staged: [u16; 2],
}

struct NoteInputs {
    routes: Vec<NoteRoute>,
    wildcard_ports: Vec<i16>,
    midi_only: bool,
}

impl NoteInputs {
    fn bind(inputs: &[NoteInput], ports: Option<&[u16]>) -> Result<Self> {
        let mut routes = vec![NoteRoute::default(); inputs.len()];
        if let Some(ports) = ports {
            for &port in ports {
                let index = usize::from(port);
                let Some(input) = inputs.get(index).filter(|input| input.routable) else {
                    return Err(HostError::UnsupportedBusConfig(format!(
                        "unavailable note input {port}"
                    )));
                };
                routes[index].dialects = input.supported;
            }
        } else {
            for (route, input) in routes.iter_mut().zip(inputs) {
                if input.routable {
                    route.dialects = input.supported;
                }
            }
        }

        // CLAP has no note-port activation command. A native wildcard would
        // reach deselected ports, so constrain it before entering the plugin.
        let mut wildcard_ports = Vec::new();
        let mut midi_only = false;
        for (index, route) in routes.iter().enumerate() {
            if route.dialects.contains(NoteDialects::CLAP) {
                if ports.is_some() {
                    wildcard_ports.push(index as i16);
                } else if wildcard_ports.is_empty() {
                    wildcard_ports.push(-1);
                }
            } else if route.dialects.contains(NoteDialects::MIDI) {
                midi_only = true;
            }
        }
        Ok(Self {
            routes,
            wildcard_ports,
            midi_only,
        })
    }

    // A choke must see earlier CCs in the batch, but an invalid release or
    // capacity error can still prevent the entire batch reaching the plugin.
    fn begin_batch(&mut self) {
        for route in &mut self.routes {
            route.staged = route.delivered;
        }
    }

    fn commit_batch(&mut self) {
        for route in &mut self.routes {
            route.delivered = route.staged;
        }
    }

    fn reset(&mut self) {
        for route in &mut self.routes {
            route.delivered = [0; 2];
            route.staged = [0; 2];
        }
    }

    fn push(&mut self, note: NoteEvent, events: &mut InputEvents) -> std::result::Result<(), ()> {
        if let NoteEvent::Choke {
            port,
            sample_offset,
        } = note
        {
            let Some(route) = self.routes.get_mut(port as usize) else {
                return Ok(());
            };
            let native = route.dialects.contains(NoteDialects::CLAP);
            if route.dialects.contains(NoteDialects::MIDI) {
                let [sustain, sostenuto] = std::mem::take(&mut route.staged);
                for channel in 0..16 {
                    let mut release = |cc| {
                        events.push(&Event::Note(NoteEvent::Midi {
                            port,
                            data: [0xb0 | channel, cc, 0],
                            sample_offset,
                        }));
                    };
                    if !native || sustain & (1 << channel) != 0 {
                        release(64);
                    }
                    if !native || sostenuto & (1 << channel) != 0 {
                        release(66);
                    }
                    if !native {
                        release(123);
                        release(120);
                    }
                }
            }
            if native {
                events.push(&Event::Note(note));
            }
        } else if note.port() == -1 {
            if self.midi_only && matches!(note, NoteEvent::NoteOff { .. }) {
                return Err(());
            }
            if matches!(
                note,
                NoteEvent::NoteOff { .. } | NoteEvent::Expression { .. }
            ) {
                for &port in &self.wildcard_ports {
                    events.push(&Event::Note(note.with_port(port)));
                    if events.overflowed {
                        return Err(());
                    }
                }
            }
        } else if let Some(note) = note_for_input(note, &mut self.routes)? {
            events.push(&Event::Note(note));
        }
        Ok(())
    }
}

// A wildcard release can address several voices. Dropping it strands keys,
// and masking it into a MIDI address releases a different voice. The caller
// resets held notes on an error, before accepting another block.
fn note_for_input(
    note: NoteEvent,
    inputs: &mut [NoteRoute],
) -> std::result::Result<Option<NoteEvent>, ()> {
    let port = note.port();
    let Some(input) = inputs.get_mut(port as usize) else {
        return Ok(None);
    };
    let supported = input.dialects;
    if matches!(note, NoteEvent::NoteEnd { .. }) {
        return Ok(None);
    }
    // Native delivery keeps the ID used for expression and voice completion.
    if supported.contains(NoteDialects::CLAP)
        && matches!(
            note,
            NoteEvent::NoteOn { .. } | NoteEvent::NoteOff { .. } | NoteEvent::Expression { .. }
        )
    {
        return Ok(Some(note));
    }
    if !supported.contains(NoteDialects::MIDI) {
        return Ok(None);
    }
    if note.channel().is_some_and(|ch| !(0..16).contains(&ch))
        || note.key().is_some_and(|key| !(0..128).contains(&key))
    {
        return if matches!(note, NoteEvent::NoteOff { .. }) {
            Err(())
        } else {
            Ok(None)
        };
    }
    let Some(data) = note.to_midi() else {
        return Ok(None);
    };
    if supported.contains(NoteDialects::CLAP)
        && let [status @ 0xb0..=0xbf, cc @ (64 | 66), value] = data
    {
        let channels = &mut input.staged[usize::from(cc == 66)];
        let bit = 1 << (status & 0x0f);
        if value == 0 {
            *channels &= !bit;
        } else {
            *channels |= bit;
        }
    }
    Ok(Some(NoteEvent::Midi {
        port,
        data,
        sample_offset: note.sample_offset(),
    }))
}

fn dialects(bits: u32) -> NoteDialects {
    let mut result = NoteDialects::NONE;
    for (bit, dialect) in [
        (CLAP_NOTE_DIALECT_CLAP, NoteDialects::CLAP),
        (CLAP_NOTE_DIALECT_MIDI, NoteDialects::MIDI),
        (CLAP_NOTE_DIALECT_MIDI_MPE, NoteDialects::MIDI_MPE),
        (CLAP_NOTE_DIALECT_MIDI2, NoteDialects::MIDI2),
    ] {
        result.set(dialect, bits & bit != 0);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_host_api::AuxBuses;

    /// A lost GUI is acknowledged once without hiding it or closing its replacement.
    #[cfg(windows)]
    #[test]
    fn close_notifications_belong_to_one_editor() {
        use clap_sys::ext::gui::clap_host_gui;
        use plugin_test_support::{CLAP, library};
        use std::sync::atomic::AtomicUsize;

        struct Host;
        impl HostContext for Host {
            fn host_name(&self) -> &str {
                "gui test"
            }
            fn request_restart(&self, _: RestartReason) {}
        }

        static HIDES: AtomicUsize = AtomicUsize::new(0);
        static DESTROYS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn hide(_: *const clap_plugin) -> bool {
            HIDES.fetch_add(1, Ordering::Relaxed);
            true
        }
        unsafe extern "C" fn destroy(plugin: *const clap_plugin) {
            DESTROYS.fetch_add(1, Ordering::Relaxed);
            let gui = unsafe { extension::<clap_plugin_gui>(plugin, CLAP_EXT_GUI) };
            unsafe { (*gui).destroy.unwrap()(plugin) };
        }

        let module = Module::open(library(CLAP)).unwrap();
        let instance =
            ClapPlugin::create(&module, "dev.audio-graph.clap-test-plugin", Arc::new(Host))
                .unwrap();
        let gui = clap_plugin_gui {
            hide: Some(hide),
            destroy: Some(destroy),
            ..unsafe { *instance.ext_gui }
        };
        // The instrumented vtable must outlive the plugin even on a failed assertion.
        let mut plugin = instance;
        plugin.ext_gui = &raw const gui;
        let host = plugin.instance.get().host.raw();
        let callbacks = unsafe { (*host).get_extension.unwrap()(host, CLAP_EXT_GUI.as_ptr()) };
        let callbacks = unsafe { &*callbacks.cast::<clap_host_gui>() };
        let closed = |destroyed| unsafe { callbacks.closed.unwrap()(host, destroyed) };
        let owner = std::ptr::null_mut();

        plugin.open_editor(owner).unwrap();
        let size = plugin.editor_window().unwrap().client_size();
        unsafe { callbacks.request_resize.unwrap()(host, 640, 480) };
        closed(true);
        closed(false);
        plugin.open_editor(owner).unwrap();
        plugin.tick();
        assert_eq!(plugin.editor_window().unwrap().client_size(), size);
        assert_eq!(HIDES.load(Ordering::Relaxed), 0);
        assert_eq!(DESTROYS.load(Ordering::Relaxed), 1);

        closed(false);
        plugin.tick();
        assert!(!plugin.editor_is_open());
        assert_eq!(HIDES.load(Ordering::Relaxed), 1);
        assert_eq!(DESTROYS.load(Ordering::Relaxed), 2);

        plugin.open_editor(owner).unwrap();
        closed(true);
        drop(plugin);
        assert_eq!(HIDES.load(Ordering::Relaxed), 1);
        assert_eq!(DESTROYS.load(Ordering::Relaxed), 3);
    }

    /// An unavailable port or dialect must never play a key on the first port.
    #[test]
    fn midi_conversion_is_scoped_to_the_addressed_input() {
        let mut inputs =
            [NoteDialects::CLAP, NoteDialects::MIDI, NoteDialects::MIDI2].map(|dialects| {
                NoteRoute {
                    dialects,
                    ..Default::default()
                }
            });
        let off = |port, key| NoteEvent::NoteOff {
            port,
            key,
            channel: 4,
            note_id: Some(6),
            velocity: 0.,
            sample_offset: 9,
        };
        assert_eq!(
            note_for_input(off(0, 60), &mut inputs),
            Ok(Some(off(0, 60)))
        );
        assert_eq!(
            note_for_input(off(1, 60), &mut inputs),
            Ok(Some(NoteEvent::Midi {
                port: 1,
                data: [0x84, 60, 0],
                sample_offset: 9
            }))
        );
        assert!(note_for_input(off(1, -1), &mut inputs).is_err());
        for note in [off(2, 60), off(3, 60)] {
            assert_eq!(note_for_input(note, &mut inputs), Ok(None));
        }
    }

    /// A partial selection expands wildcards once per selected CLAP input, within the fixed event capacity.
    #[test]
    fn sparse_wildcards_keep_native_port_numbers() {
        let native = NoteInput {
            supported: NoteDialects::CLAP,
            routable: true,
            ..Default::default()
        };
        let midi = NoteInput {
            supported: NoteDialects::MIDI,
            routable: true,
            ..Default::default()
        };
        let inputs = [native, midi, native, NoteInput::default()];
        assert!(NoteInputs::bind(&inputs, Some(&[3])).is_err());
        let mut all = NoteInputs::bind(&inputs, None).unwrap();
        assert_eq!(all.wildcard_ports, [-1]);
        let release = NoteEvent::NoteOff {
            note_id: None,
            port: -1,
            channel: -1,
            key: -1,
            velocity: 0.,
            sample_offset: 0,
        };
        let mut events = InputEvents::new(1);
        assert!(all.push(release, &mut events).is_err());
        let mut sparse = NoteInputs::bind(&inputs, Some(&[2, 0, 2])).unwrap();
        assert_eq!(sparse.wildcard_ports, [0, 2]);
        let expression = NoteEvent::Expression {
            note_id: None,
            port: -1,
            channel: -1,
            key: -1,
            expression: plugin_host_api::NoteExpression::Volume,
            value: 0.5,
            sample_offset: 0,
        };
        assert!(sparse.push(expression, &mut events).is_err());
        assert!(events.overflowed);
    }

    /// A native choke silences voices but cannot lift MIDI pedals held on that input.
    #[test]
    fn a_native_choke_lifts_only_the_addressed_inputs_held_pedals() {
        use clap_sys::events::{CLAP_EVENT_MIDI, CLAP_EVENT_NOTE_CHOKE, clap_event_midi};

        let native = NoteInput {
            supported: NoteDialects::CLAP,
            routable: true,
            ..Default::default()
        };
        let both = NoteInput {
            supported: NoteDialects::CLAP | NoteDialects::MIDI,
            ..native
        };
        let mut inputs = NoteInputs::bind(&[native, both, both], None).unwrap();
        let mut events = InputEvents::new(8);
        inputs.begin_batch();
        for (port, data) in [
            (0, [0xb0, 64, 127]),
            (1, [0xb2, 64, 127]),
            (1, [0xb2, 66, 127]),
            (1, [0xb2, 66, 0]),
            (1, [0xbf, 66, 127]),
            (2, [0xb0, 66, 127]),
        ] {
            let cc = NoteEvent::from_midi(port, data, 0);
            inputs.push(cc, &mut events).unwrap();
        }
        inputs.commit_batch();

        let choke = |port| NoteEvent::Choke {
            port,
            sample_offset: 3,
        };
        let mut one = InputEvents::new(1);
        inputs.begin_batch();
        inputs.push(choke(1), &mut one).unwrap();
        assert!(one.overflowed);

        for (port, expected) in [
            (1, &[[0xb2, 64, 0], [0xbf, 66, 0]][..]),
            (1, &[]),
            (0, &[]),
            (2, &[[0xb0, 66, 0]]),
        ] {
            events.clear();
            inputs.begin_batch();
            inputs.push(choke(port), &mut events).unwrap();
            inputs.commit_batch();
            let raw = events.as_raw();
            // The list owns the events until the next clear.
            unsafe {
                assert_eq!((*raw).size.unwrap()(raw) as usize, expected.len() + 1);
                let get = (*raw).get.unwrap();
                for (i, data) in expected.iter().enumerate() {
                    let header = get(raw, i as u32);
                    assert_eq!((*header).type_, CLAP_EVENT_MIDI);
                    let midi = &*header.cast::<clap_event_midi>();
                    assert_eq!(
                        (midi.port_index, midi.header.time, midi.data),
                        (port as u16, 3, *data)
                    );
                }
                assert_eq!(
                    (*get(raw, expected.len() as u32)).type_,
                    CLAP_EVENT_NOTE_CHOKE
                );
            }
        }

        events.clear();
        inputs.begin_batch();
        let held = NoteEvent::from_midi(1, [0xb2, 64, 127], 0);
        inputs.push(held, &mut events).unwrap();
        inputs.commit_batch();
        inputs.reset();
        inputs.begin_batch();
        one.clear();
        inputs.push(choke(1), &mut one).unwrap();
        assert!(!one.overflowed);
    }

    fn port(name: &str, channels: u16, is_main: bool) -> BusInfo {
        BusInfo {
            name: name.into(),
            channels,
            is_aux: !is_main,
        }
    }

    fn stereo_effect() -> IoLayout {
        IoLayout {
            inputs: vec![port("Main", 2, true), port("Sidechain", 2, false)],
            outputs: vec![port("Main", 2, true)],
            ..Default::default()
        }
    }

    /// A port too wide for the mask marks all 64 channels it can name, rather than overflowing.
    #[test]
    fn the_constant_mask_saturates_at_its_width() {
        assert_eq!(every_channel(0), 0);
        assert_eq!(every_channel(2), 0b11);
        assert_eq!(every_channel(64), u64::MAX);
        assert_eq!(every_channel(65), u64::MAX);
    }

    /// A normalized value lands linearly across the range, on a step for a stepped parameter.
    #[test]
    fn normalized_values_map_across_the_declared_range() {
        let param = |id, min, max, flags| ParamInfo {
            id: ParamId(id),
            name: String::new(),
            module: String::new(),
            min,
            max,
            default: min,
            flags,
        };
        let ranges = Ranges::of(&[
            param(7, -12.0, 12.0, ParamFlags::STEPPED),
            param(2, 20.0, 220.0, ParamFlags::NONE),
            param(3, 0.0, 1.0, ParamFlags::READONLY),
        ]);
        assert!(ranges.writable(ParamId(7)));
        assert!(!ranges.writable(ParamId(3)));
        assert!(!ranges.writable(ParamId(4)));
        assert_eq!(ranges.plain(ParamId(2), 0.25), Some(70.0));
        assert_eq!(ranges.plain(ParamId(2), 2.0), Some(220.0));
        assert_eq!(ranges.plain(ParamId(7), 0.52), Some(0.0));
        assert_eq!(ranges.plain(ParamId(7), 1.0), Some(12.0));
        assert_eq!(ranges.plain(ParamId(4), 0.5), None);
        assert_eq!(ranges.plain(ParamId(2), f64::NAN), None);
    }

    /// An unwired sidechain still occupies its full width in the process input array.
    #[test]
    fn an_unwired_sidechain_still_gets_memory() {
        let plan = bind_ports(&stereo_effect(), &AudioConfig::default()).expect("bind");
        assert_eq!(plan.inputs[0].1, Binding::Caller(0));
        assert_eq!(plan.inputs[1].1, Binding::Scratch(0));
        assert_eq!(plan.silence_channels, 2);
        assert_eq!(plan.outputs[0].1, Binding::Caller(0));
    }

    #[test]
    fn a_wired_sidechain_reads_the_callers_region() {
        let config = AudioConfig {
            aux_inputs: AuxBuses::new(&[2]),
            ..AudioConfig::default()
        };
        let plan = bind_ports(&stereo_effect(), &config).expect("bind");
        // The caller's input region is main-then-aux, packed.
        assert_eq!(plan.inputs[0].1, Binding::Caller(0));
        assert_eq!(plan.inputs[1].1, Binding::Caller(2));
        assert_eq!(plan.silence_channels, 0);
    }

    /// Unwired ports keep their native indices without consuming caller channels in either direction.
    #[test]
    fn scratch_and_caller_offsets_advance_independently() {
        let ports = vec![
            port("Main", 2, true),
            port("Aux", 1, false),
            port("Unused", 2, false),
        ];
        let layout = IoLayout {
            inputs: ports.clone(),
            outputs: ports,
            ..Default::default()
        };
        let config = AudioConfig {
            input_channels: 0,
            aux_inputs: AuxBuses::new(&[1]),
            aux_outputs: AuxBuses::new(&[1]),
            ..AudioConfig::default()
        };
        let plan = bind_ports(&layout, &config).unwrap();
        assert_eq!(plan.inputs[1].1, Binding::Caller(0));
        assert_eq!(plan.inputs[2].1, Binding::Scratch(2));
        assert_eq!(plan.outputs[1].1, Binding::Caller(2));
        assert_eq!(plan.outputs[2].1, Binding::Scratch(0));
    }

    /// Port pointers follow the current block stride and only silent inputs start out constant.
    #[test]
    fn short_blocks_rebind_both_caller_and_scratch_channels() {
        let mut samples = [0.0; 16];
        let caller = samples.as_mut_ptr();
        let mut ports = PortBuffers::new(
            vec![(2, Binding::Caller(0)), (2, Binding::Scratch(0))],
            2,
            8,
        );
        for frames in [8, 3] {
            ports.attach(caller, frames, true);
            assert_eq!(ports.pointers[1], caller.wrapping_add(frames));
            assert_eq!(
                ports.pointers[3],
                ports.scratch.as_mut_ptr().wrapping_add(frames)
            );
            assert_eq!(ports.buffers[0].constant_mask, 0);
            assert_eq!(ports.buffers[1].constant_mask, 0b11);
            ports.attach(caller, frames, false);
            assert_eq!(ports.buffers[1].constant_mask, 0);
        }
    }

    #[test]
    fn a_width_the_plugin_does_not_have_is_refused() {
        let mono = IoLayout {
            inputs: vec![port("Main", 1, true)],
            outputs: vec![port("Main", 1, true)],
            ..Default::default()
        };
        // Adapting silently is how half a buffer ends up uninitialised; the
        // VST3 backend refuses the same case.
        let err = bind_ports(&mono, &AudioConfig::default()).unwrap_err();
        assert!(matches!(err, HostError::UnsupportedBusConfig(_)), "{err:?}");
    }

    #[test]
    fn an_instrument_with_no_input_port_is_fine() {
        let instrument = IoLayout {
            inputs: Vec::new(),
            outputs: vec![port("Main", 2, true)],
            ..Default::default()
        };
        let config = AudioConfig {
            input_channels: 0,
            ..AudioConfig::default()
        };
        let plan = bind_ports(&instrument, &config).expect("bind");
        assert!(plan.inputs.is_empty());
        assert_eq!(plan.outputs[0].1, Binding::Caller(0));
    }

    #[test]
    fn extra_output_ports_are_written_somewhere_harmless() {
        let two_out = IoLayout {
            inputs: vec![port("Main", 2, true)],
            outputs: vec![port("Main", 2, true), port("Aux", 2, false)],
            ..Default::default()
        };
        let plan = bind_ports(&two_out, &AudioConfig::default()).expect("bind");
        assert_eq!(plan.outputs[1].1, Binding::Scratch(0));
        assert_eq!(plan.scratch_channels, 2);
    }

    #[test]
    fn wiring_an_aux_the_plugin_lacks_is_refused() {
        let plain = IoLayout {
            inputs: vec![port("Main", 2, true)],
            outputs: vec![port("Main", 2, true)],
            ..Default::default()
        };
        let config = AudioConfig {
            aux_inputs: AuxBuses::new(&[2]),
            ..AudioConfig::default()
        };
        assert!(bind_ports(&plain, &config).is_err());
    }
}
