use std::{
    borrow::Cow,
    env,
    error::Error,
    fs as std_fs,
    future::Future,
    io::ErrorKind,
    mem,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    task::{Context, Poll},
};

use axum::{
    body::Body,
    extract::Request,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header, uri::PathAndQuery},
    response::Response,
};
use futures_util::future::BoxFuture;
use rari_error::RariError;
use regex::Regex;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use tokio::fs;
use tower::{Layer, Service};

use crate::{
    runtime::{JsExecutionRuntime, factory::JsRuntimeInterface},
    server::{cache::response::cache_control_rejection, config::Config, host::types::ServerState},
    utils::path::path_to_file_url,
};

async fn clone_renderer_runtime(state: &ServerState) -> Arc<JsExecutionRuntime> {
    let renderer = state.renderer.lock().await;
    Arc::clone(&renderer.runtime)
}

const PROXY_MANIFEST_PATH: &str = "dist/server/proxy.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProxyManifestFile {
    enabled: bool,
    #[serde(default)]
    rules: Vec<ProxyRule>,
    #[serde(rename = "requiresRuntime", default)]
    requires_runtime: bool,
    #[serde(rename = "bundlePath")]
    bundle_path: Option<String>,
    #[serde(default)]
    matcher: Option<ProxyMatcherField>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum ProxyMatcherField {
    Pattern(String),
    Patterns(Vec<String>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProxyRule {
    source: String,
    #[serde(rename = "type")]
    rule_type: String,
    destination: Option<String>,
    permanent: Option<bool>,
    headers: Option<FxHashMap<String, String>>,
}

#[derive(Debug)]
enum AppliedProxyRule {
    Redirect { destination: String, permanent: bool },
    Rewrite(String),
    Headers(FxHashMap<String, String>),
    Block,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum JsonHeaderValue {
    Single(String),
    Multiple(Vec<String>),
}

impl JsonHeaderValue {
    fn as_strs(&self) -> Vec<&str> {
        match self {
            Self::Single(value) => vec![value.as_str()],
            Self::Multiple(values) => values.iter().map(String::as_str).collect(),
        }
    }
}

fn append_header_map(headers: &mut HeaderMap, map: FxHashMap<String, JsonHeaderValue>) {
    for (key, value) in map {
        let Ok(header_name) = key.parse::<HeaderName>() else {
            continue;
        };
        for value_str in value.as_strs() {
            let Ok(header_value) = value_str.parse::<HeaderValue>() else {
                continue;
            };
            headers.append(header_name.clone(), header_value);
        }
    }
}

fn apply_response_headers(headers: &mut HeaderMap, map: FxHashMap<String, JsonHeaderValue>) {
    let mut entries: Vec<(String, JsonHeaderValue)> = map.into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut grouped: FxHashMap<HeaderName, Vec<String>> = FxHashMap::default();
    for (key, value) in entries {
        let Ok(header_name) = key.parse::<HeaderName>() else {
            continue;
        };
        let values: Vec<String> = value.as_strs().into_iter().map(str::to_owned).collect();
        if header_name == header::SET_COOKIE {
            grouped.entry(header_name).or_default().extend(values);
        } else {
            grouped.insert(header_name, values);
        }
    }

    for (header_name, values) in grouped {
        if header_name != header::SET_COOKIE {
            headers.remove(&header_name);
        }
        for value_str in values {
            let Ok(header_value) = HeaderValue::from_str(&value_str) else {
                continue;
            };
            headers.append(header_name.clone(), header_value);
        }
    }
}

/// Returns the names of the headers that could not be applied. A header whose value is refused
/// is still removed, so the client's own value does not stand in for the proxy's.
fn apply_request_headers(
    headers: &mut HeaderMap,
    map: FxHashMap<String, JsonHeaderValue>,
) -> Vec<String> {
    let mut refused = Vec::new();
    for (key, value) in map {
        let Ok(header_name) = key.parse::<HeaderName>() else {
            refused.push(key);
            continue;
        };
        headers.remove(&header_name);
        for value_str in value.as_strs() {
            let Ok(header_value) = value_str.parse::<HeaderValue>() else {
                refused.push(key.clone());
                continue;
            };
            headers.append(header_name.clone(), header_value);
        }
    }
    refused
}

fn refused_header_names(map: &FxHashMap<String, JsonHeaderValue>) -> Vec<&str> {
    map.iter()
        .filter(|(name, value)| {
            name.parse::<HeaderName>().is_err()
                || value.as_strs().into_iter().any(|value| HeaderValue::from_str(value).is_err())
        })
        .map(|(name, _)| name.as_str())
        .collect()
}

fn header_rule_values(map: FxHashMap<String, String>) -> FxHashMap<String, JsonHeaderValue> {
    map.into_iter().map(|(key, value)| (key, JsonHeaderValue::Single(value))).collect()
}

/// Request extension set when the request has to be rendered for itself: nothing is read
/// from or written to the server-side caches. The proxy's response `Cache-Control` rules
/// out shared caching, or the proxy run failed.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct SharedCacheBypass;

/// `fields` are the `Cache-Control` fields one by one, where `headers` may hold them joined:
/// a quote opened in one field would then hide a directive in a later one.
fn declares_no_shared_cache(
    headers: &FxHashMap<String, JsonHeaderValue>,
    fields: Option<&[String]>,
) -> bool {
    let restricted = |value: &str| cache_control_rejection(value).is_some();
    match fields {
        Some(fields) => fields.iter().any(|field| restricted(field)),
        None => headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(header::CACHE_CONTROL.as_str()))
            .flat_map(|(_, value)| value.as_strs())
            .any(restricted),
    }
}

/// A failed run: rari renders the request because it could not get or apply the proxy's
/// answer. Nothing may keep that render, so it stays out of the server-side caches and
/// `no-store` replaces whatever `Cache-Control` it would have had. `headers` are the rest
/// of an answer that could only partly be applied.
async fn call_unproxied<S>(
    inner: &mut S,
    mut request: Request,
    mut headers: FxHashMap<String, JsonHeaderValue>,
    reason: &str,
) -> Result<Response, S::Error>
where
    S: Service<Request, Response = Response>,
{
    tracing::error!("Proxy run failed: {reason}");
    request.extensions_mut().insert(SharedCacheBypass);
    let mut response = inner.call(request).await?;
    headers.retain(|name, _| !name.eq_ignore_ascii_case(header::CACHE_CONTROL.as_str()));
    apply_response_headers(response.headers_mut(), headers);
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// The headers reach the response only after the render, so the caching decision they
/// carry has to travel with the request.
async fn call_with_response_headers<S>(
    inner: &mut S,
    mut request: Request,
    headers: FxHashMap<String, JsonHeaderValue>,
    cache_control_fields: Option<Vec<String>>,
) -> Result<Response, S::Error>
where
    S: Service<Request, Response = Response>,
{
    let refused = refused_header_names(&headers);
    if !refused.is_empty() {
        let reason = format!("response headers cannot be applied: {refused:?}");
        return call_unproxied(inner, request, headers, &reason).await;
    }
    if declares_no_shared_cache(&headers, cache_control_fields.as_deref()) {
        request.extensions_mut().insert(SharedCacheBypass);
    }
    let mut response = inner.call(request).await?;
    apply_response_headers(response.headers_mut(), headers);
    Ok(response)
}

/// A rewrite's response headers reach the client only when they rule out shared caching.
async fn call_rewritten<S>(
    inner: &mut S,
    request: Request,
    mut headers: FxHashMap<String, JsonHeaderValue>,
    cache_control_fields: Option<Vec<String>>,
) -> Result<Response, S::Error>
where
    S: Service<Request, Response = Response>,
{
    if !declares_no_shared_cache(&headers, cache_control_fields.as_deref()) {
        headers.clear();
    }
    call_with_response_headers(inner, request, headers, cache_control_fields).await
}

#[derive(Debug, Serialize, Deserialize)]
struct ProxyResult {
    #[serde(rename = "continue")]
    continue_: bool,
    response: Option<ProxyResponse>,
    #[serde(rename = "requestHeaders")]
    request_headers: Option<FxHashMap<String, JsonHeaderValue>>,
    #[serde(rename = "responseHeaders")]
    response_headers: Option<FxHashMap<String, JsonHeaderValue>>,
    #[serde(rename = "cacheControlFields")]
    cache_control_fields: Option<Vec<String>>,
    rewrite: Option<String>,
    redirect: Option<RedirectInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ProxyResponse {
    status: u16,
    headers: FxHashMap<String, JsonHeaderValue>,
    body: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RedirectInfo {
    destination: String,
    permanent: bool,
}

static PROXY_MANIFEST: OnceLock<Result<Option<ProxyManifestFile>, RariError>> = OnceLock::new();

fn load_proxy_manifest() -> Result<Option<&'static ProxyManifestFile>, RariError> {
    match PROXY_MANIFEST.get_or_init(|| {
        let path = Path::new(PROXY_MANIFEST_PATH);
        let content = match std_fs::read_to_string(path) {
            Ok(content) => content,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(RariError::configuration(format!(
                    "Failed to read {PROXY_MANIFEST_PATH}: {error}"
                )));
            }
        };

        match serde_json::from_str::<ProxyManifestFile>(&content) {
            Ok(manifest) if manifest.enabled => Ok(Some(manifest)),
            Ok(_) => Ok(None),
            Err(error) => Err(RariError::configuration(format!(
                "Failed to parse {PROXY_MANIFEST_PATH}: {error}"
            ))),
        }
    }) {
        Ok(Some(manifest)) => Ok(Some(manifest)),
        Ok(None) => Ok(None),
        Err(error) => Err(error.clone()),
    }
}

fn requires_proxy_runtime() -> Result<bool, RariError> {
    Ok(load_proxy_manifest()?.is_some_and(|manifest| manifest.requires_runtime))
}

fn resolve_proxy_dist_path() -> Result<Option<PathBuf>, RariError> {
    let Some(manifest) = load_proxy_manifest()? else {
        return Ok(None);
    };
    if !manifest.requires_runtime {
        return Ok(None);
    }
    let Some(bundle_path) = manifest.bundle_path.as_deref() else {
        return Ok(None);
    };
    let path = PathBuf::from("dist").join(bundle_path);
    if std_fs::metadata(&path).is_err() {
        return Ok(None);
    }
    Ok(Some(path))
}

fn normalize_proxy_path(path: &str) -> Cow<'_, str> {
    let needs_collapse = path.contains("//");
    let needs_trim = path.len() > 1 && path.ends_with('/');

    if !needs_collapse && !needs_trim {
        return Cow::Borrowed(path);
    }

    let mut normalized = if needs_collapse {
        let mut collapsed = String::with_capacity(path.len());
        let mut prev_slash = false;
        for ch in path.chars() {
            if ch == '/' {
                if !prev_slash {
                    collapsed.push('/');
                }
                prev_slash = true;
            } else {
                collapsed.push(ch);
                prev_slash = false;
            }
        }
        collapsed
    } else {
        path.to_owned()
    };

    if normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }

    Cow::Owned(normalized)
}

fn path_matches_source(pathname: &str, source: &str) -> bool {
    normalize_proxy_path(pathname) == normalize_proxy_path(source)
}

fn path_matches_pattern(pathname: &str, pattern: &str) -> bool {
    let normalized_path = normalize_proxy_path(pathname);
    let normalized_pattern = normalize_proxy_path(pattern);

    if !normalized_pattern.contains('*') && !normalized_pattern.contains(':') {
        return normalized_path == normalized_pattern;
    }

    let chars: Vec<char> = normalized_pattern.chars().collect();
    let mut rebuilt = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ':' {
            let start = i + 1;
            let mut end = start;
            while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
                end += 1;
            }
            if end > start {
                let suffix = chars.get(end).copied();
                let preceded_by_slash = rebuilt.ends_with('/');
                let token = match suffix {
                    Some('*') => {
                        i = end + 1;
                        if preceded_by_slash {
                            rebuilt.pop();
                            "___PARAM_DOTSTAR_SLASH___"
                        } else {
                            "___PARAM_DOTSTAR___"
                        }
                    }
                    Some('+') => {
                        i = end + 1;
                        "___PARAM_DOTPLUS___"
                    }
                    Some('?') => {
                        i = end + 1;
                        if preceded_by_slash {
                            rebuilt.pop();
                            "___PARAM_OPT_SLASH___"
                        } else {
                            "___PARAM_OPT___"
                        }
                    }
                    _ => {
                        i = end;
                        "___PARAM_SEG___"
                    }
                };
                rebuilt.push_str(token);
                continue;
            }
        }
        if chars[i] == '*' {
            rebuilt.push_str("___STAR___");
            i += 1;
            continue;
        }
        rebuilt.push(chars[i]);
        i += 1;
    }

    let mut escaped = String::new();
    for ch in rebuilt.chars() {
        match ch {
            '.' | '+' | '?' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }

    let regex_body = escaped
        .replace("___PARAM_DOTSTAR_SLASH___", "(?:/(.*))?")
        .replace("___PARAM_OPT_SLASH___", "(?:/([^/]*))?")
        .replace("___PARAM_DOTSTAR___", "(.*)")
        .replace("___PARAM_DOTPLUS___", "(.+)")
        .replace("___PARAM_OPT___", "([^/]*)")
        .replace("___PARAM_SEG___", "([^/]+)")
        .replace("___STAR___", ".*");

    let Ok(regex) = Regex::new(&format!("^{regex_body}$")) else {
        return false;
    };
    regex.is_match(&normalized_path)
}

