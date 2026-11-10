mod harness;

use audio_graph_engine::{NodeKind, Plugin};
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

/// The Plugin UUID is decoded by the product codec, including its ports and opaque state.
#[test]
fn the_plugin_fixture_is_a_concrete_product_owned_node() {
    let data: audio_graph_engine::NodeData = serde_json::from_str(PLUGIN).unwrap();
    assert_eq!(data.type_uuid, Plugin::TYPE_ID);
    let mut state: WrapperState = serde_json::from_str(THROUGH).unwrap();
    state.graph.nodes.push(NodeRecord {
        id: 2,
        pos: [210.0, 80.0],
        always_on: false,
        type_uuid: data.type_uuid,
        data_version: data.data_version,
        data: data.data.clone(),
    });
    state.graph.next_node_id = 3;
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
                id: 2,
                pos: [210.0, 80.0],
                always_on: false,
                type_uuid: data.type_uuid,
                data_version: data.data_version,
                data: data.data,
            });
            state.graph.next_node_id = 3;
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

fn missing_child_with_sockets(
    inputs: usize,
    outputs: usize,
) -> (WrapperState, audio_graph_engine::NodeId) {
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
        params.push(serde_json::json!({"row_id": next, "id": 1000 + next, "name": "parameter"}));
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
    let kind = &graph.node(id).unwrap().kind;
    assert_eq!(kind.input_ports().len(), published.accepted_visible_inputs);
    assert_eq!(
        kind.output_ports().len(),
        published.accepted_visible_outputs
    );
    for instances in [&[][..], &[(id, 0)][..]] {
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
        id: 2,
        pos: [210.0, 80.0],
        always_on: false,
        type_uuid: data.type_uuid,
        data_version: data.data_version,
        data: data.data.clone(),
    });
    state.graph.next_node_id = 3;
    let document = Document::decode(&serde_json::to_string(&state).unwrap()).unwrap();
    let NodeKind::Plugin(plugin) = &document.graph().node(2).unwrap().kind else {
        panic!("Plugin fixture was not decoded")
    };
    assert_eq!(plugin.ports.params[0].id, plugin.ports.params[1].id);
    assert_ne!(plugin.ports.params[0].row_id, plugin.ports.params[1].row_id);
    let written: WrapperState = serde_json::from_str(&document.encode().unwrap()).unwrap();
    assert_eq!(written.graph.nodes[2].data, data.data);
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
            id: 0,
            pos: [0.0, 0.0],
            always_on: false,
            type_uuid: data.type_uuid,
            data_version: data.data_version,
            data: data.data,
        }];
        state.graph.links.clear();
        state.graph.next_node_id = 1;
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
