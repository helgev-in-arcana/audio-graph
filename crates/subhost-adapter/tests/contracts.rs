use std::path::PathBuf;
use std::sync::Arc;

use plugin_host::{ParamId, RestartReason};
use subhost_adapter::{SubHost, SubHostConfig};

struct Host;

mod allocations {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    thread_local! { static COUNTS: Cell<Option<(usize, usize)>> = const { Cell::new(None) }; }
    struct Allocator;
    #[global_allocator]
    static ALLOCATOR: Allocator = Allocator;
    unsafe impl GlobalAlloc for Allocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = COUNTS.try_with(|c| {
                if let Some((a, d)) = c.get() {
                    c.set(Some((a + 1, d)));
                }
            });
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
            let _ = COUNTS.try_with(|c| {
                if let Some((a, d)) = c.get() {
                    c.set(Some((a, d + 1)));
                }
            });
            unsafe { System.dealloc(pointer, layout) }
        }
    }
    pub fn count(run: impl FnOnce()) -> (usize, usize) {
        COUNTS.with(|c| c.set(Some((0, 0))));
        run();
        COUNTS.with(|c| c.replace(None).unwrap())
    }
}
impl subhost_adapter::SubHostContext for Host {
    fn host_name(&self) -> &str {
        "adapter contract test"
    }
    fn request_restart(&self, _source: subhost_adapter::InstanceId, _: RestartReason) {}
}

fn host() -> SubHost {
    SubHost::new(
        Arc::new(Host),
        SubHostConfig {
            max_instances: 4,
            slot_count: 2,
            lanes: 4,
            target_priority: subhost_adapter::TargetPriority::PreferDirect,
        },
    )
}

fn fixture(name: &str) -> PathBuf {
    use plugin_test_support::{CLAP, library};
    let source = library(CLAP);
    let directory = source.with_file_name("adapter-contracts").join(name);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("fixture.clap");
    std::fs::copy(source, &path).expect("copy the CLAP fixture");
    path
}

/// Native snapshots report failure to their caller without inventing a replacement state.
#[test]
fn native_state_capture_is_fallible_and_retryable() {
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture("failed-save");
    let mut host = host();
    host.load(0, &path, None).unwrap();
    host.set_sub_param(0, ParamId(0), 0.5).unwrap();
    let good = host.save_instance_state(0).unwrap();
    host.set_sub_param(0, ParamId(0), 1.5).unwrap();
    host.set_sub_param(0, ParamId(5), 13.0).unwrap();
    assert!(host.save_instance_state(0).is_err());
    assert_ne!(host.save_instance_state(0).unwrap(), good);
    assert!(host.load_sub_state(0, &[1, 2, 3]).is_err());
    host.load_sub_state(0, &good).unwrap();
    assert_eq!(host.save_instance_state(0).unwrap(), good);
    host.unload(0);
    assert!(host.save_instance_state(0).is_err());
    assert!(host.class(0).is_none());
}

/// An out-of-range unload must not clear the bindings of a different, live instance.
#[cfg(target_pointer_width = "64")]
#[test]
fn unload_does_not_truncate_the_instance_index() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut host = host();
    host.load(0, &fixture("invalid-unload"), None).unwrap();
    host.bind_slot(0, 0, ParamId(0)).unwrap();
    host.unload(u32::MAX as usize + 1);
    assert_eq!(host.slots().resolved(0).unwrap().id, ParamId(0));
}

/// A rejected replacement restores its exact native occupant and cannot roll back a different host or generation.
#[test]
fn replacement_rollback_is_bound_to_the_installed_lifetime() {
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture("replacement-generations");
    let mut owner = host();
    let mut other = host();
    owner.load(0, &path, None).unwrap();
    other.load(0, &path, None).unwrap();
    let original = owner.source(0).unwrap();
    let unrelated = other.source(0).unwrap();
    owner.set_sub_param(0, ParamId(0), 1.75).unwrap();
    owner.bind_slot(0, 0, ParamId(0)).unwrap();
    let state = owner.save_instance_state(0).unwrap();
    let (replacement, ()) = owner
        .replace_prepared(0, &path, None, None, |_| Ok(()))
        .unwrap();
    assert_eq!(owner.source(0), Some(replacement.installed()));
    assert_ne!(owner.source(0), Some(original));
    let replacement = replacement.rollback(&mut other).expect_err("foreign token");
    assert_eq!(other.source(0), Some(unrelated));
    assert!(replacement.rollback(&mut owner).is_ok());
    assert_eq!(owner.source(0), Some(original));
    assert_eq!(owner.save_instance_state(0).unwrap(), state);
    assert_eq!(owner.slots().resolved(0).unwrap().id, ParamId(0));

    let (stale, ()) = owner
        .replace_prepared(0, &path, None, None, |_| Ok(()))
        .unwrap();
    owner.load(0, &path, None).unwrap();
    let latest = owner.source(0).unwrap();
    assert!(stale.rollback(&mut owner).is_err());
    assert_eq!(owner.source(0), Some(latest));
}

