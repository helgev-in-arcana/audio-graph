use std::collections::HashSet;

use crate::graph::{Endpoint, Graph, Node, NodeId};
use crate::nodes::NodeKind;
use crate::port::{Port, PortKey, PortType};

use super::CompileError;

#[derive(Debug, Clone, Copy)]
pub struct CompileEnv<'a> {
    pub slot_count: usize,
    pub instances: &'a [(NodeId, u32)],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnresolvedReason {
    MissingNode,
    MissingPort,
    UnavailableTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnresolvedLink {
    pub link_index: usize,
    pub reason: UnresolvedReason,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct LocalLink {
    pub from: NodeId,
    pub from_port: u8,
    pub to: NodeId,
    pub to_port: u8,
}

struct NodePorts {
    id: NodeId,
    inputs: Vec<Port>,
    outputs: Vec<Port>,
}

pub(crate) struct ResolvedGraph<'a> {
    pub nodes: Vec<&'a Node>,
    pub links: Vec<LocalLink>,
    pub unresolved: Vec<UnresolvedLink>,
    ports: Vec<NodePorts>,
    instances: &'a [(NodeId, u32)],
}

impl<'a> ResolvedGraph<'a> {
    pub fn new(graph: &'a Graph, env: CompileEnv<'a>) -> Result<Self, CompileError> {
        let invalid = |reason: &str| CompileError::InvalidGraph {
            reason: reason.into(),
        };
        let mut ids = HashSet::new();
        let mut ports = Vec::with_capacity(graph.nodes.len());
        for node in &graph.nodes {
            if !ids.insert(node.id) {
                return Err(invalid("duplicate node identity"));
            }
            let inputs = node.kind.input_ports();
            let outputs = node.kind.output_ports();
            for direction in [&inputs, &outputs] {
                if direction.len() > 256 {
                    return Err(CompileError::TooLarge {
                        what: "ports in one direction",
                        limit: 256,
                    });
                }
                let mut keys = HashSet::new();
                if direction.iter().any(|port| !keys.insert(port.key)) {
                    return Err(invalid("duplicate port identity"));
                }
            }
            ports.push(NodePorts {
                id: node.id,
                inputs,
                outputs,
            });
        }
        let mut occupants = HashSet::new();
        let mut assigned = HashSet::new();
        for &(node, instance) in env.instances {
            if !ids.contains(&node) || !occupants.insert(instance) || !assigned.insert(node) {
                return Err(invalid("invalid hosted instance assignment"));
            }
            if !matches!(
                graph.node(node).map(|node| &node.kind),
                Some(NodeKind::Plugin(_))
            ) {
                return Err(invalid("hosted instance assigned to a non-plugin node"));
            }
        }
        let nodes: Vec<_> = graph
            .nodes
            .iter()
            .filter(|node| !matches!(node.kind, NodeKind::Plugin(_)) || assigned.contains(&node.id))
            .collect();
        let mut result = Self {
            nodes,
            links: Vec::new(),
            unresolved: Vec::new(),
            ports,
            instances: env.instances,
        };
        let mut destinations = HashSet::new();
        for (link_index, link) in graph.links.iter().enumerate() {
            if !destinations.insert(link.to) {
                return Err(invalid("more than one link feeds an input"));
            }
            let reason = if !ids.contains(&link.from.node) || !ids.contains(&link.to.node) {
                Some(UnresolvedReason::MissingNode)
            } else if result.node(link.from.node).is_none() || result.node(link.to.node).is_none() {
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
            let (Some(from_port), Some(to_port)) =
                (result.local(link.from, false), result.local(link.to, true))
            else {
                result.unresolved.push(UnresolvedLink {
                    link_index,
                    reason: UnresolvedReason::MissingPort,
                });
                continue;
            };
            if !result.can_connect(link.from.node, from_port, link.to.node, to_port) {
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

    fn local(&self, endpoint: Endpoint, input: bool) -> Option<u8> {
        let ports = self.ports.iter().find(|ports| ports.id == endpoint.node)?;
        let ports = if input { &ports.inputs } else { &ports.outputs };
        ports
            .iter()
            .position(|port| port.key == endpoint.port)
            .and_then(|index| index.try_into().ok())
    }

    pub fn output_key(&self, node: NodeId, port: u8) -> PortKey {
        self.ports
            .iter()
            .find(|ports| ports.id == node)
            .expect("resolved node ports")
            .outputs[usize::from(port)]
        .key
    }

    pub fn node(&self, id: NodeId) -> Option<&'a Node> {
        self.nodes.iter().find(|node| node.id == id).copied()
    }

    pub fn instance(&self, node: NodeId) -> u32 {
        self.instances
            .iter()
            .find(|&&(id, _)| id == node)
            .expect("resolved plugin instance")
            .1
    }

    pub fn source_of(&self, node: NodeId, port: u8) -> Option<(NodeId, u8)> {
        self.links
            .iter()
            .find(|link| link.to == node && link.to_port == port)
            .map(|link| (link.from, link.from_port))
    }

    pub fn can_connect(&self, from: NodeId, output: u8, to: NodeId, input: u8) -> bool {
        let output = self
            .ports
            .iter()
            .find(|ports| ports.id == from)
            .and_then(|ports| ports.outputs.get(usize::from(output)));
        let input = self
            .ports
            .iter()
            .find(|ports| ports.id == to)
            .and_then(|ports| ports.inputs.get(usize::from(input)));
        from != to
            && match (output.map(|p| p.ty), input.map(|p| p.ty)) {
                (Some(PortType::Audio { .. }), Some(PortType::Audio { .. })) => true,
                (Some(a), Some(b)) => a == b,
                _ => false,
            }
    }
}
