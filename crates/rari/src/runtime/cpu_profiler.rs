use std::{
    cell::Cell,
    collections::HashMap,
    env,
    ffi::OsString,
    fmt::Display,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    process,
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use deno_core::{
    InspectorMsg, InspectorMsgKind, InspectorSessionKind, JsRuntime, JsRuntimeInspector,
    LocalInspectorSession, v8::IsolateHandle,
};
use deno_runtime::{CpuProfilerConfig, cpu_prof_filename};
use parking_lot::Mutex;
use serde::de::IgnoredAny;

const CPU_PROFILE_DIR_ENV: &str = "RARI_CPU_PROFILE_DIR";
const CPU_PROFILE_INTERVAL_ENV: &str = "RARI_CPU_PROFILE_INTERVAL_SECS";
const CPU_PROFILE_INTERVAL_US: u32 = 1_000;
const CPU_PROFILE_RETENTION_COUNT: usize = 10;
const PROFILE_WRITER_QUEUE_CAPACITY: usize = 16;

static CPU_PROFILER_CONFIG: OnceLock<Option<CpuProfileConfig>> = OnceLock::new();
static NEXT_PROFILE_ID: AtomicU64 = AtomicU64::new(0);
static NEXT_PROFILE_GROUP_ID: AtomicUsize = AtomicUsize::new(0);
static NEXT_PROBE_ID: AtomicU64 = AtomicU64::new(0);
static NEXT_PROFILE_TEMP_ID: AtomicU64 = AtomicU64::new(0);
static NEXT_PROFILE_MESSAGE_ID: AtomicI32 = AtomicI32::new(0);
static NEXT_WORKER_PROFILE_ID: AtomicU64 = AtomicU64::new(0);
static ACTIVE_WORKER_PROFILES: OnceLock<Arc<Mutex<WorkerProfileRegistry>>> = OnceLock::new();
static PROFILE_WRITER: OnceLock<Option<Arc<ProfileWriter>>> = OnceLock::new();
static PROFILE_PUBLISH_LOCK: Mutex<()> = Mutex::new(());

struct ProfileWriteRequest {
    path: PathBuf,
    group_prefix: String,
    response: String,
}

enum ProfileWriterMessage {
    Write(ProfileWriteRequest),
    Flush(mpsc::Sender<()>),
}

struct ProfileWriter {
    sender: SyncSender<ProfileWriterMessage>,
}

impl ProfileWriter {
    fn spawn_with_capacity(
        capacity: usize,
        mut write_profile: impl FnMut(ProfileWriteRequest) + Send + 'static,
    ) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(capacity.max(1));
        thread::Builder::new().name("rari-cpu-profile-writer".to_string()).spawn(move || {
            while let Ok(message) = receiver.recv() {
                match message {
                    ProfileWriterMessage::Write(request) => write_profile(request),
                    ProfileWriterMessage::Flush(reply) => {
                        let _ = reply.send(());
                    }
                }
            }
        })?;
        Ok(Self { sender })
    }

    fn try_enqueue(&self, request: ProfileWriteRequest) -> Result<(), (PathBuf, &'static str)> {
        let path = request.path.clone();
        match self.sender.try_send(ProfileWriterMessage::Write(request)) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err((path, "profile writer queue is full")),
            Err(TrySendError::Disconnected(_)) => Err((path, "profile writer is disconnected")),
        }
    }

    fn enqueue_until(
        &self,
        request: ProfileWriteRequest,
        deadline: Instant,
    ) -> Result<(), (PathBuf, &'static str)> {
        let path = request.path.clone();
        let mut message = ProfileWriterMessage::Write(request);
        loop {
            match self.sender.try_send(message) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(returned_message)) => {
                    message = returned_message;
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err((path, "profile writer admission deadline expired"));
                    }
                    thread::sleep(remaining.min(Duration::from_millis(2)));
                }
                Err(TrySendError::Disconnected(_)) => {
                    return Err((path, "profile writer is disconnected"));
                }
            }
        }
    }

    fn flush_until(&self, deadline: Instant) -> bool {
        let (reply_sender, reply_receiver) = mpsc::channel();
        let mut reply_sender = Some(reply_sender);
        loop {
            if Instant::now() >= deadline {
                return false;
            }
            let Some(sender) = reply_sender.take() else {
                return false;
            };
            match self.sender.try_send(ProfileWriterMessage::Flush(sender)) {
                Ok(()) => break,
                Err(TrySendError::Full(ProfileWriterMessage::Flush(sender))) => {
                    reply_sender = Some(sender);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    thread::sleep(remaining.min(Duration::from_millis(2)));
                }
                Err(
                    TrySendError::Full(ProfileWriterMessage::Write(_))
                    | TrySendError::Disconnected(_),
                ) => return false,
            }
        }
        reply_receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())).is_ok()
    }
}

fn profile_writer() -> Option<Arc<ProfileWriter>> {
    PROFILE_WRITER
        .get_or_init(|| {
            ProfileWriter::spawn_with_capacity(PROFILE_WRITER_QUEUE_CAPACITY, |request| {
                if let Err(error) = write_profile_request(&request) {
                    tracing::error!(
                        path = %error.0.display(),
                        error = %error.1,
                        "Failed to write V8 CPU profile"
                    );
                }
            })
            .map(Arc::new)
            .map(Some)
            .unwrap_or_else(|error| {
                tracing::error!(error = %error, "Failed to start V8 CPU profile writer");
                None
            })
        })
        .clone()
}

