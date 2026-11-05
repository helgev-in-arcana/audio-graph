use serde::{Deserialize, Serialize};

use crate::compile::{CompileError, ParamCx};
use crate::ir::{Op, Operand};
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::{NodeUi, decimals, fallback};
use crate::port::{Port, PortKey, RowId, next_row};

/// How many values one switch may choose between. A `Mix`'s ceiling, for a
/// `Mix`'s reason: past it the node is a wall of sockets.
#[cfg(feature = "ui")]
const MAX_VALUES: usize = 8;

/// Points given to each number on a row: room for `≥ -10.00` at the default
/// text size, which is past anything a parameter in 0..1 asks for.
#[cfg(feature = "ui")]
const FIELD_WIDTH: f32 = 60.0;

/// One of several values, chosen by where a control sits against a ladder of
/// thresholds.
///
/// The parameter half's answer to a switch. `Math` can express a crossfade and
/// `RangeMap` a curve, but neither can say "this value below, that value above"
/// without a chain of three nodes that reads as arithmetic rather than as a
/// decision — and a decision is what the user is making.
///
/// Every value has a socket of its own, so a switch can pick between *signals*
/// as easily as between numbers; the number on the row is what is used while
/// that socket is empty, the same rule `Math`'s `b` follows.
///
/// The first value has no threshold. It is what the control reads below every
/// other one, so a threshold on it would be a threshold to nothing — and the
/// node has to have an answer for a control that has not reached anything yet.
/// Each later value carries the threshold at which it takes over, `>=` rather
/// than `>` so that a control reaching exactly 1.0 switches.
///
/// The thresholds are not sorted or checked. Out of order they still mean
/// something exact — the last one the control has reached wins — and a switch
/// being edited passes through half-finished ladders on the way to a finished
/// one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Switch {
    #[serde(rename = "base")]
    pub base: f64,
    #[serde(rename = "cases")]
    pub cases: Vec<Case>,
    #[serde(rename = "next_row_id")]
    pub next_row_id: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Case {
    #[serde(rename = "id")]
    pub id: RowId,
    #[serde(rename = "value")]
    pub value: f64,
    #[serde(rename = "threshold")]
    pub threshold: f64,
}

crate::nodes::persistence::impl_codec!(Switch, |node: &Switch| {
    super::persistence::row_count(node.cases.len(), 0, Switch::CASE_LIMIT)?;
    super::persistence::finite(
        std::iter::once(node.base).chain(
            node.cases
                .iter()
                .flat_map(|case| [case.threshold, case.value]),
        ),
    )?;
    crate::nodes::persistence::validate_row_ids(
        node.next_row_id,
        node.cases.iter().map(|row| row.id),
    )
});

impl Switch {
    const CASE_LIMIT: usize = crate::port::MAX_PORTS_PER_DIRECTION - 2;

    pub fn new(base: f64, cases: impl IntoIterator<Item = (f64, f64)>) -> Self {
        let cases: Vec<_> = cases
            .into_iter()
            .enumerate()
            .map(|(id, (value, threshold))| Case {
                id: RowId(u32::try_from(id).expect("row identities exhausted")),
                value,
                threshold,
            })
            .collect();
        Self {
            base,
            next_row_id: u32::try_from(cases.len()).expect("row identities exhausted"),
            cases,
        }
    }

    fn count(&self) -> usize {
        self.cases.len() + 1
    }

    fn value_port(index: usize) -> u8 {
        (index + 1) as u8
    }

    fn value(&self, index: usize) -> f64 {
        if index == 0 {
            self.base
        } else {
            self.cases[index - 1].value
        }
    }

    fn threshold(&self, index: usize) -> f64 {
        self.cases[index - 1].threshold
    }
}

impl Switch {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0x9353fde1402d414788dd33e2031ad4df);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for Switch {
    fn title(&self) -> String {
        "Param Select".into()
    }

