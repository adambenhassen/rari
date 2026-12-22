use std::{
    env,
    future::{self, Future},
    mem,
    pin::Pin,
    rc::Rc,
    sync::Arc,
    task::Poll,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::engine::general_purpose::STANDARD;
use deno_core::{ModuleSpecifier, v8};
use deno_runtime::ops::worker_host::WorkersTable;
use parking_lot::Mutex;
use rari_error::RariError;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use tokio::{
    runtime::Builder,
    sync::{mpsc, oneshot},
    time,
};

use crate::{
    runtime::{
        JsHeapLimit, cpu_profiler,
        factory::{
            component_ops::pending_component_id,
            executor::{self, execute_script},
            heap_metrics::V8HeapMetricsState,
            interface::{AsyncBatchResult, JsRuntimeInterface, QueueStreamingScriptFuture},
            runtime_builder::build_js_runtime_with_heap_limit,
            utils::{
                self,
                constants::{
                    CHANNEL_CAPACITY, JS_EXECUTOR_CHANNEL_CLOSED_ERROR, JS_EXECUTOR_FAILED_ERROR,
                    MODULE_ALREADY_EVALUATED_ERROR, RUNTIME_QUICK_RESTART_DELAY_MS,
                    RUNTIME_RESTART_DELAY_MS, create_already_evaluated_response,
                    create_graceful_error, is_critical_error, is_runtime_restart_needed,
                },
                v8::{get_module_namespace_as_json, v8_to_json},
            },
        },
        js_heap_limit_from_env,
        module_loader::RariModuleLoader,
        ops::{RequestContextStore, StreamOpState},
    },
    server::{
        actions::action_form_state_sync_script,
        middleware::request_context::{RequestContext, RequestDataAccessScope},
    },
    with_scope,
};

fn sync_action_form_state_for_context(
    js_runtime: &mut deno_core::JsRuntime,
    request_context: &RequestContext,
) {
    let script = action_form_state_sync_script(request_context.action_form_state.as_ref());
    let _ = js_runtime.execute_script("sync_action_form_state".to_string(), script);
}

fn clear_action_form_state(js_runtime: &mut deno_core::JsRuntime) {
    let script = action_form_state_sync_script(None);
    let _ = js_runtime.execute_script("clear_action_form_state".to_string(), script);
}

const RESET_USE_CACHE_DYNAMIC_DEPTH_SCRIPT: &str =
    "if (globalThis['~rari']) globalThis['~rari'].useCacheDynamicDepth = 0;";

const CLEAR_PAGE_CACHE_TAGS_SCRIPT: &str = r"
if (globalThis['~rari']) {
    globalThis['~rari'].pageCacheTags ??= new Set();
    globalThis['~rari'].pageCacheTags.clear();
}
";

fn reset_use_cache_dynamic_context(js_runtime: &mut deno_core::JsRuntime) {
    let _ = js_runtime.execute_script(
        "reset_use_cache_dynamic_context".to_string(),
        RESET_USE_CACHE_DYNAMIC_DEPTH_SCRIPT.to_string(),
    );
}

fn clear_page_cache_tags(js_runtime: &mut deno_core::JsRuntime) {
    let _ = js_runtime.execute_script(
        "clear_page_cache_tags".to_string(),
        CLEAR_PAGE_CACHE_TAGS_SCRIPT.to_string(),
    );
}

type ScriptBatchItem = (String, String, oneshot::Sender<Result<Value, RariError>>);
type BatchResultSender = mpsc::UnboundedSender<(usize, Result<Value, RariError>)>;
type PendingScript =
    (oneshot::Sender<Result<Value, RariError>>, String, Option<v8::Global<v8::Value>>);

struct PendingBatch {
    senders: Vec<Option<oneshot::Sender<Result<Value, RariError>>>>,
    names: Vec<String>,
    sent: Vec<bool>,
    remaining: usize,
    start: Instant,
    timeout: Duration,
    batch_id: u64,
}

struct PendingStream {
    stream_id: String,
    slot_key: String,
    request_id: Option<String>,
    result_tx: Option<oneshot::Sender<Result<(), RariError>>>,
    start: Instant,
    timeout: Duration,
    done: bool,
}

enum JsRequest {
    ExecuteScript {
        script_name: String,
        script_code: String,
        result_tx: oneshot::Sender<Result<Value, RariError>>,
    },
    ExecuteScriptBatch {
        scripts: Vec<(String, String)>,
        result_tx: BatchResultSender,
    },
    LoadEsModule {
        component_id: String,
        result_tx: oneshot::Sender<Result<deno_core::ModuleId, RariError>>,
    },
    EvaluateModule {
        module_id: deno_core::ModuleId,
        result_tx: oneshot::Sender<Result<Value, RariError>>,
    },
    GetModuleNamespace {
        module_id: deno_core::ModuleId,
        result_tx: oneshot::Sender<Result<Value, RariError>>,
    },
    AddModuleToLoader {
        specifier: String,
        code: String,
        result_tx: oneshot::Sender<Result<(), RariError>>,
    },
    ClearModuleLoaderCaches {
        component_id: String,
        result_tx: oneshot::Sender<Result<(), RariError>>,
    },
    SetRequestContext {
        request_context: Arc<RequestContext>,
        access_scope: RequestDataAccessScope,
        result_tx: oneshot::Sender<Result<(), RariError>>,
    },
    ClearRequestContextIfMatches {
        expected_context: Arc<RequestContext>,
        result_tx: oneshot::Sender<Result<(), RariError>>,
    },
    ExecuteScriptForStreaming {
        stream_id: String,
        script_name: String,
        script_code: String,
        chunk_sender: mpsc::Sender<Result<Vec<u8>, RariError>>,
        request_context: Option<Arc<RequestContext>>,
        access_scope: RequestDataAccessScope,
        result_tx: oneshot::Sender<Result<(), RariError>>,
    },
    RegisterRequestContext {
        request_context: Arc<RequestContext>,
        access_scope: RequestDataAccessScope,
        result_tx: oneshot::Sender<Result<(), RariError>>,
    },
    UnregisterRequestContext {
        request_id: String,
        result_tx: oneshot::Sender<Result<(), RariError>>,
    },
}

#[derive(Clone)]
pub struct RariRuntime {
    request_sender: mpsc::Sender<JsRequest>,
    priority_sender: mpsc::Sender<JsRequest>,
    heap_metrics: Arc<V8HeapMetricsState>,
    _profiled_thread: Option<Arc<ProfiledRuntimeThread>>,
}

struct ProfiledRuntimeThread {
    shutdown_sender: mpsc::UnboundedSender<RuntimeShutdownSignal>,
}

struct ProfiledRuntimeThreadJoin {
    shutdown_sender: mpsc::UnboundedSender<RuntimeShutdownSignal>,
    join_handle: thread::JoinHandle<()>,
}

#[derive(Clone, Copy)]
enum RuntimeShutdownSignal {
    RuntimeDropped,
    ServerShutdown { deadline: Instant },
}

#[derive(Default)]
struct ProfiledShutdownState {
    server_shutdown_started: bool,
    deadline: Option<Instant>,
}

const PROFILED_RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
static PROFILED_SHUTDOWN_STATE: Mutex<ProfiledShutdownState> =
    Mutex::new(ProfiledShutdownState { server_shutdown_started: false, deadline: None });

/// Keep handles after runtime owners are dropped. Registration reaps completed
/// threads; process shutdown waits on the remaining threads with a bound.
static PROFILED_THREADS: Mutex<Vec<ProfiledRuntimeThreadJoin>> = Mutex::new(Vec::new());

impl ProfiledRuntimeThread {
    fn request_shutdown(&self) {
        let mut state = PROFILED_SHUTDOWN_STATE.lock();
        request_profiled_runtime_shutdown(
            &self.shutdown_sender,
            &mut state,
            Instant::now(),
            cpu_profiler::set_worker_profile_admission_deadline,
        );
    }
}

fn request_profiled_runtime_shutdown(
    shutdown_sender: &mpsc::UnboundedSender<RuntimeShutdownSignal>,
    state: &mut ProfiledShutdownState,
    now: Instant,
    set_worker_deadline: impl FnOnce(Instant),
) {
    let signal = owner_drop_shutdown_signal(state, now);
    if let RuntimeShutdownSignal::ServerShutdown { deadline } = signal {
        set_worker_deadline(deadline);
    }
    if shutdown_sender.send(signal).is_err() {
        tracing::debug!("V8 CPU profile runtime thread already stopped");
    }
}

fn owner_drop_shutdown_signal(
    state: &mut ProfiledShutdownState,
    now: Instant,
) -> RuntimeShutdownSignal {
    if !state.server_shutdown_started {
        return RuntimeShutdownSignal::RuntimeDropped;
    }
    let deadline = *state.deadline.get_or_insert(now + PROFILED_RUNTIME_SHUTDOWN_TIMEOUT);
    RuntimeShutdownSignal::ServerShutdown { deadline }
}

fn mark_server_shutdown_started(state: &mut ProfiledShutdownState) {
    state.server_shutdown_started = true;
}

pub async fn mark_server_shutdown_after(shutdown: impl Future<Output = ()> + Send) {
    shutdown.await;
    mark_server_shutdown_started(&mut PROFILED_SHUTDOWN_STATE.lock());
}

fn server_shutdown_deadline() -> Instant {
    let mut state = PROFILED_SHUTDOWN_STATE.lock();
    start_profile_flush_budget(
        &mut state,
        Instant::now(),
        cpu_profiler::set_worker_profile_admission_deadline,
    )
}

fn start_profile_flush_budget(
    state: &mut ProfiledShutdownState,
    now: Instant,
    set_worker_deadline: impl FnOnce(Instant),
) -> Instant {
    let deadline = now + PROFILED_RUNTIME_SHUTDOWN_TIMEOUT;
    state.deadline = Some(deadline);
    set_worker_deadline(deadline);
    state.server_shutdown_started = true;
    deadline
}

fn request_profiled_runtime_shutdown_until(
    shutdown_sender: &mpsc::UnboundedSender<RuntimeShutdownSignal>,
    deadline: Instant,
) {
    if shutdown_sender.send(RuntimeShutdownSignal::ServerShutdown { deadline }).is_err() {
        tracing::debug!("V8 CPU profile runtime thread already stopped");
    }
}

fn register_profiled_runtime_thread(
    threads: &mut Vec<ProfiledRuntimeThreadJoin>,
    shutdown_sender: mpsc::UnboundedSender<RuntimeShutdownSignal>,
    join_handle: thread::JoinHandle<()>,
) -> Arc<ProfiledRuntimeThread> {
    reap_finished_profiled_threads(threads);
    let profiled_thread =
        Arc::new(ProfiledRuntimeThread { shutdown_sender: shutdown_sender.clone() });
    threads.push(ProfiledRuntimeThreadJoin { shutdown_sender, join_handle });
    profiled_thread
}

fn reap_finished_profiled_threads(threads: &mut Vec<ProfiledRuntimeThreadJoin>) {
    let mut index = 0;
    while index < threads.len() {
        if threads[index].join_handle.is_finished() {
            let profiled_thread = threads.swap_remove(index);
            join_finished_profiled_thread(profiled_thread.join_handle);
        } else {
            index += 1;
        }
    }
}

fn join_finished_profiled_thread(join_handle: thread::JoinHandle<()>) {
    if join_handle.join().is_err() {
        tracing::error!("V8 CPU profile runtime thread panicked");
    }
}

fn request_profiled_threads_shutdown_until(
    threads: &[ProfiledRuntimeThreadJoin],
    deadline: Instant,
) {
    for profiled_thread in threads {
        request_profiled_runtime_shutdown_until(&profiled_thread.shutdown_sender, deadline);
    }
}

fn wait_for_profiled_threads(threads: Vec<ProfiledRuntimeThreadJoin>, deadline: Instant) {
    while threads.iter().any(|profiled_thread| !profiled_thread.join_handle.is_finished()) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }

    for profiled_thread in threads {
        if profiled_thread.join_handle.is_finished() {
            join_finished_profiled_thread(profiled_thread.join_handle);
        } else {
            tracing::error!(
                "Timed out waiting for V8 CPU profile runtime thread; profile was not flushed"
            );
        }
    }
}

