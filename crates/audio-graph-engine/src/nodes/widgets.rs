//! Shared UI widgets and context structures for rendering graph nodes with egui.
//!
//! Only compiled with the `ui` feature, which only the wrapper turns on. The CLI
//! and the adapter link the same crate without egui in the tree at all —
//! `cargo tree -p host-cli -e normal` is the check.
//!
//! The feature exists so that a node's controls can sit in the node's own file
//! rather than in a second `match` in the editor crate. Putting the canvas on
//! one side of the line and the node on the other is what settles where a new
//! node's code goes: all of it in the node's file.
//!
//! What stays with the canvas is everything *about the canvas* — panning,
//! zooming, drawing links, the add-node menu, loading plugins. A node never
//! learns any of that; it is handed a `Ui` the right size and a [`NodeUi`] of
//! facts about the world outside the graph.

pub use crate::graph::NODE_WIDTH;
use crate::nodes::{Beats, Rate, Ratio};
use crate::{DelayLineId, Graph, NodeKind, PortType};

pub fn node_style(base: &egui::Style) -> egui::Style {
    let mut style = base.clone();
    // A 232-point node must fit a key, its name, a beat fraction and a remove
    // button on one row. Four-point horizontal padding and gaps leave room for all four.
    style.spacing.button_padding.x = 4.0;
    style.spacing.item_spacing.x = 4.0;
    style
}

/// One sub-plugin instance, as the node holding it needs to draw it.
///
/// Filled in by the wrapper: this crate has no idea what is loaded, and does not
/// gain one by drawing it.
#[derive(Default, Clone)]
pub struct InstanceView {
    pub loaded: bool,
    pub name: String,
    pub editor_open: bool,
    /// `(id, name)` for every parameter, to fill a socket's dropdown.
    pub params: Vec<(u32, String)>,
}

/// Something a node's controls asked for that only the wrapper can do.
///
/// Opening a window may not happen inside a draw callback, so the request is
/// recorded and carried out afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeAction {
    OpenSubEditor(crate::NodeId),
    CloseSubEditor(crate::NodeId),
    /// Arm learning on a node: the next parameter moved in its window
    /// gets a socket. See [`NodeUi::learning`].
    Learn(crate::NodeId),
    StopLearning,
}

/// The last parameter moved in one sub-plugin's own window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Touch {
    /// A reused runtime slot must not supply an earlier occupant's edit.
    pub generation: u64,
    /// Which edit this was, counted across every instance; 0 for an instance
    /// nobody has touched. Compared for change, never for order.
    pub edit: u32,
    pub param: u32,
}

/// What a node's controls know about the world outside the graph.
///
/// Deliberately narrow. The editor's own context carries the scanned plugin
/// list, the free instance number and the canvas's error banner as well; none of
/// that is a node's business, and leaving it out is what keeps this crate from
/// needing to know what a plugin format is.
pub struct NodeUi<'a> {
    pub node: crate::NodeId,
    pub delay_lines: &'a [DelayLineView],
    pub plugin_name: Option<&'a str>,
    pub instance: Option<subhost_adapter::InstanceId>,
    /// How many slots the wrapper has, so a slot picker cannot point past the
    /// table.
    pub slot_count: usize,
    /// Slot index → the sub-plugin parameter it drives and whether that binding
    /// resolved. Shown on slot nodes so the graph reads as "drive the filter
    /// cutoff" rather than as "drive slot 12".
    pub bindings: &'a [(usize, String, bool)],
    /// Live normalized parameter values for each slot.
    pub live: &'a [f32],
    /// What is arriving at each of this node's input sockets, by port: `None`
    /// for an empty socket, and for one whose value the editor has not heard
    /// back yet.
    pub inputs: &'a [Option<f64>],
    /// Whether the hosted plugin supports polyphonic parameter modulation.
    pub poly_modulation: bool,
    /// The sub-block size, the parameter resolution and the sample rate, which
    /// together are the floors a delay time cannot go below: an audio delay's
    /// is one sub-block, a parameter delay's one row. The editor shows them and
    /// holds the control at them; the audio thread applies them again
    /// regardless, because all three can change while a patch is loaded.
    pub quantum: u32,
    pub resolution: u32,
    pub sample_rate: f64,
    /// Indexed by instance number, so a plugin node can look itself up.
    pub instances: &'a [InstanceView],
    /// The last parameter moved in each instance's own window, by instance.
    pub touched: &'a [Touch],
    /// The node, runtime occupant generation, and edit seen when learning was armed.
    /// Replacing a child must not apply an edit belonging to its previous occupant.
    pub learning: Option<(crate::NodeId, u64, u32)>,
    /// List of requested actions queued for execution by the host wrapper.
    pub actions: Vec<NodeAction>,
}

