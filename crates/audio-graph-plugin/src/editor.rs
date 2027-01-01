//! The wrapper's GUI editor: hosts the node graph canvas and plugin management.
//!
//! The editor provides a visual graph interface where users can load sub-plugins,
//! wire audio, note, and parameter signals, and configure modulation settings.
//!
//! # The draw callback records; it does not act
//!
//! Every button here pushes a [`Command`] and returns. Operations that load a
//! plugin, open a window, or resize one are not executed directly inside `ui()`.
//!
//! egui-baseview holds a `RefCell` borrow across the draw callback, and platform
//! window operations dispatch messages synchronously. If an incoming message
//! re-enters baseview while the borrow is active, a panic or process termination
//! occurs.
//!
//! Commands are therefore handed to [`Shared::post_main`], which runs them from
//! the plugin's periodic tick (`crate::tick`) — the main thread, and not inside
//! anybody's frame. Sub-plugin window maintenance and resize handling run from
//! there too.
//!
//! # Threads
//!
//! `NiceEguiApp` is `Send` because baseview runs the UI on its own thread on some
//! platforms (e.g. X11). On Windows and macOS it runs on the caller's thread (the
//! DAW's main thread), which is where sub-plugin COM/C++ objects are bound.
//!
//! Nothing here depends on which of those it got. The editor never touches
//! main-thread-only state: it draws from a snapshot the main thread publishes
//! ([`View`]), edits the graph through a lock ([`Shared::patch`]), and hands
//! everything else over. That is what makes one code path correct on every
//! platform rather than one path per platform.

mod files;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use nice_plug::editor::ResizeHint;
use nice_plug::editor::dpi::LogicalSize;
use nice_plug_egui::{EguiEditorState, NiceEguiApp, RepaintNotifier};

use crate::graph_ui::{GraphContext, GraphEditor, PluginKind};
use crate::shared::{GraphEdit, Shared};
use crate::view::View;

/// Action requested by the UI to be executed after the current frame finishes.
enum Command {
    Files(files::Action),
    EditGraph(u64, GraphEdit),
    OpenSub(u64, audio_graph_engine::NodeId),
    CloseSub(u64, audio_graph_engine::NodeId),
    SetQuantum(u64, u32),
    SetResolution(u64, u32),
    /// Load the sub-plugins the project names but could not find, from the
    /// catalogue a scan just finished.
    FindMissing(Vec<plugin_scan::catalogue::Module>),
    /// Throw away everything the running graph remembers.
    Reset,
}

/// Status message from the last executed command.
///
/// Shared behind a mutex so deferred command execution results can reach the UI
/// on the subsequent frame.
#[derive(Default, Clone)]
struct Status(Arc<std::sync::Mutex<String>>);

impl Status {
    fn set(&self, text: impl Into<String>) {
        *self.0.lock().unwrap() = text.into();
    }

    fn get(&self) -> String {
        self.0.lock().unwrap().clone()
    }
}

pub struct WrapperEditor {
    shared: Arc<Shared>,
    repaint: RepaintNotifier,

    /// Populated on first use, refreshed on demand.
    ///
    /// Listed by filename from disk and classified from the scan cache, which
    /// allows the list to appear immediately. Full module opening and classification
    /// runs asynchronously on a background scan thread to avoid stalling the UI.
    entries: Vec<crate::graph_ui::PluginEntry>,
    scanned: bool,
    /// A scan running on its own thread, if one is. Never more than one: a
    /// second would open the same modules again for the same answer.
    scan: Option<std::sync::mpsc::Receiver<Result<Vec<plugin_scan::catalogue::Module>, String>>>,

    /// Whether the plugin-folders window is showing.
    folders_open: bool,
    /// What the user has typed into that window's path field, not yet added.
    folder_input: String,

    status: Status,
    files: files::FilePanel,

    /// Filled while drawing, drained at the end of the same `ui` call.
    commands: Vec<Command>,
    view: View,
    graph_ui: GraphEditor,
    graph_candidate: audio_graph_engine::Graph,
    /// The DAW's top-level window, so the sub-plugin's editor can be owned by
    /// it and stay in front. Null until `build`, and when standalone.
    daw_window: usize,
}

