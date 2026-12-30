use plugin_test_support::{CLAP, WRAPPER, copy_as};
use std::process::Command;

/// Probing the initial VST3 component state must leave the first child available for a save and reload.
#[test]
fn a_vst3_snapshot_before_activation_keeps_the_development_child() {
    let child = copy_as(CLAP, "nest-child.clap");
    let wrapper = copy_as(WRAPPER, "nest-wrapper.vst3");
    let result = Command::new(env!("CARGO_BIN_EXE_host-cli"))
        .arg("nest")
        .arg(wrapper)
        .env("AUDIO_GRAPH_SUB", child)
        .env_remove("AUDIO_GRAPH_SUB_BIND")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
