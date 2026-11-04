use std::path::{Path, PathBuf};

use audio_graph_engine::*;
use serde::Deserialize;
use serde_json::{Value, json};

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../compatibility/fixtures/nodes")
}

fn fixtures(id: NodeTypeId) -> Vec<(PathBuf, NodeData)> {
    let mut paths: Vec<_> = std::fs::read_dir(fixture_root().join(id.to_string()))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "{id} has no saved fixture");
    paths
        .into_iter()
        .map(|path| {
            let saved = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            (path, saved)
        })
        .collect()
}

fn concrete_kind(node: &NodeKind) -> &'static str {
    match node {
        NodeKind::Constant(_) => "Constant",
        NodeKind::SlotIn(_) => "SlotIn",
        NodeKind::Lfo(_) => "Lfo",
        NodeKind::NoteFollow(_) => "NoteFollow",
        NodeKind::EnvelopeFollower(_) => "EnvelopeFollower",
        NodeKind::Math(_) => "Math",
        NodeKind::RangeMap(_) => "RangeMap",
        NodeKind::Switch(_) => "Switch",
        NodeKind::AudioIn(_) => "AudioIn",
        NodeKind::AudioOut(_) => "AudioOut",
        NodeKind::NoteIn => "NoteIn",
        NodeKind::DelayWrite(_) => "DelayWrite",
        NodeKind::Mix(_) => "Mix",
        NodeKind::Gate(_) => "Gate",
        NodeKind::AudioMath(_) => "AudioMath",
        NodeKind::NoteGate(_) => "NoteGate",
        NodeKind::KeySwitch(_) => "KeySwitch",
        NodeKind::KeySplit(_) => "KeySplit",
        NodeKind::KeyParam(_) => "KeyParam",
        NodeKind::NoteMute(_) => "NoteMute",
        NodeKind::NoteFilter(_) => "NoteFilter",
        NodeKind::NoteMerge(_) => "NoteMerge",
        NodeKind::MidiDelay(_) => "MidiDelay",
        NodeKind::MidiTremolo(_) => "MidiTremolo",
        NodeKind::AudioTremolo(_) => "AudioTremolo",
        NodeKind::ParamToCc(_) => "ParamToCc",
        NodeKind::CcIn(_) => "CcIn",
        NodeKind::DelayRead(_) => "DelayRead",
        NodeKind::Plugin(_) => panic!("not an engine-owned codec result"),
    }
}

/// Every archived payload restores its actual node kind, never an opaque stand-in.
#[test]
fn all_builtin_saved_versions_restore_their_concrete_kind() {
    for metadata in builtin_node_types() {
        for (path, saved) in fixtures(metadata.type_uuid) {
            assert_eq!(saved.type_uuid, metadata.type_uuid, "{}", path.display());
            assert_eq!(
                path.file_stem().unwrap().to_str().unwrap(),
                format!("v{}", saved.data_version)
            );
            let node = decode_node_data(saved.clone()).unwrap();
            assert_eq!(concrete_kind(&node), metadata.name, "{}", path.display());
            let current = encode_node_data(&node).unwrap();
            assert_eq!(current.type_uuid, metadata.type_uuid);
            assert_eq!(current.data_version, metadata.data_version);
            assert_eq!(decode_node_data(current.clone()).unwrap(), node);
            if saved.data_version == metadata.data_version {
                assert_eq!(current, saved, "{}", path.display());
            }
        }
    }
}

fn object_paths(value: &Value, path: String, paths: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            paths.push(path.clone());
            for (key, value) in object {
                let key = key.replace('~', "~0").replace('/', "~1");
                object_paths(value, format!("{path}/{key}"), paths);
            }
        }
        Value::Array(values) => {
            for (index, value) in values.iter().enumerate() {
                object_paths(value, format!("{path}/{index}"), paths);
            }
        }
        _ => {}
    }
}

/// Unknown fields are rejected even inside shared settings, enum payloads, and rows.
#[test]
fn every_nested_object_rejects_an_unrecognized_field() {
    for metadata in builtin_node_types() {
        for (_, saved) in fixtures(metadata.type_uuid) {
            let mut paths = Vec::new();
            object_paths(&saved.data, String::new(), &mut paths);
            for path in paths {
                let mut changed = saved.clone();
                changed
                    .data
                    .pointer_mut(&path)
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .insert("unrecognized_field".into(), json!(true));
                assert!(
                    matches!(
                        decode_node_data(changed),
                        Err(NodeDataError::InvalidData { .. })
                    ),
                    "{} at {path}",
                    metadata.name
                );
            }
        }
    }
}

/// Omitting a channel cannot silently change a saved CC filter to accept every channel.
#[test]
fn a_cc_channel_must_be_present_even_when_it_is_null() {
    let (_, mut saved) = fixtures(CcIn::TYPE_ID).pop().unwrap();
    saved.data["channel"] = Value::Null;
    let NodeKind::CcIn(node) = decode_node_data(saved.clone()).unwrap() else {
        panic!("the CC input must decode as its concrete node kind");
    };
    assert_eq!(node.channel, None);
    saved.data.as_object_mut().unwrap().remove("channel");
    assert!(matches!(
        decode_node_data(saved),
        Err(NodeDataError::InvalidData { .. })
    ));
}

