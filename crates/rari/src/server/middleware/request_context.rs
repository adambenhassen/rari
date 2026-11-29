use std::{
    mem,
    num::NonZeroUsize,
    string::ToString,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use axum::http::HeaderMap;
use bytes::Bytes;
use dashmap::DashMap;
use lru::LruCache;
use parking_lot::Mutex;
use rari_error::RariError;
use rustc_hash::{FxHashMap, FxHashSet};
use serde_json::Value;
use tokio::sync::Mutex as TokioMutex;
use uuid::Uuid;

use crate::server::{
    config::{CACHE_LAYER_FETCH, Config},
    host::utils::{client::get_http_client, http},
    middleware::request::X_RARI_CSP_NONCE,
};

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PendingCookie {
    pub name: String,
    pub value: String,
    pub path: Option<String>,
    pub domain: Option<String>,
    pub expires: Option<String>,
    pub max_age: Option<i64>,
    pub http_only: bool,
    pub secure: bool,
    pub same_site: Option<String>,
    pub priority: Option<String>,
    pub partitioned: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct PendingCookieKey {
    pub name: String,
    pub path: Option<String>,
    pub domain: Option<String>,
}

impl PendingCookieKey {
    pub fn new(name: &str, path: Option<&str>, domain: Option<&str>) -> Self {
        Self {
            name: name.to_string(),
            path: path.map(ToString::to_string),
            domain: domain.map(ToString::to_string),
        }
    }
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CachedFetchResult {
    pub body: Bytes,
    pub status: u16,
    pub headers: HeaderMap,
    pub cached_at: Instant,
    pub was_cached: bool,
    pub tags: Vec<String>,
}

impl CachedFetchResult {
    /// 5xx responses are never cached: a transient backend error cached here
    /// is replayed to every render for the TTL (default 60s), turning a blip
    /// into a minute of failures. 401/403 and 429 responses for ignored-header
    /// keys also stay uncached because signature failures and rate limits may
    /// be short-lived. Other 4xx stays cacheable, a missing article is stable
    /// data worth deduplicating.
    fn is_cacheable(&self, cache_key: &FetchCacheKey) -> bool {
        self.status < 500
            && !(matches!(cache_key, FetchCacheKey::IgnoredHeaders { .. })
                && matches!(self.status, 401 | 403 | 429))
    }
}

const DEFAULT_FETCH_CACHE_ENTRIES: usize = 1000;
// Credential headers scope private responses and cannot be opted out of the key.
const FETCH_CACHE_IDENTITY_HEADERS: [&str; 3] = ["authorization", "cookie", "proxy-authorization"];

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum FetchCacheKey {
    Legacy(String),
    IgnoredHeaders {
        url: String,
        ignored_headers: Vec<String>,
        headers: Option<String>,
        options: Vec<(String, String)>,
    },
}

type InFlightFetches =
    Arc<DashMap<FetchCacheKey, Arc<TokioMutex<Option<Result<CachedFetchResult, RariError>>>>>>;

pub struct GlobalFetchCache {
    state: Mutex<FetchLruState>,
}

struct FetchLruState {
    lru: LruCache<FetchCacheKey, CachedFetchResult>,
    bytes: usize,
    max_bytes: usize,
}

static GLOBAL_FETCH_CACHE: OnceLock<Arc<GlobalFetchCache>> = OnceLock::new();

static GLOBAL_IN_FLIGHT_FETCHES: OnceLock<InFlightFetches> = OnceLock::new();

fn fetch_cache_capacity(max_entries: usize) -> NonZeroUsize {
    #[expect(
        clippy::expect_used,
        reason = "max_entries.max(1) is always >= 1, so NonZeroUsize::new never fails"
    )]
    NonZeroUsize::new(max_entries.max(1)).expect("fetch cache capacity is always non-zero")
}

impl FetchLruState {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        let capacity = fetch_cache_capacity(max_entries);
        Self { lru: LruCache::new(capacity), bytes: 0, max_bytes }
    }

    fn evict_oldest(&mut self) -> bool {
        let Some((_, evicted)) = self.lru.pop_lru() else {
            return false;
        };
        self.bytes = self.bytes.saturating_sub(evicted.body.len());
        true
    }

    fn evict_to_capacity(&mut self, capacity: NonZeroUsize) {
        while self.lru.len() > capacity.get() {
            if !self.evict_oldest() {
                break;
            }
        }
    }

    fn evict_over_bytes(&mut self) {
        while self.max_bytes > 0 && self.bytes > self.max_bytes {
            if !self.evict_oldest() {
                break;
            }
        }
    }

    fn set_limits(&mut self, max_entries: usize, max_bytes: usize) {
        let capacity = fetch_cache_capacity(max_entries);
        self.max_bytes = max_bytes;
        self.evict_to_capacity(capacity);
        self.lru.resize(capacity);
        self.evict_over_bytes();
    }

    fn get_fresh(&mut self, key: &FetchCacheKey, ttl_ms: u64) -> Option<CachedFetchResult> {
        let result = self.lru.get(key).and_then(|cached| {
            (cached.cached_at.elapsed().as_millis() < u128::from(ttl_ms)).then(|| cached.clone())
        });
        if result.is_none() {
            self.remove(key);
        }
        result
    }

    fn refresh(&mut self, key: &FetchCacheKey, result: CachedFetchResult) {
        self.insert(key.clone(), result);
    }

    fn insert(&mut self, key: FetchCacheKey, result: CachedFetchResult) {
        let new_len = result.body.len();
        if self.max_bytes > 0 && new_len > self.max_bytes {
            return;
        }

        if let Some((_, evicted)) = self.lru.push(key, result) {
            self.bytes = self.bytes.saturating_sub(evicted.body.len());
        }
        self.bytes = self.bytes.saturating_add(new_len);
        self.evict_over_bytes();
    }

    fn remove(&mut self, key: &FetchCacheKey) {
        if let Some(evicted) = self.lru.pop(key) {
            self.bytes = self.bytes.saturating_sub(evicted.body.len());
        }
    }
}

