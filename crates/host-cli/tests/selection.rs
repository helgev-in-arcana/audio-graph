use plugin_test_support::{CLAP, copy_as};
use std::process::Command;

/// An empty ID selects the first class, while a missing ID still reports the module's contents.
#[test]
fn info_distinguishes_empty_and_unknown_ids() {
    let path = copy_as(CLAP, "info-selection.clap");
    let info = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_host-cli"))
            .arg("info")
            .arg(&path)
            .args(args)
            .output()
            .unwrap()
    };
    let first = info(&[]);
    assert!(first.status.success());
    let empty = info(&[""]);
    assert!(empty.status.success());
    assert_eq!(empty.stdout, first.stdout);

    let unknown = info(&["missing"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(unknown.stderr).unwrap().trim(),
        format!("error: no plugin with id missing in {}", path.display())
    );
    let listing = String::from_utf8(unknown.stdout).unwrap();
    assert!(listing.contains("plugins:"));
    assert!(!listing.contains("implemented by"));
}
