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

fn descriptors(inputs: &[u16], outputs: &[u16]) -> plugin_host::IoLayout {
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
    plugin_host::IoLayout {
        inputs: buses(inputs),
        outputs: buses(outputs),
        ..Default::default()
    }
}

fn native_layout(inputs: &[u16], outputs: &[u16]) -> PluginPorts {
    PluginPorts::from_layout(&descriptors(inputs, outputs), 0).unwrap()
}

fn note_layout(ids: &[Option<u32>]) -> plugin_host::IoLayout {
    plugin_host::IoLayout {
        note_inputs: ids
            .iter()
            .map(|&id| plugin_host::NoteInput {
                id,
                routable: true,
                ..Default::default()
            })
            .collect(),
        ..descriptors(&[2], &[2])
    }
}

/// Extra buses appear only on request, after existing parameter rows, even with gaps.
#[test]
fn note_sockets_preserve_the_first_input_and_native_ordinals() {
    let mut native = note_layout(&[None; 4]);
    native.note_inputs[2].routable = false;
    let mut ports = PluginPorts::from_layout(&native, 0).unwrap();
    assert!(ports.add_param(17, "Gain"));
    let original = NodeKind::Plugin(Plugin {
        ports: ports.clone(),
    })
    .input_ports();
    assert_eq!(original[1].key, audio_graph_engine::PortKey::Fixed(0));
    assert_eq!(ports.note_sockets().collect::<Vec<_>>(), [(1, 0)]);
    assert!(
        serde_json::to_value(&ports)
            .unwrap()
            .get("note_inputs")
            .is_none()
    );
    assert!(!ports.show_note_input(0));
    assert!(!ports.show_note_input(2));
    assert!(ports.show_note_input(3));
    assert!(!ports.show_note_input(3));
    assert_eq!(ports.note_sockets().collect::<Vec<_>>(), [(1, 0), (3, 3)]);
    let inputs = NodeKind::Plugin(Plugin {
        ports: ports.clone(),
    })
    .input_ports();
    assert_eq!(&inputs[..3], original.as_slice());
    assert_eq!(inputs[3].name, "notes 4");
    let reduced = note_layout(&[None; 3]);
    assert!(!ports.matches_native_layout(&reduced));
    let hidden = ports
        .refreshed(PluginPorts::from_layout(&reduced, 0).unwrap())
        .unwrap();
    assert_eq!(hidden.note_sockets().collect::<Vec<_>>(), [(1, 0)]);
    native.note_inputs[0].routable = false;
    let recovered = hidden
        .refreshed(PluginPorts::from_layout(&native, 0).unwrap())
        .unwrap();
    assert_eq!(recovered.note_sockets().collect::<Vec<_>>(), [(3, 3)]);
    assert_eq!(recovered.note_inputs, ports.note_inputs);
    assert!(recovered.matches_native_layout(&native));
}

/// A CLAP port's wire survives a reordering, an unavailable period and reuse of its old index.
#[test]
fn additional_note_wires_follow_native_ids_across_saves() {
    let child_layout = |ids: &[u32]| {
        let native = note_layout(&ids.iter().copied().map(Some).collect::<Vec<_>>());
        PluginPorts::from_layout(&native, 0).unwrap()
    };
    let mut ports = child_layout(&[1, 90_000]);
    assert!(ports.show_note_input(1));
    let mut graph = Graph::new();
    let child = plugin(&mut graph, ports);
    let notes = graph.add(NodeKind::NoteIn, [0.0; 2]);
    assert!(graph.connect_at(notes, 0, child, 2));
    let saved = graph.links.clone();

    // The first input remains positional. A selected port moving there must not sound twice.
    graph
        .update_plugin_ports(child, child_layout(&[90_000, 73]))
        .unwrap();
    assert_eq!(graph.pending_link_count(child), 1);
    let NodeKind::Plugin(node) = &mut graph.node_mut(child).unwrap().kind else {
        unreachable!()
    };
    assert!(node.ports.show_note_input(1));
    assert!(graph.connect_at(notes, 0, child, 2));
    graph = round_trip(graph);
    let visible = graph.node(child).unwrap().kind.input_ports()[2].key;
    assert!(graph.remove_input(child, visible));
    assert_eq!(graph.links, saved);

    graph
        .update_plugin_ports(child, child_layout(&[1, 73, 90_000]))
        .unwrap();
    assert_eq!(graph.pending_link_count(child), 0);
    assert_eq!(graph.links, saved);
    let NodeKind::Plugin(node) = &graph.node(child).unwrap().kind else {
        unreachable!()
    };
    assert_eq!(
        node.ports.note_sockets().collect::<Vec<_>>(),
        [(1, 0), (2, 2)]
    );
}

