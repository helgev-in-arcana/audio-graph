use super::{Command, Shared};
use crate::{NodeDecision, Recovery, shared::ExportStamp};
use audio_graph_engine::NodeId;
use egui::{Color32, RichText, Ui};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

enum Operation {
    Export(Option<NodeId>, bool),
    Backup(Option<usize>),
    Apply(Vec<NodeDecision>, bool),
    Reset,
}

type FileResult = Result<Option<String>, String>;
type Outcome = Arc<Mutex<Option<FileResult>>>;

pub(super) struct Action {
    stamp: ExportStamp,
    epoch: u64,
    path: PathBuf,
    operation: Operation,
    result: Outcome,
}

impl Action {
    pub(super) fn run(self, shared: &Shared) {
        let Self {
            stamp,
            epoch,
            path,
            operation,
            result,
        } = self;
        let response = shared.check_stamp(stamp).and_then(|()| match operation {
            Operation::Export(node, allow_cached) => {
                shared.export_file(stamp, node, &path, allow_cached)
            }
            Operation::Backup(index) => shared.save_original(stamp, index, &path).map(|()| None),
            Operation::Apply(choices, dedup) => {
                shared.apply_recovery(epoch, &choices, dedup).map(|()| None)
            }
            Operation::Reset => {
                shared
                    .edit_graph(epoch, crate::GraphEdit::Reset)
                    .and_then(|changed| {
                        changed
                            .then_some(None)
                            .ok_or_else(|| "The document changed.".to_owned())
                    })
            }
        });
        *result.lock().unwrap() = Some(response);
    }
}

#[derive(Default)]
pub(super) struct FilePanel {
    epoch: Option<u64>,
    open: bool,
    path: String,
    export_node: Option<NodeId>,
    record: Option<usize>,
    cached: bool,
    backup: bool,
    backed_up: bool,
    choices: Vec<NodeDecision>,
    deduplicate: bool,
    reset: bool,
    pending: Option<Outcome>,
    status: Option<FileResult>,
}

impl FilePanel {
    pub(super) fn toolbar(&mut self, ui: &mut Ui, shared: &Shared, commands: &mut Vec<Command>) {
        let epoch = shared.document_generation();
        if self.epoch != Some(epoch) {
            *self = Self {
                epoch: Some(epoch),
                ..Default::default()
            };
        }
        if let Some(handle) = &self.pending {
            let result = handle.lock().unwrap().take();
            if let Some(result) = result {
                self.backed_up = self.backup && result.is_ok();
                self.status = Some(result);
                self.pending = None;
            }
        }
        if shared.recovery().is_some() {
            return;
        }
        if ui.selectable_label(self.open, "Export…").clicked() {
            self.open = !self.open;
        }
        if self.open {
            let mut open = true;
            egui::Window::new("Export a preset")
                .open(&mut open)
                .resizable(true)
                .default_width(410.0)
                .show(ui.ctx(), |ui| {
                    ui.add_enabled_ui(self.pending.is_none(), |ui| {
                        self.export_form(ui, shared, commands)
                    });
                    self.feedback(ui);
                });
            self.open = open;
        }
    }

