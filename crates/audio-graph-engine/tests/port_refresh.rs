mod support;
use audio_graph_engine::{
    AudioIn, AudioOut, Constant, Graph, NodeId, NodeKind, Plugin, PluginPorts,
};
use support::ConnectByIndex;

fn plugin(graph: &mut Graph, ports: PluginPorts) -> NodeId {
    graph.add(NodeKind::Plugin(Plugin { ports }), [0.0; 2])
}

fn layout(inputs: usize, outputs: usize, notes: bool) -> PluginPorts {
    PluginPorts::new(&vec![2; inputs], &vec![2; outputs], notes, 0).unwrap()
}

fn native_layout(inputs: &[u16], outputs: &[u16]) -> PluginPorts {
    let buses = |widths: &[u16]| {
        widths
            .iter()
            .enumerate()
            .map(|(index, &channels)| plugin_host::BusInfo {
                name: format!("bus {index}"),
                channels,
                is_aux: index != 0,
            })
            .collect()
    };
    PluginPorts::from_layout(
        &plugin_host::IoLayout {
            inputs: buses(inputs),
            outputs: buses(outputs),
            ..Default::default()
        },
        0,
    )
    .unwrap()
}

fn round_trip(graph: Graph) -> Graph {
    let nodes = graph
        .nodes
        .iter()
        .map(|node| {
            let kind = match &node.kind {
                NodeKind::Plugin(plugin) => NodeKind::Plugin(Plugin {
                    ports: serde_json::from_str(&serde_json::to_string(&plugin.ports).unwrap())
                        .unwrap(),
                }),
                kind => audio_graph_engine::decode_node_data(
                    audio_graph_engine::encode_node_data(kind).unwrap(),
                )
                .unwrap(),
            };
            audio_graph_engine::Node {
                id: node.id,
                pos: node.pos,
                always_on: node.always_on,
                kind,
            }
        })
        .collect();
    let links = serde_json::from_str(&serde_json::to_string(&graph.links).unwrap()).unwrap();
    Graph::from_parts(nodes, links, graph.next_node_id()).unwrap()
}

/// Native bus and note changes cannot retarget a wire to a different parameter row.
#[test]
fn inputs_follow_their_roles_through_layout_changes() {
    let mut graph = Graph::new();
    let mut ports = layout(1, 1, true);
    ports.add_param(7, "first");
    ports.add_param(7, "second");
    let child = plugin(&mut graph, ports);
    let audio = graph.add(
        NodeKind::AudioIn(AudioIn {
            bus: 0,
            channels: 2,
        }),
        [0.0; 2],
    );
    let notes = graph.add(NodeKind::NoteIn, [0.0; 2]);
    let a = graph.add(NodeKind::Constant(Constant { value: 0.25 }), [0.0; 2]);
    let b = graph.add(NodeKind::Constant(Constant { value: 0.75 }), [0.0; 2]);
    graph.connect_at(audio, 0, child, 0);
    graph.connect_at(notes, 0, child, 1);
    graph.connect_at(a, 0, child, 2);
    graph.connect_at(b, 0, child, 3);

    graph.update_plugin_ports(child, layout(3, 1, false));
    assert_eq!(graph.source_at(child, 0), Some((audio, 0)));
    assert_eq!(graph.source_at(child, 3), Some((a, 0)));
    assert_eq!(graph.source_at(child, 4), Some((b, 0)));
    assert_eq!(graph.pending_link_count(child), 1);

    graph.update_plugin_ports(child, layout(0, 1, false));
    assert_eq!(graph.source_at(child, 0), Some((a, 0)));
    assert_eq!(graph.source_at(child, 1), Some((b, 0)));
    assert_eq!(graph.pending_link_count(child), 2);
    graph = round_trip(graph);
    graph.update_plugin_ports(child, layout(1, 1, true));
    for (port, source) in [audio, notes, a, b].into_iter().enumerate() {
        assert_eq!(graph.source_at(child, port as u8), Some((source, 0)));
    }
    assert_eq!(graph.pending_link_count(child), 0);
}

