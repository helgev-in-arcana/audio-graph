//! The main thread combines saved labels and live child metadata for the
//! editor, which can run on a separate thread on X11.

use audio_graph_engine::InstanceView;
use subhost_adapter::SubHost;

#[derive(Default, Clone)]
pub(crate) struct View {
    pub generation: u64,
    /// `(index, parameter name, currently resolved)`.
    pub slots: Vec<(usize, String, bool)>,
    /// One entry per instance slot, used by plugin nodes for rendering.
    pub instances: Vec<InstanceView>,
    pub instances_by_node: Vec<(audio_graph_engine::NodeId, subhost_adapter::InstanceId)>,
    pub plugin_names: Vec<(audio_graph_engine::NodeId, String)>,
    pub free_instance: Option<usize>,
    /// Whether the sub-plugin supports per-voice modulation.
    pub poly_modulation: bool,
}

impl View {
    // Generation zero is valid. A published snapshot always has a slot for
    // every instance, even when no child exposes any parameters.
    pub fn is_current(&self, generation: u64) -> bool {
        self.generation == generation && !self.instances.is_empty()
    }

    pub fn refresh_from(&mut self, published: &Self) {
        if !self.is_current(published.generation) {
            self.clone_from(published);
            return;
        }
        self.poly_modulation = published.poly_modulation;
        self.free_instance = published.free_instance;
        // Native windows may close without changing the published generation.
        for (mine, theirs) in self.instances.iter_mut().zip(&published.instances) {
            mine.editor_open = theirs.editor_open;
        }
    }

    pub fn refresh_host(&mut self, host: &SubHost, generation: u64) {
        self.free_instance = host.free_instance();
        self.poly_modulation = host.capabilities(0).poly_modulation;

        if self.is_current(generation) {
            for (instance, view) in self.instances.iter_mut().enumerate() {
                view.editor_open = host.editor_is_open(instance);
            }
            return;
        }
        self.generation = generation;
        self.instances = (0..crate::config::MAX_INSTANCES)
            .map(|i| InstanceView {
                loaded: host.is_loaded(i),
                name: host
                    .reference(i)
                    .map_or_else(String::new, |r| r.display_name.clone()),
                editor_open: host.editor_is_open(i),
                params: host
                    .params(i)
                    .iter()
                    .map(|p| (p.id.0, p.name.clone()))
                    .collect(),
            })
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty first slot must not invalidate other children's parameter lists on every frame.
    #[test]
    fn generation_zero_caches_parameters_but_not_window_state() {
        let mut published = View::default();
        published.instances.resize_with(2, InstanceView::default);
        published.instances[1].params.push((3, "Gain".into()));
        let mut editor = View::default();
        editor.refresh_from(&published);
        let params = editor.instances[1].params.as_ptr();
        published.instances[1].editor_open = true;
        editor.refresh_from(&published);
        assert!(editor.instances[1].editor_open);
        assert_eq!(editor.instances[1].params.as_ptr(), params);
    }
}