    fn export_form(&mut self, ui: &mut Ui, shared: &Shared, commands: &mut Vec<Command>) {
        let options: Vec<_> = {
            let patch = shared.patch();
            let Some(graph) = patch.graph() else {
                return;
            };
            graph
                .nodes
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    let name = n.kind.title();
                    let [x, y] = n.pos;
                    (n.id, format!("{} · {name} ({x:.0}, {y:.0})", i + 1))
                })
                .collect()
        };
        let name = match self.export_node {
            None => "Whole graph",
            Some(id) => options
                .iter()
                .find(|(n, _)| *n == id)
                .map_or("Missing node", |(_, name)| name.as_str()),
        };
        let old = self.export_node;
        egui::ComboBox::from_id_salt("export-node")
            .selected_text(name)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.export_node, None, "Whole graph");
                for (id, name) in &options {
                    ui.selectable_value(&mut self.export_node, Some(*id), name);
                }
            });
        if self.export_node != old {
            self.status = None;
            self.cached = false;
        }
        ui.weak(if self.export_node.is_some() {
            "Includes settings and Always On. Placement and wires stay in this graph."
        } else {
            "Includes slot names and bindings. The host keeps slot values and automation."
        });
        ui.checkbox(
            &mut self.cached,
            "Allow last saved state if a child cannot be captured",
        );
        self.destination(ui);
        if ui
            .add_enabled(!self.path.trim().is_empty(), egui::Button::new("Save JSON"))
            .clicked()
        {
            self.queue(
                shared,
                commands,
                Operation::Export(self.export_node, self.cached),
            );
        }
    }

    fn ready_to_commit(&self) -> bool {
        self.pending.is_none() && (!self.backup || self.backed_up)
    }

    fn queue(&mut self, shared: &Shared, commands: &mut Vec<Command>, operation: Operation) {
        let Some(epoch) = self.epoch else {
            return;
        };
        if self.pending.is_some()
            || (matches!(operation, Operation::Apply(..) | Operation::Reset)
                && !self.ready_to_commit())
        {
            return;
        }
        let stamp = match shared.export_stamp() {
            Ok(s) if s.epoch == epoch => s,
            Ok(_) => return,
            Err(e) => {
                self.status = Some(Err(e));
                return;
            }
        };
        let result = Outcome::default();
        commands.push(Command::Files(Action {
            epoch,
            stamp,
            operation,
            path: PathBuf::from(self.path.trim()),
            result: result.clone(),
        }));
        self.pending = Some(result);
        self.status = None;
    }

    fn feedback(&self, ui: &mut Ui) {
        if self.pending.is_some() {
            ui.spinner();
        } else if let Some(status) = &self.status {
            match status {
                Ok(Some(warning)) => {
                    ui.colored_label(ui.visuals().warn_fg_color, warning);
                }
                Ok(None) => {
                    ui.label("Saved.");
                }
                Err(e) => {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
            }
        }
    }

    fn destination(&mut self, ui: &mut Ui) {
        ui.label("New file path (existing files are never overwritten)");
        if ui
            .add(
                egui::TextEdit::singleline(&mut self.path)
                    .desired_width(f32::INFINITY)
                    .hint_text("Full path including file name"),
            )
            .changed()
        {
            self.backed_up = false;
            self.status = None;
        }
    }

    pub(super) fn recovery(
        &mut self,
        ui: &mut Ui,
        shared: &Shared,
        epoch: u64,
        report: &Recovery,
        commands: &mut Vec<Command>,
    ) {
        if self.epoch != Some(epoch) {
            return;
        }
        self.choices
            .resize(report.nodes().len(), NodeDecision::Keep);
        egui::ScrollArea::vertical()
            .id_salt("recovery")
            .show(ui, |ui| {
                ui.heading("Recover saved graph");
                ui.label(
                    "Playback and editing are paused. Host saves preserve the original \
                     until you apply a change.",
                );
                ui.colored_label(ui.visuals().error_fg_color, report.reason());
                if !report.nodes().is_empty() {
                    overview(ui, report);
                }
                if let Some(reason) = report.blocked()
                    && reason != report.reason()
                {
                    ui.label(reason);
                }
                ui.add_enabled_ui(self.pending.is_none(), |ui| {
                    ui.separator();
                    ui.checkbox(&mut self.backup, "Save an exact copy before making changes");
                    if self.backup {
                        self.backup_form(ui, report, shared, commands);
                    }
                    self.feedback(ui);
                    ui.separator();
                    self.suggestions(ui, report, shared, commands);
                    ui.separator();
                    self.reset_controls(ui, shared, commands);
                });
            });
    }

    fn backup_form(
        &mut self,
        ui: &mut Ui,
        report: &Recovery,
        shared: &Shared,
        commands: &mut Vec<Command>,
    ) {
        let old = self.record;
        let label = self.record.map_or_else(
            || "Original graph".to_owned(),
            |i| format!("Original node {}", i + 1),
        );
        egui::ComboBox::from_id_salt("raw-record")
            .selected_text(label)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.record, None, "Original graph");
                for (i, n) in report.nodes().iter().enumerate() {
                    ui.selectable_value(
                        &mut self.record,
                        Some(i),
                        format!("{} · {}", i + 1, n.title),
                    );
                }
            });
        if old != self.record {
            self.backed_up = false;
            self.status = None;
        }
        ui.weak("This copy may contain invalid data. It is not a validated preset.");
        self.destination(ui);
        if ui
            .add_enabled(
                !self.path.trim().is_empty(),
                egui::Button::new("Save original"),
            )
            .clicked()
        {
            self.queue(shared, commands, Operation::Backup(self.record));
        }
    }

    fn suggestions(
        &mut self,
        ui: &mut Ui,
        report: &Recovery,
        shared: &Shared,
        commands: &mut Vec<Command>,
    ) {
        let blocked = report.blocked().is_some();
        if blocked {
            ui.label("The graph cannot be repaired here. Keep the original for a compatible version or load a different preset.");
        } else {
            ui.heading("Review changes");
        }
        for (i, node) in report.nodes().iter().enumerate() {
            let Some(error) = &node.error else { continue };
            ui.push_id(i, |ui| {
                ui.group(|ui| {
                    ui.label(RichText::new(format!("Node {} · {}", i + 1, node.title)).strong());
                    if let Some(id) = node.id {
                        ui.weak(id.to_string());
                    }
                    ui.colored_label(ui.visuals().error_fg_color, error);
                    if blocked {
                        return;
                    }
                    let choice = &mut self.choices[i];
                    ui.horizontal_wrapped(|ui| {
                        ui.selectable_value(choice, NodeDecision::Keep, "Pending");
                        if node.can_repair() {
                            ui.selectable_value(choice, NodeDecision::Repair, "Repair");
                        }
                        if node.can_reset() {
                            ui.selectable_value(choice, NodeDecision::Reset, "Reset settings");
                        }
                        ui.selectable_value(choice, NodeDecision::Remove, "Remove");
                    });
                    for effect in report.impact(i, *choice) {
                        ui.label(effect);
                    }
                })
            });
        }
        if blocked {
            return;
        }
        if report.duplicate_links() > 0 {
            ui.checkbox(
                &mut self.deduplicate,
                format!(
                    "Remove {} identical duplicate wire(s)",
                    report.duplicate_links()
                ),
            );
        }
        let ready = report
            .nodes()
            .iter()
            .zip(&self.choices)
            .all(|(n, d)| n.error.is_none() || *d != NodeDecision::Keep)
            && (report.duplicate_links() == 0 || self.deduplicate);
        if ui
            .add_enabled(
                ready && self.ready_to_commit() && !self.reset,
                egui::Button::new("Apply selected changes"),
            )
            .clicked()
        {
            self.queue(
                shared,
                commands,
                Operation::Apply(self.choices.clone(), self.deduplicate),
            );
        }
    }

    fn reset_controls(&mut self, ui: &mut Ui, shared: &Shared, commands: &mut Vec<Command>) {
        ui.checkbox(
            &mut self.reset,
            "Discard the entire graph, all child states and slot assignments",
        );
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    self.reset && self.ready_to_commit(),
                    egui::Button::new("Replace with new graph"),
                )
                .clicked()
            {
                self.queue(shared, commands, Operation::Reset);
            }
            if ui.button("Cancel changes").clicked() {
                self.choices.fill(NodeDecision::Keep);
                self.deduplicate = false;
                self.reset = false;
            }
        });
    }
}