/// A hidden note row retains its identity but cannot overflow the socket bank on return.
#[test]
fn extra_note_inputs_share_the_input_limit() {
    let full = || PluginPorts::from_layout(&note_layout(&[None; 3]), 0).unwrap();
    let mut ports = full();
    for id in 0..253 {
        assert!(ports.add_param(id, "Gain"));
    }
    assert!(ports.show_note_input(1));
    assert_eq!(ports.note_sockets().last(), Some((255, 1)));
    assert!(!ports.show_note_input(2));
    assert!(!ports.add_param(254, "overflow"));

    let mut hidden = ports.refreshed(layout(1, 1, true)).unwrap();
    assert!(hidden.add_param(254, "now visible"));
    assert!(hidden.refreshed(full()).is_err());
    let mut exhausted = full();
    exhausted.next_row_id = u32::MAX;
    assert!(!exhausted.show_note_input(1));
}

/// Stored note rows and native descriptors must each identify one unambiguous destination.
#[test]
fn malformed_note_inputs_are_rejected() {
    assert!(PluginPorts::from_layout(&note_layout(&[Some(7), Some(7)]), 0).is_err());
    let mut ports =
        PluginPorts::from_layout(&note_layout(&[Some(0), Some(7), Some(8)]), 0).unwrap();
    assert!(ports.show_note_input(1));
    assert!(ports.show_note_input(2));
    for bus in [0, 1, u16::MAX] {
        let mut invalid = ports.clone();
        invalid.note_inputs[1].bus = bus;
        assert!(invalid.validate().is_err());
    }
    let mut duplicated = ports.clone();
    duplicated.note_inputs[1].native_id = Some(7);
    assert!(duplicated.validate().is_err());
    ports.note_inputs[0].id = ports.audio_in[0].id;
    assert!(ports.validate().is_err());
}

