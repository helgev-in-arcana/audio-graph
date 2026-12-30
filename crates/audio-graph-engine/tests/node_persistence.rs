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

fn beta_payload(id: NodeTypeId) -> NodeData {
    fixtures(id)
        .into_iter()
        .find(|(_, node)| node.data_version == 1)
        .unwrap()
        .1
}

/// Patch data cannot redirect an unrepresentable bus or slot by truncating its index.
#[test]
fn io_operands_have_architecture_independent_bounds() {
    for (id, field) in [
        (AudioIn::TYPE_ID, "bus"),
        (AudioOut::TYPE_ID, "bus"),
        (SlotIn::TYPE_ID, "slot"),
    ] {
        let mut record = beta_payload(id);
        record.data[field] = json!(u16::MAX);
        assert!(decode_node_data(record.clone()).is_ok());
        record.data[field] = json!(u32::from(u16::MAX) + 1);
        assert!(matches!(
            decode_node_data(record),
            Err(NodeDataError::InvalidData { .. })
        ));
    }
    let mut graph = Graph::new();
    let slot = graph.add(
        NodeKind::SlotIn(SlotIn {
            slot: usize::from(u16::MAX) + 1,
        }),
        [0.0; 2],
    );
    graph.node_mut(slot).unwrap().always_on = true;
    assert!(matches!(
        compile(
            &graph,
            CompileEnv {
                slot_count: usize::from(u16::MAX) + 2,
                instances: &[]
            }
        ),
        Err(CompileError::BadSlot { .. })
    ));
}

/// Individual audio sockets fit a signal bus, and delay lines only accept supported signal types.
#[test]
fn audio_node_payloads_reject_invalid_widths_and_delay_types() {
    for id in [
        AudioIn::TYPE_ID,
        AudioOut::TYPE_ID,
        Mix::TYPE_ID,
        Gate::TYPE_ID,
        AudioMath::TYPE_ID,
        AudioTremolo::TYPE_ID,
    ] {
        for channels in [0, 1, 2, 3] {
            let mut record = beta_payload(id);
            record.data["channels"] = json!(channels);
            assert_eq!(
                decode_node_data(record).is_ok(),
                (1..=2).contains(&channels),
                "{id}: {channels}"
            );
        }
    }
    for id in [DelayRead::TYPE_ID, DelayWrite::TYPE_ID] {
        for (ty, valid) in [
            (json!("Note"), false),
            (json!("Param"), true),
            (json!({"Audio":{"channels": 0}}), false),
            (json!({"Audio":{"channels": 1}}), true),
            (json!({"Audio":{"channels": 2}}), true),
            (json!({"Audio":{"channels": 3}}), false),
        ] {
            let mut record = beta_payload(id);
            record.data["ty"] = ty;
            assert_eq!(decode_node_data(record).is_ok(), valid);
        }
    }
}

/// A saved MIDI selector cannot alias a different controller or a key outside the keyboard.
#[test]
fn midi_selectors_accept_the_last_valid_value_and_reject_the_next() {
    for (id, path, max) in [
        (CcIn::TYPE_ID, "/channel", 15),
        (CcIn::TYPE_ID, "/cc", 127),
        (ParamToCc::TYPE_ID, "/channel", 15),
        (ParamToCc::TYPE_ID, "/cc", 127),
        (KeySplit::TYPE_ID, "/bands/0/high", 126),
        (KeySwitch::TYPE_ID, "/rows/0/key", 127),
        (KeyParam::TYPE_ID, "/rows/0/key", 127),
        (NoteMute::TYPE_ID, "/keys/0", 127),
        (NoteFilter::TYPE_ID, "/channels/0", 15),
        (NoteFilter::TYPE_ID, "/controllers/0", 127),
        (AudioTremolo::TYPE_ID, "/keys/rows/0/key", 127),
        (MidiTremolo::TYPE_ID, "/keys/stop_key", 127),
    ] {
        for value in [max, max + 1] {
            let mut record = beta_payload(id);
            *record.data.pointer_mut(path).unwrap() = json!(value);
            assert_eq!(
                decode_node_data(record).is_ok(),
                value == max,
                "{id}: {path}"
            );
        }
    }
}