/// Both ends can disappear independently and recover in either order after a save.
#[test]
fn missing_buses_recover_without_repointing_surviving_outputs() {
    for output_first in [false, true] {
        let mut graph = Graph::new();
        let mut ports = layout(0, 3, false);
        ports.outputs.clear();
        for bus in [2, 0] {
            ports.show_output(bus);
        }
        let source = plugin(&mut graph, ports);
        let sink = plugin(&mut graph, layout(2, 1, false));
        let out = graph.add(
            NodeKind::AudioOut(AudioOut {
                bus: 0,
                channels: 2,
            }),
            [0.0; 2],
        );
        graph.connect_at(source, 0, sink, 1);
        graph.connect_at(source, 1, out, 0);
        graph.update_plugin_ports(source, layout(0, 1, false));
        assert_eq!(graph.source_at(out, 0), Some((source, 0)));
        graph.update_plugin_ports(sink, layout(0, 1, false));
        graph = round_trip(graph);
        let changes = [(source, layout(0, 3, false)), (sink, layout(2, 1, false))];
        for index in if output_first { [0, 1] } else { [1, 0] } {
            graph.update_plugin_ports(changes[index].0, changes[index].1.clone());
        }
        assert_eq!(graph.source_at(sink, 1), Some((source, 0)));
        assert_eq!(graph.source_at(out, 0), Some((source, 1)));
        assert_eq!(graph.pending_link_count(source), 0);
    }
}

/// Replacing, deleting, or disconnecting the surviving end cancels a pending wire.
#[test]
fn user_edits_cancel_pending_connections() {
    for action in 0..4 {
        let mut graph = Graph::new();
        let source = plugin(&mut graph, layout(0, 1, false));
        let sink = plugin(&mut graph, layout(1, 1, false));
        graph.connect_at(source, 0, sink, 0);
        graph.update_plugin_ports(source, layout(0, 0, false));
        assert_eq!(graph.pending_link_count(source), 1);
        match action {
            0 => graph.disconnect_at(sink, 0),
            1 => graph.discard_pending_links(sink),
            2 => graph.remove(sink),
            _ => {
                let new = plugin(&mut graph, layout(0, 1, false));
                graph.connect_at(new, 0, sink, 0);
            }
        }
        graph.update_plugin_ports(source, layout(0, 1, false));
        assert_eq!(graph.pending_link_count(source), 0);
        assert!(graph.links.iter().all(|link| link.from.node != source));
    }
}

/// Removing visible sockets does not remove a different socket hidden by native metadata.
#[test]
fn removing_sockets_updates_pending_endpoints() {
    let mut graph = Graph::new();
    let source = graph.add(NodeKind::Constant(Constant { value: 0.5 }), [0.0; 2]);
    let mut ports = layout(0, 1, false);
    for id in 0..2 {
        ports.add_param(id, String::new());
    }
    let sink = plugin(&mut graph, ports);
    graph.connect_at(source, 0, sink, 1);
    let notes = graph.add(NodeKind::NoteIn, [0.0; 2]);
    graph.update_plugin_ports(sink, layout(0, 1, true));
    graph.connect_at(notes, 0, sink, 0);
    graph.update_plugin_ports(sink, layout(0, 1, false));
    let key = graph.node(sink).unwrap().kind.input_ports()[0].key;
    assert!(graph.remove_input(sink, key));
    graph.update_plugin_ports(sink, layout(0, 1, true));
    assert_eq!(graph.source_at(sink, 0), Some((notes, 0)));
    assert_eq!(graph.source_at(sink, 1), Some((source, 0)));

    let mut ports = layout(0, 3, false);
    ports.outputs.clear();
    for bus in [2, 0, 1] {
        ports.show_output(bus);
    }
    let child = plugin(&mut graph, ports);
    graph.update_plugin_ports(child, layout(0, 2, false));
    let key = graph.node(child).unwrap().kind.output_ports()[0].key;
    assert!(graph.remove_output(child, key));
    let NodeKind::Plugin(plugin) = &graph.node(child).unwrap().kind else {
        unreachable!()
    };
    assert_eq!(
        plugin
            .ports
            .outputs
            .iter()
            .map(|row| row.bus)
            .collect::<Vec<_>>(),
        vec![2, 1]
    );
}

