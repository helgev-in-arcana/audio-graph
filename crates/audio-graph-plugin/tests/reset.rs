//! Throwing away what the running graph is holding.
//!
//! The engine's own tests say what a reset empties. These say the request gets
//! there: from the editor's button, across to the audio thread, and into the
//! block that comes next — and that an All Notes Off arriving on the wire does
//! not take the patch with it.

mod harness;
mod support;

use harness::{Block, Daw, LIVE, fx_layout};
use nice_plug::midi::{Channel, Key, VoiceID};

use audio_graph_engine::{
    AudioIn, AudioOut, DelayRead, DelayWrite, Graph, NodeId, NodeKind, PortKey, PortType,
};
use audio_graph_plugin::{Wrapper, WrapperKind};

/// One block, and the delay's length.
const FRAMES: usize = 256;

/// What the wrapper puts on the input.
const LEVEL: f32 = 0.5;

/// A running wrapper whose patch is one delay line, a block long.
///
/// No sub-plugin anywhere in it: a delay is state the engine holds itself, so
/// this asks about the wrapper and the engine and nothing else.
fn one_block_of_delay() -> Wrapper {
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .expect("the wrapper activates");

    wrapper
        .shared()
        .edit_graph_data(|graph| {
            *graph = Graph::new();
            let input = graph.add(
                NodeKind::AudioIn(AudioIn {
                    bus: 0,
                    channels: 2,
                }),
                [0.0, 0.0],
            );
            let line = audio_graph_engine::DelayLineId::new();
            let write = graph.add(
                NodeKind::DelayWrite(DelayWrite {
                    line,
                    ty: PortType::STEREO,
                }),
                [200.0, 0.0],
            );
            let seconds = FRAMES as f64 / LIVE.sample_rate as f64;
            let read = graph.add(
                NodeKind::DelayRead(DelayRead {
                    line,
                    ty: PortType::STEREO,
                    max_time: seconds.max(0.01),
                    time: seconds,
                }),
                [400.0, 0.0],
            );
            let output = graph.add(
                NodeKind::AudioOut(AudioOut {
                    bus: 0,
                    channels: 2,
                }),
                [600.0, 0.0],
            );
            support::connect(graph, input, 0, write, 0);
            support::connect(graph, read, 0, output, 0);
        })
        .unwrap();
    wrapper.shared().publish_graph();
    assert!(
        wrapper.shared().patch().compile_error.is_none(),
        "the patch compiles: {:?}",
        wrapper.shared().patch().compile_error
    );
    wrapper
}

/// Put one loud block in, and give back what comes out of the silent block
/// after it — which is the loud one, a delay later.
///
/// `between` runs after the line has been filled and before the block that
/// would empty it, because that is where a reset has anything to undo: asked
/// for before the loud block, it would be followed by the very sound it was
/// meant to stop.
fn echo(wrapper: &mut Wrapper, daw: &mut Daw, between: impl FnOnce(&Wrapper, &mut Daw)) -> f32 {
    let mut loud = Block::silent(FRAMES);
    loud.fill(LEVEL);
    loud.process(wrapper, daw);

    between(wrapper, daw);

    let mut quiet = Block::silent(FRAMES);
    quiet.process(wrapper, daw);
    quiet.peak()
}

/// The button empties the delay line the patch is still repeating.
///
/// A reset that only reaches the engine's own bookkeeping and not the audio it
/// is holding would pass every note-level check and still be heard carrying
/// on, which is the thing the user pressed it to stop.
#[test]
fn the_reset_button_empties_what_the_graph_is_still_holding() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = one_block_of_delay();
    let mut daw = Daw::playing();

    let heard = echo(&mut wrapper, &mut daw, |_, _| {});
    assert!(
        heard > LEVEL / 2.0,
        "the delay repeats to start with, or there is nothing here to reset: peak {heard}"
    );

    let silent = echo(&mut wrapper, &mut daw, |wrapper, _| {
        wrapper.shared().request_reset();
    });
    assert!(
        silent < 1e-6,
        "the line came back with {silent} still in it"
    );
}

