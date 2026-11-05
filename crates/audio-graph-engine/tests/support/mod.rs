#![allow(dead_code)]

use audio_graph_engine::{
    CompileEnv, CompileError, Graph, NodeId, NodeKind, PluginPorts, PortType, Program,
};

pub fn compile(graph: &Graph, slot_count: usize) -> Result<Program, CompileError> {
    let instances: Vec<_> = graph
        .nodes
        .iter()
        .filter(|node| matches!(node.kind, NodeKind::Plugin(_)))
        .enumerate()
        .map(|(index, node)| (node.id, index as u32))
        .collect();
    audio_graph_engine::compile(
        graph,
        CompileEnv {
            slot_count,
            instances: &instances,
        },
    )
}

pub fn ports(
    inputs: Vec<u16>,
    outputs: Vec<u16>,
    shown: Vec<u16>,
    notes: bool,
    params: Vec<(u32, String)>,
    latency: u32,
) -> PluginPorts {
    let mut ports = PluginPorts::new(&inputs, &outputs, notes, latency).unwrap();
    ports.outputs.clear();
    let shown = if shown.is_empty() {
        (0..outputs.len() as u16).collect()
    } else {
        shown
    };
    for bus in shown {
        ports.show_output(bus);
    }
    for (id, name) in params {
        ports.add_param(id, name);
    }
    ports
}

pub trait ConnectByIndex {
    fn connect_at(&mut self, from: NodeId, output: u8, to: NodeId, input: u8) -> bool;
    fn source_at(&self, node: NodeId, input: u8) -> Option<(NodeId, u8)>;
    fn disconnect_at(&mut self, node: NodeId, input: u8);
    fn can_connect_at(&self, from: NodeId, output: u8, to: NodeId, input: u8) -> bool;
    fn output_type_at(&self, node: NodeId, output: u8) -> Option<PortType>;
}

impl ConnectByIndex for Graph {
    fn connect_at(&mut self, from: NodeId, output: u8, to: NodeId, input: u8) -> bool {
        let Some(output) = self
            .node(from)
            .and_then(|node| node.kind.output_ports().get(output as usize).map(|p| p.key))
        else {
            return false;
        };
        let Some(input) = self
            .node(to)
            .and_then(|node| node.kind.input_ports().get(input as usize).map(|p| p.key))
        else {
            return false;
        };
        self.connect(from, output, to, input)
    }

    fn source_at(&self, node: NodeId, input: u8) -> Option<(NodeId, u8)> {
        let key = self.node(node)?.kind.input_ports().get(input as usize)?.key;
        let source = self.source_of(node, key)?;
        let port = self
            .node(source.node)?
            .kind
            .output_ports()
            .iter()
            .position(|p| p.key == source.port)?;
        Some((source.node, port as u8))
    }

    fn disconnect_at(&mut self, node: NodeId, input: u8) {
        if let Some(key) = self
            .node(node)
            .and_then(|node| node.kind.input_ports().get(input as usize).map(|p| p.key))
        {
            self.disconnect(node, key);
        }
    }

    fn can_connect_at(&self, from: NodeId, output: u8, to: NodeId, input: u8) -> bool {
        let Some(output) = self
            .node(from)
            .and_then(|node| node.kind.output_ports().get(output as usize).map(|p| p.key))
        else {
            return false;
        };
        let Some(input) = self
            .node(to)
            .and_then(|node| node.kind.input_ports().get(input as usize).map(|p| p.key))
        else {
            return false;
        };
        self.can_connect(from, output, to, input)
    }

    fn output_type_at(&self, node: NodeId, output: u8) -> Option<PortType> {
        self.node(node)?
            .kind
            .output_ports()
            .get(output as usize)
            .map(|p| p.ty)
    }
}