struct ActiveWorkerProfile {
    isolate_handle: IsolateHandle,
    termination_requested: bool,
    stopping: bool,
}

#[derive(Default)]
pub struct WorkerProfileRegistry {
    admission_deadline: Option<Instant>,
    termination_started: bool,
    profiles: HashMap<u64, ActiveWorkerProfile>,
}

impl WorkerProfileRegistry {
    pub fn set_admission_deadline(&mut self, deadline: Instant) {
        self.admission_deadline = Some(deadline);
    }

    pub fn register(&mut self, id: u64, isolate_handle: IsolateHandle) -> Option<IsolateHandle> {
        let terminate_immediately = self.termination_started;
        self.profiles.insert(
            id,
            ActiveWorkerProfile {
                isolate_handle: isolate_handle.clone(),
                termination_requested: terminate_immediately,
                stopping: false,
            },
        );
        terminate_immediately.then_some(isolate_handle)
    }

    fn request_shutdown(&mut self, deadline: Instant) -> Vec<IsolateHandle> {
        self.set_admission_deadline(deadline);
        self.termination_started = true;
        self.profiles
            .values_mut()
            .filter_map(|profile| {
                if !profile.termination_requested && !profile.stopping {
                    profile.termination_requested = true;
                    Some(profile.isolate_handle.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    fn mark_stopping(&mut self, id: u64) -> Option<Instant> {
        if let Some(profile) = self.profiles.get_mut(&id) {
            profile.stopping = true;
        }
        self.admission_deadline
    }

    fn remove(&mut self, id: u64) {
        self.profiles.remove(&id);
    }
}

pub struct WorkerProfileGuard {
    id: u64,
    profiler: CpuProfile,
    registry: Arc<Mutex<WorkerProfileRegistry>>,
}

pub struct CpuProfile {
    session: LocalInspectorSession,
    stop_message_id: Rc<Cell<Option<i32>>>,
    stop_admission_deadline: Rc<Cell<Option<Instant>>>,
}

fn active_worker_profiles() -> &'static Arc<Mutex<WorkerProfileRegistry>> {
    ACTIVE_WORKER_PROFILES.get_or_init(|| Arc::new(Mutex::new(WorkerProfileRegistry::default())))
}

pub fn worker_profile_started(
    js_runtime: &mut JsRuntime,
    config: &CpuProfileConfig,
) -> WorkerProfileGuard {
    let profiler = start(js_runtime, config);
    worker_profile_started_with_profiler(js_runtime, profiler, Arc::clone(active_worker_profiles()))
}

#[cfg(test)]
fn worker_profile_started_with_writer(
    js_runtime: &mut JsRuntime,
    config: &CpuProfileConfig,
    writer: Option<Arc<ProfileWriter>>,
    registry: Arc<Mutex<WorkerProfileRegistry>>,
) -> WorkerProfileGuard {
    let profiler =
        start_for_group_with_writer(js_runtime, config, "rari-worker-".to_string(), writer);
    worker_profile_started_with_profiler(js_runtime, profiler, registry)
}

fn worker_profile_started_with_profiler(
    js_runtime: &mut JsRuntime,
    profiler: CpuProfile,
    registry: Arc<Mutex<WorkerProfileRegistry>>,
) -> WorkerProfileGuard {
    let isolate_handle = js_runtime.v8_isolate().thread_safe_handle();
    let id = NEXT_WORKER_PROFILE_ID.fetch_add(1, Ordering::Relaxed);
    let late_termination = registry.lock().register(id, isolate_handle);
    if let Some(isolate_handle) = late_termination {
        let _ = isolate_handle.terminate_execution();
    }
    WorkerProfileGuard { id, profiler, registry }
}

impl Drop for WorkerProfileGuard {
    fn drop(&mut self) {
        let shutdown_deadline = self.registry.lock().mark_stopping(self.id);
        if let Some(deadline) = shutdown_deadline {
            stop_for_shutdown(&mut self.profiler, deadline);
        } else {
            stop(&mut self.profiler);
        }
        self.registry.lock().remove(self.id);
    }
}

pub fn terminate_worker_profiles(deadline: Instant) {
    let isolate_handles = active_worker_profiles().lock().request_shutdown(deadline);
    for isolate_handle in isolate_handles {
        let _ = isolate_handle.terminate_execution();
    }
}

pub fn set_worker_profile_admission_deadline(deadline: Instant) {
    active_worker_profiles().lock().set_admission_deadline(deadline);
}

pub fn wait_for_worker_profiles_until(deadline: Instant) -> bool {
    wait_for_profiles_until(active_worker_profiles().as_ref(), deadline)
}

fn wait_for_profiles_until(registry: &Mutex<WorkerProfileRegistry>, deadline: Instant) -> bool {
    wait_for_profiles_until_with(registry, deadline, || {})
}

fn wait_for_profiles_until_with(
    registry: &Mutex<WorkerProfileRegistry>,
    deadline: Instant,
    mut waiting: impl FnMut(),
) -> bool {
    while !registry.lock().profiles.is_empty() {
        waiting();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
    true
}

#[derive(Clone, Debug)]
pub struct CpuProfileConfig {
    dir: PathBuf,
    rotation_interval: Option<Duration>,
}

pub fn config_from_env() -> Option<CpuProfileConfig> {
    CPU_PROFILER_CONFIG
        .get_or_init(|| match env::var_os(CPU_PROFILE_DIR_ENV) {
            Some(value) => validate_profile_dir(PathBuf::from(value)).map(|mut config| {
                config.rotation_interval = rotation_interval_from_env();
                config
            }),
            None => None,
        })
        .clone()
}

#[cfg(test)]
pub fn profile_config_for_test(dir: PathBuf) -> CpuProfileConfig {
    CpuProfileConfig { dir, rotation_interval: None }
}

#[cfg(test)]
pub const fn profile_retention_count_for_test() -> usize {
    CPU_PROFILE_RETENTION_COUNT
}

fn rotation_interval_from_env() -> Option<Duration> {
    let value = env::var_os(CPU_PROFILE_INTERVAL_ENV)?;
    let value = value.to_string_lossy();
    match parse_rotation_interval(&value) {
        Some(interval) => Some(interval),
        None => {
            tracing::error!(
                value = %value,
                "V8 CPU profile rotation disabled: RARI_CPU_PROFILE_INTERVAL_SECS must be a positive integer that fits in the system clock"
            );
            None
        }
    }
}

fn parse_rotation_interval(value: &str) -> Option<Duration> {
    let seconds = value.parse::<u64>().ok()?;
    if seconds == 0 {
        return None;
    }
    let interval = Duration::from_secs(seconds);
    Instant::now().checked_add(interval).map(|_| interval)
}

fn validate_profile_dir(dir: PathBuf) -> Option<CpuProfileConfig> {
    let invalid = |error: &dyn Display| {
        tracing::error!(
            path = %dir.display(),
            error = %error,
            "V8 CPU profiling disabled: RARI_CPU_PROFILE_DIR must name an existing writable directory"
        );
        None
    };

    if dir.as_os_str().is_empty() {
        return invalid(&"the path is empty");
    }

    match fs::metadata(&dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return invalid(&"the path is not a directory"),
        Err(error) => return invalid(&error),
    }

    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let probe = dir.join(format!(
        ".rari-cpu-profile-probe-{}-{timestamp}-{}",
        process::id(),
        NEXT_PROBE_ID.fetch_add(1, Ordering::Relaxed),
    ));
    if let Err(error) = OpenOptions::new().write(true).create_new(true).open(&probe) {
        return invalid(&error);
    }
    if let Err(error) = fs::remove_file(probe) {
        return invalid(&error);
    }

    Some(CpuProfileConfig { dir, rotation_interval: None })
}

impl CpuProfileConfig {
    pub fn rotation_interval(&self) -> Option<Duration> {
        self.rotation_interval
    }
}

pub fn next_profile_group_id() -> usize {
    NEXT_PROFILE_GROUP_ID.fetch_add(1, Ordering::Relaxed)
}

pub fn start(js_runtime: &mut JsRuntime, config: &CpuProfileConfig) -> CpuProfile {
    start_for_group(js_runtime, config, "rari-worker-".to_string())
}

pub fn start_for_runtime(
    js_runtime: &mut JsRuntime,
    config: &CpuProfileConfig,
    profile_group_id: usize,
) -> CpuProfile {
    start_for_group(js_runtime, config, runtime_profile_group_prefix(profile_group_id))
}

fn runtime_profile_group_prefix(profile_group_id: usize) -> String {
    format!("rari-ssr-{profile_group_id}-")
}

fn start_for_group(
    js_runtime: &mut JsRuntime,
    config: &CpuProfileConfig,
    group_prefix: String,
) -> CpuProfile {
    start_for_group_with_writer(js_runtime, config, group_prefix, profile_writer())
}

fn start_for_group_with_writer(
    js_runtime: &mut JsRuntime,
    config: &CpuProfileConfig,
    group_prefix: String,
    callback_writer: Option<Arc<ProfileWriter>>,
) -> CpuProfile {
    let deno_config = deno_config(config);
    let profile_id = NEXT_PROFILE_ID.fetch_add(1, Ordering::Relaxed);
    let suffix = format!("{group_prefix}{profile_id}");
    let filename = cpu_prof_filename(&deno_config, Some(&suffix));
    let path = config.dir.join(&filename);
    let stop_message_id = Rc::new(Cell::new(None));
    let stop_admission_deadline = Rc::new(Cell::new(None));
    let callback_stop_message_id = Rc::clone(&stop_message_id);
    let callback_stop_admission_deadline = Rc::clone(&stop_admission_deadline);
    let callback_path = path;
    let callback_group_prefix = group_prefix;

    js_runtime.maybe_init_inspector();
    let mut session = JsRuntimeInspector::create_local_session(
        js_runtime.inspector(),
        Box::new(move |message: InspectorMsg| {
            let InspectorMsgKind::Message(message_id) = message.kind else {
                return;
            };
            if callback_stop_message_id.get() != Some(message_id) {
                return;
            }

            let request = ProfileWriteRequest {
                path: callback_path.clone(),
                group_prefix: callback_group_prefix.clone(),
                response: message.content,
            };
            let admission_deadline = callback_stop_admission_deadline.get();
            let Some(writer) = callback_writer.as_ref() else {
                tracing::error!(
                    path = %request.path.display(),
                    "V8 CPU profile writer is unavailable"
                );
                return;
            };
            let result = if let Some(deadline) = admission_deadline {
                writer.enqueue_until(request, deadline)
            } else {
                writer.try_enqueue(request)
            };
            if let Err((path, reason)) = result {
                tracing::error!(
                    path = %path.display(),
                    error = reason,
                    "Failed to queue V8 CPU profile write"
                );
            }
        }),
        InspectorSessionKind::NonBlocking { wait_for_disconnect: false },
    );
    session.post_message::<()>(next_profile_message_id(), "Profiler.enable", None);
    session.post_message::<()>(next_profile_message_id(), "Profiler.start", None);
    CpuProfile { session, stop_message_id, stop_admission_deadline }
}

fn next_profile_message_id() -> i32 {
    NEXT_PROFILE_MESSAGE_ID.fetch_add(1, Ordering::Relaxed)
}

fn deno_config(config: &CpuProfileConfig) -> CpuProfilerConfig {
    CpuProfilerConfig {
        dir: config.dir.clone(),
        name: None,
        interval: CPU_PROFILE_INTERVAL_US,
        md: false,
        flamegraph: false,
    }
}

pub fn stop(profile: &mut CpuProfile) {
    stop_with_deadline(profile, None);
}

pub fn stop_for_shutdown(profile: &mut CpuProfile, deadline: Instant) {
    stop_with_deadline(profile, Some(deadline));
}

fn stop_with_deadline(profile: &mut CpuProfile, deadline: Option<Instant>) {
    let message_id = next_profile_message_id();
    profile.stop_admission_deadline.set(deadline);
    profile.stop_message_id.set(Some(message_id));
    profile.session.post_message::<()>(message_id, "Profiler.stop", None);
}

pub fn wait_for_profile_writes_until(deadline: Instant) -> bool {
    PROFILE_WRITER
        .get()
        .is_none_or(|writer| writer.as_ref().is_none_or(|writer| writer.flush_until(deadline)))
}

fn write_profile_request(request: &ProfileWriteRequest) -> Result<(), (PathBuf, io::Error)> {
    let path = request.path.clone();
    let result = (|| {
        let response = serde_json::from_str::<serde_json::Value>(&request.response)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let profile = response.pointer("/result/profile").ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "profile response missing result.profile")
        })?;
        let staged_path = stage_profile_snapshot(&request.path, profile)?;
        publish_profile_snapshot(&staged_path, &request.path, &request.group_prefix)
    })();
    result.map_err(|error| (path, error))
}

fn stage_profile_snapshot(path: &Path, profile: &serde_json::Value) -> io::Result<PathBuf> {
    validate_profile_value(profile)?;
    let serialized = serde_json::to_vec_pretty(profile)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    let mut staged_file = None;
    for _ in 0..100 {
        let staged_path = temporary_profile_path(path)?;
        match OpenOptions::new().write(true).create_new(true).open(&staged_path) {
            Ok(file) => {
                staged_file = Some((staged_path, file));
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let Some((staged_path, mut file)) = staged_file else {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not reserve a unique temporary CPU profile file",
        ));
    };

    let write_result = (|| {
        file.write_all(&serialized)?;
        file.flush()?;
        file.sync_all()
    })();
    drop(file);
    if let Err(error) = write_result {
        let _ = fs::remove_file(&staged_path);
        return Err(error);
    }
    Ok(staged_path)
}

fn temporary_profile_path(path: &Path) -> io::Result<PathBuf> {
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "profile path has no parent directory")
    })?;
    let filename = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "profile path has no filename")
    })?;
    let mut temporary_filename = OsString::from(".");
    temporary_filename.push(filename);
    temporary_filename.push(format!(
        ".tmp-{}-{}",
        process::id(),
        NEXT_PROFILE_TEMP_ID.fetch_add(1, Ordering::Relaxed),
    ));
    Ok(dir.join(temporary_filename))
}

