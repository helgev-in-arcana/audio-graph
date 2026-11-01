//! Node compilation contexts for parameter and audio execution pipelines.
//!
//! Provides [`ParamCx`], [`AudioCx`], and [`DeclareCx`], handed to nodes during
//! the compilation passes. They handle register allocation, instruction
//! emission, audio buffer lifecycle and note routing.
//!
//! Every local a single compile loop would keep — the register counter, the op
//! list, the lane books — is a field on one of these, and every closure it
//! would define is a method. That is what stops a node's arm from reaching into
//! the loop's variables: it cannot see another node's registers, cannot
//! renumber a lane, and cannot append to `ops` out of turn.
//!
//! **The order in which these methods are called is what decides register and
//! lane numbering.** That is deliberate: the audio thread indexes both without
//! checking, so the numbering has to come from somewhere deterministic. It
//! comes from the topological order, and from the order of the calls inside
//! each node.

use super::audio::Audio;
use super::resolve::ResolvedGraph as Graph;
use super::{CompileError, Line, NO_WRITER};
use crate::graph::{LineId, NodeId};
use crate::ir::{
    AudioKernel, AudioOp, Buf, CustomAudio, CustomParam, MAX_AUDIO_DELAY_LINES, MAX_AUDIO_LANES,
    MAX_BUFFER_CHANNELS, MAX_BUFFERS, MAX_COMPENSATION, MAX_COMPENSATORS, MAX_DELAY_LINES,
    MAX_DELAY_SECONDS, MAX_DSP_STATES, MAX_GRAPH_PARAMS, MAX_LATCHES, MAX_LFOS, MAX_REGISTERS,
    NoteBuf, Op, Operand, ParamBindings, ParamKernel, Reg, Span,
};

/// Offset added to an output socket index when filing a note gate's lane, so it
/// cannot collide with the lane of an input socket of the same number.
///
/// A lane is keyed by `(node, socket)` and every other user of one means an
/// *input* socket by it. A gate belongs to an output, and a node has both.
/// Adding this rather than widening the key keeps every existing lookup as it
/// was.
const OUTPUT_SOCKET: u8 = 128;

use crate::compile::notes::Notes;
use crate::nodes::NodeKind;
use crate::port::PortType;
use subhost_adapter::{InstanceIo, ParamTarget};

/// What a node is handed while the parameter half is being compiled.
pub(crate) struct ParamCx<'a> {
    graph: &'a Graph<'a>,
    lines: &'a [Line],
    slot_count: usize,
    /// The node currently being compiled. Set by [`ParamCx::begin`].
    id: NodeId,

    next_reg: usize,
    node_first_reg: usize,
    reg_of: Vec<((NodeId, u8), Reg)>,
    ops: Vec<Op>,
    custom_params: Vec<CustomParam>,
    deferred: Vec<Op>,
    /// The runs of `ops` closed so far, and where the open one starts. See
    /// [`Stage`].
    spans: Vec<Span>,
    span_start: u32,
    /// Ops waiting to be told which audio buffer they read, and the socket
    /// that will say. See [`ParamCx::emit_follow`].
    follows: Vec<(usize, (NodeId, u8))>,
    outputs: Vec<(u16, Reg)>,
    /// Register → the stage whose ops write it, which is the stage of the node
    /// that allocated it.
    reg_stage: Vec<u32>,
    /// Line index → the furthest a parameter read of it asked to reach, in
    /// seconds. See [`ParamCx::want_ring`].
    ring_seconds: Vec<f64>,
    lfo_nodes: Vec<NodeId>,
    latch_nodes: Vec<NodeId>,
    param_targets: Vec<ParamTarget>,
    audio_lanes: Vec<((NodeId, u8), u16)>,
    /// Output socket → the register saying whether notes leaving it pass.
    /// Read by the gate downstream of it, never by the audio half, which reads
    /// the lane instead.
    note_gates: Vec<((NodeId, u8), Reg)>,
    notes: &'a Notes,
}

/// What the parameter half produced.
pub(crate) struct ParamHalf {
    pub ops: Vec<Op>,
    pub custom_params: Vec<CustomParam>,
    /// One per stage, in the order they run.
    pub spans: Vec<Span>,
    /// Op index → the socket whose buffer it reads. See
    /// [`ParamCx::emit_follow`].
    pub follows: Vec<(usize, (NodeId, u8))>,
    pub registers: usize,
    /// Line index → the furthest a parameter read of it asked to reach.
    pub ring_seconds: Vec<f64>,
    /// Sorted by the stage that writes each register, then by lane.
    pub outputs: Vec<(u16, Reg)>,
    /// One per stage: where its lanes sit in `outputs`.
    pub output_spans: Vec<Span>,
    pub lfo_nodes: Vec<NodeId>,
    pub latch_nodes: Vec<NodeId>,
    pub param_targets: Vec<ParamTarget>,
    pub audio_lanes: Vec<((NodeId, u8), u16)>,
    pub reg_of: Vec<((NodeId, u8), Reg)>,
}

impl<'a> ParamCx<'a> {
    pub(crate) fn instance(&self) -> u32 {
        self.graph.instance(self.id)
    }