/// An All Notes Off stops the notes and leaves the patch alone.
///
/// A DAW is free to send one on every transport stop. A delay line emptied
/// each time — or a key switch thrown back — would make the patch unusable for
/// the sake of a message that only ever meant "nothing is playing".
#[test]
fn an_all_notes_off_does_not_empty_the_patch() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = one_block_of_delay();
    let mut daw = Daw::playing();

    let heard = echo(&mut wrapper, &mut daw, |_, _| {});
    assert!(heard > LEVEL / 2.0, "the delay repeats to start with");

    let still_there = echo(&mut wrapper, &mut daw, |_, daw| {
        daw.incoming.push(nice_plug::prelude::NoteEvent::MidiCC {
            timing: 0,
            channel: 0,
            cc: 123,
            value: 0.0,
        });
    });
    assert!(
        still_there > LEVEL / 2.0,
        "an All Notes Off emptied the delay line: peak {still_there}"
    );
}

/// A reset hands the DAW back every note the graph was still holding.
///
/// A host allocates a voice per note it sends and frees it when told the note
/// is over. Emptying the ledger without a word would leave it holding one for
/// every key that happened to be down, for the rest of the session.
#[test]
fn a_reset_gives_the_daw_back_the_notes_the_graph_was_holding() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = playing_with_notes("reset-ledger-fixture");

    let mut daw = Daw::playing();
    daw.incoming.push(nice_plug::prelude::NoteEvent::NoteOn {
        timing: 0,
        voice_id: VoiceID::Wildcard,
        channel: Channel::Number(0),
        key: Key::Number(60),
        velocity: 1.0,
    });
    Block::silent(FRAMES).process(&mut wrapper, &mut daw);
    assert!(
        daw.outgoing.is_empty(),
        "the note is still being played, so nothing has ended: {:?}",
        daw.outgoing
    );

    wrapper.shared().request_reset();
    Block::silent(FRAMES).process(&mut wrapper, &mut daw);
    assert!(
        daw.outgoing.iter().any(|event| matches!(
            event,
            nice_plug::prelude::NoteEvent::VoiceTerminated {
                key: Key::Number(60),
                ..
            }
        )),
        "the DAW was not told the note is over: {:?}",
        daw.outgoing
    );
}

/// Event loss and processing failure release DAW voices and reset native held notes.
#[test]
fn output_overflow_resets_the_native_plugin_and_the_note_ledger() {
    let _thread = plugin_host::init_thread().unwrap();
    for command in [5.0, 11.0] {
        check_processing_failure(&format!("event-failure-reset-{command}"), |wrapper, _| {
            wrapper
                .shared()
                .main()
                .host
                .set_sub_param(0, plugin_host::ParamId(5), command)
                .unwrap();
        });
    }
}

/// A MIDI-only child must not hold a note indefinitely when its release only names the voice ID.
#[test]
fn a_wildcard_note_off_resets_a_midi_only_child() {
    let _thread = plugin_host::init_thread().unwrap();
    check_processing_failure("wildcard-release.midi-only", |_, daw| {
        daw.incoming.push(nice_plug::prelude::NoteEvent::NoteOff {
            timing: 0,
            voice_id: VoiceID::ID(42),
            channel: Channel::Wildcard,
            key: Key::Wildcard,
            velocity: 0.0,
        });
    });
}

fn check_processing_failure(name: &str, trigger: impl FnOnce(&Wrapper, &mut Daw)) {
    let mut wrapper = playing_with_notes(name);
    let mut daw = Daw::playing();
    daw.incoming.push(nice_plug::prelude::NoteEvent::NoteOn {
        timing: 0,
        voice_id: VoiceID::ID(42),
        channel: Channel::Number(0),
        key: Key::Number(60),
        velocity: 1.0,
    });
    let mut held = Block::silent(FRAMES);
    held.process(&mut wrapper, &mut daw);
    assert!(held.peak() > 0.0);
    assert!(daw.outgoing.is_empty());
    trigger(&wrapper, &mut daw);
    Block::silent(FRAMES).process(&mut wrapper, &mut daw);
    assert!(daw.outgoing.iter().any(|event| matches!(
        event,
        nice_plug::prelude::NoteEvent::VoiceTerminated {
            voice_id: VoiceID::ID(42),
            ..
        }
    )));
    let mut after = Block::silent(FRAMES);
    after.process(&mut wrapper, &mut daw);
    assert_eq!(after.peak(), 0.0, "the native voice must stop too");
    assert!(
        wrapper
            .shared()
            .error_message(audio_graph_plugin::ErrorSource::Processing)
            .is_none()
    );
    wrapper.tick();
    assert!(
        wrapper
            .shared()
            .error_message(audio_graph_plugin::ErrorSource::Processing)
            .is_some()
    );
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
    assert!(
        wrapper
            .shared()
            .error_message(audio_graph_plugin::ErrorSource::Processing)
            .is_none()
    );
}

