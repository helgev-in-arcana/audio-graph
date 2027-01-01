#![allow(unsafe_op_in_unsafe_fn)]
#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
// VST3 binding scalar types depend on the target's C++ ABI.
#![allow(clippy::unnecessary_cast)]

use std::cell::Cell;
use std::ffi::{CString, c_char, c_void};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::{ptr, slice};

use vst3::{Class, ComRef, ComWrapper, Steinberg::Vst::*, Steinberg::*, uid};

fn copy_cstring(src: &str, dst: &mut [c_char]) {
    let c_string = CString::new(src).unwrap_or_else(|_| CString::default());
    let bytes = c_string.as_bytes_with_nul();

    for (src, dst) in bytes.iter().zip(dst.iter_mut()) {
        *dst = *src as c_char;
    }

    if bytes.len() > dst.len()
        && let Some(last) = dst.last_mut()
    {
        *last = 0;
    }
}

fn copy_wstring(src: &str, dst: &mut [TChar]) {
    let mut len = 0;
    for (src, dst) in src.encode_utf16().zip(dst.iter_mut()) {
        *dst = src as TChar;
        len += 1;
    }

    if len < dst.len() {
        dst[len] = 0;
    } else if let Some(last) = dst.last_mut() {
        *last = 0;
    }
}

unsafe fn len_wstring(string: *const TChar) -> usize {
    let mut len = 0;

    while *string.offset(len) != 0 {
        len += 1;
    }

    len as usize
}

const PLUGIN_NAME: &str = "Gain (vst3-rs example plugin)";

/// A stereo main followed by mono and stereo auxiliaries in both directions, plus two note inputs.
struct AuxLayout {
    fixed: bool,
    note_inputs: u8,
    proposal_ok: Cell<bool>,
    /// Three audio inputs, three audio outputs and two event inputs each need an activation decision.
    activation_calls: Cell<u8>,
}

static NEXT_AUX_LAYOUT: std::sync::Mutex<Option<AuxLayout>> = std::sync::Mutex::new(None);

#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_next_aux_layout(fixed: bool, note_inputs: u8) {
    *NEXT_AUX_LAYOUT.lock().unwrap() = Some(AuxLayout {
        fixed,
        note_inputs,
        proposal_ok: Cell::new(fixed),
        activation_calls: Cell::new(0),
    });
}

static PLAY_NOTES: AtomicBool = AtomicBool::new(false);

#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_play_notes() {
    PLAY_NOTES.store(true, Ordering::Relaxed);
}

struct GainProcessor {
    gain: AtomicU64,
    held: Option<[Cell<Option<NoteOnEvent>>; 2]>,
    aux: Option<AuxLayout>,
}

impl Class for GainProcessor {
    type Interfaces = (IComponent, IAudioProcessor, IProcessContextRequirements);
}

impl GainProcessor {
    const CID: TUID = uid(0x6E332252, 0x54224A00, 0xAA69301A, 0xF318797D);

    fn buses(&self) -> &[SpeakerArrangement] {
        if self.aux.is_some() {
            &[SpeakerArr::kStereo, SpeakerArr::kMono, SpeakerArr::kStereo]
        } else {
            &[SpeakerArr::kStereo]
        }
    }

    fn audio_bus_count(&self, dir: BusDirection) -> i32 {
        match dir as BusDirections {
            BusDirections_::kInput | BusDirections_::kOutput => self.buses().len() as i32,
            _ => 0,
        }
    }

    fn new() -> GainProcessor {
        GainProcessor {
            gain: AtomicU64::new(1.0f64.to_bits()),
            held: PLAY_NOTES
                .load(Ordering::Relaxed)
                .then(|| std::array::from_fn(|_| Cell::new(None))),
            aux: NEXT_AUX_LAYOUT.lock().unwrap().take(),
        }
    }
}

impl IPluginBaseTrait for GainProcessor {
    unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
        if FAIL_COMPONENT_INIT.swap(false, Ordering::Relaxed) {
            return kResultFalse;
        }
        kResultOk
    }

    unsafe fn terminate(&self) -> tresult {
        COMPONENT_TERMINATIONS.fetch_add(1, Ordering::Relaxed);
        kResultOk
    }
}

impl IComponentTrait for GainProcessor {
    unsafe fn getControllerClassId(&self, class_id: *mut TUID) -> tresult {
        *class_id = GainController::CID;
        kResultOk
    }

    unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
        kResultOk
    }

    unsafe fn getBusCount(&self, mediaType: MediaType, dir: BusDirection) -> i32 {
        if mediaType == MediaTypes_::kAudio as i32 {
            self.audio_bus_count(dir)
        } else if mediaType == MediaTypes_::kEvent as i32
            && dir == BusDirections_::kInput as i32
            && (self.aux.is_some() || self.held.is_some())
        {
            2
        } else {
            0
        }
    }

    unsafe fn getBusInfo(
        &self,
        mediaType: MediaType,
        dir: BusDirection,
        index: i32,
        bus: *mut BusInfo,
    ) -> tresult {
        if !(0..self.getBusCount(mediaType, dir)).contains(&index) {
            return kInvalidArgument;
        }
        let bus = &mut *bus;
        bus.mediaType = mediaType;
        bus.direction = dir;
        bus.channelCount = if mediaType == MediaTypes_::kEvent as i32 {
            [16, 4][index as usize]
        } else {
            self.buses()[index as usize].count_ones() as i32
        };
        if index == 0 {
            let name = if dir == BusDirections_::kInput as i32 {
                "Input"
            } else {
                "Output"
            };
            copy_wstring(name, &mut bus.name);
            bus.busType = BusTypes_::kMain as i32;
            bus.flags = BusInfo_::BusFlags_::kDefaultActive as u32;
        } else {
            copy_wstring("Aux", &mut bus.name);
            bus.busType = BusTypes_::kAux as i32;
            bus.flags = 0;
        }
        kResultOk
    }

    unsafe fn getRoutingInfo(
        &self,
        _in_info: *mut RoutingInfo,
        _out_info: *mut RoutingInfo,
    ) -> tresult {
        kNotImplemented
    }

    unsafe fn activateBus(
        &self,
        media_type: MediaType,
        dir: BusDirection,
        index: i32,
        state: TBool,
    ) -> tresult {
        if let Some(aux) = &self.aux {
            if !(0..self.getBusCount(media_type, dir)).contains(&index) {
                return kResultFalse;
            }
            let (offset, expected) = if media_type == MediaTypes_::kEvent as i32 {
                (6, aux.note_inputs & (1 << index) != 0)
            } else {
                (
                    3 * dir,
                    index == 0 || (dir == BusDirections_::kInput as i32 && index == 1),
                )
            };
            if state != u8::from(expected) {
                return kResultFalse;
            }
            aux.activation_calls
                .set(aux.activation_calls.get() | (1 << (offset + index)));
        }
        kResultOk
    }

    unsafe fn setActive(&self, state: TBool) -> tresult {
        if state != 0
            && let Some(aux) = &self.aux
            && aux.activation_calls.get() != u8::MAX
        {
            return kResultFalse;
        }
        if state != 0 && AUDIT_ANNOUNCE_ON_ACTIVATE.load(Ordering::SeqCst) {
            audit_vst_announce_latency();
        }
        kResultOk
    }

    unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
        let stream = ComRef::from_raw(_state).unwrap();
        let mut value = 0.0f64;
        let mut read = 0;
        let result = stream.read((&mut value as *mut f64).cast(), 8, &mut read);
        if result != kResultOk || read != 8 {
            return kResultFalse;
        }
        self.gain.store(value.to_bits(), Ordering::Relaxed);
        kResultOk
    }

    unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
        let stream = ComRef::from_raw(_state).unwrap();
        let mut value = f64::from_bits(self.gain.load(Ordering::Relaxed));
        stream.write((&mut value as *mut f64).cast(), 8, ptr::null_mut())
    }
}

impl IAudioProcessorTrait for GainProcessor {
    unsafe fn setBusArrangements(
        &self,
        inputs: *mut SpeakerArrangement,
        num_ins: i32,
        outputs: *mut SpeakerArrangement,
        num_outs: i32,
    ) -> tresult {
        let layout = self.buses();
        let valid = num_ins == layout.len() as i32
            && num_outs == layout.len() as i32
            && slice::from_raw_parts(inputs, layout.len()) == layout
            && slice::from_raw_parts(outputs, layout.len()) == layout;
        if let Some(aux) = &self.aux {
            aux.proposal_ok.set(valid && !aux.fixed);
        }
        if valid { kResultTrue } else { kResultFalse }
    }