fn overview(ui: &mut Ui, report: &Recovery) {
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(1.), 164.),
        egui::Sense::hover(),
    );
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 5., ui.visuals().extreme_bg_color);
    let mut min = [f64::INFINITY; 2];
    let mut max = [f64::NEG_INFINITY; 2];
    for pos in report.nodes().iter().filter_map(|n| n.position) {
        for k in 0..2 {
            min[k] = min[k].min(pos[k] as f64);
            max[k] = max[k].max(pos[k] as f64);
        }
    }
    let positions: Vec<_> = report
        .nodes()
        .iter()
        .map(|n| {
            n.position.map(|p| {
                let mut center = rect.center();
                for k in 0..2 {
                    let range = (max[k] - min[k]).max(1.0);
                    let normalized = (p[k] as f64 - (max[k] + min[k]) / 2.) / range;
                    center[k] += normalized as f32 * (rect.size()[k] - [116., 38.][k]).max(0.);
                }
                center
            })
        })
        .collect();
    let points: std::collections::BTreeMap<_, _> = report
        .nodes()
        .iter()
        .zip(&positions)
        .filter_map(|(n, p)| Some((n.id?, (*p)?)))
        .collect();
    for link in report.links() {
        if let (Some(a), Some(b)) = (points.get(&link.from.node), points.get(&link.to.node)) {
            painter.line_segment(
                [*a, *b],
                egui::Stroke::new(1.5, ui.visuals().weak_text_color()),
            );
        }
    }
    for (i, (node, pos)) in report.nodes().iter().zip(positions).enumerate() {
        if let Some(center) = pos {
            let color = if node.error.is_some() {
                Color32::from_rgb(146, 47, 46)
            } else {
                Color32::from_rgb(45, 82, 95)
            };
            let tile = egui::Rect::from_center_size(center, egui::vec2(106., 27.));
            painter.rect_filled(tile, 4., color);
            painter.with_clip_rect(tile.intersect(rect)).text(
                center,
                egui::Align2::CENTER_CENTER,
                format!(
                    "{}  {}",
                    i + 1,
                    node.title.chars().take(12).collect::<String>()
                ),
                egui::FontId::proportional(12.),
                Color32::WHITE,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Document, NodePreset, Wrapper};

    fn frame(panel: &mut FilePanel, shared: &Shared, commands: &mut Vec<Command>) {
        let context = egui::Context::default();
        let output = context.run_ui(egui::RawInput::default(), |ui| {
            panel.toolbar(ui, shared, commands);
            if let Some((epoch, r)) = shared.recovery() {
                panel.recovery(ui, shared, epoch, &r, commands);
            }
        });
        output.drop_without_applying_deltas();
    }

    fn dispatch(commands: &mut Vec<Command>, shared: &Shared) {
        let Command::Files(action) = commands.pop().unwrap() else {
            panic!("file request expected")
        };
        action.run(shared);
    }

    fn filename() -> String {
        std::env::temp_dir()
            .join(format!(
                "ag-{}.json",
                audio_graph_engine::NodeInstanceId::new()
            ))
            .display()
            .to_string()
    }

    fn check_name_conflict(panel: &mut FilePanel, shared: &Shared, operation: Operation) {
        let mut commands = vec![];
        panel.queue(shared, &mut commands, operation);
        dispatch(&mut commands, shared);
        frame(panel, shared, &mut commands);
        let message = panel.status.as_ref().unwrap().as_ref().unwrap_err();
        assert!(message.is_ascii());
        assert!(message.contains("already exists"));
        assert!(message.contains("OS error"));
    }

    /// A failed backup cannot authorize a reset. Reopening the editor retains the original bytes.
    #[test]
    fn backup_is_bound_to_the_displayed_input() {
        let wrapper = Wrapper::default();
        let shared = wrapper.shared();
        let text =
            Document::new()
                .encode()
                .unwrap()
                .replacen("\"channels\":2", "\"channels\":9", 1);
        shared.params().state.replace(text.clone());
        let receipt = shared.params().state.generation();
        shared.retain_state(&text, "invalid width".into(), receipt);
        shared.params().state.acknowledge(receipt);
        let mut panel = FilePanel::default();
        let mut commands = vec![];
        frame(&mut panel, shared, &mut commands);
        panel.backup = true;
        panel.path = std::env::temp_dir().display().to_string();
        panel.queue(shared, &mut commands, Operation::Backup(None));
        dispatch(&mut commands, shared);
        frame(&mut panel, shared, &mut commands);
        assert!(matches!(panel.status, Some(Err(_))));
        panel.queue(shared, &mut commands, Operation::Reset);
        assert!(commands.is_empty());
        let (_, report) = shared.recovery().unwrap();
        for index in [None, Some(0)] {
            panel.path = filename();
            panel.record = index;
            panel.queue(shared, &mut commands, Operation::Backup(index));
            assert!(!panel.ready_to_commit());
            dispatch(&mut commands, shared);
            frame(&mut panel, shared, &mut commands);
            assert!(panel.ready_to_commit());
            check_name_conflict(&mut panel, shared, Operation::Backup(index));
            assert!(!panel.ready_to_commit());
            let expected = index.map_or(report.original(), |i| report.record(i).unwrap());
            assert_eq!(std::fs::read(&panel.path).unwrap(), expected);
            std::fs::remove_file(&panel.path).unwrap();
        }
        drop(panel);
        let pending_edit = shared.params().state.state_change_flag();
        assert!(!pending_edit.load(std::sync::atomic::Ordering::Acquire));
        let mut next = FilePanel::default();
        frame(&mut next, shared, &mut commands);
        assert_eq!(shared.recovery().unwrap().1.original(), text.as_bytes());
        next.path = filename();
        next.queue(shared, &mut commands, Operation::Backup(None));
        shared.params().state.replace("another preset".into());
        dispatch(&mut commands, shared);
        assert!(!std::path::Path::new(&next.path).exists());
        assert_eq!(shared.params().state.current(), "another preset");
        assert!(shared.start_new_graph().is_err());
        assert!(!pending_edit.load(std::sync::atomic::Ordering::Acquire));
        let receipt = shared.params().state.generation();
        shared.retain_state("another preset", "invalid JSON".into(), receipt);
        shared.params().state.acknowledge(receipt);
        shared.start_new_graph().unwrap();
        assert!(pending_edit.load(std::sync::atomic::Ordering::Acquire));
    }

    /// Exporting a preset is independent of DAW saves and cannot use stale canvas selections.
    #[test]
    fn normal_export_checks_the_source_revision() {
        let wrapper = Wrapper::default();
        let shared = wrapper.shared();
        let mut panel = FilePanel::default();
        let mut commands = vec![];
        frame(&mut panel, shared, &mut commands);
        panel.open = true;
        frame(&mut panel, shared, &mut commands);
        for node in [None, Some(0)] {
            panel.path = filename();
            panel.queue(shared, &mut commands, Operation::Export(node, false));
            dispatch(&mut commands, shared);
            frame(&mut panel, shared, &mut commands);
            assert!(matches!(panel.status, Some(Ok(None))));
            check_name_conflict(&mut panel, shared, Operation::Export(node, false));
            let raw = std::fs::read(&panel.path).unwrap();
            if node.is_none() {
                Document::from_bytes(&raw).unwrap();
            } else {
                NodePreset::from_bytes(&raw).unwrap();
            }
            std::fs::remove_file(&panel.path).unwrap();
        }
        panel.queue(shared, &mut commands, Operation::Export(Some(0), false));
        shared
            .edit_graph_data(|g| g.nodes[0].pos = [2., 3.])
            .unwrap();
        dispatch(&mut commands, shared);
        frame(&mut panel, shared, &mut commands);
        assert!(matches!(panel.status, Some(Err(_))));
        assert!(!std::path::Path::new(&panel.path).exists());
    }

    /// A failed capture can only reuse the latest chunk with consent and a visible warning.
    #[test]
    fn export_reports_which_child_used_the_last_capture() {
        use plugin_host::ParamId;
        use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};

        let _thread = plugin_host::init_thread().unwrap();
        let build = std::env::current_exe().unwrap();
        let build = build.parent().unwrap().parent().unwrap();
        let fixture = build.join("editor-export-cache.clap");
        std::fs::copy(
            build.join(format!("{DLL_PREFIX}clap_test_plugin{DLL_SUFFIX}")),
            &fixture,
        )
        .unwrap();
        let wrapper = Wrapper::default();
        let shared = wrapper.shared();
        shared
            .edit_graph_data(|graph| {
                let id = graph.add(audio_graph_engine::NodeKind::NoteIn, [0.; 2]);
                graph.remove(id);
            })
            .unwrap();
        let child = shared.load(&fixture).unwrap();
        let ordinal = shared.graph().nodes.len();
        let baseline = shared.params().state.current();
        let mut panel = FilePanel::default();
        let mut commands = vec![];
        frame(&mut panel, shared, &mut commands);
        let set = |id, value| {
            shared
                .main()
                .host
                .set_sub_param(0, ParamId(id), value)
                .unwrap();
        };
        set(0, 2.0);
        for (target, fail, allow) in [
            (None, false, false),
            (Some(child), true, false),
            (Some(child), true, true),
        ] {
            if fail {
                set(5, 13.0);
            }
            panel.path = filename();
            panel.queue(shared, &mut commands, Operation::Export(target, allow));
            dispatch(&mut commands, shared);
            frame(&mut panel, shared, &mut commands);
            assert_eq!(shared.params().state.current(), baseline);
            if fail && !allow {
                assert!(matches!(panel.status, Some(Err(_))));
                assert!(!std::path::Path::new(&panel.path).exists());
                continue;
            }
            let warning = panel.status.take().unwrap().unwrap();
            if fail {
                assert!(warning.unwrap().contains(&format!("node {ordinal} · ")));
            } else {
                assert!(warning.is_none());
            }
            let raw = std::fs::read(&panel.path).unwrap();
            std::fs::remove_file(&panel.path).unwrap();
            let data: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            let record = if target.is_some() {
                &data
            } else {
                &data["graph"]["nodes"][ordinal - 1]
            };
            let bytes = crate::base64_decode(record["data"]["state"].as_str().unwrap()).unwrap();
            assert_eq!(f64::from_le_bytes(bytes[..8].try_into().unwrap()), 2.0);
        }
    }
}
