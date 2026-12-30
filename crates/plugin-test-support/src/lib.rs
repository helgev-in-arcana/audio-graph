//! Native libraries used by tests are built beside the test executable.
//! The profile directory can contain stale copies from a separate Cargo build.

use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::path::{Path, PathBuf};

pub const CLAP: &str = "clap_test_plugin";
pub const VST3: &str = "vst3_test_plugin";
pub const WRAPPER: &str = "audio_graph_plugin";

#[track_caller]
pub fn library(stem: &str) -> PathBuf {
    let path = std::env::current_exe()
        .expect("the test executable has a path")
        .with_file_name(format!("{DLL_PREFIX}{stem}{DLL_SUFFIX}"));
    assert!(path.is_file(), "missing test library: {}", path.display());
    path
}

/// The loader uses the extension to select a format. Each test supplies a distinct
/// name so it can load its own copy while another test holds the library open.
#[track_caller]
pub fn copy_as(stem: &str, name: impl AsRef<Path>) -> PathBuf {
    let source = library(stem);
    let target = source.with_file_name(name.as_ref());
    std::fs::copy(&source, &target).unwrap_or_else(|error| {
        panic!("copy {} to {}: {error}", source.display(), target.display())
    });
    target
}
