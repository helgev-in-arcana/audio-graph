//! Instantiating and driving a VST3 plugin instance.
//!
//! The VST3 lifecycle is sequence-sensitive:
//!
//! ```text
//! createInstance(IComponent) -> getControllerClassId -> initialize(host)
//!   -> createInstance(IEditController) -> initialize(host)
//!   -> setComponentHandler -> connect(IConnectionPoint pair)
//!   -> component.getState -> controller.setComponentState
//!   -> setBusArrangements -> setupProcessing -> activateBus
//!   -> setActive(true) -> setProcessing(true) -> process...
//! ```
//!
//! Getting any of it out of order produces failures that surface much later, so
//! the whole sequence lives in one place and is expressed through the two-trait
//! split: [`Vst3Plugin`] is the main-thread half, and `activate` yields the
//! audio-thread half by value, so a processor cannot exist before the sequence
//! has run.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use plugin_host_api::{
    AudioBuffers, AudioConfig, Capabilities, Event, EventSink, HostContext, HostError, MainThread,
    ParamFlags, ParamId, ParamInfo, ParamInterpolation, ParamSnapshot, ParamValue as ApiParamValue,
    ProcessStatus, Processor, Result, SubPluginMain, SubPluginProcessor, TimeContext,
    reclaim_main_thread,
};
use vst3::Steinberg::Vst::{
    AudioBusBuffers, IAudioProcessor, IAudioProcessorTrait, IComponent, IComponentHandler,
    IComponentTrait, IConnectionPoint, IConnectionPointTrait, IEditController,
    IEditControllerTrait, IEventList, IParameterChanges, ParameterInfo, ProcessData, ProcessSetup,
    SpeakerArrangement, String128, TChar,
};
// Named only so `Vst3Plugin::interfaces` can ask for them by type; none of
// these are called.
use vst3::Steinberg::Vst::{
    IAudioPresentationLatency, IAutomationState, IEditController2, IEditControllerHostEditing,
    IKeyswitchController, IMidiMapping, INoteExpressionController,
    INoteExpressionPhysicalUIMapping, IParameterFunctionName, IPrefetchableSupport,
    IProcessContextRequirements, IProgramListData, IUnitData, IUnitInfo,
    IXmlRepresentationController,
};
// Nested one level deeper than the rest, hence its own import.
use vst3::Steinberg::Vst::ChannelContext::IInfoListener;
use vst3::Steinberg::{
    FUnknown, IPluginBaseTrait, IPluginFactoryTrait, TUID, kNotImplemented, kResultFalse,
    kResultOk, kResultTrue,
};
use vst3::{ComPtr, ComWrapper, Interface};

use crate::cid::Cid;
use crate::host_app::{ComponentHandler, HostApplication, PendingChanges};

use crate::midi_map::MidiMap;
use crate::module::{Module, ModuleInner};
use crate::param_map::ParamMap;
use crate::param_sync::ParamFeedback;
use crate::process_io::{EventList, InputChanges, ParameterChanges};
use crate::stream::MemoryStream;
use crate::util::{from_char16, to_char16};
use crate::vst_events;

/// Per-block capacity limits for the containers the host fills on its own
/// account: how many distinct parameters one call can touch, and the plugin's
/// output. What a caller hands `process` is sized by the caller, through
/// [`AudioConfig::max_input_events`].
const MAX_PARAM_QUEUES: usize = 512;
const MAX_POINTS_PER_PARAM: usize = 512;
const MAX_EVENTS_PER_BLOCK: usize = 2048;

/// A loaded, initialised VST3 plugin instance. Main thread only.
pub struct Vst3Plugin {
    instance: Arc<MainThread<Vst3Instance>>,
    _main_thread: std::marker::PhantomData<Rc<()>>,

    params: Vec<ParamInfo>,
    /// The conversion table for `params`, built at the first activation that
    /// needs it and kept until the parameters' ranges change.
    ///
    /// Building it asks the controller for dozens of points per parameter,
    /// and a plugin is free to answer slowly: one with 2359 continuous
    /// parameters takes about 0.4 ms a call, which rebuilt at every
    /// activation stalled the main thread for half a minute each time.
    param_map: Option<Arc<ParamMap>>,
    io: plugin_host_api::IoLayout,
    event_channels: Vec<u16>,
    metadata_dirty: bool,
    metadata_structural: bool,
    /// Normalized main-thread edits waiting to be delivered to the processor.
    ///
    /// VST3 splits a plugin in two, and `IEditController::setParamNormalized`
    /// only reaches one half. The processor learns values solely through the
    /// change list in `process`, so an edit made from the main thread has to be
    /// queued for the next block — otherwise `IComponent::getState` saves a
    /// value the processor never had, and the preset is silently wrong.
    ///
    /// `Mutex` is safe on the audio side because the processor only ever
    /// *tries* to lock: an edit that loses the race is delivered one block
    /// later rather than blocking the callback.
    pending: Arc<Mutex<PendingChanges>>,
    feedback: Arc<ParamFeedback>,
    latency: u32,
    /// Whether a view could be created, once one has been tried; see `has_editor`.
    editor_probe: Cell<Option<bool>>,
    context: Arc<dyn HostContext>,
}

impl Vst3Plugin {
    /// Deliver recorded requests outside native callbacks, on the owning thread.
    pub fn tick(&mut self) {
        self.apply_restart_requests();
        if self.instance.get()._handler.take_dirty() {
            self.context.state_changed();
        }
        if let Some(controller) = self.instance.get().controller.as_ref() {
            self.feedback.drain(|id, value| {
                let queued = self
                    .pending
                    .lock()
                    .is_ok_and(|pending| pending.edits.iter().any(|(other, _)| *other == id));
                if !queued {
                    unsafe { controller.setParamNormalized(id.0, value) };
                }
            });
            for (id, normalized) in self.instance.get()._handler.take_edits() {
                let plain = self.to_plain(controller, id, normalized);
                self.context.param_edited(id, plain);
            }
        }
    }

    fn midi_map(&self) -> MidiMap {
        MidiMap::build(
            self.instance
                .get()
                .controller
                .as_ref()
                .and_then(|c| c.cast::<IMidiMapping>())
                .as_ref(),
            &self.event_channels,
        )
    }

