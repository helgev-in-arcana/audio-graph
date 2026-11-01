//! The shared implementation behind both exported classes.

use std::sync::Arc;

use crate::config::{LANES, SLOT_COUNT, SUB_HOST};
use crate::state::WrapperState;
use audio_graph_engine::{Ended, Engine, Graph, MAX_LIVE_NOTES};
use nice_plug::midi::{Channel, Key, VoiceID};
use nice_plug::prelude::*;
use plugin_host::{
    AudioConfig, Event, NoteEvent as ApiNote, ParamEvent, ProcessStatus as ApiStatus, Target,
    TimeContext,
};
use subhost_adapter::{InstanceEventSink, SlotSchedule, SubHost};

use crate::host_context::WrapperHostContext;
use crate::params::WrapperParams;
use crate::shared::Shared;
use crate::tick::{Task, TickState, Ticker};

/// Which form the DAW loaded. Only the bus layout differs, but the sub-plugin
/// has to be activated with a matching input channel count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapperKind {
    Effect,
    Instrument,
}

pub struct Wrapper {
    params: Arc<WrapperParams>,
    context: Arc<WrapperHostContext>,
    /// The sub-plugin and its processor, shared with the editor.
    ///
    /// Behind a lock rather than held by value, because the editor can load a
    /// different sub-plugin at any moment; see [`crate::shared`].
    shared: Arc<Shared>,

    /// The active node graph engine. Holds its own compiled program; the editor
    /// publishes updates through `shared`.
    engine: Engine,
    /// Slot and parameter values evaluated at each sub-block boundary.
    schedule: SlotSchedule,

    /// Scratch reused every block; `process` must not allocate.
    ///
    /// The DAW's automation, before the graph has had a say.
    daw_slots: Vec<f64>,
    events: Vec<Event>,
    /// Note events the DAW sent past `events`' capacity since activation.
    ///
    /// They never reach the engine, so its own count cannot include them; the
    /// notice adds the two, because to the user a note lost here and one lost
    /// inside the graph are the same missing note.
    events_dropped: u64,
    out_events: InstanceEventSink,
    /// Notes the graph has finished with, to be handed back to the DAW.
    ///
    /// Owned and sized at activate: the audio thread may not allocate, and the
    /// list has to live somewhere between the engine filling it and the
    /// wrapper sending it.
    ended_notes: Vec<Ended>,
    input_scratch: Vec<f32>,
    /// Channel width of each of the wrapper's own input buses, main first.
    daw_inputs: Vec<u16>,
    output_scratch: Vec<f32>,

    kind: WrapperKind,
    channels: u32,

    /// The latency last reported to the DAW, so a block that has nothing new
    /// to say does not say it. Audio thread only.
    reported_latency: u32,
    /// The DAW asked for a reset the processors have not had yet; see `reset`.
    reset_processors: bool,

    /// The periodic main-thread tick CLAP requires of us (see [`crate::tick`]).
    ///
    /// Started when nice-plug hands over the executor that can reach the main
    /// thread, which is at instance creation and not when a window opens. The
    /// state outlives the thread because the task executor holds it too.
    tick_state: Arc<TickState>,
    ticker: Option<Ticker>,
}

impl Default for Wrapper {
    fn default() -> Self {
        let context = Arc::new(WrapperHostContext::new());
        let params = WrapperParams::new();
        let shared = Shared::with_touched(
            SubHost::new(context.clone(), SUB_HOST),
            params.clone(),
            context.touched(),
        );
        Wrapper {
            params,
            context,
            shared,
            engine: Engine::new(),
            schedule: SlotSchedule::new(LANES, 0, subhost_adapter::DEFAULT_RESOLUTION).unwrap(),
            daw_slots: vec![0.0; SLOT_COUNT],
            events: Vec::new(),
            events_dropped: 0,
            out_events: InstanceEventSink::new(),
            ended_notes: Vec::new(),
            input_scratch: Vec::new(),
            daw_inputs: Vec::new(),
            output_scratch: Vec::new(),
            kind: WrapperKind::Effect,
            channels: 2,
            reported_latency: 0,
            reset_processors: false,
            tick_state: TickState::new(),
            ticker: None,
        }
    }
}

impl Drop for Wrapper {
    fn drop(&mut self) {
        // The ticker first, so no tick lands in the middle of the teardown.
        self.ticker = None;
        self.shared.shut_down();
    }
}