impl WrapperEditor {
    pub fn new(shared: Arc<Shared>, repaint: RepaintNotifier) -> WrapperEditor {
        WrapperEditor {
            shared,
            repaint,
            entries: Vec::new(),
            scanned: false,
            scan: None,
            folders_open: false,
            folder_input: String::new(),
            status: Status::default(),
            files: files::FilePanel::default(),
            commands: Vec::new(),
            view: View::default(),
            graph_ui: GraphEditor::default(),
            graph_candidate: audio_graph_engine::Graph::new(),
            daw_window: 0,
        }
    }

    /// Take whatever the main thread has published since the last frame.
    ///
    /// Cheap fields every time; the vectors only when something actually
    /// changed shape. Rebuilding a two-thousand-entry parameter list sixty
    /// times a second would be silly; noticing a counter is not.
    fn refresh(&mut self) {
        if !self.scanned {
            self.rescan();
        }
        self.collect_scan();

        let Some(published) = self.shared.try_view() else {
            // Being rebuilt right now. Drawing last frame's snapshot again
            // looks like nothing happened; waiting would blank the window for a
            // frame, which looks like a flicker because it is one.
            return;
        };
        self.view.refresh_from(&published);
    }

    /// List every plugin module on the machine, both formats together.
    ///
    /// Two halves. The list of modules is paths only, straight off the disk,
    /// and is instantly available. What each module *is* — an effect or an
    /// instrument — can only be had by opening it, so it comes from the scan
    /// cache, and anything the cache does not know yet is `Unknown` until the
    /// background scan started here says otherwise.
    fn rescan(&mut self) {
        let known = audio_graph_settings::catalogue_path()
            .map_or_else(Vec::new, |p| plugin_scan::catalogue::cached(&p));
        self.fill_entries(&known);
        self.scanned = true;
        self.start_scan();
    }

    /// Rebuild the menu's entries from the modules on disk and what `known`
    /// says about them.
    fn fill_entries(&mut self, known: &[plugin_scan::catalogue::Module]) {
        let config = audio_graph_settings::load();
        let pinned: HashSet<_> = config.pinned.into_iter().collect();
        let mut by_path = HashMap::with_capacity(known.len());
        for module in known {
            by_path.entry(&module.path).or_insert(module);
        }
        self.entries.clear();
        for (format, path) in plugin_scan::installed_modules(&config.directories) {
            let name = path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            let kind = by_path.get(&path).map_or(PluginKind::Unknown, |m| {
                if m.error.is_some() || m.classes.is_empty() {
                    PluginKind::Unknown
                } else if m.classes.iter().any(|class| class.is_instrument) {
                    PluginKind::Instrument
                } else {
                    PluginKind::Effect
                }
            });
            let pinned = pinned.contains(&path);
            self.entries.push(crate::graph_ui::PluginEntry {
                search_name: name.to_lowercase(),
                name,
                format,
                path,
                pinned,
                kind,
            });
        }
        self.sort_entries();
    }

    /// Pinned first, then by name.
    ///
    /// By name, not by format: a user looking for "Raum" should not have to know
    /// which format it was installed as, and the tag on the row says which one
    /// they are about to load. Pinned plugins are a short list the user wrote
    /// themselves, so they sort among themselves the same way rather than in the
    /// order they happened to be pinned.
    fn sort_entries(&mut self) {
        self.entries
            .sort_by(|a, b| (!a.pinned, &a.search_name).cmp(&(!b.pinned, &b.search_name)));
    }

    /// Start bringing the scan cache up to date, on a thread of its own.
    ///
    /// Off the UI thread because it loads third-party code: a plugin that takes
    /// time to open or hangs must not block the editor UI. Nothing is shared with
    /// it but the channel; it works from the cache file and hands back what it found.
    fn start_scan(&mut self) {
        if self.scan.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        match std::thread::Builder::new()
            .name("audio-graph plugin scan".into())
            .spawn(move || {
                let result = plugin_host::init_thread()
                    .map(|_thread| {
                        let dirs = audio_graph_settings::directories();
                        let cache = audio_graph_settings::catalogue_path();
                        plugin_scan::catalogue::refresh(&dirs, cache.as_deref())
                    })
                    .map_err(|error| error.to_string());
                let _ = tx.send(result);
            }) {
            Ok(_) => self.scan = Some(rx),
            Err(e) => self.status.set(format!("scan not started: {e}")),
        }
    }

