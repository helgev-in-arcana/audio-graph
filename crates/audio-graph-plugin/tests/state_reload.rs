mod harness;
mod support;
use audio_graph_engine::{CompileEnv, NodeId, NodeKind, Plugin};
use audio_graph_plugin::{Document, ErrorSource, GraphEdit, Wrapper, WrapperKind, WrapperState};
use harness::{Block, Daw, LIVE, fixture_as_clap, fx_layout};

fn prepared(name: &str) -> (Wrapper, NodeId, std::path::PathBuf) {
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let path = fixture_as_clap(name);
    let child = wrapper.shared().load(&path).unwrap();
    wrapper.shared().adopt_default_patch();
    wrapper.store_state();
    (wrapper, child, path)
}
fn saved(wrapper: &Wrapper) -> WrapperState {
    serde_json::from_str(&wrapper.wrapper_params().state.current()).unwrap()
}
fn record<'a>(
    state: &'a mut WrapperState,
    wrapper: &Wrapper,
    node: NodeId,
) -> &'a mut audio_graph_plugin::NodeRecord {
    let uuid = wrapper.shared().graph().node(node).unwrap().uuid;
    state
        .graph
        .nodes
        .iter_mut()
        .find(|record| record.id == uuid)
        .unwrap()
}
fn reload(wrapper: &mut Wrapper, state: &WrapperState) {
    wrapper
        .wrapper_params()
        .state
        .replace(serde_json::to_string(state).unwrap());
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
}

/// A saved wire to MIDI-only input one plays there until the row is removed and rewired to input zero.
#[test]
fn a_selected_child_note_input_survives_reload_and_removal() {
    use audio_graph_engine::PortKey;
    use nice_plug::midi::{Channel, Key, VoiceID};
    use nice_plug::prelude::NoteEvent;

    fn play(wrapper: &mut Wrapper, port: u16) {
        assert_eq!(
            wrapper.shared().main().instance_io[0].note_inputs,
            (0..=port).collect::<Vec<_>>()
        );
        let mut daw = Daw::playing();
        daw.incoming.push(NoteEvent::NoteOn {
            timing: 0,
            voice_id: VoiceID::ID(17),
            channel: Channel::Number(0),
            key: Key::Number(60),
            velocity: 1.0,
        });
        let mut block = Block::silent(64);
        block.process(wrapper, &mut daw);
        assert_eq!(block.peak(), 0.25);
        daw.incoming.push(NoteEvent::NoteOff {
            timing: 0,
            voice_id: VoiceID::ID(17),
            channel: Channel::Number(0),
            key: Key::Number(60),
            velocity: 0.0,
        });
        block.fill(0.).process(wrapper, &mut daw);
        assert_eq!(block.peak(), 0.);
    }

    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, child, _) = prepared("selected-notes.midi-input");
    let extra = wrapper
        .shared()
        .edit_graph_data(|graph| {
            let notes = graph.add(NodeKind::NoteIn, [0.; 2]);
            let node = graph.node_mut(child).unwrap();
            let NodeKind::Plugin(plugin) = &mut node.kind else {
                panic!()
            };
            assert!(plugin.ports.show_note_input(1));
            let key = node.kind.input_ports().last().unwrap().key;
            assert!(graph.connect(notes, PortKey::Fixed(0), child, key));
            key
        })
        .unwrap();
    wrapper.shared().publish_graph();
    play(&mut wrapper, 1);
    wrapper.store_state();
    let mut state = saved(&wrapper);
    assert_eq!(record(&mut state, &wrapper, child).data_version, 2);
    drop(wrapper);

    let mut wrapper = Wrapper::default();
    reload(&mut wrapper, &state);
    play(&mut wrapper, 1);
    let child = wrapper.shared().child_instances()[0].0;
    wrapper
        .shared()
        .edit_graph_data(|graph| {
            let notes = graph.source_of(child, extra).unwrap();
            assert!(graph.remove_input(child, extra));
            assert!(graph.connect(notes.node, notes.port, child, PortKey::Fixed(0)));
        })
        .unwrap();
    wrapper.shared().publish_graph();
    play(&mut wrapper, 0);
    wrapper.store_state();
    assert_eq!(
        record(&mut saved(&wrapper), &wrapper, child).data_version,
        1
    );
}

