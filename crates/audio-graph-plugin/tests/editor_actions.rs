//! Everything the editor's buttons do, without the editor.
//!
//! The egui layer is a thin shell over [`Shared`]: each control resolves to one
//! call here. Driving those calls directly against a real installed plugin
//! covers the part that can actually be wrong — the load/bind/activate ordering
//! — and leaves only the drawing to be checked by eye.
//!
//! The plugins driven are the ones the developer names in
//! `AUDIO_GRAPH_TEST_PLUGINS` (see `.env.example` at the repository root);
//! the tests that need one skip when none is named.
//!
//! The tests that drive an installed plugin hold [`installed`] throughout. VST3
//! pins its objects to the thread that created them and a module belongs to one
//! thread at a time, while the harness runs each `#[test]` on a thread of its
//! own: two of them opening the same module at once would see it busy, skip to
//! another candidate, and test a different plugin from one run to the next.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

mod harness;
mod support;
use support::{connect, retain_children};

use audio_graph_plugin::{SLOT_COUNT, SUB_HOST};
use audio_graph_plugin::{Shared, WrapperParams};
use plugin_host::{AudioConfig, RestartReason};
use subhost_adapter::SubHost;

struct SilentHost;

impl subhost_adapter::SubHostContext for SilentHost {
    fn host_name(&self) -> &str {
        "editor-actions test"
    }
    fn request_restart(&self, _source: subhost_adapter::InstanceId, _reason: RestartReason) {}
    fn latency_changed(&self, _source: subhost_adapter::InstanceId, _samples: u32) {}
    fn param_edited(
        &self,
        _source: subhost_adapter::InstanceId,
        _id: plugin_host::ParamId,
        _value: f64,
    ) {
    }
}

/// Serialises the tests that load installed plugins; see the module comment.
fn installed() -> MutexGuard<'static, ()> {
    static INSTALLED: Mutex<()> = Mutex::new(());
    INSTALLED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How many modules to try before giving up.
const CANDIDATES: usize = 6;

/// A plugin to test against: the first of the listed ones that has parameters.
///
/// Only a stereo effect qualifies: the tests activate it with a stereo input, which an
/// instrument or a mono effect refuses.
fn a_plugin_with_parameters()
-> Option<(std::path::PathBuf, Arc<Shared>, audio_graph_engine::NodeId)> {
    for path in candidate_paths().into_iter().take(CANDIDATES) {
        let name = path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        eprintln!("trying {name}");

        let params = WrapperParams::new();
        let shared = Shared::new(SubHost::new(Arc::new(SilentHost), SUB_HOST), params);
        let Ok(node) = shared.load(&path) else {
            continue;
        };
        let instance = runtime_instance(&shared, node);
        let layout = shared.main().host.io_layout(instance);
        let stereo_effect = layout.main_input_channels() == 2
            && layout.outputs.first().is_some_and(|bus| bus.channels == 2);
        if stereo_effect && !shared.main().host.params(instance).is_empty() {
            shared.adopt_default_patch();
            return Some((path, shared, node));
        }
    }
    None
}

fn runtime_instance(shared: &Shared, node: audio_graph_engine::NodeId) -> usize {
    shared
        .child_instances()
        .into_iter()
        .find_map(|(id, source)| (id == node).then_some(source.index as usize))
        .expect("the child is loaded")
}

/// The plugins named in `AUDIO_GRAPH_TEST_PLUGINS`, either format.
fn candidate_paths() -> Vec<std::path::PathBuf> {
    let _ = dotenvy::dotenv();
    std::env::var_os("AUDIO_GRAPH_TEST_PLUGINS")
        .map(|list| std::env::split_paths(&list).collect())
        .unwrap_or_default()
}

