use std::collections::HashSet;

use crate::graph::{Endpoint, Graph, NodeId};
use crate::ir::{MAX_CHANNELS, UnresolvedLink, UnresolvedReason};
use crate::nodes::NodeKind;
use crate::port::{MAX_PORTS_PER_DIRECTION, Port, PortKey, PortType};

use super::CompileError;

#[derive(Debug, Clone, Copy)]
pub struct CompileEnv<'a> {
    pub slot_count: usize,
    pub instances: &'a [(NodeId, u32)],
}

#[derive(Debug, Clone, Copy)]
pub(super) struct LocalLink {
    pub from: NodeId,
    pub from_port: u8,
    pub to: NodeId,
    pub to_port: u8,
}

pub(super) struct ResolvedNode<'a> {
    pub id: NodeId,
    pub kind: &'a NodeKind,
    pub always_on: bool,
    pub inputs: Vec<Port>,
    pub outputs: Vec<Port>,
}

pub(super) struct ResolvedGraph<'a> {
    pub nodes: Vec<ResolvedNode<'a>>,
    pub links: Vec<LocalLink>,
    pub unresolved: Vec<UnresolvedLink>,
    instances: &'a [(NodeId, u32)],
}

impl<'a> ResolvedGraph<'a> {
    pub fn new(graph: &'a Graph, env: CompileEnv<'a>) -> Result<Self, CompileError> {
        let invalid = |reason: &str| CompileError::InvalidGraph {
            reason: reason.into(),
        };
        graph.validate_link_destinations().map_err(invalid)?;
        let mut occupants = HashSet::new();
        let mut assigned = HashSet::new();
        for &(node, instance) in env.instances {
            let Some(target) = graph.node(node) else {
                return Err(invalid("invalid hosted instance assignment"));
            };
            if !occupants.insert(instance) || !assigned.insert(node) {
                return Err(invalid("invalid hosted instance assignment"));
            }
            if !matches!(target.kind, NodeKind::Plugin(_)) {
                return Err(invalid("hosted instance assigned to a non-plugin node"));
            }
        }
        let mut ids = HashSet::new();
        let mut detached = HashSet::new();
        let mut nodes = Vec::with_capacity(graph.nodes.len());
        for node in &graph.nodes {
            if !ids.insert(node.id) {
                return Err(invalid("duplicate node identity"));
            }
            if let NodeKind::Plugin(plugin) = &node.kind {
                if !assigned.contains(&node.id) {
                    continue;
                }
                if plugin.ports.validate_socket_counts().is_err() {
                    return Err(CompileError::TooLarge {
                        what: "ports in one direction",
                        limit: MAX_PORTS_PER_DIRECTION,
                    });
                }
                for row in &plugin.ports.params {
                    if row.detached_from.is_some() {
                        detached.insert(Endpoint::new(node.id, row.key()));
                    }
                }
            }
            let inputs = node.kind.input_ports();
            let outputs = node.kind.output_ports();
            for direction in [&inputs, &outputs] {
                if direction.len() > MAX_PORTS_PER_DIRECTION {
                    return Err(CompileError::TooLarge {
                        what: "ports in one direction",
                        limit: MAX_PORTS_PER_DIRECTION,
                    });
                }
                let mut keys = HashSet::new();
                for port in direction {
                    if !keys.insert(port.key) {
                        return Err(invalid("duplicate port identity"));
                    }
                    if let PortType::Audio { channels } = port.ty {
                        if channels == 0 {
                            return Err(invalid("an audio port must have at least one channel"));
                        }
                        if usize::from(channels) > MAX_CHANNELS {
                            return Err(CompileError::TooLarge {
                                what: "channels on one audio port",
                                limit: MAX_CHANNELS,
                            });
                        }
                    }
                }
            }
            nodes.push(ResolvedNode {
                kind: &node.kind,
                always_on: node.always_on,
                id: node.id,
                inputs,
                outputs,
            });
        }
        let mut result = Self {
            nodes,
            links: Vec::new(),
            unresolved: Vec::new(),
            instances: env.instances,
        };
        for (link_index, link) in graph.links.iter().enumerate() {
            let reason = if !ids.contains(&link.from.node) || !ids.contains(&link.to.node) {
                Some(UnresolvedReason::MissingNode)
            } else if result.node(link.from.node).is_none()
                || result.node(link.to.node).is_none()
                || detached.contains(&link.to)
            {
                Some(UnresolvedReason::UnavailableTarget)
            } else {
                None
            };
            if let Some(reason) = reason {
                result
                    .unresolved
                    .push(UnresolvedLink { link_index, reason });
                continue;
            }
            let (Some((from_port, from_type)), Some((to_port, to_type))) =
                (result.local(link.from, false), result.local(link.to, true))
            else {
                result.unresolved.push(UnresolvedLink {
                    link_index,
                    reason: UnresolvedReason::MissingPort,
                });
                continue;
            };
            if !from_type.compatible_with(to_type) {
                return Err(CompileError::TypeMismatch {
                    node: link.to.node,
                    port: to_port,
                });
            }
            result.links.push(LocalLink {
                from: link.from.node,
                from_port,
                to: link.to.node,
                to_port,
            });
        }
        Ok(result)
    }

    fn local(&self, endpoint: Endpoint, input: bool) -> Option<(u8, PortType)> {
        let ports = self.node(endpoint.node)?;
        let ports = if input { &ports.inputs } else { &ports.outputs };
        let (index, port) = ports
            .iter()
            .enumerate()
            .find(|(_, p)| p.key == endpoint.port)?;
        Some((index.try_into().ok()?, port.ty))
    }

    pub fn output_key(&self, node: NodeId, port: u8) -> PortKey {
        self.node(node).expect("resolved node ports").outputs[usize::from(port)].key
    }

    pub fn node(&self, id: NodeId) -> Option<&ResolvedNode<'a>> {
        self.nodes.iter().find(|node| node.id == id)
    }

    pub fn instance(&self, node: NodeId) -> u32 {
        self.instances
            .iter()
            .find(|&&(id, _)| id == node)
            .expect("resolved plugin instance")
            .1
    }

    pub fn readers_of(&self, node: NodeId, port: u8) -> usize {
        self.links
            .iter()
            .filter(|link| link.from == node && link.from_port == port)
            .count()
    }

    pub fn source_of(&self, node: NodeId, port: u8) -> Option<(NodeId, u8)> {
        self.links
            .iter()
            .find(|link| link.to == node && link.to_port == port)
            .map(|link| (link.from, link.from_port))
    }
}