fn matcher_allows_path(matcher: Option<&ProxyMatcherField>, pathname: &str) -> bool {
    let Some(matcher) = matcher else {
        return true;
    };

    match matcher {
        ProxyMatcherField::Pattern(pattern) => {
            pattern.is_empty() || path_matches_pattern(pathname, pattern)
        }
        ProxyMatcherField::Patterns(patterns) => {
            patterns.is_empty()
                || patterns.iter().any(|pattern| path_matches_pattern(pathname, pattern))
        }
    }
}

fn resolve_redirect_destination(destination: &str) -> String {
    if destination.starts_with("http://") || destination.starts_with("https://") {
        return destination.to_owned();
    }

    let path = if destination.starts_with('/') {
        destination.to_owned()
    } else {
        format!("/{destination}")
    };

    let Some(origin) = Config::get()
        .and_then(|config| config.server.origin.as_deref())
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
    else {
        return path;
    };

    format!("{}{path}", origin.trim_end_matches('/'))
}

fn find_matching_rule<'a>(rules: &'a [ProxyRule], pathname: &str) -> Option<&'a ProxyRule> {
    rules.iter().find(|rule| path_matches_source(pathname, &rule.source))
}

fn apply_proxy_rule(rule: &ProxyRule) -> Option<AppliedProxyRule> {
    match rule.rule_type.as_str() {
        "redirect" => {
            let destination = rule.destination.as_deref()?.to_owned();
            Some(AppliedProxyRule::Redirect {
                destination,
                permanent: rule.permanent.unwrap_or(false),
            })
        }
        "rewrite" => Some(AppliedProxyRule::Rewrite(rule.destination.as_deref()?.to_owned())),
        "header" => Some(AppliedProxyRule::Headers(rule.headers.clone().unwrap_or_default())),
        "block" => Some(AppliedProxyRule::Block),
        _ => None,
    }
}

fn redirect_response(destination: String, permanent: bool) -> Option<Response> {
    let status =
        if permanent { StatusCode::PERMANENT_REDIRECT } else { StatusCode::TEMPORARY_REDIRECT };
    Response::builder().status(status).header("Location", destination).body(Body::empty()).ok()
}

fn is_valid_host(value: &str) -> bool {
    // The last colon starts a port unless it is inside an IPv6 literal.
    let (host, port) = match value.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => (host, Some(port)),
        _ => (value, None),
    };
    port.is_none_or(|port| {
        port.bytes().all(|byte| byte.is_ascii_digit()) && port.parse::<u16>().is_ok()
    }) && url::Host::parse(host).is_ok()
}

