//! Integration tests for the unified plugin host facade.
//!
//! The CLAP half runs everywhere, because the fixture is built from this
//! workspace. The VST3 half runs against a VST3 the developer names in
//! `AUDIO_GRAPH_TEST_PLUGINS` (see `.env.example` at the repository root) and
//! skips itself when none is named, the same convention `vst3-host`'s own
//! tests use.

use std::path::PathBuf;
use std::sync::Arc;

use plugin_host::{Format, HostContext, Plugin, RestartReason, SubPluginMain, scan_module};

#[derive(Default)]
struct TestHost;

impl HostContext for TestHost {
    fn host_name(&self) -> &str {
        "plugin-host tests"
    }
    fn request_restart(&self, _reason: RestartReason) {}
}

fn fixture_as_clap() -> PathBuf {
    use plugin_test_support::{CLAP, copy_as};
    copy_as(CLAP, "facade-fixture.clap")
}

#[test]
fn the_facade_loads_a_clap_by_path_alone() {
    let _thread = plugin_host::init_thread().unwrap();
    let path = fixture_as_clap();

    // The extension is the only thing that says which backend answers.
    let module = plugin_host::Module::open(&path).unwrap();
    let classes = module.classes();
    assert_eq!(classes.len(), 1);
    let class = classes[0].clone();
    assert_eq!(class.identity.format, Format::Clap);
    assert_eq!(class.identity.plugin_id, "dev.audio-graph.clap-test-plugin");
    assert!(!class.is_instrument);
    assert!(class.category.contains("audio-effect"));

    assert!(matches!(
        module.create(Some("missing"), Arc::new(TestHost)),
        Err(plugin_host::HostError::ClassNotFound(_))
    ));
    let mut plugin = module.create(None, Arc::new(TestHost)).unwrap();
    let second = module
        .create(Some(&class.identity.plugin_id), Arc::new(TestHost))
        .unwrap();
    drop(module);
    assert_eq!(second.class(), &class);
    drop(second);
    assert_eq!(plugin.format(), Format::Clap);
    assert_eq!(SubPluginMain::params(&plugin).len(), 8);
    assert_eq!(SubPluginMain::io_layout(&plugin).inputs.len(), 2);
    // A tick with no editor open must still be safe, since the caller is told
    // to call it every frame regardless: CLAP's timers and main-thread
    // callbacks run whether or not anything is on screen.
    plugin.tick();

    assert!(plugin.has_editor());
    #[cfg(windows)]
    {
        // The whole point of the facade: the same three calls, whichever
        // format answered.
        plugin.open_editor(std::ptr::null_mut()).expect("opens");
        assert!(plugin.editor_is_open());
        plugin.tick();
        plugin.close_editor();
        assert!(!plugin.editor_is_open());
    }

    assert_eq!(plugin.class(), &class);

    drop(plugin);
    let _ = std::fs::remove_file(&path);
}

/// Reusing a factory must not substitute a different path in a saved reference.
#[test]
fn a_module_keeps_the_requested_path_spelling() {
    let _thread = plugin_host::init_thread().unwrap();
    let path = plugin_test_support::copy_as(plugin_test_support::CLAP, "alias.clap");
    let _first = plugin_host::Module::open(&path).unwrap();
    let alias = path
        .parent()
        .unwrap()
        .join(".")
        .join(path.file_name().unwrap());
    let module = plugin_host::Module::open(&alias).unwrap();
    assert_eq!(module.path().as_os_str(), alias.as_os_str());
    let plugin = module.create(None, Arc::new(TestHost)).unwrap();
    assert_eq!(plugin.class().path.as_os_str(), alias.as_os_str());
}

#[test]
fn the_facade_loads_a_listed_vst3() {
    let _thread = plugin_host::init_thread().unwrap();

    // First module that yields a class. A module may be a wrapper around a
    // scanner that exports nothing loadable, so this is a search rather than a
    // first-hit assertion.
    let _ = dotenvy::dotenv();
    let found = std::env::var_os("AUDIO_GRAPH_TEST_PLUGINS")
        .map(|list| std::env::split_paths(&list).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|path| Format::from_path(path) == Some(Format::Vst3))
        .find_map(|path| {
            let classes = scan_module(&path).ok()?;
            classes.into_iter().next()
        });

    let Some(class) = found else {
        eprintln!("no VST3 plugin in AUDIO_GRAPH_TEST_PLUGINS; skipping");
        return;
    };

    assert_eq!(class.identity.format, Format::Vst3);
    let plugin = Plugin::load(
        &class.path,
        Some(&class.identity.plugin_id),
        Arc::new(TestHost),
    )
    .expect("loads through the facade");
    assert_eq!(plugin.format(), Format::Vst3);
    assert_eq!(plugin.name(), class.name);
    // Both backends answer the same question the same way; that is the
    // facade's whole job.
    let _ = SubPluginMain::io_layout(&plugin);
    let _ = SubPluginMain::capabilities(&plugin);
}
