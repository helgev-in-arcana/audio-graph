use std::path::PathBuf;
use std::sync::Arc;

use plugin_host::{Format, HostContext, ParamFlags, Plugin, RestartReason, SubPluginMain};
use serde_json::{Value, json};

struct Host;

impl HostContext for Host {
    fn host_name(&self) -> &str {
        "exported contract test"
    }
    fn request_restart(&self, _: RestartReason) {}
}

fn artifact(format: Format) -> PathBuf {
    let executable = std::env::current_exe().unwrap();
    let directory = executable.parent().unwrap().parent().unwrap();
    let source = [
        "audio_graph_plugin.dll",
        "libaudio_graph_plugin.so",
        "libaudio_graph_plugin.dylib",
    ]
    .into_iter()
    .map(|name| directory.join(name))
    .find(|path| path.is_file())
    .expect("build audio-graph-plugin before inspecting its exported contract");
    let target = directory.join(format!(
        "exported-contract-{}.{}",
        std::process::id(),
        format.extension()
    ));
    std::fs::copy(source, &target).unwrap();
    target
}

fn clap_buses(path: &std::path::Path, id: &str) -> (Vec<Value>, Vec<Value>) {
    use clap_sys::{
        entry::clap_plugin_entry,
        ext::audio_ports::{
            CLAP_AUDIO_PORT_IS_MAIN, CLAP_EXT_AUDIO_PORTS, clap_audio_port_info,
            clap_plugin_audio_ports,
        },
        factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory},
        host::clap_host,
        plugin::clap_plugin,
    };
    use std::ffi::{CString, c_char, c_void};
    unsafe extern "C" fn extension(_: *const clap_host, _: *const c_char) -> *const c_void {
        std::ptr::null()
    }
    unsafe extern "C" fn request(_: *const clap_host) {}
    let host = clap_host {
        clap_version: clap_sys::version::CLAP_VERSION,
        host_data: std::ptr::null_mut(),
        name: c"contract".as_ptr(),
        vendor: c"AudioGraph".as_ptr(),
        url: c"".as_ptr(),
        version: c"1".as_ptr(),
        get_extension: Some(extension),
        request_restart: Some(request),
        request_process: Some(request),
        request_callback: Some(request),
    };
    struct Native {
        plugin: *const clap_plugin,
        entry: *const clap_plugin_entry,
        _library: plugin_module::Library,
    }
    impl Drop for Native {
        fn drop(&mut self) {
            unsafe {
                if !self.plugin.is_null() {
                    ((*self.plugin).destroy.unwrap())(self.plugin);
                }
                ((*self.entry).deinit.unwrap())();
            }
        }
    }
    let library = plugin_module::Library::open(path).unwrap();
    let entry = library
        .symbol("clap_entry")
        .unwrap()
        .cast::<clap_plugin_entry>();
    let path = CString::new(path.to_string_lossy().as_ref()).unwrap();
    let id = CString::new(id).unwrap();
    unsafe {
        assert!(((*entry).init.unwrap())(path.as_ptr()));
        let mut native = Native {
            plugin: std::ptr::null(),
            entry,
            _library: library,
        };
        let factory = ((*entry).get_factory.unwrap())(CLAP_PLUGIN_FACTORY_ID.as_ptr())
            .cast::<clap_plugin_factory>();
        assert!(!factory.is_null());
        native.plugin = ((*factory).create_plugin.unwrap())(factory, &host, id.as_ptr());
        assert!(!native.plugin.is_null());
        assert!(((*native.plugin).init.unwrap())(native.plugin));
        let ports =
            ((*native.plugin).get_extension.unwrap())(native.plugin, CLAP_EXT_AUDIO_PORTS.as_ptr())
                .cast::<clap_plugin_audio_ports>();
        assert!(!ports.is_null());
        let side = |input| {
            (0..((*ports).count.unwrap())(native.plugin, input)).map(|index| {
                let mut info:clap_audio_port_info = std::mem::zeroed();
                assert!(((*ports).get.unwrap())(native.plugin,index,input,&mut info));
                json!({"id":info.id,"channels":info.channel_count,"aux":info.flags & CLAP_AUDIO_PORT_IS_MAIN == 0})
            }).collect()
        };
        (side(true), side(false))
    }
}

