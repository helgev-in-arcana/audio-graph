//! The wrapper's host-visible parameters.
//!
//! The sub-plugin's parameters are not published directly to the DAW. Instead,
//! the host sees a fixed bank of generic slots that the user binds to sub-plugin
//! parameters inside the wrapper. This decoupling allows sub-plugins to be swapped
//! without breaking host automation lanes.

use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use crate::config::SLOT_COUNT;
use nice_plug::params::persist::PersistentField;
use nice_plug::prelude::*;

/// Serialised wrapper state, carried through nice-plug's `#[persist]` support.
///
/// A string rather than a struct because the payload includes the sub-plugin's
/// opaque chunk, and nice-plug persists fields as JSON strings.
#[derive(Default)]
pub struct PersistedState {
    mailbox: parking_lot::Mutex<StateMailbox>,
    capture: OnceLock<OwnerCapture>,
    pending_edit: Arc<AtomicBool>,
}

struct OwnerCapture {
    thread: std::thread::ThreadId,
    run: Box<dyn Fn() -> Option<String> + Send + Sync>,
}

#[derive(Default)]
struct StateMailbox {
    json: String,
    received: u64,
    applied: Option<u64>,
    capturing: bool,
}

pub(crate) struct ReceivedState {
    pub generation: u64,
    pub json: String,
}

impl PersistedState {
    /// The DAW owns the document's saved status. This flag only requests one
    /// notification after the current main-thread task releases its locks.
    pub(crate) fn state_change_flag(&self) -> Arc<AtomicBool> {
        self.pending_edit.clone()
    }

    pub(crate) fn edited(&self) {
        self.pending_edit.store(true, Ordering::Release);
    }

    pub fn current(&self) -> String {
        self.mailbox.lock().json.clone()
    }

    pub fn replace(&self, json: String) {
        let mut mailbox = self.mailbox.lock();
        self.pending_edit.store(false, Ordering::Release);
        mailbox.received = mailbox
            .received
            .checked_add(1)
            .expect("state generation exhausted");
        mailbox.json = json;
    }

    pub(crate) fn received(&self) -> ReceivedState {
        let mailbox = self.mailbox.lock();
        ReceivedState {
            generation: mailbox.received,
            json: mailbox.json.clone(),
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.mailbox.lock().received
    }

    /// Updating the cache in the same critical section as the generation check
    /// prevents an older recovery window from overwriting a newly delivered preset.
    pub(crate) fn commit_recovery(&self, receipt: u64, json: String) -> Result<(), String> {
        let mut mailbox = self.mailbox.lock();
        if mailbox.received != receipt || mailbox.applied != Some(receipt) || mailbox.capturing {
            return Err("The host state changed or a save is in progress.".into());
        }
        mailbox.json = json;
        self.edited();
        Ok(())
    }

    pub(crate) fn acknowledge(&self, generation: u64) -> bool {
        let mut mailbox = self.mailbox.lock();
        if mailbox.received != generation {
            return false;
        }
        mailbox.applied = Some(generation);
        true
    }

    pub(crate) fn is_unseen(&self) -> bool {
        let mailbox = self.mailbox.lock();
        mailbox.applied != Some(mailbox.received)
    }

    #[cfg(test)]
    pub(crate) fn capture_in_progress(&self) -> bool {
        self.mailbox.lock().capturing
    }

    pub(crate) fn install_capture(
        &self,
        capture: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) {
        assert!(
            self.capture
                .set(OwnerCapture {
                    thread: std::thread::current().id(),
                    run: Box::new(capture),
                })
                .is_ok(),
            "state capture already installed"
        );
    }

    pub(crate) fn exclusive_capture<T>(&self, run: impl FnOnce(u64) -> T) -> Option<T> {
        let capture = self.capture.get()?;
        if std::thread::current().id() != capture.thread {
            return None;
        }
        let received = {
            let mut mailbox = self.mailbox.lock();
            if mailbox.capturing
                || (mailbox.received != 0 && mailbox.applied != Some(mailbox.received))
            {
                return None;
            }
            mailbox.capturing = true;
            mailbox.received
        };
        let _guard = CaptureGuard(self);
        Some(run(received))
    }

    pub(crate) fn capture_now(&self) {
        self.exclusive_capture(|received| {
            let capture = self.capture.get().expect("installed capture");
            if let Some(json) = (capture.run)() {
                let mut mailbox = self.mailbox.lock();
                if mailbox.received == received {
                    mailbox.json = json;
                    mailbox.applied = Some(received);
                }
            }
        });
    }
}

struct CaptureGuard<'a>(&'a PersistedState);

impl Drop for CaptureGuard<'_> {
    fn drop(&mut self) {
        self.0.mailbox.lock().capturing = false;
    }
}

impl<'a> PersistentField<'a, String> for PersistedState {
    fn set(&self, new_value: String) {
        self.replace(new_value);
    }

    fn map<F, R>(&self, f: F) -> R
    where
        F: Fn(&String) -> R,
    {
        self.capture_now();
        f(&self.current())
    }
}

