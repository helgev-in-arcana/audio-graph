//! Wrapper slot automation input node.
//!
//! Reads normalized [0.0, 1.0] automation values from the host DAW's automation slots.

use serde::{Deserialize, Serialize};

use crate::compile::{CompileError, ParamCx};
use crate::ir::Op;
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::{NodeUi, slot_picker};
use crate::port::{Port, PortKey};

/// Reads normalized [0.0, 1.0] automation for a wrapper slot from the DAW.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotIn {
    #[serde(rename = "slot")]
    pub slot: usize,
}

crate::nodes::persistence::impl_codec!(SlotIn, |node: &SlotIn| {
    u16::try_from(node.slot)
        .map(|_| ())
        .map_err(|_| "slot index exceeds the runtime operand".to_owned())
});

impl SlotIn {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0x4652475349af4af8a8682af47af9e816);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for SlotIn {
    fn title(&self) -> String {
        format!("Slot {} In", self.slot as u128 + 1)
    }

    fn input_ports(&self) -> Vec<Port> {
        Vec::new()
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![Port::param(PortKey::Fixed(0), "out")]
    }

    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        let slot = cx.slot_index(self.slot)?;
        let out = cx.alloc()?;
        cx.emit(Op::Slot { out, slot });
        cx.bind_output(0, out);
        Ok(())
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, cx: &mut NodeUi<'_>) -> bool {
        slot_picker(ui, &mut self.slot, cx)
    }
}

#[cfg(feature = "ui")]
impl SlotIn {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, SlotIn)> {
        vec![("Slot In", SlotIn { slot: 0 })]
    }
}
