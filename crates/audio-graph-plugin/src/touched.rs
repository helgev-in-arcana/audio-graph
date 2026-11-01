//! Which parameter the user last moved in each sub-plugin's own window.
//!
//! What "learn" on a plugin node reads: arm it, move a control in the plugin's
//! window, and that parameter gets a socket. The edit reaches the wrapper on
//! whichever thread the format delivers it — VST3's `performEdit` on the UI
//! thread, CLAP's output events on the audio thread while it is processing —
//! so the record is a table of atomics that neither side has to lock.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use audio_graph_engine::Touch;

use crate::config::MAX_INSTANCES;

/// One entry per instance: the parameter id in the low half, and in the high
/// half the number of the edit that set it, so a second touch of the same
/// parameter is still a new touch.
pub struct Touched {
    last: [TouchSlot; MAX_INSTANCES],
    edits: AtomicU32,
}

impl Default for Touched {
    fn default() -> Self {
        Touched {
            last: std::array::from_fn(|_| TouchSlot::default()),
            edits: AtomicU32::new(0),
        }
    }
}

#[derive(Default)]
struct TouchSlot {
    occupied: AtomicBool,
    source: AtomicU64,
    entry: AtomicU64,
}

impl Touched {
    pub fn record(&self, source: subhost_adapter::InstanceId, param: u32) {
        let Some(slot) = self.last.get(source.index as usize) else {
            return;
        };
        // A touch is UI telemetry. Contention drops a sample rather than delaying
        // audio or pairing one native occupant with another occupant's edit.
        if slot
            .occupied
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let edit = self
            .edits
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
            .max(1);
        slot.source.store(source.generation, Ordering::Relaxed);
        slot.entry.store(
            (u64::from(edit) << 32) | u64::from(param),
            Ordering::Relaxed,
        );
        slot.occupied.store(false, Ordering::Release);
    }
    pub fn snapshot(&self) -> Vec<Touch> {
        self.last
            .iter()
            .map(|slot| {
                if slot
                    .occupied
                    .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                    .is_err()
                {
                    return Touch {
                        edit: 0,
                        param: 0,
                        generation: 0,
                    };
                }
                let generation = slot.source.load(Ordering::Relaxed);
                let entry = slot.entry.load(Ordering::Relaxed);
                slot.occupied.store(false, Ordering::Release);
                Touch {
                    edit: (entry >> 32) as u32,
                    param: entry as u32,
                    generation,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Touching the same parameter twice is two touches, and an instance
    /// nobody touched says so.
    #[test]
    fn each_touch_is_new_even_on_the_same_parameter() {
        let touched = Touched::default();
        assert_eq!(touched.snapshot()[1].edit, 0, "never touched");
        touched.record(
            subhost_adapter::InstanceId {
                index: 1,
                generation: 7,
            },
            7,
        );
        let first = touched.snapshot()[1];
        touched.record(
            subhost_adapter::InstanceId {
                index: 1,
                generation: 7,
            },
            7,
        );
        let second = touched.snapshot()[1];
        assert_eq!((first.param, second.param), (7, 7));
        assert!(second.edit > first.edit);
        touched.record(
            subhost_adapter::InstanceId {
                index: MAX_INSTANCES as u32,
                generation: 1,
            },
            3,
        );
    }
}
