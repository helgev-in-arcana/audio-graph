//! Graph node definitions and common trait interface.
//!
//! Each node owns its settings, ports and compilation rules. [`NodeKind`] dispatches
//! their runtime behavior. The codec registry in `nodes::persistence` maps saved
//! type UUIDs to engine-owned nodes. New type UUIDs also need a ledger entry in
//! `compatibility/node-type-ids.csv` and a saved example in `compatibility/fixtures`.

#[cfg(feature = "ui")]
pub mod widgets;

mod audio_io;
mod audio_math;
mod audio_tremolo;
mod beats;
mod cc_in;
mod constant;
mod delay;
mod envelope;
mod gate;
mod key_param;
mod key_split;
mod key_switch;
mod lfo;
mod math;
mod midi_tremolo;
mod mix;
mod note_delay;
mod note_filter;
mod note_follow;
mod note_gate;
mod note_in;
mod note_merge;
mod note_mute;
mod param_to_cc;
pub(crate) mod persistence;
mod plugin;
mod range_map;
mod ratio;
mod slot;
mod switch;
mod tremolo;

pub use audio_io::{AudioIn, AudioOut};
pub use audio_math::AudioMath;
pub use audio_tremolo::AudioTremolo;
pub use beats::Beats;
pub use cc_in::CcIn;
pub use constant::Constant;
pub use delay::{DelayRead, DelayWrite};
pub use envelope::EnvelopeFollower;
pub use gate::Gate;
pub use key_param::{KeyParam, KeyParamMode};
pub use key_split::KeySplit;
pub use key_switch::{KeySwitch, KeySwitchMode};
pub use lfo::{Lfo, Rate};
pub use math::Math;
pub use midi_tremolo::MidiTremolo;
pub use mix::{Mix, db_to_linear, linear_to_db};
pub use note_delay::MidiDelay;
pub use note_filter::{FilterMode, NoteFilter};
pub use note_follow::NoteFollow;
pub use note_gate::NoteGate;
pub use note_in::NoteIn;
pub use note_merge::NoteMerge;
pub use note_mute::NoteMute;
pub use param_to_cc::ParamToCc;
pub use plugin::{ParamPort, Plugin, PluginPorts};
pub use range_map::RangeMap;
pub use ratio::Ratio;
pub use slot::SlotIn;
pub use switch::Switch;
pub use tremolo::{TremoloKeys, TremoloRow};

/// What every node is, in one declaration.
///
/// Defines port layout, compilation hooks for the parameter and audio passes,
/// note routing behaviour, and optional UI rendering callbacks. A new node is
/// one file that implements this.
///
/// The defaults are the point of most of it. A `Constant` has no audio half, a
/// `Math` declares nothing, and only `NoteIn` is a source of notes — so those
/// nodes say nothing about any of it, and what is left in their files is what
/// makes them different from each other.
///
/// **Why an enum and not `Box<dyn Node>`.** [`NodeKind`] keeps delegating
/// through `for_kind!` on purpose: an enum keeps exhaustive matching, derived
/// equality, and static dispatch at the cost of one arm per node. Trait objects
/// would require a third-party extension contract and a validation pass over
/// `Program`, since an outside node could emit instructions the engine indexes without
/// checking.
///
/// Not in this trait: `catalogue_defaults`, which returns `Self` and so would
/// make the trait un-object-safe for no gain — and which is not one-per-node
/// anyway, since `Mix` offers itself twice.
pub(crate) trait Node {
    fn title(&self) -> String;
    fn input_ports(&self) -> Vec<Port>;
    fn output_ports(&self) -> Vec<Port>;

    /// A sink consumes its inputs even when no downstream socket needs its output.
    fn is_sink(&self) -> bool {
        false
    }

    /// Says what has to be booked before anything is emitted — today, delay
    /// lines. Runs over the whole graph before either half compiles.
    fn declare(&self, cx: &mut DeclareCx) -> Result<(), CompileError> {
        let _ = cx;
        Ok(())
    }

