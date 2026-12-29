//! Golden snapshots of compiled programs for regression testing.
//!
//! Snapshot tests compare compiled [`Program`] outputs (including instruction order,
//! register allocations, buffer indices, and lane mappings) against expected
//! golden fixtures in `tests/golden/`.
//!
//! Golden snapshots can be regenerated using:
//! ```text
//! BLESS_GOLDEN=1 cargo test -p audio-graph-engine --test golden
//! ```

mod support;
use std::path::PathBuf;
use support::{ConnectByIndex, compile, ports as support_ports};

use audio_graph_engine::{
    AudioIn, AudioOut, Constant, Follow, Gate, Graph, Lfo, Math, MathOp, Mix, NodeId, NodeKind,
    NoteFollow, Plugin, PortType, RangeMap, Rate, SlotIn, Waveform, linear_to_db,
};

const SLOTS: usize = 32;

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

/// Custom settings and local bindings remain visible beside their core inputs.
#[test]
fn key_param_with_a_live_value() {
    use audio_graph_engine::{KeyParam, KeyParamMode};

    let mut graph = Graph::new();
    let notes = graph.add(NodeKind::NoteIn, [0.0; 2]);
    let value = graph.add(NodeKind::SlotIn(SlotIn { slot: 3 }), [0.0; 2]);
    let key = graph.add(
        NodeKind::KeyParam(KeyParam::new(
            KeyParamMode::Select,
            (vec![24, 25, 26]).into_iter().zip(
                (vec![0.1, 0.5, 0.9])
                    .into_iter()
                    .chain(std::iter::repeat(0.0)),
            ),
            true,
        )),
        [0.0; 2],
    );
    let sink = graph.add(stereo_plugin(0), [0.0; 2]);
    graph.node_mut(sink).unwrap().always_on = true;
    graph.connect_at(notes, 0, key, 0);
    graph.connect_at(value, 0, key, 2);
    graph.connect_at(key, 0, sink, plugin_param_port(&graph, sink));
    check("key_param_with_a_live_value", &graph);
}

/// Audio custom settings and prepared state remain visible without changing
/// the shared input/output buffer routing.
#[test]
fn audio_tremolo_with_note_control() {
    use audio_graph_engine::{AudioTremolo, Beats, KeySwitchMode, Ratio, TremoloKeys, TremoloRow};

    let mut graph = Graph::new();
    let audio = graph.add(
        NodeKind::AudioIn(AudioIn {
            bus: 0,
            channels: 2,
        }),
        [0.0; 2],
    );
    let notes = graph.add(NodeKind::NoteIn, [0.0; 2]);
    let tremolo = graph.add(
        NodeKind::AudioTremolo(AudioTremolo {
            channels: 2,
            keys: TremoloKeys {
                mode: KeySwitchMode::Select,
                rows: vec![TremoloRow {
                    key: 24,
                    step: Beats::new(1, 4),
                }],
                stop_key: 23,
                share: Ratio::EVEN,
            },
            fade_in_ms: 5.0,
            fade_out_ms: 5.0,
        }),
        [0.0; 2],
    );
    let out = graph.add(
        NodeKind::AudioOut(AudioOut {
            bus: 0,
            channels: 2,
        }),
        [0.0; 2],
    );
    graph.connect_at(audio, 0, tremolo, 0);
    graph.connect_at(notes, 0, tremolo, 1);
    graph.connect_at(tremolo, 0, out, 0);
    check("audio_tremolo_with_note_control", &graph);
}

/// A custom note processor exposes its resolved lane and initial owned state.
#[test]
fn midi_delay_with_a_live_time() {
    use audio_graph_engine::{Beats, MidiDelay};

    let mut graph = Graph::new();
    let input = graph.add(NodeKind::NoteIn, [0.0; 2]);
    let time = graph.add(NodeKind::SlotIn(SlotIn { slot: 4 }), [0.0; 2]);
    let delay = graph.add(
        NodeKind::MidiDelay(MidiDelay {
            seconds: 0.25,
            beats: Beats::new(1, 2),
            sync: false,
        }),
        [0.0; 2],
    );
    let sink = graph.add(
        NodeKind::Plugin(Plugin {
            ports: support_ports(Vec::new(), Vec::new(), Vec::new(), true, Vec::new(), 0),
        }),
        [0.0; 2],
    );
    graph.node_mut(sink).unwrap().always_on = true;
    graph.connect_at(input, 0, delay, 0);
    graph.connect_at(time, 0, delay, 1);
    graph.connect_at(delay, 0, sink, 0);
    check("midi_delay_with_a_live_time", &graph);
}

