#![cfg(unix)]
#![expect(clippy::expect_used)]

use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io,
    net::{Ipv4Addr, SocketAddr, TcpListener},
    os::unix::{ffi::OsStringExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{self, Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use futures_util::StreamExt;
use nix::{
    sys::signal::{Signal, kill, killpg},
    unistd::Pid,
};
use rari::server::host::utils::component::get_dist_path_for_component;
use reqwest::Client;
use serde_json::{Value, json};
use tokio::time::{sleep, timeout};

const PAGE_FUNCTION: &str = "ProfiledAppPage";
const CPU_PROFILE_DIR_ENV: &str = "RARI_CPU_PROFILE_DIR";
const CPU_PROFILE_ROTATION_INTERVAL_ENV: &str = "RARI_CPU_PROFILE_INTERVAL_SECS";
const PROFILED_PAGE_MARKER: &str = "PROFILED_APP_PAGE_RENDERED";
const PROFILED_LOADING_MARKER: &str = "PROFILED_LOADING_FALLBACK";
const HEAP_LIMIT_ALLOCATIONS_MARKER: &str = "HEAP_LIMIT_FIXTURE_ALLOCATIONS_STARTED";
const HEAP_LIMIT_REACHED_MESSAGE: &str = "JS heap limit was reached: 128 MiB";
#[cfg(feature = "jemalloc")]
const METRICS_RENDER_STARTED_MARKER: &str = "METRICS_RENDER_STARTED";

struct TestProject {
    root: PathBuf,
    profile_dir: PathBuf,
}

impl TestProject {
    fn new() -> Self {
        Self::with_streaming_page(false)
    }

    fn with_streaming_page(streaming_page: bool) -> Self {
        static NEXT_PROJECT_ID: AtomicUsize = AtomicUsize::new(0);
        let root = env::temp_dir().join(format!(
            "rari-cpu-profile-server-{}-{}",
            process::id(),
            NEXT_PROJECT_ID.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).expect("create temporary app project");

        let profile_dir = root.join("profiles");
        fs::create_dir(&profile_dir).expect("create CPU profile directory");

        let server_dir = root.join("dist/server");
        fs::create_dir_all(&server_dir).expect("create server output directory");
        fs::write(
            server_dir.join("routes.json"),
            serde_json::to_vec(&json!({
                "routes": [{
                    "path": "/",
                    "filePath": "page.tsx",
                    "segments": [],
                    "params": [],
                    "isDynamic": false
                }],
                "layouts": [{
                    "path": "/",
                    "filePath": "layout.tsx",
                    "isRoot": true
                }],
                "loading": if streaming_page {
                    json!([{
                        "path": "/",
                        "filePath": "loading.tsx"
                    }])
                } else {
                    json!([])
                },
                "errors": [],
                "notFound": [],
                "templates": [],
                "generated": "cpu-profile-test"
            }))
            .expect("serialize app routes"),
        )
        .expect("write app routes");

        let page_path = root.join(
            get_dist_path_for_component("src/app/page.tsx").expect("derive page bundle path"),
        );
        fs::create_dir_all(page_path.parent().expect("page bundle parent"))
            .expect("create page bundle directory");
        write_page_fixture(&page_path, streaming_page.then_some(15_000));

        if streaming_page {
            let loading_path = root.join(
                get_dist_path_for_component("src/app/loading.tsx")
                    .expect("derive loading bundle path"),
            );
            fs::create_dir_all(loading_path.parent().expect("loading bundle parent"))
                .expect("create loading bundle directory");
            fs::write(
                loading_path,
                format!(
                    "export default function ProfiledLoading() {{ return React.createElement('main', null, '{PROFILED_LOADING_MARKER}'); }}"
                ),
            )
            .expect("write loading bundle");
        }

        let layout_path = root.join(
            get_dist_path_for_component("src/app/layout.tsx")
                .expect("derive root layout bundle path"),
        );
        fs::write(
            layout_path,
            r"
                export default function ProfiledRootLayout({ children }) {
                    return React.createElement(
                        'html',
                        null,
                        React.createElement('body', null, children),
                    );
                }
            ",
        )
        .expect("write root layout bundle");

        write_error_boundary_fixture(&root, &server_dir);

        Self { root, profile_dir }
    }

    #[cfg(feature = "jemalloc")]
    fn with_busy_render_page() -> Self {
        let project = Self::with_streaming_page(true);
        let page_path = project.root.join(
            get_dist_path_for_component("src/app/page.tsx").expect("derive page bundle path"),
        );
        fs::write(
            page_path,
            format!(
                r"
                    export default async function BusyMetricsAppPage() {{
                        await new Promise(resolve => setTimeout(resolve, 250));
                        console.error('{METRICS_RENDER_STARTED_MARKER}');
                        const until = Date.now() + 5000;
                        while (Date.now() < until) {{}}
                        return React.createElement('main', null, '{PROFILED_PAGE_MARKER}');
                    }}
                "
            ),
        )
        .expect("write busy metrics fixture page");
        project
    }

    fn with_retained_heap_page() -> Self {
        let project = Self::new();
        let page_path = project.root.join(
            get_dist_path_for_component("src/app/page.tsx").expect("derive page bundle path"),
        );
        fs::write(
            page_path,
            r"
                export default function HeapLimitAppPage() {
                    console.error('HEAP_LIMIT_FIXTURE_ALLOCATIONS_STARTED');
                    globalThis.__rari_heap_limit_retained = Array.from(
                        { length: 1_000_000 },
                        (_, index) => ({ value: `${index}:${'x'.repeat(128)}` }),
                    );
                    return React.createElement('main', null, 'HEAP_LIMIT_ROUTE_REACHED');
                }
            ",
        )
        .expect("write retained heap fixture page");
        project
    }
}

fn write_page_fixture(page_path: &Path, page_delay_ms: Option<u64>) {
    let (async_keyword, page_delay) = page_delay_ms.map_or(("", String::new()), |delay_ms| {
        ("async ", format!("await new Promise(resolve => setTimeout(resolve, {delay_ms}));"))
    });
    fs::write(
        page_path,
        format!(
            r"
                export default {async_keyword}function ProfiledAppPage() {{
                    let total = 0;
                    for (let index = 0; index < 30_000_000; index += 1) {{
                        total += Math.sqrt(index);
                    }}
                    {page_delay}
                    return React.createElement('main', null, '{PROFILED_PAGE_MARKER}:' + Math.floor(total));
                }}
            ",
        ),
    )
    .expect("write app page bundle");
}

impl Drop for TestProject {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The route composer wraps every page in the built-in error boundary client
/// reference, so the Flight server needs a manifest entry for it and the SSR
/// pass needs a module to resolve it to.
fn write_error_boundary_fixture(root: &Path, server_dir: &Path) {
    let wrapper_id = "virtual:error-boundary-wrapper.tsx";
    let wrapper_bundle = "ssr/error-boundary-wrapper.js";
    let ssr_dir = root.join("dist/ssr");
    fs::create_dir_all(&ssr_dir).expect("create SSR output directory");
    fs::write(
        ssr_dir.join("error-boundary-wrapper.js"),
        "export function ErrorBoundaryWrapper({ children }) { return children; }\n",
    )
    .expect("write error boundary SSR module");
    fs::write(
        ssr_dir.join("manifest.json"),
        serde_json::to_vec(&json!({
            wrapper_id: {
                "id": wrapper_id,
                "filePath": wrapper_id,
                "bundlePath": wrapper_bundle,
                "exports": ["ErrorBoundaryWrapper"]
            }
        }))
        .expect("serialize SSR manifest"),
    )
    .expect("write SSR manifest");
    let wrapper_ref = format!("{wrapper_id}#ErrorBoundaryWrapper");
    fs::write(
        server_dir.join("client-reference-manifest.json"),
        serde_json::to_vec(&json!({
            wrapper_ref.clone(): {
                "id": wrapper_ref,
                "chunks": format!("/{wrapper_bundle}"),
                "name": "ErrorBoundaryWrapper"
            }
        }))
        .expect("serialize client reference manifest"),
    )
    .expect("write client reference manifest");
}

struct RunningServer {
    child: Child,
    port: u16,
    log_path: PathBuf,
    owns_process_group: bool,
}

impl RunningServer {
    async fn start(project: &TestProject, profile_enabled: bool) -> Self {
        Self::start_with_options(project, profile_enabled, None, false, None).await
    }

    async fn start_with_heap_limit(project: &TestProject, heap_limit_mb: usize) -> Self {
        Self::start_with_options(project, false, None, false, Some(heap_limit_mb)).await
    }

    async fn start_with_heap_limit_via_cli(project: &TestProject, heap_limit_mb: usize) -> Self {
        let heap_limit = heap_limit_mb.to_string();
        let mut server = Self::spawn_with_node_cli(project, OsStr::new(&heap_limit));
        server.wait_until_healthy().await;
        server
    }

    async fn start_with_rotation(
        project: &TestProject,
        profile_enabled: bool,
        rotation_interval_secs: Option<u64>,
    ) -> Self {
        Self::start_with_options(project, profile_enabled, rotation_interval_secs, false, None)
            .await
    }

    async fn start_with_streaming_rotation(
        project: &TestProject,
        profile_enabled: bool,
        rotation_interval_secs: Option<u64>,
    ) -> Self {
        Self::start_with_options(project, profile_enabled, rotation_interval_secs, true, None).await
    }

    async fn start_with_options(
        project: &TestProject,
        profile_enabled: bool,
        rotation_interval_secs: Option<u64>,
        streaming_enabled: bool,
        heap_limit_mb: Option<usize>,
    ) -> Self {
        let heap_limit = heap_limit_mb.map(|limit| limit.to_string());
        let mut server = Self::spawn_with_options(
            project,
            profile_enabled,
            rotation_interval_secs,
            streaming_enabled,
            heap_limit.as_deref().map(OsStr::new),
        );
        server.wait_until_healthy().await;
        server
    }

    fn spawn_with_raw_heap_limit(project: &TestProject, heap_limit: &OsStr) -> Self {
        Self::spawn_with_options(project, false, None, false, Some(heap_limit))
    }

    fn spawn_with_options(
        project: &TestProject,
        profile_enabled: bool,
        rotation_interval_secs: Option<u64>,
        streaming_enabled: bool,
        heap_limit: Option<&OsStr>,
    ) -> Self {
        let port = available_port();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rari"));
        command
            .args(["--mode", "development", "--host", "127.0.0.1", "--port"])
            .arg(port.to_string())
            .env_remove("NODE_ENV")
            .env_remove("PORT")
            .env_remove("RSC_PORT")
            .env_remove("RARI_HOST");
        Self::spawn_command(
            project,
            command,
            port,
            profile_enabled,
            rotation_interval_secs,
            streaming_enabled,
            heap_limit,
        )
    }

    fn spawn_with_node_cli(project: &TestProject, heap_limit: &OsStr) -> Self {
        let port = available_port();
        let port_arg = port.to_string();
        let cli_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/rari/dist/cli.mjs");
        let mut command = Command::new("node");
        command
            .args([cli_path.as_os_str(), OsStr::new("start")])
            .env("NODE_ENV", "development")
            .env("PORT", &port_arg)
            .env("RARI_HOST", "127.0.0.1")
            .stdin(Stdio::null())
            .process_group(0);
        let mut server =
            Self::spawn_command(project, command, port, false, None, false, Some(heap_limit));
        server.owns_process_group = true;
        server
    }

    fn spawn_command(
        project: &TestProject,
        mut command: Command,
        port: u16,
        profile_enabled: bool,
        rotation_interval_secs: Option<u64>,
        streaming_enabled: bool,
        heap_limit: Option<&OsStr>,
    ) -> Self {
        let log_path = project.root.join("rari.log");
        let log_file = File::create(&log_path).expect("create server log");
        let stderr = log_file.try_clone().expect("clone server log handle");
        command
            .current_dir(&project.root)
            .env_remove(CPU_PROFILE_DIR_ENV)
            .env_remove(CPU_PROFILE_ROTATION_INTERVAL_ENV)
            .env_remove("RARI_MODE")
            .env_remove("RARI_PORT")
            .env_remove("RARI_VITE_PORT")
            .env_remove("RARI_LOADING_ENABLED")
            .env_remove("RARI_JS_HEAP_LIMIT_MB")
            .env("RARI_JS_POOL_SIZE", "1")
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(stderr));
        if heap_limit.is_some() {
            // SAFETY: the pre-exec hook only disables core dumps for this test child.
            unsafe {
                command.pre_exec(|| {
                    let no_core = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
                    if libc::setrlimit(libc::RLIMIT_CORE, &raw const no_core) == 0 {
                        Ok(())
                    } else {
                        Err(io::Error::last_os_error())
                    }
                });
            }
        }
        if profile_enabled {
            command.env(CPU_PROFILE_DIR_ENV, &project.profile_dir);
        }
        if let Some(heap_limit) = heap_limit {
            command.env("RARI_JS_HEAP_LIMIT_MB", heap_limit);
        }
        if let Some(interval_secs) = rotation_interval_secs {
            command.env(CPU_PROFILE_ROTATION_INTERVAL_ENV, interval_secs.to_string());
        }
        if streaming_enabled {
            command.env("RARI_LOADING_ENABLED", "1");
        }

        let child = command.spawn().expect("spawn rari server");
        Self { child, port, log_path, owns_process_group: false }
    }

    async fn wait_until_healthy(&mut self) {
        let client = Client::new();
        let url = format!("http://127.0.0.1:{}/_rari/health", self.port);
        let readiness = timeout(Duration::from_secs(30), async {
            loop {
                if let Some(status) = self.child.try_wait().expect("check rari process") {
                    return Err(format!("rari exited with {status}"));
                }
                if client
                    .get(&url)
                    .send()
                    .await
                    .is_ok_and(|response| response.status().is_success())
                {
                    return Ok(());
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await;

        assert!(
            readiness.as_ref().is_ok_and(Result::is_ok),
            "rari server did not become healthy: {readiness:?}\n{}",
            self.logs(),
        );
    }

    async fn get_home_page(&self) -> String {
        let response = Client::new()
            .get(format!("http://127.0.0.1:{}/", self.port))
            .send()
            .await
            .expect("request app page");
        assert!(
            response.status().is_success(),
            "app page returned {}\n{}",
            response.status(),
            self.logs(),
        );
        response.text().await.expect("read app page body")
    }

    #[cfg(feature = "jemalloc")]
    async fn metrics(&self) -> String {
        let response = Client::new()
            .get(format!("http://127.0.0.1:{}/_rari/metrics", self.port))
            .send()
            .await
            .expect("request rari metrics");
        assert!(
            response.status().is_success(),
            "metrics endpoint returned {}\n{}",
            response.status(),
            self.logs(),
        );
        response.text().await.expect("read metrics response")
    }

    async fn send_sigterm_and_wait(&mut self) -> Result<ExitStatus, String> {
        let pid = i32::try_from(self.child.id()).map_err(|error| error.to_string())?;
        kill(Pid::from_raw(pid), Signal::SIGTERM).map_err(|error| error.to_string())?;

        timeout(Duration::from_secs(30), async {
            loop {
                if let Some(status) = self.child.try_wait().map_err(|error| error.to_string())? {
                    return Ok(status);
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .map_err(|_| format!("rari did not stop after SIGTERM\n{}", self.logs()))?
    }

    fn logs(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_else(|error| {
            format!("failed to read server log {}: {error}", self.log_path.display())
        })
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        // Killing only the CLI wrapper would leave its rari server listening.
        if self.owns_process_group
            && let Ok(pid) = i32::try_from(self.child.id())
        {
            let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
        }
        if self.child.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn available_port() -> u16 {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .expect("reserve an available local port")
        .local_addr()
        .expect("read reserved local address")
        .port()
}

fn profile_paths(profile_dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(profile_dir)
        .expect("read CPU profile directory")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "cpuprofile"))
        .collect()
}

fn profile_samples_function(path: &Path, function_name: &str) -> bool {
    let profile: Value = serde_json::from_slice(&fs::read(path).expect("read CPU profile"))
        .expect("parse Chrome DevTools CPU profile");
    let nodes = profile["nodes"].as_array().expect("profile nodes");
    let samples = profile["samples"].as_array().expect("profile samples");
    let function_ids: Vec<_> = nodes
        .iter()
        .filter(|node| node["callFrame"]["functionName"] == function_name)
        .filter_map(|node| node["id"].as_i64())
        .collect();

    !function_ids.is_empty()
        && samples.iter().filter_map(Value::as_i64).any(|sample| function_ids.contains(&sample))
}

#[cfg(feature = "jemalloc")]
fn pool_metric_value(metrics: &str, name: &str) -> Option<f64> {
    let prefix = format!("{name}{{pool=\"0\"}} ");
    metrics.lines().find_map(|line| line.strip_prefix(&prefix)).and_then(|value| value.parse().ok())
}

#[tokio::test]
async fn cpu_profile_on_sigterm_names_a_rendered_app_page() {
    let project = TestProject::new();
    let mut server = RunningServer::start(&project, true).await;
    let body = server.get_home_page().await;
    assert!(
        body.contains(PROFILED_PAGE_MARKER),
        "home page was not rendered: {body}\nserver logs:\n{}",
        server.logs(),
    );
    let status = server.send_sigterm_and_wait().await.expect("stop rari with SIGTERM");
    assert!(status.success(), "rari exited with {status}\n{}", server.logs());
    assert!(
        !server.logs().contains("Failed to write V8 CPU profile"),
        "a successful profile write should not report a failure\n{}",
        server.logs(),
    );

    let profiles = profile_paths(&project.profile_dir);
    assert!(!profiles.is_empty(), "SIGTERM should flush a V8 profile");
    assert!(
        profiles.iter().any(|path| profile_samples_function(path, PAGE_FUNCTION)),
        "a V8 profile should sample {PAGE_FUNCTION}; profiles: {profiles:?}",
    );
}

#[tokio::test]
async fn cpu_profile_is_disabled_when_unset_on_sigterm() {
    let project = TestProject::new();
    let mut server = RunningServer::start(&project, false).await;
    let body = server.get_home_page().await;
    assert!(
        body.contains(PROFILED_PAGE_MARKER),
        "home page was not rendered: {body}\nserver logs:\n{}",
        server.logs(),
    );
    let status = server.send_sigterm_and_wait().await.expect("stop rari with SIGTERM");
    assert!(status.success(), "rari exited with {status}\n{}", server.logs());
    assert!(
        profile_paths(&project.profile_dir).is_empty(),
        "no CPU profile should be written when the setting is unset",
    );
    assert!(
        profile_paths(&project.root).is_empty(),
        "CPU profiling must stay disabled when the setting is unset, including the server working directory",
    );
}

#[tokio::test]
async fn cpu_profile_rotates_while_server_is_running() {
    let project = TestProject::new();
    let mut server = RunningServer::start_with_rotation(&project, true, Some(1)).await;
    let body = server.get_home_page().await;
    assert!(
        body.contains(PROFILED_PAGE_MARKER),
        "home page was not rendered: {body}\nserver logs:\n{}",
        server.logs(),
    );

    let profiles = timeout(Duration::from_secs(5), async {
        loop {
            let profiles = profile_paths(&project.profile_dir);
            if !profiles.is_empty() {
                return profiles;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    assert!(
        profiles.as_ref().is_ok_and(|profiles| !profiles.is_empty()),
        "the opt-in rotation should write a profile before shutdown\n{}",
        server.logs(),
    );
    assert!(
        server.child.try_wait().expect("check rari process").is_none(),
        "profile rotation should leave the server running\n{}",
        server.logs(),
    );

    let status = server.send_sigterm_and_wait().await.expect("stop rari with SIGTERM");
    assert!(status.success(), "rari exited with {status}\n{}", server.logs());
}

#[tokio::test]
async fn cpu_profile_rotates_while_stream_remains_open() {
    let project = TestProject::with_streaming_page(true);
    let mut server = RunningServer::start_with_streaming_rotation(&project, true, Some(1)).await;
    let response = Client::new()
        .get(format!("http://127.0.0.1:{}/", server.port))
        .send()
        .await
        .expect("request streaming app page");
    assert!(
        response.status().is_success(),
        "streaming app page returned {}\n{}",
        response.status(),
        server.logs(),
    );
    let mut body_stream = response.bytes_stream();
    let shell = timeout(Duration::from_secs(4), body_stream.next())
        .await
        .expect("stream should flush its shell")
        .expect("response should contain a shell chunk")
        .expect("read streamed page shell");
    assert!(!shell.is_empty(), "streamed page shell should not be empty");
    for path in profile_paths(&project.profile_dir) {
        fs::remove_file(path).expect("remove profile written before the stream became pending");
    }

    let profiles = timeout(Duration::from_secs(3), async {
        loop {
            let profiles = profile_paths(&project.profile_dir);
            if !profiles.is_empty() {
                return profiles;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    assert!(
        profiles.as_ref().is_ok_and(|profiles| !profiles.is_empty()),
        "the profile should rotate while the delayed page's response stream remains open\n{}",
        server.logs(),
    );
    let next_chunk = timeout(Duration::from_millis(200), body_stream.next()).await;
    assert!(
        !matches!(&next_chunk, Ok(None | Some(Err(_)))),
        "the response stream should stay open without errors when the profile rotates\n{}",
        server.logs(),
    );
    if let Ok(Some(Ok(chunk))) = next_chunk {
        assert!(
            !String::from_utf8_lossy(&chunk).contains(PROFILED_PAGE_MARKER),
            "the delayed page should not resolve before its profile rotation",
        );
    }

    drop(body_stream);
    let status = server.send_sigterm_and_wait().await.expect("stop rari with SIGTERM");
    assert!(status.success(), "rari exited with {status}\n{}", server.logs());
}

#[cfg(feature = "jemalloc")]
#[tokio::test]
async fn v8_heap_limit_is_configured_by_env_and_reported_by_metrics() {
    let project = TestProject::new();
    let mut uncapped = RunningServer::start(&project, false).await;
    let uncapped_metrics = uncapped.metrics().await;
    let default_limit = pool_metric_value(&uncapped_metrics, "rari_v8_heap_limit_bytes")
        .expect("uncapped server should export a pool heap limit");
    let status = uncapped.send_sigterm_and_wait().await.expect("stop uncapped rari server");
    assert!(status.success(), "uncapped rari exited with {status}\n{}", uncapped.logs());

    let mut capped = RunningServer::start_with_heap_limit(&project, 128).await;
    let capped_metrics = capped.metrics().await;
    let reported_limit = pool_metric_value(&capped_metrics, "rari_v8_heap_limit_bytes")
        .expect("capped server should export a pool heap limit");
    let expected_limit = 128.0 * 1024.0 * 1024.0;
    assert!(
        (reported_limit - expected_limit).abs() <= expected_limit / 20.0,
        "rari reported heap limit {reported_limit} instead of approximately {expected_limit}"
    );
    assert!(default_limit > reported_limit, "uncapped V8 default should exceed the cap");

    let status = capped.send_sigterm_and_wait().await.expect("stop capped rari server");
    assert!(status.success(), "capped rari exited with {status}\n{}", capped.logs());
}

#[tokio::test]
async fn rari_start_exits_nonzero_when_a_fixture_route_retains_objects_to_the_heap_limit() {
    let project = TestProject::with_retained_heap_page();
    let mut server = RunningServer::start_with_heap_limit_via_cli(&project, 128).await;
    let route_url = format!("http://127.0.0.1:{}/", server.port);
    let route_request = tokio::spawn(async move { Client::new().get(route_url).send().await });
    let exit_status = timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = server.child.try_wait().expect("check rari start process") {
                return status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        exit_status.is_ok_and(|status| !status.success()),
        "rari start did not exit non-zero within 10 seconds of the fixture request\n{}",
        server.logs(),
    );
    let logs = server.logs();
    assert!(
        logs.contains(HEAP_LIMIT_ALLOCATIONS_MARKER) && logs.contains(HEAP_LIMIT_REACHED_MESSAGE),
        "rari start exited without logging both the allocation marker and heap limit message\n{logs}",
    );
    assert!(
        timeout(Duration::from_secs(1), route_request)
            .await
            .is_ok_and(|result| result.is_ok_and(|response| response.is_err())),
        "the fixture route did not fail when the wrapped rari process exited\n{}",
        server.logs(),
    );
}

#[tokio::test]
async fn invalid_heap_limit_environment_values_refuse_cli_startup() {
    for value in ["0", "-1", "abc"] {
        let project = TestProject::new();
        let mut server = RunningServer::spawn_with_raw_heap_limit(&project, OsStr::new(value));
        let exit_status = timeout(Duration::from_secs(10), async {
            loop {
                if let Some(status) = server.child.try_wait().expect("check rari process") {
                    return status;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            exit_status.is_ok_and(|status| !status.success()),
            "rari did not refuse RARI_JS_HEAP_LIMIT_MB={value:?} within 10 seconds\n{}",
            server.logs(),
        );
        assert!(
            server.logs().contains("RARI_JS_HEAP_LIMIT_MB"),
            "rari did not name the invalid heap limit for value {value:?}\n{}",
            server.logs(),
        );
    }
}

#[tokio::test]
async fn non_utf8_heap_limit_environment_value_refuses_cli_startup() {
    let project = TestProject::new();
    let heap_limit = OsString::from_vec(vec![0xff]);
    let mut server = RunningServer::spawn_with_raw_heap_limit(&project, heap_limit.as_os_str());
    let exit_status = timeout(Duration::from_secs(10), async {
        loop {
            if let Some(status) = server.child.try_wait().expect("check rari process") {
                return status;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        exit_status.is_ok_and(|status| !status.success()),
        "rari did not refuse a non-UTF-8 RARI_JS_HEAP_LIMIT_MB within 10 seconds\n{}",
        server.logs(),
    );
    assert!(
        server.logs().contains("RARI_JS_HEAP_LIMIT_MB"),
        "rari did not name the non-UTF-8 heap limit in its startup error\n{}",
        server.logs(),
    );
}

#[cfg(feature = "jemalloc")]
#[tokio::test]
async fn metrics_endpoint_completes_while_a_render_is_busy() {
    let project = TestProject::with_busy_render_page();
    let mut server = RunningServer::start_with_options(&project, false, None, true, None).await;
    let render_response = Client::new()
        .get(format!("http://127.0.0.1:{}/", server.port))
        .send()
        .await
        .expect("start busy fixture render");
    assert!(
        render_response.status().is_success(),
        "busy render returned {}\n{}",
        render_response.status(),
        server.logs(),
    );
    let mut render_stream = render_response.bytes_stream();
    let shell = timeout(Duration::from_secs(2), render_stream.next())
        .await
        .expect("stream should flush its shell")
        .expect("response should contain a shell chunk")
        .expect("read streamed page shell");
    assert!(!shell.is_empty(), "streamed page shell should not be empty");

    let render_started = timeout(Duration::from_secs(5), async {
        loop {
            if server.logs().contains(METRICS_RENDER_STARTED_MARKER) {
                return true;
            }
            if server.child.try_wait().expect("check rari process").is_some() {
                return false;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        render_started.is_ok_and(|started| started),
        "busy render did not start\n{}",
        server.logs(),
    );

    let metrics = timeout(Duration::from_secs(1), async {
        let response = Client::new()
            .get(format!("http://127.0.0.1:{}/_rari/metrics", server.port))
            .send()
            .await
            .expect("request rari metrics while render is busy");
        assert!(
            response.status().is_success(),
            "metrics endpoint returned {}\n{}",
            response.status(),
            server.logs(),
        );
        response.text().await.expect("read complete metrics response")
    })
    .await
    .expect("metrics scrape should finish within one second");
    for metric in [
        "rari_v8_heap_used_bytes",
        "rari_v8_heap_committed_bytes",
        "rari_v8_heap_limit_bytes",
        "rari_v8_external_memory_bytes",
        "rari_v8_gc_count_total",
        "rari_v8_gc_pause_seconds_total",
    ] {
        assert!(
            metrics.contains(&format!("{metric}{{pool=\"0\"}}")),
            "metrics response omitted the request pool's {metric} series:\n{metrics}",
        );
    }

    let next_chunk = timeout(Duration::from_millis(100), render_stream.next()).await;
    assert!(
        !matches!(&next_chunk, Ok(None | Some(Err(_)))),
        "render finished while metrics were being scraped\n{}",
        server.logs(),
    );
    if let Ok(Some(Ok(chunk))) = next_chunk {
        assert!(
            !String::from_utf8_lossy(&chunk).contains(PROFILED_PAGE_MARKER),
            "busy render should still be running during the metrics scrape",
        );
    }

    drop(render_stream);
    let status = server.send_sigterm_and_wait().await.expect("stop rari with SIGTERM");
    assert!(status.success(), "rari exited with {status}\n{}", server.logs());
}

#[tokio::test]
async fn cpu_profile_write_failure_logs_the_expected_path() {
    let project = TestProject::new();
    let mut server = RunningServer::start(&project, true).await;
    let body = server.get_home_page().await;
    assert!(
        body.contains(PROFILED_PAGE_MARKER),
        "home page was not rendered: {body}\nserver logs:\n{}",
        server.logs(),
    );

    fs::remove_dir(&project.profile_dir).expect("remove profile directory");
    File::create(&project.profile_dir).expect("replace profile directory with a file");
    let status = server.send_sigterm_and_wait().await.expect("stop rari with SIGTERM");
    assert!(status.success(), "rari exited with {status}\n{}", server.logs());
    assert!(
        server.logs().contains(project.profile_dir.to_string_lossy().as_ref()),
        "a failed profile write should log its expected path\n{}",
        server.logs(),
    );
}