    /// Take the scan's answer if it has one.
    ///
    /// Polled rather than pushed: the editor already repaints every frame for
    /// the meters, so there is nothing to wake up. A sender dropped without a
    /// value — the thread panicked inside somebody's plugin — clears the slot
    /// so that "Rescan" can try again.
    fn collect_scan(&mut self) {
        let Some(rx) = &self.scan else { return };
        match rx.try_recv() {
            Ok(Ok(modules)) => {
                self.fill_entries(&modules);
                self.scan = None;
                self.commands.push(Command::FindMissing(modules));
                let unknown = self
                    .entries
                    .iter()
                    .filter(|e| e.kind == PluginKind::Unknown)
                    .count();
                self.status.set(if unknown == 0 {
                    format!("scanned {} modules", self.entries.len())
                } else {
                    format!(
                        "scanned {} modules, {unknown} would not open",
                        self.entries.len()
                    )
                });
            }
            Ok(Err(error)) => {
                self.scan = None;
                self.status.set(format!("scan could not start: {error}"));
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.scan = None;
                self.status.set("the scan did not finish");
            }
        }
    }

    fn graph_panel(&mut self, ui: &mut egui::Ui) {
        let mut patch = self.shared.patch();
        let document = patch.document;
        for message in patch.notifications.messages().filter(|message| {
            patch.restore_error() != Some(*message)
                && patch.compile_error.as_deref() != Some(*message)
        }) {
            ui.colored_label(ui.visuals().error_fg_color, message);
        }
        if patch.restore_error().is_some() {
            drop(patch);
            if let Some((epoch, report)) = self.shared.recovery() {
                self.files
                    .recovery(ui, &self.shared, epoch, &report, &mut self.commands);
            }
            return;
        }
        // The canvas edits the graph in place: it is plain data behind a lock
        // and needs no particular thread. What must not happen inline is the
        // *consequence* of an edit — see `GraphEdit::Publish`.
        let touched = self.shared.touched().snapshot();
        let sockets = self.shared.live_sockets(document);
        let context = GraphContext {
            epoch: document,
            instances_by_node: &self.view.instances_by_node,
            plugin_names: &self.view.plugin_names,
            plugins: &self.entries,
            instances: &self.view.instances,
            free_instance: self.view.free_instance,
            bindings: &self.view.slots,
            poly_modulation: self.view.poly_modulation,
            error: patch.compile_error.clone(),
            live: self.shared.live_slots(),
            sockets: &sockets,
            quantum: self.shared.quantum(),
            resolution: self.shared.resolution(),
            sample_rate: self.shared.sample_rate() as f64,
            touched: &touched,
        };

        let changed = match patch.edit_graph_with(&mut self.graph_candidate, |graph| {
            self.graph_ui.ui(ui, graph, &context)
        }) {
            Ok(changed) => changed,
            Err(error) => {
                self.status.set(format!("graph edit: {error}"));
                false
            }
        };
        drop(patch);

        // Anything the canvas could not do itself: loading a plugin, opening a
        // window. Same reason as everything else here — see the module comment.
        for action in self.graph_ui.take_actions() {
            self.commands.push(match action {
                crate::graph_ui::GraphAction::Edit(edit) => Command::EditGraph(document, edit),
                crate::graph_ui::GraphAction::OpenSubEditor(i) => Command::OpenSub(document, i),
                crate::graph_ui::GraphAction::CloseSubEditor(i) => Command::CloseSub(document, i),
                // Not a command: writing the config touches no window and
                // dispatches no message, so it is safe inline for the same
                // reason the folders window is.
                crate::graph_ui::GraphAction::PinPlugin { path, pinned } => {
                    if let Err(e) = audio_graph_settings::set_pinned(&path, pinned) {
                        log::warn!("audio-graph: the pinned plugins could not be saved: {e}");
                    }
                    for entry in &mut self.entries {
                        if entry.path == path {
                            entry.pinned = pinned;
                        }
                    }
                    self.sort_entries();
                    continue;
                }
            });
        }

        if changed {
            self.commands
                .push(Command::EditGraph(document, GraphEdit::Publish));
        }
    }

