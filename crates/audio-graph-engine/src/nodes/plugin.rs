//! Hosted sub-plugin node and its port configuration.

use crate::compile::{AudioCx, CompileError, ParamCx};
use crate::ir::{AudioOp, Buf, MAX_AUX_BUSES};
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::{CAUTION, NodeAction, NodeUi, shorten};
use crate::port::{MAX_PORTS_PER_DIRECTION, Port, PortKey, PortType, RowId, next_row};
use serde::{Deserialize, Serialize};
use subhost_adapter::{InstanceIo, ParamTarget};

pub use plugin_host::PluginIdentity;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParamPort {
    #[serde(rename = "row_id")]
    pub row_id: RowId,
    #[serde(rename = "id")]
    pub id: u32,
    #[serde(rename = "name")]
    pub name: String,
    /// A parameter number only identifies a target within its product.
    /// Keep the wire dormant until its owner returns or the user reassigns it.
    #[serde(deserialize_with = "Option::deserialize")]
    pub detached_from: Option<PluginIdentity>,
}

impl ParamPort {
    pub(crate) fn key(&self) -> PortKey {
        PortKey::row(self.row_id, 1)
    }

    pub fn targets(&self, id: u32) -> bool {
        self.detached_from.is_none() && self.id == id
    }

    /// Confirming a target on a different product may keep the number but changes its owner.
    pub fn assign(&mut self, id: u32, name: impl Into<String>) {
        self.id = id;
        self.name = name.into();
        self.detached_from = None;
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputBus {
    #[serde(rename = "id")]
    pub id: RowId,
    #[serde(rename = "bus")]
    pub bus: u16,
    #[serde(rename = "channels")]
    pub channels: u16,
    #[serde(rename = "available")]
    pub available: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputPort {
    #[serde(rename = "id")]
    pub id: RowId,
    #[serde(rename = "bus")]
    pub bus: u16,
}

/// A user-selected note input. CLAP identifies a port independently of its
/// current index. VST3 event buses are addressed only by their ordinal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoteInputPort {
    pub id: RowId,
    pub bus: u16,
    #[serde(deserialize_with = "Option::deserialize")]
    pub native_id: Option<u32>,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detached_from: Option<PluginIdentity>,
}

impl NoteInputPort {
    fn targets(&self, bus: u16, native_id: Option<u32>) -> bool {
        self.detached_from.is_none()
            && self.native_id == native_id
            && (native_id.is_some() || self.bus == bus)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginPorts {
    #[serde(rename = "audio_in")]
    pub audio_in: Vec<InputBus>,
    #[serde(rename = "audio_out")]
    pub audio_out: Vec<u16>,
    #[serde(rename = "outputs")]
    pub outputs: Vec<OutputPort>,
    #[serde(rename = "accepts_notes")]
    pub accepts_notes: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub note_inputs: Vec<NoteInputPort>,
    #[serde(skip)]
    note_candidates: Vec<(u16, Option<u32>)>,
    #[serde(skip)]
    first_note_unsupported: bool,
    #[serde(rename = "params")]
    pub params: Vec<ParamPort>,
    #[serde(rename = "latency")]
    pub latency: u32,
    #[serde(rename = "next_row_id")]
    pub next_row_id: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plugin {
    #[serde(rename = "ports")]
    pub ports: PluginPorts,
}

impl PluginPorts {
    fn check_bus_counts(inputs: usize, outputs: usize) -> Result<(), String> {
        if inputs.max(outputs) > usize::from(u16::MAX) + 1 {
            return Err("a native bus ordinal does not fit in u16".into());
        }
        Ok(())
    }

    pub fn validate_native_layout(layout: &plugin_host::IoLayout) -> Result<(), String> {
        Self::check_bus_counts(layout.inputs.len(), layout.outputs.len())?;
        if layout.note_inputs.len() > 1 {
            let mut ids = std::collections::BTreeSet::new();
            for id in layout.note_inputs.iter().filter_map(|port| port.id) {
                if !ids.insert(id) {
                    return Err(format!("duplicate native note input id {id}"));
                }
            }
        }
        let audio_inputs = layout.inputs.iter().filter(|bus| bus.channels > 0).count();
        Self::check_socket_counts(audio_inputs + usize::from(layout.accepts_notes()), 0)
    }

    fn check_socket_counts(inputs: usize, outputs: usize) -> Result<(), String> {
        for (direction, count) in [("input", inputs), ("output", outputs)] {
            if count > MAX_PORTS_PER_DIRECTION {
                return Err(format!(
                    "plugin has {count} visible {direction} sockets; the limit is {MAX_PORTS_PER_DIRECTION}"
                ));
            }
        }
        Ok(())
    }

    fn check_widths(mut widths: impl Iterator<Item = u16>) -> Result<(), String> {
        if widths.any(|width| usize::from(width) > crate::MAX_CHANNELS) {
            Err("native audio buses must be absent, mono or stereo".into())
        } else {
            Ok(())
        }
    }

    /// Extra note rows follow the parameters, so exposing one leaves their indices stable.
    pub fn first_param_input(&self) -> usize {
        self.input_count() + usize::from(self.accepts_notes)
    }

    fn input_sockets(&self) -> usize {
        self.first_param_input() + self.params.len() + self.shown_note_inputs().count()
    }

    pub(crate) fn validate_socket_counts(&self) -> Result<(), String> {
        Self::check_socket_counts(self.input_sockets(), self.shown_rows().count())
    }

    fn can_add_input(&self) -> bool {
        self.next_row_id < u32::MAX && self.input_sockets() < MAX_PORTS_PER_DIRECTION
    }

    fn can_add_output_row(&self) -> bool {
        self.next_row_id < u32::MAX && self.shown_rows().count() < MAX_PORTS_PER_DIRECTION
    }

    pub fn validate(&self) -> Result<(), String> {
        Self::check_bus_counts(self.audio_in.len(), self.audio_out.len())?;
        self.validate_socket_counts()?;
        Self::check_widths(
            self.audio_in
                .iter()
                .map(|row| row.channels)
                .chain(self.audio_out.iter().copied()),
        )?;
        if self
            .audio_in
            .iter()
            .any(|row| row.available && row.channels == 0)
        {
            return Err("a zero-width native input cannot be available".into());
        }
        crate::nodes::persistence::validate_row_ids(
            self.next_row_id,
            self.audio_in
                .iter()
                .map(|row| row.id)
                .chain(self.outputs.iter().map(|row| row.id))
                .chain(self.note_inputs.iter().map(|row| row.id))
                .chain(self.params.iter().map(|row| row.row_id)),
        )?;
        let mut buses = std::collections::BTreeSet::new();
        for row in &self.audio_in {
            if !buses.insert(row.bus) {
                return Err(format!("duplicate native input bus {}", row.bus));
            }
        }
        buses.clear();
        for row in &self.outputs {
            if !buses.insert(row.bus) {
                return Err(format!("duplicate native output bus {}", row.bus));
            }
        }
        buses.clear();
        let mut ids = std::collections::HashSet::new();
        let mut ordinals = std::collections::HashSet::new();
        for row in &self.note_inputs {
            if row.bus == 0
                || row.bus > i16::MAX as u16
                || (row.available && (!self.accepts_notes || row.detached_from.is_some()))
            {
                return Err(format!("invalid additional note input {}", row.bus));
            }
            // Different dormant CLAP ports can have occupied the same ordinal.
            let unique = match row.native_id {
                Some(id) => ids.insert((&row.detached_from, id)),
                None => ordinals.insert((&row.detached_from, row.bus)),
            };
            if !unique || (row.available && !buses.insert(row.bus)) {
                return Err(format!("duplicate note input {}", row.bus));
            }
        }
        Ok(())
    }

    pub fn new(
        audio_in: &[u16],
        audio_out: &[u16],
        accepts_notes: bool,
        latency: u32,
    ) -> Result<Self, String> {
        Self::check_bus_counts(audio_in.len(), audio_out.len())?;
        let audio_inputs = audio_in.iter().filter(|&&width| width > 0).count();
        Self::check_socket_counts(audio_inputs + usize::from(accepts_notes), 0)?;
        Self::check_widths(audio_in.iter().chain(audio_out).copied())?;
        let mut ports = Self {
            audio_in: Vec::with_capacity(audio_in.len()),
            audio_out: audio_out.to_vec(),
            accepts_notes,
            latency,
            ..Self::default()
        };
        for (bus, &channels) in audio_in.iter().enumerate() {
            let id = next_row(&mut ports.next_row_id).expect("input bus identities exhausted");
            ports.audio_in.push(InputBus {
                id,
                bus: bus.try_into().expect("too many input buses"),
                channels,
                available: channels > 0,
            });
        }
        if let Some(bus) = audio_out.iter().position(|&channels| channels > 0) {
            ports.show_output(bus.try_into().expect("too many output buses"));
        }
        Ok(ports)
    }

    pub fn from_layout(layout: &plugin_host::IoLayout, latency: u32) -> Result<Self, String> {
        Self::validate_native_layout(layout)?;
        // A zero-width bus still occupies its native ordinal, which saved rows reference.
        let widths =
            |buses: &[plugin_host::BusInfo]| buses.iter().map(native_width).collect::<Vec<_>>();
        let mut ports = Self::new(
            &widths(&layout.inputs),
            &widths(&layout.outputs),
            layout.accepts_notes(),
            latency,
        )?;
        ports.first_note_unsupported = layout.note_inputs.first().is_some_and(|p| !p.routable);
        ports.note_candidates = Self::native_note_choices(layout).collect();
        Ok(ports)
    }

    /// Whether refreshing these validated ports would preserve their rows, widths and note input.
    pub fn matches_native_layout(&self, layout: &plugin_host::IoLayout) -> bool {
        if self.accepts_notes != layout.accepts_notes()
            || self.first_note_unsupported
                != layout.note_inputs.first().is_some_and(|p| !p.routable)
            || !self
                .note_candidates
                .iter()
                .copied()
                .eq(Self::native_note_choices(layout))
            || self
                .note_inputs
                .iter()
                .any(|row| self.resolve_note(row) != row.available.then_some(row.bus))
            || !self
                .audio_out
                .iter()
                .copied()
                .eq(layout.outputs.iter().map(native_width))
            || (self.outputs.is_empty() && self.audio_out.iter().any(|&width| width > 0))
        {
            return false;
        }
        let mut previous = None;
        let mut represented = 0;
        for row in &self.audio_in {
            if previous.is_some_and(|bus| bus >= row.bus) {
                return false;
            }
            previous = Some(row.bus);
            if let Some(bus) = layout.inputs.get(usize::from(row.bus)) {
                let width = native_width(bus);
                if row.channels != width || row.available != (width > 0) {
                    return false;
                }
                represented += 1;
            } else if row.available {
                return false;
            }
        }
        represented == layout.inputs.len()
    }

    pub fn add_param(&mut self, id: u32, name: impl Into<String>) -> bool {
        if !self.can_add_input() {
            return false;
        }
        let Some(row_id) = next_row(&mut self.next_row_id) else {
            return false;
        };
        self.params.push(ParamPort {
            row_id,
            id,
            name: name.into(),
            detached_from: None,
        });
        true
    }

    fn native_note_choices(
        layout: &plugin_host::IoLayout,
    ) -> impl Iterator<Item = (u16, Option<u32>)> + '_ {
        (1..=i16::MAX as u16)
            .zip(layout.note_inputs.iter().skip(1))
            .filter_map(|(bus, port)| port.routable.then_some((bus, port.id)))
    }

    fn resolve_note(&self, row: &NoteInputPort) -> Option<u16> {
        self.note_candidates
            .iter()
            .find_map(|&(bus, id)| row.targets(bus, id).then_some(bus))
    }

    fn unselected_notes(&self) -> impl Iterator<Item = (u16, Option<u32>)> + '_ {
        self.note_candidates
            .iter()
            .copied()
            .filter(|&(bus, id)| !self.note_inputs.iter().any(|row| row.targets(bus, id)))
    }

    pub fn show_note_input(&mut self, bus: u16) -> bool {
        if !self.can_add_input() {
            return false;
        }
        let Some((_, native_id)) = self.unselected_notes().find(|&(index, _)| index == bus) else {
            return false;
        };
        let Some(id) = next_row(&mut self.next_row_id) else {
            return false;
        };
        self.note_inputs.push(NoteInputPort {
            id,
            bus,
            native_id,
            available: true,
            detached_from: None,
        });
        true
    }

    fn shown_note_inputs(&self) -> impl Iterator<Item = &NoteInputPort> {
        self.note_inputs.iter().filter(|row| row.available)
    }

    /// Only routable inputs reach the child. Its declared first input keeps
    /// its socket even if the host cannot speak the requested dialect.
    pub fn note_sockets(&self) -> impl Iterator<Item = (u8, u16)> + '_ {
        let first = self.input_count();
        let extra = self.first_param_input() + self.params.len();
        let main = u8::try_from(first)
            .ok()
            .filter(|_| self.accepts_notes && !self.first_note_unsupported)
            .map(|port| (port, 0));
        main.into_iter().chain(
            (0..=u8::MAX)
                .skip(extra)
                .zip(self.shown_note_inputs().map(|row| row.bus)),
        )
    }

    pub fn show_output(&mut self, bus: u16) -> bool {
        if !self.can_add_output_row() || !self.output_available(bus) || self.output_selected(bus) {
            return false;
        }
        let Some(id) = next_row(&mut self.next_row_id) else {
            return false;
        };
        self.outputs.push(OutputPort { id, bus });
        true
    }

    fn available_outputs(&self) -> impl Iterator<Item = u16> + '_ {
        (0..=u16::MAX)
            .zip(&self.audio_out)
            .filter_map(|(bus, &width)| (width > 0).then_some(bus))
    }

    pub fn input_count(&self) -> usize {
        self.audio_in
            .iter()
            .filter(|row| row.available && row.channels > 0)
            .count()
    }

    pub fn shown_outputs(&self) -> Vec<u16> {
        self.shown_rows().map(|row| row.bus).collect()
    }

    fn shown_rows(&self) -> impl Iterator<Item = &OutputPort> {
        self.outputs
            .iter()
            .filter(|row| self.output_available(row.bus))
    }

    fn output_selected(&self, bus: u16) -> bool {
        self.outputs.iter().any(|row| row.bus == bus)
    }

    fn output_available(&self, bus: u16) -> bool {
        self.audio_out
            .get(usize::from(bus))
            .is_some_and(|&channels| channels > 0)
    }

    /// Refreshes native metadata while retaining the row identities referenced by saved wires.
    pub fn refreshed(&self, discovered: Self) -> Result<Self, String> {
        self.validate()?;
        discovered.validate()?;
        let initial_output = if self.outputs.is_empty() {
            discovered.available_outputs().next()
        } else {
            None
        };
        let mut note_inputs = self.note_inputs.clone();
        for row in &mut note_inputs {
            let bus = discovered.resolve_note(row);
            row.available = bus.is_some();
            if let Some(bus) = bus {
                row.bus = bus;
            }
        }
        Self::check_socket_counts(
            discovered.first_param_input()
                + self.params.len()
                + note_inputs.iter().filter(|row| row.available).count(),
            self.outputs
                .iter()
                .filter(|row| discovered.output_available(row.bus))
                .count()
                + usize::from(initial_output.is_some()),
        )?;

        let mut next_row_id = self.next_row_id;
        let mut inputs = self.audio_in.clone();
        inputs.sort_unstable_by_key(|row| row.bus);
        let previous = inputs.len();
        for row in &mut inputs {
            row.available = false;
        }
        for found in discovered.audio_in {
            if let Ok(index) = inputs[..previous].binary_search_by_key(&found.bus, |row| row.bus) {
                let row = &mut inputs[index];
                row.channels = found.channels;
                row.available = found.available;
            } else {
                let id =
                    next_row(&mut next_row_id).ok_or("plugin port row identities exhausted")?;
                inputs.push(InputBus { id, ..found });
            }
        }
        if inputs.len() > previous {
            inputs.sort_unstable_by_key(|row| row.bus);
        }
        let mut outputs = self.outputs.clone();
        if let Some(bus) = initial_output {
            let id = next_row(&mut next_row_id).ok_or("plugin port row identities exhausted")?;
            outputs.push(OutputPort { id, bus });
        }
        Ok(Self {
            audio_in: inputs,
            audio_out: discovered.audio_out,
            accepts_notes: discovered.accepts_notes,
            note_inputs,
            note_candidates: discovered.note_candidates,
            first_note_unsupported: discovered.first_note_unsupported,
            params: self.params.clone(),
            latency: discovered.latency,
            outputs,
            next_row_id,
        })
    }
}

fn native_width(bus: &plugin_host::BusInfo) -> u16 {
    bus.channels.min(crate::MAX_CHANNELS as u16)
}

fn out_name(bus: u16) -> String {
    if bus == 0 {
        "out".to_string()
    } else {
        format!("out {}", u32::from(bus) + 1)
    }
}

fn check_native_prefix(
    node: crate::NodeId,
    buses: &[u16],
    direction: &str,
) -> Result<(), CompileError> {
    if buses
        .iter()
        .any(|&width| usize::from(width) > crate::MAX_CHANNELS)
    {
        return Err(CompileError::InvalidGraph {
            reason: format!("plugin node {node} has an unsupported {direction} bus width"),
        });
    }
    // AudioConfig rejects zero-width auxiliary buses, so this prefix cannot retain its ordinals.
    if let Some(index) = buses
        .iter()
        .enumerate()
        .skip(1)
        .find_map(|(index, &width)| (width == 0).then_some(index))
    {
        return Err(CompileError::InvalidGraph {
            reason: format!(
                "plugin node {node} cannot route beyond zero-width auxiliary {direction} bus {index}"
            ),
        });
    }
    Ok(())
}

impl Plugin {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0xf31e059124bc40d2bbc50c63775ea042);
}

