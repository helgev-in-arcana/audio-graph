//! Graph compilation: transforms an editable [`Graph`] into an executable [`Program`].
//!
//! Runs on the UI thread, as often as the user edits.
//!
//! Three jobs, in order: find the nodes that actually matter, put them in an
//! order where every node comes after the ones it reads, and hand out
//! registers. Everything the audio thread would otherwise have to work out —
//! which input is connected, whether a value needs clamping, what a tempo-sync
//! rate means in cycles per beat — is settled here.
//!
//! Missing sockets and unavailable hosted children leave their wires in the
//! graph while independent routes run. A cycle or a known type mismatch
//! returns a [`CompileError`] so the editor can keep the last runnable program.

mod audio;
mod cx;
mod notes;
mod resolve;
mod stages;
pub use resolve::CompileEnv;
use resolve::ResolvedGraph;

pub(crate) use cx::{AudioCx, DeclareCx, ParamCx};
pub(crate) use notes::NoteCx;

use crate::DelayLineId;
use crate::graph::{Graph, NodeId};
use crate::ir::{MAX_NOTE_BUFS, NoteOp, Op, Program, RingOwner, Rings, Stage};
use crate::port::PortType;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileError {
    InvalidGraph {
        reason: String,
    },
    /// A link chain that comes back to where it started.
    Cycle {
        node: NodeId,
    },
    /// More registers, LFOs or delay lines than the audio thread has room for.
    TooLarge {
        what: &'static str,
        limit: usize,
    },
    /// A slot index is outside the configured slot table range.
    BadSlot {
        node: NodeId,
        slot: usize,
    },
    /// Incompatible connections cannot be assigned registers or audio buffers.
    TypeMismatch {
        node: NodeId,
        port: u8,
    },
    /// Two writers on one delay line. Which one wins would otherwise depend on
    /// node creation order.
    DuplicateDelayWrite {
        line: DelayLineId,
    },
    /// A delay line whose two halves disagree about what they carry.
    DelayTypeMismatch {
        line: DelayLineId,
    },
    /// A node kind the compiler does not emit code for yet. What is left
    /// behind this is note delay lines and a plugin's own note output.
    NotYet {
        what: &'static str,
    },
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CompileError::InvalidGraph { reason } => f.write_str(reason),
            CompileError::Cycle { node } => {
                write!(f, "the graph loops back on itself at node {node}")
            }
            CompileError::TooLarge { what, limit } => {
                write!(f, "too many {what} in one graph (limit {limit})")
            }
            CompileError::BadSlot { node, slot } => {
                write!(
                    f,
                    "node {node} names slot {}, which does not exist",
                    *slot as u128 + 1
                )
            }
            CompileError::TypeMismatch { node, port } => {
                write!(
                    f,
                    "input {} of node {node} is fed something of another type",
                    u16::from(*port) + 1
                )
            }
            CompileError::DuplicateDelayWrite { line } => {
                write!(f, "two nodes both write delay line {line}")
            }
            CompileError::DelayTypeMismatch { line } => {
                write!(
                    f,
                    "the two halves of delay line {line} carry different things"
                )
            }
            CompileError::NotYet { what } => {
                write!(f, "{what} is not implemented yet")
            }
        }
    }
}

impl std::error::Error for CompileError {}

