use serde::{Deserialize, Serialize};

use crate::compile::{CompileError, ParamCx};
use crate::ir::Op;
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::NodeUi;
use crate::port::{Port, PortKey};

/// Maps a parameter from an input range `[in_lo, in_hi]` to an output range `[out_lo, out_hi]`.
/// Optionally clamps the result to the output range.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RangeMap {
    #[serde(rename = "in_lo")]
    pub in_lo: f64,
    #[serde(rename = "in_hi")]
    pub in_hi: f64,
    #[serde(rename = "out_lo")]
    pub out_lo: f64,
    #[serde(rename = "out_hi")]
    pub out_hi: f64,
    #[serde(rename = "clamp")]
    pub clamp: bool,
}

crate::nodes::persistence::impl_codec!(RangeMap);

impl RangeMap {
    /// Persists independently of Rust type names and editor labels.
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0xe94379e3557141d1b3b4420e875bdbf3);

    /// The initial payload contract has no predecessor migration.
    pub const DATA_VERSION: u32 = 1;
}

impl Node for RangeMap {
    fn title(&self) -> String {
        "Param Map".into()
    }

    fn input_ports(&self) -> Vec<Port> {
        vec![Port::param(PortKey::Fixed(0), "in")]
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![Port::param(PortKey::Fixed(0), "out")]
    }

    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        let a = cx.input_or_zero(0)?;
        let out = cx.alloc()?;
        cx.emit(Op::Range {
            out,
            a,
            in_lo: self.in_lo,
            in_span: self.in_hi - self.in_lo,
            out_lo: self.out_lo,
            out_span: self.out_hi - self.out_lo,
            clamp: self.clamp,
        });
        cx.bind_output(0, out);
        Ok(())
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, _cx: &mut NodeUi<'_>) -> bool {
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.label("in");
            changed |= ui
                .add(egui::DragValue::new(&mut self.in_lo).speed(0.01))
                .changed();
            changed |= ui
                .add(egui::DragValue::new(&mut self.in_hi).speed(0.01))
                .changed();
        });
        ui.horizontal(|ui| {
            ui.label("out");
            changed |= ui
                .add(egui::DragValue::new(&mut self.out_lo).speed(0.01))
                .changed();
            changed |= ui
                .add(egui::DragValue::new(&mut self.out_hi).speed(0.01))
                .changed();
        });
        changed |= ui.checkbox(&mut self.clamp, "clamp").changed();
        changed
    }
}

#[cfg(feature = "ui")]
impl RangeMap {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, RangeMap)> {
        vec![(
            "Param Map",
            RangeMap {
                in_lo: 0.0,
                in_hi: 1.0,
                out_lo: 0.0,
                out_hi: 1.0,
                clamp: true,
            },
        )]
    }
}
