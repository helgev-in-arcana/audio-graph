use plugin_host_api::{AudioConfig, AuxBuses, HostContext, RestartReason, SubPluginMain};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use vst3_host::{Module, Vst3Plugin};

static FIXTURE: Mutex<()> = Mutex::new(());

/// Serialises the tests that share the fixture's process-wide state.
///
/// A test that panics while holding the lock poisons it; taking the guard
/// anyway keeps that one failure from being reported again by every test after it.
fn fixture() -> std::sync::MutexGuard<'static, ()> {
    FIXTURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Only successfully initialized objects receive terminate, even when their peer fails.
#[test]
fn termination_pairs_with_successful_initialization() {
    let _thread = vst3_host::init_apartment().unwrap();
    let _lock = fixture();
    let path = fixture_path();
    let observer = unsafe { libloading::Library::new(&path) }.unwrap();
    let fail =
        unsafe { observer.get::<unsafe extern "C" fn(bool)>(b"audit_vst_fail_init") }.unwrap();
    let count =
        unsafe { observer.get::<unsafe extern "C" fn(bool) -> u32>(b"audit_vst_terminations") }
            .unwrap();
    let module = Module::open(&path).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let create = || Vst3Plugin::create(&module, cid, Arc::new(Host));
    let counts = || unsafe { (count(false), count(true)) };
    let (component, controller) = counts();

    unsafe { fail(false) };
    assert!(create().is_err());
    assert_eq!(counts(), (component, controller));

    unsafe { fail(true) };
    assert!(create().is_err());
    assert_eq!(counts(), (component + 1, controller));

    drop(create().unwrap());
    assert_eq!(counts(), (component + 2, controller + 1));
}

/// GUI edits, automation and native output converge in plain units without overriding newer edits.
#[test]
fn parameter_values_cross_both_native_threads() {
    let _thread = vst3_host::init_apartment().unwrap();
    use plugin_host_api::*;
    struct Edits(Mutex<Vec<f64>>);
    impl HostContext for Edits {
        fn host_name(&self) -> &str {
            "parameter test"
        }
        fn request_restart(&self, _: RestartReason) {}
        fn param_edited(&self, _: ParamId, value: f64) {
            self.0.lock().unwrap().push(value);
        }
    }
    fn run(processor: &mut Processor, events: &[Event], sink: &mut EventSink) -> f32 {
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let input = [1.0; 8];
                    let mut output = [0.0; 8];
                    let mut buffers =
                        AudioBuffers::new(&input, &mut output, 2, 2, 4, BufferLayout::Planar);
                    assert_eq!(
                        processor.process(&mut buffers, events, &TimeContext::default(), sink),
                        ProcessStatus::Continue
                    );
                    output[0]
                })
                .join()
                .unwrap()
        })
    }
    let _lock = fixture();
    let path = fixture_path();
    let observer = unsafe { libloading::Library::new(&path) }.unwrap();
    let edit = unsafe { observer.get::<unsafe extern "C" fn(f64)>(b"audit_vst_gui_edit") }.unwrap();
    let scale = unsafe { observer.get::<unsafe extern "C" fn(f64)>(b"audit_vst_scale") }.unwrap();
    let emit = unsafe { observer.get::<unsafe extern "C" fn()>(b"audit_vst_emit") }.unwrap();
    // The scale is a static inside the fixture, shared with every later test in
    // this process, so it goes back to 1 however this test ends.
    struct Scaled<'a>(libloading::Symbol<'a, unsafe extern "C" fn(f64)>);
    impl Drop for Scaled<'_> {
        fn drop(&mut self) {
            unsafe { (self.0)(1.0) };
        }
    }
    unsafe {
        scale(10.0);
    }
    let _scaled = Scaled(scale);
    let module = Module::open(&path).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let context = Arc::new(Edits(Mutex::new(Vec::new())));
    let mut plugin = Vst3Plugin::create(&module, cid, context.clone()).unwrap();
    let mut processor = plugin.activate(AudioConfig::default()).unwrap();
    let event = |value| {
        Event::Param(ParamEvent::SetValue {
            id: ParamId(0),
            target: Target::Global,
            value,
            sample_offset: 0,
        })
    };
    let mut sink = EventSink::with_capacity(8);
    let initial = plugin.snapshot().get(ParamId(0));
    assert_eq!(run(&mut processor, &[event(2.5)], &mut sink), 0.25);
    assert_eq!(
        plugin.refresh_metadata().unwrap(),
        MetadataUpdate::Unchanged
    );
    assert_eq!(plugin.snapshot().get(ParamId(0)), initial);
    plugin.tick();
    assert_eq!(plugin.snapshot().get(ParamId(0)), Some(2.5));
    assert!(context.0.lock().unwrap().is_empty());
    unsafe {
        edit(0.75);
    }
    assert_eq!(
        plugin.refresh_metadata().unwrap(),
        MetadataUpdate::Unchanged
    );
    assert!(context.0.lock().unwrap().is_empty());
    plugin.tick();
    assert_eq!(*context.0.lock().unwrap(), [7.5]);
    assert_eq!(run(&mut processor, &[], &mut sink), 0.75);
    // Leave completed feedback pending while a more recent GUI edit arrives.
    unsafe {
        edit(0.9);
    }
    plugin.tick();
    assert_eq!(plugin.snapshot().get(ParamId(0)), Some(9.0));
    assert_eq!(run(&mut processor, &[event(4.0)], &mut sink), 0.4);
    plugin.tick();
    assert_eq!(plugin.snapshot().get(ParamId(0)), Some(4.0));
    unsafe {
        emit();
    }
    assert_eq!(run(&mut processor, &[], &mut sink), 0.6);
    plugin.tick();
    assert_eq!(plugin.snapshot().get(ParamId(0)), Some(6.0));
    assert!(matches!(
        sink.events(),
        [Event::Param(ParamEvent::SetValue { value: 6.0, .. })]
    ));
    let state = plugin.save_state().unwrap();
    unsafe {
        edit(0.1);
    }
    processor.deactivate();
    plugin.load_state(&state).unwrap();
    let mut processor = plugin.activate(AudioConfig::default()).unwrap();
    assert_eq!(run(&mut processor, &[], &mut sink), 0.6);
}