    fn apply_restart_requests(&mut self) {
        use plugin_host_api::RestartReason;
        use vst3::Steinberg::Vst::RestartFlags_::{
            kIoChanged, kIoTitlesChanged, kLatencyChanged, kMidiCCAssignmentChanged,
            kParamTitlesChanged, kParamValuesChanged,
        };
        let mut flags = self.instance.get()._handler.take_restart_requests();
        // Some plugins announce a latency change from every activation, with
        // the latency they already had. Believing it means deactivating to
        // read the new number, and reactivating announces it again: a restart
        // of the whole plugin on every tick for as long as it is loaded. So an
        // active plugin is asked first, and a latency that has not moved is not
        // a change. An inactive one is asked at its next activation anyway.
        if flags & kLatencyChanged != 0
            && self.instance.get().active.get()
            && unsafe { self.instance.get().processor.getLatencySamples() } == self.latency
        {
            flags &= !kLatencyChanged;
        }
        if flags & kMidiCCAssignmentChanged != 0 && self.instance.get().active.get() {
            // Query the controller outside the lock: it can call the handler back.
            let midi = self.midi_map();
            if let Ok(mut pending) = self.pending.lock() {
                pending.midi = midi;
                pending.midi_changed = true;
            }
        }
        if flags & kParamValuesChanged != 0 {
            // Native value invalidation supersedes feedback collected before the notification.
            self.feedback.drain(|_, _| {});
        }
        self.metadata_dirty |=
            flags & (kIoChanged | kIoTitlesChanged | kLatencyChanged | kParamTitlesChanged) != 0;
        self.metadata_structural |= flags & (kIoChanged | kLatencyChanged) != 0;
        for (flag, reason) in [
            (kParamValuesChanged, RestartReason::ParamValues),
            (kParamTitlesChanged, RestartReason::ParamTitles),
            (kLatencyChanged, RestartReason::Latency),
            (kIoChanged | kIoTitlesChanged, RestartReason::IoConfig),
        ] {
            if flags & flag != 0 {
                self.context.request_restart(reason);
            }
        }
    }

    /// Create and fully initialise the class `cid` from `module`.
    pub fn create(module: &Module, cid: Cid, context: Arc<dyn HostContext>) -> Result<Vst3Plugin> {
        // Module-scoped, not instance-scoped: the factory retains the pointer
        // it is given via setHostContext for the module's whole lifetime. On
        // Linux this is also where a plugin picks up the run loop, which has to
        // outlive any editor.
        let host_app = module.host_application(context.host_name());
        let host_unknown = com_ref_ptr::<_, FUnknown>(&host_app);

        let component = create_instance::<IComponent>(module, cid.to_tuid())?;
        let mut controller_cid = [0; 16];
        let controller_cid = (unsafe { component.getControllerClassId(&mut controller_cid) }
            == kResultOk
            && controller_cid != [0; 16])
            .then_some(controller_cid);
        check(
            unsafe { component.initialize(host_unknown) },
            "IComponent::initialize",
        )?;
        let component = InitializedComponent(component);

        let processor = component
            .cast::<IAudioProcessor>()
            .ok_or_else(|| HostError::Backend {
                context: "IComponent does not implement IAudioProcessor".into(),
                code: 0,
            })?;

        let pending = Arc::new(Mutex::new(PendingChanges {
            edits: Vec::with_capacity(MAX_PARAM_QUEUES),
            ..Default::default()
        }));
        let handler = ComponentHandler::new(Arc::clone(&pending));
        let (controller, controller_is_separate) =
            Self::create_controller(module, &component, controller_cid, host_unknown, &handler)?;
        // Only meaningful between two distinct objects. A single object
        // implementing both interfaces would be connected to itself, which
        // plugins do not expect and at least one corrupts its heap over.
        let connection = if controller_is_separate {
            Self::connect(&component, controller.as_ref())
        } else {
            None
        };

        // The controller starts out knowing nothing about the processor's
        // state, so the initial state has to be handed across explicitly.
        if let Some(ctrl) = &controller {
            let stream = MemoryStream::empty();
            let stream_ptr = com_ref_ptr::<_, vst3::Steinberg::IBStream>(&stream);
            if unsafe { component.getState(stream_ptr) } == kResultOk {
                stream.rewind();
                unsafe { ctrl.setComponentState(stream_ptr) };
            }
        }

        let mut loaded = Vst3Plugin {
            _main_thread: std::marker::PhantomData,
            instance: Arc::new(MainThread::new(Vst3Instance {
                connection,
                controller,
                processor,
                component,
                _handler: handler,
                _host_app: host_app,
                _module: module.handle(),
                controller_is_separate,
                active: Cell::new(false),
            })),
            params: Vec::new(),
            param_map: None,
            io: plugin_host_api::IoLayout::default(),
            event_channels: Vec::new(),
            metadata_dirty: false,
            metadata_structural: false,
            pending,
            feedback: Arc::new(ParamFeedback::new(&[])),
            latency: 0,
            editor_probe: Cell::new(None),
            context,
        };
        loaded.params = loaded
            .instance
            .get()
            .controller
            .as_ref()
            .map(read_params)
            .transpose()?
            .unwrap_or_default();
        loaded.io = loaded.read_io_layout()?;
        Ok(loaded)
    }

    fn create_controller(
        module: &Module,
        component: &ComPtr<IComponent>,
        controller_cid: Option<TUID>,
        host_unknown: *mut FUnknown,
        handler: &ComWrapper<ComponentHandler>,
    ) -> Result<(Option<ComPtr<IEditController>>, bool)> {
        // Two legal shapes: a separate controller class, or one object
        // implementing both interfaces. A host that handles only the first
        // fails on a large fraction of real plugins.
        let (controller, is_separate) = if let Some(controller_cid) = controller_cid {
            match create_instance::<IEditController>(module, controller_cid) {
                Ok(ctrl) => {
                    check(
                        unsafe { ctrl.initialize(host_unknown) },
                        "IEditController::initialize",
                    )?;
                    (Some(ctrl), true)
                }
                // A missing controller class is survivable: audio still works,
                // only parameters and the editor are lost. Refusing to load
                // would be worse for the user than a degraded load.
                Err(e) => {
                    log::warn!("controller class could not be created: {e}");
                    (None, false)
                }
            }
        } else {
            // Same object wearing both interfaces: already initialised as the
            // component, so it must not be initialised again.
            (component.cast::<IEditController>(), false)
        };

        if let Some(ctrl) = &controller {
            let handler_ptr = com_ref_ptr::<_, IComponentHandler>(handler);
            unsafe { ctrl.setComponentHandler(handler_ptr) };
        }

        Ok((controller, is_separate))
    }