/// Native metadata changes retain the identity of a connected parameter row.
#[test]
fn native_port_refresh_preserves_parameter_targets() {
    let _thread = plugin_host::init_thread().unwrap();
    let (wrapper, child, _) = prepared("port-refresh");
    wrapper
        .shared()
        .edit_graph_data(|graph| {
            support::retain_children(graph);
            let NodeKind::Plugin(plugin) = &mut graph.node_mut(child).unwrap().kind else {
                panic!()
            };
            plugin.ports = audio_graph_engine::PluginPorts::new(&[2, 2, 2], &[2], true, 0).unwrap();
            plugin.ports.add_param(0, "Gain");
            plugin.ports.add_param(1, "Offset");
            let key = audio_graph_engine::PortKey::row(plugin.ports.params[0].row_id, 1);
            let value = graph.add(
                NodeKind::Constant(audio_graph_engine::Constant { value: 0.75 }),
                [0.0; 2],
            );
            let output = graph.add(
                NodeKind::AudioOut(audio_graph_engine::AudioOut {
                    bus: 0,
                    channels: 2,
                }),
                [0.0; 2],
            );
            graph.connect(value, audio_graph_engine::PortKey::Fixed(0), child, key);
            support::connect(graph, child, 0, output, 0);
        })
        .unwrap();
    let mappings: Vec<_> = wrapper
        .shared()
        .child_instances()
        .into_iter()
        .map(|(node, source)| (node, source.index))
        .collect();
    let before = audio_graph_engine::compile(
        &wrapper.shared().graph(),
        CompileEnv {
            slot_count: 32,
            instances: &mappings,
        },
    )
    .unwrap()
    .param_targets()
    .to_vec();
    wrapper.shared().discover_ports(child).unwrap();
    let after = audio_graph_engine::compile(
        &wrapper.shared().graph(),
        CompileEnv {
            slot_count: 32,
            instances: &mappings,
        },
    )
    .unwrap();
    assert_eq!(after.param_targets(), before);
    assert_eq!(before[0].param, 0);
}

/// A preset replaces the playing document without confusing reactivation with an ordinary save.
#[test]
fn a_project_loaded_over_a_running_patch_is_read_in() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, _, _) = prepared("state-reload-fixture");
    let original = saved(&wrapper);
    let wires = wrapper.shared().graph().links.len();
    assert!(wires > 0);
    wrapper
        .shared()
        .edit_graph_data(|graph| graph.links.clear())
        .unwrap();
    wrapper.shared().publish_graph();
    wrapper.store_state();
    assert!(wrapper.shared().graph().links.is_empty());
    reload(&mut wrapper, &original);
    assert_eq!(wrapper.shared().graph().links.len(), wires);
    let epoch = wrapper.shared().document_generation();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    assert_eq!(wrapper.shared().document_generation(), epoch);
}

/// An unavailable child keeps its payload and wiring until its exact identity becomes loadable.
#[test]
fn unavailable_plugins_keep_their_wiring_through_save_and_recovery() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, child, path) = prepared("missing-state");
    wrapper
        .shared()
        .bind_slot(child, 0, plugin_host::ParamId(0))
        .unwrap();
    let original = saved(&wrapper);
    let mut missing = original.clone();
    record(&mut missing, &wrapper, child).data["reference"]["path_hint"] =
        "not-installed.clap".into();
    record(&mut missing, &wrapper, child).data["reference"]["plugin_id"] = "absent.fixture".into();
    reload(&mut wrapper, &missing);
    assert!(wrapper.shared().child_instances().is_empty());
    assert!(wrapper.shared().restore_error().is_none());
    wrapper.store_state();
    let retained = saved(&wrapper);
    assert_eq!(retained.graph, missing.graph);
    assert_eq!(retained.slots, missing.slots);
    assert!(!path.as_os_str().is_empty());
    reload(&mut wrapper, &original);
    assert_eq!(wrapper.shared().child_instances().len(), 1);
    assert_eq!(saved(&wrapper).slots, original.slots);
}