/// A call carrying more events than the activation allowed for rejects its
/// batch without applying a prefix or losing main edits.
#[test]
fn input_overflow_preserves_pending_main_edits() {
    let _thread = vst3_host::init_apartment().unwrap();
    use plugin_host_api::*;
    let _lock = fixture();
    let module = Module::open(fixture_path()).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    let mut processor = plugin
        .activate(AudioConfig {
            max_input_events: 512,
            ..AudioConfig::default()
        })
        .unwrap();
    plugin.set_param(ParamId(0), 0.5).unwrap();
    let events = vec![
        Event::Param(ParamEvent::SetValue {
            id: ParamId(0),
            target: Target::Global,
            value: 0.25,
            sample_offset: 0
        });
        513
    ];
    let mut sink = EventSink::with_capacity(8);
    let input = [1.0; 8];
    let mut output = [9.0; 8];
    let mut buffers = AudioBuffers::new(&input, &mut output, 2, 2, 4, BufferLayout::Planar);
    assert_eq!(
        processor.process(&mut buffers, &events, &TimeContext::default(), &mut sink),
        ProcessStatus::Error
    );
    assert_eq!(output, [0.0; 8]);
    let mut buffers = AudioBuffers::new(&input, &mut output, 2, 2, 4, BufferLayout::Planar);
    assert_eq!(
        processor.process(&mut buffers, &[], &TimeContext::default(), &mut sink),
        ProcessStatus::Continue
    );
    assert_eq!(output, [0.5; 8]);
}

/// A stereo effect can still read its declared stereo bus when the caller wires no input.
#[test]
fn inactive_inputs_supply_silence_across_block_sizes() {
    use plugin_host_api::{
        AudioBuffers, BufferLayout, EventSink, ProcessStatus, SubPluginProcessor, TimeContext,
    };
    let _thread = vst3_host::init_apartment().unwrap();
    let _lock = fixture();
    let module = Module::open(fixture_path()).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    let mut processor = plugin
        .activate(AudioConfig {
            input_channels: 0,
            max_block_size: 64,
            ..AudioConfig::default()
        })
        .unwrap();
    let mut sink = EventSink::with_capacity(8);
    for frames in [64, 1, 23] {
        let mut output = vec![9.0; 2 * frames as usize];
        let mut buffers = AudioBuffers::new(&[], &mut output, 0, 2, frames, BufferLayout::Planar);
        assert_eq!(
            processor.process(&mut buffers, &[], &TimeContext::default(), &mut sink),
            ProcessStatus::Continue
        );
        assert!(output.iter().all(|&sample| sample == 0.0));
    }
}