/// Rolling back to a vacancy keeps the binding for a future load but removes its live target.
#[test]
fn rollback_to_an_empty_instance_leaves_the_slot_unresolved() {
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture("vacant-rollback");
    let mut host = host();
    let (replacement, ()) = host
        .replace_prepared(0, &path, None, None, |_| Ok(()))
        .unwrap();
    host.bind_slot(0, 0, ParamId(0)).unwrap();
    assert!(replacement.rollback(&mut host).is_ok());
    assert!(host.slots().resolved(0).is_none());
    host.load(0, &path, None).unwrap();
    assert_eq!(host.slots().resolved(0).unwrap().id, ParamId(0));
}

/// A later child's rejected layout releases earlier activations, even across a vacant slot.
#[test]
fn partial_activation_can_be_retried() {
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture("activation-retry");
    let mut host = host();
    host.load(0, &path, None).unwrap();
    host.load(2, &path, None).unwrap();
    let mono = subhost_adapter::InstanceIo {
        instance: 2,
        note_inputs: vec![],
        input_channels: 2,
        output_channels: 1,
        aux_inputs: vec![],
        aux_outputs: vec![],
    };
    assert!(host.activate(audio_config(), &[mono], &[]).is_err());
    let mut processors = host.activate(audio_config(), &[], &[]).unwrap();
    assert!(processors.get_mut(0).is_some());
    assert!(processors.get_mut(1).is_none());
    assert!(processors.get_mut(2).is_some());
}

/// Invalid preparation is rejected before native activation and remains retryable.
#[test]
fn activation_validates_lanes_and_instance_io() {
    use subhost_adapter::{InstanceIo, ParamTarget};
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture("preparation");
    let mut host = SubHost::new(
        Arc::new(Host),
        SubHostConfig {
            lanes: 2,
            ..host().config()
        },
    );
    host.load(0, &path, None).unwrap();
    assert!(
        host.activate(
            audio_config(),
            &[],
            &[ParamTarget {
                instance: 0,
                param: 0
            }]
        )
        .is_err()
    );
    let mut io = InstanceIo {
        instance: 0,
        note_inputs: vec![],
        input_channels: 2,
        output_channels: 2,
        aux_inputs: vec![],
        aux_outputs: vec![],
    };
    assert!(
        host.activate(audio_config(), &[io.clone(), io.clone()], &[])
            .is_err()
    );
    io.aux_inputs = vec![2; plugin_host::MAX_AUX_BUSES + 1];
    assert!(host.activate(audio_config(), &[io], &[]).is_err());
    let mut processors = host.activate(audio_config(), &[], &[]).unwrap();
    let mut schedule = subhost_adapter::SlotSchedule::new(1, 64, 32).unwrap();
    schedule.begin(32).unwrap();
    let input = [0.0; 64];
    let mut output = [9.0; 64];
    let mut buffers = plugin_host::AudioBuffers::new(
        &input,
        &mut output,
        2,
        2,
        32,
        plugin_host::BufferLayout::Planar,
    );
    assert_eq!(
        processors.get_mut(0).unwrap().process(
            &mut buffers,
            schedule.view(),
            &[],
            0..32,
            &plugin_host::TimeContext::default(),
            &mut plugin_host::EventSink::with_capacity(64)
        ),
        plugin_host::ProcessStatus::Error
    );
    assert_eq!(output, [0.0; 64]);
}

