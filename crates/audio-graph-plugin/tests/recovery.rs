mod harness;

use audio_graph_engine::{Mix, NodeKind, NoteMerge, PortKey};
use audio_graph_plugin::{
    Document, FailureStage,
    NodeDecision::{Keep, Remove, Repair, Reset},
    NodePreset, Recovery, Wrapper, WrapperKind, write_new_file,
};
use harness::{Block, Daw, LIVE, fx_layout};
use serde_json::{Value, json};

fn mix_project() -> Value {
    let mut d = Document::new();
    d.edit_graph(|g| {
        let mix = g.add(NodeKind::Mix(Mix::new(2, [0., -6.])), [284., 148.]);
        assert!(g.connect(
            0,
            PortKey::Fixed(0),
            mix,
            g.node(mix).unwrap().kind.input_ports()[0].key
        ));
        assert!(g.connect(mix, PortKey::Fixed(0), 1, PortKey::Fixed(0)));
    })
    .unwrap();
    serde_json::from_str(&d.encode().unwrap()).unwrap()
}
fn broken() -> String {
    let mut data = mix_project();
    data["graph"]["nodes"][2]["data"]["rows"][0]["gain"] = json!(80.0);
    serde_json::to_string_pretty(&data).unwrap()
}

fn failure(raw: &str) -> Box<Recovery> {
    Document::from_bytes(raw.as_bytes())
        .err()
        .expect("broken data")
}

/// Invalid placement metadata cannot hide a duplicate identity or redirect a surviving wire.
#[test]
fn malformed_positions_do_not_hide_duplicate_ids() {
    let mut input = mix_project();
    input["graph"]["nodes"][2]["pos"] = Value::Null;
    input["graph"]["nodes"][2]["id"] = input["graph"]["nodes"][1]["id"].clone();
    let report = failure(&input.to_string());
    assert!(report.blocked().unwrap().contains("Ambiguous"));
    assert!(report.preview(&[Keep, Keep, Remove], false).is_err());
}

