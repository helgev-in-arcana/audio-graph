use serde::{Deserialize, Serialize};

use crate::compile::{CompileError, ParamCx};
pub use crate::ir::MathOp;
use crate::ir::{Op, Operand};
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::{NodeUi, combo, decimals, fallback};
use crate::port::{Port, PortKey};

/// Performs a mathematical operation on two parameter inputs.
///
/// If the second input port `b` is unconnected, it falls back to the configured constant `b`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Math {
    #[serde(rename = "op")]
    pub op: MathOp,
    #[serde(rename = "b")]
    pub b: f64,
}

crate::nodes::persistence::impl_codec!(Math);

impl Math {
    /// Persists independently of Rust type names and editor labels.
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0x3228d33fc04440558985f125d9d2665b);

    /// The initial payload contract has no predecessor migration.
    pub const DATA_VERSION: u32 = 1;
}

impl Node for Math {
    fn title(&self) -> String {
        self.op.label().into()
    }

    fn input_ports(&self) -> Vec<Port> {
        vec![
            Port::param(PortKey::Fixed(0), "a"),
            Port::param(PortKey::Fixed(1), "b"),
        ]
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![Port::param(PortKey::Fixed(0), "out")]
    }

    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        let a = cx.input_or_zero(0)?;
        let b = match cx.input(1) {
            Some(reg) => Operand::Reg(reg),
            None => Operand::Value(self.b),
        };
        let out = cx.alloc()?;
        cx.emit(Op::Math {
            out,
            a,
            b,
            op: self.op,
        });
        cx.bind_output(0, out);
        Ok(())
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, _cx: &mut NodeUi<'_>) -> bool {
        combo(ui, "op", &mut self.op, &MathOp::ALL, MathOp::label)
    }

    /// Input control for the fallback value `b` when port 1 is unconnected.
    #[cfg(feature = "ui")]
    fn input_control(
        &mut self,
        ui: &mut egui::Ui,
        port: u8,
        connected: bool,
        cx: &mut NodeUi<'_>,
    ) -> bool {
        if port != 1 {
            return false;
        }
        fallback(ui, connected, cx.input(port), &mut self.b, |ui, b| {
            ui.add(
                egui::DragValue::new(b)
                    .speed(0.01)
                    .fixed_decimals(decimals::PLAIN),
            )
            .changed()
        })
    }
}

#[cfg(feature = "ui")]
impl Math {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, Math)> {
        vec![(
            "Math",
            Math {
                op: MathOp::Multiply,
                b: 1.0,
            },
        )]
    }
}