#[cfg(test)]
fn shutdown_profiled_threads(threads: Vec<ProfiledRuntimeThreadJoin>, deadline: Instant) {
    request_profiled_threads_shutdown_until(&threads, deadline);
    wait_for_profiled_threads(threads, deadline);
}

impl Drop for ProfiledRuntimeThread {
    fn drop(&mut self) {
        self.request_shutdown();
    }
}

/// Stops profiled runtime and worker threads, waiting up to five seconds for their
/// profiles to be written. Does nothing when profiling is not enabled.
pub fn shutdown_profiled_runtimes() {
    let threads = mem::take(&mut *PROFILED_THREADS.lock());
    let deadline = server_shutdown_deadline();
    request_profiled_threads_shutdown_until(&threads, deadline);
    cpu_profiler::terminate_worker_profiles(deadline);
    wait_for_profiled_threads(threads, deadline);
    cpu_profiler::terminate_worker_profiles(deadline);
    if !cpu_profiler::wait_for_worker_profiles_until(deadline) {
        tracing::error!(
            "Timed out waiting for Deno worker CPU profiles; worker profiles may not have been flushed"
        );
    }
    if !cpu_profiler::wait_for_profile_writes_until(deadline) {
        tracing::error!(
            "Timed out waiting for V8 CPU profile writes; profiles may not have been flushed"
        );
    }
    *PROFILED_SHUTDOWN_STATE.lock() = ProfiledShutdownState::default();
}

fn is_priority_js_request(req: &JsRequest) -> bool {
    match req {
        JsRequest::ExecuteScriptForStreaming { .. }
        | JsRequest::RegisterRequestContext { .. }
        | JsRequest::UnregisterRequestContext { .. } => true,
        JsRequest::ExecuteScript { script_name, .. } => script_name.starts_with("execute_action_"),
        _ => false,
    }
}

/// After this many consecutive priority receives while streams/batches are pending,
/// force an event-loop pump so timers/chunk ops are not starved.
const PRIORITY_FAIRNESS_QUOTA: u32 = 8;

/// Poll the event loop exactly once: run the microtask checkpoint, dispatch
/// completed ops and timers, and return without waiting for anything that is
/// still pending. `Ok(true)` when the loop still has work outstanding (timers,
/// in-flight ops), `Ok(false)` when it is idle.
///
/// A `Pending` result drops this future on purpose: Deno's `run_event_loop` is
/// restartable, and the next call builds a fresh future against the same isolate.
async fn pump_once(js_runtime: &mut deno_core::JsRuntime, label: &str) -> Result<bool, RariError> {
    let pump = utils::v8::run_event_loop_with_error_handling(js_runtime, label);
    tokio::pin!(pump);
    match futures::poll!(pump.as_mut()) {
        Poll::Ready(result) => result.map(|()| false),
        Poll::Pending => Ok(true),
    }
}

async fn recv_js_request(
    priority_receiver: &mut mpsc::Receiver<JsRequest>,
    request_receiver: &mut mpsc::Receiver<JsRequest>,
) -> Option<JsRequest> {
    tokio::select! {
        biased;
        req = priority_receiver.recv() => req,
        req = request_receiver.recv() => req,
    }
}

async fn recv_js_request_or_shutdown(
    priority_receiver: &mut mpsc::Receiver<JsRequest>,
    request_receiver: &mut mpsc::Receiver<JsRequest>,
    shutdown_receiver: &mut Option<mpsc::UnboundedReceiver<RuntimeShutdownSignal>>,
    shutdown_deadline: &mut Option<Instant>,
) -> Option<JsRequest> {
    if let Some(shutdown_receiver) = shutdown_receiver.as_mut() {
        tokio::select! {
            biased;
            shutdown = shutdown_receiver.recv() => {
                if let Some(RuntimeShutdownSignal::ServerShutdown { deadline }) = shutdown {
                    *shutdown_deadline = Some(deadline);
                }
                None
            },
            request = recv_js_request(priority_receiver, request_receiver) => request,
        }
    } else {
        recv_js_request(priority_receiver, request_receiver).await
    }
}

async fn wait_for_profile_rotation(deadline: Option<time::Instant>) {
    if let Some(deadline) = deadline {
        time::sleep_until(deadline).await;
    } else {
        future::pending::<()>().await;
    }
}

fn profile_rotation_deadline(interval: Duration) -> Option<time::Instant> {
    let deadline = time::Instant::now().checked_add(interval);
    if deadline.is_none() {
        tracing::error!(
            interval_secs = interval.as_secs(),
            "V8 CPU profile rotation disabled: interval exceeds the system clock range"
        );
    }
    deadline
}

fn rotate_cpu_profile_if_due(
    js_runtime: &mut deno_core::JsRuntime,
    maybe_cpu_profiler: &mut Option<cpu_profiler::CpuProfile>,
    profile_config: Option<&cpu_profiler::CpuProfileConfig>,
    profile_group_id: usize,
    rotation_interval: Option<Duration>,
    next_rotation: &mut Option<time::Instant>,
) {
    let Some(deadline) = *next_rotation else {
        return;
    };
    if time::Instant::now() < deadline {
        return;
    }

    if let Some(profiler) = maybe_cpu_profiler.as_mut() {
        cpu_profiler::stop(profiler);
    }
    *maybe_cpu_profiler = profile_config
        .map(|config| cpu_profiler::start_for_runtime(js_runtime, config, profile_group_id));
    *next_rotation = rotation_interval.and_then(profile_rotation_deadline);
}

impl RariRuntime {
    async fn send_js_request(&self, req: JsRequest) -> Result<(), RariError> {
        let sender =
            if is_priority_js_request(&req) { &self.priority_sender } else { &self.request_sender };

        sender
            .send(req)
            .await
            .map_err(|_| RariError::js_runtime(JS_EXECUTOR_CHANNEL_CLOSED_ERROR.to_string()))
    }

