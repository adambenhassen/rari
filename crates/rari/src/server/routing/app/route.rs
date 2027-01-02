#![expect(clippy::missing_errors_doc, clippy::too_many_lines)]

use std::{cell::LazyCell, string::String, sync::Arc, time::Instant};

use axum::{
    body,
    body::Body,
    extract::{Extension, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header::CACHE_CONTROL},
    response::Response,
};
use bytes::Bytes;
use rari_error::RariError;
use rustc_hash::FxHashMap;
use tokio::{fs, sync::oneshot};

use super::{
    apply_request_cache_policy, apply_request_no_store,
    cache::{
        can_use_static_fast_cache, decompress_bytes, insert_response_cache_vary_header,
        request_cookie_header, response_cache_key, route_query_params_for_cache, rsc_vary_header,
        should_store_response_cache, static_html_vary_header,
    },
    render::{
        FallbackKeys, RenderOptions, collect_page_metadata, mark_route_not_found_if_signaled,
        render_fallback_html, render_rsc_navigation_streaming, render_with_fallback,
        resolve_not_found_entry, should_use_streaming, wrap_html_with_metadata,
    },
    response_unavailable,
};
#[cfg(feature = "jemalloc")]
use crate::server::metrics_http::{RequestTimer, route_label};
use crate::{
    rendering::layout::{
        ChunkedContentType, LayoutRenderContext, LayoutRenderer, PageData, RenderResult,
        create_layout_context, drain_chunked_stream, is_rari_page_not_found,
        pathname_from_router_state_header, router_state_from_headers,
        shared_layout_paths_for_navigation, tree_from_router_state_header,
    },
    server::{
        ServerState,
        actions::parse_action_form_state_from_cookie,
        cache::{merge_page_cache_tags, response},
        compression::{
            CompressionEncoding, CompressionProfile, compress_body, compress_for_response_cache,
        },
        document::utils::inject_assets_into_html,
        error_response,
        host::{
            types::request::{RenderMode, detect_render_mode},
            utils::{
                self,
                http::{
                    extract_headers, extract_search_params, get_content_type,
                    merge_vary_with_accept,
                },
                path_validation::validate_safe_path,
            },
        },
        middleware::{proxy::SharedCacheBypass, request_context::RequestContext},
        routing::AppRouteMatch,
    },
};

fn can_skip_metadata_validation(
    has_dynamic_metadata: bool,
    request_data_check: &response::RequestDataCheck,
) -> bool {
    !has_dynamic_metadata && request_data_check == &response::RequestDataCheck::NotRequired
}

#[derive(Clone, Copy)]
struct CachedMetadataState<'a> {
    has_dynamic_metadata: bool,
    request_data_check: &'a response::RequestDataCheck,
}

impl<'a> From<&'a response::CacheMetadata> for CachedMetadataState<'a> {
    fn from(metadata: &'a response::CacheMetadata) -> Self {
        Self {
            has_dynamic_metadata: metadata.has_dynamic_metadata,
            request_data_check: &metadata.request_data_check,
        }
    }
}

impl<'a> From<&'a response::PrebuiltResponse> for CachedMetadataState<'a> {
    fn from(prebuilt: &'a response::PrebuiltResponse) -> Self {
        Self {
            has_dynamic_metadata: prebuilt.has_dynamic_metadata,
            request_data_check: &prebuilt.request_data_check,
        }
    }
}

#[derive(Clone, Copy)]
enum CurrentMetadata<'a> {
    Missing,
    Present,
    Serialized(&'a serde_json::Value),
}

#[derive(Clone, Copy)]
enum MetadataOutageState {
    Available,
    UnavailableWithoutPageData,
    UnavailableWithPageData,
}

impl MetadataOutageState {
    fn new(unavailable: bool, page_data_props_present: bool) -> Self {
        match (unavailable, page_data_props_present) {
            (false, _) => Self::Available,
            (true, false) => Self::UnavailableWithoutPageData,
            (true, true) => Self::UnavailableWithPageData,
        }
    }

    fn is_unavailable(self) -> bool {
        !matches!(self, Self::Available)
    }

    fn allows_request_data_exception(self) -> bool {
        matches!(self, Self::UnavailableWithPageData)
    }

    fn allows_cache_hit(self) -> bool {
        !matches!(self, Self::UnavailableWithoutPageData)
    }
}

#[derive(Clone, Copy)]
struct MetadataCacheHitInput<'a> {
    cached_metadata: CachedMetadataState<'a>,
    current_metadata: CurrentMetadata<'a>,
    metadata_uses_request_data: bool,
    outage: MetadataOutageState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MetadataCacheHitDecision {
    Allow,
    Miss,
    RequestDataMismatch,
}

fn metadata_cache_hit_decision(input: MetadataCacheHitInput<'_>) -> MetadataCacheHitDecision {
    if input.metadata_uses_request_data
        && input.cached_metadata.request_data_check == &response::RequestDataCheck::NotRequired
        && !input.outage.allows_request_data_exception()
    {
        return MetadataCacheHitDecision::Miss;
    }
    if can_skip_metadata_validation(
        input.cached_metadata.has_dynamic_metadata,
        input.cached_metadata.request_data_check,
    ) {
        return MetadataCacheHitDecision::Allow;
    }
    if matches!(input.current_metadata, CurrentMetadata::Missing) && !input.outage.is_unavailable()
    {
        return MetadataCacheHitDecision::Miss;
    }
    match (input.cached_metadata.request_data_check, input.current_metadata) {
        (response::RequestDataCheck::NotRequired, _) => {}
        (
            response::RequestDataCheck::Validated(expected_metadata),
            CurrentMetadata::Serialized(current_metadata),
        ) if current_metadata == expected_metadata => {}
        (response::RequestDataCheck::Validated(_), CurrentMetadata::Serialized(_)) => {
            return MetadataCacheHitDecision::RequestDataMismatch;
        }
        (response::RequestDataCheck::Validated(_) | response::RequestDataCheck::Unvalidated, _) => {
            return MetadataCacheHitDecision::Miss;
        }
    }
    if input.outage.allows_cache_hit() {
        MetadataCacheHitDecision::Allow
    } else {
        MetadataCacheHitDecision::Miss
    }
}

async fn metadata_allows_cache_hit(
    state: &ServerState,
    route_match: &AppRouteMatch,
    context: &mut LayoutRenderContext,
    request_context: &Arc<RequestContext>,
    cached_metadata: CachedMetadataState<'_>,
    collected: &mut bool,
) -> bool {
    if can_skip_metadata_validation(
        cached_metadata.has_dynamic_metadata,
        cached_metadata.request_data_check,
    ) {
        return true;
    }
    if !*collected {
        context.metadata =
            collect_page_metadata(state, route_match, context, Some(Arc::clone(request_context)))
                .await;
        *collected = true;
    }
    let mut current_request_metadata = None;
    if let (response::RequestDataCheck::Validated(_), Some(metadata)) =
        (cached_metadata.request_data_check, context.metadata.as_ref())
    {
        match serde_json::to_value(metadata) {
            Ok(metadata) => current_request_metadata = Some(metadata),
            Err(error) => {
                request_context.disable_cache_writes();
                tracing::warn!(
                    %error,
                    "Failed to serialize request-specific metadata while validating response cache hit"
                );
                return false;
            }
        }
    }
    let current_metadata = match (context.metadata.is_some(), current_request_metadata.as_ref()) {
        (false, _) => CurrentMetadata::Missing,
        (true, Some(metadata)) => CurrentMetadata::Serialized(metadata),
        (true, None) => CurrentMetadata::Present,
    };
    match metadata_cache_hit_decision(MetadataCacheHitInput {
        cached_metadata,
        current_metadata,
        metadata_uses_request_data: request_context.metadata_uses_request_data(),
        outage: MetadataOutageState::new(
            request_context.response_unavailable_after().is_some(),
            context.page_data_props.is_some(),
        ),
    }) {
        MetadataCacheHitDecision::Allow => true,
        MetadataCacheHitDecision::Miss => false,
        MetadataCacheHitDecision::RequestDataMismatch => {
            request_context.disable_cache_writes();
            false
        }
    }
}

fn fast_cache_response(
    prebuilt: &response::PrebuiltResponse,
    headers: &HeaderMap,
    accept_encoding: Option<&str>,
) -> Response {
    if let Some(client_etag) = headers.get("if-none-match").and_then(|v| v.to_str().ok())
        && client_etag == prebuilt.etag
    {
        #[expect(
            clippy::expect_used,
            reason = "Response::builder() with valid components never fails"
        )]
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header("etag", &prebuilt.etag)
            .header("vary", static_html_vary_header(None))
            .body(Body::empty())
            .expect("Valid 304 response");
    }

    let encoding = CompressionEncoding::from_accept_encoding(accept_encoding);
    let (body, encoding_header) = prebuilt.body_for(encoding);
    let status = if prebuilt.is_not_found { StatusCode::NOT_FOUND } else { StatusCode::OK };
    let mut builder = Response::builder()
        .status(status)
        .header("content-type", prebuilt.content_type.as_str())
        .header("cache-control", prebuilt.cache_control.as_str())
        .header("etag", &prebuilt.etag)
        .header("vary", static_html_vary_header(None))
        .header("x-cache", "HIT");

    if let Some(enc) = encoding_header {
        builder = builder.header("content-encoding", enc);
    }

    #[expect(clippy::expect_used, reason = "Response::builder() with valid components never fails")]
    builder.body(Body::from(body)).expect("Valid fast-path response")
}

fn cached_request_data_allows_fallback(
    request_data_check: &response::RequestDataCheck,
    metadata_uses_request_data: bool,
) -> bool {
    // Tracked request-data reads in getData and body rendering disable shared-cache reads
    // and writes. Metadata is the exception, but equality does not prove the HTML body
    // is request-independent.
    !metadata_uses_request_data && request_data_check == &response::RequestDataCheck::NotRequired
}

fn cache_control_allows_fallback(cache_control: &str) -> bool {
    let mut is_public = false;
    let mut has_freshness = false;
    let mut directives_allowed = true;
    let scanned = response::scan_cache_control_directives(cache_control, |directive| {
        if !directives_allowed {
            return;
        }
        if directive.name.eq_ignore_ascii_case("public") && directive.value.is_none() {
            is_public = true;
        } else if ["max-age", "s-maxage", "stale-while-revalidate", "stale-if-error"]
            .iter()
            .any(|name| directive.name.eq_ignore_ascii_case(name))
        {
            let Some(seconds) = directive.value.and_then(|value| value.parse::<u64>().ok()) else {
                directives_allowed = false;
                return;
            };
            if (directive.name.eq_ignore_ascii_case("max-age")
                || directive.name.eq_ignore_ascii_case("s-maxage"))
                && seconds > 0
            {
                has_freshness = true;
            }
        } else if ["immutable", "must-revalidate", "proxy-revalidate", "no-transform"]
            .iter()
            .any(|name| directive.name.eq_ignore_ascii_case(name))
        {
            if directive.value.is_some() {
                directives_allowed = false;
            }
        } else {
            directives_allowed = false;
        }
    });
    if scanned.is_none() || !directives_allowed {
        return false;
    }

    is_public || has_freshness
}

fn cached_response_cache_control_allows_fallback(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(CACHE_CONTROL).iter();
    let Some(value) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(cache_control) = value.to_str() else {
        return false;
    };

    cache_control_allows_fallback(cache_control)
}

fn cached_response_allows_fallback(
    cached: &response::CachedResponse,
    request_context: &RequestContext,
    cache_key: &str,
) -> bool {
    if !cached_response_cache_control_allows_fallback(&cached.headers) {
        tracing::debug!(
            cache_key,
            gate = "cache_control",
            "Cached response refused for render-failure fallback"
        );
        return false;
    }
    if !cached_request_data_allows_fallback(
        &cached.metadata.request_data_check,
        request_context.metadata_uses_request_data(),
    ) {
        tracing::debug!(
            cache_key,
            gate = "request_data",
            "Cached response refused for render-failure fallback"
        );
        return false;
    }
    true
}

