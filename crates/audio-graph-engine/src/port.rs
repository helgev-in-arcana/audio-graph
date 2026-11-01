//! Node port definitions and types.
//!
//! Defines the data types that sockets can carry and the metadata associated
//! with input and output ports on nodes.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RowId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PortKey {
    Fixed(u16),
    Row { id: RowId, role: u16 },
}

impl PortKey {
    pub const fn row(id: RowId, role: u16) -> Self {
        Self::Row { id, role }
    }
}

pub(crate) fn next_row(next: &mut u32) -> Option<RowId> {
    let following = next.checked_add(1)?;
    let id = RowId(*next);
    *next = following;
    Some(id)
}

/// The data type carried across a connection between ports.
///
/// Connections are only valid between ports of matching types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PortType {
    /// A scalar parameter value, evaluated once a parameter row.
    #[serde(rename = "Param")]
    Param,
    /// Audio, `channels` wide.
    #[serde(rename = "Audio")]
    Audio {
        #[serde(rename = "channels")]
        channels: u16,
    },
    /// Note events.
    #[serde(rename = "Note")]
    Note,
}

impl PortType {
    pub const STEREO: PortType = PortType::Audio { channels: 2 };

    pub fn label(self) -> String {
        match self {
            PortType::Param => "param".into(),
            PortType::Audio { channels: 1 } => "mono".into(),
            PortType::Audio { channels: 2 } => "stereo".into(),
            PortType::Audio { channels } => format!("{channels} ch"),
            PortType::Note => "notes".into(),
        }
    }
}

/// What the button that takes a socket away is doing on that socket's row.
///
/// Three states rather than two, because a group at its floor still has rows:
/// the button stays on them, greyed. It is drawn there rather than left out
/// because a row is laid out from the socket inwards, so a button that comes
/// and goes takes its width from everything beside it — and it would come and
/// go exactly while the user is adding and removing sockets, which is when
/// they are clicking along those rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remove {
    /// No button: this socket is not one of a group the user grows.
    None,
    /// A button that works.
    Offered,
    /// A button that does not, because the group has none to spare.
    Held,
}

/// One socket on a node.
#[derive(Debug, Clone, PartialEq)]
pub struct Port {
    pub key: PortKey,
    pub name: Cow<'static, str>,
    pub ty: PortType,
    /// Whether this is an auxiliary input (e.g. sidechain) rather than the main signal path.
    ///
    /// Used by the UI to visually distinguish auxiliary inputs from main signal inputs.
    pub aux: bool,
    /// What the button that takes this socket away is doing on its row — a
    /// mix's inputs and a plugin's parameter sockets are the groups that have
    /// one. For how many sockets actually go, see
    /// [`NodeKind::remove_input`][crate::NodeKind::remove_input].
    pub remove: Remove,
}

impl Port {
    pub(crate) fn new(key: PortKey, name: impl Into<Cow<'static, str>>, ty: PortType) -> Port {
        Port {
            key,
            name: name.into(),
            ty,
            aux: false,
            remove: Remove::None,
        }
    }

    pub(crate) fn param(key: PortKey, name: impl Into<Cow<'static, str>>) -> Port {
        Port::new(key, name, PortType::Param)
    }

    pub(crate) fn aux(self) -> Port {
        Port { aux: true, ..self }
    }

    /// Mark this port as the first socket of a group the user grows and
    /// shrinks. `offered` says whether the button may be clicked now — a
    /// group down to what it has to keep holds its button rather than
    /// dropping it, see [`Remove::Held`].
    #[cfg(feature = "ui")]
    pub(crate) fn removable(self, offered: bool) -> Port {
        Port {
            remove: if offered {
                Remove::Offered
            } else {
                Remove::Held
            },
            ..self
        }
    }
}
