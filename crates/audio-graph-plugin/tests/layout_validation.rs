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

/// Restoring a dormant wire cannot replace the playing child if the wire closes a cycle.
#[test]
fn a_reconnected_sidechain_rolls_back_the_entire_replacement_on_cycle() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, x) = playing_fixture("replace-cycle-x");
    let shared = wrapper.shared().clone();
    let y = shared.load(&fixture_as_clap("replace-cycle-y")).unwrap();
    shared
        .edit_graph_data(|graph| {
            let output = graph.node(y).unwrap().kind.output_ports()[0].key;
            let sidechain = graph.node(x).unwrap().kind.input_ports()[1].key;
            assert!(graph.connect(y, output, x, sidechain));
        })
        .unwrap();
    shared
        .load_into(x, &fixture_as_clap("replace-cycle-x.one-input"))
        .unwrap();
    shared.load_sub_state(x, &blob(2.0, 0.0)).unwrap();
    shared
        .edit_graph_data(|graph| {
            let output = graph.node(x).unwrap().kind.output_ports()[0].key;
            let input = graph.node(y).unwrap().kind.input_ports()[0].key;
            assert!(graph.connect(x, output, y, input));
        })
        .unwrap();
    shared.rebind().unwrap();
    assert_eq!(render(&mut wrapper), 0.5);
    shared.store_state();
    let before = saved(&wrapper);
    let occupants = shared.child_instances();
    let replacement = fixture_as_clap("replace-cycle-restored");
    assert!(
        shared
            .load_into(x, &replacement)
            .unwrap_err()
            .contains("loops back")
    );
    assert_eq!(shared.child_instances(), occupants);
    assert!(shared.patch().compile_error.is_none());
    assert_eq!(render(&mut wrapper), 0.5);
    shared.store_state();
    assert_eq!(saved(&wrapper), before);
}

/// A rejected activation preserves the old native occupant, slot mapping, delay and sound.
#[test]
fn rejected_activation_returns_the_previous_processors() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, child) = playing_fixture("replace-activation");
    let shared = wrapper.shared().clone();
    shared.bind_slot(child, 0, plugin_host::ParamId(1)).unwrap();
    shared.load_sub_state(child, &fixture_state(17.0)).unwrap();
    let binding = shared.main().host.slots().resolved(0).unwrap();
    let occupants = shared.child_instances();
    let level = render(&mut wrapper);
    assert!(level > 0.0);
    assert_eq!(shared.latency(), 17);
    shared.store_state();
    let before = saved(&wrapper);
    let candidate = fixture_as_clap("replace-activation.reject-activation");
    assert!(shared.load_into(child, &candidate).is_err());
    assert_eq!(shared.child_instances(), occupants);
    assert_eq!(shared.main().host.slots().resolved(0), Some(binding));
    assert_eq!(shared.latency(), 17);
    assert_eq!(render(&mut wrapper), level);
    shared.store_state();
    assert_eq!(saved(&wrapper), before);
    shared
        .load_into(child, &fixture_as_clap("replace-retry"))
        .unwrap();
    assert_ne!(shared.child_instances(), occupants);
}

fn close_cycle(wrapper: &Wrapper, x: NodeId, y: NodeId) {
    let shared = wrapper.shared();
    shared
        .edit_graph_data(|graph| {
            let output = graph.node(y).unwrap().kind.output_ports()[0].key;
            let input = graph.node(x).unwrap().kind.input_ports()[0].key;
            assert!(graph.connect(y, output, x, input));
        })
        .unwrap();
    shared.publish_graph();
}

/// A slot edit during a cycle reaches the next playable plan without interrupting the current one.
#[test]
fn slot_bindings_survive_a_failed_compilation() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, x) = playing_fixture("slot-invalid-edit");
    let y = add_branch(&wrapper, x, "slot-invalid-edit-branch");
    let shared = wrapper.shared().clone();
    let links = shared.graph().links;
    close_cycle(&wrapper, x, y);
    let generation = shared.generation();
    assert!(
        shared
            .bind_slot(x, 0, plugin_host::ParamId(0))
            .unwrap_err()
            .contains("loops back")
    );
    assert_eq!(render(&mut wrapper), 0.5);
    assert!(shared.generation() > generation);
    assert!(saved(&wrapper).slots[0].binding.is_some());

    shared.edit_graph_data(|graph| graph.links = links).unwrap();
    shared.publish_graph();
    assert!(shared.patch().compile_error.is_none());
    assert!(shared.has_processors());
    assert_eq!(
        render(&mut wrapper),
        0.0,
        "slot zero drives gain after repair"
    );
}