/// Apply the process-wide fetch LRU limits from `cache.layers.fetch`.
/// Existing request contexts share this cache, so applying the limits also
/// resizes a cache that was initialized lazily before server startup.
pub fn init_global_fetch_cache(max_entries: usize, max_bytes: usize) {
    let cache = global_fetch_cache();
    cache.state.lock().set_limits(max_entries, max_bytes);
}

pub(crate) fn init_global_fetch_cache_from_config(config: &Config) {
    let fetch_layer = config.cache.layer(CACHE_LAYER_FETCH);
    init_global_fetch_cache(fetch_layer.max_entries, fetch_layer.max_bytes);
}

fn global_fetch_cache() -> Arc<GlobalFetchCache> {
    Arc::clone(GLOBAL_FETCH_CACHE.get_or_init(|| {
        Arc::new(GlobalFetchCache {
            state: Mutex::new(FetchLruState::new(DEFAULT_FETCH_CACHE_ENTRIES, 0)),
        })
    }))
}

fn global_in_flight_fetches() -> InFlightFetches {
    Arc::clone(GLOBAL_IN_FLIGHT_FETCHES.get_or_init(|| Arc::new(DashMap::new())))
}

fn put_fetch_cache_entry(cache: &GlobalFetchCache, key: FetchCacheKey, result: CachedFetchResult) {
    cache.state.lock().insert(key, result);
}

struct FetchCleanupGuard {
    in_flight_fetches: InFlightFetches,
    cache_key: FetchCacheKey,
    armed: bool,
}

impl FetchCleanupGuard {
    fn new(in_flight_fetches: InFlightFetches, cache_key: FetchCacheKey) -> Self {
        Self { in_flight_fetches, cache_key, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FetchCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            self.in_flight_fetches.remove(&self.cache_key);
        }
    }
}

pub struct RequestContext {
    fetch_cache: Arc<GlobalFetchCache>,
    in_flight_fetches: InFlightFetches,
    request_id: String,
    start_time: Instant,
    route_path: String,
    response_cache_state: Mutex<ResponseCacheState>,
    pub cookie_header: Option<String>,
    pub request_headers: FxHashMap<String, String>,
    pub skip_layout_html_cache: bool,
    pub pending_cookies: Arc<DashMap<PendingCookieKey, PendingCookie>>,
    pub function_cache: Arc<DashMap<String, Value>>,
    pub action_form_state: Option<Value>,
    pub csp_nonce: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum RequestDataAccessScope {
    #[default]
    Unscoped,
    GetData,
    Metadata,
    Render,
}

struct ResponseCacheState {
    access: ResponseCacheAccess,
    metadata_uses_request_data: bool,
    unavailable_after: Option<u64>,
    has_dynamic_metadata: bool,
}

#[derive(Clone, Copy)]
enum ResponseCacheAccess {
    ReadWrite,
    ReadOnly,
    Disabled,
}

impl ResponseCacheAccess {
    fn disable_writes(&mut self) {
        if matches!(*self, Self::ReadWrite) {
            *self = Self::ReadOnly;
        }
    }

    fn reads_enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    fn writes_enabled(self) -> bool {
        matches!(self, Self::ReadWrite)
    }
}

impl RequestContext {
    pub fn new(route_path: String) -> Self {
        Self {
            fetch_cache: global_fetch_cache(),
            in_flight_fetches: global_in_flight_fetches(),
            request_id: Uuid::new_v4().to_string(),
            start_time: Instant::now(),
            route_path,
            response_cache_state: Mutex::new(ResponseCacheState {
                access: ResponseCacheAccess::ReadWrite,
                metadata_uses_request_data: false,
                unavailable_after: None,
                has_dynamic_metadata: true,
            }),
            cookie_header: None,
            request_headers: FxHashMap::default(),
            skip_layout_html_cache: false,
            pending_cookies: Arc::new(DashMap::new()),
            function_cache: Arc::new(DashMap::new()),
            action_form_state: None,
            csp_nonce: None,
        }
    }

    #[must_use]
    pub fn with_cookies(mut self, cookie_header: Option<String>) -> Self {
        self.cookie_header = cookie_header;
        self
    }

    #[must_use]
    pub fn with_http_headers(mut self, mut headers: FxHashMap<String, String>) -> Self {
        self.cookie_header = headers.get("cookie").cloned();
        self.csp_nonce = headers.remove(X_RARI_CSP_NONCE);
        self.request_headers = http::filter_headers_for_components(headers);
        self
    }

    #[must_use]
    pub fn without_layout_html_cache(mut self) -> Self {
        self.skip_layout_html_cache = true;
        self
    }

    #[must_use]
    pub fn with_action_form_state(mut self, form_state: Option<Value>) -> Self {
        self.action_form_state = form_state;
        self
    }

    #[must_use]
    pub fn with_csp_nonce(mut self, nonce: Option<String>) -> Self {
        self.csp_nonce = nonce;
        self
    }

    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    pub fn route_path(&self) -> &str {
        &self.route_path
    }

    pub fn mark_response_unavailable(&self, retry_after_seconds: u64) {
        let newly_marked = {
            let mut state = self.response_cache_state.lock();
            if state.unavailable_after.is_none() {
                state.unavailable_after = Some(retry_after_seconds);
                true
            } else {
                false
            }
        };
        if newly_marked {
            tracing::info!(
                route = %self.route_path,
                retry_after_seconds,
                "Page marked response unavailable"
            );
        }
    }

    pub fn response_unavailable_after(&self) -> Option<u64> {
        self.response_cache_state.lock().unavailable_after
    }

    pub(crate) fn clear_response_unavailable(&self) {
        self.response_cache_state.lock().unavailable_after = None;
    }

    pub fn disable_cache_writes(&self) {
        self.response_cache_state.lock().access.disable_writes();
    }

    pub fn disable_cache_reads_and_writes(&self) {
        self.response_cache_state.lock().access = ResponseCacheAccess::Disabled;
    }

