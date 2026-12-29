use audio_graph_engine::{
    AudioIn, CompileEnv, CompileError, Constant, Endpoint, Graph, KeyParam, KeyParamMode, KeySplit,
    KeySwitch, KeySwitchMode, Link, Mix, NodeKind, NoteGate, NoteMerge, Plugin, PluginPorts,
    PortKey, PortType, Switch, UnresolvedLink, UnresolvedReason, compile, decode_node_data,
    encode_node_data,
};

fn keys(kind: &NodeKind, input: bool) -> Vec<PortKey> {
    let ports = if input {
        kind.input_ports()
    } else {
        kind.output_ports()
    };
    ports.into_iter().map(|port| port.key).collect()
}

fn reload(kind: &NodeKind) -> NodeKind {
    match kind {
        NodeKind::Plugin(plugin) => NodeKind::Plugin(Plugin {
            ports: serde_json::from_str(&serde_json::to_string(&plugin.ports).unwrap()).unwrap(),
        }),
        kind => decode_node_data(encode_node_data(kind).unwrap()).unwrap(),
    }
}

/// Every editable row keeps its surviving connection through deletion, reload, and insertion.
#[test]
fn all_dynamic_nodes_keep_row_identity() {
    let mut plugin_ports = PluginPorts::new(&[], &[2], false, 0).unwrap();
    plugin_ports.add_param(7, "same parameter");
    plugin_ports.add_param(7, "another row");
    let cases = [
        (NodeKind::Mix(Mix::new(2, [0.0, -6.0])), true, 1, 3),
        (
            NodeKind::Switch(Switch::new(0.0, [(1.0, 0.5), (2.0, 1.0)])),
            true,
            2,
            3,
        ),
        (
            NodeKind::KeySwitch(KeySwitch::new(KeySwitchMode::Select, [24, 25], true)),
            false,
            0,
            1,
        ),
        (
            NodeKind::KeyParam(KeyParam::new(
                KeyParamMode::Select,
                [(24, 0.0), (25, 1.0)],
                true,
            )),
            true,
            1,
            2,
        ),
        (NodeKind::KeySplit(KeySplit::new([64, 32])), false, 1, 2),
        (NodeKind::NoteMerge(NoteMerge::new(3)), true, 0, 1),
        (
            NodeKind::Plugin(Plugin {
                ports: plugin_ports,
            }),
            true,
            0,
            1,
        ),
    ];
    for (kind, input, remove, keep) in cases {
        let mut graph = Graph::new();
        let ports = if input {
            kind.input_ports()
        } else {
            kind.output_ports()
        };
        let removed_key = ports[remove].key;
        let surviving_key = ports[keep].key;
        let ty = ports[keep].ty;
        let node = graph.add(kind, [0.0; 2]);
        let other_kind = if input {
            match ty {
                PortType::Param => NodeKind::Constant(Constant { value: 0.5 }),
                PortType::Note => NodeKind::NoteIn,
                PortType::Audio { channels } => NodeKind::AudioIn(AudioIn { bus: 0, channels }),
            }
        } else {
            NodeKind::NoteGate(NoteGate {
                threshold: 0.5,
                invert: false,
            })
        };
        let other = graph.add(other_kind, [0.0; 2]);
        if input {
            assert!(graph.connect(other, PortKey::Fixed(0), node, surviving_key));
        } else {
            assert!(graph.connect(node, surviving_key, other, PortKey::Fixed(0)));
        }
        let links = graph.links.clone();
        let node_kind = &mut graph.node_mut(node).unwrap().kind;
        match node_kind {
            NodeKind::Mix(node) => node.rows.reverse(),
            NodeKind::Switch(node) => node.cases.reverse(),
            NodeKind::KeySwitch(node) => node.rows.reverse(),
            NodeKind::KeyParam(node) => node.rows.reverse(),
            NodeKind::KeySplit(node) => node.bands.reverse(),
            NodeKind::NoteMerge(node) => node.inputs.reverse(),
            NodeKind::Plugin(node) => node.ports.params.reverse(),
            _ => unreachable!(),
        }
        assert_eq!(graph.links, links);
        if input {
            assert!(graph.remove_input(node, removed_key));
        } else {
            assert!(graph.remove_output(node, removed_key));
        }
        let links = graph.links.clone();
        let restored = reload(&graph.node(node).unwrap().kind);
        graph.node_mut(node).unwrap().kind = restored;
        if input {
            graph.add_input(node);
        } else {
            graph.add_output(node);
        }
        let after = keys(&graph.node(node).unwrap().kind, input);
        assert!(after.contains(&surviving_key));
        assert!(!after.contains(&removed_key));
        assert_eq!(graph.links, links);
    }
}