impl Wrapper {
    pub fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    pub fn wrapper_params(&self) -> &Arc<WrapperParams> {
        &self.params
    }

    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    /// What runs a [`Task`] once it has reached the main thread.
    ///
    /// Queried once, at instance creation, before [`Wrapper::start_ticking`].
    pub fn task_executor(&mut self) -> impl Fn(Task) + Send + 'static {
        let shared = self.shared.clone();
        let context = self.context.clone();
        let state = self.tick_state.clone();
        move |task| match task {
            Task::Tick => crate::tick::run(&shared, &context, &state),
        }
    }

    /// Run one main-thread tick, the way the host's callback does.
    ///
    /// The ticking thread posts these through nice-plug; this is the same turn
    /// of the same crank, for a caller that has its own reason to take one —
    /// a harness driving the wrapper without a host under it.
    pub fn tick(&self) {
        crate::tick::run(&self.shared, &self.context, &self.tick_state);
    }

    /// Begin ticking, using `post` to reach the main thread.
    ///
    /// Called from `editor()`, which is where nice-plug hands over the only
    /// thing that can do that — and which it calls once when the instance is
    /// created, whether or not the user ever opens a window. That is the
    /// property the whole arrangement rests on.
    pub fn start_ticking(&mut self, post: impl Fn() + Send + 'static) {
        if self.ticker.is_none() {
            self.ticker = Some(Ticker::spawn(self.tick_state.clone(), post));
        }
    }

    /// Restore the wrapper's own state from the persisted blob.
    ///
    /// Called at activate rather than eagerly, because nice-plug restores
    /// persisted fields before activate and the sub-plugin has to be loaded
    /// with the sample rate the DAW is about to give us.
    fn restore_state(&mut self) -> bool {
        let received = self.params.state.received();
        let json = received.json;
        if json.is_empty() {
            let restored = self.shared.start_new_graph().is_ok();
            if self.params.state.acknowledge(received.generation) {
                self.shared.store_state();
            }
            return restored;
        }
        let decoded = serde_json::from_str::<WrapperState>(&json)
            .map_err(|error| format!("wrapper state unreadable: {error}"))
            .and_then(|state| state.decode_graph().map(|graph| (state, graph)));
        let (state, graph) = match decoded {
            Ok(decoded) => decoded,
            Err(error) => {
                log::warn!("audio-graph: {error}; saved data is retained");
                self.shared.retain_state(&json, error);
                self.params.state.acknowledge(received.generation);
                return false;
            }
        };
        self.shared.set_quantum(state.sub_block);
        self.shared.set_resolution(state.param_resolution);
        let needs_default_patch = graph.is_none();
        let unreadable = graph.as_ref().map_or(0, Graph::unreadable_count);
        self.shared.restore_graph(graph.unwrap_or_else(Graph::new));
        // After `restore_graph`, which starts the document's notices afresh.
        if let Some(warning) =
            crate::notification::compatibility_message(state.written_by_newer(), unreadable)
        {
            log::warn!("audio-graph: {warning}");
            self.shared.report_error(
                self.shared.document_generation(),
                crate::ErrorSource::Compatibility,
                &warning,
            );
        }
        // The catalogue as the last scan left it. No scan here: this runs on
        // the DAW's main thread while a project opens.
        let known = audio_graph_settings::catalogue_path()
            .map_or_else(Vec::new, |path| plugin_scan::catalogue::cached(&path));
        for problem in self
            .shared
            .main()
            .host
            .load_state(&state.sub_host_state(), |reference| {
                plugin_scan::reference_candidates(reference, &known)
            })
        {
            log::warn!("audio-graph: {problem}");
        }
        if needs_default_patch {
            self.shared.adopt_default_patch();
        }
        self.shared.remove_unowned_children();
        if let Err(error) = self.shared.prepare_host_metadata() {
            self.shared.patch().compile_error = Some(error);
            return false;
        }
        self.shared.publish_graph();
        // Publish it back even when nothing was restored. A project saved
        // without the editor ever being opened would otherwise store the empty
        // string, and then the defaults it was running under — the sub-block
        // size among them — would not be in the file at all.
        if self.params.state.acknowledge(received.generation) {
            self.shared.store_state();
        }
        true
    }

    /// Load a sub-plugin specified via environment variables, used for headless development and testing.
    ///
    /// `AUDIO_GRAPH_SUB` specifies a `.vst3` or `.clap` path to load, and `AUDIO_GRAPH_SUB_BIND`
    /// optionally specifies a parameter ID for slot 0.
    ///
    /// Only consulted when nothing was restored from state, so it can never
    /// override a real project.
    fn load_development_override(&mut self) {
        // Never override a real project: state wins.
        if self.shared.main().host.is_loaded(0) {
            return;
        }
        let Ok(path) = std::env::var("AUDIO_GRAPH_SUB") else {
            return;
        };
        if let Err(e) = self
            .shared
            .main()
            .host
            .load(0, std::path::Path::new(&path), None)
        {
            log::warn!("audio-graph: AUDIO_GRAPH_SUB failed to load: {e}");
            return;
        }
        log::info!("audio-graph: loaded {path} via AUDIO_GRAPH_SUB");

        if let Ok(id) = std::env::var("AUDIO_GRAPH_SUB_BIND") {
            match id.parse::<u32>() {
                Ok(id) => {
                    if let Err(e) =
                        self.shared
                            .main()
                            .host
                            .bind_slot(0, 0, plugin_host::ParamId(id))
                    {
                        log::warn!("audio-graph: AUDIO_GRAPH_SUB_BIND: {e}");
                    }
                }
                Err(_) => log::warn!("audio-graph: AUDIO_GRAPH_SUB_BIND is not a number"),
            }
        }
        self.shared.adopt_default_patch();
        self.shared.store_state();
    }

    /// Write the wrapper's state back into the persisted field.
    ///
    /// Called whenever the sub-plugin or the slot table changes, so the DAW has
    /// something current to save whenever it decides to.
    pub fn store_state(&self) {
        self.shared.store_state();
    }

    /// Returns the latency to report, or `None` if activation failed.
    pub fn activate(
        &mut self,
        kind: WrapperKind,
        layout: &AudioIOLayout,
        config: &BufferConfig,
    ) -> Option<u32> {
        self.kind = kind;
        self.channels = layout.main_output_channels.map_or(2, |c| c.get());

        // A processor built for an earlier configuration must not be reused,
        // and an instance that has never run has none to give back, so this
        // costs nothing on a first activation.
        self.deactivate();

        // Whether the DAW has put a project or a preset in front of us since we
        // last looked. Asking instead whether a sub-plugin is loaded answers a
        // different question, and gets both halves of this wrong: a patch whose
        // plugins sit in instances other than the first would be read back in
        // on every activation, and a preset dropped on a patch that does have
        // one would never be read at all.
        if self.shared.state_is_unseen() {
            // Nothing to start the blob's sub-plugins against yet: the
            // configuration this activation carries is settled further down,
            // and starting them here as well would leave a processor that
            // never gets handed back.
            self.shared.main().config = None;
            if self.restore_state() {
                self.load_development_override();
            }
        }

        let max_block = config.max_buffer_size;
        let input_channels = match kind {
            WrapperKind::Effect => layout.main_input_channels.map_or(0, |c| c.get()),
            WrapperKind::Instrument => 0,
        };
        // The wrapper's own input buses: the main one, then whatever the DAW
        // gave us for aux. An `AudioIn` node names a bus by index into this, so
        // it is what the engine has to be told about.
        self.daw_inputs = std::iter::once(input_channels)
            .filter(|&c| c > 0)
            .chain(layout.aux_input_ports.iter().map(|c| c.get()))
            .map(|c| c.min(2) as u16)
            .collect();
        let total_in: u32 = self.daw_inputs.iter().map(|&c| u32::from(c)).sum();

        self.input_scratch = vec![0.0; (total_in.max(1) * max_block) as usize];
        self.output_scratch = vec![0.0; (self.channels * max_block) as usize];
        self.daw_slots = vec![0.0; SLOT_COUNT];
        self.events = Vec::with_capacity(1024);
        self.events_dropped = 0;
        self.out_events = InstanceEventSink::with_capacity(256);
        self.ended_notes = Vec::with_capacity(MAX_LIVE_NOTES);
        // Every allocation the audio path needs happens here. `SlotSchedule`
        // is sized for the finest resolution on offer, so the user can change
        // it mid-playback without this being redone.
        self.schedule = SlotSchedule::new(LANES, max_block, self.shared.resolution()).ok()?;
        // The graph's audio buffers, sized for the ceilings rather than for the
        // current patch, so a recompile never asks for memory.
        self.engine.prepare(max_block, &self.daw_inputs.clone());
        // The editor needs it to show a delay's floor in seconds. It never
        // reaches the audio path this way — that gets the rate from the
        // transport, block by block.
        self.shared.set_sample_rate(config.sample_rate);

        let audio_config = AudioConfig {
            sample_rate: config.sample_rate as f64,
            max_block_size: max_block,
            input_channels,
            output_channels: self.channels,
            aux_inputs: Default::default(),
            aux_outputs: Default::default(),
            // A DAW re-activates on every render mode change, so the mode
            // named here is the one this run is under. A sub-plugin that
            // trades accuracy for latency to keep up with a sound card is
            // entitled to know when it no longer has to.
            offline: config.process_mode == ProcessMode::Offline,
            ..Default::default()
        };
        if let Err(error) = self.shared.activate(audio_config) {
            log::warn!("audio-graph: sub-plugin failed to activate: {error}");
        }
        self.reported_latency = self.shared.latency();
        Some(self.reported_latency)
    }

    pub fn deactivate(&mut self) {
        self.shared.deactivate();
        // The audio thread will not run again until the next activate, so give
        // the program back now rather than leaving the main thread's `Handoff`
        // holding a value nobody will ever collect.
        drop(self.engine.release());
    }

    pub fn reset(&mut self) {
        self.engine.reset();
        // The processors are reset by the next block, which holds their lock
        // anyway. Taking it here would make the audio thread, where CLAP calls
        // this, wait for whatever the editor is doing with them.
        self.reset_processors = true;
    }

    pub fn process<P: Plugin>(
        &mut self,
        buffer: &mut Buffer,
        aux: &mut AuxiliaryBuffers,
        context: &mut impl ProcessContext<P>,
    ) -> ProcessStatus {
        let frames = buffer.samples() as u32;
        if frames > self.schedule.max_frames() {
            for channel in buffer.as_slice() {
                channel.fill(0.0);
            }
            return ProcessStatus::Error("block exceeds prepared schedule");
        }
        let channels = buffer.channels() as u32;

        // Collect note input before touching audio: the sub-plugin wants a
        // single ordered event stream.
        self.events.clear();
        while let Some(event) = context.next_event() {
            if let Some(converted) = convert_note(&event) {
                if self.events.len() < self.events.capacity() {
                    self.events.push(Event::Note(converted));
                } else {
                    self.events_dropped += 1;
                }
            }
        }

        let mut state = match self.shared.begin_block(&mut self.engine) {
            Some(state) => state,
            None => return silence(buffer),
        };
        if std::mem::take(&mut self.reset_processors)
            && let Some(processor) = state.processor.as_mut()
        {
            processor.reset();
        }
        if std::mem::take(&mut state.reset_notes) {
            self.ended_notes.clear();
            self.engine.reset_notes(&mut self.ended_notes);
            report_ended(&self.ended_notes, context);
        }

        // Read off the engine rather than off the compiler, so the DAW is told
        // about a program the audio is already coming out of: a sub-plugin that
        // turns its lookahead on is recompiled around on the main thread, and
        // this is the block that first runs the result. Saying so is the audio
        // thread's job because this is the only place the wrapper is handed
        // something that can reach the host between activations.
        let latency = self.engine.latency();
        if latency != self.reported_latency {
            self.reported_latency = latency;
            context.set_latency_samples(latency);
        }

        // Throwing the graph's state away happens here rather than in
        // `reset`, which belongs to the DAW: this is the only place the
        // wrapper holds the engine, the sub-plugins and a way to tell the DAW
        // that the notes it asked for are over, all at once.
        //
        // Before the block runs rather than after, because a reset asked for
        // while a key is down is asked for *now*; a note arriving in this same
        // block is later than the request and is heard.
        let wanted = self.shared.take_reset();
        let notes_off = all_notes_off(&self.events);
        if wanted || notes_off {
            self.ended_notes.clear();
            if wanted {
                self.engine.reset_everything(&mut self.ended_notes);
            } else {
                // See `all_notes_off`: what arrives on the wire takes the
                // notes and leaves the patch alone.
                self.engine.reset_notes(&mut self.ended_notes);
            }
            report_ended(&self.ended_notes, context);
            if let Some(processor) = state.processor.as_mut() {
                processor.reset();
            }
        }

        // Nothing loaded is not the same as nothing to do: a patch can be a
        // delay line and a mix with no sub-plugin anywhere in it, and passing
        // the input through would be exactly the invisible route the graph
        // exists to make visible. The graph runs either way; a plugin node with
        // no plugin behind it produces silence, which `NoInstances` is.
        let granularity = self.shared.granularity(state.resolution);
        let processor = state.processor.as_mut();

        self.params.slot_values(&mut self.daw_slots);
        // nice-plug hands out per-channel slices; the host API wants one flat
        // planar block, so the copy is the price of a boundary that could later
        // become shared memory.
        let frame_len = frames as usize;
        let input_channels = match self.kind {
            WrapperKind::Effect => channels.min(2),
            WrapperKind::Instrument => 0,
        };
        // The main bus first, then each aux bus, packed — the same layout a
        // plugin's input region uses.
        let mut at = 0usize;
        {
            let slices = buffer.as_slice_immutable();
            for src in slices.iter().take(input_channels as usize) {
                let dst = &mut self.input_scratch[at..at + frame_len];
                dst.copy_from_slice(&src[..frame_len]);
                at += frame_len;
            }
        }
        for bus in 0..aux.inputs.len() {
            let slices = aux.inputs[bus].as_slice_immutable();
            let width = self
                .daw_inputs
                .get(usize::from(input_channels > 0) + bus)
                .copied()
                .unwrap_or(0) as usize;
            for ch in 0..width {
                let dst = &mut self.input_scratch[at..at + frame_len];
                match slices.get(ch) {
                    Some(src) => dst.copy_from_slice(&src[..frame_len]),
                    // A DAW is allowed to hand us fewer channels than it
                    // promised on a bus nobody connected.
                    None => dst.fill(0.0),
                }
                at += frame_len;
            }
        }
        let total_in = at / frame_len.max(1);

        let out_channels = self.channels.min(channels);
        let transport = context.transport();
        let time = TimeContext {
            tempo_bpm: transport.tempo.unwrap_or(120.0),
            time_sig_numerator: transport.time_sig_numerator.unwrap_or(4),
            time_sig_denominator: transport.time_sig_denominator.unwrap_or(4),
            project_time_samples: transport.pos_samples().unwrap_or(0),
            project_time_music: transport.pos_beats().unwrap_or(0.0),
            bar_position_music: transport.bar_start_pos_beats().unwrap_or(0.0),
            playing: transport.playing,
            recording: transport.recording,
            loop_active: transport.loop_range_samples().is_some(),
            loop_range_music: transport.loop_range_beats(),
            loop_range_seconds: transport.loop_range_seconds(),
        };

        self.out_events.clear();
        // The engine owns schedule setup and stage ordering. The wrapper only
        // adapts DAW buffers and binds the sub-plugin processors for this block.
        let mut loaded;
        let mut empty = subhost_adapter::NoInstances;
        let nodes: &mut dyn subhost_adapter::AudioInstances = match processor {
            Some(processor) => {
                loaded = processor.bind(&time, &mut self.out_events);
                &mut loaded
            }
            None => &mut empty,
        };
        self.engine.run_block(
            &mut self.schedule,
            &self.daw_slots,
            &self.events,
            frames,
            granularity,
            transport.sample_rate as f64,
            transport.tempo.unwrap_or(120.0),
            &self.input_scratch[..(total_in as u32 * frames).max(1) as usize],
            &mut self.output_scratch[..(out_channels * frames) as usize],
            nodes,
        );
        // CLAP reports an edit made in the plugin's window while it is
        // processing as an output event, here, rather than through the host
        // context; VST3 reports it there instead.
        for output in self.out_events.events() {
            if let Event::Param(
                ParamEvent::GestureBegin { id, .. }
                | ParamEvent::SetValue {
                    id,
                    target: Target::Global,
                    ..
                },
            ) = output.event
            {
                self.shared.touched().record(output.source.index, id.0);
            }
        }
        if self.out_events.overflowed()
            || state
                .processor
                .as_ref()
                .is_some_and(|processor| processor.failed())
        {
            self.shared.report_processing_error(state.document);
            self.ended_notes.clear();
            self.engine.reset_notes(&mut self.ended_notes);
            if let Some(processor) = state.processor.as_mut() {
                processor.reset();
            }
            report_ended(&self.ended_notes, context);
            self.out_events.clear();
        }
        self.shared.report_note_losses(
            self.engine.notes_dropped() + self.events_dropped,
            self.engine.notes_stolen(),
        );
        // What the editor's meters show. The DAW's own parameter value stops
        // being the answer the moment the graph drives a slot.
        self.shared
            .report_slots(self.schedule.row(self.schedule.row_count() - 1));
        self.shared
            .report_sockets(self.engine.publication(), self.engine.registers());

        let status = if self.engine.has_audio() {
            ApiStatus::Continue
        } else {
            // Nothing is drawn between the input and the output, so nothing
            // comes out. The wrapper used to pass audio through here — and to
            // run a lone sub-plugin straight through — but an audible route the
            // canvas does not show is a route the user cannot edit, so the only
            // routing left is the one in the graph. `Graph::default_patch`
            // draws the through-connection a new instance starts with.
            for ch in 0..channels as usize {
                buffer.as_slice()[ch][..frame_len].fill(0.0);
            }
            settle_notes(
                &mut self.engine,
                &self.out_events,
                &mut self.ended_notes,
                context,
            );
            return ProcessStatus::Normal;
        };

        // After the audio half, because that is where a note is handed to a
        // sub-plugin and where the sub-plugin's answer comes back.
        settle_notes(
            &mut self.engine,
            &self.out_events,
            &mut self.ended_notes,
            context,
        );

        if status == ApiStatus::Error {
            // Silence rather than noise, and rather than a bypass nothing on
            // the canvas asked for.
            for ch in 0..channels as usize {
                buffer.as_slice()[ch][..frame_len].fill(0.0);
            }
            return ProcessStatus::Normal;
        }

        let output = buffer.as_slice();
        for (ch, out) in output.iter_mut().take(out_channels as usize).enumerate() {
            out[..frame_len]
                .copy_from_slice(&self.output_scratch[ch * frame_len..(ch + 1) * frame_len]);
        }
        // Channels the sub-plugin did not write must not keep the input.
        for out in &mut output[out_channels as usize..channels as usize] {
            out[..frame_len].fill(0.0);
        }

        match status {
            // The sub-plugin may have a tail we cannot measure, and an
            // instrument keeps sounding after its input stops.
            ApiStatus::Silent => ProcessStatus::Normal,
            _ => ProcessStatus::KeepAlive,
        }
    }
}