impl NodeUi<'_> {
    pub fn act(&mut self, action: NodeAction) {
        self.actions.push(action);
    }

    /// What is arriving at input `port`, if it is wired and has been heard.
    pub fn input(&self, port: u8) -> Option<f64> {
        self.inputs.get(port as usize).copied().flatten()
    }
}

/// How many decimal places a number is shown with, by unit.
///
/// Fixed rather than left to `DragValue`, which picks them from the drag speed:
/// a value that moves under a wired socket would otherwise change width as it
/// crosses a round number.
pub(crate) mod decimals {
    /// A plain number, most often 0..1. Three is the fewest that tell every
    /// step of a 7-bit MIDI controller apart: with two, 63/127 and 64/127 both
    /// read 0.50.
    pub(crate) const PLAIN: usize = 3;
    /// A tenth of a decibel is about the smallest change anyone hears.
    pub(crate) const DB: usize = 1;
    /// A millisecond. The shortest audio delay is one sub-block, about 0.67 ms
    /// at a quantum of 32 and 48 kHz, which ten-millisecond steps would hide.
    pub(crate) const SECONDS: usize = 3;
}

/// Colour for a warning that is not an error: a control that still works, but
/// not the way the patch implies.
pub(crate) const CAUTION: egui::Color32 = egui::Color32::from_rgb(200, 140, 60);

/// Keyboard steps can follow the widget's own clamp. Enforce bounds at every write,
/// leaving the displayed live signal and saved settings untouched on idle frames.
pub(super) fn bounded_drag<T: egui::emath::Numeric>(
    value: &mut T,
    range: std::ops::RangeInclusive<T>,
) -> egui::DragValue<'_> {
    let (lo, hi) = (range.start().to_f64(), range.end().to_f64());
    let drag = egui::DragValue::from_get_set(move |edit| {
        if let Some(number) = edit.filter(|number| number.is_finite()) {
            *value = T::from_f64(number.clamp(lo, hi));
        }
        value.to_f64()
    })
    .range(range)
    .clamp_existing_to_range(false);
    if T::INTEGRAL {
        drag.max_decimals(0).speed(0.25)
    } else {
        drag
    }
}

/// Five milliseconds soften abrupt gain changes while using only 4% of a
/// sixteenth note at 120 bpm.
pub(super) const DEFAULT_FADE_MS: f64 = 5.0;

pub(super) fn fade_controls(
    ui: &mut egui::Ui,
    fade_in_ms: &mut f64,
    fade_out_ms: &mut f64,
    hint: &str,
) -> bool {
    let mut changed = false;
    for (label, value) in [("fade in (ms)", fade_in_ms), ("fade out (ms)", fade_out_ms)] {
        ui.horizontal(|ui| {
            ui.label(label);
            changed |= ui
                .add(bounded_drag(value, super::persistence::FADE_MS).speed(0.1))
                .on_hover_text(hint)
                .changed();
        });
    }
    changed
}

pub(super) fn gate_controls(ui: &mut egui::Ui, threshold: &mut f64, invert: &mut bool) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(if *invert { "shut at" } else { "open at" });
        changed = ui
            .add(egui::DragValue::new(threshold).speed(0.01))
            .changed();
        if ui
            .selectable_label(*invert, "invert")
            .on_hover_text("pass while the control is below the threshold")
            .clicked()
        {
            *invert = !*invert;
            changed = true;
        }
    });
    changed
}