fn resize_saved_rows(record: &mut NodeData, field: &str, count: usize) {
    let has_row_ids = record.data.get("next_row_id").is_some();
    let rows = record
        .data
        .pointer_mut(field)
        .unwrap()
        .as_array_mut()
        .unwrap();
    let template = rows[0].clone();
    *rows = (1..=count)
        .map(|row_id| {
            let mut row = template.clone();
            if row.is_number() {
                row = json!(row_id);
            } else if has_row_ids {
                row["id"] = json!(row_id);
                if field == "/bands" {
                    row["high"] = json!(127usize.saturating_sub(row_id));
                }
            }
            row
        })
        .collect();
    if has_row_ids {
        record.data["next_row_id"] = json!(count + 1);
    }
}

/// Every archived boundary example must keep loading, even when the current reader accepts more.
#[test]
fn published_node_boundaries_remain_readable() {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Field<T> {
        uuid: NodeTypeId,
        path: String,
        accepted: Vec<T>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Boundaries {
        data_version: u32,
        row_counts: Vec<Field<usize>>,
        field_values: Vec<Field<Value>>,
    }
    let cases: Boundaries = serde_json::from_str(include_str!(
        "../../../compatibility/fixtures/boundaries/nodes-v1.json"
    ))
    .unwrap();
    let original = |id: NodeTypeId| {
        let path = fixture_root()
            .join(id.to_string())
            .join(format!("v{}.json", cases.data_version));
        let record: NodeData = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            (record.type_uuid, record.data_version),
            (id, cases.data_version)
        );
        record
    };
    let check = |record: NodeData, field: &str| {
        let node = decode_node_data(record.clone())
            .unwrap_or_else(|error| panic!("{} {field}: {error}", record.type_uuid));
        let current = encode_node_data(&node).unwrap();
        if current.data_version == record.data_version {
            assert_eq!(current, record, "{field}");
        }
    };
    for case in cases.row_counts {
        for count in case.accepted {
            let mut record = original(case.uuid);
            resize_saved_rows(&mut record, &case.path, count);
            assert_eq!(
                record
                    .data
                    .pointer(&case.path)
                    .unwrap()
                    .as_array()
                    .unwrap()
                    .len(),
                count
            );
            check(record, &case.path);
        }
    }
    for case in cases.field_values {
        for value in case.accepted {
            let mut record = original(case.uuid);
            if case.path == "/max_time" {
                record.data["time"] = value.clone();
            }
            *record.data.pointer_mut(&case.path).unwrap() = value;
            check(record, &case.path);
        }
    }
}

/// The row ranges the editor offers are exactly those a project can open.
#[test]
fn saved_rows_match_the_editor() {
    for (id, field, min, max) in [
        (Mix::TYPE_ID, "/rows", 1, 8),
        (Switch::TYPE_ID, "/cases", 0, 7),
        (KeyParam::TYPE_ID, "/rows", 1, 8),
        (KeySwitch::TYPE_ID, "/rows", 1, 8),
        (KeySplit::TYPE_ID, "/bands", 0, 7),
        (NoteMerge::TYPE_ID, "/inputs", 2, 8),
        (MidiTremolo::TYPE_ID, "/keys/rows", 1, 8),
        (AudioTremolo::TYPE_ID, "/keys/rows", 1, 8),
        (NoteMute::TYPE_ID, "/keys", 0, 8),
        (NoteFilter::TYPE_ID, "/channels", 0, 8),
        (NoteFilter::TYPE_ID, "/controllers", 0, 8),
    ] {
        for count in [0, 1, min, max, max + 1, 128, 254, 255] {
            let mut record = beta_payload(id);
            resize_saved_rows(&mut record, field, count);
            assert_eq!(
                decode_node_data(record).is_ok(),
                (min..=max).contains(&count),
                "{id}: {count}"
            );
        }
    }
}