/// Tell the DAW about the notes the graph has finished with.
///
/// A sub-plugin's `NOTE_END` says it is done with a note; a note every
/// sub-plugin is done with — or that reached none of them, because every branch
/// was gated shut — is one the DAW can stop holding a voice for. Saying so is
/// the honest answer either way, and CLAP asks for it.
///
/// The engine reclaims a port without native completion at delivery of its
/// note-off; that bookkeeping policy does not claim its release tail is over.
///
/// A free function rather than a method because the caller is holding a borrow
/// of the shared audio state for the whole block.
fn settle_notes<P: Plugin>(
    engine: &mut Engine,
    from_plugins: &InstanceEventSink,
    ended: &mut Vec<Ended>,
    context: &mut impl ProcessContext<P>,
) {
    ended.clear();
    engine.end_block(
        from_plugins.events().iter().map(|output| &output.event),
        ended,
    );
    report_ended(ended, context);
}

/// Tell the DAW the graph is done with each of these notes.
///
/// A host allocates a voice per note it sends and frees it on being told the
/// note is over, so a note the graph drops without a word is a voice the DAW
/// keeps for the rest of the session.
fn report_ended<P: Plugin>(ended: &[Ended], context: &mut impl ProcessContext<P>) {
    for note in ended {
        let _ = context.try_send_event(NoteEvent::VoiceTerminated {
            timing: 0,
            voice_id: note.daw_id.map_or(VoiceID::Wildcard, VoiceID::ID),
            channel: Channel::Number(note.channel.clamp(0, 15) as u8),
            key: Key::Number(note.key.clamp(0, 127) as u8),
        });
    }
}