    unsafe fn getBusArrangement(
        &self,
        dir: BusDirection,
        index: i32,
        arr: *mut SpeakerArrangement,
    ) -> tresult {
        if self.aux.as_ref().is_some_and(|aux| aux.fixed) {
            return kNotImplemented;
        }
        if !(0..self.audio_bus_count(dir)).contains(&index) {
            return kInvalidArgument;
        }
        *arr = self.buses()[index as usize];
        kResultOk
    }

    unsafe fn canProcessSampleSize(&self, symbolic_sample_size: i32) -> tresult {
        match symbolic_sample_size as SymbolicSampleSizes {
            SymbolicSampleSizes_::kSample32 => kResultOk as i32,
            SymbolicSampleSizes_::kSample64 => kNotImplemented as i32,
            _ => kInvalidArgument,
        }
    }

    unsafe fn getLatencySamples(&self) -> u32 {
        AUDIT_LATENCY.load(Ordering::SeqCst)
    }

    unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
        if let Some(aux) = &self.aux {
            if !aux.proposal_ok.replace(aux.fixed) {
                return kResultFalse;
            }
            aux.activation_calls.set(0);
        }
        kResultOk
    }

    unsafe fn setProcessing(&self, state: TBool) -> tresult {
        if state == 0
            && let Some(held) = &self.held
        {
            for voice in held {
                voice.set(None);
            }
        }
        kResultOk
    }

    unsafe fn process(&self, data: *mut ProcessData) -> tresult {
        let process_data = &*data;
        if AUDIT_EMIT.swap(false, Ordering::SeqCst) {
            self.gain.store(0.6f64.to_bits(), Ordering::Relaxed);
            let changes = ComRef::from_raw(process_data.outputParameterChanges).unwrap();
            let id = 0;
            let mut index = 0;
            let queue = ComRef::from_raw(changes.addParameterData(&id, &mut index)).unwrap();
            assert_eq!(queue.addPoint(0, 0.6, &mut index), kResultOk);
        }

        let mut mapped = [0.0; 2];
        if let Some(param_changes) = ComRef::from_raw(process_data.inputParameterChanges) {
            let param_count = param_changes.getParameterCount();
            for param_index in 0..param_count {
                if let Some(param_queue) =
                    ComRef::from_raw(param_changes.getParameterData(param_index))
                {
                    let param_id = param_queue.getParameterId();
                    let point_count = param_queue.getPointCount();

                    if param_id == 0 || (self.aux.is_some() && param_id == 1) {
                        let mut sample_offset = 0;
                        let mut value = 0.0;
                        let result =
                            param_queue.getPoint(point_count - 1, &mut sample_offset, &mut value);

                        if result == kResultTrue {
                            if param_id == 0 {
                                self.gain.store(value.to_bits(), Ordering::Relaxed);
                            }
                            mapped[param_id as usize] = value as f32;
                        }
                    }
                }
            }
        }

        let gain = f64::from_bits(self.gain.load(Ordering::Relaxed)) as f32;

        let num_samples = process_data.numSamples as usize;

        if process_data.numInputs < 1 || process_data.numOutputs < 1 {
            return kResultOk;
        }

        let input_buses =
            slice::from_raw_parts(process_data.inputs, process_data.numInputs as usize);
        let output_buses =
            slice::from_raw_parts_mut(process_data.outputs, process_data.numOutputs as usize);

        if input_buses[0].numChannels != 2 || output_buses[0].numChannels != 2 {
            return kResultOk;
        }

        let input_channels = slice::from_raw_parts(
            input_buses[0].__field0.channelBuffers32,
            input_buses[0].numChannels as usize,
        );
        let output_channels = slice::from_raw_parts(
            output_buses[0].__field0.channelBuffers32,
            output_buses[0].numChannels as usize,
        );

        let input_l = slice::from_raw_parts(input_channels[0], num_samples);
        let input_r = slice::from_raw_parts(input_channels[1], num_samples);
        let output_l = slice::from_raw_parts_mut(output_channels[0], num_samples);
        let output_r = slice::from_raw_parts_mut(output_channels[1], num_samples);

        // Only a matching release can stop a voice. A processor restart
        // clears both inputs, so resetting an unrelated voice is observable.
        if let Some(held) = &self.held {
            if let Some(events) = ComRef::from_raw(process_data.inputEvents) {
                for i in 0..events.getEventCount() {
                    let mut e: Event = std::mem::zeroed();
                    if events.getEvent(i, &mut e) != kResultOk {
                        continue;
                    }
                    let Some(slot) = held.get(e.busIndex as usize) else {
                        return kResultFalse;
                    };
                    if e.r#type == Event_::EventTypes_::kNoteOnEvent as u16 {
                        slot.set(Some(e.__field0.noteOn));
                    } else if e.r#type == Event_::EventTypes_::kNoteOffEvent as u16 {
                        let off = e.__field0.noteOff;
                        if slot.get().is_some_and(|on| {
                            (on.channel, on.pitch, on.noteId)
                                == (off.channel, off.pitch, off.noteId)
                        }) {
                            slot.set(None);
                        }
                    }
                }
            }
            let level = held.iter().filter(|v| v.get().is_some()).count() as f32 * 0.25;
            output_l.fill(level);
            output_r.fill(level);
            return kResultOk;
        }

        // The routing fixture exposes the native bus and parameter indices on separate channels.
        if self.aux.is_some() && num_samples >= 2 {
            output_l.fill(0.);
            output_r.fill(0.);
            output_r[..2].copy_from_slice(&mapped);
            if let Some(events) = ComRef::from_raw(process_data.inputEvents) {
                for i in 0..events.getEventCount() {
                    let mut event: Event = std::mem::zeroed();
                    if events.getEvent(i, &mut event) == kResultOk
                        && event.r#type == Event_::EventTypes_::kNoteOnEvent as u16
                        && (0..2).contains(&event.busIndex)
                    {
                        output_l[event.busIndex as usize] = event.__field0.noteOn.velocity;
                    }
                }
            }
            return kResultOk;
        }

        for i in 0..num_samples {
            output_l[i] = gain * input_l[i];
            output_r[i] = gain * input_r[i];
        }
        if AUDIT_SILENT.load(Ordering::SeqCst) {
            output_buses[0].silenceFlags = 0b11;
        }

        kResultOk
    }

    unsafe fn getTailSamples(&self) -> u32 {
        0
    }
}