/// A queued row addition cannot exceed the limit even if the button was still visible.
#[test]
fn row_additions_stop_at_the_persistent_limit() {
    for (id, field, inputs, max) in [
        (Mix::TYPE_ID, "/rows", true, 8),
        (Switch::TYPE_ID, "/cases", true, 7),
        (KeyParam::TYPE_ID, "/rows", true, 8),
        (KeySwitch::TYPE_ID, "/rows", false, 8),
        (KeySplit::TYPE_ID, "/bands", false, 7),
        (NoteMerge::TYPE_ID, "/inputs", true, 8),
    ] {
        let mut saved = beta_payload(id);
        resize_saved_rows(&mut saved, field, max - 1);
        let mut node = decode_node_data(saved).unwrap();
        for _ in 0..2 {
            if inputs {
                node.add_input();
            } else {
                node.add_output();
            }
            let saved = encode_node_data(&node).unwrap();
            assert_eq!(
                saved.data.pointer(field).unwrap().as_array().unwrap().len(),
                max
            );
            assert_eq!(decode_node_data(saved).unwrap(), node);
        }
        #[cfg(feature = "ui")]
        assert!(node.add_input_label().is_none() && node.add_output_label().is_none());
    }
}

/// A repair is a proposal that changes only invalid values and yields a valid, saveable node.
#[test]
fn repairs_bound_known_settings_without_changing_other_fields() {
    for (id, path, invalid, fixed) in [
        (Mix::TYPE_ID, "/rows/0/gain", 80.0, 20.0),
        (Mix::TYPE_ID, "/rows/0/gain", -1000.0, -100.0),
        (Constant::TYPE_ID, "/value", -0.1, 0.0),
        (Constant::TYPE_ID, "/value", 1.1, 1.0),
        (EnvelopeFollower::TYPE_ID, "/attack", 1.1, 1.0),
        (EnvelopeFollower::TYPE_ID, "/release", 4.1, 4.0),
        (Gate::TYPE_ID, "/fade_out_ms", -0.1, 0.0),
        (AudioTremolo::TYPE_ID, "/fade_in_ms", 1500.0, 1000.0),
        (Lfo::TYPE_ID, "/phase", -0.1, 0.0),
        (Lfo::TYPE_ID, "/depth", 1.1, 1.0),
        (Lfo::TYPE_ID, "/offset", -1.1, -1.0),
        (DelayRead::TYPE_ID, "/max_time", 15.0, 2.0),
        (DelayRead::TYPE_ID, "/time", 15.0, 2.0),
        (MidiDelay::TYPE_ID, "/seconds", -1.0, 0.0),
        (MidiDelay::TYPE_ID, "/seconds", 90.0, 60.0),
    ] {
        let mut record = beta_payload(id);
        *record.data.pointer_mut(path).unwrap() = json!(invalid);
        assert!(decode_node_data(record.clone()).is_err());
        let change = repair_node_settings(&record).unwrap();
        assert_eq!(record.data.pointer(path), Some(&json!(invalid)));
        *record.data.pointer_mut(path).unwrap() = json!(fixed);
        assert_eq!(change, record);
        assert!(repair_node_settings(&change).is_none());
        assert_eq!(
            encode_node_data(&decode_node_data(change).unwrap()).unwrap(),
            record
        );
    }
}

/// A boundary change cannot silently reorder bands, rewrite beat units, or choose a host-dependent minimum.
#[test]
fn repairs_do_not_guess_missing_semantics() {
    for (id, path, invalid) in [
        (DelayRead::TYPE_ID, "/time", json!(0.0)),
        (DelayRead::TYPE_ID, "/time", json!(-1.0)),
        (
            MidiTremolo::TYPE_ID,
            "/keys/share",
            json!({"first":0,"second":0}),
        ),
        (AudioTremolo::TYPE_ID, "/keys/share/first", json!(17)),
        (AudioTremolo::TYPE_ID, "/keys/rows/0/step/den", json!(3)),
        (Lfo::TYPE_ID, "/rate/Beats/num", json!(0)),
        (MidiDelay::TYPE_ID, "/beats/num", json!(65)),
        (MidiDelay::TYPE_ID, "/beats/den", json!(0)),
        (KeySplit::TYPE_ID, "/bands/1/high", json!(64)),
        (KeySplit::TYPE_ID, "/bands/1/high", json!(80)),
    ] {
        let mut record = beta_payload(id);
        *record.data.pointer_mut(path).unwrap() = invalid;
        assert!(decode_node_data(record.clone()).is_err(), "{id} {path}");
        assert!(repair_node_settings(&record).is_none());
    }
    for version in [0, 2] {
        let mut record = beta_payload(Mix::TYPE_ID);
        record.data_version = version;
        record.data["rows"][0]["gain"] = json!(80.0);
        assert!(repair_node_settings(&record).is_none());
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
