//! The node canvas.
//!
//! Drawing the canvas here keeps sockets, live values and inline node controls
//! in one layout and interaction model.
//!
//! Values and wires can be edited inline because they touch no native object.
//! Adding plugins, removing nodes, and replacing the document are deferred so
//! the main thread can update the graph and its native children together.

use audio_graph_engine::{DelayLineView, PortKey};
use std::path::PathBuf;

use audio_graph_engine::{
    Graph, NODE_WIDTH, NodeAction, NodeGroup, NodeId, NodeUi, PortType, Remove, catalogue,
};

use crate::config::SLOT_COUNT;
use crate::shared::GraphEdit;
/// Re-exported so the wrapper fills one in without naming two crates. It is
/// the engine's type: what a plugin node draws is the engine's business now.
pub use audio_graph_engine::InstanceView;
use egui::{Color32, Pos2, Rect, Sense, Stroke, Vec2};

/// What each kind of socket is painted.
///
/// A socket's type decides what may be plugged into it, and until it was
/// coloured the only way to find that out was to hover — or to try, and have
/// the link silently refused. Aux inputs get a colour of their own for the
/// same reason: a sidechain that looks like the main input is one people wire
/// into by mistake, and the mistake makes no sound.
mod socket {
    use egui::Color32;
    pub const AUDIO: Color32 = Color32::from_rgb(96, 170, 240);
    pub const AUX: Color32 = Color32::from_rgb(190, 130, 235);
    pub const PARAM: Color32 = Color32::from_rgb(128, 200, 120);
    pub const NOTE: Color32 = Color32::from_rgb(232, 176, 80);
}

/// The colour of one socket, and of the links leaving it.
fn socket_colour(port: &audio_graph_engine::Port) -> Color32 {
    match port.ty {
        PortType::Audio { .. } if port.aux => socket::AUX,
        PortType::Audio { .. } => socket::AUDIO,
        PortType::Param => socket::PARAM,
        PortType::Note => socket::NOTE,
    }
}

/// Vertical space between a node's top edge and its first port.
const PORT_TOP: f32 = 26.0;
const PORT_SPACING: f32 = 18.0;
const PORT_RADIUS: f32 = 5.0;
const GRID: f32 = 24.0;

/// A plugin module found on disk, offered in the add-node menu.
pub struct PluginEntry {
    /// The file name, extension and all — which is also how the user recognises
    /// it, since a module's own name is only knowable by loading it.
    pub name: String,
    /// A cached lowercase key avoids converting every file name on every frame of a search.
    pub search_name: String,
    pub format: plugin_host::Format,
    pub path: PathBuf,
    /// Whether the user pinned it to the top of the list. Carried on the entry
    /// rather than read from the config per row, because the menu draws every
    /// frame and the config is behind a lock.
    pub pinned: bool,
    /// Effect or instrument, as the scan cache has it — `Unknown` until this
    /// module has been opened once.
    pub kind: PluginKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginKind {
    Effect,
    Instrument,
    Unknown,
}

/// The add-node menu's width, and the height each of its two lists gets.
///
/// Fixed rather than fitted to the content, and the lists are given the height
/// whether or not they fill it: a menu that changed shape as the user switched
/// tabs, typed into the filter, or plugged in a plugin was a menu whose buttons
/// moved under the pointer.
const POPUP_WIDTH: f32 = 540.0;
const LIST_HEIGHT: f32 = 360.0;

/// Whether the plugin list in the add-node menu is split into FX and Instrument tabs.
///
/// When `true`, plugins are separated by category (Effect vs. Instrument).
/// When `false`, all plugins appear in a single unified list.
const PLUGIN_TABS: bool = true;

/// Which half of the plugin list the menu is showing.
///
/// Two tabs rather than a filter dropdown: a plugin is one or the other, the
/// user knows which they are after before they open the menu, and a tab keeps
/// the list one column wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PluginTab {
    Effect,
    Instrument,
}

impl PluginTab {
    /// Whether a plugin of `kind` belongs under this tab.
    ///
    /// `Unknown` — never opened, or it could not be opened — shows under both.
    /// The alternative is a plugin the user can see in no tab at all, which is
    /// worse than one shown under the wrong heading.
    fn shows(self, kind: PluginKind) -> bool {
        if !PLUGIN_TABS {
            return true;
        }
        matches!(
            (self, kind),
            (_, PluginKind::Unknown)
                | (PluginTab::Effect, PluginKind::Effect)
                | (PluginTab::Instrument, PluginKind::Instrument)
        )
    }
}

/// Something the canvas cannot do itself, because it loads a plugin or touches
/// a window — see the module comment on [`crate::editor`] for why that must not
/// happen inside a draw callback.
pub enum GraphAction {
    Edit(GraphEdit),
    OpenSubEditor(NodeId),
    CloseSubEditor(NodeId),
    /// Pin or unpin a module in the add-node menu. The canvas cannot do it
    /// itself because the answer outlives the frame: it is written to the
    /// config and it reorders the list the menu is reading.
    PinPlugin {
        path: PathBuf,
        pinned: bool,
    },
}

/// What the canvas needs to know about the world outside the graph.
pub struct GraphContext<'a> {
    pub epoch: u64,
    pub plugin_names: &'a [(NodeId, String)],
    pub instances_by_node: &'a [(NodeId, subhost_adapter::InstanceId)],
    /// What can be loaded, scanned from the plugin directories.
    pub plugins: &'a [PluginEntry],
    /// Indexed by instance number, so a plugin node can look itself up.
    pub instances: &'a [InstanceView],
    /// Availability hint; the main thread assigns the instance when it executes the edit.
    pub free_instance: Option<usize>,
    /// Slot index → the sub-plugin parameter it drives, for the ones that have
    /// one. Shown on slot nodes so the graph reads as "drive the filter cutoff"
    /// rather than as "drive slot 12".
    pub bindings: &'a [(usize, String, bool)],
    /// Whether the sub-plugin supports per-voice modulation.
    pub poly_modulation: bool,
    /// Why the graph on screen is not the graph being heard.
    pub error: Option<String>,
    /// The value each slot currently has after the graph has had its say.
    pub live: [f32; SLOT_COUNT],
    /// What each param output socket carried at the end of the last block.
    /// Empty until the program on screen is the one being heard.
    pub sockets: &'a [(crate::sockets::Socket, f64)],
    /// The sub-block size, the parameter resolution and the sample rate,
    /// which together define the delay time floors. The editor displays them
    /// and restricts control minimums; the audio thread also clamps them.
    pub quantum: u32,
    pub resolution: u32,
    pub sample_rate: f64,
    /// The last parameter moved in each instance's own window, by instance.
    pub touched: &'a [audio_graph_engine::Touch],
}

/// How far the canvas may be zoomed. Past the low end the text stops being
/// text; past the high end one node fills the window.
const ZOOM_RANGE: std::ops::RangeInclusive<f32> = 0.4..=2.0;

/// Canvas state that belongs to the view rather than to the patch.
pub struct GraphEditor {
    delay_lines: Vec<DelayLineView>,
    epoch: Option<u64>,
    pan: Vec2,
    /// Canvas scale. Applied to positions *and* to the style the nodes are
    /// drawn with, so a zoomed-out node is a smaller node rather than the same
    /// node with its text spilling out of it.
    ///
    /// Not part of the patch: two people opening the same project should each
    /// get their own view, the same way the pan is each their own.
    zoom: f32,
    /// The node being dragged and where inside it the pointer grabbed.
    dragging: Option<(NodeId, Vec2)>,
    /// An output port the user has picked up but not yet dropped, and which
    /// of the node's outputs it was.
    linking: Option<(NodeId, PortKey)>,
    /// Learning is tied to both the document node and its runtime occupant.
    /// See [`NodeUi::learning`].
    learning: Option<(NodeId, u64, u32)>,
    /// Where a right-click asked for a new node, in graph coordinates.
    add_at: Option<Pos2>,
    /// Where to draw the add-node menu, in screen coordinates. The place the
    /// node lands and the place the menu appears are the same for a
    /// right-click but not for the toolbar button, which wants its menu
    /// hanging off itself rather than out over the canvas.
    add_screen: Option<Pos2>,
    /// Filter text in the add-node menu's plugin list.
    plugin_filter: String,
    /// Which half of the plugin list is showing. Kept across openings of the
    /// menu: a user building a rack of effects opens it again for an effect.
    plugin_tab: PluginTab,
    /// Actions for the caller to carry out once the frame is over.
    actions: Vec<GraphAction>,
}

impl Default for GraphEditor {
    fn default() -> GraphEditor {
        GraphEditor {
            delay_lines: Vec::new(),
            epoch: None,
            pan: Vec2::ZERO,
            zoom: 1.0,
            dragging: None,
            linking: None,
            learning: None,
            add_at: None,
            add_screen: None,
            plugin_filter: String::new(),
            plugin_tab: PluginTab::Effect,
            actions: Vec::new(),
        }
    }
}

