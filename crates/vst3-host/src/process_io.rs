//! Host-side containers passed into `IAudioProcessor::process`.
//!
//! Buffers are pre-sized during activation and reused during processing to ensure
//! the audio thread never allocates. Capacity limits are strict; points exceeding
//! capacity are dropped rather than triggering reallocations on the real-time thread.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use vst3::Steinberg::Vst::{
    Event, IEventList, IEventListTrait, IParamValueQueue, IParamValueQueueTrait, IParameterChanges,
    IParameterChangesTrait, ParamID, ParamValue,
};
use vst3::Steinberg::{int32, kInvalidArgument, kResultFalse, kResultOk, tresult};
use vst3::{Class, ComWrapper};

/// Points for one parameter within one block.
pub struct ValueQueue {
    id: Cell<ParamID>,
    overflowed: Cell<bool>,
    /// `(sample_offset, normalized_value)`, kept sorted by offset.
    points: RefCell<Vec<(int32, ParamValue)>>,
}

impl ValueQueue {
    fn new(capacity: usize) -> ComWrapper<ValueQueue> {
        ComWrapper::new(ValueQueue {
            id: Cell::new(0),
            overflowed: Cell::new(false),
            points: RefCell::new(Vec::with_capacity(capacity)),
        })
    }

    fn reset(&self, id: ParamID) {
        self.id.set(id);
        self.overflowed.set(false);
        self.points.borrow_mut().clear();
    }

    /// Append a point. Returns false when the pre-allocated capacity is full.
    fn push(&self, sample_offset: int32, value: ParamValue) -> bool {
        let mut points = self.points.borrow_mut();
        if points.len() == points.capacity() {
            self.overflowed.set(true);
            return false;
        }
        points.push((sample_offset, value));
        true
    }
}

impl Class for ValueQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for ValueQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.id.get()
    }

    unsafe fn getPointCount(&self) -> int32 {
        self.points.borrow().len() as int32
    }

    unsafe fn getPoint(
        &self,
        index: int32,
        sample_offset: *mut int32,
        value: *mut ParamValue,
    ) -> tresult {
        if sample_offset.is_null() || value.is_null() || index < 0 {
            return kInvalidArgument;
        }
        let points = self.points.borrow();
        let Some(&(offset, v)) = points.get(index as usize) else {
            return kResultFalse;
        };
        unsafe {
            *sample_offset = offset;
            *value = v;
        }
        kResultOk
    }

    unsafe fn addPoint(
        &self,
        sample_offset: int32,
        value: ParamValue,
        index: *mut int32,
    ) -> tresult {
        // Plugins call this on *output* queues. We accept it so a plugin that
        // reports its own automation does not see a failure, but the values are
        // only read back if the caller asks.
        if !self.push(sample_offset, value) {
            return kResultFalse;
        }
        if !index.is_null() {
            unsafe { *index = (self.points.borrow().len() - 1) as int32 };
        }
        kResultOk
    }
}

/// The `IParameterChanges` a plugin writes its own changes into during
/// `process`, backed by a fixed queue pool.
///
/// Each queue has its own fixed capacity, because the plugin opens queues and
/// adds points in whatever order it likes and every queue must stay readable
/// throughout. What the host hands in is [`InputChanges`].
pub struct ParameterChanges {
    /// Pre-built queues, reused every block. `used` is how many are live now.
    pool: Vec<ComWrapper<ValueQueue>>,
    used: Cell<usize>,
    overflowed: Cell<bool>,
}

impl ParameterChanges {
    /// `max_params` distinct parameters, each with up to `max_points` changes
    /// per block. Both are hard limits from here on.
    pub fn new(max_params: usize, max_points: usize) -> ComWrapper<ParameterChanges> {
        ComWrapper::new(ParameterChanges {
            pool: (0..max_params)
                .map(|_| ValueQueue::new(max_points))
                .collect(),
            used: Cell::new(0),
            overflowed: Cell::new(false),
        })
    }

    pub fn clear(&self) {
        self.used.set(0);
        self.overflowed.set(false);
    }

    pub fn overflowed(&self) -> bool {
        self.overflowed.get()
            || self.pool[..self.used.get()]
                .iter()
                .any(|q| q.overflowed.get())
    }

    /// Record `value` (normalized) for `id` at `sample_offset`.
    ///
    /// Consecutive calls for the same parameter reuse its existing queue.
    /// Returns false if a limit was hit and the point was dropped.
    #[cfg(test)]
    pub fn add_point(&self, id: ParamID, sample_offset: int32, value: ParamValue) -> bool {
        let used = self.used.get();
        for queue in &self.pool[..used] {
            if queue.id.get() == id {
                return queue.push(sample_offset, value);
            }
        }
        let Some(queue) = self.pool.get(used) else {
            self.overflowed.set(true);
            return false;
        };
        queue.reset(id);
        self.used.set(used + 1);
        queue.push(sample_offset, value)
    }