#[test]
fn the_editors_actions_work_against_an_installed_plugin() {
    let _installed = installed();
    let _thread = plugin_host::init_thread().unwrap();
    let Some((path, shared, node)) = a_plugin_with_parameters() else {
        eprintln!("no plugin with parameters in AUDIO_GRAPH_TEST_PLUGINS; skipping");
        return;
    };
    eprintln!("driving the editor's actions against {}", path.display());

    // The DAW has activated us, so the editor's later loads have a
    // configuration to activate against.
    shared.main().config = Some(AudioConfig {
        sample_rate: 48_000.0,
        max_block_size: 512,
        input_channels: 2,
        output_channels: 2,
        aux_inputs: Default::default(),
        aux_outputs: Default::default(),
        offline: true,
        ..Default::default()
    });

    // Clicking an entry in the plugin list.
    shared.load_into(node, &path).expect("reload from the list");
    let instance = runtime_instance(&shared, node);
    assert!(shared.main().host.is_loaded(instance));
    assert!(
        shared.has_processors(),
        "a load while the DAW is running has to leave the sub-plugin processing; \
         otherwise picking a plugin mid-session silently mutes the track"
    );

    // Clicking a parameter row: bind, then re-activate so the processor picks
    // the new target up.
    let first = shared.main().host.params(instance)[0].clone();
    shared.bind_slot(node, 0, first.id).expect("bind");
    shared.rebind().expect("rebind");
    assert!(
        shared.main().host.slots().resolved(0).is_some(),
        "the binding has to resolve against the plugin it was just made from"
    );
    assert!(shared.has_processors(), "still processing after a rebind");

    // Every edit writes the state back, so the DAW always has something current
    // to save.
    shared.store_state();
    let saved = shared.params().state.current();
    assert!(
        saved.contains(&first.name),
        "the binding is missing from the saved state"
    );

    // The "Open plugin GUI" button is deliberately *not* exercised here.
    // Opening a real editor needs somebody pumping the Win32 message loop, and
    // a test binary is not pumping one; several plugins simply block. That path
    // already has a harness built for it — `host-cli sweep --gui` runs it across
    // every installed plugin, in both teardown orders, one child process each.

    // "x" on a slot row.
    shared.clear_slot(0).unwrap();
    shared.rebind().expect("rebind after clearing");
    assert!(shared.main().host.slots().resolved(0).is_none());

    // "Unload".
    shared.unload();
    assert!(!shared.main().host.is_loaded(instance));
    assert!(
        !shared.has_processors(),
        "unloading has to take the processor with it, or the audio thread keeps \
         a processor whose plugin is gone"
    );
}

/// An internal gain consumes the parameter without requiring a native child.
fn param_sink(graph: &mut audio_graph_engine::Graph) -> audio_graph_engine::NodeId {
    use audio_graph_engine::{AudioIn, AudioOut, Mix, NodeKind};
    if let Some(node) = graph
        .nodes
        .iter()
        .find(|node| matches!(node.kind, NodeKind::Mix(_)))
    {
        return node.id;
    }
    let input = graph.add(
        NodeKind::AudioIn(AudioIn {
            bus: 0,
            channels: 2,
        }),
        [0.0; 2],
    );
    let mix = graph.add(NodeKind::Mix(Mix::new(2, [0.0])), [200.0, 0.0]);
    let output = graph.add(
        NodeKind::AudioOut(AudioOut {
            bus: 0,
            channels: 2,
        }),
        [400.0, 0.0],
    );
    connect(graph, input, 0, mix, 0);
    connect(graph, mix, 0, output, 0);
    mix
}

/// The lane `param_sink`'s parameter is driven through.
const SINK_LANE: usize = SLOT_COUNT + audio_graph_engine::MAX_GRAPH_PARAMS;