    pub fn new(env_vars: Option<FxHashMap<String, String>>) -> Self {
        #[expect(
            clippy::expect_used,
            reason = "Invalid heap configuration must refuse runtime startup"
        )]
        let heap_limit = js_heap_limit_from_env().expect("invalid RARI_JS_HEAP_LIMIT_MB");
        Self::new_with_profile_config(
            env_vars,
            heap_limit,
            cpu_profiler::next_profile_group_id(),
            cpu_profiler::config_from_env(),
        )
    }

    #[expect(clippy::too_many_lines)]
    pub(super) fn new_with_profile_config(
        env_vars: Option<FxHashMap<String, String>>,
        heap_limit: Option<JsHeapLimit>,
        profile_group_id: usize,
        profile_config: Option<cpu_profiler::CpuProfileConfig>,
    ) -> Self {
        let heap_metrics = Arc::new(V8HeapMetricsState::default());
        let thread_heap_metrics = Arc::clone(&heap_metrics);
        let (request_sender, mut request_receiver) = mpsc::channel(CHANNEL_CAPACITY);
        let (priority_sender, mut priority_receiver) = mpsc::channel(CHANNEL_CAPACITY);
        let profile_rotation_interval =
            profile_config.as_ref().and_then(cpu_profiler::CpuProfileConfig::rotation_interval);
        let (shutdown_sender, mut shutdown_receiver) = if profile_config.is_some() {
            let (sender, receiver) = mpsc::unbounded_channel();
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };

        let join_handle = thread::spawn(move || {
            #[expect(clippy::expect_used, reason = "Infallible operation with valid inputs")]
            let runtime = Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("Failed to create Tokio runtime");

            runtime.block_on(async {
                let mut profile_shutdown_deadline = None;
                loop {
                    let (mut js_runtime, module_loader) = match build_js_runtime_with_heap_limit(
                        env_vars.clone(),
                        heap_limit,
                        Arc::clone(&thread_heap_metrics),
                    ) {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            let heap_limit_description = heap_limit.map_or_else(
                                || "unset".to_string(),
                                |limit| format!("{} MiB", limit.mebibytes()),
                            );
                            eprintln!(
                                "[rari] Failed to build JS runtime (RARI_JS_HEAP_LIMIT_MB={heap_limit_description}): {error}"
                            );
                            let should_stop = if let Some(receiver) = shutdown_receiver.as_mut() {
                                tokio::select! {
                                    _ = receiver.recv() => true,
                                    () = time::sleep(Duration::from_millis(RUNTIME_RESTART_DELAY_MS)) => false,
                                }
                            } else {
                                time::sleep(Duration::from_millis(RUNTIME_RESTART_DELAY_MS)).await;
                                false
                            };
                            if should_stop {
                                break;
                            }
                            continue;
                        }
                    };
                    let mut maybe_cpu_profiler = profile_config
                        .as_ref()
                        .map(|config| {
                            cpu_profiler::start_for_runtime(&mut js_runtime, config, profile_group_id)
                        });
                    let mut next_profile_rotation =
                        profile_rotation_interval.and_then(profile_rotation_deadline);

                    let mut continue_processing = true;
                    let mut pending_batches: Vec<PendingBatch> = Vec::new();
                    let mut pending_streams: Vec<PendingStream> = Vec::new();
                    let mut batch_id_counter: u64 = 0;
                    let mut priority_streak: u32 = 0;
                    // Whether the event loop had work outstanding the last time it was
                    // polled. Every pump updates it; the no-pending branch drives the
                    // loop while waiting for requests whenever it is set.
                    let mut event_loop_busy = false;

                    while continue_processing {
                        if next_profile_rotation.is_some() {
                            rotate_cpu_profile_if_due(
                                &mut js_runtime,
                                &mut maybe_cpu_profiler,
                                profile_config.as_ref(),
                                profile_group_id,
                                profile_rotation_interval,
                                &mut next_profile_rotation,
                            );
                        }
                        let has_pending =
                            !pending_batches.is_empty() || !pending_streams.is_empty();
                        if has_pending {
                            // Short polls keep Suspense timers and chunk ops progressing under load.
                            // Longer polls delay timer wakeups and stretch stream latency.
                            let pump_budget_ms = if pending_streams.is_empty() { 50 } else { 2 };
                            if priority_streak >= PRIORITY_FAIRNESS_QUOTA {
                                priority_streak = 0;
                                // One tick lets in-flight renders progress between
                                // intakes without parking on a budget: with any
                                // long-lived pending op (an open fetch, an interval)
                                // the event loop never reports idle, and a timed
                                // pump would sleep its whole budget per quota while
                                // requests queue.
                                match pump_once(&mut js_runtime, "priority fairness pump").await {
                                    Ok(busy) => event_loop_busy = busy,
                                    Err(e) => {
                                        eprintln!("[rari] Event loop error: {e}");
                                        if is_runtime_restart_needed(&e) {
                                            break;
                                        }
                                    }
                                }
                            } else {
                                tokio::select! {
                                    biased;
                                    request = recv_js_request_or_shutdown(
                                        &mut priority_receiver,
                                        &mut request_receiver,
                                        &mut shutdown_receiver,
                                        &mut profile_shutdown_deadline,
                                    ) => {
                                        match request {
                                            Some(req) => {
                                                if is_priority_js_request(&req) {
                                                    priority_streak =
                                                        priority_streak.saturating_add(1);
                                                } else {
                                                    priority_streak = 0;
                                                }
                                                let result = handle_js_request(
                                                    req,
                                                    &mut js_runtime,
                                                    &module_loader,
                                                    &mut continue_processing,
                                                    &mut pending_batches,
                                                    &mut pending_streams,
                                                    &mut batch_id_counter,
                                                ).await;
                                                if let Err(e) = result {
                                                    eprintln!("[rari] Error processing request: {e}");
                                                    break;
                                                }
                                                // A fresh script usually leaves work behind;
                                                // assume so until a pump reports idle.
                                                event_loop_busy = true;
                                            }
                                            None => {
                                                continue_processing = false;
                                            }
                                        }
                                    }
                                    event_loop_result = time::timeout(
                                        Duration::from_millis(pump_budget_ms),
                                        utils::v8::run_event_loop_with_error_handling(
                                            &mut js_runtime, "concurrent pending"
                                        ),
                                    ) => {
                                        match event_loop_result {
                                            Ok(Ok(())) => event_loop_busy = false,
                                            Ok(Err(e)) => {
                                                eprintln!("[rari] Event loop error: {e}");
                                                if is_runtime_restart_needed(&e) {
                                                    break;
                                                }
                                            }
                                            Err(_budget_elapsed) => event_loop_busy = true,
                                        }
                                    }
                                }
                            }

                            check_pending_batches(&mut js_runtime, &mut pending_batches);
                            pending_batches.retain(|b| b.remaining > 0 && b.start.elapsed() < b.timeout);
                            check_pending_streams(&mut js_runtime, &mut pending_streams);
                            pending_streams.retain(|s| !s.done);
                            prune_orphaned_settled(&js_runtime, &pending_streams);
                            // Last tracked task may leave untracked timers/ops; refresh
                            // busy so the idle branch drains them instead of parking.
                            if pending_batches.is_empty() && pending_streams.is_empty() {
                                match pump_once(&mut js_runtime, "pending to idle").await {
                                    Ok(busy) => event_loop_busy = busy,
                                    Err(e) => {
                                        eprintln!("[rari] Event loop error: {e}");
                                        if is_runtime_restart_needed(&e) {
                                            break;
                                        }
                                        event_loop_busy = true;
                                    }
                                }
                            }
                        } else {
                            priority_streak = 0;
                            // Nothing is tracked in pending_streams / pending_batches,
                            // but the event loop itself may still have work (a timer or
                            // op scheduled by a plain ExecuteScript). Drive it while
                            // waiting for the next request instead of parking on a
                            // fixed budget: the event-loop future wakes on timers and
                            // op completions, and a request interrupts it immediately.
                            let received = if event_loop_busy {
                                tokio::select! {
                                    biased;
                                    req = recv_js_request_or_shutdown(
                                        &mut priority_receiver,
                                        &mut request_receiver,
                                        &mut shutdown_receiver,
                                        &mut profile_shutdown_deadline,
                                    ) => Some(req),
                                    result = utils::v8::run_event_loop_with_error_handling(
                                        &mut js_runtime, "idle drain"
                                    ) => {
                                        match result {
                                            Ok(()) => event_loop_busy = false,
                                            Err(e) => {
                                                eprintln!("[rari] Event loop error: {e}");
                                                if is_runtime_restart_needed(&e) {
                                                    break;
                                                }
                                            }
                                        }
                                        None
                                    },
                                    () = wait_for_profile_rotation(next_profile_rotation),
                                        if next_profile_rotation.is_some() => None,
                                }
                            } else {
                                tokio::select! {
                                    request = recv_js_request_or_shutdown(
                                        &mut priority_receiver,
                                        &mut request_receiver,
                                        &mut shutdown_receiver,
                                        &mut profile_shutdown_deadline,
                                    ) => Some(request),
                                    () = wait_for_profile_rotation(next_profile_rotation),
                                        if next_profile_rotation.is_some() => None,
                                }
                            };

                            if let Some(request) = received {
                                match request {
                                    Some(req) => {
                                        let result = handle_js_request(
                                            req,
                                            &mut js_runtime,
                                            &module_loader,
                                            &mut continue_processing,
                                            &mut pending_batches,
                                            &mut pending_streams,
                                            &mut batch_id_counter,
                                        ).await;
                                        if let Err(e) = result {
                                            eprintln!("[rari] Error processing request: {e}");
                                            break;
                                        }
                                    }
                                    None => {
                                        continue_processing = false;
                                    }
                                }

                                // Drain what the request made ready (microtasks, completed
                                // ops) without blocking on it: a pending long-lived op
                                // would park this thread for a whole budget while the next
                                // requests wait in the channel. Whatever is left outstanding
                                // is driven by the select above on the next iteration.
                                match pump_once(&mut js_runtime, "idle pump").await {
                                    Ok(busy) => event_loop_busy = busy,
                                    Err(e) => {
                                        eprintln!("[rari] Event loop error: {e}");
                                        if is_runtime_restart_needed(&e) {
                                            break;
                                        }
                                    }
                                }
                            }
                            prune_orphaned_settled(&js_runtime, &pending_streams);
                        }
                    }

                    for batch in pending_batches.drain(..) {
                        for sender in batch.senders.into_iter().flatten() {
                            let _ = sender.send(Err(create_graceful_error()));
                        }
                    }
                    for mut stream in pending_streams.drain(..) {
                        fail_pending_stream(
                            &mut js_runtime,
                            &mut stream,
                            create_graceful_error(),
                        );
                    }

                    let shutdown_signal =
                        shutdown_receiver.as_mut().and_then(|receiver| receiver.try_recv().ok());
                    if let Some(RuntimeShutdownSignal::ServerShutdown { deadline }) = shutdown_signal
                    {
                        profile_shutdown_deadline = Some(deadline);
                    }
                    let shutdown_requested = shutdown_signal.is_some();
                    if !continue_processing || shutdown_requested {
                        // Terminating Deno's handles wakes live worker loops so their profiles flush.
                        js_runtime
                            .op_state()
                            .borrow_mut()
                            .borrow_mut::<WorkersTable>()
                            .clear();
                    }

                    if let Some(profiler) = maybe_cpu_profiler.as_mut() {
                        if let Some(deadline) = profile_shutdown_deadline {
                            cpu_profiler::stop_for_shutdown(profiler, deadline);
                        } else {
                            cpu_profiler::stop(profiler);
                        }
                    }

                    if !continue_processing || shutdown_requested {
                        break;
                    }

                    #[expect(clippy::print_stdout, reason = "Runtime restart notification for debugging")]
                    {
                        println!("[rari] Restarting JS runtime due to error or forced restart");
                    }
                    let should_stop = if let Some(receiver) = shutdown_receiver.as_mut() {
                        tokio::select! {
                            _ = receiver.recv() => true,
                            () = time::sleep(Duration::from_millis(RUNTIME_QUICK_RESTART_DELAY_MS)) => false,
                        }
                    } else {
                        time::sleep(Duration::from_millis(RUNTIME_QUICK_RESTART_DELAY_MS)).await;
                        false
                    };
                    if should_stop {
                        break;
                    }
                }
            });
        });

        let profiled_thread = shutdown_sender.map(|shutdown_sender| {
            register_profiled_runtime_thread(
                &mut PROFILED_THREADS.lock(),
                shutdown_sender,
                join_handle,
            )
        });

        Self { request_sender, priority_sender, heap_metrics, _profiled_thread: profiled_thread }
    }
}