/// Negotiated audio and note layouts include inactive buses, while activation follows routing.
#[test]
fn negotiation_keeps_the_inactive_suffix() {
    let _thread = vst3_host::init_apartment().unwrap();
    let _lock = fixture();
    let path = fixture_path();
    let observer = unsafe { libloading::Library::new(&path) }.unwrap();
    let next =
        unsafe { observer.get::<unsafe extern "C" fn(bool, u8)>(b"audit_vst_next_aux_layout") }
            .unwrap();
    let module = Module::open(&path).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    for fixed in [false, true] {
        unsafe { next(fixed, 0b01) };
        let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
        let config = AudioConfig {
            aux_inputs: AuxBuses::new(&[1]),
            ..AudioConfig::default()
        };
        plugin.activate(config).unwrap().deactivate();
        let [first, second] = plugin.io_layout().note_inputs.as_slice() else {
            panic!("both native event inputs must be visible");
        };
        assert_eq!((first.channels, first.routable), (Some(16), true));
        assert_eq!((second.channels, second.routable), (Some(4), true));
        plugin.request_main_bus_channels(2, 2).unwrap();
        plugin.activate(config).unwrap().deactivate();
    }
}

/// Disconnecting an input may only lift a pedal that still controls the assigned parameter.
#[test]
fn releasing_an_input_respects_other_parameter_edits() {
    use plugin_host_api::*;
    let _thread = vst3_host::init_apartment().unwrap();
    let _lock = fixture();
    let path = fixture_path();
    let observer = unsafe { libloading::Library::new(&path) }.unwrap();
    let next =
        unsafe { observer.get::<unsafe extern "C" fn(bool, u8)>(b"audit_vst_next_aux_layout") }
            .unwrap();
    let swap =
        unsafe { observer.get::<unsafe extern "C" fn()>(b"audit_vst_swap_assignments") }.unwrap();
    let module = Module::open(&path).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let config = AudioConfig {
        aux_inputs: AuxBuses::new(&[1]),
        ..Default::default()
    };
    unsafe { next(false, 0b11) };
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    let mut processor = plugin
        .activate_with_note_inputs(config, Some(&[0, 1]))
        .unwrap();
    let mut play = |plugin: &mut Vst3Plugin, events: &[Event]| {
        let mut output = [0.; 4];
        let mut buffers = AudioBuffers::new(&[0.; 6], &mut output, 3, 2, 2, BufferLayout::Planar)
            .with_aux_inputs(config.aux_inputs);
        assert_eq!(
            processor.process(
                &mut buffers,
                events,
                &TimeContext::default(),
                &mut EventSink::with_capacity(2)
            ),
            ProcessStatus::Continue
        );
        plugin.tick();
        plugin.snapshot().get(ParamId(0)).unwrap()
    };
    let choke = Event::Note(NoteEvent::Choke {
        port: 0,
        sample_offset: 0,
    });
    let down = Event::Note(NoteEvent::Cc {
        port: 0,
        channel: 2,
        cc: 64,
        value: 1.,
        sample_offset: 0,
    });
    let edit = Event::Param(ParamEvent::SetNormalized {
        id: ParamId(0),
        target: Default::default(),
        value: 0.5,
        sample_offset: 0,
    });
    let manual = play(&mut plugin, &[edit]);
    assert!(manual > 0.);
    assert_eq!(play(&mut plugin, &[choke]), manual);
    play(&mut plugin, &[down]);
    assert_eq!(play(&mut plugin, &[choke]), 0.);
    assert_eq!(play(&mut plugin, &[down, edit, choke]), manual);
    play(&mut plugin, &[down]);
    plugin.set_param(ParamId(0), manual).unwrap();
    assert_eq!(play(&mut plugin, &[choke]), manual);
    plugin.set_param(ParamId(1), 2.).unwrap();
    play(&mut plugin, &[down]);
    unsafe { swap() };
    plugin.tick();
    assert_eq!(plugin.snapshot().get(ParamId(1)), Some(2.));
    play(&mut plugin, &[choke]);
    assert_eq!(plugin.snapshot().get(ParamId(1)), Some(2.));
}

