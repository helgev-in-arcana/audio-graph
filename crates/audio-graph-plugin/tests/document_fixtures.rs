mod harness;

use audio_graph_engine::{NodeInstanceId, NodeKind, Plugin};
use audio_graph_plugin::{Document, NodeRecord, Wrapper, WrapperKind, WrapperState};
use harness::{Block, Daw, LIVE, fx_layout};

const THROUGH: &str =
    include_str!("../../../compatibility/fixtures/projects/document-v2/passthrough.json");
const MISSING: &str =
    include_str!("../../../compatibility/fixtures/projects/document-v2/missing-child.json");
const PLUGIN: &str = include_str!(
    "../../../compatibility/fixtures/nodes/f31e0591-24bc-40d2-bbc5-0c63775ea042/v1.json"
);

/// Published inputs retain their node, link, binding and opaque-child data through the current writer.
#[test]
fn document_fixtures_preserve_their_saved_contracts() {
    for json in [THROUGH, MISSING] {
        let document = Document::decode(json).unwrap();
        let mut expected: WrapperState = serde_json::from_str(json).unwrap();
        expected.written_by = env!("CARGO_PKG_VERSION").into();
        let written: WrapperState = serde_json::from_str(&document.encode().unwrap()).unwrap();
        assert_eq!(written, expected);
    }
}

/// The stored UUID keeps both ends of every wire and the binding on their original nodes after reordering.
#[test]
fn document_links_and_bindings_resolve_independently_of_record_order() {
    let mut state: WrapperState = serde_json::from_str(MISSING).unwrap();
    let child = state.slots[0].binding.as_ref().unwrap().node_id;
    state.graph.nodes.reverse();
    let doc = Document::decode(&serde_json::to_string(&state).unwrap()).unwrap();
    let graph = doc.graph();
    assert_eq!(graph.node_by_uuid(child).unwrap().id, 0);
    for (saved, live) in state.graph.links.iter().zip(&graph.links) {
        assert_eq!(graph.node(live.from.node).unwrap().uuid, saved.from.node);
        assert_eq!(graph.node(live.to.node).unwrap().uuid, saved.to.node);
    }
    let written: WrapperState = serde_json::from_str(&doc.encode().unwrap()).unwrap();
    assert_eq!(written.graph, state.graph);
    assert_eq!(written.slots, state.slots);
    assert!(!doc.encode().unwrap().contains("next_node_id"));
}

/// A duplicate UUID or dangling reference cannot silently resolve to a valid runtime index.
#[test]
fn ambiguous_uuid_references_are_rejected() {
    let state: WrapperState = serde_json::from_str(MISSING).unwrap();
    let mut duplicate = state.clone();
    duplicate.graph.nodes[0].id = duplicate.graph.nodes[1].id;
    let mut missing = state.clone();
    missing.graph.links[0].to.node = NodeInstanceId::new();
    let mut wrong_binding = state;
    wrong_binding.slots[0].binding.as_mut().unwrap().node_id = wrong_binding.graph.nodes[0].id;
    for broken in [duplicate, missing, wrong_binding] {
        assert!(Document::decode(&serde_json::to_string(&broken).unwrap()).is_err());
    }
    let mut old: serde_json::Value = serde_json::from_str(THROUGH).unwrap();
    old["graph"]["nodes"][0]["id"] = 0.into();
    assert!(Document::decode(&old.to_string()).is_err());
}

/// Wrapper slot and bus limits apply equally to edits and persisted inputs.
#[test]
fn addresses_outside_the_wrapper_layout_are_rejected() {
    use audio_graph_engine::{AudioIn, AudioOut, SlotIn, encode_node_data};
    let mut doc = Document::new();
    let original = doc.encode().unwrap();
    for node in [
        NodeKind::SlotIn(SlotIn { slot: 32 }),
        NodeKind::AudioIn(AudioIn {
            bus: 2,
            channels: 2,
        }),
        NodeKind::AudioOut(AudioOut {
            bus: 1,
            channels: 2,
        }),
    ] {
        let mut state: WrapperState = serde_json::from_str(&original).unwrap();
        let payload = encode_node_data(&node).unwrap();
        let record = &mut state.graph.nodes[0];
        record.type_uuid = payload.type_uuid;
        record.data_version = payload.data_version;
        record.data = payload.data;
        assert!(Document::decode(&serde_json::to_string(&state).unwrap()).is_err());
        assert!(doc.edit_graph(|graph| graph.add(node, [0.0; 2])).is_err());
        assert_eq!(doc.encode().unwrap(), original);
    }
}