/// A control that is only in effect while its socket is empty.
///
/// The rule could be a line of prose under the node — "b is used only while its
/// input is unconnected" — but that is a thing to read rather than a thing to
/// see. Greying the control out says it in the place it applies, and the hover
/// says why.
///
/// Once the socket's value has been heard, the control shows that instead of
/// `value`, drawn by `add` so it keeps the control's own format and width. It
/// loses its frame rather than its colour: a greyed number is hard to read
/// while it moves, and the missing box is what says it cannot be edited. `add`
/// works on a copy there, so the stored value is left for when the link goes.
pub(crate) fn fallback(
    ui: &mut egui::Ui,
    connected: bool,
    live: Option<f64>,
    value: &mut f64,
    add: impl FnOnce(&mut egui::Ui, &mut f64) -> bool,
) -> bool {
    let hover = "driven by what is wired into this socket";
    match (connected, live) {
        (false, _) => add(ui, value),
        (true, None) => {
            let out = ui.add_enabled_ui(false, |ui| add(ui, value));
            out.response.on_hover_text(hover);
            out.inner
        }
        (true, Some(mut live)) => {
            let out = ui.scope(|ui| {
                // Disabled for the input it would otherwise take, at full
                // opacity for the colour it would otherwise lose.
                let opacity = ui.opacity();
                ui.disable();
                ui.set_opacity(opacity);
                // Every state, not just `noninteractive`: a disabled widget
                // keeps its sense, so it is still drawn as inactive or hovered.
                // The stroke keeps its width so the text sits where it would
                // with the frame.
                let widgets = &mut ui.visuals_mut().widgets;
                let text = widgets.inactive.fg_stroke;
                for state in [
                    &mut widgets.noninteractive,
                    &mut widgets.inactive,
                    &mut widgets.hovered,
                    &mut widgets.active,
                    &mut widgets.open,
                ] {
                    state.fg_stroke = text;
                    state.bg_fill = egui::Color32::TRANSPARENT;
                    state.weak_bg_fill = egui::Color32::TRANSPARENT;
                    state.bg_stroke.color = egui::Color32::TRANSPARENT;
                    state.expansion = 0.0;
                }
                add(ui, &mut live);
            });
            out.response.on_hover_text(hover);
            false
        }
    }
}

/// All endpoints in one frame use the same display numbers, even while the user
/// moves an endpoint to a different line.
pub struct DelayLineView {
    id: DelayLineId,
    ty: PortType,
    has_writer: bool,
    conflict: bool,
}

impl DelayLineView {
    pub fn refresh(lines: &mut Vec<Self>, graph: &Graph) {
        lines.clear();
        for node in &graph.nodes {
            let (id, ty, writes) = match &node.kind {
                NodeKind::DelayWrite(w) => (w.line, w.ty, true),
                NodeKind::DelayRead(r) => (r.line, r.ty, false),
                _ => continue,
            };
            if let Some(line) = lines.iter_mut().find(|l| l.id == id) {
                line.conflict |= line.ty != ty || (writes && line.has_writer);
                line.has_writer |= writes;
            } else {
                lines.push(Self {
                    id,
                    ty,
                    has_writer: writes,
                    conflict: false,
                });
            }
        }
    }

    fn accepts(&self, ty: PortType, writes: bool) -> bool {
        !self.conflict && self.ty == ty && !(writes && self.has_writer)
    }

    fn label(&self, index: usize) -> String {
        let number = index + 1;
        if self.conflict {
            format!("{number} (conflict)")
        } else if !self.has_writer {
            format!("{number} (no writer)")
        } else {
            number.to_string()
        }
    }
}

impl NodeUi<'_> {
    pub(crate) fn line_label(&self, id: DelayLineId) -> String {
        self.delay_lines
            .iter()
            .enumerate()
            .find(|(_, line)| line.id == id)
            .map_or_else(|| "?".into(), |(index, line)| line.label(index))
    }
}

