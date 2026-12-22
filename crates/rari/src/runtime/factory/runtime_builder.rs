use std::{
    borrow::Cow,
    rc::Rc,
    sync::{Arc, LazyLock},
};

use cow_utils::CowUtils;
use deno_core::{Extension, JsRuntime, RuntimeOptions};
use deno_runtime::BootstrapOptions;
use rari_error::RariError;
use rustc_hash::FxHashMap;

#[cfg(test)]
use crate::runtime::factory::assert_v8_runtime_init_held_by_current_thread;
use crate::runtime::{
    JsHeapLimit, ext,
    factory::{
        V8RuntimeInitGuard,
        create_params::runtime_create_params,
        heap_metrics::{V8HeapMetricsState, configure_heap_metrics},
        lock_v8_runtime_init,
        utils::constants::{ENV_INJECTION_SCRIPT, MODULE_CHECK_SCRIPT, NODE_BOOTSTRAP_SCRIPT},
    },
    module_loader::RariModuleLoader,
    ops::{self, StreamOpState},
};

const NODE_CONSOLE_SCOPE_SPECIFIER: &str = "ext:runtime/98_global_scope_shared.js";
const NODE_CONSOLE_SCOPE_SOURCE: &str = include_str!("../ext/runtime/node_console_scope.ts");
const RESPONSE_AVAILABILITY_INIT_SCRIPT: &str = include_str!("js/response_availability_helper.js");

/// Constructs the main `JsRuntime` for Rari and for tests. It holds the shared V8 init lock
/// across `JsRuntime::new` and hands the guard to the options builder for
/// `runtime_create_params`. The guard type does not stop other code from calling
/// `JsRuntime::new` directly, so new main-runtime construction should go through here.
///
/// Web workers are a separate path: `create_web_worker_callback` builds them through
/// `WebWorker::bootstrap_from_options` and takes the same lock itself.
pub fn initialize_js_runtime(
    build_options: impl FnOnce(&V8RuntimeInitGuard) -> RuntimeOptions,
) -> JsRuntime {
    let init_guard = lock_v8_runtime_init();
    let options = build_options(&init_guard);
    #[cfg(test)]
    assert_v8_runtime_init_held_by_current_thread();
    JsRuntime::new(options)
}

fn residual_lazy_esm_sources() -> &'static [(&'static str, &'static str)] {
    static SOURCES: LazyLock<Vec<(&'static str, &'static str)>> = LazyLock::new(|| {
        let mut sources = RESIDUAL_LAZY_ESM_SOURCES.to_vec();
        if let Err(index) = sources.binary_search_by_key(&NODE_CONSOLE_SCOPE_SPECIFIER, |(s, _)| *s)
        {
            sources.insert(index, (NODE_CONSOLE_SCOPE_SPECIFIER, NODE_CONSOLE_SCOPE_SOURCE));
        }
        sources
    });
    LazyLock::force(&SOURCES).as_slice()
}

fn sync_bootstrap_options(runtime: &JsRuntime, has_node_modules_dir: bool) {
    let state = runtime.op_state();
    let mut state = state.borrow_mut();
    let mut options = state.try_take::<BootstrapOptions>().unwrap_or_else(|| BootstrapOptions {
        args: vec!["--colors".to_string()],
        ..BootstrapOptions::default()
    });
    options.has_node_modules_dir = has_node_modules_dir;
    state.put(options);
}

static RUNTIME_SNAPSHOT: &[u8] = include_bytes!("../../../snapshots/RARI_SNAPSHOT.bin");
include!("../../../snapshots/residual_lazy_sources.rs");

#[cfg(test)]
pub fn build_js_runtime(
    env_vars: Option<FxHashMap<String, String>>,
) -> Result<(JsRuntime, Rc<RariModuleLoader>), RariError> {
    build_js_runtime_with_heap_limit(env_vars, None, Arc::new(V8HeapMetricsState::default()))
}

