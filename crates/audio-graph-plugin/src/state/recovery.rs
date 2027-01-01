//! A failed load owns the original bytes. Only an explicit set of decisions can
//! produce a replacement, and the regular reader has the last word on its validity.

use super::{
    Document, NodeData, NodeRecord, STATE_VERSION, SavedLink, WrapperState, decode_payload,
    files::{NodeFile, NodePreset},
    plugin_reader_version, unique_json,
};
use audio_graph_engine::{
    DelayRead, DelayWrite, Graph, NodeInstanceId, Plugin, PortKey, PortType, builtin_node_types,
    catalogue, encode_node_data, repair_node_settings,
};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::{collections::HashSet, ops::Range};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NodeDecision {
    #[default]
    Keep,
    Repair,
    Reset,
    Remove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureStage {
    Record,
    Type,
    Version,
    Migration,
    Settings,
}

#[derive(Debug)]
pub struct RecoveryNode {
    pub id: Option<NodeInstanceId>,
    pub type_uuid: Option<audio_graph_engine::NodeTypeId>,
    line: Option<audio_graph_engine::DelayLineId>,
    pub position: Option<[f32; 2]>,
    pub title: String,
    pub error: Option<String>,
    pub stage: Option<FailureStage>,
    original: Range<usize>,
    repair: Option<NodeData>,
    reset: Option<NodeData>,
}

impl RecoveryNode {
    pub fn can_reset(&self) -> bool {
        self.reset.is_some()
    }
    fn describe_settings(
        &self,
        source: &Recovery,
        decision: NodeDecision,
        changes: &mut Vec<String>,
    ) {
        let Ok(fixed) = self.changed_data(decision) else {
            return;
        };
        if fixed.type_uuid == Plugin::TYPE_ID {
            changes.push("Discard the unreadable child state. Keep the product, ports, wires and slot assignments.".into());
            return;
        }
        let original = &source.original[self.original.clone()];
        if let Ok(raw) = serde_json::from_slice::<Value>(original) {
            describe_changes("data", &raw["data"], &fixed.data, decision, changes);
        }
    }
    pub fn can_repair(&self) -> bool {
        self.repair.is_some()
    }

    fn changed_data(&self, decision: NodeDecision) -> Result<&NodeData, String> {
        match decision {
            NodeDecision::Repair => self.repair.as_ref(),
            NodeDecision::Reset => self.reset.as_ref(),
            _ => None,
        }
        .ok_or_else(|| "this operation is unavailable for the selected node".to_owned())
    }
}

fn describe_changes(
    path: &str,
    before: &Value,
    after: &Value,
    decision: NodeDecision,
    changes: &mut Vec<String>,
) {
    match (before, after) {
        (Value::Object(a), Value::Object(b)) => {
            for (key, value) in a {
                let field = format!("{path}.{key}");
                if let Some(next) = b.get(key) {
                    describe_changes(&field, value, next, decision, changes);
                } else {
                    changes.push(format!("Discard {field} = {value}"));
                }
            }
            for (key, value) in b {
                if !a.contains_key(key) {
                    changes.push(format!("Set {path}.{key} = {value}"));
                }
            }
        }
        (Value::Array(a), Value::Array(b)) if decision == NodeDecision::Reset => {
            // Reset creates fresh rows even when their numeric IDs coincide.
            changes.push(format!(
                "{path} · {} saved rows → {} default rows",
                a.len(),
                b.len()
            ));
            for (action, rows) in [("Discard", a), ("Create", b)] {
                for (i, row) in rows.iter().enumerate() {
                    let mut detail = format!("{action} row {}", i + 1);
                    if let Some(fields) = row.as_object() {
                        if let Some(id) = fields.get("id") {
                            detail.push_str(&format!(" (row ID {id})"));
                        }
                        for (key, value) in fields {
                            if key != "id" {
                                detail.push_str(&format!(" · {key} {value}"));
                            }
                        }
                    } else if path == "data.inputs" {
                        detail.push_str(&format!(" (row ID {row})"));
                    } else {
                        detail.push_str(&format!(" · {row}"));
                    }
                    changes.push(detail);
                }
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (i, (a, b)) in a.iter().zip(b).enumerate() {
                describe_changes(&format!("{path}[{i}]"), a, b, decision, changes);
            }
        }
        _ if before == after => {}
        _ => changes.push(format!("{path}: {before} → {after}")),
    }
}

#[derive(Debug)]
pub struct Recovery {
    original: Vec<u8>,
    reason: String,
    nodes: Vec<RecoveryNode>,
    document: Option<WrapperState>,
    duplicates: usize,
    blocked: Option<String>,
    standalone: Option<bool>,
}

#[derive(Deserialize)]
struct Envelope<'a> {
    version: u32,
    #[serde(borrow)]
    graph: RawGraph<'a>,
}

#[derive(Deserialize)]
struct RawGraph<'a> {
    #[serde(borrow)]
    nodes: &'a RawValue,
}