pub(crate) fn line_control(
    ui: &mut egui::Ui,
    cx: &NodeUi<'_>,
    line: &mut DelayLineId,
    ty: PortType,
    writes: bool,
) -> bool {
    let original = *line;
    egui::ComboBox::from_label("line")
        .selected_text(cx.line_label(original))
        .show_ui(ui, |ui| {
            for (index, option) in cx.delay_lines.iter().enumerate() {
                if option.id == original || option.accepts(ty, writes) {
                    ui.push_id(option.id, |ui| {
                        ui.selectable_value(line, option.id, option.label(index))
                            .on_hover_text(option.id.to_string());
                    });
                }
            }
            if ui.selectable_label(false, "New line").clicked() {
                *line = DelayLineId::new();
            }
        })
        .response
        .on_hover_text(original.to_string());
    *line != original
}

/// Renders wrapper slot selector and displays current binding name and live value.
pub(crate) fn slot_picker(ui: &mut egui::Ui, slot: &mut usize, cx: &NodeUi<'_>) -> bool {
    let mut changed = false;
    let slots = cx.slot_count.max(1);
    ui.horizontal(|ui| {
        // One-based on screen, zero-based in the data: the DAW's automation
        // lanes are called "Slot 1".."Slot 32", and disagreeing with them is how
        // a user binds the wrong control.
        let mut shown = slot.saturating_add(1);
        if ui.add(bounded_drag(&mut shown, 1..=slots)).changed() {
            *slot = shown - 1;
            changed = true;
        }
        ui.label(format!(
            "{:.*}",
            decimals::PLAIN,
            cx.live.get(*slot).copied().unwrap_or(0.0)
        ));
    });
    match cx.bindings.iter().find(|(i, _, _)| i == slot) {
        Some((_, name, true)) => {
            ui.weak(name);
        }
        Some((_, name, false)) => {
            ui.colored_label(CAUTION, name)
                .on_hover_text("not resolved against the loaded sub-plugin");
        }
        None => {
            ui.weak("not bound to a parameter");
        }
    }
    changed
}

/// Which MIDI key a node watches, shown as a note name beside the number.
///
/// A key switch is set by ear and named in the same breath, and 24 is not a
/// name. The number stays because DAWs disagree with each other about which C is
/// middle C, and the number never does.
pub(crate) fn key_control(ui: &mut egui::Ui, label: &str, key: &mut u8) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        // An empty label still costs a gap of item spacing, which a row that
        // is only a key and its setting cannot spare.
        if !label.is_empty() {
            ui.label(label);
        }
        changed |= ui.add(bounded_drag(key, 0..=127)).changed();
        key_name_label(ui, *key);
    });
    changed
}

/// A key's name at the width of the widest one, so whatever follows it on
/// the row lines up from row to row. Names run from two characters (`C3`)
/// to four (`C#-1`), and the four-character ones sit in the bottom two
/// octaves, where key switches are put.
fn key_name_label(ui: &mut egui::Ui, key: u8) {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let color = ui.visuals().weak_text_color();
    // Measured rather than counted: in a proportional font a digit and a
    // sharp are not the same width. The layouts are cached by egui, so
    // measuring all of them each frame costs a lookup each.
    let width = ui.fonts_mut(|fonts| {
        (0..128u8)
            .map(|k| {
                fonts
                    .layout_no_wrap(key_name(k), font.clone(), color)
                    .size()
                    .x
            })
            .fold(0.0f32, f32::max)
    });
    let height = ui.spacing().interact_size.y;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| ui.weak(key_name(key)),
    );
}

/// A MIDI key as a note name, with 60 as C3 — one of the several conventions in
/// use, and the one the rest of this editor reads in.
pub(crate) fn key_name(key: u8) -> String {
    const NAMES: [&str; 12] = [
        "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
    ];
    format!("{}{}", NAMES[key as usize % 12], i32::from(key) / 12 - 2)
}