    /// Where sub-plugins are looked for, and the user's say in it.
    ///
    /// Its own window rather than a row in the settings strip: the list is as
    /// long as the user's folders, and the strip has one line.
    ///
    /// Nothing here is deferred. Reading and writing the config file touches no
    /// window and dispatches no messages, so the reentrancy the rest of this
    /// module is built around does not apply — and the rescan it leads to is
    /// already done inline, from `refresh`.
    fn folders_window(&mut self, ctx: &egui::Context) {
        if !self.folders_open {
            return;
        }
        let mut open = true;
        egui::Window::new("Plugin folders")
            .open(&mut open)
            .resizable(true)
            .default_width(460.0)
            .show(ctx, |ui| {
                ui.label(
                    "Every folder scanned for sub-plugins, and one level below each. \
                     This list is the whole of it: nothing is scanned that is not \
                     here. The usual folders for this machine were filled in to \
                     start with, and are yours to remove like any other.",
                );

                // The list scrolls and the controls below it do not: a machine
                // with a lot of plugin folders can outgrow the screen, and an
                // Add button pushed off the bottom is an Add button that does
                // not exist.
                let mut remove = None;
                let directories = audio_graph_settings::directories();
                ui.add_space(6.0);
                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .show(ui, |ui| {
                        if directories.is_empty() {
                            // Reachable, and deliberately not undone on its own:
                            // a user who removed every folder asked for exactly
                            // this, and only the button below puts them back.
                            ui.weak("No folders. Nothing will be scanned.");
                            return;
                        }
                        // `remove` is decided here and acted on after the scroll
                        // area closes: removing inside the loop would edit the
                        // list being drawn from, and `self` is not reachable
                        // from in here anyway.
                        for dir in &directories {
                            ui.horizontal(|ui| {
                                if ui.button("Remove").clicked() {
                                    remove = Some(dir.clone());
                                }
                                let label = ui.label(dir.display().to_string());
                                // A folder on a drive that is not plugged in
                                // stays in the list — it is still what the user
                                // asked for — but saying so beats an empty
                                // plugin menu and no reason for it.
                                if !dir.is_dir() {
                                    label.on_hover_text("this folder is not there right now");
                                    ui.weak("(missing)");
                                }
                            });
                        }
                    });

                if let Some(dir) = remove {
                    match audio_graph_settings::remove_directory(&dir) {
                        Ok(()) => {
                            self.status.set(format!("removed {}", dir.display()));
                            self.scanned = false;
                        }
                        Err(e) => self.status.set(format!("settings not saved: {e}")),
                    }
                }

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let field = ui.add(
                        egui::TextEdit::singleline(&mut self.folder_input)
                            .hint_text("path to a folder of plugins")
                            .desired_width(300.0),
                    );
                    let entered =
                        field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui.button("Add").clicked() || entered)
                        && !self.folder_input.trim().is_empty()
                    {
                        let dir = PathBuf::from(self.folder_input.trim());
                        // Refused rather than saved: a typo that silently
                        // scans nothing is worse than being told.
                        if !dir.is_dir() {
                            self.status
                                .set(format!("{} is not a folder", dir.display()));
                        } else {
                            match audio_graph_settings::add_directory(dir.clone()) {
                                Ok(()) => {
                                    self.status.set(format!("added {}", dir.display()));
                                    self.folder_input.clear();
                                    self.scanned = false;
                                }
                                Err(e) => self.status.set(format!("settings not saved: {e}")),
                            }
                        }
                    }
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("Rescan")
                        .on_hover_text(
                            "open every module again, rather than trusting what \
                             was found last time",
                        )
                        .clicked()
                    {
                        if let Some(cache) = audio_graph_settings::catalogue_path()
                            && let Err(e) = plugin_scan::catalogue::forget(&cache)
                        {
                            self.status.set(format!("cache not cleared: {e}"));
                        }
                        self.scanned = false;
                        self.status.set("rescanning");
                    }
                    if self.scan.is_some() {
                        ui.weak("scanning…");
                    }
                    // Adds, never replaces: the user's own folders are not what
                    // they asked to undo. Also how a folder that appeared after
                    // the list was first filled in — a format installed since,
                    // a CLAP_PATH set since — gets picked up.
                    if ui
                        .button("Add the usual folders")
                        .on_hover_text(
                            "put back any of this machine's conventional plugin folders \
                             that are not on the list",
                        )
                        .clicked()
                    {
                        match audio_graph_settings::restore_defaults() {
                            Ok(()) => {
                                self.status.set("the usual folders are on the list");
                                self.scanned = false;
                            }
                            Err(e) => self.status.set(format!("settings not saved: {e}")),
                        }
                    }
                    ui.weak(format!("{} modules found", self.entries.len()));
                });