    pub(crate) fn new(
        graph: &'a Graph<'a>,
        lines: &'a [Line],
        slot_count: usize,
        notes: &'a Notes,
    ) -> ParamCx<'a> {
        ParamCx {
            graph,
            lines,
            slot_count,
            id: NodeId::MAX,
            next_reg: 0,
            node_first_reg: 0,
            reg_of: Vec::new(),
            ops: Vec::new(),
            custom_params: Vec::new(),
            deferred: Vec::new(),
            spans: Vec::new(),
            span_start: 0,
            follows: Vec::new(),
            outputs: Vec::new(),
            reg_stage: Vec::new(),
            ring_seconds: vec![0.0; lines.len()],
            lfo_nodes: Vec::new(),
            latch_nodes: Vec::new(),
            param_targets: Vec::new(),
            audio_lanes: Vec::new(),
            note_gates: Vec::new(),
            notes,
        }
    }

    /// Says which node the calls that follow belong to.
    pub(crate) fn begin(&mut self, id: NodeId) {
        self.id = id;
        self.node_first_reg = self.next_reg;
    }

    /// Ends the run of ops that execute together, and any writes it held
    /// back. See [`AudioCx::close_stage`], which does the same job for the
    /// same reason.
    pub(crate) fn close_stage(&mut self) {
        self.ops.append(&mut self.deferred);
        let end = self.ops.len() as u32;
        self.spans.push(Span {
            start: self.span_start,
            end,
        });
        self.span_start = end;
    }

    pub(crate) fn finish(mut self) -> ParamHalf {
        self.ops.append(&mut self.deferred);
        let stage_of = |reg: Reg| self.reg_stage.get(reg as usize).copied().unwrap_or(0);
        self.outputs
            .sort_unstable_by_key(|&(lane, reg)| (stage_of(reg), lane));
        let output_spans = (0..self.spans.len() as u32)
            .map(|stage| Span {
                start: self
                    .outputs
                    .partition_point(|&(_, reg)| stage_of(reg) < stage)
                    as u32,
                end: self
                    .outputs
                    .partition_point(|&(_, reg)| stage_of(reg) <= stage)
                    as u32,
            })
            .collect();
        ParamHalf {
            spans: self.spans,
            follows: self.follows,
            ops: self.ops,
            custom_params: self.custom_params,
            registers: self.next_reg,
            ring_seconds: self.ring_seconds,
            outputs: self.outputs,
            output_spans,
            lfo_nodes: self.lfo_nodes,
            latch_nodes: self.latch_nodes,
            param_targets: self.param_targets,
            audio_lanes: self.audio_lanes,
            reg_of: self.reg_of,
        }
    }

    // --- reading what is wired in ----------------------------------------

    /// The register holding what is plugged into this node's input `port`, if
    /// anything is.
    ///
    /// Only ever asked for `Param` inputs; the type check that makes that safe
    /// is in `check_links`.
    pub(crate) fn input(&self, port: u8) -> Option<Reg> {
        let from = self.graph.source_of(self.id, port)?;
        self.reg_of
            .iter()
            .find(|&&(key, _)| key == from)
            .map(|&(_, reg)| reg)
    }

    /// Like [`ParamCx::input`], but an unconnected socket reads as zero.
    ///
    /// The identity element for each operator would be a slightly nicer answer,
    /// but "nothing plugged in reads as zero" is one rule instead of six.
    pub(crate) fn input_or_zero(&mut self, port: u8) -> Result<Reg, CompileError> {
        match self.input(port) {
            Some(reg) => Ok(reg),
            None => self.zero(),
        }
    }

    /// A register holding zero, for an input nobody has connected yet.
    ///
    /// Reused across the program if one was already needed: constants are free
    /// to run but not free to hold, and a wide graph can want a lot of them.
    pub(crate) fn zero(&mut self) -> Result<Reg, CompileError> {
        if let Some(&Op::Const { out, .. }) = self
            .ops
            .iter()
            .find(|op| matches!(op, Op::Const { value, .. } if *value == 0.0))
        {
            return Ok(out);
        }
        let out = self.alloc()?;
        self.emit(Op::Const { out, value: 0.0 });
        Ok(out)
    }

    // --- emitting ---------------------------------------------------------

    /// Books the next register. The call order is what decides the numbering.
    pub(crate) fn alloc(&mut self) -> Result<Reg, CompileError> {
        if self.next_reg >= MAX_REGISTERS {
            return Err(CompileError::TooLarge {
                what: "nodes",
                limit: MAX_REGISTERS,
            });
        }
        let reg = self.next_reg as Reg;
        self.next_reg += 1;
        // The stage being compiled is the one whose span is not closed yet.
        self.reg_stage.push(self.spans.len() as u32);
        Ok(reg)
    }

    /// Emits an op that reads an audio buffer, with the buffer left blank.
    ///
    /// The audio half hands buffers out and runs after this one, so a
    /// parameter op that reads audio cannot know its buffer yet. It books the
    /// socket instead and `resolve_follows` fills the hole — the mirror of
    /// what the note half does with the lanes this pass books for *it*.
    pub(crate) fn emit_follow(&mut self, op: Op, socket: (NodeId, u8)) {
        self.follows.push((self.ops.len(), socket));
        self.ops.push(op);
    }

    /// The socket wired into this node's audio input `port`, if anything is.
    pub(crate) fn audio_source_of(&self, port: u8) -> Option<(NodeId, u8)> {
        self.graph.source_of(self.id, port)
    }

    pub(crate) fn emit(&mut self, op: Op) {
        self.ops.push(op);
    }

    pub(crate) fn emit_custom(
        &mut self,
        kernel: impl ParamKernel + 'static,
        bindings: ParamBindings,
    ) {
        assert!(bindings.outputs.start < bindings.outputs.end);
        assert!(usize::from(bindings.outputs.start) >= self.node_first_reg);
        assert_eq!(usize::from(bindings.outputs.end), self.next_reg);
        assert!(bindings.inputs.iter().all(|input| match input {
            Operand::Reg(reg) => *reg < bindings.outputs.start,
            Operand::Value(_) => true,
        }));
        if let Some(latch) = bindings.latch {
            assert_eq!(self.latch_nodes[latch as usize], self.id);
        }
        if let Some(buf) = bindings.notes {
            assert!(buf < self.notes.bufs);
        }
        let index = self.custom_params.len();
        self.custom_params.push(CustomParam {
            node: self.id,
            bindings,
            kernel: Box::new(kernel),
        });
        self.emit(Op::Custom { index });
    }

    /// Emits an op that runs after every other op in the program.
    ///
    /// Only delay writes use this. Where a `DelayWrite` lands in the
    /// topological order is not determined when nothing downstream reads the
    /// line, and "sometimes a sub-block earlier" is not a semantics anyone can
    /// reason about. Putting every write at the end makes one rule — a read
    /// sees the line as it stood at the end of the previous sub-block — and
    /// that rule belongs to the compiler rather than to the delay node, which
    /// is why it is spelled out here rather than there.
    pub(crate) fn emit_deferred(&mut self, op: Op) {
        self.deferred.push(op);
    }

    /// Says that this node's output `port` is the value in `reg`.
    ///
    /// Keyed by socket rather than by node: a plugin node has one per bus.
    pub(crate) fn bind_output(&mut self, port: u8, reg: Reg) {
        self.reg_of.push(((self.id, port), reg));
    }

    // --- the scarce, numbered things --------------------------------------

    /// Books this node a slot in the LFO state table.
    ///
    /// The table is what survives a program swap, so that recompiling — which
    /// happens on every drag of every knob — does not restart an oscillator.
    pub(crate) fn lfo_state(&mut self) -> Result<u16, CompileError> {
        if self.lfo_nodes.len() >= MAX_LFOS {
            return Err(CompileError::TooLarge {
                what: "LFOs",
                limit: MAX_LFOS,
            });
        }
        let state = self.lfo_nodes.len() as u16;
        self.lfo_nodes.push(self.id);
        Ok(state)
    }

    /// Books this node a latch, which is what survives a program swap — see
    /// [`Op::KeyToggle`][crate::Op::KeyToggle].
    pub(crate) fn latch(&mut self) -> Result<u16, CompileError> {
        if self.latch_nodes.len() >= MAX_LATCHES {
            return Err(CompileError::TooLarge {
                what: "nodes that keep a value of their own",
                limit: MAX_LATCHES,
            });
        }
        let state = self.latch_nodes.len() as u16;
        self.latch_nodes.push(self.id);
        Ok(state)
    }

    /// Returns the compiled program index for `line`.
    pub(crate) fn line_index(&self, line: LineId) -> u16 {
        self.lines
            .iter()
            .position(|l| l.id == line)
            .expect("collect_lines saw every delay node") as u16
    }

    /// Asks that parameter line `index`'s ring reach `seconds` back.
    ///
    /// Several reads may share a line, and the ring has to reach the furthest
    /// of them. See [`AudioCx::want_ring`], which does the same for audio.
    pub(crate) fn want_ring(&mut self, index: u16, seconds: f64) {
        if let Some(slot) = self.ring_seconds.get_mut(index as usize) {
            *slot = slot.max(seconds.clamp(0.0, MAX_DELAY_SECONDS));
        }
    }

    pub(crate) fn check_slot(&self, slot: usize) -> Result<(), CompileError> {
        if slot >= self.slot_count {
            return Err(CompileError::BadSlot {
                node: self.id,
                slot,
            });
        }
        Ok(())
    }

    /// Drives one of a sub-plugin's own parameters from `reg`.
    ///
    /// Two sockets naming one parameter is a patch the user can draw; the last
    /// one to compile wins, which at least is a rule rather than an accident of
    /// node order.
    pub(crate) fn drive_param(
        &mut self,
        target: ParamTarget,
        reg: Reg,
    ) -> Result<(), CompileError> {
        if self.param_targets.len() >= MAX_GRAPH_PARAMS {
            return Err(CompileError::TooLarge {
                what: "graph-driven parameters",
                limit: MAX_GRAPH_PARAMS,
            });
        }
        match self.param_targets.iter().position(|t| *t == target) {
            Some(lane) => {
                let lane = self.slot_count + lane;
                self.outputs.retain(|&(l, _)| l as usize != lane);
                self.outputs.push((lane as u16, reg));
            }
            None => {
                self.param_targets.push(target);
                let lane = self.slot_count + self.param_targets.len() - 1;
                self.outputs.push((lane as u16, reg));
            }
        }
        Ok(())
    }

    /// The note buffer wired into this node's input `port`, for a node that
    /// reads the stream as a parameter signal.
    ///
    /// The note pass settled this before either half ran, which is the whole
    /// reason it is a pass of its own.
    pub(crate) fn note_source_of(&self, port: u8) -> Option<NoteBuf> {
        self.notes.source_of(self.graph, self.id, port)
    }

    /// Says that the notes leaving this node's output `port` pass only while
    /// `reg` is 1.
    ///
    /// Booked as an audio lane, because the audio half is where the decision is
    /// applied and the two halves run at different rates.
    pub(crate) fn bind_note_gate(&mut self, port: u8, reg: Reg) -> Result<(), CompileError> {
        self.note_gates.push(((self.id, port), reg));
        self.drive_audio(
            OUTPUT_SOCKET
                .checked_add(port)
                .ok_or(CompileError::TooLarge {
                    what: "gated output ports",
                    limit: 128,
                })?,
            reg,
        )
    }

    /// Carries the value in `reg` across to the audio half, as this node's
    /// control on socket `port`.
    ///
    /// These get a range of lane numbers of their own, past the slot table and
    /// past the parameter lanes, so that each consumer reads only what it
    /// understands: the sub-plugin adapter never sees one of these, and the
    /// audio half never sees a parameter.
    pub(crate) fn drive_audio(&mut self, port: u8, reg: Reg) -> Result<(), CompileError> {
        let socket = (self.id, port);
        let lane = match self.audio_lanes.iter().find(|&&(s, _)| s == socket) {
            Some(&(_, lane)) => lane,
            None => {
                if self.audio_lanes.len() >= MAX_AUDIO_LANES {
                    return Err(CompileError::TooLarge {
                        what: "automated delay times and gains",
                        limit: MAX_AUDIO_LANES,
                    });
                }
                let lane = (self.slot_count + MAX_GRAPH_PARAMS + self.audio_lanes.len()) as u16;
                self.audio_lanes.push((socket, lane));
                lane
            }
        };
        self.outputs.push((lane, reg));
        Ok(())
    }
}

