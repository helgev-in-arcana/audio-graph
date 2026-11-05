mod harness;

use audio_graph_engine::NodeId;
use audio_graph_plugin::{ErrorSource, Wrapper, WrapperKind, WrapperState, base64_encode};
use harness::{Block, Daw, LIVE, fixture_as_clap, fixture_state, fx_layout};

fn blob(gain: f64, mode: f64) -> [u8; 32] {
    let mut bytes = fixture_state(0.0);
    bytes[..8].copy_from_slice(&gain.to_le_bytes());
    bytes[16..24].copy_from_slice(&mode.to_le_bytes());
    bytes
}

fn playing_fixture(name: &str) -> (Wrapper, NodeId) {
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let shared = wrapper.shared();
    let good = shared.load(&fixture_as_clap(name)).unwrap();
    shared.adopt_default_patch();
    shared.load_sub_state(good, &blob(2.0, 0.0)).unwrap();
    (wrapper, good)
}

fn render(wrapper: &mut Wrapper) -> f32 {
    let mut block = Block::silent(64);
    block.fill(0.25).process(wrapper, &mut Daw::playing());
    block.peak()
}

fn saved(wrapper: &Wrapper) -> WrapperState {
    serde_json::from_str(&wrapper.wrapper_params().state.current()).unwrap()
}

fn add_branch(wrapper: &Wrapper, good: NodeId, name: &str) -> NodeId {
    let shared = wrapper.shared();
    let branch = shared.add_plugin(&fixture_as_clap(name), [0.0; 2]).unwrap();
    shared
        .edit_graph_data(|graph| {
            let output = graph.node(good).unwrap().kind.output_ports()[0].key;
            let input = graph.node(branch).unwrap().kind.input_ports()[0].key;
            assert!(graph.connect(good, output, branch, input));
            graph.node_mut(branch).unwrap().always_on = true;
        })
        .unwrap();
    shared.publish_graph();
    shared.store_state();
    branch
}

/// A newly loaded child with an unrepresentable port ordinal cannot displace the playing child.
#[test]
fn failed_layout_discovery_keeps_the_playing_instance_and_document() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, good) = playing_fixture("layout-transaction");
    let shared = wrapper.shared().clone();
    assert_eq!(render(&mut wrapper), 0.5);
    shared.store_state();
    let before = saved(&wrapper);
    let occupants = shared.child_instances();
    let invalid = fixture_as_clap("layout-transaction.oversized-layout");
    assert!(
        shared
            .add_plugin(&invalid, [0.0; 2])
            .unwrap_err()
            .contains("ordinal")
    );
    assert_eq!(shared.child_instances(), occupants);
    assert_eq!(render(&mut wrapper), 0.5);
    assert!(
        shared
            .load_into(good, &invalid)
            .unwrap_err()
            .contains("ordinal")
    );
    assert_eq!(shared.child_instances(), occupants);
    assert_eq!(render(&mut wrapper), 0.5);
    shared.store_state();
    assert_eq!(saved(&wrapper), before);
}

/// Native state accepted by a child must roll back if its resulting layout cannot be represented.
#[test]
fn a_layout_change_during_import_restores_the_previous_native_chunk() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, good) = playing_fixture("layout-import");
    let shared = wrapper.shared().clone();
    shared.store_state();
    let before = saved(&wrapper);
    assert_eq!(render(&mut wrapper), 0.5);
    assert!(
        shared
            .load_sub_state(good, &blob(3.0, 3.0))
            .unwrap_err()
            .contains("ordinal")
    );
    assert_eq!(render(&mut wrapper), 0.5);
    let source = shared
        .child_instances()
        .into_iter()
        .find(|(node, _)| *node == good)
        .unwrap()
        .1;
    assert_eq!(
        shared
            .main()
            .host
            .save_instance_state(source.index as usize)
            .unwrap(),
        blob(2.0, 0.0)
    );
    shared.store_state();
    assert_eq!(saved(&wrapper), before);
}

/// An inaccessible layout in a saved chunk leaves its child recoverable and an independent route audible.
#[test]
fn restore_keeps_the_unusable_child_record_and_plays_the_other_branch() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, good) = playing_fixture("layout-restore-good");
    let branch = add_branch(&wrapper, good, "layout-restore-bad");
    let mut state = saved(&wrapper);
    let record = state
        .graph
        .nodes
        .iter_mut()
        .find(|node| node.id == branch)
        .unwrap();
    record.data["state"] = base64_encode(&blob(3.0, 3.0)).into();
    wrapper
        .wrapper_params()
        .state
        .replace(serde_json::to_string(&state).unwrap());
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let shared = wrapper.shared().clone();
    assert_eq!(
        shared
            .child_instances()
            .iter()
            .map(|(node, _)| *node)
            .collect::<Vec<_>>(),
        vec![good]
    );
    assert_eq!(render(&mut wrapper), 0.5);
    shared.store_state();
    assert_eq!(saved(&wrapper), state);
}

/// A live port rescan can suspend an unusable child without taking down independent audio or losing its data.
#[test]
fn invalid_live_layout_preserves_the_previous_ports_and_state() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, good) = playing_fixture("layout-rescan-good");
    let branch = add_branch(&wrapper, good, "layout-rescan-bad.oversized-rescan");
    let shared = wrapper.shared().clone();
    let state = saved(&wrapper);
    assert_eq!(render(&mut wrapper), 0.5);
    let source = shared
        .child_instances()
        .into_iter()
        .find(|(node, _)| *node == branch)
        .unwrap()
        .1;
    shared
        .main()
        .host
        .set_sub_param(source.index as usize, plugin_host::ParamId(5), 7.0)
        .unwrap();
    render(&mut wrapper);
    wrapper.tick();
    assert_eq!(
        shared
            .child_instances()
            .iter()
            .map(|(node, _)| *node)
            .collect::<Vec<_>>(),
        vec![good]
    );
    assert!(
        shared
            .error_message(ErrorSource::State)
            .is_some_and(|message| message.contains("ordinal"))
    );
    assert_eq!(render(&mut wrapper), 0.5);
    shared.store_state();
    assert_eq!(saved(&wrapper), state);
    assert_eq!(shared.find_missing_children(&[]), Ok(1));
    assert_eq!(shared.child_instances().len(), 2);
    assert_eq!(render(&mut wrapper), 0.5);
    shared.store_state();
    assert_eq!(saved(&wrapper), state);
}
