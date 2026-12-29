use serde::{Deserialize, Serialize};

use crate::compile::{CompileError, ParamCx};
use crate::ir::Op;
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::NodeUi;
use crate::port::{Port, PortKey};

/// A constant scalar parameter value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Constant {
    #[serde(rename = "value")]
    pub value: f64,
}

const VALUE: std::ops::RangeInclusive<f64> = 0.0..=1.0;

crate::nodes::persistence::impl_codec!(
    Constant,
    |node: &Constant| super::persistence::bounded("constant", node.value, VALUE),
    |node: &mut Constant| node.value = super::persistence::clamp(node.value, VALUE),
);

impl Constant {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0x5db6c8cbf6c94709b40149a435b2f8d5);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for Constant {
    fn title(&self) -> String {
        "Constant".into()
    }

    fn input_ports(&self) -> Vec<Port> {
        Vec::new()
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![Port::param(PortKey::Fixed(0), "out")]
    }

    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        let out = cx.alloc()?;
        cx.emit(Op::Const {
            out,
            value: self.value,
        });
        cx.bind_output(0, out);
        Ok(())
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, _cx: &mut NodeUi<'_>) -> bool {
        ui.add(egui::Slider::new(&mut self.value, VALUE)).changed()
    }
}

#[cfg(feature = "ui")]
impl Constant {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, Constant)> {
        vec![("Constant", Constant { value: 0.5 })]
    }
}
