//! Audio graph engine crate for evaluating node graphs.
//!
//! Modulation sources (constants, LFOs, note expressions) and audio routing
//! nodes are evaluated to drive parameters and process multi-channel audio
//! streams. Nothing here knows what a VST3 is or what a slot is bound to: it
//! reads numbers and writes numbers, and the outer layers decide what those
//! numbers mean.
//!
//! See `README.md` in this crate for the invariants that hold across the
//! thread boundary.
//!
//! Plugin nodes interact through
//! [`AudioInstances`][subhost_adapter::AudioInstances], passing instance IDs,
//! note events, schedule views, and flat audio slices. Which way that dependency points
//! matters: `subhost-adapter` is the general crate and this one is AudioGraph's,
//! so this one does the depending.
//!
//! The crate architecture is organized across the UI/audio thread boundary:
//!
//! - [`Graph`]: the edit side. Keeps persistent endpoint identities and may be
//!   incomplete while a user edits it. Node codecs own its saved payloads.
//! - [`compile`]: turns a graph into a [`Program`] — flat, ordered, checked.
//! - [`ProgramPublisher`]: prepares rings and carries only a prepared program
//!   down to the audio thread, while reclaiming superseded values off-thread.
//! - [`Engine`]: adopts and runs it, allocating nothing and freeing nothing.

mod compile;
mod engine;
mod graph;
mod handoff;
mod identity;
mod ir;
mod nodes;
mod notes;
mod persistence;
mod port;

pub use compile::{CompileEnv, CompileError, compile};
pub use engine::{AudioContext, BlockContext, Engine, Granularity};
pub use graph::{Endpoint, Graph, Link, Node};
pub use handoff::Handoff;
pub use identity::{NodeId, PortKey, RowId};
pub use ir::{
    AudioMathOp, AudioOp, Buf, Chunking, DEFAULT_QUANTUM, Detect, Follow, MAX_AUDIO_DELAY_LINES,
    MAX_AUDIO_LANES, MAX_BUFFERS, MAX_CHANNELS, MAX_DELAY_LINES, MAX_DELAY_SECONDS,
    MAX_GRAPH_PARAMS, MAX_LFOS, MAX_REGISTERS, MathOp, NoteOp, Op, Operand, PreparedProgram,
    Program, ProgramPublisher, QUANTUM_CHOICES, RateSpec, Reg, UnresolvedLink, UnresolvedReason,
    Waveform,
};
pub use nodes::persistence::{
    builtin_node_types, decode_node_data, encode_node_data, repair_node_settings,
};
pub use nodes::{
    AudioIn, AudioMath, AudioOut, AudioTremolo, Beats, CcIn, Constant, DelayRead, DelayWrite,
    EnvelopeFollower, FilterMode, Gate, KeyParam, KeyParamMode, KeySplit, KeySwitch, KeySwitchMode,
    Lfo, Math, MidiDelay, MidiTremolo, Mix, NodeKind, NoteFilter, NoteFollow, NoteGate, NoteIn,
    NoteMerge, NoteMute, ParamPort, ParamToCc, Plugin, PluginIdentity, PluginPorts, RangeMap, Rate,
    Ratio, SlotIn, Switch, TremoloKeys, TremoloRow, db_to_linear, linear_to_db,
};
#[cfg(feature = "ui")]
pub use nodes::{
    NodeGroup, catalogue,
    widgets::{DelayLineView, InstanceView, NODE_WIDTH, NodeAction, NodeUi, Touch, node_style},
};
pub use notes::{Ended, MAX_LIVE_NOTES};
pub use persistence::{
    DelayLineId, NodeData, NodeDataError, NodeInstanceId, NodeMigration, NodeTypeId,
    NodeTypeIdError, NodeTypeMetadata, migrate_node_data,
};
pub use port::{Port, PortType, Remove};

#[cfg(test)]
extern crate self as audio_graph_engine;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;
