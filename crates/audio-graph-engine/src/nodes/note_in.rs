use crate::nodes::Node;
use crate::port::{Port, PortKey, PortType};

/// MIDI note stream input from the host DAW.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NoteIn;

impl crate::nodes::persistence::NodeCodec for NoteIn {
    const TYPE_ID: crate::NodeTypeId = Self::TYPE_ID;
    const DATA_VERSION: u32 = Self::DATA_VERSION;
    const NAME: &'static str = "NoteIn";

    fn decode_current(data: serde_json::Value) -> Result<Self, String> {
        if data.as_object().is_some_and(serde_json::Map::is_empty) {
            Ok(Self)
        } else {
            Err("NoteIn requires an empty object".into())
        }
    }

    fn encode_current(&self) -> Result<serde_json::Value, String> {
        Ok(serde_json::Value::Object(serde_json::Map::new()))
    }
}

impl NoteIn {
    /// Persists independently of Rust type names and editor labels.
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0x4cc544d7801e44c284305f98779c7c09);

    /// The initial payload contract has no predecessor migration.
    pub const DATA_VERSION: u32 = 1;
}

impl Node for NoteIn {
    fn title(&self) -> String {
        "MIDI In".into()
    }

    fn input_ports(&self) -> Vec<Port> {
        Vec::new()
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![Port::new(PortKey::Fixed(0), "out", PortType::Note)]
    }

    /// The DAW's primary note bus.
    fn note_source(&self) -> Option<u16> {
        Some(0)
    }
}

#[cfg(feature = "ui")]
impl NoteIn {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, NoteIn)> {
        vec![("MIDI In", NoteIn)]
    }
}