    /// Read back what the plugin wrote into an output change list.
    #[cfg(test)]
    pub fn points(&self) -> Vec<(ParamID, int32, ParamValue)> {
        let mut out = Vec::new();
        self.for_each_point(|id, offset, value| out.push((id, offset, value)));
        out
    }

    pub fn for_each_last(&self, mut apply: impl FnMut(ParamID, ParamValue)) {
        for queue in &self.pool[..self.used.get()] {
            if let Some(&(_, value)) = queue.points.borrow().last() {
                apply(queue.id.get(), value);
            }
        }
    }

    pub fn for_each_point(&self, mut apply: impl FnMut(ParamID, int32, ParamValue)) {
        for queue in &self.pool[..self.used.get()] {
            for &(offset, value) in queue.points.borrow().iter() {
                apply(queue.id.get(), offset, value);
            }
        }
    }
}

impl Class for ParameterChanges {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for ParameterChanges {
    unsafe fn getParameterCount(&self) -> int32 {
        self.used.get() as int32
    }

    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        if index < 0 || index as usize >= self.used.get() {
            return std::ptr::null_mut();
        }
        // Borrowed for the duration of the call, as VST3 expects — the pool
        // owns these and outlives the block.
        self.pool[index as usize]
            .as_com_ref::<IParamValueQueue>()
            .map_or(std::ptr::null_mut(), |r| r.as_ptr())
    }

    unsafe fn addParameterData(
        &self,
        id: *const ParamID,
        index: *mut int32,
    ) -> *mut IParamValueQueue {
        if id.is_null() {
            return std::ptr::null_mut();
        }
        let id = unsafe { *id };
        let used = self.used.get();

        for (i, queue) in self.pool[..used].iter().enumerate() {
            if queue.id.get() == id {
                if !index.is_null() {
                    unsafe { *index = i as int32 };
                }
                return queue
                    .as_com_ref::<IParamValueQueue>()
                    .map_or(std::ptr::null_mut(), |r| r.as_ptr());
            }
        }

        let Some(queue) = self.pool.get(used) else {
            self.overflowed.set(true);
            return std::ptr::null_mut();
        };
        queue.reset(id);
        self.used.set(used + 1);
        if !index.is_null() {
            unsafe { *index = used as int32 };
        }
        queue
            .as_com_ref::<IParamValueQueue>()
            .map_or(std::ptr::null_mut(), |r| r.as_ptr())
    }
}

/// One point on its way into `process`: which parameter, where it arrived in
/// the stream, and what it says.
#[derive(Clone, Copy)]
struct Point {
    pedal_down: bool,
    id: ParamID,
    seq: u32,
    offset: int32,
    value: ParamValue,
}

/// Every point of one call, shared by the queues that read it.
type Store = Rc<RefCell<Vec<Point>>>;

/// One parameter's points: a run of the shared store.
pub struct SliceQueue {
    id: Cell<ParamID>,
    start: Cell<usize>,
    len: Cell<usize>,
    store: Store,
}

impl SliceQueue {
    fn point(&self, index: usize) -> Option<Point> {
        (index < self.len.get())
            .then(|| self.store.borrow().get(self.start.get() + index).copied())
            .flatten()
    }
}

impl Class for SliceQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for SliceQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.id.get()
    }

    unsafe fn getPointCount(&self) -> int32 {
        self.len.get() as int32
    }

    unsafe fn getPoint(
        &self,
        index: int32,
        sample_offset: *mut int32,
        value: *mut ParamValue,
    ) -> tresult {
        if sample_offset.is_null() || value.is_null() || index < 0 {
            return kInvalidArgument;
        }
        let Some(point) = self.point(index as usize) else {
            return kResultFalse;
        };
        unsafe {
            *sample_offset = point.offset;
            *value = point.value;
        }
        kResultOk
    }

    /// The host's changes are the host's to write. A plugin adding a point to
    /// one would be writing into another parameter's run.
    unsafe fn addPoint(
        &self,
        _sample_offset: int32,
        _value: ParamValue,
        _index: *mut int32,
    ) -> tresult {
        kResultFalse
    }
}

/// The `IParameterChanges` a `process` call is handed, with one budget of
/// points shared by every parameter.
///
/// Shared rather than a fixed number per parameter because the caller's
/// stream decides how the points fall: eight parameters moving a point per
/// sample need four thousand each, and the same budget split evenly across
/// every queue the list could open would be tens of megabytes. Points
/// are appended as they come and sorted into runs by [`finish`][Self::finish],
/// which is what lets one parameter's points be contiguous without knowing
/// ahead of time how many it will get.
pub struct InputChanges {
    store: Store,
    queues: Vec<ComWrapper<SliceQueue>>,
    used: Cell<usize>,
    overflowed: Cell<bool>,
}

