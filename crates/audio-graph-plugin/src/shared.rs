//! Shared state accessible by both the editor UI and the audio processing thread.
//!
//! The arrangement here is the answer to one question: what may the audio
//! thread be made to wait for?
//!
//! One lock around everything is honest for loading a sub-plugin, which is rare,
//! slow and audibly disruptive whatever we do. But the editor also touches this
//! state sixty times a second to redraw and to tick the sub-plugin's window, and
//! each of those would be a chance for the audio thread to lose a block for no
//! reason at all. A graph editor makes it worse: dragging an LFO rate recompiles
//! continuously, and an audio path that drops a block per edit would make the
//! engine's own bugs indistinguishable from lock contention.
//!
//! So the state is split by how often it is touched rather than by what it is:
//!
//! - [`MainState`] — the sub-plugin host and what activating it needs. Reached
//!   constantly, and only ever from the main thread, so it needs no lock at
//!   all. `MainThread` turns that from a comment into a runtime check.
//! - [`Patch`] — the graph the user is editing. Behind a mutex rather than in
//!   `MainState` because the editor draws it and the editor does not always run
//!   on the main thread: baseview gives it one of its own on X11. Nothing here
//!   is a plugin object, so there is no thread affinity to lose, and the audio
//!   thread never touches it.
//! - [`AudioState`] — the live processors, behind a mutex the audio thread only
//!   ever *tries*, and which the main thread takes solely to start or stop a
//!   sub-plugin. Swapping a plugin mid-playback glitches, which is the honest
//!   cost of doing it at all, and nothing else contends.
//! - The compiled [`Program`][audio_graph_engine::Program] — prepared and published through a
//!   [`ProgramPublisher`], which the audio thread reads without any lock
//!   whatsoever. This is the path every graph edit takes, so it is the one that
//!   had to be free.

mod recovery;
mod replacement;
pub(crate) use recovery::ExportStamp;
use std::array;
use std::cell::{RefCell, RefMut};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::children::Children;
use crate::config::SLOT_COUNT;
use crate::document::{Document, DocumentState};
use crate::notification::{ErrorSource, Notifications, note_loss_message};
use crate::sockets::{LiveSockets, Socket};
use crate::state::{PluginRecord, PluginReference, SavedBinding, Settings, base64_encode};
use crate::touched::Touched;
use audio_graph_engine::NodeId;
use audio_graph_engine::{DEFAULT_QUANTUM, Granularity, Graph, Program, ProgramPublisher, compile};
use audio_graph_engine::{Endpoint, NodeKind, PluginPorts, PortType};
use parking_lot::Mutex;
use plugin_host::{AudioConfig, MainThread};
use subhost_adapter::{
    DEFAULT_RESOLUTION, InstanceEventSink, InstanceIo, ParamTarget, ResolvedTarget, SubHost,
    SubHostProcessors,
};

use crate::params::WrapperParams;
use crate::view::View;

#[derive(Default)]
struct ChildCapture {
    updates: Vec<(NodeId, Vec<u8>)>,
    failures: Vec<(NodeId, String)>,
}

type SlotBindings = Vec<(Option<String>, Option<(NodeId, SavedBinding)>)>;

thread_local! {
    static PATCH_THREAD: u64 = {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|next|next.checked_add(1)).expect("patch thread identities exhausted")
    };
}

pub struct PatchGuard<'a> {
    guard: parking_lot::MutexGuard<'a, Patch>,
    owner: &'a AtomicU64,
}

impl std::ops::Deref for PatchGuard<'_> {
    type Target = Patch;
    fn deref(&self) -> &Patch {
        &self.guard
    }
}

impl std::ops::DerefMut for PatchGuard<'_> {
    fn deref_mut(&mut self) -> &mut Patch {
        &mut self.guard
    }
}

impl Drop for PatchGuard<'_> {
    fn drop(&mut self) {
        self.owner.store(0, Ordering::Release);
    }
}

/// Everything reached from the main thread, and from nowhere else.
pub struct MainState {
    pub host: SubHost,
    children: Children,
    /// Remembered so the editor can activate a newly loaded sub-plugin without
    /// waiting for the DAW to call `activate` again.
    pub config: Option<AudioConfig>,
    /// Bus configurations required for each sub-plugin instance under the current program.
    ///
    /// Kept here rather than read back off the engine because the engine lives
    /// on the audio side of the wrapper, and this is needed on the main thread
    /// every time something is re-activated.
    pub instance_io: Vec<InstanceIo>,
    note_links: NoteLinks,
    last_publication: u64,
    /// Which sub-plugin parameter each graph-driven lane drives. Read at
    /// activate, like the slot bindings, so a new socket only reaches audio
    /// after a restart.
    pub graph_params: Vec<ParamTarget>,
    /// The running processors can still use the previous bindings while the canvas has a cycle.
    bound_slots: [Option<ResolvedTarget>; SLOT_COUNT],
    rebind_required: bool,
}

type NoteLinks = HashSet<((u32, u16), Endpoint, Endpoint)>;

struct Release {
    instance: u32,
    port: u16,
    after: u64,
}

// A generator can keep its output connected while losing the input that
// would have carried a held key's release. Follow note wires back from the
// children, ignoring unrelated branches and the order of rows on the canvas.
fn child_note_links(graph: &Graph, instances: &[(NodeId, u32)], program: &Program) -> NoteLinks {
    let mut pending = Vec::new();
    for io in program
        .instances()
        .iter()
        .filter(|io| !io.note_inputs.is_empty())
    {
        let Some(&(id, _)) = instances.iter().find(|(_, index)| *index == io.instance) else {
            continue;
        };
        let Some(node) = graph.node(id) else { continue };
        let NodeKind::Plugin(child) = &node.kind else {
            continue;
        };
        let ports = node.kind.input_ports();
        for (socket, bus) in child.ports.note_sockets() {
            pending.push((
                (io.instance, bus),
                Endpoint::new(id, ports[socket as usize].key),
            ));
        }
    }

    let mut links = HashSet::new();
    while let Some((destination, to)) = pending.pop() {
        if let Some(from) = graph.source_of(to.node, to.port)
            && links.insert((destination, from, to))
            && let Some(source) = graph.node(from.node)
        {
            pending.extend(
                source
                    .kind
                    .input_ports()
                    .into_iter()
                    .filter(|p| p.ty == PortType::Note)
                    .map(|p| (destination, Endpoint::new(source.id, p.key))),
            );
        }
    }
    links
}

impl MainState {
    fn slot_targets(&self) -> [Option<ResolvedTarget>; SLOT_COUNT] {
        array::from_fn(|slot| self.host.slots().resolved(slot))
    }
}

/// The graph being edited, reachable from whichever thread the editor is on.
pub struct Patch {
    content: DocumentState,
    pub(crate) document: u64,

    pub(crate) notifications: Notifications,
    /// Why the graph on screen is not the graph being heard.
    ///
    /// A cycle or a duplicate output is an ordinary thing to have halfway
    /// through an edit; the last program that compiled keeps running and the
    /// editor says why.
    pub compile_error: Option<String>,
}

impl Patch {
    fn new(document: u64, content: DocumentState) -> Self {
        let mut notifications = Notifications::default();
        if let DocumentState::Retained { recovery, .. } = &content {
            notifications.report(ErrorSource::State, recovery.reason());
        }
        Self {
            content,
            document,
            compile_error: None,
            notifications,
        }
    }

    pub fn graph(&self) -> Option<&Graph> {
        self.content.editable().map(Document::graph)
    }
    pub fn edit_graph<R>(&mut self, edit: impl FnOnce(&mut Graph) -> R) -> Result<R, String> {
        self.content
            .editable_mut()
            .ok_or("document is retained")?
            .edit_graph(edit)
    }
    pub(crate) fn edit_graph_with<R>(
        &mut self,
        candidate: &mut Graph,
        edit: impl FnOnce(&mut Graph) -> R,
    ) -> Result<R, String> {
        self.content
            .editable_mut()
            .ok_or("document is retained")?
            .edit_graph_with(candidate, edit)
    }
    pub(crate) fn restore_error(&self) -> Option<&str> {
        match &self.content {
            DocumentState::Retained { recovery, .. } => Some(recovery.reason()),
            _ => None,
        }
    }
}

/// Edits whose publication must agree with the lifetime of hosted children.
pub enum GraphEdit {
    AddPlugin {
        path: PathBuf,
        pos: [f32; 2],
    },
    RemoveNode(NodeId),
    Clear,
    Reset,
    /// Commit inline canvas edits that do not create or destroy native children.
    Publish,
}

