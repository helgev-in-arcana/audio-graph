//! The native instance retains the library, including while its audio half
//! outlives this handle. An attached VST3 editor must go before its controller.

use std::sync::Arc;

use plugin_host_api::{
    AudioConfig, Capabilities, HostContext, HostError, IoLayout, ParamId, ParamInfo, ParamSnapshot,
    Processor, Result, SubPluginMain,
};

use crate::format::Format;
use crate::scan::{ClassInfo, Factory, Module};

/// A loaded sub-plugin. Main thread only, like both backends underneath it.
pub struct Plugin {
    inner: Backend,
    class: ClassInfo,
}

// The two variants differ in size by a few hundred bytes, because a
// `ClapPlugin` carries its own event buffers. Boxing one of them would buy back
// that difference at the cost of an indirection on every main-thread call and a
// less obvious drop order — and a host holds at most a handful of these, one
// per plugin node, none of them on a hot path.
#[allow(clippy::large_enum_variant)]
enum Backend {
    Vst3 {
        editor: Option<vst3_host_view::EditorWindow>,
        plugin: vst3_host::Vst3Plugin,
    },
    Clap {
        plugin: clap_host::ClapPlugin,
    },
}

impl Module {
    /// Select from this factory's snapshot without reopening the binary.
    pub fn create(&self, class_id: Option<&str>, context: Arc<dyn HostContext>) -> Result<Plugin> {
        let index = match class_id {
            Some(id) => self
                .classes()
                .iter()
                .position(|c| c.identity.plugin_id == id)
                .ok_or_else(|| {
                    HostError::ClassNotFound(format!("{} has no {id}", self.path().display()))
                })?,
            None => 0,
        };
        let class = self.classes().get(index).ok_or_else(|| {
            HostError::ClassNotFound(format!("{} exports no plugin", self.path().display()))
        })?;
        let id = &class.identity.plugin_id;
        let inner = match &self.factory {
            Factory::Vst3(module) => {
                let cid = vst3_host::Cid::from_hex(id)
                    .ok_or_else(|| HostError::ClassNotFound(format!("{id} is not a class id")))?;
                Backend::Vst3 {
                    editor: None,
                    plugin: vst3_host::Vst3Plugin::create(module, cid, context)?,
                }
            }
            Factory::Clap(module) => Backend::Clap {
                plugin: clap_host::ClapPlugin::create_at(module, index, context)?,
            },
        };
        Ok(Plugin {
            inner,
            class: class.clone(),
        })
    }
}

impl Plugin {
    /// Loads a plugin from `path`, selecting the class matching `class_id` or the
    /// first available class in the module.
    ///
    /// The format comes from the extension. Passing `None` for `class_id` is
    /// what a file browser does; passing `Some` is what restoring a saved
    /// project does, because the id is the identity and the path only a hint.
    pub fn load(
        path: &std::path::Path,
        class_id: Option<&str>,
        context: Arc<dyn HostContext>,
    ) -> Result<Plugin> {
        Module::open(path)?.create(class_id, context)
    }

    /// As [`Plugin::load`], for a caller that already knows the format.
    pub fn load_as(
        format: Format,
        path: &std::path::Path,
        class_id: Option<&str>,
        context: Arc<dyn HostContext>,
    ) -> Result<Plugin> {
        Module::open_as(format, path)?.create(class_id, context)
    }

    pub fn format(&self) -> Format {
        self.class.identity.format
    }

    /// What was loaded, for display and for saving.
    pub fn class(&self) -> &ClassInfo {
        &self.class
    }

    pub fn name(&self) -> &str {
        &self.class.name
    }