/// Verifies that an editor-constructed graph publishes and drives parameters in the engine.
#[test]
fn a_graph_built_the_way_the_editor_builds_one_drives_a_parameter() {
    use audio_graph_engine::{BlockContext, Engine, Lfo, Math, MathOp, NodeKind, Rate, Waveform};

    let params = WrapperParams::new();
    let shared = Shared::new(SubHost::new(Arc::new(SilentHost), SUB_HOST), params);

    // Dropping three nodes on the canvas and wiring them up.
    shared
        .edit_graph_data(|graph| {
            *graph = audio_graph_engine::Graph::new();
            let lfo = graph.add(
                NodeKind::Lfo(Lfo {
                    waveform: Waveform::Saw,
                    rate: Rate::Hz(2.0),
                    phase: 0.0,
                    depth: 0.5,
                    offset: 0.5,
                }),
                [0.0, 0.0],
            );
            let half = graph.add(
                NodeKind::Math(Math {
                    op: MathOp::Multiply,
                    b: 0.5,
                }),
                [200.0, 0.0],
            );
            let out = param_sink(graph);
            connect(graph, lfo, 0, half, 0);
            connect(graph, half, 0, out, 1);
        })
        .unwrap();
    shared.publish_graph();
    assert!(
        shared.patch().compile_error.is_none(),
        "a valid graph must compile"
    );

    // The audio thread's side of the hand-off.
    let mut engine = Engine::new();
    assert!(
        shared.adopt_program(&mut engine),
        "the program has to arrive without a lock"
    );
    assert!(engine.drives_lane(SINK_LANE));
    assert!(
        (0..SLOT_COUNT).all(|slot| !engine.drives_lane(slot)),
        "the DAW keeps every slot lane"
    );

    let mut slots = vec![0.9; audio_graph_plugin::LANES];
    let mut lowest = f64::INFINITY;
    let mut highest = f64::NEG_INFINITY;
    for _ in 0..2000 {
        slots[SINK_LANE] = 0.9;
        engine.run(
            &BlockContext {
                sample_rate: 48_000.0,
                tempo_bpm: 120.0,
                frames: 32,
                offset: 0,
                row: 0,
                block: 32,
            },
            &mut slots,
        );
        lowest = lowest.min(slots[SINK_LANE]);
        highest = highest.max(slots[SINK_LANE]);
    }
    assert!(
        highest > 0.45 && lowest < 0.05,
        "the parameter should sweep 0..0.5, got {lowest}..{highest}"
    );
    assert_eq!(
        slots[4], 0.9,
        "the graph must not touch a lane it does not drive"
    );

    // A graph the user has broken keeps the working program running.
    shared
        .edit_graph_data(|graph| {
            let a = graph.add(
                NodeKind::Math(Math {
                    op: MathOp::Add,
                    b: 0.0,
                }),
                [0.0, 200.0],
            );
            let b = graph.add(
                NodeKind::Math(Math {
                    op: MathOp::Add,
                    b: 0.0,
                }),
                [0.0, 300.0],
            );
            let out = param_sink(graph);
            connect(graph, a, 0, b, 0);
            connect(graph, b, 0, a, 0);
            connect(graph, b, 0, out, 1);
        })
        .unwrap();
    shared.publish_graph();
    assert!(
        shared.patch().compile_error.is_some(),
        "a cycle has to be reported"
    );
    assert!(
        !shared.adopt_program(&mut engine),
        "nothing new should have been published"
    );
    assert!(
        engine.drives_lane(SINK_LANE),
        "the last program that compiled keeps running"
    );
}

/// A new document starts with the audio through-connection visible on its canvas.
#[test]
fn a_new_document_has_a_default_graph() {
    use audio_graph_engine::{AudioIn, AudioOut, NodeKind};

    let shared = Shared::new(
        SubHost::new(Arc::new(SilentHost), SUB_HOST),
        WrapperParams::new(),
    );
    let graph = shared.graph();
    assert_eq!(graph.nodes.len(), 2);
    assert!(matches!(
        graph.nodes[0].kind,
        NodeKind::AudioIn(AudioIn { bus: 0, .. })
    ));
    assert!(matches!(
        graph.nodes[1].kind,
        NodeKind::AudioOut(AudioOut { bus: 0, .. })
    ));
    assert_eq!(graph.links.len(), 1, "and it is wired");
}

/// Default routing leaves a user-built graph intact.
#[test]
fn adoption_leaves_an_existing_graph_alone() {
    use audio_graph_engine::{Constant, NodeKind};

    let shared = Shared::new(
        SubHost::new(Arc::new(SilentHost), SUB_HOST),
        WrapperParams::new(),
    );
    shared
        .edit_graph_data(|graph| {
            graph.add(NodeKind::Constant(Constant { value: 0.5 }), [0.0, 0.0]);
        })
        .unwrap();
    let before = shared.graph();
    shared.adopt_default_patch();
    assert_eq!(shared.graph(), before);
}

/// Adding a child to a custom three-node layout never rewires the user's existing connection.
#[test]
fn adoption_requires_the_untouched_default_route() {
    let _thread = plugin_host::init_thread().unwrap();
    let wrapper = audio_graph_plugin::Wrapper::default();
    let shared = wrapper.shared();
    let child = shared
        .load(&harness::fixture_as_clap("adopt-custom-patch"))
        .unwrap();
    shared
        .edit_graph_data(|graph| {
            graph.links.clear();
            connect(graph, child, 0, 1, 0);
        })
        .unwrap();
    let before = shared.graph();
    shared.adopt_default_patch();
    assert_eq!(shared.graph(), before);
}