/// The processor configuration and the earliest publication it can execute.
pub struct AudioState {
    pub(crate) document: u64,
    /// Missing or failed hosted processors are represented by silence through NoInstances.
    pub(crate) processor: Option<SubHostProcessors>,
    pub(crate) out_events: InstanceEventSink,
    pub(crate) reset_notes: bool,
    releases: Vec<Release>,
    /// The parameter resolution `processor` was sized for, and so the one the
    /// audio thread runs at: installed with it, so the two cannot disagree
    /// for the block in between. See [`SubHost::set_resolution`].
    pub(crate) resolution: u32,
    required_publication: u64,
    ready: bool,
}

impl AudioState {
    pub(crate) fn release_disconnected(&mut self, engine: &mut audio_graph_engine::Engine) -> bool {
        if self.releases.is_empty() {
            return true;
        }
        let mut complete = true;
        self.releases.retain(|r| {
            if engine.publication() <= r.after {
                return true;
            }
            if let Some(child) = self
                .processor
                .as_mut()
                .and_then(|p| p.get_mut(r.instance as usize))
            {
                let port = r.port as i16;
                complete &= if child.reports_note_end(port) {
                    // Keep the ID reserved until the child actually reports NOTE_END.
                    child.queue_release(plugin_host::NoteEvent::Choke {
                        port,
                        sample_offset: 0,
                    })
                } else {
                    engine
                        .release_note_input(r.instance, r.port, |event| child.queue_release(event))
                };
            }
            false
        });
        complete
    }
}

/// The handle both halves of the plugin hold.
///
/// Processor handles retain native resources independently of the main-side
/// table. Their return paths survive the last shared handle being released on
/// an executor or audio thread.
pub struct Shared {
    processing_error: AtomicU64,
    /// The parameter last moved in each sub-plugin's own window. Shared with
    /// the host context, which records the edits a format delivers there.
    touched: Arc<Touched>,
    /// The engine's running totals of note events dropped and notes stolen,
    /// stored by the audio thread after every block.
    ///
    /// Stored rather than added to, so a count the engine zeroes on a reset
    /// reads as zero here as well.
    note_losses: [AtomicU64; 2],
    /// The totals the current notification was written from. Main thread
    /// only; it keeps the tick from taking the patch lock when nothing moved.
    note_losses_shown: [AtomicU64; 2],
    main: MainThread<RefCell<MainState>>,
    patch: Mutex<Patch>,
    patch_owner: AtomicU64,
    audio: Mutex<AudioState>,
    programs: ProgramPublisher,
    /// Sub-block size in samples: how often a stage caught in an audio loop
    /// runs.
    ///
    /// Stored as a standalone atomic rather than in `MainState` because the audio
    /// thread reads it every block and must not have to acquire a lock to do so.
    quantum: AtomicU32,
    /// Parameter resolution in samples: how often a parameter value is known.
    /// An atomic for the same reason as `quantum`.
    resolution: AtomicU32,
    /// What the DAW is running at, so the editor can show a delay's floor in
    /// seconds. Bits of an `f32`, the same trick `live` uses.
    sample_rate: AtomicU32,
    /// What the last graph to compile costs the DAW in samples.
    ///
    /// Kept here rather than read off the engine, because the engine only ever
    /// receives a program on the audio thread and the number is wanted on the
    /// main one, at the moment the DAW asks what to align the track by.
    latency: AtomicU32,
    /// What each slot is actually worth after the graph has had its say.
    ///
    /// Written by the audio thread once per block and read by the editor. Two
    /// relaxed stores per driven slot, no ordering with anything, and the only
    /// consequence of a stale read is a meter a frame behind — which is a
    /// meter. Without it the editor cannot show that an LFO is doing anything,
    /// because the DAW's parameter value does not move when the graph is what
    /// is driving the slot.
    live: [AtomicU32; SLOT_COUNT],
    /// What each param socket carried at the end of the last block, for the
    /// controls a wired socket stands in for.
    sockets: LiveSockets,
    params: Arc<WrapperParams>,
    /// Bumped whenever something the editor displays has changed shape — a
    /// different sub-plugin, a different set of bindings.
    ///
    /// The editor draws from a cached snapshot rather than rebuilding a
    /// two-thousand-entry parameter list sixty times a second, and this is how
    /// it knows the snapshot is stale.
    generation: AtomicU64,
    /// What the editor should draw, rebuilt on the main thread.
    ///
    /// Published rather than read directly because everything in it comes from
    /// the sub-plugin host, which only the main thread may touch.
    view: Mutex<View>,
    /// Work the editor asked for and may not carry out itself.
    ///
    /// Used where the editor has a thread of its own — see the editor's
    /// `dispatch`. Drained by the tick, which is on the host's main thread.
    posted: Mutex<Vec<Task>>,
    /// Whether the editor's window is open, which is what decides how often
    /// the tick has anything to do.
    editor_open: AtomicBool,
    /// Whether the user has asked for the graph's state to be thrown away.
    ///
    /// An atomic rather than a [`Task`], because the state to throw away is
    /// the engine's and the engine is only ever reachable from the audio
    /// thread — a main-thread task could not do the work if it were handed it.
    /// So the request waits here and the next block collects it.
    ///
    /// A flag and not a count: two clicks before a block runs are one reset,
    /// which is what a user pressing it twice because nothing seemed to happen
    /// means by it.
    reset_wanted: AtomicBool,
}

/// One piece of main-thread work handed over by the editor.
type Task = Box<dyn FnOnce(&Arc<Shared>) + Send>;

impl Drop for Shared {
    fn drop(&mut self) {
        // The last Arc can be released by the executor or audio thread. Each
        // processor carries its own owner-thread return path.
        self.audio.get_mut().processor.take();
    }
}

impl Shared {
    pub fn new(host: SubHost, params: Arc<WrapperParams>) -> Arc<Shared> {
        Shared::with_touched(host, params, Arc::default())
    }

    /// As [`new`][Self::new], recording parameter touches into `touched` —
    /// the table the host context behind `host` records into too.
    pub fn with_touched(
        host: SubHost,
        params: Arc<WrapperParams>,
        touched: Arc<Touched>,
    ) -> Arc<Shared> {
        let shared = Arc::new(Shared {
            processing_error: AtomicU64::new(0),
            touched,
            note_losses: array::from_fn(|_| AtomicU64::new(0)),
            note_losses_shown: array::from_fn(|_| AtomicU64::new(0)),
            main: MainThread::new(RefCell::new(MainState {
                host,
                children: Children::default(),
                config: None,
                instance_io: Vec::new(),
                note_links: HashSet::new(),
                last_publication: 0,
                graph_params: Vec::new(),
                bound_slots: [None; SLOT_COUNT],
                rebind_required: false,
            })),
            patch: Mutex::new(Patch::new(0, DocumentState::Editable(Document::new()))),
            patch_owner: AtomicU64::new(0),
            audio: Mutex::new(AudioState {
                document: 0,
                processor: None,
                out_events: InstanceEventSink::new(),
                reset_notes: false,
                releases: Vec::new(),
                resolution: DEFAULT_RESOLUTION,
                required_publication: 0,
                ready: true,
            }),
            programs: ProgramPublisher::default(),
            quantum: AtomicU32::new(DEFAULT_QUANTUM),
            resolution: AtomicU32::new(DEFAULT_RESOLUTION),
            // Until the DAW says otherwise. A wrong rate here only makes the
            // floor shown in the editor wrong, never the audio.
            sample_rate: AtomicU32::new(48_000f32.to_bits()),
            latency: AtomicU32::new(0),
            live: array::from_fn(|_| AtomicU32::new(0)),
            sockets: LiveSockets::default(),
            params,
            generation: AtomicU64::new(0),
            view: Mutex::new(View::default()),
            posted: Mutex::new(Vec::new()),
            editor_open: AtomicBool::new(false),
            reset_wanted: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&shared);
        shared
            .params
            .state
            .install_capture(move || weak.upgrade()?.capture_state());
        shared
    }

    /// # Panics
    /// If called from any thread but the one that created the plugin.
    pub fn main(&self) -> RefMut<'_, MainState> {
        self.main.get().borrow_mut()
    }

    /// Whether this thread is the one the plugin was created on.
    ///
    /// For callers that have to *ask* rather than assert. The periodic tick is
    /// posted through nice-plug's `execute_gui`, and one backend — VST3 on
    /// Linux — runs those on a worker thread rather than a main thread,
    /// because Linux has no main thread to speak of. Panicking there would
    /// turn a tick we simply cannot deliver into a crash.
    pub fn on_main_thread(&self) -> bool {
        self.main.is_owner()
    }