/// Compiles a [`Graph`] into an execution [`Program`] for a host with `slot_count` automation slots.
pub fn compile(graph: &Graph, env: CompileEnv<'_>) -> Result<Program, CompileError> {
    let slot_count = env.slot_count;
    let resolved = ResolvedGraph::new(graph, env)?;
    let graph = &resolved;
    let mut order: Vec<NodeId> = Vec::new();
    let mut mark = vec![Mark::New; graph.nodes.len()];
    let index: Vec<NodeId> = graph.nodes.iter().map(|n| n.id).collect();

    // Only what feeds an output matters: a node the user has dropped on the
    // canvas but not wired up yet must cost the audio thread nothing.
    //
    // Every sink is a root. `DelayWrite` is one even though nothing reads it —
    // that is exactly what makes a delay line a graph cut rather than an edge.
    // So is anything the user has marked always-on.
    let sinks: Vec<NodeId> = graph
        .nodes
        .iter()
        .filter(|n| n.always_on || n.kind.is_sink())
        .map(|n| n.id)
        .collect();

    // Delay lines, numbered in the order their endpoints appear. Done before the
    // walk so that a `DelayRead` compiled early already knows its line index.
    let lines = collect_lines(graph)?;

    for &root in &sinks {
        visit(graph, &index, root, &mut mark, &mut order)?;
    }

    // Where the graph has to be cut, and what each piece runs at. All three
    // passes below cut their ops the same way, so that a stage is one
    // contiguous run of each list.
    let plan = stages::plan(graph, &order, &lines);

    // Notes first: both halves below need to be able to name a note buffer,
    // and which buffer leaves which socket is pure topology.
    let mut notes = notes::compile_notes(graph, &order, &plan)?;

    let mut cx = ParamCx::new(graph, &lines, slot_count, &notes);
    for stage in 0..plan.stages.len() {
        for (index, &id) in order.iter().enumerate() {
            if plan.of[index] != stage {
                continue;
            }
            let node = graph.node(id).expect("ordering only contains real nodes");
            cx.begin(id);
            node.kind.compile(&mut cx)?;
        }
        cx.close_stage();
    }
    let param = cx.finish();

    // The gates and generators booked their lanes during the pass above.
    notes::resolve_lanes(&mut notes, plan.stages.len(), &param.audio_lanes);

    let mut param = param;
    let audio = audio::compile_audio(
        graph,
        &order,
        &plan,
        &lines,
        &param.audio_lanes,
        &param.latch_nodes,
        &notes,
    )?;

    // And now the other direction: the parameter ops that read audio learn
    // which buffer they read.
    resolve_follows(&mut param, &audio.sockets);

    // Dropped when all three of a stage's lists are empty, which is most of
    // them, most of the time.
    let program_stages: Vec<Stage> = plan
        .stages
        .iter()
        .enumerate()
        .map(|(index, &chunking)| Stage {
            params: param.spans[index],
            notes: notes.spans[index],
            audio: audio.spans[index],
            outputs: param.output_spans[index],
            note_bufs: notes.ops[notes.spans[index].range()]
                .iter()
                .map(|op| match *op {
                    NoteOp::Input { out, .. }
                    | NoteOp::Emit { out, .. }
                    | NoteOp::Filter { out, .. }
                    | NoteOp::Merge { out, .. }
                    | NoteOp::Custom { out, .. }
                    | NoteOp::Tremolo { out, .. } => 1u16 << (out as usize % MAX_NOTE_BUFS),
                })
                .fold(0, |mask, bit| mask | bit),
            chunking,
        })
        .filter(|stage| {
            !(stage.params.is_empty() && stage.notes.is_empty() && stage.audio.is_empty())
        })
        .collect();

    Ok(Program {
        ops: param.ops,
        custom_params: param.custom_params,
        registers: param.registers,
        outputs: param.outputs,
        audio_ops: audio.ops,
        custom_audio: audio.custom_audio,
        note_ops: notes.ops,
        custom_notes: notes.custom_notes,
        note_bufs: notes.bufs,
        note_streams: notes.streams,
        param_targets: param.param_targets,
        audio_lane_base: (slot_count + crate::ir::MAX_GRAPH_PARAMS) as u16,
        instances: audio.instances,
        buffers: audio.buffers,
        stages: program_stages,
        latency: audio.latency,
        // The lengths and the rings are filled in on the main thread by
        // `Program::size_rings`, which is the only side that knows the sample
        // rate and the only side allowed to allocate.
        audio_lines: Rings {
            nodes: audio.delay_nodes,
            seconds: audio.ring_seconds,
            ..Rings::default()
        },
        param_lines: Rings {
            nodes: lines.iter().map(Line::owner).collect(),
            seconds: param.ring_seconds,
            ..Rings::default()
        },
        lfo_nodes: param.lfo_nodes,
        latch_nodes: param.latch_nodes,
        dsp_nodes: audio.dsp_nodes,
        tremolo_nodes: notes.tremolo_nodes,
        output_registers: param
            .reg_of
            .into_iter()
            .map(|((node, port), reg)| ((node, graph.output_key(node, port)), reg))
            .collect(),
        unresolved_links: resolved.unresolved,
    })
}