    /// Wire the processor and controller together if both expose a connection
    /// point. Plugins use this channel for anything parameters cannot carry.
    ///
    /// Only called when the two are separate objects — see the call site.
    fn connect(
        component: &ComPtr<IComponent>,
        controller: Option<&ComPtr<IEditController>>,
    ) -> Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)> {
        let controller = controller?;
        let cp_component = component.cast::<IConnectionPoint>()?;
        let cp_controller = controller.cast::<IConnectionPoint>()?;

        // Connected directly rather than through a relay object. A relay only
        // earns its keep when the two halves live on different threads, which is
        // an out-of-process concern rather than a present one.
        unsafe {
            cp_component.connect(cp_controller.as_ptr());
            cp_controller.connect(cp_component.as_ptr());
        }
        Some((cp_component, cp_controller))
    }

    fn bus_arrangement(&self, dir: i32, index: i32) -> Option<SpeakerArrangement> {
        let mut mask = 0;
        (unsafe {
            self.instance
                .get()
                .processor
                .getBusArrangement(dir, index, &mut mask)
        } == kResultOk)
            .then_some(mask)
    }

    /// A proposal must describe every native bus. If a fixed-layout plugin
    /// cannot report a mask for an untouched bus, skip the proposal and let
    /// the caller validate the actual layout rather than inventing a mask.
    fn request_arrangements(&self, inputs: &[SpeakerArrangement], outputs: &[SpeakerArrangement]) {
        use vst3::Steinberg::Vst::{BusDirections_, MediaTypes_};

        let complete = |dir, requested: &[SpeakerArrangement]| {
            let count = unsafe {
                self.instance
                    .get()
                    .component
                    .getBusCount(MediaTypes_::kAudio as i32, dir)
            };
            if count < requested.len() as i32 {
                return None;
            }
            let mut masks = Vec::with_capacity(count as usize);
            masks.extend_from_slice(requested);
            for index in requested.len() as i32..count {
                masks.push(self.bus_arrangement(dir, index)?);
            }
            Some(masks)
        };
        let Some(mut inputs) = complete(BusDirections_::kInput as i32, inputs) else {
            return;
        };
        let Some(mut outputs) = complete(BusDirections_::kOutput as i32, outputs) else {
            return;
        };
        // Negotiation is advisory. A plugin can adapt some buses even on refusal.
        unsafe {
            self.instance.get().processor.setBusArrangements(
                inputs.as_mut_ptr(),
                inputs.len() as i32,
                outputs.as_mut_ptr(),
                outputs.len() as i32,
            )
        };
    }

    fn request_main_channels(&mut self, input: u16, output: u16) -> Result<()> {
        use vst3::Steinberg::Vst::SpeakerArr;

        // Arrangements may only be set while deactivated.
        if self.instance.get().active.get() {
            return Err(HostError::InvalidState(
                "bus negotiation requires an inactive plugin".into(),
            ));
        }
        if input > 2 || output > 2 {
            return Err(HostError::UnsupportedBusConfig(
                "only mono and stereo main arrangements are supported".into(),
            ));
        }
        let main = |declared: &[plugin_host_api::BusInfo], channels| {
            declared
                .first()
                .filter(|bus| !bus.is_aux)
                .map(|_| match channels {
                    0 => SpeakerArr::kEmpty,
                    1 => SpeakerArr::kMono,
                    _ => SpeakerArr::kStereo,
                })
        };
        self.request_arrangements(
            main(&self.io.inputs, input).as_slice(),
            main(&self.io.outputs, output).as_slice(),
        );
        self.metadata_dirty = true;
        self.metadata_structural = true;
        self.refresh_metadata()?;
        if self.io.main_input_channels() == input && self.io.main_output_channels() == output {
            Ok(())
        } else {
            Err(HostError::UnsupportedBusConfig(
                "plugin selected different main widths".into(),
            ))
        }
    }

    /// Returns every bus declared by the plugin and note input/output capabilities.
    ///
    pub fn io_layout(&self) -> &plugin_host_api::IoLayout {
        &self.io
    }

    fn read_io_layout(&self) -> Result<plugin_host_api::IoLayout> {
        use vst3::Steinberg::Vst::{BusDirections_, BusTypes_, MediaTypes_};

        let buses = |media: i32, dir: i32| -> Result<Vec<plugin_host_api::BusInfo>> {
            let count = unsafe { self.instance.get().component.getBusCount(media, dir) };
            if count < 0 {
                return Err(HostError::InvalidState("negative bus count".into()));
            }
            (0..count)
                .map(|index| {
                    let mut info: vst3::Steinberg::Vst::BusInfo = unsafe { std::mem::zeroed() };
                    if unsafe {
                        self.instance
                            .get()
                            .component
                            .getBusInfo(media, dir, index, &mut info)
                    } != kResultOk
                    {
                        return Err(HostError::InvalidState("bus enumeration failed".into()));
                    }
                    Ok(plugin_host_api::BusInfo {
                        name: crate::util::from_char16(&info.name),
                        channels: u16::try_from(info.channelCount).map_err(|_| {
                            HostError::UnsupportedBusConfig("invalid bus width".into())
                        })?,
                        is_aux: info.busType == BusTypes_::kAux as i32,
                    })
                })
                .collect()
        };

        let audio = MediaTypes_::kAudio as i32;
        let event = MediaTypes_::kEvent as i32;
        let input = BusDirections_::kInput as i32;
        let output = BusDirections_::kOutput as i32;
        Ok(plugin_host_api::IoLayout {
            inputs: buses(audio, input)?,
            outputs: buses(audio, output)?,
            note_inputs: buses(event, input)?
                .into_iter()
                .enumerate()
                .map(|(index, bus)| plugin_host_api::NoteInput {
                    channels: Some(bus.channels),
                    routable: bus.channels > 0 && i16::try_from(index).is_ok(),
                    ..Default::default()
                })
                .collect(),
            emits_notes: !buses(event, output)?.is_empty(),
        })
    }

    /// The class's reported I/O, used to decide whether stereo is workable.
    pub fn bus_channel_counts(&self) -> (u32, u32) {
        use vst3::Steinberg::Vst::{BusDirections_, MediaTypes_};
        let count = |dir: i32| -> u32 {
            let n = unsafe {
                self.instance
                    .get()
                    .component
                    .getBusCount(MediaTypes_::kAudio as i32, dir)
            };
            if n <= 0 {
                return 0;
            }
            let mut info: vst3::Steinberg::Vst::BusInfo = unsafe { std::mem::zeroed() };
            if unsafe {
                self.instance.get().component.getBusInfo(
                    MediaTypes_::kAudio as i32,
                    dir,
                    0,
                    &mut info,
                )
            } == kResultOk
            {
                info.channelCount.max(0) as u32
            } else {
                0
            }
        };
        (
            count(BusDirections_::kInput as i32),
            count(BusDirections_::kOutput as i32),
        )
    }

    /// Which of the interfaces we know the names of this instance answers to.
    ///
    /// The VST3 counterpart of `ClapPlugin::extensions`, and purely diagnostic
    /// in the same way: nothing branches on it. `queryInterface` is what VST3
    /// has instead of `get_extension`, so the question "what does this plugin
    /// actually implement" is asked here by casting rather than by name.
    ///
    /// Both halves are asked, because a plugin splits its optional interfaces
    /// between them — `IMidiMapping` lives on the controller while
    /// `IProcessContextRequirements` lives on the component — and the caller
    /// has no reason to care which half answered.
    pub fn interfaces(&self) -> Vec<&'static str> {
        let mut found = Vec::new();

        macro_rules! probe {
            ($($i:ident),* $(,)?) => {$(
                if self.instance.get().component.cast::<$i>().is_some()
                    || self.instance.get().controller.as_ref().is_some_and(|c| c.cast::<$i>().is_some())
                {
                    found.push(stringify!($i));
                }
            )*};
        }

        probe!(
            IComponent,
            IAudioProcessor,
            IEditController,
            IEditController2,
            IEditControllerHostEditing,
            IConnectionPoint,
            IUnitInfo,
            IUnitData,
            IProgramListData,
            IMidiMapping,
            INoteExpressionController,
            INoteExpressionPhysicalUIMapping,
            IKeyswitchController,
            IProcessContextRequirements,
            IAudioPresentationLatency,
            IPrefetchableSupport,
            IAutomationState,
            IParameterFunctionName,
            IXmlRepresentationController,
            IInfoListener,
        );

        found
    }

    pub fn params(&self) -> &[ParamInfo] {
        &self.params
    }

    /// Creates a view retaining its native instance and module until the view is released.
    pub fn create_view(&self) -> Option<Vst3View> {
        let controller = self.instance.get().controller.as_ref()?;
        // "editor" is the only view name VST3 defines.
        let name = c"editor";
        let ptr = unsafe { controller.createView(name.as_ptr()) };
        // createView returns an owned reference.
        Some(Vst3View {
            view: unsafe { ComPtr::from_raw(ptr) }?,
            _instance: Arc::clone(&self.instance),
            _main_thread: std::marker::PhantomData,
        })
    }

    /// Whether the plugin offers an editor at all.
    ///
    /// VST3 has no way to ask short of creating a view, and creating one can
    /// be expensive or have side effects, so the answer is found once and
    /// kept. Ask before opening an editor: a plugin that allows only one view
    /// at a time refuses the probe while its editor is open.
    pub fn has_editor(&self) -> bool {
        if let Some(known) = self.editor_probe.get() {
            return known;
        }
        let found = self.create_view().is_some();
        self.editor_probe.set(Some(found));
        found
    }

    /// A stepped parameter's step count, which is also its largest plain
    /// value; `None` for a continuous one. See [`crate::param_map::step_to_normalized`].
    fn steps(&self, id: ParamId) -> Option<f64> {
        self.params
            .iter()
            .find(|p| p.id == id)
            .filter(|p| p.flags.contains(ParamFlags::STEPPED))
            .map(|p| p.max)
    }

    /// Plain to normalized: by the format's formula for a stepped parameter,
    /// by the plugin's own curve otherwise.
    fn to_normalized(&self, ctrl: &ComPtr<IEditController>, id: ParamId, plain: f64) -> f64 {
        match self.steps(id) {
            Some(steps) => crate::param_map::step_to_normalized(plain, steps),
            None => unsafe { ctrl.plainParamToNormalized(id.0, plain) },
        }
    }

    /// The inverse of [`Vst3Plugin::to_normalized`].
    fn to_plain(&self, ctrl: &ComPtr<IEditController>, id: ParamId, normalized: f64) -> f64 {
        match self.steps(id) {
            Some(steps) => crate::param_map::normalized_to_step(normalized, steps),
            None => unsafe { ctrl.normalizedParamToPlain(id.0, normalized) },
        }
    }

    fn controller(&self) -> Result<&ComPtr<IEditController>> {
        self.instance
            .get()
            .controller
            .as_ref()
            .ok_or_else(|| HostError::InvalidState("plugin has no edit controller".into()))
    }
}

