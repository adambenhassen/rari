use std::{ffi::c_void, ptr, sync::Arc, time::Instant};

use deno_core::{JsRuntime, v8};
use parking_lot::Mutex;

use super::interface::V8HeapMetrics;
use crate::runtime::JsHeapLimit;

#[derive(Default)]
pub(super) struct V8HeapMetricsState {
    snapshot: Mutex<Option<V8HeapMetrics>>,
}

impl V8HeapMetricsState {
    pub(super) fn snapshot(&self) -> Option<V8HeapMetrics> {
        *self.snapshot.lock()
    }

    fn record_heap_statistics(&self, statistics: &v8::HeapStatistics) {
        let mut snapshot = self.snapshot.lock();
        write_heap_statistics(snapshot.get_or_insert_with(V8HeapMetrics::default), statistics);
    }

    fn record_gc_epilogue(&self, statistics: &v8::HeapStatistics, started_at: Option<Instant>) {
        let mut snapshot = self.snapshot.lock();
        let snapshot = snapshot.get_or_insert_with(V8HeapMetrics::default);
        write_heap_statistics(snapshot, statistics);
        snapshot.gc_count = snapshot.gc_count.wrapping_add(1);
        if let Some(started_at) = started_at {
            let pause_nanos = u64::try_from(started_at.elapsed().as_nanos()).unwrap_or(u64::MAX);
            snapshot.gc_pause_nanos = snapshot.gc_pause_nanos.wrapping_add(pause_nanos);
        }
    }
}

fn write_heap_statistics(snapshot: &mut V8HeapMetrics, statistics: &v8::HeapStatistics) {
    snapshot.used_bytes = statistics.used_heap_size();
    snapshot.committed_bytes = statistics.total_heap_size();
    snapshot.limit_bytes = statistics.heap_size_limit();
    snapshot.external_bytes = statistics.external_memory();
}

struct GcCallbackState {
    metrics: Arc<V8HeapMetricsState>,
    started_at: Option<Instant>,
}

const COUNTED_GC_TYPE_LIST: [v8::GCType; 3] = [
    v8::GCType::kGCTypeScavenge,
    v8::GCType::kGCTypeMinorMarkSweep,
    v8::GCType::kGCTypeMarkSweepCompact,
];

fn is_counted_gc_type(gc_type: v8::GCType) -> bool {
    COUNTED_GC_TYPE_LIST.contains(&gc_type)
}

fn counted_gc_types() -> v8::GCType {
    COUNTED_GC_TYPE_LIST[1..]
        .iter()
        .copied()
        .fold(COUNTED_GC_TYPE_LIST[0], |mask, gc_type| mask | gc_type)
}

#[expect(
    clippy::print_stderr,
    reason = "The process must log before V8 terminates on heap exhaustion"
)]
pub(super) fn configure_heap_metrics(
    runtime: &mut JsRuntime,
    metrics: Arc<V8HeapMetricsState>,
    heap_limit: Option<JsHeapLimit>,
) {
    let statistics = runtime.v8_isolate().get_heap_statistics();
    metrics.record_heap_statistics(&statistics);

    let isolate = runtime.v8_isolate();
    isolate.set_slot(GcCallbackState { metrics, started_at: None });
    isolate.add_gc_prologue_callback(gc_prologue_callback, ptr::null_mut(), counted_gc_types());
    isolate.add_gc_epilogue_callback(gc_epilogue_callback, ptr::null_mut(), counted_gc_types());

    if let Some(heap_limit) = heap_limit {
        let heap_limit_mib = heap_limit.mebibytes();
        runtime.add_near_heap_limit_callback(move |current_limit, _initial_limit| {
            eprintln!("[rari] JS heap limit was reached: {heap_limit_mib} MiB");
            current_limit
        });
    }
}

unsafe extern "C" fn gc_prologue_callback(
    isolate_ptr: v8::UnsafeRawIsolatePtr,
    gc_type: v8::GCType,
    _flags: v8::GCCallbackFlags,
    _data: *mut c_void,
) {
    if !is_counted_gc_type(gc_type) {
        return;
    }
    // SAFETY: V8 invokes the callback with the live isolate that registered it.
    let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr_unchecked(isolate_ptr) };
    if let Some(callback_state) = isolate.get_slot_mut::<GcCallbackState>() {
        callback_state.started_at = Some(Instant::now());
    }
}

unsafe extern "C" fn gc_epilogue_callback(
    isolate_ptr: v8::UnsafeRawIsolatePtr,
    gc_type: v8::GCType,
    _flags: v8::GCCallbackFlags,
    _data: *mut c_void,
) {
    if !is_counted_gc_type(gc_type) {
        return;
    }
    // SAFETY: V8 invokes the callback with the live isolate that registered it.
    let mut isolate = unsafe { v8::Isolate::from_raw_isolate_ptr_unchecked(isolate_ptr) };
    let statistics = isolate.get_heap_statistics();
    let Some(callback_state) = isolate.get_slot_mut::<GcCallbackState>() else {
        return;
    };
    callback_state.metrics.record_gc_epilogue(&statistics, callback_state.started_at.take());
}

#[cfg(test)]
mod tests {
    use std::{ptr, sync::Arc};

    use deno_core::{
        RuntimeOptions,
        v8::{self, GCType},
    };

    use super::{V8HeapMetricsState, configure_heap_metrics, gc_epilogue_callback};
    use crate::runtime::factory::initialize_js_runtime;

    #[test]
    fn default_state_has_no_snapshot() {
        assert!(V8HeapMetricsState::default().snapshot().is_none());
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "configure_heap_metrics records a snapshot before its callback is tested"
    )]
    fn gc_epilogue_increments_the_count_once_per_collection() {
        let metrics = Arc::new(V8HeapMetricsState::default());
        let mut runtime = initialize_js_runtime(|_| RuntimeOptions::default());
        configure_heap_metrics(&mut runtime, Arc::clone(&metrics), None);

        let before = metrics.snapshot().expect("configuration records the first snapshot").gc_count;
        // SAFETY: the isolate remains alive until the callback returns.
        let isolate_ptr = unsafe { runtime.v8_isolate().as_raw_isolate_ptr() };
        // SAFETY: this invokes one registered epilogue with the live isolate and a valid GC type.
        unsafe {
            gc_epilogue_callback(
                isolate_ptr,
                GCType::kGCTypeMarkSweepCompact,
                v8::GCCallbackFlags::kNoGCCallbackFlags,
                ptr::null_mut(),
            );
        }
        let after = metrics.snapshot().expect("GC epilogue preserves the snapshot").gc_count;

        assert_eq!(after, before + 1, "one full collection should run one counted epilogue");
    }
}
