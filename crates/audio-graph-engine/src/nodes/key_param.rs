use serde::{Deserialize, Serialize};

use crate::compile::{CompileError, ParamCx};
use crate::engine::ParamEvalContext;
use crate::ir::{Op, Operand, ParamBindings, ParamKernel};
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::{NodeUi, combo, decimals, fallback, key_control};
use crate::port::{Port, PortKey, PortType, RowId, next_row};

/// How many values one key parameter may choose between. A `Mix`'s ceiling, for
/// a `Mix`'s reason: past it the node is a wall of sockets.
#[cfg(feature = "ui")]
const MAX_VALUES: usize = 8;

/// How a key-switched parameter reads its keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyParamMode {
    /// The last key struck picks its own value. A bank of switches.
    #[serde(rename = "Select")]
    Select,
    /// One key — the first value's — moving on to the next value each time it
    /// is struck, and round to the first again at the end. With two values that
    /// is a plain toggle, and it costs one key instead of two.
    #[serde(rename = "Toggle")]
    Toggle,
}

impl KeyParamMode {
    pub const ALL: [KeyParamMode; 2] = [KeyParamMode::Select, KeyParamMode::Toggle];

    pub fn label(self) -> &'static str {
        match self {
            KeyParamMode::Select => "Select",
            KeyParamMode::Toggle => "Toggle",
        }
    }
}

/// A parameter set from the keyboard: keys played to choose a value rather than
/// to sound.
///
/// The same gesture [`KeySwitch`][crate::KeySwitch] uses for routing, pointed at
/// a value instead — which is what a player wants when the thing to change is a
/// sub-plugin's parameter rather than which sub-plugin hears the notes.
///
/// Each value has a socket of its own, the way a [`Switch`][crate::Switch]'s two
/// do, so a key can pick between two *signals* as easily as between two numbers;
/// the number on the row is what is used while that socket is empty. The key
/// that chooses it sits on the same row, because a key belongs to the value it
/// picks and a list of keys elsewhere on the node is a thing to match up by
/// counting.
///
/// The notes port is what the keys are read from. Nothing wired means no keys
/// are read at all and the output stays on its first value — the same rule the
/// gates follow, and it makes an unwired node predictable rather than secretly
/// live.
///
/// Which value is chosen survives a recompile but not a reload: the first
/// value is what the node reads until a key is struck, which is the honest
/// answer for a control the DAW knows nothing about.
///
/// The notes come back out of a port of their own, so one keyboard both picks
/// the value and plays. The picking keys are taken out of that stream by
/// default (`mute_keys`), note-on and note-off alike.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyParam {
    #[serde(rename = "mode")]
    pub mode: KeyParamMode,
    #[serde(rename = "rows")]
    pub rows: Vec<ValueRow>,
    #[serde(rename = "mute_keys")]
    pub mute_keys: bool,
    #[serde(rename = "next_row_id")]
    pub next_row_id: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueRow {
    #[serde(rename = "id")]
    pub id: RowId,
    #[serde(rename = "key")]
    pub key: u8,
    #[serde(rename = "value")]
    pub value: f64,
}

crate::nodes::persistence::impl_codec!(KeyParam, |node: &KeyParam| {
    super::persistence::row_count(node.rows.len(), 0, KeyParam::ROW_LIMIT)?;
    super::persistence::midi_values("key", node.rows.iter().map(|row| row.key), 127)?;
    super::persistence::finite(node.rows.iter().map(|row| row.value))?;
    crate::nodes::persistence::validate_row_ids(
        node.next_row_id,
        node.rows.iter().map(|row| row.id),
    )
});

impl KeyParam {
    const ROW_LIMIT: usize = crate::port::MAX_PORTS_PER_DIRECTION - 1;

