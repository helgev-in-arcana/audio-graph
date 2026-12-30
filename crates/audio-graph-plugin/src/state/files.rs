use super::{
    Document, NodeData, NodeId, NodeKind, NodeTypeId, PluginRecord, Recovery, decode_payload,
    encode_payload, unique_json,
};
use serde::{Deserialize, Serialize};
use std::{fs::OpenOptions, io::Write, path::Path};

pub(super) const NODE_FILE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NodeFile {
    pub version: u32,
    pub always_on: bool,
    pub type_uuid: NodeTypeId,
    pub data_version: u32,
    pub data: serde_json::Value,
}

impl NodeFile {
    pub(super) fn payload(&self) -> NodeData {
        NodeData {
            type_uuid: self.type_uuid,
            data_version: self.data_version,
            data: self.data.clone(),
        }
    }

    pub(super) fn decode(self) -> Result<NodePreset, String> {
        if self.version != NODE_FILE_VERSION {
            return Err(format!("unsupported node file version {}", self.version));
        }
        let (kind, child) = decode_payload(NodeData {
            type_uuid: self.type_uuid,
            data_version: self.data_version,
            data: self.data,
        })?;
        Ok(NodePreset {
            always_on: self.always_on,
            kind,
            child,
        })
    }
}

/// A validated preset has no placement ID, coordinates or connections to a destination graph.
#[derive(Debug, Clone)]
pub struct NodePreset {
    pub(crate) always_on: bool,
    pub(crate) kind: NodeKind,
    pub(crate) child: Option<PluginRecord>,
}

impl NodePreset {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Box<Recovery>> {
        let read = || {
            let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
            let record: NodeFile =
                serde_json::from_value(unique_json(text)?).map_err(|e| e.to_string())?;
            record.decode()
        };
        read().map_err(|error| Box::new(Recovery::node(bytes, error)))
    }

    pub fn kind(&self) -> &NodeKind {
        &self.kind
    }
    pub fn always_on(&self) -> bool {
        self.always_on
    }
}

impl Document {
    /// Empty input denotes a new instance only in the DAW's state callback.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Box<Recovery>> {
        std::str::from_utf8(bytes)
            .map_err(|e| e.to_string())
            .and_then(Self::decode)
            .map_err(|error| Box::new(Recovery::graph(bytes, error)))
    }

    pub fn encode_node(&self, id: NodeId) -> Result<String, String> {
        let node = self.graph().node(id).ok_or("node no longer exists")?;
        let payload = encode_payload(node, self.child(id))?;
        serde_json::to_string(&NodeFile {
            version: NODE_FILE_VERSION,
            always_on: node.always_on,
            type_uuid: payload.type_uuid,
            data_version: payload.data_version,
            data: payload.data,
        })
        .map_err(|e| e.to_string())
    }
}

/// Opening with create_new protects an existing project even when the path changes after selection.
pub fn write_new_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new().create_new(true).write(true).open(path)?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}