/// Changing a parameter selection or row order does not change the row's endpoint.
#[test]
fn plugin_parameter_targets_are_separate_from_row_identity() {
    let mut ports = PluginPorts::new(&[2], &[2, 2], false, 0).unwrap();
    ports.add_param(7, "one");
    ports.add_param(9, "two");
    let mut graph = Graph::new();
    let source = graph.add(NodeKind::Constant(Constant { value: 0.5 }), [0.0; 2]);
    let plugin = graph.add(NodeKind::Plugin(Plugin { ports }), [0.0; 2]);
    let key = graph.node(plugin).unwrap().kind.input_ports()[1].key;
    graph.connect(source, PortKey::Fixed(0), plugin, key);
    let NodeKind::Plugin(settings) = &mut graph.node_mut(plugin).unwrap().kind else {
        unreachable!()
    };
    settings.ports.params[0].id = 11;
    settings.ports.params.swap(0, 1);
    assert_eq!(graph.node(plugin).unwrap().kind.input_ports()[2].key, key);
    let program = compile(
        &graph,
        CompileEnv {
            slot_count: 0,
            instances: &[(plugin, 7)],
        },
    )
    .unwrap();
    // An unused audio output prunes the node until it is explicitly retained.
    assert!(program.param_targets().is_empty());
    graph.node_mut(plugin).unwrap().always_on = true;
    let program = compile(
        &graph,
        CompileEnv {
            slot_count: 0,
            instances: &[(plugin, 7)],
        },
    )
    .unwrap();
    assert_eq!(program.param_targets()[0].instance, 7);
    assert_eq!(program.param_targets()[0].param, 11);
}

/// Missing always-on children cannot block an unrelated runnable path.
#[test]
fn a_missing_always_on_child_has_no_runtime_assignment() {
    let mut graph = Graph::default_patch();
    let missing = graph.add(
        NodeKind::Plugin(Plugin {
            ports: PluginPorts::new(&[2], &[2], false, 0).unwrap(),
        }),
        [0.0; 2],
    );
    graph.node_mut(missing).unwrap().always_on = true;
    let input = graph.node(missing).unwrap().kind.input_ports()[0].key;
    graph.connect(0, PortKey::Fixed(0), missing, input);
    let links = graph.links.clone();
    let program = compile(
        &graph,
        CompileEnv {
            slot_count: 0,
            instances: &[],
        },
    )
    .unwrap();
    assert!(program.instances().is_empty());
    assert!(!program.is_empty());
    assert_eq!(program.unresolved_links().len(), 1);
    assert_eq!(graph.links, links);

    let NodeKind::Plugin(plugin) = &mut graph.node_mut(missing).unwrap().kind else {
        unreachable!()
    };
    plugin.ports.audio_in[0].channels = (audio_graph_engine::MAX_CHANNELS + 1) as u16;
    let unavailable = compile(
        &graph,
        CompileEnv {
            slot_count: 0,
            instances: &[],
        },
    )
    .unwrap();
    assert!(!unavailable.is_empty());
    assert_eq!(unavailable.unresolved_links(), program.unresolved_links());
    assert!(matches!(
        compile(
            &graph,
            CompileEnv {
                slot_count: 0,
                instances: &[(missing, 0)]
            }
        ),
        Err(CompileError::TooLarge {
            what: "channels on one audio port",
            ..
        })
    ));
}

/// A missing socket does not permit multiple sources or a self-link to claim it.
#[test]
fn invalid_wiring_is_rejected_even_when_the_socket_is_unavailable() {
    let missing = Endpoint::new(1, PortKey::Fixed(99));
    let raw = [
        vec![
            Link {
                from: Endpoint::new(0, PortKey::Fixed(0)),
                to: missing,
            },
            Link {
                from: Endpoint::new(0, PortKey::Fixed(1)),
                to: missing,
            },
        ],
        vec![Link {
            from: Endpoint::new(1, PortKey::Fixed(0)),
            to: missing,
        }],
    ];
    for links in raw {
        let mut graph = Graph::default_patch();
        graph.links = links;
        assert!(Graph::from_parts(graph.nodes.clone(), graph.links.clone(), 2).is_err());
        assert!(matches!(
            compile(
                &graph,
                CompileEnv {
                    slot_count: 0,
                    instances: &[]
                }
            ),
            Err(CompileError::InvalidGraph { .. })
        ));
    }
}