/// Compile `graph` and compare the pretty-printed program with `tests/golden/<name>.txt`.
fn check(name: &str, graph: &Graph) {
    let program =
        compile(graph, SLOTS).unwrap_or_else(|e| panic!("{name} failed to compile: {e:?}"));
    let actual = format!("{program:#?}\n");
    let path = golden_dir().join(format!("{name}.txt"));

    if std::env::var_os("BLESS_GOLDEN").is_some() {
        std::fs::create_dir_all(golden_dir()).unwrap();
        std::fs::write(&path, &actual).unwrap();
        return;
    }

    let expected = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "missing golden {}; re-run with BLESS_GOLDEN=1",
            path.display()
        )
    });
    assert_eq!(
        expected, actual,
        "compiled program for `{name}` changed; \
         if that was intended, re-run with BLESS_GOLDEN=1 and read the diff"
    );
}

// --- patch builders -------------------------------------------------------

fn lfo(rate: Rate) -> NodeKind {
    NodeKind::Lfo(Lfo {
        waveform: Waveform::Sine,
        rate,
        phase: 0.0,
        depth: 0.5,
        offset: 0.5,
    })
}

fn stereo_plugin(latency: u32) -> NodeKind {
    NodeKind::Plugin(Plugin {
        ports: support_ports(
            vec![2],
            vec![2],
            Vec::new(),
            false,
            vec![(7, "Drive".into())],
            latency,
        ),
    })
}

/// Helper creating a parameter sink plugin node with one parameter socket.
fn param_sink(graph: &mut Graph) -> NodeId {
    graph.add(
        NodeKind::Plugin(Plugin {
            ports: support_ports(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                false,
                vec![(7, "Drive".into())],
                0,
            ),
        }),
        [0.0, 0.0],
    )
}

fn audio_in(graph: &mut Graph, bus: u16, channels: u16) -> NodeId {
    graph.add(NodeKind::AudioIn(AudioIn { bus, channels }), [0.0, 0.0])
}

fn audio_out(graph: &mut Graph, bus: u16, channels: u16) -> NodeId {
    graph.add(NodeKind::AudioOut(AudioOut { bus, channels }), [0.0, 0.0])
}

// --- the shapes -----------------------------------------------------------

#[test]
fn default_patch() {
    check("default_patch", &Graph::default_patch());
}

#[test]
fn lfo_into_a_parameter() {
    let mut graph = Graph::new();
    let osc = graph.add(
        lfo(Rate::Beats(audio_graph_engine::Beats::new(4, 1))),
        [0.0, 0.0],
    );
    let out = param_sink(&mut graph);
    graph.connect_at(osc, 0, out, 0);
    check("lfo_into_a_parameter", &graph);
}

/// Both halves of `Math`'s fallback rule: input `b` wired, and input `b` left
/// to the node's own number.
#[test]
fn math_chain() {
    let mut graph = Graph::new();
    let slot = graph.add(NodeKind::SlotIn(SlotIn { slot: 0 }), [0.0, 0.0]);
    let expr = graph.add(
        NodeKind::NoteFollow(NoteFollow {
            what: Follow::Velocity,
        }),
        [0.0, 0.0],
    );
    // Two inputs wired: `b` is ignored.
    let both = graph.add(
        NodeKind::Math(Math {
            op: MathOp::Multiply,
            b: 0.25,
        }),
        [0.0, 0.0],
    );
    graph.connect_at(slot, 0, both, 0);
    graph.connect_at(expr, 0, both, 1);
    // One input wired: `b` is the constant.
    let fallback = graph.add(
        NodeKind::Math(Math {
            op: MathOp::Curve,
            b: 2.0,
        }),
        [0.0, 0.0],
    );
    graph.connect_at(both, 0, fallback, 0);
    let shaped = graph.add(
        NodeKind::RangeMap(RangeMap {
            in_lo: 0.0,
            in_hi: 1.0,
            out_lo: -1.0,
            out_hi: 1.0,
            clamp: true,
        }),
        [0.0, 0.0],
    );
    graph.connect_at(fallback, 0, shaped, 0);
    let out = param_sink(&mut graph);
    graph.connect_at(shaped, 0, out, 0);
    check("math_chain", &graph);
}

