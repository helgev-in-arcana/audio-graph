use crate::state::{PluginRecord, PluginReference, base64_decode};
use audio_graph_engine::NodeId;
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
    pub(crate) fn load_new(
        &mut self,
        host: &mut SubHost,
        path: &Path,
    ) -> Result<(InstanceId, PluginReference), String> {
        let index = self.free_index(host).ok_or("no free plugin instance")?;
        host.load(index, path, None)?;
        Ok((
            host.source(index).ok_or("loaded child has no identity")?,
            PluginReference::from_native(
                host.reference(index)
                    .ok_or("loaded child has no reference")?,
            ),
        ))
    }
    pub(crate) fn restore(
        &mut self,
        host: &mut SubHost,
        node: NodeId,
        record: &PluginRecord,
        known: &[plugin_scan::catalogue::Module],
    ) -> Result<(), String> {
        let index = self.free_index(host).ok_or("no free plugin instance")?;
        let reference = record.reference.native();
        let paths = plugin_scan::reference_candidates(&reference, known);
        let mut error = "plugin could not be found".to_string();
        for path in paths {
            if plugin_host::Format::from_path(&path) != Some(reference.format) {
                continue;
            }
            match host.load(index, &path, Some(&reference.id)) {
                Ok(()) => {
                    let restored = match &record.state {
                        Some(encoded) => base64_decode(encoded)
                            .ok_or_else(|| "invalid saved state encoding".to_string())
                            .and_then(|bytes| host.load_sub_state(index, &bytes)),
                        None => Ok(()),
                    };
                    match restored {
                        Ok(()) => {
                            self.associate(
                                node,
                                host.source(index).ok_or("loaded child has no identity")?,
                            );
                            return Ok(());
                        }
                        Err(problem) => {
                            host.unload(index);
                            return Err(problem);
                        }
                    }
                }
                Err(problem) => error = problem,
            }
        }
        Err(error)
    }
}