/// A pending wire follows socket removal at its available end, just like an active wire.
#[test]
fn pending_wires_follow_socket_removal_at_either_end() {
    use audio_graph_engine::Mix;
    let mut graph = Graph::new();
    let source = plugin(&mut graph, layout(0, 1, false));
    let sink = graph.add(NodeKind::Mix(Mix::new(2, vec![0.0; 2])), [0.0; 2]);
    graph.connect_at(source, 0, sink, 2);
    graph.update_plugin_ports(source, layout(0, 0, false));
    assert_eq!(graph.pending_link_count(source), 1);
    let key = graph.node(sink).unwrap().kind.input_ports()[0].key;
    assert!(graph.remove_input(sink, key));
    graph.update_plugin_ports(source, layout(0, 1, false));
    assert_eq!(graph.source_at(sink, 0), Some((source, 0)));

    let mut ports = layout(0, 2, false);
    ports.outputs.clear();
    for bus in [0, 1] {
        ports.show_output(bus);
    }
    let source = plugin(&mut graph, ports);
    let sink = plugin(&mut graph, layout(1, 1, false));
    graph.connect_at(source, 1, sink, 0);
    graph.update_plugin_ports(sink, layout(0, 1, false));
    let key = graph.node(source).unwrap().kind.output_ports()[0].key;
    assert!(graph.remove_output(source, key));
    graph.update_plugin_ports(sink, layout(1, 1, false));
    assert_eq!(graph.source_at(sink, 0), Some((source, 0)));
}

/// A zero-width input preserves native bus ordinals and the later bus's saved wire.
#[test]
fn input_holes_never_become_a_different_native_bus() {
    use audio_graph_engine::{CompileEnv, PortKey, compile};
    let mut graph = Graph::default_patch();
    let ports = native_layout(&[2, 0, 2], &[2]);
    assert_eq!(
        ports.audio_in.iter().map(|row| row.bus).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
    assert_eq!(
        ports
            .audio_in
            .iter()
            .map(|row| row.channels)
            .collect::<Vec<_>>(),
        vec![2, 0, 2]
    );
    let child = plugin(&mut graph, ports);
    let key = graph.node(child).unwrap().kind.input_ports()[1].key;
    assert_eq!(
        graph.node(child).unwrap().kind.input_ports()[1].name,
        "aux 2"
    );
    graph.connect(0, PortKey::Fixed(0), child, key);
    graph.connect_at(child, 0, 1, 0);
    let saved = graph.links.clone();
    let instances = [(child, 0)];
    let env = CompileEnv {
        slot_count: 0,
        instances: &instances,
    };
    let error = compile(&graph, env).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("zero-width auxiliary input bus 1")
    );
    assert_eq!(graph.links, saved);
    graph = round_trip(graph);
    graph.update_plugin_ports(child, native_layout(&[2, 1, 2], &[2]));
    assert_eq!(graph.node(child).unwrap().kind.input_ports()[2].key, key);
    assert_eq!(graph.links, saved);
    let program = compile(&graph, env).unwrap();
    assert_eq!(program.instances()[0].input_channels, 2);
    assert_eq!(program.instances()[0].aux_inputs, vec![1, 2]);
}

/// Output selections remain native ordinals when an intervening bus returns.
#[test]
fn output_holes_preserve_the_selected_bus_and_row() {
    use audio_graph_engine::{CompileEnv, compile};
    let mut graph = Graph::default_patch();
    let mut ports = native_layout(&[], &[2, 0, 2]);
    assert_eq!(ports.audio_out, vec![2, 0, 2]);
    assert!(!ports.show_output(1));
    assert!(ports.show_output(2));
    let child = plugin(&mut graph, ports);
    let key = graph.node(child).unwrap().kind.output_ports()[1].key;
    graph.connect_at(child, 1, 1, 0);
    let saved = graph.links.clone();
    let instances = [(child, 0)];
    let env = CompileEnv {
        slot_count: 0,
        instances: &instances,
    };
    let error = compile(&graph, env).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("zero-width auxiliary output bus 1")
    );
    graph = round_trip(graph);
    graph.update_plugin_ports(child, native_layout(&[], &[2, 1, 2]));
    assert_eq!(graph.links, saved);
    assert_eq!(graph.node(child).unwrap().kind.output_ports()[1].key, key);
    let NodeKind::Plugin(node) = &graph.node(child).unwrap().kind else {
        unreachable!()
    };
    assert_eq!(node.ports.shown_outputs(), vec![0, 2]);
    let program = compile(&graph, env).unwrap();
    assert_eq!(program.instances()[0].output_channels, 2);
    assert_eq!(program.instances()[0].aux_outputs, vec![1, 2]);
}

