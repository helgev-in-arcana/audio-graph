use super::{Document, DocumentState, ErrorSource, Notifications, Patch, Shared};
use crate::{NodeDecision, Recovery, write_new_file};
use audio_graph_engine::NodeId;
use std::{
    path::Path,
    sync::{Arc, atomic::Ordering},
};

const CHANGED: &str = "The document has changed. Review the current document and try again.";

fn save_error(error: std::io::Error) -> String {
    // Localized OS messages may need glyphs missing from the editor's built-in fonts.
    let message = match error.kind() {
        std::io::ErrorKind::AlreadyExists => "File already exists. Choose another name.".to_owned(),
        kind => format!("Could not save the file ({kind})."),
    };
    match error.raw_os_error() {
        Some(code) => format!("{message} (OS error {code})"),
        None => message,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExportStamp {
    pub(crate) epoch: u64,
    receipt: u64,
    revision: Option<u64>,
}

impl Shared {
    pub fn recovery(&self) -> Option<(u64, Arc<Recovery>)> {
        let patch = self.patch();
        match &patch.content {
            DocumentState::Retained { recovery, .. } => Some((patch.document, recovery.clone())),
            DocumentState::Editable(_) => None,
        }
    }

    pub fn apply_recovery(
        &self,
        epoch: u64,
        choices: &[NodeDecision],
        deduplicate: bool,
    ) -> Result<(), String> {
        let (current, recovery) = self.recovery().ok_or(CHANGED)?;
        if current != epoch {
            return Err(CHANGED.into());
        }
        let next = recovery.preview(choices, deduplicate)?;
        self.commit_recovery(epoch, next)
    }

    pub(super) fn commit_recovery(&self, epoch: u64, document: Document) -> Result<(), String> {
        if !self.on_main_thread() {
            return Err("Recovery requires the owner thread".into());
        }
        let json = document.encode()?;
        let settings = document.settings();
        let has_children = document.children().next().is_some();
        {
            let mut patch = self.patch();
            let DocumentState::Retained { receipt, .. } = &patch.content else {
                return Err(CHANGED.into());
            };
            if patch.document != epoch {
                return Err(CHANGED.into());
            }
            let next = epoch
                .checked_add(1)
                .ok_or("document generation exhausted")?;
            // A retained patch has no native children. Publish the new cache
            // before any reentrant native call can ask the host to save it.
            self.params.state.commit_recovery(*receipt, json)?;
            self.quantum.store(settings.sub_block, Ordering::Relaxed);
            self.resolution
                .store(settings.param_resolution, Ordering::Relaxed);
            *patch = Patch {
                content: DocumentState::Editable(document),
                document: next,
                compile_error: None,
                notifications: Notifications::default(),
            };
        }
        self.request_reset();
        self.changed();
        let result = if has_children {
            let known = audio_graph_settings::catalogue_path()
                .map_or_else(Vec::new, |p| plugin_scan::catalogue::cached(&p));
            self.find_missing_children(&known).map(|_| ())
        } else {
            self.finish_child_edit(Ok(()))
        };
        if let Err(error) = result {
            self.report_error(self.document_generation(), ErrorSource::Graph, &error);
        }
        Ok(())
    }

    pub(crate) fn export_stamp(&self) -> Result<ExportStamp, String> {
        let patch = self.patch();
        let receipt = self.params.state.generation();
        let revision = match &patch.content {
            DocumentState::Retained {
                receipt: expected, ..
            } if *expected != receipt => return Err(CHANGED.into()),
            DocumentState::Retained { .. } => None,
            DocumentState::Editable(doc) => Some(doc.revision()),
        };
        Ok(ExportStamp {
            epoch: patch.document,
            receipt,
            revision,
        })
    }

    pub(crate) fn check_stamp(&self, stamp: ExportStamp) -> Result<(), String> {
        if self.export_stamp()? != stamp {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    pub(crate) fn save_original(
        &self,
        stamp: ExportStamp,
        index: Option<usize>,
        path: &Path,
    ) -> Result<(), String> {
        let (epoch, recovery) = self.recovery().ok_or(CHANGED)?;
        if epoch != stamp.epoch {
            return Err(CHANGED.into());
        }
        let bytes = match index {
            Some(index) => recovery.record(index).ok_or("Cannot isolate this record")?,
            None => recovery.original(),
        };
        self.check_stamp(stamp)?;
        write_new_file(path, bytes).map_err(save_error)?;
        self.check_stamp(stamp)
    }

    pub(crate) fn export_file(
        &self,
        stamp: ExportStamp,
        node: Option<NodeId>,
        path: &Path,
        allow_cached: bool,
    ) -> Result<Option<String>, String> {
        self.check_stamp(stamp)?;
        let (snapshot, failures) = self
            .params
            .state
            .exclusive_capture(|receipt| -> Result<_, String> {
                if stamp.receipt != receipt {
                    return Err(CHANGED.into());
                }
                let capture = self
                    .capture_children(node)
                    .ok_or("Child state is busy. Try again.")?;
                // An external save can be the last successful snapshot before a
                // child fails. Keep it without publishing an unsolicited DAW save.
                let mut patch = self.patch();
                if patch.document != stamp.epoch || self.params.state.generation() != receipt {
                    return Err(CHANGED.into());
                }
                let document = patch.content.editable_mut().ok_or(CHANGED)?;
                if !document.apply_snapshots(stamp.revision.ok_or(CHANGED)?, capture.updates) {
                    return Err(CHANGED.into());
                }
                Ok((document.clone(), capture.failures))
            })
            .ok_or("A preset or another save is pending. Try again.")??;
        let stamp = ExportStamp {
            revision: Some(snapshot.revision()),
            ..stamp
        };
        let mut warnings = Vec::new();
        for (id, message) in failures {
            let index = snapshot
                .graph()
                .nodes
                .iter()
                .position(|node| node.id == id)
                .ok_or(CHANGED)?;
            let message = format!("node {} · {message}", index + 1);
            if snapshot.child(id).is_none_or(|child| child.state.is_none()) {
                return Err(format!("No saved state is available for {message}"));
            }
            warnings.push(message);
        }
        if !warnings.is_empty() && !allow_cached {
            return Err(format!(
                "Latest state unavailable: {}. Allow the last saved state to continue.",
                warnings.join(", ")
            ));
        }
        let bytes = match node {
            Some(id) => snapshot.encode_node(id)?,
            None => snapshot.encode()?,
        };
        self.check_stamp(stamp)?;
        write_new_file(path, bytes.as_bytes()).map_err(save_error)?;
        self.check_stamp(stamp)?;
        Ok((!warnings.is_empty()).then(|| {
            format!(
                "Saved using the last captured state for {}",
                warnings.join(", ")
            )
        }))
    }
}