impl GraphEditor {
    /// Draw the canvas. Returns whether the graph was modified.
    pub fn ui(&mut self, ui: &mut egui::Ui, graph: &mut Graph, ctx: &GraphContext<'_>) -> bool {
        if self.epoch != Some(ctx.epoch) {
            self.epoch = Some(ctx.epoch);
            self.dragging = None;
            self.linking = None;
            self.learning = None;
            self.add_at = None;
            self.add_screen = None;
            self.actions.clear();
        }
        let mut changed = false;

        self.toolbar(ui, graph, ctx);

        let available = ui.available_size();
        let (canvas, response) = ui.allocate_exact_size(available, Sense::click_and_drag());
        let painter = ui.painter_at(canvas);
        painter.rect_filled(canvas, 4.0, ui.visuals().extreme_bg_color);

        // Ctrl+wheel zooms about the pointer: whatever is under the cursor
        // stays under it, which is what makes zooming feel like moving closer
        // rather than like the patch sliding away.
        //
        // `zoom_delta`, not the scroll delta: egui takes the wheel away from
        // scrolling the moment ctrl is held and hands it over as a zoom factor
        // instead, so the scroll delta this first read was always zero. It has
        // applied the exponential already — a notch is the same proportion at
        // every scale — and a trackpad pinch arrives the same way.
        //
        // Asked of the pointer rather than of the canvas `Response`: over a
        // node it is the node's own widgets that are hovered, and that is
        // where zooming has to work most of all.
        if let Some(pointer) = ui
            .ctx()
            .pointer_latest_pos()
            .filter(|p| canvas.contains(*p))
        {
            let step = ui.input(|i| i.zoom_delta());
            if step != 1.0 {
                let before = self.zoom;
                self.zoom = (before * step).clamp(*ZOOM_RANGE.start(), *ZOOM_RANGE.end());
                // The graph point under the pointer must not move:
                //   pointer = canvas.min + pan + graph * zoom
                let anchor = pointer - canvas.min - self.pan;
                self.pan -= anchor * (self.zoom / before - 1.0);
            }
        }
        let zoom = self.zoom;

        // Panning the background moves the view, not the patch, so node
        // positions stay meaningful when the window is resized.
        if (response.dragged_by(egui::PointerButton::Primary)
            || response.dragged_by(egui::PointerButton::Middle))
            && self.dragging.is_none()
            && self.linking.is_none()
        {
            self.pan += response.drag_delta();
        }

        self.grid(&painter, canvas);

        // Links are drawn under the nodes but their endpoints are not known
        // until the nodes have been laid out. egui answers that with a
        // placeholder shape that can be filled in later, which is cheaper and
        // more honest than drawing from the previous frame's geometry.
        let link_layer = painter.add(egui::Shape::Noop);

        let origin = canvas.min + self.pan;
        let mut ports: Vec<Placed> = Vec::with_capacity(graph.nodes.len());
        let mut to_remove: Option<NodeId> = None;
        let mut to_connect: Option<(NodeId, PortKey, NodeId, PortKey)> = None;
        let mut to_disconnect: Option<(NodeId, PortKey)> = None;

        DelayLineView::refresh(&mut self.delay_lines, graph);
        for index in 0..graph.nodes.len() {
            let id = graph.nodes[index].id;
            let pos =
                origin + Vec2::new(graph.nodes[index].pos[0], graph.nodes[index].pos[1]) * zoom;
            let outcome = self.node(ui, canvas, graph, index, pos, ctx);

            changed |= outcome.changed;
            if outcome.remove {
                to_remove = Some(id);
            }
            if let Some(input) = outcome.clicked_input {
                match self.linking.take() {
                    Some((from, from_port)) => to_connect = Some((from, from_port, id, input)),
                    // Clicking a connected input with nothing in hand takes the
                    // link off, which is the same gesture as making one and so
                    // needs no separate control.
                    None => to_disconnect = Some((id, input)),
                }
            }
            if let Some(output) = outcome.clicked_output {
                self.linking = Some((id, output));
            }
            ports.push(Placed {
                id,
                outputs: outcome.output_ports,
                output_colours: outcome.output_colours,
                inputs: outcome.input_ports,
            });
        }

        // Drawing the links, now that every node has been placed.
        let mut shapes: Vec<egui::Shape> = Vec::with_capacity(graph.links.len() + 1);
        for link in &graph.links {
            let from = ports.iter().find(|p| p.id == link.from.node);
            let to = ports.iter().find(|p| p.id == link.to.node);
            if let (Some(from), Some(to)) = (from, to)
                && let Some(&source) = from
                    .outputs
                    .iter()
                    .find(|(key, _)| *key == link.from.port)
                    .map(|(_, position)| position)
                && let Some(&target) = to
                    .inputs
                    .iter()
                    .find(|(key, _)| *key == link.to.port)
                    .map(|(_, position)| position)
            {
                let colour = from
                    .output_colours
                    .iter()
                    .find(|(key, _)| *key == link.from.port)
                    .map(|(_, colour)| *colour)
                    .unwrap_or_else(|| ui.visuals().weak_text_color());
                shapes.push(link_shape(source, target, colour.gamma_multiply(0.85)));
            }
        }
        if let Some((from, from_port)) = self.linking
            && let Some(node) = ports.iter().find(|p| p.id == from)
            && let Some(&source) = node
                .outputs
                .iter()
                .find(|(key, _)| *key == from_port)
                .map(|(_, position)| position)
            && let Some(pointer) = ui.ctx().pointer_latest_pos()
        {
            shapes.push(link_shape(
                source,
                pointer,
                ui.visuals().selection.stroke.color,
            ));
        }
        painter.set(link_layer, egui::Shape::Vec(shapes));

        if let Some(id) = to_remove {
            self.actions
                .push(GraphAction::Edit(GraphEdit::RemoveNode(id)));
        }
        if let Some((from, from_port, to, input)) = to_connect {
            graph.connect(from, from_port, to, input);
            changed = true;
        }
        if let Some((to, input)) = to_disconnect {
            changed |= graph.source_of(to, input).is_some();
            graph.disconnect(to, input);
        }

        // Dropping a half-made link on empty canvas abandons it, which is what
        // every other node editor does and therefore what the hand expects.
        if response.clicked() {
            self.linking = None;
            self.add_at = None;
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.linking = None;
        }

        if response.secondary_clicked()
            && let Some(pointer) = ui.ctx().pointer_latest_pos()
        {
            self.add_at =
                Some(Pos2::ZERO + (pointer - self.pan - canvas.min.to_vec2()).to_vec2() / zoom);
            self.add_screen = Some(pointer);
        }
        changed |= self.add_menu(ui, canvas, graph, ctx);

        changed
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, graph: &mut Graph, ctx: &GraphContext<'_>) {
        ui.horizontal(|ui| {
            ui.heading("Graph");
            ui.weak(format!("{} nodes", graph.nodes.len()));
            let add = ui.button("Add node");
            if add.clicked() {
                // Somewhere visible whatever the pan is.
                self.add_at = Some(Pos2::new(40.0, 40.0) - self.pan);
                // Under the button that opened it, so the menu appears where
                // the eye already is rather than off across the canvas.
                let mut screen_pos = add.rect.left_bottom();
                screen_pos.y += 5.0;
                self.add_screen = Some(screen_pos);
            }
            if ui.button("Centre").clicked() {
                self.pan = Vec2::ZERO;
                self.zoom = 1.0;
            }
            // Both an indicator and the way back: ctrl+wheel is not a gesture
            // anyone finds unless they already expect it to be there.
            if ui
                .button(format!("{:.0}%", self.zoom * 100.0))
                .on_hover_text("ctrl+wheel over the canvas to zoom — click to go back to 100%")
                .clicked()
            {
                self.zoom = 1.0;
            }
            if ui
                .button("Reset")
                .on_hover_text("back to audio in -> audio out")
                .clicked()
            {
                self.actions.push(GraphAction::Edit(GraphEdit::Reset));
            }
            if !graph.is_empty()
                && ui
                    .button("Clear")
                    .on_hover_text("delete every node — nothing drawn means silence")
                    .clicked()
            {
                self.actions.push(GraphAction::Edit(GraphEdit::Clear));
            }
        });
        ui.weak(
            "right-click the canvas to add a node · drag an output onto an input to connect \
             · click a connected input to disconnect",
        );
        if let Some(error) = &ctx.error {
            // The last program that compiled is still running, so this is a
            // warning about what is *not* being heard, not a failure.
            ui.colored_label(
                Color32::from_rgb(220, 150, 60),
                format!("not applied: {error} — the previous graph is still running"),
            );
        }
    }

