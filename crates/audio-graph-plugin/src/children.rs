use crate::state::{PluginRecord, PluginReference, base64_decode};
use audio_graph_engine::{NodeId, PluginPorts};
use plugin_host::{MetadataUpdate, SubPluginMain};
use std::collections::BTreeMap;
use std::path::Path;
use subhost_adapter::{InstanceId, SubHost};

#[derive(Default)]
pub(crate) struct Children {
    instances: BTreeMap<NodeId, InstanceId>,
}

impl Children {
    pub(crate) fn list(&self) -> Vec<(NodeId, InstanceId)> {
        self.instances
            .iter()
            .map(|(&node, &source)| (node, source))
            .collect()
    }
    pub(crate) fn source(&self, node: NodeId) -> Option<InstanceId> {
        self.instances.get(&node).copied()
    }
    pub(crate) fn free_index(&self, host: &SubHost) -> Option<usize> {
        (0..host.config().max_instances).find(|&i| !host.is_loaded(i))
    }
    pub(crate) fn associate(&mut self, node: NodeId, source: InstanceId) {
        self.instances.insert(node, source);
    }
    pub(crate) fn remove(&mut self, node: NodeId, host: &mut SubHost) {
        if let Some(source) = self.instances.remove(&node) {
            host.unload(source.index as usize);
        }
    }
    pub(crate) fn clear(&mut self, host: &mut SubHost) {
        self.instances.clear();
        host.unload_all();
    }
    pub fn load_new(
        &mut self,
        host: &mut SubHost,
        path: &Path,
    ) -> Result<(InstanceId, PluginReference, PluginPorts), String> {
        let index = self.free_index(host).ok_or("no free plugin instance")?;
        Self::load_at(host, index, path, None, None)
    }
    pub fn load_at(
        host: &mut SubHost,
        index: usize,
        path: &Path,
        class_id: Option<&str>,
        state: Option<&[u8]>,
    ) -> Result<(InstanceId, PluginReference, PluginPorts), String> {
        let ports = host.load_prepared(index, path, class_id, state, Self::prepare_ports)?;
        Ok((
            host.source(index).ok_or("loaded child has no identity")?,
            PluginReference::from_native(
                host.reference(index)
                    .ok_or("loaded child has no reference")?,
            ),
            ports,
        ))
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
        &mut self,
        host: &mut SubHost,
        node: NodeId,
        record: &PluginRecord,
        known: &[plugin_scan::catalogue::Module],
    ) -> Result<PluginPorts, String> {
        let index = self.free_index(host).ok_or("no free plugin instance")?;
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
            match Self::load_at(host, index, &path, Some(&reference.id), state.as_deref()) {
                Ok((source, _, ports)) => {
                    self.associate(node, source);
                    return Ok(ports);
                }
                Err(problem) => error = problem,
            }
        }
        Err(error)
    }
}