/// A single wire waiting for a missing socket survives import while its independent path runs.
#[test]
fn a_missing_socket_is_a_recoverable_link() {
    let graph = Graph::default_patch();
    let mut links = graph.links;
    links.push(Link {
        from: Endpoint::new(0, PortKey::Fixed(0)),
        to: Endpoint::new(1, PortKey::Fixed(99)),
    });
    let graph = Graph::from_parts(graph.nodes, links.clone(), 2).unwrap();
    let program = compile(
        &graph,
        CompileEnv {
            slot_count: 0,
            instances: &[],
        },
    )
    .unwrap();
    assert!(!program.is_empty());
    assert_eq!(
        program.unresolved_links(),
        &[UnresolvedLink {
            link_index: 1,
            reason: UnresolvedReason::MissingPort,
        }]
    );
    assert_eq!(graph.links, links);
}

/// A detached row cannot close a feedback loop or displace the active row beside it.
#[test]
fn detached_parameter_wires_are_unresolved_until_reassigned() {
    use audio_graph_engine::{EnvelopeFollower, PluginIdentity};

    let mut graph = Graph::default_patch();
    let mut ports = PluginPorts::new(&[2, 2], &[2], true, 0).unwrap();
    assert!(ports.add_param(7, "Old gain"));
    assert!(ports.add_param(9, "Current gain"));
    ports.params[0].detached_from = Some(PluginIdentity {
        format: plugin_host::Format::Clap,
        plugin_id: "old".into(),
    });
    let old = PortKey::row(ports.params[0].row_id, 1);
    let current = PortKey::row(ports.params[1].row_id, 1);
    let output = PortKey::row(ports.outputs[0].id, 0);
    let child = graph.add(NodeKind::Plugin(Plugin { ports }), [0.0; 2]);
    let follower = graph.add(
        NodeKind::EnvelopeFollower(EnvelopeFollower::default()),
        [0.0; 2],
    );
    let driver = graph.add(NodeKind::Constant(Constant { value: 0.25 }), [0.0; 2]);
    let fixed = PortKey::Fixed(0);
    assert!(graph.connect(child, output, 1, fixed));
    assert!(graph.connect(child, output, follower, fixed));
    assert!(graph.connect(driver, fixed, child, current));
    let link_index = graph.links.len();
    assert!(graph.connect(follower, fixed, child, old));
    let env = CompileEnv {
        slot_count: 0,
        instances: &[(child, 0)],
    };
    let program = compile(&graph, env).unwrap();
    assert_eq!(
        program.unresolved_links(),
        &[UnresolvedLink {
            link_index,
            reason: UnresolvedReason::UnavailableTarget,
        }]
    );
    assert_eq!(program.param_targets().len(), 1);
    assert_eq!(program.param_targets()[0].param, 9);

    let NodeKind::Plugin(plugin) = &mut graph.node_mut(child).unwrap().kind else {
        unreachable!()
    };
    plugin.ports.params[0].assign(7, "Gain");
    assert!(matches!(
        compile(&graph, env),
        Err(CompileError::Cycle { .. })
    ));
}

/// The wire tags for fixed and row ports are distinct and reject ambiguous objects.
#[test]
fn port_keys_have_an_explicit_wire_shape() {
    let fixed = PortKey::Fixed(3);
    let row = PortKey::row(audio_graph_engine::RowId(7), 1);
    assert_eq!(
        serde_json::to_value(fixed).unwrap(),
        serde_json::json!({"fixed": 3})
    );
    assert_eq!(
        serde_json::to_value(row).unwrap(),
        serde_json::json!({"row": {"id": 7, "role": 1}})
    );
    assert!(
        serde_json::from_value::<PortKey>(
            serde_json::json!({"fixed": 3, "row": {"id": 7, "role": 1}})
        )
        .is_err()
    );
}

/// The first native metadata discovery creates an output without reusing parameter row IDs.
#[test]
fn first_discovery_allocates_the_initial_output_row() {
    let mut graph = Graph::new();
    let mut ports = PluginPorts::default();
    ports.add_param(7, "parameter before loading");
    let parameter = ports.params[0].row_id;
    let node = graph.add(NodeKind::Plugin(Plugin { ports }), [0.0; 2]);
    graph
        .update_plugin_ports(node, PluginPorts::new(&[2], &[2], false, 0).unwrap())
        .unwrap();
    let NodeKind::Plugin(plugin) = &graph.node(node).unwrap().kind else {
        unreachable!()
    };
    assert_eq!(plugin.ports.shown_outputs(), vec![0]);
    assert_eq!(plugin.ports.params[0].row_id, parameter);
    plugin.ports.validate().unwrap();
}
