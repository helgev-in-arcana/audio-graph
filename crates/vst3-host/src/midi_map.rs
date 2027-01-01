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
    pedals: Vec<u32>,
}

impl MidiMap {
    pub fn build(mapping: Option<&ComPtr<IMidiMapping>>, widths: &[u16]) -> MidiMap {
        let mut buses: Vec<_> = widths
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
                // MIDI controllers 64 and 66 are sustain and sostenuto.
                let mut pedals = Vec::new();
                for channel in entries.as_chunks::<COUNT>().0 {
                    pedals.extend([channel[64], channel[66]].into_iter().flatten());
                }
                pedals.sort_unstable();
                pedals.dedup();
                MidiBus {
                    channels,
                    entries,
                    pedals,
                }
            })
            .collect();
        if buses.len() > 1 {
            Self::exclude_shared_pedals(&mut buses);
        }
        MidiMap { buses }
    }

    pub fn accepts(&self, port: i16, channel: i16) -> bool {
        self.buses.get(port as usize).is_some_and(|bus| {
            bus.channels != 0 && (channel == -1 || (channel as u16) < bus.channels)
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

    /// A shared parameter would lift the pedal on an unrelated input too.
    fn exclude_shared_pedals(buses: &mut [MidiBus]) {
        let mut owners = std::collections::HashMap::new();
        for (index, bus) in buses.iter().enumerate() {
            for id in &bus.pedals {
                owners.insert(*id, index);
            }
        }
        if owners.is_empty() {
            return;
        }
        for (index, bus) in buses.iter().enumerate() {
            for id in bus.entries.iter().flatten() {
                if owners.get(id).is_some_and(|&owner| owner != index) {
                    owners.remove(id);
                }
            }
        }
        for bus in buses {
            bus.pedals.retain(|id| owners.contains_key(id));
        }
    }

    pub fn pedals(&self, port: i16) -> &[u32] {
        self.buses.get(port as usize).map_or(&[], |bus| &bus.pedals)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Releasing one bus must not move a parameter also mapped from another bus.
    #[test]
    fn only_exclusive_pedals_can_be_released() {
        let mut buses = [
            MidiBus {
                channels: 1,
                entries: vec![Some(8), Some(9)],
                pedals: vec![8, 9],
            },
            MidiBus {
                channels: 1,
                entries: vec![Some(9), Some(10)],
                pedals: vec![10],
            },
        ];
        MidiMap::exclude_shared_pedals(&mut buses);
        assert_eq!(buses[0].pedals, [8]);
        assert_eq!(buses[1].pedals, [10]);
    }
}