    pub(crate) fn mark_request_data_access(&self, scope: RequestDataAccessScope) {
        let mut state = self.response_cache_state.lock();
        match scope {
            RequestDataAccessScope::Metadata => state.metadata_uses_request_data = true,
            RequestDataAccessScope::Unscoped
            | RequestDataAccessScope::GetData
            | RequestDataAccessScope::Render => state.access = ResponseCacheAccess::Disabled,
        }
    }

    pub(crate) fn metadata_uses_request_data(&self) -> bool {
        self.response_cache_state.lock().metadata_uses_request_data
    }

    pub fn must_send_no_store(&self) -> bool {
        let state = self.response_cache_state.lock();
        !state.access.writes_enabled() || state.unavailable_after.is_some()
    }

    pub fn response_cache_allowed(&self) -> bool {
        let state = self.response_cache_state.lock();
        state.access.writes_enabled() && state.unavailable_after.is_none()
    }

    pub fn response_cache_reads_allowed(&self) -> bool {
        self.response_cache_state.lock().access.reads_enabled()
    }

    pub(crate) fn set_has_dynamic_metadata(&self, has_dynamic_metadata: bool) {
        self.response_cache_state.lock().has_dynamic_metadata = has_dynamic_metadata;
    }

    pub(crate) fn has_dynamic_metadata(&self) -> bool {
        self.response_cache_state.lock().has_dynamic_metadata
    }

    pub fn start_time(&self) -> Instant {
        self.start_time
    }

    pub fn elapsed(&self) -> Duration {
        self.start_time.elapsed()
    }

    pub fn fetch_cache(&self) -> &Arc<GlobalFetchCache> {
        &self.fetch_cache
    }

    fn merge_and_sort_tags(
        existing: impl IntoIterator<Item = String>,
        extra: impl IntoIterator<Item = String>,
    ) -> Vec<String> {
        let mut tag_set: FxHashSet<String> = existing.into_iter().collect();
        tag_set.extend(extra);
        let mut merged: Vec<String> = tag_set.into_iter().collect();
        merged.sort();
        merged
    }

    fn generate_cache_key(url: &str, options: &FxHashMap<String, String>) -> FetchCacheKey {
        let ignored_headers: FxHashSet<String> = options
            .get("cacheKeyIgnoreHeaders")
            .and_then(|headers| serde_json::from_str::<Vec<String>>(headers).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|name| name.to_ascii_lowercase())
            .filter(|name| !FETCH_CACHE_IDENTITY_HEADERS.contains(&name.as_str()))
            .collect();

        if ignored_headers.is_empty() {
            let cache_relevant_options: FxHashMap<_, _> = options
                .iter()
                .filter(|(key, _)| {
                    !matches!(
                        key.as_str(),
                        "cacheTTLMs" | "timeout" | "tags" | "cacheKeyIgnoreHeaders"
                    )
                })
                .collect();
            return FetchCacheKey::Legacy(Self::format_fetch_cache_key(
                url,
                &cache_relevant_options,
            ));
        }

        let mut normalized_ignored_headers: Vec<_> = ignored_headers.iter().cloned().collect();
        normalized_ignored_headers.sort_unstable();

        let headers = options.get("headers").and_then(|headers_json| {
            let Ok(headers) = serde_json::from_str::<Vec<(String, String)>>(headers_json) else {
                return Some(Self::format_fetch_cache_header(headers_json));
            };
            let header_count = headers.len();
            let filtered_headers: Vec<_> = headers
                .into_iter()
                .filter(|(name, _)| !ignored_headers.contains(&name.to_ascii_lowercase()))
                .collect();

            if filtered_headers.len() == header_count {
                return Some(Self::format_fetch_cache_header(headers_json));
            }
            if filtered_headers.is_empty() {
                return None;
            }

            let filtered_headers_json =
                serde_json::to_string(&filtered_headers).unwrap_or_else(|_| headers_json.clone());
            Some(Self::format_fetch_cache_header(&filtered_headers_json))
        });

        let mut cache_relevant_options: Vec<_> = options
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "cacheTTLMs" | "timeout" | "tags" | "cacheKeyIgnoreHeaders" | "headers"
                )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        cache_relevant_options.sort_unstable();

        FetchCacheKey::IgnoredHeaders {
            url: url.to_string(),
            ignored_headers: normalized_ignored_headers,
            headers,
            options: cache_relevant_options,
        }
    }

    fn format_fetch_cache_header(headers: &str) -> String {
        if headers.len() > 100 {
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(headers.as_bytes());
            let hash = hasher.finalize();
            format!("h:{}", hex::encode(&hash[..8]))
        } else {
            headers.to_string()
        }
    }

    fn format_fetch_cache_key(
        url: &str,
        cache_relevant_options: &FxHashMap<&String, &String>,
    ) -> String {
        if cache_relevant_options.is_empty() {
            url.to_string()
        } else {
            let mut sorted_opts: Vec<_> = cache_relevant_options.iter().collect();
            sorted_opts.sort_by_key(|(k, _)| *k);

            let opts_str = sorted_opts
                .iter()
                .map(|(k, v)| {
                    if k.as_str() == "headers" {
                        format!("{}={}", k, Self::format_fetch_cache_header(v))
                    } else {
                        format!("{k}={v}")
                    }
                })
                .collect::<Vec<_>>()
                .join("&");

            format!("{url}?{opts_str}")
        }
    }