    /// Compiles parameter processing operations into the parameter context.
    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        let _ = cx;
        Ok(())
    }

    /// The channel and controller number this node adds to the stream leaving
    /// output `port`, when it makes controller events of its own.
    ///
    /// The value comes off the audio lane the node booked for its own input
    /// socket 0, so a node answering this must also call
    /// [`ParamCx::drive_audio`][crate::compile::ParamCx::drive_audio] for it.
    fn note_emits(&self, port: u8) -> Option<(u8, u8)> {
        let _ = port;
        None
    }

    /// Which MIDI channels the notes leaving output `port` are allowed on —
    /// bit `c` set means channel `c` passes.
    ///
    /// Defaults to all sixteen. A node with no opinion about channels must say
    /// so rather than say nothing, because a mask of zero is a stream that
    /// carries nothing.
    fn note_channels(&self, port: u8) -> u16 {
        let _ = port;
        crate::ir::ALL_CHANNELS
    }

    /// Which controller numbers survive output `port` — bit `n` set means
    /// controller `n` passes. Defaults to all 128, for the same reason.
    fn note_controllers(&self, port: u8) -> u128 {
        let _ = port;
        crate::ir::ALL_CONTROLLERS
    }

    /// Compiles audio processing operations into the audio context.
    fn compile_audio(&self, cx: &mut AudioCx) -> Result<(), CompileError> {
        let _ = cx;
        Ok(())
    }

    /// The DAW note bus this node reads, if it is where notes come from.
    fn note_source(&self) -> Option<u16> {
        None
    }

    /// Which of this node's inputs the notes leaving output `port` came in
    /// through, for a node that passes notes on rather than making them.
    ///
    /// This is what makes a note node a filter: the compiler gives the output
    /// the buffer that arrived at `port`, or a copy of it with whatever this
    /// node refuses taken out. A node that answers neither this nor
    /// [`Node::note_source`] produces no note buffer, and a plugin behind it
    /// hears nothing.
    fn note_passthrough(&self, port: u8) -> Option<u8> {
        let _ = port;
        None
    }

    /// Returning true leaves routing to this hook, including an unwired output.
    fn compile_note(&self, port: u8, cx: &mut NoteCx) -> Result<bool, CompileError> {
        let _ = (port, cx);
        Ok(false)
    }

    /// For a node that cuts notes into a tremolo: where the notes leaving
    /// output `port` come in, and how they are cut — see
    /// [`NoteOp::Tremolo`][crate::ir::NoteOp::Tremolo].
    fn note_tremolo(&self, port: u8) -> Option<NoteTremolo> {
        let _ = port;
        None
    }

    /// Which of this node's inputs the notes leaving output `port` join, for a
    /// node that merges streams — see [`NoteOp::Merge`][crate::ir::NoteOp::Merge].
    /// Empty for every other node, which hands on at most one stream.
    fn note_merge(&self, port: u8) -> Vec<u8> {
        let _ = port;
        Vec::new()
    }

    /// Whether the notes leaving output `port` pass only while a condition this
    /// node binds is open — see [`crate::compile::ParamCx::bind_note_gate`].
    ///
    /// Each gate applies its own condition to its own copy of the stream, so a
    /// node that merely hands notes on answers `false` and costs nothing.
    fn note_gated(&self, port: u8) -> bool {
        let _ = port;
        false
    }

    /// Which MIDI keys this node takes *out* of the stream leaving output
    /// `port` — bit `k` set means key `k` does not go on.
    ///
    /// A key switch's own keys are the case: they are played to steer, not to
    /// sound, and by default the thing being steered should never hear them.
    /// Several switches in series each swallow their own, because each is its
    /// own filter on the stream.
    fn note_mute(&self, port: u8) -> u128 {
        let _ = port;
        0
    }

    /// Draws this node's own controls, inside the frame the canvas laid out.
    /// Returns whether anything changed.
    ///
    /// What belongs here is what belongs to the *node*: an LFO's waveform, a
    /// slot picker, a bus number. Anything that stands in for one socket belongs
    /// on that socket's row instead — see [`Node::input_control`].
    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, cx: &mut widgets::NodeUi<'_>) -> bool {
        let _ = (ui, cx);
        false
    }

    /// The title as the canvas shows it.
    ///
    /// Separate from [`Node::title`] because a plugin node's name is the name of
    /// what is loaded in it, and this crate has no idea what that is until the
    /// wrapper hands it over.
    #[cfg(feature = "ui")]
    fn ui_title(&self, cx: &widgets::NodeUi<'_>) -> String {
        let _ = cx;
        self.title()
    }

    /// The controls that belong in this node's title bar, drawn to the left of
    /// the always-on toggle.
    ///
    /// Only for what is about the node as a whole rather than about one of its
    /// sockets: a sub-plugin's window, and learning a socket from it. Returns
    /// whether the node changed.
    #[cfg(feature = "ui")]
    fn title_controls(&mut self, ui: &mut egui::Ui, cx: &mut widgets::NodeUi<'_>) -> bool {
        let _ = (ui, cx);
        false
    }

    /// The control that stands in for input socket `port`, drawn on that
    /// socket's own row.
    ///
    /// A socket and the number it falls back to are one thing to the user —
    /// `Math`'s `b`, a `Mix`'s gain, a delay's time — and were two rows apart
    /// until they were drawn together. `connected` says whether anything is
    /// wired in; a fallback wraps itself in [`widgets::fallback`] to grey out
    /// when it is, while a control that still applies with a link in place (a
    /// plugin's choice of *which* parameter) ignores it.
    #[cfg(feature = "ui")]
    fn input_control(
        &mut self,
        ui: &mut egui::Ui,
        port: u8,
        connected: bool,
        cx: &mut widgets::NodeUi<'_>,
    ) -> bool {
        let _ = (ui, port, connected, cx);
        false
    }

    /// The control that stands in for output socket `port`, drawn on that
    /// socket's own row and right up against the socket.
    ///
    /// The mirror of [`Node::input_control`], and there for the same reason: a
    /// key switch's key belongs to the output it steers, and a node-wide list of
    /// keys somewhere else is a thing to match up by counting.
    #[cfg(feature = "ui")]
    fn output_control(
        &mut self,
        ui: &mut egui::Ui,
        port: u8,
        cx: &mut widgets::NodeUi<'_>,
    ) -> bool {
        let _ = (ui, port, cx);
        false
    }

    /// The output side's [`Node::add_input_label`], and drawn the same way — as
    /// a "+", though against the edge the output sockets are on.
    #[cfg(feature = "ui")]
    fn add_output_label(&self) -> Option<&'static str> {
        None
    }

    /// Give this node another output. Only called when
    /// [`Node::add_output_label`] offered one.
    fn add_output(&mut self) {}

    /// Takes away output `port`, and says how many sockets went with it.
    fn remove_output(&mut self, port: u8) -> u8 {
        let _ = port;
        0
    }

    /// What the button that grows this node's inputs should say it adds, or
    /// `None` for a node whose inputs are fixed — or already at its ceiling.
    ///
    /// The button itself is drawn as "+", because it sits under the row it makes
    /// more of and the word was the wider half of it. This is the tooltip, so it
    /// reads as a thing rather than as a label: "another input", not "+ input".
    #[cfg(feature = "ui")]
    fn add_input_label(&self) -> Option<&'static str> {
        None
    }

    /// Give this node another input group. Only called when
    /// [`Node::add_input_label`] offered one.
    fn add_input(&mut self) {}

    /// Removes the input group at `port`. Zero means the group was retained.
    fn remove_input(&mut self, port: u8) -> u8 {
        let _ = port;
        0
    }
}