/// Tell each parameter op that reads audio which buffer it reads.
///
/// The mirror of [`notes::resolve_lanes`]: that pass books a lane the
/// parameter half will fill, this one books a buffer the audio half will. An
/// op whose socket produced nothing is turned into a constant zero rather than
/// left pointing at buffer nothing — an unwired input is silence, and silence
/// is as loud as nothing.
fn resolve_follows(param: &mut cx::ParamHalf, sockets: &[((NodeId, u8), crate::ir::Buf)]) {
    for &(index, socket) in &param.follows {
        let found = sockets
            .iter()
            .find(|&&(key, _)| key == socket)
            .map(|&(_, buf)| buf);
        match (found, &mut param.ops[index]) {
            (Some(found), Op::Follow { buf, .. }) => *buf = found,
            (None, op) => {
                let out = match *op {
                    Op::Follow { out, .. } => out,
                    _ => continue,
                };
                *op = Op::Const { out, value: 0.0 };
            }
            _ => {}
        }
    }
}

/// One delay line, as the compiler sees it.
pub(crate) struct Line {
    pub id: DelayLineId,
    pub writer: Option<NodeId>,
    /// What the line carries. An audio line with a writer closes an audio loop,
    /// which is what forces the fine evaluation grain.
    pub ty: PortType,
}

impl Line {
    fn owner(&self) -> Option<RingOwner> {
        self.writer.map(|writer| RingOwner::new(self.id, writer))
    }
}

/// Collects delay line declarations across all nodes in the graph.
fn collect_lines(graph: &ResolvedGraph) -> Result<Vec<Line>, CompileError> {
    let mut cx = DeclareCx::new();
    for node in &graph.nodes {
        cx.begin(node.id);
        node.kind.declare(&mut cx)?;
    }
    Ok(cx.finish())
}

#[derive(Clone, Copy, PartialEq)]
enum Mark {
    New,
    /// On the current search path (cycle detected if revisited).
    Open,
    Done,
}