    /// Main-thread access that declines rather than panicking when the state
    /// is already borrowed further up the stack.
    ///
    /// Ticking resizes windows, resizing dispatches messages, and a message
    /// can land back inside something that is already holding this. The tick
    /// is periodic, so skipping one costs a frame and nothing else.
    ///
    /// # Panics
    /// If called from any thread but the one that created the plugin.
    pub fn try_main(&self) -> Option<RefMut<'_, MainState>> {
        self.main.get().try_borrow_mut().ok()
    }

    /// The graph being edited.
    ///
    /// Any thread. Held only for as long as it takes to read or edit — the
    /// editor takes it for a frame, the main thread to compile.
    ///
    /// Native preparation, document acceptance, and native release take their
    /// respective guards in sequence so editing and native callbacks never wait
    /// for one another while holding both main and patch.
    pub fn patch(&self) -> PatchGuard<'_> {
        let guard = self.patch.lock();
        self.patch_owner
            .store(PATCH_THREAD.with(|thread| *thread), Ordering::Release);
        PatchGuard {
            guard,
            owner: &self.patch_owner,
        }
    }

    fn capture_patch(&self) -> Option<PatchGuard<'_>> {
        if self.patch_owner.load(Ordering::Acquire) == PATCH_THREAD.with(|thread| *thread) {
            return None;
        }
        Some(self.patch())
    }

    /// What the editor should draw.
    ///
    /// `None` while the main thread is rebuilding it: a frame that cannot have
    /// it draws the previous snapshot, which looks like nothing happened, as
    /// opposed to blanking the window for one frame.
    pub(crate) fn try_view(&self) -> Option<parking_lot::MutexGuard<'_, View>> {
        self.view.try_lock()
    }

    /// Rebuild what the editor draws. Main thread only, from the tick.
    ///
    /// Read labels from the document even for missing children. Drop the
    /// patch guard before accessing the main-thread host for live metadata.
    pub(crate) fn publish_view(&self) {
        let patch = self.patch();
        let Some(document) = patch.content.editable() else {
            return;
        };
        let Some(mut view) = self.try_view() else {
            return;
        };
        let generation = self.generation();
        let document_data = (!view.is_current(generation)).then(|| {
            let names = document
                .children()
                .map(|(node, child)| (node, child.reference.display_name.clone()))
                .collect();
            let slots = document
                .slots()
                .iter()
                .enumerate()
                .filter_map(|(index, slot)| {
                    Some((index, slot.binding.as_ref()?.param_name.clone(), false))
                })
                .collect::<Vec<_>>();
            (names, slots)
        });
        drop(patch);

        let Some(state) = self.try_main() else { return };
        view.refresh_host(&state.host, generation);
        if let Some((names, mut slots)) = document_data {
            for (index, _, resolved) in &mut slots {
                *resolved = state.host.slots().resolved(*index).is_some();
            }
            view.instances_by_node = state.children.iter().collect();
            view.plugin_names = names;
            view.slots = slots;
        }
    }

    /// Hand `task` to the main thread, to run on its next tick.
    ///
    /// The route out of a draw callback, and the only one. A GUI toolkit's draw
    /// callback is not a safe place to load a plugin or touch a window — those
    /// calls dispatch messages, and the message lands back inside the toolkit
    /// while it is still in the middle of the frame that started it, which
    /// egui-baseview answers with a `RefCell` violation inside a callback that
    /// cannot unwind. So the draw callback may only *record* what the user
    /// asked for, and this is where the record goes.
    ///
    /// It is also the route across threads, which is the same route because
    /// baseview does not always give the editor the host's thread. The queue
    /// belongs to the plugin instance rather than to the editor, so an editor
    /// closing cannot cancel what it just posted.
    pub fn post_main(&self, task: impl FnOnce(&Arc<Shared>) + Send + 'static) {
        self.posted.lock().push(Box::new(task));
    }

    /// Run everything the editor posted. Main thread only, from the tick.
    pub fn run_posted(self: &Arc<Shared>) {
        // The guard is dropped before a single task runs, and has to be: a task
        // is free to post another, and that would deadlock against a lock still
        // held here. Taking the queue whole rather than popping one at a time
        // also settles what a re-entrant call sees — an empty queue, so no task
        // can be started twice or lost.
        let tasks = {
            let mut posted = self.posted.lock();
            std::mem::take(&mut *posted)
        };
        for task in tasks {
            task(self);
        }
    }

    /// Whether the editor's window is open.
    pub fn editor_open(&self) -> bool {
        self.editor_open.load(Ordering::Relaxed)
    }

    pub fn set_editor_open(&self, open: bool) {
        self.editor_open.store(open, Ordering::Relaxed);
    }

    /// Observes availability without allowing callers to replace the configuration.
    pub fn try_audio(&self) -> Option<impl std::ops::Deref<Target = AudioState> + '_> {
        self.audio.try_lock()
    }

    /// Blocking access, for the rare heavy operations that must not be skipped:
    /// starting a sub-plugin, stopping one, resetting after a transport jump.
    /// None of them happen while audio is flowing normally.
    pub(crate) fn audio(&self) -> parking_lot::MutexGuard<'_, AudioState> {
        self.audio.lock()
    }

    /// Attempts to adopt an update while its processor configuration is stable.
    pub fn adopt_program(&self, engine: &mut audio_graph_engine::Engine) -> bool {
        let Some(state) = self.try_audio() else {
            return false;
        };
        state.ready && engine.adopt(&self.programs)
    }

    /// Locks the processor configuration for one block and admits only a matching plan.
    pub(crate) fn begin_block(
        &self,
        engine: &mut audio_graph_engine::Engine,
    ) -> Option<parking_lot::MutexGuard<'_, AudioState>> {
        let state = self.audio.try_lock()?;
        if !state.ready {
            return None;
        }
        engine.adopt(&self.programs);
        (engine.publication() >= state.required_publication).then_some(state)
    }

    pub fn has_processors(&self) -> bool {
        self.audio().processor.is_some()
    }

    pub fn params(&self) -> &Arc<WrapperParams> {
        &self.params
    }

    pub fn quantum(&self) -> u32 {
        self.quantum.load(Ordering::Relaxed)
    }

    pub fn set_quantum(&self, quantum: u32) {
        if audio_graph_engine::QUANTUM_CHOICES.contains(&quantum) {
            self.edit_settings(|settings| settings.sub_block = quantum);
        }
    }

    pub fn resolution(&self) -> u32 {
        self.resolution.load(Ordering::Relaxed)
    }

    pub fn set_resolution(&self, resolution: u32) {
        if subhost_adapter::RESOLUTION_CHOICES.contains(&resolution) {
            self.edit_settings(|settings| settings.param_resolution = resolution);
        }
    }

    fn edit_settings(&self, edit: impl FnOnce(&mut Settings)) {
        let mut patch = self.patch();
        let Some(document) = patch.content.editable_mut() else {
            return;
        };
        let mut settings = document.settings();
        edit(&mut settings);
        if document.set_settings(settings) {
            self.sync_settings(document);
            self.params.state.edited();
        }
    }

    /// Both ways the block is cut, as the engine takes them, given the
    /// resolution the running processors were sized for.
    pub(crate) fn granularity(&self, resolution: u32) -> Granularity {
        Granularity {
            resolution,
            quantum: self.quantum(),
        }
    }

    /// Ask for the graph's state to be thrown away on the next block.
    ///
    /// Any thread: this is one store, and the editor may call it from inside a
    /// draw callback for the same reason it may read `quantum` there.
    pub fn request_reset(&self) {
        self.reset_wanted.store(true, Ordering::Relaxed);
    }

    /// Whether a reset was asked for, taking the request if so.
    ///
    /// Audio thread. The caller has to be able to carry it out then and there:
    /// a request taken and not honoured is one the user has no way of
    /// repeating short of clicking again.
    pub fn take_reset(&self) -> bool {
        self.reset_wanted.swap(false, Ordering::Relaxed)
    }

    pub fn sample_rate(&self) -> f32 {
        f32::from_bits(self.sample_rate.load(Ordering::Relaxed))
    }

    pub fn set_sample_rate(&self, rate: f32) {
        self.sample_rate.store(rate.to_bits(), Ordering::Relaxed);
    }

    /// What to tell the DAW the track has to be pulled forward by.
    ///
    /// The whole answer: a plugin's own latency reaches this through the node
    /// that names it, and the compiler lines the parallel paths up against the
    /// longest of them. A plugin nothing routes through contributes nothing,
    /// which is why the plugins are not asked directly.
    pub fn latency(&self) -> u32 {
        self.latency.load(Ordering::Relaxed)
    }

    /// Report the slot values the sub-plugin is actually being driven with.
    /// Audio thread; lock-free and allocation-free.
    pub fn report_slots(&self, values: &[f64]) {
        for (cell, &value) in self.live.iter().zip(values) {
            cell.store((value as f32).to_bits(), Ordering::Relaxed);
        }
    }

    /// The same values, for the editor's meters.
    pub fn live_slots(&self) -> [f32; SLOT_COUNT] {
        array::from_fn(|i| f32::from_bits(self.live[i].load(Ordering::Relaxed)))
    }

    /// Report what every param socket carried in the block just run.
    /// Audio thread; lock-free and allocation-free.
    pub fn report_sockets(&self, publication: u64, registers: &[f64]) {
        self.sockets.report(publication, registers);
    }

    /// What each param output socket carried at the end of the last block.
    pub fn live_sockets(&self, document: u64) -> Vec<(Socket, f64)> {
        self.sockets.read(document)
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn document_generation(&self) -> u64 {
        self.patch().document
    }

    /// A delayed report cannot attach an error to a replacement document. Non-audio threads only.
    pub fn report_error(&self, document: u64, source: ErrorSource, message: &str) {
        let mut patch = self.patch();
        if patch.document == document {
            patch.notifications.report(source, message);
        }
    }

    /// Clearing a notification does not change the recovery or save policy. Non-audio threads only.
    pub fn clear_error(&self, document: u64, source: ErrorSource) {
        let mut patch = self.patch();
        if patch.document == document {
            patch.notifications.clear(source);
        }
    }

    /// Available even when the editor has never opened. Non-audio threads only.
    pub fn error_message(&self, source: ErrorSource) -> Option<String> {
        self.patch().notifications.message(source)
    }

    /// Audio thread: zero means no report, so the document is encoded as its generation plus one.
    pub(crate) fn report_processing_error(&self, document: u64) {
        self.processing_error.store(document + 1, Ordering::Release);
    }

    /// Where edits made in the sub-plugins' own windows are recorded.
    pub fn touched(&self) -> &Touched {
        &self.touched
    }

    /// Audio thread: the engine's totals after a block.
    pub(crate) fn report_note_losses(&self, dropped: u64, stolen: u64) {
        self.note_losses[0].store(dropped, Ordering::Relaxed);
        self.note_losses[1].store(stolen, Ordering::Relaxed);
    }

    /// Main thread: shows the totals as a notification on the current
    /// document, or takes it down once the engine is back at zero.
    pub(crate) fn collect_note_losses(&self) {
        let now = [0, 1].map(|i| self.note_losses[i].load(Ordering::Relaxed));
        let shown = [0, 1].map(|i| self.note_losses_shown[i].load(Ordering::Relaxed));
        if now == shown {
            return;
        }
        for (slot, value) in self.note_losses_shown.iter().zip(now) {
            slot.store(value, Ordering::Relaxed);
        }
        let document = self.document_generation();
        match note_loss_message(now[0], now[1]) {
            Some(message) => self.report_error(document, ErrorSource::Notes, &message),
            None => self.clear_error(document, ErrorSource::Notes),
        }
    }

    pub(crate) fn collect_processing_error(&self) {
        let encoded = self.processing_error.swap(0, Ordering::AcqRel);
        if encoded != 0 {
            self.report_error(
                encoded - 1,
                ErrorSource::Processing,
                "Audio processing failed or its event buffer overflowed. Processing was reset.",
            );
        }
    }

    pub fn child_instances(&self) -> Vec<(NodeId, subhost_adapter::InstanceId)> {
        self.main().children.iter().collect()
    }
    pub fn graph(&self) -> Graph {
        self.patch().graph().cloned().unwrap_or_default()
    }
    pub fn edit_graph_data<R>(&self, edit: impl FnOnce(&mut Graph) -> R) -> Result<R, String> {
        self.patch().edit_graph(edit)
    }
    pub fn add_plugin(&self, path: &Path, pos: [f32; 2]) -> Result<NodeId, String> {
        {
            let patch = self.patch();
            let document = patch.content.editable().ok_or("document is retained")?;
            if document.graph().remaining_node_ids() == 0 {
                return Err("node identities exhausted".into());
            }
            if pos.iter().any(|coordinate| !coordinate.is_finite()) {
                return Err("non-finite node position".into());
            }
        }
        self.suspend();
        let result = self.load_child(None, path, None, None, |document, reference, ports| {
            document.add_plugin(reference, ports, pos)
        });
        if result.is_ok() {
            self.params.state.edited();
        }
        self.finish_child_edit(result)
    }
    fn prepare_child(
        &self,
        node: Option<NodeId>,
        path: &Path,
        class_id: Option<&str>,
        state: Option<&[u8]>,
    ) -> Result<(subhost_adapter::Replacement, PluginReference, PluginPorts), String> {
        let mut main = self.main();
        let index = node
            .and_then(|node| main.children.source(node))
            .map(|source| source.index as usize)
            .or_else(|| main.host.free_instance())
            .ok_or("no free plugin instance")?;
        let (replacement, ports) =
            main.host
                .replace_prepared(index, path, class_id, state, Children::prepare_ports)?;
        let reference = PluginReference::from_native(
            main.host
                .class(index)
                .expect("prepared child occupies its reserved slot"),
        );
        Ok((replacement, reference, ports))
    }
    fn load_child(
        &self,
        node: Option<NodeId>,
        path: &Path,
        class_id: Option<&str>,
        state: Option<&[u8]>,
        accept: impl FnOnce(&mut Document, PluginReference, PluginPorts) -> Result<NodeId, String>,
    ) -> Result<NodeId, String> {
        let (replacement, reference, ports) = self.prepare_child(node, path, class_id, state)?;
        let accepted = self
            .patch()
            .content
            .editable_mut()
            .ok_or_else(|| "document is retained".to_string())
            .and_then(|document| accept(document, reference, ports));
        let mut main = self.main();
        let MainState { host, children, .. } = &mut *main;
        children.finish_replacement(host, replacement, accepted)
    }
    fn restore_child(
        &self,
        node: NodeId,
        record: &PluginRecord,
        known: &[plugin_scan::catalogue::Module],
    ) -> Result<(), String> {
        Children::restore(record, known, |path, id, state| {
            self.load_child(Some(node), path, Some(id), state, |document, _, ports| {
                document.refresh_ports(node, ports)?;
                Ok(node)
            })
            .map(|_| ())
        })
    }
    fn finish_child_edit<T>(&self, result: Result<T, String>) -> Result<T, String> {
        self.configure_slots();
        let resumed = self.rebind();
        self.changed();
        self.store_state();
        match result {
            Ok(value) => resumed.map(|_| value),
            Err(error) => {
                if let Err(problem) = resumed {
                    self.report_error(self.document_generation(), ErrorSource::Graph, &problem);
                }
                Err(error)
            }
        }
    }

    /// Main-thread edit boundary. A stale request cannot modify a newer document.
    /// Returns `false` when the request no longer applies.
    pub fn edit_graph(&self, document: u64, edit: GraphEdit) -> Result<bool, String> {
        assert!(
            self.on_main_thread(),
            "graph lifecycle edits require the main thread"
        );
        let retained = {
            let patch = self.patch();
            if patch.document != document {
                return Ok(false);
            }
            patch.content.editable().is_none()
        };
        if retained {
            if !matches!(edit, GraphEdit::Reset) {
                return Ok(false);
            }
            self.commit_recovery(document, Document::new())?;
            return Ok(true);
        }
        match edit {
            GraphEdit::AddPlugin { path, pos } => return self.add_plugin(&path, pos).map(|_| true),
            GraphEdit::RemoveNode(node) => {
                let owns_child = {
                    let patch = self.patch();
                    let Some(node) = patch.graph().and_then(|graph| graph.node(node)) else {
                        return Ok(false);
                    };
                    matches!(node.kind, NodeKind::Plugin(_))
                };
                if owns_child {
                    self.suspend();
                }
                let mut patch = self.patch();
                patch
                    .content
                    .editable_mut()
                    .ok_or("document is retained")?
                    .remove_node(node);
                patch.notifications.clear_child(node);
                drop(patch);
                if owns_child {
                    let mut main = self.main();
                    let MainState { host, children, .. } = &mut *main;
                    children.remove(node, host);
                }
            }
            GraphEdit::Clear | GraphEdit::Reset => {
                let next = if matches!(edit, GraphEdit::Clear) {
                    Document::empty()
                } else {
                    Document::new()
                };
                self.restore_document(next);
            }
            GraphEdit::Publish => {}
        }
        self.publish_edit().map(|()| true)
    }

    fn publish_edit(&self) -> Result<(), String> {
        // The edit survives even when the graph cannot currently compile.
        self.params.state.edited();
        self.configure_slots();
        let result = self.publish(false);
        self.changed();
        self.store_state();
        result
    }

    /// Tell the editor its cached view of the sub-plugin is out of date.
    pub fn changed(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Publishes a valid graph while retaining the last runnable graph on compile failure.
    pub fn publish_graph(&self) {
        if let Err(error) = self.publish(false) {
            log::warn!("audio-graph: graph publication failed: {error}");
        }
    }

    pub(crate) fn activate(&self, config: AudioConfig) -> Result<(), String> {
        self.main().config = Some(config);
        self.programs.reset();
        let result = self.rebind();
        if result.is_ok() {
            self.processing_error.store(0, Ordering::Release);
            self.clear_error(self.document_generation(), ErrorSource::Processing);
        }
        result
    }

    pub(crate) fn deactivate(&self) {
        self.suspend();
        self.main().config = None;
    }

    fn compile_graph(graph: &Graph, children: &Children) -> Result<(Program, NoteLinks), String> {
        let instances: Vec<_> = children
            .iter()
            .map(|(node, source)| (node, source.index))
            .collect();
        let program = compile(
            graph,
            audio_graph_engine::CompileEnv {
                slot_count: SLOT_COUNT,
                instances: &instances,
            },
        )
        .map_err(|e| e.to_string())?;
        let links = child_note_links(graph, &instances, &program);
        Ok((program, links))
    }

    fn compile_program(&self) -> Result<(Program, NoteLinks), String> {
        let (epoch, graph) = {
            let patch = self.patch();
            let Some(document) = patch.content.editable() else {
                return Ok((Program::empty(), NoteLinks::new()));
            };
            (patch.document, document.graph().clone())
        };
        let compiled = Self::compile_graph(&graph, &self.main().children);
        let mut patch = self.patch();
        if patch.document != epoch {
            return Err("document changed during compilation".into());
        }
        patch.compile_error = compiled.as_ref().err().cloned();
        match &compiled {
            Ok(_) => patch.notifications.clear(ErrorSource::Graph),
            Err(error) => patch.notifications.report(ErrorSource::Graph, error),
        };
        compiled
    }

    /// Hands `program` to the audio thread, and tells the editor which of its
    /// registers is which socket.
    fn hand_over(&self, program: Program, links: NoteLinks) -> u64 {
        // The old plan can keep playing during preparation. Only the first
        // block that adopts a newer plan can lose a release path.
        let mut main = self.main();
        let lost: std::collections::BTreeSet<_> = main
            .note_links
            .difference(&links)
            .map(|&(destination, _, _)| destination)
            .collect();
        if !lost.is_empty() {
            let mut audio = self.audio();
            for (instance, port) in lost {
                if let Some(queued) = audio
                    .releases
                    .iter_mut()
                    .find(|r| (r.instance, r.port) == (instance, port))
                {
                    queued.after = main.last_publication;
                } else {
                    audio.releases.push(Release {
                        instance,
                        port,
                        after: main.last_publication,
                    });
                }
            }
        }
        main.note_links = links;
        self.sockets
            .publishing(self.document_generation(), program.output_registers());
        let publication = self
            .programs
            .publish(program, f64::from(self.sample_rate()));
        main.last_publication = publication;
        self.sockets.published(publication);
        publication
    }

    fn publish(&self, force_rebind: bool) -> Result<(), String> {
        let (mut program, mut links) = self.compile_program()?;
        // A new resolution rebuilds too: the processors' event buffers are
        // sized for the one they were activated at, so changing it is a
        // reactivation — which cuts what the sub-plugins are sounding, and is
        // why it happens here and only when the setting moves.
        let resolution = self.resolution();
        let rebuild = {
            let state = self.main();
            force_rebind
                || state.rebind_required
                || state.instance_io != program.instances()
                || state.graph_params != program.param_targets()
                || state.bound_slots != state.slot_targets()
                || state.host.resolution() != resolution
        };
        if !rebuild {
            self.latency.store(program.latency(), Ordering::Relaxed);
            self.hand_over(program, links);
            return Ok(());
        }

        // Taking the processors waits for any block already using them. Until a
        // complete replacement is installed, begin_block cannot run either plan.
        self.suspend();
        let activated = self.activate_processors(&program, resolution);
        if self.refresh_latencies() {
            (program, links) = self.compile_program()?;
        }
        let (processor, result) = match activated {
            Ok(processor) => (processor, Ok(())),
            Err(error) => (None, Err(error)),
        };
        self.install_program(program, links, resolution, processor);
        if let Err(error) = &result {
            self.main().rebind_required = true;
            self.report_error(self.document_generation(), ErrorSource::Graph, error);
        }
        result
    }

    fn activate_processors(
        &self,
        program: &Program,
        resolution: u32,
    ) -> Result<Option<SubHostProcessors>, String> {
        let mut state = self.main();
        state.host.set_resolution(resolution);
        match state.config.filter(|_| state.host.any_loaded()) {
            Some(config) => state
                .host
                .activate(config, program.instances(), program.param_targets())
                .map(Some),
            None => Ok(None),
        }
    }

    fn install_program(
        &self,
        program: Program,
        links: NoteLinks,
        resolution: u32,
        processor: Option<SubHostProcessors>,
    ) {
        {
            let mut state = self.main();
            state.instance_io = program.instances().to_vec();
            state.graph_params = program.param_targets().to_vec();
            state.bound_slots = state.slot_targets();
            state.rebind_required = false;
        }
        self.latency.store(program.latency(), Ordering::Relaxed);
        // A shared note may produce a separate completion on every wired
        // input. Reserve a full native output batch only for multi-port plans.
        let capacity = if program
            .instances()
            .iter()
            .any(|io| io.note_inputs.len() > 1)
        {
            2048
        } else {
            audio_graph_engine::MAX_LIVE_NOTES
        };
        let out_events = InstanceEventSink::with_capacity(capacity);
        let publication = self.hand_over(program, links);
        *self.audio() = AudioState {
            document: self.document_generation(),
            processor,
            out_events,
            reset_notes: true,
            releases: Vec::new(),
            resolution,
            required_publication: publication,
            ready: true,
        };
    }

    /// Free anything the audio thread has handed back. Main thread, called from
    /// the editor's tick so a plugin with its window shut still tidies up.
    pub fn reclaim(&self) {
        self.programs.reclaim();
    }

    /// Adds one document-owned child.
    pub fn load(&self, path: &Path) -> Result<NodeId, String> {
        self.add_plugin(path, [210.0, 80.0])
    }

    /// Loads every sub-plugin the project names but could not load, looking for
    /// it in `known` — the catalogue a scan has just brought up to date.
    /// Returns how many came back.
    ///
    /// Nothing is stopped unless something is waiting, because a finished scan
    /// calls this whether or not any plugin went missing.
    pub fn find_missing_children(
        &self,
        known: &[plugin_scan::catalogue::Module],
    ) -> Result<usize, String> {
        let patch = self.patch();
        let epoch = patch.document;
        let records: Vec<_> = patch
            .content
            .editable()
            .map(|document| {
                document
                    .children()
                    .map(|(node, record)| (node, record.clone()))
                    .collect()
            })
            .unwrap_or_default();
        drop(patch);
        let missing: Vec<_> = {
            let main = self.main();
            records
                .into_iter()
                .filter(|(node, _)| main.children.source(*node).is_none())
                .collect()
        };
        if missing.is_empty() {
            return Ok(0);
        }
        self.suspend();
        let mut restored = 0;
        for (node, record) in missing {
            let result = self.restore_child(node, &record, known);
            let mut patch = self.patch();
            if patch.document != epoch {
                return Ok(0);
            }
            match result {
                Ok(()) => {
                    patch.notifications.clear_child(node);
                    restored += 1;
                }
                Err(error) => patch
                    .notifications
                    .child_unavailable(node, format!("{}: {error}", record.reference.display_name)),
            }
        }
        self.finish_child_edit(Ok(restored))
    }

    /// Restores a sub-plugin's state with no processor concurrently using its configuration.
    pub fn load_sub_state(&self, node: NodeId, data: &[u8]) -> Result<(), String> {
        if self
            .patch()
            .content
            .editable()
            .and_then(|document| document.child(node))
            .is_none()
        {
            return Err("no plugin node".into());
        }
        let source = self
            .main()
            .children
            .source(node)
            .ok_or("plugin is unavailable")?;
        self.suspend();
        let result = (|| {
            let (reference, bytes) = {
                let mut main = self.main();
                let bytes = main
                    .host
                    .save_instance_state(source.index as usize)
                    .map_err(|error| format!("could not capture state before import: {error}"))?;
                let reference = PluginReference::from_native(
                    main.host
                        .class(source.index as usize)
                        .ok_or("plugin is unavailable")?,
                );
                (reference, bytes)
            };
            // Native edits may be newer than the document cache. Keep the rollback
            // snapshot even if the module cannot be recreated after a failed import.
            self.patch()
                .content
                .editable_mut()
                .ok_or("document is retained")?
                .set_child_state(node, &bytes)?;
            let original = PluginRecord {
                reference,
                state: Some(base64_encode(&bytes)),
            };
            let loaded = {
                let mut main = self.main();
                main.host
                    .load_sub_state(source.index as usize, data)
                    .and_then(|()| {
                        main.host
                            .prepare_instance(source.index as usize, Children::prepare_ports)
                    })
            };
            let accepted = loaded.and_then(|ports| {
                let mut patch = self.patch();
                let document = patch.content.editable_mut().ok_or("document is retained")?;
                document.refresh_ports(node, ports)?;
                document.set_child_state(node, data)
            });
            match accepted {
                Ok(()) => {
                    self.params.state.edited();
                    Ok(())
                }
                Err(error) => {
                    {
                        let mut main = self.main();
                        let MainState { host, children, .. } = &mut *main;
                        children.remove(node, host);
                    }
                    let error = match self.restore_child(node, &original, &[]) {
                        Ok(()) => error,
                        Err(problem) => {
                            format!("{error}; restoring the previous state failed: {problem}")
                        }
                    };
                    self.report_error(self.document_generation(), ErrorSource::State, &error);
                    Err(error)
                }
            }
        })();
        self.finish_child_edit(result)
    }

    pub fn bind_slot(
        &self,
        node: NodeId,
        slot: usize,
        id: plugin_host::ParamId,
    ) -> Result<(), String> {
        let (identity, name) = {
            let main = self.main();
            let source = main.children.source(node).ok_or("plugin is unavailable")?;
            let reference = main
                .host
                .class(source.index as usize)
                .ok_or("plugin is unavailable")?;
            let param = main
                .host
                .params(source.index as usize)
                .iter()
                .find(|param| param.id == id)
                .ok_or("parameter is unavailable")?;
            (reference.identity.clone(), param.name.clone())
        };
        {
            let mut patch = self.patch();
            let document = patch.content.editable_mut().ok_or("document is retained")?;
            let uuid = document.graph().node(node).ok_or("no plugin node")?.uuid;
            document.bind_slot(
                slot,
                Some(SavedBinding {
                    node_id: uuid,
                    identity,
                    param_id: id.0,
                    param_name: name,
                }),
            )?;
        }
        self.publish_edit()
    }

    pub fn clear_slot(&self, slot: usize) -> Result<(), String> {
        self.patch()
            .content
            .editable_mut()
            .ok_or("document is retained")?
            .bind_slot(slot, None)?;
        self.publish_edit()
    }

    pub fn rename_slot(&self, slot: usize, name: Option<String>) -> Result<(), String> {
        self.patch()
            .content
            .editable_mut()
            .ok_or("document is retained")?
            .rename_slot(slot, name)?;
        self.params.state.edited();
        self.changed();
        self.store_state();
        Ok(())
    }
    fn slot_bindings(document: &Document) -> SlotBindings {
        document
            .slots()
            .iter()
            .map(|slot| {
                let binding = slot.binding.as_ref().and_then(|binding| {
                    let node = document.graph().node_by_uuid(binding.node_id)?;
                    Some((node.id, binding.clone()))
                });
                (slot.name.clone(), binding)
            })
            .collect()
    }

    fn configure_slots(&self) {
        let slots = self
            .patch()
            .content
            .editable()
            .map(Self::slot_bindings)
            .unwrap_or_default();
        let MainState { host, children, .. } = &mut *self.main();
        Self::project_slots(host, children, slots);
    }

    fn project_slots(host: &mut SubHost, children: &Children, slots: SlotBindings) {
        let projected = slots
            .into_iter()
            .map(|(name, binding)| subhost_adapter::Slot {
                name,
                binding: binding.and_then(|(node, binding)| {
                    let source = children.source(node)?;
                    Some(subhost_adapter::Binding {
                        instance: source.index,
                        identity: binding.identity,
                        param_id: binding.param_id,
                        param_name: binding.param_name,
                    })
                }),
            })
            .collect();
        host.configure_slots(projected);
    }
    pub(crate) fn open_child_editor(
        &self,
        epoch: u64,
        node: NodeId,
        owner: usize,
    ) -> Result<(), String> {
        if self.document_generation() != epoch {
            return Ok(());
        }
        let mut main = self.main();
        let source = main.children.source(node).ok_or("plugin is unavailable")?;
        main.host
            .open_editor(source.index as usize, owner as *mut std::ffi::c_void)
    }
    pub(crate) fn close_child_editor(&self, epoch: u64, node: NodeId) {
        if self.document_generation() != epoch {
            return;
        }
        let mut main = self.main();
        if let Some(source) = main.children.source(node) {
            main.host.close_editor(source.index as usize);
        }
    }

    fn prepare_stopped_children(&self) -> Result<(), String> {
        let mut pending = Vec::new();
        for (node, source) in self.child_instances() {
            let layout = self
                .main()
                .host
                .prepare_instance(source.index as usize, Children::prepare_layout);
            let (layout, latency) = match layout {
                Ok(layout) => layout,
                Err(error) => {
                    pending.push(format!("plugin node {node}: {error}"));
                    continue;
                }
            };
            if let Err(error) = PluginPorts::from_layout(&layout, latency)
                .and_then(|ports| self.accept_ports(node, ports))
            {
                self.detach_unavailable_child(node, format!("plugin node {node}: {error}"));
            }
        }
        if pending.is_empty() {
            Ok(())
        } else {
            Err(pending.join("; "))
        }
    }

    /// A suspended child still needs GUI callbacks while the graph waits for a retry.
    pub fn tick_children(&self) -> Result<(), String> {
        use plugin_host::MetadataUpdate;
        if self.main().rebind_required {
            self.main().host.tick_editors();
        } else {
            let update = self.main().host.tick_and_refresh();
            match update {
                Ok(MetadataUpdate::Unchanged) => return Ok(()),
                Ok(MetadataUpdate::Refreshed) if !self.native_layout_changed() => {
                    self.changed();
                    return Ok(());
                }
                Ok(_) => {}
                Err(error) => {
                    self.suspend();
                    return Err(error);
                }
            }
        }
        self.suspend();
        let prepared = self.prepare_stopped_children();
        self.configure_slots();
        self.changed();
        prepared?;
        self.rebind()
    }

    fn native_layout_changed(&self) -> bool {
        let layouts: Vec<_> = {
            let main = self.main();
            main.children
                .iter()
                .map(|(node, source)| (node, main.host.io_layout(source.index as usize)))
                .collect()
        };
        let patch = self.patch();
        let Some(graph) = patch.graph() else {
            return false;
        };
        layouts.into_iter().any(|(node, layout)| {
            let Some(NodeKind::Plugin(plugin)) = graph.node(node).map(|node| &node.kind) else {
                return true;
            };
            !plugin.ports.matches_native_layout(&layout)
        })
    }

    /// A single newly added child replaces the untouched default through-connection.
    /// Other layouts retain exactly the routing the document owns.
    pub fn adopt_default_patch(&self) {
        let mut patch = self.patch();
        let _ = patch.edit_graph(|graph| {
            let initial = Graph::default_patch();
            let [input, output, child] = graph.nodes.as_slice() else {
                return;
            };
            if graph.nodes[..2].iter().zip(&initial.nodes).any(|(a, b)| {
                a.id != b.id || a.kind != b.kind || a.pos != b.pos || a.always_on != b.always_on
            }) || graph.links != initial.links
                || child.id != initial.next_node_id()
                || !matches!(child.kind, NodeKind::Plugin(_))
            {
                return;
            }
            let (input, output, plugin) = (input.id, output.id, child.id);
            let Some(out_port) = child.kind.output_ports().first().map(|port| port.key) else {
                return;
            };
            let in_port = child.kind.input_ports().first().map(|port| port.key);
            if graph.connect(
                plugin,
                out_port,
                output,
                audio_graph_engine::PortKey::Fixed(0),
            ) && let Some(port) = in_port
            {
                graph.connect(input, audio_graph_engine::PortKey::Fixed(0), plugin, port);
            }
        });
        drop(patch);
        self.publish_graph();
    }

    /// Bring every plugin node's recorded latency up to date with the plugin
    /// it names, and say whether any of them moved.
    ///
    /// A plugin only answers for its latency once it has been activated, so
    /// the number a node was drawn with can predate the only moment the plugin
    /// could have been asked — and a plugin is free to change its mind
    /// afterwards, which is why the plugins are asked again rather than the
    /// cache being trusted. Only the latency is re-read; the sockets are
    /// [`Shared::discover_ports`]' business.
    pub fn refresh_latencies(&self) -> bool {
        let values = {
            let MainState { host, children, .. } = &mut *self.main();
            Self::read_latencies(host, children)
        };
        self.patch()
            .edit_graph(|graph| Self::set_latencies(graph, values))
            .unwrap_or(false)
    }

    fn read_latencies(host: &mut SubHost, children: &Children) -> Vec<(NodeId, u32)> {
        host.reread_latencies();
        children
            .iter()
            .map(|(node, source)| (node, host.sub_latency(source.index as usize)))
            .collect()
    }

    fn set_latencies(graph: &mut Graph, values: Vec<(NodeId, u32)>) -> bool {
        let mut moved = false;
        for (node, latency) in values {
            if let Some(audio_graph_engine::Node {
                kind: NodeKind::Plugin(plugin),
                ..
            }) = graph.node_mut(node)
                && plugin.ports.latency != latency
            {
                plugin.ports.latency = latency;
                moved = true;
            }
        }
        moved
    }

    fn detach_unavailable_child(&self, node: NodeId, reason: String) {
        self.patch().notifications.child_unavailable(node, reason);
        let mut main = self.main();
        let MainState { host, children, .. } = &mut *main;
        children.remove(node, host);
    }

    /// Native metadata refresh preserves saved endpoints even while a port is unavailable.
    pub fn discover_ports(&self, node: NodeId) -> Result<(), String> {
        if let Err(error) = self.update_ports(node) {
            self.suspend();
            self.detach_unavailable_child(node, error.clone());
            return self.finish_child_edit(Err(error));
        }
        self.publish_graph();
        Ok(())
    }

    fn update_ports(&self, node: NodeId) -> Result<(), String> {
        let data = {
            let main = self.main();
            main.children.source(node).map(|source| {
                (
                    main.host.io_layout(source.index as usize),
                    main.host.sub_latency(source.index as usize),
                )
            })
        };
        let Some((layout, latency)) = data else {
            return Ok(());
        };
        let ports = PluginPorts::from_layout(&layout, latency)?;
        self.accept_ports(node, ports)
    }
    fn accept_ports(&self, node: NodeId, ports: PluginPorts) -> Result<(), String> {
        self.patch()
            .content
            .editable_mut()
            .ok_or("document is retained")?
            .refresh_ports(node, ports)
    }

    pub fn unload(&self) {
        for (node, _) in self.child_instances() {
            self.unload_instance(node);
        }
    }

    pub fn unload_instance(&self, node: NodeId) {
        self.suspend();
        {
            let mut main = self.main();
            let MainState { host, children, .. } = &mut *main;
            children.remove(node, host);
        }
        let _ = self.rebind();
        self.changed();
    }

    /// Rebuild the processors after changing a child or a cached slot binding.
    pub fn rebind(&self) -> Result<(), String> {
        self.publish(true)
    }

    /// Destroy every hosted child now, on the thread that owns them.
    ///
    /// Called when the plugin instance is destroyed, which both formats do on
    /// the main thread. The editor and the task executor also hold this state,
    /// and whichever of them lets go last may be another thread, where the
    /// children could only be marked for an owner that will never pump again.
    /// Their host callbacks point into this module's code, so they must not
    /// outlive it.
    pub fn shut_down(&self) {
        if !self.on_main_thread() {
            log::warn!(
                "audio-graph: the plugin was destroyed off its main thread; its sub-plugins cannot be torn down"
            );
            return;
        }
        let processor = self.audio().processor.take();
        drop(processor);
        if let Some(mut main) = self.try_main() {
            main.host.unload_all();
            main.config = None;
        }
        plugin_host::reclaim_main_thread();
    }

    fn suspend(&self) {
        self.main().rebind_required = true;
        let processor = {
            let mut state = self.audio();
            state.ready = false;
            state.processor.take()
        };
        drop(processor);
    }

    pub fn restore_error(&self) -> Option<String> {
        self.patch().restore_error().map(str::to_owned)
    }

    pub(crate) fn restore_document(&self, document: Document) {
        self.replace_patch(|| DocumentState::Editable(document));
    }

    pub(crate) fn retain_state(&self, json: &str, error: String, receipt: u64) {
        self.replace_patch(|| DocumentState::Retained {
            recovery: Arc::new(crate::Recovery::graph(json.as_bytes(), error)),
            receipt,
        });
    }

    fn sync_settings(&self, document: &Document) {
        let settings = document.settings();
        self.quantum.store(settings.sub_block, Ordering::Relaxed);
        self.resolution
            .store(settings.param_resolution, Ordering::Relaxed);
    }

    fn replace_patch(&self, prepare: impl FnOnce() -> DocumentState) {
        self.suspend();
        // An old block must finish before the reset is armed, or it could
        // consume the request and refill delay history for the next patch.
        self.request_reset();
        {
            let mut main = self.main();
            let MainState { host, children, .. } = &mut *main;
            children.clear(host);
        }
        let content = prepare();
        let mut patch = self.patch();
        if let Some(document) = content.editable() {
            self.sync_settings(document);
        }
        let epoch = patch
            .document
            .checked_add(1)
            .expect("document epoch exhausted");
        *patch = Patch::new(epoch, content);
        drop(patch);
        self.changed();
    }

    /// Explicitly replaces the document, including any retained unreadable input.
    pub fn start_new_graph(&self) -> Result<(), String> {
        self.edit_graph(self.document_generation(), GraphEdit::Reset)
            .map(|_| ())
    }

    /// Serialise the sub-plugin, the slot table and the graph into the
    /// persisted field.
    ///
    /// Calls from outside the native owner thread leave the committed cache in place.
    pub fn store_state(&self) {
        self.params.state.capture_now();
    }

    fn capture_children(&self, selected: Option<NodeId>) -> Option<ChildCapture> {
        let mut capture = ChildCapture::default();
        let MainState { host, children, .. } = &mut *self.try_main()?;
        for (node, source) in children.iter() {
            if selected.is_some_and(|id| id != node) {
                continue;
            }
            let index = source.index as usize;
            if host.source(index) != Some(source) {
                return None;
            }
            match host.save_instance_state(index) {
                Ok(bytes) => capture.updates.push((node, bytes)),
                Err(error) => {
                    let name = &host.class(index)?.name;
                    capture.failures.push((node, format!("{name}: {error}")));
                }
            }
        }
        if children
            .iter()
            .any(|(_, source)| host.source(source.index as usize) != Some(source))
        {
            return None;
        }
        Some(capture)
    }

    fn capture_state(&self) -> Option<String> {
        let (epoch, revision, mut snapshot) = {
            let patch = self.capture_patch()?;
            match &patch.content {
                DocumentState::Retained { recovery, .. } => {
                    return Some(
                        String::from_utf8(recovery.original().to_owned())
                            .expect("the DAW delivers UTF-8"),
                    );
                }
                DocumentState::Editable(document) => {
                    (patch.document, document.revision(), document.clone())
                }
            }
        };
        let ChildCapture { updates, failures } = self.capture_children(None)?;
        if !snapshot.apply_snapshots(revision, updates) {
            return None;
        }
        let result = snapshot.encode();
        let mut patch = self.capture_patch()?;
        if patch.document != epoch {
            return None;
        }
        let document = patch.content.editable_mut()?;
        // The snapshot differs only in captured child states. A concurrent
        // edit keeps the live document, while the save still reflects its
        // starting revision. Drop the displaced copy outside the patch lock.
        if document.revision() == revision && snapshot.revision() != revision {
            std::mem::swap(document, &mut snapshot);
        }
        if !failures.is_empty() {
            let errors: Vec<_> = failures.into_iter().map(|(_, message)| message).collect();
            patch
                .notifications
                .report(ErrorSource::State, &errors.join("; "));
        }
        match result {
            Ok(json) => Some(json),
            Err(error) => {
                patch.notifications.report(ErrorSource::State, &error);
                log::warn!("audio-graph: state capture failed: {error}");
                None
            }
        }
    }

    /// A VST3 host can read state to initialize the controller before activation.
    /// That read alone must not suppress the development child of a fresh instance.
    pub(crate) fn is_initial_document(&self) -> bool {
        let patch = self.patch();
        patch.document == 0
            && patch
                .content
                .editable()
                .is_some_and(|document| document.revision() == 0)
            && self.params.state.generation() == 0
    }

    /// A host delivery requests restoration even when its bytes equal an earlier save.
    pub(crate) fn state_is_unseen(&self) -> bool {
        self.params.state.is_unseen()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SUB_HOST;
    use plugin_host::RestartReason;

    /// An owner-thread save waits for a concurrent UI edit instead of returning an older cache.
    #[test]
    fn owner_save_waits_for_the_ui_document_guard() {
        use nice_plug::params::persist::PersistentField;
        let shared = shared();
        shared.store_state();
        let worker = shared.clone();
        let (held, received) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut patch = worker.patch();
            held.send(()).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !worker.params().state.capture_in_progress() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "save never entered capture"
                );
                std::thread::yield_now();
            }
            patch
                .edit_graph(|graph| graph.nodes[0].pos = [123.0, 456.0])
                .unwrap();
        });
        received.recv().unwrap();
        let saved = shared.params().state.map(Clone::clone);
        thread.join().unwrap();
        let document = Document::decode(&saved).unwrap();
        assert_eq!(document.graph().nodes[0].pos, [123.0, 456.0]);
    }

    struct SilentHost;

    impl subhost_adapter::SubHostContext for SilentHost {
        fn host_name(&self) -> &str {
            "shared tests"
        }
        fn request_restart(&self, _source: subhost_adapter::InstanceId, _reason: RestartReason) {}
        fn latency_changed(&self, _source: subhost_adapter::InstanceId, _samples: u32) {}
        fn param_edited(
            &self,
            _source: subhost_adapter::InstanceId,
            _id: plugin_host::ParamId,
            _value: f64,
        ) {
        }
    }

    fn shared() -> Arc<Shared> {
        Shared::new(
            SubHost::new(Arc::new(SilentHost), SUB_HOST),
            WrapperParams::new(),
        )
    }

    /// Reports survive editor closure, coalesce per source, and never attach to a replacement document.
    #[test]
    fn notifications_follow_the_document_instead_of_the_editor() {
        let shared = shared();
        let document = shared.document_generation();
        let worker = shared.clone();
        std::thread::spawn(move || {
            worker.report_error(document, ErrorSource::Graph, "worker error");
        })
        .join()
        .unwrap();
        shared.report_error(document, ErrorSource::Graph, "worker error");
        shared.set_editor_open(true);
        shared.set_editor_open(false);
        assert_eq!(shared.patch().notifications.messages().count(), 1);
        assert_eq!(
            shared.error_message(ErrorSource::Graph).as_deref(),
            Some("worker error")
        );
        shared.store_state();
        assert!(!shared.params().state.current().is_empty());
        shared.report_error(document, ErrorSource::Graph, "updated error");
        assert_eq!(shared.patch().notifications.messages().count(), 1);
        shared.start_new_graph().unwrap();
        let current = shared.document_generation();
        assert_ne!(current, document);
        assert_eq!(shared.audio().document, current);
        shared.report_error(document, ErrorSource::Graph, "stale worker error");
        shared.report_processing_error(document);
        shared.collect_processing_error();
        assert_eq!(shared.patch().notifications.messages().count(), 0);
        shared.report_error(current, ErrorSource::Graph, "current error");
        shared.clear_error(document, ErrorSource::Graph);
        assert!(shared.error_message(ErrorSource::Graph).is_some());
        shared.clear_error(current, ErrorSource::Graph);
        assert!(shared.error_message(ErrorSource::Graph).is_none());
    }

    /// Lost notes stay on screen for as long as the engine counts them, and
    /// leave once it no longer does.
    #[test]
    fn note_losses_are_shown_until_the_engine_forgets_them() {
        let shared = shared();
        let audio = shared.clone();
        std::thread::spawn(move || audio.report_note_losses(2, 0))
            .join()
            .unwrap();
        shared.collect_note_losses();
        let shown = shared.error_message(ErrorSource::Notes).expect("reported");
        assert!(shown.contains("2 note event(s)"), "{shown}");

        shared.report_note_losses(2, 1);
        shared.collect_note_losses();
        let shown = shared.error_message(ErrorSource::Notes).unwrap();
        assert!(shown.contains("1 note(s) were cut off"), "{shown}");

        shared.report_note_losses(0, 0);
        shared.collect_note_losses();
        assert!(shared.error_message(ErrorSource::Notes).is_none());
    }

    /// A detected audio error reaches the shared notice without waiting for another audio block.
    #[test]
    fn audio_error_reports_are_collected_without_audio_continuing() {
        let shared = shared();
        let document = shared.document_generation();
        let audio = shared.clone();
        std::thread::spawn(move || audio.report_processing_error(document))
            .join()
            .unwrap();
        assert!(shared.error_message(ErrorSource::Processing).is_none());
        shared.collect_processing_error();
        assert!(shared.error_message(ErrorSource::Processing).is_some());
        shared.report_processing_error(document);
        shared.collect_processing_error();
        assert_eq!(shared.patch().notifications.messages().count(), 1);
    }

    /// A replacement configuration cannot run a program left from an older configuration.
    #[test]
    fn a_block_waits_until_the_required_publication_is_adopted() {
        let shared = shared();
        let mut engine = audio_graph_engine::Engine::new();
        shared.publish_graph();
        assert!(shared.begin_block(&mut engine).is_some());
        let previous = engine.publication();

        shared.audio().required_publication = previous + 1;
        assert!(shared.begin_block(&mut engine).is_none());
        assert_eq!(engine.publication(), previous);

        shared.publish_graph();
        assert!(shared.begin_block(&mut engine).is_some());
        assert!(engine.publication() > previous);
    }

    /// A suspended configuration never runs, even if a newer plan is waiting.
    #[test]
    fn suspension_excludes_plan_adoption_and_execution() {
        let shared = shared();
        let mut engine = audio_graph_engine::Engine::new();
        shared.publish_graph();
        drop(shared.begin_block(&mut engine).unwrap());
        let previous = engine.publication();
        shared.suspend();
        shared
            .programs
            .publish(shared.compile_program().unwrap().0, 48_000.0);
        assert!(shared.begin_block(&mut engine).is_none());
        assert_eq!(engine.publication(), previous);
        shared.rebind().unwrap();
        assert!(shared.begin_block(&mut engine).is_some());
        assert!(engine.publication() > previous);
    }

    /// A valid edit can rebuild a suspended configuration with unchanged routing.
    #[test]
    fn publishing_after_suspension_rebuilds_the_configuration() {
        let shared = shared();
        let mut engine = audio_graph_engine::Engine::new();
        shared.publish_graph();
        drop(shared.begin_block(&mut engine).unwrap());
        shared.suspend();
        shared.publish_graph();
        assert!(shared.begin_block(&mut engine).is_some());
        assert!(!shared.main().rebind_required);
    }

    /// A new resolution reaches the audio thread only together with
    /// processors sized for it.
    ///
    /// The audio thread runs at the resolution recorded beside the processors
    /// rather than at the setting, so the block between the user's click and
    /// the rebuild runs the old pair and never a finer schedule against
    /// buffers sized for a coarser one.
    #[test]
    fn a_new_resolution_arrives_with_processors_built_for_it() {
        let shared = shared();
        let mut engine = audio_graph_engine::Engine::new();
        shared.publish_graph();
        assert_eq!(
            shared.begin_block(&mut engine).unwrap().resolution,
            subhost_adapter::DEFAULT_RESOLUTION
        );

        shared.set_resolution(4);
        assert_eq!(
            shared.begin_block(&mut engine).unwrap().resolution,
            subhost_adapter::DEFAULT_RESOLUTION,
            "not before the processors are rebuilt"
        );
        shared.publish_graph();
        assert_eq!(shared.begin_block(&mut engine).unwrap().resolution, 4);
        assert_eq!(shared.main().host.resolution(), 4);
    }

    /// Only an untouched initial document may accept a development child after a host snapshot.
    #[test]
    fn an_initial_snapshot_is_neither_an_edit_nor_a_host_delivery() {
        let fresh = shared();
        fresh.store_state();
        assert!(fresh.is_initial_document());
        fresh.params().state.replace(fresh.params().state.current());
        assert!(!fresh.is_initial_document());

        let edited = shared();
        edited.rename_slot(0, Some("Level".into())).unwrap();
        assert!(!edited.is_initial_document());

        let replaced = shared();
        replaced.restore_document(Document::new());
        assert!(!replaced.is_initial_document());
    }

    /// The wrapper's own last word on the state is not mistaken for the DAW's.
    ///
    /// The editor stores state after every change it makes, so an activation
    /// that read all of those back in would reload every sub-plugin each time
    /// the DAW so much as changed its block size.
    #[test]
    fn only_a_blob_the_wrapper_did_not_write_counts_as_unseen() {
        let shared = shared();
        // Nothing written yet, so whatever is in the field belongs to the DAW
        // — the empty string included, which is what a fresh instance carries
        // and what has to be answered with the defaults.
        assert!(shared.state_is_unseen());

        shared.store_state();
        assert!(
            !shared.state_is_unseen(),
            "the wrapper reading its own bookkeeping back in reloads every \
             sub-plugin for nothing"
        );

        shared.params().state.replace(String::from("{}"));
        assert!(
            shared.state_is_unseen(),
            "a blob written from outside is the user's project and has to be read"
        );
    }
}