/// Native input numbers survive sparse activation, and reassignment changes only the CC destinations.
#[test]
fn note_inputs_route_independently_of_controller_assignments() {
    use plugin_host_api::*;
    let _thread = vst3_host::init_apartment().unwrap();
    let _lock = fixture();
    let path = fixture_path();
    let observer = unsafe { libloading::Library::new(&path) }.unwrap();
    let next =
        unsafe { observer.get::<unsafe extern "C" fn(bool, u8)>(b"audit_vst_next_aux_layout") }
            .unwrap();
    let swap =
        unsafe { observer.get::<unsafe extern "C" fn()>(b"audit_vst_swap_assignments") }.unwrap();
    let module = Module::open(&path).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let config = AudioConfig {
        aux_inputs: AuxBuses::new(&[1]),
        ..AudioConfig::default()
    };
    let play = |processor: &mut Processor| {
        let mut output = [0.0; 4];
        let mut buffers = AudioBuffers::new(&[0.; 6], &mut output, 3, 2, 2, BufferLayout::Planar)
            .with_aux_inputs(config.aux_inputs);
        let note = |port, velocity| {
            Event::Note(NoteEvent::NoteOn {
                note_id: None,
                port,
                channel: 2,
                key: 60,
                velocity,
                sample_offset: 0,
            })
        };
        let pedal = |port, value| {
            Event::Note(NoteEvent::Cc {
                port,
                channel: 2,
                cc: 64,
                value,
                sample_offset: 0,
            })
        };
        let events = [note(0, 0.5), note(1, 1.), pedal(0, 0.25), pedal(1, 0.75)];
        assert_eq!(
            processor.process(
                &mut buffers,
                &events,
                &TimeContext::default(),
                &mut EventSink::with_capacity(4)
            ),
            ProcessStatus::Continue
        );
        output
    };
    // The fixture writes velocity by native bus on the left and CC value by parameter ID on the right.
    unsafe { next(false, 0b11) };
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    let mut processor = plugin
        .activate_with_note_inputs(config, Some(&[0, 1]))
        .unwrap();
    assert_eq!(play(&mut processor), [0.5, 1., 0.25, 0.75]);
    unsafe { swap() };
    assert_eq!(
        plugin.tick_and_refresh().unwrap(),
        MetadataUpdate::Unchanged
    );
    assert_eq!(play(&mut processor), [0.5, 1., 0.75, 0.25]);
    processor.deactivate();
    drop(plugin);

    unsafe { next(false, 0b10) };
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    assert!(matches!(
        plugin.activate_with_note_inputs(config, Some(&[2])),
        Err(HostError::UnsupportedBusConfig(_))
    ));
    let mut processor = plugin
        .activate_with_note_inputs(config, Some(&[1]))
        .unwrap();
    assert_eq!(play(&mut processor), [0., 1., 0., 0.75]);
    processor.deactivate();
    drop(plugin);

    unsafe { next(false, 0) };
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    let mut processor = plugin.activate_with_note_inputs(config, Some(&[])).unwrap();
    assert_eq!(play(&mut processor), [0.; 4]);
}

/// A release without a VST3 address rejects the block before DSP and preserves queued edits.
#[test]
fn unrepresentable_note_off_preserves_main_edits() {
    use plugin_host_api::*;
    let _thread = vst3_host::init_apartment().unwrap();
    let _lock = fixture();
    let path = fixture_path();
    let observer = unsafe { libloading::Library::new(&path) }.unwrap();
    let next =
        unsafe { observer.get::<unsafe extern "C" fn(bool, u8)>(b"audit_vst_next_aux_layout") }
            .unwrap();
    let module = Module::open(&path).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    unsafe { next(false, 0b10) };
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    let config = AudioConfig {
        aux_inputs: AuxBuses::new(&[1]),
        ..AudioConfig::default()
    };
    let mut processor = plugin
        .activate_with_note_inputs(config, Some(&[1]))
        .unwrap();
    let mut run = |port, channel, key| {
        let mut output = [9.0; 4];
        let mut buffers = AudioBuffers::new(&[0.; 6], &mut output, 3, 2, 2, BufferLayout::Planar)
            .with_aux_inputs(config.aux_inputs);
        let off = Event::Note(NoteEvent::NoteOff {
            note_id: Some(9),
            port,
            channel,
            key,
            velocity: 0.,
            sample_offset: 0,
        });
        let status = processor.process(
            &mut buffers,
            &[off],
            &TimeContext::default(),
            &mut EventSink::with_capacity(4),
        );
        (status, output)
    };
    plugin.set_param(ParamId(0), 0.5).unwrap();
    let before = plugin.save_state().unwrap();
    for (port, channel, key) in [(-1, -1, 60), (1, 2, -1), (1, 2, 128)] {
        assert_eq!(run(port, channel, key), (ProcessStatus::Error, [0.; 4]));
        assert_eq!(plugin.save_state().unwrap(), before);
    }
    // The inactive input cannot own a voice, so its release does not block the edit.
    assert_eq!(run(0, -1, -1), (ProcessStatus::Continue, [0., 0., 0.5, 0.]));
}

