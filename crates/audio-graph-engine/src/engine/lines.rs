//! State that belongs to a node and outlives the program it was compiled into.
//!
//! An LFO's phase, a delay line's ring, a latch: each sits at an index the
//! program chose, and a recompile may choose another. Each kind is one value
//! per slot, and [`reorder`] moves whole slots, so nothing kept about a slot
//! can be left behind at the index it used to occupy.

use super::*;
use crate::ir::RingOwner;

/// Move a delay line's contents into a differently sized ring.
///
/// The samples that matter are the most recent ones, so the copy walks
/// backwards from the old head and lands them at the end of the new ring.
/// Anything that no longer fits is the oldest of it, which is the part a
/// shorter line was never going to read again anyway.
///
/// `head` comes in pointing into the old ring and goes out pointing into the
/// new one.
pub(super) fn copy_ring<T: Copy>(
    from: &[T],
    from_len: usize,
    to: &mut [T],
    to_len: usize,
    head: &mut usize,
    channels: usize,
) {
    if from_len == 0 || to_len == 0 {
        *head = 0;
        return;
    }
    let keep = from_len.min(to_len);
    for ch in 0..channels {
        let (src, dst) = (ch * from_len, ch * to_len);
        for i in 0..keep {
            // `keep` samples ending at the old head, laid down ending at the
            // new one — which is `keep`, since the new ring starts empty.
            let at = (*head + from_len - keep + i) % from_len;
            if src + at < from.len() && dst + i < to.len() {
                to[dst + i] = from[src + at];
            }
        }
    }
    *head = keep % to_len;
}

/// One slot of state that follows its node across a program swap.
pub(super) trait Slot {
    type Key: Copy + Eq;
    const EMPTY: Self::Key;
    fn node(&self) -> Self::Key;
    fn set_node(&mut self, node: Self::Key);
    /// Start over, for a node the previous program did not have.
    fn clear(&mut self);
}

/// A line whose ring the main thread sizes and the program carries in. See
/// [`Rings`].
pub(super) trait Ring: Slot {
    type Sample: Copy + Default;
    /// Samples the ring holds per sample of delay.
    const CHANNELS: usize;
    /// The ring, how many samples per channel it holds, and where the next
    /// write goes.
    fn parts(&mut self) -> (&mut Vec<Self::Sample>, &mut usize, &mut usize);

    /// A transport reset keeps the active ring. A new owner receives a
    /// zeroed ring from the publisher, so clearing the retired one would
    /// only copy zeros over zeros on the audio thread.
    fn silence(&mut self) {
        let (ring, len, head) = self.parts();
        if *len > 0 {
            ring.fill(Self::Sample::default());
        }
        *head = 0;
    }
}

/// Swaps in the rings a new program carries for its lines, keeping what still
/// fits of each line's history, and retires the lines past its count.
///
/// A line whose program brings no ring keeps its own, unless its length no
/// longer matches: then it has none until one arrives, which is silence
/// rather than a read past the end.
pub(super) fn adopt_rings<L: Ring>(held: &mut [L], next: &mut Rings<L::Sample>) {
    let count = next.nodes.len().min(held.len());
    for (line, held) in held.iter_mut().enumerate() {
        let (ring, len, head) = held.parts();
        if line >= count {
            *len = 0;
            continue;
        }
        let want = next.len.get(line).copied().unwrap_or(0);
        if *len == want {
            continue;
        }
        match next.rings.get_mut(line) {
            Some(fresh) if !fresh.is_empty() => {
                std::mem::swap(ring, fresh);
                // Carry over what will still fit, most recent samples last.
                copy_ring(fresh, *len, ring, want, head, L::CHANNELS);
                *len = want;
            }
            _ => *len = 0,
        }
    }
}

/// One parameter delay line: a value per sample of delay, as far back as its
/// reads asked to reach.
///
/// Per sample rather than per row, so how far back it reaches is the node's
/// `max_time` whatever the resolution, and so a delay of one resolution means
/// the same time at another.
pub(super) struct ParamLine {
    pub(super) ring: Vec<f64>,
    /// Samples in `ring`, or zero while the line has none.
    pub(super) len: usize,
    pub(super) head: usize,
    owner: Option<RingOwner>,
}