async fn handle_load_es_module(
    js_runtime: &mut deno_core::JsRuntime,
    module_loader: &Rc<RariModuleLoader>,
    component_id: &str,
    result_tx: oneshot::Sender<Result<deno_core::ModuleId, RariError>>,
) -> Result<(), RariError> {
    let specifier_opt = module_loader.get_component_specifier(component_id);

    if let Some(specifier_str) = specifier_opt {
        let is_hmr_update = module_loader.is_hmr_module(&specifier_str);

        match ModuleSpecifier::parse(&specifier_str) {
            Ok(module_specifier) => {
                let module_load_result = if is_hmr_update {
                    if let Some(versioned_specifier) =
                        module_loader.get_versioned_specifier(component_id)
                    {
                        match ModuleSpecifier::parse(&versioned_specifier) {
                            Ok(versioned_module_specifier) => {
                                js_runtime.load_side_es_module(&versioned_module_specifier).await
                            }
                            Err(_) => js_runtime.load_side_es_module(&module_specifier).await,
                        }
                    } else {
                        js_runtime.load_side_es_module(&module_specifier).await
                    }
                } else {
                    js_runtime.load_side_es_module(&module_specifier).await
                };

                let module_load_result = module_load_result.map_err(|e| {
                    RariError::js_execution(format!(
                        "Failed to load module '{component_id}' (specifier: '{module_specifier}'): {e}"
                    ))
                });

                let _ = result_tx.send(module_load_result);
            }
            Err(e) => {
                let err_msg = format!(
                    "Invalid module specifier string '{specifier_str}' for component '{component_id}': {e}"
                );
                eprintln!("[rari] {err_msg}");
                let _ = result_tx.send(Err(RariError::js_execution(err_msg)));
            }
        }
    } else {
        let err_msg = format!("Component specifier not found for LoadEsModule: {component_id}");
        eprintln!("[rari] {err_msg}");
        let _ = result_tx.send(Err(RariError::js_execution(err_msg)));
    }
    Ok::<(), RariError>(())
}

async fn handle_evaluate_module(
    js_runtime: &mut deno_core::JsRuntime,
    module_loader: &Rc<RariModuleLoader>,
    module_id: deno_core::ModuleId,
    result_tx: oneshot::Sender<Result<Value, RariError>>,
    continue_processing: &mut bool,
) -> Result<(), RariError> {
    let module_registered = module_loader.is_already_evaluated(&module_id.to_string());

    let result = if module_registered {
        match get_module_namespace_as_json(js_runtime, module_id) {
            Ok(json_result) => Ok(json_result),
            Err(_) => Ok(create_already_evaluated_response("get_module_namespace")),
        }
    } else {
        match js_runtime.mod_evaluate(module_id).await {
            Ok(()) => {
                module_loader.mark_module_evaluated(&module_id.to_string());
                get_module_namespace_as_json(js_runtime, module_id)
            }
            Err(e) => {
                if e.to_string().contains(MODULE_ALREADY_EVALUATED_ERROR) {
                    module_loader.mark_module_evaluated(&module_id.to_string());

                    match get_module_namespace_as_json(js_runtime, module_id) {
                        Ok(json_result) => Ok(json_result),
                        Err(_) => Ok(create_already_evaluated_response("get_module_namespace")),
                    }
                } else {
                    Err(RariError::js_execution(format!(
                        "Failed to evaluate module {module_id}: {e}"
                    )))
                }
            }
        }
    };

    if let Err(e) = &result
        && is_critical_error(e)
    {
        #[expect(clippy::print_stdout, reason = "Critical error logging before shutdown")]
        {
            println!("[rari] Critical error detected in module evaluation: {e}");
        }
        *continue_processing = false;
    }

    let _ = result_tx.send(result);
    Ok::<(), RariError>(())
}

async fn handle_get_module_namespace(
    js_runtime: &mut deno_core::JsRuntime,
    module_loader: &Rc<RariModuleLoader>,
    module_id: deno_core::ModuleId,
    result_tx: oneshot::Sender<Result<Value, RariError>>,
) -> Result<(), RariError> {
    let module_evaluated = module_loader.is_already_evaluated(&module_id.to_string());

    if module_evaluated {
        let json_result =
            get_module_namespace_as_json(js_runtime, module_id as deno_core::ModuleId);
        let _ = result_tx.send(json_result);
    } else {
        match js_runtime.mod_evaluate(module_id as deno_core::ModuleId).await {
            Ok(()) => {
                module_loader.mark_module_evaluated(&module_id.to_string());
                let json_result =
                    get_module_namespace_as_json(js_runtime, module_id as deno_core::ModuleId);
                let _ = result_tx.send(json_result);
            }
            Err(e) => {
                if e.to_string().contains(MODULE_ALREADY_EVALUATED_ERROR) {
                    module_loader.mark_module_evaluated(&module_id.to_string());
                    let json_result =
                        get_module_namespace_as_json(js_runtime, module_id as deno_core::ModuleId);
                    let _ = result_tx.send(json_result);
                } else {
                    let _ = result_tx.send(Err(RariError::js_execution(format!(
                        "Failed to evaluate module: {e}"
                    ))));
                }
            }
        }
    }
    Ok::<(), RariError>(())
}

#[expect(clippy::too_many_lines)]
async fn handle_js_request(
    request: JsRequest,
    js_runtime: &mut deno_core::JsRuntime,
    module_loader: &Rc<RariModuleLoader>,
    continue_processing: &mut bool,
    pending_batches: &mut Vec<PendingBatch>,
    pending_streams: &mut Vec<PendingStream>,
    batch_id_counter: &mut u64,
) -> Result<(), RariError> {
    match request {
        JsRequest::ExecuteScript { script_name, script_code, result_tx } => {
            let result =
                execute_script(js_runtime, module_loader, &script_name, &script_code).await;
            if let Err(e) = &result
                && is_runtime_restart_needed(e)
            {
                let _ = result_tx.send(Err(create_graceful_error()));
                return Err(RariError::internal("Runtime restart needed".to_string()));
            }
            let _ = result_tx.send(result);
        }
        JsRequest::ExecuteScriptBatch { scripts, result_tx } => {
            let batch: Vec<ScriptBatchItem> = scripts
                .into_iter()
                .enumerate()
                .map(|(i, (name, code))| {
                    let (tx, rx) = oneshot::channel::<Result<Value, RariError>>();
                    let result_tx_clone = result_tx.clone();
                    tokio::spawn(async move {
                        let result = rx.await.unwrap_or_else(|_| Err(create_graceful_error()));
                        let _ = result_tx_clone.send((i, result));
                    });
                    (name, code, tx)
                })
                .collect();

            if let Some(pending_batch) = setup_concurrent_batch(js_runtime, batch, batch_id_counter)
            {
                pending_batches.push(pending_batch);
            }
        }
        JsRequest::LoadEsModule { component_id, result_tx } => {
            handle_load_es_module(js_runtime, module_loader, &component_id, result_tx).await?;
        }
        JsRequest::EvaluateModule { module_id, result_tx } => {
            handle_evaluate_module(
                js_runtime,
                module_loader,
                module_id,
                result_tx,
                continue_processing,
            )
            .await?;
        }
        JsRequest::GetModuleNamespace { module_id, result_tx } => {
            handle_get_module_namespace(js_runtime, module_loader, module_id, result_tx).await?;
        }
        JsRequest::AddModuleToLoader { specifier, code, result_tx } => {
            module_loader.set_module_code(specifier.clone(), code);
            let component_id = extract_component_id_from_specifier(&specifier);
            let is_pending_hmr = specifier.contains("/rari_hmr/pending/");
            let is_hmr_specifier = specifier.contains("/rari_hmr/");
            if is_pending_hmr {
                let pending_id = pending_component_id(&component_id);
                module_loader.register_component_specifier(&pending_id, &specifier);
            } else {
                let existing_specifier = module_loader
                    .component_specifiers
                    .get(&component_id)
                    .map(|entry| entry.clone());
                let has_existing_hmr_mapping = existing_specifier
                    .as_ref()
                    .map(|spec| spec.contains("/rari_hmr/"))
                    .unwrap_or(false);
                if is_hmr_specifier || !has_existing_hmr_mapping {
                    module_loader.register_component_specifier(&component_id, &specifier);
                }
            }
            let _ = result_tx.send(Ok(()));
        }
        JsRequest::ClearModuleLoaderCaches { component_id, result_tx } => {
            module_loader.clear_component_caches(&component_id);
            let _ = result_tx.send(Ok(()));
        }
        JsRequest::SetRequestContext { request_context, access_scope, result_tx } => {
            clear_page_cache_tags(js_runtime);
            reset_use_cache_dynamic_context(js_runtime);
            sync_action_form_state_for_context(js_runtime, &request_context);
            let op_state = js_runtime.op_state();
            let mut op_state = op_state.borrow_mut();
            op_state.put(access_scope);
            op_state.put(request_context);
            let _ = result_tx.send(Ok(()));
        }
        JsRequest::ClearRequestContextIfMatches { expected_context, result_tx } => {
            let should_clear = {
                let op_state = js_runtime.op_state();
                let borrowed = op_state.borrow();
                if let Some(current_context) = borrowed.try_borrow::<Arc<RequestContext>>() {
                    Arc::ptr_eq(current_context, &expected_context)
                } else {
                    false
                }
            };

            if should_clear {
                let op_state = js_runtime.op_state();
                let mut op_state = op_state.borrow_mut();
                op_state.try_take::<Arc<RequestContext>>();
                op_state.try_take::<RequestDataAccessScope>();
                drop(op_state);
                clear_action_form_state(js_runtime);
            }
            let _ = result_tx.send(Ok(()));
        }
        JsRequest::ExecuteScriptForStreaming {
            stream_id,
            script_name,
            script_code,
            chunk_sender,
            request_context,
            access_scope,
            result_tx,
        } => {
            if let Some(request_context) = request_context {
                let request_id = request_context.request_id().to_string();
                let op_state = js_runtime.op_state();
                let mut borrowed = op_state.borrow_mut();
                if let Some(store) = borrowed.try_borrow_mut::<RequestContextStore>() {
                    store.insert(request_context, access_scope);
                } else {
                    let mut store = RequestContextStore::default();
                    store.insert(request_context, access_scope);
                    borrowed.put(store);
                }
                drop(borrowed);
                match executor::start_streaming_script(
                    js_runtime,
                    &script_name,
                    &script_code,
                    &stream_id,
                    chunk_sender,
                ) {
                    Ok(slot_key) => {
                        pending_streams.push(PendingStream {
                            stream_id,
                            slot_key,
                            request_id: Some(request_id),
                            result_tx: Some(result_tx),
                            start: Instant::now(),
                            timeout: Duration::from_millis(executor::streaming_promise_timeout_ms()),
                            done: false,
                        });
                    }
                    Err(e) => {
                        clear_stream_request_context(js_runtime, Some(&request_id));
                        if is_runtime_restart_needed(&e) {
                            let _ = result_tx.send(Err(create_graceful_error()));
                            return Err(RariError::internal("Runtime restart needed".to_string()));
                        }
                        let _ = result_tx.send(Err(e));
                    }
                }
            } else {
                match executor::start_streaming_script(
                    js_runtime,
                    &script_name,
                    &script_code,
                    &stream_id,
                    chunk_sender,
                ) {
                    Ok(slot_key) => {
                        pending_streams.push(PendingStream {
                            stream_id,
                            slot_key,
                            request_id: None,
                            result_tx: Some(result_tx),
                            start: Instant::now(),
                            timeout: Duration::from_millis(executor::streaming_promise_timeout_ms()),
                            done: false,
                        });
                    }
                    Err(e) => {
                        if is_runtime_restart_needed(&e) {
                            let _ = result_tx.send(Err(create_graceful_error()));
                            return Err(RariError::internal("Runtime restart needed".to_string()));
                        }
                        let _ = result_tx.send(Err(e));
                    }
                }
            }
        }
        JsRequest::RegisterRequestContext { request_context, access_scope, result_tx } => {
            let op_state = js_runtime.op_state();
            let mut borrowed = op_state.borrow_mut();
            if let Some(store) = borrowed.try_borrow_mut::<RequestContextStore>() {
                store.insert(request_context, access_scope);
            } else {
                let mut store = RequestContextStore::default();
                store.insert(request_context, access_scope);
                borrowed.put(store);
            }
            let _ = result_tx.send(Ok(()));
        }
        JsRequest::UnregisterRequestContext { request_id, result_tx } => {
            let op_state = js_runtime.op_state();
            let mut borrowed = op_state.borrow_mut();
            if let Some(store) = borrowed.try_borrow_mut::<RequestContextStore>() {
                store.remove(&request_id);
            }
            let _ = result_tx.send(Ok(()));
        }
    }
    Ok(())
}

