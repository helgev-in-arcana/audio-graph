#![allow(dead_code)]

use audio_graph_engine::{Graph, NodeId, NodeKind};

pub fn connect(graph: &mut Graph, from: NodeId, output: usize, to: NodeId, input: usize) {
    let from_port = graph.node(from).unwrap().kind.output_ports()[output].key;
    let to_port = graph.node(to).unwrap().kind.input_ports()[input].key;
    assert!(graph.connect(from, from_port, to, to_port));
}

pub fn retain_children(graph: &mut Graph) {
    graph
        .nodes
        .retain(|node| matches!(node.kind, NodeKind::Plugin(_)));
    graph.links.clear();
}
