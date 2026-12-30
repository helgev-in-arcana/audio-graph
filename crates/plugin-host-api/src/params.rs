//! Parameter model — plain values with an explicit range.
//!
//! Normalising to 0..1 in the core would bake VST3's poverty in: CLAP's stepped
//! and enum semantics do not survive the round trip. Backends normalise on the
//! way out instead.

/// Format-crossing stable parameter identity.
///
/// VST3 `ParamID` and CLAP `clap_id` are both 32-bit, so one opaque newtype
/// covers both without either format leaking into the core vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParamId(pub u32);

bitflags_lite! {
    /// Capability/behaviour flags for a single parameter.
    pub struct ParamFlags: u32 {
        /// Value moves in discrete steps (integers between `min` and `max`).
        const STEPPED     = 1 << 0;
        /// Wraps around at the range ends (e.g. a phase control).
        const PERIODIC    = 1 << 1;
        /// Exists but should not be shown in a generic UI.
        const HIDDEN      = 1 << 2;
        /// Reported by the plugin, never written by the host.
        const READONLY    = 1 << 3;
        /// This is the plugin's bypass parameter.
        const BYPASS      = 1 << 4;
        /// The host may automate it.
        const AUTOMATABLE = 1 << 5;
        /// The host may apply non-destructive modulation (CLAP `PARAM_MOD`).
        const MODULATABLE = 1 << 6;
        /// Modulation may differ per voice.
        const POLY_MODULATABLE = 1 << 7;
    }
}

/// Everything the engine needs to know about one sub-plugin parameter.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamInfo {
    pub id: ParamId,
    pub name: String,
    /// Hierarchical path: CLAP's `module`, VST3's unit chain. `/`-separated.
    pub module: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub flags: ParamFlags,
}

impl ParamInfo {
    /// Map a plain value into 0..1. Used by backends that speak normalised.
    pub fn normalize(&self, plain: f64) -> f64 {
        let span = self.max - self.min;
        if span == 0.0 {
            0.0
        } else {
            ((plain - self.min) / span).clamp(0.0, 1.0)
        }
    }

    /// Inverse of [`ParamInfo::normalize`].
    pub fn denormalize(&self, normalized: f64) -> f64 {
        self.min + normalized.clamp(0.0, 1.0) * (self.max - self.min)
    }

    pub fn clamp(&self, plain: f64) -> f64 {
        plain.clamp(self.min.min(self.max), self.max.max(self.min))
    }
}

/// One entry of a batched parameter read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParamValue {
    pub id: ParamId,
    pub plain: f64,
}

/// Snapshot containing parameter values for an entire plugin instance.
///
/// The API deliberately has no `get_param(id)`. Reads are batched so the
/// boundary cannot be made chatty, which is what keeps an out-of-process
/// backend viable.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParamSnapshot {
    pub values: Vec<ParamValue>,
}

impl ParamSnapshot {
    pub fn get(&self, id: ParamId) -> Option<f64> {
        self.values.iter().find(|v| v.id == id).map(|v| v.plain)
    }
}

/// Capabilities reported by the loaded sub-plugin instance.
///
/// The engine queries this *ahead of time* — per-voice sources are greyed out
/// when `poly_modulation` is false, because that is a format limitation and not
/// a missing feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Capabilities {
    /// Non-destructive modulation is native (CLAP `PARAM_MOD`).
    pub modulation: bool,
    /// Modulation can be addressed per voice.
    pub poly_modulation: bool,
    pub note_expression: bool,
    /// Parameters may appear/disappear at runtime.
    pub dynamic_params: bool,
    /// What the format makes of the samples between two parameter points.
    pub param_interpolation: ParamInterpolation,
}

/// How a plugin format reads the stretch between two parameter points it is
/// handed in one `process` call.
///
/// A property of the format rather than of the plugin: the format's own
/// specification says what a point means, and a host that sends points has
/// to mean the same thing by them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ParamInterpolation {
    /// Each value holds from its own sample until the next point (CLAP).
    #[default]
    Hold,
    /// Each point ends a straight line drawn from the point before it, and
    /// the value after the last point holds (VST3's `IParamValueQueue`). The
    /// line into a call's first point starts from where the previous call
    /// left the parameter, at the sample before the call begins.
    ///
    /// So a value that should step needs a point where the step starts as
    /// well as one where it ends, or it ramps across everything since the
    /// last point.
    Linear,
}