/// A catalogue refresh restores a moved child without assigning a new document identity.
#[test]
fn a_moved_plugin_comes_back_after_a_scan() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, child, path) = prepared("moved-state");
    let mut state = saved(&wrapper);
    record(&mut state, &wrapper, child).data["reference"]["path_hint"] =
        path.with_extension("gone").display().to_string().into();
    reload(&mut wrapper, &state);
    assert!(wrapper.shared().child_instances().is_empty());
    assert!(wrapper.shared().error_message(ErrorSource::State).is_some());
    let epoch = wrapper.shared().document_generation();
    let classes = plugin_host::scan_module(&path)
        .unwrap()
        .into_iter()
        .map(|class| plugin_scan::catalogue::Class {
            id: class.identity.plugin_id,
            name: class.name,
            category: class.category,
            is_instrument: class.is_instrument,
        })
        .collect();
    let known = vec![plugin_scan::catalogue::Module {
        stamp: plugin_scan::catalogue::stamp_of(&path),
        path,
        format: plugin_host::Format::Clap,
        classes,
        error: None,
    }];
    assert_eq!(wrapper.shared().find_missing_children(&known), Ok(1));
    assert_eq!(wrapper.shared().error_message(ErrorSource::State), None);
    assert_eq!(wrapper.shared().document_generation(), epoch);
    assert_eq!(wrapper.shared().child_instances()[0].0, child);
    assert_eq!(wrapper.shared().find_missing_children(&known), Ok(0));
    assert_eq!(wrapper.shared().error_message(ErrorSource::State), None);
    let mut block = Block::silent(64);
    block.fill(0.25).process(&mut wrapper, &mut Daw::playing());
    assert!(block.peak() > 0.0);
}

/// Resolving one child must leave the other child's warning and an unrelated save error intact.
#[test]
fn missing_child_warnings_follow_their_own_node() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, a, path) = prepared("missing-notices");
    let b = wrapper.shared().load(&path).unwrap();
    wrapper.store_state();
    let mut state = saved(&wrapper);
    for (child, name) in [(a, "Child A"), (b, "Child B")] {
        let reference = &mut record(&mut state, &wrapper, child).data["reference"];
        reference["display_name"] = name.into();
        reference["path_hint"] = "not-installed.clap".into();
        reference["plugin_id"] = "absent.fixture".into();
    }
    reload(&mut wrapper, &state);
    let shared = wrapper.shared();
    let epoch = shared.document_generation();
    let warning = || shared.error_message(ErrorSource::State).unwrap();
    assert!(warning().contains("Child A") && warning().contains("Child B"));
    shared.report_error(epoch, ErrorSource::State, "save failed");
    shared.load_into(a, &path).unwrap();
    assert!(!warning().contains("Child A"));
    assert!(warning().contains("Child B") && warning().contains("save failed"));
    shared.edit_graph(epoch, GraphEdit::RemoveNode(b)).unwrap();
    assert_eq!(warning(), "save failed");
}

/// Alpha, future and malformed documents remain intact and silent until explicit replacement.
#[test]
fn unreadable_documents_are_retained_until_a_valid_load_or_explicit_replacement() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, child, _) = prepared("retained-state");
    let valid = wrapper.wrapper_params().state.current();
    let mut future = saved(&wrapper);
    future.version += 1;
    let mut unknown = saved(&wrapper);
    record(&mut unknown, &wrapper, child).data_version += 1;
    for raw in [
        "{\"version\":1}".to_string(),
        "not json".to_string(),
        serde_json::to_string(&future).unwrap(),
        serde_json::to_string(&unknown).unwrap(),
        valid.replace("\"sub_block\":32", "\"sub_block\":32,\"sub_block\":16"),
    ] {
        wrapper.wrapper_params().state.replace(raw.clone());
        wrapper
            .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
            .unwrap();
        assert!(wrapper.shared().restore_error().is_some());
        assert!(wrapper.shared().child_instances().is_empty());
        for _ in 0..2 {
            wrapper.store_state();
            assert_eq!(wrapper.wrapper_params().state.current(), raw);
            let mut block = Block::silent(64);
            block.fill(1.0).process(&mut wrapper, &mut Daw::playing());
            assert_eq!(block.peak(), 0.0);
        }
        wrapper.wrapper_params().state.replace(valid.clone());
        wrapper
            .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
            .unwrap();
        assert!(wrapper.shared().restore_error().is_none());
    }
    wrapper.wrapper_params().state.replace("unreadable".into());
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    wrapper.shared().start_new_graph().unwrap();
    assert!(wrapper.shared().restore_error().is_none());
    assert!(Document::decode(&wrapper.wrapper_params().state.current()).is_ok());
}