impl IProcessContextRequirementsTrait for GainProcessor {
    unsafe fn getProcessContextRequirements(&self) -> u32 {
        0
    }
}

struct GainController {
    gain: Cell<f64>,
    swapped: Cell<bool>,
    /// The normalized value of the stepped "Mode" parameter (id 1).
    mode: Cell<f64>,
}

impl Class for GainController {
    type Interfaces = (IEditController, IMidiMapping);
}

impl GainController {
    const CID: TUID = uid(0x1BA8A477, 0xEE0A4A2D, 0x80F50D14, 0x13D2EAA0);

    fn new() -> GainController {
        GainController {
            gain: Cell::new(1.0),
            swapped: Cell::new(false),
            mode: Cell::new(0.0),
        }
    }
}

impl IPluginBaseTrait for GainController {
    unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
        if FAIL_CONTROLLER_INIT.swap(false, Ordering::Relaxed) {
            return kResultFalse;
        }
        kResultOk
    }

    unsafe fn terminate(&self) -> tresult {
        CONTROLLER_TERMINATIONS.fetch_add(1, Ordering::Relaxed);
        kResultOk
    }
}

impl IMidiMappingTrait for GainController {
    unsafe fn getMidiControllerAssignment(
        &self,
        bus: i32,
        channel: i16,
        cc: CtrlNumber,
        id: *mut ParamID,
    ) -> tresult {
        if !(0..2).contains(&bus)
            || channel != 2
            || cc != ControllerNumbers_::kCtrlSustainOnOff as CtrlNumber
        {
            return kResultFalse;
        }
        *id = if self.swapped.get() { 1 - bus } else { bus } as ParamID;
        kResultOk
    }
}

impl IEditControllerTrait for GainController {
    unsafe fn setComponentState(&self, _state: *mut IBStream) -> tresult {
        let stream = ComRef::from_raw(_state).unwrap();
        let mut value = 0.0f64;
        let mut read = 0;
        let result = stream.read((&mut value as *mut f64).cast(), 8, &mut read);
        if result != kResultOk || read != 8 {
            return kResultFalse;
        }
        self.gain.set(value);
        kResultOk
    }

    unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
        kResultOk
    }

    unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
        kResultOk
    }

    unsafe fn getParameterCount(&self) -> i32 {
        2
    }

    unsafe fn getParameterInfo(&self, param_index: i32, info: *mut ParameterInfo) -> tresult {
        match param_index {
            0 => {
                let info = &mut *info;

                info.id = 0;
                copy_wstring("Gain", &mut info.title);
                copy_wstring("Gain", &mut info.shortTitle);
                copy_wstring("", &mut info.units);
                info.stepCount = 0;
                info.defaultNormalizedValue = 1.0;
                info.unitId = 0;
                info.flags = ParameterInfo_::ParameterFlags_::kCanAutomate as i32;

                kResultOk
            }
            // Four choices, declared the way the SDK's base `Parameter` does
            // it: a step count, and a plain value that is the normalized one
            // (see `normalizedParamToPlain`).
            1 => {
                let info = &mut *info;

                info.id = 1;
                copy_wstring("Mode", &mut info.title);
                copy_wstring("Mode", &mut info.shortTitle);
                copy_wstring("", &mut info.units);
                info.stepCount = 3;
                info.defaultNormalizedValue = 0.0;
                info.unitId = 0;
                info.flags = ParameterInfo_::ParameterFlags_::kCanAutomate as i32;

                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn getParamStringByValue(
        &self,
        id: u32,
        value_normalized: f64,
        string: *mut String128,
    ) -> tresult {
        let slice = unsafe { &mut *string };

        match id {
            // The normalized value itself, so a test can see what it was handed.
            0 | 1 => {
                let display = value_normalized.to_string();
                copy_wstring(&display, slice);
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn getParamValueByString(
        &self,
        id: u32,
        string: *mut TChar,
        value_normalized: *mut f64,
    ) -> tresult {
        match id {
            // The text is the normalized value, as `getParamStringByValue` writes it.
            0 | 1 => {
                let len = len_wstring(string as *const TChar);
                if let Ok(string) =
                    String::from_utf16(slice::from_raw_parts(string as *const u16, len))
                    && let Ok(value) = f64::from_str(&string)
                {
                    *value_normalized = value;
                    return kResultOk;
                }
                kInvalidArgument
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn normalizedParamToPlain(&self, id: u32, value_normalized: f64) -> f64 {
        AUDIT_TO_PLAIN.fetch_add(1, Ordering::SeqCst);
        match id {
            0 => value_normalized * f64::from_bits(AUDIT_SCALE.load(Ordering::Relaxed)),
            1 => value_normalized,
            _ => 0.0,
        }
    }

    unsafe fn plainParamToNormalized(&self, id: u32, plain_value: f64) -> f64 {
        match id {
            0 => plain_value / f64::from_bits(AUDIT_SCALE.load(Ordering::Relaxed)),
            1 => plain_value,
            _ => 0.0,
        }
    }

    unsafe fn getParamNormalized(&self, id: u32) -> f64 {
        match id {
            0 => self.gain.get(),
            1 => self.mode.get(),
            _ => 0.0,
        }
    }

    unsafe fn setParamNormalized(&self, id: u32, value: f64) -> tresult {
        match id {
            0 => {
                self.gain.set(value);
                kResultOk
            }
            1 => {
                self.mode.set(value);
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn setComponentHandler(&self, handler: *mut IComponentHandler) -> tresult {
        AUDIT_HANDLER.store(handler, Ordering::SeqCst);
        AUDIT_CONTROLLER.store(
            if handler.is_null() {
                ptr::null_mut()
            } else {
                self as *const Self as *mut Self
            },
            Ordering::SeqCst,
        );
        kResultOk
    }

    unsafe fn createView(&self, _name: *const c_char) -> *mut IPlugView {
        AUDIT_VIEWS.fetch_add(1, Ordering::SeqCst);
        ComWrapper::new(AuditView)
            .to_com_ptr::<IPlugView>()
            .unwrap()
            .into_raw()
    }
}

struct Factory {}

impl Class for Factory {
    type Interfaces = (IPluginFactory,);
}

impl IPluginFactoryTrait for Factory {
    unsafe fn getFactoryInfo(&self, info: *mut PFactoryInfo) -> tresult {
        let info = &mut *info;

        copy_cstring("Vendor", &mut info.vendor);
        copy_cstring("https://example.com", &mut info.url);
        copy_cstring("someone@example.com", &mut info.email);
        info.flags = PFactoryInfo_::FactoryFlags_::kUnicode as int32;

        kResultOk
    }

    unsafe fn countClasses(&self) -> i32 {
        2
    }

    unsafe fn getClassInfo(&self, index: i32, info: *mut PClassInfo) -> tresult {
        match index {
            0 => {
                let info = &mut *info;
                info.cid = GainProcessor::CID;
                info.cardinality = PClassInfo_::ClassCardinality_::kManyInstances as int32;
                copy_cstring("Audio Module Class", &mut info.category);
                copy_cstring(PLUGIN_NAME, &mut info.name);

                kResultOk
            }
            1 => {
                let info = &mut *info;
                info.cid = GainController::CID;
                info.cardinality = PClassInfo_::ClassCardinality_::kManyInstances as int32;
                copy_cstring("Component Controller Class", &mut info.category);
                copy_cstring(PLUGIN_NAME, &mut info.name);

                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn createInstance(
        &self,
        cid: FIDString,
        iid: FIDString,
        obj: *mut *mut c_void,
    ) -> tresult {
        let instance = match *(cid as *const TUID) {
            GainProcessor::CID => Some(
                ComWrapper::new(GainProcessor::new())
                    .to_com_ptr::<FUnknown>()
                    .unwrap(),
            ),
            GainController::CID => Some(
                ComWrapper::new(GainController::new())
                    .to_com_ptr::<FUnknown>()
                    .unwrap(),
            ),
            _ => None,
        };

        if let Some(instance) = instance {
            let ptr = instance.as_ptr();
            ((*(*ptr).vtbl).queryInterface)(ptr, iid as *mut TUID, obj)
        } else {
            kInvalidArgument
        }
    }
}

#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn InitDll() -> bool {
    AUDIT_DEPTH.fetch_add(1, Ordering::SeqCst);
    true
}

#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn ExitDll() -> bool {
    AUDIT_DEPTH.fetch_sub(1, Ordering::SeqCst);
    AUDIT_EXIT_VIEWS.store(AUDIT_VIEWS.load(Ordering::SeqCst), Ordering::SeqCst);
    true
}

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
extern "system" fn bundleEntry(_bundle_ref: *mut c_void) -> bool {
    AUDIT_DEPTH.fetch_add(1, Ordering::SeqCst);
    true
}

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
extern "system" fn bundleExit() -> bool {
    AUDIT_DEPTH.fetch_sub(1, Ordering::SeqCst);
    AUDIT_EXIT_VIEWS.store(AUDIT_VIEWS.load(Ordering::SeqCst), Ordering::SeqCst);
    true
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "system" fn ModuleEntry(_library_handle: *mut c_void) -> bool {
    AUDIT_DEPTH.fetch_add(1, Ordering::SeqCst);
    true
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "system" fn ModuleExit() -> bool {
    AUDIT_DEPTH.fetch_sub(1, Ordering::SeqCst);
    AUDIT_EXIT_VIEWS.store(AUDIT_VIEWS.load(Ordering::SeqCst), Ordering::SeqCst);
    true
}

#[unsafe(no_mangle)]
extern "system" fn GetPluginFactory() -> *mut IPluginFactory {
    ComWrapper::new(Factory {})
        .to_com_ptr::<IPluginFactory>()
        .unwrap()
        .into_raw()
}

static FAIL_COMPONENT_INIT: AtomicBool = AtomicBool::new(false);
static FAIL_CONTROLLER_INIT: AtomicBool = AtomicBool::new(false);
static COMPONENT_TERMINATIONS: AtomicU32 = AtomicU32::new(0);
static CONTROLLER_TERMINATIONS: AtomicU32 = AtomicU32::new(0);

#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_fail_init(controller: bool) {
    let fail = if controller {
        &FAIL_CONTROLLER_INIT
    } else {
        &FAIL_COMPONENT_INIT
    };
    fail.store(true, Ordering::Relaxed);
}

#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_terminations(controller: bool) -> u32 {
    let count = if controller {
        &CONTROLLER_TERMINATIONS
    } else {
        &COMPONENT_TERMINATIONS
    };
    count.load(Ordering::Relaxed)
}

static AUDIT_HANDLER: std::sync::atomic::AtomicPtr<IComponentHandler> =
    std::sync::atomic::AtomicPtr::new(ptr::null_mut());
static AUDIT_CONTROLLER: std::sync::atomic::AtomicPtr<GainController> =
    std::sync::atomic::AtomicPtr::new(ptr::null_mut());
static AUDIT_EMIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static AUDIT_SCALE: AtomicU64 = AtomicU64::new(1.0f64.to_bits());
#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_scale(value: f64) {
    AUDIT_SCALE.store(value.to_bits(), Ordering::Relaxed);
}
static AUDIT_DEPTH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static AUDIT_VIEWS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static AUDIT_EXIT_VIEWS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_gui_edit(value: f64) {
    unsafe {
        (*AUDIT_CONTROLLER.load(Ordering::SeqCst)).gain.set(value);
        let handler = ComRef::from_raw(AUDIT_HANDLER.load(Ordering::SeqCst)).unwrap();
        handler.beginEdit(0);
        handler.performEdit(0, value);
        handler.endEdit(0);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_swap_assignments() {
    if let (Some(controller), Some(handler)) = unsafe {
        (
            AUDIT_CONTROLLER.load(Ordering::SeqCst).as_ref(),
            ComRef::from_raw(AUDIT_HANDLER.load(Ordering::SeqCst)),
        )
    } {
        controller.swapped.set(!controller.swapped.get());
        unsafe { handler.restartComponent(RestartFlags_::kMidiCCAssignmentChanged as i32) };
    }
}

static AUDIT_TO_PLAIN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// How many times the host has asked for a plain value, ever.
#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_to_plain_calls() -> u32 {
    AUDIT_TO_PLAIN.load(Ordering::SeqCst)
}
static AUDIT_LATENCY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_latency(samples: u32) {
    AUDIT_LATENCY.store(samples, Ordering::SeqCst);
}
/// Say the latency changed, whether or not it did.
#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_announce_latency() {
    let handler = AUDIT_HANDLER.load(Ordering::SeqCst);
    if let Some(handler) = unsafe { ComRef::from_raw(handler) } {
        unsafe { handler.restartComponent(RestartFlags_::kLatencyChanged as i32) };
    }
}
/// Announce a latency change from every `setActive(true)` while set, the way
/// some plugins do with a latency that has not moved.
static AUDIT_ANNOUNCE_ON_ACTIVATE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_announce_on_activate(on: bool) {
    AUDIT_ANNOUNCE_ON_ACTIVATE.store(on, Ordering::SeqCst);
}
#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_emit() {
    AUDIT_EMIT.store(true, Ordering::SeqCst);
}
/// Mark both main output channels silent in every block while set.
static AUDIT_SILENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_silent(on: bool) {
    AUDIT_SILENT.store(on, Ordering::SeqCst);
}
#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_depth() -> u32 {
    AUDIT_DEPTH.load(Ordering::SeqCst)
}
#[unsafe(no_mangle)]
pub extern "C" fn audit_vst_exit_views() -> u32 {
    AUDIT_EXIT_VIEWS.load(Ordering::SeqCst)
}
struct AuditView;
impl Class for AuditView {
    type Interfaces = (IPlugView,);
}
impl Drop for AuditView {
    fn drop(&mut self) {
        AUDIT_VIEWS.fetch_sub(1, Ordering::SeqCst);
    }
}
impl IPlugViewTrait for AuditView {
    unsafe fn isPlatformTypeSupported(&self, _: FIDString) -> tresult {
        kResultOk
    }
    unsafe fn attached(&self, _: *mut c_void, _: FIDString) -> tresult {
        kResultOk
    }
    unsafe fn removed(&self) -> tresult {
        kResultOk
    }
    unsafe fn onWheel(&self, _: f32) -> tresult {
        kResultOk
    }
    unsafe fn onKeyDown(&self, _: char16, _: int16, _: int16) -> tresult {
        kResultOk
    }
    unsafe fn onKeyUp(&self, _: char16, _: int16, _: int16) -> tresult {
        kResultOk
    }
    unsafe fn getSize(&self, size: *mut ViewRect) -> tresult {
        *size = ViewRect {
            left: 0,
            top: 0,
            right: 160,
            bottom: 100,
        };
        kResultOk
    }
    unsafe fn onSize(&self, _: *mut ViewRect) -> tresult {
        kResultOk
    }
    unsafe fn onFocus(&self, _: TBool) -> tresult {
        kResultOk
    }
    unsafe fn setFrame(&self, _: *mut IPlugFrame) -> tresult {
        kResultOk
    }
    unsafe fn canResize(&self) -> tresult {
        kResultFalse
    }
    unsafe fn checkSizeConstraint(&self, _: *mut ViewRect) -> tresult {
        kResultOk
    }
}