impl ParamLine {
    pub(super) fn new() -> ParamLine {
        ParamLine {
            ring: Vec::new(),
            len: 0,
            head: 0,
            owner: None,
        }
    }
}

impl Ring for ParamLine {
    type Sample = f64;
    const CHANNELS: usize = 1;
    fn parts(&mut self) -> (&mut Vec<f64>, &mut usize, &mut usize) {
        (&mut self.ring, &mut self.len, &mut self.head)
    }
}

impl Ring for AudioLine {
    type Sample = f32;
    const CHANNELS: usize = MAX_CHANNELS;
    fn parts(&mut self) -> (&mut Vec<f32>, &mut usize, &mut usize) {
        (&mut self.ring, &mut self.len, &mut self.head)
    }
}

impl Slot for ParamLine {
    type Key = Option<RingOwner>;
    const EMPTY: Self::Key = None;
    fn node(&self) -> Self::Key {
        self.owner
    }
    fn set_node(&mut self, owner: Self::Key) {
        self.owner = owner;
    }
    fn clear(&mut self) {
        self.len = 0;
        self.head = 0;
    }
}

/// One audio delay line.
///
/// The ring is allocated on the main thread and carried in on the program,
/// because this thread may not allocate and only that side knows both the
/// graph's `max_time` and the sample rate.
pub(super) struct AudioLine {
    pub(super) ring: Vec<f32>,
    /// Samples per channel in `ring`, or zero while the line has none. It
    /// decides whether a ring handed over with the program replaces this one.
    pub(super) len: usize,
    pub(super) head: usize,
    owner: Option<RingOwner>,
}

impl AudioLine {
    pub(super) fn new() -> AudioLine {
        AudioLine {
            ring: Vec::new(),
            len: 0,
            head: 0,
            owner: None,
        }
    }
}

impl Slot for AudioLine {
    type Key = Option<RingOwner>;
    const EMPTY: Self::Key = None;
    fn node(&self) -> Self::Key {
        self.owner
    }
    fn set_node(&mut self, owner: Self::Key) {
        self.owner = owner;
    }
    fn clear(&mut self) {
        self.len = 0;
        self.head = 0;
    }
}

/// One LFO.
pub(super) struct Lfo {
    /// 0..1.
    pub(super) phase: f64,
    /// The sample-and-hold value.
    pub(super) hold: f64,
    node: u32,
}

impl Lfo {
    pub(super) fn new() -> Lfo {
        Lfo {
            phase: 0.0,
            hold: 0.0,
            node: u32::MAX,
        }
    }
}

impl Slot for Lfo {
    type Key = u32;
    const EMPTY: u32 = u32::MAX;
    fn node(&self) -> u32 {
        self.node
    }
    fn set_node(&mut self, node: u32) {
        self.node = node;
    }
    fn clear(&mut self) {
        self.phase = 0.0;
        self.hold = 0.0;
    }
}

/// One latch, and the state of the ops that keep a single value between
/// blocks the same way (a fade's ramp, a follower's level).
pub(super) struct Latch {
    /// NaN for a latch nothing has set yet.
    pub(super) value: f64,
    node: u32,
}

impl Latch {
    pub(super) fn new() -> Latch {
        Latch {
            value: f64::NAN,
            node: u32::MAX,
        }
    }
}

impl Slot for Latch {
    type Key = u32;
    const EMPTY: u32 = u32::MAX;
    fn node(&self) -> u32 {
        self.node
    }
    fn set_node(&mut self, node: u32) {
        self.node = node;
    }
    fn clear(&mut self) {
        self.value = f64::NAN;
    }
}

/// One audio node's state between blocks — see [`AudioOp::Math`].
pub(super) struct DspState {
    pub(super) values: [f64; DSP_VALUES],
    node: u32,
}

impl DspState {
    pub(super) fn new() -> DspState {
        DspState {
            values: [0.0; DSP_VALUES],
            node: u32::MAX,
        }
    }
}

impl Slot for DspState {
    type Key = u32;
    const EMPTY: u32 = u32::MAX;
    fn node(&self) -> u32 {
        self.node
    }
    fn set_node(&mut self, node: u32) {
        self.node = node;
    }
    fn clear(&mut self) {
        self.values = [0.0; DSP_VALUES];
    }
}