fn setup_concurrent_batch(
    js_runtime: &mut deno_core::JsRuntime,
    batch: Vec<ScriptBatchItem>,
    batch_id_counter: &mut u64,
) -> Option<PendingBatch> {
    *batch_id_counter += 1;
    let batch_id = *batch_id_counter;

    let mut pending: Vec<PendingScript> = Vec::with_capacity(batch.len());

    for (script_name, script_code, tx) in batch {
        match js_runtime.execute_script(script_name.clone(), script_code) {
            Ok(v8_val) => {
                let slot_key = format!("__rari_b{}_{}__", batch_id, pending.len());
                let store_result = with_scope!(js_runtime, |scope| {
                    let local_val = deno_core::v8::Local::new(scope, &v8_val);
                    let context = scope.get_current_context();
                    let global = context.global(scope);
                    if let Some(key_str) = v8::String::new(scope, &slot_key) {
                        global.set(scope, key_str.into(), local_val);
                        Ok::<(), RariError>(())
                    } else {
                        Err(RariError::internal("Failed to create V8 key string".to_string()))
                    }
                });
                if store_result.is_err() {
                    let _ = tx.send(Err(RariError::internal(
                        "Failed to store V8 value in global slot".to_string(),
                    )));
                } else {
                    pending.push((tx, script_name, Some(v8_val)));
                }
            }
            Err(e) => {
                let err = RariError::js_execution(format!(
                    "Failed to execute script '{script_name}': {e}"
                ));
                let _ = tx.send(Err(err));
            }
        }
    }

    if pending.is_empty() {
        return None;
    }

    let promise_timeout_ms: u64 = env::var("RARI_PROMISE_RESOLUTION_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5000);

    let mut sent = vec![false; pending.len()];
    let mut remaining = pending.len();

    let (mut senders, names): (Vec<_>, Vec<_>) =
        pending.into_iter().map(|(tx, name, _)| (Some(tx), name)).unzip();

    for (i, sent_item) in sent.iter_mut().enumerate().take(senders.len()) {
        let slot_key = format!("__rari_b{batch_id}_{i}__");
        let setup = format!(
            r"(function() {{
                if (!globalThis['~rari_concurrent']) globalThis['~rari_concurrent'] = {{}};
                const val = globalThis['{slot_key}'];
                if (val && typeof val.then === 'function') {{
                    globalThis['~rari_concurrent']['{slot_key}'] = {{ done: false, result: null, error: null }};
                    val.then(function(r) {{
                        globalThis['~rari_concurrent']['{slot_key}'] = {{ done: true, result: r, error: null }};
                    }}).catch(function(e) {{
                        globalThis['~rari_concurrent']['{slot_key}'] = {{ done: true, result: null, error: String(e) }};
                    }});
                }} else {{
                    globalThis['~rari_concurrent']['{slot_key}'] = {{ done: true, result: val, error: null }};
                }}
            }})()"
        );
        if let Err(e) = js_runtime.execute_script(format!("setup_concurrent_{i}"), setup) {
            eprintln!("[rari] Failed to setup concurrent tracking for slot {i}: {e}");
            let cleanup = format!(
                "delete globalThis['{slot_key}']; delete globalThis['~rari_concurrent']['{slot_key}']"
            );
            let _ = js_runtime.execute_script(format!("cleanup_setup_{i}"), cleanup);

            *sent_item = true;

            remaining = remaining.saturating_sub(1);

            if let Some(sender) = senders[i].take() {
                let _ = sender.send(Err(RariError::internal(format!(
                    "Failed to setup concurrent tracking: {e}"
                ))));
            }
        }
    }

    Some(PendingBatch {
        senders,
        names,
        sent,
        remaining,
        start: Instant::now(),
        timeout: Duration::from_millis(promise_timeout_ms),
        batch_id,
    })
}