bitflags_lite! {
    /// Which note dialects a plugin's note input accepts.
    ///
    /// Flags rather than names so the answer can cross a process boundary as a
    /// number. Empty for a format with no such notion: VST3 has exactly one way
    /// to deliver a note.
    pub struct NoteDialects: u32 {
        /// Notes with ids, note expressions and voice ends (CLAP's own).
        const CLAP     = 1 << 0;
        const MIDI     = 1 << 1;
        const MIDI_MPE = 1 << 2;
        const MIDI2    = 1 << 3;
    }
}

impl NoteDialects {
    /// The dialects present, by name, for display.
    pub fn names(self) -> impl Iterator<Item = &'static str> {
        [
            (NoteDialects::CLAP, "clap"),
            (NoteDialects::MIDI, "midi"),
            (NoteDialects::MIDI_MPE, "midi-mpe"),
            (NoteDialects::MIDI2, "midi2"),
        ]
        .into_iter()
        .filter(move |(flag, _)| self.contains(*flag))
        .map(|(_, name)| name)
    }
}

/// How many voices an instrument has, when it will say.
///
/// CLAP's `voice-info` is the only place this comes from; VST3 has no
/// equivalent, so a VST3 sub-plugin reports `None` rather than a guess. Read
/// after loading and again whenever the plugin says it changed: a synth may
/// change it when its patch's polyphony setting moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VoiceInfo {
    /// Voices the plugin will actually use with its current patch.
    pub count: u32,
    /// The most it could ever use. Never smaller than `count`.
    pub capacity: u32,
    /// Whether two notes with the same key and channel may overlap. A host
    /// that ends notes by key alone gets this wrong for the plugins that say
    /// yes, which is why the flag exists at all.
    pub overlapping_notes: bool,
}