/// The Plugin UUID is decoded by the product codec, including its ports and opaque state.
#[test]
fn the_plugin_fixture_is_a_concrete_product_owned_node() {
    let data: audio_graph_engine::NodeData = serde_json::from_str(PLUGIN).unwrap();
    assert_eq!(data.type_uuid, Plugin::TYPE_ID);
    let mut state: WrapperState = serde_json::from_str(THROUGH).unwrap();
    state.graph.nodes.push(NodeRecord {
        id: NodeInstanceId::new(),
        pos: [210.0, 80.0],
        always_on: false,
        type_uuid: data.type_uuid,
        data_version: data.data_version,
        data: data.data.clone(),
    });
    let document = Document::decode(&serde_json::to_string(&state).unwrap()).unwrap();
    let NodeKind::Plugin(plugin) = &document.graph().node(2).unwrap().kind else {
        panic!("Plugin fixture was not decoded")
    };
    assert_eq!(plugin.ports.params[0].id, 0);
    assert_eq!(plugin.ports.params[1].id, 99);
    assert_eq!(plugin.ports.next_row_id, 6);
    let written: WrapperState = serde_json::from_str(&document.encode().unwrap()).unwrap();
    assert_eq!(written.graph.nodes[2].data, data.data);
}

/// The saved through-route plays, while the missing-child route is silent and retains its recoverable payload.
#[test]
fn document_fixtures_execute_their_declared_routes() {
    let _thread = plugin_host::init_thread().unwrap();
    for (json, expected_peak) in [(THROUGH, 0.25), (MISSING, 0.0)] {
        let mut wrapper = Wrapper::default();
        wrapper.wrapper_params().state.replace(json.into());
        wrapper
            .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
            .unwrap();
        assert!(wrapper.shared().restore_error().is_none());
        let mut block = Block::silent(64);
        block.fill(0.25).process(&mut wrapper, &mut Daw::playing());
        assert_eq!(block.peak(), expected_peak);
        wrapper.store_state();
        let expected = Document::decode(json).unwrap().encode().unwrap();
        assert_eq!(wrapper.wrapper_params().state.current(), expected);
    }
}

/// Ambiguous native buses retain the whole document instead of executing a partial interpretation.
#[test]
fn duplicate_native_bus_rows_retain_the_complete_document() {
    let _thread = plugin_host::init_thread().unwrap();
    for direction in ["input", "output"] {
        for unavailable in [false, true] {
            let mut data: audio_graph_engine::NodeData = serde_json::from_str(PLUGIN).unwrap();
            let ports = &mut data.data["ports"];
            if direction == "input" {
                ports["audio_in"][1]["bus"] = ports["audio_in"][0]["bus"].clone();
                ports["audio_in"][1]["available"] = (!unavailable).into();
            } else {
                ports["outputs"][1]["bus"] = ports["outputs"][0]["bus"].clone();
                if unavailable {
                    ports["audio_out"][0] = 0.into();
                }
            }
            let mut state: WrapperState = serde_json::from_str(THROUGH).unwrap();
            state.graph.nodes.push(NodeRecord {
                id: NodeInstanceId::new(),
                pos: [210.0, 80.0],
                always_on: false,
                type_uuid: data.type_uuid,
                data_version: data.data_version,
                data: data.data,
            });
            let json = serde_json::to_string(&state).unwrap();
            let mut wrapper = Wrapper::default();
            wrapper.wrapper_params().state.replace(json.clone());
            wrapper
                .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
                .unwrap();
            assert!(
                wrapper.shared().restore_error().is_some_and(|reason| {
                    reason.contains(&format!("duplicate native {direction} bus"))
                }),
                "{direction}, unavailable={unavailable}"
            );
            assert!(wrapper.shared().child_instances().is_empty());
            let mut block = Block::silent(64);
            block.fill(0.25).process(&mut wrapper, &mut Daw::playing());
            assert_eq!(block.peak(), 0.0);
            wrapper.store_state();
            assert_eq!(wrapper.wrapper_params().state.current(), json);
        }
    }
}