use crate::compile::{AudioCx, CompileError, DeclareCx, NoteCx, ParamCx};

/// What a node that cuts notes into a tremolo says about one of its outputs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct NoteTremolo {
    /// The note input the cut stream comes in through.
    pub input: u8,
    pub spec: crate::ir::TremoloSpec,
    /// Whether the keys that steer it are taken out of the stream.
    pub mute: bool,
}
use crate::port::Port;

/// Editable settings whose persistent identity belongs to each node's codec.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeKind {
    Constant(Constant),
    SlotIn(SlotIn),
    Lfo(Lfo),
    NoteFollow(NoteFollow),
    EnvelopeFollower(EnvelopeFollower),
    Math(Math),
    RangeMap(RangeMap),
    Switch(Switch),

    // --- Audio & MIDI Nodes ---
    AudioIn(AudioIn),
    AudioOut(AudioOut),
    /// Carries nothing, so it stays a unit variant: see [`NoteIn`].
    NoteIn,
    Plugin(Plugin),
    DelayWrite(DelayWrite),
    Mix(Mix),
    Gate(Gate),
    AudioMath(AudioMath),
    NoteGate(NoteGate),
    KeySwitch(KeySwitch),
    KeySplit(KeySplit),
    KeyParam(KeyParam),
    NoteMute(NoteMute),
    NoteFilter(NoteFilter),
    NoteMerge(NoteMerge),
    MidiDelay(MidiDelay),
    MidiTremolo(MidiTremolo),
    AudioTremolo(AudioTremolo),
    ParamToCc(ParamToCc),
    CcIn(CcIn),
    DelayRead(DelayRead),
}