/// The value of a header sent as exactly one field. Of several, none is the one to trust.
fn single_header(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok(),
        _ => None,
    }
}

/// The URL the proxy sees. The client chooses all of its parts, so none goes in that
/// `new URL()` would refuse or read as another path.
fn proxy_request_url(uri: &Uri, headers: &HeaderMap) -> String {
    let scheme = match single_header(headers, header::HeaderName::from_static("x-forwarded-proto"))
    {
        Some("https") => "https",
        _ => "http",
    };
    let host = single_header(headers, header::HOST)
        .filter(|host| is_valid_host(host))
        .unwrap_or("localhost");
    // `*` and authority-form targets have no path.
    let path = Some(uri.path()).filter(|path| path.starts_with('/')).unwrap_or("/");

    match uri.query() {
        Some(query) => format!("{scheme}://{host}{path}?{query}"),
        None => format!("{scheme}://{host}{path}"),
    }
}

/// A rewrite target rari can apply: a URI with a path, handed on whole. `new URL()` fills
/// the authority from a `Host` that `Uri` may refuse, so a target it refuses keeps only
/// its path and query, which are all that route it.
fn parse_rewrite(target: &str) -> Option<Uri> {
    if let Some(uri) = target.parse::<Uri>().ok().filter(|uri| uri.path().starts_with('/')) {
        return Some(uri);
    }
    let url = url::Url::parse(target).ok().filter(|url| url.path().starts_with('/'))?;
    url[url::Position::BeforePath..url::Position::AfterQuery]
        .parse::<PathAndQuery>()
        .ok()
        .map(Uri::from)
}

async fn execute_proxy(
    state: &ServerState,
    request_data: serde_json::Value,
) -> Result<serde_json::Value, RariError> {
    let runtime = clone_renderer_runtime(state).await;
    runtime.execute_function("~rariExecuteProxy", vec![request_data]).await
}

/// The response the proxy answers with itself, or `None` when its status cannot be one: an
/// interim status is no answer, and hyper fails the request that is given one. A
/// refused header does not fail the run, as rendering instead would undo a block: the
/// response goes out without it, and nothing may keep it.
fn own_response(proxy_response: ProxyResponse) -> Option<Response> {
    let status = StatusCode::from_u16(proxy_response.status)
        .ok()
        .filter(|status| !status.is_informational())?;
    let refused = refused_header_names(&proxy_response.headers);
    let complete = refused.is_empty();
    if !complete {
        tracing::error!("Proxy response headers cannot be applied: {refused:?}");
    }
    let mut response = Response::builder()
        .status(status)
        .body(Body::from(proxy_response.body.unwrap_or_default()))
        .ok()?;

    append_header_map(response.headers_mut(), proxy_response.headers);
    if !complete {
        response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    Some(response)
}

/// The error of a call that rejected or did not settle, which the runtime returns as a value.
pub(crate) fn script_error(value: &serde_json::Value) -> Option<&str> {
    value
        .get("~timeoutError")
        .or_else(|| value.get("~promiseError").and_then(|_| value.get("error")))
        .and_then(serde_json::Value::as_str)
}

/// Whether `new URL()` reads `path` as another one: it takes `\` for `/` and resolves `.` and
/// `..` segments, percent-encoded or not.
fn is_rewritten_by_url(path: &str) -> bool {
    const DOT_SEGMENTS: [&str; 6] = [".", "..", "%2e", "%2e.", ".%2e", "%2e%2e"];

    path.contains('\\')
        || path
            .split('/')
            .any(|segment| DOT_SEGMENTS.iter().any(|dots| segment.eq_ignore_ascii_case(dots)))
}

/// What the proxy is told about a request.
fn proxy_request_data(request: &Request) -> serde_json::Value {
    let headers: FxHashMap<String, String> = request
        .headers()
        .iter()
        .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.to_string(), v.to_string())))
        .collect();
    serde_json::json!({
        "url": proxy_request_url(request.uri(), request.headers()),
        "method": request.method().as_str(),
        "headers": headers,
    })
}

/// Answers a request the matcher covers. `execute` runs the app's proxy.
async fn run_proxy<S, F>(
    inner: &mut S,
    mut request: Request,
    manifest: &ProxyManifestFile,
    execute: impl FnOnce(serde_json::Value) -> F,
) -> Result<Response, S::Error>
where
    S: Service<Request, Response = Response>,
    F: Future<Output = Result<serde_json::Value, RariError>>,
{
    let no_headers = FxHashMap::default;

    if let Some(rule) = find_matching_rule(&manifest.rules, request.uri().path()) {
        match apply_proxy_rule(rule) {
            Some(AppliedProxyRule::Redirect { destination, permanent }) => {
                let location = resolve_redirect_destination(&destination);
                if let Some(response) = redirect_response(location, permanent) {
                    return Ok(response);
                }
                let reason = format!("a manifest redirect cannot be applied: {destination:?}");
                return call_unproxied(inner, request, no_headers(), &reason).await;
            }
            Some(AppliedProxyRule::Rewrite(rewrite_path)) => {
                let Some(uri) = parse_rewrite(&rewrite_path) else {
                    let reason =
                        format!("a manifest rewrite target cannot be applied: {rewrite_path:?}");
                    return call_unproxied(inner, request, no_headers(), &reason).await;
                };
                *request.uri_mut() = uri;
            }
            Some(AppliedProxyRule::Headers(headers)) => {
                let headers = header_rule_values(headers);
                return call_with_response_headers(inner, request, headers, None).await;
            }
            Some(AppliedProxyRule::Block) => {
                return Ok(Response::builder()
                    .status(StatusCode::FORBIDDEN)
                    .body(Body::empty())
                    .unwrap_or_else(|_| Response::new(Body::empty())));
            }
            None => {
                let reason = "a manifest rule cannot be applied";
                return call_unproxied(inner, request, no_headers(), reason).await;
            }
        }
    }

    if !manifest.requires_runtime {
        return inner.call(request).await;
    }

    // The router matches the path as sent, so the proxy may not be run for one it would read
    // differently.
    if is_rewritten_by_url(request.uri().path()) {
        return Ok(Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::empty())
            .unwrap_or_else(|_| Response::new(Body::empty())));
    }

    let result = execute(proxy_request_data(&request)).await.and_then(|value| {
        if let Some(error) = script_error(&value) {
            return Err(RariError::js_execution(format!("The proxy failed: {error}")));
        }
        serde_json::from_value::<ProxyResult>(value)
            .map_err(|e| RariError::deserialization(format!("Invalid proxy result: {e}")))
    });
    let result = match result {
        Ok(result) => result,
        Err(e) => return call_unproxied(inner, request, no_headers(), &e.to_string()).await,
    };

    if let Some(redirect) = result.redirect {
        let location = resolve_redirect_destination(&redirect.destination);
        if let Some(response) = redirect_response(location, redirect.permanent) {
            return Ok(response);
        }
        let reason = format!("a redirect cannot be applied: {:?}", redirect.destination);
        return call_unproxied(inner, request, no_headers(), &reason).await;
    }

    if let Some(rewrite_path) = result.rewrite {
        let Some(uri) = parse_rewrite(&rewrite_path) else {
            let reason = format!("a rewrite target cannot be applied: {rewrite_path:?}");
            return call_unproxied(inner, request, no_headers(), &reason).await;
        };
        *request.uri_mut() = uri;
        let headers = result.response_headers.unwrap_or_default();
        return call_rewritten(inner, request, headers, result.cache_control_fields).await;
    }

    let refused_request_headers = result
        .request_headers
        .map(|headers| apply_request_headers(request.headers_mut(), headers))
        .unwrap_or_default();

    if let Some(proxy_response) = result.response {
        let Some(response) = own_response(proxy_response) else {
            let reason = "the proxy's response cannot be applied";
            return call_unproxied(inner, request, no_headers(), reason).await;
        };
        return Ok(response);
    }

    if result.continue_ {
        let headers = result.response_headers.unwrap_or_default();
        if !refused_request_headers.is_empty() {
            let reason = format!(
                "request headers cannot be applied: {refused_request_headers:?}, response headers: {:?}",
                refused_header_names(&headers),
            );
            return call_unproxied(inner, request, headers, &reason).await;
        }
        let fields = result.cache_control_fields;
        return call_with_response_headers(inner, request, headers, fields).await;
    }

    call_unproxied(inner, request, no_headers(), "the result asks for nothing").await
}

