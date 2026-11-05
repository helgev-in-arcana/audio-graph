use serde::{Deserialize, Serialize};

use crate::compile::{CompileError, ParamCx};
use crate::ir::Op;
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::{NodeUi, combo, key_control};
use crate::port::{Port, PortKey, PortType, RowId, next_row};

/// How many destinations one key switch may have.
///
/// The same reasoning as a `Mix`'s eight inputs: past this it is a wall of
/// sockets, and a second key switch reads better than a taller one.
#[cfg(feature = "ui")]
const MAX_WAYS: usize = 8;

/// What a key switch does with the keys it watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeySwitchMode {
    /// Each output speaks while its own key is held. Several at once is allowed
    /// and is how a layer is added by holding a key down.
    #[serde(rename = "Hold")]
    Hold,
    /// The last key struck leaves its output open and shuts the others. A bank
    /// of switches, latching.
    #[serde(rename = "Select")]
    Select,
    /// One key — the first output's — moving the stream on to the next output
    /// each time it is struck, and round to the first again at the end. For when
    /// there is no room on the keyboard for a key per way.
    #[serde(rename = "Toggle")]
    Toggle,
}

impl KeySwitchMode {
    pub const ALL: [KeySwitchMode; 3] = [
        KeySwitchMode::Hold,
        KeySwitchMode::Select,
        KeySwitchMode::Toggle,
    ];

    pub fn label(self) -> &'static str {
        match self {
            KeySwitchMode::Hold => "Hold",
            KeySwitchMode::Select => "Select",
            KeySwitchMode::Toggle => "Toggle",
        }
    }
}

/// Routes MIDI note streams to different destinations by key switch: keys
/// played to steer the rest, rather than to sound.
///
/// One output per destination, each with the key that opens it on its own row,
/// because a key belongs to the output it steers — a list of keys somewhere
/// else on the node is a thing to match up by counting.
///
/// The three modes are the three ways players use one. `Hold` is momentary: the
/// layer speaks while the key is down, which is what a foot-switch does with
/// hands instead. `Select` is a latching bank. `Toggle` is the one-key version
/// of `Select`.
///
/// Where a `Select` or a `Toggle` stands survives a recompile, so editing an
/// unrelated node does not quietly move the routing back.
///
/// Supports momentary (`Hold`), latching (`Select`), and sequential (`Toggle`) modes.
/// The switching keys are taken out of the stream by default (`mute_keys`),
/// because a key played to steer is not a key played to sound and a sampler
/// handed one will answer with whatever is mapped there. Clearing it puts them
/// back, for the patch where a key both selects a layer and plays it.
///
/// Both halves of a muted key go, note-on and note-off alike. There is no
/// sounding voice waiting for the release, so dropping it hangs nothing — that
/// is the difference between this and a shut gate, which must let releases
/// through.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeySwitch {
    #[serde(rename = "mode")]
    pub mode: KeySwitchMode,
    #[serde(rename = "rows")]
    pub rows: Vec<KeyRow>,
    #[serde(rename = "mute_keys")]
    pub mute_keys: bool,
    #[serde(rename = "next_row_id")]
    pub next_row_id: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyRow {
    #[serde(rename = "id")]
    pub id: RowId,
    #[serde(rename = "key")]
    pub key: u8,
}

crate::nodes::persistence::impl_codec!(KeySwitch, |node: &KeySwitch| {
    super::persistence::row_count(node.rows.len(), 0, crate::compile::MAX_GATED_OUTPUTS)?;
    super::persistence::midi_values("key", node.rows.iter().map(|row| row.key), 127)?;
    crate::nodes::persistence::validate_row_ids(
        node.next_row_id,
        node.rows.iter().map(|row| row.id),
    )
});

impl KeySwitch {
    pub fn new(mode: KeySwitchMode, keys: impl IntoIterator<Item = u8>, mute_keys: bool) -> Self {
        let rows: Vec<_> = keys
            .into_iter()
            .enumerate()
            .map(|(id, key)| KeyRow {
                id: RowId(u32::try_from(id).expect("row identities exhausted")),
                key,
            })
            .collect();
        Self {
            mode,
            next_row_id: u32::try_from(rows.len()).expect("row identities exhausted"),
            rows,
            mute_keys,
        }
    }
}

impl KeySwitch {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0x51b9554b4d1a49dead0e0c138a67fbad);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for KeySwitch {
    fn title(&self) -> String {
        "Key MIDI Route".into()
    }

    fn input_ports(&self) -> Vec<Port> {
        vec![Port::new(PortKey::Fixed(0), "notes", PortType::Note)]
    }

    fn output_ports(&self) -> Vec<Port> {
        (0..self.rows.len())
            .map(|i| {
                let port = Port::new(
                    PortKey::row(self.rows[i].id, 0),
                    format!("out {}", i + 1),
                    PortType::Note,
                );
                // The last way keeps its button greyed rather than losing it:
                // a switch with nowhere to send anything is not a switch.
                #[cfg(feature = "ui")]
                let port = port.removable(self.rows.len() > 1);
                port
            })
            .collect()
    }

    /// Every output carries the same stream; which of them are open is the whole
    /// of what this node decides.
    fn note_passthrough(&self, port: u8) -> Option<u8> {
        (usize::from(port) < self.rows.len()).then_some(0)
    }