/// A failed replacement must resume the last runnable plan even during an invalid canvas edit.
#[test]
fn failed_replacement_during_an_existing_cycle_keeps_playing() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, x) = playing_fixture("replace-invalid-edit");
    let y = add_branch(&wrapper, x, "replace-invalid-edit-branch");
    let shared = wrapper.shared().clone();
    assert_eq!(render(&mut wrapper), 0.5);
    close_cycle(&wrapper, x, y);
    let previous = shared.patch().compile_error.clone().unwrap();
    let occupants = shared.child_instances();
    assert!(
        shared
            .load_into(x, &fixture_as_clap("replace-invalid-edit-candidate"))
            .is_err()
    );
    assert_eq!(shared.child_instances(), occupants);
    assert_eq!(shared.patch().compile_error.as_ref(), Some(&previous));
    assert_eq!(render(&mut wrapper), 0.5);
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
    let uuid = wrapper.shared().graph().node(branch).unwrap().uuid;
    let mut state = saved(&wrapper);
    let record = state
        .graph
        .nodes
        .iter_mut()
        .find(|node| node.id == uuid)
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
    assert_eq!(shared.error_message(ErrorSource::State), None);
    assert_eq!(shared.child_instances().len(), 2);
    assert_eq!(render(&mut wrapper), 0.5);
    shared.store_state();
    assert_eq!(saved(&wrapper), state);
}

fn limit_saved_ports(shared: &audio_graph_plugin::Shared, node: NodeId, exhaust_ids: bool) {
    shared
        .edit_graph_data(|graph| {
            let audio_graph_engine::NodeKind::Plugin(plugin) =
                &mut graph.node_mut(node).unwrap().kind
            else {
                unreachable!()
            };
            assert_eq!(plugin.ports.input_count(), 1);
            assert!(plugin.ports.accepts_notes);
            if exhaust_ids {
                plugin.ports.next_row_id = u32::MAX;
            } else {
                for id in 0..254 {
                    assert!(plugin.ports.add_param(id, "saved parameter"));
                }
            }
        })
        .unwrap();
    shared.store_state();
}

/// An individually supported native layout cannot replace the current child if it cannot merge with its saved rows.
#[test]
fn a_merge_failure_preserves_the_playing_child_and_the_last_saved_ports() {
    let _thread = plugin_host::init_thread().unwrap();
    for exhaust_ids in [false, true] {
        let (mut wrapper, good) =
            playing_fixture(&format!("merged-replace-{exhaust_ids}.one-input"));
        let shared = wrapper.shared().clone();
        limit_saved_ports(&shared, good, exhaust_ids);
        let before = saved(&wrapper);
        let occupants = shared.child_instances();
        let replacement = fixture_as_clap(&format!("merged-replace-{exhaust_ids}-two-inputs"));
        let reason = if exhaust_ids {
            "identities exhausted"
        } else {
            "256"
        };
        assert!(
            shared
                .load_into(good, &replacement)
                .unwrap_err()
                .contains(reason)
        );
        assert_eq!(shared.child_instances(), occupants);
        assert_eq!(saved(&wrapper), before);
        assert_eq!(render(&mut wrapper), 0.5);
        assert!(
            shared
                .load_sub_state(good, &blob(3.0, 2.0))
                .unwrap_err()
                .contains(reason)
        );
        assert_eq!(render(&mut wrapper), 0.5);
        assert_eq!(saved(&wrapper), before);
    }
}