/// Whether the block carries a channel-mode message that says to stop playing.
///
/// CC 123 is All Notes Off and CC 120 is All Sound Off. Both are answered the
/// same way and neither touches the patch: a DAW is free to send one on every
/// transport stop, so taking the key switch latches or the delay lines with it
/// would undo the user's settings a few times an hour. The editor's Reset is
/// the way to ask for that, and it is asked for once.
///
/// The message is not swallowed. A `CC In` node reading 123 is a strange patch
/// but it is the user's, and removing an event the DAW sent is not this
/// function's to do.
fn all_notes_off(events: &[Event]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, Event::Note(ApiNote::Cc { cc: 120 | 123, .. })))
}

/// Silence the output of a block the graph cannot run.
///
/// The processors are out of reach while a sub-plugin loads, while the graph
/// is rebuilt, and for a block that loses the race for their lock. Letting an
/// effect's input through then would play a route the canvas does not draw.
fn silence(buffer: &mut Buffer) -> ProcessStatus {
    for channel in buffer.as_slice() {
        channel.fill(0.0);
    }
    ProcessStatus::Normal
}

/// Convert nice-plug note events into plugin_host note and expression events.
///
/// Forwards note-on, note-off, voice termination, and per-note expressions (pressure,
/// volume, pan, tuning, vibrato, brightness) to the engine.
/// The host's `voice_id` is passed through as-is, including its absence.
/// Substituting the key number where the host supplies none would make an
/// invented id indistinguishable from one the host actually numbered, and
/// would collide the moment the same key overlapped itself.
fn convert_note<S>(event: &NoteEvent<S>) -> Option<ApiNote> {
    use plugin_host::NoteExpression as Expr;

    // The poly expressions all carry the same fields under different names, so
    // the shape is factored out and only the value differs.
    fn expression(
        timing: u32,
        voice_id: VoiceID,
        channel: Channel,
        key: Key,
        expression: Expr,
        value: f32,
    ) -> ApiNote {
        ApiNote::Expression {
            note_id: voice_id.id(),
            port: 0,
            channel: channel.number().map_or(-1, i16::from),
            key: key.number().map_or(-1, i16::from),
            expression,
            value: value as f64,
            sample_offset: timing,
        }
    }

    Some(match *event {
        NoteEvent::NoteOn {
            timing,
            voice_id,
            channel,
            key,
            velocity,
        } => ApiNote::NoteOn {
            note_id: voice_id.id(),
            port: 0,
            channel: channel.number().map_or(-1, i16::from),
            key: key.number().map_or(-1, i16::from),
            velocity: velocity as f64,
            sample_offset: timing,
        },
        NoteEvent::NoteOff {
            timing,
            voice_id,
            channel,
            key,
            velocity,
        } => ApiNote::NoteOff {
            note_id: voice_id.id(),
            port: 0,
            channel: channel.number().map_or(-1, i16::from),
            key: key.number().map_or(-1, i16::from),
            velocity: velocity as f64,
            sample_offset: timing,
        },
        NoteEvent::VoiceTerminated {
            timing,
            voice_id,
            channel,
            key,
        } => ApiNote::NoteEnd {
            note_id: voice_id.id(),
            port: 0,
            channel: channel.number().map_or(-1, i16::from),
            key: key.number().map_or(-1, i16::from),
            sample_offset: timing,
        },
        NoteEvent::PolyPressure {
            timing,
            voice_id,
            channel,
            key,
            pressure,
        } => expression(timing, voice_id, channel, key, Expr::Pressure, pressure),
        NoteEvent::PolyVolume {
            timing,
            voice_id,
            channel,
            key,
            gain,
        } => expression(timing, voice_id, channel, key, Expr::Volume, gain),
        NoteEvent::PolyPan {
            timing,
            voice_id,
            channel,
            key,
            pan,
        } => expression(timing, voice_id, channel, key, Expr::Pan, pan),
        NoteEvent::PolyTuning {
            timing,
            voice_id,
            channel,
            key,
            tuning,
        } => expression(timing, voice_id, channel, key, Expr::Tuning, tuning),
        NoteEvent::PolyVibrato {
            timing,
            voice_id,
            channel,
            key,
            vibrato,
        } => expression(timing, voice_id, channel, key, Expr::Vibrato, vibrato),
        NoteEvent::PolyExpression {
            timing,
            voice_id,
            channel,
            key,
            expression: value,
        } => expression(timing, voice_id, channel, key, Expr::Expression, value),
        NoteEvent::PolyBrightness {
            timing,
            voice_id,
            channel,
            key,
            brightness,
        } => expression(timing, voice_id, channel, key, Expr::Brightness, brightness),
        NoteEvent::MidiCC {
            timing,
            channel,
            cc,
            value,
        } => ApiNote::Cc {
            port: 0,
            channel: channel as i16,
            cc,
            value: value as f64,
            sample_offset: timing,
        },
        // nice-plug normalizes bend to `0..=1` with 0.5 at rest; the core model
        // is signed, so centre lands on an exact zero either way.
        NoteEvent::MidiPitchBend {
            timing,
            channel,
            value,
        } => ApiNote::PitchBend {
            port: 0,
            channel: channel as i16,
            value: value as f64 * 2.0 - 1.0,
            sample_offset: timing,
        },
        NoteEvent::MidiChannelPressure {
            timing,
            channel,
            pressure,
        } => ApiNote::ChannelPressure {
            port: 0,
            channel: channel as i16,
            value: pressure as f64,
            sample_offset: timing,
        },
        NoteEvent::MidiProgramChange {
            timing,
            channel,
            program,
        } => ApiNote::Midi {
            port: 0,
            data: [0xc0 | (channel & 0x0f), program & 0x7f, 0],
            sample_offset: timing,
        },
        // SysEx is generic over the plugin's own message type, which we do not
        // define, so there is nothing here to forward it as.
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CC, bend and channel pressure reaching the graph is the whole point of
    /// asking the host for `MidiConfig::MidiCCs`. Dropping them here instead
    /// would leave nothing downstream able to observe the difference.
    #[test]
    fn controllers_convert_instead_of_being_dropped() {
        let cc = convert_note(&NoteEvent::<()>::MidiCC {
            timing: 3,
            channel: 1,
            cc: 64,
            value: 1.0,
        });
        assert!(matches!(
            cc,
            Some(ApiNote::Cc {
                channel: 1,
                cc: 64,
                value,
                sample_offset: 3,
                ..
            }) if value == 1.0
        ));

        // nice-plug centres bend at 0.5; the core model centres it at zero.
        let bend = convert_note(&NoteEvent::<()>::MidiPitchBend {
            timing: 0,
            channel: 0,
            value: 0.5,
        });
        assert!(matches!(bend, Some(ApiNote::PitchBend { value, .. }) if value == 0.0));

        let pressure = convert_note(&NoteEvent::<()>::MidiChannelPressure {
            timing: 0,
            channel: 0,
            pressure: 0.25,
        });
        assert!(matches!(
            pressure,
            Some(ApiNote::ChannelPressure { value, .. }) if value == 0.25
        ));
    }

    /// The host's answer about voice identity is passed through, absence
    /// included. Substituting the key number here would make an invented id
    /// indistinguishable from a real one.
    #[test]
    fn a_missing_voice_id_stays_missing() {
        let on = convert_note(&NoteEvent::<()>::NoteOn {
            timing: 0,
            voice_id: VoiceID::Wildcard,
            channel: Channel::Number(0),
            key: Key::Number(60),
            velocity: 1.0,
        });
        assert!(matches!(on, Some(ApiNote::NoteOn { note_id: None, .. })));
    }

    /// A wildcard note-off keeps its scope instead of targeting channel zero or middle C.
    #[test]
    fn wildcard_note_off_keeps_its_scope() {
        let off = convert_note(&NoteEvent::<()>::NoteOff {
            timing: 7,
            voice_id: VoiceID::ID(42),
            channel: Channel::Wildcard,
            key: Key::Wildcard,
            velocity: 0.5,
        });
        assert_eq!(
            off,
            Some(ApiNote::NoteOff {
                note_id: Some(42),
                port: 0,
                channel: -1,
                key: -1,
                velocity: 0.5,
                sample_offset: 7,
            })
        );
    }

    /// Per-note expression preserves independent voice, channel and key targeting.
    #[test]
    fn expression_targeting_survives_the_wrapper_boundary() {
        for (voice_id, channel, key, note_id, expected_channel, expected_key) in [
            (
                VoiceID::ID(42),
                Channel::Wildcard,
                Key::Wildcard,
                Some(42),
                -1,
                -1,
            ),
            (
                VoiceID::Wildcard,
                Channel::Number(15),
                Key::Number(127),
                None,
                15,
                127,
            ),
        ] {
            assert_eq!(
                convert_note(&NoteEvent::<()>::PolyPressure {
                    timing: 5,
                    voice_id,
                    channel,
                    key,
                    pressure: 0.25,
                }),
                Some(ApiNote::Expression {
                    note_id,
                    port: 0,
                    channel: expected_channel,
                    key: expected_key,
                    expression: plugin_host::NoteExpression::Pressure,
                    value: 0.25,
                    sample_offset: 5,
                })
            );
        }
    }
    use audio_graph_engine::{
        Graph, Lfo, Math, MathOp, NodeKind, ParamPort, Plugin, PluginPorts, Rate, Waveform, compile,
    };

    /// Helper to create a sub-plugin node with a parameter port for testing.
    ///
    /// The parameter lane is mapped immediately following the host slot table (`SINK_LANE`).
    fn param_sink(graph: &mut Graph) -> audio_graph_engine::NodeId {
        graph.add(
            NodeKind::Plugin(Plugin {
                instance: 0,
                ports: PluginPorts {
                    params: vec![ParamPort {
                        id: 0,
                        name: "p".into(),
                    }],
                    ..PluginPorts::default()
                },
            }),
            [200.0, 0.0],
        )
    }

    /// The lane `param_sink`'s parameter is driven through.
    const SINK_LANE: usize = SLOT_COUNT;

    /// The parameter side of one block, driven the way `process` drives it.
    ///
    /// No audio between the stages, which is right for a graph that has none.
    fn fill_lanes(engine: &mut Engine, schedule: &mut SlotSchedule, daw_slots: &[f64]) {
        let mut output = Vec::new();
        let mut nodes = subhost_adapter::NoInstances;
        engine.run_block(
            schedule,
            daw_slots,
            &[],
            128,
            audio_graph_engine::Granularity::default(),
            48_000.0,
            120.0,
            &[],
            &mut output,
            &mut nodes,
        );
    }

    /// Every sub-block is filled to the schedule's width, whether or not a
    /// graph is loaded.
    #[test]
    fn a_block_is_filled_to_the_schedules_width_whether_or_not_a_graph_runs() {
        let daw_slots = vec![0.42; SLOT_COUNT];
        let mut engine = Engine::new();
        let mut schedule = SlotSchedule::new(LANES, 512, 32).unwrap();

        // No program: every sub-block is the DAW's values, and the graph's own
        // lanes are quiet.
        fill_lanes(&mut engine, &mut schedule, &daw_slots);
        assert!(schedule.row_count() > 0);
        for index in 0..schedule.row_count() {
            let block = schedule.row(index);
            assert_eq!(block.len(), LANES);
            assert!(block[..SLOT_COUNT].iter().all(|&v| v == 0.42));
            assert!(
                block[SLOT_COUNT..].iter().all(|&v| v == 0.0),
                "a lane nothing drives has to be quiet"
            );
        }

        // With one: same width, and the graph's own lane now carries a value.
        let mut graph = Graph::new();
        let lfo = graph.add(
            NodeKind::Lfo(Lfo {
                waveform: Waveform::Saw,
                rate: Rate::Hz(4.0),
                phase: 0.0,
                depth: 0.5,
                offset: 0.5,
            }),
            [0.0, 0.0],
        );
        let scale = graph.add(
            NodeKind::Math(Math {
                op: MathOp::Multiply,
                b: 1.0,
            }),
            [100.0, 0.0],
        );
        let out = param_sink(&mut graph);
        graph.connect(lfo, 0, scale, 0);
        graph.connect(scale, 0, out, 0);

        let publisher = audio_graph_engine::ProgramPublisher::default();
        publisher.publish(compile(&graph, SLOT_COUNT).unwrap(), 48_000.0);
        assert!(engine.adopt(&publisher));

        fill_lanes(&mut engine, &mut schedule, &daw_slots);
        for index in 0..schedule.row_count() {
            let block = schedule.row(index);
            assert_eq!(block.len(), LANES);
            assert_eq!(block[0], 0.42, "an undriven slot stays the DAW's");
            assert!(
                block[SINK_LANE] != 0.0 || index == 0,
                "the graph's own lane carries what it drives"
            );
        }
    }
}