/// Runs `$body` against whichever node the kind is carrying.
///
/// The exhaustive match keeps node behavior in the node's own implementation.
///
/// `NoteIn` carries nothing and so has nothing to bind; the arm makes one on the
/// spot, which is free.
macro_rules! for_kind {
    ($kind:expr, $node:ident => $body:expr) => {
        match $kind {
            NodeKind::Constant($node) => $body,
            NodeKind::SlotIn($node) => $body,
            NodeKind::Lfo($node) => $body,
            NodeKind::NoteFollow($node) => $body,
            NodeKind::EnvelopeFollower($node) => $body,
            NodeKind::Math($node) => $body,
            NodeKind::RangeMap($node) => $body,
            NodeKind::Switch($node) => $body,
            NodeKind::AudioIn($node) => $body,
            NodeKind::AudioOut($node) => $body,
            NodeKind::NoteIn => {
                let $node = &mut NoteIn;
                $body
            }
            NodeKind::Plugin($node) => $body,
            NodeKind::DelayWrite($node) => $body,
            NodeKind::Mix($node) => $body,
            NodeKind::Gate($node) => $body,
            NodeKind::AudioMath($node) => $body,
            NodeKind::NoteGate($node) => $body,
            NodeKind::KeySwitch($node) => $body,
            NodeKind::KeySplit($node) => $body,
            NodeKind::KeyParam($node) => $body,
            NodeKind::NoteMute($node) => $body,
            NodeKind::NoteFilter($node) => $body,
            NodeKind::NoteMerge($node) => $body,
            NodeKind::MidiDelay($node) => $body,
            NodeKind::MidiTremolo($node) => $body,
            NodeKind::AudioTremolo($node) => $body,
            NodeKind::ParamToCc($node) => $body,
            NodeKind::CcIn($node) => $body,
            NodeKind::DelayRead($node) => $body,
        }
    };
}

impl NodeKind {
    /// This kind's input sockets, in order. Empty for a source node.
    ///
    /// Returns owned ports because a plugin node's sockets depend on what the
    /// plugin turned out to have, and so cannot be a static slice. Every caller
    /// is on the main thread — the audio thread sees only a `Program`.
    pub fn input_ports(&self) -> Vec<Port> {
        for_kind!(self, node => node.input_ports())
    }

    /// This kind's output sockets, in order.
    pub fn output_ports(&self) -> Vec<Port> {
        for_kind!(self, node => node.output_ports())
    }

    pub(crate) fn is_sink(&self) -> bool {
        for_kind!(self, node => node.is_sink())
    }

    pub fn title(&self) -> String {
        for_kind!(self, node => node.title())
    }

    /// Say what this node needs booked before anything is emitted.
    pub(crate) fn declare(&self, cx: &mut DeclareCx) -> Result<(), CompileError> {
        for_kind!(self, node => node.declare(cx))
    }

    /// Identifies the note stream originating from this node, if it is a note source.
    pub(crate) fn note_source(&self) -> Option<u16> {
        for_kind!(self, node => node.note_source())
    }

    /// Where the notes leaving output `port` came in — see
    /// [`Node::note_passthrough`].
    pub(crate) fn note_passthrough(&self, port: u8) -> Option<u8> {
        for_kind!(self, node => node.note_passthrough(port))
    }

    /// How output `port` cuts its notes — see [`Node::note_tremolo`].
    pub(crate) fn note_tremolo(&self, port: u8) -> Option<NoteTremolo> {
        for_kind!(self, node => node.note_tremolo(port))
    }