/// Answers a request to an app that has a proxy.
async fn handle_request<S, F>(
    inner: &mut S,
    request: Request,
    manifest: &ProxyManifestFile,
    execute: impl FnOnce(serde_json::Value) -> F,
) -> Result<Response, S::Error>
where
    S: Service<Request, Response = Response>,
    F: Future<Output = Result<serde_json::Value, RariError>>,
{
    let path = request.uri().path();
    if path.starts_with("/_rari/") || path.starts_with("/vite-server/") {
        return inner.call(request).await;
    }

    if !matcher_allows_path(manifest.matcher.as_ref(), path) {
        return inner.call(request).await;
    }

    run_proxy(inner, request, manifest, execute).await
}

#[derive(Clone)]
pub struct ProxyLayer {
    state: ServerState,
}

impl ProxyLayer {
    pub fn new(state: ServerState) -> Self {
        Self { state }
    }
}

impl<S> Layer<S> for ProxyLayer {
    type Service = ProxyMiddleware<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ProxyMiddleware { inner, state: self.state.clone() }
    }
}

#[derive(Clone)]
pub struct ProxyMiddleware<S> {
    inner: S,
    state: ServerState,
}

impl<S> Service<Request> for ProxyMiddleware<S>
where
    S: Service<Request, Response = Response> + Send + 'static + Clone,
    S::Future: Send + 'static,
    S::Error: Into<Box<dyn Error + Send + Sync>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        let state = self.state.clone();
        let inner = self.inner.clone();
        let mut inner = mem::replace(&mut self.inner, inner);

        Box::pin(async move {
            let manifest = match load_proxy_manifest() {
                Ok(Some(manifest)) => manifest,
                Ok(None) => return inner.call(request).await,
                Err(error) => {
                    tracing::error!("Invalid proxy configuration: {}", error);
                    return Ok(Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::from("Invalid proxy configuration"))
                        .unwrap_or_else(|_| Response::new(Body::empty())));
                }
            };

            handle_request(&mut inner, request, manifest, |data| execute_proxy(&state, data)).await
        })
    }
}

async fn resolve_rari_package_dir() -> Option<PathBuf> {
    let cwd = env::current_dir().ok()?;
    let mut search_dir = cwd.as_path();

    loop {
        let candidate = search_dir.join("node_modules").join("rari");
        if fs::try_exists(&candidate).await.unwrap_or(false) {
            return Some(candidate);
        }
        search_dir = search_dir.parent()?;
    }
}

const PROXY_INIT_SCRIPT_NAME: &str = "initialize_proxy_executor";

#[expect(clippy::missing_errors_doc)]
pub async fn initialize_proxy(state: &ServerState) -> Result<(), RariError> {
    if !requires_proxy_runtime()? {
        return Ok(());
    }

    let init_script = proxy_init_script().await?;
    let runtime = clone_renderer_runtime(state).await;

    runtime.broadcast_script(PROXY_INIT_SCRIPT_NAME, &init_script).await.map_err(|e| {
        tracing::error!("Failed to register proxy function: {}", e);
        e
    })
}

/// [`initialize_proxy`] for one rebuilt runtime slot, which has lost the registration.
pub(crate) async fn initialize_proxy_on_slot(
    runtime: &dyn JsRuntimeInterface,
) -> Result<(), RariError> {
    if !requires_proxy_runtime()? {
        return Ok(());
    }

    let init_script = proxy_init_script().await?;
    runtime
        .execute_script(PROXY_INIT_SCRIPT_NAME.to_string(), init_script)
        .await
        .map_err(|e| RariError::internal(format!("Failed to register proxy function: {e}")))?;
    Ok(())
}

async fn proxy_init_script() -> Result<String, RariError> {
    let Some(rari_pkg_dir) = resolve_rari_package_dir().await else {
        tracing::debug!("Proxy: rari package directory not found in node_modules");
        return Err(RariError::configuration(
            "Proxy requiresRuntime is true but the rari package was not found in node_modules",
        ));
    };

    let executor_path = rari_pkg_dir.join("dist/proxy/executor.mjs");

    if !fs::try_exists(&executor_path).await.unwrap_or(false) {
        tracing::debug!(
            "Proxy: executor not found at {}, skipping proxy setup",
            executor_path.display()
        );
        return Err(RariError::configuration(format!(
            "Proxy requiresRuntime is true but runtime executor was not found at {}",
            executor_path.display()
        )));
    }

    let executor_absolute = fs::canonicalize(&executor_path).await.unwrap_or(executor_path);
    let executor_specifier = path_to_file_url(&executor_absolute);

    let rari_request_path = rari_pkg_dir.join("dist/proxy/RariRequest.mjs");
    let rari_request_absolute =
        fs::canonicalize(&rari_request_path).await.unwrap_or(rari_request_path);
    let rari_request_specifier = path_to_file_url(&rari_request_absolute);

    let Some(proxy_file_path) = resolve_proxy_dist_path()? else {
        return Err(RariError::configuration(
            "Proxy requiresRuntime is true but bundlePath is missing or the proxy bundle was not found",
        ));
    };
    let proxy_absolute = match fs::canonicalize(&proxy_file_path).await {
        Ok(canonical) => canonical,
        Err(_) => env::current_dir()
            .map_err(|e| RariError::io(format!("Failed to get current directory: {e}")))?
            .join(&proxy_file_path),
    };
    let proxy_specifier = path_to_file_url(&proxy_absolute);

    Ok(format!(
        r#"(async function() {{
            try {{
                const {{ initializeProxyExecutor }} = await import("{executor_specifier}");
                const success = await initializeProxyExecutor("{proxy_specifier}", "{rari_request_specifier}");
                if (!success) {{
                    throw new Error("initializeProxyExecutor returned false");
                }}
                return {{ success: true }};
            }} catch (error) {{
                console.error("[rari] Proxy: Failed to initialize:", error);
                return {{ "~error": true, message: String(error) }};
            }}
        }})()"#
    ))
}

#[cfg(test)]
#[expect(clippy::unwrap_used)]
mod tests {
    use std::{
        convert::Infallible,
        io::{self, Write},
        iter,
        process::{self, Command},
        sync::Mutex,
    };

    use axum::{
        Extension,
        body::to_bytes,
        extract::{Path as AxumPath, Query, State},
        response::IntoResponse,
    };
    use serde_json::{Value, json};
    use tracing::subscriber;

    use super::*;
    use crate::{
        rendering::layout::{component_dist_path, create_component_id},
        server::{
            cache::{
                response::{CacheConfig, ResponseCache, StaticFastCache},
                warmup::tests::test_server_state,
            },
            routing::{
                app::handle_app_route,
                app_router::{AppRouteEntry, AppRouteManifest, AppRouter},
                match_route_pattern_as_strings,
            },
            static_assets::serve_static_asset,
        },
    };