/// Renders rate selector supporting free-running Hz or tempo-synced beat divisions.
pub(crate) fn rate_control(ui: &mut egui::Ui, rate: &mut Rate) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        let synced = matches!(rate, Rate::Beats(_));
        if ui.selectable_label(!synced, "Hz").clicked() && synced {
            *rate = Rate::Hz(1.0);
            changed = true;
        }
        if ui.selectable_label(synced, "beats").clicked() && !synced {
            *rate = Rate::Beats(Beats::ONE);
            changed = true;
        }
        match rate {
            Rate::Hz(hz) => {
                changed |= ui
                    .add(bounded_drag(hz, Rate::HZ).speed(0.05).suffix(" Hz"))
                    .changed();
            }
            Rate::Beats(beats) => {
                changed |= beats_control(ui, "rate", beats);
            }
        }
    });
    changed
}

/// A length in beats as numerator, denominator and triplet, laid out inline
/// for the caller's row.
///
/// The denominator is a dropdown rather than a number to drag: the list is
/// short, and dragging through 3, 5, 6 and 7 to get from 4 to 8 would offer
/// values that are not note lengths. The triplet sits beside it as "3", the
/// way a score marks one.
///
/// `id_salt` tells this control's list apart from any other drawn in the
/// same node, and must differ between them. It cannot come from `ui.id()`:
/// sibling `Ui`s — the rows of a node, each laid out with `ui.horizontal` —
/// share that id, and rows sharing a list's id share its open state and its
/// clicks, so only the last row's list could be opened.
pub(crate) fn beats_control(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    beats: &mut Beats,
) -> bool {
    beats_parts(ui, id_salt, beats).0
}

/// [`beats_control`], and where its denominator's button is.
fn beats_parts(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    beats: &mut Beats,
) -> (bool, egui::Rect) {
    let mut changed = ui
        .add(bounded_drag(&mut beats.num, 1..=Beats::MAX_NUM).speed(0.1))
        .on_hover_text("beats")
        .changed();
    ui.label("/");
    let den = egui::ComboBox::from_id_salt(ui.id().with(("beats-den", id_salt)))
        .selected_text(beats.den.to_string())
        .width(ui.spacing().interact_size.x)
        .show_ui(ui, |ui| {
            for den in Beats::DENOMINATORS {
                if ui
                    .selectable_label(beats.den == den, den.to_string())
                    .clicked()
                {
                    beats.den = den;
                    changed = true;
                }
            }
        })
        .response
        .rect;
    if ui
        .selectable_label(beats.triplet, "3")
        .on_hover_text("triplet: three in the space of two")
        .clicked()
    {
        beats.triplet = !beats.triplet;
        changed = true;
    }
    (changed, den)
}

/// A [`Ratio`] as two whole numbers either side of a colon, laid out inline
/// for the caller's row.
///
/// A share may be zero, which leaves the whole to the other part; the two
/// may not both be, since that is no ratio at all.
pub(crate) fn ratio_control(ui: &mut egui::Ui, ratio: &mut Ratio) -> bool {
    let first_floor = u32::from(ratio.second == 0);
    let mut changed = ui
        .add(bounded_drag(&mut ratio.first, first_floor..=Ratio::MAX).speed(0.1))
        .changed();
    ui.label(":");
    let second_floor = u32::from(ratio.first == 0);
    changed |= ui
        .add(bounded_drag(&mut ratio.second, second_floor..=Ratio::MAX).speed(0.1))
        .changed();
    changed
}

/// Renders a labeled dropdown combo box for a slice of enum values.
pub(crate) fn combo<T: PartialEq + Copy>(
    ui: &mut egui::Ui,
    label: &str,
    current: &mut T,
    all: &[T],
    name: fn(T) -> &'static str,
) -> bool {
    let mut changed = false;
    // Whatever the row has left rather than a fixed width: `NODE_WIDTH` is in
    // canvas units and the `Ui` here is already zoomed, so a constant made the
    // dropdown the one control that did not scale with the rest.
    egui::ComboBox::from_id_salt(ui.id().with(label))
        .selected_text(name(*current))
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            for &option in all {
                if ui
                    .selectable_label(*current == option, name(option))
                    .clicked()
                {
                    *current = option;
                    changed = true;
                }
            }
        });
    changed
}