    fn grid(&self, painter: &egui::Painter, canvas: Rect) {
        let step = (GRID * self.zoom).max(6.0);
        let stroke = Stroke::new(1.0, Color32::from_gray(60).gamma_multiply(0.5));
        let offset = Vec2::new(self.pan.x.rem_euclid(step), self.pan.y.rem_euclid(step));
        let mut x = canvas.min.x + offset.x - step;
        while x < canvas.max.x {
            painter.vline(x, canvas.y_range(), stroke);
            x += step;
        }
        let mut y = canvas.min.y + offset.y - step;
        while y < canvas.max.y {
            painter.hline(canvas.x_range(), y, stroke);
            y += step;
        }
    }

    /// Draw one node and report what the user did to it.
    fn node(
        &mut self,
        ui: &mut egui::Ui,
        canvas: Rect,
        graph: &mut Graph,
        index: usize,
        pos: Pos2,
        ctx: &GraphContext<'_>,
    ) -> NodeOutcome {
        let id = graph.nodes[index].id;
        let mut outcome = NodeOutcome::default();

        let inputs = graph.nodes[index].kind.input_ports();
        let outputs = graph.nodes[index].kind.output_ports();
        let zoom = self.zoom;
        let width = NODE_WIDTH * zoom;
        let body = Rect::from_min_size(pos, Vec2::new(width, 0.0));
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                // Without a salt of its own, every node's contents land in the
                // same id namespace: two nodes of a kind then share one combo
                // box's open/closed state and one button's click, and the
                // second one drawn wins. Node id makes each node its own world.
                .id_salt(("graph-node", ctx.epoch, id))
                // The Ui's background covers its measured frame and sits behind
                // its controls, so empty space moves the node without taking
                // clicks or value drags away from those controls.
                .sense(Sense::click_and_drag())
                .max_rect(Rect::from_min_size(body.min, Vec2::new(width, 4000.0)))
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        // Clipped to the canvas so a node dragged off the edge does not paint
        // over the panels around it.
        child.set_clip_rect(canvas);
        // Zooming the *style* rather than only the geometry is what makes a
        // zoomed node a smaller node instead of the same node with its text
        // hanging out of it.
        let mut style = audio_graph_engine::node_style(ui.style());
        // Labels are part of the node's drag surface, not text-selection targets.
        style.interaction.selectable_labels = false;
        child.set_style(zoomed_style(&style, zoom));

        // A socket's circle is painted on the node's edge, centred on it, so
        // the outer half of it lies over the node's own contents. Anything
        // narrower than the whole circle leaves a socket name with a hole
        // punched through it. `Frame::group` hardcodes 6 and does not scale
        // with the zoom, which is the other half of the same problem.
        let margin = PORT_RADIUS * 2.0 * zoom;
        let frame = egui::Frame::group(ui.style())
            .inner_margin(egui::Margin::same(margin.round().clamp(1.0, 127.0) as i8))
            .fill(ui.visuals().panel_fill)
            .stroke(Stroke::new(
                1.0,
                ui.visuals().widgets.noninteractive.bg_stroke.color,
            ));

        // Where each socket's row ended up, so the circles can be painted on
        // the node's edge at exactly the height of the row beside them. A row
        // is now a socket *and* the control that stands in for it, so this is
        // also what keeps the circle centred on a two-line control.
        let mut input_rows: Vec<f32> = Vec::with_capacity(inputs.len());
        let mut output_rows: Vec<f32> = Vec::with_capacity(outputs.len());

        // Which inputs already have a link, worked out before the closure
        // borrows the graph mutably. A fed socket is one whose fallback
        // control has nothing left to say, and greying it out where it sits
        // says so better than a line of prose under the node.
        let connected: Vec<bool> = (0..inputs.len())
            .map(|i| graph.source_of(id, inputs[i].key).is_some())
            .collect();
        // And what each of them is carrying: the value at the other end of the
        // link, which is exactly what the node reads in place of its own.
        let arriving: Vec<Option<f64>> = (0..inputs.len())
            .map(|i| {
                let from = graph.source_of(id, inputs[i].key)?;
                ctx.sockets
                    .iter()
                    .find(|&&(socket, _)| socket == (from.node, from.port))
                    .map(|&(_, value)| value)
            })
            .collect();

        let context = || node_ui(ctx, id, self.learning, &arriving, &self.delay_lines);
        let title = graph.nodes[index].kind.ui_title(&context());

        // What the node's own controls asked the wrapper for, and which socket
        // the user asked to take away. Both are carried out after the closure
        // has given the graph back.
        let mut actions: Vec<NodeAction> = Vec::new();
        let mut dropped: Option<PortKey> = None;
        let mut dropped_output: Option<PortKey> = None;

        let response = frame.show(&mut child, |ui| {
            ui.set_width(width - 2.0 * margin);
            let plugin = matches!(
                graph.nodes[index].kind,
                audio_graph_engine::NodeKind::Plugin(_)
            );
            let mut controls = |ui: &mut egui::Ui| {
                // Only worth offering where it changes anything: a node
                // with no output is already compiled.
                if !outputs.is_empty() {
                    let on = &mut graph.nodes[index].always_on;
                    // Framed in both states. A `toggle_value` that is off
                    // draws as bare text, which does not read as a control
                    // until the pointer hovers over it.
                    if ui
                        .add(
                            egui::Button::new("always on")
                                .small()
                                .selected(*on)
                                .frame(true)
                                .frame_when_inactive(true),
                        )
                        .on_hover_text(
                            "run this node even with nothing wired to its output \
                             — for analysers",
                        )
                        .clicked()
                    {
                        *on = !*on;
                        outcome.changed = true;
                    }
                }
                let mut cx = context();
                outcome.changed |= graph.nodes[index].kind.title_controls(ui, &mut cx);
                actions.append(&mut cx.actions);
            };
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // Delete sits on the outside because it is the one that
                    // cannot be taken back, and because that is where every
                    // window has put it for thirty years.
                    if ui
                        .small_button("x")
                        .on_hover_text("delete this node")
                        .clicked()
                    {
                        outcome.remove = true;
                    }
                    if !plugin {
                        controls(ui);
                    }
                    // Truncation keeps the title one line tall; the
                    // tooltip retains the full name.
                    let rest = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
                    ui.allocate_ui_with_layout(
                        rest,
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(&title).strong())
                                    .truncate()
                                    .selectable(false),
                            )
                            .on_hover_text(&title);
                        },
                    );
                });
            });
            if plugin {
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        controls(ui);
                    });
                });
            }
            ui.separator();

            // The node's own settings sit directly under the title, and
            // nothing below them moves when they change. They used to sit
            // between the sockets, which was fine while only the inputs could
            // grow — now that outputs can too, a drop-down that slides up and
            // down as sockets are added is a control you have to find again
            // every time.
            let body = ui.scope(|ui| {
                let pending = graph.pending_link_count(id);
                if pending > 0 {
                    ui.label(format!("{pending} connection(s) awaiting ports"));
                    if ui.small_button("Discard unavailable connections").clicked() {
                        graph.discard_pending_links(id);
                        outcome.changed = true;
                    }
                }
                let mut cx = context();
                let changed = graph.nodes[index].kind.controls(ui, &mut cx);
                actions.append(&mut cx.actions);
                changed
            });
            outcome.changed |= body.inner;
            // Measured rather than asked, because only the node knows whether
            // it drew anything and a separator over nothing is a line across
            // an empty node.
            let drew_body = body.response.rect.height() > 1.0;
            let add_output_label = graph.nodes[index].kind.add_output_label();
            if drew_body && (!outputs.is_empty() || add_output_label.is_some()) {
                ui.separator();
            }

            // Outputs above inputs, the way Blender's nodes read: what this
            // node produces first, what it needs after. The names are here
            // rather than only in a tooltip because a socket you have to hover
            // to identify is one you get wrong before you ever hover it.
            for (i, port) in outputs.iter().enumerate() {
                let row = ui
                    .horizontal(|ui| {
                        // Right to left, so the name is against the socket and
                        // the control sits beside it rather than adrift in the
                        // middle of the node. The remove button is placed
                        // first for the same reason it is on an input row: it
                        // takes its width before the control is offered what
                        // is left.
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(port.name.as_ref());
                            if remove_button(ui, port.remove, "remove this output") {
                                dropped_output = Some(port.key);
                            }
                            if let Ok(port_index) = u8::try_from(i) {
                                let mut cx = context();
                                outcome.changed |= graph.nodes[index]
                                    .kind
                                    .output_control(ui, port_index, &mut cx);
                                actions.append(&mut cx.actions);
                            }
                        });
                    })
                    .response
                    .rect;
                output_rows.push(row.center().y);
            }

            // The button that makes more of them, under the sockets it adds
            // to, and against the same edge: an output row runs to the right,
            // so the button that grows the list does too.
            //
            // "+" rather than "+ out": what it adds is the row it sits under,
            // and the word was the wider half of a button nobody needs to read
            // twice. The name it would have carried is the tooltip.
            if let Some(label) = add_output_label {
                // Inside a `horizontal`, not a bare `with_layout`. The node's
                // ui is given four thousand pixels of height to lay out in, and
                // a right-to-left layout asked to centre in that takes all of
                // it: the node grew a blank column taller than the canvas.
                // `horizontal` is what shrinks the row back to its content.
                let clicked = ui
                    .horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.small_button("+").on_hover_text(label).clicked()
                        })
                        .inner
                    })
                    .inner;
                if clicked {
                    graph.add_output(id);
                    outcome.changed = true;
                }
            }

            let add_label = graph.nodes[index].kind.add_input_label();
            if (!outputs.is_empty() || add_output_label.is_some() || drew_body)
                && (!inputs.is_empty() || add_label.is_some())
            {
                ui.separator();
            }

            for (i, port) in inputs.iter().enumerate() {
                let wired = connected.get(i).copied().unwrap_or(false);
                let row = ui
                    .horizontal(|ui| {
                        // Right to left, like the title bar and for the same
                        // reason: the remove button takes its width first, and
                        // what is left is what the control may have. A control
                        // that asks `available_width` then gets an honest
                        // answer, rather than one that ignores the button and
                        // runs under it.
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            // Outside whatever `input_control` disabled, on
                            // purpose: a socket with a link in it is still one
                            // you may want gone, and taking it away is exactly
                            // what cuts the link.
                            if remove_button(ui, port.remove, "remove this input") {
                                dropped = Some(port.key);
                            }
                            let rest =
                                egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
                            ui.allocate_ui_with_layout(
                                rest,
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.label(port.name.as_ref());
                                    if let Ok(port_index) = u8::try_from(i) {
                                        let mut cx = context();
                                        outcome.changed |= graph.nodes[index]
                                            .kind
                                            .input_control(ui, port_index, wired, &mut cx);
                                        actions.append(&mut cx.actions);
                                    }
                                },
                            );
                        });
                    })
                    .response
                    .rect;
                input_rows.push(row.center().y);
            }

            // The last row, under the sockets it makes more of, and left
            // against the edge its sockets are on.
            if let Some(label) = add_label
                && ui.small_button("+").on_hover_text(label).clicked()
            {
                graph.add_input(id);
                outcome.changed = true;
            }
        });

        if let Some(port) = dropped {
            outcome.changed |= graph.remove_input(id, port);
        }
        if let Some(port) = dropped_output {
            outcome.changed |= graph.remove_output(id, port);
        }
        for action in actions {
            self.actions.push(match action {
                NodeAction::OpenSubEditor(instance) => GraphAction::OpenSubEditor(instance),
                NodeAction::CloseSubEditor(instance) => GraphAction::CloseSubEditor(instance),
                // Learning is the canvas's own state, not something the
                // wrapper has to do.
                NodeAction::Learn(node) => {
                    if let Some((_, instance)) =
                        ctx.instances_by_node.iter().find(|(id, _)| *id == node)
                    {
                        let since = ctx
                            .touched
                            .get(instance.index as usize)
                            .map_or(0, |touch| touch.edit);
                        self.learning = Some((node, instance.generation, since));
                    }
                    continue;
                }
                NodeAction::StopLearning => {
                    self.learning = None;
                    continue;
                }
            });
        }

        let rect = response.response.rect;
        let drag = child.response();

        if (drag.drag_started_by(egui::PointerButton::Primary)
            || drag.drag_started_by(egui::PointerButton::Middle))
            && let Some(pointer) = ui.input(|i| i.pointer.press_origin())
        {
            self.dragging = Some((id, pointer - rect.min));
        }
        if let Some((dragged, grab)) = self.dragging
            && dragged == id
        {
            if drag.dragged()
                && let Some(pointer) = ui.ctx().pointer_latest_pos()
            {
                let target = (pointer - grab - self.pan - canvas.min.to_vec2()) / zoom;
                graph.nodes[index].pos = [target.x, target.y];
                // A moved node is a changed patch — it has to be saved — but it
                // compiles to exactly the same program, so recompiling is
                // wasted work. Positions are handled by the caller's save, not
                // by `changed`.
            }
            if drag.drag_stopped() {
                self.dragging = None;
                // Reported as a change so the new position is saved. It
                // compiles to an identical program, so the recompile it also
                // triggers is one wasted pass at the end of a drag rather than
                // one per frame during it.
                outcome.changed = true;
            }
        }

        // Ports, painted on the node's edges at the height of their rows.
        let painter = ui.painter_at(canvas);
        for (i, port) in inputs.iter().enumerate() {
            let y = input_rows
                .get(i)
                .copied()
                .unwrap_or(rect.min.y + (PORT_TOP + i as f32 * PORT_SPACING) * zoom);
            let centre = Pos2::new(rect.min.x, y);
            let connected = graph.source_of(id, inputs[i].key).is_some();
            let socket = Socket {
                colour: socket_colour(port),
                connected,
                name: &format!("{} ({})", port.name, port.ty.label()),
            };
            if self.port(
                ui,
                &painter,
                (ctx.epoch, id, false, port.key),
                centre,
                socket,
            ) {
                outcome.clicked_input = Some(port.key);
            }
            outcome.input_ports.push((port.key, centre));
        }
        for (i, port) in outputs.iter().enumerate() {
            let y = output_rows
                .get(i)
                .copied()
                .unwrap_or(rect.min.y + (PORT_TOP + i as f32 * PORT_SPACING) * zoom);
            let centre = Pos2::new(rect.max.x, y);
            let connected = graph
                .links
                .iter()
                .any(|l| l.from.node == id && l.from.port == port.key);
            let colour = socket_colour(port);
            let socket = Socket {
                colour,
                connected,
                name: &format!("{} ({})", port.name, port.ty.label()),
            };
            let key = (ctx.epoch, id, true, port.key);
            if self.port(ui, &painter, key, centre, socket) {
                outcome.clicked_output = Some(port.key);
            }
            // The link takes the colour of the socket it leaves, so a cable can
            // be followed across a crowded canvas without tracing it.
            outcome.output_ports.push((port.key, centre));
            outcome.output_colours.push((port.key, colour));
        }

        outcome
    }

    /// One port circle. Returns whether it was clicked.
    fn port(
        &self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        // Keyed on identity rather than on position, because a port's position changes
        // every frame of a drag and two of them can land on the same pixel.
        which: (u64, NodeId, bool, PortKey),
        centre: Pos2,
        socket: Socket<'_>,
    ) -> bool {
        let Socket {
            colour,
            connected,
            name,
        } = socket;
        let radius = PORT_RADIUS * self.zoom;
        let hit = Rect::from_center_size(centre, Vec2::splat(radius * 3.0));
        let response = ui.interact(hit, ui.id().with(("port", which)), Sense::click());
        // The colour says what the socket takes; filled against hollow says
        // whether anything is in it. Two facts, two channels — dimming the
        // colour to mean "empty" would have made them one.
        if connected {
            painter.circle_filled(centre, radius, colour);
        } else {
            painter.circle(
                centre,
                radius,
                ui.visuals().extreme_bg_color,
                Stroke::new(1.6, colour),
            );
        }
        if response.hovered() {
            painter.circle_stroke(
                centre,
                radius + 2.5,
                Stroke::new(1.0, ui.visuals().strong_text_color()),
            );
            response.clone().on_hover_text(name);
        }
        response.clicked()
    }

    /// The "add a node" menu, shown wherever the user asked for it.
    fn add_menu(
        &mut self,
        ui: &mut egui::Ui,
        canvas: Rect,
        graph: &mut Graph,
        ctx: &GraphContext<'_>,
    ) -> bool {
        let Some(at) = self.add_at else { return false };
        let mut added = false;
        let mut close = false;

        egui::Area::new(ui.id().with("add-node"))
            .order(egui::Order::Foreground)
            .fixed_pos(
                self.add_screen
                    .unwrap_or(canvas.min + at.to_vec2() * self.zoom + self.pan),
            )
            .show(ui.ctx(), |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    // Two columns, each scrolling on its own: the built-in
                    // nodes are a fixed list one learns by heart, the plugins
                    // are however many are installed, and scrolling one to the
                    // bottom should not push the other out of reach.
                    ui.set_width(POPUP_WIDTH);
                    let mut chosen: Option<PathBuf> = None;
                    let mut pin: Option<(PathBuf, bool)> = None;

                    ui.columns(2, |cols| {
                        let ui = &mut cols[0];
                        ui.strong("Node");
                        list_area(ui, "add-kind", |ui| {
                            ui.weak("Delay");
                            ui.horizontal_wrapped(|ui| {
                                // A wrapped row leaves no gap between lines
                                // unless asked: square it with the gap
                                // between buttons.
                                ui.spacing_mut().item_spacing.y = ui.spacing().item_spacing.x;
                                for (label, ty) in [
                                    ("Audio delay", PortType::STEREO),
                                    ("Param delay", PortType::Param),
                                ] {
                                    if ui
                                        .add_enabled(
                                            graph.remaining_node_ids() >= 2,
                                            egui::Button::new(label),
                                        )
                                        .on_disabled_hover_text(
                                            "Adding a delay requires space for two nodes.",
                                        )
                                        .clicked()
                                    {
                                        added = graph.try_add_delay(ty, [at.x, at.y]).is_some();
                                        close = added;
                                    }
                                }
                            });

                            // Wrapped rather than one per row, and under a
                            // heading per kind of wire: the flat list had
                            // grown past the point where a reader could
                            // find anything in it without reading all of
                            // it, and "which sort of thing is this" is the
                            // question being asked while the menu is open.
                            let entries = catalogue();
                            for group in NodeGroup::ALL {
                                // A group with nothing in it — as `Plugin`
                                // and the delays are, being added elsewhere
                                // — gets no heading rather than an empty
                                // one.
                                if !entries.iter().any(|(g, _, _)| *g == group) {
                                    continue;
                                }
                                ui.weak(group.label());
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.y = ui.spacing().item_spacing.x;
                                    for (g, label, kind) in &entries {
                                        if *g != group {
                                            continue;
                                        }
                                        if ui
                                            .add_enabled(
                                                graph.remaining_node_ids() > 0,
                                                egui::Button::new(*label),
                                            )
                                            .on_disabled_hover_text(
                                                "No more nodes can be added to this document.",
                                            )
                                            .clicked()
                                        {
                                            added =
                                                graph.try_add(kind.clone(), [at.x, at.y]).is_some();
                                            close = added;
                                        }
                                    }
                                });
                            }
                        });

                        let ui = &mut cols[1];
                        ui.strong("Plugin");
                        match ctx.free_instance.filter(|_| graph.remaining_node_ids() > 0) {
                            Some(_) => {
                                ui.horizontal(|ui| {
                                    ui.label("filter");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.plugin_filter)
                                            .desired_width(f32::INFINITY),
                                    );
                                });
                                // Under the filter rather than over it: the
                                // filter applies to both tabs, and typing is
                                // what the user does first.
                                if PLUGIN_TABS {
                                    ui.horizontal(|ui| {
                                        for (tab, label) in [
                                            (PluginTab::Effect, "FX"),
                                            (PluginTab::Instrument, "Instrument"),
                                        ] {
                                            ui.selectable_value(&mut self.plugin_tab, tab, label);
                                        }
                                    });
                                }
                                let needle = self.plugin_filter.to_lowercase();
                                let tab = self.plugin_tab;
                                list_area(ui, "add-plugin", |ui| {
                                    // Padded so a long name never runs
                                    // under the scrollbar.
                                    egui::Frame::new()
                                        .inner_margin(egui::Margin::symmetric(10, 0))
                                        .show(ui, |ui| {
                                            let mut shown = 0usize;
                                            for entry in ctx.plugins {
                                                if !tab.shows(entry.kind) {
                                                    continue;
                                                }
                                                // The format is searchable too, so
                                                // typing "clap" narrows the list to
                                                // one format without a separate
                                                // control.
                                                if !needle.is_empty()
                                                    && !entry.search_name.contains(&needle)
                                                    && !entry.format.tag().contains(needle.as_str())
                                                {
                                                    continue;
                                                }
                                                match plugin_row(ui, entry) {
                                                    RowHit::Load => {
                                                        chosen = Some(entry.path.clone());
                                                    }
                                                    RowHit::TogglePin => {
                                                        pin = Some((
                                                            entry.path.clone(),
                                                            !entry.pinned,
                                                        ));
                                                    }
                                                    RowHit::Nothing => {}
                                                }
                                                shown += 1;
                                            }
                                            if shown == 0 {
                                                ui.weak("nothing here");
                                            }
                                        });
                                });
                            }
                            None => {
                                ui.weak(if graph.remaining_node_ids() == 0 {
                                    "This document has reached its node limit."
                                } else {
                                    "no free instance — the wrapper is full"
                                });
                                // Nothing to list, but the menu keeps its shape.
                                ui.allocate_space(egui::vec2(0.0, LIST_HEIGHT));
                            }
                        }
                    });

                    if let Some(path) = chosen {
                        self.actions.push(GraphAction::Edit(GraphEdit::AddPlugin {
                            path,
                            pos: [at.x, at.y],
                        }));
                        close = true;
                    }

                    if let Some((path, pinned)) = pin {
                        self.actions.push(GraphAction::PinPlugin { path, pinned });
                    }

                    ui.separator();
                    if ui.button("cancel").clicked() {
                        close = true;
                    }
                });
            });

        if close {
            self.add_at = None;
            self.plugin_filter.clear();
        }
        added
    }

    /// Actions the caller has to carry out after the frame.
    pub fn take_actions(&mut self) -> Vec<GraphAction> {
        std::mem::take(&mut self.actions)
    }
}