                // The settings are shared by every instance in this process and
                // outlive all of them, which is surprising enough to say out
                // loud, and the path is what a user needs to back it up.
                if let Some(path) = audio_graph_settings::config_path() {
                    ui.add_space(4.0);
                    ui.weak(format!(
                        "Shared by every Audio Graph instance. Saved in {}",
                        path.display()
                    ));
                }
            });
        self.folders_open = open;
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        ui.label("Parameter resolution").on_hover_text(
            "how often a parameter value is worked out and reaches a \
             sub-plugin, in samples. Smaller is smoother and costs more \
             events: at 1, a moving value is an event every sample.",
        );
        let current = self.shared.resolution();
        for choice in subhost_adapter::RESOLUTION_CHOICES {
            if ui
                .selectable_label(current == choice, choice.to_string())
                .clicked()
                && current != choice
            {
                self.commands.push(Command::SetResolution(
                    self.shared.document_generation(),
                    choice,
                ));
            }
        }

        ui.separator();
        ui.label("Sub-block").on_hover_text(
            "how many samples a patch with an audio feedback loop processes \
             at a time, and so the shortest audio delay. Smaller calls every \
             plugin in the loop more often.",
        );
        let current = self.shared.quantum();
        for choice in audio_graph_engine::QUANTUM_CHOICES {
            if ui
                .selectable_label(current == choice, choice.to_string())
                .clicked()
                && current != choice
            {
                self.commands.push(Command::SetQuantum(
                    self.shared.document_generation(),
                    choice,
                ));
            }
        }

        ui.separator();
        if ui
            .selectable_label(self.folders_open, "Plugin folders")
            .on_hover_text("where sub-plugins are looked for")
            .clicked()
        {
            self.folders_open = !self.folders_open;
        }

        ui.separator();
        if ui
            .button("Engine Reset")
            .on_hover_text(
                "forget everything the running graph is holding: the notes it \
                 thinks are down, the sub-plugins' own state, latched key \
                 switches, LFO phases and whatever is still in the delay \
                 lines. For a patch rewired while it was playing, where a \
                 note-off went somewhere the note-on never did.",
            )
            .clicked()
        {
            self.commands.push(Command::Reset);
        }
    }

    /// Hand everything the user clicked to the main thread.
    fn dispatch(&mut self) {
        if self.commands.is_empty() {
            return;
        }
        let commands = std::mem::take(&mut self.commands);
        let status = self.status.clone();
        let owner = self.daw_window;
        self.shared
            .post_main(move |shared| run(shared, &status, owner, commands));
    }
}

/// Carry out what the user asked for.
///
/// Runs from the message loop, never from a draw callback — see the module
/// comment for why that distinction is fatal rather than stylistic.
fn run(shared: &Arc<Shared>, status: &Status, owner: usize, commands: Vec<Command>) {
    for command in commands {
        // Anything below can change what the editor should be showing, and it
        // draws from a snapshot rather than from the lock.
        shared.changed();
        match command {
            Command::Files(action) => action.run(shared),
            Command::EditGraph(document, edit) => match shared.edit_graph(document, edit) {
                Ok(true) => status.set("graph applied"),
                Ok(false) => {}
                Err(error) => status.set(format!("graph edit: {error}")),
            },
            Command::Reset => {
                // Not carried out here: the state belongs to the engine, which
                // only the audio thread may touch. This leaves a note for the
                // next block to collect.
                shared.request_reset();
                status.set("state reset");
            }
            Command::SetQuantum(epoch, quantum) => {
                if epoch != shared.document_generation() || shared.recovery().is_some() {
                    continue;
                }
                shared.set_quantum(quantum);
                shared.store_state();
                status.set(format!("sub-block {quantum} samples"));
            }
            Command::SetResolution(epoch, resolution) => {
                if epoch != shared.document_generation() || shared.recovery().is_some() {
                    continue;
                }
                shared.set_resolution(resolution);
                // Reactivates the sub-plugins with room for the new
                // resolution's events; see `Shared::publish`.
                shared.publish_graph();
                shared.store_state();
                status.set(format!("parameter resolution {resolution} samples"));
            }
            Command::FindMissing(modules) => match shared.find_missing_children(&modules) {
                Ok(0) => {}
                Ok(found) => status.set(format!("found {found} missing plugin(s)")),
                Err(error) => status.set(format!("missing plugins: {error}")),
            },
            Command::OpenSub(epoch, node) => {
                let result = shared.open_child_editor(epoch, node, owner);
                match result {
                    Ok(()) => status.set("plugin GUI open"),
                    Err(e) => status.set(format!("open GUI: {e}")),
                }
            }
            Command::CloseSub(epoch, node) => {
                shared.close_child_editor(epoch, node);
                status.set("plugin GUI closed");
            }
        }
    }
}