fn prebuilt_response_allows_fallback(
    cached: &response::PrebuiltResponse,
    request_context: &RequestContext,
    cache_key: &str,
) -> bool {
    if cached.is_not_found {
        tracing::debug!(
            cache_key,
            gate = "not_found",
            "Prebuilt response refused for render-failure fallback"
        );
        return false;
    }
    if !cache_control_allows_fallback(&cached.cache_control) {
        tracing::debug!(
            cache_key,
            gate = "cache_control",
            "Prebuilt response refused for render-failure fallback"
        );
        return false;
    }
    if !cached_request_data_allows_fallback(
        &cached.request_data_check,
        request_context.metadata_uses_request_data(),
    ) {
        tracing::debug!(
            cache_key,
            gate = "request_data",
            "Prebuilt response refused for render-failure fallback"
        );
        return false;
    }
    true
}

fn cached_response_from_prebuilt(
    cached: &response::PrebuiltResponse,
    cache_key: &str,
) -> Option<response::CachedResponse> {
    let cache_control = match HeaderValue::from_str(&cached.cache_control) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(cache_key, %error, "Invalid Cache-Control in prebuilt response; skipping render-failure fallback");
            return None;
        }
    };
    let vary = match HeaderValue::from_str(&static_html_vary_header(None)) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(cache_key, %error, "Invalid Vary header for prebuilt response; skipping render-failure fallback");
            return None;
        }
    };
    let mut headers = HeaderMap::new();
    headers.insert(CACHE_CONTROL, cache_control);
    headers.insert("vary", vary);

    Some(response::CachedResponse {
        body: cached.identity.clone(),
        headers,
        metadata: response::CacheMetadata {
            cached_at: cached.cached_at,
            ttl: response::RouteCachePolicy::max_age_from_cache_control(&cached.cache_control)
                .unwrap_or_else(|| response::RouteCachePolicy::default().ttl),
            etag: Some(cached.etag.clone()),
            tags: cached.tags.clone(),
            has_page_data: cached.has_page_data,
            has_dynamic_metadata: cached.has_dynamic_metadata,
            request_data_check: cached.request_data_check.clone(),
        },
        compressed_zstd: cached.zstd.clone(),
        compressed_br: cached.br.clone(),
        compressed_gzip: cached.gzip.clone(),
    })
}

fn cached_response_from_unchanged_prebuilt(
    static_fast_cache: &response::StaticFastCache,
    fast_cache_key: &str,
    candidate: &Arc<response::PrebuiltResponse>,
    request_context: &RequestContext,
    cache_key: &str,
) -> Option<response::CachedResponse> {
    let Some(current) = static_fast_cache.get(fast_cache_key) else {
        tracing::debug!(
            cache_key,
            gate = "static_fast_cache_candidate",
            "Prebuilt response changed before render-failure fallback"
        );
        return None;
    };
    if !Arc::ptr_eq(candidate, &current) {
        tracing::debug!(
            cache_key,
            gate = "static_fast_cache_candidate",
            "Prebuilt response changed before render-failure fallback"
        );
        return None;
    }
    if !prebuilt_response_allows_fallback(&current, request_context, cache_key) {
        return None;
    }
    cached_response_from_prebuilt(&current, cache_key).filter(response::CachedResponse::is_valid)
}

async fn validated_response_after_render_failure(
    response_cache: &response::ResponseCache,
    cache_key: &str,
    request_context: &RequestContext,
) -> Option<response::CachedResponse> {
    let Some(candidate) = response_cache.candidate(cache_key).await else {
        tracing::debug!(
            cache_key,
            gate = "response_cache_miss",
            "No cached response for render-failure fallback"
        );
        return None;
    };
    if !cached_response_allows_fallback(&candidate.response, request_context, cache_key) {
        return None;
    }

    let Some(cached) = response_cache.validate_candidate(cache_key, candidate).await else {
        tracing::debug!(
            cache_key,
            gate = "response_cache_candidate",
            "Cached response changed before render-failure fallback"
        );
        return None;
    };
    cached_response_allows_fallback(&cached, request_context, cache_key).then_some(cached)
}

pub(super) async fn cached_response_after_render_failure(
    response_cache: &response::ResponseCache,
    static_fast_cache: &response::StaticFastCache,
    cache_key: &str,
    fast_cache_key: Option<&str>,
    request_context: &RequestContext,
) -> Option<response::CachedResponse> {
    // The URL cache key is shared across requests. Reuse only public HTML when both
    // the current request and cached response are independent of request-scoped data.
    if let Some(retry_after) = request_context.response_unavailable_after() {
        tracing::debug!(
            cache_key,
            retry_after,
            gate = "response_unavailable",
            "Cached response refused for render-failure fallback"
        );
        return None;
    }
    if !request_context.response_cache_reads_allowed() {
        tracing::debug!(
            cache_key,
            gate = "response_cache_reads",
            "Cached response refused for render-failure fallback"
        );
        return None;
    }

    let cached = if let Some(cached) =
        validated_response_after_render_failure(response_cache, cache_key, request_context).await
    {
        cached
    } else {
        prebuilt_response_after_render_failure(
            static_fast_cache,
            fast_cache_key,
            request_context,
            cache_key,
        )?
    };

    // Send no-store on both 200 and 304 so downstream caches cannot restart the lifetime.
    request_context.disable_cache_writes();
    Some(cached)
}

fn prebuilt_response_after_render_failure(
    static_fast_cache: &response::StaticFastCache,
    fast_cache_key: Option<&str>,
    request_context: &RequestContext,
    cache_key: &str,
) -> Option<response::CachedResponse> {
    let Some(fast_cache_key) = fast_cache_key else {
        tracing::debug!(
            cache_key,
            gate = "static_fast_cache_key",
            "No static fast-cache key for render-failure fallback"
        );
        return None;
    };
    let Some(candidate) = static_fast_cache.get(fast_cache_key) else {
        tracing::debug!(
            cache_key,
            gate = "static_fast_cache_miss",
            "No prebuilt response for render-failure fallback"
        );
        return None;
    };
    if !prebuilt_response_allows_fallback(&candidate, request_context, cache_key) {
        return None;
    }

    cached_response_from_unchanged_prebuilt(
        static_fast_cache,
        fast_cache_key,
        &candidate,
        request_context,
        cache_key,
    )
}

pub(super) async fn cached_html_response(
    state: &ServerState,
    cache_key: &str,
    cached: response::CachedResponse,
    accept_encoding: Option<&str>,
    client_etag: Option<&str>,
    request_context: &RequestContext,
) -> Response {
    if let (Some(cached_etag), Some(client_etag)) = (&cached.metadata.etag, client_etag)
        && cached_etag == client_etag
    {
        let merged_vary = merge_vary_with_accept(cached.headers.get("vary"));

        #[expect(
            clippy::expect_used,
            reason = "Response::builder() with valid components never fails"
        )]
        return apply_request_cache_policy(
            Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header("etag", cached_etag)
                .header("vary", merged_vary)
                .body(Body::empty())
                .expect("Valid 304 response"),
            request_context,
        );
    }

    let merged_vary = merge_vary_with_accept(cached.headers.get("vary"));
    let encoding = CompressionEncoding::from_accept_encoding(accept_encoding);
    let (body_bytes, actual_encoding) =
        if let Some(pre_compressed) = cached.get_compressed(&encoding) {
            (pre_compressed.clone(), encoding)
        } else if matches!(encoding, CompressionEncoding::Identity) {
            (cached.body.clone(), CompressionEncoding::Identity)
        } else {
            let (compressed, actual_encoding) =
                compress_body(cached.body.clone(), encoding, CompressionProfile::PerRequest).await;
            if !matches!(actual_encoding, CompressionEncoding::Identity)
                && request_context.response_cache_allowed()
            {
                let mut updated = cached.clone();
                match actual_encoding {
                    CompressionEncoding::Zstd => updated.compressed_zstd = Some(compressed.clone()),
                    CompressionEncoding::Brotli => updated.compressed_br = Some(compressed.clone()),
                    CompressionEncoding::Gzip => updated.compressed_gzip = Some(compressed.clone()),
                    CompressionEncoding::Identity => {}
                }
                state.response_cache.update_in_place(cache_key, updated).await;
            }
            (compressed, actual_encoding)
        };

    let mut response_builder = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/html; charset=utf-8")
        .header("vary", merged_vary)
        .header("x-cache", "HIT");

    if let Some(encoding_header) = actual_encoding.as_header_value() {
        response_builder = response_builder.header("content-encoding", encoding_header);
    }

    if let Some(etag) = &cached.metadata.etag {
        response_builder = response_builder.header("etag", etag);
    }

    for (key, value) in &cached.headers {
        if key.as_str() != "vary"
            && key.as_str() != "content-encoding"
            && key.as_str() != "content-length"
            && key.as_str() != "content-type"
            && key.as_str() != "etag"
        {
            response_builder = response_builder.header(key, value);
        }
    }

    #[expect(clippy::expect_used, reason = "Response::builder() with valid components never fails")]
    apply_request_cache_policy(
        response_builder.body(Body::from(body_bytes)).expect("Valid cached response"),
        request_context,
    )
}

fn empty_not_found_response(request_context: &RequestContext) -> Response {
    if let Some(retry_after) = request_context.response_unavailable_after() {
        response_unavailable(Body::empty(), "text/html; charset=utf-8", retry_after)
    } else {
        #[expect(clippy::expect_used, reason = "valid static response")]
        Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(CACHE_CONTROL, "no-store")
            .body(Body::empty())
            .expect("Valid not-found response")
    }
}

