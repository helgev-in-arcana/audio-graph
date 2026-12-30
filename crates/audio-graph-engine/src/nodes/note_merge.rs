use serde::{Deserialize, Serialize};

use crate::ir::MAX_MERGE_INPUTS;
use crate::nodes::Node;
use crate::port::{Port, PortKey, PortType, RowId, next_row};

/// Joins several note streams into one: two keyboards into one synth, or the
/// branches of a split back together.
///
/// A note that reaches it along two branches of one split is the same note,
/// and goes on once — see [`NoteOp::Merge`][crate::ir::NoteOp::Merge]. Two
/// different notes that happen to be on one key are two notes, and both go
/// on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteMerge {
    #[serde(rename = "inputs")]
    pub inputs: Vec<RowId>,
    #[serde(rename = "next_row_id")]
    pub next_row_id: u32,
}

crate::nodes::persistence::impl_codec!(NoteMerge, |node: &NoteMerge| {
    super::persistence::row_count(node.inputs.len(), 2, MAX_MERGE_INPUTS)?;
    crate::nodes::persistence::validate_row_ids(node.next_row_id, node.inputs.iter().copied())
});

impl NoteMerge {
    pub fn new(count: u8) -> Self {
        Self {
            inputs: (0..u32::from(count)).map(RowId).collect(),
            next_row_id: u32::from(count),
        }
    }

    fn count(&self) -> u8 {
        self.inputs.len().min(MAX_MERGE_INPUTS) as u8
    }
}

impl NoteMerge {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0xf70ca1ea6c164e35bc2434903f3fdcea);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for NoteMerge {
    fn title(&self) -> String {
        "MIDI Merge".into()
    }

    fn input_ports(&self) -> Vec<Port> {
        (0..self.count())
            .map(|i| {
                let port = Port::new(
                    PortKey::row(self.inputs[i as usize], 0),
                    format!("notes {}", i + 1),
                    PortType::Note,
                );
                #[cfg(feature = "ui")]
                let port = port.removable(self.count() > 2);
                port
            })
            .collect()
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![Port::new(PortKey::Fixed(0), "out", PortType::Note)]
    }

    fn note_merge(&self, port: u8) -> Vec<u8> {
        if port == 0 {
            (0..self.count()).collect()
        } else {
            Vec::new()
        }
    }

    #[cfg(feature = "ui")]
    fn add_input_label(&self) -> Option<&'static str> {
        (usize::from(self.count()) < MAX_MERGE_INPUTS).then_some("another stream")
    }

    fn add_input(&mut self) {
        if self.inputs.len() >= MAX_MERGE_INPUTS {
            return;
        }
        if let Some(id) = next_row(&mut self.next_row_id) {
            self.inputs.push(id);
        }
    }

    fn remove_input(&mut self, port: u8) -> u8 {
        if self.count() <= 2 || port >= self.count() {
            return 0;
        }
        self.inputs.remove(port as usize);
        1
    }
}

#[cfg(feature = "ui")]
impl NoteMerge {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, NoteMerge)> {
        vec![("MIDI Merge", NoteMerge::new(2))]
    }
}