/// A child that rejects its saved chunk cannot replace that chunk with a fresh native default.
#[test]
fn rejected_child_state_survives_saves_and_retries() {
    let _thread = plugin_host::init_thread().unwrap();
    let (mut wrapper, child, _) = prepared("rejected-child");
    let mut state = saved(&wrapper);
    record(&mut state, &wrapper, child).data["state"] =
        audio_graph_plugin::base64_encode(&[1, 2, 3, 4]).into();
    reload(&mut wrapper, &state);
    assert!(wrapper.shared().restore_error().is_none());
    assert!(wrapper.shared().child_instances().is_empty());
    wrapper.store_state();
    assert_eq!(saved(&wrapper).graph, state.graph);
    assert_eq!(wrapper.shared().find_missing_children(&[]), Ok(0));
    assert_eq!(saved(&wrapper).graph, state.graph);
}

/// Deleting the owning node removes its chunk and bindings, while unloading native resources does not.
#[test]
fn only_document_deletion_removes_saved_child_ownership() {
    let _thread = plugin_host::init_thread().unwrap();
    let (wrapper, child, _) = prepared("owned-child");
    wrapper
        .shared()
        .bind_slot(child, 0, plugin_host::ParamId(0))
        .unwrap();
    let original = saved(&wrapper);
    wrapper.shared().unload_instance(child);
    wrapper.store_state();
    assert_eq!(saved(&wrapper).graph, original.graph);
    assert_eq!(saved(&wrapper).slots, original.slots);
    wrapper
        .shared()
        .edit_graph(
            wrapper.shared().document_generation(),
            GraphEdit::RemoveNode(child),
        )
        .unwrap();
    let state = saved(&wrapper);
    assert!(
        !state
            .graph
            .nodes
            .iter()
            .any(|node| node.type_uuid == Plugin::TYPE_ID)
    );
    assert!(state.slots[0].binding.is_none());
}

/// A host preset delivery resets latched execution state, while ordinary reactivation preserves it.
#[test]
fn preset_replacement_resets_execution_even_when_the_json_is_identical() {
    use audio_graph_engine::{AudioIn, AudioOut, Graph, KeyParam, KeyParamMode, Mix, PortKey};
    use nice_plug::midi::{Channel, Key, VoiceID};
    use nice_plug::prelude::NoteEvent;
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    let param = wrapper
        .shared()
        .edit_graph_data(|graph| {
            *graph = Graph::new();
            let input = graph.add(
                NodeKind::AudioIn(AudioIn {
                    bus: 0,
                    channels: 2,
                }),
                [0.0; 2],
            );
            let notes = graph.add(NodeKind::NoteIn, [0.0; 2]);
            let param = graph.add(
                NodeKind::KeyParam(KeyParam::new(
                    KeyParamMode::Select,
                    [(60, -12.0), (61, -6.0)],
                    true,
                )),
                [0.0; 2],
            );
            let mix = graph.add(NodeKind::Mix(Mix::new(2, vec![0.0])), [0.0; 2]);
            let output = graph.add(
                NodeKind::AudioOut(AudioOut {
                    bus: 0,
                    channels: 2,
                }),
                [0.0; 2],
            );
            support::connect(graph, input, 0, mix, 0);
            support::connect(graph, notes, 0, param, 0);
            support::connect(graph, param, 0, mix, 1);
            support::connect(graph, mix, 0, output, 0);
            param
        })
        .unwrap();
    wrapper.shared().publish_graph();
    wrapper.store_state();
    let original = wrapper.wrapper_params().state.current();
    let mut daw = Daw::playing();
    let heard = |wrapper: &mut Wrapper, daw: &mut Daw| {
        for _ in 0..2 {
            Block::silent(64).fill(1.0).process(wrapper, daw);
        }
        wrapper
            .shared()
            .live_sockets(wrapper.shared().document_generation())
            .into_iter()
            .find_map(|(socket, value)| (socket == (param, PortKey::Fixed(0))).then_some(value))
            .unwrap()
    };
    assert_eq!(heard(&mut wrapper, &mut daw), -12.0);
    daw.incoming.push(NoteEvent::NoteOn {
        timing: 0,
        voice_id: VoiceID::Wildcard,
        channel: Channel::Number(0),
        key: Key::Number(61),
        velocity: 1.0,
    });
    assert_eq!(heard(&mut wrapper, &mut daw), -6.0);
    wrapper.deactivate();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    assert_eq!(heard(&mut wrapper, &mut daw), -6.0);
    assert_eq!(wrapper.wrapper_params().state.current(), original);
    wrapper.wrapper_params().state.replace(original);
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    assert_eq!(heard(&mut wrapper, &mut daw), -12.0);
}
