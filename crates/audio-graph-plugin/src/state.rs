mod base64;
mod files;
mod recovery;
use crate::document::Document;
pub use audio_graph_engine::PluginIdentity;
use audio_graph_engine::{
    AudioIn, AudioOut, Endpoint, Graph, Link, Node, NodeData, NodeId, NodeInstanceId, NodeKind,
    NodeTypeId, Plugin, PluginPorts, PortKey, decode_node_data, encode_node_data,
};
pub use base64::{base64_decode, base64_encode};
pub use files::*;
use plugin_host::Format;
pub use recovery::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
pub const STATE_VERSION: u32 = 2;
const FIRST_BETA_DOCUMENT_VERSION: u32 = 2;
const PLUGIN_DATA_VERSION: u32 = 2;
pub const THIS_RELEASE: &str = env!("CARGO_PKG_VERSION");

struct DocumentMigration {
    from_version: u32,
    migrate: fn(serde_json::Value) -> Result<serde_json::Value, String>,
}

fn migrate_document(
    mut value: serde_json::Value,
    current: u32,
    steps: &[DocumentMigration],
) -> Result<serde_json::Value, String> {
    let saved = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or("missing or invalid document version")?;
    if !(FIRST_BETA_DOCUMENT_VERSION..=current).contains(&saved) {
        return Err(format!("unsupported document version {saved}"));
    }
    for version in saved..current {
        let mut matches = steps.iter().filter(|step| step.from_version == version);
        let step = matches
            .next()
            .ok_or_else(|| format!("missing document migration from {version}"))?;
        if matches.next().is_some() {
            return Err(format!("duplicate document migration from {version}"));
        }
        value = (step.migrate)(value)
            .map_err(|e| format!("document migration {version} -> {}: {e}", version + 1))?;
        if value.get("version").and_then(serde_json::Value::as_u64) != Some(u64::from(version) + 1)
        {
            return Err(format!(
                "document migration {version} -> {} did not advance exactly one version",
                version + 1
            ));
        }
    }
    Ok(value)
}
fn required_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginReference {
    pub format: Format,
    pub plugin_id: String,
    pub path_hint: String,
    pub display_name: String,
}
impl PluginReference {
    pub fn identity(&self) -> PluginIdentity {
        PluginIdentity {
            format: self.format,
            plugin_id: self.plugin_id.clone(),
        }
    }
    pub fn from_native(class: &plugin_host::ClassInfo) -> Self {
        Self {
            format: class.identity.format,
            plugin_id: class.identity.plugin_id.clone(),
            path_hint: class.path.to_string_lossy().into_owned(),
            display_name: class.name.clone(),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedBinding {
    pub node_id: NodeInstanceId,
    pub identity: PluginIdentity,
    pub param_id: u32,
    pub param_name: String,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedSlot {
    #[serde(deserialize_with = "required_option")]
    pub name: Option<String>,
    #[serde(deserialize_with = "required_option")]
    pub binding: Option<SavedBinding>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub sub_block: u32,
    pub param_resolution: u32,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            sub_block: audio_graph_engine::DEFAULT_QUANTUM,
            param_resolution: subhost_adapter::DEFAULT_RESOLUTION,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginData {
    pub reference: PluginReference,
    #[serde(deserialize_with = "required_option")]
    pub state: Option<String>,
    pub ports: PluginPorts,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PluginRecord {
    pub reference: PluginReference,
    pub state: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeRecord {
    pub id: NodeInstanceId,
    pub pos: [f32; 2],
    pub always_on: bool,
    pub type_uuid: NodeTypeId,
    pub data_version: u32,
    pub data: serde_json::Value,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedEndpoint {
    pub node: NodeInstanceId,
    pub port: PortKey,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedLink {
    pub from: SavedEndpoint,
    pub to: SavedEndpoint,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphState {
    pub nodes: Vec<NodeRecord>,
    pub links: Vec<SavedLink>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WrapperState {
    pub version: u32,
    pub written_by: String,
    pub settings: Settings,
    pub slots: Vec<SavedSlot>,
    pub graph: GraphState,
}
pub(crate) fn validate_product_settings(kind: &NodeKind) -> Result<(), String> {
    match kind {
        NodeKind::SlotIn(n) if n.slot >= crate::SLOT_COUNT => Err("invalid automation slot".into()),
        NodeKind::AudioIn(n) if n.bus >= AudioIn::BUS_COUNT => Err("invalid input bus".into()),
        NodeKind::AudioOut(n) if n.bus >= AudioOut::BUS_COUNT => Err("invalid output bus".into()),
        _ => Ok(()),
    }
}

// Both schemas are still written. The v1 reader supplies an empty list through
// PluginPorts' default, so a damaged v1 child remains eligible for state repair.
fn plugin_reader_version(saved: u32) -> u32 {
    if saved == 1 { 1 } else { PLUGIN_DATA_VERSION }
}

pub(crate) fn decode_payload(data: NodeData) -> Result<(NodeKind, Option<PluginRecord>), String> {
    if data.type_uuid != Plugin::TYPE_ID {
        let kind = decode_node_data(data).map_err(|e| e.to_string())?;
        validate_product_settings(&kind)?;
        return Ok((kind, None));
    }
    let version = plugin_reader_version(data.data_version);
    let payload =
        audio_graph_engine::migrate_node_data(data, version, &[]).map_err(|e| e.to_string())?;
    let ports = payload["ports"].as_object().ok_or("invalid plugin ports")?;
    match (version, ports.get("note_inputs")) {
        (1, None) => {}
        (2, Some(serde_json::Value::Array(rows)))
            if !rows.is_empty() && rows.iter().all(serde_json::Value::is_object) => {}
        _ => {
            return Err(format!(
                "note inputs do not match plugin data version {version}"
            ));
        }
    }
    let payload: PluginData = serde_json::from_value(payload).map_err(|e| e.to_string())?;
    payload.ports.validate()?;
    if payload
        .state
        .as_ref()
        .is_some_and(|state| base64_decode(state).is_none())
    {
        return Err("invalid plugin state encoding".into());
    }
    Ok((
        NodeKind::Plugin(Plugin {
            ports: payload.ports,
        }),
        Some(PluginRecord {
            reference: payload.reference,
            state: payload.state,
        }),
    ))
}

pub(crate) fn encode_payload(
    node: &Node,
    child: Option<&PluginRecord>,
) -> Result<NodeData, String> {
    validate_product_settings(&node.kind)?;
    let NodeKind::Plugin(plugin) = &node.kind else {
        return encode_node_data(&node.kind).map_err(|e| e.to_string());
    };
    plugin.ports.validate()?;
    let child = child.ok_or("plugin node has no document-owned state")?;
    Ok(NodeData {
        type_uuid: Plugin::TYPE_ID,
        data_version: if plugin.ports.note_inputs.is_empty() {
            1
        } else {
            PLUGIN_DATA_VERSION
        },
        data: serde_json::to_value(PluginData {
            reference: child.reference.clone(),
            state: child.state.clone(),
            ports: plugin.ports.clone(),
        })
        .map_err(|e| e.to_string())?,
    })
}

impl WrapperState {
    pub(crate) fn decode(json: &str) -> Result<Document, String> {
        let value = migrate_document(unique_json(json)?, STATE_VERSION, &[])?;
        let state: Self = serde_json::from_value(value).map_err(|e| e.to_string())?;
        state.into_document()
    }

    fn validate_header(&self) -> Result<(), String> {
        if self.version != STATE_VERSION {
            return Err(format!("unsupported document version {}", self.version));
        }
        if self.slots.len() != crate::SLOT_COUNT {
            return Err("invalid slot count".into());
        }
        if !audio_graph_engine::QUANTUM_CHOICES.contains(&self.settings.sub_block)
            || !subhost_adapter::RESOLUTION_CHOICES.contains(&self.settings.param_resolution)
        {
            return Err("unsupported execution settings".into());
        }
        Ok(())
    }

    pub(crate) fn into_document(self) -> Result<Document, String> {
        self.validate_header()?;
        let next = NodeId::try_from(self.graph.nodes.len()).map_err(|_| "too many nodes")?;
        let mut nodes = Vec::with_capacity(self.graph.nodes.len());
        let mut ids = BTreeMap::new();
        let mut children = BTreeMap::new();
        for (id, record) in (0..next).zip(self.graph.nodes) {
            if ids.insert(record.id, id).is_some() {
                return Err(format!("duplicate node UUID {}", record.id));
            }
            if record.pos.iter().any(|coordinate| !coordinate.is_finite()) {
                return Err("non-finite node position".into());
            }
            let data = NodeData {
                type_uuid: record.type_uuid,
                data_version: record.data_version,
                data: record.data,
            };
            let (kind, child) =
                decode_payload(data).map_err(|e| format!("node {}: {e}", record.id))?;
            if let Some(child) = child {
                children.insert(id, child);
            }
            nodes.push(Node {
                id,
                uuid: record.id,
                pos: record.pos,
                always_on: record.always_on,
                kind,
            });
        }
        let resolve = |end: SavedEndpoint| {
            ids.get(&end.node)
                .map(|&id| Endpoint::new(id, end.port))
                .ok_or_else(|| format!("link refers to missing node {}", end.node))
        };
        let mut links = Vec::with_capacity(self.graph.links.len());
        for link in self.graph.links {
            links.push(Link {
                from: resolve(link.from)?,
                to: resolve(link.to)?,
            });
        }
        let graph = Graph::from_parts(nodes, links, next)?;
        Document::from_parts(graph, self.slots, children, self.settings)
    }
    pub(crate) fn from_document(document: &Document) -> Result<Self, String> {
        let mut nodes = Vec::with_capacity(document.graph().nodes.len());
        let mut ids = BTreeMap::new();
        for node in &document.graph().nodes {
            if node.pos.iter().any(|coordinate| !coordinate.is_finite()) {
                return Err("non-finite node position".into());
            }
            let data = encode_payload(node, document.child(node.id))?;
            ids.insert(node.id, node.uuid);
            nodes.push(NodeRecord {
                id: node.uuid,
                pos: node.pos,
                always_on: node.always_on,
                type_uuid: data.type_uuid,
                data_version: data.data_version,
                data: data.data,
            });
        }
        let save = |end: Endpoint| {
            ids.get(&end.node)
                .map(|&node| SavedEndpoint {
                    node,
                    port: end.port,
                })
                .ok_or("link refers to missing node")
        };
        let mut links = Vec::with_capacity(document.graph().links.len());
        for link in &document.graph().links {
            links.push(SavedLink {
                from: save(link.from)?,
                to: save(link.to)?,
            });
        }
        Ok(Self {
            version: STATE_VERSION,
            written_by: THIS_RELEASE.into(),
            settings: document.settings(),
            slots: document.slots().to_vec(),
            graph: GraphState { nodes, links },
        })
    }
}
fn unique_json(json: &str) -> Result<serde_json::Value, String> {
    struct Unique(serde_json::Value);
    impl<'de> Deserialize<'de> for Unique {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct Visitor;
            impl<'de> serde::de::Visitor<'de> for Visitor {
                type Value = Unique;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("JSON without duplicate keys")
                }
                fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Unique, E> {
                    Ok(Unique(
                        serde_json::Number::from_f64(v)
                            .ok_or_else(|| E::custom("non-finite number"))?
                            .into(),
                    ))
                }
                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Unique, E> {
                    Ok(Unique(v.into()))
                }
                fn visit_unit<E: serde::de::Error>(self) -> Result<Unique, E> {
                    Ok(Unique(serde_json::Value::Null))
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Unique, A::Error> {
                    let mut values = Vec::new();
                    while let Some(Unique(value)) = seq.next_element()? {
                        values.push(value);
                    }
                    Ok(Unique(values.into()))
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Unique, A::Error> {
                    let mut values = serde_json::Map::new();
                    while let Some(key) = map.next_key::<String>()? {
                        // With raw_value enabled, deserializing a Value again can
                        // replace this entire object with JSON from the string.
                        if key == "$serde_json::private::RawValue" {
                            return Err(serde::de::Error::custom(format!("reserved key {key}")));
                        }
                        let Unique(value) = map.next_value()?;
                        if values.insert(key.clone(), value).is_some() {
                            return Err(serde::de::Error::custom(format!("duplicate key {key}")));
                        }
                    }
                    Ok(Unique(values.into()))
                }
            }
            deserializer.deserialize_any(Visitor)
        }
    }
    serde_json::from_str::<Unique>(json)
        .map(|value| value.0)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Document migrations run once in adjacent order and refuse missing, future or invalid steps.
    #[test]
    fn document_migration_requires_a_complete_adjacent_chain() {
        fn advance(mut value: serde_json::Value) -> Result<serde_json::Value, String> {
            let version = value["version"].as_u64().unwrap();
            value["steps"].as_array_mut().unwrap().push(version.into());
            value["version"] = (version + 1).into();
            Ok(value)
        }
        let raw = r#"{"version":2,"steps":[]}"#;
        let input = unique_json(raw).unwrap();
        let steps = [
            DocumentMigration {
                from_version: 2,
                migrate: advance,
            },
            DocumentMigration {
                from_version: 3,
                migrate: advance,
            },
        ];
        let result = migrate_document(input.clone(), 4, &steps).unwrap();
        assert_eq!(result["steps"], serde_json::json!([2, 3]));
        assert_eq!(result["version"], 4);
        assert!(migrate_document(input.clone(), 4, &steps[..1]).is_err());
        assert!(migrate_document(result, 3, &steps).is_err());
        assert!(
            migrate_document(
                input.clone(),
                3,
                &[DocumentMigration {
                    from_version: 2,
                    migrate: |_| Err("refused".into())
                }]
            )
            .is_err()
        );
        assert!(
            migrate_document(
                input,
                3,
                &[DocumentMigration {
                    from_version: 2,
                    migrate: Ok
                }]
            )
            .is_err()
        );
        assert_eq!(raw, r#"{"version":2,"steps":[]}"#);
    }

    /// The initial Beta document restores as concrete nodes and retains every required nullable field.
    #[test]
    fn the_initial_document_round_trips_without_schema_guessing() {
        let document = Document::new();
        let json = document.encode().unwrap();
        let restored = Document::decode(&json).unwrap();
        assert_eq!(restored.graph(), document.graph());
        assert_eq!(restored.encode().unwrap(), json);
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["slots"][0].as_object_mut().unwrap().remove("binding");
        assert!(Document::decode(&value.to_string()).is_err());
    }

    /// Unsupported versions and unknown fields are refused before a document can become editable.
    #[test]
    fn unsupported_or_extended_documents_are_not_silently_normalized() {
        let original: serde_json::Value =
            serde_json::from_str(&Document::new().encode().unwrap()).unwrap();
        for version in [0, 1, 3] {
            let mut value = original.clone();
            value["version"] = version.into();
            assert!(Document::decode(&value.to_string()).is_err());
        }
        for pointer in [
            "/settings",
            "/slots/0",
            "/graph",
            "/graph/nodes/0",
            "/graph/nodes/0/data",
        ] {
            let mut value = original.clone();
            value
                .pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("future".into(), true.into());
            assert!(Document::decode(&value.to_string()).is_err(), "{pointer}");
        }
        let json = original.to_string();
        let duplicate = json.replace("\"channels\":2", "\"channels\":2,\"channels\":1");
        assert_ne!(duplicate, json);
        assert!(Document::decode(&duplicate).is_err());
        let mut overflow = original;
        overflow["graph"]["nodes"][0]["pos"][0] = serde_json::json!(1e100);
        assert!(Document::decode(&overflow.to_string()).is_err());
    }

    /// Base64 accepts complete opaque bytes but rejects misplaced or noncanonical padding.
    #[test]
    fn plugin_chunks_have_unambiguous_base64() {
        for n in 0..32 {
            let bytes: Vec<_> = (0..n).collect();
            assert_eq!(base64_decode(&base64_encode(&bytes)), Some(bytes));
        }
        for text in ["AA=A", "=AAA", "AAAA====", "AB==", "AAB=", "AA==AAAA"] {
            assert!(base64_decode(text).is_none(), "{text}");
        }
    }
}
