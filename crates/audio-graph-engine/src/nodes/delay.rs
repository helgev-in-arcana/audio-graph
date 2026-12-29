//! Delay line read and write nodes.
//!
//! Delay lines are split into write and read endpoints paired by a shared line ID
//! rather than a direct graph edge, avoiding cycles in the topological sort
//! while supporting feedback topologies.

use serde::{Deserialize, Serialize};

use crate::DelayLineId;
use crate::compile::{AudioCx, CompileError, DeclareCx, ParamCx};
use crate::ir::{AudioOp, Op};
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::{NodeUi, decimals, fallback, line_control};
use crate::port::{Port, PortKey, PortType};

/// The write endpoint of a delay line.
///
/// Receives an input signal and writes it to the designated delay buffer.
/// It has no graph output ports, breaking feedback cycles during compilation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelayWrite {
    #[serde(rename = "line")]
    pub line: DelayLineId,
    #[serde(rename = "ty")]
    pub ty: PortType,
}

/// The read endpoint of a delay line.
///
/// Reads from the designated delay buffer at a specified delay time. Multiple
/// read nodes can reference the same line for multi-tap delays.
///
/// `time` is in seconds. Audio reads reserve the current chunk and two
/// interpolation samples. Parameter reads see the value written by a previous row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelayRead {
    #[serde(rename = "line")]
    pub line: DelayLineId,
    #[serde(rename = "ty")]
    pub ty: PortType,
    /// Requested ring duration in seconds. Readers on the same line share the largest request.
    ///
    /// A ring buffer is allocated during activation because allocating on the audio
    /// thread is forbidden. Therefore, `max_time` cannot be automatable, as changing
    /// it on the fly would require reallocating the buffer.
    ///
    /// Delay lines start with zero accumulated latency because a line is a cut,
    /// not an edge.
    #[serde(rename = "max_time")]
    pub max_time: f64,
    #[serde(rename = "time")]
    pub time: f64,
}

fn validate_delay_type(ty: PortType) -> Result<(), String> {
    match ty {
        PortType::Param => Ok(()),
        PortType::Audio { channels } => super::persistence::audio_channels(channels),
        PortType::Note => Err("note delay lines are unsupported".into()),
    }
}

crate::nodes::persistence::impl_codec!(DelayWrite, |node: &DelayWrite| {
    validate_delay_type(node.ty)
});

impl DelayWrite {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0xcf14e52935a04460b5a2a5d074076090);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for DelayWrite {
    fn is_sink(&self) -> bool {
        true
    }

    fn title(&self) -> String {
        "Delay write".into()
    }

    #[cfg(feature = "ui")]
    fn ui_title(&self, cx: &NodeUi<'_>) -> String {
        format!("Delay {} write", cx.line_label(self.line))
    }

    fn input_ports(&self) -> Vec<Port> {
        vec![Port::new(PortKey::Fixed(0), "in", self.ty)]
    }

    fn output_ports(&self) -> Vec<Port> {
        Vec::new()
    }

    fn declare(&self, cx: &mut DeclareCx) -> Result<(), CompileError> {
        cx.declare_line(self.line, self.ty, true)
    }

    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        if matches!(self.ty, PortType::Audio { .. }) {
            return Ok(());
        }
        let line = cx.line_index(self.line);
        let a = cx.input_or_zero(0)?;
        cx.emit_deferred(Op::DelayWrite { line, a });
        Ok(())
    }

    fn compile_audio(&self, cx: &mut AudioCx) -> Result<(), CompileError> {
        if !matches!(self.ty, PortType::Audio { .. }) {
            return Ok(());
        }
        let line = cx.audio_line(self.line)?;
        if let Some((buf, _)) = cx.source_at_socket_width(0)? {
            // Held rather than consumed: the write runs at the end of the
            // stage, so the buffer is not free until then.
            cx.consume_later(buf);
            cx.emit_deferred(AudioOp::DelayWrite { line, a: buf });
        } else {
            // All taps must see the same head, advancing once per chunk.
            cx.emit_deferred(AudioOp::DelaySilence { line });
        }
        Ok(())
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, cx: &mut NodeUi<'_>) -> bool {
        line_control(ui, cx, &mut self.line, self.ty, true)
    }
}

#[cfg(feature = "ui")]
impl DelayWrite {
    /// Delay write nodes are instantiated together with their read counterparts.
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, DelayWrite)> {
        Vec::new()
    }
}

const MAX_TIME: std::ops::RangeInclusive<f64> = 0.01..=2.0;

crate::nodes::persistence::impl_codec!(
    DelayRead,
    |node: &DelayRead| {
        validate_delay_type(node.ty)?;
        super::persistence::bounded("maximum delay (s)", node.max_time, MAX_TIME)?;
        if !(node.time > 0.0 && node.time <= node.max_time) {
            return Err(format!(
                "delay {} s must be positive and at most {} s",
                node.time, node.max_time
            ));
        }
        Ok(())
    },
    DelayRead::limit_times
);