#[derive(Deserialize)]
struct Identity<'a> {
    // Read the key independently of its value so even a malformed first
    // UUID cannot hide a second definition.
    #[serde(borrow)]
    id: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Placement {
    id: NodeInstanceId,
    pos: [f32; 2],
    always_on: bool,
}

fn span(whole: &str, part: &RawValue) -> Range<usize> {
    let start = part.get().as_ptr() as usize - whole.as_ptr() as usize;
    start..start + part.get().len()
}

fn defaults(data: &NodeData) -> Option<NodeData> {
    if data.type_uuid == DelayRead::TYPE_ID || data.type_uuid == DelayWrite::TYPE_ID {
        let ty: PortType = serde_json::from_value(data.data.get("ty")?.clone()).ok()?;
        let mut graph = Graph::new();
        let (write, read) = graph.add_delay(ty, [0.; 2]);
        let id = if data.type_uuid == DelayRead::TYPE_ID {
            read
        } else {
            write
        };
        return encode_node_data(&graph.node(id)?.kind).ok();
    }
    catalogue()
        .into_iter()
        .filter_map(|(_, _, kind)| encode_node_data(&kind).ok())
        .find(|candidate| candidate.type_uuid == data.type_uuid)
}

fn repair_payload(data: &NodeData) -> Option<NodeData> {
    if data.type_uuid == Plugin::TYPE_ID {
        // Never apply a partial decode of a vendor chunk. The user can
        // explicitly discard just that chunk if everything else validates.
        if !data.data.get("state")?.is_string() {
            return None;
        }
        let mut candidate = data.clone();
        candidate.data["state"] = Value::Null;
        Some(candidate)
    } else {
        repair_node_settings(data)
    }
}

