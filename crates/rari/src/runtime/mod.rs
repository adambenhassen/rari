use std::{env, future::Future, num::NonZeroUsize, sync::Arc};

use rari_error::RariError;
use rustc_hash::FxHashMap;
use serde_json::Value;
use tokio::sync::mpsc::{Sender, UnboundedReceiver};

pub(crate) mod cpu_profiler;
pub mod ext;
pub mod factory;
pub mod module_loader;
pub mod ops;
pub mod transpile;

use factory::{JsRuntimePool, PooledRuntime};

use crate::server::{
    document::metadata,
    middleware::request_context::{RequestContext, RequestDataAccessScope},
    routing::types::ParamValue,
};

pub const DEFAULT_JS_POOL_SIZE: usize = 1;
pub(crate) const JS_HEAP_LIMIT_ENV: &str = "RARI_JS_HEAP_LIMIT_MB";
const MEBIBYTE: usize = 1024 * 1024;

/// A validated whole-MiB limit for a V8 runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct JsHeapLimit(NonZeroUsize);

impl JsHeapLimit {
    pub(crate) const fn mebibytes(self) -> usize {
        self.0.get()
    }

    pub(crate) const fn bytes(self) -> usize {
        self.0.get() * MEBIBYTE
    }
}

pub struct JsExecutionRuntime {
    pool: Arc<JsRuntimePool>,
}

impl Default for JsExecutionRuntime {
    fn default() -> Self {
        Self::new(None)
    }
}

fn parse_string_array_value(value: &Value) -> Vec<String> {
    if let Some(items) = value.as_array() {
        return items.iter().filter_map(|item| item.as_str().map(ToString::to_string)).collect();
    }

    if let Some(text) = value.as_str() {
        return serde_json::from_str(text).unwrap_or_default();
    }

    Vec::new()
}

fn pool_size_from_env() -> usize {
    env::var("RARI_JS_POOL_SIZE")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(DEFAULT_JS_POOL_SIZE)
}

fn parse_js_heap_limit_mb(value: &str) -> Result<JsHeapLimit, RariError> {
    let invalid = || {
        RariError::configuration(format!(
            "{JS_HEAP_LIMIT_ENV} value {value:?} must be a positive whole number of MiB"
        ))
    };
    let too_large = || {
        RariError::configuration(format!(
            "{JS_HEAP_LIMIT_ENV} value {value:?} is too large to represent as a byte limit"
        ))
    };
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    let mebibytes = value.parse::<usize>().map_err(|_| too_large())?;
    let mebibytes = NonZeroUsize::new(mebibytes).ok_or_else(invalid)?;
    mebibytes.get().checked_mul(MEBIBYTE).ok_or_else(too_large)?;
    Ok(JsHeapLimit(mebibytes))
}

pub(crate) fn js_heap_limit_from_env() -> Result<Option<JsHeapLimit>, RariError> {
    match env::var(JS_HEAP_LIMIT_ENV) {
        Ok(value) => parse_js_heap_limit_mb(&value).map(Some),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(RariError::configuration(format!(
            "{JS_HEAP_LIMIT_ENV} must be a positive whole number of MiB"
        ))),
    }
}