/// One node's audio output, once it has been emitted.
struct Produced {
    node: NodeId,
    /// Which of the node's output sockets this is. Only a plugin node has more
    /// than one; everything else produces port 0.
    port: u8,
    buf: Buf,
    /// Samples of delay accumulated on the way here. Two of these arriving at
    /// one `Mix` with different values is what latency compensation exists to
    /// fix: without it the short branch runs ahead and the two phase-cancel.
    latency: u32,
}

/// Hands out audio buffers and takes them back.
///
/// A linear-scan register allocator, with the one wrinkle that buffers have a
/// width: a stereo buffer cannot stand in for a mono one, so the free list is
/// searched by width rather than popped.
struct Pool {
    widths: Vec<u16>,
    /// How many reads of each buffer are still to come. Zero means free.
    pending: Vec<usize>,
}

impl Pool {
    fn new() -> Pool {
        Pool {
            widths: Vec::new(),
            pending: Vec::new(),
        }
    }

    fn alloc(&mut self, channels: u16, readers: usize) -> Result<Buf, CompileError> {
        // Buffers are strided by MAX_BUFFER_CHANNELS — a plugin's whole input
        // region, and the widest legitimate one. A wider buffer writes over the
        // buffers after it rather than failing, and socket widths arrive from
        // patch files, so the ceiling is checked rather than assumed.
        if channels as usize > MAX_BUFFER_CHANNELS {
            return Err(CompileError::TooLarge {
                what: "channels in one buffer",
                limit: MAX_BUFFER_CHANNELS,
            });
        }
        if let Some(i) =
            (0..self.widths.len()).find(|&i| self.pending[i] == 0 && self.widths[i] == channels)
        {
            self.pending[i] = readers;
            return Ok(i as Buf);
        }
        if self.widths.len() >= MAX_BUFFERS {
            return Err(CompileError::TooLarge {
                what: "audio buffers",
                limit: MAX_BUFFERS,
            });
        }
        self.widths.push(channels);
        self.pending.push(readers);
        Ok((self.widths.len() - 1) as Buf)
    }