/// The button that takes a socket away, on the row of the socket it takes.
///
/// A socket whose group has none to spare keeps the button, greyed. Leaving it
/// out instead would move every other control on that row by its width, and it
/// would do so on the click that took the second-to-last socket away — so the
/// row under the pointer shifts at the moment the pointer is being used on it,
/// and the next click lands on whatever slid into the gap.
///
/// `what` is the tooltip for a button that works; the greyed one says why it
/// does not, which is the same answer for every group that has one.
fn remove_button(ui: &mut egui::Ui, remove: Remove, what: &str) -> bool {
    match remove {
        Remove::None => false,
        Remove::Offered => ui.small_button("x").on_hover_text(what).clicked(),
        Remove::Held => {
            ui.add_enabled(false, egui::Button::new("x").small())
                .on_disabled_hover_text("the last of these stays");
            false
        }
    }
}

/// One of the menu's two lists: a scrolling area of a fixed size.
///
/// Fixed in both directions. Left to fit its content, the height moved with
/// whatever was in it and the scrollbar sat wherever the widest row ended
/// rather than at the column's edge.
fn list_area(ui: &mut egui::Ui, salt: &str, add: impl FnOnce(&mut egui::Ui)) {
    let size = egui::vec2(ui.available_width(), LIST_HEIGHT);
    ui.allocate_ui(size, |ui| {
        egui::ScrollArea::vertical()
            .id_salt(salt)
            .auto_shrink([false, false])
            .show(ui, add);
    });
}