#[derive(Params)]
pub struct WrapperParams {
    /// Everything the wrapper owns that is not a slot value: the slot table,
    /// the bindings, which sub-plugin is loaded, and its state chunk.
    ///
    /// Kept as one persisted blob rather than many fields so its layout can
    /// evolve without inventing a new parameter each time.
    #[persist = "wrapper-state"]
    pub state: PersistedState,

    /// The slot values themselves.
    ///
    /// Their IDs are the stable strings `slot_1`..`slot_32` (generated by array
    /// nesting). nice-plug derives VST3 ParamIDs deterministically by hashing
    /// the string ID, ensuring DAW automation survives sub-plugin swaps.
    ///
    /// Groups are omitted so the host displays a flat list (`Audio Graph FX > Slot 1`)
    /// rather than creating nested sub-groups.
    #[nested(array)]
    pub slots: [SlotParam; SLOT_COUNT],
}

#[derive(Params)]
pub struct SlotParam {
    #[id = "slot"]
    pub value: FloatParam,
}

impl SlotParam {
    /// `index` is zero-based; the name is not.
    ///
    /// nice-plug numbers array elements from 1 in the parameter id, so a
    /// zero-based display name would disagree with the DAW about which slot is
    /// which — and the id is the thing automation is attached to.
    fn new(index: usize) -> SlotParam {
        SlotParam {
            // Plain 0..1: the slot itself has no units. The mapping onto the
            // bound parameter's real range happens in the adapter, where the
            // range is actually known.
            value: FloatParam::new(
                format!("Slot {}", index + 1),
                0.0,
                FloatRange::Linear { min: 0.0, max: 1.0 },
            ),
        }
    }
}

impl Default for SlotParam {
    fn default() -> Self {
        SlotParam::new(0)
    }
}

impl Default for WrapperParams {
    fn default() -> Self {
        WrapperParams {
            state: PersistedState::default(),
            slots: std::array::from_fn(SlotParam::new),
        }
    }
}

impl WrapperParams {
    pub fn new() -> Arc<WrapperParams> {
        Arc::new(WrapperParams::default())
    }

    /// Current slot values, in the order the adapter expects.
    pub fn slot_values(&self, out: &mut Vec<f64>) {
        out.clear();
        out.extend(self.slots.iter().map(|s| s.value.value() as f64));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// An unapplied preset wins over an in-flight capture of the preceding document.
    #[test]
    fn an_incoming_preset_cannot_be_overwritten_by_capture() {
        let state = Arc::new(PersistedState::default());
        let weak = Arc::downgrade(&state);
        state.install_capture(move || {
            weak.upgrade().unwrap().replace("incoming".into());
            Some("old capture".into())
        });
        assert_eq!(state.map(Clone::clone), "incoming");
        assert!(state.is_unseen());
        assert_eq!(state.map(Clone::clone), "incoming");
    }

    /// Reentrant serialization reads the committed cache without entering capture twice.
    #[test]
    fn reentrant_capture_uses_the_committed_cache() {
        let state = Arc::new(PersistedState::default());
        state.replace("committed".into());
        assert!(state.acknowledge(state.received().generation));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let weak = Arc::downgrade(&state);
        state.install_capture(move || {
            seen.fetch_add(1, Ordering::Relaxed);
            assert_eq!(weak.upgrade().unwrap().map(Clone::clone), "committed");
            Some("captured".into())
        });
        assert_eq!(state.map(Clone::clone), "captured");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    /// An overlapping cache-only save cannot suppress a native capture on the owner thread.
    #[test]
    fn a_non_owner_save_never_reserves_the_owner_capture() {
        use std::sync::mpsc;
        use std::time::Duration;
        let state = PersistedState::default();
        state.replace("cached".into());
        assert!(state.acknowledge(state.received().generation));
        let owner = std::thread::current().id();
        let (started, seen) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let released = parking_lot::Mutex::new(released);
        let entered = started.clone();
        state.install_capture(move || {
            if std::thread::current().id() == owner {
                return Some("fresh".into());
            }
            entered.send(true).unwrap();
            released
                .lock()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            None
        });
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let json = state.map(Clone::clone);
                started.send(false).unwrap();
                json
            });
            let blocked = seen.recv_timeout(Duration::from_secs(5)).unwrap();
            let owner_json = state.map(Clone::clone);
            if blocked {
                release.send(()).unwrap();
            }
            assert_eq!(worker.join().unwrap(), "cached");
            assert_eq!(owner_json, "fresh");
        });
    }

    /// Applying an earlier delivery cannot acknowledge a later preset, even when its bytes match.
    #[test]
    fn receipt_identity_does_not_depend_on_json_equality() {
        let state = PersistedState::default();
        state.replace("same".into());
        let earlier = state.received();
        state.replace("same".into());
        assert!(!state.acknowledge(earlier.generation));
        assert!(state.is_unseen());
    }
}