    /// Like `alloc`, but never returns one of `avoid`.
    ///
    /// Two callers need this, for different reasons. A plugin reads its input
    /// and writes its output, and whether those may be the same memory is a
    /// question about the plugin's internals that a host has no way to ask, so
    /// it is never asked. A `Mix` may accumulate into its first input, but the
    /// moment it does, that buffer stops holding what the *other* inputs expect
    /// to be summed with — so all but the first are off limits.
    ///
    /// Implemented by parking the buffers rather than by filtering, so there is
    /// exactly one place that knows how a free buffer is chosen.
    fn alloc_avoiding(
        &mut self,
        channels: u16,
        readers: usize,
        avoid: &[Buf],
    ) -> Result<Buf, CompileError> {
        let saved: Vec<usize> = avoid
            .iter()
            .map(|&b| std::mem::replace(&mut self.pending[b as usize], usize::MAX))
            .collect();
        let got = self.alloc(channels, readers);
        for (&b, was) in avoid.iter().zip(saved) {
            self.pending[b as usize] = was;
        }
        got
    }

    fn width_of(&self, buf: Buf) -> u16 {
        self.widths[buf as usize]
    }

    /// Decrements the pending reader count for `buf`.
    fn consume(&mut self, buf: Buf) {
        let slot = &mut self.pending[buf as usize];
        *slot = slot.saturating_sub(1);
    }
}
// ---------------------------------------------------------------------------