impl SubPluginMain for Vst3Plugin {
    fn tick(&mut self) {
        Vst3Plugin::tick(self);
    }

    fn request_main_bus_channels(&mut self, input: u16, output: u16) -> Result<()> {
        self.request_main_channels(input, output)
    }

    fn refresh_metadata(&mut self) -> Result<plugin_host_api::MetadataUpdate> {
        use plugin_host_api::MetadataUpdate;
        reclaim_main_thread();
        self.apply_restart_requests();
        if !self.metadata_dirty {
            return Ok(MetadataUpdate::Unchanged);
        }
        if self.metadata_structural && self.instance.get().active.get() {
            return Ok(MetadataUpdate::NeedsDeactivation);
        }
        let params = self
            .instance
            .get()
            .controller
            .as_ref()
            .map(read_params)
            .transpose()?
            .unwrap_or_default();
        let io = self.read_io_layout()?;
        let mapping_changed = params.len() != self.params.len()
            || params.iter().zip(&self.params).any(|(a, b)| {
                (a.id, a.min, a.max, a.default, a.flags) != (b.id, b.min, b.max, b.default, b.flags)
            });
        if mapping_changed && self.instance.get().active.get() {
            self.metadata_structural = true;
            return Ok(MetadataUpdate::NeedsDeactivation);
        }
        self.metadata_dirty = false;
        self.metadata_structural = false;
        self.apply_restart_requests();
        if self.metadata_dirty {
            return Err(HostError::InvalidState(
                "metadata changed during refresh; retry".into(),
            ));
        }
        if mapping_changed {
            self.param_map = None;
        }
        self.params = params;
        self.io = io;
        Ok(MetadataUpdate::Refreshed)
    }

    fn params(&self) -> &[ParamInfo] {
        &self.params
    }

    fn io_layout(&self) -> &plugin_host_api::IoLayout {
        Vst3Plugin::io_layout(self)
    }

    fn capabilities(&self) -> Capabilities {
        // VST3 parameters hold a single normalized value without non-destructive modulation.
        // Note expression support is queried from the controller interface.
        Capabilities {
            modulation: false,
            poly_modulation: false,
            note_expression: self.instance.get().controller.as_ref().is_some_and(|c| {
                c.cast::<vst3::Steinberg::Vst::INoteExpressionController>()
                    .is_some()
            }),
            dynamic_params: false,
            param_interpolation: ParamInterpolation::Linear,
        }
    }

    fn snapshot(&self) -> ParamSnapshot {
        let Ok(ctrl) = self.controller() else {
            return ParamSnapshot::default();
        };
        ParamSnapshot {
            values: self
                .params
                .iter()
                .map(|p| {
                    let normalized = unsafe { ctrl.getParamNormalized(p.id.0) };
                    ApiParamValue {
                        id: p.id,
                        plain: self.to_plain(ctrl, p.id, normalized),
                    }
                })
                .collect(),
        }
    }

    fn param_to_text(&self, id: ParamId, plain: f64) -> Option<String> {
        let ctrl = self.controller().ok()?;
        let normalized = self.to_normalized(ctrl, id, plain);
        let mut buf: String128 = [0; 128];
        (unsafe { ctrl.getParamStringByValue(id.0, normalized, &mut buf) } == kResultOk)
            .then(|| from_char16(&buf))
    }

    fn param_from_text(&self, id: ParamId, text: &str) -> Option<f64> {
        let ctrl = self.controller().ok()?;
        let mut buf: [TChar; 128] = [0; 128];
        to_char16(text, &mut buf);
        let mut normalized = 0.0;
        (unsafe { ctrl.getParamValueByString(id.0, buf.as_mut_ptr(), &mut normalized) }
            == kResultOk)
            .then(|| self.to_plain(ctrl, id, normalized))
    }