    pub fn new(
        mode: KeyParamMode,
        values: impl IntoIterator<Item = (u8, f64)>,
        mute_keys: bool,
    ) -> Self {
        let rows: Vec<_> = values
            .into_iter()
            .enumerate()
            .map(|(id, (key, value))| ValueRow {
                id: RowId(u32::try_from(id).expect("row identities exhausted")),
                key,
                value,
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

/// The output socket the note stream leaves by; the parameter is output 0.
const NOTES_OUT: u8 = 1;

impl KeyParam {
    /// The value sockets sit after the notes port.
    fn value_port(index: usize) -> u8 {
        (index + 1) as u8
    }
}

#[derive(Debug)]
struct KeyParamKernel {
    mode: KeyParamMode,
    keys: Box<[u8]>,
}

impl ParamKernel for KeyParamKernel {
    fn eval(&self, cx: &mut ParamEvalContext<'_>) {
        let notes = cx.notes.as_ref().expect("KeyParam has a note input");
        let latch = cx.latch.as_deref_mut().expect("KeyParam has a latch");
        match self.mode {
            KeyParamMode::Select => {
                if let Some(index) = self.keys.iter().rposition(|&key| notes.struck(key)) {
                    *latch = index as f64;
                }
            }
            KeyParamMode::Toggle => {
                if notes.struck(self.keys[0]) {
                    let at = if latch.is_nan() { 0.0 } else { *latch };
                    *latch = (at + 1.0).rem_euclid(self.keys.len() as f64);
                }
            }
        }
        // Clamp only the lookup: a later recompile may restore the omitted rows.
        let index = (*latch as usize).min(cx.inputs.len() - 1);
        cx.outputs[0] = cx.inputs.read(index);
    }
}

impl KeyParam {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0xde870b7fc0404aca92d5de5df26feab8);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for KeyParam {
    fn title(&self) -> String {
        "Key Param Select".into()
    }

    fn input_ports(&self) -> Vec<Port> {
        let mut out = vec![Port::new(PortKey::Fixed(0), "notes", PortType::Note)];
        for i in 0..self.rows.len() {
            let port = Port::param(PortKey::row(self.rows[i].id, 0), format!("value {}", i + 1));
            // The last value keeps its button greyed rather than losing it: a
            // switch with one position is a constant, and the node would have
            // nothing to say.
            #[cfg(feature = "ui")]
            let port = port.removable(self.rows.len() > 1);
            out.push(port);
        }
        out
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![
            Port::param(PortKey::Fixed(0), "out"),
            Port::new(PortKey::Fixed(1), "notes", PortType::Note),
        ]
    }

    /// The notes port hands on whatever came in.
    fn note_passthrough(&self, port: u8) -> Option<u8> {
        (port == NOTES_OUT).then_some(0)
    }

    /// The keys this node reads, swallowed unless the user asked for them.
    /// Keys past 127 do not fit the mask and are not counted.
    fn note_mute(&self, port: u8) -> u128 {
        if !self.mute_keys || port != NOTES_OUT {
            return 0;
        }
        self.rows
            .iter()
            .filter(|row| row.key < 128)
            .fold(0u128, |mask, row| mask | (1u128 << row.key))
    }

    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        // Each value, as a register or as the number on its row.
        let value = |cx: &ParamCx, index: usize| match cx.input(KeyParam::value_port(index)) {
            Some(reg) => Operand::Reg(reg),
            None => Operand::Value(self.rows.get(index).map_or(0.0, |row| row.value)),
        };

        if self.rows.is_empty() {
            // Nothing to choose between. Reading as zero is what every other
            // empty parameter socket does.
            let out = cx.zero()?;
            cx.bind_output(0, out);
            return Ok(());
        }
        if let Some(buf) = cx.note_source_of(0) {
            let inputs: Box<[Operand]> =
                (0..self.rows.len()).map(|index| value(cx, index)).collect();
            let state = cx.latch()?;
            let out = cx.alloc()?;
            // A sole wired value keeps its source's row schedule even when
            // notes put this node in a later stage.
            let output = match inputs.as_ref() {
                [Operand::Reg(reg)] => *reg,
                _ => out,
            };
            cx.emit_custom(
                KeyParamKernel {
                    mode: self.mode,
                    keys: self.rows.iter().map(|row| row.key).collect(),
                },
                ParamBindings {
                    inputs,
                    outputs: out..out + 1,
                    latch: Some(state),
                    notes: Some(buf),
                },
            );
            cx.bind_output(0, output);
            return Ok(());
        }

        // An unwired note input rests on the first value, including its alias.
        let chosen = match value(cx, 0) {
            Operand::Reg(reg) => reg,
            Operand::Value(value) => {
                let out = cx.alloc()?;
                cx.emit(Op::Const { out, value });
                out
            }
        };
        cx.bind_output(0, chosen);
        Ok(())
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, _cx: &mut NodeUi<'_>) -> bool {
        let mut changed = combo(
            ui,
            "mode",
            &mut self.mode,
            &KeyParamMode::ALL,
            KeyParamMode::label,
        );
        changed |= ui
            .checkbox(&mut self.mute_keys, "mute picking keys")
            .on_hover_text(
                "The keys pick the value either way. Muted they stop here; unmuted they also                  leave the notes output and sound.",
            )
            .changed();
        changed
    }

    /// The value's own number and the key that picks it, on the row of the
    /// socket they belong to.
    #[cfg(feature = "ui")]
    fn input_control(
        &mut self,
        ui: &mut egui::Ui,
        port: u8,
        connected: bool,
        cx: &mut NodeUi<'_>,
    ) -> bool {
        let Some(index) = usize::from(port).checked_sub(1) else {
            return false;
        };
        if index >= self.rows.len() {
            return false;
        }
        let mut changed = fallback(
            ui,
            connected,
            cx.input(port),
            &mut self.rows[index].value,
            |ui, value| {
                ui.add(
                    egui::DragValue::new(value)
                        .speed(0.01)
                        .fixed_decimals(decimals::PLAIN),
                )
                .changed()
            },
        );
        // In `Toggle` only the first key does anything — one key is the point
        // of that mode — so the rest are greyed rather than hidden, which would
        // make switching modes look like it lost them.
        let live = self.mode != KeyParamMode::Toggle || index == 0;
        let out = ui.add_enabled_ui(live, |ui| key_control(ui, "", &mut self.rows[index].key));
        if !live {
            out.response
                .on_hover_text("Toggle moves on from one key — the first value's");
        }
        changed |= out.inner;
        changed
    }

    #[cfg(feature = "ui")]
    fn add_input_label(&self) -> Option<&'static str> {
        (self.rows.len() < MAX_VALUES).then_some("another value")
    }

    fn add_input(&mut self) {
        // A semitone up from the last: a bank of key switches is a run of
        // adjacent keys far more often than it is not.
        if self.rows.len() >= Self::ROW_LIMIT {
            return;
        }
        let key = self
            .rows
            .last()
            .map_or(24, |row| row.key.saturating_add(1).min(127));
        if let Some(id) = next_row(&mut self.next_row_id) {
            self.rows.push(ValueRow {
                id,
                key,
                value: 0.0,
            });
        }
    }

    fn remove_input(&mut self, port: u8) -> u8 {
        let Some(index) = usize::from(port).checked_sub(1) else {
            return 0;
        };
        if self.rows.len() <= 1 || index >= self.rows.len() {
            return 0;
        }
        self.rows.remove(index);
        1
    }
}

#[cfg(feature = "ui")]
impl KeyParam {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, KeyParam)> {
        vec![(
            "Key Param Select",
            KeyParam::new(KeyParamMode::Select, [(24, 0.0), (25, 1.0)], true),
        )]
    }
}