/// What a node is handed while the audio half is being compiled.
///
/// The same idea as [`ParamCx`], with three things the param half never has to
/// deal with. Buffers are expensive enough to reuse, so they are handed out by
/// a pool rather than counted off; a node may say which buffers a new one must
/// *not* be ([`AudioCx::alloc_avoiding`]); and what a node produces carries an
/// accumulated latency, which is what a merge has to line up.
pub(crate) struct AudioCx<'a> {
    graph: &'a Graph<'a>,
    lines: &'a [Line],
    /// The nodes the program runs, in order. A link is a read only when the
    /// node at its far end is one of these.
    order: &'a [NodeId],
    lanes: &'a [((NodeId, u8), u16)],
    /// Latch index → the node that took it out, as the param pass left it.
    latches: &'a [NodeId],
    id: NodeId,

    /// Where each audio input's signal came from, in port order. `None` for an
    /// input nobody wired, which is silence rather than an error — the same
    /// rule the param half uses.
    sources: Vec<Option<(Buf, u32)>>,
    /// The channel width each of those sockets declares, in the same order.
    /// What is wired to one may be narrower or wider.
    source_widths: Vec<u16>,
    /// Total number of connections leaving this node across all output ports.
    readers: usize,
    /// Channel width of this node's first output socket, or 0 if it has none.
    out_width: u16,

    pool: Pool,
    produced: Vec<Produced>,
    ops: Vec<AudioOp>,
    custom_audio: Vec<CustomAudio>,
    deferred: Vec<AudioOp>,
    /// The runs of `ops` closed so far, and where the open one starts.
    spans: Vec<Span>,
    span_start: u32,
    /// Buffers a deferred op still has to read. See [`AudioCx::consume_later`].
    held: Vec<Buf>,
    instances: Vec<InstanceIo>,
    latency: u32,
    compensators: u16,
    audio_lines: Vec<LineId>,
    delay_nodes: Vec<NodeId>,
    ring_seconds: Vec<f64>,
    dsp_nodes: Vec<NodeId>,

    notes: &'a Notes,
}

impl<'a> AudioCx<'a> {
    pub(crate) fn instance(&self) -> u32 {
        self.graph.instance(self.id)
    }

