mod harness;

use std::path::PathBuf;
use std::sync::Arc;

use audio_graph_plugin::{Wrapper, WrapperKind, WrapperState};
use nice_plug::prelude::Params;
use plugin_host::{
    AudioBuffers, AudioConfig, BufferLayout, EventSink, Format, HostContext, ParamId, Plugin,
    ProcessStatus, RestartReason, SubPluginMain, SubPluginProcessor, TimeContext,
};

struct Host;

impl HostContext for Host {
    fn host_name(&self) -> &str {
        "state contract test"
    }
    fn request_restart(&self, _: RestartReason) {}
}

fn prepared(name: &str) -> Wrapper {
    let mut wrapper = Wrapper::default();
    wrapper
        .activate(WrapperKind::Effect, &harness::fx_layout(), &harness::LIVE)
        .unwrap();
    wrapper
        .shared()
        .load(&harness::fixture_as_clap(name))
        .unwrap();
    wrapper.shared().adopt_default_patch();
    wrapper.store_state();
    wrapper
}

fn gain(json: &str) -> f64 {
    let state: WrapperState = serde_json::from_str(json).unwrap();
    let node = state
        .graph
        .nodes
        .iter()
        .find(|node| node.type_uuid == audio_graph_engine::Plugin::TYPE_ID)
        .unwrap();
    let encoded = node.data["state"].as_str().unwrap();
    let bytes = audio_graph_plugin::base64_decode(encoded).unwrap();
    f64::from_le_bytes(bytes[..8].try_into().unwrap())
}

fn field(fields: std::collections::BTreeMap<String, String>) -> String {
    serde_json::from_str(&fields["wrapper-state"]).unwrap()
}

fn artifact(format: Format) -> PathBuf {
    let executable = std::env::current_exe().unwrap();
    let directory = executable.parent().unwrap().parent().unwrap();
    let source = [
        "audio_graph_plugin.dll",
        "libaudio_graph_plugin.so",
        "libaudio_graph_plugin.dylib",
    ]
    .iter()
    .map(|name| directory.join(name))
    .find(|path| path.is_file())
    .expect("build audio-graph-plugin before running its exported state contract");
    let target = directory.join(format!("state-contract-outer.{}", format.extension()));
    std::fs::copy(source, &target).unwrap();
    target
}

fn pack(format: Format, document: &serde_json::Value) -> Vec<u8> {
    let json = serde_json::to_vec(document).unwrap();
    let mut bytes = Vec::new();
    match format {
        Format::Clap => bytes.extend_from_slice(&(json.len() as u64).to_le_bytes()),
        Format::Vst3 => {
            bytes.extend_from_slice(&(json.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&0u32.to_le_bytes());
        }
    }
    bytes.extend(json);
    bytes
}

fn unpack(format: Format, bytes: &[u8]) -> String {
    let length = match format {
        Format::Clap => u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize,
        Format::Vst3 => u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize,
    };
    let document: serde_json::Value = serde_json::from_slice(&bytes[8..8 + length]).unwrap();
    serde_json::from_str(document["fields"]["wrapper-state"].as_str().unwrap()).unwrap()
}

/// Both native save entry points capture a child's pending GUI edit without opening the wrapper editor.
#[test]
fn native_save_captures_a_child_gui_edit() {
    let _thread = plugin_host::init_thread().unwrap();
    for format in [Format::Clap, Format::Vst3] {
        let wrapper = prepared(&format!("state-contract-child-{}", format.tag()));
        wrapper
            .shared()
            .bind_slot(wrapper.shared().child_instances()[0].0, 0, ParamId(5))
            .unwrap();
        wrapper.store_state();
        let inner = wrapper.wrapper_params().state.current();
        assert_eq!(gain(&inner), 1.0);
        let outer = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "params": {"slot_1": {"f32": 12.0f32 / 14.0}},
            "fields": {"wrapper-state": serde_json::to_string(&inner).unwrap()}
        });
        drop(wrapper);

        let path = artifact(format);
        let class = plugin_host::scan_module(&path)
            .unwrap()
            .into_iter()
            .find(|class| !class.is_instrument)
            .unwrap();
        let mut outer_plugin = Plugin::load(&path, Some(&class.id), Arc::new(Host)).unwrap();
        outer_plugin.load_state(&pack(format, &outer)).unwrap();
        assert_eq!(unpack(format, &outer_plugin.save_state().unwrap()), inner);
        let config = AudioConfig {
            sample_rate: 48_000.0,
            max_block_size: 64,
            input_channels: 2,
            output_channels: 2,
            aux_inputs: plugin_host::AuxBuses::new(&[2]),
            offline: true,
            ..Default::default()
        };
        let mut processor = outer_plugin.activate(config).unwrap();
        let input = [0.0; 256];
        let mut output = [0.0; 128];
        let mut buffers = AudioBuffers::new(&input, &mut output, 4, 2, 64, BufferLayout::Planar)
            .with_aux_inputs(config.aux_inputs);
        assert_ne!(
            processor.process(
                &mut buffers,
                &[],
                &TimeContext::default(),
                &mut EventSink::with_capacity(64)
            ),
            ProcessStatus::Error
        );
        assert_eq!(
            gain(&unpack(format, &outer_plugin.save_state().unwrap())),
            1.0
        );
        assert_ne!(
            processor.process(
                &mut buffers,
                &[],
                &TimeContext::default(),
                &mut EventSink::with_capacity(64)
            ),
            ProcessStatus::Error
        );
        let saved = unpack(format, &outer_plugin.save_state().unwrap());
        assert_eq!(
            gain(&saved),
            0.375,
            "{} did not capture the fixture's GUI change",
            format.tag()
        );
        processor.deactivate();
        drop(outer_plugin);
    }
}