impl InputChanges {
    /// `max_params` distinct parameters and `max_points` points among them,
    /// per call. Both are hard limits from here on.
    pub fn new(max_params: usize, max_points: usize) -> ComWrapper<InputChanges> {
        let store: Store = Rc::new(RefCell::new(Vec::with_capacity(max_points)));
        ComWrapper::new(InputChanges {
            queues: (0..max_params)
                .map(|_| {
                    ComWrapper::new(SliceQueue {
                        id: Cell::new(0),
                        start: Cell::new(0),
                        len: Cell::new(0),
                        store: Rc::clone(&store),
                    })
                })
                .collect(),
            store,
            used: Cell::new(0),
            overflowed: Cell::new(false),
        })
    }

    pub fn clear(&self) {
        self.store.borrow_mut().clear();
        self.used.set(0);
        self.overflowed.set(false);
    }

    pub fn overflowed(&self) -> bool {
        self.overflowed.get()
    }

    /// Record `value` (normalized) for `id` at `sample_offset`, after every
    /// point already recorded for it. Returns false, and remembers it, when
    /// the budget is spent.
    pub fn add_point(&self, id: ParamID, sample_offset: int32, value: ParamValue) -> bool {
        self.add_input(id, sample_offset, value, false)
    }

    // The most recent source of a parameter value wins even within one block.
    pub fn pedal_down(&self, id: ParamID, previous: bool) -> bool {
        self.store
            .borrow()
            .iter()
            .rev()
            .find(|p| p.id == id)
            .map_or(previous, |p| p.pedal_down)
    }

    pub fn add_input(
        &self,
        id: ParamID,
        sample_offset: int32,
        value: ParamValue,
        pedal_down: bool,
    ) -> bool {
        let mut store = self.store.borrow_mut();
        if store.len() == store.capacity() {
            self.overflowed.set(true);
            return false;
        }
        let seq = store.len() as u32;
        store.push(Point {
            pedal_down,
            id,
            seq,
            offset: sample_offset,
            value,
        });
        true
    }

    /// Sort what was recorded into one run per parameter, in the order each
    /// run's points arrived, and open a queue on each.
    ///
    /// An unstable sort on a key no two points share, so it is exact and
    /// needs no scratch memory.
    pub fn finish(&self) {
        let mut store = self.store.borrow_mut();
        store.sort_unstable_by_key(|point| (point.id, point.seq));
        let mut used = 0;
        let mut start = 0;
        for points in store.chunk_by(|left, right| left.id == right.id) {
            let Some(queue) = self.queues.get(used) else {
                self.overflowed.set(true);
                break;
            };
            queue.id.set(points[0].id);
            queue.start.set(start);
            queue.len.set(points.len());
            start += points.len();
            used += 1;
        }
        self.used.set(used);
    }

    /// Every point, parameter by parameter, as the plugin will read them.
    #[cfg(test)]
    pub fn points(&self) -> Vec<(ParamID, int32, ParamValue)> {
        let mut out = Vec::new();
        for queue in &self.queues[..self.used.get()] {
            for index in 0..queue.len.get() {
                let point = queue.point(index).expect("inside the run");
                out.push((queue.id.get(), point.offset, point.value));
            }
        }
        out
    }

    pub fn for_each_last(&self, mut apply: impl FnMut(ParamID, ParamValue, bool)) {
        for queue in &self.queues[..self.used.get()] {
            if let Some(point) = queue.len.get().checked_sub(1).and_then(|i| queue.point(i)) {
                apply(queue.id.get(), point.value, point.pedal_down);
            }
        }
    }
}

impl Class for InputChanges {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for InputChanges {
    unsafe fn getParameterCount(&self) -> int32 {
        self.used.get() as int32
    }

    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        if index < 0 || index as usize >= self.used.get() {
            return std::ptr::null_mut();
        }
        self.queues[index as usize]
            .as_com_ref::<IParamValueQueue>()
            .map_or(std::ptr::null_mut(), |r| r.as_ptr())
    }

    /// See [`SliceQueue::addPoint`].
    unsafe fn addParameterData(
        &self,
        _id: *const ParamID,
        _index: *mut int32,
    ) -> *mut IParamValueQueue {
        std::ptr::null_mut()
    }
}

/// The `IEventList` handed to `process`, in both directions.
pub struct EventList {
    events: RefCell<Vec<Event>>,
    overflowed: Cell<bool>,
}

impl EventList {
    pub fn new(capacity: usize) -> ComWrapper<EventList> {
        ComWrapper::new(EventList {
            events: RefCell::new(Vec::with_capacity(capacity)),
            overflowed: Cell::new(false),
        })
    }

    pub fn clear(&self) {
        self.events.borrow_mut().clear();
        self.overflowed.set(false);
    }