/// Depth-first post-order, which is exactly a topological sort when it
/// finishes: a node is appended only once everything it reads is already in.
fn visit(
    graph: &ResolvedGraph,
    index: &[NodeId],
    id: NodeId,
    mark: &mut [Mark],
    order: &mut Vec<NodeId>,
) -> Result<(), CompileError> {
    let Some(pos) = index.iter().position(|&n| n == id) else {
        return Ok(());
    };
    match mark[pos] {
        Mark::Done => return Ok(()),
        Mark::Open => return Err(CompileError::Cycle { node: id }),
        Mark::New => {}
    }
    mark[pos] = Mark::Open;

    let node = &graph.nodes[pos];
    for port in 0..node.kind.input_ports().len() {
        let port = u8::try_from(port).expect("resolved port count");
        if let Some((from, _)) = graph.source_of(id, port) {
            visit(graph, index, from, mark, order)?;
        }
    }

    mark[pos] = Mark::Done;
    order.push(id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{MAX_REGISTERS, MathOp, Op, Operand, Reg, Waveform};
    use crate::nodes::{
        AudioIn, Constant, DelayRead, DelayWrite, Lfo, Math, NodeKind, Plugin, Rate, SlotIn,
    };
    use crate::test_support::{ConnectByIndex, compile, ports as support_ports};

    const SLOTS: usize = 32;

    /// One-based diagnostics remain printable at the last addressable input and slot.
    #[test]
    fn diagnostics_widen_before_numbering_from_one() {
        let port = CompileError::TypeMismatch {
            node: 1,
            port: u8::MAX,
        };
        assert!(port.to_string().starts_with("input 256 "));
        let slot = CompileError::BadSlot {
            node: 1,
            slot: usize::MAX,
        };
        assert!(
            slot.to_string()
                .contains(&format!("slot {},", usize::MAX as u128 + 1))
        );
    }

    /// Somewhere for a parameter chain to go.
    ///
    /// A graph whose values reach nothing is pruned, so every test that wants to
    /// see an op emitted needs a sink. A parameter socket is used rather than a
    /// slot because, unlike a slot, it does not fight the DAW for the lane.
    fn param_sink(graph: &mut Graph) -> NodeId {
        graph.add(
            NodeKind::Plugin(Plugin {
                ports: support_ports(
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    false,
                    vec![(0, "p".into())],
                    0,
                ),
            }),
            [0.0, 0.0],
        )
    }

    #[test]
    fn an_empty_graph_compiles_to_an_empty_program() {
        let program = compile(&Graph::new(), SLOTS).unwrap();
        assert!(program.is_empty());
        assert_eq!(program.registers, 0);
    }

    /// A note router with no destinations cannot activate an otherwise disconnected note cycle.
    #[test]
    fn an_empty_key_switch_is_only_a_root_when_marked_always_on() {
        use crate::{KeySwitch, KeySwitchMode, NoteMerge};
        let mut graph = Graph::default_patch();
        let notes = graph.add(NodeKind::NoteIn, [0.0; 2]);
        let first = graph.add(NodeKind::NoteMerge(NoteMerge::new(2)), [0.0; 2]);
        let second = graph.add(NodeKind::NoteMerge(NoteMerge::new(2)), [0.0; 2]);
        let router = graph.add(
            NodeKind::KeySwitch(KeySwitch::new(KeySwitchMode::Select, [], false)),
            [0.0; 2],
        );
        assert!(graph.connect_at(notes, 0, first, 0));
        assert!(graph.connect_at(first, 0, second, 0));
        assert!(graph.connect_at(second, 0, first, 1));
        assert!(graph.connect_at(first, 0, router, 0));
        let program = compile(&graph, SLOTS).unwrap();
        assert!(!program.is_empty());
        assert!(program.note_ops.is_empty());
        graph.node_mut(router).unwrap().always_on = true;
        assert!(matches!(
            compile(&graph, SLOTS),
            Err(CompileError::Cycle { .. })
        ));
    }

    #[test]
    fn only_what_feeds_an_output_is_compiled() {
        let mut graph = Graph::new();
        let used = graph.add(NodeKind::Constant(Constant { value: 0.5 }), [0.0, 0.0]);
        let out = param_sink(&mut graph);
        graph.connect_at(used, 0, out, 0);
        // Dropped on the canvas and wired to nothing.
        graph.add(NodeKind::Constant(Constant { value: 0.25 }), [0.0, 0.0]);
        graph.add(
            NodeKind::Lfo(Lfo {
                waveform: Waveform::Sine,
                rate: Rate::Hz(1.0),
                phase: 0.0,
                depth: 0.5,
                offset: 0.5,
            }),
            [0.0, 0.0],
        );

        let program = compile(&graph, SLOTS).unwrap();
        assert_eq!(
            program.ops.len(),
            1,
            "the unwired nodes cost the audio thread nothing"
        );
        assert!(program.lfo_nodes.is_empty());
    }

    /// An analyser produces nothing anyone reads, so the pruning rule would
    /// delete it — the always-on toggle is how the user says otherwise.
    #[test]
    fn an_always_on_node_is_compiled_with_nothing_downstream() {
        let mut graph = Graph::new();
        let lfo = graph.add(
            NodeKind::Lfo(Lfo {
                waveform: Waveform::Sine,
                rate: Rate::Hz(1.0),
                phase: 0.0,
                depth: 0.5,
                offset: 0.5,
            }),
            [0.0, 0.0],
        );
        assert!(
            compile(&graph, SLOTS).unwrap().is_empty(),
            "unwired, it costs nothing"
        );

        graph.node_mut(lfo).unwrap().always_on = true;
        let program = compile(&graph, SLOTS).unwrap();
        assert_eq!(program.ops.len(), 1);
        assert_eq!(program.lfo_nodes.len(), 1, "and it keeps its phase");
    }

    /// Whatever an always-on node reads has to be compiled too.
    #[test]
    fn an_always_on_node_pulls_its_inputs_in_with_it() {
        let mut graph = Graph::new();
        let source = graph.add(NodeKind::Constant(Constant { value: 0.5 }), [0.0, 0.0]);
        let sink = graph.add(
            NodeKind::Math(Math {
                op: MathOp::Multiply,
                b: 2.0,
            }),
            [0.0, 0.0],
        );
        graph.connect_at(source, 0, sink, 0);
        graph.node_mut(sink).unwrap().always_on = true;

        let program = compile(&graph, SLOTS).unwrap();
        assert_eq!(program.ops.len(), 2, "the constant came with it");
    }

    #[test]
    fn every_op_reads_only_registers_already_written() {
        let mut graph = Graph::new();
        let a = graph.add(NodeKind::Constant(Constant { value: 0.5 }), [0.0, 0.0]);
        let b = graph.add(NodeKind::SlotIn(SlotIn { slot: 2 }), [0.0, 0.0]);
        let sum = graph.add(
            NodeKind::Math(Math {
                op: MathOp::Add,
                b: 0.0,
            }),
            [0.0, 0.0],
        );
        let out = param_sink(&mut graph);
        // Wired back to front on purpose: creation order must not matter.
        graph.connect_at(sum, 0, out, 0);
        graph.connect_at(b, 0, sum, 1);
        graph.connect_at(a, 0, sum, 0);

        let notes = graph.add(NodeKind::NoteIn, [0.0, 0.0]);
        let key = graph.add(
            NodeKind::KeyParam(crate::KeyParam::new(
                crate::KeyParamMode::Select,
                (vec![24, 25, 26]).into_iter().zip(
                    (vec![0.0, 0.0, 0.75])
                        .into_iter()
                        .chain(std::iter::repeat(0.0)),
                ),
                false,
            )),
            [0.0, 0.0],
        );
        graph.connect_at(notes, 0, key, 0);
        graph.connect_at(sum, 0, key, 1);
        graph.connect_at(b, 0, key, 2);
        graph.connect_at(key, 0, out, 0);

        let program = compile(&graph, SLOTS).unwrap();
        assert_eq!(program.custom_params.len(), 1);
        assert_eq!(program.custom_params[0].node, key);
        let mut written = vec![false; program.registers];
        for op in &program.ops {
            for read in reads(op, &program) {
                assert!(
                    written[read as usize],
                    "op reads register {read} before it is written"
                );
            }
            for out in writes(op, &program) {
                written[out as usize] = true;
            }
        }
    }

    #[test]
    fn a_cycle_is_reported_rather_than_hung_on() {
        let mut graph = Graph::new();
        let x = graph.add(
            NodeKind::Math(Math {
                op: MathOp::Add,
                b: 1.0,
            }),
            [0.0, 0.0],
        );
        let y = graph.add(
            NodeKind::Math(Math {
                op: MathOp::Add,
                b: 1.0,
            }),
            [0.0, 0.0],
        );
        let out = param_sink(&mut graph);
        graph.connect_at(x, 0, y, 0);
        graph.connect_at(y, 0, x, 0);
        graph.connect_at(y, 0, out, 0);

        assert!(matches!(
            compile(&graph, SLOTS),
            Err(CompileError::Cycle { .. })
        ));
    }

    #[test]
    fn a_slot_outside_the_table_is_refused() {
        let mut graph = Graph::new();
        let read = graph.add(NodeKind::SlotIn(SlotIn { slot: 99 }), [0.0, 0.0]);
        let out = param_sink(&mut graph);
        graph.connect_at(read, 0, out, 0);
        assert!(matches!(
            compile(&graph, SLOTS),
            Err(CompileError::BadSlot { .. })
        ));
    }

    #[test]
    fn a_graph_bigger_than_the_audio_thread_can_hold_is_refused() {
        let mut graph = Graph::new();
        let out = param_sink(&mut graph);
        let mut last = graph.add(NodeKind::Constant(Constant { value: 0.0 }), [0.0, 0.0]);
        for _ in 0..MAX_REGISTERS + 8 {
            let next = graph.add(
                NodeKind::Math(Math {
                    op: MathOp::Add,
                    b: 1.0,
                }),
                [0.0, 0.0],
            );
            graph.connect_at(last, 0, next, 0);
            last = next;
        }
        graph.connect_at(last, 0, out, 0);
        assert!(matches!(
            compile(&graph, SLOTS),
            Err(CompileError::TooLarge { .. })
        ));
    }

    /// The point of splitting a delay into two halves is that the existing
    /// cycle check needs no exception for it. This is the same graph as
    /// `a_cycle_is_reported_rather_than_hung_on`, with the loop closed through a
    /// delay line instead of directly.
    #[test]
    fn a_loop_closed_through_a_delay_is_not_a_cycle() {
        let mut graph = Graph::new();
        let line = crate::DelayLineId::new();
        let read = graph.add(
            NodeKind::DelayRead(DelayRead {
                line,
                ty: PortType::Param,
                max_time: 1.0,
                time: 0.25,
            }),
            [0.0, 0.0],
        );
        let scale = graph.add(
            NodeKind::Math(Math {
                op: MathOp::Multiply,
                b: 0.5,
            }),
            [0.0, 0.0],
        );
        let write = graph.add(
            NodeKind::DelayWrite(DelayWrite {
                line,
                ty: PortType::Param,
            }),
            [0.0, 0.0],
        );
        let out = param_sink(&mut graph);

        graph.connect_at(read, 0, scale, 0);
        graph.connect_at(scale, 0, write, 0);
        graph.connect_at(scale, 0, out, 0);

        let program = compile(&graph, SLOTS).expect("a delay is a graph cut, not an edge");
        assert_eq!(
            program.param_lines.nodes,
            vec![Some(RingOwner::new(line, write))]
        );
        assert!(
            program
                .ops
                .iter()
                .any(|op| matches!(op, Op::DelayRead { .. }))
        );
        assert!(
            program
                .ops
                .iter()
                .any(|op| matches!(op, Op::DelayWrite { .. }))
        );
    }

    /// Where a write lands in the topological order is not determined when
    /// nothing downstream reads the line. Every write goes last so that a read
    /// always means "as of the end of the previous sub-block".
    #[test]
    fn delay_writes_are_emitted_after_everything_else() {
        let mut graph = Graph::new();
        let line = crate::DelayLineId::new();
        let read = graph.add(
            NodeKind::DelayRead(DelayRead {
                line,
                ty: PortType::Param,
                max_time: 1.0,
                time: 0.1,
            }),
            [0.0, 0.0],
        );
        let source = graph.add(NodeKind::Constant(Constant { value: 0.25 }), [0.0, 0.0]);
        let write = graph.add(
            NodeKind::DelayWrite(DelayWrite {
                line,
                ty: PortType::Param,
            }),
            [0.0, 0.0],
        );
        let out = param_sink(&mut graph);
        graph.connect_at(source, 0, write, 0);
        graph.connect_at(read, 0, out, 0);

        let program = compile(&graph, SLOTS).unwrap();
        let last = program.ops.last().expect("something was emitted");
        assert!(matches!(last, Op::DelayWrite { .. }));
    }

    /// Adding taps does not consume another line, but an independent writer does.
    #[test]
    fn delay_capacity_counts_distinct_lines() {
        for (ty, limit) in [
            (PortType::Param, crate::MAX_DELAY_LINES),
            (PortType::STEREO, crate::MAX_AUDIO_DELAY_LINES),
        ] {
            let mut graph = Graph::new();
            for _ in 0..limit {
                let (_, read) = graph.add_delay(ty, [0.0; 2]);
                let tap = graph.add(graph.node(read).unwrap().kind.clone(), [0.0; 2]);
                graph.node_mut(tap).unwrap().always_on = true;
                graph.node_mut(read).unwrap().always_on = true;
            }
            assert!(compile(&graph, SLOTS).is_ok());
            let (write, read) = graph.add_delay(ty, [0.0; 2]);
            assert!(matches!(
                compile(&graph, SLOTS),
                Err(CompileError::TooLarge { limit: actual, .. }) if actual == limit
            ));
            graph.remove(write);
            graph.remove(read);
            assert!(compile(&graph, SLOTS).is_ok());
        }
    }

    #[test]
    fn two_writers_on_one_line_is_an_error_not_a_coin_toss() {
        let mut graph = Graph::new();
        let line = DelayLineId::from_u128(u128::MAX);
        for _ in 0..2 {
            graph.add(
                NodeKind::DelayWrite(DelayWrite {
                    line,
                    ty: PortType::Param,
                }),
                [0.0, 0.0],
            );
        }
        let conflict = compile(&graph, SLOTS).unwrap_err();
        assert_eq!(conflict, CompileError::DuplicateDelayWrite { line });
        assert!(conflict.to_string().contains(&line.to_string()));
    }

    #[test]
    fn the_two_halves_of_a_line_must_agree_on_what_it_carries() {
        let mut graph = Graph::new();
        let line = DelayLineId::new();
        graph.add(
            NodeKind::DelayWrite(DelayWrite {
                line,
                ty: PortType::Param,
            }),
            [0.0, 0.0],
        );
        graph.add(
            NodeKind::DelayRead(DelayRead {
                line,
                ty: PortType::STEREO,
                max_time: 1.0,
                time: 0.1,
            }),
            [0.0, 0.0],
        );
        let conflict = compile(&graph, SLOTS).unwrap_err();
        assert_eq!(conflict, CompileError::DelayTypeMismatch { line });
        assert!(conflict.to_string().contains(&line.to_string()));
    }

    /// A known type mismatch stays editable so the wire can be repaired, but cannot run.
    #[test]
    fn a_hand_written_link_between_two_types_is_refused() {
        let mut graph = Graph::new();
        let audio = graph.add(
            NodeKind::AudioIn(AudioIn {
                bus: 0,
                channels: 2,
            }),
            [0.0, 0.0],
        );
        let out = param_sink(&mut graph);
        graph.links.push(crate::graph::Link {
            from: crate::Endpoint::new(audio, crate::PortKey::Fixed(0)),
            to: crate::Endpoint::new(out, graph.node(out).unwrap().kind.input_ports()[0].key),
        });
        assert!(graph.validate().is_ok());
        assert!(matches!(
            compile(&graph, SLOTS),
            Err(CompileError::TypeMismatch { .. })
        ));
    }

    fn reads(op: &Op, program: &Program) -> Vec<Reg> {
        match *op {
            Op::Custom { index } => program.custom_params[index]
                .bindings
                .inputs
                .iter()
                .filter_map(|operand| match operand {
                    Operand::Reg(reg) => Some(*reg),
                    Operand::Value(_) => None,
                })
                .collect(),
            Op::Const { .. }
            | Op::Slot { .. }
            | Op::Lfo { .. }
            | Op::NoteFollow { .. }
            | Op::Follow { .. }
            | Op::KeyHeld { .. }
            | Op::KeyStep { .. }
            | Op::KeyLatch { .. }
            | Op::Latch { .. }
            | Op::NoteCc { .. }
            | Op::LatchIs { .. } => Vec::new(),
            Op::Math { a, b, .. } => match b {
                Operand::Reg(b) => vec![a, b],
                Operand::Value(_) => vec![a],
            },
            Op::Select {
                control, low, high, ..
            } => {
                let mut regs = vec![control];
                for operand in [low, high] {
                    if let Operand::Reg(reg) = operand {
                        regs.push(reg);
                    }
                }
                regs
            }
            Op::Range { a, .. } => vec![a],
            Op::DelayRead { .. } => Vec::new(),
            Op::DelayWrite { a, .. } => vec![a],
        }
    }

    fn writes(op: &Op, program: &Program) -> Vec<Reg> {
        match *op {
            Op::Custom { index } => program.custom_params[index]
                .bindings
                .outputs
                .clone()
                .collect(),
            Op::Const { out, .. }
            | Op::Slot { out, .. }
            | Op::Lfo { out, .. }
            | Op::NoteFollow { out, .. }
            | Op::Follow { out, .. }
            | Op::Select { out, .. }
            | Op::Math { out, .. }
            | Op::Range { out, .. }
            | Op::KeyHeld { out, .. }
            | Op::Latch { out, .. }
            | Op::NoteCc { out, .. }
            | Op::LatchIs { out, .. }
            | Op::DelayRead { out, .. } => vec![out],
            Op::DelayWrite { .. } | Op::KeyStep { .. } | Op::KeyLatch { .. } => Vec::new(),
        }
    }
}