impl Node for Plugin {
    fn is_sink(&self) -> bool {
        self.ports.shown_rows().next().is_none()
    }

    fn title(&self) -> String {
        "Plugin".into()
    }

    /// Optional note sockets follow the parameter rows so selecting another
    /// event bus leaves every existing parameter at the same input index.
    fn input_ports(&self) -> Vec<Port> {
        let mut out = Vec::new();
        for row in self
            .ports
            .audio_in
            .iter()
            .filter(|row| row.available && row.channels > 0)
        {
            let channels = row.channels;
            let name = match row.bus {
                0 => "in".to_string(),
                1 => "sidechain".to_string(),
                bus => format!("aux {bus}"),
            };
            let port = Port::new(PortKey::row(row.id, 0), name, PortType::Audio { channels });
            out.push(if row.bus == 0 { port } else { port.aux() });
        }
        if self.ports.accepts_notes {
            let label = if self.ports.first_note_unsupported {
                "notes (unsupported)"
            } else {
                "notes"
            };
            out.push(Port::new(PortKey::Fixed(0), label, PortType::Note));
        }
        for param in &self.ports.params {
            let port = Port::param(param.key(), param.name.clone());
            #[cfg(feature = "ui")]
            let port = port.removable(true);
            out.push(port);
        }
        for row in self.ports.shown_note_inputs() {
            let port = Port::new(
                PortKey::row(row.id, 2),
                format!("notes {}", u32::from(row.bus) + 1),
                PortType::Note,
            );
            #[cfg(feature = "ui")]
            let port = port.removable(true);
            out.push(port);
        }
        out
    }