impl WrapperEditor {
    /// Give the DAW back the keys this editor has no use for.
    ///
    /// The editor window has focus while the user is looking at it, and a child
    /// window is where keyboard messages stop — so without this, the space bar
    /// goes nowhere and the DAW will not start or stop. See
    /// `plugin_host::forward_key`.
    ///
    /// The rule is egui's own: if it wants keyboard input, a text field is
    /// being edited and every key belongs to it. Otherwise the key is ours only
    /// if the canvas has a use for it, which is a short list.
    fn pass_keys_to_the_daw(&self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let forward: Vec<(plugin_host::Key, bool)> = ctx.input(|i| {
            i.events
                .iter()
                .filter_map(|event| match event {
                    egui::Event::Key {
                        key,
                        pressed,
                        repeat,
                        ..
                    } if !repeat && !ours(*key) => host_key(*key).map(|key| (key, *pressed)),
                    _ => None,
                })
                .collect()
        });
        for (key, pressed) in forward {
            plugin_host::forward_key(self.daw_window, key, pressed);
        }
    }
}

impl NiceEguiApp for WrapperEditor {
    fn build(
        &mut self,
        egui_ctx: egui::Context,
        _nice_gui_ctx: nice_plug::context::gui::GuiContext,
        frame: &mut nice_plug_egui::Frame,
    ) -> Result<(), nice_plug_egui::baseview::HandlerError> {
        // egui's proportional font has no arrows: "→" in a node title or on a
        // row would draw as a box. Hack, already loaded for monospace, has
        // them, so it goes last in the proportional fallbacks, where it only
        // ever supplies what the fonts before it lack.
        let mut fonts = egui::FontDefinitions::default();
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.push("Hack".to_owned());
        }
        egui_ctx.set_fonts(fonts);

        // The window the sub-plugin's editor will be owned by, so it floats
        // above the DAW instead of being buried the moment the user clicks
        // anywhere else. Our own view sits deep inside the DAW's window tree,
        // so walk up to the root — see `ContainerWindow::new` for why it has to
        // be the root and not this view.
        self.daw_window = plugin_host::root_window(raw_window(frame)) as usize;