/// A gate with no fade: the parameter half switches the gain, the audio half
/// is a `Mix` of one. Pinned because the whole node is that arrangement, and
/// because the cheap shape is the one a fade must not cost anybody who did not
/// ask for it.
#[test]
fn gated_audio() {
    let mut graph = Graph::new();
    let src = audio_in(&mut graph, 0, 2);
    let control = graph.add(NodeKind::SlotIn(SlotIn { slot: 0 }), [0.0, 0.0]);
    let gate = graph.add(
        NodeKind::Gate(Gate {
            channels: 2,
            threshold: 0.5,
            invert: false,
            fade_in_ms: 0.0,
            fade_out_ms: 0.0,
        }),
        [0.0, 0.0],
    );
    let out = audio_out(&mut graph, 0, 2);
    graph.connect_at(src, 0, gate, 0);
    graph.connect_at(control, 0, gate, 1);
    graph.connect_at(gate, 0, out, 0);
    check("gated_audio", &graph);
}

/// The same gate with fade times: a `Fade` in place of the `Mix`, and a latch
/// for the gain it has reached.
///
/// Pinned because the two are one node with one control between them, and the
/// only place the shape of the compiled program forks on a setting rather than
/// on the wiring.
#[test]
fn gated_audio_with_fades() {
    let mut graph = Graph::new();
    let src = audio_in(&mut graph, 0, 2);
    let control = graph.add(NodeKind::SlotIn(SlotIn { slot: 0 }), [0.0, 0.0]);
    let gate = graph.add(
        NodeKind::Gate(Gate {
            channels: 2,
            threshold: 0.5,
            invert: false,
            fade_in_ms: 5.0,
            fade_out_ms: 20.0,
        }),
        [0.0, 0.0],
    );
    let out = audio_out(&mut graph, 0, 2);
    graph.connect_at(src, 0, gate, 0);
    graph.connect_at(control, 0, gate, 1);
    graph.connect_at(gate, 0, out, 0);
    check("gated_audio_with_fades", &graph);
}

/// A plugin with a sidechain bus fed by a source of a different width, which is
/// what makes `Gather` do a conversion rather than a copy.
#[test]
fn plugin_with_sidechain() {
    let mut graph = Graph::new();
    let main = audio_in(&mut graph, 0, 2);
    let side = audio_in(&mut graph, 1, 1);
    let plugin = graph.add(
        NodeKind::Plugin(Plugin {
            ports: support_ports(
                vec![2, 2],
                vec![2],
                Vec::new(),
                false,
                vec![(12, "Threshold".into())],
                0,
            ),
        }),
        [0.0, 0.0],
    );
    let out = audio_out(&mut graph, 0, 2);
    graph.connect_at(main, 0, plugin, 0);
    // Port 1 is the aux input; the mono source is widened into it.
    graph.connect_at(side, 0, plugin, 1);
    graph.connect_at(plugin, 0, out, 0);

    let param = graph.add(NodeKind::Constant(Constant { value: 0.75 }), [0.0, 0.0]);
    let param_port = plugin_param_port(&graph, plugin);
    graph.connect_at(param, 0, plugin, param_port);

    check("plugin_with_sidechain", &graph);
}

/// The second output bus is only reachable through `Split`.
#[test]
fn plugin_with_two_outputs() {
    let mut graph = Graph::new();
    let src = audio_in(&mut graph, 0, 2);
    let plugin = graph.add(
        NodeKind::Plugin(Plugin {
            ports: support_ports(vec![2], vec![2, 2], Vec::new(), false, Vec::new(), 0),
        }),
        [0.0, 0.0],
    );
    let main = audio_out(&mut graph, 0, 2);
    let aux = audio_out(&mut graph, 1, 2);
    graph.connect_at(src, 0, plugin, 0);
    graph.connect_at(plugin, 0, main, 0);
    graph.connect_at(plugin, 1, aux, 0);
    check("plugin_with_two_outputs", &graph);
}

/// An instrument: notes routed by name, no audio input.
#[test]
fn instrument_with_notes() {
    let mut graph = Graph::new();
    let notes = graph.add(NodeKind::NoteIn, [0.0, 0.0]);
    let plugin = graph.add(
        NodeKind::Plugin(Plugin {
            ports: support_ports(Vec::new(), vec![2], Vec::new(), true, Vec::new(), 0),
        }),
        [0.0, 0.0],
    );
    let out = audio_out(&mut graph, 0, 2);
    // The note socket comes first when the plugin accepts notes.
    graph.connect_at(notes, 0, plugin, 0);
    graph.connect_at(plugin, 0, out, 0);
    check("instrument_with_notes", &graph);
}