/// Refused widths and missing buses cannot yield a processor for a different configuration.
#[test]
fn activation_requires_the_actual_requested_bus_layout() {
    let _thread = vst3_host::init_apartment().unwrap();
    let _lock = fixture();
    let module = Module::open(fixture_path()).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    for config in [
        AudioConfig {
            input_channels: 6,
            output_channels: 6,
            ..AudioConfig::default()
        },
        AudioConfig {
            input_channels: 1,
            output_channels: 1,
            ..AudioConfig::default()
        },
        AudioConfig {
            aux_inputs: AuxBuses::new(&[2]),
            ..AudioConfig::default()
        },
        AudioConfig {
            input_channels: 0,
            aux_inputs: AuxBuses::new(&[2]),
            ..AudioConfig::default()
        },
    ] {
        assert!(plugin.activate(config).is_err());
        plugin
            .activate(AudioConfig::default())
            .unwrap()
            .deactivate();
    }
}

/// A latency change that leaves the latency where it was does not take the
/// plugin down, and one that moves it still does.
///
/// Some plugins announce a change from every activation. Deactivating to read
/// the new number reactivates, which announces again, so believing every
/// announcement restarts such a plugin on every tick for as long as it is
/// loaded.
#[test]
fn an_unchanged_latency_does_not_restart_the_plugin() {
    use plugin_host_api::MetadataUpdate;
    let _thread = vst3_host::init_apartment().unwrap();
    let _lock = fixture();
    let path = fixture_path();
    let observer = unsafe { libloading::Library::new(&path) }.unwrap();
    let latency =
        unsafe { observer.get::<unsafe extern "C" fn(u32)>(b"audit_vst_latency") }.unwrap();
    let announce =
        unsafe { observer.get::<unsafe extern "C" fn()>(b"audit_vst_announce_latency") }.unwrap();
    let on_activate =
        unsafe { observer.get::<unsafe extern "C" fn(bool)>(b"audit_vst_announce_on_activate") }
            .unwrap();
    // Statics inside the fixture, shared with every later test in this
    // process, so they go back however this test ends.
    struct Restore<'a>(
        libloading::Symbol<'a, unsafe extern "C" fn(u32)>,
        libloading::Symbol<'a, unsafe extern "C" fn(bool)>,
    );
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            unsafe { (self.0)(0) };
            unsafe { (self.1)(false) };
        }
    }
    let _restore = Restore(latency.clone(), on_activate.clone());

    let module = Module::open(&path).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    unsafe { on_activate(true) };
    let processor = plugin.activate(AudioConfig::default()).unwrap();
    assert_eq!(
        plugin.refresh_metadata().unwrap(),
        MetadataUpdate::Unchanged
    );

    unsafe { latency(64) };
    unsafe { announce() };
    assert_eq!(
        plugin.refresh_metadata().unwrap(),
        MetadataUpdate::NeedsDeactivation
    );
    processor.deactivate();
}

/// Activating again asks the controller nothing it was already asked.
///
/// The conversion table costs dozens of calls per parameter, and the wrapper
/// reactivates every sub-plugin whenever a graph edit reroutes one. A plugin
/// slow to answer turned each of those edits into a stall of seconds.
#[test]
fn reactivation_reuses_the_parameter_conversion() {
    let _thread = vst3_host::init_apartment().unwrap();
    let _lock = fixture();
    let path = fixture_path();
    let observer = unsafe { libloading::Library::new(&path) }.unwrap();
    let calls =
        unsafe { observer.get::<unsafe extern "C" fn() -> u32>(b"audit_vst_to_plain_calls") }
            .unwrap();

    let module = Module::open(&path).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    plugin
        .activate(AudioConfig::default())
        .unwrap()
        .deactivate();
    let before = unsafe { calls() };
    plugin
        .activate(AudioConfig::default())
        .unwrap()
        .deactivate();
    assert_eq!(unsafe { calls() }, before);
}

struct Host;
impl HostContext for Host {
    fn host_name(&self) -> &str {
        "contract tests"
    }
    fn request_restart(&self, _: RestartReason) {}
}

fn fixture_path() -> PathBuf {
    use plugin_test_support::{VST3, library};
    library(VST3)
}