#[axum::debug_handler]
#[expect(
    clippy::implicit_hasher,
    reason = "FxHashMap is the specific hasher needed for query params"
)]
pub async fn handle_app_route(
    State(state): State<ServerState>,
    uri: Uri,
    Query(query_params): Query<FxHashMap<String, String>>,
    headers: HeaderMap,
    bypass: Option<Extension<SharedCacheBypass>>,
) -> Result<Response, StatusCode> {
    let bypass_shared_caches = bypass.is_some();
    let path = uri.path();

    if path.len() > 1 {
        let path_without_leading_slash = &path[1..];

        if path_without_leading_slash.contains('.') {
            if let Ok(file_path) =
                validate_safe_path(state.config.public_dir(), path_without_leading_slash).await
                && let Ok(metadata) = fs::metadata(&file_path).await
                && metadata.is_file()
            {
                match fs::read(&file_path).await {
                    Ok(content) => {
                        let content_type = get_content_type(path_without_leading_slash);
                        let cache_control = &state.config.caching.static_files;
                        #[expect(
                            clippy::expect_used,
                            reason = "Response::builder() with valid components never fails"
                        )]
                        return Ok(Response::builder()
                            .header("content-type", content_type)
                            .header("cache-control", cache_control)
                            .body(Body::from(content))
                            .expect("Valid static file response"));
                    }
                    Err(e) => {
                        tracing::error!(
                            "Failed to read static file {}: {}",
                            file_path.display(),
                            e
                        );
                    }
                }
            }

            if state.config.is_development()
                && let Some(icon) = state
                    .app_icons
                    .iter()
                    .find(|icon| icon.url.trim_start_matches('/') == path_without_leading_slash)
            {
                let app_dir = state.project_root.join("src").join("app");
                if let Ok(file_path) = validate_safe_path(&app_dir, &icon.file_path).await
                    && let Ok(metadata) = fs::metadata(&file_path).await
                    && metadata.is_file()
                {
                    match fs::read(&file_path).await {
                        Ok(content) => {
                            let cache_control = &state.config.caching.static_files;
                            #[expect(
                                clippy::expect_used,
                                reason = "Response::builder() with valid components never fails"
                            )]
                            return Ok(Response::builder()
                                .header("content-type", icon.content_type.as_str())
                                .header("cache-control", cache_control)
                                .body(Body::from(content))
                                .expect("Valid app icon response"));
                        }
                        Err(e) => {
                            tracing::error!(
                                "Failed to read app icon {}: {}",
                                file_path.display(),
                                e
                            );
                        }
                    }
                }
            }
        }
    }

    let warmup_publication_in_progress = state.warmup_generations.record_activity(path);

    let render_mode = detect_render_mode(&headers);
    let accept_encoding = headers.get("accept-encoding").and_then(|v| v.to_str().ok());

    let cookie_header = request_cookie_header(&headers);
    let query_params_for_cache = route_query_params_for_cache(&query_params);
    let query_params_ref = query_params_for_cache.as_ref();

    // Pages without getData can return before route matching and context setup.
    let mut deferred_fast_key = None;
    if !bypass_shared_caches
        && !warmup_publication_in_progress
        && matches!(render_mode, RenderMode::Ssr)
        && can_use_static_fast_cache(cookie_header)
    {
        let fast_key =
            response::ResponseCache::generate_static_fast_cache_key(path, query_params_ref, None);

        if let Some(prebuilt) = state.static_fast_cache.get(&fast_key) {
            if prebuilt.can_use_fast_cache() {
                return Ok(fast_cache_response(&prebuilt, &headers, accept_encoding));
            }
            deferred_fast_key = Some(fast_key);
        }
    }

    let Some(app_router) = &state.app_router else {
        tracing::error!(
            "App router not initialized - routes.json may be missing or invalid. Path: {}",
            path
        );
        return Err(StatusCode::NOT_FOUND);
    };

    let mut route_match = match app_router.match_route(path) {
        Ok(m) => m,
        Err(_) => match app_router.create_not_found_match(path) {
            Some(not_found_match) => not_found_match,
            None => return Err(StatusCode::NOT_FOUND),
        },
    };

    #[cfg(feature = "jemalloc")]
    let _request_timer =
        RequestTimer::start(route_label(&route_match.route.path, route_match.not_found.is_some()));

    let request_context = Arc::new(
        RequestContext::new(path.to_string())
            .with_http_headers(extract_headers(&headers))
            .with_action_form_state(parse_action_form_state_from_cookie(request_cookie_header(
                &headers,
            ))),
    );
    if warmup_publication_in_progress {
        request_context.disable_cache_writes();
    }
    // The proxy overwrites Cache-Control on the way out, so the `no-store` this implies
    // never reaches the client.
    if bypass_shared_caches {
        request_context.disable_cache_reads_and_writes();
    }

    let search_params = extract_search_params(query_params_for_cache.clone().unwrap_or_default());

    let request_headers = extract_headers(&headers);

    let mut context = create_layout_context(
        route_match.params.clone(),
        search_params.clone(),
        request_headers,
        route_match.pathname.clone(),
    );
    context.template_navigation_id = utils::http::parse_navigation_id(&context.headers);

    if matches!(render_mode, RenderMode::RscNavigation)
        && context.template_navigation_id.is_some()
        && let Some(state_header) = router_state_from_headers(&context.headers)
        && let Some(from_pathname) = pathname_from_router_state_header(&state_header)
    {
        let client_tree = tree_from_router_state_header(&state_header);
        context.reuse_layout_paths = shared_layout_paths_for_navigation(
            app_router,
            &from_pathname,
            &context.pathname,
            client_tree.as_ref(),
        );
    }

    let layout_renderer = LayoutRenderer::with_shared_cache(
        Arc::clone(&state.renderer),
        Arc::clone(&state.layout_html_cache),
    );

    // Not `path`: the router also trims it, so only the matched pathname names the rendered page.
    let policy_path = route_match.pathname.clone();
    let route_cache_control =
        LazyCell::new(|| state.config.get_cache_control_for_route(&policy_path));
    let lookup_key = match render_mode {
        RenderMode::Ssr => Some(response_cache_key(path, query_params_ref, None, cookie_header)),
        RenderMode::RscNavigation
            if !should_use_streaming(&route_match, &state.config)
                && context.template_navigation_id.is_none()
                // Older RSC entries have no Cache-Control field to check on read.
                && response::allows_shared_cache(&route_cache_control) =>
        {
            Some(response_cache_key(path, query_params_ref, Some("rsc"), cookie_header))
        }
        _ => None,
    };
    let mut candidate = if !warmup_publication_in_progress
        && request_context.response_cache_reads_allowed()
        && deferred_fast_key.is_none()
        && route_match.not_found.is_none()
    {
        if let Some(key) = lookup_key.as_deref() {
            Some(state.response_cache.candidate(key).await)
        } else {
            None
        }
    } else {
        None
    };
    let known_no_page_data = candidate
        .as_ref()
        .and_then(Option::as_ref)
        .is_some_and(|entry| entry.is_guarded() && !entry.response.metadata.has_page_data);
    let mut has_page_data = !known_no_page_data;
    if route_match.not_found.is_none() && !known_no_page_data {
        match layout_renderer
            .get_page_data(&route_match, &context, Arc::clone(&request_context))
            .await
        {
            Ok(page_data) => match page_data {
                PageData::Missing => has_page_data = false,
                PageData::Failed(error) => {
                    request_context.disable_cache_writes();
                    tracing::error!(
                        "getData failed for route '{}': {}; skipping render cache writes",
                        route_match.route.path,
                        error,
                    );
                }
                PageData::NotFound => {
                    let has_response_cache_entry = if candidate.is_some() {
                        candidate.as_ref().is_some_and(Option::is_some)
                    } else if !bypass_shared_caches && let Some(key) = lookup_key.as_deref() {
                        state.response_cache.candidate(key).await.is_some()
                    } else {
                        false
                    };
                    let has_cached_entry = has_response_cache_entry
                        || deferred_fast_key
                            .as_deref()
                            .is_some_and(|key| state.static_fast_cache.get(key).is_some());
                    if has_cached_entry {
                        request_context.clear_response_unavailable();
                    }
                    request_context.disable_cache_writes();
                    if let Some(not_found_entry) = resolve_not_found_entry(app_router, &route_match)
                    {
                        route_match.not_found = Some(not_found_entry);
                    } else {
                        return Ok(empty_not_found_response(&request_context));
                    }
                }
                PageData::Found(props) => context.page_data_props = props,
            },
            Err(e) => {
                request_context.disable_cache_writes();
                tracing::error!(
                    "Failed to get page data for route '{}': {}",
                    route_match.route.path,
                    e
                );
            }
        }
    }

    let mut metadata_collected = false;
    if route_match.not_found.is_none()
        && request_context.response_unavailable_after().is_none()
        && request_context.response_cache_reads_allowed()
        && let Some(fast_key) = deferred_fast_key.as_deref()
        && let Some(prebuilt) = state.static_fast_cache.get(fast_key)
    {
        let metadata_state = CachedMetadataState::from(prebuilt.as_ref());
        if metadata_allows_cache_hit(
            &state,
            &route_match,
            &mut context,
            &request_context,
            metadata_state,
            &mut metadata_collected,
        )
        .await
            && request_context.response_cache_reads_allowed()
            && let Some(current) = state.static_fast_cache.get(fast_key)
            && Arc::ptr_eq(&prebuilt, &current)
        {
            return Ok(apply_request_cache_policy(
                fast_cache_response(&current, &headers, accept_encoding),
                &request_context,
            ));
        }
    }

    match render_mode {
        RenderMode::RscNavigation => {
            let route_cache_control = *route_cache_control;
            let mut has_private_directive = false;
            let directives_valid =
                response::scan_cache_control_directives(route_cache_control, |directive| {
                    has_private_directive |= directive.name.eq_ignore_ascii_case("private");
                })
                .is_some();
            let private_header = (directives_valid && has_private_directive)
                .then(|| HeaderValue::from_str(route_cache_control))
                .transpose()
                .map_err(|error| {
                    tracing::error!(key = %path, %error, "Invalid private Cache-Control header");
                    StatusCode::INTERNAL_SERVER_ERROR
                })?;
            let use_streaming = should_use_streaming(&route_match, &state.config);

            if use_streaming {
                if !metadata_collected {
                    context.metadata = collect_page_metadata(
                        &state,
                        &route_match,
                        &context,
                        Some(Arc::clone(&request_context)),
                    )
                    .await;
                }

                let mut response = render_rsc_navigation_streaming(
                    Arc::new(state),
                    route_match,
                    context,
                    accept_encoding,
                    Arc::clone(&request_context),
                )
                .await?;
                if response.status() == StatusCode::OK
                    && let Some(value) = private_header
                {
                    response.headers_mut().insert(CACHE_CONTROL, value);
                }
                return Ok(apply_request_cache_policy(response, &request_context));
            }
            let cache_key = response_cache_key(path, query_params_ref, Some("rsc"), cookie_header);

            let cached = if route_match.not_found.is_none()
                && !warmup_publication_in_progress
                && request_context.response_unavailable_after().is_none()
                && request_context.response_cache_reads_allowed()
                && lookup_key.is_some()
            {
                let entry = match candidate.take() {
                    Some(entry) => entry,
                    None => state.response_cache.candidate(&cache_key).await,
                };
                let allowed = if let Some(entry) = entry.as_ref() {
                    ((entry.is_guarded()
                        && can_skip_metadata_validation(
                            entry.response.metadata.has_dynamic_metadata,
                            &entry.response.metadata.request_data_check,
                        ))
                        || metadata_allows_cache_hit(
                            &state,
                            &route_match,
                            &mut context,
                            &request_context,
                            CachedMetadataState::from(&entry.response.metadata),
                            &mut metadata_collected,
                        )
                        .await)
                        && request_context.response_cache_reads_allowed()
                } else {
                    false
                };
                let cached = if allowed {
                    if let Some(entry) = entry {
                        state.response_cache.validate_candidate(&cache_key, entry).await
                    } else {
                        None
                    }
                } else {
                    None
                };
                state.response_cache.record_lookup(cached.is_some());
                cached
            } else {
                None
            };
            if let Some(cached) = cached {
                let merged_vary = merge_vary_with_accept(cached.headers.get("vary"));

                let mut response_builder = Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/x-component")
                    .header("vary", merged_vary)
                    .header("x-cache", "HIT");

                for (key, value) in &cached.headers {
                    if key.as_str() != "vary" {
                        response_builder = response_builder.header(key, value);
                    }
                }

                #[expect(
                    clippy::expect_used,
                    reason = "Response::builder() with valid components never fails"
                )]
                return Ok(apply_request_cache_policy(
                    response_builder
                        .body(Body::from(cached.body))
                        .expect("Valid cached RSC response"),
                    &request_context,
                ));
            }

            if !metadata_collected {
                context.metadata = collect_page_metadata(
                    &state,
                    &route_match,
                    &context,
                    Some(Arc::clone(&request_context)),
                )
                .await;
            }

            let rsc_result = layout_renderer
                .render_route(&route_match, &context, Some(Arc::clone(&request_context)))
                .await;

            let rsc_flight_protocol = match rsc_result {
                Ok(payload) => payload,
                Err(e) => {
                    if let Some(app_router) = state.app_router.as_ref()
                        && mark_route_not_found_if_signaled(&e, &mut route_match, app_router)
                    {
                        context.metadata = collect_page_metadata(
                            &state,
                            &route_match,
                            &context,
                            Some(Arc::clone(&request_context)),
                        )
                        .await;
                        match layout_renderer
                            .render_route(
                                &route_match,
                                &context,
                                Some(Arc::clone(&request_context)),
                            )
                            .await
                        {
                            Ok(payload) => payload,
                            Err(retry_err) => {
                                tracing::error!("Failed to render RSC: {}", retry_err);
                                return Err(error_response::status(&retry_err));
                            }
                        }
                    } else {
                        tracing::error!("Failed to render RSC: {}", e);
                        return Err(error_response::status(&e));
                    }
                }
            };

            if let Some(retry_after) = request_context.response_unavailable_after() {
                return Ok(response_unavailable(
                    Body::from(rsc_flight_protocol),
                    "text/x-component",
                    retry_after,
                ));
            }

            {
                let status_code = if route_match.not_found.is_some() {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::OK
                };

                let router_state_sensitive = context.template_navigation_id.is_some()
                    || !context.reuse_layout_paths.is_empty();

                let mut response_builder = Response::builder()
                    .status(status_code)
                    .header("content-type", "text/x-component")
                    .header("vary", rsc_vary_header(cookie_header, router_state_sensitive))
                    .header("x-cache", "MISS");

                let mut cache_headers = HeaderMap::new();

                if let Some(ref metadata) = context.metadata
                    && let Ok(metadata_json) = serde_json::to_string(metadata)
                {
                    let encoded_metadata = urlencoding::encode(&metadata_json);
                    response_builder =
                        response_builder.header("x-rari-metadata", encoded_metadata.as_ref());
                    if let Ok(header_value) = encoded_metadata.as_ref().parse() {
                        cache_headers.insert("x-rari-metadata", header_value);
                    }
                }

                if let Some(value) = private_header {
                    response_builder = response_builder.header(CACHE_CONTROL, value);
                }
                let cache_policy =
                    response::RouteCachePolicy::from_cache_control(route_cache_control, path);

                let request_data_check =
                    response::request_data_check(&request_context, context.metadata.as_ref());
                let can_cache_rsc = !router_state_sensitive
                    && route_match.not_found.is_none()
                    && request_context.response_cache_allowed()
                    && should_store_response_cache(&state, &cache_policy).await;
                if can_cache_rsc {
                    let response_cache_tags =
                        merge_page_cache_tags(&state, cache_policy.tags.clone()).await;
                    if cookie_header.is_some() {
                        insert_response_cache_vary_header(&mut cache_headers, cookie_header, false);
                    }
                    let cached_response = response::CachedResponse {
                        body: Bytes::from(rsc_flight_protocol.clone()),
                        headers: cache_headers,
                        metadata: response::CacheMetadata {
                            cached_at: Instant::now(),
                            ttl: cache_policy.ttl,
                            etag: None,
                            tags: response_cache_tags,
                            has_page_data,
                            has_dynamic_metadata: request_context.has_dynamic_metadata(),
                            request_data_check,
                        },
                        compressed_zstd: None,
                        compressed_br: None,
                        compressed_gzip: None,
                    };

                    state
                        .response_cache
                        .set_for_request(cache_key, cached_response, &request_context)
                        .await;
                }

                #[expect(
                    clippy::expect_used,
                    reason = "Response::builder() with valid components never fails"
                )]
                Ok(apply_request_cache_policy(
                    response_builder
                        .body(Body::from(rsc_flight_protocol))
                        .expect("Valid RSC response"),
                    &request_context,
                ))
            }
        }
        RenderMode::Ssr => {
            let cache_key = response_cache_key(path, query_params_ref, None, cookie_header);

            let client_etag = headers.get("if-none-match").and_then(|v| v.to_str().ok());

            let cached = if route_match.not_found.is_none()
                && !warmup_publication_in_progress
                && request_context.response_unavailable_after().is_none()
                && request_context.response_cache_reads_allowed()
            {
                let entry = match candidate.take() {
                    Some(entry) => entry,
                    None => state.response_cache.candidate(&cache_key).await,
                };
                let allowed = if let Some(entry) = entry.as_ref() {
                    ((entry.is_guarded()
                        && can_skip_metadata_validation(
                            entry.response.metadata.has_dynamic_metadata,
                            &entry.response.metadata.request_data_check,
                        ))
                        || metadata_allows_cache_hit(
                            &state,
                            &route_match,
                            &mut context,
                            &request_context,
                            CachedMetadataState::from(&entry.response.metadata),
                            &mut metadata_collected,
                        )
                        .await)
                        && request_context.response_cache_reads_allowed()
                } else {
                    false
                };
                let cached = if allowed {
                    if let Some(entry) = entry {
                        state.response_cache.validate_candidate(&cache_key, entry).await
                    } else {
                        None
                    }
                } else {
                    None
                };
                state.response_cache.record_lookup(cached.is_some());
                cached
            } else {
                None
            };
            if let Some(cached) = cached {
                return Ok(cached_html_response(
                    &state,
                    &cache_key,
                    cached,
                    accept_encoding,
                    client_etag,
                    &request_context,
                )
                .await);
            }

            let use_streaming = should_use_streaming(&route_match, &state.config);

            if use_streaming {
                let (metadata_tx, metadata_rx) = oneshot::channel();
                let metadata_state = state.clone();
                let metadata_route_match = route_match.clone();
                let metadata_context = context.clone();
                let metadata_request_context = Arc::clone(&request_context);
                let metadata_task = tokio::spawn(async move {
                    let metadata = if metadata_collected {
                        metadata_context.metadata.clone()
                    } else {
                        collect_page_metadata(
                            &metadata_state,
                            &metadata_route_match,
                            &metadata_context,
                            Some(metadata_request_context),
                        )
                        .await
                    };
                    let _ = metadata_tx.send(metadata.clone());
                    metadata
                });

                let fallback = (!warmup_publication_in_progress).then(|| FallbackKeys {
                    cache_key: cache_key.clone(),
                    fast_cache_key: deferred_fast_key.clone(),
                });
                let response_result = Box::pin(render_with_fallback(
                    Arc::new(state.clone()),
                    route_match.clone(),
                    context.clone(),
                    RenderOptions {
                        accept_encoding,
                        request_context: Arc::clone(&request_context),
                        fallback,
                        client_etag,
                    },
                    Some(metadata_rx),
                ))
                .await;
                let metadata = metadata_task.await.map_err(|error| {
                    tracing::error!("Streaming metadata task failed: {error}");
                    StatusCode::INTERNAL_SERVER_ERROR
                })?;
                context.metadata = metadata;
                let mut response = response_result?;
                if let Some(retry_after) = request_context.response_unavailable_after() {
                    *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                    response
                        .headers_mut()
                        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
                        response.headers_mut().insert("retry-after", value);
                    }
                }
                let response = apply_request_no_store(response, &request_context);

                if response.status() == StatusCode::OK
                    && response.headers().get("x-cache").is_none_or(|value| value != "HIT")
                    && let Some(render_mode) = response.headers().get("x-render-mode")
                    && render_mode == "static"
                {
                    let (parts, body) = response.into_parts();
                    let body_bytes = body::to_bytes(body, usize::MAX).await.map_err(|e| {
                        tracing::error!("Failed to read response body for cache: {}", e);
                        error_response::status(&RariError::internal(format!(
                            "Failed to read response body for cache: {e}"
                        )))
                    })?;

                    let cache_policy = response::RouteCachePolicy::from_headers(
                        &parts.headers,
                        path,
                        state.response_cache.config.default_ttl,
                    );

                    let request_data_check =
                        response::request_data_check(&request_context, context.metadata.as_ref());
                    if request_context.response_cache_allowed()
                        && should_store_response_cache(&state, &cache_policy).await
                    {
                        let response_encoding = parts
                            .headers
                            .get("content-encoding")
                            .and_then(|v| v.to_str().ok())
                            .map(|enc| match enc {
                                "gzip" => CompressionEncoding::Gzip,
                                "br" => CompressionEncoding::Brotli,
                                "zstd" => CompressionEncoding::Zstd,
                                _ => CompressionEncoding::Identity,
                            })
                            .unwrap_or(CompressionEncoding::Identity);

                        let (raw_body, compressed_gzip, compressed_br, compressed_zstd) =
                            if matches!(response_encoding, CompressionEncoding::Identity) {
                                (body_bytes.clone(), None, None, None)
                            } else {
                                let decompressed =
                                    decompress_bytes(&body_bytes, response_encoding).await;
                                match decompressed {
                                    Ok(raw) => {
                                        let compressed_variant = body_bytes.clone();
                                        let (gzip, br, zstd) = match response_encoding {
                                            CompressionEncoding::Gzip => {
                                                (Some(compressed_variant), None, None)
                                            }
                                            CompressionEncoding::Brotli => {
                                                (None, Some(compressed_variant), None)
                                            }
                                            CompressionEncoding::Zstd => {
                                                (None, None, Some(compressed_variant))
                                            }
                                            CompressionEncoding::Identity => (None, None, None),
                                        };
                                        (raw, gzip, br, zstd)
                                    }
                                    Err(_) => (body_bytes.clone(), None, None, None),
                                }
                            };

                        let etag = response::ResponseCache::generate_etag(&raw_body);
                        let mut response_headers = HeaderMap::new();
                        for (key, value) in &parts.headers {
                            if key.as_str() != "content-encoding"
                                && key.as_str() != "content-length"
                            {
                                response_headers.insert(key.clone(), value.clone());
                            }
                        }
                        insert_response_cache_vary_header(
                            &mut response_headers,
                            cookie_header,
                            true,
                        );

                        let merged_tags =
                            merge_page_cache_tags(&state, cache_policy.tags.clone()).await;

                        let cached_response = response::CachedResponse {
                            body: raw_body,
                            headers: response_headers,
                            metadata: response::CacheMetadata {
                                cached_at: Instant::now(),
                                ttl: cache_policy.ttl,
                                etag: Some(etag.clone()),
                                tags: merged_tags,
                                has_page_data,
                                has_dynamic_metadata: request_context.has_dynamic_metadata(),
                                request_data_check,
                            },
                            compressed_zstd,
                            compressed_br,
                            compressed_gzip,
                        };

                        state
                            .response_cache
                            .set_for_request(cache_key.clone(), cached_response, &request_context)
                            .await;

                        let merged_vary = static_html_vary_header(cookie_header);

                        let mut response_builder = Response::builder().status(parts.status);

                        for (key, value) in &parts.headers {
                            if key.as_str() != "vary" {
                                response_builder = response_builder.header(key, value);
                            }
                        }

                        #[expect(
                            clippy::expect_used,
                            reason = "Response::builder() with valid components never fails"
                        )]
                        return Ok(apply_request_cache_policy(
                            response_builder
                                .header("etag", etag)
                                .header("vary", merged_vary)
                                .header("x-cache", "MISS")
                                .body(Body::from(body_bytes))
                                .expect("Valid response"),
                            &request_context,
                        ));
                    }

                    return Ok(apply_request_cache_policy(
                        Response::from_parts(parts, Body::from(body_bytes)),
                        &request_context,
                    ));
                }

                return Ok(apply_request_cache_policy(response, &request_context));
            }

            if !metadata_collected {
                context.metadata = collect_page_metadata(
                    &state,
                    &route_match,
                    &context,
                    Some(Arc::clone(&request_context)),
                )
                .await;
            }

            let render_result = match layout_renderer
                .render_route_with_streaming(
                    &route_match,
                    &context,
                    state.config.get_cache_control_for_route(&context.pathname),
                    Some(Arc::clone(&request_context)),
                    false,
                    None,
                )
                .await
            {
                Ok(result) => result,
                Err(e) => {
                    if let Some(app_router) = state.app_router.as_ref()
                        && mark_route_not_found_if_signaled(&e, &mut route_match, app_router)
                    {
                        context.metadata = collect_page_metadata(
                            &state,
                            &route_match,
                            &context,
                            Some(Arc::clone(&request_context)),
                        )
                        .await;
                        match layout_renderer
                            .render_route_with_streaming(
                                &route_match,
                                &context,
                                state.config.get_cache_control_for_route(&context.pathname),
                                Some(Arc::clone(&request_context)),
                                false,
                                None,
                            )
                            .await
                        {
                            Ok(result) => result,
                            Err(retry_err) => {
                                tracing::error!(
                                    "Direct HTML rendering failed after not-found retry: {}",
                                    retry_err
                                );
                                return render_fallback_html(
                                    &state,
                                    route_match.not_found.is_some()
                                        || is_rari_page_not_found(&retry_err),
                                    &request_context,
                                )
                                .await;
                            }
                        }
                    } else {
                        if !warmup_publication_in_progress
                            && route_match.not_found.is_none()
                            && !is_rari_page_not_found(&e)
                            && let Some(cached) = cached_response_after_render_failure(
                                &state.response_cache,
                                &state.static_fast_cache,
                                &cache_key,
                                deferred_fast_key.as_deref(),
                                &request_context,
                            )
                            .await
                        {
                            tracing::error!(
                                cache_key = %cache_key,
                                error = %e,
                                "Direct HTML rendering failed; serving cached HTML"
                            );
                            return Ok(cached_html_response(
                                &state,
                                &cache_key,
                                cached,
                                accept_encoding,
                                client_etag,
                                &request_context,
                            )
                            .await);
                        }
                        tracing::error!(
                            "Direct HTML rendering failed: {}, falling back to shell",
                            e
                        );
                        return render_fallback_html(
                            &state,
                            route_match.not_found.is_some() || is_rari_page_not_found(&e),
                            &request_context,
                        )
                        .await;
                    }
                }
            };

            let cache_control_value = if request_context.must_send_no_store() {
                "no-store"
            } else {
                *route_cache_control
            };
            let cache_policy =
                response::RouteCachePolicy::from_cache_control(cache_control_value, path);
            let mut for_response_cache = should_store_response_cache(&state, &cache_policy).await;
            if route_match.not_found.is_some() {
                for_response_cache = false;
            }

            let (final_html, etag) = match render_result {
                RenderResult::Static(html_content) => {
                    let html_with_assets =
                        match inject_assets_into_html(&html_content, &state.config).await {
                            Ok(html) => html,
                            Err(e) => {
                                tracing::error!("Failed to inject assets into HTML: {}", e);
                                html_content
                            }
                        };

                    let final_html = wrap_html_with_metadata(html_with_assets, &state);

                    let etag = response::ResponseCache::generate_etag(final_html.as_bytes());

                    (final_html, etag)
                }
                RenderResult::Chunked {
                    content_type: ChunkedContentType::Html,
                    shell,
                    closing,
                    mut chunks,
                } => {
                    let html = match drain_chunked_stream(shell, closing, &mut chunks).await {
                        Ok(html) => html,
                        Err(error) => {
                            tracing::error!(
                                "Failed to drain chunked HTML stream for build cache: {error}"
                            );
                            return render_fallback_html(
                                &state,
                                route_match.not_found.is_some(),
                                &request_context,
                            )
                            .await;
                        }
                    };
                    let final_html = wrap_html_with_metadata(html, &state);
                    let etag = response::ResponseCache::generate_etag(final_html.as_bytes());
                    (final_html, etag)
                }
                RenderResult::StaticBinary(_bytes) => {
                    tracing::error!("StaticBinary not supported in build mode");
                    return render_fallback_html(
                        &state,
                        route_match.not_found.is_some(),
                        &request_context,
                    )
                    .await;
                }
                RenderResult::Chunked { content_type: ChunkedContentType::RscFlight, .. } => {
                    tracing::error!(
                        "RSC chunked render not supported in build mode HTML rendering"
                    );
                    return render_fallback_html(
                        &state,
                        route_match.not_found.is_some(),
                        &request_context,
                    )
                    .await;
                }
            };

            let status_code = if route_match.not_found.is_some() {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            };

            let mut response_builder = Response::builder()
                .status(status_code)
                .header("content-type", "text/html; charset=utf-8")
                .header("etag", &etag)
                .header("vary", static_html_vary_header(cookie_header))
                .header("x-cache", "MISS");

            let mut response_headers = HeaderMap::new();

            response_builder = response_builder.header("cache-control", cache_control_value);
            if let Ok(header_value) = HeaderValue::from_str(cache_control_value) {
                response_headers.insert(CACHE_CONTROL, header_value);
            }
            insert_response_cache_vary_header(&mut response_headers, cookie_header, true);

            // One refcounted buffer serves the response cache, the fast
            // cache, and the response body, the page was previously cloned
            // in full for the cache and again for the body.
            let final_html = Bytes::from(final_html);
            let encoding = CompressionEncoding::from_accept_encoding(accept_encoding);
            let mut response_body: Option<(Bytes, CompressionEncoding)> = None;

            if let Some(retry_after) = request_context.response_unavailable_after() {
                return Ok(response_unavailable(
                    Body::from(final_html),
                    "text/html; charset=utf-8",
                    retry_after,
                ));
            }

            if for_response_cache && request_context.response_cache_allowed() {
                let response_cache_tags =
                    merge_page_cache_tags(&state, cache_policy.tags.clone()).await;
                let body_bytes = final_html.clone();

                let (compressed_gzip, compressed_zstd, compressed_br) =
                    compress_for_response_cache(body_bytes.clone()).await;

                let for_client = match encoding {
                    CompressionEncoding::Gzip => compressed_gzip.as_ref(),
                    CompressionEncoding::Zstd => compressed_zstd.as_ref(),
                    CompressionEncoding::Brotli => compressed_br.as_ref(),
                    CompressionEncoding::Identity => None,
                };
                response_body = Some(match for_client {
                    Some(bytes) => (bytes.clone(), encoding),
                    None => (body_bytes.clone(), CompressionEncoding::Identity),
                });

                let request_data_check =
                    response::request_data_check(&request_context, context.metadata.as_ref());
                if can_use_static_fast_cache(cookie_header)
                    && request_context.response_cache_allowed()
                {
                    let fast_key = response::ResponseCache::generate_static_fast_cache_key(
                        path,
                        query_params_ref,
                        None,
                    );
                    response::insert_static_fast_cache(
                        &state.static_fast_cache,
                        &fast_key,
                        Arc::new(response::PrebuiltResponse {
                            identity: body_bytes.clone(),
                            gzip: compressed_gzip.clone(),
                            br: compressed_br.clone(),
                            zstd: compressed_zstd.clone(),
                            etag: etag.clone(),
                            content_type: "text/html; charset=utf-8".to_string(),
                            cache_control: cache_control_value.to_string(),
                            is_not_found: route_match.not_found.is_some(),
                            has_page_data,
                            has_dynamic_metadata: request_context.has_dynamic_metadata(),
                            request_data_check: request_data_check.clone(),
                            tags: response_cache_tags.clone(),
                            cached_at: Instant::now(),
                            route: None,
                        }),
                        state.response_cache.config.max_entries,
                    );
                }

                let cached_response = response::CachedResponse {
                    body: body_bytes,
                    headers: response_headers,
                    metadata: response::CacheMetadata {
                        cached_at: Instant::now(),
                        ttl: cache_policy.ttl,
                        etag: Some(etag.clone()),
                        tags: response_cache_tags,
                        has_page_data,
                        has_dynamic_metadata: request_context.has_dynamic_metadata(),
                        request_data_check,
                    },
                    compressed_zstd,
                    compressed_br,
                    compressed_gzip,
                };

                state
                    .response_cache
                    .set_for_request(cache_key, cached_response, &request_context)
                    .await;
            }

            {
                let (body_bytes, actual_encoding) = match response_body {
                    Some(prepared) => prepared,
                    None => {
                        compress_body(final_html, encoding, CompressionProfile::PerRequest).await
                    }
                };

                if let Some(encoding_header) = actual_encoding.as_header_value() {
                    response_builder = response_builder.header("content-encoding", encoding_header);
                }

                #[expect(
                    clippy::expect_used,
                    reason = "Response::builder() with valid components never fails"
                )]
                Ok(apply_request_cache_policy(
                    response_builder.body(Body::from(body_bytes)).expect("Valid HTML response"),
                    &request_context,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Instant,
    };

    use axum::{
        body::to_bytes,
        extract::Extension,
        http::{HeaderMap, HeaderValue, StatusCode, header::CACHE_CONTROL},
        response::Response,
    };
    use rustc_hash::FxHashMap;

    use super::{
        CachedMetadataState, CurrentMetadata, MetadataCacheHitDecision, MetadataCacheHitInput,
        MetadataOutageState, RequestContext, cached_request_data_allows_fallback,
        cached_response_after_render_failure, cached_response_cache_control_allows_fallback,
        cached_response_from_unchanged_prebuilt, can_skip_metadata_validation,
        metadata_cache_hit_decision, response_cache_key,
    };
    use crate::server::{
        cache::{
            handler::{CacheError, CacheHandler, SetOutcome},
            response::{self, CacheConfig, RequestDataCheck, ResponseCache, StaticFastCache},
        },
        middleware::proxy::SharedCacheBypass,
    };

    #[derive(Debug)]
    struct ReplaceOnSecondReadHandler {
        reads: AtomicUsize,
        candidate: Vec<u8>,
        replacement: Vec<u8>,
    }

    #[async_trait::async_trait]
    impl CacheHandler for ReplaceOnSecondReadHandler {
        async fn get(&self, _key: &str) -> Result<Option<Vec<u8>>, CacheError> {
            let bytes = match self.reads.fetch_add(1, Ordering::Relaxed) {
                0 => &self.candidate,
                _ => &self.replacement,
            };
            Ok(Some(bytes.clone()))
        }

        async fn set(
            &self,
            _key: &str,
            _value: Vec<u8>,
            _ttl_secs: u64,
        ) -> Result<SetOutcome, CacheError> {
            Ok(SetOutcome::default())
        }

        async fn set_with_tags(
            &self,
            _key: &str,
            _value: Vec<u8>,
            _ttl_secs: u64,
            _tags: &[String],
        ) -> Result<SetOutcome, CacheError> {
            Ok(SetOutcome::default())
        }

        async fn invalidate(&self, _key: &str) -> Result<bool, CacheError> {
            Ok(false)
        }

        async fn invalidate_by_tag(&self, _tag: &str) -> Result<(), CacheError> {
            Ok(())
        }

        async fn clear(&self) -> Result<(), CacheError> {
            Ok(())
        }

        fn get_all_keys(&self) -> Vec<String> {
            vec!["response:route".to_string()]
        }
    }

    #[derive(Debug)]
    struct MissFirstReadCacheHandler {
        reads: AtomicUsize,
        writes: AtomicUsize,
        key: String,
        cached_response: Vec<u8>,
    }

    #[async_trait::async_trait]
    impl CacheHandler for MissFirstReadCacheHandler {
        async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, CacheError> {
            if key != self.key {
                return Ok(None);
            }
            if self.reads.fetch_add(1, Ordering::Relaxed) == 0 {
                Ok(None)
            } else {
                Ok(Some(self.cached_response.clone()))
            }
        }

        async fn set(
            &self,
            _key: &str,
            _value: Vec<u8>,
            _ttl_secs: u64,
        ) -> Result<SetOutcome, CacheError> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            Ok(SetOutcome::default())
        }

        async fn set_with_tags(
            &self,
            _key: &str,
            _value: Vec<u8>,
            _ttl_secs: u64,
            _tags: &[String],
        ) -> Result<SetOutcome, CacheError> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            Ok(SetOutcome::default())
        }

        async fn invalidate(&self, _key: &str) -> Result<bool, CacheError> {
            Ok(false)
        }

        async fn invalidate_by_tag(&self, _tag: &str) -> Result<(), CacheError> {
            Ok(())
        }

        async fn clear(&self) -> Result<(), CacheError> {
            Ok(())
        }

        fn get_all_keys(&self) -> Vec<String> {
            vec![self.key.clone()]
        }
    }

    fn fallback_test_response(
        cache_control: &'static str,
        request_data_check: RequestDataCheck,
        body: &'static [u8],
    ) -> response::CachedResponse {
        let mut headers = HeaderMap::new();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
        response::CachedResponse {
            body: bytes::Bytes::from_static(body),
            headers,
            metadata: response::CacheMetadata {
                cached_at: Instant::now(),
                ttl: 60,
                etag: None,
                tags: Vec::new(),
                has_page_data: true,
                has_dynamic_metadata: true,
                request_data_check,
            },
            compressed_zstd: None,
            compressed_br: None,
            compressed_gzip: None,
        }
    }

    fn cached_metadata(request_data_check: RequestDataCheck) -> response::CacheMetadata {
        response::CacheMetadata {
            cached_at: Instant::now(),
            ttl: 60,
            etag: None,
            tags: Vec::new(),
            has_page_data: true,
            has_dynamic_metadata: true,
            request_data_check,
        }
    }

    #[test]
    fn cached_request_data_allows_request_independent_metadata() {
        let cached = cached_metadata(RequestDataCheck::NotRequired);

        assert!(cached_request_data_allows_fallback(&cached.request_data_check, false));
    }

    #[test]
    fn cached_request_data_rejects_current_request_metadata() {
        let cached = cached_metadata(RequestDataCheck::NotRequired);

        assert!(!cached_request_data_allows_fallback(&cached.request_data_check, true));
    }

    #[test]
    fn cached_request_data_rejects_request_scoped_metadata() {
        let cached = cached_metadata(RequestDataCheck::Validated(serde_json::json!({
            "title": "Alice"
        })));

        assert!(!cached_request_data_allows_fallback(&cached.request_data_check, false));
    }

    #[test]
    fn cached_request_data_rejects_unvalidated_metadata() {
        let cached = cached_metadata(RequestDataCheck::Unvalidated);

        assert!(!cached_request_data_allows_fallback(&cached.request_data_check, false));
    }

    #[test]
    fn cached_response_cache_control_rejects_private() {
        let mut headers = HeaderMap::new();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("private, max-age=3600"));

        assert!(!cached_response_cache_control_allows_fallback(&headers));
    }

    #[test]
    fn cached_response_cache_control_rejects_no_store() {
        let mut headers = HeaderMap::new();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("public, no-store"));

        assert!(!cached_response_cache_control_allows_fallback(&headers));
    }

    #[test]
    fn cached_response_cache_control_allows_public() {
        let mut headers = HeaderMap::new();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"));

        assert!(cached_response_cache_control_allows_fallback(&headers));
    }

    #[test]
    fn cached_response_cache_control_allows_shared_freshness_without_public() {
        let mut headers = HeaderMap::new();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("max-age=0, s-maxage=3600"));

        assert!(cached_response_cache_control_allows_fallback(&headers));
        assert_eq!(
            response::RouteCachePolicy::from_cache_control("max-age=0, s-maxage=3600", "/x").ttl,
            3600
        );
    }

    #[test]
    fn cached_response_cache_control_allows_positive_max_age_without_public() {
        let mut headers = HeaderMap::new();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("max-age=3600"));

        assert!(cached_response_cache_control_allows_fallback(&headers));
    }

    #[test]
    fn cached_response_cache_control_rejects_private_shared_freshness() {
        let mut headers = HeaderMap::new();
        headers
            .insert(CACHE_CONTROL, HeaderValue::from_static("private, max-age=0, s-maxage=3600"));

        assert!(!cached_response_cache_control_allows_fallback(&headers));
    }

    #[test]
    fn cached_response_cache_control_rejects_missing() {
        assert!(!cached_response_cache_control_allows_fallback(&HeaderMap::new()));
    }

    #[test]
    fn cached_response_cache_control_rejects_unknown() {
        let mut headers = HeaderMap::new();
        headers.insert(
            CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=3600, unrecognized-policy"),
        );

        assert!(!cached_response_cache_control_allows_fallback(&headers));
    }

    fn prebuilt_response(body: &'static [u8]) -> response::PrebuiltResponse {
        response::PrebuiltResponse {
            identity: bytes::Bytes::from_static(body),
            gzip: None,
            br: None,
            zstd: None,
            etag: "etag".to_string(),
            content_type: "text/html; charset=utf-8".to_string(),
            cache_control: "public, max-age=3600".to_string(),
            is_not_found: false,
            has_page_data: true,
            has_dynamic_metadata: false,
            request_data_check: RequestDataCheck::NotRequired,
            tags: Vec::new(),
            cached_at: Instant::now(),
            route: None,
        }
    }

    #[tokio::test]
    async fn render_fallback_respects_mixed_case_shared_expiry() -> Result<(), &'static str> {
        assert_render_fallback_expired("max-age=3600, S-MaxAge=1", 2).await
    }

    #[tokio::test]
    async fn render_fallback_respects_default_expiry() -> Result<(), &'static str> {
        assert_render_fallback_expired("public", 61).await
    }

    async fn assert_render_fallback_expired(
        cache_control: &'static str,
        age_secs: u64,
    ) -> Result<(), &'static str> {
        use std::time::Duration;

        let path = "/route";
        let cached_at = Instant::now()
            .checked_sub(Duration::from_secs(age_secs))
            .ok_or("failed to create cached timestamp")?;
        let response_cache = ResponseCache::new(CacheConfig::default());
        let static_fast_cache = StaticFastCache::new();
        let request_context = RequestContext::new(path.to_string());

        let mut cached =
            fallback_test_response(cache_control, RequestDataCheck::NotRequired, b"html");
        cached.metadata.cached_at = cached_at;
        cached.metadata.ttl =
            response::RouteCachePolicy::from_cache_control(cache_control, path).ttl;
        response_cache.set(path.to_string(), cached).await;

        let prebuilt = response::PrebuiltResponse {
            cache_control: cache_control.to_string(),
            cached_at,
            ..prebuilt_response(b"prebuilt")
        };
        response::insert_static_fast_cache(&static_fast_cache, path, Arc::new(prebuilt), 10);

        let fallback = cached_response_after_render_failure(
            &response_cache,
            &static_fast_cache,
            path,
            Some(path),
            &request_context,
        )
        .await;
        assert!(fallback.is_none());
        assert!(!request_context.must_send_no_store());
        Ok(())
    }

    #[test]
    fn static_fast_cache_replacement_refuses_render_fallback() -> Result<(), &'static str> {
        let static_fast_cache = StaticFastCache::new();
        let fast_cache_key = "/route";
        response::insert_static_fast_cache(
            &static_fast_cache,
            fast_cache_key,
            Arc::new(prebuilt_response(b"candidate")),
            10,
        );
        let candidate =
            static_fast_cache.get(fast_cache_key).ok_or("initial prebuilt response missing")?;

        response::insert_static_fast_cache(
            &static_fast_cache,
            fast_cache_key,
            Arc::new(prebuilt_response(b"replacement")),
            10,
        );

        let request_context = RequestContext::new("/route".to_string());
        assert!(
            cached_response_from_unchanged_prebuilt(
                &static_fast_cache,
                fast_cache_key,
                &candidate,
                &request_context,
                "route",
            )
            .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn cached_response_after_render_failure_rechecks_an_untracked_replacement()
    -> Result<(), serde_json::Error> {
        let candidate = fallback_test_response(
            "public, max-age=3600",
            RequestDataCheck::NotRequired,
            b"eligible response",
        );
        let candidate_bytes = serde_json::to_vec(&candidate)?;
        let replacements = [
            ("private, max-age=3600", RequestDataCheck::NotRequired, false),
            (
                "public, max-age=3600",
                RequestDataCheck::Validated(serde_json::json!({"title": "request scoped"})),
                false,
            ),
            ("public, max-age=3600", RequestDataCheck::NotRequired, true),
        ];

        for (cache_control, request_data_check, expected_hit) in replacements {
            let replacement =
                fallback_test_response(cache_control, request_data_check, b"replacement response");
            let handler = Arc::new(ReplaceOnSecondReadHandler {
                reads: AtomicUsize::new(0),
                candidate: candidate_bytes.clone(),
                replacement: serde_json::to_vec(&replacement)?,
            });
            let cache_handler: Arc<dyn CacheHandler> =
                Arc::<ReplaceOnSecondReadHandler>::clone(&handler);
            let response_cache =
                ResponseCache::new_with_handler(CacheConfig::default(), cache_handler);
            let static_fast_cache = StaticFastCache::new();
            let request_context = RequestContext::new("/route".to_string());

            let fallback = cached_response_after_render_failure(
                &response_cache,
                &static_fast_cache,
                "route",
                None,
                &request_context,
            )
            .await;

            assert_eq!(fallback.is_some(), expected_hit);
            assert_eq!(handler.reads.load(Ordering::Relaxed), 2);
            if let Some(fallback) = fallback {
                assert_eq!(fallback.body, bytes::Bytes::from_static(b"replacement response"));
            }
        }
        Ok(())
    }

    #[test]
    fn metadata_cache_gate_checks_outage_and_request_data_states() {
        let not_required = RequestDataCheck::NotRequired;
        let metadata_missing = MetadataCacheHitInput {
            cached_metadata: CachedMetadataState {
                has_dynamic_metadata: true,
                request_data_check: &not_required,
            },
            current_metadata: CurrentMetadata::Missing,
            metadata_uses_request_data: false,
            outage: MetadataOutageState::Available,
        };
        assert_eq!(metadata_cache_hit_decision(metadata_missing), MetadataCacheHitDecision::Miss);
        assert_eq!(
            metadata_cache_hit_decision(MetadataCacheHitInput {
                current_metadata: CurrentMetadata::Present,
                metadata_uses_request_data: true,
                ..metadata_missing
            }),
            MetadataCacheHitDecision::Miss
        );
        assert_eq!(
            metadata_cache_hit_decision(MetadataCacheHitInput {
                outage: MetadataOutageState::UnavailableWithPageData,
                ..metadata_missing
            }),
            MetadataCacheHitDecision::Allow
        );
        assert_eq!(
            metadata_cache_hit_decision(MetadataCacheHitInput {
                metadata_uses_request_data: true,
                outage: MetadataOutageState::UnavailableWithPageData,
                ..metadata_missing
            }),
            MetadataCacheHitDecision::Allow
        );
        assert_eq!(
            metadata_cache_hit_decision(MetadataCacheHitInput {
                current_metadata: CurrentMetadata::Present,
                outage: MetadataOutageState::UnavailableWithoutPageData,
                ..metadata_missing
            }),
            MetadataCacheHitDecision::Miss
        );

        let expected = serde_json::json!({"title": "Alice"});
        let current = serde_json::json!({"title": "Bob"});
        assert!(!can_skip_metadata_validation(
            false,
            &RequestDataCheck::Validated(expected.clone()),
        ));
        assert_eq!(
            metadata_cache_hit_decision(MetadataCacheHitInput {
                cached_metadata: CachedMetadataState {
                    has_dynamic_metadata: false,
                    request_data_check: &RequestDataCheck::Validated(expected),
                },
                current_metadata: CurrentMetadata::Serialized(&current),
                metadata_uses_request_data: false,
                outage: MetadataOutageState::Available,
            }),
            MetadataCacheHitDecision::RequestDataMismatch
        );
        let unvalidated = RequestDataCheck::Unvalidated;
        assert_eq!(
            metadata_cache_hit_decision(MetadataCacheHitInput {
                cached_metadata: CachedMetadataState {
                    has_dynamic_metadata: false,
                    request_data_check: &unvalidated,
                },
                current_metadata: CurrentMetadata::Missing,
                metadata_uses_request_data: false,
                outage: MetadataOutageState::UnavailableWithPageData,
            }),
            MetadataCacheHitDecision::Miss
        );
        assert!(can_skip_metadata_validation(false, &RequestDataCheck::NotRequired));
    }

    #[tokio::test]
    async fn deferred_fast_cache_survives_regular_entry_eviction_during_metadata_outage()
    -> Result<(), &'static str> {
        use std::{sync::Arc, time::Instant};

        use axum::{
            body::to_bytes,
            extract::{Query, State},
            http::{HeaderMap, StatusCode, Uri, header::CACHE_CONTROL},
        };
        use bytes::Bytes;
        use tokio::{fs, sync::Mutex};

        use crate::{
            RscHtmlRenderer, RscRenderer,
            rendering::layout::{LayoutHtmlCache, component_dist_path},
            runtime::JsExecutionRuntime,
            server::{
                ServerState,
                cache::{CacheHandlerRegistry, handler::MemoryCacheHandler},
                config::{Config, Mode},
                host::types::FallbackHtmlCache,
                routing::app_router::{AppRouteEntry, AppRouteManifest, AppRouter},
            },
        };

        static NEXT_ROUTE_ID: AtomicUsize = AtomicUsize::new(0);

        let path = "/__deferred_fast_cache_metadata_outage_test";
        let project_root = env::current_dir().map_err(|_| "read project root")?;
        let route_id = NEXT_ROUTE_ID.fetch_add(1, Ordering::Relaxed);
        let route_file = format!("__deferred_fast_cache_metadata_outage_{route_id}/page.tsx");
        let page_module = component_dist_path(&project_root.join("dist/server"), &route_file);
        let page_module_parent = page_module.parent().ok_or("page module has no parent")?;
        fs::create_dir_all(page_module_parent).await.map_err(|_| "create page module directory")?;
        fs::write(
            &page_module,
            "export async function getData() { return { props: { cached: true } } }\n\
             export async function generateMetadata() { markResponseUnavailable(47); return { title: 'Available from cache' } }\n\
             export default function Page() { return null }\n",
        )
        .await
        .map_err(|_| "write page module")?;

        let response_cache =
            Arc::new(response::ResponseCache::new(response::CacheConfig::default()));
        let request_data_check = RequestDataCheck::NotRequired;
        let response_key = response_cache_key(path, None, None, None);
        response_cache
            .set(
                response_key.clone(),
                response::CachedResponse {
                    body: Bytes::from_static(b"html"),
                    headers: HeaderMap::new(),
                    metadata: response::CacheMetadata {
                        cached_at: Instant::now(),
                        ttl: 60,
                        etag: None,
                        tags: Vec::new(),
                        has_page_data: true,
                        has_dynamic_metadata: true,
                        request_data_check: request_data_check.clone(),
                    },
                    compressed_zstd: None,
                    compressed_br: None,
                    compressed_gzip: None,
                },
            )
            .await;

        let static_fast_cache = Arc::new(response::StaticFastCache::new());
        let fast_key = response::ResponseCache::generate_static_fast_cache_key(path, None, None);
        let prebuilt = Arc::new(response::PrebuiltResponse {
            identity: Bytes::from_static(b"cached from fast tier"),
            gzip: None,
            br: None,
            zstd: None,
            etag: "etag".to_string(),
            content_type: "text/html; charset=utf-8".to_string(),
            cache_control: "public, max-age=60".to_string(),
            is_not_found: false,
            has_page_data: true,
            has_dynamic_metadata: true,
            request_data_check,
            tags: Vec::new(),
            cached_at: Instant::now(),
            route: None,
        });
        response::insert_static_fast_cache(
            &static_fast_cache,
            &fast_key,
            Arc::clone(&prebuilt),
            10,
        );

        response_cache.invalidate(&response_key).await;
        assert!(response_cache.candidate(&response_key).await.is_none());
        assert!(static_fast_cache.get(&fast_key).is_some());

        let runtime = Arc::new(JsExecutionRuntime::new(None));
        let renderer = Arc::new(Mutex::new(RscRenderer::new(Arc::clone(&runtime))));
        let app_router = Arc::new(AppRouter::new(AppRouteManifest {
            routes: vec![AppRouteEntry {
                path: path.to_string(),
                file_path: route_file,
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
        }));
        let state = ServerState {
            renderer,
            js_runtime: Arc::clone(&runtime),
            ssr_renderer: Arc::new(RscHtmlRenderer::new(runtime)),
            config: Arc::new(Config::new(Mode::Production)),
            app_router: Some(app_router),
            api_route_handler: None,
            html_cache: FallbackHtmlCache::default(),
            layout_html_cache: Arc::new(LayoutHtmlCache::new()),
            response_cache,
            static_fast_cache: Arc::clone(&static_fast_cache),
            warmup_generations: Arc::default(),
            og_generator: None,
            app_icons: Arc::new(Vec::new()),
            project_root,
            image_optimizer: None,
            cache_registry: Arc::new(CacheHandlerRegistry::default_with_memory()),
            image_handler: Arc::new(MemoryCacheHandler::default()),
        };

        let route_response = super::handle_app_route(
            State(state),
            Uri::from_static(path),
            Query(FxHashMap::<String, String>::default()),
            HeaderMap::new(),
            None,
        )
        .await
        .map_err(|_| "handle deferred fast-cache route")?;
        assert_eq!(route_response.status(), StatusCode::OK);
        assert_eq!(route_response.headers()["x-cache"], "HIT");
        assert_eq!(route_response.headers()[CACHE_CONTROL], "no-store");
        let body = to_bytes(route_response.into_body(), usize::MAX)
            .await
            .map_err(|_| "read cached response body")?;
        assert_eq!(body, Bytes::from_static(b"cached from fast tier"));

        // component_dist_path uses shared dist/server, so only remove this test's file.
        fs::remove_file(&page_module).await.map_err(|_| "remove test page module")?;
        Ok(())
    }

    /// Requests a one-page route whose HTML is already held by the response cache and the fast
    /// tier. A response cache of one entry evicts the HTML copy, leaving only the fast tier's.
    async fn request_over_cached_copies(
        path: &'static str,
        page_source: &str,
        response_cache_entries: usize,
        has_page_data: bool,
        bypass: Option<Extension<SharedCacheBypass>>,
    ) -> Result<Response, &'static str> {
        use std::{sync::Arc, time::Instant};

        use axum::{
            extract::{Query, State},
            http::{HeaderMap, Uri, header::CACHE_CONTROL},
        };
        use bytes::Bytes;
        use tokio::{fs, sync::Mutex};

        use crate::{
            RscHtmlRenderer, RscRenderer,
            rendering::layout::{LayoutHtmlCache, component_dist_path},
            runtime::JsExecutionRuntime,
            server::{
                ServerState,
                cache::{CacheHandlerRegistry, handler::MemoryCacheHandler},
                config::{Config, Mode},
                host::types::FallbackHtmlCache,
                routing::app_router::{AppRouteEntry, AppRouteManifest, AppRouter},
            },
        };

        static NEXT_ROUTE_ID: AtomicUsize = AtomicUsize::new(0);

        let project_root = env::current_dir().map_err(|_| "read project root")?;
        let route_id = NEXT_ROUTE_ID.fetch_add(1, Ordering::Relaxed);
        let route_file = format!("__cached_copies_route_{route_id}/page.tsx");
        let page_module = component_dist_path(&project_root.join("dist/server"), &route_file);
        let page_module_parent = page_module.parent().ok_or("page module has no parent")?;
        fs::create_dir_all(page_module_parent).await.map_err(|_| "create page module directory")?;
        fs::write(&page_module, page_source).await.map_err(|_| "write page module")?;

        let response_cache = Arc::new(response::ResponseCache::new(response::CacheConfig {
            max_entries: response_cache_entries,
            ..Default::default()
        }));
        let request_data_check = RequestDataCheck::NotRequired;
        let response_key = response_cache_key(path, None, None, None);
        let mut response_headers = HeaderMap::new();
        response_headers.insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=60"));
        response_cache
            .set(
                response_key.clone(),
                response::CachedResponse {
                    body: Bytes::from_static(b"html"),
                    headers: response_headers,
                    metadata: response::CacheMetadata {
                        cached_at: Instant::now(),
                        ttl: 60,
                        etag: None,
                        tags: Vec::new(),
                        has_page_data: true,
                        has_dynamic_metadata: true,
                        request_data_check: request_data_check.clone(),
                    },
                    compressed_zstd: None,
                    compressed_br: None,
                    compressed_gzip: None,
                },
            )
            .await;

        let rsc_key = response_cache_key(path, None, Some("rsc"), None);
        response_cache
            .set(
                rsc_key,
                fallback_test_response("public, max-age=60", RequestDataCheck::NotRequired, b"rsc"),
            )
            .await;

        let static_fast_cache = Arc::new(response::StaticFastCache::new());
        let fast_key = response::ResponseCache::generate_static_fast_cache_key(path, None, None);
        let prebuilt = Arc::new(response::PrebuiltResponse {
            identity: Bytes::from_static(b"cached from fast tier"),
            gzip: None,
            br: None,
            zstd: None,
            etag: "etag".to_string(),
            content_type: "text/html; charset=utf-8".to_string(),
            cache_control: "public, max-age=60".to_string(),
            is_not_found: false,
            has_page_data,
            has_dynamic_metadata: true,
            request_data_check,
            tags: Vec::new(),
            cached_at: Instant::now(),
            route: None,
        });
        response::insert_static_fast_cache(
            &static_fast_cache,
            &fast_key,
            Arc::clone(&prebuilt),
            10,
        );

        assert_eq!(
            response_cache.candidate(&response_key).await.is_none(),
            response_cache_entries == 1
        );
        assert!(static_fast_cache.get(&fast_key).is_some());

        let runtime = Arc::new(JsExecutionRuntime::new(None));
        let mut renderer = RscRenderer::new(Arc::clone(&runtime));
        renderer.initialize().await.map_err(|_| "initialize renderer")?;
        let renderer = Arc::new(Mutex::new(renderer));
        let app_router = Arc::new(AppRouter::new(AppRouteManifest {
            routes: vec![AppRouteEntry {
                path: path.to_string(),
                file_path: route_file,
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
        }));
        let state = ServerState {
            renderer,
            js_runtime: Arc::clone(&runtime),
            ssr_renderer: Arc::new(RscHtmlRenderer::new(runtime)),
            config: Arc::new(Config::new(Mode::Production)),
            app_router: Some(app_router),
            api_route_handler: None,
            html_cache: FallbackHtmlCache::default(),
            layout_html_cache: Arc::new(LayoutHtmlCache::new()),
            response_cache,
            static_fast_cache: Arc::clone(&static_fast_cache),
            warmup_generations: Arc::default(),
            og_generator: None,
            app_icons: Arc::new(Vec::new()),
            project_root,
            image_optimizer: None,
            cache_registry: Arc::new(CacheHandlerRegistry::default_with_memory()),
            image_handler: Arc::new(MemoryCacheHandler::default()),
        };

        let route_response = super::handle_app_route(
            State(state),
            Uri::from_static(path),
            Query(FxHashMap::<String, String>::default()),
            HeaderMap::new(),
            bypass,
        )
        .await
        .map_err(|_| "handle cached-copies route")?;

        // component_dist_path uses shared dist/server, so only remove this test's file.
        fs::remove_file(&page_module).await.map_err(|_| "remove test page module")?;
        Ok(route_response)
    }

    const FAILING_PAGE: &str = "export async function getData() { return { props: { cached: true } } }\n\
         export async function generateMetadata() { return { title: 7 } }\n\
         export default function Page() { throw new Error('forced page failure') }\n";

    async fn body_text(response: Response) -> Result<String, &'static str> {
        let body =
            to_bytes(response.into_body(), usize::MAX).await.map_err(|_| "read response body")?;
        String::from_utf8(body.to_vec()).map_err(|_| "response body is not UTF-8")
    }

    #[tokio::test]
    async fn deferred_fast_cache_survives_rsc_eviction_during_render_failure()
    -> Result<(), &'static str> {
        let response = request_over_cached_copies(
            "/__deferred_fast_cache_route_test",
            FAILING_PAGE,
            1,
            true,
            None,
        )
        .await?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-cache"], "HIT");
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        assert_eq!(body_text(response).await?, "cached from fast tier");
        Ok(())
    }

    #[tokio::test]
    async fn render_failure_fallback_does_not_answer_a_bypassed_request() -> Result<(), &'static str>
    {
        let path = "/__bypass_render_failure_test";
        let entries = response::CacheConfig::default().max_entries;

        let unmarked = request_over_cached_copies(path, FAILING_PAGE, entries, true, None).await?;
        assert_eq!(unmarked.headers()["x-cache"], "HIT");
        assert_eq!(body_text(unmarked).await?, "html");

        let marked = request_over_cached_copies(
            path,
            FAILING_PAGE,
            entries,
            true,
            Some(Extension(SharedCacheBypass)),
        )
        .await?;
        assert!(!marked.headers().contains_key("x-cache"));
        let body = body_text(marked).await?;
        assert!(body != "html" && body != "cached from fast tier", "{body}");
        Ok(())
    }

    #[tokio::test]
    async fn immediate_fast_tier_does_not_answer_a_bypassed_request() -> Result<(), &'static str> {
        let path = "/__bypass_immediate_fast_tier_test";
        let entries = response::CacheConfig::default().max_entries;

        let unmarked = request_over_cached_copies(path, FAILING_PAGE, entries, false, None).await?;
        assert_eq!(unmarked.headers()["x-cache"], "HIT");
        assert_eq!(body_text(unmarked).await?, "cached from fast tier");

        let marked = request_over_cached_copies(
            path,
            FAILING_PAGE,
            entries,
            false,
            Some(Extension(SharedCacheBypass)),
        )
        .await?;
        assert!(!marked.headers().contains_key("x-cache"));
        let body = body_text(marked).await?;
        assert!(body != "html" && body != "cached from fast tier", "{body}");
        Ok(())
    }

    /// A cached copy of the page turns an unavailable not-found into a plain 404.
    #[tokio::test]
    async fn not_found_does_not_consult_the_cache_for_a_bypassed_request()
    -> Result<(), &'static str> {
        let path = "/__bypass_not_found_test";
        let entries = response::CacheConfig::default().max_entries;
        let page = "export async function getData() { markResponseUnavailable(47); return { notFound: true } }\n\
             export default function Page() { return null }\n";

        let unmarked = request_over_cached_copies(path, page, entries, true, None).await?;
        assert_eq!(unmarked.status(), StatusCode::NOT_FOUND);

        let marked = request_over_cached_copies(
            path,
            page,
            entries,
            true,
            Some(Extension(SharedCacheBypass)),
        )
        .await?;
        assert_eq!(marked.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(marked.headers()["retry-after"], "47");
        Ok(())
    }

    #[tokio::test]
    async fn streaming_cached_render_fallback_keeps_hit_and_cached_at() -> Result<(), &'static str>
    {
        use std::{sync::Arc, time::Duration};

        use axum::{
            body::to_bytes,
            extract::{Query, State},
            http::{HeaderValue, StatusCode, Uri},
        };
        use bytes::Bytes;
        use tokio::{fs, sync::Mutex};

        use crate::{
            RscHtmlRenderer, RscRenderer,
            rendering::layout::{LayoutHtmlCache, component_dist_path},
            runtime::JsExecutionRuntime,
            server::{
                ServerState,
                cache::{CacheHandlerRegistry, handler::MemoryCacheHandler},
                config::{Config, Mode},
                host::types::FallbackHtmlCache,
                routing::app_router::{AppRouteEntry, AppRouteManifest, AppRouter, LoadingEntry},
            },
        };

        static NEXT_ROUTE_ID: AtomicUsize = AtomicUsize::new(0);

        let route_id = NEXT_ROUTE_ID.fetch_add(1, Ordering::Relaxed);
        let path = format!("/__streaming_render_fallback_cache_{route_id}");
        let project_root = env::current_dir().map_err(|_| "read project root")?;
        let route_file = format!("__streaming_render_fallback_cache_{route_id}/page.tsx");
        let loading_file = format!("__streaming_render_fallback_cache_{route_id}/loading.tsx");
        let server_dir = project_root.join("dist/server");
        let page_module = component_dist_path(&server_dir, &route_file);
        let loading_module = component_dist_path(&server_dir, &loading_file);
        let module_dir = page_module.parent().ok_or("page module has no parent")?;
        fs::create_dir_all(module_dir).await.map_err(|_| "create module directory")?;
        fs::write(
            &page_module,
            "export async function getData() { return { props: {} } }\n\
             export async function generateMetadata() { throw new Error('forced metadata failure') }\n\
             export default function Page() { throw new Error('forced page failure') }\n",
        )
        .await
        .map_err(|_| "write failing page module")?;
        fs::write(&loading_module, "export default function Loading() { return null }\n")
            .await
            .map_err(|_| "write loading module")?;

        let app_router = Arc::new(AppRouter::new(AppRouteManifest {
            routes: vec![AppRouteEntry {
                path: path.clone(),
                file_path: route_file.clone(),
                component_id: None,
                css: Vec::new(),
                segments: Vec::new(),
                params: Vec::new(),
                is_dynamic: false,
                static_params: None,
            }],
            layouts: Vec::new(),
            loading: vec![LoadingEntry {
                path: path.clone(),
                file_path: loading_file,
                component_id: None,
                css: Vec::new(),
                additional_paths: None,
            }],
            errors: Vec::new(),
            not_found: Vec::new(),
            templates: Vec::new(),
            generated: "test".to_string(),
        }));

        let response_key = response_cache_key(&path, None, None, None);
        let cached_at = Instant::now()
            .checked_sub(Duration::from_secs(30))
            .ok_or("failed to create cached timestamp")?;
        let mut cached_headers = HeaderMap::new();
        cached_headers.insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=3600"));
        cached_headers.insert("x-render-mode", HeaderValue::from_static("static"));
        let cached_response = response::CachedResponse {
            body: Bytes::from("<p>last good response</p>".repeat(100)),
            headers: cached_headers,
            metadata: response::CacheMetadata {
                cached_at,
                ttl: 3600,
                etag: Some(r#""last-good""#.to_string()),
                tags: Vec::new(),
                has_page_data: true,
                has_dynamic_metadata: true,
                request_data_check: RequestDataCheck::NotRequired,
            },
            compressed_zstd: None,
            compressed_br: None,
            compressed_gzip: None,
        };
        let cache_handler = Arc::new(MissFirstReadCacheHandler {
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            key: format!("response:{response_key}"),
            cached_response: serde_json::to_vec(&cached_response)
                .map_err(|_| "serialize cached response")?,
        });
        let response_cache = Arc::new(ResponseCache::new_with_handler(
            CacheConfig::default(),
            Arc::<MissFirstReadCacheHandler>::clone(&cache_handler),
        ));

        let runtime = Arc::new(JsExecutionRuntime::new(None));
        let state = ServerState {
            renderer: Arc::new(Mutex::new(RscRenderer::new(Arc::clone(&runtime)))),
            js_runtime: Arc::clone(&runtime),
            ssr_renderer: Arc::new(RscHtmlRenderer::new(runtime)),
            config: Arc::new(Config::new(Mode::Production)),
            app_router: Some(app_router),
            api_route_handler: None,
            html_cache: FallbackHtmlCache::default(),
            layout_html_cache: Arc::new(LayoutHtmlCache::new()),
            response_cache: Arc::clone(&response_cache),
            static_fast_cache: Arc::new(StaticFastCache::new()),
            warmup_generations: Arc::default(),
            og_generator: None,
            app_icons: Arc::new(Vec::new()),
            project_root,
            image_optimizer: None,
            cache_registry: Arc::new(CacheHandlerRegistry::default_with_memory()),
            image_handler: Arc::new(MemoryCacheHandler::default()),
        };

        let uri = path.parse::<Uri>().map_err(|_| "parse test URI")?;
        let response = super::handle_app_route(
            State(state.clone()),
            uri.clone(),
            Query(FxHashMap::<String, String>::default()),
            HeaderMap::new(),
            None,
        )
        .await
        .map_err(|_| "handle streaming fallback route")?;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        let x_cache_values = response.headers().get_all("x-cache").iter().collect::<Vec<_>>();
        assert_eq!(x_cache_values.len(), 1);
        assert_eq!(x_cache_values[0], "HIT");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .map_err(|_| "read cached response body")?;
        assert_eq!(body, cached_response.body);

        cache_handler.reads.store(0, Ordering::Relaxed);
        let mut headers = HeaderMap::new();
        headers.insert("accept-encoding", HeaderValue::from_static("gzip"));
        let compressed = super::handle_app_route(
            State(state.clone()),
            uri.clone(),
            Query(FxHashMap::<String, String>::default()),
            headers,
            None,
        )
        .await
        .map_err(|_| "handle gzip streaming fallback")?;
        assert_eq!(compressed.status(), StatusCode::OK);
        assert_eq!(compressed.headers()["x-cache"], "HIT");
        assert_eq!(compressed.headers()["content-encoding"], "gzip");
        assert_eq!(compressed.headers()[CACHE_CONTROL], "no-store");
        assert_eq!(cache_handler.writes.load(Ordering::Relaxed), 0);

        cache_handler.reads.store(0, Ordering::Relaxed);
        let mut headers = HeaderMap::new();
        headers.insert("if-none-match", HeaderValue::from_static(r#""last-good""#));
        let conditional = super::handle_app_route(
            State(state),
            uri,
            Query(FxHashMap::<String, String>::default()),
            headers,
            None,
        )
        .await
        .map_err(|_| "handle conditional streaming fallback")?;
        assert_eq!(conditional.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(conditional.headers()[CACHE_CONTROL], "no-store");

        let cached =
            response_cache.get(&response_key).await.ok_or("cached response disappeared")?;
        // The cache round-trips `cached_at` through elapsed milliseconds, so compare the age
        // with slack instead of the exact instant.
        let age = cached.metadata.cached_at.elapsed();
        assert!(
            age >= Duration::from_secs(29) && age < Duration::from_secs(60),
            "fallback reset cached_at: age = {age:?}",
        );
        assert_eq!(cache_handler.writes.load(Ordering::Relaxed), 0);

        fs::remove_file(&page_module).await.map_err(|_| "remove failing page module")?;
        fs::remove_file(&loading_module).await.map_err(|_| "remove loading module")?;
        Ok(())
    }

    #[tokio::test]
    async fn synchronous_render_failure_serves_seeded_public_response() -> Result<(), &'static str>
    {
        use std::{sync::Arc, time::Instant};

        use axum::{body::to_bytes, http::StatusCode};
        use bytes::Bytes;
        use tokio::{fs, sync::Mutex};

        use crate::{
            RscHtmlRenderer, RscRenderer,
            rendering::layout::{LayoutHtmlCache, component_dist_path, create_layout_context},
            runtime::JsExecutionRuntime,
            server::{
                ServerState,
                cache::{CacheHandlerRegistry, handler::MemoryCacheHandler},
                config::{Config, Mode},
                host::types::FallbackHtmlCache,
                middleware::request_context::RequestContext,
                routing::app_router::{AppRouteEntry, AppRouteManifest, AppRouter},
            },
        };

        static NEXT_ROUTE_ID: AtomicUsize = AtomicUsize::new(0);

        let path = "/__synchronous_render_fallback_test";
        let project_root = env::current_dir().map_err(|_| "read project root")?;
        let route_id = NEXT_ROUTE_ID.fetch_add(1, Ordering::Relaxed);
        let route_file = format!("__synchronous_render_fallback_{route_id}/page.tsx");
        let page_module = component_dist_path(&project_root.join("dist/server"), &route_file);
        let page_module_parent = page_module.parent().ok_or("page module has no parent")?;
        fs::create_dir_all(page_module_parent).await.map_err(|_| "create page module directory")?;
        fs::write(
            &page_module,
            "export async function generateMetadata() { throw new Error('forced metadata failure') }\n\
             export default function Page() { throw new Error('forced page failure') }\n",
        )
        .await
        .map_err(|_| "write page module")?;

        let response_cache = Arc::new(ResponseCache::new(CacheConfig::default()));
        let response_key = response_cache_key(path, None, None, None);
        response_cache
            .set(
                response_key.clone(),
                response::CachedResponse {
                    body: Bytes::from_static(b"seeded public response"),
                    headers: {
                        let mut headers = HeaderMap::new();
                        headers
                            .insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=60"));
                        headers
                    },
                    metadata: response::CacheMetadata {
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
                },
            )
            .await;

        let app_router = Arc::new(AppRouter::new(AppRouteManifest {
            routes: vec![AppRouteEntry {
                path: path.to_string(),
                file_path: route_file,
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
        }));
        let route_match = app_router.match_route(path).map_err(|_| "match test route")?;
        let context = create_layout_context(
            route_match.params.clone(),
            FxHashMap::default(),
            FxHashMap::default(),
            route_match.pathname.clone(),
        );
        let runtime = Arc::new(JsExecutionRuntime::new(None));
        let state = ServerState {
            renderer: Arc::new(Mutex::new(RscRenderer::new(Arc::clone(&runtime)))),
            js_runtime: Arc::clone(&runtime),
            ssr_renderer: Arc::new(RscHtmlRenderer::new(runtime)),
            config: Arc::new(Config::new(Mode::Production)),
            app_router: Some(app_router),
            api_route_handler: None,
            html_cache: FallbackHtmlCache::default(),
            layout_html_cache: Arc::new(LayoutHtmlCache::new()),
            response_cache,
            static_fast_cache: Arc::new(StaticFastCache::new()),
            warmup_generations: Arc::default(),
            og_generator: None,
            app_icons: Arc::new(Vec::new()),
            project_root,
            image_optimizer: None,
            cache_registry: Arc::new(CacheHandlerRegistry::default_with_memory()),
            image_handler: Arc::new(MemoryCacheHandler::default()),
        };
        let request_context = Arc::new(RequestContext::new(path.to_string()));

        let response = super::super::render::render_synchronous(
            Arc::new(state),
            route_match,
            context,
            super::RenderOptions {
                accept_encoding: None,
                request_context,
                fallback: Some(super::FallbackKeys {
                    cache_key: response_key,
                    fast_cache_key: None,
                }),
                client_etag: None,
            },
        )
        .await
        .map_err(|_| "render synchronous fallback")?;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-cache"], "HIT");
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .map_err(|_| "read cached response body")?;
        assert_eq!(body, Bytes::from_static(b"seeded public response"));

        // component_dist_path uses shared dist/server, so only remove this test's file.
        fs::remove_file(&page_module).await.map_err(|_| "remove test page module")?;
        Ok(())
    }

    #[test]
    fn empty_not_found_fallback_preserves_unavailable_response() {
        use axum::http::{StatusCode, header::CACHE_CONTROL};

        use super::empty_not_found_response;
        use crate::server::middleware::request_context::RequestContext;

        let request_context = RequestContext::new("/not-found".to_string());
        request_context.mark_response_unavailable(23);

        let response = empty_not_found_response(&request_context);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()["retry-after"], "23");

        let response = empty_not_found_response(&RequestContext::new("/missing".to_string()));
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        assert!(!response.headers().contains_key("retry-after"));
    }
}