    #[expect(clippy::missing_errors_doc)]
    pub async fn fetch_with_cache(
        &self,
        url: &str,
        options: FxHashMap<String, String>,
    ) -> Result<CachedFetchResult, RariError> {
        let cache_key = Self::generate_cache_key(url, &options);

        let tags: Vec<String> =
            options.get("tags").and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();

        {
            let mut state = self.fetch_cache.state.lock();
            let ttl_ms =
                options.get("cacheTTLMs").and_then(|t| t.parse::<u64>().ok()).unwrap_or(60_000);

            if let Some(mut result) = state.get_fresh(&cache_key, ttl_ms) {
                result.was_cached = true;
                result.tags = Self::merge_and_sort_tags(result.tags, tags);

                state.refresh(&cache_key, result.clone());
                return Ok(result);
            }
        }

        let fetch_lock = {
            let entry = self.in_flight_fetches.entry(cache_key.clone());
            entry.or_insert_with(|| Arc::new(TokioMutex::new(None))).clone()
        };

        let url = url.to_string();
        let fetch_cache = Arc::clone(&self.fetch_cache);
        let in_flight_fetches = Arc::clone(&self.in_flight_fetches);
        let cache_key_for_task = cache_key.clone();

        tokio::spawn(async move {
            let mut cleanup =
                FetchCleanupGuard::new(Arc::clone(&in_flight_fetches), cache_key_for_task.clone());
            let mut guard = fetch_lock.lock().await;

            if let Some(result) = guard.as_ref() {
                cleanup.disarm();
                let mut result = result.clone();
                if let Ok(ref mut cached) = result {
                    cached.tags = Self::merge_and_sort_tags(mem::take(&mut cached.tags), tags);
                    *guard = Some(Ok(cached.clone()));
                    if cached.is_cacheable(&cache_key_for_task) {
                        put_fetch_cache_entry(&fetch_cache, cache_key_for_task, cached.clone());
                    }
                }
                return result;
            }

            let mut fetch_result = Self::perform_fetch_standalone(&url, &options).await;

            if let Ok(ref mut result) = fetch_result {
                result.tags = Self::merge_and_sort_tags(mem::take(&mut result.tags), tags);
            }

            *guard = Some(fetch_result.clone());

            if let Ok(ref cached_result) = fetch_result
                && cached_result.is_cacheable(&cache_key_for_task)
            {
                put_fetch_cache_entry(&fetch_cache, cache_key_for_task, cached_result.clone());
            }

            drop(guard);
            fetch_result
        })
        .await
        .map_err(|e| RariError::internal(format!("fetch singleflight join failed: {e}")))?
    }