    fn output_ports(&self) -> Vec<Port> {
        #[cfg(feature = "ui")]
        let many = self.ports.shown_rows().nth(1).is_some();
        self.ports
            .shown_rows()
            .map(|row| {
                let bus = row.bus;
                let channels = self.ports.audio_out[usize::from(bus)];
                let port = Port::new(
                    PortKey::row(row.id, 0),
                    out_name(bus),
                    PortType::Audio { channels },
                );
                // The last one stays, its button greyed: a plugin with no way
                // out of it is a node that cannot be wired to anything, and
                // the socket is how the others are got back.
                #[cfg(feature = "ui")]
                let port = port.removable(many);
                port
            })
            .collect()
    }

    // The param half of a plugin node is only its parameter sockets; the audio
    // pass walks the same order again and emits the rest.
    fn compile(&self, cx: &mut ParamCx) -> Result<(), CompileError> {
        // A plugin node's parameter sockets sit after its audio inputs and its
        // notes port. Only the ones with something wired to them cost anything.
        let first = self.ports.first_param_input();
        for (index, param) in self.ports.params.iter().enumerate() {
            let Some(reg) = cx.input((first + index) as u8) else {
                continue;
            };
            cx.drive_param(
                ParamTarget {
                    instance: cx.instance(),
                    param: param.id,
                },
                reg,
            )?;
        }
        Ok(())
    }

