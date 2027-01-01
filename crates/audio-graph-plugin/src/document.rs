use crate::state::{
    PluginRecord, PluginReference, SavedBinding, SavedSlot, Settings, WrapperState, base64_encode,
    validate_product_settings,
};
use audio_graph_engine::{Graph, NodeId, NodeKind, Plugin, PluginPorts};
use std::collections::BTreeMap;

pub(crate) enum DocumentState {
    Editable(Document),
    Retained {
        recovery: std::sync::Arc<crate::Recovery>,
        receipt: u64,
    },
}

impl DocumentState {
    pub fn editable(&self) -> Option<&Document> {
        match self {
            Self::Editable(document) => Some(document),
            Self::Retained { .. } => None,
        }
    }
    pub fn editable_mut(&mut self) -> Option<&mut Document> {
        match self {
            Self::Editable(document) => Some(document),
            Self::Retained { .. } => None,
        }
    }
}

#[derive(Clone)]
pub struct Document {
    graph: Graph,
    slots: Vec<SavedSlot>,
    children: BTreeMap<NodeId, PluginRecord>,
    settings: Settings,
    revision: u64,
}

impl Document {
    pub fn new() -> Self {
        Self::with_graph(Graph::default_patch())
    }

    pub(crate) fn empty() -> Self {
        Self::with_graph(Graph::new())
    }