    pub fn overflowed(&self) -> bool {
        self.overflowed.get()
    }

    /// Returns false if the pre-allocated capacity is full.
    pub fn push(&self, event: Event) -> bool {
        let mut events = self.events.borrow_mut();
        if events.len() == events.capacity() {
            self.overflowed.set(true);
            return false;
        }
        events.push(event);
        true
    }

    pub fn len(&self) -> usize {
        self.events.borrow().len()
    }

    pub fn get(&self, index: usize) -> Option<Event> {
        self.events.borrow().get(index).copied()
    }
}

impl Class for EventList {
    type Interfaces = (IEventList,);
}

impl IEventListTrait for EventList {
    unsafe fn getEventCount(&self) -> int32 {
        self.events.borrow().len() as int32
    }

    unsafe fn getEvent(&self, index: int32, e: *mut Event) -> tresult {
        if e.is_null() || index < 0 {
            return kInvalidArgument;
        }
        let events = self.events.borrow();
        let Some(&event) = events.get(index as usize) else {
            return kResultFalse;
        };
        unsafe { *e = event };
        kResultOk
    }

    unsafe fn addEvent(&self, e: *mut Event) -> tresult {
        if e.is_null() {
            return kInvalidArgument;
        }
        if self.push(unsafe { *e }) {
            kResultOk
        } else {
            kResultFalse
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_group_points_by_parameter() {
        let changes = ParameterChanges::new(4, 8);
        assert!(changes.add_point(7, 0, 0.25));
        assert!(changes.add_point(9, 0, 0.5));
        assert!(changes.add_point(7, 32, 0.75));

        unsafe {
            assert_eq!(changes.getParameterCount(), 2);
        }
        let points = changes.points();
        assert_eq!(points.len(), 3);
        assert_eq!(points.iter().filter(|(id, _, _)| *id == 7).count(), 2);
    }

    #[test]
    fn clear_makes_queues_reusable_without_allocating() {
        let changes = ParameterChanges::new(2, 2);
        changes.add_point(1, 0, 0.0);
        changes.add_point(2, 0, 0.0);
        changes.clear();
        assert!(changes.add_point(3, 0, 1.0));
        unsafe { assert_eq!(changes.getParameterCount(), 1) };
    }

    #[test]
    fn exceeding_the_pool_drops_rather_than_allocating() {
        let changes = ParameterChanges::new(1, 1);
        assert!(changes.add_point(1, 0, 0.0));
        // Second point for the same parameter: point capacity exhausted.
        assert!(!changes.add_point(1, 1, 0.0));
        assert!(changes.overflowed());
        changes.clear();
        assert!(!changes.overflowed());
        assert!(changes.add_point(1, 0, 0.0));
        // Second parameter: queue pool exhausted.
        assert!(!changes.add_point(2, 0, 0.0));
        assert!(changes.overflowed());
    }

    /// Points for several parameters, interleaved in time, reach the plugin as
    /// one queue each with every point in the order it arrived.
    #[test]
    fn input_points_are_sorted_into_one_run_per_parameter() {
        let changes = InputChanges::new(4, 8);
        assert!(changes.add_point(9, 0, 0.1));
        assert!(changes.add_point(7, 0, 0.2));
        assert!(changes.add_point(9, 16, 0.3));
        assert!(changes.add_point(7, 16, 0.4));
        assert!(changes.add_point(9, 16, 0.2));
        assert!(changes.add_point(9, 32, 0.5));
        changes.finish();
        unsafe { assert_eq!(changes.getParameterCount(), 2) };
        assert_eq!(
            changes.points(),
            vec![
                (7, 0, 0.2),
                (7, 16, 0.4),
                (9, 0, 0.1),
                (9, 16, 0.3),
                (9, 16, 0.2),
                (9, 32, 0.5)
            ]
        );
    }

    /// The point budget is one pool: a single parameter may use all of it,
    /// and a point past it is dropped and remembered rather than allocated.
    #[test]
    fn the_input_point_budget_is_shared_and_never_grows() {
        let changes = InputChanges::new(2, 3);
        for offset in 0..3 {
            assert!(changes.add_point(1, offset, 0.0));
        }
        assert!(!changes.add_point(2, 3, 0.0));
        assert!(changes.overflowed());
        changes.clear();
        assert!(!changes.overflowed());
        for id in 1..=3 {
            assert!(changes.add_point(id, 0, 0.0));
        }
        changes.finish();
        assert!(changes.overflowed(), "three parameters, two queues");
    }

    #[test]
    fn event_list_respects_its_capacity() {
        let list = EventList::new(1);
        let event: Event = unsafe { std::mem::zeroed() };
        assert!(list.push(event));
        assert!(!list.push(event));
        assert!(list.overflowed());
        list.clear();
        assert!(!list.overflowed());
        assert!(list.push(event));
    }
}