fn inspect(raw: &str, range: Range<usize>, standalone: bool) -> RecoveryNode {
    let mut node = RecoveryNode {
        id: None,
        type_uuid: None,
        line: None,
        position: None,
        title: "Unreadable node".into(),
        error: None,
        stage: None,
        original: range,
        repair: None,
        reset: None,
    };
    if !standalone {
        #[derive(Deserialize)]
        struct Position {
            pos: [f32; 2],
        }
        node.position = serde_json::from_str::<Position>(raw)
            .ok()
            .map(|n| n.pos)
            .filter(|p| p.iter().all(|v| v.is_finite()));
    }
    let parse = || -> Result<NodeData, String> {
        let value = unique_json(raw)?;
        if standalone {
            let file: NodeFile = serde_json::from_value(value).map_err(|e| e.to_string())?;
            Ok(file.payload())
        } else {
            let r: NodeRecord = serde_json::from_value(value).map_err(|e| e.to_string())?;
            if !r.pos.iter().all(|v| v.is_finite()) {
                return Err("non-finite position".into());
            }
            Ok(NodeData {
                type_uuid: r.type_uuid,
                data_version: r.data_version,
                data: r.data,
            })
        }
    };
    match parse() {
        Err(reason) => {
            node.error = Some(reason);
            node.stage = Some(FailureStage::Record);
        }
        Ok(data) => {
            node.type_uuid = Some(data.type_uuid);
            if data.data_version == 1
                && matches!(data.type_uuid, DelayRead::TYPE_ID | DelayWrite::TYPE_ID)
            {
                node.line = data.data["line"].as_str().and_then(|s| s.parse().ok());
            }
            let metadata = builtin_node_types()
                .iter()
                .find(|t| t.type_uuid == data.type_uuid);
            let (name, version) = if data.type_uuid == Plugin::TYPE_ID {
                ("Plugin", Some(plugin_reader_version(data.data_version)))
            } else {
                metadata.map_or(("Unknown", None), |t| (t.name, Some(t.data_version)))
            };
            node.title = format!("{name} v{}", data.data_version);
            match decode_payload(data.clone()) {
                Ok((kind, child)) => {
                    node.title = child.map_or_else(|| kind.title(), |c| c.reference.display_name);
                }
                Err(reason) => {
                    node.stage = Some(match version {
                        None => FailureStage::Type,
                        Some(current) if data.data_version == 0 || data.data_version > current => {
                            FailureStage::Version
                        }
                        Some(current) if data.data_version < current => FailureStage::Migration,
                        Some(_) => FailureStage::Settings,
                    });
                    node.error = Some(reason);
                    if version == Some(data.data_version) {
                        node.repair = repair_payload(&data)
                            .filter(|fixed| decode_payload(fixed.clone()).is_ok());
                    }
                    node.reset = defaults(&data);
                }
            }
        }
    }
    node
}

impl Recovery {
    fn new(bytes: &[u8], reason: String) -> Self {
        Self {
            original: bytes.to_owned(),
            reason,
            nodes: vec![],
            document: None,
            duplicates: 0,
            blocked: None,
            standalone: None,
        }
    }

    pub(super) fn node(bytes: &[u8], reason: String) -> Self {
        #[derive(Deserialize)]
        struct PresetHeader {
            version: u32,
            always_on: bool,
        }
        let mut recovery = Self::new(bytes, reason);
        if let Ok(text) = std::str::from_utf8(bytes)
            && let Ok(file) = serde_json::from_str::<PresetHeader>(text)
            && file.version == super::files::NODE_FILE_VERSION
        {
            recovery.standalone = Some(file.always_on);
            recovery.nodes.push(inspect(text, 0..text.len(), true));
        }
        recovery
    }

    pub(crate) fn graph(bytes: &[u8], reason: String) -> Self {
        let mut recovery = Self::new(bytes, reason);
        if let Err(e) = recovery.inspect_graph(bytes) {
            recovery.blocked = Some(e);
        }
        recovery
    }