    pub(crate) fn compile_note(&self, port: u8, cx: &mut NoteCx) -> Result<bool, CompileError> {
        for_kind!(self, node => node.compile_note(port, cx))
    }

    /// The inputs output `port` joins — see [`Node::note_merge`].
    pub(crate) fn note_merge(&self, port: u8) -> Vec<u8> {
        for_kind!(self, node => node.note_merge(port))
    }

    /// Whether output `port` carries a gate of this node's own — see
    /// [`Node::note_gated`].
    pub(crate) fn note_gated(&self, port: u8) -> bool {
        for_kind!(self, node => node.note_gated(port))
    }

    /// The keys this node swallows on output `port` — see [`Node::note_mute`].
    pub(crate) fn note_emits(&self, port: u8) -> Option<(u8, u8)> {
        for_kind!(self, node => node.note_emits(port))
    }

    pub(crate) fn note_channels(&self, port: u8) -> u16 {
        for_kind!(self, node => node.note_channels(port))
    }

    pub(crate) fn note_controllers(&self, port: u8) -> u128 {
        for_kind!(self, node => node.note_controllers(port))
    }

    pub(crate) fn note_mute(&self, port: u8) -> u128 {
        for_kind!(self, node => node.note_mute(port))
    }

    /// Compiles parameter processing operations.
    pub(crate) fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        for_kind!(self, node => node.compile(cx))
    }

    /// Compiles audio processing operations.
    pub(crate) fn compile_audio(&self, cx: &mut AudioCx) -> Result<(), CompileError> {
        for_kind!(self, node => node.compile_audio(cx))
    }

    /// Draw this node's own controls, inside the frame the canvas has already
    /// laid out. Returns whether anything changed.
    #[cfg(feature = "ui")]
    pub fn controls(&mut self, ui: &mut egui::Ui, cx: &mut widgets::NodeUi<'_>) -> bool {
        for_kind!(self, node => node.controls(ui, cx))
    }

    /// The title as the canvas shows it — see [`Node::ui_title`].
    #[cfg(feature = "ui")]
    pub fn ui_title(&self, cx: &widgets::NodeUi<'_>) -> String {
        // `for_kind!` binds mutably, and this takes `&self`. One arm of its
        // own is cheaper than a second macro.
        match self {
            NodeKind::Plugin(node) => node.ui_title(cx),
            other => other.title(),
        }
    }

    /// This node's title-bar controls — see [`Node::title_controls`].
    #[cfg(feature = "ui")]
    pub fn title_controls(&mut self, ui: &mut egui::Ui, cx: &mut widgets::NodeUi<'_>) -> bool {
        for_kind!(self, node => node.title_controls(ui, cx))
    }

    /// The control on one input socket's row — see [`Node::input_control`].
    #[cfg(feature = "ui")]
    pub fn input_control(
        &mut self,
        ui: &mut egui::Ui,
        port: u8,
        connected: bool,
        cx: &mut widgets::NodeUi<'_>,
    ) -> bool {
        for_kind!(self, node => node.input_control(ui, port, connected, cx))
    }

    /// The control on one output socket's row — see [`Node::output_control`].
    #[cfg(feature = "ui")]
    pub fn output_control(
        &mut self,
        ui: &mut egui::Ui,
        port: u8,
        cx: &mut widgets::NodeUi<'_>,
    ) -> bool {
        for_kind!(self, node => node.output_control(ui, port, cx))
    }

    /// The label of this node's "another output" button, if it has one.
    #[cfg(feature = "ui")]
    pub fn add_output_label(&self) -> Option<&'static str> {
        for_kind!(self, node => node.add_output_label())
    }

    /// Give this node another output.
    pub fn add_output(&mut self) {
        for_kind!(self, node => node.add_output())
    }

    /// Take away output `port`, returning how many sockets went.
    pub fn remove_output(&mut self, port: u8) -> u8 {
        for_kind!(self, node => node.remove_output(port))
    }

    /// The label of this node's "another input" button, if it has one.
    #[cfg(feature = "ui")]
    pub fn add_input_label(&self) -> Option<&'static str> {
        for_kind!(self, node => node.add_input_label())
    }

    /// Give this node another input group.
    pub fn add_input(&mut self) {
        for_kind!(self, node => node.add_input())
    }

    /// Take away the input group at `port`, returning how many sockets went.
    pub fn remove_input(&mut self, port: u8) -> u8 {
        for_kind!(self, node => node.remove_input(port))
    }
}