/// A running wrapper with the fixture wired in to out and notes wired to it.
fn playing_with_notes(name: &str) -> Wrapper {
    playing_with_child(&harness::fixture_as_clap(name))
}

fn playing_with_child(path: &std::path::Path) -> Wrapper {
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .expect("the wrapper activates");
    wrapper.shared().load(path).expect("the fixture loads");
    wrapper.shared().adopt_default_patch();
    wrapper
        .shared()
        .edit_graph_data(|graph| {
            let (plugin, note_port) = graph
                .nodes
                .iter()
                .find_map(|node| match &node.kind {
                    NodeKind::Plugin(plugin) => Some((node.id, plugin.ports.input_count())),
                    _ => None,
                })
                .expect("the default patch holds the plugin");
            let notes = graph.add(NodeKind::NoteIn, [0.0; 2]);
            support::connect(graph, notes, 0, plugin, note_port);
        })
        .unwrap();
    wrapper
        .shared()
        .rebind()
        .expect("the notes reach the plugin");
    wrapper
}

fn playing_with_vst_notes(name: &str) -> Wrapper {
    let path = plugin_test_support::copy_as(plugin_test_support::VST3, name);
    let library = plugin_module::Library::open(&path).unwrap();
    let enable = library.symbol("audit_vst_play_notes").unwrap();
    // SAFETY: the fixture exports this no-argument function and is loaded for the call.
    unsafe { std::mem::transmute::<*mut std::ffi::c_void, unsafe extern "C" fn()>(enable)() };
    playing_with_child(&path)
}

fn connect_both_inputs(wrapper: &Wrapper) -> (NodeId, PortKey) {
    let child = wrapper.shared().child_instances()[0].0;
    let extra = wrapper
        .shared()
        .edit_graph_data(|graph| {
            let source = graph.source_of(child, PortKey::Fixed(0)).unwrap();
            let node = graph.node_mut(child).unwrap();
            let NodeKind::Plugin(plugin) = &mut node.kind else {
                unreachable!()
            };
            assert!(plugin.ports.show_note_input(1));
            let extra = node.kind.input_ports().last().unwrap().key;
            assert!(graph.connect(source.node, source.port, child, extra));
            extra
        })
        .unwrap();
    wrapper.shared().publish_graph();
    (child, extra)
}

/// Rewiring both ports must fit every old key release and both new streams in the same block.
#[test]
fn dense_input_can_follow_a_full_chord_on_both_ports() {
    use nice_plug::prelude::NoteEvent;
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = playing_with_vst_notes("dense-rewire.vst3");
    let (child, extra) = connect_both_inputs(&wrapper);
    let mut daw = Daw::playing();
    let mut block = Block::silent(FRAMES);
    for id in 0..audio_graph_engine::MAX_LIVE_NOTES {
        daw.incoming.push(NoteEvent::NoteOn {
            timing: 0,
            voice_id: VoiceID::ID(id as i32),
            channel: Channel::Number((id / 128) as u8),
            key: Key::Number((id % 128) as u8),
            velocity: 1.,
        });
    }
    block.process(&mut wrapper, &mut daw);
    assert_eq!(block.peak(), 0.5);
    wrapper
        .shared()
        .edit_graph_data(|graph| {
            let next = graph.add(NodeKind::NoteIn, [0.; 2]);
            for port in [PortKey::Fixed(0), extra] {
                assert!(graph.connect(next, PortKey::Fixed(0), child, port));
            }
        })
        .unwrap();
    wrapper.shared().publish_graph();
    for _ in 0..subhost_adapter::InstanceIo::EVENTS_PER_NOTE_INPUT {
        daw.incoming.push(NoteEvent::MidiCC {
            timing: 0,
            channel: 0,
            cc: 7,
            value: 1.,
        });
    }
    block.fill(0.).process(&mut wrapper, &mut daw);
    wrapper.tick();
    assert_eq!(
        wrapper
            .shared()
            .error_message(audio_graph_plugin::ErrorSource::Processing),
        None
    );
    assert_eq!(block.peak(), 0.);
}

