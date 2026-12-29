//! The editable graph retains endpoints independently of their current layout.

use std::collections::HashSet;

use crate::NodeInstanceId;
pub(crate) use crate::identity::NodeId;
use crate::nodes::{AudioIn, AudioOut, DelayRead, DelayWrite, NodeKind, PluginPorts};
use crate::port::{PortKey, PortType};
use serde::{Deserialize, Serialize};
pub type LineId = u32;

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub id: NodeId,
    pub uuid: NodeInstanceId,
    pub pos: [f32; 2],
    pub always_on: bool,
    pub kind: NodeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub node: NodeId,
    pub port: PortKey,
}

impl Endpoint {
    pub const fn new(node: NodeId, port: PortKey) -> Self {
        Self { node, port }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    pub from: Endpoint,
    pub to: Endpoint,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub links: Vec<Link>,
    next_id: NodeId,
}

impl Graph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_parts(
        nodes: Vec<Node>,
        links: Vec<Link>,
        next_node_id: NodeId,
    ) -> Result<Self, String> {
        let graph = Self {
            nodes,
            links,
            next_id: next_node_id,
        };
        graph.validate()?;
        Ok(graph)
    }

    pub fn validate(&self) -> Result<(), String> {
        let mut ids = HashSet::new();
        let mut persistent = HashSet::new();
        for node in &self.nodes {
            if !persistent.insert(node.uuid) {
                return Err(format!("duplicate node UUID {}", node.uuid));
            }
            if node.id >= self.next_id || !ids.insert(node.id) {
                return Err("node identities or the next node identity are invalid".into());
            }
        }
        if self
            .links
            .iter()
            .any(|link| !ids.contains(&link.from.node) || !ids.contains(&link.to.node))
        {
            return Err("a link refers to a missing node".into());
        }
        self.validate_link_destinations().map_err(str::to_owned)
    }