    fn set_param(&mut self, id: ParamId, plain: f64) -> Result<()> {
        if !self.params.iter().any(|param| param.id == id) {
            return Err(HostError::InvalidState("no such parameter".into()));
        }
        let ctrl = self.controller()?;
        let normalized = self.to_normalized(ctrl, id, plain);
        if !self.instance.get()._handler.queue_edit(id, normalized) {
            return Err(HostError::InvalidState(
                "parameter queue unavailable".into(),
            ));
        }
        // The return value is advisory. Every iZotope plugin here answers
        // kResultFalse and applies the value anyway, and the SDK's own hosts
        // ignore it too. The caller can see what actually happened through
        // `snapshot`, which is a better source of truth than a status code.
        let res = unsafe { ctrl.setParamNormalized(id.0, normalized) };
        if res != kResultOk && res != kResultTrue && res != kResultFalse {
            return Err(HostError::Backend {
                context: "IEditController::setParamNormalized".into(),
                code: res,
            });
        }

        Ok(())
    }

    fn save_state(&self) -> Result<Vec<u8>> {
        // Two chunks: the processor's and the controller's. Both are needed —
        // a plugin may keep editor-only state (scroll position, current page)
        // in the second one — so they are length-prefixed into one blob.
        let component_state = {
            let stream = MemoryStream::empty();
            let ptr = com_ref_ptr::<_, vst3::Steinberg::IBStream>(&stream);
            check(
                unsafe { self.instance.get().component.getState(ptr) },
                "IComponent::getState",
            )?;
            stream.contents()
        };

        let controller_state = match &self.instance.get().controller {
            Some(ctrl) => {
                let stream = MemoryStream::empty();
                let ptr = com_ref_ptr::<_, vst3::Steinberg::IBStream>(&stream);
                if unsafe { ctrl.getState(ptr) } == kResultOk {
                    stream.contents()
                } else {
                    Vec::new()
                }
            }
            None => Vec::new(),
        };

        let mut out = Vec::with_capacity(component_state.len() + controller_state.len() + 8);
        out.extend_from_slice(&(component_state.len() as u32).to_le_bytes());
        out.extend_from_slice(&(controller_state.len() as u32).to_le_bytes());
        out.extend_from_slice(&component_state);
        out.extend_from_slice(&controller_state);
        Ok(out)
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        reclaim_main_thread();
        if self.instance.get().active.get() {
            return Err(HostError::InvalidState(
                "state restoration requires an inactive plugin".into(),
            ));
        }
        self.tick();
        if data.len() < 8 {
            return Err(HostError::State("state blob is truncated".into()));
        }
        let component_len = u32::from_le_bytes(data[0..4].try_into().unwrap()) as usize;
        let controller_len = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
        if data.len() < 8 + component_len + controller_len {
            return Err(HostError::State("state blob is truncated".into()));
        }
        let component_state = data[8..8 + component_len].to_vec();
        self.pending
            .lock()
            .map_err(|_| HostError::InvalidState("parameter queue poisoned".into()))?
            .edits
            .clear();
        self.feedback.drain(|_, _| {});
        self.metadata_dirty = true;
        self.metadata_structural = true;
        let controller_state = data[8 + component_len..8 + component_len + controller_len].to_vec();

        let stream = MemoryStream::from_bytes(component_state);
        let ptr = com_ref_ptr::<_, vst3::Steinberg::IBStream>(&stream);
        check(
            unsafe { self.instance.get().component.setState(ptr) },
            "IComponent::setState",
        )?;

        if let Some(ctrl) = &self.instance.get().controller {
            // The controller needs the *component* state as well as its own:
            // that is how it learns the parameter values the processor just
            // restored. Rewind first, since setState consumed the stream.
            stream.rewind();
            unsafe { ctrl.setComponentState(ptr) };

            if !controller_state.is_empty() {
                let ctrl_stream = MemoryStream::from_bytes(controller_state);
                let ctrl_ptr = com_ref_ptr::<_, vst3::Steinberg::IBStream>(&ctrl_stream);
                unsafe { ctrl.setState(ctrl_ptr) };
            }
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
        // A controller can invalidate its mapping while receiving DSP feedback.
        self.apply_restart_requests();
        if self.metadata_dirty {
            return Err(HostError::InvalidState(
                "refresh metadata before activation".into(),
            ));
        }
        if self.instance.get().active.get() {
            return Err(HostError::InvalidState("plugin is already active".into()));
        }

        let declared = setup_buses(self, &config, ports)?;
        check(
            unsafe { self.instance.get().component.setActive(1) },
            "IComponent::setActive(true)",
        )?;
        // Latency is only meaningful once the plugin is set up, which is why
        // it is read here rather than at construction.
        self.latency = unsafe { self.instance.get().processor.getLatencySamples() };
        // setProcessing is optional: a plugin with no realtime/offline
        // distinction returns kNotImplemented, and six of the iZotope plugins
        // here do. Treating that as a failure refuses to load them.
        let res = unsafe { self.instance.get().processor.setProcessing(1) };
        if res != kResultOk && res != kResultTrue && res != kNotImplemented {
            unsafe { self.instance.get().component.setActive(0) };
            return Err(HostError::Backend {
                context: "IAudioProcessor::setProcessing(true)".into(),
                code: res,
            });
        }

        self.instance.get().active.set(true);
        self.context.latency_changed(self.latency);

        // Built here, on the main thread, because IEditController may only be
        // called from it — see param_map's module comment.
        let map = match &self.param_map {
            Some(map) => Arc::clone(map),
            None => {
                let map = Arc::new(match &self.instance.get().controller {
                    Some(ctrl) => ParamMap::build(&self.params, |id, normalized| unsafe {
                        ctrl.normalizedParamToPlain(id.0, normalized)
                    }),
                    None => ParamMap::build(&[], |_, n| n),
                });
                self.param_map = Some(Arc::clone(&map));
                map
            }
        };

        let midi = self.midi_map();
        if let Ok(mut pending) = self.pending.lock() {
            pending.midi_changed = false;
            pending.midi = MidiMap::default();
        }
        self.feedback = Arc::new(ParamFeedback::new(&self.params));
        Ok(Processor::new(Vst3Processor::new(
            Arc::clone(&self.instance),
            config,
            declared,
            map,
            midi,
            Arc::clone(&self.pending),
            Arc::clone(&self.feedback),
        )))
    }
}

/// An editor view whose code and controller remain alive until its final release.
pub struct Vst3View {
    view: ComPtr<vst3::Steinberg::IPlugView>,
    _instance: Arc<MainThread<Vst3Instance>>,
    _main_thread: std::marker::PhantomData<Rc<()>>,
}

impl Vst3View {
    /// Borrows the native interface. Any derived interfaces must be released before this handle.
    pub fn as_ptr(&self) -> *mut vst3::Steinberg::IPlugView {
        self.view.as_ptr()
    }
}

/// Initialization succeeds before the processor or controller is known to be usable.
/// Keep termination tied to that success even if no instance can be built.
struct InitializedComponent(ComPtr<IComponent>);

impl std::ops::Deref for InitializedComponent {
    type Target = ComPtr<IComponent>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for InitializedComponent {
    fn drop(&mut self) {
        unsafe { self.0.terminate() };
    }
}

struct Vst3Instance {
    connection: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
    controller: Option<ComPtr<IEditController>>,
    processor: ComPtr<IAudioProcessor>,
    component: InitializedComponent,
    _handler: ComWrapper<ComponentHandler>,
    _host_app: ComWrapper<HostApplication>,
    // Every interface and host callback must be released before the library.
    _module: Rc<ModuleInner>,
    controller_is_separate: bool,
    active: Cell<bool>,
}

impl Vst3Instance {
    fn deactivate(&self) {
        if self.active.get() {
            unsafe {
                self.processor.setProcessing(0);
                self.component.setActive(0);
            }
            self.active.set(false);
        }
    }
}

impl Drop for Vst3Instance {
    fn drop(&mut self) {
        // Reverse of construction. Skipping the disconnect leaves each half
        // holding a pointer to the other, and plugins do dereference it during
        // their own teardown.
        if let Some((component_cp, controller_cp)) = self.connection.take() {
            unsafe {
                component_cp.disconnect(controller_cp.as_ptr());
                controller_cp.disconnect(component_cp.as_ptr());
            }
        }
        self.deactivate();
        if let Some(ctrl) = &self.controller {
            unsafe { ctrl.setComponentHandler(std::ptr::null_mut()) };
            if self.controller_is_separate {
                unsafe { ctrl.terminate() };
            }
        }
    }
}

/// Audio-thread half. Owns nothing the main thread also touches except the
/// interface pointer itself, whose thread-safety is the format's contract.
pub struct Vst3Processor {
    processor: ComPtr<IAudioProcessor>,
    config: AudioConfig,

