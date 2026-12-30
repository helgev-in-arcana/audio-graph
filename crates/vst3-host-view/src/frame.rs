//! The host's `IPlugFrame`, also queried as `IRunLoop` on Linux.
//!
//! The plugin can retain the run loop beyond the editor's lifetime. Its
//! registrations live in the COM object, which must not keep the window or
//! the view (and thus a reference back to itself) alive.

use std::cell::Cell;
use std::rc::{Rc, Weak};

use host_window::{ContainerWindow, Size};
use vst3::Steinberg::{
    IPlugFrame, IPlugFrameTrait, IPlugView, IPlugViewTrait, ViewRect, kInvalidArgument,
    kResultFalse, kResultOk, kResultTrue, tresult,
};
use vst3::{Class, ComRef, ComWrapper};

pub(crate) struct PlugFrame(ComWrapper<FrameImpl>);

#[derive(Default)]
struct FrameImpl {
    window: Weak<ContainerWindow>,
    // Identity only. Each call borrows a live view from its caller.
    view: Cell<*mut IPlugView>,
    reported: Cell<Size>,
    resizing: Cell<bool>,
    #[cfg(all(unix, not(target_os = "macos")))]
    run_loop: run_loop::RunLoop,
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
impl Class for FrameImpl {
    type Interfaces = (IPlugFrame,);
}

#[cfg(all(unix, not(target_os = "macos")))]
impl Class for FrameImpl {
    type Interfaces = (IPlugFrame, vst3::Steinberg::Linux::IRunLoop);
}

impl IPlugFrameTrait for FrameImpl {
    unsafe fn resizeView(&self, view: *mut IPlugView, new_size: *mut ViewRect) -> tresult {
        if view.is_null() || view != self.view.get() || new_size.is_null() {
            return kInvalidArgument;
        }
        let Some(size) = rect_size(unsafe { *new_size }) else {
            return kInvalidArgument;
        };
        let Some(window) = self.window.upgrade() else {
            return kResultFalse;
        };
        // VST3 requires onSize before resizeView returns, even inside attached.
        let view = unsafe { ComRef::from_raw(view) }.unwrap();
        self.resize(view, &window, size)
    }
}

impl FrameImpl {
    fn resize(&self, view: ComRef<'_, IPlugView>, window: &ContainerWindow, size: Size) -> tresult {
        // Both the native window operation and onSize can re-enter resizeView.
        if self.resizing.replace(true) {
            return kResultFalse;
        }
        let previous = self.reported.get();
        if window.client_size() != size {
            window.set_client_size(size);
        }
        let result = if self.view.get().is_null() {
            kResultFalse
        } else if previous == size {
            kResultOk
        } else {
            let result = unsafe { view.onSize(&mut to_rect(size)) };
            if result == kResultOk {
                self.reported.set(size);
            } else {
                window.set_client_size(previous);
            }
            result
        };
        self.resizing.set(false);
        result
    }
}

impl PlugFrame {
    pub(crate) fn new(
        view: ComRef<'_, IPlugView>,
        window: &Rc<ContainerWindow>,
        size: Size,
    ) -> Self {
        Self(ComWrapper::new(FrameImpl {
            view: Cell::new(view.as_ptr()),
            window: Rc::downgrade(window),
            reported: Cell::new(size),
            ..Default::default()
        }))
    }

    pub(crate) fn com_ptr(&self) -> *mut IPlugFrame {
        self.0.as_com_ref::<IPlugFrame>().unwrap().as_ptr()
    }

    pub(crate) fn detach(&self) -> bool {
        !self.0.view.replace(std::ptr::null_mut()).is_null()
    }

    pub(crate) fn finish_attach(
        &self,
        view: ComRef<'_, IPlugView>,
        window: &ContainerWindow,
        initial: Size,
    ) {
        // An accepted resize during attachment takes precedence over a stale getSize.
        if self.0.reported.get() == initial
            && let Some(size) = view_size(view)
            && size != initial
        {
            self.0.reported.set(size);
            window.set_client_size(size);
        }
    }

