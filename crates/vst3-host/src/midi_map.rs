//! Which parameter a MIDI controller drives, for the audio thread.
//!
//! VST3 never delivers a control change to a plugin as a MIDI message. The
//! format requires that "any functionality that is to be controlled by MIDI
//! controllers must be exported as regular parameter", and `IMidiMapping` is
//! how a plugin says which parameter that is. A host that skips this simply
//! has no sustain pedal, no mod wheel, and no pitch bend.
//!
//! The table is built and refreshed on the main thread for the same reason
//! [`crate::param_map`] is: `IMidiMapping` lives on `IEditController`, which
//! the audio thread may not touch.

use vst3::ComPtr;
use vst3::Steinberg::Vst::{ControllerNumbers_, IMidiMapping, IMidiMappingTrait};

/// Controller numbers 0..128 are the CCs; VST3 continues the range with two
/// more that are not CCs at all.
pub const AFTERTOUCH: u16 = ControllerNumbers_::kAfterTouch as u16;
pub const PITCH_BEND: u16 = ControllerNumbers_::kPitchBend as u16;
const COUNT: usize = ControllerNumbers_::kCountCtrlNumber as usize;
const CHANNELS: usize = 16;

/// Indexed by native event bus. Disabled inputs have zero channels, so
/// omitting a bus never renumbers those after it.
#[derive(Default)]
pub struct MidiMap {
    buses: Vec<MidiBus>,
}

struct MidiBus {
    channels: u16,
    entries: Vec<Option<u32>>,
}

impl MidiMap {
    pub fn build(mapping: Option<&ComPtr<IMidiMapping>>, widths: &[u16]) -> MidiMap {
        let buses = widths
            .iter()
            .enumerate()
            .map(|(index, &channels)| {
                let mut entries = Vec::new();
                if let Some(mapping) = mapping {
                    // IMidiMapping only offers individual lookups. Even a wider
                    // event bus can address at most 16 MIDI 1.0 channels.
                    let count = usize::from(channels).min(CHANNELS) * COUNT;
                    entries.reserve_exact(count);
                    for slot in 0..count {
                        let mut id = 0u32;
                        let result = unsafe {
                            mapping.getMidiControllerAssignment(
                                index as i32,
                                (slot / COUNT) as i16,
                                (slot % COUNT) as i16,
                                &mut id,
                            )
                        };
                        entries.push((result == vst3::Steinberg::kResultOk).then_some(id));
                    }
                }
                MidiBus { channels, entries }
            })
            .collect();
        MidiMap { buses }
    }

    /// A missing channel can target any active bus, even when the event
    /// itself cannot represent a wildcard in VST3.
    pub fn matches_input(&self, port: i16, channel: i16) -> bool {
        self.buses.get(port as usize).is_some_and(|bus| {
            bus.channels != 0 && (channel < 0 || (channel as u16) < bus.channels)
        })
    }

    pub fn active_ports(&self) -> impl Iterator<Item = i16> + '_ {
        self.buses
            .iter()
            .enumerate()
            .filter_map(|(i, b)| (b.channels != 0).then_some(i as i16))
    }

    #[cfg(test)]
    pub(crate) fn empty() -> MidiMap {
        MidiMap::build(None, &[16])
    }

    #[cfg(test)]
    pub(crate) fn from_assignments(assignments: &[(i16, u16, u32)]) -> MidiMap {
        let mut map = Self::empty();
        let entries = &mut map.buses[0].entries;
        entries.resize(CHANNELS * COUNT, None);
        for &(channel, controller, id) in assignments {
            entries[channel as usize * COUNT + usize::from(controller)] = Some(id);
        }
        map
    }

    pub fn param(&self, port: i16, channel: i16, controller: u16) -> Option<u32> {
        let channel = usize::try_from(channel).ok()?;
        if usize::from(controller) >= COUNT {
            return None;
        }
        *self
            .buses
            .get(port as usize)?
            .entries
            .get(channel * COUNT + usize::from(controller))?
    }
}