    fn compile_audio(&self, cx: &mut AudioCx) -> Result<(), CompileError> {
        let out_width = cx.out_width();
        if out_width == 0 {
            // A plugin with no output bus cannot be routed through. It is
            // still legal to place — an analyser is one — but there is nothing
            // downstream of it to compile.
            return Ok(());
        }

        // Which input buses the graph actually feeds. A sidechain nobody wired
        // is left off entirely rather than activated and fed silence: a
        // compressor with an active, silent sidechain ducks to nothing.
        let input_rows: Vec<_> = self
            .ports
            .audio_in
            .iter()
            .filter(|row| row.available && row.channels > 0)
            .collect();
        let wired = input_rows
            .iter()
            .enumerate()
            .filter(|(socket, _)| cx.source(*socket).is_some())
            .map(|(_, row)| usize::from(row.bus) + 1)
            .max()
            .unwrap_or(0)
            .max(usize::from(input_rows.iter().any(|row| row.bus == 0)));
        if wired > 1 + MAX_AUX_BUSES {
            return Err(CompileError::TooLarge {
                what: "aux input buses on one plugin",
                limit: 1 + MAX_AUX_BUSES,
            });
        }
        let mut buses = vec![0; wired];
        for row in &input_rows {
            if let Some(width) = buses.get_mut(usize::from(row.bus)) {
                *width = row.channels;
            }
        }
        check_native_prefix(cx.node(), &buses, "input")?;

        // One buffer per bus, at the width the plugin wants. An unwired bus
        // before a wired one still needs something to read.
        let mut in_latency = 0u32;
        let mut parts: Vec<(Buf, u16)> = Vec::with_capacity(buses.len());
        for (index, &width) in buses.iter().enumerate() {
            if width == 0 {
                continue;
            }
            let source = input_rows
                .iter()
                .position(|row| usize::from(row.bus) == index)
                .and_then(|socket| cx.source(socket));
            match source {
                Some((buf, late)) => {
                    in_latency = in_latency.max(late);
                    parts.push((buf, width));
                }
                None => {
                    let silent = cx.alloc(width, 1)?;
                    cx.emit(AudioOp::Silence { out: silent });
                    parts.push((silent, width));
                }
            }
        }

        // One bus at the right width already is the plugin's input region;
        // anything else has to be assembled. Skipping the copy in the common
        // case matters — most plugins are one stereo bus.
        let total: u16 = buses.iter().sum();
        let input = match parts.as_slice() {
            [] => {
                // An instrument. It is still handed a buffer, because the
                // caller's slice has to point somewhere.
                let silent = cx.alloc(out_width, 1)?;
                cx.emit(AudioOp::Silence { out: silent });
                silent
            }
            [(buf, width)] if cx.width_of(*buf) == *width => *buf,
            _ => {
                let avoid: Vec<Buf> = parts.iter().map(|&(b, _)| b).collect();
                let out = cx.alloc_avoiding(total, 1, &avoid)?;
                cx.emit(AudioOp::Gather {
                    out,
                    buses: parts.clone(),
                });
                out
            }
        };
        for (buf, _) in &parts {
            cx.consume(*buf);
        }
        if !parts.iter().any(|&(b, _)| b == input) {
            cx.consume(input);
        }

        // The same question on the way out: a plugin's extra output buses are
        // handed over only as far as the graph reads them, so a synth's second
        // scene costs nothing in a patch that ignores it. Which bus a socket
        // carries is the user's pick, so how far is the highest bus anything
        // reads — not how many sockets there are.
        let shown = self.ports.shown_outputs();
        if cx.outputs_read() > shown.len() {
            // A socket the node does not have. `connect` cannot make this
            // link, so the patch was hand-edited or written by a later
            // version.
            return Err(CompileError::TypeMismatch {
                node: cx.node(),
                port: (cx.outputs_read() - 1) as u8,
            });
        }
        let first_output = self
            .ports
            .audio_out
            .iter()
            .position(|&width| width > 0)
            .expect("a visible output has a native bus");
        let out_wired = shown
            .iter()
            .enumerate()
            .filter(|&(port, _)| cx.readers_of(port as u8) > 0)
            .map(|(_, &bus)| usize::from(bus) + 1)
            .max()
            .unwrap_or(0)
            .max(first_output + 1);
        if out_wired > 1 + MAX_AUX_BUSES {
            return Err(CompileError::TooLarge {
                what: "output buses read from one plugin",
                limit: 1 + MAX_AUX_BUSES,
            });
        }
        // An always-on plugin needs storage even when none of its outputs are read.
        let out_buses: Vec<u16> = self.ports.audio_out[..out_wired].to_vec();
        check_native_prefix(cx.node(), &out_buses, "output")?;
        let out_total: u16 = out_buses.iter().sum();

        // One bus is the overwhelmingly common case and costs nothing extra:
        // the plugin writes straight into the buffer the next node reads. Only a
        // patch that reads a second bus pays for the split.
        let single = out_buses.len() == 1;
        let readers = cx.readers();
        let output = cx.alloc_avoiding(out_total, if single { readers } else { 1 }, &[input])?;
        // Keep exposed inputs active so their last releases can reach the
        // same processor after the user pulls a wire.
        let mut note_inputs = Vec::new();
        let mut notes = Vec::new();
        for (socket, port) in self.ports.note_sockets() {
            note_inputs.push(port);
            if let Some(buf) = cx.note_source_of(socket) {
                notes.push((port, buf));
            }
        }
        note_inputs.sort_unstable();
        notes.sort_unstable_by_key(|&(port, _)| port);
        cx.emit(AudioOp::Plugin {
            instance: cx.instance(),
            input,
            input_buses: buses.clone(),
            output,
            output_buses: out_buses.clone(),
            notes,
        });
        cx.declare_instance(InstanceIo {
            instance: cx.instance(),
            note_inputs,
            input_channels: buses.first().copied().unwrap_or(0),
            aux_inputs: buses.get(1..).unwrap_or(&[]).to_vec(),
            output_channels: out_buses[0],
            aux_outputs: out_buses.get(1..).unwrap_or(&[]).to_vec(),
        });

        let latency = in_latency.checked_add(self.ports.latency).ok_or_else(|| {
            CompileError::InvalidGraph {
                reason: format!(
                    "plugin node {} exceeds the representable path latency",
                    cx.node()
                ),
            }
        })?;
        if single {
            // Only bus 0 exists, so any socket that reads carries it, and the
            // combo never offers two sockets the same bus.
            let port = shown.iter().position(|&bus| bus == 0).unwrap_or(0);
            cx.produce(port as u8, output, latency);
            return Ok(());
        }
        // Where each bus starts in the plugin's output region.
        let mut offset = Vec::with_capacity(out_buses.len());
        let mut channel = 0u16;
        for &width in &out_buses {
            offset.push(channel);
            channel += width;
        }
        for (port, &bus) in shown.iter().enumerate() {
            let readers = cx.readers_of(port as u8);
            // A bus nobody reads still occupies its channels in the plugin's
            // output region; it just never gets copied out of it.
            if readers == 0 || usize::from(bus) >= out_buses.len() {
                continue;
            }
            let width = out_buses[usize::from(bus)];
            let buf = cx.alloc_avoiding(width, readers, &[input, output])?;
            cx.emit(AudioOp::Split {
                from: output,
                out: buf,
                channel: offset[usize::from(bus)],
                width,
            });
            cx.produce(port as u8, buf, latency);
        }
        cx.consume(output);
        Ok(())
    }