    fn with_graph(graph: Graph) -> Self {
        Self {
            graph,
            slots: vec![SavedSlot::default(); crate::SLOT_COUNT],
            children: BTreeMap::new(),
            settings: Settings::default(),
            revision: 0,
        }
    }
    pub(crate) fn from_parts(
        graph: Graph,
        slots: Vec<SavedSlot>,
        children: BTreeMap<NodeId, PluginRecord>,
        settings: Settings,
    ) -> Result<Self, String> {
        for slot in &slots {
            if slot
                .binding
                .as_ref()
                .is_some_and(|binding| !binding.has_target(&graph))
            {
                return Err("slot binding refers to a missing plugin node".into());
            }
        }
        Ok(Self {
            graph,
            slots,
            children,
            settings,
            revision: 0,
        })
    }
    pub fn decode(json: &str) -> Result<Self, String> {
        WrapperState::decode(json)
    }
    pub fn encode(&self) -> Result<String, String> {
        serde_json::to_string(&WrapperState::from_document(self)?).map_err(|e| e.to_string())
    }
    pub fn graph(&self) -> &Graph {
        &self.graph
    }
    pub fn slots(&self) -> &[SavedSlot] {
        &self.slots
    }
    pub fn settings(&self) -> Settings {
        self.settings
    }
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }
    pub(crate) fn child(&self, node: NodeId) -> Option<&PluginRecord> {
        self.children.get(&node)
    }
    pub(crate) fn children(&self) -> impl Iterator<Item = (NodeId, &PluginRecord)> {
        self.children.iter().map(|(&node, child)| (node, child))
    }
    fn changed(&mut self) {
        self.revision = self
            .revision
            .checked_add(1)
            .expect("document revision exhausted");
    }

    pub fn edit_graph<R>(&mut self, edit: impl FnOnce(&mut Graph) -> R) -> Result<R, String> {
        self.edit_graph_with(&mut Graph::new(), edit)
    }

    /// The canvas reuses its draft between frames. A widget may change a saved position
    /// without requesting compilation, so the graph itself decides whether to commit.
    pub(crate) fn edit_graph_with<R>(
        &mut self,
        candidate: &mut Graph,
        edit: impl FnOnce(&mut Graph) -> R,
    ) -> Result<R, String> {
        if *candidate != self.graph {
            candidate.clone_from(&self.graph);
        }
        let result = edit(candidate);
        if *candidate == self.graph {
            return Ok(result);
        }
        candidate.validate()?;
        let mut plugins = 0;
        for (index, node) in candidate.nodes.iter().enumerate() {
            if node.pos.iter().any(|coordinate| !coordinate.is_finite()) {
                return Err("non-finite node position".into());
            }
            if matches!(node.kind, NodeKind::Plugin(_)) {
                if !self.children.contains_key(&node.id)
                    || self
                        .graph
                        .node(node.id)
                        .is_none_or(|old| old.uuid != node.uuid)
                {
                    return Err("plugin ownership changes require a document operation".into());
                }
                plugins += 1;
            }
            if !self
                .graph
                .nodes
                .get(index)
                .is_some_and(|old| old.kind == node.kind)
            {
                node.kind.validate_settings()?;
                validate_product_settings(&node.kind)?;
            }
        }
        if plugins != self.children.len() {
            return Err("plugin ownership changes require a document operation".into());
        }
        std::mem::swap(&mut self.graph, candidate);
        self.changed();
        Ok(result)
    }

    pub(crate) fn add_plugin(
        &mut self,
        reference: PluginReference,
        ports: PluginPorts,
        pos: [f32; 2],
    ) -> Result<NodeId, String> {
        ports.validate()?;
        if pos.iter().any(|coordinate| !coordinate.is_finite()) {
            return Err("non-finite node position".into());
        }
        let node = self
            .graph
            .try_add(NodeKind::Plugin(Plugin { ports }), pos)
            .ok_or("node identities exhausted")?;
        self.children.insert(
            node,
            PluginRecord {
                reference,
                state: None,
            },
        );
        self.changed();
        Ok(node)
    }
    pub(crate) fn replace_plugin(
        &mut self,
        node: NodeId,
        reference: PluginReference,
        ports: PluginPorts,
    ) -> Result<(), String> {
        let child = self.children.get_mut(&node).ok_or("no plugin node")?;
        let previous = child.reference.identity();
        let replacement = reference.identity();
        let NodeKind::Plugin(plugin) = &mut self.graph.node_mut(node).ok_or("no plugin node")?.kind
        else {
            return Err("no plugin node".into());
        };
        let mut current = plugin.ports.clone();
        if previous != replacement {
            // Port IDs and parameter IDs are local to a product. Resolve the
            // owner before matching any IDs against the new native layout.
            let switch_owner = |owner: &mut Option<plugin_host::PluginIdentity>| match owner {
                None => *owner = Some(previous.clone()),
                Some(id) if *id == replacement => *owner = None,
                Some(_) => {}
            };
            for row in &mut current.params {
                switch_owner(&mut row.detached_from);
            }
            for row in &mut current.note_inputs {
                switch_owner(&mut row.detached_from);
                row.available = false;
            }
        }
        plugin.ports = current.refreshed(ports)?;
        *child = PluginRecord {
            reference,
            state: None,
        };
        self.changed();
        Ok(())
    }
    pub(crate) fn refresh_ports(
        &mut self,
        node: NodeId,
        discovered: PluginPorts,
    ) -> Result<(), String> {
        if self.graph.update_plugin_ports(node, discovered)? {
            self.changed();
        }
        Ok(())
    }
    pub(crate) fn remove_node(&mut self, node: NodeId) {
        let Some(uuid) = self.graph.node(node).map(|n| n.uuid) else {
            return;
        };
        self.graph.remove(node);
        self.children.remove(&node);
        for slot in &mut self.slots {
            if slot
                .binding
                .as_ref()
                .is_some_and(|binding| binding.node_id == uuid)
            {
                slot.binding = None;
            }
        }
        self.changed();
    }
    pub(crate) fn set_settings(&mut self, settings: Settings) -> bool {
        if self.settings == settings {
            return false;
        }
        self.settings = settings;
        self.changed();
        true
    }
    pub fn bind_slot(&mut self, slot: usize, binding: Option<SavedBinding>) -> Result<(), String> {
        if binding
            .as_ref()
            .is_some_and(|binding| !binding.has_target(&self.graph))
        {
            return Err("binding target is not a plugin node".into());
        }
        self.slots.get_mut(slot).ok_or("invalid slot")?.binding = binding;
        self.changed();
        Ok(())
    }
    pub fn rename_slot(&mut self, slot: usize, name: Option<String>) -> Result<(), String> {
        self.slots.get_mut(slot).ok_or("invalid slot")?.name = name;
        self.changed();
        Ok(())
    }
    pub(crate) fn apply_snapshots(
        &mut self,
        revision: u64,
        updates: Vec<(NodeId, Vec<u8>)>,
    ) -> bool {
        if self.revision != revision
            || updates
                .iter()
                .any(|(node, _)| !self.children.contains_key(node))
        {
            return false;
        }
        let mut changed = false;
        for (node, bytes) in updates {
            let child = self.children.get_mut(&node).expect("validated child");
            let state = Some(base64_encode(&bytes));
            if child.state != state {
                child.state = state;
                changed = true;
            }
        }
        if changed {
            self.changed();
        }
        true
    }
    pub(crate) fn set_child_state(&mut self, node: NodeId, bytes: &[u8]) -> Result<(), String> {
        self.children.get_mut(&node).ok_or("no plugin node")?.state = Some(base64_encode(bytes));
        self.changed();
        Ok(())
    }
}