    input_changes: ComWrapper<InputChanges>,
    output_changes: ComWrapper<ParameterChanges>,
    input_events: ComWrapper<EventList>,
    output_events: ComWrapper<EventList>,

    buses: DeclaredBuses,

    /// Plain→normalised conversion captured at activate.
    param_map: Arc<ParamMap>,
    /// MIDI controller → parameter id, also captured at activate.
    midi_map: MidiMap,
    /// Shared with the main-thread half; see `Vst3Plugin::pending`.
    pending: Arc<Mutex<PendingChanges>>,
    feedback: Arc<ParamFeedback>,
    instance: Arc<MainThread<Vst3Instance>>,
}

// SAFETY: VST3 designates IAudioProcessor as the audio-thread interface; the
// whole point of the two-trait split is that only this half crosses to that
// thread, and it is never shared with the main thread while it lives.
unsafe impl Send for Vst3Processor {}

impl Vst3Processor {
    fn new(
        instance: Arc<MainThread<Vst3Instance>>,
        config: AudioConfig,
        declared: DeclaredBuses,
        param_map: Arc<ParamMap>,
        midi_map: MidiMap,
        pending: Arc<Mutex<PendingChanges>>,
        feedback: Arc<ParamFeedback>,
    ) -> Vst3Processor {
        Vst3Processor {
            processor: instance.get().processor.clone(),
            config,
            // The caller's points, and room for the queued edits that go in
            // ahead of them.
            input_changes: InputChanges::new(
                MAX_PARAM_QUEUES,
                config.max_input_events as usize + MAX_PARAM_QUEUES,
            ),
            output_changes: ParameterChanges::new(MAX_PARAM_QUEUES, MAX_POINTS_PER_PARAM),
            input_events: EventList::new(config.max_input_events as usize),
            output_events: EventList::new(MAX_EVENTS_PER_BLOCK),
            buses: declared,
            param_map,
            midi_map,
            pending,
            feedback,
            instance,
        }
    }
}

impl Drop for Vst3Processor {
    fn drop(&mut self) {
        self.instance.get().deactivate();
    }
}

impl SubPluginProcessor for Vst3Processor {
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

        self.input_changes.clear();
        self.output_changes.clear();
        self.input_events.clear();
        self.output_events.clear();

        // Main-thread edits go in first, at offset 0, so an event stream for
        // this block still overrides them.
        let mut pending = self.pending.try_lock().ok();
        if let Some(pending) = pending.as_mut() {
            if pending.midi_changed {
                // Return the old table for disposal on the main thread.
                std::mem::swap(&mut pending.midi, &mut self.midi_map);
                pending.midi_changed = false;
            }
            for &(id, normalized) in &pending.edits {
                self.input_changes.add_point(id.0, 0, normalized);
            }
        }

        vst_events::fill_inputs(
            events,
            &self.param_map,
            &self.midi_map,
            &self.input_changes,
            &self.input_events,
        );
        if self.input_changes.overflowed() || self.input_events.overflowed() {
            buffers.clear_output();
            return ProcessStatus::Error;
        }
        if let Some(pending) = pending.as_mut() {
            pending.edits.clear();
        }
        drop(pending);
        // VST3 uses mutable pointers even for read-only input samples.
        self.buses.inputs.bind(
            buffers.raw_input().as_ptr().cast_mut(),
            frames as usize,
            true,
        );
        self.buses.outputs.bind(
            buffers.raw_output_mut().as_mut_ptr(),
            frames as usize,
            false,
        );
        let mut process_context = vst_events::to_process_context(context, self.config.sample_rate);

        let mut data = ProcessData {
            processMode: if self.config.offline {
                vst3::Steinberg::Vst::ProcessModes_::kOffline as i32
            } else {
                vst3::Steinberg::Vst::ProcessModes_::kRealtime as i32
            },
            symbolicSampleSize: vst3::Steinberg::Vst::SymbolicSampleSizes_::kSample32 as i32,
            numSamples: frames as i32,
            numInputs: self.buses.inputs.descriptors.len() as i32,
            numOutputs: self.buses.outputs.descriptors.len() as i32,
            inputs: self.buses.inputs.descriptors.as_mut_ptr(),
            outputs: self.buses.outputs.descriptors.as_mut_ptr(),
            inputParameterChanges: com_ref_ptr::<_, IParameterChanges>(&self.input_changes),
            outputParameterChanges: com_ref_ptr::<_, IParameterChanges>(&self.output_changes),
            inputEvents: com_ref_ptr::<_, IEventList>(&self.input_events),
            outputEvents: com_ref_ptr::<_, IEventList>(&self.output_events),
            processContext: &mut process_context,
        };

        let result = unsafe { self.processor.process(&mut data) };
        if result != kResultOk && result != kResultTrue {
            buffers.clear_output();
            return ProcessStatus::Error;
        }

        self.input_changes.for_each_last(|id, value, pedal_down| {
            self.midi_map.record(id, pedal_down);
            self.feedback.publish(id, value);
        });
        self.output_changes.for_each_last(|id, value| {
            self.midi_map.record(id, false);
            self.feedback.publish(id, value);
        });
        self.output_changes
            .for_each_point(|id, offset, normalized| {
                if let Some(value) = self.param_map.denormalize(ParamId(id), normalized) {
                    out_events.push(Event::Param(plugin_host_api::ParamEvent::SetValue {
                        id: ParamId(id),
                        target: plugin_host_api::Target::Global,
                        value,
                        sample_offset: offset.max(0) as u32,
                    }));
                }
            });
        vst_events::drain_outputs(&self.output_events, out_events);
        if self.output_changes.overflowed() {
            out_events.mark_overflow();
        }