    pub(crate) fn sync_size(&self, view: ComRef<'_, IPlugView>, window: &ContainerWindow) {
        if self.0.view.get().is_null() {
            return;
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        self.tick_run_loop();

        let current = window.client_size();
        let previous = self.0.reported.get();
        if current == previous || current.width <= 0 || current.height <= 0 {
            return;
        }
        let target = constrained_size(view, current).unwrap_or(previous);
        self.0.resize(view, window, target);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn tick_run_loop(&self) {
        self.0.run_loop.dispatch();
    }
}

fn to_rect(size: Size) -> ViewRect {
    ViewRect {
        left: 0,
        top: 0,
        right: size.width,
        bottom: size.height,
    }
}

fn rect_size(rect: ViewRect) -> Option<Size> {
    // Win32 WM_SIZE and X11 window dimensions are unsigned 16-bit values.
    let dimension = |end: i32, start: i32| {
        end.checked_sub(start)
            .filter(|n| (1..=i32::from(u16::MAX)).contains(n))
    };
    Some(Size::new(
        dimension(rect.right, rect.left)?,
        dimension(rect.bottom, rect.top)?,
    ))
}

pub(crate) fn view_size(view: ComRef<'_, IPlugView>) -> Option<Size> {
    let mut rect = to_rect(Size::default());
    if unsafe { view.getSize(&mut rect) } != kResultOk {
        return None;
    }
    rect_size(rect)
}

fn constrained_size(view: ComRef<'_, IPlugView>, current: Size) -> Option<Size> {
    if unsafe { view.canResize() } != kResultTrue {
        return None;
    }
    let mut rect = to_rect(current);
    let result = unsafe { view.checkSizeConstraint(&mut rect) };
    let adjusted = rect_size(rect)?;
    // A view may reject the proposed dimensions and supply a supported size instead.
    (result == kResultTrue || (result == kResultFalse && adjusted != current)).then_some(adjusted)
}

/// The host's `IRunLoop`, which on Linux only the plugin frame can provide.
///
/// A Linux plugin has no event loop of its own to wait on: the host owns the
/// one X connection the process is drawing from, so a plugin that wants to be
/// told about a file descriptor or a timer has to ask the host to watch it. The
/// interface is queried off `IPlugFrame`, which is why it lives here rather than
/// with the window.
///
/// nice-plug, which the wrapper itself is built on, hands the host a socket this
/// way and posts its main-thread work through it — so without this the wrapper
/// loaded as a VST3 on Linux has no route to the main thread at all. Third-party
/// plugins are less forgiving still: several refuse to open an editor when the
/// interface is missing.
///
/// The bookkeeping is `host_window::watch`, shared with the CLAP backend, which
/// is asked for the same thing under a different name. Only the vocabulary is
/// here.
#[cfg(all(unix, not(target_os = "macos")))]
mod run_loop {
    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    use host_window::watch::{FdWatch, Interest, TimerWheel};
    use vst3::Steinberg::Linux::{
        FileDescriptor, IEventHandler, IEventHandlerTrait, IRunLoopTrait, ITimerHandler,
        ITimerHandlerTrait, TimerInterval,
    };
    use vst3::Steinberg::{kInvalidArgument, kResultOk, tresult};
    use vst3::{ComPtr, ComRef, Interface};

    use super::FrameImpl;

    /// The handlers are the keys: VST3 unregisters by handler, not by id.
    #[derive(Default)]
    pub(super) struct RunLoop {
        stopped: Cell<bool>,
        events: FdWatch<*mut IEventHandler>,
        timers: TimerWheel<*mut ITimerHandler>,
        /// A reference to every registered handler, released when it is
        /// unregistered. The watch lists hold only the raw pointers VST3
        /// unregisters by; without a reference of our own, a plugin that
        /// released a handler before unregistering it would leave a dangling
        /// pointer for the next dispatch to call.
        held_events: RefCell<Vec<ComPtr<IEventHandler>>>,
        held_timers: RefCell<Vec<ComPtr<ITimerHandler>>>,
    }

    impl Drop for super::PlugFrame {
        fn drop(&mut self) {
            // A handler can retain IRunLoop and unregister itself only in its
            // destructor. Release registrations while the frame is still live
            // and no list is borrowed, even if the COM object outlives us.
            let run = &self.0.run_loop;
            run.stopped.set(true);
            run.events.forget_by(|_, _| true);
            let timers = run.held_timers.take();
            for timer in &timers {
                run.timers.disarm(timer.as_ptr());
            }
            drop(run.held_events.take());
        }
    }

    /// Take a reference to `handler`, once however often it registers.
    ///
    /// # Safety
    /// `handler` must be null or a live interface pointer.
    unsafe fn hold<I: Interface>(held: &RefCell<Vec<ComPtr<I>>>, handler: *mut I) {
        let mut held = held.borrow_mut();
        if held.iter().any(|h| h.as_ptr() == handler) {
            return;
        }
        if let Some(handler) = unsafe { ComRef::from_raw(handler) } {
            held.push(handler.to_com_ptr());
        }
    }

    /// Give up the reference to `handler`.
    ///
    /// Dropped after the list is released: releasing the plugin's last
    /// reference runs its destructor, which may call straight back in here.
    fn release<I: Interface>(held: &RefCell<Vec<ComPtr<I>>>, handler: *mut I) {
        let gone: Vec<_> = {
            let mut held = held.borrow_mut();
            let (gone, kept) = std::mem::take(&mut *held)
                .into_iter()
                .partition(|h| h.as_ptr() == handler);
            *held = kept;
            gone
        };
        drop(gone);
    }

    impl RunLoop {
        /// Tell the plugin about every descriptor that has data and every timer
        /// that has come due.
        pub(super) fn dispatch(&self) {
            self.events.dispatch(|handler, fd, _| {
                if let Some(handler) = unsafe { vst3::ComRef::from_raw(handler) } {
                    // A callback may unregister itself and release the plugin's last reference.
                    let handler = handler.to_com_ptr();
                    unsafe { handler.onFDIsSet(fd) };
                }
            });
            self.timers.dispatch(|handler| {
                if let Some(handler) = unsafe { vst3::ComRef::from_raw(handler) } {
                    let handler = handler.to_com_ptr();
                    unsafe { handler.onTimer() };
                }
            });
        }
    }

    impl IRunLoopTrait for FrameImpl {
        unsafe fn registerEventHandler(
            &self,
            handler: *mut IEventHandler,
            fd: FileDescriptor,
        ) -> tresult {
            if handler.is_null() {
                return kInvalidArgument;
            }
            // A refused registration is still `kResultOk`: VST3 says nothing
            // about what refusal looks like and nice-plug asserts on the
            // result, so a full table hands the plugin a descriptor that is
            // never ready rather than aborting the process.
            if !self.run_loop.stopped.get()
                && self.run_loop.events.watch(handler, fd, Interest::READ)
            {
                unsafe { hold(&self.run_loop.held_events, handler) };
            }
            kResultOk
        }

        unsafe fn unregisterEventHandler(&self, handler: *mut IEventHandler) -> tresult {
            // By handler, which is all VST3 gives us.
            self.run_loop.events.forget_by(|key, _| *key == handler);
            release(&self.run_loop.held_events, handler);
            kResultOk
        }

        unsafe fn registerTimer(
            &self,
            handler: *mut ITimerHandler,
            milliseconds: TimerInterval,
        ) -> tresult {
            if handler.is_null() {
                return kInvalidArgument;
            }
            if !self.run_loop.stopped.get()
                && self
                    .run_loop
                    .timers
                    .arm(handler, Duration::from_millis(milliseconds))
            {
                unsafe { hold(&self.run_loop.held_timers, handler) };
            }
            kResultOk
        }

        unsafe fn unregisterTimer(&self, handler: *mut ITimerHandler) -> tresult {
            self.run_loop.timers.disarm(handler);
            release(&self.run_loop.held_timers, handler);
            kResultOk
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Native windows cannot represent a zero extent, an inverted rect or a truncated width.
    #[test]
    fn invalid_view_rectangles_are_rejected() {
        for (left, right) in [(0, 0), (1, 0), (i32::MIN, 1), (0, 65536)] {
            assert_eq!(
                rect_size(ViewRect {
                    left,
                    right,
                    top: 0,
                    bottom: 1
                }),
                None
            );
        }
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    mod resize {
        use super::*;
        use std::ffi::c_void;
        use std::ptr::null_mut;
        use vst3::Steinberg::{FIDString, char16, int16, kNotImplemented};

        #[derive(Default)]
        struct View {
            ptr: Cell<*mut IPlugView>,
            frame: Cell<*mut IPlugFrame>,
            calls: Cell<usize>,
            last: Cell<Option<Size>>,
            nested: Cell<Option<tresult>>,
            resizable: Cell<bool>,
            reject: Cell<bool>,
        }

        impl Class for View {
            type Interfaces = (IPlugView,);
        }

        impl View {
            fn request(&self, size: Size) -> tresult {
                unsafe {
                    let frame = ComRef::from_raw(self.frame.get()).unwrap();
                    frame.resizeView(self.ptr.get(), &mut to_rect(size))
                }
            }
        }

        impl IPlugViewTrait for View {
            unsafe fn attached(&self, _: *mut c_void, _: FIDString) -> tresult {
                self.request(Size::new(640, 480))
            }

            unsafe fn setFrame(&self, frame: *mut IPlugFrame) -> tresult {
                self.frame.set(frame);
                kResultOk
            }

            unsafe fn onSize(&self, rect: *mut ViewRect) -> tresult {
                self.calls.set(self.calls.get() + 1);
                if self.calls.get() == 1 {
                    self.nested.set(Some(self.request(Size::new(800, 600))));
                }
                if self.reject.get() {
                    return kResultFalse;
                }
                self.last.set(rect_size(unsafe { *rect }));
                kResultOk
            }

            unsafe fn canResize(&self) -> tresult {
                if self.resizable.get() {
                    kResultTrue
                } else {
                    kResultFalse
                }
            }

            unsafe fn checkSizeConstraint(&self, rect: *mut ViewRect) -> tresult {
                unsafe {
                    (*rect).right = 720;
                }
                kResultOk
            }

            unsafe fn getSize(&self, size: *mut ViewRect) -> tresult {
                unsafe {
                    *size = to_rect(Size::new(320, 240));
                }
                kResultOk
            }

            unsafe fn isPlatformTypeSupported(&self, _: FIDString) -> tresult {
                kResultOk
            }
            unsafe fn removed(&self) -> tresult {
                kResultOk
            }
            unsafe fn onWheel(&self, _: f32) -> tresult {
                kNotImplemented
            }
            unsafe fn onKeyDown(&self, _: char16, _: int16, _: int16) -> tresult {
                kNotImplemented
            }
            unsafe fn onKeyUp(&self, _: char16, _: int16, _: int16) -> tresult {
                kNotImplemented
            }
            unsafe fn onFocus(&self, _: u8) -> tresult {
                kNotImplemented
            }
        }

        fn setup() -> (ComWrapper<View>, PlugFrame, Rc<ContainerWindow>) {
            let view = ComWrapper::new(View::default());
            let interface = view.as_com_ref::<IPlugView>().unwrap();
            view.ptr.set(interface.as_ptr());
            let size = view_size(interface).unwrap();
            let window = Rc::new(ContainerWindow::new("test", size, null_mut()).unwrap());
            let frame = PlugFrame::new(interface, &window, size);
            unsafe {
                interface.setFrame(frame.com_ptr());
            }
            (view, frame, window)
        }

        /// A request inside attached must complete inline, without recursion or a second onSize on tick.
        #[test]
        fn plugin_resize_is_synchronous_and_idempotent() {
            let (view, frame, window) = setup();
            let interface = view.as_com_ref::<IPlugView>().unwrap();
            let initial = window.client_size();
            let size = Size::new(640, 480);
            assert_eq!(
                unsafe { interface.attached(window.platform_handle(), c"test".as_ptr()) },
                kResultOk
            );
            assert_eq!(view.last.get(), Some(size));
            assert_eq!(view.nested.get(), Some(kResultFalse));
            assert_eq!(window.client_size(), size);
            frame.finish_attach(interface, &window, initial);
            assert_eq!(view.request(size), kResultOk);
            frame.sync_size(interface, &window);
            assert_eq!(view.calls.get(), 1);
            assert_eq!(window.client_size(), size);

            view.reject.set(true);
            assert_eq!(view.request(Size::new(560, 320)), kResultFalse);
            assert_eq!(window.client_size(), size);
        }

        /// Stale frame references cannot resize a detached editor or an unrelated view.
        #[test]
        fn only_the_attached_view_can_resize() {
            let (view, frame, window) = setup();
            let com = unsafe { ComRef::from_raw(frame.com_ptr()) }.unwrap();
            let other = ComWrapper::new(View::default());
            let mut rect = to_rect(Size::new(640, 480));
            unsafe {
                assert_eq!(com.resizeView(null_mut(), &mut rect), kInvalidArgument);
                assert_eq!(com.resizeView(view.ptr.get(), null_mut()), kInvalidArgument);
                let foreign = other.as_com_ref::<IPlugView>().unwrap().as_ptr();
                assert_eq!(com.resizeView(foreign, &mut rect), kInvalidArgument);
            }
            assert!(frame.detach());
            assert!(!frame.detach());
            assert_eq!(view.request(Size::new(640, 480)), kInvalidArgument);
            assert_eq!(window.client_size(), Size::new(320, 240));
            assert_eq!(view.calls.get(), 0);
        }

        /// User resizing must respect fixed views and plugin-adjusted dimensions.
        #[test]
        fn user_resize_applies_constraints_before_on_size() {
            let (view, frame, window) = setup();
            let interface = view.as_com_ref::<IPlugView>().unwrap();
            let dragged = Size::new(800, 600);
            window.set_client_size(dragged);
            frame.sync_size(interface, &window);
            assert_eq!(window.client_size(), Size::new(320, 240));
            assert_eq!(view.calls.get(), 0);

            view.resizable.set(true);
            window.set_client_size(dragged);
            frame.sync_size(interface, &window);
            assert_eq!(window.client_size(), Size::new(720, 600));
            assert_eq!(view.last.get(), Some(window.client_size()));
            assert_eq!(view.calls.get(), 1);
        }
    }

    /// nice-plug asserts on the result of `registerEventHandler`, and a plugin
    /// that finds no run loop at all has no route to the main thread — so the
    /// frame has to answer to the interface, not merely exist.
    ///
    /// What happens to a descriptor once registered is `host_window::watch`'s
    /// to test, and it does.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn the_frame_is_also_the_run_loop() {
        use vst3::Steinberg::Linux::{IEventHandler, IRunLoop, IRunLoopTrait, ITimerHandler};

        let frame = PlugFrame(ComWrapper::new(FrameImpl::default()));
        let plug_frame =
            unsafe { vst3::ComRef::<IPlugFrame>::from_raw(frame.com_ptr()) }.expect("frame");
        let run_loop = plug_frame
            .cast::<IRunLoop>()
            .expect("the frame is a run loop");

        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(fd >= 0, "could not make an eventfd to watch");

        let events = plug_frame.as_ptr().cast::<IEventHandler>();
        let timers = plug_frame.as_ptr().cast::<ITimerHandler>();
        unsafe {
            assert_eq!(run_loop.registerEventHandler(events, fd), kResultOk);
            assert_eq!(run_loop.registerTimer(timers, 16), kResultOk);
            frame.tick_run_loop();
            assert_eq!(run_loop.unregisterEventHandler(events), kResultOk);
            assert_eq!(run_loop.unregisterTimer(timers), kResultOk);
            frame.tick_run_loop();
            libc::close(fd);
        }
    }

    /// Unregistration and editor teardown both release the handler, even on a retained run loop.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn a_registered_handler_is_kept_alive_until_unregistered_or_closed() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        use vst3::Steinberg::Linux::{IRunLoop, IRunLoopTrait, ITimerHandler, ITimerHandlerTrait};
        use vst3::{Class, ComWrapper};

        struct Handler(Arc<AtomicBool>);
        impl Class for Handler {
            type Interfaces = (ITimerHandler,);
        }
        impl ITimerHandlerTrait for Handler {
            unsafe fn onTimer(&self) {}
        }
        impl Drop for Handler {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let frame = PlugFrame(ComWrapper::new(FrameImpl::default()));
        let run_loop = unsafe { vst3::ComRef::<IPlugFrame>::from_raw(frame.com_ptr()) }
            .expect("frame")
            .cast::<IRunLoop>()
            .expect("run loop");
        let dropped = Arc::new(AtomicBool::new(false));
        let handler = ComWrapper::new(Handler(dropped.clone()))
            .to_com_ptr::<ITimerHandler>()
            .expect("a timer handler");
        let raw = handler.as_ptr();
        unsafe {
            assert_eq!(run_loop.registerTimer(raw, 16), kResultOk);
        }
        // The plugin lets go of its own reference while still registered.
        drop(handler);
        assert!(!dropped.load(Ordering::Acquire), "the run loop holds one");
        unsafe {
            assert_eq!(run_loop.unregisterTimer(raw), kResultOk);
        }
        assert!(dropped.load(Ordering::Acquire), "and gives it up");

        let dropped = Arc::new(AtomicBool::new(false));
        let handler = ComWrapper::new(Handler(dropped.clone()))
            .to_com_ptr::<ITimerHandler>()
            .unwrap();
        unsafe {
            assert_eq!(run_loop.registerTimer(handler.as_ptr(), 16), kResultOk);
        }
        drop(handler);
        assert!(!dropped.load(Ordering::Acquire));
        drop(frame);
        assert!(dropped.load(Ordering::Acquire));
    }

    /// A plugin holds the run loop until its own teardown, which is after the
    /// host has let the frame go. Calling into it then must not touch freed
    /// memory — see the module comment on where the state lives.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn the_run_loop_outlives_the_handle_that_made_it() {
        use vst3::Steinberg::Linux::{IRunLoop, IRunLoopTrait, ITimerHandler};

        let frame = PlugFrame(ComWrapper::new(FrameImpl::default()));
        let held = unsafe { vst3::ComRef::<IPlugFrame>::from_raw(frame.com_ptr()) }
            .expect("frame")
            .cast::<IRunLoop>()
            .expect("run loop");

        // What `EditorWindow` does when the editor closes.
        drop(frame);

        // What a plugin does afterwards, on the reference it kept.
        let handler = held.as_ptr().cast::<ITimerHandler>();
        unsafe {
            assert_eq!(held.registerTimer(handler, 16), kResultOk);
            assert_eq!(held.unregisterTimer(handler), kResultOk);
        }
    }
}