/// A repeated ID key can hide a wire's owner even when one of its values is unreadable.
#[test]
fn multiple_identity_keys_block_recovery_but_keep_every_record() {
    let input = mix_project();
    let original = input["graph"]["nodes"][0].to_string();
    let id = &input["graph"]["nodes"][0]["id"];
    for first in [id.clone(), json!("broken"), Value::Null] {
        let mut extra = original.clone();
        extra.insert_str(1, &format!(r#""\u0069d":{first},"#));
        let raw = input
            .to_string()
            .replacen(&original, &format!("{extra},{original}"), 1);
        let report = failure(&raw);
        assert!(report.blocked().unwrap().contains("Ambiguous"));
        assert_eq!(report.record(0).unwrap(), extra.as_bytes());
        assert_eq!(report.record(1).unwrap(), original.as_bytes());
        assert_eq!(report.nodes().len(), 4);
        assert!(report.preview(&[Remove, Keep, Keep, Keep], false).is_err());
    }
}

/// A lone unreadable ID only prevents recovery when a reference would lose its target.
#[test]
fn a_missing_or_invalid_id_can_be_removed_if_unreferenced() {
    let mut input = mix_project();
    for invalid in [Some(json!("broken")), None] {
        let object = input["graph"]["nodes"][2].as_object_mut().unwrap();
        object.remove("id");
        if let Some(value) = invalid {
            object.insert("id".into(), value);
        }
        assert!(failure(&input.to_string()).blocked().is_some());
        let mut unreferenced = input.clone();
        unreferenced["graph"]["links"] = json!([]);
        let report = failure(&unreferenced.to_string());
        assert!(report.blocked().is_none());
        let preview = report.preview(&[Keep, Keep, Remove], false).unwrap();
        assert_eq!(preview.graph().nodes.len(), 2);
    }
}

/// Shared settings cannot hide identifiable records or authorize a local repair.
#[test]
fn duplicate_settings_leave_node_diagnostics_and_verbatim_backups() {
    let raw = broken().replacen(r#""settings": {"#, r#""settings": {"sub_block":32,"#, 1);
    let report = failure(&raw);
    assert!(
        report
            .blocked()
            .unwrap()
            .contains("duplicate key sub_block")
    );
    assert_eq!(report.original(), raw.as_bytes());
    assert_eq!(report.nodes().len(), 3);
    assert!(report.nodes()[0].error.is_none());
    assert!(report.nodes()[2].can_repair());
    for i in 0..3 {
        let record = std::str::from_utf8(report.record(i).unwrap()).unwrap();
        assert!(record.contains('\n') && raw.contains(record));
    }
    assert!(report.preview(&[Keep, Keep, Repair], false).is_err());
}

/// Only a unique, recognized document schema and node array allow per-node diagnosis.
#[test]
fn an_uncertain_envelope_keeps_only_the_original() {
    let valid = mix_project().to_string();
    for raw in [
        valid.replace(r#""version":2"#, r#""version":999"#),
        valid.replace(r#""version":2"#, r#""version":2,"version":2"#),
        valid.replace(r#""graph":{"#, r#""graph":{},"graph":{"#),
        valid.replace(r#""nodes":["#, r#""nodes":[],"nodes":["#),
    ] {
        let report = failure(&raw);
        assert!(report.blocked().is_some());
        assert!(report.nodes().is_empty());
        assert_eq!(report.original(), raw.as_bytes());
    }
}

/// Reserved serde_json keys must never inject settings in either file format or a recovery.
#[test]
fn raw_value_marker_is_refused_before_any_settings_are_decoded() {
    let document = Document::new();
    let graph = document.encode().unwrap();
    let preset = document.encode_node(0).unwrap();
    for key in [
        "$serde_json::private::RawValue",
        r"\u0024serde_json::private::RawValue",
    ] {
        let inject = |s: &str| {
            let data = r#"{"bus":0,"channels":2}"#;
            let payload = format!(r#"{{"{key}":{}}}"#, json!(data));
            let raw = s.replacen(data, &payload, 1);
            assert_ne!(s, raw);
            raw
        };
        let raw = inject(&graph);
        assert!(Document::decode(&raw).is_err_and(|error| error.contains("reserved key")));
        let report = failure(&raw);
        assert_eq!(report.nodes()[0].stage, Some(FailureStage::Record));
        assert!(report.preview(&[Keep, Keep], false).is_err());
        assert!(report.preview(&[Reset, Keep], false).is_err());
        assert!(report.preview(&[Remove, Keep], false).is_ok());
        assert_eq!(report.original(), raw.as_bytes());
        let raw = inject(&preset);
        let report = NodePreset::from_bytes(raw.as_bytes()).unwrap_err();
        assert!(report.reason().contains("reserved key"));
        assert_eq!(report.nodes()[0].stage, Some(FailureStage::Record));
        assert!(report.repair_preset(Repair).is_err());
        assert!(report.repair_preset(Reset).is_err());
        assert_eq!(report.original(), raw.as_bytes());
    }
}

/// A document-level fault prevents approval of an otherwise valid local correction.
#[test]
fn bad_execution_settings_block_partial_recovery() {
    let mut input: Value = serde_json::from_str(&broken()).unwrap();
    input["settings"]["sub_block"] = json!(0);
    let report = failure(&input.to_string());
    assert!(report.blocked().unwrap().contains("settings"));
    assert!(report.nodes()[2].can_repair());
    assert!(report.preview(&[Keep, Keep, Repair], false).is_err());
}

fn child_project() -> Value {
    serde_json::from_str(include_str!(
        "../../../compatibility/fixtures/projects/document-v2/missing-child.json"
    ))
    .unwrap()
}

fn child_with_note_input() -> Value {
    let mut input = child_project();
    let child = &mut input["graph"]["nodes"][2];
    child["data_version"] = json!(2);
    let ports = &mut child["data"]["ports"];
    ports["next_row_id"] = json!(7);
    ports["note_inputs"] = json!([{"id":6, "bus":1, "native_id":74, "available":false}]);
    input
}

/// A malformed child chunk can be dropped without losing valid wiring, slot assignments or dormant inputs.
#[test]
fn corrupt_base64_has_a_scoped_repair() {
    for mut input in [child_project(), child_with_note_input()] {
        input["graph"]["nodes"][2]["data"]["state"] = json!("not base64!");
        let report = failure(&input.to_string());
        assert_eq!(report.nodes()[2].stage, Some(FailureStage::Settings));
        assert!(report.impact(2, Repair)[0].contains("child state"));
        let restored = report.preview(&[Keep, Keep, Repair], false).unwrap();
        let value: Value = serde_json::from_str(&restored.encode().unwrap()).unwrap();
        input["graph"]["nodes"][2]["data"]["state"] = Value::Null;
        assert_eq!(value["slots"], input["slots"]);
        assert_eq!(value["graph"]["links"], input["graph"]["links"]);
        let child = &value["graph"]["nodes"][2];
        assert_eq!(
            child["data_version"],
            input["graph"]["nodes"][2]["data_version"]
        );
        assert_eq!(child["data"], input["graph"]["nodes"][2]["data"]);
    }
}

/// Mismatched versions cannot conceal a new socket or authorize dropping the vendor chunk.
#[test]
fn plugin_versions_require_their_own_note_input_shape() {
    for (mut input, version) in [
        (child_with_note_input(), 1),
        (child_project(), 2),
        (child_with_note_input(), 3),
    ] {
        input["graph"]["nodes"][2]["data_version"] = json!(version);
        let raw = input.to_string();
        let report = failure(&raw);
        assert_eq!(report.original(), raw.as_bytes());
        assert!(!report.nodes()[2].can_repair());
        assert!(!report.nodes()[2].can_reset());
    }
    for (version, rows) in [
        (1, json!([])),
        (2, json!([])),
        (2, json!([[6, 1, 74, false]])),
    ] {
        let mut input = child_with_note_input();
        let child = &mut input["graph"]["nodes"][2];
        child["data_version"] = json!(version);
        child["data"]["ports"]["note_inputs"] = rows;
        assert!(Document::decode(&input.to_string()).is_err());
    }
}

/// A preset retains dormant note rows, and removing the last row restores the v1 wire format.
#[test]
fn only_explicit_additional_note_rows_require_plugin_v2() {
    let mut doc = Document::decode(&child_with_note_input().to_string()).unwrap();
    let preset = doc.encode_node(2).unwrap();
    let file: Value = serde_json::from_str(&preset).unwrap();
    assert_eq!(file["version"], 1);
    assert_eq!(file["data_version"], 2);
    let restored = NodePreset::from_bytes(preset.as_bytes()).unwrap();
    assert_eq!(restored.kind(), &doc.graph().node(2).unwrap().kind);
    doc.edit_graph(|g| {
        let NodeKind::Plugin(plugin) = &mut g.node_mut(2).unwrap().kind else {
            panic!()
        };
        plugin.ports.note_inputs.clear();
    })
    .unwrap();
    let saved: Value = serde_json::from_str(&doc.encode().unwrap()).unwrap();
    let child = &saved["graph"]["nodes"][2];
    assert_eq!(child["data_version"], 1);
    assert!(child["data"]["ports"].get("note_inputs").is_none());
}

fn activate(wrapper: &mut Wrapper, raw: &str) {
    wrapper.wrapper_params().state.replace(raw.to_owned());
    wrapper
        .activate(WrapperKind::Effect, &fx_layout(), &LIVE)
        .unwrap();
}

/// Retained saves are exact, silent and unaffected by previews, then only the approved gain changes.
#[test]
fn selecting_a_repair_preserves_the_rest_of_the_document() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    let raw = broken();
    activate(&mut wrapper, &raw);
    let (epoch, r) = wrapper.shared().recovery().unwrap();
    assert_eq!(r.nodes().len(), 3);
    assert_eq!(r.nodes()[2].stage, Some(FailureStage::Settings));
    assert_eq!(r.nodes()[2].position, Some([284., 148.]));
    let before = r.record(2).unwrap();
    assert!(raw.contains(std::str::from_utf8(before).unwrap()));
    assert!(before.contains(&b'\n'));
    assert!(r.impact(2, Repair)[0].contains("rows[0].gain"));
    assert!(r.preview(&[Keep, Keep, Keep], false).is_err());
    assert!(r.preview(&[Remove, Keep, Repair], false).is_err());
    let choices = [Keep, Keep, Repair];
    let fixed = r.preview(&choices, false).unwrap();
    let mut expected: Value = serde_json::from_str(&raw).unwrap();
    expected["graph"]["nodes"][2]["data"]["rows"][0]["gain"] = json!(20.0);
    assert_eq!(
        serde_json::from_str::<Value>(&fixed.encode().unwrap()).unwrap(),
        expected
    );
    for _ in 0..2 {
        wrapper.store_state();
        assert_eq!(wrapper.wrapper_params().state.current(), raw);
        let mut block = Block::silent(64);
        block.fill(1.).process(&mut wrapper, &mut Daw::playing());
        assert_eq!(block.peak(), 0.);
    }
    wrapper
        .shared()
        .apply_recovery(epoch, &choices, false)
        .unwrap();
    assert!(wrapper.shared().recovery().is_none());
    assert!(
        wrapper
            .shared()
            .apply_recovery(epoch, &choices, false)
            .is_err()
    );
    wrapper.store_state();
    let saved = wrapper.wrapper_params().state.current();
    assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), expected);
    activate(&mut wrapper, &saved);
    assert!(wrapper.shared().restore_error().is_none());
    let mut block = Block::silent(64);
    block.fill(0.05).process(&mut wrapper, &mut Daw::playing());
    assert!(block.peak() > 0.45);
}

/// A new delivery invalidates a pending decision even before activation, including identical bytes.
#[test]
fn stale_decisions_do_not_clobber_the_next_preset() {
    let _thread = plugin_host::init_thread().unwrap();
    let mut wrapper = Wrapper::default();
    let raw = broken();
    for incoming in [raw.clone(), Document::new().encode().unwrap()] {
        activate(&mut wrapper, &raw);
        let (epoch, _) = wrapper.shared().recovery().unwrap();
        wrapper.wrapper_params().state.replace(incoming.clone());
        assert!(
            wrapper
                .shared()
                .apply_recovery(epoch, &[Keep, Keep, Repair], false)
                .is_err()
        );
        assert!(wrapper.shared().start_new_graph().is_err());
        wrapper.store_state();
        assert_eq!(wrapper.wrapper_params().state.current(), incoming);
    }
}

/// A reset cannot accidentally reconnect a wire to a recycled row, but a fixed output survives.
#[test]
fn resets_disconnect_dynamic_ports_and_show_the_loss() {
    let r = failure(&broken());
    assert!(r.impact(2, Reset).iter().any(|s| s.contains("Disconnect")));
    let reset = r.preview(&[Keep, Keep, Reset], false).unwrap();
    assert_eq!(reset.graph().links.len(), 1);
    assert_eq!(reset.graph().links[0].from.node, 2);
    assert_eq!(Some(reset.graph().nodes[2].uuid), r.nodes()[2].id);
    let removed = r.preview(&[Keep, Keep, Remove], false).unwrap();
    assert_eq!(removed.graph().nodes.len(), 2);
    assert!(removed.graph().links.is_empty());
}

/// Reset discloses every saved row and its settings even when no wire refers to it.
#[test]
fn reset_shows_unwired_rows_and_the_defaults_that_replace_them() {
    let mut input = mix_project();
    input["graph"]["links"] = json!([]);
    input["graph"]["nodes"][2]["data"] = json!({
        "channels": 2,
        "rows": [
            {"id": 0, "gain": 80.0},
            {"id": 1, "gain": 1.0},
            {"id": 7, "gain": 2.0},
            {"id": 9, "gain": 3.0}
        ],
        "next_row_id": 10
    });
    let report = failure(&input.to_string());
    let changes = report.impact(2, Reset).join("\n");
    assert!(changes.contains("4 saved rows → 2 default rows"));
    for (index, id, gain) in [(1, 0, 80), (2, 1, 1), (3, 7, 2), (4, 9, 3)] {
        assert!(changes.contains(&format!("Discard row {index} (row ID {id}) · gain {gain}")));
    }
    assert!(changes.contains("Create row 1 (row ID 0) · gain 0"));
    assert!(changes.contains("Create row 2 (row ID 1) · gain 0"));
    assert!(!changes.contains("Disconnect"));
    assert!(!report.impact(2, Repair).join("\n").contains("Discard"));
    let preview = report.preview(&[Keep, Keep, Reset], false).unwrap();
    assert_eq!(
        preview.graph().nodes[2].kind,
        NodeKind::Mix(Mix::new(2, [0., 0.]))
    );
}

/// Row IDs stored directly as input numbers survive in the loss summary.
#[test]
fn reset_identifies_note_merge_inputs_by_their_saved_ids() {
    let mut node = json!({
        "version": 1,
        "always_on": false,
        "type_uuid": NoteMerge::TYPE_ID,
        "data_version": NoteMerge::DATA_VERSION,
        "data": NoteMerge::new(3)
    });
    node["data"]["inputs"][2] = json!(42);
    let report = NodePreset::from_bytes(node.to_string().as_bytes()).unwrap_err();
    let changes = report.impact(0, Reset).join("\n");
    assert!(changes.contains("3 saved rows → 2 default rows"));
    assert!(changes.contains("Discard row 3 (row ID 42)"));
    assert_eq!(
        report.repair_preset(Reset).unwrap().kind(),
        &NodeKind::NoteMerge(NoteMerge::new(2))
    );
}

/// An ambiguous record is isolated without silently choosing one of its duplicate keys.
#[test]
fn multiple_local_failures_keep_their_exact_ranges() {
    let mut data = mix_project();
    data["graph"]["nodes"][0]["data_version"] = json!(999);
    data["graph"]["nodes"][1]["type_uuid"] = json!("wrong");
    let raw = data
        .to_string()
        .replacen("\"gain\":-6.0", "\"gain\":-6.0, \"gain\":-3.0", 1);
    let r = failure(&raw);
    assert_eq!(r.nodes().len(), 3);
    assert_eq!(r.nodes()[0].stage, Some(FailureStage::Version));
    assert_eq!(r.nodes()[1].stage, Some(FailureStage::Record));
    assert!(r.nodes()[2].error.as_ref().unwrap().contains("duplicate"));
    assert!(!r.nodes()[2].can_repair());
    assert!(
        std::str::from_utf8(r.record(2).unwrap())
            .unwrap()
            .contains("-6.0, \"gain\":-3.0")
    );
    assert!(r.preview(&[Keep, Remove, Remove], false).is_err());
    assert!(r.preview(&[Reset, Remove, Remove], false).is_ok());
    assert_eq!(r.original(), raw.as_bytes());
}

/// Removing an unknown node also removes its owned slot assignments, after preview.
#[test]
fn missing_types_do_not_acquire_a_default_and_slots_are_not_retargeted() {
    let mut data: Value = serde_json::from_str(include_str!(
        "../../../compatibility/fixtures/projects/document-v2/missing-child.json"
    ))
    .unwrap();
    data["graph"]["nodes"][2]["type_uuid"] = json!("12121212-1000-4333-8333-333333333333");
    let r = failure(&data.to_string());
    assert_eq!(r.nodes()[2].stage, Some(FailureStage::Type));
    assert!(!r.nodes()[2].can_reset());
    assert!(r.impact(2, Remove).iter().any(|msg| msg.contains("slot")));
    let next = r.preview(&[Keep, Keep, Remove], false).unwrap();
    assert!(next.slots().iter().all(|s| s.binding.is_none()));
}

/// Only identical duplicates can be removed without guessing an intended signal source.
#[test]
fn duplicate_repairs_require_specific_consent() {
    let mut data = mix_project();
    let first = data["graph"]["links"][0].clone();
    data["graph"]["links"].as_array_mut().unwrap().push(first);
    let r = failure(&data.to_string());
    assert_eq!(r.duplicate_links(), 1);
    assert!(r.preview(&[Keep; 3], false).is_err());
    assert_eq!(r.preview(&[Keep; 3], true).unwrap().graph().links.len(), 2);
    data["graph"]["links"][2]["from"] = data["graph"]["links"][1]["from"].clone();
    assert!(failure(&data.to_string()).blocked().is_some());
    data["graph"]["nodes"][2]["id"] = data["graph"]["nodes"][0]["id"].clone();
    assert!(
        failure(&data.to_string())
            .blocked()
            .unwrap()
            .contains("Ambiguous")
    );
}

/// A malformed file cannot erase the open patch, and the recovery copy never overwrites a file.
#[test]
fn file_input_and_backups_preserve_the_supplied_bytes() {
    for bytes in [&[][..], &[255, 0, 249], b"{}  ", b"truncated {"] {
        let report = Document::from_bytes(bytes).err().unwrap();
        assert_eq!(report.original(), bytes);
        assert!(report.blocked().is_some());
        assert_eq!(NodePreset::from_bytes(bytes).unwrap_err().original(), bytes);
    }
    let path = std::env::temp_dir().join(format!(
        "backup-{}.json",
        audio_graph_engine::NodeInstanceId::new()
    ));
    let raw = broken();
    write_new_file(&path, raw.as_bytes()).unwrap();
    assert!(write_new_file(&path, b"another").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), raw.as_bytes());
    std::fs::remove_file(path).unwrap();
}

/// Standalone node repair uses the same numeric rules and preserves Always On.
#[test]
fn a_failed_single_node_can_be_repaired_without_a_graph() {
    let mut file = serde_json::from_str::<Value>(&broken()).unwrap()["graph"]["nodes"][2].clone();
    let obj = file.as_object_mut().unwrap();
    obj.remove("pos");
    obj.remove("id");
    file["version"] = json!(1);
    file["always_on"] = json!(true);
    let raw = file.to_string();
    let r = NodePreset::from_bytes(raw.as_bytes()).unwrap_err();
    assert_eq!(r.original(), raw.as_bytes());
    let preset = r.repair_preset(Repair).unwrap();
    assert!(preset.always_on());
    let NodeKind::Mix(m) = preset.kind() else {
        panic!("mix expected")
    };
    assert_eq!(m.rows[0].gain, 20.);
    file["version"] = json!(55);
    assert!(
        NodePreset::from_bytes(file.to_string().as_bytes())
            .unwrap_err()
            .repair_preset(Reset)
            .is_err()
    );
}