    async fn perform_fetch_standalone(
        url: &str,
        options: &FxHashMap<String, String>,
    ) -> Result<CachedFetchResult, RariError> {
        let client = get_http_client()?;
        let mut request = client.get(url);

        if let Some(headers_str) = options.get("headers")
            && let Ok(pairs) = serde_json::from_str::<Vec<(String, String)>>(headers_str)
        {
            for (key, value) in pairs {
                request = request.header(key.as_str(), value.as_str());
            }
        }

        let timeout = options.get("timeout").and_then(|t| t.parse::<u64>().ok()).unwrap_or(5000);

        request = request.timeout(Duration::from_millis(timeout));

        let response = request
            .send()
            .await
            .map_err(|e| RariError::network(format!("Fetch failed for {url}: {e}")))?;

        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response
            .bytes()
            .await
            .map_err(|e| RariError::network(format!("Failed to read response body: {e}")))?;

        Ok(CachedFetchResult {
            body,
            status,
            headers,
            cached_at: Instant::now(),
            was_cached: false,
            tags: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        error::Error,
        fs, io,
        process::{self, Command},
        sync::atomic::{AtomicUsize, Ordering},
    };

    use axum::{Router, http::StatusCode, routing::get};
    use tokio::net::TcpListener;
    use tracing::subscriber;

    use super::*;
    use crate::server::config::{Config, Mode};

    #[derive(Clone)]
    struct SharedLogWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for SharedLogWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_request_context_creation() {
        let ctx = RequestContext::new("/test".to_string());

        assert_eq!(ctx.route_path(), "/test");
        assert_ne!(ctx.request_id(), "");
        assert!(ctx.elapsed().as_millis() < 100);
    }

    #[test]
    fn unavailable_response_uses_first_retry_after_and_disables_caching() {
        let ctx = RequestContext::new("/maintenance".to_string());

        assert!(ctx.response_cache_allowed());
        ctx.mark_response_unavailable(17);
        ctx.mark_response_unavailable(60);

        assert_eq!(ctx.response_unavailable_after(), Some(17));
        assert!(!ctx.response_cache_allowed());
    }

    #[test]
    fn failed_request_disables_cache_writes_without_marking_unavailable() {
        let ctx = RequestContext::new("/test".to_string());

        assert!(!ctx.must_send_no_store());
        ctx.disable_cache_writes();

        assert!(ctx.must_send_no_store());
        assert!(!ctx.response_cache_allowed());
        assert_eq!(ctx.response_unavailable_after(), None);
    }

    #[test]
    fn unscoped_request_data_access_disables_shared_cache() {
        let unscoped = RequestContext::new("/test".to_string());
        unscoped.mark_request_data_access(RequestDataAccessScope::Unscoped);
        assert!(!unscoped.response_cache_reads_allowed());
        assert!(!unscoped.response_cache_allowed());
        assert!(unscoped.must_send_no_store());
    }

    #[test]
    fn request_data_access_inside_get_data_disables_cache() {
        let scoped = RequestContext::new("/test".to_string());
        scoped.mark_request_data_access(RequestDataAccessScope::GetData);
        assert!(!scoped.response_cache_reads_allowed());
        assert!(!scoped.response_cache_allowed());
        assert!(scoped.must_send_no_store());
    }

    #[test]
    fn request_data_access_in_metadata_is_tracked_without_disabling_cache() {
        let scoped = RequestContext::new("/test".to_string());
        scoped.mark_request_data_access(RequestDataAccessScope::Metadata);

        assert!(scoped.metadata_uses_request_data());
        assert!(scoped.response_cache_reads_allowed());
        assert!(scoped.response_cache_allowed());
        assert!(!scoped.must_send_no_store());
    }

    #[test]
    fn request_data_access_during_render_disables_shared_cache() {
        let scoped = RequestContext::new("/test".to_string());
        scoped.mark_request_data_access(RequestDataAccessScope::Render);

        assert!(!scoped.metadata_uses_request_data());
        assert!(!scoped.response_cache_reads_allowed());
        assert!(!scoped.response_cache_allowed());
        assert!(scoped.must_send_no_store());
    }

    #[test]
    fn clearing_unavailability_keeps_not_found_uncacheable() {
        let ctx = RequestContext::new("/not-found".to_string());

        ctx.mark_response_unavailable(17);
        ctx.disable_cache_writes();
        ctx.clear_response_unavailable();

        assert_eq!(ctx.response_unavailable_after(), None);
        assert!(ctx.must_send_no_store());
        assert!(!ctx.response_cache_allowed());
    }

    #[test]
    fn unavailable_response_logs_route_and_retry_after_at_info_level() -> io::Result<()> {
        const ISOLATED_TEST: &str = "RARI_UNAVAILABLE_RESPONSE_LOG_TEST";

        if env::var_os(ISOLATED_TEST).is_none() {
            // The callsite interest cache is process-wide, while this subscriber is thread-local.
            let output = Command::new(env::current_exe()?)
                .arg("--exact")
                .arg("server::middleware::request_context::tests::unavailable_response_logs_route_and_retry_after_at_info_level")
                .arg("--nocapture")
                .env(ISOLATED_TEST, "1")
                .output()?;

            assert!(
                output.status.success(),
                "isolated log test failed:\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "isolated log test did not run:\n{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return Ok(());
        }

        let output = Arc::new(Mutex::new(Vec::new()));
        let output_for_writer = Arc::clone(&output);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || SharedLogWriter(Arc::clone(&output_for_writer)))
            .finish();

        subscriber::with_default(subscriber, || {
            RequestContext::new("/maintenance".to_string()).mark_response_unavailable(60);
        });

        let bytes = output.lock().clone();
        let log = String::from_utf8_lossy(&bytes);
        assert!(log.contains(" INFO "));
        assert!(log.contains("Page marked response unavailable"));
        assert!(log.contains("route=/maintenance"));
        assert!(log.contains("retry_after_seconds=60"));

        Ok(())
    }

    #[tokio::test]
    async fn configured_fetch_cache_limit_evicts_entries_for_upstream_fetches()
    -> Result<(), Box<dyn Error + Send + Sync>> {
        const ISOLATED_TEST: &str = "RARI_FETCH_CACHE_LIMIT_TEST";

        if env::var_os(ISOLATED_TEST).is_none() {
            let output = Command::new(env::current_exe()?)
                .arg("--exact")
                .arg("server::middleware::request_context::tests::configured_fetch_cache_limit_evicts_entries_for_upstream_fetches")
                .arg("--nocapture")
                .env(ISOLATED_TEST, "1")
                .output()?;

            assert!(
                output.status.success(),
                "isolated fetch cache limit test failed:\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "isolated fetch cache limit test did not run:\n{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return Ok(());
        }

        let requests = Arc::new(AtomicUsize::new(0));
        let requests_for_handler = Arc::clone(&requests);
        let app = Router::new().route(
            "/{key}",
            get(move || {
                let requests = Arc::clone(&requests_for_handler);
                async move {
                    requests.fetch_add(1, Ordering::Relaxed);
                    "upstream"
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let temp_dir =
            env::temp_dir().join(format!("rari_test_fetch_cache_startup_{}", process::id()));
        let dist_server_dir = temp_dir.join("dist").join("server");
        fs::create_dir_all(&dist_server_dir)?;
        let config_path = dist_server_dir.join("config.json");

        // Model a RequestContext created before server boot installs its limits.
        let context = RequestContext::new("/test".to_string());
        unsafe { env::remove_var("RARI_CACHE_MAX_ENTRIES") };
        fs::write(&config_path, r#"{"cache":{"layers":{"fetch":{"maxEntries":1}}}}"#)?;
        let json_config =
            Config::load_from_env_with_base_for_mode(Mode::Development, Some(&temp_dir))?;
        assert_eq!(json_config.cache.layer(CACHE_LAYER_FETCH).max_entries, 1);
        init_global_fetch_cache_from_config(&json_config);

        let url_a = format!("http://{address}/json-a");
        let url_b = format!("http://{address}/json-b");
        context.fetch_with_cache(&url_a, FxHashMap::default()).await?;
        context.fetch_with_cache(&url_b, FxHashMap::default()).await?;
        let mut first_tag_options = FxHashMap::default();
        first_tag_options.insert("tags".to_string(), r#"["first"]"#.to_string());
        let third_fetch = context.fetch_with_cache(&url_a, first_tag_options).await?;

        assert!(!third_fetch.was_cached);
        assert_eq!(requests.load(Ordering::Relaxed), 3);

        let mut second_tag_options = FxHashMap::default();
        second_tag_options.insert("tags".to_string(), r#"["second"]"#.to_string());
        let tagged_hit = context.fetch_with_cache(&url_a, second_tag_options).await?;
        assert!(tagged_hit.was_cached);
        assert_eq!(tagged_hit.tags, vec!["first", "second"]);
        let persisted_tag_hit = context.fetch_with_cache(&url_a, FxHashMap::default()).await?;
        assert!(persisted_tag_hit.was_cached);
        assert_eq!(persisted_tag_hit.tags, vec!["first", "second"]);

        assert_eq!(requests.load(Ordering::Relaxed), 3);

        fs::write(&config_path, r#"{"cache":{"layers":{"fetch":{"maxBytes":0}}}}"#)?;
        unsafe { env::set_var("RARI_CACHE_MAX_ENTRIES", "1") };
        let environment_config =
            Config::load_from_env_with_base_for_mode(Mode::Development, Some(&temp_dir))?;
        assert_eq!(environment_config.cache.layer(CACHE_LAYER_FETCH).max_entries, 1);
        init_global_fetch_cache_from_config(&environment_config);

        let env_url_a = format!("http://{address}/env-a");
        let env_url_b = format!("http://{address}/env-b");
        context.fetch_with_cache(&env_url_a, FxHashMap::default()).await?;
        context.fetch_with_cache(&env_url_b, FxHashMap::default()).await?;
        let env_third_fetch = context.fetch_with_cache(&env_url_a, FxHashMap::default()).await?;
        assert!(!env_third_fetch.was_cached);
        assert_eq!(requests.load(Ordering::Relaxed), 6);

        let url_c = format!("http://{address}/c");
        init_global_fetch_cache(3, 0);
        context.fetch_with_cache(&url_b, FxHashMap::default()).await?;
        context.fetch_with_cache(&url_c, FxHashMap::default()).await?;
        assert_eq!(requests.load(Ordering::Relaxed), 8);

        init_global_fetch_cache(1, 0);
        init_global_fetch_cache(3, "upstream".len());
        let survivor_fetch = context.fetch_with_cache(&url_c, FxHashMap::default()).await?;
        assert!(survivor_fetch.was_cached);
        assert_eq!(requests.load(Ordering::Relaxed), 8);

        init_global_fetch_cache(1, 4);
        context.fetch_with_cache(&url_c, FxHashMap::default()).await?;
        let oversized_fetch = context.fetch_with_cache(&url_c, FxHashMap::default()).await?;
        assert!(!oversized_fetch.was_cached);

        server.abort();

        assert_eq!(requests.load(Ordering::Relaxed), 10);
        let _ = fs::remove_dir_all(&temp_dir);
        unsafe { env::remove_var("RARI_CACHE_MAX_ENTRIES") };
        Ok(())
    }

    #[test]
    fn test_request_context_fetch_cache() {
        let ctx = RequestContext::new("/test".to_string());
        let cache = ctx.fetch_cache();

        let initial_len = cache.state.lock().lru.len();

        let result = CachedFetchResult {
            body: Bytes::from("test"),
            status: 200,
            headers: HeaderMap::new(),
            cached_at: Instant::now(),
            was_cached: false,
            tags: Vec::new(),
        };

        let test_key =
            FetchCacheKey::Legacy(format!("https://test-{}.example.com", uuid::Uuid::new_v4()));
        put_fetch_cache_entry(cache, test_key.clone(), result);

        let new_len = cache.state.lock().lru.len();
        assert!(
            new_len == initial_len + 1 || new_len == initial_len,
            "Cache should grow by 1 or stay at capacity"
        );

        assert!(cache.state.lock().lru.contains(&test_key));
    }

    #[test]
    fn fetch_cache_key_without_named_headers_is_unchanged() {
        let mut options = FxHashMap::default();
        options.insert("headers".to_string(), r#"[["accept-language","en"]]"#.to_string());
        options.insert("cacheTTLMs".to_string(), "60000".to_string());
        options.insert("timeout".to_string(), "5000".to_string());
        options.insert("tags".to_string(), "[]".to_string());

        assert_eq!(
            RequestContext::generate_cache_key("https://api.example.com/items", &options),
            FetchCacheKey::Legacy(
                r#"https://api.example.com/items?headers=[["accept-language","en"]]"#.to_string()
            )
        );
    }

    #[test]
    fn fetch_cache_identity_headers_remain_keyed_when_listed_to_ignore() {
        for (name, first_value, second_value) in [
            ("Authorization", "Bearer first", "Bearer second"),
            ("Proxy-Authorization", "Basic first", "Basic second"),
            ("Cookie", "session=first", "session=second"),
        ] {
            let cache_key = |value: &str| {
                let mut options = FxHashMap::default();
                options.insert(
                    "headers".to_string(),
                    serde_json::json!([[name, value], ["X-Timestamp", "1700000000"]]).to_string(),
                );
                options.insert(
                    "cacheKeyIgnoreHeaders".to_string(),
                    serde_json::json!([name, "X-Timestamp"]).to_string(),
                );
                RequestContext::generate_cache_key("https://api.example.com/private", &options)
            };

            assert_ne!(cache_key(first_value), cache_key(second_value), "{name} must remain keyed");
        }
    }

    #[test]
    fn fetch_cache_key_separates_and_normalizes_ignore_policies() {
        let cache_key = |headers: Option<&str>, ignored_headers: Option<&str>| {
            let mut options = FxHashMap::default();
            if let Some(headers) = headers {
                options.insert("headers".to_string(), headers.to_string());
            }
            if let Some(ignored_headers) = ignored_headers {
                options.insert("cacheKeyIgnoreHeaders".to_string(), ignored_headers.to_string());
            }
            RequestContext::generate_cache_key("https://api.example.com/items", &options)
        };

        let opted_in = cache_key(Some(r#"[["X-Signature","sig"]]"#), Some(r#"["X-Signature"]"#));
        let opted_in_normalized =
            cache_key(Some(r#"[["X-Signature","sig"]]"#), Some(r#"["x-signature","X-SIGNATURE"]"#));
        let opted_in_without_header = cache_key(None, Some(r#"["x-signature"]"#));
        let unopted = cache_key(None, None);

        assert_eq!(opted_in, opted_in_normalized);
        assert_eq!(opted_in, opted_in_without_header);
        assert_ne!(opted_in_without_header, unopted);
    }

    #[test]
    fn fetch_cache_key_separates_ignore_policy_from_url_query() {
        let base_url = "https://api.example.com/items";
        let mut opted_in_options = FxHashMap::default();
        opted_in_options.insert(
            "cacheKeyIgnoreHeaders".to_string(),
            serde_json::json!(["X-Signature"]).to_string(),
        );
        let opted_in = RequestContext::generate_cache_key(base_url, &opted_in_options);

        let policy_like_query =
            r#"https://api.example.com/items?cacheKeyIgnoreHeaders=["x-signature"]"#;
        let unopted = RequestContext::generate_cache_key(policy_like_query, &FxHashMap::default());

        assert_ne!(opted_in, unopted);
    }

    fn named_fetch_cache_test_options(
        timestamp: &str,
        signature: &str,
        authorization: &str,
        ignored_headers: &[&str],
    ) -> FxHashMap<String, String> {
        let mut options = FxHashMap::default();
        options.insert(
            "headers".to_string(),
            serde_json::json!([
                ["X-Timestamp", timestamp],
                ["X-Signature", signature],
                ["Authorization", authorization]
            ])
            .to_string(),
        );
        options.insert("cacheTTLMs".to_string(), "60000".to_string());
        options.insert(
            "cacheKeyIgnoreHeaders".to_string(),
            serde_json::json!(ignored_headers).to_string(),
        );
        options
    }

    async fn fetch_with_named_headers(
        ctx: &RequestContext,
        url: &str,
        timestamp: &str,
        signature: &str,
        authorization: &str,
        ignored_headers: &[&str],
    ) -> Result<CachedFetchResult, RariError> {
        ctx.fetch_with_cache(
            url,
            named_fetch_cache_test_options(timestamp, signature, authorization, ignored_headers),
        )
        .await
    }

    fn expire_cached_fetch(
        ctx: &RequestContext,
        cache_key: &FetchCacheKey,
        cached_at: Instant,
    ) -> Result<(), Box<dyn Error>> {
        let mut fetch_state = ctx.fetch_cache.state.lock();
        let cached = fetch_state
            .lru
            .get_mut(cache_key)
            .ok_or("the third response should be in the fetch cache")?;
        cached.cached_at = cached_at;
        Ok(())
    }

    fn assert_forwarded_named_fetch_headers(requests: &[HeaderMap]) {
        assert_eq!(requests.len(), 4);
        assert_eq!(
            requests[0].get("x-timestamp").and_then(|v| v.to_str().ok()),
            Some("1700000000")
        );
        assert_eq!(requests[0].get("x-signature").and_then(|v| v.to_str().ok()), Some("aaa"));
        assert_eq!(
            requests[0].get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer first")
        );
        assert_eq!(
            requests[1].get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer second")
        );
        assert_eq!(
            requests[2].get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer first")
        );
        assert_eq!(
            requests[3].get("x-timestamp").and_then(|v| v.to_str().ok()),
            Some("1700000003")
        );
        assert_eq!(requests[3].get("x-signature").and_then(|v| v.to_str().ok()), Some("ddd"));
    }

    #[tokio::test]
    async fn named_fetch_cache_headers_are_forwarded_but_do_not_partition_entries()
    -> Result<(), Box<dyn Error>> {
        let received_requests = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
        let received_requests_for_handler = Arc::clone(&received_requests);
        let app = Router::new().route(
            "/api/v1/market/indices",
            get(move |headers: HeaderMap| {
                let received_requests = Arc::clone(&received_requests_for_handler);
                async move {
                    received_requests.lock().push(headers);
                    "upstream response"
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let url = format!("http://{address}/api/v1/market/indices?test={}", Uuid::new_v4());
        let ctx = RequestContext::new("/test".to_string());

        let first = fetch_with_named_headers(
            &ctx,
            &url,
            "1700000000",
            "aaa",
            "Bearer first",
            &["X-Timestamp", "X-Signature"],
        )
        .await?;
        assert!(!first.was_cached);

        let second = fetch_with_named_headers(
            &ctx,
            &url,
            "1700000001",
            "bbb",
            "Bearer first",
            &["x-timestamp", "x-signature"],
        )
        .await?;
        assert!(
            second.was_cached,
            "fetches that differ only in named headers should share the cached response"
        );

        let third_options = named_fetch_cache_test_options(
            "1700000002",
            "ccc",
            "Bearer second",
            &["X-Timestamp", "X-Signature"],
        );
        let third = ctx.fetch_with_cache(&url, third_options.clone()).await?;
        assert!(!third.was_cached, "an unnamed Authorization header must partition the cache");

        let different_query = format!("{url}&different-query=yes");
        let query_miss = fetch_with_named_headers(
            &ctx,
            &different_query,
            "1700000000",
            "aaa",
            "Bearer first",
            &["X-Timestamp", "X-Signature"],
        )
        .await?;
        assert!(!query_miss.was_cached, "a different query string must partition the cache");

        let cache_key = RequestContext::generate_cache_key(&url, &third_options);
        let expired_at = Instant::now()
            .checked_sub(Duration::from_secs(61))
            .ok_or("monotonic clock is too young to simulate an expired entry")?;
        expire_cached_fetch(&ctx, &cache_key, expired_at)?;
        let expired = fetch_with_named_headers(
            &ctx,
            &url,
            "1700000003",
            "ddd",
            "Bearer second",
            &["x-timestamp", "x-signature"],
        )
        .await?;
        assert!(!expired.was_cached, "an expired cache entry must fetch upstream again");

        assert_forwarded_named_fetch_headers(&received_requests.lock());

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn fetch_cache_separates_opted_and_unopted_requests() -> Result<(), Box<dyn Error>> {
        let received_requests = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
        let received_requests_for_handler = Arc::clone(&received_requests);
        let app = Router::new().route(
            "/",
            get(move |headers: HeaderMap| {
                let received_requests = Arc::clone(&received_requests_for_handler);
                async move {
                    received_requests.lock().push(headers);
                    "upstream response"
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let url = format!("http://{address}/?test={}", Uuid::new_v4());
        let ctx = RequestContext::new("/test".to_string());

        let mut opted_in_options = FxHashMap::default();
        opted_in_options.insert(
            "headers".to_string(),
            serde_json::json!([["X-Signature", "signed"]]).to_string(),
        );
        opted_in_options.insert("cacheTTLMs".to_string(), "60000".to_string());
        opted_in_options.insert(
            "cacheKeyIgnoreHeaders".to_string(),
            serde_json::json!(["X-Signature"]).to_string(),
        );
        let opted_in = ctx.fetch_with_cache(&url, opted_in_options).await?;
        assert!(!opted_in.was_cached);

        let mut unopted_options = FxHashMap::default();
        unopted_options.insert("cacheTTLMs".to_string(), "60000".to_string());
        let unopted = ctx.fetch_with_cache(&url, unopted_options).await?;
        assert!(!unopted.was_cached);

        let requests = received_requests.lock();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].get("x-signature").and_then(|value| value.to_str().ok()),
            Some("signed")
        );
        assert!(requests[1].get("x-signature").is_none());

        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn fetch_cache_does_not_replay_transient_errors_for_ignored_headers()
    -> Result<(), Box<dyn Error>> {
        let received_requests = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
        let received_requests_for_handler = Arc::clone(&received_requests);
        let app = Router::new().route(
            "/",
            get(move |headers: HeaderMap| {
                let received_requests = Arc::clone(&received_requests_for_handler);
                async move {
                    let signature = headers
                        .get("x-signature")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    received_requests.lock().push(headers);
                    if signature == "expired" {
                        (StatusCode::UNAUTHORIZED, "signature rejected")
                    } else if signature == "limited" {
                        (StatusCode::TOO_MANY_REQUESTS, "rate limited")
                    } else {
                        (StatusCode::OK, "upstream response")
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let url = format!("http://{address}/?test={}", Uuid::new_v4());
        let ctx = RequestContext::new("/test".to_string());

        let first = fetch_with_named_headers(
            &ctx,
            &url,
            "1700000000",
            "expired",
            "Bearer same-client",
            &["X-Timestamp", "X-Signature"],
        )
        .await?;
        assert_eq!(first.status, 401);
        assert!(!first.was_cached);

        let next = fetch_with_named_headers(
            &ctx,
            &url,
            "1700000001",
            "rotated",
            "Bearer same-client",
            &["X-Timestamp", "X-Signature"],
        )
        .await?;
        assert_eq!(next.status, 200);
        assert!(!next.was_cached, "an auth failure must not poison the shared entry");

        let limited_url = format!("http://{address}/?test={}", Uuid::new_v4());
        let limited = fetch_with_named_headers(
            &ctx,
            &limited_url,
            "1700000002",
            "limited",
            "Bearer same-client",
            &["X-Timestamp", "X-Signature"],
        )
        .await?;
        assert_eq!(limited.status, 429);

        let recovered = fetch_with_named_headers(
            &ctx,
            &limited_url,
            "1700000003",
            "recovered",
            "Bearer same-client",
            &["X-Timestamp", "X-Signature"],
        )
        .await?;
        assert_eq!(recovered.status, 200);
        assert!(!recovered.was_cached, "a rate limit must not poison the shared entry");

        let requests = received_requests.lock();
        assert_eq!(requests.len(), 4);
        assert_eq!(
            requests[0].get("x-signature").and_then(|value| value.to_str().ok()),
            Some("expired")
        );
        assert_eq!(
            requests[1].get("x-signature").and_then(|value| value.to_str().ok()),
            Some("rotated")
        );
        assert_eq!(
            requests[2].get("x-signature").and_then(|value| value.to_str().ok()),
            Some("limited")
        );
        assert_eq!(
            requests[3].get("x-signature").and_then(|value| value.to_str().ok()),
            Some("recovered")
        );

        server.abort();
        Ok(())
    }

    #[test]
    fn test_fetch_cache_respects_max_bytes() {
        let cache = GlobalFetchCache { state: Mutex::new(FetchLruState::new(10, 8)) };

        put_fetch_cache_entry(
            &cache,
            FetchCacheKey::Legacy("a".into()),
            CachedFetchResult {
                body: Bytes::from("12345"),
                status: 200,
                headers: HeaderMap::new(),
                cached_at: Instant::now(),
                was_cached: false,
                tags: Vec::new(),
            },
        );
        put_fetch_cache_entry(
            &cache,
            FetchCacheKey::Legacy("b".into()),
            CachedFetchResult {
                body: Bytes::from("12345"),
                status: 200,
                headers: HeaderMap::new(),
                cached_at: Instant::now(),
                was_cached: false,
                tags: Vec::new(),
            },
        );

        let guard = cache.state.lock();
        assert_eq!(guard.lru.len(), 1);
        assert!(guard.lru.contains(&FetchCacheKey::Legacy("b".into())));
        assert!(!guard.lru.contains(&FetchCacheKey::Legacy("a".into())));
        assert_eq!(guard.bytes, 5);
    }

    #[test]
    fn test_fetch_cache_rejects_oversized_entry() {
        let cache = GlobalFetchCache { state: Mutex::new(FetchLruState::new(10, 4)) };

        put_fetch_cache_entry(
            &cache,
            FetchCacheKey::Legacy("big".into()),
            CachedFetchResult {
                body: Bytes::from("12345"),
                status: 200,
                headers: HeaderMap::new(),
                cached_at: Instant::now(),
                was_cached: false,
                tags: Vec::new(),
            },
        );

        assert!(cache.state.lock().lru.is_empty());
        assert_eq!(cache.state.lock().bytes, 0);
    }

    #[test]
    fn test_fetch_cache_byte_accounting_on_capacity_eviction() {
        let cache = GlobalFetchCache { state: Mutex::new(FetchLruState::new(2, 10)) };

        let entry = |body: &'static str| CachedFetchResult {
            body: Bytes::from(body),
            status: 200,
            headers: HeaderMap::new(),
            cached_at: Instant::now(),
            was_cached: false,
            tags: Vec::new(),
        };

        put_fetch_cache_entry(&cache, FetchCacheKey::Legacy("a".into()), entry("12345"));
        put_fetch_cache_entry(&cache, FetchCacheKey::Legacy("b".into()), entry("12345"));
        put_fetch_cache_entry(&cache, FetchCacheKey::Legacy("c".into()), entry("12345"));

        let guard = cache.state.lock();
        assert_eq!(guard.lru.len(), 2);
        assert!(!guard.lru.contains(&FetchCacheKey::Legacy("a".into())));
        assert!(guard.lru.contains(&FetchCacheKey::Legacy("b".into())));
        assert!(guard.lru.contains(&FetchCacheKey::Legacy("c".into())));
        assert_eq!(guard.bytes, 10);
    }
}
