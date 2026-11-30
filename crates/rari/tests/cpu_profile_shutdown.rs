#![cfg(unix)]
#![expect(clippy::expect_used)]

use std::{
    env,
    fs::{self, File},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::{self, Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use futures_util::StreamExt;
use nix::{
    sys::signal::{Signal, kill},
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
}

impl RunningServer {
    async fn start(project: &TestProject, profile_enabled: bool) -> Self {
        Self::start_with_rotation(project, profile_enabled, None).await
    }

    async fn start_with_rotation(
        project: &TestProject,
        profile_enabled: bool,
        rotation_interval_secs: Option<u64>,
    ) -> Self {
        Self::start_with_options(project, profile_enabled, rotation_interval_secs, false).await
    }

    async fn start_with_streaming_rotation(
        project: &TestProject,
        profile_enabled: bool,
        rotation_interval_secs: Option<u64>,
    ) -> Self {
        Self::start_with_options(project, profile_enabled, rotation_interval_secs, true).await
    }

    async fn start_with_options(
        project: &TestProject,
        profile_enabled: bool,
        rotation_interval_secs: Option<u64>,
        streaming_enabled: bool,
    ) -> Self {
        let port = available_port();
        let log_path = project.root.join("rari.log");
        let log_file = File::create(&log_path).expect("create server log");
        let stderr = log_file.try_clone().expect("clone server log handle");
        let port_arg = port.to_string();
        let mut command = Command::new(env!("CARGO_BIN_EXE_rari"));
        command
            .args(["--mode", "development", "--host", "127.0.0.1", "--port"])
            .arg(port_arg)
            .current_dir(&project.root)
            .env_remove(CPU_PROFILE_DIR_ENV)
            .env_remove(CPU_PROFILE_ROTATION_INTERVAL_ENV)
            .env_remove("RARI_MODE")
            .env_remove("RARI_PORT")
            .env_remove("RARI_HOST")
            .env_remove("RARI_VITE_PORT")
            .env_remove("RARI_LOADING_ENABLED")
            .env("RARI_JS_POOL_SIZE", "1")
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(stderr));
        if profile_enabled {
            command.env(CPU_PROFILE_DIR_ENV, &project.profile_dir);
        }
        if let Some(interval_secs) = rotation_interval_secs {
            command.env(CPU_PROFILE_ROTATION_INTERVAL_ENV, interval_secs.to_string());
        }
        if streaming_enabled {
            command.env("RARI_LOADING_ENABLED", "1");
        }

        let child = command.spawn().expect("spawn rari server");
        let mut server = Self { child, port, log_path };
        server.wait_until_healthy().await;
        server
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
