use serde::{Deserialize, Serialize};

use crate::compile::{AudioCx, CompileError, ParamCx};
use crate::ir::{AudioOp, Buf, MixIn};
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::{NodeUi, decimals, fallback};
use crate::port::{Port, PortKey, PortType, RowId, next_row};

/// Convert a decibel value to a linear amplitude multiplier.
///
/// -100 dB or below evaluates to 0.0 (silence / mute).
/// For values above -100 dB, this evaluates to 10^(db / 20).
#[inline]
pub fn db_to_linear(db: f64) -> f64 {
    if db <= -100.0 {
        0.0
    } else {
        10.0_f64.powf(db / 20.0)
    }
}

/// Convert a linear amplitude multiplier to decibels.
#[inline]
pub fn linear_to_db(linear: f64) -> f64 {
    if linear <= 0.0 {
        -100.0
    } else {
        (20.0 * linear.log10()).max(-100.0)
    }
}

/// Sums multiple audio inputs of matching channel width, applying per-input gain in decibels.
///
/// The only way two audio sources reach one destination. An input takes one
/// link everywhere in this graph, so mixing is a node rather than a rule — and
/// being a node is what lets the compiler see the merge and line the paths up.
///
/// Each input pair is an audio signal socket and a parameter gain socket beside
/// it. If a gain socket is unconnected, its configured scalar gain is used, the
/// same rule `Math`'s `b` follows.
///
/// The gains are integrated here rather than in a node of their own because a
/// mix with one input *is* a gain, and the audio half needed a multiply anyway:
/// a feedback delay whose loop gain is 0 dB never decays, and `Math` is the
/// parameter half's multiply and cannot touch a buffer. Two nodes that share
/// every line of their implementation are one node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mix {
    #[serde(rename = "channels")]
    pub channels: u16,
    #[serde(rename = "rows")]
    pub rows: Vec<MixRow>,
    #[serde(rename = "next_row_id")]
    pub next_row_id: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MixRow {
    #[serde(rename = "id")]
    pub id: RowId,
    #[serde(rename = "gain")]
    pub gain: f64,
}

crate::nodes::persistence::impl_codec!(Mix, |node: &Mix| {
    super::persistence::audio_channels(node.channels)?;
    super::persistence::row_count(node.rows.len(), 1, Mix::ROW_LIMIT)?;
    for row in &node.rows {
        if !row.gain.is_finite() || !(db_to_linear(row.gain) as f32).is_finite() {
            return Err("mix gain must have a finite audio amplitude".into());
        }
    }
    crate::nodes::persistence::validate_row_ids(
        node.next_row_id,
        node.rows.iter().map(|row| row.id),
    )
});

impl Mix {
    const ROW_LIMIT: usize = crate::port::MAX_PORTS_PER_DIRECTION / 2;

    pub fn new(channels: u16, gains: impl IntoIterator<Item = f64>) -> Self {
        let rows: Vec<_> = gains
            .into_iter()
            .enumerate()
            .map(|(id, gain)| MixRow {
                id: RowId(u32::try_from(id).expect("row identities exhausted")),
                gain,
            })
            .collect();
        Self {
            channels,
            next_row_id: u32::try_from(rows.len()).expect("row identities exhausted"),
            rows,
        }
    }
}

impl Mix {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0x2e4f8d6744a746778f65457680db8bc7);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for Mix {
    fn title(&self) -> String {
        "Mix".into()
    }

    /// Each input next to its own gain, rather than all the signals followed by
    /// all the gains: they are one row of one control on screen, and a socket
    /// list that does not read that way makes the user count.
    fn input_ports(&self) -> Vec<Port> {
        (0..self.rows.len())
            .flat_map(|i| {
                let signal = Port::new(
                    PortKey::row(self.rows[i].id, 0),
                    format!("in {}", i + 1),
                    PortType::Audio {
                        channels: self.channels,
                    },
                );
                // The signal socket carries the pair's remove button, greyed on
                // the last input: a mix of none is not a mix, and a mix of one
                // is a gain, which is a thing people want.
                #[cfg(feature = "ui")]
                let signal = signal.removable(self.rows.len() > 1);
                [
                    signal,
                    Port::param(PortKey::row(self.rows[i].id, 1), format!("gain {}", i + 1)),
                ]
            })
            .collect()
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![Port::new(
            PortKey::Fixed(0),
            "out",
            PortType::Audio {
                channels: self.channels,
            },
        )]
    }