    fn inspect_graph(&mut self, bytes: &[u8]) -> Result<(), String> {
        let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
        let top: Envelope = serde_json::from_str(text).map_err(|e| e.to_string())?;
        if top.version != STATE_VERSION {
            return Err("This document version needs a compatible reader.".into());
        }
        let records: Vec<&RawValue> =
            serde_json::from_str(top.graph.nodes.get()).map_err(|e| e.to_string())?;
        let mut ambiguous = None;
        for (index, raw) in records.into_iter().enumerate() {
            let mut node = inspect(raw.get(), span(text, raw), false);
            if raw.get().starts_with('{') {
                match serde_json::from_str::<Identity>(raw.get()) {
                    Ok(identity) => {
                        node.id = identity
                            .id
                            .and_then(|id| serde_json::from_str(id.get()).ok());
                    }
                    Err(error) => {
                        ambiguous = Some(format!(
                            "Ambiguous node UUID in record {}: {error}",
                            index + 1
                        ));
                    }
                }
            }
            self.nodes.push(node);
        }
        if let Some(reason) = ambiguous {
            return Err(reason);
        }
        // Validate keys outside each record separately. A duplicate key inside
        // one record must not hide the boundaries of its neighbours.
        let array = span(text, top.graph.nodes);
        let outer = format!("{}[]{}", &text[..array.start], &text[array.end..]);
        let header = unique_json(&outer)?;
        let mut wrapper: WrapperState =
            serde_json::from_value(header).map_err(|e| e.to_string())?;
        wrapper.validate_header()?;
        let mut ids = HashSet::new();
        for node in &self.nodes {
            let Some(id) = node.id else { continue };
            if !ids.insert(id) {
                return Err(format!("Ambiguous node UUID {id}"));
            }
        }
        let mut inputs = std::collections::BTreeMap::new();
        let mut links = Vec::new();
        for link in wrapper.graph.links.drain(..) {
            if link.from.node == link.to.node {
                return Err("A wire connects a node to itself.".into());
            }
            if !ids.contains(&link.from.node) || !ids.contains(&link.to.node) {
                return Err("A link has no identifiable endpoint.".into());
            }
            let key = (link.to.node, link.to.port);
            if let Some(other) = inputs.insert(key, link.from) {
                if other != link.from {
                    return Err("Different sources feed the same input.".into());
                }
                self.duplicates += 1;
            } else {
                links.push(link);
            }
        }
        wrapper.graph.links = links;
        for slot in &wrapper.slots {
            let Some(binding) = &slot.binding else {
                continue;
            };
            let Some(target) = self
                .nodes
                .iter()
                .find(|node| node.id == Some(binding.node_id))
            else {
                return Err("A slot has no identifiable target.".into());
            };
            if target.error.is_none() && target.type_uuid != Some(Plugin::TYPE_ID) {
                return Err("A slot targets a node that is not a plugin.".into());
            }
        }
        if self.duplicates == 0 && self.nodes.iter().all(|n| n.error.is_none()) {
            return Err(self.reason.clone());
        }
        self.document = Some(wrapper);
        Ok(())
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }
    pub fn original(&self) -> &[u8] {
        &self.original
    }
    pub fn nodes(&self) -> &[RecoveryNode] {
        &self.nodes
    }
    pub fn record(&self, index: usize) -> Option<&[u8]> {
        self.original.get(self.nodes.get(index)?.original.clone())
    }
    pub fn duplicate_links(&self) -> usize {
        self.duplicates
    }
    pub fn blocked(&self) -> Option<&str> {
        self.blocked.as_deref()
    }
    pub fn links(&self) -> &[SavedLink] {
        self.document.as_ref().map_or(&[], |doc| &doc.graph.links)
    }
    pub fn repair_preset(&self, decision: NodeDecision) -> Result<NodePreset, String> {
        let always_on = self.standalone.ok_or("not a recoverable preset")?;
        let data = self.nodes[0].changed_data(decision)?;
        let (kind, child) = decode_payload(data.clone())?;
        Ok(NodePreset {
            always_on,
            kind,
            child,
        })
    }