/// Verify that graph structure and parameters survive state serialization round trips.
#[test]
fn a_graph_survives_the_state_round_trip() {
    use audio_graph_engine::{Constant, Graph, NodeKind};

    let params = WrapperParams::new();
    let shared = Shared::new(SubHost::new(Arc::new(SilentHost), SUB_HOST), params.clone());
    shared.set_quantum(64);
    shared.set_resolution(4);
    shared
        .edit_graph_data(|graph| {
            *graph = Graph::new();
            let c = graph.add(NodeKind::Constant(Constant { value: 0.25 }), [10.0, 20.0]);
            let out = param_sink(graph);
            connect(graph, c, 0, out, 1);
        })
        .unwrap();
    shared.store_state();

    let json = params.state.current();
    let saved: audio_graph_plugin::WrapperState = serde_json::from_str(&json).unwrap();
    assert_eq!(saved.settings.sub_block, 64);
    assert_eq!(saved.settings.param_resolution, 4);

    let document = audio_graph_plugin::Document::decode(&json).unwrap();
    let restored = document.graph();
    assert_eq!(restored, &shared.graph());
    let constant = restored
        .nodes
        .iter()
        .find(|n| matches!(n.kind, NodeKind::Constant(Constant { .. })))
        .expect("the constant was saved");
    assert_eq!(
        constant.pos,
        [10.0, 20.0],
        "positions are part of the patch"
    );
    assert!(
        restored
            .nodes
            .iter()
            .all(|node| !matches!(node.kind, NodeKind::Plugin(_))),
        "a graph does not need a sub-plugin to be saved"
    );
}

/// A discovered parameter socket drives its native target through the graph's stable port key.
#[test]
fn a_plugin_node_discovers_its_sockets_and_its_parameter_socket_drives_something() {
    let _thread = plugin_host::init_thread().unwrap();
    use audio_graph_engine::{AudioIn, AudioOut, Constant, NodeKind, Plugin, PortKey};

    let path = harness::fixture_as_clap("editor-parameter-socket");
    let mut wrapper = audio_graph_plugin::Wrapper::default();
    wrapper
        .activate(
            audio_graph_plugin::WrapperKind::Effect,
            &harness::fx_layout(),
            &harness::LIVE,
        )
        .unwrap();
    let shared = wrapper.shared().clone();

    let node = shared
        .add_plugin(&path, [0.0, 0.0])
        .expect("add another plugin node");
    let instance = runtime_instance(&shared, node);
    let ports = match &shared.graph().node(node).unwrap().kind {
        NodeKind::Plugin(plugin) => plugin.ports.clone(),
        _ => panic!("the node should be a plugin"),
    };
    assert!(
        !ports.audio_out.is_empty(),
        "discovery finds the output bus"
    );
    assert!(
        ports.params.is_empty(),
        "parameter sockets are selected by the user"
    );

    let first = shared.main().host.params(instance)[0].clone();
    shared
        .edit_graph_data(|graph| {
            retain_children(graph);
            let parameter = {
                let NodeKind::Plugin(Plugin { ports }) = &mut graph.node_mut(node).unwrap().kind
                else {
                    unreachable!()
                };
                assert!(ports.add_param(first.id.0, first.name.clone()));
                PortKey::row(ports.params.last().unwrap().row_id, 1)
            };
            let constant = graph.add(NodeKind::Constant(Constant { value: 0.25 }), [-200.0, 0.0]);
            assert!(graph.connect(constant, PortKey::Fixed(0), node, parameter));
            let input = graph.add(
                NodeKind::AudioIn(AudioIn {
                    bus: 0,
                    channels: 2,
                }),
                [-200.0, 120.0],
            );
            connect(graph, input, 0, node, 0);
            let out = graph.add(
                NodeKind::AudioOut(AudioOut {
                    bus: 0,
                    channels: 2,
                }),
                [200.0, 0.0],
            );
            connect(graph, node, 0, out, 0);
        })
        .unwrap();
    shared.publish_graph();

    assert!(
        shared.patch().compile_error.is_none(),
        "the graph should compile: {:?}",
        shared.patch().compile_error
    );
    let state = shared.main();
    assert_eq!(
        state.graph_params.len(),
        1,
        "the parameter socket becomes one lane"
    );
    assert_eq!(state.graph_params[0].instance, instance as u32);
    assert_eq!(state.graph_params[0].param, first.id.0);
    assert!(
        state
            .instance_io
            .iter()
            .any(|io| io.instance == instance as u32),
        "the owned node uses its runtime instance"
    );
    drop(state);
    let mut block = harness::Block::silent(64);
    block
        .fill(0.25)
        .process(&mut wrapper, &mut harness::Daw::playing());
    assert_eq!(block.peak(), 0.125);
}