/// Only the owning thread can reuse an initialized binary; release permits a new owner.
#[test]
fn module_ownership_is_shared_locally_and_exclusive_across_threads() {
    let _thread = vst3_host::init_apartment().unwrap();
    let _lock = fixture();
    let path = fixture_path();
    let first = Module::open(&path).unwrap();
    let second = Module::open(&path).unwrap();
    drop(first);
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                assert!(matches!(
                    Module::open(&path),
                    Err(plugin_host_api::HostError::ModuleBusy(_))
                ))
            })
            .join()
            .unwrap();
    });
    drop(second);
    std::thread::spawn(move || assert!(Module::open(path).is_ok()))
        .join()
        .unwrap();
}

/// A view keeps the native instance and module initialized after its main handle is released.
#[test]
fn view_retains_its_native_owner() {
    let _thread = vst3_host::init_apartment().unwrap();
    let _lock = fixture();
    let path = fixture_path();
    // The observer keeps code mapped even if an ownership regression ends the module too early.
    let observer = unsafe { libloading::Library::new(&path) }.unwrap();
    let depth =
        unsafe { observer.get::<unsafe extern "C" fn() -> u32>(b"audit_vst_depth") }.unwrap();
    let exit_views =
        unsafe { observer.get::<unsafe extern "C" fn() -> u32>(b"audit_vst_exit_views") }.unwrap();
    let module = Module::open(&path).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    let view = plugin.create_view().unwrap();
    drop(plugin);
    drop(module);
    assert_eq!(unsafe { depth() }, 1);
    drop(view);
    assert_eq!(unsafe { depth() }, 0);
    assert_eq!(unsafe { exit_views() }, 0);
}

/// A silent VST3 block is only that block: it is not reported as the sleep a `Silent` status promises.
///
/// VST3 silence flags describe one block's output and say nothing about the
/// next, where a delay's echo may still arrive without any new input.
#[test]
fn silence_flags_do_not_claim_lasting_silence() {
    let _thread = vst3_host::init_apartment().unwrap();
    use plugin_host_api::*;
    let _lock = fixture();
    let path = fixture_path();
    let observer = unsafe { libloading::Library::new(&path) }.unwrap();
    let silent =
        unsafe { observer.get::<unsafe extern "C" fn(bool)>(b"audit_vst_silent") }.unwrap();
    struct Silenced<'a>(libloading::Symbol<'a, unsafe extern "C" fn(bool)>);
    impl Drop for Silenced<'_> {
        fn drop(&mut self) {
            unsafe { (self.0)(false) };
        }
    }
    unsafe { silent(true) };
    let _silenced = Silenced(silent);

    let module = Module::open(&path).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    let mut processor = plugin.activate(AudioConfig::default()).unwrap();
    let input = [0.0; 8];
    let mut output = [0.0; 8];
    let mut buffers = AudioBuffers::new(&input, &mut output, 2, 2, 4, BufferLayout::Planar);
    let mut sink = EventSink::with_capacity(8);
    assert_eq!(
        processor.process(&mut buffers, &[], &TimeContext::default(), &mut sink),
        ProcessStatus::Continue
    );
}

/// A stepped VST3 parameter's plain value is its step, whatever the plugin calls plain.
///
/// The fixture's Mode declares four choices and, like the SDK's base
/// `Parameter`, calls the normalized value plain. Declaring its range as
/// steps while converting through the plugin's plain would turn step 2 into a
/// normalized 2, past the last choice.
#[test]
fn a_stepped_parameter_is_set_and_read_by_its_step() {
    let _thread = vst3_host::init_apartment().unwrap();
    use plugin_host_api::*;
    let _lock = fixture();
    let module = Module::open(fixture_path()).unwrap();
    let cid = module.audio_modules().unwrap()[0].cid;
    let mut plugin = Vst3Plugin::create(&module, cid, Arc::new(Host)).unwrap();
    let mode = plugin
        .params()
        .iter()
        .find(|p| p.id == ParamId(1))
        .expect("the fixture declares Mode")
        .clone();
    assert!(mode.flags.contains(ParamFlags::STEPPED));
    assert_eq!((mode.min, mode.max, mode.default), (0.0, 3.0, 0.0));

    // The fixture displays the normalized value it is handed.
    let two_thirds = (2.0f64 / 3.0).to_string();
    assert_eq!(plugin.param_to_text(ParamId(1), 2.0), Some(two_thirds));
    plugin.set_param(ParamId(1), 2.0).unwrap();
    plugin.tick();
    assert_eq!(plugin.snapshot().get(ParamId(1)), Some(2.0));
    assert_eq!(plugin.param_from_text(ParamId(1), "1"), Some(3.0));
}