#[expect(clippy::too_many_lines)]
fn check_pending_batches(
    js_runtime: &mut deno_core::JsRuntime,
    pending_batches: &mut [PendingBatch],
) {
    for batch in pending_batches.iter_mut() {
        for i in 0..batch.sent.len() {
            if batch.sent[i] {
                continue;
            }

            let slot_key = format!("__rari_b{}_{}__", batch.batch_id, i);
            let check = format!(
                r"(function() {{
                    const e = globalThis['~rari_concurrent'] && globalThis['~rari_concurrent']['{slot_key}'];
                    return e && e.done ? e : null;
                }})()"
            );

            let check_result = js_runtime.execute_script(format!("check_slot_{i}"), check);

            if let Err(e) = check_result {
                let cleanup = format!(
                    r"(function() {{
                        if (globalThis['~rari_concurrent'] && globalThis['~rari_concurrent']['{slot_key}']) {{
                            delete globalThis['~rari_concurrent']['{slot_key}'];
                        }}
                        if (globalThis['{slot_key}']) {{
                            delete globalThis['{slot_key}'];
                        }}
                    }})()"
                );
                let _ = js_runtime.execute_script(format!("cleanup_check_error_{i}"), cleanup);

                if let Some(tx) = batch.senders[i].take() {
                    let _ = tx.send(Err(RariError::js_execution(format!(
                        "Failed to check status for '{}': {}",
                        batch.names[i], e
                    ))));
                }
                batch.sent[i] = true;
                batch.remaining -= 1;
                continue;
            }

            #[expect(clippy::expect_used, reason = "Infallible operation with valid inputs")]
            let check_value = check_result.expect("check_result is Ok after error check");
            let is_done = with_scope!(js_runtime, |scope| {
                let local = deno_core::v8::Local::new(scope, check_value);
                !local.is_null_or_undefined()
            });

            if is_done {
                let extract = format!(
                    r"(function() {{
                        const entry = globalThis['~rari_concurrent']['{slot_key}'];
                        delete globalThis['~rari_concurrent']['{slot_key}'];
                        delete globalThis['{slot_key}'];
                        return {{
                            ok: entry.error === null,
                            value: entry.result,
                            error: entry.error
                        }};
                    }})()"
                );
                let result = match js_runtime
                    .execute_script(format!("extract_concurrent_{i}"), extract)
                {
                    Ok(extracted) => {
                        let json_result = with_scope!(js_runtime, |scope| {
                            let local = deno_core::v8::Local::new(scope, extracted);
                            v8_to_json(scope, local)
                        });
                        match json_result {
                            Ok(Value::Object(obj)) => {
                                if matches!(obj.get("ok"), Some(Value::Bool(false))) {
                                    Err(RariError::js_execution(
                                        obj.get("error")
                                            .and_then(Value::as_str)
                                            .unwrap_or("Unknown concurrent error")
                                            .to_string(),
                                    ))
                                } else {
                                    Ok(obj.get("value").cloned().unwrap_or(Value::Null))
                                }
                            }
                            Ok(_) => {
                                let cleanup = format!(
                                    r"(function() {{
                                            if (globalThis['~rari_concurrent'] && globalThis['~rari_concurrent']['{slot_key}']) {{
                                                delete globalThis['~rari_concurrent']['{slot_key}'];
                                            }}
                                            if (globalThis['{slot_key}']) {{
                                                delete globalThis['{slot_key}'];
                                            }}
                                        }})()"
                                );
                                let _ = js_runtime
                                    .execute_script(format!("cleanup_extract_shape_{i}"), cleanup);
                                Err(RariError::internal(
                                    "Concurrent extraction wrapper was not an object".to_string(),
                                ))
                            }
                            Err(e) => {
                                let cleanup = format!(
                                    r"(function() {{
                                            if (globalThis['~rari_concurrent'] && globalThis['~rari_concurrent']['{slot_key}']) {{
                                                delete globalThis['~rari_concurrent']['{slot_key}'];
                                            }}
                                            if (globalThis['{slot_key}']) {{
                                                delete globalThis['{slot_key}'];
                                            }}
                                        }})()"
                                );
                                let _ = js_runtime
                                    .execute_script(format!("cleanup_extract_json_{i}"), cleanup);
                                Err(e)
                            }
                        }
                    }
                    Err(e) => {
                        let cleanup = format!(
                            r"(function() {{
                                    if (globalThis['~rari_concurrent'] && globalThis['~rari_concurrent']['{slot_key}']) {{
                                        delete globalThis['~rari_concurrent']['{slot_key}'];
                                    }}
                                    if (globalThis['{slot_key}']) {{
                                        delete globalThis['{slot_key}'];
                                    }}
                                }})()"
                        );
                        let _ = js_runtime
                            .execute_script(format!("cleanup_extract_error_{i}"), cleanup);
                        Err(RariError::js_execution(format!(
                            "Failed to extract result for '{}': {}",
                            batch.names[i], e
                        )))
                    }
                };

                if let Some(tx) = batch.senders[i].take() {
                    let _ = tx.send(result);
                }
                batch.sent[i] = true;
                batch.remaining -= 1;
            }
        }

        if batch.start.elapsed() >= batch.timeout {
            for i in 0..batch.sent.len() {
                if !batch.sent[i] {
                    let slot_key = format!("__rari_b{}_{}__", batch.batch_id, i);
                    let cleanup = format!(
                        r"(function() {{
                            if (globalThis['~rari_concurrent'] && globalThis['~rari_concurrent']['{slot_key}']) {{
                                delete globalThis['~rari_concurrent']['{slot_key}'];
                            }}
                            if (globalThis['{slot_key}']) {{
                                delete globalThis['{slot_key}'];
                            }}
                        }})()"
                    );
                    let _ = js_runtime.execute_script(format!("cleanup_timeout_{i}"), cleanup);

                    if let Some(tx) = batch.senders[i].take() {
                        let _ = tx.send(Err(RariError::timeout(format!(
                            "Promise timed out for '{}'",
                            batch.names[i]
                        ))));
                    }
                    batch.sent[i] = true;
                    batch.remaining -= 1;
                }
            }
        }
    }
}

fn take_stream_sender(
    js_runtime: &deno_core::JsRuntime,
    stream_id: &str,
) -> Option<mpsc::Sender<Result<Vec<u8>, RariError>>> {
    let op_state = js_runtime.op_state();
    let mut borrowed = op_state.borrow_mut();
    borrowed.try_borrow_mut::<StreamOpState>().and_then(|state| state.take_sender(stream_id))
}

fn clear_stream_request_context(js_runtime: &deno_core::JsRuntime, request_id: Option<&str>) {
    let Some(request_id) = request_id.filter(|id| !id.is_empty()) else {
        return;
    };
    let op_state = js_runtime.op_state();
    let mut borrowed = op_state.borrow_mut();
    if let Some(store) = borrowed.try_borrow_mut::<RequestContextStore>() {
        store.remove(request_id);
    }
}

fn prune_orphaned_settled(js_runtime: &deno_core::JsRuntime, pending_streams: &[PendingStream]) {
    let active: FxHashSet<&str> = pending_streams.iter().map(|s| s.stream_id.as_str()).collect();
    let op_state = js_runtime.op_state();
    let mut borrowed = op_state.borrow_mut();
    if let Some(state) = borrowed.try_borrow_mut::<StreamOpState>() {
        state.settled.retain(|id, _| active.contains(id.as_str()));
    }
}

fn fail_pending_stream(
    js_runtime: &mut deno_core::JsRuntime,
    stream: &mut PendingStream,
    err: RariError,
) {
    let slot_key = &stream.slot_key;
    let cleanup = format!(
        r"(function() {{
            if (globalThis['~rari_concurrent'] && globalThis['~rari_concurrent']['{slot_key}']) {{
                delete globalThis['~rari_concurrent']['{slot_key}'];
            }}
            if (globalThis['{slot_key}']) {{
                delete globalThis['{slot_key}'];
            }}
        }})()"
    );
    let _ = js_runtime.execute_script(format!("cleanup_stream_fail_{slot_key}"), cleanup);

    if let Some(sender) = take_stream_sender(js_runtime, &stream.stream_id) {
        let _ = sender.try_send(Err(err.clone()));
    }
    {
        let op_state = js_runtime.op_state();
        let mut borrowed = op_state.borrow_mut();
        if let Some(state) = borrowed.try_borrow_mut::<StreamOpState>() {
            let _ = state.take_settled(&stream.stream_id);
        }
    }
    clear_stream_request_context(js_runtime, stream.request_id.as_deref());
    if let Some(tx) = stream.result_tx.take() {
        let _ = tx.send(Err(err));
    }
    stream.done = true;
}

fn check_pending_streams(
    js_runtime: &mut deno_core::JsRuntime,
    pending_streams: &mut [PendingStream],
) {
    for stream in pending_streams.iter_mut() {
        if stream.done {
            continue;
        }

        let settled = {
            let op_state = js_runtime.op_state();
            let mut borrowed = op_state.borrow_mut();
            borrowed
                .try_borrow_mut::<StreamOpState>()
                .and_then(|state| state.take_settled(&stream.stream_id))
        };

        let Some(settled) = settled else {
            if stream.start.elapsed() >= stream.timeout {
                let err = RariError::timeout(format!(
                    "Streaming script timed out for '{}'",
                    stream.stream_id
                ));
                fail_pending_stream(js_runtime, stream, err);
            }
            continue;
        };

        let slot_key = &stream.slot_key;
        let cleanup = format!(
            r"(function() {{
                if (globalThis['~rari_concurrent'] && globalThis['~rari_concurrent']['{slot_key}']) {{
                    delete globalThis['~rari_concurrent']['{slot_key}'];
                }}
                if (globalThis['{slot_key}']) {{
                    delete globalThis['{slot_key}'];
                }}
            }})()"
        );
        let _ = js_runtime.execute_script(format!("cleanup_stream_{slot_key}"), cleanup);

        let result = settled.map_err(RariError::js_execution);

        let leftover = take_stream_sender(js_runtime, &stream.stream_id);
        if let Some(sender) = leftover {
            let stream_err = match &result {
                Err(err) => err.clone(),
                Ok(()) => RariError::js_execution(format!(
                    "Streaming script for '{}' ended without completing the stream",
                    stream.stream_id
                )),
            };
            let _ = sender.try_send(Err(stream_err.clone()));
            if result.is_ok() {
                clear_stream_request_context(js_runtime, stream.request_id.as_deref());
                if let Some(tx) = stream.result_tx.take() {
                    let _ = tx.send(Err(stream_err));
                }
                stream.done = true;
                continue;
            }
        }

        clear_stream_request_context(js_runtime, stream.request_id.as_deref());
        if let Some(tx) = stream.result_tx.take() {
            let _ = tx.send(result);
        }
        stream.done = true;
    }
}

fn extract_component_id_from_specifier(specifier: &str) -> String {
    if let Some(server_idx) = specifier.rfind("/server/") {
        let after_server = &specifier[server_idx + 8..];
        after_server.split('?').next().unwrap_or(after_server).trim_end_matches(".js").to_string()
    } else if let Some(component_idx) = specifier.rfind("/rari_component/") {
        let after_component = &specifier[component_idx + 16..];
        after_component
            .split('?')
            .next()
            .unwrap_or(after_component)
            .trim_end_matches(".js")
            .to_string()
    } else if let Some(hmr_idx) = specifier.rfind("/rari_hmr/pending/") {
        let after_hmr = &specifier[hmr_idx + "/rari_hmr/pending/".len()..];
        after_hmr.split('?').next().unwrap_or(after_hmr).trim_end_matches(".js").to_string()
    } else if let Some(hmr_idx) = specifier.rfind("/rari_hmr/server/") {
        let after_hmr = &specifier[hmr_idx + "/rari_hmr/server/".len()..];
        after_hmr.split('?').next().unwrap_or(after_hmr).trim_end_matches(".js").to_string()
    } else {
        specifier
            .split('/')
            .next_back()
            .unwrap_or(specifier)
            .split('?')
            .next()
            .unwrap_or(specifier)
            .trim_end_matches(".js")
            .to_string()
    }
}

impl JsRuntimeInterface for RariRuntime {
    fn v8_heap_metrics(&self) -> Option<super::interface::V8HeapMetrics> {
        self.heap_metrics.snapshot()
    }