    // A mix's gains are params, so the param half is where their lanes are
    // booked; the scaling itself is the audio half's.
    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        for i in 0..self.rows.len() {
            // Gain for input `i` corresponds to the parameter port at index `2 * i + 1`.
            let port = (2 * i + 1) as u8;
            if let Some(reg) = cx.input(port) {
                cx.drive_audio(port, reg)?;
            }
        }
        Ok(())
    }

    fn compile_audio(&self, cx: &mut AudioCx) -> Result<(), CompileError> {
        // The merge point: every branch waits for the latest one or they
        // phase-cancel.
        let arrive = cx
            .sources()
            .iter()
            .filter_map(|s| s.map(|(_, late)| late))
            .max()
            .unwrap_or(0);
        let wired: Vec<(usize, Buf, u32)> = cx
            .sources()
            .iter()
            .enumerate()
            .filter_map(|(port, s)| s.map(|(buf, late)| (port, buf, late)))
            .collect();

        let mut inputs = Vec::new();
        for (port, buf, late) in wired {
            // Compensated at the width it arrived in: the ring is narrower,
            // and the delay is the same either side of a conversion.
            if arrive > late {
                cx.compensate(buf, arrive - late)?;
            }
            // The sum runs across the mix's own width, so a narrower input has
            // to be widened before it is read.
            let Some((buf, _)) = cx.source_at_socket_width(port)? else {
                continue;
            };
            inputs.push(MixIn {
                buf,
                // Associate each audio buffer with its corresponding gain lane.
                lane: cx.lane((2 * port + 1) as u8),
                gain: self
                    .rows
                    .get(port)
                    .map(|row| db_to_linear(row.gain))
                    .unwrap_or(1.0),
            });
        }
        for input in &inputs {
            cx.consume(input.buf);
        }
        // The first input may be reused as the destination — that is what
        // makes the mix an accumulate rather than a copy — but the rest may
        // not, or the sum would be built out of a buffer already written over.
        let avoid: Vec<Buf> = inputs.iter().skip(1).map(|i| i.buf).collect();
        let out = cx.alloc_avoiding(self.channels, cx.readers(), &avoid)?;
        cx.emit(AudioOp::Mix { out, inputs });
        cx.produce(0, out, arrive);
        Ok(())
    }

    /// The gain for input `i` sits on the row of its own socket, which is the
    /// odd port of each pair. The even one — the signal — has nothing to set:
    /// what it carries is whatever is wired to it.
    #[cfg(feature = "ui")]
    fn input_control(
        &mut self,
        ui: &mut egui::Ui,
        port: u8,
        connected: bool,
        cx: &mut NodeUi<'_>,
    ) -> bool {
        if port.is_multiple_of(2) {
            return false;
        }
        let Some(row) = self.rows.get_mut(port as usize / 2) else {
            return false;
        };
        fallback(ui, connected, cx.input(port), &mut row.gain, |ui, gain| {
            ui.add(
                egui::DragValue::new(gain)
                    .speed(0.1)
                    .range(-100.0..=20.0)
                    // The range is for dragging. A wired gain is applied
                    // unclamped, so that is how it is shown.
                    .clamp_existing_to_range(false)
                    .fixed_decimals(decimals::DB)
                    .suffix(" dB"),
            )
            .changed()
        })
    }

    /// Eight is the ceiling: past that a mix is a wall of sockets, and a second
    /// Mix reads better than a taller one.
    #[cfg(feature = "ui")]
    fn add_input_label(&self) -> Option<&'static str> {
        (self.rows.len() < 8).then_some("another input")
    }

    fn add_input(&mut self) {
        if self.rows.len() >= Self::ROW_LIMIT {
            return;
        }
        if let Some(id) = next_row(&mut self.next_row_id) {
            self.rows.push(MixRow { id, gain: 0.0 });
        }
    }

    /// One input is two sockets, and they go together: a signal with no gain
    /// beside it would leave every later gain a socket out of step.
    fn remove_input(&mut self, port: u8) -> u8 {
        let index = port as usize / 2;
        if self.rows.len() <= 1 || index >= self.rows.len() {
            return 0;
        }
        self.rows.remove(index);
        2
    }
}

#[cfg(feature = "ui")]
impl Mix {
    /// One entry, called what it is.
    ///
    /// There was a second, "Gain", which was this node starting with one input
    /// — true to how the node works, and no help at all: picking Gain and
    /// watching a node called Mix appear reads as the menu having handed over
    /// the wrong thing. Taking an input off a Mix is how you get a gain, and the
    /// node says so on the row where it happens.
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, Mix)> {
        vec![("Mix", Mix::new(2, [0.0, 0.0]))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decibel_conversion_round_trips() {
        assert_eq!(db_to_linear(0.0), 1.0);
        assert_eq!(linear_to_db(1.0), 0.0);

        assert_eq!(db_to_linear(-100.0), 0.0);
        assert_eq!(db_to_linear(-120.0), 0.0);
        assert_eq!(linear_to_db(0.0), -100.0);

        let lin_6db = db_to_linear(6.0);
        assert!((lin_6db - 1.9952623149688795).abs() < 1e-10);
        assert!((linear_to_db(lin_6db) - 6.0).abs() < 1e-10);

        let lin_neg6db = db_to_linear(-6.0);
        assert!((lin_neg6db - 0.5011872336272722).abs() < 1e-10);
        assert!((linear_to_db(lin_neg6db) - -6.0).abs() < 1e-10);
    }
}
