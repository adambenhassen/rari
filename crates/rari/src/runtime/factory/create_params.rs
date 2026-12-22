use std::sync::Once;

use deno_core::{
    JsRuntime, RuntimeOptions,
    v8::{CreateParams, V8, cppgc},
};

use crate::runtime::{JsHeapLimit, factory::V8RuntimeInitGuard};

static V8_READY: Once = Once::new();

pub fn runtime_create_params(
    _init_guard: &V8RuntimeInitGuard,
    heap_limit: Option<JsHeapLimit>,
) -> CreateParams {
    V8_READY.call_once(|| {
        let _ = JsRuntime::new(RuntimeOptions { extensions: vec![], ..Default::default() });
    });

    let platform = V8::get_current_platform();
    let heap = cppgc::Heap::create(platform, cppgc::HeapCreateParams::default());
    let create_params = CreateParams::default().cpp_heap(heap);
    match heap_limit {
        Some(limit) => create_params.heap_limits(0, limit.bytes()),
        None => create_params,
    }
}
