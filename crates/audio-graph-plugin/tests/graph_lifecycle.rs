mod harness;
use audio_graph_engine::{NodeKind, Plugin, PluginPorts};
use audio_graph_plugin::{GraphEdit, Wrapper, WrapperKind, WrapperState};
use harness::{LIVE, fixture_as_clap, fx_layout};
fn saved(wrapper: &Wrapper) -> WrapperState {
    serde_json::from_str(&wrapper.wrapper_params().state.current()).unwrap()
}
fn add(path: &std::path::Path) -> GraphEdit {
    GraphEdit::AddPlugin {
        path: path.into(),
        pos: [0.0; 2],
    }
}

/// Adding a child through the graph editor publishes its prepared program exactly once.
#[test]
fn adding_a_child_does_not_republish_the_same_graph() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let shared = wrapper.shared();
    let mut engine = audio_graph_engine::Engine::new();
    assert!(shared.adopt_program(&mut engine));
    let before = engine.publication();
    let path = fixture_as_clap("single-publication");
    assert!(
        shared
            .edit_graph(shared.document_generation(), add(&path))
            .unwrap()
    );
    assert!(shared.adopt_program(&mut engine));
    assert_eq!(engine.publication(), before + 1);
    assert_eq!(
        saved(&wrapper).graph.nodes.len(),
        shared.graph().nodes.len()
    );
}

/// Node deletion and whole-document replacement release native and saved ownership together.
#[test]
fn editing_child_nodes_releases_instances_and_preserves_explicit_empty_graphs() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let shared = wrapper.shared().clone();
    let epoch = shared.document_generation();
    let path = fixture_as_clap("graph-child-lifetimes");
    for _ in 0..2 {
        let path = path.clone();
        shared.post_main(move |shared| {
            assert!(shared.edit_graph(epoch, add(&path)).unwrap());
        });
    }
    assert!(shared.child_instances().is_empty());
    shared.run_posted();
    let nodes = shared.child_instances();
    assert_eq!(nodes.len(), 2);
    shared
        .bind_slot(nodes[0].0, 0, plugin_host::ParamId(0))
        .unwrap();
    shared
        .edit_graph(epoch, GraphEdit::RemoveNode(nodes[0].0))
        .unwrap();
    assert_eq!(shared.child_instances(), vec![nodes[1]]);
    assert!(saved(&wrapper).slots[0].binding.is_none());
    let next = shared.add_plugin(&path, [0.0; 2]).unwrap();
    let source = shared
        .child_instances()
        .into_iter()
        .find(|(node, _)| *node == next)
        .unwrap()
        .1;
    assert_ne!(next, nodes[0].0);
    assert_eq!(source.index, nodes[0].1.index);
    assert_ne!(source.generation, nodes[0].1.generation);
    shared.edit_graph(epoch, GraphEdit::Clear).unwrap();
    let empty = wrapper.wrapper_params().state.current();
    assert!(shared.graph().is_empty());
    assert!(shared.child_instances().is_empty());
    wrapper.wrapper_params().state.replace(empty);
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    assert!(shared.graph().is_empty());
    assert!(shared.child_instances().is_empty());
}

/// A queued edit cannot modify a document loaded after the user issued it.
#[test]
fn stale_edits_cannot_affect_a_replacement_or_loaded_document() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let shared = wrapper.shared().clone();
    let old = shared.document_generation();
    let path = fixture_as_clap("graph-stale-edits");
    shared.edit_graph(old, add(&path)).unwrap();
    let preset = wrapper.wrapper_params().state.current();
    let queued = path.clone();
    shared.post_main(move |shared| {
        assert!(!shared.edit_graph(old, add(&queued)).unwrap());
    });
    shared.edit_graph(old, GraphEdit::Clear).unwrap();
    shared.run_posted();
    for edit in [
        add(&path),
        GraphEdit::RemoveNode(0),
        GraphEdit::Reset,
        GraphEdit::Publish,
    ] {
        assert!(!shared.edit_graph(old, edit).unwrap());
        assert!(shared.graph().is_empty());
    }
    let empty = shared.document_generation();
    wrapper.wrapper_params().state.replace(preset);
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let before = saved(&wrapper);
    for edit in [
        GraphEdit::Clear,
        GraphEdit::RemoveNode(2),
        add(&path),
        GraphEdit::Publish,
    ] {
        assert!(!shared.edit_graph(empty, edit).unwrap());
        assert_eq!(saved(&wrapper), before);
    }
}