    #[test]
    fn apply_request_headers_replaces_existing_authorization() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("authorization"),
            HeaderValue::from_static("Bearer old"),
        );
        headers.insert(HeaderName::from_static("x-keep"), HeaderValue::from_static("1"));

        let mut map = FxHashMap::default();
        map.insert(
            "authorization".to_string(),
            JsonHeaderValue::Single("Bearer proxy".to_string()),
        );

        apply_request_headers(&mut headers, map);

        let auth: Vec<_> =
            headers.get_all("authorization").iter().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(auth, vec!["Bearer proxy"]);
        assert_eq!(headers.get("x-keep").and_then(|v| v.to_str().ok()), Some("1"));
    }

    #[test]
    fn apply_response_headers_replaces_content_type_but_appends_set_cookie() {
        let mut headers = HeaderMap::new();
        headers
            .insert(HeaderName::from_static("content-type"), HeaderValue::from_static("text/html"));
        headers.append(header::SET_COOKIE, HeaderValue::from_static("a=1"));

        let mut map = FxHashMap::default();
        map.insert(
            "content-type".to_string(),
            JsonHeaderValue::Single("application/json".to_string()),
        );
        map.insert(
            "set-cookie".to_string(),
            JsonHeaderValue::Multiple(vec!["b=2".to_string(), "c=3".to_string()]),
        );

        apply_response_headers(&mut headers, map);

        let content_types: Vec<_> =
            headers.get_all("content-type").iter().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(content_types, vec!["application/json"]);

        let set_cookies: Vec<_> =
            headers.get_all(header::SET_COOKIE).iter().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(set_cookies, vec!["a=1", "b=2", "c=3"]);
    }

    #[test]
    fn apply_response_headers_case_variants_last_win_deterministically() {
        let mut headers = HeaderMap::new();
        headers
            .insert(HeaderName::from_static("content-type"), HeaderValue::from_static("text/html"));

        let mut map = FxHashMap::default();
        map.insert("Content-Type".to_string(), JsonHeaderValue::Single("text/plain".to_string()));
        map.insert(
            "content-type".to_string(),
            JsonHeaderValue::Single("application/json".to_string()),
        );

        apply_response_headers(&mut headers, map);

        let content_types: Vec<_> =
            headers.get_all("content-type").iter().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(content_types, vec!["application/json"]);
    }

    #[test]
    fn apply_response_headers_set_cookie_case_variants_concatenate_in_key_order() {
        let mut headers = HeaderMap::new();
        let mut map = FxHashMap::default();
        map.insert("Set-Cookie".to_string(), JsonHeaderValue::Single("a=1".to_string()));
        map.insert("set-cookie".to_string(), JsonHeaderValue::Single("b=2".to_string()));

        apply_response_headers(&mut headers, map);

        let set_cookies: Vec<_> =
            headers.get_all(header::SET_COOKIE).iter().map(|v| v.to_str().unwrap()).collect();
        assert_eq!(set_cookies, vec!["a=1", "b=2"]);
    }

    #[test]
    fn path_matches_source_ignores_trailing_slash() {
        assert!(path_matches_source("/docs/", "/docs"));
        assert!(path_matches_source("/docs", "/docs/"));
        assert!(!path_matches_source("/docs", "/sponsors"));
    }

    #[test]
    fn find_matching_rule_returns_first_source_hit() {
        let rules = vec![
            ProxyRule {
                source: "/docs".to_string(),
                rule_type: "redirect".to_string(),
                destination: Some("/docs/getting-started".to_string()),
                permanent: Some(true),
                headers: None,
            },
            ProxyRule {
                source: "/sponsors".to_string(),
                rule_type: "redirect".to_string(),
                destination: Some("/enterprise/sponsors".to_string()),
                permanent: Some(true),
                headers: None,
            },
        ];

        let matched = find_matching_rule(&rules, "/sponsors/").unwrap();
        assert_eq!(matched.destination.as_deref(), Some("/enterprise/sponsors"));
    }

    #[test]
    fn path_matches_pattern_collapses_consecutive_slashes() {
        assert!(path_matches_pattern("//admin", "/admin"));
        assert!(path_matches_pattern("/admin//", "/admin"));
        assert!(path_matches_pattern("//api//users", "/api/*"));
    }

    #[test]
    fn path_matches_pattern_supports_wildcards_and_params() {
        assert!(path_matches_pattern("/api/users", "/api/*"));
        assert!(path_matches_pattern("/users/123", "/users/:id"));
        assert!(!path_matches_pattern("/blog/post", "/api/*"));
    }

    #[test]
    fn path_matches_pattern_optional_catch_all_includes_base_path() {
        assert!(path_matches_pattern("/dashboard", "/dashboard/:path*"));
        assert!(path_matches_pattern("/dashboard/settings", "/dashboard/:path*"));
        assert!(path_matches_pattern("/docs", "/docs/:slug?"));
        assert!(path_matches_pattern("/docs/intro", "/docs/:slug?"));
        assert!(!path_matches_pattern("/dashboard", "/dashboard/:id"));
    }

    #[test]
    fn matcher_allows_path_defaults_to_true_without_matcher() {
        assert!(matcher_allows_path(None, "/anything"));
        assert!(!matcher_allows_path(
            Some(&ProxyMatcherField::Pattern("/dashboard/:path*".to_string())),
            "/about",
        ));
        assert!(matcher_allows_path(
            Some(&ProxyMatcherField::Patterns(vec!["/api/*".to_string(), "/admin".to_string()])),
            "/api/v1",
        ));
    }

    #[test]
    fn redirect_response_uses_308_for_permanent() {
        let response = redirect_response("https://example.com/docs".to_string(), true).unwrap();
        assert_eq!(response.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            response.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()),
            Some("https://example.com/docs")
        );
    }

    #[test]
    fn resolve_redirect_destination_keeps_absolute_urls() {
        assert_eq!(
            resolve_redirect_destination("https://cdn.example/docs"),
            "https://cdn.example/docs"
        );
    }

    #[test]
    fn resolve_redirect_destination_uses_relative_location_without_origin() {
        assert_eq!(resolve_redirect_destination("/docs/getting-started"), "/docs/getting-started");
        assert_eq!(resolve_redirect_destination("relative"), "/relative");
    }

    async fn rewrite_with(
        headers: FxHashMap<String, JsonHeaderValue>,
        fields: Option<&[&str]>,
    ) -> (bool, HeaderMap) {
        let mut bypassed = false;
        let mut inner = tower::service_fn(|request: Request| {
            bypassed = request.extensions().get::<SharedCacheBypass>().is_some();
            async { Ok::<_, Infallible>(Response::new(Body::empty())) }
        });
        let request = Request::new(Body::empty());
        let response = call_rewritten(&mut inner, request, headers, owned(fields)).await.unwrap();
        (bypassed, response.headers().clone())
    }

    #[tokio::test]
    async fn marked_rewrite_bypasses_shared_caches_and_keeps_its_cache_control() {
        for value in ["private, max-age=60", "no-store", "no-cache", "max-age=60, }"] {
            let (bypassed, headers) = rewrite_with(one_header("cache-control", value), None).await;
            assert!(bypassed, "{value}");
            assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), value);
        }
    }

    #[tokio::test]
    async fn shareable_rewrite_is_not_marked_and_drops_its_cache_control() {
        let (bypassed, headers) =
            rewrite_with(one_header("cache-control", "public, max-age=60"), None).await;

        assert!(!bypassed);
        assert!(headers.is_empty());
    }

    async fn continue_with(
        headers: FxHashMap<String, JsonHeaderValue>,
        fields: Option<&[&str]>,
    ) -> (bool, HeaderMap) {
        let mut bypassed = false;
        let mut inner = tower::service_fn(|request: Request| {
            bypassed = request.extensions().get::<SharedCacheBypass>().is_some();
            async { Ok::<_, Infallible>(Response::new(Body::empty())) }
        });
        let request = Request::new(Body::empty());
        let response =
            call_with_response_headers(&mut inner, request, headers, owned(fields)).await.unwrap();
        (bypassed, response.headers().clone())
    }

    fn owned(fields: Option<&[&str]>) -> Option<Vec<String>> {
        fields.map(|fields| fields.iter().map(|&field| field.to_owned()).collect())
    }

    fn one_header(name: &str, value: &str) -> FxHashMap<String, JsonHeaderValue> {
        iter::once((name.to_owned(), JsonHeaderValue::Single(value.to_owned()))).collect()
    }

    #[tokio::test]
    async fn restricted_proxy_cache_control_bypasses_shared_caches() {
        for value in [
            "private",
            "private, max-age=60",
            "no-store",
            "no-cache",
            "Private",
            "No-Store",
            "NO-CACHE",
            "max-age=60, private",
            r#"private="set-cookie""#,
        ] {
            let (bypassed, headers) = continue_with(one_header("Cache-Control", value), None).await;
            assert!(bypassed, "{value}");
            assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), value);
        }
    }

    #[tokio::test]
    async fn unreadable_proxy_cache_control_bypasses_shared_caches() {
        for value in ["max-age=60, }", r#""private""#, "max-age=60, priv\u{e9}"] {
            let (bypassed, _) = continue_with(one_header("cache-control", value), None).await;
            assert!(bypassed, "{value}");
        }
    }

    #[tokio::test]
    async fn appended_fields_are_matched_one_by_one() {
        let joined = r#"ext="a, private, b""#;
        let fields: &[&str] = &[r#"ext="a"#, "private", r#"b""#];
        let (continued, _) = continue_with(one_header("cache-control", joined), Some(fields)).await;
        let (rewritten, headers) =
            rewrite_with(one_header("cache-control", joined), Some(fields)).await;

        assert!(continued && rewritten);
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), joined);
    }

    #[tokio::test]
    async fn a_quoted_comma_keeps_the_shared_caches() {
        for value in [r#"public, max-age=60, ext="a, b""#, r#"max-age=60, ext="a, private, b""#] {
            let fields: &[&str] = &[value];
            let (continued, _) =
                continue_with(one_header("cache-control", value), Some(fields)).await;
            let (rewritten, headers) =
                rewrite_with(one_header("cache-control", value), Some(fields)).await;

            assert!(!continued && !rewritten, "{value}");
            assert!(headers.is_empty());
        }
    }

    #[tokio::test]
    async fn every_proxy_cache_control_value_counts() {
        let values = vec!["public, max-age=60".to_owned(), "private".to_owned()];
        let headers =
            iter::once(("cache-control".to_owned(), JsonHeaderValue::Multiple(values))).collect();

        assert!(continue_with(headers, None).await.0);
    }

    #[tokio::test]
    async fn shareable_proxy_headers_keep_the_shared_caches() {
        for headers in [
            FxHashMap::default(),
            one_header("cache-control", "public, max-age=60"),
            one_header("cache-control", r#"public, max-age=60, ext="a,b""#),
            one_header("x-robots-tag", "private"),
        ] {
            assert!(!continue_with(headers, None).await.0);
        }
    }

    #[tokio::test]
    async fn manifest_header_rule_bypasses_shared_caches() {
        let rule = ProxyRule {
            source: "/p".to_owned(),
            rule_type: "header".to_owned(),
            destination: None,
            permanent: None,
            headers: Some(iter::once(("Cache-Control".to_owned(), "private".to_owned())).collect()),
        };
        let headers = apply_proxy_rule(&rule)
            .and_then(|applied| match applied {
                AppliedProxyRule::Headers(headers) => Some(headers),
                _ => None,
            })
            .unwrap();

        let (bypassed, headers) = continue_with(header_rule_values(headers), None).await;

        assert!(bypassed);
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "private");
    }

    const LONG_LIVED: &str = "public, max-age=31536000, immutable";

    fn manifest(rules: Vec<ProxyRule>) -> ProxyManifestFile {
        ProxyManifestFile {
            enabled: true,
            requires_runtime: rules.is_empty(),
            rules,
            bundle_path: None,
            matcher: None,
        }
    }

    fn rule(rule_type: &str, destination: Option<&str>) -> ProxyRule {
        ProxyRule {
            source: "/proxy-p".to_owned(),
            rule_type: rule_type.to_owned(),
            destination: destination.map(str::to_owned),
            permanent: None,
            headers: None,
        }
    }

    struct Run {
        bypassed: bool,
        request_data: Option<Value>,
        request_headers: HeaderMap,
        response: Response,
        target: String,
    }

    async fn run(
        manifest: ProxyManifestFile,
        request: Request,
        result: Result<Value, RariError>,
    ) -> Run {
        let mut bypassed = false;
        let mut request_data = None;
        let mut request_headers = HeaderMap::new();
        let mut target = String::new();
        let mut inner = tower::service_fn(|request: Request| {
            bypassed = request.extensions().get::<SharedCacheBypass>().is_some();
            request_headers = request.headers().clone();
            target = request.uri().to_string();
            async {
                let response = Response::builder()
                    .header(header::CACHE_CONTROL, LONG_LIVED)
                    .body(Body::empty())
                    .unwrap();
                Ok::<_, Infallible>(response)
            }
        });
        let response = handle_request(&mut inner, request, &manifest, |data| {
            request_data = Some(data);
            async { result }
        })
        .await
        .unwrap();
        Run { bypassed, request_data, request_headers, response, target }
    }

    fn proxy_p() -> Request {
        Request::builder().uri("/proxy-p").body(Body::empty()).unwrap()
    }

    fn cache_control(response: &Response) -> Vec<&str> {
        response
            .headers()
            .get_all(header::CACHE_CONTROL)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect()
    }

    fn assert_failed(run: &Run, case: &str) {
        assert!(run.bypassed, "{case}");
        assert_eq!(cache_control(&run.response), ["no-store"], "{case}");
    }

    #[tokio::test]
    async fn a_run_without_a_usable_answer_is_a_failed_run() {
        let cases = [
            ("the proxy throws", Ok(json!({ "~promiseError": true, "error": "Error: boom" }))),
            ("the proxy never settles", Ok(json!({ "~timeoutError": "did not resolve" }))),
            ("the runtime call fails", Err(RariError::js_runtime("no healthy runtime"))),
            ("the runtime call times out", Err(RariError::timeout("timed out"))),
            ("no result", Ok(Value::Null)),
            ("a result that asks for nothing", Ok(json!({ "continue": false }))),
            (
                "a redirect that cannot be applied",
                Ok(json!({
                    "continue": false,
                    "redirect": { "destination": "/a\nb", "permanent": false },
                })),
            ),
            (
                "a rewrite target that does not parse",
                Ok(json!({ "continue": false, "rewrite": "http://[" })),
            ),
            ("an empty rewrite target", Ok(json!({ "continue": false, "rewrite": "" }))),
            (
                "a rewrite target without a path",
                Ok(json!({ "continue": false, "rewrite": "proxy-p" })),
            ),
            (
                "a marked rewrite target that cannot be applied",
                Ok(json!({
                    "continue": false,
                    "rewrite": "http://[",
                    "responseHeaders": { "cache-control": "private, max-age=60" },
                })),
            ),
            (
                "a response that cannot be applied",
                Ok(json!({ "continue": false, "response": { "status": 99, "headers": {} } })),
            ),
            (
                "an interim status that hyper refuses as the answer",
                Ok(json!({ "continue": false, "response": { "status": 103, "headers": {} } })),
            ),
            (
                "a protocol switch that nothing would carry out",
                Ok(json!({ "continue": false, "response": { "status": 101, "headers": {} } })),
            ),
            ("an empty rewrite target", Ok(json!({ "continue": false, "rewrite": "" }))),
            (
                "a status that is not a number",
                Ok(json!({ "continue": false, "response": { "status": "ok", "headers": {} } })),
            ),
        ];

        for (case, result) in cases {
            let run = run(manifest(Vec::new()), proxy_p(), result).await;
            assert_failed(&run, case);
        }
    }

    #[tokio::test]
    async fn a_response_header_that_cannot_be_applied_fails_the_run() {
        let result = json!({
            "continue": true,
            "responseHeaders": {
                "cache-control": "public, max-age=60",
                "x-bad": "a\u{1}b",
                "x-good": "1",
            },
        });

        let run = run(manifest(Vec::new()), proxy_p(), Ok(result)).await;

        assert_failed(&run, "response header");
        assert_eq!(run.response.headers()["x-good"], "1");
    }

    #[tokio::test]
    async fn a_proxy_response_with_a_refused_header_is_not_stored() {
        let cases = [("set-cookie", "a=b\u{1}"), ("x bad", "1")];

        for (name, value) in cases {
            let mut headers = json!({ "cache-control": "public, max-age=60", "x-good": "1" });
            headers[name] = json!(value);
            let result = json!({
                "continue": false,
                "response": { "status": 403, "headers": headers, "body": "blocked" },
            });

            let run = run(manifest(Vec::new()), proxy_p(), Ok(result)).await;

            assert_eq!(run.response.status(), StatusCode::FORBIDDEN, "{name}");
            assert_eq!(cache_control(&run.response), ["no-store"], "{name}");
            assert_eq!(run.response.headers()["x-good"], "1", "{name}");
            let body = to_bytes(run.response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(body, "blocked", "{name}");
        }
    }

    #[tokio::test]
    async fn a_request_header_that_cannot_be_applied_fails_the_run() {
        let mut request = proxy_p();
        request.headers_mut().insert("x-user", HeaderValue::from_static("client"));
        let result = json!({
            "continue": true,
            "requestHeaders": { "x-user": "a\u{1}b", "x-good": "1" },
            "responseHeaders": { "set-cookie": "a=1" },
        });

        let run = run(manifest(Vec::new()), request, Ok(result)).await;

        assert_failed(&run, "request header");
        assert!(!run.request_headers.contains_key("x-user"));
        assert_eq!(run.request_headers["x-good"], "1");
        assert_eq!(run.response.headers()[header::SET_COOKIE], "a=1");
    }

    #[tokio::test]
    async fn a_manifest_rule_that_cannot_be_applied_fails_the_run() {
        let mut bad_header = rule("header", None);
        bad_header.headers =
            Some(iter::once(("cache-control".to_owned(), "a\u{1}b".to_owned())).collect());
        let cases = [
            ("a redirect without a destination", rule("redirect", None)),
            ("a redirect that is not a header value", rule("redirect", Some("/a\nb"))),
            ("a rewrite without a destination", rule("rewrite", None)),
            ("a rewrite target that does not parse", rule("rewrite", Some("http://["))),
            ("an unknown rule", rule("teapot", None)),
            ("a header rule with a refused value", bad_header),
        ];

        for (case, rule) in cases {
            let run = run(manifest(vec![rule]), proxy_p(), Ok(Value::Null)).await;
            assert_failed(&run, case);
        }
    }

    /// `new URL('/x', request.url)` carries the client's `Host` into the target.
    #[tokio::test]
    async fn the_authority_of_a_rewrite_target_cannot_fail_the_run() {
        let long_host = "a".repeat(usize::from(u16::MAX));

        for host in ["a{b}", "a\"b", "a`b", long_host.as_str()] {
            assert!(is_valid_host(host));
            let result = json!({ "continue": false, "rewrite": format!("http://{host}/x?u=1") });

            let run = run(manifest(Vec::new()), proxy_p(), Ok(result)).await;

            assert_eq!(run.target, "/x?u=1");
            assert!(!run.bypassed);
            assert_eq!(cache_control(&run.response), [LONG_LIVED]);
        }
    }

    /// An API handler reads its origin and catch-all params from the target as written.
    #[tokio::test]
    async fn an_absolute_rewrite_target_that_parses_is_handed_on_whole() {
        let target = "https://example.test/api/docs/%2e/v1";
        let result = json!({ "continue": false, "rewrite": target });

        let run = run(manifest(Vec::new()), proxy_p(), Ok(result)).await;

        assert_eq!(run.target, target);
        let path = run.target.parse::<Uri>().unwrap().path().to_owned();
        let params = match_route_pattern_as_strings("/api/docs/[...slug]", &path).unwrap();
        assert_eq!(params["slug"], "./v1");
    }

    #[tokio::test]
    async fn a_continued_request_keeps_the_handler_cache_control() {
        let run = run(manifest(Vec::new()), proxy_p(), Ok(json!({ "continue": true }))).await;

        assert!(!run.bypassed);
        assert_eq!(cache_control(&run.response), [LONG_LIVED]);
    }

    /// Request target, request headers, and the URL the proxy sees.
    type UrlCase = (&'static str, &'static [(&'static str, &'static str)], &'static str);

    #[tokio::test]
    async fn the_client_cannot_break_the_url_the_proxy_sees() {
        let cases: [UrlCase; 8] = [
            ("/proxy-p", &[("x-forwarded-proto", "https,http")], "http://localhost/proxy-p"),
            ("/proxy-p", &[("x-forwarded-proto", "HTTPS")], "http://localhost/proxy-p"),
            ("/proxy-p", &[("host", "a b")], "http://localhost/proxy-p"),
            (
                "/proxy-p",
                &[("x-forwarded-proto", "http"), ("x-forwarded-proto", "https")],
                "http://localhost/proxy-p",
            ),
            ("/proxy-p", &[("host", "a.test"), ("host", "b.test")], "http://localhost/proxy-p"),
            ("http://x/proxy-p", &[], "http://localhost/proxy-p"),
            ("https://x:9/proxy-p?a=1", &[("host", "h.test")], "http://h.test/proxy-p?a=1"),
            (
                "/proxy-p?a=1",
                &[("x-forwarded-proto", "https"), ("host", "h.test:8443")],
                "https://h.test:8443/proxy-p?a=1",
            ),
        ];

        for (target, headers, expected) in cases {
            let mut request = Request::builder().uri(target);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let request = request.body(Body::empty()).unwrap();

            let run = run(manifest(Vec::new()), request, Ok(json!({ "continue": true }))).await;

            let url = run.request_data.unwrap()["url"].as_str().unwrap().to_owned();
            assert_eq!(url, expected, "{target} {headers:?}");
            assert_eq!(url::Url::parse(&url).unwrap().path(), "/proxy-p");
        }
    }

    fn admin_matcher() -> ProxyManifestFile {
        let matcher = Some(ProxyMatcherField::Pattern("/admin/:path*".to_owned()));
        ProxyManifestFile { matcher, ..manifest(Vec::new()) }
    }

    fn get(target: &str) -> Request {
        Request::builder().uri(target).body(Body::empty()).unwrap()
    }

    /// `new URL()` resolves these and the router does not, so the proxy would see another path.
    #[tokio::test]
    async fn a_target_the_proxy_would_read_as_another_path_is_refused() {
        for target in [
            "/admin/../x",
            "/admin/%2E%2e/x",
            "/admin/.%2e/x",
            "/admin/%2e./x",
            "/admin/./x",
            "/admin/..",
            "/admin/..\\x",
            "/admin/x\\y",
            "http://x/admin/../x?a=1",
        ] {
            let run = run(admin_matcher(), get(target), Ok(json!({ "continue": true }))).await;

            assert_eq!(run.response.status(), StatusCode::BAD_REQUEST, "{target}");
            assert_eq!(cache_control(&run.response), ["no-store"], "{target}");
            assert!(run.request_data.is_none(), "{target}");
            assert!(run.target.is_empty(), "{target}");
        }
    }

    #[tokio::test]
    async fn a_dot_path_the_proxy_does_not_run_for_reaches_the_router() {
        for target in ["/public/../admin", "/admin\\..\\x", "/_rari/../admin"] {
            let run = run(admin_matcher(), get(target), Ok(json!({ "continue": true }))).await;

            assert_eq!(run.response.status(), StatusCode::OK, "{target}");
            assert_eq!(cache_control(&run.response), [LONG_LIVED], "{target}");
            assert!(run.request_data.is_none(), "{target}");
            assert_eq!(run.target, target);
            assert!(!run.bypassed, "{target}");
        }
    }

    /// A manifest without a runtime builds no URL for the request.
    #[tokio::test]
    async fn a_dot_path_without_a_proxy_runtime_reaches_the_handler() {
        let manifest = ProxyManifestFile { requires_runtime: false, ..manifest(Vec::new()) };

        let run = run(manifest, get("/docs/%2e/v1"), Ok(json!({ "continue": true }))).await;

        assert_eq!(run.response.status(), StatusCode::OK);
        assert_eq!(cache_control(&run.response), [LONG_LIVED]);
        assert!(run.request_data.is_none());
        assert_eq!(run.target, "/docs/%2e/v1");
        assert!(!run.bypassed);
    }

    #[tokio::test]
    async fn dots_that_change_no_path_are_served() {
        for target in [
            "/admin/...",
            "/admin/.well-known",
            "/admin/a..b",
            "/admin/%2e%2e%2fx",
            "/admin/%5c..",
            "/admin/x?next=../y\\z",
        ] {
            let run = run(admin_matcher(), get(target), Ok(json!({ "continue": true }))).await;

            assert_eq!(run.response.status(), StatusCode::OK, "{target}");
            let url = run.request_data.unwrap()["url"].as_str().unwrap().to_owned();
            let seen = &url::Url::parse(&url).unwrap()[url::Position::BeforePath..];
            assert_eq!(seen.split('?').next(), Some(get(target).uri().path()), "{target}");
        }
    }

    #[derive(Clone, Default)]
    struct CapturedLog(Arc<Mutex<Vec<u8>>>);

    impl Write for CapturedLog {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_failed_run_says_what_failed() {
        const ISOLATED_TEST: &str = "RARI_PROXY_FAILURE_LOG_TEST";

        if env::var_os(ISOLATED_TEST).is_none() {
            // The callsite interest cache is process-wide, while this subscriber is thread-local.
            let output = Command::new(env::current_exe().unwrap())
                .arg("--exact")
                .arg("server::middleware::proxy::tests::a_failed_run_says_what_failed")
                .env(ISOLATED_TEST, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
            return;
        }

        let log = CapturedLog::default();
        let writer = log.clone();
        let subscriber =
            tracing_subscriber::fmt().with_ansi(false).with_writer(move || writer.clone()).finish();
        let _guard = subscriber::set_default(subscriber);

        let proxied = |result: Value| (manifest(Vec::new()), Ok(result));
        let ruled = |rule_type: &str, destination: &str| {
            (manifest(vec![rule(rule_type, Some(destination))]), Ok(Value::Null))
        };
        let cases = [
            (proxied(json!({ "~promiseError": true, "error": "Error: boom" })), "Error: boom"),
            (proxied(json!({ "~timeoutError": "did not settle" })), "did not settle"),
            (
                proxied(json!({
                    "continue": false,
                    "redirect": { "destination": "/to\nredirect", "permanent": false },
                })),
                r"/to\nredirect",
            ),
            (proxied(json!({ "continue": false, "rewrite": "to-rewrite" })), "to-rewrite"),
            (ruled("redirect", "/manifest\nredirect"), r"/manifest\nredirect"),
            (ruled("rewrite", "http://[manifest"), "http://[manifest"),
            (
                proxied(json!({ "continue": true, "responseHeaders": { "x-answer": "\u{1}" } })),
                "x-answer",
            ),
            (
                proxied(json!({
                    "continue": false,
                    "response": { "status": 403, "headers": { "x-own": "\u{1}" } },
                })),
                "x-own",
            ),
            (
                proxied(json!({ "continue": true, "requestHeaders": { "x-sent": "\u{1}" } })),
                "x-sent",
            ),
            (
                proxied(json!({
                    "continue": true,
                    "requestHeaders": { "x-sent": "\u{1}" },
                    "responseHeaders": { "x-answer": "\u{1}" },
                })),
                r#"["x-sent"], response headers: ["x-answer"]"#,
            ),
        ];

        for ((manifest, result), expected) in cases {
            log.0.lock().unwrap().clear();
            run(manifest, proxy_p(), result).await;

            let logged = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
            assert!(logged.contains(expected), "{expected}: {logged}");
        }
    }

    #[test]
    fn a_host_is_kept_only_when_a_url_accepts_it() {
        for host in ["localhost", "h.test:3000", "127.0.0.1:80", "[::1]", "[::1]:3000", "a_b.test"]
        {
            assert!(is_valid_host(host), "{host}");
            assert!(url::Url::parse(&format!("http://{host}/p")).is_ok(), "{host}");
        }
        for host in [
            "",
            ":80",
            "a b",
            "a\tb",
            "user@h.test",
            "h.test/x",
            "h.test\\x",
            "h.test?x",
            "h.test#x",
            "h.test:",
            "h.test:+80",
            "h.test:65536",
            "h.test:80:80",
            "999.999.999.999",
            "[::1",
            "::1",
            "%2F",
        ] {
            assert!(!is_valid_host(host), "{host}");
        }
    }

    #[test]
    fn a_target_without_a_path_is_read_as_the_root() {
        for target in ["*", "h.test:443"] {
            let uri: Uri = target.parse().unwrap();
            assert_eq!(proxy_request_url(&uri, &HeaderMap::new()), "http://localhost/");
        }
    }

    /// The real handlers, each with a cache policy of its own that a failed run must replace.
    #[tokio::test]
    async fn a_failed_run_replaces_the_cache_control_of_every_handler() {
        let public_dir = env::temp_dir().join(format!("rari-failed-run-{}", process::id()));
        fs::create_dir_all(public_dir.join("assets")).await.unwrap();
        fs::write(public_dir.join("robots.txt"), "robots").await.unwrap();
        fs::write(public_dir.join("assets/app.js"), "asset").await.unwrap();

        let mut state = test_server_state(
            Arc::default(),
            Arc::new(StaticFastCache::new()),
            Arc::new(ResponseCache::new(CacheConfig::default())),
        );
        let config = Arc::make_mut(&mut state.config);
        config.static_files.prod_public_dir.clone_from(&public_dir);
        let private = "/__failed_run/private";
        config.caching.routes.insert(private.to_owned(), "private, max-age=60".to_owned());

        let file = "__failed_run/page.tsx";
        let module = component_dist_path(&state.project_root.join("dist/server"), file);
        fs::create_dir_all(module.parent().unwrap()).await.unwrap();
        let page = "function Page() { return 'private page' }";
        fs::write(&module, format!("export default {page}")).await.unwrap();
        let id = create_component_id(file);
        state
            .js_runtime
            .broadcast_script("register_test_page", &format!("globalThis['{id}'] = {page}; true"))
            .await
            .unwrap();
        state.app_router = Some(Arc::new(AppRouter::new(AppRouteManifest {
            routes: vec![AppRouteEntry {
                path: private.to_owned(),
                file_path: file.to_owned(),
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
            generated: "test".to_owned(),
        })));

        for (path, own_policy) in [
            ("/robots.txt", LONG_LIVED),
            ("/assets/app.js", LONG_LIVED),
            (private, "private, max-age=60"),
        ] {
            for (result, expected) in [
                (Ok(json!({ "continue": true })), own_policy),
                (Err(RariError::js_runtime("boom")), "no-store"),
            ] {
                let mut inner = tower::service_fn(|request: Request| {
                    let state = state.clone();
                    async move {
                        let response =
                            if let Some(asset) = request.uri().path().strip_prefix("/assets/") {
                                serve_static_asset(State(state), AxumPath(asset.to_owned()))
                                    .await
                                    .into_response()
                            } else {
                                handle_app_route(
                                    State(state),
                                    request.uri().clone(),
                                    Query(FxHashMap::default()),
                                    request.headers().clone(),
                                    request
                                        .extensions()
                                        .get::<SharedCacheBypass>()
                                        .copied()
                                        .map(Extension),
                                )
                                .await
                                .into_response()
                            };
                        Ok::<_, Infallible>(response)
                    }
                });
                let request = Request::builder()
                    .uri(path)
                    .header(header::ACCEPT, "text/x-component")
                    .body(Body::empty())
                    .unwrap();

                let manifest = manifest(Vec::new());
                let run = run_proxy(&mut inner, request, &manifest, |_| async { result });
                let response = Box::pin(run).await.unwrap();

                assert_eq!(response.status(), StatusCode::OK, "{path}");
                assert_eq!(cache_control(&response), [expected], "{path}");
            }
        }

        fs::remove_file(&module).await.unwrap();
        fs::remove_dir_all(&public_dir).await.unwrap();
    }
}