    fn execute_script(
        &self,
        script_name: String,
        script_code: String,
    ) -> Pin<Box<dyn Future<Output = Result<Value, RariError>> + Send>> {
        let runtime = self.clone();

        Box::pin(async move {
            let (response_sender, response_receiver) = oneshot::channel();

            runtime
                .send_js_request(JsRequest::ExecuteScript {
                    script_name,
                    script_code,
                    result_tx: response_sender,
                })
                .await?;

            response_receiver
                .await
                .map_err(|_| RariError::js_runtime(JS_EXECUTOR_FAILED_ERROR.to_string()))?
        })
    }

    fn execute_script_batch(&self, scripts: Vec<(String, String)>) -> AsyncBatchResult {
        let request_sender = self.request_sender.clone();

        Box::pin(async move {
            let (result_tx, result_rx) = mpsc::unbounded_channel();
            let script_count = scripts.len();

            if request_sender
                .send(JsRequest::ExecuteScriptBatch { scripts, result_tx })
                .await
                .is_err()
            {
                let (err_tx, err_rx) = mpsc::unbounded_channel();
                for i in 0..script_count {
                    let _ = err_tx.send((
                        i,
                        Err(RariError::js_runtime(JS_EXECUTOR_CHANNEL_CLOSED_ERROR.to_string())),
                    ));
                }
                return err_rx;
            }

            result_rx
        })
    }

    fn execute_function(
        &self,
        function_name: &str,
        args: Vec<Value>,
    ) -> Pin<Box<dyn Future<Output = Result<Value, RariError>> + Send + 'static>> {
        let request_sender = self.request_sender.clone();
        let function_name = function_name.to_string();