/// Move each slot to the index the new program gave its node, contents intact.
///
/// Work out the permutation first, then apply it by swapping whole slots: for
/// a ring that moves the outer `Vec` rather than its contents, which for an
/// audio line is 96 000 samples a channel. A slot whose node is new starts
/// over; one past the new program's count keeps its memory and forgets its
/// node, which no program will name.
pub(super) fn reorder<S: Slot>(slots: &mut [S], order: &mut [usize], want: &[S::Key]) {
    let lines = want.len().min(slots.len());
    for (i, slot) in order[..lines].iter_mut().enumerate() {
        // Several writerless lines can coexist. Treating absence as a key
        // would move the same slot twice, mixing unrelated delay histories.
        *slot = if want[i] == S::EMPTY {
            NOT_PRESENT
        } else {
            slots
                .iter()
                .position(|s| s.node() == want[i])
                .unwrap_or(NOT_PRESENT)
        };
    }

    // Move the surviving slots into place first. Clearing as we went would
    // wipe a slot that is still sitting where some later one wants it.
    for i in 0..lines {
        let from = order[i];
        // `from` is never below `i`: slots below `i` already hold earlier
        // nodes, which are all different from this one.
        if from == NOT_PRESENT || from == i {
            continue;
        }
        slots.swap(i, from);
        // Whatever was at `i` now sits at `from`; a slot still pointing at `i`
        // has to follow it there.
        for slot in order[i + 1..lines].iter_mut() {
            if *slot == i {
                *slot = from;
            }
        }
        order[i] = i;
    }
    // Whatever is left in a new node's slot belonged to a node that is gone.
    for i in 0..lines {
        if order[i] == NOT_PRESENT && want[i] != S::EMPTY {
            slots[i].clear();
        }
        slots[i].set_node(want[i]);
    }
    for slot in slots[lines..].iter_mut() {
        slot.set_node(S::EMPTY);
    }
}

/// What the parameter ops carry from row to row, held aside while the end of
/// a block is read and put back afterwards. See [`Engine::run_stage_end`].
///
/// Values only, into buffers sized once: the ops write phases, latches, delay
/// heads, registers and the random state, and nothing else. A delay line's
/// ring is left alone, because the one slot the read writes is the one the
/// next real write overwrites before any read can reach it.
pub(super) struct Peek {
    lfos: Vec<(f64, f64)>,
    latches: Vec<f64>,
    heads: Vec<usize>,
    registers: Vec<f64>,
    rng: u32,
}

impl Peek {
    pub(super) fn new() -> Peek {
        Peek {
            lfos: vec![(0.0, 0.0); MAX_LFOS],
            latches: vec![0.0; MAX_LATCHES],
            heads: vec![0; MAX_DELAY_LINES],
            registers: vec![0.0; MAX_REGISTERS],
            rng: 0,
        }
    }

    pub(super) fn save(
        &mut self,
        lfos: &[Lfo],
        latches: &[Latch],
        lines: &[ParamLine],
        registers: &[f64],
        rng: u32,
    ) {
        for (to, lfo) in self.lfos.iter_mut().zip(lfos) {
            *to = (lfo.phase, lfo.hold);
        }
        for (to, latch) in self.latches.iter_mut().zip(latches) {
            *to = latch.value;
        }
        for (to, line) in self.heads.iter_mut().zip(lines) {
            *to = line.head;
        }
        let n = registers.len().min(self.registers.len());
        self.registers[..n].copy_from_slice(&registers[..n]);
        self.rng = rng;
    }

    pub(super) fn restore(
        &self,
        lfos: &mut [Lfo],
        latches: &mut [Latch],
        lines: &mut [ParamLine],
        registers: &mut [f64],
        rng: &mut u32,
    ) {
        for (lfo, &(phase, hold)) in lfos.iter_mut().zip(&self.lfos) {
            lfo.phase = phase;
            lfo.hold = hold;
        }
        for (latch, &value) in latches.iter_mut().zip(&self.latches) {
            latch.value = value;
        }
        for (line, &head) in lines.iter_mut().zip(&self.heads) {
            line.head = head;
        }
        let n = registers.len().min(self.registers.len());
        registers[..n].copy_from_slice(&self.registers[..n]);
        *rng = self.rng;
    }
}