    pub(crate) fn new(
        graph: &'a Graph<'a>,
        lines: &'a [Line],
        order: &'a [NodeId],
        lanes: &'a [((NodeId, u8), u16)],
        latches: &'a [NodeId],
        notes: &'a Notes,
    ) -> AudioCx<'a> {
        AudioCx {
            graph,
            lines,
            order,
            lanes,
            latches,
            id: NodeId::MAX,
            sources: Vec::new(),
            source_widths: Vec::new(),
            readers: 0,
            out_width: 0,
            pool: Pool::new(),
            produced: Vec::new(),
            ops: Vec::new(),
            deferred: Vec::new(),
            custom_audio: Vec::new(),
            spans: Vec::new(),
            span_start: 0,
            held: Vec::new(),
            instances: Vec::new(),
            latency: 0,
            compensators: 0,
            audio_lines: Vec::new(),
            delay_nodes: Vec::new(),
            ring_seconds: Vec::new(),
            dsp_nodes: Vec::new(),
            notes,
        }
    }

    /// Says which node the calls that follow belong to, and works out what is
    /// wired into it.
    ///
    /// Audio lines are numbered among themselves: their rings are a scarcer
    /// resource than a param line's, so they get their own ceiling and their
    /// own index space.
    pub(crate) fn begin(&mut self, id: NodeId, kind: &NodeKind) {
        self.id = id;
        let ports = kind.input_ports();
        let audio = || {
            ports
                .iter()
                .enumerate()
                .filter(|(_, p)| matches!(p.ty, PortType::Audio { .. }))
        };
        self.source_widths = audio()
            .map(|(_, p)| match p.ty {
                PortType::Audio { channels } => channels,
                _ => 0,
            })
            .collect();
        self.sources = audio()
            .map(|(port, _)| {
                self.graph
                    .source_of(id, port as u8)
                    .and_then(|(from, from_port)| {
                        self.produced
                            .iter()
                            .find(|p| p.node == from && p.port == from_port)
                    })
                    .map(|p| (p.buf, p.latency))
            })
            .collect();
        self.readers = self
            .graph
            .links
            .iter()
            .filter(|l| l.from == id && self.runs(l.to))
            .count();
        self.out_width = match kind.output_ports().first().map(|p| p.ty) {
            Some(PortType::Audio { channels }) => channels,
            _ => 0,
        };
    }

    pub(crate) fn finish(mut self) -> Audio {
        // A line nobody writes still has to advance: its ring outlives the
        // program it was filled by. Nothing carries anything back through such
        // a line, so the head may as well move where the tail of the program
        // runs.
        for index in 0..self.audio_lines.len() as u16 {
            let written = self
                .ops
                .iter()
                .any(|op| matches!(op, AudioOp::DelayWrite { line, .. } if *line == index));
            if !written {
                self.ops.push(AudioOp::DelaySilence { line: index });
            }
        }
        // Onto the tail of the last stage, which is where the program ends.
        if let Some(last) = self.spans.last_mut() {
            last.end = self.ops.len() as u32;
        }

        self.instances.sort_unstable_by_key(|i| i.instance);
        let sockets = self
            .produced
            .iter()
            .map(|out| ((out.node, out.port), out.buf))
            .collect();
        Audio {
            instances: self.instances,
            sockets,
            ops: self.ops,
            spans: self.spans,
            custom_audio: self.custom_audio,
            delay_nodes: self.delay_nodes,
            dsp_nodes: self.dsp_nodes,
            ring_seconds: self.ring_seconds,
            buffers: self.pool.widths,
            latency: self.latency,
        }
    }

    pub(crate) fn custom<K: AudioKernel>(&mut self, kernel: K) -> usize {
        assert!(!self.custom_audio.iter().any(|entry| entry.node == self.id));
        let index = self.custom_audio.len();
        self.custom_audio.push(CustomAudio::new(self.id, kernel));
        index
    }

    pub(crate) fn emit_custom(&mut self, index: usize, a: Buf, out: Buf, notes: Option<NoteBuf>) {
        assert_eq!(self.custom_audio[index].node, self.id);
        assert_eq!(self.pool.widths[a as usize], self.pool.widths[out as usize]);
        assert!(notes.is_none_or(|buf| buf < self.notes.bufs));
        self.emit(AudioOp::Custom {
            out,
            a,
            notes,
            index,
        });
    }

    /// Books this node a DSP state, which survives a program swap — see
    /// [`AudioOp::Math`]. One per node: the table that carries them across a
    /// swap is keyed by node.
    pub(crate) fn dsp_state(&mut self) -> Result<u16, CompileError> {
        if self.dsp_nodes.len() >= MAX_DSP_STATES {
            return Err(CompileError::TooLarge {
                what: "audio nodes that keep a state of their own",
                limit: MAX_DSP_STATES,
            });
        }
        self.dsp_nodes.push(self.id);
        Ok((self.dsp_nodes.len() - 1) as u16)
    }

    // --- what is wired in -------------------------------------------------

    /// The buffer and accumulated latency on this node's audio input `index`,
    /// counting only the audio sockets.
    pub(crate) fn source(&self, index: usize) -> Option<(Buf, u32)> {
        self.sources.get(index).copied().flatten()
    }

    /// Every audio input in socket order, wired or not.
    pub(crate) fn sources(&self) -> &[Option<(Buf, u32)>] {
        &self.sources
    }

    /// The same, converted to the width the socket declares.
    ///
    /// A link may join sockets of different widths, so the conversion is the
    /// compiler's: a [`Gather`][AudioOp::Gather] of one bus, duplicating mono
    /// across a wider socket and averaging a wider source into mono. A socket
    /// already at the right width emits no op.
    ///
    /// Plugin nodes assemble their own buses and do not go through here.
    pub(crate) fn source_at_socket_width(
        &mut self,
        index: usize,
    ) -> Result<Option<(Buf, u32)>, CompileError> {
        let Some((buf, late)) = self.source(index) else {
            return Ok(None);
        };
        let want = self.source_widths.get(index).copied().unwrap_or(0);
        if want == 0 || self.width_of(buf) == want {
            return Ok(Some((buf, late)));
        }
        // One reader: the op the caller is about to emit.
        self.consume(buf);
        let out = self.alloc_avoiding(want, 1, &[buf])?;
        self.emit(AudioOp::Gather {
            out,
            buses: vec![(buf, want)],
        });
        Ok(Some((out, late)))
    }

    /// Whether `node` is one of the nodes this program runs.
    ///
    /// Every question of the form "does anything read this?" goes through
    /// here. A node that reaches no output is not compiled and so never reads
    /// what is wired to it: its buffer would be held for a read that never
    /// comes, and its bus handed over for nobody to collect.
    fn runs(&self, node: NodeId) -> bool {
        self.order.contains(&node)
    }

    /// How many of the links leaving this node are read by a node that runs.
    pub(crate) fn readers(&self) -> usize {
        self.readers
    }

    /// The same count for one particular output socket.
    pub(crate) fn readers_of(&self, port: u8) -> usize {
        self.graph
            .links
            .iter()
            .filter(|l| l.from == self.id && l.from_port == port && self.runs(l.to))
            .count()
    }

    /// One past the highest output socket anything reads, or 0 if nothing does.
    pub(crate) fn outputs_read(&self) -> usize {
        self.graph
            .links
            .iter()
            .filter(|l| l.from == self.id && self.runs(l.to))
            .map(|l| l.from_port as usize + 1)
            .max()
            .unwrap_or(0)
    }

    /// The node being compiled, for an error that has to name it.
    pub(crate) fn node(&self) -> NodeId {
        self.id
    }

    pub(crate) fn out_width(&self) -> u16 {
        self.out_width
    }

    /// The latch the param half took out for this node, if it took one.
    ///
    /// The same arrangement as [`AudioCx::lane`]: the param pass runs first
    /// and hands over what it booked, so a node whose two halves share a piece
    /// of state — an audio ramp that has to survive a swap is one — can name
    /// it from either side. A node takes out at most one, because the table
    /// that carries latches across a swap is keyed by node.
    pub(crate) fn latch_of(&self) -> Option<u16> {
        self.latches
            .iter()
            .position(|&node| node == self.id)
            .map(|state| state as u16)
    }

    /// The lane the param half booked for one of this node's sockets, if it
    /// booked one.
    pub(crate) fn lane(&self, port: u8) -> Option<u16> {
        self.lanes
            .iter()
            .find(|&&(socket, _)| socket == (self.id, port))
            .map(|&(_, lane)| lane)
    }

    /// The note buffer wired into this node's input `port`, from the layout
    /// the note pass settled before either half ran.
    pub(crate) fn note_source_of(&self, port: u8) -> Option<NoteBuf> {
        self.notes.source_of(self.graph, self.id, port)
    }

    // --- buffers ----------------------------------------------------------

    pub(crate) fn alloc(&mut self, channels: u16, readers: usize) -> Result<Buf, CompileError> {
        self.pool.alloc(channels, readers)
    }

    /// Allocates an audio buffer, avoiding any buffer in `avoid`.
    pub(crate) fn alloc_avoiding(
        &mut self,
        channels: u16,
        readers: usize,
        avoid: &[Buf],
    ) -> Result<Buf, CompileError> {
        self.pool.alloc_avoiding(channels, readers, avoid)
    }

    pub(crate) fn width_of(&self, buf: Buf) -> u16 {
        self.pool.width_of(buf)
    }

    /// Decrements the pending reader count for `buf`.
    pub(crate) fn consume(&mut self, buf: Buf) {
        self.pool.consume(buf);
    }

    /// Says this buffer is read by an op held back to the end of the stage.
    ///
    /// The pool hands a buffer out again once every reader it counted has
    /// taken it, and a reader takes it when it is *compiled*. That is the same
    /// moment the op runs for everything except a deferred write, which runs
    /// at the end of the stage instead — so a node compiled in between could
    /// be handed the buffer and fill it with something else, and the line
    /// would carry that. Held until the stage closes, which is when the write
    /// has actually happened.
    pub(crate) fn consume_later(&mut self, buf: Buf) {
        self.held.push(buf);
    }

    // --- emitting ---------------------------------------------------------

    pub(crate) fn emit(&mut self, op: AudioOp) {
        self.ops.push(op);
    }

    /// Emits an op that runs after every other op of its stage in the chunk.
    ///
    /// Only delay writes use this, for the reason the param half holds its
    /// writes back: within one chunk every read must see the line as it stood
    /// before this chunk was written, or a delay of exactly one chunk would
    /// read back what it had just written.
    ///
    /// Held back to the end of its own stage rather than of the program: a
    /// closed line's write and its reads are in the same stage by
    /// construction, and a later stage cannot be reading the line or it would
    /// be in that stage too.
    pub(crate) fn emit_deferred(&mut self, op: AudioOp) {
        self.deferred.push(op);
    }

    /// Ends the run of ops that share a granularity, and any writes it held
    /// back. See [`Stage`].
    ///
    /// The compiler walks the order once per stage rather than emitting
    /// everything and sorting afterwards, because the buffer pool hands a
    /// buffer out again the moment its last reader has been *compiled*.
    /// Emitting in an order the audio thread will not follow lets a buffer be
    /// reused while something still to run is holding it, which reads as a
    /// delay writing back its own output.
    pub(crate) fn close_stage(&mut self) {
        self.ops.append(&mut self.deferred);
        // The writes have run, so what they were reading is free now.
        for buf in std::mem::take(&mut self.held) {
            self.pool.consume(buf);
        }
        let end = self.ops.len() as u32;
        self.spans.push(Span {
            start: self.span_start,
            end,
        });
        self.span_start = end;
    }

    /// Says what this node leaves in `buf` on its output socket `port`, and how
    /// much delay it has accumulated getting there.
    pub(crate) fn produce(&mut self, port: u8, buf: Buf, latency: u32) {
        self.produced.push(Produced {
            node: self.id,
            port,
            buf,
            latency,
        });
    }

    /// Reports a path that reaches the DAW, so the wrapper can tell it how far
    /// behind the audio is.
    pub(crate) fn report_latency(&mut self, latency: u32) {
        self.latency = self.latency.max(latency);
    }

    /// Delays one branch of a merge so it lines up with the latest one.
    ///
    /// The alternative to doing this is the two branches phase-cancelling, so
    /// running out of compensators is refused rather than skipped.
    pub(crate) fn compensate(&mut self, buf: Buf, samples: u32) -> Result<(), CompileError> {
        if self.compensators as usize >= MAX_COMPENSATORS {
            return Err(CompileError::TooLarge {
                what: "compensated paths",
                limit: MAX_COMPENSATORS,
            });
        }
        if samples as usize >= MAX_COMPENSATION {
            return Err(CompileError::TooLarge {
                what: "samples of delay compensation",
                limit: MAX_COMPENSATION,
            });
        }
        let slot = self.compensators;
        self.compensators += 1;
        self.emit(AudioOp::Compensate { buf, slot, samples });
        Ok(())
    }

    /// Says how a sub-plugin instance has to be activated: which buses, how
    /// wide.
    pub(crate) fn declare_instance(&mut self, io: InstanceIo) {
        self.instances.push(io);
    }

    // --- delay lines ------------------------------------------------------

    /// The audio index of `line`, assigning one if this is its first mention.
    ///
    /// `delay_nodes` grows alongside, so index `i` always names the writer of
    /// the line at `audio_lines[i]` — that pairing is what lets a program swap
    /// keep the ring contents.
    pub(crate) fn audio_line(&mut self, line: LineId) -> Result<u16, CompileError> {
        if let Some(index) = self.audio_lines.iter().position(|&l| l == line) {
            return Ok(index as u16);
        }
        if self.audio_lines.len() >= MAX_AUDIO_DELAY_LINES {
            return Err(CompileError::TooLarge {
                what: "audio delay lines",
                limit: MAX_AUDIO_DELAY_LINES,
            });
        }
        self.audio_lines.push(line);
        self.ring_seconds.push(0.0);
        self.delay_nodes.push(
            self.lines
                .iter()
                .find(|l| l.id == line)
                .map(|l| l.writer)
                .unwrap_or(NO_WRITER),
        );
        Ok((self.audio_lines.len() - 1) as u16)
    }

    /// Asks that line `index`'s ring be long enough for `seconds`.
    ///
    /// Several reads may share a line — that is a multi-tap delay — and the
    /// ring has to be long enough for the furthest of them.
    pub(crate) fn want_ring(&mut self, index: u16, seconds: f64) {
        let slot = &mut self.ring_seconds[index as usize];
        *slot = slot.max(seconds.clamp(0.0, MAX_DELAY_SECONDS));
    }
}

