//! The VST3 module entry contract and bundle layout.
//!
//! A `.vst3` is a standalone shared library or a bundle directory
//! (`Name.vst3/Contents/<arch>/Name.<ext>`). Opening the library is
//! `plugin_module`'s; what is VST3 about it — the entry and exit points — is
//! here.

use std::path::{Path, PathBuf};

use plugin_host_api::HostError;

#[cfg(target_os = "windows")]
const ENTRY_POINTS: (&str, &str) = ("InitDll", "ExitDll");
#[cfg(target_os = "macos")]
const ENTRY_POINTS: (&str, &str) = ("bundleEntry", "bundleExit");
#[cfg(all(unix, not(target_os = "macos")))]
const ENTRY_POINTS: (&str, &str) = ("ModuleEntry", "ModuleExit");

/// An opened shared library, plus the VST3 entry/exit contract.
///
/// The exit function must run *after* every COM pointer into the module has
/// been released, so this type is only ever dropped by `Module`, which owns
/// the factory and declares it first.
pub struct Library {
    library: plugin_module::Library,
    /// Set once the entry point has succeeded, so we never call exit without a
    /// matching entry.
    entered: bool,
}

impl Library {
    pub fn open_binary(binary: &Path) -> Result<Library, HostError> {
        let library = plugin_module::Library::open(binary)?;
        let (name, _) = ENTRY_POINTS;
        let entered = if let Some(sym) = library.symbol(name) {
            let ok = unsafe {
                #[cfg(target_os = "windows")]
                {
                    let f: extern "system" fn() -> bool = std::mem::transmute(sym);
                    f()
                }
                #[cfg(unix)]
                {
                    // The dlopen loader does not supply a platform bundle handle.
                    let f: extern "C" fn(*mut std::ffi::c_void) -> bool = std::mem::transmute(sym);
                    f(std::ptr::null_mut())
                }
            };
            if !ok {
                return Err(HostError::ModuleLoad(format!(
                    "{name} returned false for {}",
                    binary.display()
                )));
            }
            true
        } else {
            false
        };
        Ok(Library { library, entered })
    }

    /// Look up an exported symbol. Returns `None` if it is absent, which is a
    /// normal outcome — the entry points are all optional in practice.
    pub(crate) fn lookup(&self, name: &str) -> Option<*mut std::ffi::c_void> {
        self.library.symbol(name)
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        let (_, exit) = ENTRY_POINTS;
        if self.entered
            && let Some(sym) = self.lookup(exit)
        {
            unsafe {
                let f: extern "system" fn() -> bool = std::mem::transmute(sym);
                f();
            }
        }
    }
}

const fn platform_dir() -> (&'static str, &'static str) {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        ("x86_64-win", "vst3")
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        ("arm64-win", "vst3")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86"))]
    {
        ("x86-win", "vst3")
    }
    #[cfg(target_os = "macos")]
    {
        ("MacOS", "")
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        ("x86_64-linux", "so")
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        ("aarch64-linux", "so")
    }
}

/// Map a `.vst3` path to the shared library that actually has to be loaded.
pub(crate) fn resolve_binary(path: &Path) -> Result<PathBuf, HostError> {
    let (dir, ext) = platform_dir();
    plugin_module::bundle_binary(path, dir, ext)
}

/// Where a `moduleinfo.json` would live for this path, if the plugin ships one.
pub fn moduleinfo_path(path: &Path) -> Option<PathBuf> {
    if !path.is_dir() {
        return None;
    }
    let p = path.join("Contents").join("moduleinfo.json");
    p.is_file().then_some(p)
}