/// Minimal stand-in for the `bitflags` crate.
///
/// Only a handful of ops are needed and this keeps `plugin-host-api`
/// dependency-free, which matters because every other crate depends on it.
#[macro_export]
#[doc(hidden)]
macro_rules! bitflags_lite {
    (
        $(#[$meta:meta])*
        pub struct $name:ident: $ty:ty {
            $($(#[$fmeta:meta])* const $flag:ident = $value:expr;)*
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
        pub struct $name(pub $ty);

        impl $name {
            pub const NONE: $name = $name(0);
            $($(#[$fmeta])* pub const $flag: $name = $name($value);)*

            #[inline]
            pub const fn contains(self, other: $name) -> bool {
                (self.0 & other.0) == other.0
            }
            #[inline]
            pub const fn union(self, other: $name) -> $name {
                $name(self.0 | other.0)
            }
            #[inline]
            pub fn set(&mut self, other: $name, on: bool) {
                if on { self.0 |= other.0 } else { self.0 &= !other.0 }
            }
        }

        impl core::ops::BitOr for $name {
            type Output = $name;
            #[inline]
            fn bitor(self, rhs: $name) -> $name { $name(self.0 | rhs.0) }
        }
        impl core::ops::BitOrAssign for $name {
            #[inline]
            fn bitor_assign(&mut self, rhs: $name) { self.0 |= rhs.0 }
        }
    };
}
use crate::bitflags_lite;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_round_trips() {
        let p = ParamInfo {
            id: ParamId(1),
            name: "cutoff".into(),
            module: String::new(),
            min: 20.0,
            max: 20_000.0,
            default: 1000.0,
            flags: ParamFlags::AUTOMATABLE,
        };
        let n = p.normalize(1000.0);
        assert!((p.denormalize(n) - 1000.0).abs() < 1e-9);
    }

    #[test]
    fn degenerate_range_does_not_divide_by_zero() {
        let p = ParamInfo {
            id: ParamId(1),
            name: "fixed".into(),
            module: String::new(),
            min: 1.0,
            max: 1.0,
            default: 1.0,
            flags: ParamFlags::NONE,
        };
        assert_eq!(p.normalize(1.0), 0.0);
    }

    /// A dialect set reads back as the names of exactly the dialects in it.
    #[test]
    fn note_dialects_name_what_they_hold() {
        let dialects = NoteDialects::CLAP | NoteDialects::MIDI2;
        assert_eq!(dialects.names().collect::<Vec<_>>(), ["clap", "midi2"]);
        assert_eq!(NoteDialects::NONE.names().count(), 0);
    }

    /// Native bus zero can be auxiliary, and a second VST3 main bus stays main.
    #[test]
    fn native_roles_are_independent_of_slot_numbers() {
        let bus = |is_aux| BusInfo {
            is_aux,
            name: String::new(),
            channels: 2,
        };
        let mut layout = IoLayout {
            inputs: vec![bus(true)],
            outputs: vec![bus(true)],
            ..Default::default()
        };
        assert_eq!(
            (layout.main_input_channels(), layout.main_output_channels()),
            (0, 0)
        );
        assert_eq!(layout.aux_inputs(), layout.inputs);
        layout.inputs = vec![bus(false), bus(false), bus(true)];
        assert_eq!(layout.main_input_channels(), 2);
        assert_eq!(layout.aux_inputs(), &layout.inputs[2..]);
    }

    #[test]
    fn flags_compose() {
        let f = ParamFlags::STEPPED | ParamFlags::AUTOMATABLE;
        assert!(f.contains(ParamFlags::STEPPED));
        assert!(!f.contains(ParamFlags::BYPASS));
    }
}

/// Audio bus description reported by the plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusInfo {
    /// The plugin's own name for it: "Main", "Sidechain", "Key".
    pub name: String,
    pub channels: u16,
    /// Native role, independent of wiring. CLAP has at most one main port per
    /// direction, VST3 can declare multiple main buses before the auxiliaries.
    pub is_aux: bool,
}

/// One native input, indexed by its position in `IoLayout::note_inputs`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NoteInput {
    /// Stable native ID where provided. Events address the port by index.
    pub id: Option<u32>,
    /// Native channel count where declared.
    pub channels: Option<u16>,
    /// Empty for an event bus without a choice of dialects.
    pub supported: NoteDialects,
    pub preferred: NoteDialects,
    /// Whether this host can send notes to this port with its current routing policy.
    pub routable: bool,
}

impl NoteInput {
    /// A CLAP note can be identified by a later voice completion. MIDI note
    /// delivery and VST3 events require note-off bookkeeping instead.
    pub fn reports_note_end(&self) -> bool {
        self.routable && self.supported.contains(NoteDialects::CLAP)
    }
}

/// Total audio and event I/O layout reported by a plugin.
///
/// Discovered rather than declared: what a plugin reports before negotiation is
/// a wish, and the node's sockets have to match what it will actually accept.
/// Returned in one call for the same reason as
/// [`SubPluginMain::params`][crate::SubPluginMain::params] — there is no
/// per-bus getter anywhere.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IoLayout {
    /// Indices in both arrays are native bus numbers, including inactive buses.
    pub inputs: Vec<BusInfo>,
    pub outputs: Vec<BusInfo>,
    pub note_inputs: Vec<NoteInput>,
    pub emits_notes: bool,
}

impl IoLayout {
    /// Socket discovery follows declared inputs even when a particular dialect is unavailable.
    pub fn accepts_notes(&self) -> bool {
        !self.note_inputs.is_empty()
    }

    /// The first declared main bus is the one a width request can change.
    pub fn main_input_channels(&self) -> u16 {
        self.inputs
            .first()
            .filter(|bus| !bus.is_aux)
            .map_or(0, |bus| bus.channels)
    }

    pub fn main_output_channels(&self) -> u16 {
        self.outputs
            .first()
            .filter(|bus| !bus.is_aux)
            .map_or(0, |bus| bus.channels)
    }

    pub fn aux_inputs(&self) -> &[BusInfo] {
        &self.inputs[self.inputs.partition_point(|bus| !bus.is_aux)..]
    }
}
