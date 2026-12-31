use super::{ErrorSource, MainState, Shared};
use crate::PluginReference;
use audio_graph_engine::{NodeId, PluginPorts};
use std::path::Path;
use subhost_adapter::InstanceId;

impl Shared {
    /// Replaces a hosted child only if its merged ports and processors can run together.
    pub fn load_into(&self, node: NodeId, path: &Path) -> Result<(), String> {
        let epoch = {
            let patch = self.patch();
            patch
                .content
                .editable()
                .and_then(|d| d.child(node))
                .ok_or("no plugin node")?;
            patch.document
        };
        let receipt = self.params.state.generation();
        let (ready, running, resolution) = {
            let audio = self.audio();
            (audio.ready, audio.processor.is_some(), audio.resolution)
        };
        let rebind_required = self.main().rebind_required;
        self.suspend();
        let result = match self.prepare_child(Some(node), path, None, None) {
            Ok((replacement, reference, ports)) => {
                let result = self.commit_replacement(
                    epoch,
                    receipt,
                    node,
                    replacement.installed(),
                    reference,
                    ports,
                );
                if let Err(error) = &result {
                    replacement
                        .rollback(&mut self.main().host)
                        .map_err(|_| format!("{error}; the native slot changed before rollback"))?;
                }
                result
            }
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            // The editable graph can already have an error. Recompiling it
            // here could silence the last runnable program on a failed load.
            if self.document_generation() != epoch {
                return Err(error);
            }
            self.configure_slots();
            let previous = {
                let MainState {
                    host,
                    config,
                    instance_io,
                    graph_params,
                    ..
                } = &mut *self.main();
                host.set_resolution(resolution);
                config
                    .filter(|_| running)
                    .map(|config| host.activate(config, instance_io, graph_params))
                    .transpose()
            };
            let processor = previous.map_err(|problem| {
                self.report_error(epoch, ErrorSource::Graph, &problem);
                format!("{error}; restoring the previous processors failed: {problem}")
            })?;
            {
                let mut state = self.main();
                state.rebind_required = rebind_required;
                state.bound_slots = state.slot_targets();
            }
            let mut audio = self.audio();
            audio.processor = processor;
            audio.reset_after = Some(0);
            audio.ready = ready;
            return Err(error);
        }
        self.changed();
        self.store_state();
        Ok(())
    }

    fn commit_replacement(
        &self,
        epoch: u64,
        receipt: u64,
        node: NodeId,
        source: InstanceId,
        reference: PluginReference,
        ports: PluginPorts,
    ) -> Result<(), String> {
        const CHANGED: &str = "The document changed during plugin replacement.";
        // Loading the module can pump UI events. Merge into the latest edit
        // and never expose a provisional product to the canvas or host saves.
        let mut candidate = {
            let patch = self.patch();
            if patch.document != epoch || self.params.state.generation() != receipt {
                return Err(CHANGED.into());
            }
            patch.content.editable().ok_or(CHANGED)?.clone()
        };
        let revision = candidate.revision();
        candidate.replace_plugin(node, reference, ports)?;
        let mut children = self.main().children.clone();
        children.insert(node, source);
        let (mut program, mut links) = Self::compile_graph(candidate.graph(), &children)?;
        Self::project_slots(
            &mut self.main().host,
            &children,
            Self::slot_bindings(&candidate),
        );
        let resolution = self.resolution();
        let processors = self.activate_processors(&program, resolution)?;
        let latencies = Self::read_latencies(&mut self.main().host, &children);
        if candidate.edit_graph(|g| Self::set_latencies(g, latencies))? {
            (program, links) = Self::compile_graph(candidate.graph(), &children)?;
        }
        {
            let mut patch = self.patch();
            if patch.document != epoch || self.params.state.generation() != receipt {
                return Err(CHANGED.into());
            }
            let current = patch.content.editable_mut().ok_or(CHANGED)?;
            if current.revision() != revision {
                return Err(CHANGED.into());
            }
            *current = candidate;
            self.params.state.edited();
            patch.compile_error = None;
            patch.notifications.clear(ErrorSource::Graph);
            patch.notifications.clear_child(node);
        }
        self.main().children = children;
        self.install_program(program, links, resolution, processors);
        Ok(())
    }
}
