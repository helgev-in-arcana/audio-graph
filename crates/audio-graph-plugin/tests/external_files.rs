use audio_graph_engine::{Constant, DelayLineId, NodeId, NodeKind, PortKey, PortType};
use audio_graph_plugin::{Document, NodePreset};
use serde_json::Value;
use std::path::Path;

/// The standalone envelope retains execution settings and allocation history across placements.
#[test]
fn a_published_mix_preset_keeps_its_wire_contract() {
    let bytes = include_bytes!("../../../compatibility/fixtures/presets/node-v1/mix.json");
    let preset = NodePreset::from_bytes(bytes).unwrap();
    let mut doc = Document::new();
    let id = doc.insert_preset(&preset, [27., 16.]).unwrap();
    assert!(doc.graph().node(id).unwrap().always_on);
    let actual: Value = serde_json::from_str(&doc.encode_node(id).unwrap()).unwrap();
    assert_eq!(actual, serde_json::from_slice::<Value>(bytes).unwrap());
}

fn line(doc: &Document, id: NodeId) -> DelayLineId {
    match &doc.graph().node(id).unwrap().kind {
        NodeKind::DelayRead(read) => read.line,
        NodeKind::DelayWrite(write) => write.line,
        _ => panic!("expected a delay endpoint"),
    }
}

/// Every initial node preset retains its controls, execution mode and opaque state across insertions.
#[test]
fn all_node_presets_round_trip_without_placement_data() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../compatibility/fixtures/nodes");
    let dirs = std::fs::read_dir(root).unwrap();
    let mut count = 0;
    for dir in dirs {
        let bytes = std::fs::read(dir.unwrap().path().join("v1.json")).unwrap();
        let mut expected: Value = serde_json::from_slice(&bytes).unwrap();
        expected["version"] = 1.into();
        for always_on in [false, true] {
            expected["always_on"] = always_on.into();
            let input = NodePreset::from_bytes(expected.to_string().as_bytes()).unwrap();
            assert_eq!(input.always_on(), always_on);
            let mut doc = Document::new();
            let one = doc.insert_preset(&input, [1.0; 2]).unwrap();
            let two = doc.insert_preset(&input, [2.0; 2]).unwrap();
            assert_ne!(
                doc.graph().node(one).unwrap().uuid,
                doc.graph().node(two).unwrap().uuid
            );
            assert_eq!(doc.graph().node(two).unwrap().pos, [2.0; 2]);
            let exported = doc.encode_node(one).unwrap();
            let mut node: Value = serde_json::from_str(&exported).unwrap();
            if matches!(
                input.kind(),
                NodeKind::DelayRead(_) | NodeKind::DelayWrite(_)
            ) {
                assert_ne!(line(&doc, one), line(&doc, two));
                assert_ne!(node["data"]["line"], expected["data"]["line"]);
                node["data"]["line"] = expected["data"]["line"].clone();
            }
            assert_eq!(node, expected);
            let encoded = doc.encode().unwrap();
            let restored = Document::from_bytes(encoded.as_bytes()).unwrap();
            assert_eq!(restored.encode().unwrap(), encoded);
            assert_eq!(restored.encode_node(one).unwrap(), exported);
        }
        count += 1;
    }
    assert_eq!(count, 29);
}