/// Native classes retain their parameter identities, ranges and bus meanings across implementation changes.
#[test]
fn the_native_exports_match_the_frozen_manifest() {
    let _thread = plugin_host::init_thread().unwrap();
    let expected: Value = serde_json::from_str(include_str!(
        "../../../compatibility/fixtures/daw/v0.2.0.json"
    ))
    .unwrap();
    for format in [Format::Clap, Format::Vst3] {
        let path = artifact(format);
        let classes = plugin_host::scan_module(&path).unwrap();
        assert_eq!(classes.len(), expected["classes"].as_array().unwrap().len());
        for contract in expected["classes"].as_array().unwrap() {
            let key = match format {
                Format::Clap => "clap_id",
                Format::Vst3 => "vst3_id",
            };
            let id = contract[key].as_str().unwrap();
            let class = classes
                .iter()
                .find(|class| match format {
                    Format::Clap => class.id == id,
                    Format::Vst3 => class.id.replace('-', "").to_lowercase() == id,
                })
                .unwrap_or_else(|| panic!("missing {format} class {id}"));
            assert_eq!(
                class.is_instrument,
                contract["instrument"].as_bool().unwrap()
            );
            let native_buses = (format == Format::Clap).then(|| clap_buses(&path, id));
            let plugin = Plugin::load(&path, Some(&class.id), Arc::new(Host)).unwrap();
            let params = plugin.params();
            let visible: Vec<_> = params
                .iter()
                .filter(|p| !p.flags.contains(ParamFlags::HIDDEN))
                .collect();
            assert_eq!(visible.len(), 32);
            for slot in expected["slots"].as_array().unwrap() {
                let id = slot["parameter_id"].as_u64().unwrap() as u32;
                let param = visible
                    .iter()
                    .find(|param| param.id.0 == id)
                    .unwrap_or_else(|| panic!("missing {format} slot {} ({id})", slot["id"]));
                assert_eq!(param.min, slot["min"].as_f64().unwrap());
                assert_eq!(param.max, slot["max"].as_f64().unwrap());
                assert_eq!(param.default, slot["default"].as_f64().unwrap());
                assert!(param.flags.contains(ParamFlags::AUTOMATABLE));
            }
            let hidden = params.len() - visible.len();
            assert_eq!(
                hidden,
                match format {
                    Format::Clap => 0,
                    Format::Vst3 =>
                        expected["vst3_hidden_midi_parameters"].as_u64().unwrap() as usize,
                }
            );
            let layout = plugin.io_layout();
            let buses = |values: &[plugin_host::BusInfo]| {
                values
                    .iter()
                    .map(|bus| json!({"channels":bus.channels,"aux":bus.is_aux}))
                    .collect::<Vec<_>>()
            };
            let (mut inputs, mut outputs) =
                native_buses.unwrap_or_else(|| (buses(&layout.inputs), buses(&layout.outputs)));
            if format == Format::Clap {
                assert_eq!(
                    json!(
                        inputs
                            .iter()
                            .map(|bus| bus["id"].clone())
                            .collect::<Vec<_>>()
                    ),
                    contract["clap_input_ids"]
                );
                assert_eq!(
                    json!(
                        outputs
                            .iter()
                            .map(|bus| bus["id"].clone())
                            .collect::<Vec<_>>()
                    ),
                    contract["clap_output_ids"]
                );
                for bus in inputs.iter_mut().chain(outputs.iter_mut()) {
                    bus.as_object_mut().unwrap().remove("id");
                }
            }
            assert_eq!(json!(inputs), contract["inputs"], "{format} {id} inputs");
            assert_eq!(json!(outputs), contract["outputs"], "{format} {id} outputs");
            assert!(layout.accepts_notes);
            assert!(!layout.emits_notes);
        }
    }
}