/// What clicking somewhere in a plugin's row asked for.
#[derive(PartialEq, Eq)]
enum RowHit {
    Nothing,
    /// The row itself: load this plugin.
    Load,
    /// The star at its right end: pin it, or unpin it if it was pinned.
    TogglePin,
}

/// One plugin in the add-node menu's list.
///
/// The format tag leads the row at a fixed width so every name starts at the
/// same x: trailing tags left the names ragged, and a name too long for the
/// column wraps under itself rather than pushing its tag off the edge. The pin
/// is at the far right, out of the path of the click that loads the plugin.
fn plugin_row(ui: &mut egui::Ui, entry: &PluginEntry) -> RowHit {
    const TAG_WIDTH: f32 = 38.0;
    const PIN_WIDTH: f32 = 18.0;

    // A point over `small`: small alone read as a footnote next to the name.
    let tag_size = egui::TextStyle::Small.resolve(ui.style()).size + 1.0;

    let width = ui.available_width();
    // Reserved now, painted once the row's height is known — a hover
    // highlight has to go behind text that has not been laid out yet.
    let bg = ui.painter().add(egui::Shape::Noop);
    let mut pinned = None;
    let response = ui
        .allocate_ui_with_layout(
            egui::vec2(width, 0.0),
            egui::Layout::left_to_right(egui::Align::TOP),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let line = ui.text_style_height(&egui::TextStyle::Body);
                ui.add_sized(
                    [TAG_WIDTH, line],
                    egui::Label::new(
                        egui::RichText::new(entry.format.tag())
                            .weak()
                            .size(tag_size),
                    )
                    .selectable(false),
                );
                // The pin is placed before the name and laid out from the right,
                // so that the name — the one part that wraps — is what gives on
                // a narrow column.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    let star = if entry.pinned { "★" } else { "☆" };
                    let pin = ui.add_sized(
                        [PIN_WIDTH, line],
                        egui::Button::new(egui::RichText::new(star).size(tag_size)).frame(false),
                    );
                    // Unpinned stars are drawn on every row, so say what they do
                    // rather than leaving a column of decoration.
                    let pin = pin.on_hover_text(if entry.pinned {
                        "unpin"
                    } else {
                        "pin to the top"
                    });
                    pinned = Some(pin.clicked());
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::TOP), |ui| {
                        ui.add(egui::Label::new(&entry.name).wrap().selectable(false));
                    });
                });
            },
        )
        .response
        .interact(Sense::click());

    if response.hovered() {
        ui.painter().set(
            bg,
            egui::Shape::rect_filled(
                response.rect,
                ui.visuals().widgets.hovered.corner_radius,
                ui.visuals().widgets.hovered.weak_bg_fill,
            ),
        );
    }

    // The pin wins: it sits inside the row, so a click on it is a click on the
    // row too, and loading the plugin is not what the user asked for.
    if pinned == Some(true) {
        RowHit::TogglePin
    } else if response.clicked() {
        RowHit::Load
    } else {
        RowHit::Nothing
    }
}

