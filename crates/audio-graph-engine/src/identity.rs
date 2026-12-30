//! Owned identities shared by the editable graph and compiled program.

use serde::{Deserialize, Serialize};

/// Recompiling matches delay rings, oscillators and latches to their node by this ID.
pub type NodeId = u32;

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