// ---------------------------------------------------------------------------

/// What a node is handed before either half is compiled.
///
/// One pass over the graph, in which a node says what it needs that the
/// compiler has to know about *before* it starts emitting: today that is delay
/// lines, and nothing else. The pass exists so the compiler does not have to
/// recognise node kinds — it would otherwise have to find the two halves of a
/// delay line by matching on `DelayWrite` and `DelayRead` itself.
///
/// Deliberately in graph order rather than topological order: line numbering
/// comes from where the writers sit in the patch, and a `DelayRead` compiled
/// early has to already know its line index.
pub(crate) struct DeclareCx {
    id: NodeId,
    lines: Vec<Line>,
}

impl DeclareCx {
    pub(crate) fn new() -> DeclareCx {
        DeclareCx {
            id: NodeId::MAX,
            lines: Vec::new(),
        }
    }

    pub(crate) fn begin(&mut self, id: NodeId) {
        self.id = id;
    }

    pub(crate) fn finish(self) -> Vec<Line> {
        self.lines
    }

    /// Says that this node is one end of delay line `line`, carrying `ty`.
    ///
    /// A line with reads but no write is not an error: it reads silence, which
    /// is what a half-drawn patch should do. A line with a write and no read is
    /// not an error either — it is just unread. Two writers is an error, for
    /// the same reason two outputs on one slot are: which one wins would
    /// otherwise depend on node creation order.
    pub(crate) fn declare_line(
        &mut self,
        line: LineId,
        ty: PortType,
        writes: bool,
    ) -> Result<(), CompileError> {
        if matches!(ty, PortType::Note) {
            return Err(CompileError::NotYet {
                what: "note delay lines",
            });
        }
        match self.lines.iter_mut().find(|l| l.id == line) {
            Some(existing) => {
                if existing.ty != ty {
                    return Err(CompileError::DelayTypeMismatch { line });
                }
                if writes {
                    if existing.writer != NO_WRITER {
                        return Err(CompileError::DuplicateDelayWrite { line });
                    }
                    existing.writer = self.id;
                }
            }
            None => {
                if self.lines.len() >= MAX_DELAY_LINES {
                    return Err(CompileError::TooLarge {
                        what: "delay lines",
                        limit: MAX_DELAY_LINES,
                    });
                }
                self.lines.push(Line {
                    id: line,
                    writer: if writes { self.id } else { NO_WRITER },
                    ty,
                });
            }
        }
        Ok(())
    }
}