impl SavedBinding {
    fn has_target(&self, graph: &Graph) -> bool {
        graph
            .node_by_uuid(self.node_id)
            .is_some_and(|node| matches!(node.kind, NodeKind::Plugin(_)))
    }
}

impl Default for Document {
    fn default() -> Self {
        Self::new()
    }
}

impl Document {
    pub fn insert_preset(
        &mut self,
        preset: &crate::NodePreset,
        pos: [f32; 2],
    ) -> Result<NodeId, String> {
        let mut origin = Self::empty();
        let id = origin.graph.add(preset.kind.clone(), pos);
        origin.graph.node_mut(id).unwrap().always_on = preset.always_on;
        if let Some(child) = &preset.child {
            origin.children.insert(id, child.clone());
        }
        Ok(self.insert_group(&origin, &[id], [0.0; 2])?[0])
    }

    /// A paste owns its own delay lines even if the original file originated in this document.
    /// Only wires with both ends in the selection follow the new placements.
    pub fn insert_group(
        &mut self,
        source: &Self,
        selection: &[NodeId],
        offset: [f32; 2],
    ) -> Result<Vec<NodeId>, String> {
        let mut candidate = self.clone();
        let mut ids = BTreeMap::new();
        let mut lines = BTreeMap::new();
        let mut added = Vec::with_capacity(selection.len());
        for &old in selection {
            let node = source.graph.node(old).ok_or("missing source node")?;
            let pos = [node.pos[0] + offset[0], node.pos[1] + offset[1]];
            if !pos.iter().all(|v| v.is_finite()) {
                return Err("invalid insertion position".into());
            }
            let mut kind = node.kind.clone();
            let line = match &mut kind {
                NodeKind::DelayRead(d) => Some(&mut d.line),
                NodeKind::DelayWrite(d) => Some(&mut d.line),
                _ => None,
            };
            if let Some(line) = line {
                *line = *lines
                    .entry(*line)
                    .or_insert_with(audio_graph_engine::DelayLineId::new);
            }
            let id = candidate
                .graph
                .try_add(kind, pos)
                .ok_or("node identities exhausted")?;
            if ids.insert(old, id).is_some() {
                return Err("duplicate selection".into());
            }
            candidate.graph.node_mut(id).unwrap().always_on = node.always_on;
            if let Some(child) = source.child(old) {
                candidate.children.insert(id, child.clone());
            }
            added.push(id);
        }
        for &link in &source.graph.links {
            if let (Some(&from), Some(&to)) = (ids.get(&link.from.node), ids.get(&link.to.node)) {
                let mut copied = link;
                copied.from.node = from;
                copied.to.node = to;
                candidate.graph.links.push(copied);
            }
        }
        candidate.graph.validate()?;
        candidate.changed();
        *self = candidate;
        Ok(added)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn two_children() -> (Document, NodeId, NodeId) {
        let mut document = Document::new();
        let reference = PluginReference {
            format: plugin_host::Format::Clap,
            plugin_id: "fixture".into(),
            path_hint: "fixture.clap".into(),
            display_name: "Fixture".into(),
        };
        let first = document
            .add_plugin(reference.clone(), PluginPorts::default(), [0.0; 2])
            .unwrap();
        let second = document
            .add_plugin(reference, PluginPorts::default(), [0.0; 2])
            .unwrap();
        (document, first, second)
    }

    /// Identical port IDs on different products must not redirect a saved note wire.
    #[test]
    fn extra_note_inputs_belong_to_the_original_product() {
        let layout = |ids: &[u32]| {
            let native = plugin_host::IoLayout {
                note_inputs: ids
                    .iter()
                    .map(|&id| plugin_host::NoteInput {
                        id: Some(id),
                        routable: true,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };
            PluginPorts::from_layout(&native, 0).unwrap()
        };
        let (mut document, node, _) = two_children();
        let original = document.child(node).unwrap().reference.clone();
        let other = PluginReference {
            plugin_id: "other".into(),
            ..original.clone()
        };
        document
            .replace_plugin(node, original.clone(), layout(&[0, 7]))
            .unwrap();
        let expose = |document: &mut Document, bus| {
            document
                .edit_graph(|graph| {
                    let NodeKind::Plugin(plugin) = &mut graph.node_mut(node).unwrap().kind else {
                        unreachable!()
                    };
                    assert!(plugin.ports.show_note_input(bus));
                    plugin.ports.note_inputs.last().unwrap().id
                })
                .unwrap()
        };
        let first = expose(&mut document, 1);
        document
            .replace_plugin(node, other, layout(&[0, 3, 7]))
            .unwrap();
        let NodeKind::Plugin(plugin) = &document.graph().node(node).unwrap().kind else {
            unreachable!()
        };
        assert_eq!(plugin.ports.note_sockets().collect::<Vec<_>>(), [(0, 0)]);
        let second = expose(&mut document, 2);
        document = Document::decode(&document.encode().unwrap()).unwrap();
        document
            .replace_plugin(node, original, layout(&[0, 4, 5, 7]))
            .unwrap();
        let NodeKind::Plugin(plugin) = &document.graph().node(node).unwrap().kind else {
            unreachable!()
        };
        let rows = &plugin.ports.note_inputs;
        assert_eq!(
            (rows[0].id, rows[0].available, rows[0].bus),
            (first, true, 3)
        );
        assert_eq!((rows[1].id, rows[1].available), (second, false));
    }

    /// A saved parameter row stays with its original product across unrelated replacements and reloads.
    #[test]
    fn parameter_ownership_requires_both_format_and_product_id() {
        let (mut document, node, _) = two_children();
        let original = document.child(node).unwrap().reference.clone();
        document
            .edit_graph(|graph| {
                let NodeKind::Plugin(plugin) = &mut graph.node_mut(node).unwrap().kind else {
                    unreachable!()
                };
                assert!(plugin.ports.add_param(0, "Gain"));
            })
            .unwrap();
        for replacement in [
            PluginReference {
                plugin_id: "other".into(),
                ..original.clone()
            },
            PluginReference {
                format: plugin_host::Format::Vst3,
                ..original.clone()
            },
            original.clone(),
        ] {
            let expected = (replacement != original).then(|| original.identity());
            document
                .replace_plugin(node, replacement, PluginPorts::default())
                .unwrap();
            document = Document::decode(&document.encode().unwrap()).unwrap();
            let NodeKind::Plugin(plugin) = &document.graph().node(node).unwrap().kind else {
                unreachable!()
            };
            assert_eq!(plugin.ports.params[0].detached_from, expected);
        }
    }

    /// All children captured from one revision are committed together before that revision advances.
    #[test]
    fn a_snapshot_batch_updates_both_children() {
        let (mut document, first, second) = two_children();
        let revision = document.revision();
        assert!(document.apply_snapshots(revision, vec![(first, vec![1]), (second, vec![2])]));
        assert_eq!(
            document.child(first).unwrap().state.as_deref(),
            Some("AQ==")
        );
        assert_eq!(
            document.child(second).unwrap().state.as_deref(),
            Some("Ag==")
        );
        assert_eq!(document.revision(), revision + 1);
        let restored = Document::decode(&document.encode().unwrap()).unwrap();
        assert_eq!(restored.child(first), document.child(first));
        assert_eq!(restored.child(second), document.child(second));
    }

    /// A snapshot preceding an explicit child-state replacement cannot overwrite it.
    #[test]
    fn an_old_snapshot_cannot_replace_a_newer_child_state() {
        let (mut document, first, _) = two_children();
        let revision = document.revision();
        document.set_child_state(first, &[7]).unwrap();
        assert!(!document.apply_snapshots(revision, vec![(first, vec![1])]));
        assert_eq!(
            document.child(first).unwrap().state.as_deref(),
            Some("Bw==")
        );
    }

    /// Non-finite positions cannot enter through edits or escape through the document encoder.
    #[test]
    fn non_finite_positions_are_not_saved() {
        let mut document = Document::new();
        let original = document.graph().clone();
        assert!(
            document
                .edit_graph(|graph| graph.nodes[0].pos[0] = f32::INFINITY)
                .is_err()
        );
        assert_eq!(document.graph(), &original);
        document.graph.nodes[0].pos[0] = f32::NAN;
        assert!(document.encode().is_err());
    }

    /// A reusable canvas draft cannot hide edits or overwrite intervening authoritative graph changes.
    #[test]
    fn canvas_edits_use_the_actual_graph_instead_of_the_widget_hint() {
        let mut document = Document::new();
        let mut draft = Graph::new();
        let revision = document.revision();
        assert!(
            !document
                .edit_graph_with(&mut draft, |graph| {
                    graph.nodes[0].pos = [101.0, 202.0];
                    false
                })
                .unwrap()
        );
        assert_eq!(document.graph().nodes[0].pos, [101.0, 202.0]);
        assert_eq!(document.revision(), revision + 1);
        document.edit_graph_with(&mut draft, |_| true).unwrap();
        assert_eq!(document.revision(), revision + 1);
        document
            .edit_graph(|graph| graph.nodes[0].pos = [303.0, 404.0])
            .unwrap();
        document
            .edit_graph_with(&mut draft, |graph| {
                assert_eq!(graph.nodes[0].pos, [303.0, 404.0])
            })
            .unwrap();
        assert_eq!(document.revision(), revision + 2);
    }

    /// Invalid child port edits are rejected before they can spoil later saves or a subsequent canvas frame.
    #[test]
    fn rejected_canvas_edits_preserve_the_graph_and_revision() {
        let (mut document, node, _) = two_children();
        let before = document.encode().unwrap();
        let revision = document.revision();
        let mut draft = Graph::new();
        assert!(
            document
                .edit_graph_with(&mut draft, |graph| {
                    let NodeKind::Plugin(plugin) = &mut graph.node_mut(node).unwrap().kind else {
                        unreachable!()
                    };
                    plugin.ports.add_param(17, "gain");
                    plugin.ports.next_row_id = 0;
                })
                .is_err()
        );
        assert_eq!(document.revision(), revision);
        assert_eq!(document.encode().unwrap(), before);
        document
            .edit_graph_with(&mut draft, |graph| {
                let NodeKind::Plugin(plugin) = &graph.node(node).unwrap().kind else {
                    unreachable!()
                };
                assert!(plugin.ports.params.is_empty());
                graph.node_mut(node).unwrap().pos = [1.0, 2.0];
            })
            .unwrap();
        assert_eq!(document.revision(), revision + 1);
        assert!(Document::decode(&document.encode().unwrap()).is_ok());
    }

    /// A save snapshot can receive fresh child state without undoing UI edits made after the save began.
    #[test]
    fn a_save_snapshot_does_not_replace_a_later_live_edit() {
        let (mut live, child, _) = two_children();
        let revision = live.revision();
        let mut snapshot = live.clone();
        let original = live.graph().node(child).unwrap().pos;
        live.edit_graph(|graph| graph.node_mut(child).unwrap().pos = [99.0, 100.0])
            .unwrap();
        assert!(snapshot.apply_snapshots(revision, vec![(child, vec![7])]));
        assert!(!live.apply_snapshots(revision, vec![(child, vec![7])]));
        let saved = Document::decode(&snapshot.encode().unwrap()).unwrap();
        assert_eq!(saved.graph().node(child).unwrap().pos, original);
        assert_eq!(saved.child(child).unwrap().state.as_deref(), Some("Bw=="));
        assert_eq!(live.graph().node(child).unwrap().pos, [99.0, 100.0]);
    }
}