/// Separate completions for two copies of each voice fit in one block and release each DAW ID once.
#[test]
fn a_chord_can_finish_on_two_child_inputs_at_once() {
    use nice_plug::prelude::NoteEvent;
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = playing_with_notes("chord.two-notes");
    connect_both_inputs(&wrapper);
    let mut daw = Daw::playing();
    let voices = 129;
    for id in 0..voices {
        daw.incoming.push(NoteEvent::NoteOn {
            timing: 0,
            voice_id: VoiceID::ID(id),
            channel: Channel::Number(0),
            key: Key::Number((id % 128) as u8),
            velocity: 1.,
        });
    }
    Block::silent(FRAMES).process(&mut wrapper, &mut daw);
    assert!(daw.outgoing.is_empty());
    for id in 0..voices {
        daw.incoming.push(NoteEvent::NoteOff {
            timing: 0,
            voice_id: VoiceID::ID(id),
            channel: Channel::Number(0),
            key: Key::Number((id % 128) as u8),
            velocity: 0.,
        });
    }
    Block::silent(FRAMES).process(&mut wrapper, &mut daw);
    wrapper.tick();
    assert!(
        wrapper
            .shared()
            .error_message(audio_graph_plugin::ErrorSource::Processing)
            .is_none()
    );
    let mut ended: Vec<_> = daw
        .outgoing
        .iter()
        .filter_map(|event| match event {
            NoteEvent::VoiceTerminated {
                voice_id: VoiceID::ID(id),
                ..
            } => Some(*id),
            _ => None,
        })
        .collect();
    ended.sort_unstable();
    assert_eq!(ended, (0..voices).collect::<Vec<_>>());
}

/// Unplugging one copy of a key preserves the sibling bus and another child.
#[test]
fn disconnecting_one_input_keeps_the_other_voices_alive() {
    use nice_plug::prelude::NoteEvent;
    let _thread = plugin_host::init_thread().unwrap();
    for layout in ["two-notes", "midi-input", "vst3"] {
        let mut wrapper = if layout == "vst3" {
            playing_with_vst_notes("disconnect.vst3")
        } else {
            playing_with_notes(&format!("disconnect.{layout}"))
        };
        let shared = wrapper.shared().clone();
        let child = shared.child_instances()[0].0;
        let other = shared
            .add_plugin(
                &harness::fixture_as_clap(&format!("sibling-{layout}")),
                [0.; 2],
            )
            .unwrap();
        let extra = shared
            .edit_graph_data(|graph| {
                let out = graph
                    .nodes
                    .iter()
                    .find(|n| matches!(n.kind, NodeKind::AudioOut(_)))
                    .unwrap()
                    .id;
                let source = graph.source_of(child, PortKey::Fixed(0)).unwrap();
                let node = graph.node_mut(child).unwrap();
                let NodeKind::Plugin(plugin) = &mut node.kind else {
                    unreachable!()
                };
                assert!(plugin.ports.show_note_input(1));
                let extra = node.kind.input_ports().last().unwrap().key;
                assert!(graph.connect(source.node, source.port, child, extra));
                assert!(graph.connect(source.node, source.port, other, PortKey::Fixed(0)));
                support::connect(graph, child, 0, other, 0);
                support::connect(graph, other, 0, out, 0);
                extra
            })
            .unwrap();
        shared.publish_graph();
        let mut daw = Daw::playing();
        daw.incoming.push(NoteEvent::NoteOn {
            timing: 0,
            voice_id: VoiceID::ID(1),
            channel: Channel::Number(0),
            key: Key::Number(60),
            velocity: 1.,
        });
        let mut block = Block::silent(32);
        block.process(&mut wrapper, &mut daw);
        assert_eq!(block.peak(), 0.75, "{layout}");
        for (port, expected) in [(extra, 0.5), (PortKey::Fixed(0), 0.25)] {
            shared
                .edit_graph_data(|g| g.disconnect(child, port))
                .unwrap();
            shared.publish_graph();
            shared.publish_graph();
            block.fill(0.).process(&mut wrapper, &mut daw);
            assert_eq!(block.peak(), expected, "{layout}");
            assert!(daw.outgoing.is_empty());
        }
        daw.incoming.push(NoteEvent::NoteOff {
            timing: 0,
            voice_id: VoiceID::ID(1),
            channel: Channel::Number(0),
            key: Key::Number(60),
            velocity: 0.,
        });
        block.fill(0.).process(&mut wrapper, &mut daw);
        assert_eq!(block.peak(), 0.);
        assert!(matches!(
            daw.outgoing.as_slice(),
            [NoteEvent::VoiceTerminated {
                voice_id: VoiceID::ID(1),
                ..
            }]
        ));
    }
}