    /// A missing runtime occupant still has the name retained by its document.
    #[cfg(feature = "ui")]
    fn ui_title(&self, cx: &NodeUi<'_>) -> String {
        cx.instance
            .and_then(|instance| cx.instances.get(instance.index as usize))
            .filter(|view| !view.name.is_empty())
            .map(|view| view.name.clone())
            .or_else(|| cx.plugin_name.map(str::to_owned))
            .unwrap_or_else(|| self.title())
    }

    /// The sub-plugin's own window, opened from the title bar, and learning a
    /// parameter socket from it.
    ///
    /// Opening a window is a request rather than the thing itself: it may not
    /// happen inside a draw callback. Learning is done here: armed, the node
    /// watches its instance's [`NodeUi::touched`], and the first parameter
    /// moved after that gets a socket — unless it has one already — and ends
    /// the learning. One parameter per arming, so a knob brushed on the way to
    /// another does not leave a socket behind.
    #[cfg(feature = "ui")]
    fn title_controls(&mut self, ui: &mut egui::Ui, cx: &mut NodeUi<'_>) -> bool {
        let Some(instance) = cx.instance else {
            return false;
        };
        let Some(view) = cx.instances.get(instance.index as usize) else {
            return false;
        };
        if !view.loaded {
            return false;
        }
        // One button either way, and it stays in one place: a control that
        // moves between "GUI" and "close GUI" is a control the hand has to find
        // again every time it is used.
        let hint = if view.editor_open {
            "close the plugin's window"
        } else {
            "open the plugin's window"
        };
        // Framed whether the window is open or not. A `selectable_label` that
        // is not selected draws as bare text, and bare text in a title bar does
        // not read as something to press.
        if ui
            .add(
                egui::Button::new("GUI")
                    .small()
                    .selected(view.editor_open)
                    .frame(true)
                    .frame_when_inactive(true),
            )
            .on_hover_text(hint)
            .clicked()
        {
            cx.act(if view.editor_open {
                NodeAction::CloseSubEditor(cx.node)
            } else {
                NodeAction::OpenSubEditor(cx.node)
            });
        }

        let armed = cx.learning.and_then(|(node, generation, since)| {
            (node == cx.node && generation == instance.generation).then_some(since)
        });
        let mut changed = false;
        if let Some(since) = armed
            && let Some(touch) = cx.touched.get(instance.index as usize)
            && touch.generation == instance.generation
            && touch.edit != 0
            && touch.edit != since
        {
            if self.ports.can_add_input()
                && !self
                    .ports
                    .params
                    .iter()
                    .any(|port| port.targets(touch.param))
            {
                let name = view
                    .params
                    .iter()
                    .find(|(id, _)| *id == touch.param)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_default();
                changed = self.ports.add_param(touch.param, name);
            }
            cx.act(NodeAction::StopLearning);
        }
        if ui
            .add_enabled(
                armed.is_some() || self.ports.can_add_input(),
                egui::Button::new("Learn")
                    .small()
                    .selected(armed.is_some())
                    .frame(true)
                    .frame_when_inactive(true),
            )
            .on_hover_text(if armed.is_some() {
                "move a control in the plugin's window to give it a socket; click to cancel"
            } else {
                "give a socket to the next control moved in the plugin's window"
            })
            .clicked()
        {
            cx.act(if armed.is_some() {
                NodeAction::StopLearning
            } else {
                NodeAction::Learn(cx.node)
            });
        }
        changed
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, cx: &mut NodeUi<'_>) -> bool {
        let loaded = cx
            .instance
            .and_then(|instance| cx.instances.get(instance.index as usize))
            .is_some_and(|v| v.loaded);
        if !loaded {
            ui.colored_label(CAUTION, "not loaded").on_hover_text(
                "the plugin could not be found, or is still loading. Its links and \
                 parameter sockets are preserved.",
            );
            return false;
        }
        self.ports.add_note_control(ui)
    }

