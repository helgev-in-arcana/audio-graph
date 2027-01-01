//! VST3 plugin editor window hosting and lifecycle management.
//!
//! Enforces proper attachment and teardown sequencing for hosted `IPlugView` instances:
//!
//! 1. `IPlugView::removed()` to notify the plugin that the parent window is closing
//! 2. Detach `IPlugFrame`
//! 3. Release view COM reference
//! 4. Destroy container window
//!
//! The teardown sequence is explicitly enforced because letting the OS destroy the
//! parent and take the child with it tells the plugin nothing — it keeps posting timers
//! and calling `resizeView` against a dead window, and crashes.

use std::rc::Rc;

use vst3::ComRef;
use vst3::Steinberg::{IPlugView, IPlugViewTrait, kResultOk, kResultTrue};
use vst3_host::Vst3View;

use crate::PLATFORM_TYPE;
use crate::frame::{PlugFrame, view_size};
use host_window::{ContainerWindow, Size};

/// A sub-plugin editor in its own top-level window.
///
/// Dropping this runs the full teardown sequence, ensuring child views are properly
/// released before the parent window handle is destroyed.
///
/// ```compile_fail
/// fn require_sync<T: Sync>() {}
/// require_sync::<vst3_host_view::EditorWindow>();
/// ```
///
/// ```compile_fail
/// fn require_send<T: Send>() {}
/// require_send::<vst3_host_view::EditorWindow>();
/// ```
pub struct EditorWindow {
    // Run-loop handlers need the module retained by the view. The view in
    // turn needs its native parent through its final release.
    frame: PlugFrame,
    view: Vst3View,
    window: Rc<ContainerWindow>,
}

impl EditorWindow {
    /// Attach `view` to a new container window.
    ///
    /// `view` must not already be attached to anything.
    ///
    /// `owner` is the window the editor should float above — the DAW's root
    /// window inside a plugin, null when standalone. See
    /// [`ContainerWindow::new`] for why it must be the root and not the
    /// wrapper's own editor view.
    pub fn open(
        view: Vst3View,
        title: &str,
        owner: *mut std::ffi::c_void,
    ) -> Result<EditorWindow, String> {
        // Ask before building anything: a plugin that cannot use our platform
        // type has no editor we can show, and finding that out after creating a
        // window means unwinding it again.
        let platform = std::ffi::CString::new(PLATFORM_TYPE).unwrap();
        let interface = native(&view);
        if unsafe { interface.isPlatformTypeSupported(platform.as_ptr()) } != kResultTrue {
            return Err(format!(
                "the plugin's editor does not support {PLATFORM_TYPE} windows"
            ));
        }

        let size = view_size(interface).unwrap_or(Size::new(800, 600));
        let window = Rc::new(ContainerWindow::new(title, size, owner)?);

        // Tell the plugin the display scale before it ever paints. Plugins
        // initialise this to zero and expect the host to supply it; one that
        // divides by the factor while laying out — Chroma does — faults on its
        // first paint if the host never says anything. This has to happen
        // before `attached`, because that is when the first paint can occur.
        if let Some(scale_support) =
            interface.cast::<vst3::Steinberg::IPlugViewContentScaleSupport>()
        {
            use vst3::Steinberg::IPlugViewContentScaleSupportTrait;
            unsafe { scale_support.setContentScaleFactor(window.scale_factor() as f32) };
        }

        // The frame goes in before attaching. A plugin may call resizeView
        // during `attached`, and a null frame at that moment means either a
        // dropped resize or a crash, depending on the plugin.
        let frame = PlugFrame::new(interface, &window, size);
        unsafe { interface.setFrame(frame.com_ptr()) };

        // Shown before attaching: a plugin that paints during `attached` needs
        // a parent that already has a valid device context and size.
        window.show();

        let res = unsafe { interface.attached(window.platform_handle(), platform.as_ptr()) };
        if res != kResultOk {
            // Undo in reverse. Leaving a frame set on a view we are about to
            // drop leaves the plugin holding a pointer to freed memory.
            frame.detach();
            unsafe { interface.setFrame(std::ptr::null_mut()) };
            drop(frame);
            drop(view);
            return Err(format!("IPlugView::attached failed ({res:#010x})"));
        }

        frame.finish_attach(interface, &window, size);
        Ok(EditorWindow {
            frame,
            view,
            window,
        })
    }

    pub fn window(&self) -> &ContainerWindow {
        &self.window
    }

    /// Whether the user clicked the window's close button.
    pub fn close_requested(&self) -> bool {
        self.window.close_requested()
    }

    /// Service the Linux run loop and reconcile user-driven window changes.
    pub fn sync_size(&mut self) {
        self.frame.sync_size(native(&self.view), &self.window);
    }

    /// Tear the editor down in the order the format requires.
    ///
    /// Safe to call more than once.
    pub fn close(&mut self) {
        if !self.frame.detach() {
            return;
        }

        unsafe {
            // 1. The plugin removes its child window from ours while both are
            //    still alive.
            native(&self.view).removed();
            // 2. Drop the frame it was given, so it cannot call back into an
            //    object we are about to release.
            native(&self.view).setFrame(std::ptr::null_mut());
        }
        // 3. and 4. happen as the fields drop: the view's reference, then the
        //    container window itself.
    }
}

impl Drop for EditorWindow {
    fn drop(&mut self) {
        self.close();
    }
}

fn native(view: &Vst3View) -> ComRef<'_, IPlugView> {
    // SAFETY: the owned view retains the interface and its native module for this borrow.
    unsafe { ComRef::from_raw(view.as_ptr()) }.unwrap()
}

/// Whether a view can be resized by the user.
pub fn can_resize(view: &Vst3View) -> bool {
    unsafe { native(view).canResize() == kResultTrue }
}