        // Never `Silent`: that status promises the output stays silent until new
        // input arrives, and VST3 has no way to say so. Its silence flags cover
        // this block alone, and a delay's echo can follow a silent block with no
        // new input at all.
        ProcessStatus::Continue
    }

    fn reset(&mut self) {
        // The format's way to drop tails is a processing off/on cycle; there is
        // no dedicated reset call.
        unsafe {
            self.processor.setProcessing(0);
            self.processor.setProcessing(1);
        }
    }
}

/// Bus indices and widths cover the entire negotiated layout. Only the
/// connected prefix consumes channels in the caller's planar buffer.
struct BusBuffers {
    descriptors: Vec<AudioBusBuffers>,
    pointers: Vec<*mut f32>,
    wired_channels: usize,
    scratch: Vec<f32>,
}

impl BusBuffers {
    fn new(
        widths: impl Iterator<Item = u16>,
        wired_channels: u32,
        max_frames: u32,
    ) -> Result<Self> {
        let wired_channels = wired_channels as usize;
        let mut channels = 0usize;
        let mut descriptors = Vec::new();
        for width in widths {
            if u32::from(width) > SpeakerArrangement::BITS {
                return Err(HostError::UnsupportedBusConfig(
                    "bus exceeds VST3 speaker mask".into(),
                ));
            }
            channels = channels
                .checked_add(usize::from(width))
                .ok_or_else(|| HostError::UnsupportedBusConfig("too many audio channels".into()))?;
            descriptors.push(AudioBusBuffers {
                numChannels: i32::from(width),
                silenceFlags: 0,
                __field0: vst3::Steinberg::Vst::AudioBusBuffers__type0 {
                    channelBuffers32: std::ptr::null_mut(),
                },
            });
        }
        // Inactive buses still require channel arrays. Supply real, disjoint
        // samples for plugins that dereference even inactive channels.
        let samples = channels
            .checked_sub(wired_channels)
            .and_then(|count| count.checked_mul(max_frames as usize))
            .ok_or_else(|| {
                HostError::UnsupportedBusConfig("invalid inactive bus dimensions".into())
            })?;
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(samples).map_err(|_| {
            HostError::UnsupportedBusConfig("inactive bus storage too large".into())
        })?;
        scratch.resize(samples, 0.0);
        Ok(Self {
            descriptors,
            pointers: vec![std::ptr::null_mut(); channels],
            wired_channels,
            scratch,
        })
    }