fn validate_profile_value(profile: &serde_json::Value) -> io::Result<()> {
    let nodes = profile.get("nodes").and_then(serde_json::Value::as_array);
    if nodes.is_none_or(Vec::is_empty) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "profile output has no CPU profile nodes",
        ));
    }
    if profile.get("samples").and_then(serde_json::Value::as_array).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "profile output has no CPU profile samples",
        ));
    }
    Ok(())
}

fn publish_profile_snapshot(staged_path: &Path, path: &Path, group_prefix: &str) -> io::Result<()> {
    if let Err(error) = validate_profile_output(staged_path) {
        let _ = fs::remove_file(staged_path);
        return Err(error);
    }
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "profile path has no parent directory")
    })?;

    let _publish_guard = PROFILE_PUBLISH_LOCK.lock();
    if let Err(error) = fs::rename(staged_path, path) {
        let _ = fs::remove_file(staged_path);
        return Err(error);
    }
    if let Err(error) = prune_profiles_for_group(dir, group_prefix) {
        tracing::error!(
            path = %dir.display(),
            error = %error,
            "Failed to retain recent V8 CPU profiles"
        );
    }
    Ok(())
}

fn prune_profiles_for_group(dir: &Path, group_prefix: &str) -> io::Result<()> {
    let mut profiles = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if let Some(key) = profile_retention_key(&path, group_prefix) {
            profiles.push((key, path));
        }
    }

    profiles.sort_by_key(|(key, _)| *key);
    let expired_count = profiles.len().saturating_sub(CPU_PROFILE_RETENTION_COUNT);
    for (_, path) in profiles.into_iter().take(expired_count) {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn profile_retention_key(path: &Path, group_prefix: &str) -> Option<(u128, u32, u64)> {
    if path.extension()?.to_str()? != "cpuprofile" {
        return None;
    }
    let filename = path.file_name()?.to_str()?;
    let stem = filename.strip_suffix(".cpuprofile")?;
    let mut components = stem.strip_prefix("CPU.")?.splitn(3, '.');
    let timestamp = components.next()?.parse().ok()?;
    let pid = components.next()?.parse().ok()?;
    let sequence = components.next()?.strip_prefix(group_prefix)?.parse().ok()?;
    Some((timestamp, pid, sequence))
}

fn validate_profile_output(path: &Path) -> io::Result<()> {
    #[derive(serde::Deserialize)]
    struct ChromeCpuProfile {
        nodes: Vec<IgnoredAny>,
        samples: Vec<IgnoredAny>,
    }

    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "profile output is not a regular file",
        ));
    }

    let profile = serde_json::from_reader::<_, ChromeCpuProfile>(BufReader::new(file))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if profile.nodes.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "profile output has no CPU profile nodes",
        ));
    }
    let _sample_count = profile.samples.len();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        path::PathBuf,
        process,
        sync::{Arc, Barrier, atomic::Ordering, mpsc},
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use deno_core::{JsRuntime, RuntimeOptions};
    use parking_lot::Mutex;
    use tokio::runtime::Builder;

    use super::{
        CPU_PROFILE_RETENTION_COUNT, CpuProfileConfig, NEXT_PROBE_ID, ProfileWriteRequest,
        ProfileWriter, WorkerProfileRegistry, parse_rotation_interval, prune_profiles_for_group,
        publish_profile_snapshot, stage_profile_snapshot, start_for_group_with_writer,
        stop_for_shutdown, validate_profile_output, wait_for_profiles_until_with,
        worker_profile_started_with_writer,
    };
    use crate::runtime::factory::lock_v8_runtime_init;

    fn profile_test_path() -> PathBuf {
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        env::temp_dir().join(format!(
            "rari-profile-validation-{}-{timestamp}-{}",
            process::id(),
            NEXT_PROBE_ID.fetch_add(1, Ordering::Relaxed),
        ))
    }

    #[test]
    fn rotation_interval_rejects_values_that_overflow_instant() {
        assert_eq!(parse_rotation_interval("1"), Some(Duration::from_secs(1)));
        assert_eq!(parse_rotation_interval("0"), None);
        assert_eq!(parse_rotation_interval("not-a-number"), None);
        assert_eq!(parse_rotation_interval(&u64::MAX.to_string()), None);
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Test profile output must be writable")]
    fn profile_output_validation_rejects_non_empty_truncated_json() {
        let path = profile_test_path();
        fs::write(&path, br#"{"nodes":[{"id":1}],"samples":["#)
            .expect("write truncated profile fixture");

        let result = validate_profile_output(&path);
        let _ = fs::remove_file(&path);

        assert!(result.is_err(), "truncated profile JSON must not pass validation");
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Test profile output must be writable")]
    fn profile_output_validation_accepts_complete_profile_json() {
        let path = profile_test_path();
        fs::write(&path, br#"{"nodes":[{"id":1}],"samples":[1]}"#)
            .expect("write complete profile fixture");

        let result = validate_profile_output(&path);
        let _ = fs::remove_file(&path);

        assert!(result.is_ok(), "complete profile JSON should pass validation: {result:?}");
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Test profile fixtures must be writable")]
    fn profile_retention_keeps_new_profiles_after_sequence_resets_on_restart() {
        let dir = profile_test_path();
        fs::create_dir(&dir).expect("create profile fixture directory");
        let group_prefix = "rari-ssr-7-";
        for sequence in 100..109 {
            let path = dir.join(format!("CPU.1000.123.{group_prefix}{sequence}.cpuprofile"));
            fs::write(&path, br#"{"nodes":[{"id":1}],"samples":[1]}"#)
                .expect("write profile from previous server run");
        }
        for sequence in 0..3 {
            let path = dir.join(format!("CPU.2000.456.{group_prefix}{sequence}.cpuprofile"));
            fs::write(&path, br#"{"nodes":[{"id":1}],"samples":[1]}"#)
                .expect("write profile from current server run");
        }
        let other_group_path = dir.join("CPU.1.2.rari-ssr-70-0.cpuprofile");
        fs::write(&other_group_path, br#"{"nodes":[{"id":1}],"samples":[1]}"#)
            .expect("write adjacent group fixture");

        prune_profiles_for_group(&dir, group_prefix).expect("prune old profiles in test group");

        let mut retained_profiles: Vec<_> = fs::read_dir(&dir)
            .expect("read retained profile fixtures")
            .map(|entry| entry.expect("read profile entry").path())
            .filter(|path| {
                path.file_name().is_some_and(|name| name.to_string_lossy().contains(group_prefix))
            })
            .collect();
        retained_profiles.sort();
        assert_eq!(retained_profiles.len(), CPU_PROFILE_RETENTION_COUNT);
        for sequence in 0..3 {
            let expected = dir.join(format!("CPU.2000.456.{group_prefix}{sequence}.cpuprofile"));
            assert!(retained_profiles.contains(&expected), "missing recent profile {expected:?}");
        }
        for sequence in 102..109 {
            let expected = dir.join(format!("CPU.1000.123.{group_prefix}{sequence}.cpuprofile"));
            assert!(retained_profiles.contains(&expected), "missing retained profile {expected:?}");
        }
        assert!(other_group_path.is_file(), "retention must preserve other isolate groups");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Test profile fixtures must be writable")]
    fn staged_profile_is_hidden_until_validated_publication() {
        let dir = profile_test_path();
        fs::create_dir(&dir).expect("create profile fixture directory");
        let group_prefix = "rari-worker-";
        let path = dir.join(format!("CPU.1000.123.{group_prefix}1.cpuprofile"));
        let profile = serde_json::json!({"nodes": [{"id": 1}], "samples": [1]});

        let staged_path = stage_profile_snapshot(&path, &profile).expect("stage profile snapshot");
        assert!(!path.exists(), "unvalidated snapshots must not use the published filename");
        assert_ne!(staged_path.extension().and_then(|value| value.to_str()), Some("cpuprofile"));
        prune_profiles_for_group(&dir, group_prefix).expect("prune published profiles only");
        assert!(staged_path.exists(), "retention must ignore an unpublished temporary file");

        publish_profile_snapshot(&staged_path, &path, group_prefix)
            .expect("publish validated profile snapshot");
        assert!(validate_profile_output(&path).is_ok(), "published profile must be complete");
        assert!(!staged_path.exists(), "publication must move the temporary file");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Concurrent profile fixtures must be writable")]
    fn concurrent_profile_publication_keeps_only_valid_profiles_within_retention() {
        let dir = profile_test_path();
        fs::create_dir(&dir).expect("create profile fixture directory");
        let group_prefix = "rari-worker-";
        let profile = serde_json::json!({"nodes": [{"id": 1}], "samples": [1]});
        let start = Arc::new(Barrier::new(CPU_PROFILE_RETENTION_COUNT + 3));
        let mut writers = Vec::new();

        for sequence in 0..(CPU_PROFILE_RETENTION_COUNT + 2) {
            let dir = dir.clone();
            let start = Arc::clone(&start);
            let profile = profile.clone();
            writers.push(thread::spawn(move || {
                let path = dir.join(format!(
                    "CPU.{}.123.{group_prefix}{sequence}.cpuprofile",
                    1000 + sequence,
                ));
                start.wait();
                let staged_path = stage_profile_snapshot(&path, &profile).expect("stage profile");
                publish_profile_snapshot(&staged_path, &path, group_prefix)
                    .expect("publish profile atomically");
            }));
        }

        start.wait();
        for writer in writers {
            writer.join().expect("profile publisher thread should finish");
        }

        let retained_profiles: Vec<_> = fs::read_dir(&dir)
            .expect("read retained profiles")
            .map(|entry| entry.expect("read profile entry").path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "cpuprofile"))
            .collect();
        assert_eq!(retained_profiles.len(), CPU_PROFILE_RETENTION_COUNT);
        assert!(retained_profiles.iter().all(|path| validate_profile_output(path).is_ok()));
        assert!(fs::read_dir(&dir).expect("read profile directory").all(|entry| {
            entry
                .expect("read profile entry")
                .path()
                .extension()
                .is_some_and(|ext| ext == "cpuprofile")
        }));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Test writer coordination uses infallible channels")]
    fn profile_writer_queue_is_bounded_and_flush_respects_deadline() {
        let (started_sender, started_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let (written_sender, written_receiver) = mpsc::channel();
        let writer = ProfileWriter::spawn_with_capacity(1, move |request| {
            if request.path.file_name().is_some_and(|name| name == "profile-1.cpuprofile") {
                started_sender.send(()).expect("notify test writer started");
                release_receiver.recv().expect("release test writer");
            }
            written_sender.send(request.path).expect("report completed test write");
        })
        .expect("spawn profile writer");

        assert!(writer.try_enqueue(test_profile_write_request(1)).is_ok());
        started_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("background writer should start processing");
        assert!(writer.try_enqueue(test_profile_write_request(2)).is_ok());

        let enqueue_started = Instant::now();
        assert!(writer.try_enqueue(test_profile_write_request(3)).is_err());
        assert!(
            enqueue_started.elapsed() < Duration::from_millis(100),
            "a full profile queue must reject without blocking the isolate thread"
        );
        let flush_started = Instant::now();
        assert!(!writer.flush_until(Instant::now() + Duration::from_millis(20)));
        assert!(flush_started.elapsed() < Duration::from_millis(250));

        let deadline_started = Instant::now();
        assert!(
            writer
                .enqueue_until(
                    test_profile_write_request(3),
                    Instant::now() + Duration::from_millis(20)
                )
                .is_err()
        );
        assert!(deadline_started.elapsed() < Duration::from_millis(250));

        let delayed_release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            release_sender.send(()).expect("release first profile write");
        });
        assert!(
            writer
                .enqueue_until(
                    test_profile_write_request(4),
                    Instant::now() + Duration::from_secs(1)
                )
                .is_ok()
        );
        delayed_release.join().expect("release thread should finish");
        assert!(writer.flush_until(Instant::now() + Duration::from_secs(1)));

        let mut written: Vec<_> = written_receiver.try_iter().collect();
        written.sort();
        assert_eq!(
            written,
            vec![
                PathBuf::from("profile-1.cpuprofile"),
                PathBuf::from("profile-2.cpuprofile"),
                PathBuf::from("profile-4.cpuprofile"),
            ],
            "deadline-bounded admission should preserve the final request when space opens"
        );
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Test writer notification must be delivered")]
    fn profile_writer_admits_once_when_deadline_is_expired_and_queue_is_free() {
        let (written_sender, written_receiver) = mpsc::channel();
        let writer = ProfileWriter::spawn_with_capacity(1, move |request| {
            written_sender.send(request.path).expect("report completed test write");
        })
        .expect("spawn profile writer");
        let request = test_profile_write_request(99);
        let path = request.path.clone();
        let expired_deadline = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("the monotonic clock should have been running for one second");

        assert!(writer.enqueue_until(request, expired_deadline).is_ok());
        assert_eq!(
            written_receiver.recv_timeout(Duration::from_secs(1)),
            Ok(path),
            "an expired deadline should still admit a profile when the queue has capacity"
        );
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Shutdown profile fixtures and coordination must work")]
    fn shutdown_capture_waits_for_saturated_profile_writer_queue() {
        let (started_sender, started_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let (written_sender, written_receiver) = mpsc::channel();
        let writer = Arc::new(
            ProfileWriter::spawn_with_capacity(1, move |request| {
                if request.path.file_name().is_some_and(|name| name == "profile-1.cpuprofile") {
                    started_sender.send(()).expect("notify test writer started");
                    release_receiver.recv().expect("release test writer");
                }
                written_sender.send(request).expect("report completed test write");
            })
            .expect("spawn profile writer"),
        );
        assert!(writer.try_enqueue(test_profile_write_request(1)).is_ok());
        started_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("background writer should start processing");
        assert!(writer.try_enqueue(test_profile_write_request(2)).is_ok());

        let tokio_runtime =
            Builder::new_current_thread().enable_all().build().expect("create test Tokio runtime");
        let _tokio_guard = tokio_runtime.enter();
        let _init_guard = lock_v8_runtime_init();
        let mut js_runtime = JsRuntime::new(RuntimeOptions::default());
        let group_prefix = "rari-ssr-shutdown-test-";
        let config = CpuProfileConfig { dir: profile_test_path(), rotation_interval: None };
        let mut profile = start_for_group_with_writer(
            &mut js_runtime,
            &config,
            group_prefix.to_string(),
            Some(Arc::clone(&writer)),
        );
        js_runtime
            .execute_script(
                "saturated_shutdown_profile.js",
                "function ProfiledShutdownApp(){const stopAt=Date.now()+100;while(Date.now()<stopAt){}return 1;} ProfiledShutdownApp();",
            )
            .expect("render an app function while profiling");

        let delayed_release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            release_sender.send(()).expect("release first profile write");
        });
        let shutdown_deadline = Instant::now() + Duration::from_secs(1);
        let stop_started = Instant::now();
        stop_for_shutdown(&mut profile, shutdown_deadline);
        assert!(
            stop_started.elapsed() >= Duration::from_millis(20),
            "final profile admission should wait for saturated queue capacity"
        );
        delayed_release.join().expect("release thread should finish");
        assert!(writer.flush_until(shutdown_deadline));

        let final_profile = written_receiver
            .try_iter()
            .find(|request| request.group_prefix == group_prefix)
            .expect("the final SSR capture should be admitted after queue capacity opens");
        let response: serde_json::Value =
            serde_json::from_str(&final_profile.response).expect("parse final profile response");
        let profile = response
            .pointer("/result/profile")
            .expect("final profile response should contain a profile");
        assert!(
            profile["nodes"].as_array().is_some_and(|nodes| {
                nodes.iter().any(|node| {
                    node.pointer("/callFrame/functionName").and_then(serde_json::Value::as_str)
                        == Some("ProfiledShutdownApp")
                })
            }),
            "the admitted shutdown profile should include the rendered app function"
        );
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Worker shutdown profile fixtures must be writable")]
    fn worker_shutdown_capture_waits_for_saturated_profile_writer_queue() {
        let (started_sender, started_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel();
        let (written_sender, written_receiver) = mpsc::channel();
        let writer = Arc::new(
            ProfileWriter::spawn_with_capacity(1, move |request| {
                if request.path.file_name().is_some_and(|name| name == "profile-1.cpuprofile") {
                    started_sender.send(()).expect("notify test writer started");
                    release_receiver.recv().expect("release test writer");
                }
                written_sender.send(request).expect("report completed test write");
            })
            .expect("spawn profile writer"),
        );
        assert!(writer.try_enqueue(test_profile_write_request(1)).is_ok());
        started_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("background writer should start processing");
        assert!(writer.try_enqueue(test_profile_write_request(2)).is_ok());

        let tokio_runtime =
            Builder::new_current_thread().enable_all().build().expect("create test Tokio runtime");
        let _tokio_guard = tokio_runtime.enter();
        let _init_guard = lock_v8_runtime_init();
        let mut js_runtime = JsRuntime::new(RuntimeOptions::default());
        let config = CpuProfileConfig { dir: profile_test_path(), rotation_interval: None };
        let registry = Arc::new(Mutex::new(WorkerProfileRegistry::default()));
        let guard = worker_profile_started_with_writer(
            &mut js_runtime,
            &config,
            Some(Arc::clone(&writer)),
            Arc::clone(&registry),
        );
        js_runtime
            .execute_script(
                "saturated_worker_shutdown_profile.js",
                "function ProfiledWorkerFunction(){const stopAt=Date.now()+100;while(Date.now()<stopAt){}return 1;} ProfiledWorkerFunction();",
            )
            .expect("run a worker function while profiling");

        let shutdown_deadline = Instant::now() + Duration::from_secs(1);
        registry.lock().set_admission_deadline(shutdown_deadline);

        let delayed_release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            release_sender.send(()).expect("release first profile write");
        });
        drop(guard);
        delayed_release.join().expect("release thread should finish");
        assert!(writer.flush_until(shutdown_deadline));

        let worker_profile = written_receiver
            .try_iter()
            .find(|request| !request.response.is_empty())
            .expect("the worker shutdown profile should be admitted after queue capacity opens");
        let response: serde_json::Value =
            serde_json::from_str(&worker_profile.response).expect("parse worker profile response");
        let profile = response
            .pointer("/result/profile")
            .expect("worker profile response should contain a profile");
        assert!(
            profile["nodes"].as_array().is_some_and(|nodes| {
                nodes.iter().any(|node| {
                    node.pointer("/callFrame/functionName").and_then(serde_json::Value::as_str)
                        == Some("ProfiledWorkerFunction")
                })
            }),
            "the admitted worker profile should include its JavaScript function"
        );
    }

    fn test_profile_write_request(sequence: usize) -> ProfileWriteRequest {
        ProfileWriteRequest {
            path: PathBuf::from(format!("profile-{sequence}.cpuprofile")),
            group_prefix: "rari-worker-".to_string(),
            response: String::new(),
        }
    }

    #[test]
    #[expect(clippy::expect_used, reason = "Test coordination channels are infallible here")]
    fn nested_worker_registered_during_final_wait_inherits_shutdown() {
        let registry = Arc::new(Mutex::new(WorkerProfileRegistry::default()));
        let mut parent_runtime = {
            let _init_guard = lock_v8_runtime_init();
            JsRuntime::new(RuntimeOptions::default())
        };
        registry.lock().register(0, parent_runtime.v8_isolate().thread_safe_handle());

        let nested_registry = Arc::clone(&registry);
        let (nested_runtime_ready_sender, nested_runtime_ready_receiver) = mpsc::channel();
        let (register_during_wait_sender, register_during_wait_receiver) = mpsc::channel();
        let (nested_registered_sender, nested_registered_receiver) = mpsc::channel();
        let nested_worker = thread::spawn(move || {
            let mut nested_runtime = {
                let _init_guard = lock_v8_runtime_init();
                JsRuntime::new(RuntimeOptions::default())
            };
            nested_runtime_ready_sender.send(()).expect("notify that the nested runtime is ready");
            register_during_wait_receiver
                .recv()
                .expect("wait until the final profile wait has started");

            let late_termination = nested_registry
                .lock()
                .register(1, nested_runtime.v8_isolate().thread_safe_handle());
            let was_interrupted = late_termination.is_some_and(|handle| {
                let _ = handle.terminate_execution();
                true
            });
            nested_registered_sender
                .send(was_interrupted)
                .expect("notify that the nested worker registered during shutdown");
            let script_was_interrupted = was_interrupted
                && nested_runtime
                    .execute_script("nested_worker.js", "while (true) { Math.sqrt(42); }")
                    .is_err();
            nested_registry.lock().remove(1);
            script_was_interrupted
        });
        nested_runtime_ready_receiver
            .recv()
            .expect("nested runtime should be ready before shutdown starts");

        let hang_guard = Duration::from_secs(30);
        let deadline = super::Instant::now() + hang_guard;
        let parent_handles = registry.lock().request_shutdown(deadline);
        assert_eq!(registry.lock().admission_deadline, Some(deadline));
        for handle in parent_handles {
            let _ = handle.terminate_execution();
        }

        let waiter_registry = Arc::clone(&registry);
        let (wait_started_sender, wait_started_receiver) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let mut wait_started_sender = Some(wait_started_sender);
            wait_for_profiles_until_with(&waiter_registry, deadline, || {
                if let Some(sender) = wait_started_sender.take() {
                    sender.send(()).expect("notify that final wait started");
                }
            })
        });
        wait_started_receiver
            .recv_timeout(hang_guard)
            .expect("profile wait should start while the parent profile is still active");
        register_during_wait_sender
            .send(())
            .expect("allow the nested worker to register during the final wait");
        let late_registration_interrupted = nested_registered_receiver
            .recv_timeout(hang_guard)
            .expect("late nested worker should register during the final wait");

        registry.lock().remove(0);
        assert!(waiter.join().expect("join profile waiter"));
        let nested_script_interrupted = nested_worker.join().expect("join nested worker");
        assert!(late_registration_interrupted);
        assert!(nested_script_interrupted);
        drop(parent_runtime);
    }
}