    pub(crate) fn validate_link_destinations(&self) -> Result<(), &'static str> {
        let mut destinations = HashSet::with_capacity(self.links.len());
        for link in &self.links {
            if link.from.node == link.to.node {
                return Err("a link cannot connect a node to itself");
            }
            if !destinations.insert(link.to) {
                return Err("more than one link feeds an input");
            }
        }
        Ok(())
    }

    pub fn next_node_id(&self) -> NodeId {
        self.next_id
    }

    pub fn remaining_node_ids(&self) -> u32 {
        NodeId::MAX - self.next_id
    }

    pub fn default_patch() -> Self {
        let mut graph = Self::new();
        let input = graph.add(
            NodeKind::AudioIn(AudioIn {
                bus: 0,
                channels: 2,
            }),
            [60.0, 80.0],
        );
        let output = graph.add(
            NodeKind::AudioOut(AudioOut {
                bus: 0,
                channels: 2,
            }),
            [360.0, 80.0],
        );
        graph.connect(input, PortKey::Fixed(0), output, PortKey::Fixed(0));
        graph
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn add(&mut self, kind: NodeKind, pos: [f32; 2]) -> NodeId {
        self.try_add(kind, pos).expect("node identities exhausted")
    }

    pub fn try_add(&mut self, kind: NodeKind, pos: [f32; 2]) -> Option<NodeId> {
        let id = self.next_id;
        self.next_id = id.checked_add(1)?;
        self.nodes.push(Node {
            id,
            uuid: NodeInstanceId::new(),
            pos,
            always_on: false,
            kind,
        });
        Some(id)
    }

    /// Add both halves of a delay line, on a line nothing else is using.
    ///
    /// One call because they are one thing to the user: the split into a writer
    /// and a reader is what keeps a cycle out of the topological sort, not
    /// something anyone sat down wanting. They are still two nodes, and can be
    /// moved apart, deleted separately, or joined by further reads — a second
    /// read on the same line is a multi-tap delay.
    ///
    /// Returns `(write, read)`.
    pub fn add_delay(&mut self, ty: PortType, pos: [f32; 2]) -> (NodeId, NodeId) {
        self.try_add_delay(ty, pos)
            .expect("node identities exhausted")
    }

    pub fn try_add_delay(&mut self, ty: PortType, pos: [f32; 2]) -> Option<(NodeId, NodeId)> {
        // Reserve both identities before adding either endpoint of the delay line.
        self.next_id.checked_add(2)?;
        let line = self.free_line();
        let write = self.add(NodeKind::DelayWrite(DelayWrite { line, ty }), pos);
        let read = self.add(
            NodeKind::DelayRead(DelayRead {
                line,
                ty,
                max_time: 2.0,
                time: 0.25,
            }),
            [pos[0] + 170.0, pos[1]],
        );
        Some((write, read))
    }

    /// The lowest line number no node mentions.
    pub fn free_line(&self) -> LineId {
        let mut line = 0;
        while self.nodes.iter().any(|n| match n.kind {
            NodeKind::DelayWrite(DelayWrite { line: l, .. })
            | NodeKind::DelayRead(DelayRead { line: l, .. }) => l == line,
            _ => false,
        }) {
            line += 1;
        }
        line
    }

    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    pub fn node_by_uuid(&self, uuid: NodeInstanceId) -> Option<&Node> {
        self.nodes.iter().find(|n| n.uuid == uuid)
    }

    pub fn node_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        self.nodes.iter_mut().find(|n| n.id == id)
    }

    pub fn output_type(&self, id: NodeId, key: PortKey) -> Option<PortType> {
        self.node(id)?
            .kind
            .output_ports()
            .iter()
            .find(|p| p.key == key)
            .map(|p| p.ty)
    }

    pub fn input_type(&self, id: NodeId, key: PortKey) -> Option<PortType> {
        self.node(id)?
            .kind
            .input_ports()
            .iter()
            .find(|p| p.key == key)
            .map(|p| p.ty)
    }

    pub fn can_connect(&self, from: NodeId, output: PortKey, to: NodeId, input: PortKey) -> bool {
        from != to
            && self
                .output_type(from, output)
                .zip(self.input_type(to, input))
                .is_some_and(|(a, b)| a.compatible_with(b))
    }

    pub fn connect(&mut self, from: NodeId, output: PortKey, to: NodeId, input: PortKey) -> bool {
        if !self.can_connect(from, output, to, input) {
            return false;
        }
        self.disconnect(to, input);
        self.links.push(Link {
            from: Endpoint::new(from, output),
            to: Endpoint::new(to, input),
        });
        true
    }

    pub fn disconnect(&mut self, node: NodeId, port: PortKey) {
        self.links
            .retain(|link| link.to != Endpoint::new(node, port));
    }

    pub fn source_of(&self, node: NodeId, port: PortKey) -> Option<Endpoint> {
        self.links
            .iter()
            .find(|link| link.to == Endpoint::new(node, port))
            .map(|link| link.from)
    }

    pub fn remove(&mut self, id: NodeId) {
        self.nodes.retain(|node| node.id != id);
        self.links
            .retain(|link| link.from.node != id && link.to.node != id);
    }

    pub fn add_input(&mut self, id: NodeId) {
        if let Some(node) = self.node_mut(id) {
            node.kind.add_input();
        }
    }

    pub fn add_output(&mut self, id: NodeId) {
        if let Some(node) = self.node_mut(id) {
            node.kind.add_output();
        }
    }

    pub fn remove_input(&mut self, id: NodeId, key: PortKey) -> bool {
        self.remove_port(id, key, true)
    }

    pub fn remove_output(&mut self, id: NodeId, key: PortKey) -> bool {
        self.remove_port(id, key, false)
    }

    fn remove_port(&mut self, id: NodeId, key: PortKey, input: bool) -> bool {
        let Some(node) = self.node_mut(id) else {
            return false;
        };
        let before = if input {
            node.kind.input_ports()
        } else {
            node.kind.output_ports()
        };
        let Some(index) = before
            .iter()
            .position(|port| port.key == key)
            .and_then(|i| u8::try_from(i).ok())
        else {
            return false;
        };
        let count = if input {
            node.kind.remove_input(index)
        } else {
            node.kind.remove_output(index)
        };
        if count == 0 {
            return false;
        }
        let after = if input {
            node.kind.input_ports()
        } else {
            node.kind.output_ports()
        };
        let removed: Vec<_> = before
            .iter()
            .filter(|p| !after.iter().any(|a| a.key == p.key))
            .map(|p| p.key)
            .collect();
        self.links.retain(|link| {
            let endpoint = if input { link.to } else { link.from };
            endpoint.node != id || !removed.contains(&endpoint.port)
        });
        true
    }

    pub fn update_plugin_ports(
        &mut self,
        id: NodeId,
        discovered: PluginPorts,
    ) -> Result<bool, String> {
        let Some(Node {
            kind: NodeKind::Plugin(plugin),
            ..
        }) = self.node_mut(id)
        else {
            return Err(format!("node {id} is not a hosted plugin"));
        };
        let updated = plugin.ports.refreshed(discovered)?;
        if updated == plugin.ports {
            return Ok(false);
        }
        plugin.ports = updated;
        Ok(true)
    }

    pub fn pending_link_count(&self, id: NodeId) -> usize {
        self.links
            .iter()
            .filter(|link| {
                (link.from.node == id || link.to.node == id)
                    && !self.can_connect(link.from.node, link.from.port, link.to.node, link.to.port)
            })
            .count()
    }

    pub fn discard_pending_links(&mut self, id: NodeId) {
        let removed: Vec<_> = self
            .links
            .iter()
            .filter(|link| {
                (link.from.node == id || link.to.node == id)
                    && !self.can_connect(link.from.node, link.from.port, link.to.node, link.to.port)
            })
            .copied()
            .collect();
        self.links.retain(|link| !removed.contains(link));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Constant, KeySplit, Mix, Plugin};

    fn source(graph: &mut Graph) -> NodeId {
        graph.add(NodeKind::Constant(Constant { value: 1.0 }), [0.0; 2])
    }

    /// An input has one author even when the upstream node is replaced.
    #[test]
    fn a_connection_replaces_only_its_destination() {
        let mut graph = Graph::new();
        let a = source(&mut graph);
        let b = source(&mut graph);
        let target = graph.add(
            NodeKind::Math(crate::Math {
                op: crate::MathOp::Add,
                b: 0.0,
            }),
            [0.0; 2],
        );
        graph.connect(a, PortKey::Fixed(0), target, PortKey::Fixed(0));
        graph.connect(b, PortKey::Fixed(0), target, PortKey::Fixed(0));
        assert_eq!(graph.links.len(), 1);
        assert_eq!(graph.source_of(target, PortKey::Fixed(0)).unwrap().node, b);
        graph.remove(b);
        assert!(graph.links.is_empty());
        assert!(source(&mut graph) > target);
    }

    /// Removing a mix row removes its pair without redirecting the surviving row.
    #[test]
    fn removing_a_row_keeps_the_other_rows_identity() {
        let mut graph = Graph::new();
        let gain = source(&mut graph);
        let node = graph.add(NodeKind::Mix(Mix::new(2, [0.0, -6.0, -12.0])), [0.0; 2]);
        let ports = graph.node(node).unwrap().kind.input_ports();
        let deleted = ports[0].key;
        let surviving = ports[3].key;
        graph.connect(gain, PortKey::Fixed(0), node, ports[1].key);
        graph.connect(gain, PortKey::Fixed(0), node, surviving);
        assert!(graph.remove_input(node, deleted));
        assert_eq!(graph.links.len(), 1);
        assert_eq!(graph.links[0].to.port, surviving);
        graph.add_input(node);
        assert!(
            !graph
                .node(node)
                .unwrap()
                .kind
                .input_ports()
                .iter()
                .any(|p| p.key == deleted)
        );
    }

    /// A deleted top band merges into the surviving lower band's identity.
    #[test]
    fn the_top_split_band_does_not_rename_its_neighbour() {
        let mut graph = Graph::new();
        let node = graph.add(NodeKind::KeySplit(KeySplit::new([64, 32])), [0.0; 2]);
        let keys: Vec<_> = graph
            .node(node)
            .unwrap()
            .kind
            .output_ports()
            .iter()
            .map(|p| p.key)
            .collect();
        assert!(graph.remove_output(node, keys[0]));
        let output = graph.node(node).unwrap().kind.output_ports();
        assert_eq!(output[0].key, keys[1]);
        assert_eq!(output[1].key, keys[2]);
    }

    /// A missing native bus leaves its wire and local identity available for recovery.
    #[test]
    fn metadata_refresh_does_not_delete_or_redirect_a_wire() {
        let mut graph = Graph::new();
        let source = graph.add(
            NodeKind::AudioIn(AudioIn {
                bus: 0,
                channels: 2,
            }),
            [0.0; 2],
        );
        let plugin = graph.add(
            NodeKind::Plugin(Plugin {
                ports: PluginPorts::new(&[2, 2], &[2], false, 0).unwrap(),
            }),
            [0.0; 2],
        );
        let sidechain = graph.node(plugin).unwrap().kind.input_ports()[1].key;
        graph.connect(source, PortKey::Fixed(0), plugin, sidechain);
        graph
            .update_plugin_ports(plugin, PluginPorts::new(&[2], &[2], false, 0).unwrap())
            .unwrap();
        assert_eq!(graph.links.len(), 1);
        assert_eq!(graph.pending_link_count(plugin), 1);
        graph
            .update_plugin_ports(plugin, PluginPorts::new(&[2, 2], &[2], false, 0).unwrap())
            .unwrap();
        assert_eq!(graph.pending_link_count(plugin), 0);
        assert_eq!(graph.links[0].to.port, sidechain);
        assert_eq!(
            graph.node(plugin).unwrap().kind.input_ports()[1].key,
            sidechain
        );
    }

    /// Imported node IDs must be unique and below the persisted allocation counter.
    #[test]
    fn from_parts_rejects_ambiguous_node_identities() {
        let mut graph = Graph::new();
        source(&mut graph);
        let node = graph.nodes[0].clone();
        assert!(Graph::from_parts(vec![node.clone(), node.clone()], Vec::new(), 2).is_err());
        assert!(Graph::from_parts(vec![node], Vec::new(), 0).is_err());
    }

    /// Exhausted identities refuse insertion without preventing edits to existing nodes.
    #[test]
    fn exhausted_identifiers_do_not_mutate_or_alias_the_graph() {
        let mut initial = Graph::new();
        let node = source(&mut initial);
        let mut graph = Graph::from_parts(initial.nodes, Vec::new(), NodeId::MAX).unwrap();
        graph.node_mut(node).unwrap().pos = [20.0, 30.0];
        let before = graph.clone();
        assert_eq!(graph.remaining_node_ids(), 0);
        assert!(graph.try_add(NodeKind::NoteIn, [0.0; 2]).is_none());
        assert!(graph.try_add_delay(PortType::Param, [0.0; 2]).is_none());
        assert_eq!(graph, before);
        graph.remove(node);
        assert!(graph.try_add(NodeKind::NoteIn, [0.0; 2]).is_none());
        assert_eq!(graph.next_node_id(), NodeId::MAX);
    }

    /// A delay either obtains two identities together or leaves the final identity unused.
    #[test]
    fn delay_insertion_is_atomic_at_the_identity_limit() {
        let mut graph = Graph::from_parts(Vec::new(), Vec::new(), NodeId::MAX - 1).unwrap();
        assert!(graph.try_add_delay(PortType::Param, [0.0; 2]).is_none());
        assert!(graph.nodes.is_empty());
        assert_eq!(graph.remaining_node_ids(), 1);
        assert_eq!(
            graph.try_add(NodeKind::NoteIn, [0.0; 2]),
            Some(NodeId::MAX - 1)
        );
        assert_eq!(graph.remaining_node_ids(), 0);

        let mut pair = Graph::from_parts(Vec::new(), Vec::new(), NodeId::MAX - 2).unwrap();
        assert_eq!(
            pair.try_add_delay(PortType::Param, [0.0; 2]),
            Some((NodeId::MAX - 2, NodeId::MAX - 1))
        );
        assert_eq!(pair.nodes.len(), 2);
        assert_eq!(pair.remaining_node_ids(), 0);
    }
}