    pub fn impact(&self, index: usize, decision: NodeDecision) -> Vec<String> {
        let mut changes = Vec::new();
        let Some(node) = self.nodes.get(index) else {
            return changes;
        };
        if decision == NodeDecision::Repair {
            node.describe_settings(self, decision, &mut changes);
            return changes;
        }
        if !matches!(decision, NodeDecision::Remove | NodeDecision::Reset) {
            return changes;
        }
        changes.push(if decision == NodeDecision::Remove {
            "Remove node and its saved settings (including any child state)".to_owned()
        } else {
            "Restore default settings for this node.".to_owned()
        });
        if decision == NodeDecision::Reset {
            node.describe_settings(self, decision, &mut changes);
        }
        if let Some(line) = node.line {
            for (i, other) in self.nodes.iter().enumerate() {
                if i != index && other.line == Some(line) {
                    changes.push(format!(
                        "Disconnect this node from the Delay line shared with node {} · {}",
                        i + 1,
                        other.title
                    ));
                }
            }
        }
        if let (Some(doc), Some(id)) = (&self.document, node.id) {
            for (i, link) in doc.graph.links.iter().enumerate() {
                if drops_wire(link, id, decision) {
                    changes.push(format!(
                        "Disconnect wire {}: {} → {}",
                        i + 1,
                        self.endpoint(link.from),
                        self.endpoint(link.to)
                    ));
                }
            }
            for (i, slot) in doc.slots.iter().enumerate() {
                if slot.binding.as_ref().is_some_and(|b| b.node_id == id) {
                    changes.push(format!("Unbind slot {}", i + 1));
                }
            }
        }
        changes
    }

    fn endpoint(&self, end: super::SavedEndpoint) -> String {
        let name = self
            .nodes
            .iter()
            .enumerate()
            .find(|(_, n)| n.id == Some(end.node))
            .map_or_else(
                || end.node.to_string(),
                |(i, n)| format!("{} · {}", i + 1, n.title),
            );
        match end.port {
            PortKey::Fixed(index) => format!("{name} (port {})", u32::from(index) + 1),
            PortKey::Row { id, role } => format!("{name} (row ID {}, role {role})", id.0),
        }
    }

    /// Rebuild from the preserved input so a rejected proposal never becomes the next input.
    pub fn preview(&self, choices: &[NodeDecision], deduplicate: bool) -> Result<Document, String> {
        let mut doc = self
            .document
            .clone()
            .ok_or("document cannot be repaired in place")?;
        if choices.len() != self.nodes.len() {
            return Err("missing node decisions".into());
        }
        if self.duplicates > 0 && !deduplicate {
            return Err("confirm removal of duplicate wires".into());
        }
        for (i, (node, &decision)) in self.nodes.iter().zip(choices).enumerate() {
            if node.error.is_none() && decision != NodeDecision::Keep {
                return Err("a healthy node cannot be changed by recovery".into());
            }
            if node.error.is_some() && decision == NodeDecision::Keep {
                return Err(format!("choose an action for node {}", i + 1));
            }
            if matches!(decision, NodeDecision::Reset | NodeDecision::Remove)
                && let Some(id) = node.id
            {
                doc.graph
                    .links
                    .retain(|link| !drops_wire(link, id, decision));
                for slot in &mut doc.slots {
                    if slot.binding.as_ref().is_some_and(|b| b.node_id == id) {
                        slot.binding = None;
                    }
                }
            }
            let raw = &self.original[node.original.clone()];
            match decision {
                NodeDecision::Remove => continue,
                NodeDecision::Keep => doc
                    .graph
                    .nodes
                    .push(serde_json::from_slice(raw).map_err(|e| e.to_string())?),
                NodeDecision::Repair | NodeDecision::Reset => {
                    let change = node.changed_data(decision)?;
                    let placement: Placement =
                        serde_json::from_slice(raw).map_err(|e| e.to_string())?;
                    doc.graph.nodes.push(NodeRecord {
                        id: placement.id,
                        pos: placement.pos,
                        always_on: placement.always_on,
                        type_uuid: change.type_uuid,
                        data_version: change.data_version,
                        data: change.data.clone(),
                    });
                }
            }
        }
        let candidate = doc.into_document()?;
        Document::decode(&candidate.encode()?)
    }
}

fn drops_wire(link: &SavedLink, id: NodeInstanceId, action: NodeDecision) -> bool {
    [link.from, link.to].into_iter().any(|endpoint| {
        endpoint.node == id
            && (action == NodeDecision::Remove || matches!(endpoint.port, PortKey::Row { .. }))
    })
}
