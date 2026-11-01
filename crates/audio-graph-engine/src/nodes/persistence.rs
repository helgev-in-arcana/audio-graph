use super::*;
use crate::{
    NodeData, NodeDataError, NodeMigration, NodeTypeId, NodeTypeMetadata, migrate_node_data,
};
use serde_json::Value;

pub(crate) trait NodeCodec: Sized {
    const TYPE_ID: NodeTypeId;
    const DATA_VERSION: u32;
    const NAME: &'static str;
    const CREATABLE: bool = true;

    fn decode_current(data: Value) -> Result<Self, String>;
    fn encode_current(&self) -> Result<Value, String>;

    fn migrations() -> &'static [NodeMigration] {
        &[]
    }

    fn validate(&self) -> Result<(), String> {
        Ok(())
    }
}

macro_rules! impl_codec {
    ($node:ty $(, $validate:expr)?) => {
        impl crate::nodes::persistence::NodeCodec for $node {
            const TYPE_ID: crate::NodeTypeId = Self::TYPE_ID;
            const DATA_VERSION: u32 = Self::DATA_VERSION;
            const NAME: &'static str = stringify!($node);

            fn decode_current(data: serde_json::Value) -> Result<Self, String> {
                serde_json::from_value(data).map_err(|error| error.to_string())
            }

            fn encode_current(&self) -> Result<serde_json::Value, String> {
                serde_json::to_value(self).map_err(|error| error.to_string())
            }

            fn validate(&self) -> Result<(), String> {
                $(($validate)(self)?;)?
                Ok(())
            }
        }
    };
}

pub(crate) use impl_codec;

pub(crate) fn validate_row_ids(
    next: u32,
    ids: impl IntoIterator<Item = crate::port::RowId>,
) -> Result<(), String> {
    let mut used = std::collections::BTreeSet::new();
    for id in ids {
        if id.0 >= next {
            return Err(format!(
                "row {} is not below its allocation counter {next}",
                id.0
            ));
        }
        if !used.insert(id) {
            return Err(format!("duplicate row {}", id.0));
        }
    }
    Ok(())
}

const fn metadata<T: NodeCodec>() -> NodeTypeMetadata {
    NodeTypeMetadata {
        type_uuid: T::TYPE_ID,
        name: T::NAME,
        data_version: T::DATA_VERSION,
        creatable: T::CREATABLE,
    }
}

fn decode<T: NodeCodec>(saved: NodeData) -> Result<T, NodeDataError> {
    let data = migrate_node_data(saved, T::DATA_VERSION, T::migrations())?;
    let node = T::decode_current(data).map_err(|message| NodeDataError::InvalidData {
        type_uuid: T::TYPE_ID,
        message,
    })?;
    node.validate()
        .map_err(|message| NodeDataError::InvalidData {
            type_uuid: T::TYPE_ID,
            message,
        })?;
    Ok(node)
}

fn encode<T: NodeCodec>(node: &T) -> Result<NodeData, NodeDataError> {
    let invalid = |message| NodeDataError::InvalidData {
        type_uuid: T::TYPE_ID,
        message,
    };
    node.validate().map_err(&invalid)?;
    let data = node.encode_current().map_err(&invalid)?;
    if !data.is_object() {
        return Err(invalid("payload must be an object".into()));
    }
    // JSON encodes non-finite floats as null, which a numeric field cannot reload.
    T::decode_current(data.clone()).map_err(invalid)?;
    Ok(NodeData {
        type_uuid: T::TYPE_ID,
        data_version: T::DATA_VERSION,
        data,
    })
}

macro_rules! codecs {
    ($($node:ident),+ $(,)?) => {
        const NODE_TYPES: &[NodeTypeMetadata] = &[$(metadata::<$node>(),)+ metadata::<NoteIn>()];

        /// Hosted plugin data belongs to the product that owns its native state.
        pub fn builtin_node_types() -> &'static [NodeTypeMetadata] {
            NODE_TYPES
        }

        pub fn decode_node_data(saved: NodeData) -> Result<NodeKind, NodeDataError> {
            match saved.type_uuid {
                $(id if id == $node::TYPE_ID => decode::<$node>(saved).map(NodeKind::$node),)+
                id if id == NoteIn::TYPE_ID => decode::<NoteIn>(saved).map(|_| NodeKind::NoteIn),
                id if id == Plugin::TYPE_ID => Err(NodeDataError::ProductOwned(id)),
                id => Err(NodeDataError::UnknownType(id)),
            }
        }

        pub fn encode_node_data(node: &NodeKind) -> Result<NodeData, NodeDataError> {
            match node {
                $(NodeKind::$node(value) => encode(value),)+
                NodeKind::NoteIn => encode(&NoteIn),
                NodeKind::Plugin(_) => Err(NodeDataError::ProductOwned(Plugin::TYPE_ID)),
            }
        }
    };
}

codecs!(
    Constant,
    SlotIn,
    Lfo,
    NoteFollow,
    EnvelopeFollower,
    Math,
    RangeMap,
    Switch,
    AudioIn,
    AudioOut,
    DelayWrite,
    Mix,
    Gate,
    AudioMath,
    NoteGate,
    KeySwitch,
    KeySplit,
    KeyParam,
    NoteMute,
    NoteFilter,
    NoteMerge,
    MidiDelay,
    MidiTremolo,
    AudioTremolo,
    ParamToCc,
    CcIn,
    DelayRead,
);