pub fn build_js_runtime_with_heap_limit(
    env_vars: Option<FxHashMap<String, String>>,
    heap_limit: Option<JsHeapLimit>,
    heap_metrics: Arc<V8HeapMetricsState>,
) -> Result<(JsRuntime, Rc<RariModuleLoader>), RariError> {
    let streaming_ops = get_streaming_ops();

    let ext_options = ext::ExtensionOptions::default();
    let module_loader = Rc::new(RariModuleLoader::new(Arc::clone(&ext_options.node_resolver)));
    let has_node_modules_dir = ext_options.node_resolver.has_node_modules_dir();
    let (mut extensions, lazy_args) = ext::extensions_with_lazy_args(&ext_options, true);

    extensions.push(Extension {
        name: "rari:streaming",
        ops: Cow::Owned(streaming_ops),
        op_state_fn: Some(Box::new(|state| {
            state.put(StreamOpState::default());
            state.put(ops::RequestContextStore::default());
            state.put(ops::rari_main_module());
            let feature_checker = deno_features::FeatureChecker::default();
            state.put(Arc::new(feature_checker));
        })),
        ..Default::default()
    });

    let mut runtime = initialize_js_runtime(|init_guard| RuntimeOptions {
        #[expect(
            clippy::clone_on_ref_ptr,
            reason = "Trait object coercion: Rc<RariModuleLoader> -> Rc<dyn ModuleLoader>"
        )]
        module_loader: Some(module_loader.clone()),
        extensions,
        extension_transpiler: Some(module_loader.as_extension_transpiler()),
        startup_snapshot: Some(RUNTIME_SNAPSHOT),
        residual_lazy_esm_sources: residual_lazy_esm_sources(),
        residual_lazy_js_sources: RESIDUAL_LAZY_JS_SOURCES,
        create_params: Some(runtime_create_params(init_guard, heap_limit)),
        ..Default::default()
    });

    configure_heap_metrics(&mut runtime, heap_metrics, heap_limit);

    runtime
        .lazy_init_extensions(lazy_args)
        .map_err(|err| RariError::js_runtime(format!("Failed to lazy-init extensions: {err}")))?;

    sync_bootstrap_options(&runtime, has_node_modules_dir);

    runtime.execute_script("node_bootstrap.js", NODE_BOOTSTRAP_SCRIPT.to_string()).map_err(
        |err| RariError::js_runtime(format!("Failed to stash node bootstrap args: {err}")),
    )?;

    runtime
        .execute_script(
            "response_availability_init.js",
            RESPONSE_AVAILABILITY_INIT_SCRIPT.to_string(),
        )
        .map_err(|err| {
            RariError::js_runtime(format!(
                "Failed to initialize response availability helper: {err}"
            ))
        })?;

    if let Some(env_vars) = env_vars {
        let env_script = ENV_INJECTION_SCRIPT.cow_replace(
            "const envVars = {};",
            &format!(
                "const envVars = {};",
                serde_json::to_string(&env_vars).unwrap_or_else(|_| "{}".to_string())
            ),
        );

        if let Err(err) = runtime.execute_script("env_vars.js", env_script.into_owned()) {
            eprintln!("[rari] Failed to inject environment variables: {err}");
        }
    }

    if let Err(err) =
        runtime.execute_script("module_registration_check.js", MODULE_CHECK_SCRIPT.to_string())
    {
        eprintln!("[rari] Failed to check module registration extension: {err}");
    }

    Ok((runtime, module_loader))
}

