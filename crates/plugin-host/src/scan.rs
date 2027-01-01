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

/// A snapshot of one open factory. Classes can change across loads.
/// Instances retain their own reference to the native module.
pub struct Module {
    pub(crate) factory: Factory,
    path: PathBuf,
    classes: Vec<ClassInfo>,
}

pub(crate) enum Factory {
    Vst3(vst3_host::Module),
    Clap(clap_host::Module),
}

impl Module {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_as(Format::require_from_path(path)?, path)
    }

    pub fn open_as(format: Format, path: &Path) -> Result<Self> {
        let (factory, classes) = match format {
            Format::Vst3 => {
                let module = vst3_host::Module::open(path)?;
                let classes = module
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
                    .collect();
                (Factory::Vst3(module), classes)
            }
            Format::Clap => {
                let module = clap_host::Module::open(path)?;
                let classes = module
                    .descriptors()
                    .iter()
                    .map(|c| ClassInfo {
                        is_instrument: c.is_instrument(),
                        category: c.features.join("|"),
                        identity: PluginIdentity {
                            format,
                            plugin_id: c.id.clone(),
                        },
                        name: c.name.clone(),
                        vendor: c.vendor.clone(),
                        version: c.version.clone(),
                        path: path.to_path_buf(),
                    })
                    .collect();
                (Factory::Clap(module), classes)
            }
        };
        Ok(Self {
            factory,
            classes,
            path: path.to_path_buf(),
        })
    }

    pub fn classes(&self) -> &[ClassInfo] {
        &self.classes
    }

    /// The path supplied to this handle. Two spellings may share the same native factory.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Inspect a module without retaining the factory for creation.
pub fn scan_module(path: &Path) -> Result<Vec<ClassInfo>> {
    Ok(Module::open(path)?.classes)
}

pub fn scan_module_as(format: Format, path: &Path) -> Result<Vec<ClassInfo>> {
    Ok(Module::open_as(format, path)?.classes)
}