/// Three audio inputs, one of the gains driven by a param source: the path
/// that puts a value on an audio lane.
#[test]
fn mix_with_a_driven_gain() {
    let mut graph = Graph::new();
    let a = audio_in(&mut graph, 0, 2);
    let b = audio_in(&mut graph, 1, 2);
    let c = audio_in(&mut graph, 2, 2);
    let mix = graph.add(
        NodeKind::Mix(Mix::new(
            2,
            vec![0.0, linear_to_db(0.5), linear_to_db(0.25)],
        )),
        [0.0, 0.0],
    );
    let out = audio_out(&mut graph, 0, 2);
    // Sockets alternate: in 1, gain 1, in 2, gain 2, in 3, gain 3.
    graph.connect_at(a, 0, mix, 0);
    graph.connect_at(b, 0, mix, 2);
    graph.connect_at(c, 0, mix, 4);
    let osc = graph.add(lfo(Rate::Hz(2.0)), [0.0, 0.0]);
    graph.connect_at(osc, 0, mix, 3);
    graph.connect_at(mix, 0, out, 0);
    check("mix_with_a_driven_gain", &graph);
}

fn fixed_delay(graph: &mut Graph, ty: PortType) -> (NodeId, NodeId) {
    let line = audio_graph_engine::DelayLineId::from_u128(0x39adca5ec9e447d99402654037bc5e05);
    let (write, read) = graph.add_delay(ty, [0.0; 2]);
    let NodeKind::DelayWrite(w) = &mut graph.node_mut(write).unwrap().kind else {
        unreachable!()
    };
    w.line = line;
    let NodeKind::DelayRead(r) = &mut graph.node_mut(read).unwrap().kind else {
        unreachable!()
    };
    r.line = line;
    (write, read)
}

/// Audio fed back through a delay line. The loop is what forces sub-block
/// chunking.
#[test]
fn audio_feedback_delay() {
    let mut graph = Graph::new();
    let src = audio_in(&mut graph, 0, 2);
    let (write, read) = fixed_delay(&mut graph, PortType::STEREO);
    let mix = graph.add(
        NodeKind::Mix(Mix::new(2, vec![0.0, linear_to_db(0.5)])),
        [0.0, 0.0],
    );
    let out = audio_out(&mut graph, 0, 2);
    graph.connect_at(src, 0, mix, 0);
    graph.connect_at(read, 0, mix, 2);
    graph.connect_at(mix, 0, write, 0);
    graph.connect_at(mix, 0, out, 0);
    check("audio_feedback_delay", &graph);
}

/// A param-rate delay line, with its time driven rather than fixed.
#[test]
fn param_delay() {
    let mut graph = Graph::new();
    let (write, read) = fixed_delay(&mut graph, PortType::Param);
    let src = graph.add(NodeKind::SlotIn(SlotIn { slot: 2 }), [0.0, 0.0]);
    graph.connect_at(src, 0, write, 0);
    let time = graph.add(NodeKind::Constant(Constant { value: 0.1 }), [0.0, 0.0]);
    graph.connect_at(time, 0, read, 0);
    let out = param_sink(&mut graph);
    graph.connect_at(read, 0, out, 0);
    check("param_delay", &graph);
}

/// Two parallel paths of different latency meeting at a mix: the merge point
/// is where compensation gets inserted.
#[test]
fn latency_compensation() {
    let mut graph = Graph::new();
    let src = audio_in(&mut graph, 0, 2);
    let slow = graph.add(stereo_plugin(512), [0.0, 0.0]);
    let mix = graph.add(
        NodeKind::Mix(Mix::new(2, vec![linear_to_db(0.5), linear_to_db(0.5)])),
        [0.0, 0.0],
    );
    let out = audio_out(&mut graph, 0, 2);
    graph.connect_at(src, 0, slow, 0);
    graph.connect_at(slow, 0, mix, 0);
    // The dry path has no latency at all, so it is the one that gets delayed.
    graph.connect_at(src, 0, mix, 2);
    graph.connect_at(mix, 0, out, 0);
    check("latency_compensation", &graph);
}

/// Verifies compilation of a node explicitly marked always_on.
#[test]
fn always_on_node() {
    let mut graph = Graph::new();
    let osc = graph.add(lfo(Rate::Hz(1.0)), [0.0, 0.0]);
    graph.node_mut(osc).unwrap().always_on = true;
    check("always_on_node", &graph);
}

// --- the patch format -----------------------------------------------------

/// Where a plugin node's first parameter socket is, given its buses.
fn plugin_param_port(graph: &Graph, plugin: NodeId) -> u8 {
    let kind = &graph.node(plugin).unwrap().kind;
    let ports = kind.input_ports();
    ports
        .iter()
        .position(|p| p.ty == PortType::Param)
        .expect("the plugin has a parameter socket") as u8
}