fn get_streaming_ops() -> Vec<deno_core::OpDecl> {
    ops::get_streaming_ops()
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        process::{self, Command},
        sync::{
            Arc, Barrier,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
    };

    use deno_core::RuntimeOptions;
    use tokio::runtime::Builder;

    use super::{build_js_runtime, initialize_js_runtime};
    use crate::runtime::factory::executor::execute_as_script;

    // Worker bootstrap restores the worker startup snapshot; this timeout leaves room for debug
    // builds on loaded CI runners.
    const WORKER_BOOTSTRAP_TIMEOUT_MS: u64 = 120_000;

    const MODULE_WORKER_TEST_SCRIPT: &str = r#"
                import("node:worker_threads").then(({ Worker }) =>
                    new Promise((resolve, reject) => {
                        const worker = new Worker(new URL("__MODULE_WORKER_URL__"));
                        let echoed;
                        worker.once("message", (value) => {
                            echoed = value;
                        });
                        worker.once("error", reject);
                        worker.once("exit", (exitCode) => resolve({ echoed, exitCode }));
                        worker.postMessage("module message");
                    })
                );
            "#;

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "Worker startup and completion are the behavior under test"
    )]
    async fn node_worker_threads_worker_receives_message_after_idle_period() {
        let (mut runtime, module_loader) =
            build_js_runtime(None).expect("build snapshot-backed JS runtime");
        let result = execute_as_script(
            &mut runtime,
            &module_loader,
            "worker_threads_test.js",
            r#"
                import("node:worker_threads").then(({ Worker }) =>
                    new Promise((resolve, reject) => {
                        const worker = new Worker(
                            `
                                const { parentPort } = require("node:worker_threads");
                                const echo = (value) => {
                                    if (value === "close") {
                                        parentPort.off("message", echo);
                                        return;
                                    }
                                    parentPort.postMessage(value);
                                };
                                parentPort.on("message", echo);
                            `,
                            { eval: true },
                        );
                        const echoes = [];
                        let idleMessageTimeout;
                        let exitTimeout;
                        let settled = false;
                        const clearTimeouts = () => {
                            clearTimeout(exitTimeout);
                            clearTimeout(idleMessageTimeout);
                        };
                        const fail = (error) => {
                            if (settled) return;
                            settled = true;
                            clearTimeouts();
                            worker.terminate().then(() => reject(error), reject);
                        };
                        exitTimeout = setTimeout(() => {
                            fail(new Error("worker did not exit naturally after echoing both messages"));
                        }, 10_000);
                        worker.on("message", (value) => {
                            const expected = echoes.length === 0 ? "first message" : "second message";
                            if (value !== expected) {
                                fail(new Error(`worker echoed ${value} instead of ${expected}`));
                                return;
                            }
                            echoes.push(value);
                            if (echoes.length === 1) {
                                idleMessageTimeout = setTimeout(() => {
                                    worker.postMessage("second message");
                                }, 500);
                                return;
                            }
                            worker.postMessage("close");
                        });
                        worker.once("error", fail);
                        worker.once("exit", (exitCode) => {
                            clearTimeouts();
                            if (settled) return;
                            settled = true;
                            resolve({
                                echoes,
                                exitCode,
                            });
                        });
                        worker.postMessage("first message");
                    })
                );
            "#,
            WORKER_BOOTSTRAP_TIMEOUT_MS,
        )
        .await
        .expect("worker should echo a second message after an idle period and exit naturally");

        assert_eq!(
            result,
            serde_json::json!({
                "echoes": ["first message", "second message"],
                "exitCode": 0,
            })
        );
    }

    #[tokio::test]
    #[expect(
        clippy::expect_used,
        reason = "Module worker startup and completion are the behavior under test"
    )]
    async fn module_worker_echoes_message_from_module_file() {
        // An ES module entry (a `.mjs` file) rather than an eval'd script, so the worker loads its
        // entry through the module loader.
        let worker_dir = env::temp_dir().join(format!("rari-module-worker-{}", process::id()));
        fs::create_dir_all(&worker_dir).expect("create module worker fixture directory");
        let worker_path = worker_dir.join("echo.mjs");
        fs::write(
            &worker_path,
            r#"import { parentPort } from "node:worker_threads";
const echo = (value) => {
    parentPort.postMessage(value);
    parentPort.off("message", echo);
};
parentPort.on("message", echo);
"#,
        )
        .expect("write module worker fixture");
        let worker_url = format!("file://{}", worker_path.display());

        let (mut runtime, module_loader) =
            build_js_runtime(None).expect("build snapshot-backed JS runtime");
        let script = MODULE_WORKER_TEST_SCRIPT.replace("__MODULE_WORKER_URL__", &worker_url);
        let result = execute_as_script(
            &mut runtime,
            &module_loader,
            "module_worker_test.js",
            &script,
            WORKER_BOOTSTRAP_TIMEOUT_MS,
        )
        .await;
        fs::remove_dir_all(&worker_dir).expect("remove module worker fixture directory");
        let result = result.expect("module worker should echo its message and exit naturally");

        assert_eq!(
            result,
            serde_json::json!({
                "echoed": "module message",
                "exitCode": 0,
            })
        );
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "Runtime initialization failures should fail the regression test"
    )]
    fn default_and_rari_snapshot_isolates_can_coexist_in_fresh_processes() {
        // V8 initializes shared read-only pages per process, so each order must start clean.
        const ORDER_ENV: &str = "RARI_SNAPSHOT_COMPATIBILITY_ORDER";

        if let Ok(order) = env::var(ORDER_ENV) {
            assert!(
                matches!(order.as_str(), "default-first" | "rari-first"),
                "unknown snapshot compatibility test order: {order}"
            );
            if order == "default-first" {
                run_default_then_rari_snapshot_order();
            } else {
                run_rari_then_default_snapshot_order();
            }
            return;
        }

        for order in ["default-first", "rari-first"] {
            let output = Command::new(env::current_exe().expect("test executable path"))
                .arg("default_and_rari_snapshot_isolates_can_coexist_in_fresh_processes")
                .arg("--nocapture")
                .env(ORDER_ENV, order)
                .output()
                .expect("spawn fresh snapshot compatibility test process");

            assert!(
                output.status.success(),
                "snapshot compatibility child ({order}) failed\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "Runtime initialization failures should fail the regression test"
    )]
    fn run_default_then_rari_snapshot_order() {
        let (first_created_tx, first_created_rx) = mpsc::channel::<()>();
        let (second_ready_tx, second_ready_rx) = mpsc::channel::<()>();
        let (first_checked_tx, first_checked_rx) = mpsc::channel::<()>();
        let first_thread = thread::spawn(move || {
            let tokio_runtime = Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("create first-isolate Tokio runtime");
            let _tokio_guard = tokio_runtime.enter();
            let mut first_runtime = initialize_js_runtime(|_| RuntimeOptions::default());
            first_created_tx.send(()).expect("report first default isolate creation");

            second_ready_rx.recv().expect("wait for second isolate creation");
            first_runtime
                .execute_script("default_snapshot_lifetime.js", "1 + 1")
                .expect("first default isolate should work beside Rari snapshot");
            first_checked_tx.send(()).expect("report first default isolate check");

            second_ready_rx.recv().expect("wait for second isolate drop");
            first_runtime
                .execute_script("default_snapshot_after_rari_drop.js", "1 + 1")
                .expect("first default isolate should remain usable after Rari drops");
        });

        first_created_rx.recv().expect("first default isolate should be created");
        let tokio_runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create second-isolate Tokio runtime");
        let _tokio_guard = tokio_runtime.enter();
        let (mut second_runtime, _module_loader) =
            build_js_runtime(None).expect("build second Rari snapshot runtime");
        second_runtime
            .execute_script("rari_snapshot_lifetime.js", "1 + 1")
            .expect("second Rari isolate should remain usable beside default snapshot");
        second_ready_tx.send(()).expect("first default isolate should be waiting");
        first_checked_rx.recv().expect("first default isolate should remain usable");
        drop(second_runtime);
        second_ready_tx.send(()).expect("first default isolate should wait for second drop");
        first_thread.join().expect("first default isolate should remain usable after Rari drops");
    }

    #[expect(
        clippy::expect_used,
        reason = "Runtime initialization failures should fail the regression test"
    )]
    fn run_rari_then_default_snapshot_order() {
        let (first_created_tx, first_created_rx) = mpsc::channel::<()>();
        let (second_ready_tx, second_ready_rx) = mpsc::channel::<()>();
        let (first_checked_tx, first_checked_rx) = mpsc::channel::<()>();
        let first_thread = thread::spawn(move || {
            let tokio_runtime = Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("create first-isolate Tokio runtime");
            let _tokio_guard = tokio_runtime.enter();
            let (mut first_runtime, _module_loader) =
                build_js_runtime(None).expect("build first Rari snapshot runtime");
            first_created_tx.send(()).expect("report first Rari isolate creation");

            second_ready_rx.recv().expect("wait for second isolate creation");
            first_runtime
                .execute_script("rari_snapshot_lifetime.js", "1 + 1")
                .expect("first Rari isolate should work beside default snapshot");
            first_checked_tx.send(()).expect("report first Rari isolate check");

            second_ready_rx.recv().expect("wait for second isolate drop");
            first_runtime
                .execute_script("rari_snapshot_after_default_drop.js", "1 + 1")
                .expect("first Rari isolate should remain usable after default drops");
        });

        first_created_rx.recv().expect("first Rari isolate should be created");
        let tokio_runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create second-isolate Tokio runtime");
        let _tokio_guard = tokio_runtime.enter();
        let mut second_runtime = initialize_js_runtime(|_| RuntimeOptions::default());
        second_runtime
            .execute_script("default_snapshot_lifetime.js", "1 + 1")
            .expect("second default isolate should remain usable beside Rari snapshot");
        second_ready_tx.send(()).expect("first Rari isolate should be waiting");
        first_checked_rx.recv().expect("first Rari isolate should remain usable");
        drop(second_runtime);
        second_ready_tx.send(()).expect("first Rari isolate should wait for second drop");
        first_thread.join().expect("first Rari isolate should remain usable after default drops");
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "Runtime initialization failures should fail the regression test"
    )]
    fn runtime_constructor_holds_shared_lock_on_current_thread() {
        const THREAD_COUNT: usize = 12;
        let start = Arc::new(Barrier::new(THREAD_COUNT));
        let handles = (0..THREAD_COUNT)
            .map(|_| {
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    start.wait();
                    let tokio_runtime = Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("create Tokio runtime");
                    let _tokio_guard = tokio_runtime.enter();
                    let runtime = initialize_js_runtime(|_| RuntimeOptions::default());
                    drop(runtime);
                })
            })
            .collect::<Vec<_>>();

        for handle in handles {
            handle.join().expect("runtime initialization thread should succeed");
        }
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "Runtime initialization failures should fail the regression test"
    )]
    fn parallel_snapshot_runtime_creation_is_safe() {
        const RUNTIME_COUNT: usize = 12;
        const RUNTIME_ROUNDS: usize = 16;
        // Released by the test thread after every worker is spawned, so a worker that panics
        // cannot leave its peers waiting; they only spin until the gate opens.
        let start = Arc::new(AtomicBool::new(false));
        let handles = (0..RUNTIME_COUNT)
            .map(|_| {
                let start = Arc::clone(&start);
                thread::spawn(move || {
                    let runtime = Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("create Tokio runtime");
                    while !start.load(Ordering::Acquire) {
                        thread::yield_now();
                    }
                    for _ in 0..RUNTIME_ROUNDS {
                        runtime.block_on(async {
                            let (js_runtime, _module_loader) =
                                build_js_runtime(None).expect("build snapshot-backed JS runtime");
                            drop(js_runtime);
                        });
                    }
                })
            })
            .collect::<Vec<_>>();
        start.store(true, Ordering::Release);

        for handle in handles {
            handle.join().expect("snapshot-backed runtime thread should succeed");
        }
    }
}