        Box::pin(async move {
            let args_json = serde_json::to_string(&args)
                .map_err(|e| RariError::js_runtime(format!("Failed to serialize args: {e}")))?;

            let unique_id =
                SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();

            let args_base64 = base64::Engine::encode(&STANDARD, args_json.as_bytes());

            let escaped_function_name = function_name.replace('\\', "\\\\").replace('"', "\\\"");
            let script = format!(
                r#"
                (function() {{
                    const argsBase64 = "{args_base64}";
                    const argsBinary = atob(argsBase64);
                    const argsBytes = new Uint8Array(argsBinary.length);
                    for (let i = 0; i < argsBinary.length; i++) {{
                        argsBytes[i] = argsBinary.charCodeAt(i);
                    }}
                    const argsJson = new TextDecoder('utf-8').decode(argsBytes);
                    const args = JSON.parse(argsJson);

                    if (typeof globalThis["{escaped_function_name}"] !== 'function') {{
                        throw new Error("Function not found: {escaped_function_name}");
                    }}

                    return globalThis["{escaped_function_name}"](...args);
                }})();
                "#
            );

            let (response_sender, response_receiver) = oneshot::channel();

            request_sender
                .send(JsRequest::ExecuteScript {
                    script_name: format!("exec_func_{function_name}_{unique_id}.js"),
                    script_code: script,
                    result_tx: response_sender,
                })
                .await
                .map_err(|_| RariError::js_runtime(JS_EXECUTOR_CHANNEL_CLOSED_ERROR.to_string()))?;

            response_receiver
                .await
                .map_err(|_| RariError::js_runtime(JS_EXECUTOR_FAILED_ERROR.to_string()))?
        })
    }

    fn load_es_module(
        &self,
        specifier: &str,
    ) -> Pin<Box<dyn Future<Output = Result<deno_core::ModuleId, RariError>> + Send>> {
        let request_sender = self.request_sender.clone();
        let specifier = specifier.to_string();

        Box::pin(async move {
            let (response_sender, response_receiver) = oneshot::channel();

            request_sender
                .send(JsRequest::LoadEsModule {
                    component_id: specifier,
                    result_tx: response_sender,
                })
                .await
                .map_err(|_| RariError::js_runtime(JS_EXECUTOR_CHANNEL_CLOSED_ERROR.to_string()))?;

            response_receiver
                .await
                .map_err(|_| RariError::js_runtime(JS_EXECUTOR_FAILED_ERROR.to_string()))?
        })
    }

    fn evaluate_module(
        &self,
        module_id: deno_core::ModuleId,
    ) -> Pin<Box<dyn Future<Output = Result<Value, RariError>> + Send>> {
        let request_sender = self.request_sender.clone();

        Box::pin(async move {
            let (response_sender, response_receiver) = oneshot::channel();

            request_sender
                .send(JsRequest::EvaluateModule { module_id, result_tx: response_sender })
                .await
                .map_err(|_| RariError::js_runtime(JS_EXECUTOR_CHANNEL_CLOSED_ERROR.to_string()))?;

            response_receiver
                .await
                .map_err(|_| RariError::js_runtime(JS_EXECUTOR_FAILED_ERROR.to_string()))?
        })
    }

    fn get_module_namespace(
        &self,
        module_id: deno_core::ModuleId,
    ) -> Pin<Box<dyn Future<Output = Result<Value, RariError>> + Send>> {
        let request_sender = self.request_sender.clone();

        Box::pin(async move {
            let (response_sender, response_receiver) = oneshot::channel();

            request_sender
                .send(JsRequest::GetModuleNamespace { module_id, result_tx: response_sender })
                .await
                .map_err(|_| RariError::js_runtime(JS_EXECUTOR_CHANNEL_CLOSED_ERROR.to_string()))?;

            response_receiver
                .await
                .map_err(|_| RariError::js_runtime(JS_EXECUTOR_FAILED_ERROR.to_string()))?
        })
    }

    fn add_module_to_loader(
        &self,
        specifier: &str,
        code: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), RariError>> + Send>> {
        let request_sender = self.request_sender.clone();
        let specifier_str = specifier.to_string();

        Box::pin(async move {
            let (response_sender, response_receiver) = oneshot::channel();
            request_sender
                .send(JsRequest::AddModuleToLoader {
                    specifier: specifier_str,
                    code,
                    result_tx: response_sender,
                })
                .await
                .map_err(|_| {
                    RariError::js_runtime("JS executor channel closed (add_module)".to_string())
                })?;
            response_receiver.await.map_err(|_| {
                RariError::js_runtime("JS executor failed to respond (add_module)".to_string())
            })?
        })
    }

    fn clear_module_loader_caches(
        &self,
        component_id: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), RariError>> + Send>> {
        let request_sender = self.request_sender.clone();
        let component_id_str = component_id.to_string();

        Box::pin(async move {
            let (response_sender, response_receiver) = oneshot::channel();
            request_sender
                .send(JsRequest::ClearModuleLoaderCaches {
                    component_id: component_id_str,
                    result_tx: response_sender,
                })
                .await
                .map_err(|_| {
                    RariError::js_runtime("JS executor channel closed (clear_caches)".to_string())
                })?;
            response_receiver.await.map_err(|_| {
                RariError::js_runtime("JS executor failed to respond (clear_caches)".to_string())
            })?
        })
    }

    fn set_request_context(
        &self,
        request_context: Arc<RequestContext>,
        access_scope: RequestDataAccessScope,
    ) -> Pin<Box<dyn Future<Output = Result<(), RariError>> + Send>> {
        let request_sender = self.request_sender.clone();

        Box::pin(async move {
            let (response_sender, response_receiver) = oneshot::channel();
            request_sender
                .send(JsRequest::SetRequestContext {
                    request_context,
                    access_scope,
                    result_tx: response_sender,
                })
                .await
                .map_err(|_| {
                    RariError::js_runtime(
                        "JS executor channel closed (set_request_context)".to_string(),
                    )
                })?;
            response_receiver.await.map_err(|_| {
                RariError::js_runtime(
                    "JS executor failed to respond (set_request_context)".to_string(),
                )
            })?
        })
    }

    fn clear_request_context_if_matches(
        &self,
        expected_context: Arc<RequestContext>,
    ) -> Pin<Box<dyn Future<Output = Result<(), RariError>> + Send>> {
        let request_sender = self.request_sender.clone();

        Box::pin(async move {
            let (response_sender, response_receiver) = oneshot::channel();
            request_sender
                .send(JsRequest::ClearRequestContextIfMatches {
                    expected_context,
                    result_tx: response_sender,
                })
                .await
                .map_err(|_| {
                    RariError::js_runtime(
                        "JS executor channel closed (clear_request_context_if_matches)".to_string(),
                    )
                })?;
            response_receiver.await.map_err(|_| {
                RariError::js_runtime(
                    "JS executor failed to respond (clear_request_context_if_matches)".to_string(),
                )
            })?
        })
    }

    fn execute_script_for_streaming(
        &self,
        stream_id: String,
        script_name: String,
        script_code: String,
        chunk_sender: mpsc::Sender<Result<Vec<u8>, RariError>>,
    ) -> Pin<Box<dyn Future<Output = Result<(), RariError>> + Send>> {
        let runtime = self.clone();

        Box::pin(async move {
            let completion = runtime
                .queue_script_for_streaming(
                    stream_id,
                    script_name,
                    script_code,
                    chunk_sender,
                    None,
                    RequestDataAccessScope::Unscoped,
                )
                .await?;
            completion.await
        })
    }

    fn queue_script_for_streaming(
        &self,
        stream_id: String,
        script_name: String,
        script_code: String,
        chunk_sender: mpsc::Sender<Result<Vec<u8>, RariError>>,
        request_context: Option<Arc<RequestContext>>,
        access_scope: RequestDataAccessScope,
    ) -> QueueStreamingScriptFuture {
        let runtime = self.clone();

        Box::pin(async move {
            let (response_sender, response_receiver) = oneshot::channel();

            runtime
                .send_js_request(JsRequest::ExecuteScriptForStreaming {
                    stream_id,
                    script_name,
                    script_code,
                    chunk_sender,
                    request_context,
                    access_scope,
                    result_tx: response_sender,
                })
                .await?;

            let completion: Pin<Box<dyn Future<Output = Result<(), RariError>> + Send>> =
                Box::pin(async move {
                    response_receiver.await.map_err(|_| {
                        RariError::js_runtime(
                            "JS executor failed to respond (execute_script_for_streaming)"
                                .to_string(),
                        )
                    })?
                });
            Ok(completion)
        })
    }

    fn register_request_context(
        &self,
        request_context: Arc<RequestContext>,
        access_scope: RequestDataAccessScope,
    ) -> Pin<Box<dyn Future<Output = Result<(), RariError>> + Send>> {
        let runtime = self.clone();

        Box::pin(async move {
            let (response_sender, response_receiver) = oneshot::channel();
            runtime
                .send_js_request(JsRequest::RegisterRequestContext {
                    request_context,
                    access_scope,
                    result_tx: response_sender,
                })
                .await?;
            response_receiver.await.map_err(|_| {
                RariError::js_runtime(
                    "JS executor failed to respond (register_request_context)".to_string(),
                )
            })?
        })
    }

    fn unregister_request_context(
        &self,
        request_id: &str,
    ) -> Pin<Box<dyn Future<Output = Result<(), RariError>> + Send>> {
        let runtime = self.clone();
        let request_id = request_id.to_string();

        Box::pin(async move {
            let (response_sender, response_receiver) = oneshot::channel();
            runtime
                .send_js_request(JsRequest::UnregisterRequestContext {
                    request_id,
                    result_tx: response_sender,
                })
                .await?;
            response_receiver.await.map_err(|_| {
                RariError::js_runtime(
                    "JS executor failed to respond (unregister_request_context)".to_string(),
                )
            })?
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc as std_mpsc, time::Duration};

    use deno_core::{JsRuntime, RuntimeOptions};

    use super::{
        Arc, ProfiledRuntimeThread, ProfiledRuntimeThreadJoin, ProfiledShutdownState, RariRuntime,
        RuntimeShutdownSignal, mark_server_shutdown_started, owner_drop_shutdown_signal,
        profile_rotation_deadline, recv_js_request_or_shutdown, request_profiled_runtime_shutdown,
        start_profile_flush_budget,
    };
    use crate::runtime::{
        cpu_profiler::WorkerProfileRegistry,
        factory::{lock_v8_runtime_init, runtime_builder::build_js_runtime},
    };

    #[test]
    fn profile_rotation_deadline_rejects_unrepresentable_interval() {
        assert!(profile_rotation_deadline(Duration::from_secs(u64::MAX)).is_none());
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Test Tokio runtime must initialize")]
    fn server_shutdown_signal_preserves_profile_admission_deadline() {
        let runtime = super::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create test Tokio runtime");
        let (shutdown_sender, shutdown_receiver) = super::mpsc::unbounded_channel();
        let (priority_sender, mut priority_receiver) = super::mpsc::channel(1);
        let (request_sender, mut request_receiver) = super::mpsc::channel(1);
        let deadline = super::Instant::now() + Duration::from_secs(1);
        let _ = shutdown_sender.send(RuntimeShutdownSignal::ServerShutdown { deadline });
        let mut shutdown_receiver = Some(shutdown_receiver);
        let mut received_deadline = None;

        let request = runtime.block_on(recv_js_request_or_shutdown(
            &mut priority_receiver,
            &mut request_receiver,
            &mut shutdown_receiver,
            &mut received_deadline,
        ));

        assert!(request.is_none(), "server shutdown should end the request loop");
        assert_eq!(received_deadline, Some(deadline));
        drop((priority_sender, request_sender));
    }

    #[test]
    fn owner_drop_uses_server_deadline_after_shutdown_is_marked() {
        let mut state = ProfiledShutdownState::default();
        let now = super::Instant::now();
        assert!(matches!(
            owner_drop_shutdown_signal(&mut state, now),
            RuntimeShutdownSignal::RuntimeDropped
        ));

        mark_server_shutdown_started(&mut state);
        assert_eq!(state.deadline, None, "SIGTERM should not start the flush budget");
        let after_graceful_drain = now + Duration::from_secs(60);
        let first = owner_drop_shutdown_signal(&mut state, after_graceful_drain);
        let second = owner_drop_shutdown_signal(&mut state, after_graceful_drain);
        let deadlines = [first, second].map(|signal| match signal {
            RuntimeShutdownSignal::ServerShutdown { deadline } => Some(deadline),
            RuntimeShutdownSignal::RuntimeDropped => None,
        });

        assert_eq!(deadlines[0], deadlines[1]);
        assert_eq!(
            deadlines[0],
            Some(after_graceful_drain + super::PROFILED_RUNTIME_SHUTDOWN_TIMEOUT)
        );
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Runtime shutdown signal must be delivered")]
    fn owner_drop_after_shutdown_allows_new_workers_to_finish_during_drain() {
        let mut js_runtime = {
            let _init_guard = lock_v8_runtime_init();
            JsRuntime::new(RuntimeOptions::default())
        };
        let mut state = ProfiledShutdownState::default();
        let now = super::Instant::now();
        mark_server_shutdown_started(&mut state);
        let (shutdown_sender, mut shutdown_receiver) = super::mpsc::unbounded_channel();
        let worker_registry = Arc::new(parking_lot::Mutex::new(WorkerProfileRegistry::default()));
        let owner_drop_registry = Arc::clone(&worker_registry);

        request_profiled_runtime_shutdown(&shutdown_sender, &mut state, now, |deadline| {
            assert!(matches!(
                shutdown_receiver.try_recv(),
                Err(super::mpsc::error::TryRecvError::Empty)
            ));
            owner_drop_registry.lock().set_admission_deadline(deadline);
        });

        let signal = shutdown_receiver.try_recv().expect("receive runtime shutdown signal");
        let signal_deadline = match signal {
            RuntimeShutdownSignal::ServerShutdown { deadline } => Some(deadline),
            RuntimeShutdownSignal::RuntimeDropped => None,
        };
        assert_eq!(state.deadline, signal_deadline);
        assert!(signal_deadline.is_some(), "owner drop should preserve the server flush deadline");

        let late_termination =
            worker_registry.lock().register(1, js_runtime.v8_isolate().thread_safe_handle());
        assert!(
            late_termination.is_none(),
            "an owner-drop admission deadline must not terminate workers created during drain"
        );
    }

    #[test]
    fn final_profile_flush_budget_starts_after_graceful_drain() {
        let now = super::Instant::now();
        let prior_deadline = now + Duration::from_secs(1);
        let after_graceful_drain = now + Duration::from_secs(60);
        let mut state =
            ProfiledShutdownState { server_shutdown_started: true, deadline: Some(prior_deadline) };
        let mut worker_deadline = None;

        let deadline = start_profile_flush_budget(&mut state, after_graceful_drain, |deadline| {
            worker_deadline = Some(deadline);
        });

        assert_eq!(deadline, after_graceful_drain + super::PROFILED_RUNTIME_SHUTDOWN_TIMEOUT);
        assert_eq!(state.deadline, Some(deadline));
        assert_eq!(worker_deadline, Some(deadline));
    }

    #[test]
    #[expect(clippy::expect_used, reason = "The spinning isolate must finish for test cleanup")]
    fn dropping_profiled_runtime_is_nonblocking_and_shutdown_is_bounded() {
        let (started_sender, started_receiver) = std_mpsc::channel();
        let (finished_sender, finished_receiver) = std_mpsc::channel();
        let (shutdown_sender, shutdown_receiver) = super::mpsc::unbounded_channel();
        let join_handle = super::thread::spawn(move || {
            let runtime = super::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build test Tokio runtime");
            runtime.block_on(async move {
                let _shutdown_receiver = shutdown_receiver;
                let (mut js_runtime, _) = build_js_runtime(None).expect("build test JS runtime");
                started_sender.send(()).expect("notify that the isolate is initialized");
                js_runtime
                    .execute_script(
                        "spinning_isolate.js",
                        "const stopAt = Date.now() + 800; while (Date.now() < stopAt) {}",
                    )
                    .expect("spin the isolate until the test observes the drop");
            });
            finished_sender.send(()).expect("notify that the isolate has finished");
        });
        started_receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("JS runtime should initialize");
        super::thread::sleep(Duration::from_millis(100));

        let profiled_thread =
            Arc::new(ProfiledRuntimeThread { shutdown_sender: shutdown_sender.clone() });
        let (request_sender, _) = super::mpsc::channel(1);
        let (priority_sender, _) = super::mpsc::channel(1);
        let runtime = RariRuntime {
            request_sender,
            priority_sender,
            heap_metrics: Arc::new(super::V8HeapMetricsState::default()),
            _profiled_thread: Some(profiled_thread),
        };
        let started_at = super::Instant::now();
        drop(runtime);

        assert!(
            started_at.elapsed() < Duration::from_millis(100),
            "dropping a runtime waited for its spinning isolate: {:?}",
            started_at.elapsed(),
        );

        let shutdown_started_at = super::Instant::now();
        super::shutdown_profiled_threads(
            vec![ProfiledRuntimeThreadJoin { shutdown_sender, join_handle }],
            super::Instant::now() + Duration::from_millis(150),
        );
        assert!(
            shutdown_started_at.elapsed() < Duration::from_millis(300),
            "profiled runtime shutdown exceeded its deadline: {:?}",
            shutdown_started_at.elapsed(),
        );
        finished_receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("the spinning isolate should finish after the shutdown deadline");
    }

    #[test]
    fn registering_rebuilt_profiled_runtimes_reaps_finished_threads() {
        let mut threads = Vec::new();

        for _ in 0..8 {
            let join_handle = super::thread::spawn(|| {});
            while !join_handle.is_finished() {
                super::thread::yield_now();
            }
            let (shutdown_sender, _shutdown_receiver) = super::mpsc::unbounded_channel();
            let profiled_thread =
                super::register_profiled_runtime_thread(&mut threads, shutdown_sender, join_handle);
            drop(profiled_thread);

            assert_eq!(
                threads.len(),
                1,
                "a completed runtime thread should be reaped before the next rebuild",
            );
        }
    }
}
