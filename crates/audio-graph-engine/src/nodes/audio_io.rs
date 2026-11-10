//! Audio input and output nodes for host DAW audio buses.

use serde::{Deserialize, Serialize};

use crate::compile::{AudioCx, CompileError};
use crate::ir::AudioOp;
use crate::nodes::Node;
#[cfg(feature = "ui")]
use crate::nodes::widgets::NodeUi;
use crate::port::{Port, PortKey, PortType};

/// Audio arriving from the DAW on one of the wrapper's own input buses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioIn {
    #[serde(rename = "bus")]
    pub bus: u16,
    #[serde(rename = "channels")]
    pub channels: u16,
}

/// Audio leaving for the DAW on one of the wrapper's own output buses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioOut {
    #[serde(rename = "bus")]
    pub bus: u16,
    #[serde(rename = "channels")]
    pub channels: u16,
}

/// Constructs a port for an audio bus, marking non-zero bus indices as auxiliary ports.
fn bus_port(name: &'static str, bus: u16, channels: u16) -> Port {
    let port = Port::new(PortKey::Fixed(0), name, PortType::Audio { channels });
    if bus == 0 { port } else { port.aux() }
}

// Audio nodes emit audio processing operations without allocating parameter registers.
// The audio pass walks the same topological order as the parameter pass and emits
// their half.

crate::nodes::persistence::impl_codec!(AudioIn, |node: &AudioIn| {
    super::persistence::audio_channels(node.channels)
});

impl AudioIn {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0x70a586257a694a10a3c443e42a66961f);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for AudioIn {
    fn title(&self) -> String {
        format!("Audio In {}", u32::from(self.bus) + 1)
    }

    fn input_ports(&self) -> Vec<Port> {
        Vec::new()
    }

    fn output_ports(&self) -> Vec<Port> {
        vec![bus_port("out", self.bus, self.channels)]
    }

    fn compile_audio(&self, cx: &mut AudioCx) -> Result<(), CompileError> {
        let out = cx.alloc(self.channels, cx.readers())?;
        cx.emit(AudioOp::Input { out, bus: self.bus });
        cx.produce(0, out, 0);
        Ok(())
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, _cx: &mut NodeUi<'_>) -> bool {
        bus_control(ui, &mut self.bus)
    }
}

#[cfg(feature = "ui")]
impl AudioIn {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, AudioIn)> {
        vec![(
            "Audio In",
            AudioIn {
                bus: 0,
                channels: 2,
            },
        )]
    }
}

/// The bus picker both audio nodes share.
#[cfg(feature = "ui")]
fn bus_control(ui: &mut egui::Ui, bus: &mut u16) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label("bus");
        // Display as 1-based index (1: Main, 2: Sidechain).
        let mut shown = u32::from(*bus) + 1;
        if ui
            .add(
                egui::DragValue::new(&mut shown)
                    .range(1..=2)
                    .clamp_existing_to_range(false),
            )
            .changed()
        {
            *bus = (shown - 1) as u16;
            changed = true;
        }
        ui.weak(match *bus {
            0 => "main",
            1 => "sidechain",
            _ => "aux",
        });
    });
    changed
}

crate::nodes::persistence::impl_codec!(AudioOut, |node: &AudioOut| {
    super::persistence::audio_channels(node.channels)
});

impl AudioOut {
    pub const TYPE_ID: crate::NodeTypeId =
        crate::NodeTypeId::from_u128(0x187ebac14ae54189894694493f77c92a);

    pub const DATA_VERSION: u32 = 1;
}

impl Node for AudioOut {
    fn is_sink(&self) -> bool {
        true
    }

    fn title(&self) -> String {
        format!("Audio Out {}", u32::from(self.bus) + 1)
    }

    fn input_ports(&self) -> Vec<Port> {
        vec![bus_port("in", self.bus, self.channels)]
    }

    fn output_ports(&self) -> Vec<Port> {
        Vec::new()
    }

    fn compile_audio(&self, cx: &mut AudioCx) -> Result<(), CompileError> {
        if let Some((buf, late)) = cx.source_at_socket_width(0)? {
            cx.report_latency(late);
            cx.consume(buf);
            cx.emit(AudioOp::Output {
                a: buf,
                bus: self.bus,
            });
        }
        Ok(())
    }

    #[cfg(feature = "ui")]
    fn controls(&mut self, ui: &mut egui::Ui, _cx: &mut NodeUi<'_>) -> bool {
        bus_control(ui, &mut self.bus)
    }
}

#[cfg(feature = "ui")]
impl AudioOut {
    pub(crate) fn catalogue_defaults() -> Vec<(&'static str, AudioOut)> {
        vec![(
            "Audio Out",
            AudioOut {
                bus: 0,
                channels: 2,
            },
        )]
    }
}