/// A missing main bus does not promote native bus one into the main slot.
#[test]
fn a_zero_width_main_bus_keeps_auxiliary_channels_in_the_aux_slot() {
    use audio_graph_engine::{CompileEnv, compile};
    let mut graph = Graph::default_patch();
    let ports = native_layout(&[0, 2], &[0, 2]);
    assert_eq!(ports.shown_outputs(), vec![1]);
    let child = plugin(&mut graph, ports);
    let input = &graph.node(child).unwrap().kind.input_ports()[0];
    assert!(input.aux);
    assert_eq!(input.name, "sidechain");
    graph.connect_at(0, 0, child, 0);
    graph.connect_at(child, 0, 1, 0);
    let program = compile(
        &graph,
        CompileEnv {
            slot_count: 0,
            instances: &[(child, 0)],
        },
    )
    .unwrap();
    let io = &program.instances()[0];
    assert_eq!(io.input_channels, 0);
    assert_eq!(io.aux_inputs, vec![2]);
    assert_eq!(io.output_channels, 0);
    assert_eq!(io.aux_outputs, vec![2]);
}

/// An unused high native ordinal is representable without requesting that bus from the host.
#[test]
fn a_sparse_input_is_limited_only_when_routed() {
    use audio_graph_engine::{CompileEnv, CompileError, PortKey, compile};
    let mut ports = native_layout(&[2, 2], &[2]);
    ports.audio_in[1].bus = u16::MAX;
    let key = PortKey::row(ports.audio_in[1].id, 0);
    ports.validate().unwrap();
    let mut graph = Graph::default_patch();
    let child = plugin(&mut graph, ports);
    graph.connect_at(child, 0, 1, 0);
    let instances = [(child, 0)];
    let env = CompileEnv {
        slot_count: 0,
        instances: &instances,
    };
    let program = compile(&graph, env).unwrap();
    let io = &program.instances()[0];
    assert_eq!(io.input_channels, 2);
    assert!(io.aux_inputs.is_empty());
    assert!(graph.connect(0, PortKey::Fixed(0), child, key));
    assert!(matches!(
        compile(&graph, env),
        Err(CompileError::TooLarge { .. })
    ));
    assert_eq!(graph.source_of(child, key).unwrap().node, 0);
}

/// A native layout cannot wrap an unrepresentable bus number onto bus zero.
#[test]
fn native_layouts_must_fit_the_bus_ordinal() {
    let mut buses = vec![0; usize::from(u16::MAX) + 1];
    buses[usize::from(u16::MAX)] = 2;
    let ports = PluginPorts::new(&[], &buses, false, 0).unwrap();
    assert_eq!(ports.outputs[0].bus, u16::MAX);
    assert_eq!(
        NodeKind::Plugin(Plugin { ports }).output_ports()[0].name,
        "out 65536"
    );
    buses.push(2);
    assert!(PluginPorts::new(&buses, &[2], false, 0).is_err());
    assert!(PluginPorts::new(&[], &buses, false, 0).is_err());
}

/// Latencies on consecutive children cannot wrap into a shorter reported signal path.
#[test]
fn a_path_latency_must_fit_the_host_sample_count() {
    use audio_graph_engine::{CompileEnv, compile};
    let mut graph = Graph::default_patch();
    let first = plugin(
        &mut graph,
        PluginPorts::new(&[2], &[2], false, u32::MAX).unwrap(),
    );
    let last = plugin(&mut graph, PluginPorts::new(&[2], &[2], false, 1).unwrap());
    graph.connect_at(0, 0, first, 0);
    graph.connect_at(first, 0, last, 0);
    graph.connect_at(last, 0, 1, 0);
    let error = compile(
        &graph,
        CompileEnv {
            slot_count: 0,
            instances: &[(first, 0), (last, 1)],
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("path latency"));
}

/// A selected output that becomes zero-width remains saved until its native bus returns.
#[test]
fn a_zero_width_output_is_unavailable_without_losing_its_row() {
    let mut graph = Graph::default_patch();
    let mut ports = native_layout(&[], &[2, 1, 2]);
    ports.show_output(1);
    let child = plugin(&mut graph, ports);
    let selected = graph.node(child).unwrap().kind.output_ports()[1].key;
    graph.connect_at(child, 1, 1, 0);
    let links = graph.links.clone();
    graph.update_plugin_ports(child, native_layout(&[], &[2, 0, 2]));
    assert_eq!(graph.links, links);
    assert_eq!(graph.pending_link_count(child), 1);
    assert!(
        !graph
            .node(child)
            .unwrap()
            .kind
            .output_ports()
            .iter()
            .any(|port| port.key == selected)
    );
    graph = round_trip(graph);
    graph.update_plugin_ports(child, native_layout(&[], &[2, 1, 2]));
    assert_eq!(
        graph.node(child).unwrap().kind.output_ports()[1].key,
        selected
    );
    assert_eq!(graph.pending_link_count(child), 0);
    assert_eq!(graph.links, links);
}
