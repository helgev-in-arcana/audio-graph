use audio_graph_engine::NodeId;
use std::collections::BTreeMap;

/// Independent error conditions in the current document, each retaining only its latest message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorSource {
    State,
    Graph,
    Processing,
    /// Notes the engine lost to its fixed limits. See [`note_loss_message`].
    Notes,
    /// A document written by a newer release, or holding nodes this one could
    /// not read.
    Compatibility,
}

#[derive(Default)]
pub(crate) struct Notifications {
    messages: [Option<String>; 5],
    // Children can recover independently while a document save error is still active.
    unavailable: BTreeMap<NodeId, String>,
}

impl Notifications {
    pub fn report(&mut self, source: ErrorSource, message: &str) {
        let current = &mut self.messages[source as usize];
        if current.as_deref() != Some(message) {
            *current = Some(message.to_owned());
        }
    }

    pub fn clear(&mut self, source: ErrorSource) {
        self.messages[source as usize] = None;
        if source == ErrorSource::State {
            self.unavailable.clear();
        }
    }

    pub fn child_unavailable(&mut self, node: NodeId, reason: String) {
        self.unavailable.insert(node, reason);
    }

    pub fn clear_child(&mut self, node: NodeId) {
        self.unavailable.remove(&node);
    }

    pub fn message(&self, source: ErrorSource) -> Option<String> {
        let mut message = self.messages[source as usize].clone();
        if source == ErrorSource::State {
            for reason in self.unavailable.values() {
                if let Some(text) = &mut message {
                    text.push_str("; ");
                }
                message.get_or_insert_default().push_str(reason);
            }
        }
        message
    }

    pub fn messages(&self) -> impl Iterator<Item = &str> {
        self.messages
            .iter()
            .flatten()
            .chain(self.unavailable.values())
            .map(String::as_str)
    }
}

/// What to tell the user about notes the engine lost, or `None` when it has
/// lost none.
///
/// The counts are running totals since the engine was last prepared, not per
/// block: a lost note-off leaves a note hanging long after the block that lost
/// it, so the message has to outlive that block to be of any use.
pub(crate) fn note_loss_message(dropped: u64, stolen: u64) -> Option<String> {
    let mut parts = Vec::new();
    if dropped > 0 {
        parts.push(format!(
            "{dropped} note event(s) were dropped because a note buffer was full"
        ));
    }
    if stolen > 0 {
        parts.push(format!(
            "{stolen} note(s) were cut off because more than {} were sounding at once",
            audio_graph_engine::MAX_LIVE_NOTES
        ));
    }
    (!parts.is_empty()).then(|| format!("{}.", parts.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing lost is nothing to say, and each kind of loss names itself.
    #[test]
    fn a_note_loss_message_names_only_what_was_lost() {
        assert_eq!(note_loss_message(0, 0), None);
        let dropped = note_loss_message(3, 0).unwrap();
        assert!(
            dropped.contains("3 note event(s) were dropped"),
            "{dropped}"
        );
        assert!(!dropped.contains("cut off"), "{dropped}");
        let both = note_loss_message(1, 2).unwrap();
        assert!(
            both.contains("1 note event(s)") && both.contains("2 note(s) were cut off"),
            "{both}"
        );
    }
}
