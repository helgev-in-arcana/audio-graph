use audio_graph_plugin::WrapperFx;
use nice_plug::prelude::*;
use std::{
    cell::{Cell, RefCell},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

// Drive the native wrappers synchronously without opening an editor or starting the ticker.
#[derive(Default)]
struct Probe(WrapperFx);

thread_local! {
    static GUI: Cell<Option<AsyncExecutor<Probe>>> = const { Cell::new(None) };
    static CALLS: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
}

impl Plugin for Probe {
    const NAME: &'static str = "Probe";
    const VENDOR: &'static str = WrapperFx::VENDOR;
    const URL: &'static str = WrapperFx::URL;
    const EMAIL: &'static str = WrapperFx::EMAIL;
    const VERSION: &'static str = WrapperFx::VERSION;
    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = WrapperFx::AUDIO_IO_LAYOUTS;
    type Editor = <WrapperFx as Plugin>::Editor;
    type SysExMessage = ();
    type BackgroundTask = bool;

    fn params(&self) -> Arc<dyn Params> {
        self.0.params()
    }
    fn editor(&mut self, executor: AsyncExecutor<Self>) -> Option<Self::Editor> {
        GUI.set(Some(executor));
        None
    }
    fn task_executor(&mut self) -> TaskExecutor<Self> {
        // Both format implementations must observe the same per-instance flag.
        let dirty = Vst3Plugin::state_change_flag(&self.0).unwrap();
        Box::new(move |edit| {
            if edit {
                dirty.store(true, Ordering::Release);
            }
        })
    }
    fn process(
        &mut self,
        _: &mut Buffer,
        _: &mut AuxiliaryBuffers,
        _: &mut impl ProcessContext<Self>,
    ) -> ProcessStatus {
        unreachable!()
    }
}

impl ClapPlugin for Probe {
    const CLAP_ID: &'static str = "test.probe";
    const CLAP_DESCRIPTION: Option<&'static str> = None;
    const CLAP_MANUAL_URL: Option<&'static str> = None;
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = WrapperFx::CLAP_FEATURES;
    fn state_change_flag(&self) -> Option<Arc<AtomicBool>> {
        ClapPlugin::state_change_flag(&self.0)
    }
}

impl Vst3Plugin for Probe {
    const VST3_CLASS_ID: [u8; 16] = *b"probe-test-class";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = WrapperFx::VST3_SUBCATEGORIES;
    fn state_change_flag(&self) -> Option<Arc<AtomicBool>> {
        Vst3Plugin::state_change_flag(&self.0)
    }
}

fn check_notifications() {
    let executor = GUI.take().unwrap();
    for edit in [false, true, false, true] {
        executor.execute_gui(edit);
        assert_eq!(CALLS.take(), vec![true; usize::from(edit)]);
    }
}

/// The CLAP host receives one mark_dirty for each GUI task containing an edit.
#[test]
fn clap_marks_edits() {
    use clap_sys::{
        ext::state::{CLAP_EXT_STATE, clap_host_state},
        host::clap_host,
    };
    use std::ffi::{CStr, c_char, c_void};
    unsafe extern "C" fn dirty(_: *const clap_host) {
        CALLS.with_borrow_mut(|calls| calls.push(true));
    }
    unsafe extern "C" fn extension(_: *const clap_host, id: *const c_char) -> *const c_void {
        static STATE: clap_host_state = clap_host_state {
            mark_dirty: Some(dirty),
        };
        if unsafe { CStr::from_ptr(id) } == CLAP_EXT_STATE {
            (&raw const STATE).cast()
        } else {
            std::ptr::null()
        }
    }
    unsafe extern "C" fn request(_: *const clap_host) {}
    let host = clap_host {
        clap_version: clap_sys::version::CLAP_VERSION,
        host_data: std::ptr::null_mut(),
        name: c"probe".as_ptr(),
        vendor: c"AudioGraph".as_ptr(),
        url: c"".as_ptr(),
        version: c"1".as_ptr(),
        get_extension: Some(extension),
        request_restart: Some(request),
        request_process: Some(request),
        request_callback: Some(request),
    };
    let wrapper = unsafe { nice_plug::wrapper::clap::Wrapper::<Probe>::new(&host) };
    let plugin = wrapper.clap_plugin.as_ptr();
    assert!(unsafe { ((*plugin).init.unwrap())(plugin) });
    check_notifications();
}

// macOS routes GUI tasks to the application thread, which the test harness does not pump.
/// The VST3 host receives setDirty(true) for edits and stays clean on idle ticks.
#[cfg(not(target_os = "macos"))]
#[test]
fn vst3_marks_edits() {
    use nice_plug::wrapper::vst3::{
        Wrapper,
        vst3::{
            Class, ComWrapper,
            Steinberg::{Vst::*, *},
        },
    };
    struct Host;
    impl Class for Host {
        type Interfaces = (IComponentHandler, IComponentHandler2);
    }
    impl IComponentHandlerTrait for Host {
        unsafe fn beginEdit(&self, _: ParamID) -> tresult {
            kResultOk
        }
        unsafe fn performEdit(&self, _: ParamID, _: ParamValue) -> tresult {
            kResultOk
        }
        unsafe fn endEdit(&self, _: ParamID) -> tresult {
            kResultOk
        }
        unsafe fn restartComponent(&self, _: i32) -> tresult {
            kResultOk
        }
    }
    impl IComponentHandler2Trait for Host {
        unsafe fn setDirty(&self, value: TBool) -> tresult {
            CALLS.with_borrow_mut(|calls| calls.push(value != 0));
            kResultOk
        }
        unsafe fn requestOpenEditor(&self, _: FIDString) -> tresult {
            kResultOk
        }
        unsafe fn startGroupEdit(&self) -> tresult {
            kResultOk
        }
        unsafe fn finishGroupEdit(&self) -> tresult {
            kResultOk
        }
    }
    let host = ComWrapper::new(Host);
    let handler = host.as_com_ref::<IComponentHandler>().unwrap();
    let wrapper = Wrapper::<Probe>::new();
    assert_eq!(
        unsafe { wrapper.setComponentHandler(handler.as_ptr()) },
        kResultOk
    );
    check_notifications();
}