/// The facts a node's own controls are handed.
///
/// Built fresh at each call rather than once per node, because it also carries
/// what those controls asked the wrapper to do and every caller drains its own
/// — a node's title bar, its body and each of its socket rows are three
/// separate asks.
fn node_ui<'a>(
    ctx: &'a GraphContext<'a>,
    node: NodeId,
    learning: Option<(NodeId, u64, u32)>,
    inputs: &'a [Option<f64>],
    delay_lines: &'a [DelayLineView],
) -> NodeUi<'a> {
    NodeUi {
        node,
        delay_lines,
        plugin_name: ctx
            .plugin_names
            .iter()
            .find(|(id, _)| *id == node)
            .map(|(_, name)| name.as_str()),
        instance: ctx
            .instances_by_node
            .iter()
            .find(|(id, _)| *id == node)
            .map(|(_, instance)| *instance),
        inputs,
        touched: ctx.touched,
        learning,
        slot_count: SLOT_COUNT,
        bindings: ctx.bindings,
        live: &ctx.live,
        poly_modulation: ctx.poly_modulation,
        quantum: ctx.quantum,
        resolution: ctx.resolution,
        sample_rate: ctx.sample_rate,
        instances: ctx.instances,
        actions: Vec::new(),
    }
}

/// One socket, as far as painting it is concerned.
struct Socket<'a> {
    colour: Color32,
    connected: bool,
    /// The long form, with the type in it — the tooltip. The short name is
    /// drawn inside the node, beside the circle.
    name: &'a str,
}

/// Where one node's sockets ended up on screen, for the links to find.
struct Placed {
    id: NodeId,
    outputs: Vec<(PortKey, Pos2)>,
    /// One per output, so a link can take the colour of the socket it leaves.
    output_colours: Vec<(PortKey, Color32)>,
    inputs: Vec<(PortKey, Pos2)>,
}

/// What one node's frame reported back.
#[derive(Default)]
struct NodeOutcome {
    changed: bool,
    remove: bool,
    clicked_input: Option<PortKey>,
    clicked_output: Option<PortKey>,
    output_ports: Vec<(PortKey, Pos2)>,
    output_colours: Vec<(PortKey, Color32)>,
    input_ports: Vec<(PortKey, Pos2)>,
}

/// `base` with every size in it multiplied by `zoom`.
///
/// egui has a zoom of its own, but it is global: it would scale the panels and
/// the toolbar along with the canvas, which is not what a node editor's zoom
/// means. Scaling a `Style` and handing it to the node's own `Ui` keeps it to
/// the canvas.
fn zoomed_style(base: &egui::Style, zoom: f32) -> egui::Style {
    let mut style = base.clone();
    for font in style.text_styles.values_mut() {
        font.size *= zoom;
    }
    let s = &mut style.spacing;
    s.item_spacing *= zoom;
    s.button_padding *= zoom;
    s.menu_margin *= zoom;
    s.indent *= zoom;
    s.interact_size *= zoom;
    s.slider_width *= zoom;
    s.combo_width *= zoom;
    s.text_edit_width *= zoom;
    s.icon_width *= zoom;
    s.icon_width_inner *= zoom;
    s.icon_spacing *= zoom;
    style
}