    fn input_ports(&self) -> Vec<Port> {
        let mut out = vec![Port::param(PortKey::Fixed(0), "control")];
        for i in 0..self.count() {
            let key = if i == 0 {
                PortKey::Fixed(1)
            } else {
                PortKey::row(self.cases[i - 1].id, 0)
            };
            let port = Port::param(key, format!("{}", i + 1));
            // The first value is not offered a remove button: it is the one
            // with no threshold, and a switch that had lost it would have
            // nothing to read below its own ladder.
            #[cfg(feature = "ui")]
            let port = if i > 0 { port.removable(true) } else { port };
            out.push(port);
        }
        out
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![Port::param(PortKey::Fixed(0), "out")]
    }

    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        let control = cx.input_or_zero(0)?;
        let operand = |cx: &ParamCx, index: usize| match cx.input(Switch::value_port(index)) {
            Some(reg) => Operand::Reg(reg),
            None => Operand::Value(self.value(index)),
        };
        // The first value, in a register so the ladder has something to build
        // on. It is what the output is when the control has reached nothing.
        let mut chosen = match operand(cx, 0) {
            Operand::Reg(reg) => reg,
            Operand::Value(value) => {
                let out = cx.alloc()?;
                cx.emit(Op::Const { out, value });
                out
            }
        };
        // One `Select` per rung, each overriding the last where the control has
        // reached it. Written this way round — later rungs on the outside —
        // the last threshold the control has passed is the one that wins, which
        // is what a ladder reads as.
        for index in 1..self.count() {
            let next = cx.alloc()?;
            cx.emit(Op::Select {
                out: next,
                control,
                threshold: self.threshold(index),
                low: Operand::Reg(chosen),
                high: operand(cx, index),
            });
            chosen = next;
        }
        cx.bind_output(0, chosen);
        Ok(())
    }

    /// The value each socket stands in for, and the threshold that picks it, on
    /// the row of the socket they belong to.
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
        if index >= self.count() {
            return false;
        }
        let mut changed = false;
        // Reads left to right as "socket, condition → value":
        // `2  ≥ 0.50 → 1.00`.
        //
        // Two numbers side by side do not say which one is compared with the
        // control and which one comes out, so the condition carries its
        // comparison and an arrow points at the value. The first row has no
        // threshold of its own, but it does have a condition — it is what the
        // control reads below the next row's threshold — and saying so is what
        // makes the ladder read top to bottom.
        //
        // Both fields have a fixed width so each lines up with the one in the
        // row above; sized to their contents they would wander as the numbers
        // change length.
        let size = egui::vec2(FIELD_WIDTH, ui.spacing().interact_size.y);
        match index.checked_sub(1) {
            Some(rung) => {
                changed |= ui
                    .add_sized(
                        size,
                        egui::DragValue::new(&mut self.cases[rung].threshold)
                            .speed(0.01)
                            .prefix("≥ "),
                    )
                    .on_hover_text("the control picks this value at this threshold and above")
                    .changed();
            }
            None => {
                let condition = match self.cases.first() {
                    Some(next) => format!("< {:.2}", next.threshold),
                    None => "always".to_owned(),
                };
                ui.add_sized(
                    size,
                    egui::Label::new(egui::RichText::new(condition).weak()),
                )
                .on_hover_text("the control picks this value below the next row's threshold");
            }
        }
        ui.label("→");
        changed |= fallback(
            ui,
            connected,
            cx.input(port),
            if index == 0 {
                &mut self.base
            } else {
                &mut self.cases[index - 1].value
            },
            |ui, value| {
                ui.add_sized(
                    size,
                    egui::DragValue::new(value)
                        .speed(0.01)
                        .fixed_decimals(decimals::PLAIN),
                )
                .on_hover_text("the value this row outputs while its socket is unwired")
                .changed()
            },
        );
        changed
    }

    #[cfg(feature = "ui")]
    fn add_input_label(&self) -> Option<&'static str> {
        (self.count() < MAX_VALUES).then_some("another value")
    }

    fn add_input(&mut self) {
        if self.cases.len() >= Self::CASE_LIMIT {
            return;
        }
        let threshold = self.cases.last().map_or(0.5, |row| row.threshold + 0.5);
        if let Some(id) = next_row(&mut self.next_row_id) {
            self.cases.push(Case {
                id,
                value: 0.0,
                threshold,
            });
        }
    }

    fn remove_input(&mut self, port: u8) -> u8 {
        let Some(index) = usize::from(port).checked_sub(1) else {
            return 0;
        };
        if index == 0 || index >= self.count() {
            return 0;
        }
        self.cases.remove(index - 1);
        1
    }
}

#[cfg(feature = "ui")]
impl Switch {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, Switch)> {
        vec![("Param Select", Switch::new(0.0, [(1.0, 0.5)]))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deleting and saving a row never gives its identity to a later row.
    #[test]
    fn removed_rows_are_not_reused_after_reloading() {
        let mut node = Switch::new(0.2, [(0.9, 0.6), (0.7, 0.8)]);
        let removed = node.input_ports()[3].key;
        let kept = node.input_ports()[2].key;
        assert_eq!(node.remove_input(3), 1);
        let mut restored: Switch =
            serde_json::from_value(serde_json::to_value(node).unwrap()).unwrap();
        restored.add_input();
        assert_eq!(restored.input_ports()[2].key, kept);
        assert_ne!(restored.input_ports()[3].key, removed);
        assert_eq!(restored.base, 0.2);
        assert_eq!(restored.cases[0].value, 0.9);
    }
}