/// A metadata-only refresh can skip rebuilding ports exactly when the persisted configuration would be identical.
#[test]
fn native_layout_comparison_agrees_with_refresh() {
    fn check(ports: &PluginPorts, layout: &plugin_host::IoLayout, expected: bool) {
        let discovered = PluginPorts::from_layout(layout, ports.latency).unwrap();
        assert_eq!(ports.refreshed(discovered).unwrap() == *ports, expected);
        assert_eq!(ports.matches_native_layout(layout), expected);
    }

    let mut ports = native_layout(&[2, 0, 8], &[12, 0, 2]);
    ports.add_param(99, "kept");
    assert!(ports.show_output(2));
    let mut renamed = descriptors(&[2, 0, 4], &[8, 0, 2]);
    renamed.inputs[0].name = "renamed".into();
    renamed.outputs[0].is_aux = true;
    check(&ports, &renamed, true);
    renamed.note_inputs.push(Default::default());
    check(&ports, &renamed, false);
    check(&ports, &descriptors(&[1, 0, 2], &[2, 0, 2]), false);
    check(&ports, &descriptors(&[2, 0, 2], &[2, 0]), false);
    check(&ports, &descriptors(&[2, 0, 2, 0], &[2, 0, 2]), false);
    let reduced = descriptors(&[2], &[2, 0]);
    check(&ports, &reduced, false);
    let mut historical = ports
        .refreshed(PluginPorts::from_layout(&reduced, 0).unwrap())
        .unwrap();
    historical.audio_in[2].bus = 42;
    check(&historical, &reduced, true);
    check(&historical, &descriptors(&[2, 0, 0], &[2, 0]), false);
    historical.audio_in.swap(1, 2);
    check(&historical, &reduced, false);
    ports.outputs.clear();
    check(&ports, &descriptors(&[2, 0, 2], &[2, 0, 2]), false);
    let empty = PluginPorts::default();
    check(&empty, &descriptors(&[], &[]), true);
    check(&empty, &descriptors(&[0], &[]), false);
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
                uuid: node.uuid,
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

    graph
        .update_plugin_ports(child, layout(3, 1, false))
        .unwrap();
    assert_eq!(graph.source_at(child, 0), Some((audio, 0)));
    assert_eq!(graph.source_at(child, 3), Some((a, 0)));
    assert_eq!(graph.source_at(child, 4), Some((b, 0)));
    assert_eq!(graph.pending_link_count(child), 1);

    graph
        .update_plugin_ports(child, layout(0, 1, false))
        .unwrap();
    assert_eq!(graph.source_at(child, 0), Some((a, 0)));
    assert_eq!(graph.source_at(child, 1), Some((b, 0)));
    assert_eq!(graph.pending_link_count(child), 2);
    graph = round_trip(graph);
    graph
        .update_plugin_ports(child, layout(1, 1, true))
        .unwrap();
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
        graph
            .update_plugin_ports(source, layout(0, 1, false))
            .unwrap();
        assert_eq!(graph.source_at(out, 0), Some((source, 0)));
        graph
            .update_plugin_ports(sink, layout(0, 1, false))
            .unwrap();
        graph = round_trip(graph);
        let changes = [(source, layout(0, 3, false)), (sink, layout(2, 1, false))];
        for index in if output_first { [0, 1] } else { [1, 0] } {
            graph
                .update_plugin_ports(changes[index].0, changes[index].1.clone())
                .unwrap();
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
        graph
            .update_plugin_ports(source, layout(0, 0, false))
            .unwrap();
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
        graph
            .update_plugin_ports(source, layout(0, 1, false))
            .unwrap();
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
    graph.update_plugin_ports(sink, layout(0, 1, true)).unwrap();
    graph.connect_at(notes, 0, sink, 0);
    graph
        .update_plugin_ports(sink, layout(0, 1, false))
        .unwrap();
    let key = graph.node(sink).unwrap().kind.input_ports()[0].key;
    assert!(graph.remove_input(sink, key));
    graph.update_plugin_ports(sink, layout(0, 1, true)).unwrap();
    assert_eq!(graph.source_at(sink, 0), Some((notes, 0)));
    assert_eq!(graph.source_at(sink, 1), Some((source, 0)));

    let mut ports = layout(0, 3, false);
    ports.outputs.clear();
    for bus in [2, 0, 1] {
        ports.show_output(bus);
    }
    let child = plugin(&mut graph, ports);
    graph
        .update_plugin_ports(child, layout(0, 2, false))
        .unwrap();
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
    graph
        .update_plugin_ports(source, layout(0, 0, false))
        .unwrap();
    assert_eq!(graph.pending_link_count(source), 1);
    let key = graph.node(sink).unwrap().kind.input_ports()[0].key;
    assert!(graph.remove_input(sink, key));
    graph
        .update_plugin_ports(source, layout(0, 1, false))
        .unwrap();
    assert_eq!(graph.source_at(sink, 0), Some((source, 0)));

    let mut ports = layout(0, 2, false);
    ports.outputs.clear();
    for bus in [0, 1] {
        ports.show_output(bus);
    }
    let source = plugin(&mut graph, ports);
    let sink = plugin(&mut graph, layout(1, 1, false));
    graph.connect_at(source, 1, sink, 0);
    graph
        .update_plugin_ports(sink, layout(0, 1, false))
        .unwrap();
    let key = graph.node(source).unwrap().kind.output_ports()[0].key;
    assert!(graph.remove_output(source, key));
    graph
        .update_plugin_ports(sink, layout(1, 1, false))
        .unwrap();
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
    graph
        .update_plugin_ports(child, native_layout(&[2, 1, 2], &[2]))
        .unwrap();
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
    graph
        .update_plugin_ports(child, native_layout(&[], &[2, 1, 2]))
        .unwrap();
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

/// The local port index covers exactly 256 currently available sockets in one direction.
#[test]
fn exposed_inputs_include_notes_and_parameters_but_skip_unavailable_buses() {
    let all_audio = PluginPorts::new(&[1; 256], &[], false, 0);
    assert!(all_audio.is_ok());
    assert!(PluginPorts::new(&[1; 257], &[], false, 0).is_err());
    assert!(PluginPorts::new(&[1; 256], &[], true, 0).is_err());
    let mut native = plugin_host::IoLayout {
        inputs: (0..256)
            .map(|i| plugin_host::BusInfo {
                name: String::new(),
                is_aux: i != 0,
                channels: 1,
            })
            .collect(),
        ..Default::default()
    };
    assert!(PluginPorts::validate_native_layout(&native).is_ok());
    native.note_inputs.push(Default::default());
    assert!(PluginPorts::validate_native_layout(&native).is_err());

    let mut widths = vec![0; 511];
    widths.push(2);
    let mut ports = PluginPorts::new(&widths, &[2], true, 0).unwrap();
    for id in 0..254 {
        assert!(ports.add_param(id, "exposed"));
    }
    let original = ports.clone();
    assert!(!ports.add_param(254, "overflow"));
    assert_eq!(ports, original);
    #[cfg(feature = "ui")]
    assert!(
        NodeKind::Plugin(Plugin {
            ports: ports.clone()
        })
        .add_input_label()
        .is_none()
    );
    let mut graph = Graph::new();
    let child = plugin(&mut graph, ports);
    let too_many = PluginPorts::new(&[2, 2], &[2], true, 0).unwrap();
    let before = graph.clone();
    assert!(graph.update_plugin_ports(child, too_many).is_err());
    assert_eq!(graph, before);

    let NodeKind::Plugin(node) = &mut graph.node_mut(child).unwrap().kind else {
        unreachable!()
    };
    let mut extra = node.ports.params[0].clone();
    extra.row_id = audio_graph_engine::RowId(node.ports.next_row_id);
    node.ports.next_row_id += 1;
    node.ports.params.push(extra);
    assert!(node.ports.validate().is_err());
    assert!(matches!(
        audio_graph_engine::compile(
            &graph,
            audio_graph_engine::CompileEnv {
                slot_count: 0,
                instances: &[(child, 0)]
            }
        ),
        Err(audio_graph_engine::CompileError::TooLarge {
            what: "ports in one direction",
            limit: 256
        })
    ));
}

/// Hidden output selections keep their identities and become countable only when their buses return.
#[test]
fn only_visible_output_rows_consume_socket_capacity() {
    let mut ports = PluginPorts::new(&[], &[2; 512], false, 0).unwrap();
    for bus in 1..256 {
        assert!(ports.show_output(bus));
    }
    let before = ports.clone();
    assert!(!ports.show_output(256));
    assert_eq!(ports, before);
    #[cfg(feature = "ui")]
    assert!(
        NodeKind::Plugin(Plugin {
            ports: ports.clone()
        })
        .add_output_label()
        .is_none()
    );

    let mut widths = [2; 512];
    widths[..256].fill(0);
    let mut hidden = ports
        .refreshed(PluginPorts::new(&[], &widths, false, 0).unwrap())
        .unwrap();
    assert!(hidden.shown_outputs().is_empty());
    for bus in 256..512 {
        assert!(hidden.show_output(bus));
    }
    assert_eq!(hidden.outputs.len(), 512);
    hidden.validate().unwrap();
    let restored: PluginPorts =
        serde_json::from_value(serde_json::to_value(&hidden).unwrap()).unwrap();
    restored.validate().unwrap();
    assert!(
        restored
            .refreshed(PluginPorts::new(&[], &[2; 512], false, 0).unwrap())
            .is_err()
    );
    let first_half = restored
        .refreshed(PluginPorts::new(&[], &[2; 256], false, 0).unwrap())
        .unwrap();
    assert_eq!(first_half.outputs[..256], ports.outputs);
    assert_eq!(first_half.shown_outputs(), ports.shown_outputs());
}

/// Refresh reserves every new row together and still reuses known rows after the last identity is allocated.
#[test]
fn refresh_at_the_row_limit_preserves_the_graph_and_never_reassigns_a_wire() {
    use audio_graph_engine::PortKey;
    let mut ports = PluginPorts::new(&[2], &[], false, 0).unwrap();
    ports.next_row_id = u32::MAX - 1;
    let mut graph = Graph::default_patch();
    let child = plugin(&mut graph, ports);
    let input = graph.node(child).unwrap().kind.input_ports()[0].key;
    assert!(graph.connect(0, PortKey::Fixed(0), child, input));
    let before = graph.clone();
    let two_new_rows = PluginPorts::new(&[1, 2], &[2], true, 7).unwrap();
    assert!(
        graph
            .update_plugin_ports(child, two_new_rows)
            .unwrap_err()
            .contains("identities exhausted")
    );
    assert_eq!(graph, before);

    let one_new_row = PluginPorts::new(&[2], &[2, 2], false, 0).unwrap();
    assert_eq!(
        graph.update_plugin_ports(child, one_new_row.clone()),
        Ok(true)
    );
    let NodeKind::Plugin(node) = &graph.node(child).unwrap().kind else {
        unreachable!()
    };
    assert_eq!(node.ports.outputs[0].id.0, u32::MAX - 1);
    assert_eq!(node.ports.next_row_id, u32::MAX);
    let mut exhausted = node.ports.clone();
    assert!(!exhausted.add_param(1, "unavailable"));
    assert!(!exhausted.show_output(1));
    assert_eq!(exhausted, node.ports);
    assert_eq!(
        graph.update_plugin_ports(child, one_new_row.clone()),
        Ok(false)
    );
    assert_eq!(
        graph.update_plugin_ports(child, PluginPorts::default()),
        Ok(true)
    );
    assert_eq!(graph.pending_link_count(child), 1);
    assert_eq!(graph.update_plugin_ports(child, one_new_row), Ok(true));
    assert_eq!(graph.pending_link_count(child), 0);
    assert_eq!(graph.links, before.links);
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
    graph
        .update_plugin_ports(child, native_layout(&[], &[2, 0, 2]))
        .unwrap();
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
    graph
        .update_plugin_ports(child, native_layout(&[], &[2, 1, 2]))
        .unwrap();
    assert_eq!(
        graph.node(child).unwrap().kind.output_ports()[1].key,
        selected
    );
    assert_eq!(graph.pending_link_count(child), 0);
    assert_eq!(graph.links, links);
}