    /// Which parameter a parameter socket drives.
    ///
    /// Not wrapped in `fallback`: this is not a value the socket overrides, it is
    /// *where the socket goes*, and a wired socket is exactly when the user is
    /// most likely to want to re-point it.
    #[cfg(feature = "ui")]
    fn input_control(
        &mut self,
        ui: &mut egui::Ui,
        port: u8,
        _connected: bool,
        cx: &mut NodeUi<'_>,
    ) -> bool {
        let first = self.ports.first_param_input();
        let Some(index) = (port as usize).checked_sub(first) else {
            return false;
        };
        let Some(param) = self.ports.params.get_mut(index) else {
            return false;
        };
        let available = cx
            .instance
            .and_then(|instance| cx.instances.get(instance.index as usize))
            .map(|view| view.params.as_slice())
            .unwrap_or_default();
        let mut changed = false;
        let name = if param.name.is_empty() {
            format!("#{}", param.id)
        } else {
            param.name.clone()
        };
        let label = if !available.iter().any(|(id, _)| param.targets(*id)) {
            format!("Unassigned: {name}")
        } else {
            name
        };
        // The width the row has left, not a number of pixels: an absolute width
        // does not move when the canvas is zoomed, so the dropdown was the one
        // thing on a zoomed-out node still drawn at full size.
        egui::ComboBox::from_id_salt(("param", param.row_id))
            .selected_text(shorten(&label))
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for (id, name) in available {
                    let selected = param.targets(*id);
                    if ui.selectable_label(selected, name).clicked() && !selected {
                        param.assign(*id, name);
                        changed = true;
                    }
                }
                if available.is_empty() {
                    ui.weak("load a plugin to choose");
                }
            });
        changed
    }

    /// Which output bus this socket carries.
    ///
    /// Drawn only when there is a choice to make. A plugin with one output bus is
    /// the ordinary case and its node looks exactly as it always did: one socket
    /// called "out", nothing on the row, and no button to add a second.
    #[cfg(feature = "ui")]
    fn output_control(&mut self, ui: &mut egui::Ui, port: u8, _cx: &mut NodeUi<'_>) -> bool {
        if self.ports.audio_out.len() < 2 {
            return false;
        }
        let Some(row) = self.ports.shown_rows().nth(usize::from(port)) else {
            return false;
        };
        let (id, bus) = (row.id, row.bus);
        let mut picked = None;
        // A bus already on another socket is not offered: two sockets on one
        // bus would be the same signal twice, and the compiler splits each bus
        // to one buffer.
        egui::ComboBox::from_id_salt(("out-bus", id))
            .selected_text(out_name(bus))
            .width(ui.available_width().min(72.0))
            .show_ui(ui, |ui| {
                for candidate in self.ports.available_outputs() {
                    if candidate != bus && self.ports.output_selected(candidate) {
                        continue;
                    }
                    if ui
                        .selectable_label(candidate == bus, out_name(candidate))
                        .clicked()
                        && candidate != bus
                    {
                        picked = Some(candidate);
                    }
                }
            });
        let Some(candidate) = picked else {
            return false;
        };
        self.ports
            .outputs
            .iter_mut()
            .find(|row| row.id == id)
            .unwrap()
            .bus = candidate;
        true
    }

    /// One socket per bus is a wall of sockets on a plugin that has a dozen, so
    /// they are added the way parameter sockets are.
    #[cfg(feature = "ui")]
    fn add_output_label(&self) -> Option<&'static str> {
        (self.ports.can_add_output_row()
            && self.ports.shown_rows().count()
                < self
                    .ports
                    .audio_out
                    .iter()
                    .filter(|&&width| width > 0)
                    .count())
        .then_some("a socket for another output bus")
    }

    fn add_output(&mut self) {
        if !self.ports.can_add_output_row() {
            return;
        }
        // The lowest bus not already on a socket, so adding twice gives two
        // different buses rather than two of the same.
        let Some(next) = self
            .ports
            .available_outputs()
            .find(|&bus| !self.ports.output_selected(bus))
        else {
            return;
        };
        self.ports.show_output(next);
    }

    fn remove_output(&mut self, port: u8) -> u8 {
        if self.ports.shown_rows().nth(1).is_none() {
            return 0;
        }
        let Some(row) = self.ports.shown_rows().nth(usize::from(port)) else {
            return 0;
        };
        let id = row.id;
        self.ports.outputs.retain(|row| row.id != id);
        1
    }

    /// Tooltip label for adding an additional parameter input socket.
    ///
    /// A plugin node does not get a socket per parameter because some plugins
    /// have thousands of them, so they are added one at a time and each one
    /// picks what it drives from a dropdown.
    #[cfg(feature = "ui")]
    fn add_input_label(&self) -> Option<&'static str> {
        self.ports
            .can_add_input()
            .then_some("a socket for another parameter")
    }

    fn add_input(&mut self) {
        // Named for nothing in particular: the dropdown on its row is where it
        // is pointed at something, and it says "#0" until it has been.
        self.ports.add_param(0, String::new());
    }

    fn remove_input(&mut self, port: u8) -> u8 {
        let first = self.ports.first_param_input();
        let Some(index) = (port as usize).checked_sub(first) else {
            return 0;
        };
        if index < self.ports.params.len() {
            self.ports.params.remove(index);
        } else {
            let extra = index - self.ports.params.len();
            let Some(row) = self.ports.shown_note_inputs().nth(extra) else {
                return 0;
            };
            let id = row.id;
            self.ports.note_inputs.retain(|row| row.id != id);
        }
        1
    }
}