#[expect(clippy::missing_errors_doc)]
impl JsExecutionRuntime {
    #[expect(
        clippy::expect_used,
        reason = "The existing infallible constructor must fail fast on invalid configuration"
    )]
    pub fn new(env_vars: Option<FxHashMap<String, String>>) -> Self {
        Self::try_with_pool_size(env_vars, pool_size_from_env())
            .expect("invalid RARI_JS_HEAP_LIMIT_MB prevents runtime startup")
    }

    #[expect(
        clippy::expect_used,
        reason = "The existing infallible constructor must fail fast on invalid configuration"
    )]
    pub fn with_pool_size(env_vars: Option<FxHashMap<String, String>>, pool_size: usize) -> Self {
        Self::try_with_pool_size(env_vars, pool_size)
            .expect("invalid RARI_JS_HEAP_LIMIT_MB prevents runtime startup")
    }

    pub(crate) fn try_with_pool_size(
        env_vars: Option<FxHashMap<String, String>>,
        pool_size: usize,
    ) -> Result<Self, RariError> {
        let pool_size = pool_size.max(1);
        let pool = JsRuntimePool::new(pool_size, env_vars)?;

        Ok(Self { pool })
    }

    #[cfg(test)]
    #[expect(clippy::expect_used, reason = "The test pool uses valid fixed limits")]
    pub(crate) fn with_pool_size_and_heap_limit(
        env_vars: Option<FxHashMap<String, String>>,
        pool_size: usize,
        heap_limit: Option<JsHeapLimit>,
    ) -> Self {
        let pool = JsRuntimePool::with_heap_limit(pool_size.max(1), env_vars, heap_limit)
            .expect("test JS runtime pool construction should succeed");
        Self { pool }
    }

    pub fn pool(&self) -> &Arc<JsRuntimePool> {
        &self.pool
    }

    pub fn pool_size(&self) -> usize {
        self.pool.size()
    }

    pub fn v8_heap_metrics(&self) -> Vec<(usize, factory::V8HeapMetrics)> {
        self.pool.v8_heap_metrics()
    }

    pub fn set_setup_mode(&self, on: bool) {
        self.pool.set_setup_mode(on);
    }

    pub fn set_post_rebuild_hook(&self, hook: factory::PostRebuildHook) {
        self.pool.set_post_rebuild_hook(hook);
    }

    pub async fn pick_runtime(&self) -> Result<PooledRuntime, RariError> {
        self.pool.pick_runtime().await
    }

    pub async fn pick_runtime_for_streaming(
        &self,
    ) -> Result<(PooledRuntime, factory::StreamingSlotGuard), RariError> {
        self.pool.pick_runtime_for_streaming().await
    }

    pub fn stream_load_at(&self, idx: usize) -> usize {
        self.pool.stream_load_at(idx)
    }

    pub async fn execute_script(
        &self,
        script_name: String,
        script_code: String,
    ) -> Result<Value, RariError> {
        self.pool.execute_script(script_name, script_code).await
    }

    pub async fn execute_script_batch(
        self: &Arc<Self>,
        scripts: Vec<(String, String)>,
    ) -> UnboundedReceiver<(usize, Result<Value, RariError>)> {
        self.pool.execute_script_batch(scripts).await
    }

    pub async fn execute_script_for_streaming(
        &self,
        stream_id: String,
        script_name: String,
        script_code: String,
        chunk_sender: Sender<Result<Vec<u8>, RariError>>,
    ) -> Result<(), RariError> {
        let (handle, _stream_lease) = self.pool.pick_runtime_for_streaming().await?;
        handle.execute_script_for_streaming(stream_id, script_name, script_code, chunk_sender).await
    }

    pub async fn collect_metadata(
        self: &Arc<Self>,
        request_context: Option<Arc<RequestContext>>,
        layout_paths: Vec<String>,
        page_path: String,
        params: FxHashMap<String, ParamValue>,
        search_params: FxHashMap<String, Vec<String>>,
        page_props: Value,
    ) -> Result<Value, RariError> {
        let data = serde_json::json!({
            "layoutPaths": layout_paths,
            "pagePath": page_path,
            "params": params,
            "searchParams": search_params,
            "pageProps": page_props,
        });

        let data_json =
            serde_json::to_string(&data).map_err(|e| RariError::serialization(e.to_string()))?;

        let script = format!(
            r"(async function() {{
                const data = {data_json};
                let hasDynamicMetadata = false;
                for (const path of [...data.layoutPaths, data.pagePath]) {{
                    const key = path.replace(/^file:\/\/.*\/app\//, 'app/').replace(/\.js$/, '');
                    let module = globalThis['~rsc']?.modules?.[key];
                    if (Object.prototype.toString.call(module) !== '[object Module]') {{
                        module = await import(path);
                    }}
                    if ('generateMetadata' in module) hasDynamicMetadata = true;
                }}
                const metadata = await globalThis['~rari'].metadataCollector.collect(
                    data.layoutPaths,
                    data.pagePath,
                    data.params,
                    data.searchParams,
                    data.pageProps
                );
                return {{ metadata, hasDynamicMetadata }};
            }})()"
        );

        let metadata_context = request_context.clone();
        let metadata_result = if let Some(request_context) = request_context.as_ref() {
            self.execute_script_with_request_context(
                Arc::clone(request_context),
                RequestDataAccessScope::Metadata,
                "collect_metadata".to_string(),
                script,
            )
            .await?
        } else {
            self.execute_script("collect_metadata".to_string(), script).await?
        };

        let metadata_array =
            metadata_result.get("metadata").and_then(Value::as_array).ok_or_else(|| {
                RariError::serialization("Expected metadata list to be an array".to_string())
            })?;
        if let Some(context) = metadata_context {
            context.set_has_dynamic_metadata(
                metadata_result.get("hasDynamicMetadata").and_then(Value::as_bool).unwrap_or(true),
            );
        }

        let mut merged_metadata = serde_json::json!({});
        for metadata_item in metadata_array {
            merged_metadata = metadata::merge_metadata(&merged_metadata, metadata_item);
        }

        metadata::finalize_metadata(&mut merged_metadata);

        Ok(merged_metadata)
    }

    pub async fn collect_page_cache_tags(&self) -> Result<Vec<String>, RariError> {
        const SCRIPT: &str = r"(() => {
            const tags = new Set(
                globalThis['~rari']?.pageCacheTags ? [...globalThis['~rari'].pageCacheTags] : [],
            );
            const fromRegistry = globalThis.__rariGetActiveUseCacheTags?.() ?? [];
            for (const tag of fromRegistry)
                tags.add(tag);
            return [...tags];
        })()";

        let result =
            self.execute_script("collect_page_cache_tags".to_string(), SCRIPT.to_string()).await?;

        Ok(parse_string_array_value(&result))
    }

    pub async fn is_dynamic_render(&self) -> Result<bool, RariError> {
        const SCRIPT: &str = "((globalThis['~rari']?.useCacheDynamicDepth ?? 0) > 0)";

        let result =
            self.execute_script("is_dynamic_render".to_string(), SCRIPT.to_string()).await?;

        Ok(result.as_bool().unwrap_or(false))
    }

    pub async fn execute_function(
        &self,
        function_name: &str,
        args: Vec<Value>,
    ) -> Result<Value, RariError> {
        self.pool.execute_function(function_name, args).await
    }

    pub async fn load_and_evaluate_module(&self, specifier: &str) -> Result<(), RariError> {
        self.pool.broadcast_load_and_evaluate_module(specifier).await
    }

    pub async fn broadcast_script(
        &self,
        script_name: &str,
        script_code: &str,
    ) -> Result<(), RariError> {
        self.pool.broadcast_script(script_name, script_code).await
    }

    pub async fn broadcast_script_results(
        &self,
        script_name: &str,
        script_code: &str,
    ) -> Result<Vec<Value>, RariError> {
        self.pool.broadcast_script_results(script_name, script_code).await
    }

    pub async fn add_module_to_loader(
        &self,
        specifier: &str,
        code: String,
    ) -> Result<(), RariError> {
        self.pool.broadcast_add_module_to_loader(specifier, &code).await
    }

    pub async fn clear_module_loader_caches(&self, component_id: &str) -> Result<(), RariError> {
        self.pool.broadcast_clear_module_loader_caches(component_id).await
    }

    pub async fn invalidate_component(&self, component_id: &str) -> Result<(), RariError> {
        match self.pool.invalidate_component_all(component_id).await {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::error!("Failed to invalidate component {}: {}", component_id, e);
                Err(RariError::js_runtime(format!(
                    "Failed to invalidate component {component_id}: {e}"
                )))
            }
        }
    }

    pub async fn load_component_code(
        &self,
        component_id: &str,
        component_code: &str,
    ) -> Result<(), RariError> {
        self.pool.load_component_code_all(component_id, component_code).await
    }

    pub async fn execute_script_with_request_context(
        self: &Arc<Self>,
        request_context: Arc<RequestContext>,
        access_scope: RequestDataAccessScope,
        script_name: String,
        script_code: String,
    ) -> Result<Value, RariError> {
        self.pool
            .with_request_context_scoped(request_context, access_scope, move |runtime| async move {
                runtime.execute_script(script_name, script_code).await
            })
            .await
    }

    pub async fn with_request_context<F, Fut, T>(
        self: &Arc<Self>,
        request_context: Arc<RequestContext>,
        operation: F,
    ) -> Result<T, RariError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<dyn factory::JsRuntimeInterface>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, RariError>> + Send + 'static,
    {
        self.pool.with_request_context(request_context, operation).await
    }

    pub async fn with_request_context_scoped<F, Fut, T>(
        self: &Arc<Self>,
        request_context: Arc<RequestContext>,
        access_scope: RequestDataAccessScope,
        operation: F,
    ) -> Result<T, RariError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<dyn factory::JsRuntimeInterface>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, RariError>> + Send + 'static,
    {
        self.pool.with_request_context_scoped(request_context, access_scope, operation).await
    }

    pub async fn acquire_request_runtime(
        self: &Arc<Self>,
        request_context: Arc<RequestContext>,
    ) -> Result<factory::LeasedRequestRuntime, RariError> {
        self.pool.acquire_request_runtime(request_context).await
    }
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use std::{
        env,
        future::pending,
        io,
        process::{Command, Stdio},
        sync::Arc,
        thread,
        time::{Duration, Instant},
    };

    use axum::{Router, http::StatusCode, routing::get, serve};
    use rari_error::RariError;
    use reqwest::get as request_get;
    use tokio::{net::TcpListener, sync::mpsc, time::Instant as TokioInstant};
    use tracing::subscriber::set_global_default;

    use super::{JsExecutionRuntime, factory::utils::v8::run_event_loop_until_settled};

    const MIB: usize = 1024 * 1024;

    #[test]
    fn js_heap_limit_requires_a_positive_whole_number_of_mebibytes() {
        let heap_limit = super::parse_js_heap_limit_mb("128").expect("valid heap limit");
        assert_eq!(heap_limit.mebibytes(), 128);
        assert_eq!(heap_limit.bytes(), 128 * MIB);

        for value in ["0", "-1", "abc"] {
            let error = super::parse_js_heap_limit_mb(value).expect_err("invalid heap limit");
            assert!(error.to_string().contains("RARI_JS_HEAP_LIMIT_MB"));
            assert!(error.to_string().contains(value));
        }

        for value in [u64::MAX.to_string(), (1_u64 << 44).to_string()] {
            let error = super::parse_js_heap_limit_mb(&value).expect_err("oversized heap limit");
            assert!(error.to_string().contains("too large"), "unexpected error: {error}");
            assert!(error.to_string().contains(&value), "error did not echo {value}: {error}");
        }
    }

    #[test]
    fn invalid_heap_limit_environment_refuses_runtime_pool_startup() -> Result<(), String> {
        const CHILD_VALUE: &str = "RARI_TEST_INVALID_JS_HEAP_LIMIT_VALUE";
        if let Ok(value) = env::var(CHILD_VALUE) {
            let Err(error) = JsExecutionRuntime::try_with_pool_size(None, 1) else {
                return Err(format!("runtime pool accepted invalid heap limit {value:?}"));
            };
            if !error.to_string().contains("RARI_JS_HEAP_LIMIT_MB") {
                return Err(format!("heap limit error did not name the variable: {error}"));
            }
            return Ok(());
        }

        for value in ["0", "-1", "abc"] {
            let output = Command::new(env::current_exe().expect("test executable path"))
                .args([
                    "--exact",
                    "runtime::tests::invalid_heap_limit_environment_refuses_runtime_pool_startup",
                    "--nocapture",
                ])
                .env(CHILD_VALUE, value)
                .env(super::JS_HEAP_LIMIT_ENV, value)
                .output()
                .expect("invalid heap limit child should start");
            assert!(
                output.status.success(),
                "runtime pool accepted {value:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn js_heap_limit_is_exported_and_unset_keeps_the_default() {
        let default_runtime = JsExecutionRuntime::with_pool_size_and_heap_limit(None, 1, None);
        default_runtime
            .execute_script("default_heap_limit_ready".into(), "0".into())
            .await
            .expect("uncapped runtime should start");
        let default_limit = default_runtime.v8_heap_metrics()[0].1.limit_bytes;

        let heap_limit = super::parse_js_heap_limit_mb("128").expect("valid heap limit");
        let expected_limit = heap_limit.bytes();
        let capped_runtime =
            JsExecutionRuntime::with_pool_size_and_heap_limit(None, 1, Some(heap_limit));
        capped_runtime
            .execute_script("capped_heap_limit_ready".into(), "0".into())
            .await
            .expect("capped runtime should start");
        let metrics = capped_runtime.v8_heap_metrics();
        assert_eq!(metrics.len(), 1);
        let reported_limit = metrics[0].1.limit_bytes;
        assert!(
            reported_limit.abs_diff(expected_limit) <= expected_limit / 20,
            "reported heap limit {reported_limit} is not within 5% of {expected_limit}"
        );
        assert!(default_limit > reported_limit, "uncapped V8 default should exceed the cap");
    }

    #[tokio::test]
    async fn unretained_js_allocations_trigger_garbage_collection_under_the_cap() {
        let heap_limit = super::parse_js_heap_limit_mb("128").expect("valid heap limit");
        let runtime =
            Arc::new(JsExecutionRuntime::with_pool_size_and_heap_limit(None, 1, Some(heap_limit)));
        runtime
            .execute_script("allocation_gc_baseline".into(), "0".into())
            .await
            .expect("runtime initialization should complete before taking the GC baseline");
        let initial_metrics = runtime.v8_heap_metrics()[0].1;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind fixture route");
        let address = listener.local_addr().expect("read fixture route address");
        let route_runtime = Arc::clone(&runtime);
        let app = Router::new().route(
            "/allocation-fixture",
            get(move || {
                let runtime = Arc::clone(&route_runtime);
                async move {
                    let result = runtime
                        .execute_script(
                            "unretained_heap_allocations".into(),
                            "(() => { \
                                for (let round = 0; round < 12; round++) { \
                                    let batch = new Array(200_000); \
                                    for (let i = 0; i < batch.length; i++) { \
                                        batch[i] = { value: `${round}:${i}:${'x'.repeat(64)}` }; \
                                    } \
                                    batch = null; \
                                } \
                                return 200; \
                            })()"
                                .into(),
                        )
                        .await
                        .expect("unretained allocations should complete under the heap cap");
                    if result.as_u64() == Some(200) {
                        StatusCode::OK
                    } else {
                        StatusCode::INTERNAL_SERVER_ERROR
                    }
                }
            }),
        );
        let server = tokio::spawn(async move {
            serve(listener, app).await.expect("fixture route server should stay healthy");
        });
        for request_number in 0..3 {
            let response = request_get(format!("http://{address}/allocation-fixture"))
                .await
                .expect("allocation fixture request should succeed");
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "allocation request {request_number} should return 200",
            );
        }
        server.abort();

        let metrics = runtime.v8_heap_metrics();
        assert!(
            metrics[0].1.gc_count > initial_metrics.gc_count,
            "GC count did not increase after the allocation requests",
        );
        assert!(
            metrics[0].1.gc_pause_nanos > initial_metrics.gc_pause_nanos,
            "GC pause time did not increase after the allocation requests",
        );
    }

    #[tokio::test]
    async fn js_heap_limit_process_exits_nonzero_with_a_limit_message() -> Result<(), String> {
        const CHILD_FLAG: &str = "RARI_TEST_JS_HEAP_LIMIT_CHILD";

        if env::var_os(CHILD_FLAG).is_some() {
            let heap_limit = super::parse_js_heap_limit_mb("64").expect("valid heap limit");
            let runtime =
                JsExecutionRuntime::with_pool_size_and_heap_limit(None, 1, Some(heap_limit));
            let result = runtime
                .execute_script(
                    "retain_until_heap_limit".into(),
                    "globalThis.__retained = Array.from({ length: 1_000_000 }, (_, i) => \
                     ({ value: `${i}:${'x'.repeat(128)}` })); 200"
                        .into(),
                )
                .await;
            return Err(format!("retaining objects unexpectedly completed: {result:?}"));
        }

        let mut child = Command::new("sh")
            .args(["-c", "ulimit -c 0; exec \"$@\"", "heap-limit-test"])
            .arg(env::current_exe().expect("test executable path"))
            .args([
                "--exact",
                "runtime::tests::js_heap_limit_process_exits_nonzero_with_a_limit_message",
                "--nocapture",
            ])
            .env(CHILD_FLAG, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("heap limit child should start");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if child.try_wait().expect("child status should be readable").is_some() {
                break;
            }
            if Instant::now() >= deadline {
                child.kill().expect("timed-out child should be killable");
                child.wait().expect("timed-out child should be reaped");
                return Err("heap limit child did not exit within 10 seconds".to_string());
            }
            thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().expect("child output should be readable");
        assert!(!output.status.success(), "heap limit child exited successfully");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("JS heap limit was reached: 64 MiB"),
            "missing heap limit message: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    /// Runs settling calls on a busy event loop, checks each value, and returns the fastest call.
    async fn fastest_settling_call() -> Duration {
        const CALLS: u32 = 20;
        let runtime = JsExecutionRuntime::with_pool_size(None, 1);
        runtime
            .execute_script(
                "keep_event_loop_busy".into(),
                "(async () => { globalThis.__busy = new MessageChannel(); \
                 globalThis.__busy.port1.onmessage = () => {}; })()"
                    .into(),
            )
            .await
            .expect("setup script should run");

        let mut fastest = Duration::MAX;
        for i in 0..CALLS {
            let call_start = Instant::now();
            let value = runtime
                .execute_script(
                    format!("settles_fast_{i}"),
                    format!("(async () => {{ await new Promise((r) => setTimeout(r, 0)); return {i}; }})()"),
                )
                .await
                .expect("async script should run");
            fastest = fastest.min(call_start.elapsed());
            assert_eq!(value.as_u64(), Some(u64::from(i)));
        }
        fastest
    }

    #[tokio::test]
    async fn async_scripts_return_their_values_as_they_settle() {
        fastest_settling_call().await;
    }

    // The polling wait this replaces cost at least 10 ms on every call, so even the fastest
    // call would exceed 8 ms. A stalled shared runner can push every call over that bound, so
    // this wall-clock check runs only with --ignored.
    #[tokio::test]
    #[ignore = "timing-sensitive; run on a quiet machine with --ignored"]
    async fn async_scripts_return_as_soon_as_they_settle() {
        let fastest = fastest_settling_call().await;
        assert!(fastest < Duration::from_millis(8), "fastest call took {fastest:?}");
    }

    // A broadened swallow match would leave this promise pending until the timeout, so the
    // call must fail with the timer's error, not with a timeout.
    #[tokio::test]
    async fn error_thrown_from_a_timer_fails_the_settling_promise() {
        let runtime = JsExecutionRuntime::with_pool_size(None, 1);
        let error = runtime
            .execute_script(
                "throws_from_timer".into(),
                "(async () => { await new Promise((resolve) => { \
                 setTimeout(() => { throw new Error('boom'); }, 0); \
                 }); return 'unreachable'; })()"
                    .into(),
            )
            .await
            .expect_err("an error thrown from a timer should fail the call");
        let message = error.to_string();

        assert!(
            message.contains("Event loop error in promise resolution for 'throws_from_timer'")
                && message.contains("boom"),
            "error should name the thrown error: {message}"
        );
    }

    #[deno_core::op2]
    async fn op_hold_event_loop_open() {
        pending::<()>().await;
    }

    deno_core::extension!(hold_event_loop_open, ops = [op_hold_event_loop_open]);

    // A pending op keeps the event loop from going idle, which is when the old 10 ms poll
    // window would have ended. Paused time makes that window visible as virtual time, so
    // the check does not depend on the machine's speed.
    #[tokio::test(start_paused = true)]
    async fn settled_promise_is_not_delayed_by_a_busy_event_loop() {
        let mut runtime = deno_core::JsRuntime::new(deno_core::RuntimeOptions {
            extensions: vec![hold_event_loop_open::init()],
            ..Default::default()
        });
        let settled = runtime
            .execute_script(
                "settles_while_loop_is_busy",
                "Deno.core.ops.op_hold_event_loop_open(); \
                 (async () => { await null; return 1; })()",
            )
            .expect("setup script should run");

        let start = TokioInstant::now();
        run_event_loop_until_settled(&mut runtime, "settles_while_loop_is_busy", settled, 1_000)
            .await
            .expect("a promise that settles should resolve");
        let waited = start.elapsed();

        assert!(waited < Duration::from_millis(10), "waited {waited:?} for a settled promise");
    }

    #[tokio::test]
    async fn swallowed_event_loop_error_does_not_stop_a_settling_promise() {
        let runtime = JsExecutionRuntime::with_pool_size(None, 1);
        let value = runtime
            .execute_script(
                "swallowed_then_settles".into(),
                "(async () => { let raised = 0; await new Promise((resolve) => { \
                 const step = () => { \
                 if (raised === 3) { resolve(); return; } \
                 raised += 1; \
                 setTimeout(step, 0); \
                 throw new TypeError('Illegal invocation: dispatchEvent'); \
                 }; \
                 setTimeout(step, 0); \
                 }); return 'settled'; })()"
                    .into(),
            )
            .await
            .expect("a promise that settles after swallowed errors should resolve");

        assert_eq!(value.as_str(), Some("settled"));
    }

    struct CapturedLog(Arc<parking_lot::Mutex<Vec<u8>>>);

    impl io::Write for CapturedLog {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // Repeated swallowed errors stay out of the default log until the promise settles, when one
    // warning reports how many there were. The script runs on a pool worker thread, so the
    // subscriber is the process default, and the lines are matched by this test's script name.
    // A bare JsRuntime has no timers, which is why this goes through the pool.
    #[tokio::test]
    async fn swallowed_event_loop_errors_are_logged_once_when_the_promise_settles() {
        let output = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let writer_output = Arc::clone(&output);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(move || CapturedLog(Arc::clone(&writer_output)))
            .finish();
        set_global_default(subscriber).expect("no other test installs a global subscriber");

        let runtime = JsExecutionRuntime::with_pool_size(None, 1);
        let value = runtime
            .execute_script(
                "swallowed_logged_once".into(),
                "(async () => { let raised = 0; await new Promise((resolve) => { \
                 const step = () => { \
                 if (raised === 3) { resolve(); return; } \
                 raised += 1; \
                 setTimeout(step, 0); \
                 throw new TypeError('Illegal invocation: dispatchEvent'); \
                 }; \
                 setTimeout(step, 0); \
                 }); return 'settled'; })()"
                    .into(),
            )
            .await
            .expect("a promise that settles after swallowed errors should resolve");
        assert_eq!(value.as_str(), Some("settled"));

        let bytes = output.lock().clone();
        let log = String::from_utf8_lossy(&bytes);
        let warnings: Vec<&str> = log
            .lines()
            .filter(|line| {
                line.contains("before it settled") && line.contains("swallowed_logged_once")
            })
            .collect();
        assert_eq!(warnings.len(), 1, "expected one settle warning, got: {log}");
        assert!(warnings[0].contains("WARN"), "warning should be at warn: {}", warnings[0]);
        assert!(
            warnings[0].contains("event loop error(s)")
                && warnings[0].contains("Illegal invocation"),
            "warning should carry the count and the last error: {}",
            warnings[0]
        );
    }

    #[tokio::test]
    async fn timeout_names_the_last_swallowed_event_loop_error() {
        let runtime = JsExecutionRuntime::with_pool_size(None, 1);
        let error = runtime
            .execute_script(
                "swallowed_forever".into(),
                "new Promise(() => { const step = () => { setTimeout(step, 0); \
                 throw new TypeError('Illegal invocation: dispatchEvent'); }; \
                 setTimeout(step, 0); })"
                    .into(),
            )
            .await
            .expect_err("a promise that never settles should time out");
        let message = error.to_string();

        assert!(message.contains("Promise resolution timeout"), "unexpected error: {message}");
        assert!(
            message.contains("last swallowed event loop error")
                && message.contains("Illegal invocation: dispatchEvent"),
            "timeout should name the swallowed error: {message}"
        );
        // The error repeats every interval, so the count must exceed one. A missing count parses
        // to 0 and fails the assertion below.
        let swallowed = message
            .split("(swallowed ")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|count| count.parse::<u64>().ok())
            .unwrap_or(0);
        assert!(swallowed > 1, "timeout should count every swallowed error: {message}");
    }

    #[tokio::test]
    async fn never_settling_script_still_times_out() {
        let runtime = JsExecutionRuntime::with_pool_size(None, 1);
        let error = runtime
            .execute_script("never_settles".into(), "new Promise(() => {})".into())
            .await
            .expect_err("a promise that never settles should time out");
        assert!(
            error.to_string().contains("Promise resolution timeout"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn mark_response_unavailable_is_rejected_outside_a_request() {
        let runtime = JsExecutionRuntime::new(None);

        let result = runtime
            .execute_script(
                "response_unavailable_without_request".to_string(),
                "globalThis.markResponseUnavailable()".to_string(),
            )
            .await;

        assert!(result.is_err_and(|error| {
            error
                .to_string()
                .contains("markResponseUnavailable can only be called during a server render")
        }));
    }

    #[tokio::test]
    async fn overlapping_streams_on_one_isolate_start_before_any_finish() {
        let runtime = Arc::new(JsExecutionRuntime::with_pool_size(None, 1));
        let stream_count = 4usize;

        let mut join_handles = Vec::with_capacity(stream_count);

        for i in 0..stream_count {
            let runtime = Arc::clone(&runtime);
            let stream_id = format!("overlap-{i}");
            let (tx, mut rx) = mpsc::channel::<Result<Vec<u8>, RariError>>(8);
            let script = format!(
                r#"(async function() {{
                    const state = globalThis.__rari_overlap_test ??= {{ started: 0, waiters: [] }};
                    state.started += 1;
                    const allStarted = await new Promise((resolve) => {{
                        const timeout = setTimeout(() => resolve(false), 2000);
                        const release = () => {{
                            clearTimeout(timeout);
                            resolve(true);
                        }};
                        if (state.started === {stream_count}) {{
                            for (const wake of state.waiters) wake();
                            state.waiters = [];
                            release();
                        }} else {{
                            state.waiters.push(release);
                        }}
                    }});
                    if (!allStarted) throw new Error("streams did not overlap on one isolate");
                    await Deno.core.ops.op_fizz_chunk("{stream_id}", "chunk-{i}");
                    Deno.core.ops.op_fizz_done("{stream_id}");
                }})()"#
            );

            join_handles.push(tokio::spawn(async move {
                let exec = runtime.execute_script_for_streaming(
                    stream_id.clone(),
                    format!("overlap_stream_{i}"),
                    script,
                    tx,
                );
                let drain = async {
                    let mut got = Vec::new();
                    while let Some(chunk) = rx.recv().await {
                        got.push(chunk);
                    }
                    got
                };
                let (exec_result, chunks) = tokio::join!(exec, drain);
                (exec_result, chunks)
            }));
        }

        let mut successes = 0usize;
        for handle in join_handles {
            let (exec_result, chunks) = handle.await.expect("join");
            exec_result.expect("stream execute");
            assert!(
                chunks.iter().any(|c| c.as_ref().is_ok_and(|b| !b.is_empty())),
                "expected at least one chunk"
            );
            successes += 1;
        }

        assert_eq!(successes, stream_count);
    }

    #[tokio::test]
    async fn pool_size_two_broadcast_reaches_every_slot() {
        let runtime = Arc::new(JsExecutionRuntime::with_pool_size(None, 2));
        assert_eq!(runtime.pool_size(), 2);

        runtime
            .broadcast_script("pool_init_marker", "globalThis.__rariPoolMarker = 0")
            .await
            .expect("broadcast init");
        runtime
            .broadcast_script(
                "pool_inc_marker",
                "globalThis.__rariPoolMarker = (globalThis.__rariPoolMarker || 0) + 1",
            )
            .await
            .expect("broadcast increment");

        let first = runtime.pick_runtime().await.expect("pick 0");
        let second = runtime.pick_runtime().await.expect("pick 1");
        assert_ne!(first.idx(), second.idx(), "round-robin should yield distinct slots");

        let v0 = first
            .execute_script("read_marker".into(), "globalThis.__rariPoolMarker".into())
            .await
            .expect("read slot 0");
        let v1 = second
            .execute_script("read_marker".into(), "globalThis.__rariPoolMarker".into())
            .await
            .expect("read slot 1");

        assert_eq!(v0.as_i64(), Some(1));
        assert_eq!(v1.as_i64(), Some(1));
    }
}