        self.shared.set_editor_open(true);
        // Periodic ticking is handled at the plugin instance level rather than by the
        // editor window, ensuring sub-plugin resize requests and main-thread callbacks
        // continue operating even when the editor window is closed (see `crate::tick`).
        Ok(())
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut nice_plug_egui::Frame) {
        self.pass_keys_to_the_daw(ui.ctx());

        // Slot values move under automation with no input from the user, so the
        // meters need a repaint even when nothing was clicked.
        self.repaint.request_repaint();

        // `try_lock`, not `lock`. A deferred command holds this while it loads
        // a plugin, and loading dispatches messages, which can ask for a
        // repaint. Waiting here would deadlock against work being done further
        // up this very thread's stack.
        // Take the lock only to copy out what has changed, never to draw. A
        // frame that cannot get it draws the previous snapshot, which looks
        // like nothing happened — as opposed to blanking the whole window for
        // one frame, which looks like a flicker because it is one.
        self.refresh();

        // One screen: the graph is the editor. A plugin is loaded by adding
        // a node for it, and what a parameter does is said by what is wired to
        // its socket -- so there is nothing left for a second page to hold.
        ui.horizontal_wrapped(|ui| {
            self.files.toolbar(ui, &self.shared, &mut self.commands);
            ui.add_enabled_ui(self.shared.recovery().is_none(), |ui| {
                self.settings_panel(ui)
            });
            ui.separator();
            let status = self.status.get();
            if !status.is_empty() {
                ui.weak(status);
            }
        });
        ui.separator();
        self.graph_panel(ui);
        // After the panels, so that a folder added this frame is scanned on the
        // next one rather than half-applied to this one's plugin menus.
        self.folders_window(ui.ctx());
        self.dispatch();
    }

    fn editor_closed(&mut self) {
        // The wrapper's window is going away, so every sub-plugin window must
        // too: they are top level with no owner, and leaving one behind strands
        // it with nothing ticking it. Through the main thread like any other
        // command — this runs on whichever thread baseview drew on, and the
        // queue it goes into belongs to the plugin instance rather than to this
        // editor, so closing cannot cancel it.
        self.shared
            .post_main(|shared| shared.main().host.close_all_editors());
        // After the post, so the tick that carries it out still counts the
        // editor as open and runs at the full rate.
        self.shared.set_editor_open(false);
    }
}

/// This editor's own platform window handle, or null if it cannot be had.
fn raw_window(frame: &nice_plug_egui::Frame) -> *mut std::ffi::c_void {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = frame.baseview_window().window_handle() else {
        return std::ptr::null_mut();
    };
    match handle.as_raw() {
        RawWindowHandle::Win32(h) => h.hwnd.get() as *mut std::ffi::c_void,
        RawWindowHandle::AppKit(h) => h.ns_view.as_ptr(),
        RawWindowHandle::Xlib(h) => h.window as *mut std::ffi::c_void,
        _ => std::ptr::null_mut(),
    }
}

/// Keys the editor itself acts on, which are therefore not the DAW's.
///
/// Deliberately short. Tab and the arrows move focus between widgets and
/// Escape abandons a half-drawn link; everything else — letters, digits,
/// function keys, and the space bar above all — is a DAW shortcut as far as
/// this editor is concerned.
fn ours(key: egui::Key) -> bool {
    use egui::Key::*;
    matches!(
        key,
        Escape | Tab | ArrowUp | ArrowDown | ArrowLeft | ArrowRight
    )
}

/// An egui key as `host-window` names it.
///
/// Letters, digits and function keys are ranges rather than a table because
/// egui spells them out in the same order everywhere. Punctuation is left out
/// on purpose: what a punctuation key means depends on the keyboard layout, and
/// `host-window` has no name for one.
fn host_key(key: egui::Key) -> Option<plugin_host::Key> {
    use egui::Key as K;
    use plugin_host::Key as H;
    Some(match key {
        K::Space => H::Space,
        K::Enter => H::Enter,
        K::Backspace => H::Backspace,
        K::Delete => H::Delete,
        K::Insert => H::Insert,
        K::Home => H::Home,
        K::End => H::End,
        K::PageUp => H::PageUp,
        K::PageDown => H::PageDown,
        _ => {
            let name = key.name();
            match name.as_bytes() {
                [c @ b'A'..=b'Z'] => H::letter(char::from(*c))?,
                [c @ b'0'..=b'9'] => H::digit(char::from(*c))?,
                [b'F', ..] => H::function(name[1..].parse().ok()?)?,
                _ => return None,
            }
        }
    })
}

/// The editor's initial size.
pub const EDITOR_SIZE: (f64, f64) = (780.0, 640.0);

/// Below this the node canvas has no room left to be a canvas.
const EDITOR_MIN_SIZE: (f32, f32) = (620.0, 460.0);

