use audio_graph_engine::{Graph, NodeId, NodeKind, Plugin, encode_node_data};
use serde_json::{Value, json};

pub fn describe(path: &str) -> Result<(Value, audio_graph_engine::PluginPorts), String> {
    use plugin_host::SubPluginMain;
    let plugin = crate::render::load(std::path::Path::new(path), None)?;
    Ok((
        reference(plugin.class()),
        audio_graph_engine::PluginPorts::from_layout(plugin.io_layout(), 0)?,
    ))
}

pub fn reference(class: &plugin_host::ClassInfo) -> Value {
    json!({
        "format": class.identity.format.tag(),
        "plugin_id": class.identity.plugin_id,
        "path_hint": class.path,
        "display_name": class.name,
    })
}

pub fn connect_at(
    graph: &mut Graph,
    from: NodeId,
    output: usize,
    to: NodeId,
    input: usize,
) -> bool {
    let output = graph
        .node(from)
        .and_then(|node| node.kind.output_ports().get(output).map(|port| port.key));
    let input = graph
        .node(to)
        .and_then(|node| node.kind.input_ports().get(input).map(|port| port.key));
    match (output, input) {
        (Some(output), Some(input)) => graph.connect(from, output, to, input),
        _ => false,
    }
}

pub fn connect_to_bus(
    graph: &mut Graph,
    from: NodeId,
    output: usize,
    to: NodeId,
    bus: u16,
) -> bool {
    let source = graph
        .node(from)
        .and_then(|node| node.kind.output_ports().get(output).map(|port| port.key));
    let target = graph.node(to).and_then(|node| match &node.kind {
        NodeKind::Plugin(plugin) => plugin
            .ports
            .audio_in
            .iter()
            .find(|row| row.bus == bus && row.available && row.channels > 0)
            .map(|row| audio_graph_engine::PortKey::row(row.id, 0)),
        _ => None,
    });
    match (source, target) {
        (Some(source), Some(target)) => graph.connect(from, source, to, target),
        _ => false,
    }
}

pub fn replace_graph(
    document: &mut Value,
    graph: &Graph,
    children: &[(NodeId, Value)],
) -> Result<(), String> {
    if document["version"] != 2 {
        return Err("the diagnostic writer requires an AudioGraph version 2 document".into());
    }
    graph.validate()?;
    let mut nodes = Vec::new();
    for node in &graph.nodes {
        let (type_uuid, data_version, data) = match &node.kind {
            NodeKind::Plugin(plugin) => {
                plugin.ports.validate()?;
                let reference = children
                    .iter()
                    .find(|(id, _)| *id == node.id)
                    .map(|(_, reference)| reference)
                    .ok_or_else(|| format!("plugin node {} has no saved reference", node.id))?;
                (
                    Plugin::TYPE_ID,
                    if plugin.ports.note_inputs.is_empty() {
                        1
                    } else {
                        2
                    },
                    json!({
                        "reference": reference,
                        "state": null,
                        "ports": plugin.ports,
                    }),
                )
            }
            kind => {
                let saved = encode_node_data(kind).map_err(|e| e.to_string())?;
                (saved.type_uuid, saved.data_version, saved.data)
            }
        };
        nodes.push(json!({
            "id": node.uuid,
            "pos": node.pos,
            "always_on": node.always_on,
            "type_uuid": type_uuid,
            "data_version": data_version,
            "data": data,
        }));
    }
    let endpoint = |end: audio_graph_engine::Endpoint| {
        let node = graph
            .node(end.node)
            .ok_or("link refers to a missing node")?;
        Ok::<_, String>(json!({"node": node.uuid, "port": end.port}))
    };
    let mut links = Vec::with_capacity(graph.links.len());
    for link in &graph.links {
        links.push(json!({"from": endpoint(link.from)?, "to": endpoint(link.to)?}));
    }
    document["graph"] = json!({
        "nodes": nodes,
        "links": links,
    });
    document["slots"] = Value::Array(vec![
        json!({"name": null, "binding": null});
        crate::SUB_HOST.slot_count
    ]);
    Ok(())
}