/// An impossible bus width cannot silently alter the meaning of a saved child or its wires.
#[test]
fn invalid_native_widths_retain_the_original_project() {
    let _thread = plugin_host::init_thread().unwrap();
    for (field, width) in [("audio_in", 40000), ("audio_out", 40000), ("audio_in", 0)] {
        let mut state: WrapperState = serde_json::from_str(MISSING).unwrap();
        let ports = &mut state
            .graph
            .nodes
            .iter_mut()
            .find(|node| node.type_uuid == Plugin::TYPE_ID)
            .unwrap()
            .data["ports"];
        if field == "audio_in" {
            ports[field][0]["channels"] = width.into();
        } else {
            ports[field][0] = width.into();
        }
        let original = serde_json::to_string(&state).unwrap();
        let mut wrapper = Wrapper::default();
        wrapper.wrapper_params().state.replace(original.clone());
        wrapper
            .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
            .unwrap();
        assert!(
            wrapper.shared().restore_error().is_some(),
            "{field}={width}"
        );
        wrapper.store_state();
        assert_eq!(wrapper.wrapper_params().state.current(), original);
    }
}

fn missing_child_with_sockets(inputs: usize, outputs: usize) -> (WrapperState, NodeInstanceId) {
    let mut state: WrapperState = serde_json::from_str(MISSING).unwrap();
    let child = state
        .graph
        .nodes
        .iter_mut()
        .find(|node| node.type_uuid == Plugin::TYPE_ID)
        .unwrap();
    let ports = &mut child.data["ports"];
    let mut next = ports["next_row_id"].as_u64().unwrap();
    // The fixture already has two audio inputs, one note input, and two selected outputs.
    let params = ports["params"].as_array_mut().unwrap();
    while params.len() + 3 < inputs {
        params.push(serde_json::json!({"row_id": next, "id": 1000 + next, "name": "parameter", "detached_from": null}));
        next += 1;
    }
    for bus in ports["audio_out"].as_array().unwrap().len()..outputs {
        ports["audio_out"].as_array_mut().unwrap().push(2.into());
        ports["outputs"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"id": next, "bus": bus}));
        next += 1;
    }
    ports["next_row_id"] = next.into();
    let id = child.id;
    (state, id)
}

/// An archived full input and output bank reloads and compiles with and without a native occupant.
#[test]
fn published_plugin_socket_counts_round_trip() {
    use audio_graph_engine::{CompileEnv, NodeTypeId, compile};
    #[derive(serde::Deserialize)]
    struct AcceptedPorts {
        type_uuid: NodeTypeId,
        data_version: u32,
        accepted_visible_inputs: usize,
        accepted_visible_outputs: usize,
    }
    let published: AcceptedPorts = serde_json::from_str(include_str!(
        "../../../compatibility/fixtures/boundaries/plugin-v1.json"
    ))
    .unwrap();
    let (state, id) = missing_child_with_sockets(
        published.accepted_visible_inputs,
        published.accepted_visible_outputs,
    );
    let child = state.graph.nodes.iter().find(|node| node.id == id).unwrap();
    assert_eq!(child.type_uuid, published.type_uuid);
    assert_eq!(child.data_version, published.data_version);
    let json = serde_json::to_string(&state).unwrap();
    let saved = Document::decode(&json).unwrap().encode().unwrap();
    let doc = Document::decode(&saved).unwrap();
    let graph = doc.graph();
    let node = graph.node_by_uuid(id).unwrap();
    let kind = &node.kind;
    assert_eq!(kind.input_ports().len(), published.accepted_visible_inputs);
    assert_eq!(
        kind.output_ports().len(),
        published.accepted_visible_outputs
    );
    for instances in [&[][..], &[(node.id, 0)][..]] {
        compile(
            graph,
            CompileEnv {
                slot_count: 32,
                instances,
            },
        )
        .unwrap();
    }
}

/// An oversized active port bank preserves the entire delivered project, even if the child is missing.
#[test]
fn unaddressable_plugin_sockets_retain_the_original_document() {
    let _thread = plugin_host::init_thread().unwrap();
    for (inputs, outputs) in [(257, 2), (5, 257)] {
        let (state, _) = missing_child_with_sockets(inputs, outputs);
        let json = serde_json::to_string_pretty(&state).unwrap();
        let mut wrapper = Wrapper::default();
        wrapper.wrapper_params().state.replace(json.clone());
        wrapper
            .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
            .unwrap();
        assert!(
            wrapper.shared().restore_error().is_some(),
            "{inputs} inputs, {outputs} outputs"
        );
        wrapper.store_state();
        assert_eq!(wrapper.wrapper_params().state.current(), json);
    }
}

