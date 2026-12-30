//! Module inspection: what classes one module exports.
//!
//! Everything here is format-agnostic on the outside: one [`ClassInfo`]. The differences the two backends
//! have — a VST3 module exports several classes of which only some are
//! instantiable, a CLAP module exports plugins and nothing else — are resolved
//! on this side of the boundary rather than by the caller.

use std::path::{Path, PathBuf};

use plugin_host_api::Result;

use crate::format::Format;

/// A class can move between modules without changing identity. The two
/// formats have separate ID namespaces.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginIdentity {
    pub format: Format,
    pub plugin_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassInfo {
    pub identity: PluginIdentity,
    pub name: String,
    pub vendor: String,
    pub version: String,
    /// The format's own classification, joined with `|`: VST3 subcategories,
    /// or CLAP feature tags. For display and filtering only.
    pub category: String,
    pub is_instrument: bool,
    /// The module it was found in.
    pub path: PathBuf,
}

/// Inspects `path` to list exported plugin classes and unloads the module.
///
/// The format is taken from the extension; a path that is neither is an error
/// rather than a guess.
pub fn scan_module(path: &Path) -> Result<Vec<ClassInfo>> {
    let format = Format::require_from_path(path)?;
    scan_module_as(format, path)
}

/// As [`scan_module`], for a caller that already knows the format.
pub fn scan_module_as(format: Format, path: &Path) -> Result<Vec<ClassInfo>> {
    match format {
        Format::Vst3 => {
            let module = vst3_host::Module::open(path)?;
            Ok(module
                .audio_modules()?
                .into_iter()
                .map(|c| ClassInfo {
                    identity: PluginIdentity {
                        format,
                        plugin_id: c.cid.to_hex(),
                    },
                    is_instrument: c.is_instrument(),
                    name: c.name,
                    vendor: c.vendor,
                    version: c.version,
                    category: c.subcategories,
                    path: path.to_path_buf(),
                })
                .collect())
        }
        Format::Clap => {
            let module = clap_host::Module::open(path)?;
            Ok(module
                .classes()?
                .into_iter()
                .map(|c| ClassInfo {
                    is_instrument: c.is_instrument(),
                    category: c.features.join("|"),
                    identity: PluginIdentity {
                        format,
                        plugin_id: c.id,
                    },
                    name: c.name,
                    vendor: c.vendor,
                    version: c.version,
                    path: path.to_path_buf(),
                })
                .collect())
        }
    }
}