pub fn replace_single_plugin(
    document: &mut Value,
    graph: &Graph,
    reference: Value,
) -> Result<(), String> {
    let mut plugins = graph
        .nodes
        .iter()
        .filter(|node| matches!(node.kind, NodeKind::Plugin(_)));
    let id = plugins
        .next()
        .ok_or("the diagnostic graph has no plugin")?
        .id;
    if plugins.next().is_some() {
        return Err("the diagnostic graph has more than one plugin".into());
    }
    replace_graph(document, graph, &[(id, reference)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_graph_engine::{AudioIn, AudioOut};
    use plugin_host::{Format, SubPluginMain};
    use std::sync::Arc;

    /// Editing a nested, twice-encoded document preserves its encoding and the other opaque chunk.
    #[test]
    fn editing_the_controller_preserves_component_bytes() {
        let original = r#"{"sub_block":32,"slots":[]}"#;
        let edited = r#"{"sub_block":16,"slots":[]}"#;
        let component = [0xff, 0, 1];
        let controller =
            json!({"fields": {"state": serde_json::to_string(original).unwrap()}}).to_string();
        let mut blob = (component.len() as u32).to_le_bytes().to_vec();
        blob.extend((controller.len() as u32).to_le_bytes());
        blob.extend(component);
        blob.extend(controller.bytes());
        assert_eq!(crate::read_wrapper_state(&blob).unwrap(), original);
        let result = crate::edit_wrapper_state(&blob, edited).unwrap();
        let [first, second] = crate::halves(&result).unwrap();
        assert_eq!(first, component);
        let outer: Value = serde_json::from_slice(second).unwrap();
        assert_eq!(
            outer["fields"]["state"],
            serde_json::to_string(edited).unwrap()
        );
        assert!(crate::halves(&result[..result.len() - 1]).is_err());
    }

    fn block(plugin: &mut plugin_host::Plugin, level: f32) -> Vec<f32> {
        use plugin_host::{
            AudioBuffers, AudioConfig, AuxBuses, BufferLayout, EventSink, ProcessStatus,
            SubPluginProcessor, TimeContext,
        };
        let config = AudioConfig {
            sample_rate: 48_000.0,
            max_block_size: 64,
            input_channels: 2,
            output_channels: 2,
            aux_inputs: AuxBuses::new(&[2]),
            offline: true,
            ..Default::default()
        };
        let mut processor = plugin.activate(config).unwrap();
        let mut input = vec![0.0; 256];
        input[..128].fill(level);
        let mut output = vec![0.0; 128];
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
        processor.deactivate();
        plugin.tick();
        output
    }

    /// Standalone probes must use the same hosting limits and routing policy as the wrapper.
    #[test]
    fn probe_configuration_matches_the_wrapper() {
        assert_eq!(crate::SUB_HOST, audio_graph_plugin::SUB_HOST);
    }

    /// The live demo must survive the wrapper's document validation and compile for playback.
    #[test]
    fn the_live_patch_loads_and_compiles() {
        use audio_graph_engine::{CompileEnv, compile};
        use audio_graph_plugin::Document;

        let mut state: Value = serde_json::from_str(&Document::new().encode().unwrap()).unwrap();
        replace_graph(&mut state, &crate::live_patch(), &[]).unwrap();
        let patch = Document::decode(&state.to_string()).unwrap();
        compile(
            patch.graph(),
            CompileEnv {
                slot_count: crate::SUB_HOST.slot_count,
                instances: &[],
            },
        )
        .unwrap();
    }

    /// Merely discovering more note buses must not upgrade the saved plugin payload.
    #[test]
    fn only_selected_note_inputs_change_the_payload_version() {
        use audio_graph_plugin::Document;
        use plugin_host::{IoLayout, NoteInput};
        let layout = IoLayout {
            note_inputs: [42, 74]
                .map(|id| NoteInput {
                    id: Some(id),
                    routable: true,
                    ..Default::default()
                })
                .to_vec(),
            ..Default::default()
        };
        let mut ports = audio_graph_engine::PluginPorts::from_layout(&layout, 0).unwrap();
        let mut state: Value = serde_json::from_str(&Document::new().encode().unwrap()).unwrap();
        for version in [1, 2] {
            if version == 2 {
                assert!(ports.show_note_input(1));
            }
            let mut graph = Graph::new();
            graph.add(
                NodeKind::Plugin(Plugin {
                    ports: ports.clone(),
                }),
                [0.; 2],
            );
            let reference = json!({"format":"clap", "plugin_id":"example", "path_hint":"", "display_name":"Test"});
            replace_single_plugin(&mut state, &graph, reference).unwrap();
            let written = &state["graph"]["nodes"][0];
            assert_eq!(written["data_version"], version);
            let document = Document::decode(&state.to_string()).unwrap();
            let encoded: Value = serde_json::from_str(&document.encode().unwrap()).unwrap();
            assert_eq!(encoded["graph"]["nodes"][0]["data"], written["data"]);
        }
    }

    /// The independent diagnostic writer produces a document both native wrapper formats actually execute.
    #[test]
    fn the_reference_writer_loads_and_plays_through_both_formats() {
        use plugin_test_support::{CLAP, WRAPPER, copy_as};
        let _thread = plugin_host::init_thread().unwrap();
        let child = copy_as(
            CLAP,
            format!("cli-contract-child-{}.clap", std::process::id()),
        );
        let (reference, ports) = describe(child.to_str().unwrap()).unwrap();
        for format in [Format::Clap, Format::Vst3] {
            let path = copy_as(
                WRAPPER,
                format!(
                    "cli-contract-wrapper-{}.{}",
                    std::process::id(),
                    format.extension()
                ),
            );
            let module = plugin_host::Module::open(&path).unwrap();
            let class = module
                .classes()
                .iter()
                .find(|class| !class.is_instrument)
                .unwrap();
            let mut wrapper = crate::render::create(
                &module,
                Some(&class.identity.plugin_id),
                Arc::new(crate::host::CliHost::new()),
            )
            .unwrap();
            drop(module);
            crate::render::prefer_stereo(&mut wrapper).unwrap();
            block(&mut wrapper, 0.0);
            let baseline = wrapper.save_state().unwrap();
            let mut document: Value =
                serde_json::from_str(&crate::read_wrapper_state(&baseline).unwrap()).unwrap();
            let mut graph = Graph::new();
            let input = graph.add(
                NodeKind::AudioIn(AudioIn {
                    bus: 0,
                    channels: 2,
                }),
                [0.0; 2],
            );
            let child_node = graph.add(
                NodeKind::Plugin(Plugin {
                    ports: ports.clone(),
                }),
                [1.0; 2],
            );
            let output = graph.add(
                NodeKind::AudioOut(AudioOut {
                    bus: 0,
                    channels: 2,
                }),
                [2.0; 2],
            );
            assert!(connect_at(&mut graph, input, 0, child_node, 0));
            assert!(connect_at(&mut graph, child_node, 0, output, 0));
            replace_graph(&mut document, &graph, &[(child_node, reference.clone())]).unwrap();
            let mut bound = document.clone();
            bound["slots"][0]["binding"] = json!({
                "node_id": graph.node(child_node).unwrap().uuid,
                "identity": {
                    "format": reference["format"],
                    "plugin_id": reference["plugin_id"],
                },
                "param_id": 0,
                "param_name": "Gain",
            });
            let injected = crate::inject_graph(&bound.to_string(), 1.0).unwrap();
            let injected: Value = serde_json::from_str(&injected).unwrap();
            assert_eq!(
                injected["graph"]["nodes"][1]["data"]["reference"],
                reference
            );
            bound["slots"][0]["binding"]["identity"]["plugin_id"] = "different".into();
            assert!(crate::inject_graph(&bound.to_string(), 1.0).is_err());
            let state = crate::edit_wrapper_state(&baseline, &document.to_string()).unwrap();
            wrapper.load_state(&state).unwrap();
            let output = block(&mut wrapper, 0.25);
            assert!(
                output.iter().all(|sample| (*sample - 0.25).abs() < 1e-6),
                "{format}"
            );
        }
    }
}