/// Raw graph edits cannot create or remove child ownership, and a failed new load leaves the document intact.
#[test]
fn child_ownership_requires_document_operations() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let shared = wrapper.shared();
    let original = shared.graph();
    assert!(
        shared
            .add_plugin(std::path::Path::new("missing-graph-child.clap"), [0.0; 2])
            .is_err()
    );
    assert_eq!(shared.graph(), original);
    assert!(
        shared
            .edit_graph_data(|graph| graph.add(
                NodeKind::Plugin(Plugin {
                    ports: PluginPorts::default()
                }),
                [0.0; 2]
            ))
            .is_err()
    );
    assert_eq!(shared.graph(), original);
    let node = shared
        .add_plugin(&fixture_as_clap("graph-owned-node"), [0.0; 2])
        .unwrap();
    let with_child = shared.graph();
    assert!(shared.edit_graph_data(|graph| graph.remove(node)).is_err());
    assert_eq!(shared.graph(), with_child);
}

/// A runtime reorder does not redirect a saved slot to another copy of the same plugin.
#[test]
fn bindings_follow_node_identity_across_runtime_reassignment() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let path = fixture_as_clap("binding-reassignment");
    let first = wrapper.shared().add_plugin(&path, [0.0; 2]).unwrap();
    let second = wrapper.shared().add_plugin(&path, [0.0; 2]).unwrap();
    let second_uuid = wrapper.shared().graph().node(second).unwrap().uuid;
    wrapper
        .shared()
        .bind_slot(second, 0, plugin_host::ParamId(0))
        .unwrap();
    wrapper
        .shared()
        .edit_graph(
            wrapper.shared().document_generation(),
            GraphEdit::RemoveNode(first),
        )
        .unwrap();
    let before = wrapper.wrapper_params().state.current();
    assert_eq!(wrapper.shared().child_instances()[0].1.index, 1);
    wrapper.wrapper_params().state.replace(before);
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let reloaded = wrapper.shared().child_instances()[0].0;
    assert_ne!(reloaded, second);
    assert_eq!(
        wrapper.shared().graph().node(reloaded).unwrap().uuid,
        second_uuid
    );
    assert_eq!(wrapper.shared().child_instances()[0].1.index, 0);
    assert_eq!(
        wrapper
            .shared()
            .main()
            .host
            .slots()
            .resolved(0)
            .unwrap()
            .instance,
        0
    );
    assert_eq!(
        saved(&wrapper).slots[0].binding.as_ref().unwrap().node_id,
        second_uuid
    );
}

/// Failed additions, replacements and state edits resume the existing route without waiting for a tick.
#[test]
fn failed_native_edits_do_not_leave_processing_suspended() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let shared = wrapper.shared().clone();
    let child = shared
        .load(&fixture_as_clap("failed-native-edits"))
        .unwrap();
    shared.adopt_default_patch();
    shared.store_state();
    let render = |wrapper: &mut Wrapper| {
        let mut block = harness::Block::silent(64);
        block
            .fill(0.25)
            .process(wrapper, &mut harness::Daw::playing());
        assert_eq!(block.peak(), 0.25);
    };
    render(&mut wrapper);
    let missing = std::path::Path::new("absent-new-child.clap");
    assert!(shared.add_plugin(missing, [0.0; 2]).is_err());
    render(&mut wrapper);
    assert!(shared.load_into(child, missing).is_err());
    render(&mut wrapper);
    assert!(shared.load_sub_state(u32::MAX, &[1, 2, 3]).is_err());
    render(&mut wrapper);
    assert!(shared.load_sub_state(child, &[1, 2, 3]).is_err());
    render(&mut wrapper);
}