/// Serialization outside the owner thread or during a native borrow returns the last committed document.
#[test]
fn non_owner_and_reentrant_saves_use_the_cache() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = prepared("state-contract-cache");
    wrapper.deactivate();
    let shared = wrapper.shared();
    let params = wrapper.wrapper_params().clone();
    let baseline = params.state.current();
    shared
        .main()
        .host
        .set_sub_param(0, ParamId(0), 2.0)
        .unwrap();
    let worker = params.clone();
    assert_eq!(
        std::thread::spawn(move || field(worker.serialize_fields()))
            .join()
            .unwrap(),
        baseline
    );
    let main = shared.main();
    assert_eq!(field(params.serialize_fields()), baseline);
    drop(main);
    let patch = shared.patch();
    assert_eq!(field(params.serialize_fields()), baseline);
    drop(patch);
    assert_eq!(gain(&field(params.serialize_fields())), 2.0);
}

/// A failed native snapshot preserves the last successful chunk and succeeds on a later save.
#[test]
fn native_capture_failure_preserves_the_previous_chunk() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = prepared("state-contract-failure");
    wrapper.deactivate();
    let shared = wrapper.shared();
    let params = wrapper.wrapper_params();
    shared
        .main()
        .host
        .set_sub_param(0, ParamId(0), 2.0)
        .unwrap();
    shared
        .main()
        .host
        .set_sub_param(0, ParamId(5), 13.0)
        .unwrap();
    assert_eq!(gain(&field(params.serialize_fields())), 1.0);
    assert_eq!(gain(&field(params.serialize_fields())), 2.0);
}

/// A rejected node setting leaves the document editable and later valid edits can still be saved.
#[test]
fn unencodable_edits_never_enter_the_live_document() {
    let _thread = plugin_host::init_thread().unwrap();
    let wrapper = prepared("state-contract-invalid-edit");
    let baseline = wrapper.wrapper_params().state.current();
    let invalid = wrapper.shared().edit_graph_data(|graph| {
        graph.add(
            audio_graph_engine::NodeKind::Constant(audio_graph_engine::Constant {
                value: f64::NAN,
            }),
            [0.0; 2],
        )
    });
    assert!(invalid.is_err());
    assert_eq!(field(wrapper.wrapper_params().serialize_fields()), baseline);
    wrapper
        .shared()
        .edit_graph_data(|graph| graph.nodes[0].pos[0] += 1.0)
        .unwrap();
    assert_ne!(field(wrapper.wrapper_params().serialize_fields()), baseline);
}