/// Which half of the graph a node belongs to, for the "add a node" menu.
///
/// These three are the three kinds of wire the editor has, so they are the three
/// piles a reader is already sorting the nodes into. Without them the menu is a
/// wall of buttons in which "Param Map" sits beside "MIDI In".
///
/// A node is filed by what it is *for*, not by every socket it owns: a gate
/// takes a parameter to decide with, but it is an audio node because audio is
/// what comes out the other side.
#[cfg(feature = "ui")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeGroup {
    /// Sound in, sound out.
    Audio,
    /// Notes in, notes out.
    Note,
    /// Numbers: what drives the slots and the sub-plugins' parameters.
    Param,
}

#[cfg(feature = "ui")]
impl NodeGroup {
    /// The three, in the order the menu lists them.
    pub const ALL: [NodeGroup; 3] = [NodeGroup::Audio, NodeGroup::Note, NodeGroup::Param];

    pub fn label(self) -> &'static str {
        match self {
            NodeGroup::Audio => "Audio",
            NodeGroup::Note => "MIDI",
            NodeGroup::Param => "Parameter",
        }
    }
}

/// What the editor's "add a node" menu offers, in the order it offers it.
///
/// A free function rather than a method: `catalogue_defaults` returns `Self`,
/// which would make [`Node`] un-object-safe, and it is not one entry per node
/// anyway — both halves of a delay arrive together through `Graph::add_delay`
/// and so are offered here not at all.
#[cfg(feature = "ui")]
pub fn catalogue() -> Vec<(NodeGroup, &'static str, NodeKind)> {
    let mut out = Vec::new();
    fn take<T>(
        out: &mut Vec<(NodeGroup, &'static str, NodeKind)>,
        group: NodeGroup,
        entries: Vec<(&'static str, T)>,
        wrap: fn(T) -> NodeKind,
    ) {
        out.extend(
            entries
                .into_iter()
                .map(|(name, node)| (group, name, wrap(node))),
        );
    }

    // Audio.
    take(
        &mut out,
        NodeGroup::Audio,
        AudioIn::catalogue_defaults(),
        NodeKind::AudioIn,
    );
    take(
        &mut out,
        NodeGroup::Audio,
        AudioOut::catalogue_defaults(),
        NodeKind::AudioOut,
    );
    take(
        &mut out,
        NodeGroup::Audio,
        Mix::catalogue_defaults(),
        NodeKind::Mix,
    );
    take(
        &mut out,
        NodeGroup::Audio,
        Gate::catalogue_defaults(),
        NodeKind::Gate,
    );
    take(
        &mut out,
        NodeGroup::Audio,
        AudioMath::catalogue_defaults(),
        NodeKind::AudioMath,
    );
    take(
        &mut out,
        NodeGroup::Audio,
        AudioTremolo::catalogue_defaults(),
        NodeKind::AudioTremolo,
    );
    take(
        &mut out,
        NodeGroup::Audio,
        Plugin::catalogue_defaults(),
        NodeKind::Plugin,
    );
    take(
        &mut out,
        NodeGroup::Audio,
        DelayWrite::catalogue_defaults(),
        NodeKind::DelayWrite,
    );
    take(
        &mut out,
        NodeGroup::Audio,
        DelayRead::catalogue_defaults(),
        NodeKind::DelayRead,
    );

    // MIDI.
    out.extend(
        NoteIn::catalogue_defaults()
            .into_iter()
            .map(|(name, _)| (NodeGroup::Note, name, NodeKind::NoteIn)),
    );
    take(
        &mut out,
        NodeGroup::Note,
        NoteGate::catalogue_defaults(),
        NodeKind::NoteGate,
    );
    take(
        &mut out,
        NodeGroup::Note,
        KeySwitch::catalogue_defaults(),
        NodeKind::KeySwitch,
    );
    take(
        &mut out,
        NodeGroup::Note,
        KeySplit::catalogue_defaults(),
        NodeKind::KeySplit,
    );
    take(
        &mut out,
        NodeGroup::Note,
        NoteMute::catalogue_defaults(),
        NodeKind::NoteMute,
    );
    take(
        &mut out,
        NodeGroup::Note,
        NoteFilter::catalogue_defaults(),
        NodeKind::NoteFilter,
    );
    take(
        &mut out,
        NodeGroup::Note,
        NoteMerge::catalogue_defaults(),
        NodeKind::NoteMerge,
    );
    take(
        &mut out,
        NodeGroup::Note,
        MidiDelay::catalogue_defaults(),
        NodeKind::MidiDelay,
    );
    take(
        &mut out,
        NodeGroup::Note,
        MidiTremolo::catalogue_defaults(),
        NodeKind::MidiTremolo,
    );
    take(
        &mut out,
        NodeGroup::Note,
        ParamToCc::catalogue_defaults(),
        NodeKind::ParamToCc,
    );
    take(
        &mut out,
        NodeGroup::Note,
        CcIn::catalogue_defaults(),
        NodeKind::CcIn,
    );
    take(
        &mut out,
        NodeGroup::Note,
        NoteFollow::catalogue_defaults(),
        NodeKind::NoteFollow,
    );
    take(
        &mut out,
        NodeGroup::Param,
        EnvelopeFollower::catalogue_defaults(),
        NodeKind::EnvelopeFollower,
    );

    // Parameter.
    take(
        &mut out,
        NodeGroup::Param,
        Constant::catalogue_defaults(),
        NodeKind::Constant,
    );
    take(
        &mut out,
        NodeGroup::Param,
        SlotIn::catalogue_defaults(),
        NodeKind::SlotIn,
    );
    take(
        &mut out,
        NodeGroup::Param,
        Lfo::catalogue_defaults(),
        NodeKind::Lfo,
    );
    take(
        &mut out,
        NodeGroup::Param,
        Math::catalogue_defaults(),
        NodeKind::Math,
    );
    take(
        &mut out,
        NodeGroup::Param,
        RangeMap::catalogue_defaults(),
        NodeKind::RangeMap,
    );
    take(
        &mut out,
        NodeGroup::Param,
        Switch::catalogue_defaults(),
        NodeKind::Switch,
    );
    take(
        &mut out,
        NodeGroup::Param,
        KeyParam::catalogue_defaults(),
        NodeKind::KeyParam,
    );
    out
}

#[cfg(all(test, feature = "ui"))]
mod tests {
    use super::*;
    use crate::port::{PortType, Remove};

    /// Outputless catalogue nodes run without a downstream reader.
    #[test]
    fn every_catalogue_sink_is_a_compilation_root() {
        use std::collections::BTreeSet;
        let mut kinds: Vec<_> = catalogue().into_iter().map(|(_, _, kind)| kind).collect();
        let mut delays = crate::Graph::new();
        for ty in [PortType::Param, PortType::STEREO] {
            delays.add_delay(ty, [0.0; 2]);
        }
        kinds.extend(delays.nodes.into_iter().map(|node| node.kind));
        let mut ports = PluginPorts::new(&[], &[2], false, 0).unwrap();
        kinds.push(NodeKind::Plugin(Plugin {
            ports: ports.clone(),
        }));
        ports.audio_out[0] = 0;
        kinds.push(NodeKind::Plugin(Plugin { ports }));
        kinds.push(NodeKind::Plugin(Plugin {
            ports: PluginPorts::default(),
        }));
        let mut seen = BTreeSet::new();
        for kind in kinds {
            let id = match &kind {
                NodeKind::Plugin(_) => Plugin::TYPE_ID,
                _ => crate::encode_node_data(&kind).unwrap().type_uuid,
            };
            seen.insert(id);
            if kind.output_ports().is_empty() {
                assert!(kind.is_sink(), "{} has no execution root", kind.title());
            } else if matches!(kind, NodeKind::Plugin(_)) {
                assert!(!kind.is_sink());
            }
        }
        let creatable = crate::builtin_node_types()
            .iter()
            .filter(|metadata| metadata.creatable)
            .map(|metadata| metadata.type_uuid)
            .chain([Plugin::TYPE_ID])
            .collect();
        assert_eq!(
            seen, creatable,
            "a registered node has no catalogue representative"
        );
    }

    /// An empty selector cannot be saved or cause an upstream chain to run on its own.
    #[test]
    fn empty_selectors_are_neither_persistent_nor_roots() {
        let switch = NodeKind::KeySwitch(KeySwitch::new(KeySwitchMode::Select, [], false));
        let param = NodeKind::KeyParam(KeyParam::new(KeyParamMode::Select, [], false));
        assert!(switch.output_ports().is_empty());
        assert!(!param.output_ports().is_empty());
        for selector in [switch, param] {
            assert!(!selector.is_sink());
            assert!(crate::encode_node_data(&selector).is_err());
        }
    }

    /// A changed sample rate can put a valid manual time below the current processing floor.
    #[test]
    fn viewing_delay_settings_preserves_their_saved_times() {
        let mut midi = MidiDelay {
            seconds: 60.0,
            beats: Beats::new(1, 1),
            sync: false,
        };
        let mut context = widgets::NodeUi {
            node: 0,
            plugin_name: None,
            instance: None,
            slot_count: 32,
            bindings: &[],
            live: &[],
            inputs: &[],
            poly_modulation: false,
            quantum: 32,
            resolution: 32,
            sample_rate: 48_000.0,
            instances: &[],
            touched: &[],
            learning: None,
            actions: Vec::new(),
        };
        for (max_time, time) in [(0.01, 0.00001), (2.0, 2.0)] {
            let mut read = DelayRead {
                line: 0,
                ty: PortType::STEREO,
                max_time,
                time,
            };
            egui::__run_test_ui(|ui| {
                read.controls(ui, &mut context);
                read.input_control(ui, 0, false, &mut context);
                midi.input_control(ui, 1, false, &mut context);
            });
            assert_eq!(
                (read.max_time, read.time, midi.seconds),
                (max_time, time, 60.0)
            );
        }
    }

    /// A group at its floor keeps its remove button, greyed. Dropping the
    /// button instead moves every other control on that row by its width, and
    /// it does so on the click that took the second-to-last socket away — the
    /// row shifts under the pointer at the one moment the pointer is being
    /// used on it.
    #[test]
    fn a_group_at_its_floor_keeps_the_button_that_cannot_be_pressed() {
        let mix = Mix::new(2, vec![0.0]);
        assert_eq!(mix.input_ports()[0].remove, Remove::Held);

        let switch = KeySwitch::new(KeySwitchMode::Select, vec![24], true);
        assert_eq!(switch.output_ports()[0].remove, Remove::Held);

        let param = KeyParam::new(
            KeyParamMode::Select,
            (vec![24])
                .into_iter()
                .zip((vec![0.0]).into_iter().chain(std::iter::repeat(0.0))),
            true,
        );
        // Socket 0 is the notes input, which is not one of the group.
        assert_eq!(param.input_ports()[0].remove, Remove::None);
        assert_eq!(param.input_ports()[1].remove, Remove::Held);

        let split = KeySplit::new(Vec::new());
        assert_eq!(split.output_ports()[0].remove, Remove::Held);

        let plugin = Plugin {
            ports: PluginPorts::new(&[], &[2], false, 0).unwrap(),
        };
        assert_eq!(plugin.output_ports()[0].remove, Remove::Held);
    }

    /// And offers it as soon as there is one to spare, on every socket of the
    /// group rather than on the ones past the first.
    #[test]
    fn a_group_with_one_to_spare_offers_the_button_on_every_socket() {
        let mix = Mix::new(2, vec![0.0, 0.0]);
        let ports = mix.input_ports();
        // A mix input is a signal socket and the gain beside it; the button is
        // on the signal, which is the even one of each pair.
        assert_eq!(ports[0].remove, Remove::Offered);
        assert_eq!(ports[2].remove, Remove::Offered);

        let split = KeySplit::new(vec![60]);
        let ports = split.output_ports();
        assert_eq!(ports[0].remove, Remove::Offered);
        assert_eq!(ports[1].remove, Remove::Offered);
    }
}