/// Exhausted runtime node identities refuse a child without spoiling the saved route.
#[test]
fn node_identity_exhaustion_preserves_state_and_processing() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    wrapper
        .shared()
        .edit_graph_data(|graph| {
            *graph = audio_graph_engine::Graph::from_parts(
                graph.nodes.clone(),
                graph.links.clone(),
                u32::MAX,
            )
            .unwrap();
        })
        .unwrap();
    wrapper.store_state();
    let before = wrapper.wrapper_params().state.current();
    let graph = wrapper.shared().graph();
    assert_eq!(
        wrapper
            .shared()
            .add_plugin(&fixture_as_clap("exhausted-node-identities"), [0.0; 2]),
        Err("node identities exhausted".into())
    );
    assert!(wrapper.shared().child_instances().is_empty());
    assert_eq!(wrapper.shared().graph(), graph);
    assert_eq!(wrapper.wrapper_params().state.current(), before);
    let mut block = harness::Block::silent(64);
    block
        .fill(0.25)
        .process(&mut wrapper, &mut harness::Daw::playing());
    assert_eq!(block.peak(), 0.25);
}

/// A rejected import preserves unsaved native edits and uses the child's resolved location for recovery.
#[test]
fn rejected_imports_restore_the_live_child_instead_of_the_document_cache() {
    let _thread = plugin_host::init_thread().unwrap();
    for relocated in [false, true] {
        let mut wrapper = Wrapper::default();
        wrapper
            .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
            .unwrap();
        let path = fixture_as_clap(&format!("import-rollback-{relocated}"));
        let child = wrapper.shared().load(&path).unwrap();
        let child_uuid = wrapper.shared().graph().node(child).unwrap().uuid;
        if relocated {
            let mut state = saved(&wrapper);
            state
                .graph
                .nodes
                .iter_mut()
                .find(|node| node.id == child_uuid)
                .unwrap()
                .data["reference"]["path_hint"] = "absent-original-location.clap".into();
            wrapper
                .wrapper_params()
                .state
                .replace(serde_json::to_string(&state).unwrap());
            wrapper
                .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
                .unwrap();
            let known = vec![plugin_scan::catalogue::Module {
                stamp: plugin_scan::catalogue::stamp_of(&path),
                path: path.clone(),
                format: plugin_host::Format::Clap,
                classes: plugin_host::scan_module(&path)
                    .unwrap()
                    .into_iter()
                    .map(|class| plugin_scan::catalogue::Class {
                        id: class.identity.plugin_id,
                        name: class.name,
                        category: class.category,
                        is_instrument: class.is_instrument,
                    })
                    .collect(),
                error: None,
            }];
            assert_eq!(wrapper.shared().find_missing_children(&known), Ok(1));
        }
        wrapper.deactivate();
        let shared = wrapper.shared();
        let source = shared.child_instances()[0].1;
        shared
            .main()
            .host
            .set_sub_param(source.index as usize, plugin_host::ParamId(0), 2.0)
            .unwrap();
        assert!(shared.load_sub_state(child, &[1, 2, 3]).is_err());
        assert_eq!(shared.child_instances().len(), 1);
        let source = shared.child_instances()[0].1;
        let current = shared
            .main()
            .host
            .save_instance_state(source.index as usize)
            .unwrap();
        assert_eq!(f64::from_le_bytes(current[..8].try_into().unwrap()), 2.0);
        let saved = saved(&wrapper);
        let encoded = saved
            .graph
            .nodes
            .iter()
            .find(|node| node.id == child_uuid)
            .unwrap()
            .data["state"]
            .as_str()
            .unwrap();
        assert_eq!(audio_graph_plugin::base64_decode(encoded).unwrap(), current);
    }
}

