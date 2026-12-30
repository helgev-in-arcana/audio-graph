//! Reading a parameter off audio.

use serde::{Deserialize, Serialize};

use crate::compile::{AudioCx, CompileError, ParamCx};
pub use crate::ir::Detect;
use crate::ir::Op;
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::{NodeUi, combo};
use crate::port::{Port, PortKey, PortType};

/// How loud what is wired into it is, as a parameter.
///
/// Every other node either carries audio or carries a value; this one turns
/// the first into the second, which is what a sidechain, a ducker, a level
/// meter and an auto-gain all need to be drawable at all. The alternative — a
/// compressor plugin with a hidden sidechain input — is exactly the invisible
/// route the canvas exists to replace.
///
/// The reading is per parameter row, because that is what a parameter is: the
/// value in force at a boundary. So the attack and release cannot be shorter
/// than one row, and at the default resolution of 32 that is two thirds of a
/// millisecond at 48 kHz. Fast enough for a compressor, not for a clipper.
///
/// There is no latency. The stage holding this runs after the one that made
/// the audio, and that stage covered the whole block, so the window read for a
/// row is that row's own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvelopeFollower {
    #[serde(rename = "detect")]
    pub detect: Detect,
    /// Seconds to rise. Zero follows the level exactly.
    #[serde(rename = "attack")]
    pub attack: f64,
    /// Seconds to fall. Zero follows the level exactly.
    #[serde(rename = "release")]
    pub release: f64,
}

impl Default for EnvelopeFollower {
    fn default() -> Self {
        // A compressor's ballpark: quick to catch a hit, slow to let go.
        EnvelopeFollower {
            detect: Detect::Peak,
            attack: 0.005,
            release: 0.100,
        }
    }
}

const ATTACK: std::ops::RangeInclusive<f64> = 0.0..=1.0;
const RELEASE: std::ops::RangeInclusive<f64> = 0.0..=4.0;

crate::nodes::persistence::impl_codec!(
    EnvelopeFollower,
    |node: &EnvelopeFollower| {
        super::persistence::bounded("attack (s)", node.attack, ATTACK)?;
        super::persistence::bounded("release (s)", node.release, RELEASE)
    },
    |node: &mut EnvelopeFollower| {
        node.attack = super::persistence::clamp(node.attack, ATTACK);
        node.release = super::persistence::clamp(node.release, RELEASE);
    },
);

impl EnvelopeFollower {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0x1a66f39bb42f41f9a56ee2dcb49f9515);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for EnvelopeFollower {
    fn title(&self) -> String {
        match self.detect {
            Detect::Peak => "Envelope (peak)".into(),
            Detect::Rms => "Envelope (RMS)".into(),
        }
    }

    fn input_ports(&self) -> Vec<Port> {
        vec![Port::new(PortKey::Fixed(0), "in", PortType::STEREO)]
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![Port::param(PortKey::Fixed(0), "level")]
    }

    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        let out = cx.alloc()?;
        // The buffer is not known yet: the audio half hands them out and runs
        // after this one. What is booked here is a hole and which socket
        // fills it, the same arrangement the note half uses for its lanes.
        match cx.audio_source_of(0) {
            Some(socket) => {
                let state = cx.latch()?;
                cx.emit_follow(
                    Op::Follow {
                        out,
                        // Patched by `resolve_follows` once the audio half has
                        // said which buffer leaves that socket.
                        buf: 0,
                        state,
                        detect: self.detect,
                        attack: self.attack.max(0.0),
                        release: self.release.max(0.0),
                    },
                    socket,
                );
            }
            // Nothing wired: silence is as loud as nothing.
            None => cx.emit(Op::Const { out, value: 0.0 }),
        }
        cx.bind_output(0, out);
        Ok(())
    }

    fn compile_audio(&self, _cx: &mut AudioCx) -> Result<(), CompileError> {
        // Deliberately nothing. Not emitting a read is also how the buffer
        // stays alive: the pool frees one when every reader it counted has
        // taken it, and this node was counted. The parameter op reads it in a
        // later stage, by which time anything that did consume it would have
        // let it be handed out again.
        Ok(())
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, cx: &mut NodeUi<'_>) -> bool {
        let mut changed = combo(
            ui,
            "reads",
            &mut self.detect,
            &[Detect::Peak, Detect::Rms],
            |detect| match detect {
                Detect::Peak => "peak",
                Detect::Rms => "RMS",
            },
        );
        for (label, value, range) in [
            ("attack (s)", &mut self.attack, ATTACK),
            ("release (s)", &mut self.release, RELEASE),
        ] {
            ui.horizontal(|ui| {
                ui.label(label);
                changed |= ui
                    .add(super::widgets::bounded_drag(value, range).speed(0.005))
                    .changed();
            });
        }
        // What the reading cannot go faster than, and why.
        ui.weak(format!(
            "moves at most once every {:.2} ms (one parameter row)",
            cx.resolution as f64 / cx.sample_rate.max(1.0) * 1000.0
        ));
        changed
    }
}

#[cfg(feature = "ui")]
impl EnvelopeFollower {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, EnvelopeFollower)> {
        vec![("Envelope Follower", EnvelopeFollower::default())]
    }
}
