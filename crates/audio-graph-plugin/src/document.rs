use crate::state::{
    PluginRecord, PluginReference, SavedBinding, SavedSlot, Settings, WrapperState, base64_encode,
};
use audio_graph_engine::{Graph, NodeId, NodeKind, Plugin, PluginPorts};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) enum DocumentState {
    Editable(Document),
    Retained { original: String, reason: String },
}

impl DocumentState {
    pub(crate) fn editable(&self) -> Option<&Document> {
        match self {
            Self::Editable(document) => Some(document),
            Self::Retained { .. } => None,
        }
    }
    pub(crate) fn editable_mut(&mut self) -> Option<&mut Document> {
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
        Self {
            graph: Graph::default_patch(),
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
                .is_some_and(|binding| !children.contains_key(&binding.node_id))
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
        let previous = self.graph.clone();
        let result = edit(&mut self.graph);
        if self
            .graph
            .nodes
            .iter()
            .any(|node| node.pos.iter().any(|coordinate| !coordinate.is_finite()))
        {
            self.graph = previous;
            return Err("non-finite node position".into());
        }
        let plugins: BTreeSet<_> = self
            .graph
            .nodes
            .iter()
            .filter_map(|node| matches!(node.kind, NodeKind::Plugin(_)).then_some(node.id))
            .collect();
        let owned: BTreeSet<_> = self.children.keys().copied().collect();
        if plugins != owned {
            self.graph = previous;
            return Err("plugin ownership changes require a document operation".into());
        }
        if let Err(error) = Graph::from_parts(
            self.graph.nodes.clone(),
            self.graph.links.clone(),
            self.graph.next_node_id(),
        ) {
            self.graph = previous;
            return Err(error);
        }
        if previous != self.graph {
            self.changed();
        }
        Ok(result)
    }

    pub(crate) fn add_plugin(
        &mut self,
        reference: PluginReference,
        ports: PluginPorts,
        pos: [f32; 2],
    ) -> Result<NodeId, String> {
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
    ) -> Result<(), String> {
        let child = self.children.get_mut(&node).ok_or("no plugin node")?;
        *child = PluginRecord {
            reference,
            state: None,
        };
        self.changed();
        Ok(())
    }
    pub(crate) fn remove_node(&mut self, node: NodeId) {
        self.graph.remove(node);
        self.children.remove(&node);
        for slot in &mut self.slots {
            if slot
                .binding
                .as_ref()
                .is_some_and(|binding| binding.node_id == node)
            {
                slot.binding = None;
            }
        }
        self.changed();
    }
    pub(crate) fn clear(&mut self) {
        self.graph = Graph::new();
        self.children.clear();
        self.slots.fill(SavedSlot::default());
        self.changed();
    }
    pub(crate) fn set_settings(&mut self, settings: Settings) {
        if self.settings != settings {
            self.settings = settings;
            self.changed();
        }
    }
    pub fn bind_slot(&mut self, slot: usize, binding: Option<SavedBinding>) -> Result<(), String> {
        if binding
            .as_ref()
            .is_some_and(|binding| !self.children.contains_key(&binding.node_id))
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

impl Default for Document {
    fn default() -> Self {
        Self::new()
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
