//! What the wrapper tells the DAW to align the track by.
//!
//! The number belongs to the graph, not to any one plugin: a plugin's own
//! latency reaches it through the node that names it, the compiler lines
//! parallel paths up against the longest of them, and a plugin nothing routes
//! through costs nothing. Driven against `clap-test-plugin`, whose latency is
//! ours to set.

mod harness;
mod support;

use harness::{LIVE, fixture_as_clap, fixture_state, fx_layout};

use audio_graph_engine::{AudioIn, AudioOut, NodeId, NodeKind};
use audio_graph_plugin::{Shared, Wrapper, WrapperKind};
use plugin_host::ParamId;

/// The latency each fixture is asked to report. Any number a plugin might
/// plausibly claim; nothing else in the wrapper depends on which.
const LATENCY: u32 = 128;

/// The fixture's own parameter ids, mirrored rather than imported for the same
/// reason its state layout is: a drift between the two should fail the test.
const PARAM_LATENCY: ParamId = ParamId(3);
const PARAM_ASK: ParamId = ParamId(5);
/// The `ask` value that makes the fixture tell its host the latency moved.
const ASK_LATENCY_CHANGED: f64 = 4.0;

/// Two plugin nodes, both loaded with the fixture, and the wires to hang them
/// on.
struct Patch {
    input: NodeId,
    output: NodeId,
    first: NodeId,
    second: NodeId,
}

fn two_plugins(shared: &Shared, path: &std::path::Path) -> Patch {
    let first = shared
        .add_plugin(path, [200.0, 40.0])
        .expect("the fixture loads");
    let second = shared
        .add_plugin(path, [400.0, 40.0])
        .expect("the fixture loads twice");
    shared
        .edit_graph_data(|graph| {
            support::retain_children(graph);
            Patch {
                input: graph.add(
                    NodeKind::AudioIn(AudioIn {
                        bus: 0,
                        channels: 2,
                    }),
                    [40.0, 40.0],
                ),
                output: graph.add(
                    NodeKind::AudioOut(AudioOut {
                        bus: 0,
                        channels: 2,
                    }),
                    [600.0, 40.0],
                ),
                first,
                second,
            }
        })
        .unwrap()
}

/// Ask each fixture to claim `samples` of latency from now on.
fn claims(shared: &Shared, node: NodeId, samples: f64) {
    shared
        .load_sub_state(node, &fixture_state(samples))
        .expect("the fixture takes its state");
}

/// The DAW is told what the graph costs, not what one plugin costs.
///
/// The track is aligned by whatever comes back from `activate`, so the answer
/// has to be the latency of the audio that actually reaches the output: the
/// whole path through the canvas, and nothing that is only sitting on it.
/// Asking the first sub-plugin instead is right for exactly one patch — a
/// single plugin wired straight through — and wrong for every other.
#[test]
fn the_daw_is_told_what_the_graph_costs() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    let layout = fx_layout();

    // The DAW's own order: the track is running long before anyone opens the
    // window and puts something on it.
    wrapper
        .activate(WrapperKind::Effect, &layout, &LIVE)
        .expect("the first activation");
    let patch = two_plugins(wrapper.shared(), &fixture_as_clap("latency-fixture"));

    // In → first → second → out, each plugin holding the signal up by the same
    // amount.
    wrapper
        .shared()
        .edit_graph_data(|graph| {
            support::connect(graph, patch.input, 0, patch.first, 0);
            support::connect(graph, patch.first, 0, patch.second, 0);
            support::connect(graph, patch.second, 0, patch.output, 0);
        })
        .unwrap();
    claims(wrapper.shared(), patch.first, f64::from(LATENCY));
    claims(wrapper.shared(), patch.second, f64::from(LATENCY));
    assert_eq!(
        wrapper.activate(WrapperKind::Effect, &layout, &LIVE),
        Some(LATENCY * 2),
        "a signal held up twice on its way through has to be reported twice"
    );

    // The first plugin taken out of the path, and left claiming a latency
    // nobody is waiting on. A plugin sitting unwired on the canvas costs the
    // project nothing.
    wrapper.deactivate();
    wrapper
        .shared()
        .edit_graph_data(|graph| {
            graph.links.clear();
            support::connect(graph, patch.input, 0, patch.second, 0);
            support::connect(graph, patch.second, 0, patch.output, 0);
        })
        .unwrap();
    claims(wrapper.shared(), patch.first, 4.0 * f64::from(LATENCY));
    assert_eq!(
        wrapper.activate(WrapperKind::Effect, &layout, &LIVE),
        Some(LATENCY),
        "only the plugins the audio goes through may move the track"
    );

    // A plugin that changes its mind: lookahead switched on after the project
    // is already open. It announces that itself, and the tick is what goes and
    // looks — no activation anywhere in this, which is the whole difficulty.
    wrapper.deactivate();
    {
        let mut state = wrapper.shared().main();
        let deeper = f64::from(LATENCY * 2);
        state
            .host
            .set_sub_param(1, PARAM_LATENCY, deeper)
            .expect("the fixture takes the new latency");
        state
            .host
            .set_sub_param(1, PARAM_ASK, ASK_LATENCY_CHANGED)
            .expect("the fixture announces it");
    }
    wrapper.tick();
    assert_eq!(
        wrapper.shared().latency(),
        LATENCY * 2,
        "a sub-plugin that says its latency moved has to be answered by the          tick: read again, recompiled around, and left as the number the DAW          will be told"
    );

    wrapper.deactivate();
}