/// A replacement validates the document as edited while its native candidate is being loaded.
#[test]
fn a_concurrent_edit_is_included_in_the_replacement_check() {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;
    use subhost_adapter::{InstanceId, SubHost, SubHostContext};

    struct Host(parking_lot::Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>);
    impl SubHostContext for Host {
        fn host_name(&self) -> &str {
            if let Some((ready, edited)) = self.0.lock().take() {
                ready.send(()).unwrap();
                edited.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            "layout test"
        }
        fn request_restart(&self, _: InstanceId, _: plugin_host::RestartReason) {}
    }
    let _thread = plugin_host::init_thread().unwrap();
    let host = Arc::new(Host(Default::default()));
    let shared = audio_graph_plugin::Shared::new(
        SubHost::new(host.clone(), audio_graph_plugin::SUB_HOST),
        audio_graph_plugin::WrapperParams::new(),
    );
    let child = shared
        .load(&fixture_as_clap("concurrent-merge.one-input"))
        .unwrap();
    let original = shared.child_instances();
    let replacement = fixture_as_clap("concurrent-merge-two-inputs");
    let (ready, preparing) = mpsc::channel();
    let (done, edited) = mpsc::channel();
    *host.0.lock() = Some((ready, edited));
    std::thread::scope(|scope| {
        let worker = shared.clone();
        scope.spawn(move || {
            preparing.recv_timeout(Duration::from_secs(5)).unwrap();
            limit_saved_ports(&worker, child, true);
            done.send(()).unwrap();
        });
        assert!(
            shared
                .load_into(child, &replacement)
                .unwrap_err()
                .contains("identities exhausted")
        );
    });
    assert_eq!(shared.child_instances(), original);
    let graph = shared.graph();
    let audio_graph_engine::NodeKind::Plugin(plugin) = &graph.node(child).unwrap().kind else {
        unreachable!()
    };
    assert_eq!(plugin.ports.next_row_id, u32::MAX);
    assert_eq!(plugin.ports.input_count(), 1);
}

/// Failure to merge native rows at restore keeps the opaque state and links beside a working branch.
#[test]
fn a_valid_saved_record_retains_its_data_when_the_runtime_needs_another_row() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, good) = playing_fixture("merged-restore-good");
    let branch = add_branch(&wrapper, good, "merged-restore-bad.one-input");
    let uuid = wrapper.shared().graph().node(branch).unwrap().uuid;
    limit_saved_ports(wrapper.shared(), branch, false);
    let mut state = saved(&wrapper);
    state
        .graph
        .nodes
        .iter_mut()
        .find(|node| node.id == uuid)
        .unwrap()
        .data["state"] = base64_encode(&blob(3.0, 2.0)).into();
    wrapper
        .wrapper_params()
        .state
        .replace(serde_json::to_string(&state).unwrap());
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    assert!(wrapper.shared().restore_error().is_none());
    assert_eq!(
        wrapper
            .shared()
            .child_instances()
            .iter()
            .map(|(id, _)| *id)
            .collect::<Vec<_>>(),
        vec![good]
    );
    assert!(
        wrapper
            .shared()
            .error_message(ErrorSource::State)
            .unwrap()
            .contains("256")
    );
    assert_eq!(render(&mut wrapper), 0.5);
    wrapper.store_state();
    assert_eq!(saved(&wrapper), state);
}

/// A transient native failure is retryable while a later permanently incompatible child is identified independently.
#[test]
fn a_pending_native_refresh_does_not_hide_a_later_row_allocation_failure() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, good) = playing_fixture("pending-merge-good");
    let bad = add_branch(&wrapper, good, "pending-merge-bad.one-input");
    let shared = wrapper.shared().clone();
    limit_saved_ports(&shared, bad, true);
    let before = saved(&wrapper);
    let occupants = shared.child_instances();
    let source = |node| occupants.iter().find(|(id, _)| *id == node).unwrap().1;
    let ask = |node, value| {
        shared
            .main()
            .host
            .set_sub_param(source(node).index as usize, plugin_host::ParamId(5), value)
            .unwrap()
    };
    ask(good, 9.0);
    ask(bad, 7.0);
    render(&mut wrapper);
    wrapper.tick();
    wrapper.tick();
    assert!(shared.patch().compile_error.is_some());
    assert_eq!(shared.child_instances(), vec![(good, source(good))]);
    assert!(
        shared
            .error_message(ErrorSource::State)
            .unwrap()
            .contains("identities exhausted")
    );
    ask(good, 8.0);
    wrapper.tick();
    assert!(shared.patch().compile_error.is_none());
    assert_eq!(render(&mut wrapper), 0.5);
    wrapper.store_state();
    assert_eq!(saved(&wrapper), before);
}
