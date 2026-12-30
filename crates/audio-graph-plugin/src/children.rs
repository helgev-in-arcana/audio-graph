use crate::state::{PluginRecord, base64_decode};
use audio_graph_engine::{NodeId, PluginPorts};
use plugin_host::{MetadataUpdate, SubPluginMain};
use std::collections::BTreeMap;
use std::path::Path;
use subhost_adapter::{InstanceId, Replacement, SubHost};

#[derive(Clone, Default)]
pub(crate) struct Children {
    instances: BTreeMap<NodeId, InstanceId>,
}

impl Children {
    pub fn insert(&mut self, node: NodeId, source: InstanceId) {
        self.instances.insert(node, source);
    }
    pub fn list(&self) -> Vec<(NodeId, InstanceId)> {
        self.instances
            .iter()
            .map(|(&node, &source)| (node, source))
            .collect()
    }
    pub fn source(&self, node: NodeId) -> Option<InstanceId> {
        self.instances.get(&node).copied()
    }
    pub fn free_index(&self, host: &SubHost) -> Option<usize> {
        (0..host.config().max_instances).find(|&i| !host.is_loaded(i))
    }
    pub fn remove(&mut self, node: NodeId, host: &mut SubHost) {
        if let Some(source) = self.instances.remove(&node) {
            host.unload(source.index as usize);
        }
    }
    pub fn clear(&mut self, host: &mut SubHost) {
        self.instances.clear();
        host.unload_all();
    }
    pub fn finish_replacement(
        &mut self,
        host: &mut SubHost,
        replacement: Replacement,
        accepted: Result<NodeId, String>,
    ) -> Result<NodeId, String> {
        match accepted {
            Ok(node) => {
                self.insert(node, replacement.installed());
                Ok(node)
            }
            Err(error) => {
                replacement
                    .rollback(host)
                    .map_err(|_| format!("{error}; the native slot changed before rollback"))?;
                Err(error)
            }
        }
    }
    pub fn prepare_ports(plugin: &mut dyn SubPluginMain) -> Result<PluginPorts, String> {
        let (layout, latency) = Self::prepare_layout(plugin)?;
        PluginPorts::from_layout(&layout, latency)
    }

    pub fn prepare_layout(
        plugin: &mut dyn SubPluginMain,
    ) -> Result<(plugin_host::IoLayout, u32), String> {
        let refresh = |plugin: &mut dyn SubPluginMain| {
            if plugin
                .refresh_metadata()
                .map_err(|error| error.to_string())?
                == MetadataUpdate::NeedsDeactivation
            {
                return Err("metadata still requires deactivation".to_string());
            }
            Ok(())
        };
        refresh(plugin)?;
        let mut layout = plugin.io_layout();
        let input = layout.main_input_channels();
        let output = layout.outputs.first().map_or(0, |bus| bus.channels);
        if input == 1 || output == 1 {
            let _ = plugin.request_main_bus_channels(
                if input == 1 { 2 } else { input },
                if output == 1 { 2 } else { output },
            );
            refresh(plugin)?;
            layout = plugin.io_layout();
        }
        Ok((layout, plugin.latency_samples()))
    }
    pub fn restore(
        record: &PluginRecord,
        known: &[plugin_scan::catalogue::Module],
        mut load: impl FnMut(&Path, &str, Option<&[u8]>) -> Result<(), String>,
    ) -> Result<(), String> {
        let reference = record.reference.native();
        let paths = plugin_scan::reference_candidates(&reference, known);
        let state = record
            .state
            .as_deref()
            .map(|state| base64_decode(state).ok_or("invalid saved state encoding"))
            .transpose()?;
        let mut error = "plugin could not be found".to_string();
        for path in paths {
            if plugin_host::Format::from_path(&path) != Some(reference.format) {
                continue;
            }
            match load(&path, &reference.id, state.as_deref()) {
                Ok(()) => return Ok(()),
                Err(problem) => error = problem,
            }
        }
        Err(error)
    }
}