/// A cubic curve between two ports, leaving and arriving horizontally.
fn link_shape(from: Pos2, to: Pos2, colour: Color32) -> egui::Shape {
    let reach = ((to.x - from.x).abs() * 0.5).clamp(30.0, 120.0);
    egui::Shape::CubicBezier(egui::epaint::CubicBezierShape::from_points_stroke(
        [
            from,
            from + Vec2::new(reach, 0.0),
            to - Vec2::new(reach, 0.0),
            to,
        ],
        false,
        Color32::TRANSPARENT,
        Stroke::new(2.0, colour),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_graph_engine::NodeKind;

    /// One egui context, one canvas, and a clock — a canvas that can be driven
    /// without a window.
    ///
    /// egui runs perfectly well headless: the output is a list of shapes nobody
    /// has to paint. Worth doing here because the input plumbing is exactly
    /// what was wrong the first time — the zoom read `smooth_scroll_delta`,
    /// which egui zeroes the moment ctrl is held, so it did nothing and nothing
    /// said so.
    ///
    /// The context is held across frames rather than made fresh each time. It
    /// is where egui smooths wheel input, and a wheel event delivered to a
    /// context that is thrown away before the next frame produces no motion at
    /// all — which is its own way of testing nothing.
    struct Canvas {
        ctx: egui::Context,
        editor: GraphEditor,
        graph: Graph,
        time: f64,
        instances: Vec<InstanceView>,
        touched: Vec<audio_graph_engine::Touch>,
        shapes: Vec<egui::Shape>,
        epoch: u64,
        instances_by_node: Vec<(NodeId, subhost_adapter::InstanceId)>,
    }

    impl Canvas {
        fn new() -> Canvas {
            Canvas {
                ctx: egui::Context::default(),
                editor: GraphEditor::default(),
                graph: Graph::default_patch(),
                time: 0.0,
                instances: Vec::new(),
                touched: Vec::new(),
                shapes: Vec::new(),
                epoch: 0,
                instances_by_node: Vec::new(),
            }
        }

        /// One frame, 1/60 s after the last, with `events` delivered to it.
        fn frame(&mut self, events: Vec<egui::Event>) {
            self.time += 1.0 / 60.0;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
                time: Some(self.time),
                predicted_dt: 1.0 / 60.0,
                events,
                ..Default::default()
            };
            let editor = &mut self.editor;
            let graph = &mut self.graph;
            let (instances, touched) = (&self.instances, &self.touched);
            let instances_by_node = &self.instances_by_node;
            let epoch = self.epoch;
            let output = self.ctx.run_ui(input, |ui| {
                let context = GraphContext {
                    epoch,
                    plugin_names: &[],
                    instances_by_node,
                    plugins: &[],
                    instances,
                    touched,
                    free_instance: Some(0),
                    bindings: &[],
                    poly_modulation: false,
                    error: None,
                    live: [0.0; SLOT_COUNT],
                    sockets: &[],
                    quantum: 32,
                    resolution: 32,
                    sample_rate: 48_000.0,
                };
                editor.ui(ui, graph, &context);
            });
            fn collect(shape: &egui::Shape, shapes: &mut Vec<egui::Shape>) {
                match shape {
                    egui::Shape::Vec(children) => {
                        for child in children {
                            collect(child, shapes);
                        }
                    }
                    shape => shapes.push(shape.clone()),
                }
            }
            self.shapes.clear();
            for shape in &output.shapes {
                collect(&shape.shape, &mut self.shapes);
            }
            output.drop_without_applying_deltas();
        }

        fn single_node(zoom: f32) -> Self {
            let mut canvas = Self::new();
            canvas.editor.zoom = zoom;
            canvas.graph = Graph::new();
            canvas.graph.add(
                NodeKind::Constant(audio_graph_engine::Constant { value: 0.5 }),
                [80.0, 80.0],
            );
            for _ in 0..3 {
                canvas.frame(Vec::new());
            }
            canvas
        }

        fn node_rects(&self) -> impl Iterator<Item = Rect> + '_ {
            self.shapes.iter().filter_map(|shape| match shape {
                egui::Shape::Rect(shape)
                    if shape.fill == self.ctx.style_of(self.ctx.theme()).visuals.panel_fill
                        && shape.rect.width() < 400.0 =>
                {
                    Some(shape.rect)
                }
                _ => None,
            })
        }

        fn node_rect(&self) -> Rect {
            self.node_rects()
                .max_by(|a, b| a.area().total_cmp(&b.area()))
                .expect("node frame")
        }

        fn text_rect(&self, text: &str) -> Rect {
            self.shapes
                .iter()
                .find_map(|shape| match shape {
                    egui::Shape::Text(shape) if shape.galley.job.text == text => {
                        Some(shape.galley.rect.translate(shape.pos.to_vec2()))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("missing text: {text}"))
        }

        fn button(&mut self, pos: Pos2, button: egui::PointerButton, pressed: bool) {
            self.frame(vec![egui::Event::PointerMoved(pos)]);
            self.frame(vec![egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }]);
        }

        fn drag(&mut self, from: Pos2, delta: Vec2, button: egui::PointerButton) {
            self.button(from, button, true);
            for step in 1..=4 {
                self.frame(vec![egui::Event::PointerMoved(
                    from + delta * (step as f32 / 4.0),
                )]);
            }
            self.button(from + delta, button, false);
            self.frame(Vec::new());
        }

        /// A wheel notch over the canvas, and the frames it takes egui to smooth
        /// it out.
        fn wheel(&mut self, lines: f32, modifiers: egui::Modifiers) {
            // The pointer has to be over the canvas, and `pointer_latest_pos`
            // is only set once a frame has seen it move there.
            self.frame(vec![egui::Event::PointerMoved(Pos2::new(450.0, 450.0))]);
            self.frame(vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: Vec2::new(0.0, lines),
                phase: egui::TouchPhase::Move,
                modifiers,
            }]);
            for _ in 0..30 {
                self.frame(Vec::new());
            }
        }
    }

    /// The title, body margins and port labels move the node at every zoom without panning.
    #[test]
    fn dragging_any_non_control_part_moves_only_the_node() {
        for zoom in [0.6, 1.0, 1.6] {
            for part in 0..4 {
                let mut canvas = Canvas::single_node(zoom);
                let rect = canvas.node_rect();
                let from = match part {
                    0 => canvas.text_rect("Constant").center(),
                    1 => Pos2::new(rect.left() + 3.0 * zoom, rect.center().y),
                    2 => Pos2::new(rect.center().x, rect.bottom() - 3.0 * zoom),
                    _ => canvas.text_rect("out").center(),
                };
                let delta = Vec2::new(40.0, 24.0);
                let before = Vec2::from(canvas.graph.nodes[0].pos);
                canvas.drag(from, delta, egui::PointerButton::Primary);
                let actual = Vec2::from(canvas.graph.nodes[0].pos) - before;
                assert!(
                    (actual - delta / zoom).length() < 0.1,
                    "part={part}, zoom={zoom}, actual={actual:?}"
                );
                assert_eq!(canvas.editor.pan, Vec2::ZERO);
                assert!(canvas.editor.dragging.is_none());
            }
        }
    }

    /// A drag begun on the background pans without changing the stored node positions.
    #[test]
    fn only_background_drags_pan_the_canvas() {
        for button in [egui::PointerButton::Primary, egui::PointerButton::Middle] {
            let mut canvas = Canvas::single_node(1.0);
            let before = canvas.graph.nodes[0].pos;
            let from = Pos2::new(700.0, 500.0);
            let delta = canvas.node_rect().center() - from;
            canvas.drag(from, delta, button);
            assert!((canvas.editor.pan - delta).length() < 0.1);
            assert_eq!(canvas.graph.nodes[0].pos, before);

            let mut canvas = Canvas::single_node(1.0);
            let rect = canvas.node_rect();
            let from = Pos2::new(rect.center().x, rect.bottom() - 3.0);
            canvas.drag(from, Vec2::new(400.0, 250.0), button);
            assert_eq!(
                canvas.editor.pan,
                Vec2::ZERO,
                "a node drag cannot turn into a background pan"
            );
            assert_ne!(canvas.graph.nodes[0].pos, before);
        }
    }

    /// Parameter drags edit the value without moving either the node or the canvas.
    #[test]
    fn node_controls_keep_their_drag_interaction() {
        let mut canvas = Canvas::single_node(1.0);
        canvas.ctx.global_style_mut(|style| {
            style.visuals.handle_shape = egui::style::HandleShape::Circle
        });
        canvas.frame(Vec::new());
        let rect = canvas.node_rect().shrink(15.0);
        let slider = canvas
            .shapes
            .iter()
            .find_map(|shape| match shape {
                egui::Shape::Circle(shape) if rect.contains(shape.center) => Some(shape.center),
                _ => None,
            })
            .expect("slider handle");
        let before = canvas.graph.nodes[0].pos;
        canvas.drag(slider, Vec2::new(30.0, 0.0), egui::PointerButton::Primary);
        let NodeKind::Constant(value) = &canvas.graph.nodes[0].kind else {
            unreachable!()
        };
        assert!(value.value > 0.5);
        assert_eq!(canvas.graph.nodes[0].pos, before);
        assert_eq!(canvas.editor.pan, Vec2::ZERO);
    }

    /// A new delay leaves both node frames and the reader's input sockets clear.
    #[test]
    fn new_delay_nodes_do_not_overlap() {
        for ty in [PortType::STEREO, PortType::Param] {
            for zoom in [0.4, 1.0, 1.6] {
                let mut canvas = Canvas::new();
                canvas.editor.zoom = zoom;
                canvas.graph = Graph::new();
                canvas.graph.add_delay(ty, [40.0, 40.0]);
                canvas.frame(Vec::new());
                let frames: Vec<_> = canvas.node_rects().collect();
                let [write, read] = frames.as_slice() else {
                    panic!("expected two delay frames, got {frames:?}");
                };
                assert!(
                    write.right() < read.left() - PORT_RADIUS * zoom,
                    "{frames:?}"
                );
            }
        }
    }

    /// Only a committed maximum can shorten the manual delay, even across multiple frames.
    #[test]
    fn typing_a_delay_maximum_applies_the_whole_number_or_cancels() {
        use egui::{Event, Key, Modifiers, PointerButton};
        let key = |key, modifiers| {
            [true, false]
                .map(|pressed| Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers,
                })
                .to_vec()
        };
        for time in [0.25, 1.5] {
            for finish in [Key::Enter, Key::Tab, Key::Escape] {
                let mut canvas = Canvas::new();
                canvas.graph = Graph::new();
                let (_, read) = canvas.graph.add_delay(PortType::STEREO, [40.0, 40.0]);
                let NodeKind::DelayRead(tap) = &mut canvas.graph.node_mut(read).unwrap().kind
                else {
                    unreachable!()
                };
                tap.time = time;
                tap.max_time = 2.0;
                let times = |canvas: &Canvas| match &canvas.graph.node(read).unwrap().kind {
                    NodeKind::DelayRead(tap) => (tap.max_time, tap.time),
                    _ => unreachable!(),
                };
                for _ in 0..3 {
                    canvas.frame(vec![]);
                }
                let field = canvas.text_rect("2.00").center();
                canvas.button(field, PointerButton::Primary, true);
                canvas.button(field, PointerButton::Primary, false);
                canvas.frame(vec![]);
                canvas.frame(key(Key::A, Modifiers::COMMAND));
                for digit in ["0", ".", "5"] {
                    canvas.frame(vec![Event::Text(digit.into())]);
                    assert_eq!(times(&canvas), (2.0, time));
                }
                canvas.frame(key(finish, Modifiers::NONE));
                canvas.frame(vec![]);
                if finish == Key::Escape {
                    assert_eq!(times(&canvas), (2.0, time));
                } else {
                    assert_eq!(times(&canvas), (0.5, time.min(0.5)), "{finish:?}");
                }
            }
        }
    }

    /// Dragging the maximum adjusts the manual delay before the pointer is released.
    #[test]
    fn dragging_a_delay_maximum_is_live() {
        let mut canvas = Canvas::new();
        canvas.graph = Graph::new();
        let (_, read) = canvas.graph.add_delay(PortType::STEREO, [40.0, 40.0]);
        let NodeKind::DelayRead(tap) = &mut canvas.graph.node_mut(read).unwrap().kind else {
            unreachable!()
        };
        tap.time = 2.0;
        tap.max_time = 2.0;
        for _ in 0..3 {
            canvas.frame(vec![]);
        }
        let field = canvas.text_rect("2.00").center();
        canvas.button(field, egui::PointerButton::Primary, true);
        canvas.frame(vec![egui::Event::PointerMoved(
            field - Vec2::new(50.0, 0.0),
        )]);
        let NodeKind::DelayRead(tap) = &canvas.graph.node(read).unwrap().kind else {
            unreachable!()
        };
        assert!(tap.max_time < 2.0);
        assert_eq!(tap.time, tap.max_time);
    }

    /// Buttons and ports retain their clicks above the node's drag surface.
    #[test]
    fn node_buttons_and_ports_keep_their_clicks() {
        let mut canvas = Canvas::single_node(1.0);
        let before = canvas.graph.nodes[0].pos;
        let on = canvas.graph.nodes[0].always_on;
        let button = canvas.text_rect("always on").center();
        canvas.button(button, egui::PointerButton::Primary, true);
        canvas.button(button, egui::PointerButton::Primary, false);
        assert_ne!(canvas.graph.nodes[0].always_on, on);
        let port = Pos2::new(
            canvas.node_rect().right(),
            canvas.text_rect("out").center().y,
        );
        canvas.button(port, egui::PointerButton::Primary, true);
        canvas.button(port, egui::PointerButton::Primary, false);
        assert_eq!(
            canvas.editor.linking,
            Some((canvas.graph.nodes[0].id, PortKey::Fixed(0)))
        );
        assert_eq!(canvas.graph.nodes[0].pos, before);
        assert_eq!(canvas.editor.pan, Vec2::ZERO);
    }

    #[test]
    fn ctrl_wheel_zooms_the_canvas() {
        let mut canvas = Canvas::new();
        assert_eq!(canvas.editor.zoom, 1.0);

        canvas.wheel(3.0, egui::Modifiers::COMMAND);
        let inned = canvas.editor.zoom;
        assert!(inned > 1.0, "zoomed in, factor {inned}");

        canvas.wheel(-6.0, egui::Modifiers::COMMAND);
        assert!(
            canvas.editor.zoom < 1.0,
            "and back out past where it started, factor {}",
            canvas.editor.zoom
        );
    }

    /// Without ctrl the same wheel is a scroll, and the canvas leaves it alone.
    #[test]
    fn a_plain_wheel_does_not_zoom() {
        let mut canvas = Canvas::new();
        canvas.wheel(3.0, egui::Modifiers::NONE);
        assert_eq!(canvas.editor.zoom, 1.0);
    }

    /// The graph coordinate under the pointer remains stationary when zooming,
    /// with the canvas pan adjusting accordingly.
    #[test]
    fn zooming_holds_the_point_under_the_pointer() {
        let mut canvas = Canvas::new();
        assert_eq!(canvas.editor.pan, Vec2::ZERO);
        canvas.wheel(3.0, egui::Modifiers::COMMAND);
        assert!(canvas.editor.zoom > 1.0);
        assert_ne!(
            canvas.editor.pan,
            Vec2::ZERO,
            "the pan compensated for the growth"
        );
        // Zooming in about a point below and right of the origin pulls the
        // patch up and left, so the pan goes negative in both.
        assert!(canvas.editor.pan.x < 0.0 && canvas.editor.pan.y < 0.0);
    }

    /// Every list of bands a patch can carry is one the canvas can draw.
    ///
    /// A key split holds its bands descending while they are edited, but a
    /// patch is a file and may name them in any order — bottom-up here, so
    /// every band but the last is one no key falls in and every control is
    /// offered a range that reads backwards. A node that panics part-way
    /// through drawing takes the editor's whole frame with it, and the patch
    /// that did it is the one the user cannot open to fix.
    #[test]
    fn a_key_split_draws_however_its_bands_are_ordered() {
        let mut canvas = Canvas::new();
        canvas.graph.add(
            NodeKind::KeySplit(audio_graph_engine::KeySplit::new(vec![32, 64, 96])),
            [40.0, 40.0],
        );
        // And with one band, which is the other end of the same node: every
        // row is a held remove button and a control with nothing under it.
        canvas.graph.add(
            NodeKind::KeySplit(audio_graph_engine::KeySplit::new(Vec::new())),
            [320.0, 40.0],
        );
        canvas.frame(Vec::new());
    }

    /// Opening the editor must preserve valid settings at either end of their controls.
    #[test]
    fn idle_frames_preserve_accepted_settings_at_widget_bounds() {
        use audio_graph_engine::{Beats, Rate, Ratio, catalogue};

        let mut examples = Vec::new();
        for (_, _, mut kind) in catalogue() {
            match &mut kind {
                NodeKind::AudioIn(n) => n.bus = 1,
                NodeKind::SlotIn(n) => n.slot = 31,
                NodeKind::Lfo(n) => {
                    n.rate = Rate::Hz(40.0);
                    n.phase = 1.0;
                    n.depth = 1.0;
                    n.offset = -1.0;
                }
                NodeKind::KeySplit(n) => *n = audio_graph_engine::KeySplit::new([126, 0]),
                NodeKind::AudioTremolo(n) => {
                    n.keys.share = Ratio::new(16, 0);
                    n.keys.rows[0].step = Beats::new(64, 4);
                    n.fade_in_ms = 1000.0;
                }
                NodeKind::EnvelopeFollower(n) => n.release = 4.0,
                NodeKind::Gate(n) => n.fade_out_ms = 1000.0,
                _ => {}
            }
            examples.push(kind);
        }

        let mut rewritten = Vec::new();
        for kind in examples {
            kind.validate_settings().unwrap();
            let mut canvas = Canvas::new();
            canvas.graph = Graph::new();
            let id = canvas.graph.add(kind.clone(), [40.0, 40.0]);
            canvas.frame(Vec::new());
            if canvas.graph.node(id).unwrap().kind != kind {
                rewritten.push(kind.title());
            }
        }
        assert!(rewritten.is_empty(), "idle drawing changed {rewritten:?}");
    }

    /// The zoom is clamped, and the clamp is not a place the pan can get stuck:
    /// spinning the wheel at the limit must not keep moving the view.
    #[test]
    fn the_zoom_stops_at_the_limit() {
        let mut canvas = Canvas::new();
        for _ in 0..12 {
            canvas.wheel(6.0, egui::Modifiers::COMMAND);
        }
        assert_eq!(canvas.editor.zoom, *ZOOM_RANGE.end());
        let settled = canvas.editor.pan;
        canvas.wheel(6.0, egui::Modifiers::COMMAND);
        assert_eq!(canvas.editor.pan, settled, "nothing moves at the limit");
    }

    /// Armed, a plugin node gives the next parameter moved in its window a
    /// socket, named as the plugin names it, and stops learning; a touch from
    /// before it was armed does not count.
    #[test]
    fn learning_gives_the_next_touched_parameter_a_socket() {
        use audio_graph_engine::{Plugin, PluginPorts, Touch};

        let mut canvas = Canvas::new();
        canvas.graph = Graph::new();
        let node = canvas.graph.add(
            NodeKind::Plugin(Plugin {
                ports: PluginPorts::default(),
            }),
            [40.0, 40.0],
        );
        canvas.instances = vec![InstanceView {
            loaded: true,
            name: "Synth".into(),
            editor_open: true,
            params: vec![(3, "Cutoff".into()), (9, "Drive".into())],
        }];
        let params = |canvas: &Canvas| match &canvas.graph.node(node).unwrap().kind {
            NodeKind::Plugin(plugin) => plugin
                .ports
                .params
                .iter()
                .map(|p| (p.id, p.name.clone()))
                .collect::<Vec<_>>(),
            _ => unreachable!(),
        };

        canvas.instances_by_node = vec![(
            node,
            subhost_adapter::InstanceId {
                index: 0,
                generation: 1,
            },
        )];
        canvas.frame(Vec::new());
        // Touched before learning was armed.
        canvas.touched = vec![Touch {
            generation: 1,
            edit: 5,
            param: 9,
        }];
        canvas.editor.learning = Some((node, 1, 5));
        canvas.frame(Vec::new());
        assert!(params(&canvas).is_empty(), "an old touch is not a new one");
        assert_eq!(canvas.editor.learning, Some((node, 1, 5)), "still waiting");

        canvas.touched = vec![Touch {
            generation: 1,
            edit: 6,
            param: 3,
        }];
        canvas.frame(Vec::new());
        assert_eq!(params(&canvas), vec![(3, "Cutoff".to_owned())]);
        assert_eq!(canvas.editor.learning, None, "one socket per arming");

        // Learning the same parameter again adds nothing.
        canvas.editor.learning = Some((node, 1, 6));
        canvas.touched = vec![Touch {
            generation: 1,
            edit: 7,
            param: 3,
        }];
        canvas.frame(Vec::new());
        assert_eq!(params(&canvas).len(), 1);
    }
    /// A replacement document cannot inherit a drag even when its local IDs match.
    #[test]
    fn document_replacement_clears_endpoint_interactions() {
        let mut canvas = Canvas::new();
        canvas.frame(Vec::new());
        canvas.editor.linking = Some((0, PortKey::Fixed(0)));
        canvas.editor.dragging = Some((0, Vec2::ZERO));
        canvas.epoch += 1;
        canvas.frame(Vec::new());
        assert!(canvas.editor.linking.is_none());
        assert!(canvas.editor.dragging.is_none());
    }

    /// Exhausted document counters disable insertion while the canvas remains usable.
    #[test]
    fn the_add_menu_refuses_exhausted_node_identities() {
        for remaining in [0, 1] {
            let mut canvas = Canvas::new();
            canvas.graph =
                Graph::from_parts(Vec::new(), Vec::new(), NodeId::MAX - remaining).unwrap();
            canvas.frame(Vec::new());
            canvas.editor.add_at = Some(Pos2::new(80.0, 80.0));
            canvas.editor.add_screen = Some(Pos2::new(80.0, 80.0));
            for _ in 0..3 {
                canvas.frame(Vec::new());
            }
            let delay = canvas.text_rect("Audio delay").center();
            canvas.button(delay, egui::PointerButton::Primary, true);
            canvas.button(delay, egui::PointerButton::Primary, false);
            assert!(canvas.graph.nodes.is_empty());
            assert_eq!(canvas.graph.remaining_node_ids(), remaining);
            let ordinary = canvas.text_rect("Audio In").center();
            canvas.button(ordinary, egui::PointerButton::Primary, true);
            canvas.button(ordinary, egui::PointerButton::Primary, false);
            assert_eq!(canvas.graph.nodes.len(), remaining as usize);
            assert_eq!(canvas.graph.remaining_node_ids(), 0);
        }
    }
}