    /// Every output is gated; which are open is what this node decides.
    fn note_gated(&self, port: u8) -> bool {
        usize::from(port) < self.rows.len()
    }

    /// The keys this switch answers to, swallowed on the way out unless the user
    /// asked for them. Keys past 127 cannot be set from the UI and would not fit
    /// the mask, so they are simply not counted.
    fn note_mute(&self, port: u8) -> u128 {
        if !self.mute_keys || usize::from(port) >= self.rows.len() {
            return 0;
        }
        self.rows
            .iter()
            .filter(|row| row.key < 128)
            .fold(0u128, |mask, row| mask | (1u128 << row.key))
    }

    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        // A switch answers to the stream wired into it. Nothing wired means no
        // keys to watch, so it rests where it is rather than following a
        // keyboard it is not connected to.
        let Some(buf) = cx.note_source_of(0) else {
            return Ok(());
        };
        match self.mode {
            KeySwitchMode::Hold => {
                for (port, row) in self.rows.iter().enumerate() {
                    let key = row.key;
                    let held = cx.alloc()?;
                    cx.emit(Op::KeyHeld {
                        out: held,
                        buf,
                        key,
                    });
                    cx.bind_note_gate(port as u8, held)?;
                }
                Ok(())
            }
            KeySwitchMode::Select | KeySwitchMode::Toggle => {
                if self.rows.is_empty() {
                    return Ok(());
                }
                // One latch holding which way is chosen, which is what makes
                // the ways exclusive — and what survives a program swap.
                let state = cx.latch()?;
                match self.mode {
                    KeySwitchMode::Toggle => cx.emit(Op::KeyStep {
                        state,
                        buf,
                        key: self.rows[0].key,
                        count: self.rows.len() as u16,
                    }),
                    _ => {
                        for (port, row) in self.rows.iter().enumerate() {
                            let key = row.key;
                            cx.emit(Op::KeyLatch {
                                state,
                                buf,
                                key,
                                value: port as f64,
                            });
                        }
                    }
                }
                for port in 0..self.rows.len() {
                    let chosen = cx.alloc()?;
                    cx.emit(Op::LatchIs {
                        out: chosen,
                        state,
                        value: port as f64,
                        // Untouched, the first way is the open one, so notes
                        // go where they were plugged in until a key says
                        // otherwise.
                        initial: 0.0,
                    });
                    cx.bind_note_gate(port as u8, chosen)?;
                }
                Ok(())
            }
        }
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, _cx: &mut NodeUi<'_>) -> bool {
        let mut changed = combo(
            ui,
            "mode",
            &mut self.mode,
            &KeySwitchMode::ALL,
            KeySwitchMode::label,
        );
        // "switching keys" rather than "switch keys": the second reads as the
        // keys belonging to a mute switch, which is a thing that exists. The box
        // is checked in the ordinary case because the node is doing something —
        // taking events out of the stream — and a filter nobody asked for
        // should be visible in the node rather than implied by an empty box.
        changed |= ui
            .checkbox(&mut self.mute_keys, "mute switching keys")
            .on_hover_text(
                "The keys steer either way. Muted they stop here; unmuted they also go on                  downstream and sound.",
            )
            .changed();
        changed
    }

    /// The key that opens this output, on the output's own row.
    ///
    /// In `Toggle` only the first row's key does anything — one key is the
    /// point of that mode — so the rest are drawn greyed rather than hidden,
    /// which would make switching modes look like it lost them.
    #[cfg(feature = "ui")]
    fn output_control(&mut self, ui: &mut egui::Ui, port: u8, _cx: &mut NodeUi<'_>) -> bool {
        let toggling = self.mode == KeySwitchMode::Toggle;
        let Some(row) = self.rows.get_mut(usize::from(port)) else {
            return false;
        };
        let live = !toggling || port == 0;
        let out = ui.add_enabled_ui(live, |ui| key_control(ui, "", &mut row.key));
        if !live {
            out.response
                .on_hover_text("Toggle moves on from one key — the first output's");
        }
        out.inner
    }

    #[cfg(feature = "ui")]
    fn add_output_label(&self) -> Option<&'static str> {
        (self.rows.len() < MAX_WAYS).then_some("another destination")
    }

    fn add_output(&mut self) {
        // A semitone up from the last one: a bank of key switches is a run of
        // adjacent keys far more often than it is not.
        if self.rows.len() >= crate::compile::MAX_GATED_OUTPUTS {
            return;
        }
        let key = self
            .rows
            .last()
            .map_or(24, |row| row.key.saturating_add(1).min(127));
        if let Some(id) = next_row(&mut self.next_row_id) {
            self.rows.push(KeyRow { id, key });
        }
    }

    fn remove_output(&mut self, port: u8) -> u8 {
        let index = usize::from(port);
        if self.rows.len() <= 1 || index >= self.rows.len() {
            return 0;
        }
        self.rows.remove(index);
        1
    }
}

#[cfg(feature = "ui")]
impl KeySwitch {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, KeySwitch)> {
        vec![(
            "Key MIDI Route",
            KeySwitch::new(KeySwitchMode::Select, [24, 25], true),
        )]
    }
}