/// Import cannot modify a native child when its current state cannot be captured for rollback.
#[test]
fn failed_rollback_capture_refuses_the_import() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let shared = wrapper.shared().clone();
    let child = shared.load(&fixture_as_clap("import-no-snapshot")).unwrap();
    wrapper.deactivate();
    let source = shared.child_instances()[0].1;
    {
        let mut main = shared.main();
        main.host
            .set_sub_param(source.index as usize, plugin_host::ParamId(0), 2.0)
            .unwrap();
        main.host
            .set_sub_param(source.index as usize, plugin_host::ParamId(5), 13.0)
            .unwrap();
    }
    assert!(
        shared
            .load_sub_state(child, &harness::fixture_state(0.0))
            .is_err()
    );
    assert_eq!(shared.child_instances(), vec![(child, source)]);
    let current = shared
        .main()
        .host
        .save_instance_state(source.index as usize)
        .unwrap();
    assert_eq!(f64::from_le_bytes(current[..8].try_into().unwrap()), 2.0);
}

/// Removing unrelated nodes preserves held native voices even while the edited graph cannot compile.
#[test]
fn non_child_deletion_does_not_restart_the_playing_children() {
    use audio_graph_engine::{Constant, Math, MathOp, PortKey};
    use nice_plug::midi::{Channel, Key, VoiceID};
    use nice_plug::prelude::NoteEvent;
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let shared = wrapper.shared().clone();
    let child = shared
        .load(&fixture_as_clap("remove-unrelated-node"))
        .unwrap();
    shared.adopt_default_patch();
    let (first, second) = shared
        .edit_graph_data(|graph| {
            let notes = graph.add(NodeKind::NoteIn, [0.0; 2]);
            assert!(graph.connect(notes, PortKey::Fixed(0), child, PortKey::Fixed(0)));
            (
                graph.add(NodeKind::Constant(Constant { value: 1.0 }), [0.0; 2]),
                graph.add(NodeKind::Constant(Constant { value: 0.5 }), [0.0; 2]),
            )
        })
        .unwrap();
    shared.publish_graph();
    let mut daw = harness::Daw::playing();
    daw.incoming.push(NoteEvent::NoteOn {
        timing: 0,
        voice_id: VoiceID::ID(17),
        channel: Channel::Number(0),
        key: Key::Number(60),
        velocity: 1.0,
    });
    let mut block = harness::Block::silent(64);
    block.fill(0.0).process(&mut wrapper, &mut daw);
    assert_eq!(block.peak(), 0.25);
    let epoch = shared.document_generation();
    assert!(
        shared
            .edit_graph(epoch, GraphEdit::RemoveNode(first))
            .unwrap()
    );
    block.fill(0.0).process(&mut wrapper, &mut daw);
    assert_eq!(block.peak(), 0.25);
    assert!(
        !daw.outgoing
            .iter()
            .any(|event| matches!(event, NoteEvent::VoiceTerminated { .. }))
    );
    let generation = shared.generation();
    assert!(
        !shared
            .edit_graph(epoch, GraphEdit::RemoveNode(first))
            .unwrap()
    );
    assert_eq!(shared.generation(), generation);
    shared
        .edit_graph_data(|graph| {
            let a = graph.add(
                NodeKind::Math(Math {
                    op: MathOp::Add,
                    b: 0.0,
                }),
                [0.0; 2],
            );
            let b = graph.add(
                NodeKind::Math(Math {
                    op: MathOp::Add,
                    b: 0.0,
                }),
                [0.0; 2],
            );
            graph.node_mut(a).unwrap().always_on = true;
            assert!(graph.connect(a, PortKey::Fixed(0), b, PortKey::Fixed(0)));
            assert!(graph.connect(b, PortKey::Fixed(0), a, PortKey::Fixed(0)));
        })
        .unwrap();
    shared.publish_graph();
    assert!(shared.patch().compile_error.is_some());
    assert!(
        shared
            .edit_graph(epoch, GraphEdit::RemoveNode(second))
            .is_err()
    );
    block.fill(0.0).process(&mut wrapper, &mut daw);
    assert_eq!(block.peak(), 0.25);
    assert!(
        !daw.outgoing
            .iter()
            .any(|event| matches!(event, NoteEvent::VoiceTerminated { .. }))
    );
}