    fn bind(&mut self, caller: *mut f32, frames: usize, input: bool) {
        let (wired, unused) = self.pointers.split_at_mut(self.wired_channels);
        for (channels, base) in [(wired, caller), (unused, self.scratch.as_mut_ptr())] {
            for (i, pointer) in channels.iter_mut().enumerate() {
                *pointer = base.wrapping_add(i * frames);
            }
        }
        let mut at = 0;
        for bus in &mut self.descriptors {
            let width = bus.numChannels as usize;
            bus.silenceFlags = if input && at >= self.wired_channels && width > 0 {
                u64::MAX >> (u64::BITS as usize - width)
            } else {
                0
            };
            bus.__field0.channelBuffers32 = self.pointers[at..at + width].as_mut_ptr();
            at += width;
        }
    }
}

struct DeclaredBuses {
    inputs: BusBuffers,
    outputs: BusBuffers,
}

fn setup_buses(
    plugin: &mut Vst3Plugin,
    config: &AudioConfig,
    ports: Option<&[u16]>,
) -> Result<DeclaredBuses> {
    use vst3::Steinberg::Vst::{BusDirections_, MediaTypes_, SpeakerArr};

    let arrangements =
        |main: u32, aux: plugin_host_api::AuxBuses| -> Result<Vec<SpeakerArrangement>> {
            if main == 0 && !aux.is_empty() {
                return Err(HostError::UnsupportedBusConfig(
                    "aux buses require a connected main bus".into(),
                ));
            }
            std::iter::once(main)
                .filter(|&n| n != 0)
                .chain(aux.iter().map(u32::from))
                .map(|channels| match channels {
                    1 => Ok(SpeakerArr::kMono),
                    2 => Ok(SpeakerArr::kStereo),
                    _ => Err(HostError::UnsupportedBusConfig(
                        "only mono and stereo arrangements are supported".into(),
                    )),
                })
                .collect()
        };
    let component = &plugin.instance.get().component;
    let processor = &plugin.instance.get().processor;
    let inputs = arrangements(config.input_channels, config.aux_inputs)?;
    let outputs = arrangements(config.output_channels, config.aux_outputs)?;
    plugin.request_arrangements(&inputs, &outputs);

    let io = plugin.read_io_layout()?;
    let prepare =
        |dir, wanted: &[SpeakerArrangement], buses: &[plugin_host_api::BusInfo], channels: u32| {
            if buses.len() < wanted.len() {
                return Err(HostError::UnsupportedBusConfig(
                    "requested audio buses are missing".into(),
                ));
            }
            for (index, (&expected, bus)) in wanted.iter().zip(buses).enumerate() {
                if expected.count_ones() != u32::from(bus.channels)
                    || plugin
                        .bus_arrangement(dir, index as i32)
                        .is_some_and(|actual| actual != expected)
                {
                    return Err(HostError::UnsupportedBusConfig(format!(
                        "audio bus {dir}:{index} differs from its requested arrangement"
                    )));
                }
            }
            BusBuffers::new(
                buses.iter().map(|bus| bus.channels),
                channels,
                config.max_block_size,
            )
        };
    let declared = DeclaredBuses {
        inputs: prepare(
            BusDirections_::kInput as i32,
            &inputs,
            &io.inputs,
            config.total_input_channels(),
        )?,
        outputs: prepare(
            BusDirections_::kOutput as i32,
            &outputs,
            &io.outputs,
            config.total_output_channels(),
        )?,
    };
    let audio = MediaTypes_::kAudio;
    let event = MediaTypes_::kEvent;
    let input = BusDirections_::kInput;
    let output = BusDirections_::kOutput;
    let mut event_channels = vec![0; io.note_inputs.len()];
    let default = if io.note_inputs.first().is_some_and(|b| b.routable) {
        &[0][..]
    } else {
        &[]
    };
    for &port in ports.unwrap_or(default) {
        let index = usize::from(port);
        let Some(bus) = io.note_inputs.get(index).filter(|b| b.routable) else {
            return Err(HostError::UnsupportedBusConfig(format!(
                "event input {port} is unavailable"
            )));
        };
        event_channels[index] = bus.channels.unwrap_or_default();
    }
    let mut setup = ProcessSetup {
        processMode: if config.offline {
            vst3::Steinberg::Vst::ProcessModes_::kOffline as i32
        } else {
            vst3::Steinberg::Vst::ProcessModes_::kRealtime as i32
        },
        symbolicSampleSize: vst3::Steinberg::Vst::SymbolicSampleSizes_::kSample32 as i32,
        maxSamplesPerBlock: config.max_block_size as i32,
        sampleRate: config.sample_rate,
    };
    check(
        unsafe { processor.setupProcessing(&mut setup) },
        "IAudioProcessor::setupProcessing",
    )?;

    let activate = |media, dir, index: usize, active: bool| {
        check(
            unsafe { component.activateBus(media, dir, index as i32, u8::from(active)) },
            "IComponent::activateBus",
        )
    };
    for (dir, count, active) in [
        (input, io.inputs.len(), inputs.len()),
        (output, io.outputs.len(), outputs.len()),
    ] {
        for index in 0..count {
            activate(audio as i32, dir as i32, index, index < active)?;
        }
    }
    for (index, &width) in event_channels.iter().enumerate() {
        activate(event as i32, input as i32, index, width != 0)?;
    }
    let event_outputs = unsafe { component.getBusCount(event as i32, output as i32) };
    for index in 0..event_outputs {
        activate(event as i32, output as i32, index as usize, false)?;
    }
    plugin.event_channels = event_channels;
    plugin.io = io;
    Ok(declared)
}

/// Read the controller's parameter list into the core's plain-valued model.
fn read_params(controller: &ComPtr<IEditController>) -> Result<Vec<ParamInfo>> {
    use vst3::Steinberg::Vst::ParameterInfo_::ParameterFlags_ as F;

    let count = unsafe { controller.getParameterCount() };
    let mut out = Vec::with_capacity(count.max(0) as usize);

    for index in 0..count {
        let mut raw: ParameterInfo = unsafe { std::mem::zeroed() };
        if unsafe { controller.getParameterInfo(index, &mut raw) } != kResultOk {
            return Err(HostError::InvalidState(
                "parameter enumeration failed".into(),
            ));
        }

        let stepped = raw.stepCount > 0;
        // The edit controller provides the authoritative plain value range.
        let (min, max) = if stepped {
            (0.0, raw.stepCount as f64)
        } else {
            (
                unsafe { controller.normalizedParamToPlain(raw.id, 0.0) },
                unsafe { controller.normalizedParamToPlain(raw.id, 1.0) },
            )
        };

        let mut flags = ParamFlags::NONE;
        flags.set(ParamFlags::STEPPED, stepped);
        flags.set(ParamFlags::PERIODIC, raw.flags & F::kIsWrapAround != 0);
        flags.set(ParamFlags::HIDDEN, raw.flags & F::kIsHidden != 0);
        flags.set(ParamFlags::READONLY, raw.flags & F::kIsReadOnly != 0);
        flags.set(ParamFlags::BYPASS, raw.flags & F::kIsBypass != 0);
        flags.set(ParamFlags::AUTOMATABLE, raw.flags & F::kCanAutomate != 0);
        // VST3 represents single parameter values without modulation metadata.

        out.push(ParamInfo {
            id: ParamId(raw.id),
            name: from_char16(&raw.title),
            module: from_char16(&raw.units),
            min,
            max,
            default: if stepped {
                crate::param_map::normalized_to_step(
                    raw.defaultNormalizedValue,
                    raw.stepCount as f64,
                )
            } else {
                unsafe { controller.normalizedParamToPlain(raw.id, raw.defaultNormalizedValue) }
            },
            flags,
        });
    }

    Ok(out)
}

fn create_instance<I: Interface>(module: &Module, cid: TUID) -> Result<ComPtr<I>> {
    let mut obj: *mut std::ffi::c_void = std::ptr::null_mut();
    let iid = I::IID;
    let res = unsafe {
        module.factory().createInstance(
            cid.as_ptr() as *const std::ffi::c_char,
            iid.as_ptr() as *const std::ffi::c_char,
            &mut obj,
        )
    };
    if res != kResultOk || obj.is_null() {
        return Err(HostError::ClassNotFound(format!(
            "createInstance failed with {res:#010x}"
        )));
    }
    // createInstance returns an owned reference.
    unsafe { ComPtr::from_raw(obj as *mut I) }
        .ok_or_else(|| HostError::ClassNotFound("createInstance returned null".into()))
}

/// Borrowed interface pointer from a host-owned COM object.
fn com_ref_ptr<C: vst3::Class, I: Interface>(wrapper: &ComWrapper<C>) -> *mut I {
    wrapper
        .as_com_ref::<I>()
        .map_or(std::ptr::null_mut(), |r| r.as_ptr())
}

fn check(result: i32, context: &str) -> Result<()> {
    if result == kResultOk || result == kResultTrue {
        Ok(())
    } else {
        Err(HostError::Backend {
            context: context.to_string(),
            code: result,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Inactive channels have their own storage and do not widen the caller's buffer.
    #[test]
    fn inactive_buses_keep_their_indices_and_channel_widths() {
        let mut buses = BusBuffers::new([2, 1, 2].into_iter(), 2, 8).unwrap();
        let mut caller = [1.0; 16];
        for frames in [8, 3] {
            buses.bind(caller.as_mut_ptr(), frames, true);
            let [main, mono, stereo] = buses.descriptors.as_slice() else {
                panic!()
            };
            assert_eq!(
                [main.numChannels, mono.numChannels, stereo.numChannels],
                [2, 1, 2]
            );
            assert_eq!(
                [main.silenceFlags, mono.silenceFlags, stereo.silenceFlags],
                [0, 1, 3]
            );
            let pointers = buses.pointers.as_mut_ptr();
            for (bus, at) in [(main, 0), (mono, 2), (stereo, 3)] {
                assert_eq!(
                    unsafe { bus.__field0.channelBuffers32 },
                    pointers.wrapping_add(at)
                );
            }
            let input = caller.as_mut_ptr();
            let scratch = buses.scratch.as_mut_ptr();
            assert_eq!(
                buses.pointers,
                [
                    input,
                    input.wrapping_add(frames),
                    scratch,
                    scratch.wrapping_add(frames),
                    scratch.wrapping_add(frames * 2)
                ]
            );
        }
        buses.bind(caller.as_mut_ptr(), 2, false);
        assert!(buses.descriptors.iter().all(|bus| bus.silenceFlags == 0));
    }

    /// An invalid speaker mask cannot turn into an unbounded scratch allocation.
    #[test]
    fn inactive_widths_must_fit_a_speaker_arrangement() {
        assert!(BusBuffers::new([65].into_iter(), 0, 8).is_err());
        let mut buses = BusBuffers::new([64].into_iter(), 0, 8).unwrap();
        buses.bind(std::ptr::null_mut(), 8, true);
        assert_eq!(buses.descriptors[0].silenceFlags, u64::MAX);
    }
}
