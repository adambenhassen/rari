use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Instant,
};

use axum::http::{HeaderMap, HeaderValue, header::CACHE_CONTROL};
use dashmap::DashMap;
use futures::stream::{self, StreamExt};
use rari_error::RariError;
use rustc_hash::FxHashMap;
use tokio::sync::{Mutex, OnceCell};

use crate::{
    rendering::layout::{
        ChunkedContentType, LayoutRenderContext, LayoutRenderer, PageData, drain_chunked_stream,
        types::RenderResult,
    },
    runtime::JsExecutionRuntime,
    server::{
        ServerState,
        cache::response,
        compression::{CompressionProfile, compress_all_encodings},
        middleware::request_context::RequestContext,
        routing::{
            AppRouteMatch, AppRouter,
            app::{
                cache::insert_response_cache_vary_header, collect_page_metadata,
                wrap_html_with_metadata,
            },
            types::ParamValue,
        },
    },
};

const WARMUP_CONCURRENCY: usize = 10;
const ROUTE_ACTIVE: u64 = 1;
const ROUTE_PUBLISHING: u64 = 2;

#[derive(Default)]
pub(crate) struct WarmupGenerations {
    active: AtomicBool,
    routes: DashMap<String, Arc<AtomicU64>>,
    invalidation_generation: AtomicU64,
    invalidations_in_flight: AtomicUsize,
    publication_lock: Mutex<()>,
    runtime_for_metrics: parking_lot::RwLock<Option<Arc<JsExecutionRuntime>>>,
}

pub(crate) struct WarmupInvalidation<'a>(&'a WarmupGenerations);

impl Drop for WarmupInvalidation<'_> {
    fn drop(&mut self) {
        self.0.invalidation_generation.fetch_add(1, Ordering::AcqRel);
        self.0.invalidations_in_flight.fetch_sub(1, Ordering::Release);
    }
}

impl WarmupGenerations {
    pub(crate) fn new(paths: Vec<String>) -> Self {
        let routes: DashMap<_, _> =
            paths.into_iter().map(|path| (path, Arc::new(AtomicU64::new(0)))).collect();
        Self {
            active: AtomicBool::new(!routes.is_empty()),
            routes,
            invalidation_generation: AtomicU64::new(0),
            invalidations_in_flight: AtomicUsize::new(0),
            publication_lock: Mutex::new(()),
            runtime_for_metrics: parking_lot::RwLock::new(None),
        }
    }

    pub(crate) fn set_runtime_for_metrics(&self, runtime: Arc<JsExecutionRuntime>) {
        *self.runtime_for_metrics.write() = Some(runtime);
    }

    pub(crate) fn runtime_for_metrics(&self) -> Option<Arc<JsExecutionRuntime>> {
        self.runtime_for_metrics.read().clone()
    }

    fn route(&self, path: &str) -> Option<Arc<AtomicU64>> {
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        self.routes.get(path).map(|entry| Arc::clone(entry.value()))
    }

    /// Returns true when a request must bypass cache reads and writes while a
    /// warmup publication is in progress for this route.
    pub(crate) fn record_activity(&self, path: &str) -> bool {
        self.route(path).is_some_and(|generation| {
            generation.fetch_or(ROUTE_ACTIVE, Ordering::AcqRel) & ROUTE_PUBLISHING != 0
        })
    }

    pub(crate) async fn begin_invalidation(&self, path: &str) -> Option<WarmupInvalidation<'_>> {
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        self.invalidations_in_flight.fetch_add(1, Ordering::AcqRel);
        self.invalidation_generation.fetch_add(1, Ordering::AcqRel);
        let invalidation = WarmupInvalidation(self);

        // If a warmup publication already started, let it finish before the
        // invalidation removes its entries.
        drop(self.publication_lock.lock().await);
        self.record_activity(path);
        Some(invalidation)
    }

    pub(crate) fn finish(&self) {
        self.active.store(false, Ordering::Release);
        self.routes.clear();
        self.runtime_for_metrics.write().take();
    }
}

struct WarmupHtmlCacheEntry {
    path: String,
    key: String,
    prebuilt: Arc<response::PrebuiltResponse>,
    response: response::CachedResponse,
    max_entries: usize,
}

struct WarmupResponseCacheEntry {
    key: String,
    response: response::CachedResponse,
}

struct WarmupCacheEntries {
    html: WarmupHtmlCacheEntry,
    rsc: Option<WarmupResponseCacheEntry>,
}

fn is_warmup_interrupted(error: &RariError) -> bool {
    error.get_property("cancelled") == Some("true")
}

fn wrap_warmup_render_error(error: &RariError) -> RariError {
    let cancelled = error.get_property("cancelled") == Some("true");
    let mut wrapped = RariError::internal(format!("Render failed: {error}"));
    if cancelled {
        wrapped.set_property("cancelled", "true");
    }
    wrapped
}