#[cfg(feature = "ui")]
impl PluginPorts {
    fn add_note_control(&mut self, ui: &mut egui::Ui) -> bool {
        if !self.can_add_input() || self.unselected_notes().next().is_none() {
            return false;
        }
        let mut picked = None;
        egui::ComboBox::from_id_salt("add-note-input")
            .selected_text("+ notes")
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for (bus, _) in self.unselected_notes() {
                    if ui
                        .selectable_label(false, format!("notes {}", bus + 1))
                        .clicked()
                    {
                        picked = Some(bus);
                    }
                }
            });
        picked.is_some_and(|bus| self.show_note_input(bus))
    }
}

#[cfg(feature = "ui")]
impl Plugin {
    /// The plugin list supplies the identity and file needed to create this node.
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, Plugin)> {
        Vec::new()
    }
}

#[cfg(all(test, feature = "ui"))]
mod tests {
    use super::*;

    /// The extra input picker occupies space only when at least one more bus can be exposed.
    #[test]
    fn note_picker_needs_an_available_choice() {
        let check = |ports: &mut PluginPorts, visible| {
            egui::__run_test_ui(|ui| {
                let before = ui.next_widget_position();
                assert!(!ports.add_note_control(ui));
                assert_eq!(ui.next_widget_position() != before, visible);
            });
        };
        let mut ports = PluginPorts::new(&[], &[2], true, 0).unwrap();
        check(&mut ports, false);
        ports.note_candidates.push((2, None));
        check(&mut ports, true);
        assert!(ports.show_note_input(2));
        check(&mut ports, false);
        let mut node = Plugin { ports };
        let inputs = node.input_ports();
        assert_eq!(inputs[0].remove, crate::Remove::None);
        assert_eq!(inputs[1].remove, crate::Remove::Offered);
        assert_eq!(node.remove_input(1), 1);
        check(&mut node.ports, true);
    }
}
