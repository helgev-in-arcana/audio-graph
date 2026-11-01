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