/// Distinct parameter rows may intentionally drive the same native parameter.
#[test]
fn duplicate_parameter_targets_keep_their_distinct_rows() {
    let mut data: audio_graph_engine::NodeData = serde_json::from_str(PLUGIN).unwrap();
    data.data["ports"]["params"][1]["id"] = data.data["ports"]["params"][0]["id"].clone();
    let mut state: WrapperState = serde_json::from_str(THROUGH).unwrap();
    state.graph.nodes.push(NodeRecord {
        id: NodeInstanceId::new(),
        pos: [210.0, 80.0],
        always_on: false,
        type_uuid: data.type_uuid,
        data_version: data.data_version,
        data: data.data.clone(),
    });
    let document = Document::decode(&serde_json::to_string(&state).unwrap()).unwrap();
    let NodeKind::Plugin(plugin) = &document.graph().node(2).unwrap().kind else {
        panic!("Plugin fixture was not decoded")
    };
    assert_eq!(plugin.ports.params[0].id, plugin.ports.params[1].id);
    assert_ne!(plugin.ports.params[0].row_id, plugin.ports.params[1].row_id);
    let written: WrapperState = serde_json::from_str(&document.encode().unwrap()).unwrap();
    assert_eq!(written.graph.nodes[2].data, data.data);
}

/// A different product must not inherit either the direct or DAW parameter assignment by number.
#[test]
fn a_different_product_requires_explicit_parameter_assignment() {
    use audio_graph_engine::{Constant, PortKey};
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    wrapper.wrapper_params().state.replace(MISSING.into());
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let shared = wrapper.shared().clone();
    let child = shared
        .graph()
        .nodes
        .iter()
        .find(|node| matches!(node.kind, NodeKind::Plugin(_)))
        .unwrap()
        .id;
    let key = shared
        .edit_graph_data(|graph| {
            let NodeKind::Plugin(plugin) = &graph.node(child).unwrap().kind else {
                unreachable!()
            };
            let key = PortKey::row(plugin.ports.params[0].row_id, 1);
            let driver = graph.add(NodeKind::Constant(Constant { value: 0.25 }), [0.0; 2]);
            assert!(graph.connect(driver, PortKey::Fixed(0), child, key));
            key
        })
        .unwrap();
    let original_links = shared.graph().links;
    let path = harness::fixture_as_clap("detached-param");
    shared.load_into(child, &path).unwrap();
    assert!(shared.main().graph_params.is_empty());
    let saved = wrapper.wrapper_params().state.current();
    wrapper.wrapper_params().state.replace(saved);
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    assert!(shared.main().graph_params.is_empty());
    assert!(shared.main().host.slots().resolved(0).is_none());
    assert_eq!(shared.graph().links, original_links);
    shared
        .edit_graph_data(|graph| {
            let NodeKind::Plugin(plugin) = &mut graph.node_mut(child).unwrap().kind else {
                unreachable!()
            };
            let row = &mut plugin.ports.params[0];
            assert_eq!(
                row.detached_from.as_ref().unwrap().plugin_id,
                "dev.audio-graph.fixture.missing"
            );
            assert_eq!(row.id, 0);
            assert!(!row.targets(0));
            row.assign(0, "Gain");
            assert_eq!(PortKey::row(row.row_id, 1), key);
        })
        .unwrap();
    shared.publish_graph();
    assert_eq!(shared.main().graph_params[0].param, 0);
    let mut block = Block::silent(64);
    block.fill(0.25).process(&mut wrapper, &mut Daw::playing());
    assert_eq!(block.peak(), 0.125);
    let same_product = harness::fixture_as_clap("matching-param");
    shared.load_into(child, &same_product).unwrap();
    assert_eq!(shared.main().graph_params[0].param, 0);
}