/// A valid payload cannot make an unsupported contract version acceptable.
#[test]
fn unsupported_versions_and_unknown_types_are_rejected() {
    for metadata in builtin_node_types() {
        let (_, original) = fixtures(metadata.type_uuid).pop().unwrap();
        for version in [0, metadata.data_version + 1] {
            let mut saved = original.clone();
            saved.data_version = version;
            assert!(matches!(
                decode_node_data(saved),
                Err(NodeDataError::UnsupportedVersion { .. })
            ));
        }
        let mut saved = original.clone();
        saved.data = json!([]);
        assert!(matches!(
            decode_node_data(saved),
            Err(NodeDataError::InvalidData { .. })
        ));
        let mut saved = original;
        saved.type_uuid = NodeTypeId::from_u128(0);
        assert!(matches!(
            decode_node_data(saved),
            Err(NodeDataError::UnknownType(_))
        ));
    }
}

/// Plugin records cannot lose their native state by passing through an engine-only codec.
#[test]
fn plugin_payloads_require_the_product_codec() {
    let saved = NodeData {
        type_uuid: Plugin::TYPE_ID,
        data_version: 1,
        data: json!({}),
    };
    assert!(matches!(
        decode_node_data(saved),
        Err(NodeDataError::ProductOwned(id)) if id == Plugin::TYPE_ID
    ));
}

/// Reused row identities and counters behind live rows never reach the editable graph.
#[test]
fn row_identities_and_allocation_counters_are_validated() {
    for (id, rows, first) in [
        (Mix::TYPE_ID, "rows", "id"),
        (Switch::TYPE_ID, "cases", "id"),
        (KeySwitch::TYPE_ID, "rows", "id"),
        (KeyParam::TYPE_ID, "rows", "id"),
        (KeySplit::TYPE_ID, "bands", "id"),
        (NoteMerge::TYPE_ID, "inputs", ""),
    ] {
        let (_, original) = fixtures(id).pop().unwrap();
        let mut behind = original.clone();
        behind.data["next_row_id"] = json!(0);
        assert!(matches!(
            decode_node_data(behind),
            Err(NodeDataError::InvalidData { .. })
        ));
        let mut duplicate = original;
        if id == KeySplit::TYPE_ID {
            duplicate.data[rows][0][first] = duplicate.data["first_band"].clone();
        } else if first.is_empty() {
            duplicate.data[rows][1] = duplicate.data[rows][0].clone();
        } else {
            duplicate.data[rows][1][first] = duplicate.data[rows][0][first].clone();
        }
        assert!(matches!(
            decode_node_data(duplicate),
            Err(NodeDataError::InvalidData { .. })
        ));
    }
}

/// A non-finite setting cannot be saved as null and become unreadable on the next load.
#[test]
fn non_finite_settings_are_not_serialized() {
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let node = NodeKind::Constant(Constant { value });
        assert!(matches!(
            encode_node_data(&node),
            Err(NodeDataError::InvalidData { .. })
        ));
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct First {
    amount: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Second {
    value: f64,
}

fn first_to_second(data: Value) -> Result<Value, String> {
    let input: First = serde_json::from_value(data).map_err(|error| error.to_string())?;
    Ok(json!({"value": input.amount * 2.0}))
}

fn second_to_third(data: Value) -> Result<Value, String> {
    let input: Second = serde_json::from_value(data).map_err(|error| error.to_string())?;
    Ok(json!({"result": input.value, "enabled": true}))
}

const STEPS: [NodeMigration; 2] = [
    NodeMigration {
        from_version: 1,
        migrate: first_to_second,
    },
    NodeMigration {
        from_version: 2,
        migrate: second_to_third,
    },
];

fn example(version: u32, data: Value) -> NodeData {
    NodeData {
        type_uuid: NodeTypeId::from_u128(1),
        data_version: version,
        data,
    }
}

/// Adjacent migrations compose without needing a direct route for each pair of versions.
#[test]
fn every_supported_start_reaches_the_same_current_contract() {
    let expected = json!({"result": 0.5, "enabled": true});
    for saved in [
        example(1, json!({"amount": 0.25})),
        example(2, json!({"value": 0.5})),
        example(3, expected.clone()),
    ] {
        assert_eq!(migrate_node_data(saved, 3, &STEPS).unwrap(), expected);
    }
}

/// Missing or ambiguous migration stages are errors rather than implicit version jumps.
#[test]
fn migration_chains_cannot_skip_or_duplicate_a_stage() {
    assert!(matches!(
        migrate_node_data(example(1, json!({"amount": 0.25})), 3, &STEPS[..1]),
        Err(NodeDataError::MissingMigration {
            from_version: 2,
            ..
        })
    ));
    assert!(matches!(
        migrate_node_data(
            example(1, json!({"amount": 0.25})),
            3,
            &[STEPS[0], STEPS[0], STEPS[1]]
        ),
        Err(NodeDataError::InvalidData { .. })
    ));
}

/// A stage validates its own source version before later stages can discard unknown data.
#[test]
fn invalid_source_fields_stop_migration_before_the_next_stage() {
    fn must_not_run(_: Value) -> Result<Value, String> {
        panic!("a failed migration must stop the chain")
    }
    let steps = [
        STEPS[0],
        NodeMigration {
            from_version: 2,
            migrate: must_not_run,
        },
    ];
    let source = example(1, json!({"amount": 0.25, "unrecognized_field": true}));
    assert!(matches!(
        migrate_node_data(source, 3, &steps),
        Err(NodeDataError::InvalidData { .. })
    ));
}