/// Build the editor.
pub fn create(shared: Arc<Shared>) -> Option<nice_plug_egui::EguiEditor<WrapperEditor>> {
    let repaint = RepaintNotifier::new();
    let state = EguiEditorState::from_size(LogicalSize::new(EDITOR_SIZE.0, EDITOR_SIZE.1), 1.0);
    let app = WrapperEditor::new(shared, repaint.clone());
    nice_plug_egui::create_egui_editor(
        state,
        repaint,
        // A node canvas that cannot grow is a node canvas with about four
        // nodes in it. Opting in also matters for what the *host* does: the
        // default hint reports `canResize = false` to VST3, and a DAW that has
        // been told the view is fixed will resize its frame without ever
        // telling the view about it — which is what leaves grey margins down
        // the right and bottom edges rather than more canvas.
        nice_plug_egui::EguiNiceSettings::new()
            .with_tile("Audio Graph")
            .with_resize_hint(
                ResizeHint::resizable()
                    .with_min_logical_size(LogicalSize::new(EDITOR_MIN_SIZE.0, EDITOR_MIN_SIZE.1)),
            ),
        app,
    )
}

#[cfg(test)]
mod command_tests {
    use super::*;

    /// Every published child identity and retained name reaches the canvas, including after replacement.
    #[test]
    fn refresh_carries_child_identities_to_the_canvas() {
        let wrapper = crate::Wrapper::default();
        let shared = wrapper.shared();
        let mut editor = WrapperEditor::new(shared.clone(), RepaintNotifier::new());
        editor.scanned = true;
        for generation in [1, 2] {
            let node = 7;
            let source = subhost_adapter::InstanceId {
                index: 0,
                generation,
            };
            let name = format!("Child {generation}");
            {
                let mut published = shared.try_view().unwrap();
                published.generation = generation;
                published.instances_by_node = vec![(node, source)];
                published.plugin_names = vec![(node, name.clone())];
            }
            editor.refresh();
            assert_eq!(editor.view.instances_by_node, vec![(node, source)]);
            assert_eq!(editor.view.plugin_names, vec![(node, name)]);
        }
    }

    /// A queued replacement cannot discard a document loaded after the user made that choice.
    #[test]
    fn replacement_is_bound_to_the_displayed_document() {
        let wrapper = crate::Wrapper::default();
        let shared = wrapper.shared();
        shared.retain_state("first", "first error".into(), 0);
        let first = shared.document_generation();
        shared.retain_state("second", "second error".into(), 0);
        shared.params().state.acknowledge(0);
        run(
            shared,
            &Status::default(),
            0,
            vec![Command::EditGraph(first, GraphEdit::Reset)],
        );
        assert_eq!(shared.restore_error().as_deref(), Some("second error"));
        let current = shared.document_generation();
        run(
            shared,
            &Status::default(),
            0,
            vec![Command::EditGraph(current, GraphEdit::Reset)],
        );
        assert!(shared.restore_error().is_none());
    }
}

#[cfg(test)]
mod key_tests {
    use super::{host_key, ours};
    use egui::Key;
    use plugin_host::Key as H;

    #[test]
    fn the_space_bar_reaches_the_daw() {
        // The whole point: this is the key that starts and stops the transport.
        assert!(!ours(Key::Space));
        assert_eq!(host_key(Key::Space), Some(H::Space));
    }

    #[test]
    fn letters_digits_and_function_keys_carry_their_own_value() {
        assert_eq!(host_key(Key::A), Some(H::Letter(b'A')));
        assert_eq!(host_key(Key::Z), Some(H::Letter(b'Z')));
        assert_eq!(host_key(Key::Num0), Some(H::Digit(b'0')));
        assert_eq!(host_key(Key::Num9), Some(H::Digit(b'9')));
        assert_eq!(host_key(Key::F1), Some(H::Function(1)));
        assert_eq!(host_key(Key::F12), Some(H::Function(12)));
    }

    #[test]
    fn keys_with_no_layout_independent_name_are_not_guessed() {
        // What a punctuation key produces moves with the keyboard layout.
        // Sending nothing is better than sending a keystroke the user did not
        // type.
        assert_eq!(host_key(Key::Semicolon), None);
        assert_eq!(host_key(Key::Backslash), None);
        // Past F24 there is nothing on the other side to map onto.
        assert_eq!(host_key(Key::F35), None);
    }

    #[test]
    fn the_keys_the_canvas_uses_stay_here() {
        for key in [Key::Escape, Key::Tab, Key::ArrowUp, Key::ArrowLeft] {
            assert!(ours(key), "{key:?} should not be forwarded");
        }
    }
}
