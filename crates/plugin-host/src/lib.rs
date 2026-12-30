//! Unified plugin hosting facade supporting VST3 and CLAP formats.
//!
//! One facade over both backends. A caller here says "load this path", "give
//! me its parameters", "open its editor" and never learns which format
//! answered — which is the point: `subhost-adapter`, the node graph and the
//! CLI are then written once, and a third format is a new arm in this crate
//! rather than a new branch in every one of them.
//!
//! ```text
//! plugin-host             <- unified facade: Format, ClassInfo, Plugin
//!   ├── vst3-host / vst3-host-view
//!   ├── clap-host
//!   │     └── plugin-module  <- format-independent module loading, both backends
//!   └── plugin-host-api    <- shared traits and data model
//! ```
//!
//! The data model itself is *not* re-invented here: [`plugin_host_api`]
//! already owns it and is dependency-free, which is what keeps an
//! out-of-process backend a substitution rather than a rewrite. This crate
//! re-exports it so a caller needs one dependency instead of two, and adds
//! nothing to it.
//!
//! ## What belongs here, and what does not
//!
//! Here: anything whose answer differs by format about one module the caller
//! names — what classes it exports, how an instance is created, how an editor
//! is attached.
//!
//! Not here either: looking at more than one module — listing folders, the
//! scan catalogue, finding where a saved reference went. That is
//! `plugin-scan`, above this crate, so that a caller that only ever loads
//! paths it knows does not carry it.
//!
//! Not here: anything specific to hosting a plugin *inside another plugin* —
//! forwarding the DAW's transport, combining latency, nesting state. That is
//! `subhost-adapter`'s job, and the test is: would an offline renderer or a
//! plugin scanner still need it?
//!
//! [`MainThread`], [`Processor`] and [`reclaim_main_thread`] expose the shared
//! ownership contract implemented by both backends. Their return records live
//! on the thread responsible for native destruction.

mod format;
mod plugin;
mod scan;

pub use format::{FORMATS, Format};
pub use plugin::Plugin;
pub use scan::{ClassInfo, Module, PluginIdentity, scan_module, scan_module_as};

// The shared data model, re-exported wholesale. Callers depend on this crate
// and get the vocabulary with it.
pub use plugin_host_api::{
    AudioBuffers, AudioConfig, AuxBuses, BlockEvents, BufferLayout, BusInfo, Capabilities,
    DEFAULT_MAX_INPUT_EVENTS, Event, EventSink, HostContext, HostError, IoLayout, MAX_AUX_BUSES,
    MainThread, MetadataUpdate, NoteDialects, NoteEvent, NoteExpression, NoteId, NoteInput,
    ParamEvent, ParamFlags, ParamId, ParamInfo, ParamInterpolation, ParamSnapshot, ParamValue,
    ProcessStatus, Processor, RestartReason, Result, SubPluginMain, SubPluginProcessor, Target,
    TimeContext, VoiceInfo, reclaim_main_thread,
};

// Window plumbing a host application needs and that no backend owns.
pub use host_window::{ContainerWindow, Key, Size, forward_key, poll, pump_events, root_window};
pub use vst3_host::ApartmentGuard as ThreadGuard;

/// Prepares the calling thread for hosting plugins.
///
/// Hold the returned guard until every plugin and processor has been released
/// and returned resources reclaimed. Incompatible Windows apartments are rejected.
pub fn init_thread() -> Result<ThreadGuard> {
    let guard = vst3_host::init_apartment()?;
    reclaim_main_thread();
    Ok(guard)
}