    /// Returns format-specific interface or extension identifiers implemented by this plugin.
    ///
    /// The one place the facade hands back something format-specific on
    /// purpose. It is a diagnostic for `host-cli info`, not something to
    /// branch on: a caller matching on these strings would be reintroducing
    /// the format split this crate exists to contain. The strings are not
    /// stable and must never be persisted.
    pub fn format_interfaces(&self) -> Vec<&'static str> {
        match &self.inner {
            Backend::Vst3 { plugin, .. } => plugin.interfaces(),
            Backend::Clap { plugin } => plugin.extensions(),
        }
    }

    // --- editor ------------------------------------------------------------

    pub fn has_editor(&self) -> bool {
        match &self.inner {
            // An open editor answers without probing for a second view.
            Backend::Vst3 { plugin, editor } => editor.is_some() || plugin.has_editor(),
            Backend::Clap { plugin } => plugin.has_editor(),
        }
    }

    /// Opens the plugin's graphical editor in a window.
    ///
    /// `owner` is the window it should float above: the DAW's root window
    /// when running as a plugin, null when standalone. An ownerless window is
    /// a peer of the DAW's, so clicking in the DAW would bury it.
    pub fn open_editor(&mut self, owner: *mut std::ffi::c_void) -> std::result::Result<(), String> {
        match &mut self.inner {
            Backend::Vst3 { editor, plugin } => {
                if editor.is_some() {
                    return Ok(());
                }
                let view = plugin.create_view().ok_or("this plugin has no editor")?;
                *editor = Some(vst3_host_view::EditorWindow::open(
                    view,
                    &self.class.name,
                    owner,
                )?);
                Ok(())
            }
            Backend::Clap { plugin } => plugin.open_editor(owner),
        }
    }

    /// Closes the plugin's graphical editor window if open.
    pub fn close_editor(&mut self) {
        match &mut self.inner {
            // Dropping the window runs the teardown sequence; there is no way
            // to close one without it.
            Backend::Vst3 { editor, .. } => *editor = None,
            Backend::Clap { plugin } => plugin.close_editor(),
        }
    }

    pub fn editor_is_open(&self) -> bool {
        match &self.inner {
            Backend::Vst3 { editor, .. } => editor.is_some(),
            Backend::Clap { plugin } => plugin.editor_is_open(),
        }
    }

    /// The editor's container window, for a harness that pumps messages itself.
    pub fn editor_window(&self) -> Option<&host_window::ContainerWindow> {
        match &self.inner {
            Backend::Vst3 { editor, .. } => {
                editor.as_ref().map(vst3_host_view::EditorWindow::window)
            }
            Backend::Clap { plugin } => plugin.editor_window(),
        }
    }

    /// Performs periodic main-thread maintenance for the plugin and editor.
    ///
    /// Call from the host's UI thread once per frame, whether or not an
    /// editor is open. A plugin must not pump messages itself — the DAW is
    /// already doing that — so this only handles the parts that are ours:
    /// applying resizes, closing an editor the user dismissed, and, for CLAP,
    /// running the main-thread callbacks and timers a plugin repaints from.
    pub fn tick(&mut self) {
        match &mut self.inner {
            Backend::Vst3 { plugin, editor } => {
                plugin.tick();
                let Some(window) = editor.as_mut() else {
                    return;
                };
                window.sync_size();
                if window.close_requested() {
                    *editor = None;
                }
            }
            // Not conditional on an editor being open: CLAP's
            // `on_main_thread` and its timers exist whether or not the plugin
            // is showing anything, and a plugin starved of them stalls its own
            // worker.
            Backend::Clap { plugin } => plugin.tick(),
        }
    }
}

macro_rules! delegate {
    ($backend:expr, $method:ident($($arg:expr),*)) => {
        match $backend {
            Backend::Vst3 { plugin, .. } => SubPluginMain::$method(plugin $(, $arg)*),
            Backend::Clap { plugin } => SubPluginMain::$method(plugin $(, $arg)*),
        }
    };
}

impl SubPluginMain for Plugin {
    fn tick(&mut self) {
        Plugin::tick(self);
    }

    fn refresh_metadata(&mut self) -> Result<plugin_host_api::MetadataUpdate> {
        delegate!(&mut self.inner, refresh_metadata())
    }

    fn request_main_bus_channels(&mut self, input: u16, output: u16) -> Result<()> {
        delegate!(&mut self.inner, request_main_bus_channels(input, output))
    }

    fn params(&self) -> &[ParamInfo] {
        delegate!(&self.inner, params())
    }

    fn capabilities(&self) -> Capabilities {
        delegate!(&self.inner, capabilities())
    }

    fn voice_info(&self) -> Option<plugin_host_api::VoiceInfo> {
        delegate!(&self.inner, voice_info())
    }

    fn note_dialects(&self) -> plugin_host_api::NoteDialects {
        delegate!(&self.inner, note_dialects())
    }

    fn note_end_ports(&self) -> Vec<i16> {
        delegate!(&self.inner, note_end_ports())
    }

    fn io_layout(&self) -> IoLayout {
        delegate!(&self.inner, io_layout())
    }

    fn snapshot(&self) -> ParamSnapshot {
        delegate!(&self.inner, snapshot())
    }

    fn param_to_text(&self, id: ParamId, plain: f64) -> Option<String> {
        delegate!(&self.inner, param_to_text(id, plain))
    }

    fn param_from_text(&self, id: ParamId, text: &str) -> Option<f64> {
        delegate!(&self.inner, param_from_text(id, text))
    }

    fn set_param(&mut self, id: ParamId, plain: f64) -> Result<()> {
        delegate!(&mut self.inner, set_param(id, plain))
    }

    fn save_state(&self) -> Result<Vec<u8>> {
        delegate!(&self.inner, save_state())
    }

    fn load_state(&mut self, data: &[u8]) -> Result<()> {
        delegate!(&mut self.inner, load_state(data))
    }

    fn latency_samples(&self) -> u32 {
        delegate!(&self.inner, latency_samples())
    }

    fn activate(&mut self, config: AudioConfig) -> Result<Processor> {
        delegate!(&mut self.inner, activate(config))
    }
}

impl std::fmt::Debug for Plugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plugin")
            .field("format", &self.class.identity.format)
            .field("name", &self.class.name)
            .finish_non_exhaustive()
    }
}