/// Combo boxes are only so wide, and a parameter name can be long.
pub(crate) fn shorten(text: &str) -> String {
    if text.chars().count() <= 16 {
        return text.to_string();
    }
    text.chars().take(15).collect::<String>() + "\u{2026}"
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host save during an arrow step or text edit can never observe an out-of-range value.
    #[test]
    fn bounded_edits_apply_before_focus_is_lost() {
        use egui::{Event, Key, Modifiers};
        let ctx = egui::Context::default();
        let mut value = 1.99;
        let mut frame = |events: Vec<Event>, focus: bool| {
            ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let field = ui.add(bounded_drag(&mut value, 0.01..=2.0).speed(0.01));
                    if focus {
                        field.request_focus();
                    }
                },
            )
            .drop_without_applying_deltas();
            value
        };
        let keystroke = |key: Key, modifiers| {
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
        let key = |key| keystroke(key, Modifiers::NONE);
        frame(vec![], true);
        frame(vec![], false);
        assert_eq!(frame(key(Key::ArrowUp), false), 2.0);
        assert_eq!(frame(key(Key::ArrowUp), false), 2.0);
        assert_eq!(frame(key(Key::Escape), false), 2.0);
        frame(vec![], true);
        frame(keystroke(Key::A, Modifiers::COMMAND), false);
        assert_eq!(frame(vec![Event::Text("-3".into())], false), 0.01);
        assert_eq!(frame(key(Key::ArrowDown), false), 0.01);
        assert_eq!(frame(key(Key::Enter), false), 0.01);
        assert_eq!(frame(vec![], false), 0.01);
    }

    /// Dragging to either side of a field keeps the model inside the range while the pointer is down.
    #[test]
    fn drag_limits_do_not_wait_for_pointer_release() {
        use egui::{Event, Modifiers, PointerButton};
        let ctx = egui::Context::default();
        let mut value = 0.5;
        let mut frame = |events: Vec<Event>| {
            let mut center = egui::Pos2::ZERO;
            ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    center = ui
                        .add(bounded_drag(&mut value, 0.0..=1.0).speed(0.01))
                        .rect
                        .center();
                },
            )
            .drop_without_applying_deltas();
            (center, value)
        };
        let at = frame(vec![]).0;
        frame(vec![
            Event::PointerMoved(at),
            Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ]);
        let end = at + egui::vec2(200.0, 0.0);
        assert_eq!(frame(vec![Event::PointerMoved(end)]).1, 1.0);
        let start = at - egui::vec2(200.0, 0.0);
        assert_eq!(frame(vec![Event::PointerMoved(start)]).1, 0.0);
    }

    /// Only compatible taps may share a line, and a second writer needs an empty destination.
    #[test]
    fn delay_picker_follows_lines_instead_of_display_numbers() {
        let mut graph = Graph::new();
        let (writer, read) = graph.add_delay(PortType::STEREO, [0.0; 2]);
        let (other, _) = graph.add_delay(PortType::Param, [0.0; 2]);
        graph.add(graph.node(read).unwrap().kind.clone(), [0.0; 2]);
        let mut lines = Vec::new();
        DelayLineView::refresh(&mut lines, &graph);
        assert_eq!(lines.len(), 2);
        let audio = lines[0].id;
        assert_ne!(audio, lines[1].id);
        assert!(lines[0].accepts(PortType::STEREO, false));
        assert!(!lines[0].accepts(PortType::STEREO, true));
        assert!(!lines[0].accepts(PortType::Audio { channels: 1 }, false));
        assert!(!lines[0].accepts(PortType::Param, false));
        graph.remove(writer);
        graph.nodes.rotate_left(1);
        DelayLineView::refresh(&mut lines, &graph);
        assert_eq!(lines[1].id, audio);
        assert_eq!(lines[1].label(1), "2 (no writer)");
        assert!(lines[1].accepts(PortType::STEREO, true));
        graph.add(graph.node(other).unwrap().kind.clone(), [0.0; 2]);
        DelayLineView::refresh(&mut lines, &graph);
        assert_eq!(lines[0].label(0), "1 (conflict)");
        assert!(!lines[0].accepts(PortType::Param, false));
    }

    /// Whether any rectangle the frame painted can be seen.
    fn paints_a_box(connected: bool, live: Option<f64>, hovered: bool) -> bool {
        let ctx = egui::Context::default();
        let mut value = 0.25;
        let mut shapes = Vec::new();
        // Two frames with the pointer where the control is: a widget's
        // hovered look is decided from the frame before.
        for _ in 0..2 {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(200.0, 100.0),
                )),
                ..Default::default()
            };
            if hovered {
                input
                    .events
                    .push(egui::Event::PointerMoved(egui::pos2(20.0, 15.0)));
            }
            let output = ctx.run_ui(input, |ui| {
                fallback(ui, connected, live, &mut value, |ui, v| {
                    ui.add(egui::DragValue::new(v).speed(0.01)).changed()
                });
            });
            shapes = output.shapes.clone();
            output.drop_without_applying_deltas();
        }
        shapes.iter().any(|clipped| match &clipped.shape {
            egui::Shape::Rect(rect) => {
                rect.fill != egui::Color32::TRANSPARENT
                    || (rect.stroke.width > 0.0 && rect.stroke.color != egui::Color32::TRANSPARENT)
            }
            _ => false,
        })
    }

    /// A synced rate at its widest still fits on one row of a node, where the
    /// LFO puts it.
    #[test]
    fn a_fraction_of_a_beat_fits_a_node() {
        let ctx = egui::Context::default();
        let mut rate = Rate::Beats(Beats {
            num: Beats::MAX_NUM,
            den: 64,
            triplet: true,
        });
        let mut width = f32::INFINITY;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 100.0),
            )),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            ui.set_style(node_style(ui.style()));
            width = ui
                .horizontal(|ui| rate_control(ui, &mut rate))
                .response
                .rect
                .width();
        });
        output.drop_without_applying_deltas();
        assert!(width <= NODE_WIDTH, "{width} wide");
    }

    /// Each of several rows of beats opens its own denominator list: rows
    /// laid out side by side in one node share the `Ui` id their widgets
    /// would otherwise be named from.
    #[test]
    fn each_row_of_beats_opens_its_own_list() {
        let ctx = egui::Context::default();
        let mut rows = [Beats::new(1, 4), Beats::new(1, 8)];
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0));
        // Returns where the first row's denominator button is.
        let mut frame = |events: Vec<egui::Event>| {
            let mut first = egui::Rect::NOTHING;
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                for (index, beats) in rows.iter_mut().enumerate() {
                    let den = ui.horizontal(|ui| beats_parts(ui, index, beats).1).inner;
                    if index == 0 {
                        first = den;
                    }
                }
            });
            output.drop_without_applying_deltas();
            first
        };
        let at = frame(Vec::new()).center();
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(at), button(true)]);
        frame(vec![button(false)]);
        frame(Vec::new());
        assert!(
            ctx.any_popup_open(),
            "the first row's list did not stay open"
        );
    }

    /// A key's name takes the same width whatever the key, so what follows
    /// it lines up from row to row.
    #[test]
    fn every_key_name_takes_the_same_width() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 300.0),
            )),
            ..Default::default()
        };
        let mut widths = Vec::new();
        let output = ctx.run_ui(input, |ui| {
            // Two characters, three, and four.
            for mut key in [60u8, 24, 13] {
                let row = ui.horizontal(|ui| key_control(ui, "", &mut key));
                widths.push(row.response.rect.width());
            }
        });
        output.drop_without_applying_deltas();
        assert!(
            widths.iter().all(|&w| (w - widths[0]).abs() < 0.01),
            "{widths:?}"
        );
    }

    /// A control showing its socket's value has no box around it, hovered or
    /// not: the missing box is what says it cannot be edited.
    #[test]
    fn a_control_showing_its_socket_has_no_box() {
        assert!(
            paints_a_box(false, None, false),
            "an editable control has one"
        );
        assert!(!paints_a_box(true, Some(0.5), false));
        assert!(!paints_a_box(true, Some(0.5), true));
    }
}