/// A failed descriptor read on one child cannot starve another child's GUI callbacks.
#[test]
fn refresh_errors_do_not_interrupt_callback_delivery() {
    use clap_test_plugin::{PARAM_ASK, ask};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use subhost_adapter::{InstanceId, SubHostContext};
    #[derive(Default)]
    struct Edits(AtomicUsize);
    impl SubHostContext for Edits {
        fn host_name(&self) -> &str {
            "callback test"
        }
        fn request_restart(&self, _: InstanceId, _: RestartReason) {}
        fn param_edited(&self, source: InstanceId, _: ParamId, _: f64) {
            if source.index == 1 {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture("callback-delivery");
    let edits = Arc::new(Edits::default());
    let mut host = SubHost::new(edits.clone(), host().config());
    host.load(0, &path, None).unwrap();
    host.load(1, &path, None).unwrap();
    host.set_sub_param(0, ParamId(PARAM_ASK), ask::REQUEUE_METADATA)
        .unwrap();
    host.set_sub_param(1, ParamId(PARAM_ASK), ask::REQUEST_FLUSH)
        .unwrap();
    assert!(host.tick_and_refresh().is_err());
    assert_eq!(edits.0.load(Ordering::Relaxed), 1);
    assert_eq!(
        host.tick_and_refresh().unwrap(),
        plugin_host::MetadataUpdate::Refreshed
    );
    assert_eq!(edits.0.load(Ordering::Relaxed), 1);
}

/// Instance-local IDs remain distinguishable after merging and after a slot is replaced.
#[test]
fn notifications_and_outputs_keep_the_native_occupant_identity() {
    use std::sync::Mutex;
    use subhost_adapter::{InstanceEventSink, InstanceId, SubHostContext};
    #[derive(Default)]
    struct Recording {
        edits: Mutex<Vec<(InstanceId, ParamId, f64)>>,
        changes: Mutex<Vec<InstanceId>>,
    }
    impl SubHostContext for Recording {
        fn host_name(&self) -> &str {
            "source test"
        }
        fn request_restart(&self, _: InstanceId, _: RestartReason) {}
        fn param_edited(&self, source: InstanceId, id: ParamId, value: f64) {
            self.edits.lock().unwrap().push((source, id, value));
        }
        fn state_changed(&self, source: InstanceId) {
            self.changes.lock().unwrap().push(source);
        }
    }
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture("source-identity");
    let context = Arc::new(Recording::default());
    let mut host = SubHost::new(context.clone(), host().config());
    for index in 0..2 {
        host.load(index, &path, None).unwrap();
    }
    let sources = [host.source(0).unwrap(), host.source(1).unwrap()];
    for index in 0..2 {
        host.set_sub_param(index, ParamId(5), 12.0).unwrap();
        host.tick_editors();
    }
    assert_eq!(
        *context.edits.lock().unwrap(),
        [
            (sources[0], ParamId(0), 0.375),
            (sources[1], ParamId(0), 0.375)
        ]
    );
    let mut old = host.activate(audio_config(), &[], &[]).unwrap();
    let mut sink = InstanceEventSink::with_capacity(8);
    for index in 0..2 {
        host.set_sub_param(index, ParamId(5), 12.0).unwrap();
        run_bound(&mut old, index as u32, &mut sink);
    }
    host.tick_editors();
    host.tick_editors();
    for index in 0..2 {
        run_bound(&mut old, index, &mut sink);
    }
    assert_eq!(
        sink.events().iter().map(|e| e.source).collect::<Vec<_>>(),
        sources
    );
    assert_eq!(sink.events()[0].event, sink.events()[1].event);
    assert!(context.changes.lock().unwrap().is_empty());
    host.tick_editors();
    host.tick_editors();
    assert_eq!(*context.changes.lock().unwrap(), sources);

    host.set_sub_param(0, ParamId(5), 12.0).unwrap();
    run_bound(&mut old, 0, &mut sink);
    host.tick_editors();
    host.tick_editors();
    host.load(0, &path, None).unwrap();
    assert_ne!(host.source(0), Some(sources[0]));
    sink.clear();
    run_bound(&mut old, 0, &mut sink);
    assert_eq!(sink.events()[0].source, sources[0]);
}

fn run_bound(
    processors: &mut subhost_adapter::SubHostProcessors,
    instance: u32,
    sink: &mut subhost_adapter::InstanceEventSink,
) {
    use subhost_adapter::AudioInstances;
    let mut schedule = subhost_adapter::SlotSchedule::new(4, 64, 32).unwrap();
    schedule.begin(32).unwrap();
    let time = plugin_host::TimeContext::default();
    processors.bind(&time, sink).process(
        instance,
        &[],
        &[1.0; 64],
        &mut [0.0; 64],
        subhost_adapter::AudioChunk {
            input_channels: 2,
            output_channels: 2,
            aux_inputs: Default::default(),
            aux_outputs: Default::default(),
            frames: 32,
            offset: 0,
        },
        schedule.view(),
    );
    assert!(!processors.failed());
}

/// Native transport describes each chunk's first sample, including stopped and looping playback.
#[test]
fn subblocks_advance_transport_without_moving_stopped_playback() {
    use plugin_host::{Event, ParamEvent, Target, TimeContext};
    use subhost_adapter::{AudioChunk, AudioInstances, InstanceEventSink, SlotSchedule};
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture("transport");
    let mut host = host();
    host.load(0, &path, None).unwrap();
    let mut processors = host.activate(audio_config(), &[], &[]).unwrap();
    let mut schedule = SlotSchedule::new(4, 64, 32).unwrap();
    schedule.begin(64).unwrap();
    let time = TimeContext {
        playing: true,
        project_time_samples: 48000,
        project_time_music: 2.0,
        ..Default::default()
    };
    let crossing = TimeContext {
        project_time_samples: 95984,
        project_time_music: 4.0 - 32.0 / 48000.0,
        ..time
    };
    let cases = [
        (time, [48032.0 / 48000.0, 2.0 + 64.0 / 48000.0, 0.0]),
        (
            TimeContext {
                playing: false,
                ..time
            },
            [1.0, 2.0, 0.0],
        ),
        (crossing, [96016.0 / 48000.0, 4.0 + 32.0 / 48000.0, 4.0]),
        (
            TimeContext {
                loop_active: true,
                loop_range_seconds: Some((0.0, 2.0)),
                loop_range_music: Some((0.0, 4.0)),
                ..crossing
            },
            [16.0 / 48000.0, 32.0 / 48000.0, 0.0],
        ),
    ];
    let events = [0, 32].map(|sample_offset| {
        Event::Param(ParamEvent::SetValue {
            id: ParamId(5),
            target: Target::Global,
            value: 14.0,
            sample_offset,
        })
    });
    for (time, expected) in cases {
        let mut sink = InstanceEventSink::with_capacity(8);
        let mut bound = processors.bind(&time, &mut sink);
        for offset in [0, 32] {
            let mut output = [0.0; 64];
            bound.process(
                0,
                &events,
                &[0.0; 64],
                &mut output,
                AudioChunk {
                    input_channels: 2,
                    output_channels: 2,
                    frames: 32,
                    offset,
                    aux_inputs: Default::default(),
                    aux_outputs: Default::default(),
                },
                schedule.view(),
            );
            if offset == 32 {
                for (actual, expected) in output.iter().zip(expected) {
                    assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
                }
            }
        }
        assert!(!processors.failed());
    }
}

/// Adding source identity to a real native output performs no host allocation or deallocation.
#[test]
fn tagged_audio_output_uses_only_prepared_storage() {
    use subhost_adapter::{AudioChunk, AudioInstances, InstanceEventSink, SlotSchedule};
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture("allocation");
    let mut host = host();
    host.load(0, &path, None).unwrap();
    let mut processors = host.activate(audio_config(), &[], &[]).unwrap();
    let mut sink = InstanceEventSink::with_capacity(8);
    host.set_sub_param(0, ParamId(5), 12.0).unwrap();
    run_bound(&mut processors, 0, &mut sink);
    host.tick_editors();
    host.tick_editors();
    let mut schedule = SlotSchedule::new(4, 64, 32).unwrap();
    schedule.begin(32).unwrap();
    let time = plugin_host::TimeContext::default();
    let mut output = [0.0; 64];
    let counts = allocations::count(|| {
        processors.bind(&time, &mut sink).process(
            0,
            &[],
            &[1.0; 64],
            &mut output,
            AudioChunk {
                input_channels: 2,
                output_channels: 2,
                aux_inputs: Default::default(),
                aux_outputs: Default::default(),
                frames: 32,
                offset: 0,
            },
            schedule.view(),
        )
    });
    assert_eq!(counts, (0, 0));
    assert_eq!(sink.events().len(), 1);
    assert_eq!(Some(sink.events()[0].source), host.source(0));
}

fn audio_config() -> plugin_host::AudioConfig {
    plugin_host::AudioConfig {
        sample_rate: 48000.0,
        max_block_size: 64,
        input_channels: 2,
        output_channels: 2,
        aux_inputs: Default::default(),
        aux_outputs: Default::default(),
        offline: true,
        ..Default::default()
    }
}

fn run(processors: &mut subhost_adapter::SubHostProcessors, values: &[f64]) -> f32 {
    let mut schedule = subhost_adapter::SlotSchedule::new(4, 64, 32).unwrap();
    schedule.begin(32).unwrap();
    schedule.fill(values);
    let input = [1.0; 64];
    let mut output = [0.0; 64];
    let mut buffers = plugin_host::AudioBuffers::new(
        &input,
        &mut output,
        2,
        2,
        32,
        plugin_host::BufferLayout::Planar,
    );
    let status = processors.get_mut(0).unwrap().process(
        &mut buffers,
        schedule.view(),
        &[],
        0..32,
        &plugin_host::TimeContext::default(),
        &mut plugin_host::EventSink::with_capacity(64),
    );
    assert_eq!(status, plugin_host::ProcessStatus::Continue);
    output[0]
}

/// Priority depends on the selected source, not on which competing lane most recently changed.
#[test]
fn duplicate_parameter_sources_have_stable_priority() {
    use subhost_adapter::{ParamTarget, TargetPriority};
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture("target-priority");
    for (priority, expected) in [
        (TargetPriority::PreferDirect, [1.6, 1.6]),
        (TargetPriority::PreferSlots, [0.4, 0.6]),
    ] {
        let mut host = SubHost::new(
            Arc::new(Host),
            SubHostConfig {
                target_priority: priority,
                ..host().config()
            },
        );
        host.load(0, &path, None).unwrap();
        for slot in [0, 1] {
            host.bind_slot(0, slot, ParamId(0)).unwrap();
        }
        let mut processors = host
            .activate(
                audio_config(),
                &[],
                &[ParamTarget {
                    instance: 0,
                    param: 0,
                }],
            )
            .unwrap();
        assert_eq!(run(&mut processors, &[0.1, 0.2, 0.8]), expected[0]);
        assert_eq!(run(&mut processors, &[0.5, 0.3, 0.8]), expected[1]);
        assert_eq!(run(&mut processors, &[0.5, 0.3, 0.8]), expected[1]);
    }
    let mut host = SubHost::new(
        Arc::new(Host),
        SubHostConfig {
            target_priority: TargetPriority::RejectConflicts,
            ..host().config()
        },
    );
    host.load(0, &path, None).unwrap();
    for slot in [0, 1] {
        host.bind_slot(0, slot, ParamId(0)).unwrap();
    }
    assert!(host.activate(audio_config(), &[], &[]).is_err());
    host.clear_slot(1);
    host.activate(audio_config(), &[], &[])
        .unwrap()
        .deactivate();
}

/// Slot edits and restored slot counts preserve the configured position of direct parameter lanes.
#[test]
fn slot_edits_preserve_direct_lane_positions() {
    use subhost_adapter::{ParamTarget, TargetPriority};
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture("slot-edits");
    let mut host = SubHost::new(
        Arc::new(Host),
        SubHostConfig {
            target_priority: TargetPriority::PreferSlots,
            ..host().config()
        },
    );
    host.load(0, &path, None).unwrap();
    host.bind_slot(0, 0, ParamId(0)).unwrap();
    host.rename_slot(0, Some("Gain".into()));
    let direct = [ParamTarget {
        instance: 0,
        param: 0,
    }];
    let mut processors = host.activate(audio_config(), &[], &direct).unwrap();
    assert_eq!(run(&mut processors, &[0.25, 0.0, 0.75]), 0.5);
    processors.deactivate();

    host.clear_slot(0);
    let mut saved = host.slots().slots().to_vec();
    assert_eq!(saved[0].name.as_deref(), Some("Gain"));
    assert!(saved[0].binding.is_none());
    assert!(host.slots().resolved(0).is_none());
    saved.resize(host.config().slot_count + 1, Default::default());
    host.configure_slots(saved);
    assert_eq!(host.slots().count(), host.config().slot_count);
    let mut processors = host.activate(audio_config(), &[], &direct).unwrap();
    assert_eq!(run(&mut processors, &[0.25, 0.0, 0.75]), 1.5);
}