/// Cutting an upstream wire must release held keys even if the child still receives CCs.
#[test]
fn a_removed_release_path_cannot_leave_a_child_sounding() {
    use audio_graph_engine::ParamToCc;
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = playing_with_notes("upstream-release");
    let child = wrapper.shared().child_instances()[0].0;
    let idle = wrapper
        .shared()
        .add_plugin(&harness::fixture_as_clap("unused-child"), [0.; 2])
        .unwrap();
    let insert = wrapper
        .shared()
        .edit_graph_data(|graph| {
            let source = graph.source_of(child, PortKey::Fixed(0)).unwrap();
            assert!(graph.connect(source.node, source.port, idle, PortKey::Fixed(0)));
            let insert = graph.add(NodeKind::ParamToCc(ParamToCc::default()), [0.; 2]);
            assert!(graph.connect(source.node, source.port, insert, PortKey::Fixed(1)));
            assert!(graph.connect(insert, PortKey::Fixed(0), child, PortKey::Fixed(0)));
            insert
        })
        .unwrap();
    wrapper.shared().publish_graph();
    let mut daw = Daw::playing();
    daw.incoming.push(nice_plug::prelude::NoteEvent::NoteOn {
        timing: 0,
        voice_id: VoiceID::ID(1),
        channel: Channel::Number(0),
        key: Key::Number(60),
        velocity: 1.0,
    });
    let mut block = Block::silent(32);
    block.process(&mut wrapper, &mut daw);
    assert_eq!(block.peak(), 0.25);
    wrapper
        .shared()
        .edit_graph_data(|graph| graph.disconnect(idle, PortKey::Fixed(0)))
        .unwrap();
    wrapper.shared().publish_graph();
    block.fill(0.).process(&mut wrapper, &mut daw);
    assert_eq!(block.peak(), 0.25);
    wrapper
        .shared()
        .edit_graph_data(|graph| graph.disconnect(insert, PortKey::Fixed(1)))
        .unwrap();
    wrapper.shared().publish_graph();
    block.fill(0.).process(&mut wrapper, &mut daw);
    assert_eq!(block.peak(), 0.);
    assert!(daw.outgoing.is_empty(), "choke is not a voice completion");
    block.fill(0.).process(&mut wrapper, &mut daw);
    assert!(matches!(
        daw.outgoing.as_slice(),
        [nice_plug::prelude::NoteEvent::VoiceTerminated {
            voice_id: VoiceID::ID(1),
            ..
        }]
    ));
}

/// The DAW's reset reaches the sub-plugin: a note it was holding is gone in the next block.
#[test]
fn a_daw_reset_reaches_the_sub_plugin() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = playing_with_notes("reset-reaches-fixture");
    let mut daw = Daw::playing();
    daw.incoming.push(nice_plug::prelude::NoteEvent::NoteOn {
        timing: 0,
        voice_id: VoiceID::ID(1),
        channel: Channel::Number(0),
        key: Key::Number(60),
        velocity: 1.0,
    });
    let mut block = Block::silent(32);
    block.fill(LEVEL).process(&mut wrapper, &mut daw);
    assert!(
        (block.peak() - (LEVEL + 0.25)).abs() < 1e-6,
        "the fixture holds the note"
    );
    wrapper.reset();
    block.fill(LEVEL).process(&mut wrapper, &mut daw);
    assert!((block.peak() - LEVEL).abs() < 1e-6, "and lets it go");
    wrapper.deactivate();
}

/// The DAW's reset never waits for the processors' lock.
///
/// CLAP calls it on the audio thread, which may not wait on anything the
/// editor can hold.
#[test]
fn a_daw_reset_does_not_wait_for_the_processors() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = playing_with_notes("reset-does-not-wait-fixture");
    let shared = wrapper.shared().clone();
    let held = shared
        .try_audio()
        .expect("nothing else holds the processors");
    let (done, finished) = std::sync::mpsc::channel();
    let audio = std::thread::spawn(move || {
        wrapper.reset();
        let _ = done.send(());
        wrapper
    });
    let returned = finished.recv_timeout(std::time::Duration::from_secs(5));
    drop(held);
    let mut wrapper = audio.join().unwrap();
    assert!(returned.is_ok(), "reset waited for the processors' lock");
    wrapper.deactivate();
}