/// Serialize warmup renders to prevent V8 global state corruption.
/// The RSC+Fizz pipeline shares V8 globals between the mutex-protected
/// RSC render and the non-mutex Fizz render. Without serialization,
/// concurrent warmup tasks interleave and produce wrong HTML.
///
/// The guard must cover both the HTML/Fizz render and the follow-up RSC
/// render in [`warm_route`], not only the first call.
static WARMUP_RENDER_LOCK: OnceCell<Arc<Mutex<()>>> = OnceCell::const_new();

async fn warmup_render_lock() -> Arc<Mutex<()>> {
    Arc::clone(WARMUP_RENDER_LOCK.get_or_init(|| async { Arc::new(Mutex::new(())) }).await)
}

pub async fn warm_cache(state: &ServerState) {
    let Some(app_router) = &state.app_router else {
        tracing::info!("[rari] Cache warmup: No app router available, skipping");
        return;
    };

    let paths = app_router.warmup_paths();

    if paths.is_empty() {
        tracing::info!("[rari] Cache warmup: No routes to warm");
        return;
    }

    tracing::info!("[rari] Cache warmup: Pre-rendering {} routes...", paths.len());
    let start = Instant::now();

    let success_count = Arc::new(AtomicUsize::new(0));
    let error_count = Arc::new(AtomicUsize::new(0));

    stream::iter(paths.iter())
        .for_each_concurrent(WARMUP_CONCURRENCY, |path| {
            let success_count = Arc::clone(&success_count);
            let error_count = Arc::clone(&error_count);
            async move {
                match warm_route(state, app_router, path).await {
                    Ok(()) => {
                        success_count.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) if is_warmup_interrupted(&e) => {
                        tracing::debug!(
                            "[rari] Cache warmup: interrupted while warming '{}': {}",
                            path,
                            e
                        );
                    }
                    Err(e) => {
                        tracing::error!("[rari] Cache warmup: Failed to warm '{}': {}", path, e);
                        error_count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        })
        .await;

    let elapsed = start.elapsed();
    tracing::info!(
        "[rari] Cache warmup: Completed in {:.1}ms ({} succeeded, {} failed)",
        elapsed.as_secs_f64() * 1000.0,
        success_count.load(Ordering::Relaxed),
        error_count.load(Ordering::Relaxed),
    );
}

fn warmup_cache_control_header(path: &str, cache_control: &str) -> Option<HeaderValue> {
    match HeaderValue::from_str(cache_control) {
        Ok(value) => Some(value),
        Err(error) => {
            tracing::warn!(
                route = path,
                %error,
                "Skipping cache warmup because Cache-Control is invalid"
            );
            None
        }
    }
}

#[expect(clippy::too_many_lines)]
async fn warm_route(
    state: &ServerState,
    app_router: &Arc<AppRouter>,
    path: &str,
) -> Result<(), RariError> {
    let Some(generation) = state.warmup_generations.route(path) else {
        return Ok(());
    };
    if state.warmup_generations.invalidations_in_flight.load(Ordering::Acquire) != 0 {
        return Ok(());
    }
    let initial_invalidations =
        state.warmup_generations.invalidation_generation.load(Ordering::Acquire);
    if state.warmup_generations.invalidations_in_flight.load(Ordering::Acquire) != 0 {
        return Ok(());
    }
    if generation.load(Ordering::Acquire) != 0 {
        return Ok(());
    }

    let route_match = app_router.match_route(path)?;

    if route_match.loading.is_some() {
        return Ok(());
    }

    let mut context = create_warmup_context(&route_match);

    let layout_renderer = LayoutRenderer::with_shared_cache(
        Arc::clone(&state.renderer),
        Arc::clone(&state.layout_html_cache),
    );

    let request_context =
        Arc::new(RequestContext::new(route_match.route.path.clone()).without_layout_html_cache());

    let _render_guard = warmup_render_lock().await.lock_owned().await;

    let mut has_page_data = true;
    if route_match.not_found.is_none() {
        match layout_renderer
            .get_page_data(&route_match, &context, Arc::clone(&request_context))
            .await
        {
            Ok(page_data) => match page_data {
                PageData::Missing => has_page_data = false,
                PageData::Failed(error) => {
                    request_context.disable_cache_writes();
                    tracing::error!(
                        "getData failed for route '{}': {}; skipping warmup cache writes",
                        route_match.route.path,
                        error,
                    );
                }
                PageData::NotFound => {
                    return Ok(());
                }
                PageData::Found(props) => context.page_data_props = props,
            },
            Err(error) => {
                request_context.disable_cache_writes();
                tracing::error!(
                    "Failed to get page data for route '{}': {}",
                    route_match.route.path,
                    error
                );
            }
        }
    }

    context.metadata =
        collect_page_metadata(state, &route_match, &context, Some(Arc::clone(&request_context)))
            .await;
    let request_data_check =
        response::request_data_check(&request_context, context.metadata.as_ref());

    if request_context.response_unavailable_after().is_some() {
        tracing::debug!("Skipping cache warmup for {path}: response marked unavailable");
        return Ok(());
    }

    // `path` can differ from the page rendered for it, and storage follows the page.
    let cache_control = state.config.get_cache_control_for_route(&context.pathname);

    let render_result = layout_renderer
        .render_route_with_streaming(
            &route_match,
            &context,
            cache_control,
            Some(Arc::clone(&request_context)),
            false,
            None,
        )
        .await
        .map_err(|error| wrap_warmup_render_error(&error))?;

    let html = match render_result {
        RenderResult::Static(html) => html,
        RenderResult::Chunked {
            content_type: ChunkedContentType::Html,
            shell,
            closing,
            mut chunks,
        } => match drain_chunked_stream(shell, closing, &mut chunks).await {
            Ok(html) => html,
            Err(error) => {
                tracing::warn!("Skipping cache warmup for {path}: chunked stream failed: {error}");
                return Ok(());
            }
        },
        _ => return Ok(()),
    };

    let html_cache_key = response::ResponseCache::generate_cache_key(path, None);
    let cache_policy = response::RouteCachePolicy::from_cache_control(cache_control, path);
    let response_cache_enabled = cache_policy.enabled
        && state.response_cache.config.enabled
        && state.config.server.origin.is_some();
    let cache_control_header = if response_cache_enabled {
        let Some(value) = warmup_cache_control_header(path, cache_control) else {
            return Ok(());
        };
        Some(value)
    } else {
        None
    };

    let html = wrap_html_with_metadata(html, state);
    let etag = response::ResponseCache::generate_etag(html.as_bytes());

    let html_cache_entry = if let Some(cache_control_header) = cache_control_header {
        let merged_tags = super::merge_page_cache_tags(state, cache_policy.tags.clone()).await;
        let body_bytes = bytes::Bytes::from(html);

        let mut cache_headers = HeaderMap::new();
        cache_headers.insert(CACHE_CONTROL, cache_control_header);
        insert_response_cache_vary_header(&mut cache_headers, None, true);

        let (compressed_gzip, compressed_zstd, compressed_br) =
            compress_all_encodings(body_bytes.clone(), CompressionProfile::Precompressed).await;

        let prebuilt = Arc::new(response::PrebuiltResponse {
            identity: body_bytes.clone(),
            gzip: compressed_gzip.clone(),
            br: compressed_br.clone(),
            zstd: compressed_zstd.clone(),
            etag: etag.clone(),
            content_type: "text/html; charset=utf-8".to_string(),
            cache_control: cache_control.to_string(),
            is_not_found: false,
            has_page_data,
            has_dynamic_metadata: request_context.has_dynamic_metadata(),
            request_data_check: request_data_check.clone(),
            tags: merged_tags.clone(),
            cached_at: Instant::now(),
            route: None,
        });

        Some(WarmupHtmlCacheEntry {
            path: path.to_string(),
            key: html_cache_key,
            prebuilt,
            response: response::CachedResponse {
                body: body_bytes,
                headers: cache_headers,
                metadata: response::CacheMetadata {
                    cached_at: Instant::now(),
                    ttl: cache_policy.ttl,
                    etag: Some(etag),
                    tags: merged_tags,
                    has_page_data,
                    has_dynamic_metadata: request_context.has_dynamic_metadata(),
                    request_data_check: request_data_check.clone(),
                },
                compressed_zstd,
                compressed_br,
                compressed_gzip,
            },
            max_entries: state.response_cache.config.max_entries,
        })
    } else {
        None
    };
    let for_response_cache = html_cache_entry.is_some();

    let rsc_result = layout_renderer
        .render_route(&route_match, &context, Some(Arc::clone(&request_context)))
        .await;

    let rsc_cache_entry = if for_response_cache {
        if let Ok(rsc_flight_protocol) = rsc_result {
            let rsc_cache_key = response::ResponseCache::generate_cache_key_with_mode(
                path,
                None,
                Some("rsc"),
                None,
            );
            let merged_tags = super::merge_page_cache_tags(state, cache_policy.tags.clone()).await;
            let mut cache_headers = HeaderMap::new();

            if let Some(ref metadata) = context.metadata
                && let Ok(metadata_json) = serde_json::to_string(metadata)
            {
                let encoded_metadata = urlencoding::encode(&metadata_json);
                if let Ok(header_value) = encoded_metadata.as_ref().parse() {
                    cache_headers.insert("x-rari-metadata", header_value);
                }
            }

            Some(WarmupResponseCacheEntry {
                key: rsc_cache_key,
                response: response::CachedResponse {
                    body: bytes::Bytes::from(rsc_flight_protocol),
                    headers: cache_headers,
                    metadata: response::CacheMetadata {
                        cached_at: Instant::now(),
                        ttl: cache_policy.ttl,
                        etag: None,
                        tags: merged_tags,
                        has_page_data,
                        has_dynamic_metadata: request_context.has_dynamic_metadata(),
                        request_data_check: request_data_check.clone(),
                    },
                    compressed_zstd: None,
                    compressed_br: None,
                    compressed_gzip: None,
                },
            })
        } else {
            None
        }
    } else {
        None
    };

    if let Some(html_cache_entry) = html_cache_entry {
        publish_warmed_render(
            &state.warmup_generations,
            &generation,
            initial_invalidations,
            &state.static_fast_cache,
            &state.response_cache,
            &request_context,
            WarmupCacheEntries { html: html_cache_entry, rsc: rsc_cache_entry },
        )
        .await;
    }

    Ok(())
}

async fn publish_warmed_render(
    generations: &WarmupGenerations,
    generation: &AtomicU64,
    initial_invalidations: u64,
    static_fast_cache: &response::StaticFastCache,
    response_cache: &response::ResponseCache,
    request_context: &RequestContext,
    entries: WarmupCacheEntries,
) {
    // An invalidated tag can affect another route. Do not publish across an
    // invalidation, and let invalidations wait for any ongoing publication.
    let publication = generations.publication_lock.lock().await;
    if generations.invalidations_in_flight.load(Ordering::Acquire) != 0
        || generations.invalidation_generation.load(Ordering::Acquire) != initial_invalidations
    {
        return;
    }
    if generation
        .compare_exchange(0, ROUTE_PUBLISHING, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let path = entries.html.path.clone();
    let html_key = entries.html.key.clone();
    let rsc_key = entries.rsc.as_ref().map(|entry| entry.key.clone());
    store_warmed_render(
        static_fast_cache,
        response_cache,
        request_context,
        entries.html,
        entries.rsc,
    )
    .await;
    if generation
        .compare_exchange(ROUTE_PUBLISHING, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // Requests that arrived during publication bypassed the caches. Remove
        // the partial warmup entries before allowing later requests to use them.
        response_cache.invalidate(&html_key).await;
        if let Some(rsc_key) = rsc_key {
            response_cache.invalidate(&rsc_key).await;
        }
        response::invalidate_static_fast_cache_for_path(static_fast_cache, &path);
        generation.fetch_and(!ROUTE_PUBLISHING, Ordering::Release);
    }
    drop(publication);
}

async fn store_warmed_render(
    static_fast_cache: &response::StaticFastCache,
    response_cache: &response::ResponseCache,
    request_context: &RequestContext,
    html: WarmupHtmlCacheEntry,
    rsc: Option<WarmupResponseCacheEntry>,
) {
    if !request_context.response_cache_allowed() {
        return;
    }

    response_cache.set_for_request(html.key, html.response, request_context).await;
    if !request_context.response_cache_allowed() {
        return;
    }

    if let Some(rsc) = rsc {
        response_cache.set_for_request(rsc.key, rsc.response, request_context).await;
    }

    if request_context.response_cache_allowed() {
        response::insert_static_fast_cache(
            static_fast_cache,
            &html.path,
            html.prebuilt,
            html.max_entries,
        );
    }
}

fn create_warmup_context(route_match: &AppRouteMatch) -> LayoutRenderContext {
    let mut params: FxHashMap<String, ParamValue> = FxHashMap::default();

    for (key, value) in &route_match.params {
        params.insert(key.clone(), value.clone());
    }

    LayoutRenderContext {
        params,
        search_params: FxHashMap::default(),
        headers: FxHashMap::default(),
        pathname: route_match.pathname.clone(),
        page_data_props: None,
        template_navigation_id: None,
        metadata: None,
        reuse_layout_paths: Vec::new(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        env, fs, io,
        path::PathBuf,
        process::Command,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    use axum::{
        extract::{Query, State},
        http::{HeaderMap, HeaderValue, StatusCode},
    };
    use bytes::Bytes;
    use rustc_hash::FxHashMap;
    use tokio::{
        fs as async_fs,
        sync::{Mutex, Notify},
        time::timeout,
    };

    use super::{
        WarmupCacheEntries, WarmupGenerations, WarmupHtmlCacheEntry, WarmupResponseCacheEntry,
        publish_warmed_render, store_warmed_render, warmup_cache_control_header,
    };
    use crate::{
        RscHtmlRenderer, RscRenderer,
        rendering::layout::{LayoutHtmlCache, component_dist_path, create_component_id},
        runtime::JsExecutionRuntime,
        server::{
            FallbackHtmlCache, ServerState,
            cache::{
                handler::{
                    CacheError, CacheHandler, CacheHandlerRegistry, MemoryCacheHandler, SetOutcome,
                    async_trait,
                },
                response::{
                    CacheConfig, CacheMetadata, CachedResponse, PrebuiltResponse, RequestDataCheck,
                    ResponseCache, StaticFastCache, insert_static_fast_cache,
                },
            },
            config::{Config, Mode},
            middleware::request_context::RequestContext,
            routing::app::handle_app_route,
        },
    };

    #[test]
    fn finishing_warmup_releases_its_metrics_runtime() {
        let warmup = WarmupGenerations::new(vec!["/".to_string()]);
        let runtime = Arc::new(JsExecutionRuntime::with_pool_size_and_heap_limit(None, 1, None));
        let runtime_weak = Arc::downgrade(&runtime);
        warmup.set_runtime_for_metrics(Arc::clone(&runtime));
        drop(runtime);

        assert!(runtime_weak.upgrade().is_some(), "warmup metrics should retain the active pool");
        warmup.finish();
        assert!(warmup.runtime_for_metrics().is_none(), "finished warmup must not export metrics");
        assert!(runtime_weak.upgrade().is_none(), "finished warmup should release its runtime");
    }

    struct TestModuleCleanup(PathBuf);

    impl Drop for TestModuleCleanup {
        fn drop(&mut self) {
            if let Err(error) = fs::remove_file(&self.0)
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::error!(path = %self.0.display(), %error, "failed to remove test page module");
            }
        }
    }

    #[derive(Debug, Default)]
    struct DelayedCacheHandler {
        inner: MemoryCacheHandler,
        started: Notify,
        release: Notify,
        sets: AtomicUsize,
    }

    #[async_trait]
    impl CacheHandler for DelayedCacheHandler {
        async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, CacheError> {
            self.inner.get(key).await
        }

        async fn set(&self, key: &str, value: Vec<u8>, ttl: u64) -> Result<SetOutcome, CacheError> {
            self.set_with_tags(key, value, ttl, &[]).await
        }

        async fn set_with_tags(
            &self,
            key: &str,
            value: Vec<u8>,
            ttl: u64,
            tags: &[String],
        ) -> Result<SetOutcome, CacheError> {
            if self.sets.fetch_add(1, Ordering::Relaxed) == 0 {
                self.started.notify_one();
                self.release.notified().await;
            }
            self.inner.set_with_tags(key, value, ttl, tags).await
        }

        async fn invalidate(&self, key: &str) -> Result<bool, CacheError> {
            self.inner.invalidate(key).await
        }

        async fn invalidate_by_tag(&self, tag: &str) -> Result<(), CacheError> {
            self.inner.invalidate_by_tag(tag).await
        }

        async fn clear(&self) -> Result<(), CacheError> {
            self.inner.clear().await
        }

        fn get_all_keys(&self) -> Vec<String> {
            self.inner.get_all_keys()
        }
    }

    fn test_cached_response(body: &str) -> CachedResponse {
        CachedResponse {
            body: Bytes::from(body.to_string()),
            headers: HeaderMap::new(),
            metadata: CacheMetadata {
                cached_at: Instant::now(),
                ttl: 60,
                etag: None,
                tags: Vec::new(),
                has_page_data: true,
                has_dynamic_metadata: true,
                request_data_check: RequestDataCheck::NotRequired,
            },
            compressed_zstd: None,
            compressed_br: None,
            compressed_gzip: None,
        }
    }

    fn test_prebuilt_response() -> Arc<PrebuiltResponse> {
        Arc::new(PrebuiltResponse {
            identity: Bytes::from_static(b"warm html"),
            gzip: None,
            br: None,
            zstd: None,
            etag: "W/\"warm\"".to_string(),
            content_type: "text/html; charset=utf-8".to_string(),
            cache_control: "public, max-age=60".to_string(),
            is_not_found: false,
            has_page_data: false,
            has_dynamic_metadata: false,
            request_data_check: RequestDataCheck::NotRequired,
            tags: Vec::new(),
            cached_at: Instant::now(),
            route: None,
        })
    }

    pub fn test_server_state(
        generations: Arc<WarmupGenerations>,
        fast_cache: Arc<StaticFastCache>,
        response_cache: Arc<ResponseCache>,
    ) -> ServerState {
        let runtime = Arc::new(JsExecutionRuntime::new(None));
        ServerState {
            renderer: Arc::new(Mutex::new(RscRenderer::new(Arc::clone(&runtime)))),
            ssr_renderer: Arc::new(RscHtmlRenderer::new(Arc::clone(&runtime))),
            js_runtime: runtime,
            config: Arc::new(Config::new(Mode::Production)),
            app_router: None,
            api_route_handler: None,
            html_cache: FallbackHtmlCache::default(),
            layout_html_cache: Arc::new(LayoutHtmlCache::new()),
            response_cache,
            static_fast_cache: fast_cache,
            warmup_generations: generations,
            og_generator: None,
            app_icons: Arc::new(Vec::new()),
            project_root: PathBuf::from("."),
            image_optimizer: None,
            cache_registry: Arc::new(CacheHandlerRegistry::default_with_memory()),
            image_handler: Arc::new(MemoryCacheHandler::default()),
        }
    }

    /// Runs `test` in a process of its own, where it may set the process-wide config that
    /// rendering needs and other tests rely on being unset. Returns false inside that process.
    fn passed_in_own_process(test: &str) -> Result<bool, String> {
        const ISOLATED_TEST: &str = "RARI_ISOLATED_TEST";

        if env::var_os(ISOLATED_TEST).is_some() {
            return Ok(false);
        }
        let output = env::current_exe()
            .and_then(|exe| {
                Command::new(exe)
                    .args(["--exact", test, "--nocapture"])
                    .env(ISOLATED_TEST, "1")
                    .output()
            })
            .map_err(|error| format!("run isolated test: {error}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated test {test} failed:\n{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(true)
    }

    /// Writes and registers a page that both HTML and RSC renders can resolve.
    async fn register_test_page(
        state: &ServerState,
        file: &str,
        page: &str,
    ) -> Result<TestModuleCleanup, String> {
        let module = component_dist_path(&state.project_root.join("dist/server"), file);
        let cleanup = TestModuleCleanup(module.clone());
        let module_dir = module
            .parent()
            .ok_or_else(|| format!("module {} has no parent directory", module.display()))?;
        async_fs::create_dir_all(module_dir)
            .await
            .map_err(|error| format!("create module directory: {error}"))?;
        async_fs::write(&module, format!("export default {page}"))
            .await
            .map_err(|error| format!("write page module: {error}"))?;
        let id = create_component_id(file);
        // The HTML render also resolves the error boundary that wraps every page.
        let boundary = "virtual:error-boundary-wrapper.tsx";
        let register = format!(
            "globalThis['{id}'] = {page}; \
             const rari = (globalThis['~rari'] ??= {{}}); \
             rari.clientReferenceManifest = {{ '{boundary}#ErrorBoundaryWrapper': \
               {{ id: '{boundary}', chunks: [], name: 'ErrorBoundaryWrapper' }} }}; \
             rari.ssrModules = {{ ...rari.ssrModules, '{boundary}': \
               {{ ErrorBoundaryWrapper: (props) => props.children }} }}; true"
        );
        state
            .js_runtime
            .broadcast_script("register_test_page", &register)
            .await
            .map_err(|error| format!("register page: {error}"))?;
        Ok(cleanup)
    }

    #[tokio::test]
    async fn headerless_rsc_entries_are_hits_only_for_public_routes() -> Result<(), String> {
        use axum::{body::to_bytes, http::Uri};
        use tokio::fs;

        use crate::server::routing::app_router::{AppRouteEntry, AppRouteManifest, AppRouter};

        let mut state = test_server_state(
            Arc::default(),
            Arc::new(StaticFastCache::new()),
            Arc::new(ResponseCache::new(CacheConfig::default())),
        );
        let file = "__headerless_rsc/page.tsx";
        let module = component_dist_path(&state.project_root.join("dist/server"), file);
        let _module_cleanup = TestModuleCleanup(module.clone());
        let module_dir = module
            .parent()
            .ok_or_else(|| format!("module {} has no parent directory", module.display()))?;
        fs::create_dir_all(module_dir)
            .await
            .map_err(|error| format!("create module directory: {error}"))?;
        // Metadata imports the page module, while the RSC composer resolves its global binding.
        let page = "function Page() { return 'fresh RSC render' }";
        fs::write(&module, format!("export default {page}"))
            .await
            .map_err(|error| format!("write page module: {error}"))?;
        let id = create_component_id(file);
        state
            .js_runtime
            .broadcast_script("register_test_page", &format!("globalThis['{id}'] = {page}; true"))
            .await
            .map_err(|error| format!("register RSC page: {error}"))?;

        let public = "/__headerless_rsc/public";
        let private = "/__headerless_rsc/private";
        let routes = &mut Arc::make_mut(&mut state.config).caching.routes;
        routes.insert("/__headerless_rsc/*".to_string(), "private, max-age=60".to_string());
        routes.insert(public.to_string(), "public, max-age=60".to_string());
        state.app_router = Some(Arc::new(AppRouter::new(AppRouteManifest {
            routes: [public, private]
                .into_iter()
                .map(|path| AppRouteEntry {
                    path: path.to_string(),
                    file_path: file.to_string(),
                    component_id: None,
                    css: Vec::new(),
                    segments: Vec::new(),
                    params: Vec::new(),
                    is_dynamic: false,
                    static_params: None,
                })
                .collect(),
            layouts: Vec::new(),
            loading: Vec::new(),
            errors: Vec::new(),
            not_found: Vec::new(),
            templates: Vec::new(),
            generated: "test".to_string(),
        })));

        for path in [public, private] {
            let key = ResponseCache::generate_cache_key_with_mode(path, None, Some("rsc"), None);
            let mut entry = test_cached_response("seeded RSC");
            entry.metadata.has_page_data = false;
            entry.metadata.has_dynamic_metadata = false;
            state.response_cache.set(key, entry).await;

            let mut headers = HeaderMap::new();
            headers.insert("accept", HeaderValue::from_static("text/x-component"));
            let response = handle_app_route(
                State(state.clone()),
                Uri::from_static(path),
                Query(FxHashMap::default()),
                headers,
                None,
            )
            .await
            .map_err(|error| format!("handle RSC navigation: {error}"))?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["x-cache"], if path == public { "HIT" } else { "MISS" });
            if path == private {
                assert_eq!(response.headers()["cache-control"], "private, max-age=60");
            }
            let body = to_bytes(response.into_body(), usize::MAX)
                .await
                .map_err(|error| format!("read RSC response body: {error}"))?;
            if path == public {
                assert_eq!(body, "seeded RSC");
            } else {
                assert!(String::from_utf8_lossy(&body).contains("fresh RSC render"));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn warmup_stores_a_page_only_under_the_policy_of_the_page_it_rendered()
    -> Result<(), String> {
        use std::iter;

        use axum::http::Uri;

        use super::warm_route;
        use crate::server::routing::app_router::{AppRouteEntry, AppRouteManifest, AppRouter};

        if passed_in_own_process(
            "server::cache::warmup::tests::warmup_stores_a_page_only_under_the_policy_of_the_page_it_rendered",
        )? {
            return Ok(());
        }
        Config::set_global(Config::new(Mode::Production)).map_err(|_| "set global config")?;

        // `/p?x=1` is a warmup path the router reads as `/p`.
        let paths = ["/p?x=1", "/q"];
        let generations = Arc::new(WarmupGenerations::new(paths.map(String::from).to_vec()));
        let mut state = test_server_state(
            generations,
            Arc::new(StaticFastCache::new()),
            Arc::new(ResponseCache::new(CacheConfig::default())),
        );
        let file = "__warmup_policy/page.tsx";
        let _module_cleanup =
            register_test_page(&state, file, "function Page() { return 'warmed render' }").await?;

        let config = Arc::make_mut(&mut state.config);
        config.server.origin = Some("http://localhost".to_string());
        config.caching.routes.insert("/*".to_string(), "private, max-age=60".to_string());
        for public in ["/p%3Fx=1", "/q"] {
            config.caching.routes.insert(public.to_string(), "public, max-age=60".to_string());
        }
        let router = Arc::new(AppRouter::new(AppRouteManifest {
            routes: vec![AppRouteEntry {
                path: "/[slug]".to_string(),
                file_path: file.to_string(),
                component_id: None,
                css: Vec::new(),
                segments: Vec::new(),
                params: Vec::new(),
                is_dynamic: true,
                static_params: None,
            }],
            layouts: Vec::new(),
            loading: Vec::new(),
            errors: Vec::new(),
            not_found: Vec::new(),
            templates: Vec::new(),
            generated: "test".to_string(),
        }));

        state.app_router = Some(Arc::clone(&router));

        for path in paths {
            warm_route(&state, &router, path)
                .await
                .map_err(|error| format!("warm {path}: {error}"))?;
        }

        assert!(state.static_fast_cache.contains_key("/q"), "a public page is warmed");
        assert!(!state.static_fast_cache.contains_key("/p?x=1"));
        for mode in [None, Some("rsc")] {
            let key = ResponseCache::generate_cache_key_with_mode("/p?x=1", None, mode, None);
            assert!(state.response_cache.get(&key).await.is_none(), "{key}");
        }
        for accept in ["text/html", "text/x-component"] {
            let mut headers = HeaderMap::new();
            headers.insert("accept", HeaderValue::from_static(accept));
            let response = handle_app_route(
                State(state.clone()),
                Uri::from_static("/p?x=1"),
                Query(iter::once(("x".to_string(), "1".to_string())).collect()),
                headers,
                None,
            )
            .await
            .map_err(|error| format!("GET /p?x=1 as {accept}: {error}"))?;
            assert_eq!(response.status(), StatusCode::OK);
            assert_ne!(response.headers()["x-cache"], "HIT", "{accept}");
            assert_eq!(response.headers()["cache-control"], "private, max-age=60", "{accept}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_trimmed_request_path_gets_the_policy_of_the_page_it_renders() -> Result<(), String> {
        use axum::{body::to_bytes, http::Uri};

        use crate::server::routing::app_router::{AppRouteEntry, AppRouteManifest, AppRouter};

        if passed_in_own_process(
            "server::cache::warmup::tests::a_trimmed_request_path_gets_the_policy_of_the_page_it_renders",
        )? {
            return Ok(());
        }
        Config::set_global(Config::new(Mode::Production)).map_err(|_| "set global config")?;

        let mut state = test_server_state(
            Arc::default(),
            Arc::new(StaticFastCache::new()),
            Arc::new(ResponseCache::new(CacheConfig::default())),
        );
        let file = "__trimmed_path/page.tsx";
        let _module_cleanup =
            register_test_page(&state, file, "function Page() { return 'private render' }").await?;

        let config = Arc::make_mut(&mut state.config);
        config.caching.routes.insert("/p".to_string(), "private, max-age=60".to_string());
        state.app_router = Some(Arc::new(AppRouter::new(AppRouteManifest {
            routes: vec![AppRouteEntry {
                path: "/p".to_string(),
                file_path: file.to_string(),
                component_id: None,
                css: Vec::new(),
                segments: Vec::new(),
                params: Vec::new(),
                is_dynamic: false,
                static_params: None,
            }],
            layouts: Vec::new(),
            loading: Vec::new(),
            errors: Vec::new(),
            not_found: Vec::new(),
            templates: Vec::new(),
            generated: "test".to_string(),
        })));

        // hyper accepts raw UTF-8 in a path, and the router trims U+3000 as whitespace.
        let uri: Uri = "/p\u{3000}".parse().map_err(|error| format!("parse URI: {error}"))?;
        for accept in ["text/html", "text/x-component"] {
            for attempt in 1..=2 {
                let mut headers = HeaderMap::new();
                headers.insert("accept", HeaderValue::from_static(accept));
                let response = handle_app_route(
                    State(state.clone()),
                    uri.clone(),
                    Query(FxHashMap::default()),
                    headers,
                    None,
                )
                .await
                .map_err(|error| format!("GET as {accept}: {error}"))?;
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    response.headers()["cache-control"],
                    "private, max-age=60",
                    "{accept} request {attempt}"
                );
                assert_ne!(response.headers()["x-cache"], "HIT", "{accept} request {attempt}");
                let body = to_bytes(response.into_body(), usize::MAX)
                    .await
                    .map_err(|error| format!("read response body: {error}"))?;
                assert!(String::from_utf8_lossy(&body).contains("private render"), "{accept}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn marked_warmup_render_skips_all_cache_writes() {
        let static_fast_cache = StaticFastCache::new();
        let response_cache = ResponseCache::new(CacheConfig::default());
        let request_context = RequestContext::new("/maintenance".to_string());
        request_context.mark_response_unavailable(17);

        store_warmed_render(
            &static_fast_cache,
            &response_cache,
            &request_context,
            WarmupHtmlCacheEntry {
                path: "/maintenance".to_string(),
                key: "html-key".to_string(),
                prebuilt: test_prebuilt_response(),
                response: test_cached_response("maintenance html"),
                max_entries: 10,
            },
            Some(WarmupResponseCacheEntry {
                key: "rsc-key".to_string(),
                response: test_cached_response("maintenance rsc"),
            }),
        )
        .await;

        assert!(!static_fast_cache.contains_key("/maintenance"));
        assert!(response_cache.get("html-key").await.is_none());
        assert!(response_cache.get("rsc-key").await.is_none());
    }

    #[test]
    fn invalid_cache_control_is_not_a_warmup_cache_header() {
        assert!(warmup_cache_control_header("/x", "public, max-age=60\n").is_none());
        assert_eq!(
            warmup_cache_control_header("/x", "public, max-age=60"),
            Some(HeaderValue::from_static("public, max-age=60"))
        );
    }

    #[tokio::test]
    #[expect(clippy::expect_used, reason = "test setup and assertions must succeed")]
    async fn request_during_delayed_warmup_publication_does_not_wait_or_see_stale_entries() {
        let generations = Arc::new(WarmupGenerations::new(vec!["/slow".to_string()]));
        let generation = generations.route("/slow").expect("warmup route");
        let handler = Arc::new(DelayedCacheHandler::default());
        let response_cache = Arc::new(ResponseCache::new_with_handler(
            CacheConfig::default(),
            Arc::<DelayedCacheHandler>::clone(&handler),
        ));
        let fast_cache = Arc::new(StaticFastCache::new());
        insert_static_fast_cache(&fast_cache, "/slow", test_prebuilt_response(), 10);
        let state = test_server_state(
            Arc::clone(&generations),
            Arc::clone(&fast_cache),
            Arc::clone(&response_cache),
        );
        let task_generations = Arc::clone(&generations);
        let task_response_cache = Arc::clone(&response_cache);
        let task_fast_cache = Arc::clone(&fast_cache);
        let task = tokio::spawn(async move {
            let context = RequestContext::new("/slow".to_string());
            publish_warmed_render(
                &task_generations,
                &generation,
                0,
                &task_fast_cache,
                &task_response_cache,
                &context,
                WarmupCacheEntries {
                    html: WarmupHtmlCacheEntry {
                        path: "/slow".to_string(),
                        key: "html-key".to_string(),
                        prebuilt: test_prebuilt_response(),
                        response: test_cached_response("old html"),
                        max_entries: 10,
                    },
                    rsc: Some(WarmupResponseCacheEntry {
                        key: "rsc-key".to_string(),
                        response: test_cached_response("old rsc"),
                    }),
                },
            )
            .await;
        });

        timeout(Duration::from_secs(2), handler.started.notified())
            .await
            .expect("warmup publication started");
        let request = timeout(
            Duration::from_secs(2),
            handle_app_route(
                State(state),
                "/slow".parse().expect("valid URI"),
                Query(FxHashMap::default()),
                HeaderMap::new(),
                None,
            ),
        )
        .await;
        handler.release.notify_one();
        task.await.expect("warmup task");

        assert!(matches!(
            request.expect("request waited for warmup publication"),
            Err(StatusCode::NOT_FOUND)
        ));
        assert!(response_cache.get("html-key").await.is_none());
        assert!(response_cache.get("rsc-key").await.is_none());
        assert!(!fast_cache.contains_key("/slow"));
    }
}