/// A partial paste rewrites only internal edges and gives all taps one shared, independent line.
#[test]
fn paste_preserves_multitap_groups_without_connecting_to_the_source() {
    let mut source = Document::new();
    let (write, read, tap, driver) = source
        .edit_graph(|g| {
            let (write, read) = g.add_delay(PortType::Param, [0.0; 2]);
            let tap = g.add(g.node(read).unwrap().kind.clone(), [1.0; 2]);
            let driver = g.add(NodeKind::Constant(Constant { value: 0.75 }), [2.0; 2]);
            assert!(g.connect(driver, PortKey::Fixed(0), write, PortKey::Fixed(0)));
            let outside = g.add(NodeKind::Constant(Constant { value: 0.5 }), [3.0; 2]);
            assert!(g.connect(outside, PortKey::Fixed(0), read, PortKey::Fixed(0)));
            (write, read, tap, driver)
        })
        .unwrap();
    let mut target = source.clone();
    let before = target.graph().links.len();
    let selected = [tap, read, write, driver];
    let first = target.insert_group(&source, &selected, [2.0; 2]).unwrap();
    let second = target.insert_group(&source, &selected, [4.0; 2]).unwrap();
    assert_ne!(line(&target, first[0]), line(&target, second[0]));
    for pasted in [first, second] {
        let l = line(&target, pasted[0]);
        assert_ne!(l, line(&source, read));
        assert_eq!(l, line(&target, pasted[1]));
        assert_eq!(l, line(&target, pasted[2]));
        assert_eq!(
            target
                .graph()
                .source_of(pasted[2], PortKey::Fixed(0))
                .unwrap()
                .node,
            pasted[3]
        );
        assert_eq!(target.graph().source_of(pasted[1], PortKey::Fixed(0)), None);
    }
    let single = NodePreset::from_bytes(source.encode_node(read).unwrap().as_bytes()).unwrap();
    let orphan = target.insert_preset(&single, [0.0; 2]).unwrap();
    assert_ne!(line(&target, orphan), line(&target, write));
    assert_eq!(target.graph().links.len(), before + 2);
    let encoded = target.encode().unwrap();
    assert!(
        target
            .insert_group(&source, &[write, write], [0.0; 2])
            .is_err()
    );
    assert!(
        target
            .insert_group(&source, &[write, u32::MAX], [0.0; 2])
            .is_err()
    );
    assert_eq!(target.encode().unwrap(), encoded);
}

/// A missing child's identity and chunk travel with it, while host assignments stay in the source.
#[test]
fn exporting_a_missing_child_keeps_its_payload_but_leaves_its_bindings() {
    let source = Document::from_bytes(include_bytes!(
        "../../../compatibility/fixtures/projects/document-v2/missing-child.json"
    ))
    .unwrap();
    let binding = source.slots()[0].binding.as_ref().unwrap();
    let child = source.graph().node_by_uuid(binding.node_id).unwrap();
    let exported = source.encode_node(child.id).unwrap();
    let mut target = Document::new();
    let id = target
        .insert_preset(
            &NodePreset::from_bytes(exported.as_bytes()).unwrap(),
            [0.0; 2],
        )
        .unwrap();
    assert_ne!(target.graph().node(id).unwrap().uuid, child.uuid);
    assert_eq!(target.encode_node(id).unwrap(), exported);
    assert!(target.slots().iter().all(|s| s.binding.is_none()));
}

/// Pasting a read back into its source document cannot tap the source writer without user action.
#[test]
fn an_independently_inserted_read_is_silent_next_to_its_original() {
    use audio_graph_engine::{BlockContext, CompileEnv, Engine, ProgramPublisher, compile};
    let mut doc = Document::from_bytes(include_bytes!(
        "../../../compatibility/fixtures/projects/document-v2/missing-child.json"
    ))
    .unwrap();
    let read = doc
        .edit_graph(|g| {
            let (write, read) = g.add_delay(PortType::Param, [0.0; 2]);
            let driver = g.add(NodeKind::Constant(Constant { value: 0.75 }), [2.0; 2]);
            assert!(g.connect(driver, PortKey::Fixed(0), write, PortKey::Fixed(0)));
            read
        })
        .unwrap();
    let preset = NodePreset::from_bytes(doc.encode_node(read).unwrap().as_bytes()).unwrap();
    let copy = doc.insert_preset(&preset, [1.0; 2]).unwrap();
    let sink = doc
        .graph()
        .node_by_uuid(doc.slots()[0].binding.as_ref().unwrap().node_id)
        .unwrap()
        .id;
    doc.edit_graph(|g| {
        for (selector, node) in [read, copy].into_iter().enumerate() {
            let NodeKind::Plugin(plugin) = &g.node(sink).unwrap().kind else {
                unreachable!()
            };
            let port = PortKey::row(plugin.ports.params[selector].row_id, 1);
            assert!(g.connect(node, PortKey::Fixed(0), sink, port));
        }
    })
    .unwrap();
    let program = compile(
        doc.graph(),
        CompileEnv {
            slot_count: 0,
            instances: &[(sink, 0)],
        },
    )
    .unwrap();
    let mut engine = Engine::new();
    let publisher = ProgramPublisher::default();
    publisher.publish(program, 48_000.0);
    assert!(engine.adopt(&publisher));
    let ctx = BlockContext {
        sample_rate: 48_000.0,
        tempo_bpm: 120.0,
        frames: 32,
        offset: 0,
        block: 32,
        row: 0,
    };
    let mut levels = [0.0; 2];
    for _ in 0..400 {
        engine.run(&ctx, &mut levels);
    }
    assert_eq!(levels, [0.75, 0.0]);
}