/// Returning to a product restores its wires and DAW slots unless the user reassigned them.
#[test]
fn direct_and_daw_assignments_follow_their_last_owner() {
    use audio_graph_engine::{Constant, PortKey};
    use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};

    let _thread = plugin_host::init_thread().unwrap();
    let clap = harness::fixture_as_clap("assignment-owner");
    let vst3 = clap.with_extension("vst3");
    let source = clap.with_file_name(format!("{DLL_PREFIX}vst3_test_plugin{DLL_SUFFIX}"));
    std::fs::copy(source, &vst3).expect("build vst3-test-plugin before running this test");
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let shared = wrapper.shared().clone();
    let child = shared.load(&clap).unwrap();
    shared.adopt_default_patch();
    shared
        .edit_graph_data(|graph| {
            let NodeKind::Plugin(plugin) = &mut graph.node_mut(child).unwrap().kind else {
                unreachable!()
            };
            assert!(plugin.ports.add_param(0, "Gain"));
            let key = PortKey::row(plugin.ports.params[0].row_id, 1);
            let driver = graph.add(NodeKind::Constant(Constant { value: 0.25 }), [0.0; 2]);
            assert!(graph.connect(driver, PortKey::Fixed(0), child, key));
        })
        .unwrap();
    shared.bind_slot(child, 0, plugin_host::ParamId(1)).unwrap();
    let links = shared.graph().links;
    let check = |active: bool| {
        assert_eq!(shared.graph().links, links);
        let main = shared.main();
        assert_eq!(main.graph_params.len(), usize::from(active));
        assert_eq!(main.host.slots().resolved(0).is_some(), active);
    };
    check(true);
    shared.load_into(child, &vst3).unwrap();
    check(false);
    shared.load_into(child, &clap).unwrap();
    check(true);

    shared.load_into(child, &vst3).unwrap();
    shared
        .edit_graph_data(|graph| {
            let NodeKind::Plugin(plugin) = &mut graph.node_mut(child).unwrap().kind else {
                unreachable!()
            };
            plugin.ports.params[0].assign(0, "Gain");
        })
        .unwrap();
    shared.bind_slot(child, 0, plugin_host::ParamId(1)).unwrap();
    check(true);
    shared.load_into(child, &clap).unwrap();
    check(false);
    shared.load_into(child, &vst3).unwrap();
    check(true);
}

/// Published port keys retain their types independently of labels, enumeration order, and added ports.
#[test]
fn published_node_ports_keep_their_saved_identities_and_types() {
    use audio_graph_engine::{NodeData, NodeTypeId, Port, PortKey, PortType};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Signature {
        key: PortKey,
        ty: PortType,
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct NodePorts {
        type_uuid: NodeTypeId,
        data_version: u32,
        inputs: Vec<Signature>,
        outputs: Vec<Signature>,
    }

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Baseline {
        nodes: Vec<NodePorts>,
    }

    let baseline: Baseline = serde_json::from_str(include_str!(
        "../../../compatibility/fixtures/ports/v1.json"
    ))
    .unwrap();
    assert_eq!(baseline.nodes.len(), 29);
    let mut seen = BTreeSet::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../compatibility/fixtures/nodes");
    for saved in baseline.nodes {
        assert!(
            seen.insert(saved.type_uuid),
            "duplicate type in port baseline"
        );
        let path = root
            .join(saved.type_uuid.to_string())
            .join(format!("v{}.json", saved.data_version));
        let data: NodeData = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(data.type_uuid, saved.type_uuid);
        assert_eq!(data.data_version, saved.data_version);
        let mut state: WrapperState = serde_json::from_str(THROUGH).unwrap();
        state.graph.nodes = vec![NodeRecord {
            id: NodeInstanceId::new(),
            pos: [0.0, 0.0],
            always_on: false,
            type_uuid: data.type_uuid,
            data_version: data.data_version,
            data: data.data,
        }];
        state.graph.links.clear();
        let document = Document::decode(&serde_json::to_string(&state).unwrap()).unwrap();
        let kind = &document.graph().node(0).unwrap().kind;
        let check = |direction: &str, expected: &[Signature], actual: Vec<Port>| {
            let count = actual.len();
            let actual: BTreeMap<_, _> =
                actual.into_iter().map(|port| (port.key, port.ty)).collect();
            assert_eq!(
                actual.len(),
                count,
                "{} has duplicate {direction} keys",
                saved.type_uuid
            );
            let mut keys = BTreeSet::new();
            for port in expected {
                assert!(keys.insert(port.key), "duplicate key in port baseline");
                assert_eq!(
                    actual.get(&port.key),
                    Some(&port.ty),
                    "{} {direction} {:?} changed or disappeared",
                    saved.type_uuid,
                    port.key
                );
            }
        };
        check("input", &saved.inputs, kind.input_ports());
        check("output", &saved.outputs, kind.output_ports());
    }
}