impl DelayRead {
    fn limit_times(&mut self) {
        self.max_time = super::persistence::clamp(self.max_time, MAX_TIME);
        self.time = self.time.min(self.max_time);
    }

    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0x78c62cf77c4d4a84bbae8d46bdd0778d);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for DelayRead {
    fn title(&self) -> String {
        "Delay read".into()
    }

    #[cfg(feature = "ui")]
    fn ui_title(&self, cx: &NodeUi<'_>) -> String {
        format!("Delay {} read", cx.line_label(self.line))
    }

    /// The single input port controls the delay time via a parameter signal.
    fn input_ports(&self) -> Vec<Port> {
        vec![Port::param(PortKey::Fixed(0), "time")]
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![Port::new(PortKey::Fixed(0), "out", self.ty)]
    }

    fn declare(&self, cx: &mut DeclareCx) -> Result<(), CompileError> {
        cx.declare_line(self.line, self.ty, false)
    }

    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        let line = cx.line_index(self.line);
        let time_reg = cx.input(0);
        if matches!(self.ty, PortType::Audio { .. }) {
            // Where the read pointer stood, carried across a swap. Only the
            // param half hands latches out; see `AudioOp::DelayRead::state`.
            cx.latch()?;
            // For audio lines, route the dynamic delay time parameter register
            // to drive the audio processing lane.
            if let Some(reg) = time_reg {
                cx.drive_audio(0, reg)?;
            }
            return Ok(());
        }
        cx.want_ring(line, self.max_time);
        let out = cx.alloc()?;
        cx.emit(Op::DelayRead {
            out,
            line,
            // A negative time would read the future.
            time: self.time.max(0.0),
            time_reg,
        });
        cx.bind_output(0, out);
        Ok(())
    }

    fn compile_audio(&self, cx: &mut AudioCx) -> Result<(), CompileError> {
        let PortType::Audio { channels } = self.ty else {
            return Ok(());
        };
        let line = cx.audio_line(self.line)?;
        cx.want_ring(line, self.max_time);
        let state = cx
            .latch_of()
            .expect("the param half books every audio read a latch");
        let out = cx.alloc(channels, cx.readers())?;
        cx.emit(AudioOp::DelayRead {
            out,
            line,
            state,
            lane: cx.lane(0),
            time: self.time.max(0.0),
            max_time: self.max_time.max(0.0),
        });
        // Delay line outputs start with zero accumulated latency.
        cx.produce(0, out, 0);
        Ok(())
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, cx: &mut NodeUi<'_>) -> bool {
        let mut changed = line_control(ui, cx, &mut self.line, self.ty, false);
        let floor = self.floor(cx);
        ui.horizontal(|ui| {
            ui.label("max (s)");
            changed |= self.max_time_control(ui);
        });
        if matches!(self.ty, PortType::Audio { .. }) {
            ui.weak(format!("at least {:.1} ms (one sub-block)", floor * 1000.0));
        }
        changed
    }

    /// The delay time, on the row of the socket that sweeps it.
    #[cfg(feature = "ui")]
    fn input_control(
        &mut self,
        ui: &mut egui::Ui,
        port: u8,
        connected: bool,
        cx: &mut NodeUi<'_>,
    ) -> bool {
        if port != 0 {
            return false;
        }
        let floor = self.floor(cx).min(self.max_time);
        fallback(ui, connected, cx.input(port), &mut self.time, |ui, time| {
            ui.add(
                super::widgets::bounded_drag(time, floor..=self.max_time)
                    .speed(0.001)
                    .fixed_decimals(decimals::SECONDS)
                    .suffix(" s"),
            )
            .on_hover_text("wire this socket to sweep it — the pitch moves with it")
            .changed()
        })
    }
}

#[cfg(feature = "ui")]
impl DelayRead {
    fn max_time_control(&mut self, ui: &mut egui::Ui) -> bool {
        // A prefix such as "0" in "0.5" must not shorten the manual delay.
        let mut maximum = self.max_time;
        let field = ui
            .add(
                super::widgets::bounded_drag(&mut maximum, MAX_TIME)
                    .speed(0.01)
                    .update_while_editing(false),
            )
            .on_hover_text("Lowering the maximum also shortens a longer manual delay");
        // egui reports lost focus for two frames. After Escape, DragValue can
        // still submit the cancelled text on the second frame.
        let cancelled = ui
            .data_mut(|data| data.remove_temp::<bool>(field.id))
            .is_some();
        if field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            ui.data_mut(|data| data.insert_temp(field.id, true));
            return false;
        }
        if cancelled || self.max_time == maximum {
            return false;
        }
        self.max_time = maximum;
        let time = self.time;
        self.limit_times();
        if self.time != time {
            ui.weak(format!("time → {} s", self.time));
        }
        true
    }

    /// The shortest time this read can be set to, in seconds: one sub-block
    /// for audio, which is one chunk of the loop it closes, and one parameter
    /// row for a value.
    fn floor(&self, cx: &NodeUi<'_>) -> f64 {
        let samples = match self.ty {
            PortType::Audio { .. } => cx.quantum,
            _ => cx.resolution,
        };
        f64::from(samples) / cx.sample_rate.max(1.0)
    }

    /// See [`DelayWrite::catalogue_defaults`].
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, DelayRead)> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reducing a line's capacity updates its manual time in the same edit.
    #[test]
    fn smaller_maximum_only_shortens_times_beyond_it() {
        let mut delay = DelayRead {
            line: crate::DelayLineId::new(),
            ty: PortType::STEREO,
            max_time: 0.5,
            time: 1.5,
        };
        delay.limit_times();
        assert_eq!(delay.time, 0.5);
        delay.max_time = 2.0;
        delay.limit_times();
        assert_eq!(delay.time, 0.5);
    }
}
