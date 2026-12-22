pub(crate) mod cache;
mod render;
mod route;

use axum::{
    body::Body,
    http::{HeaderValue, StatusCode, header::CACHE_CONTROL},
    response::Response,
};

use crate::server::{
    cache::response::scan_cache_control_directives, middleware::request_context::RequestContext,
};

pub(super) fn apply_request_no_store(
    mut response: Response,
    request_context: &RequestContext,
) -> Response {
    if request_context.must_send_no_store() {
        response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

pub(super) fn apply_request_cache_policy(
    mut response: Response,
    request_context: &RequestContext,
) -> Response {
    if request_context.must_send_no_store() {
        response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    } else if request_context.metadata_uses_request_data()
        && !has_private_or_no_store_directive(&response)
    {
        response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    }
    response
}

fn has_private_or_no_store_directive(response: &Response) -> bool {
    response.headers().get_all(CACHE_CONTROL).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            let mut found = false;
            scan_cache_control_directives(value, |directive| {
                found |= directive.name.eq_ignore_ascii_case("private")
                    || directive.name.eq_ignore_ascii_case("no-store");
            })
            .is_some()
                && found
        })
    })
}

pub(super) fn response_unavailable(
    body: Body,
    content_type: &str,
    retry_after_seconds: u64,
) -> Response {
    #[expect(clippy::expect_used, reason = "all response headers use valid values")]
    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header("content-type", content_type)
        .header("cache-control", "no-store")
        .header("retry-after", retry_after_seconds.to_string())
        .body(body)
        .expect("Valid service unavailable response")
}

pub(crate) use render::{collect_page_metadata, wrap_html_with_metadata};
pub use render::{render_fallback_html, render_rsc_navigation_streaming};
pub use route::handle_app_route;

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{HeaderValue, header::CACHE_CONTROL},
        response::Response,
    };

    use super::apply_request_cache_policy;
    use crate::server::middleware::request_context::{RequestContext, RequestDataAccessScope};

    #[test]
    fn request_data_metadata_responses_use_private_revalidating_cache_policy() {
        let request_context = RequestContext::new("/session".to_string());
        request_context.mark_request_data_access(RequestDataAccessScope::Metadata);
        let mut response = Response::new(Body::empty());
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=600"));

        let response = apply_request_cache_policy(response, &request_context);

        assert_eq!(response.headers()[CACHE_CONTROL], "private, no-cache");
    }

    #[test]
    fn quoted_extensions_do_not_leave_request_metadata_public() {
        let request_context = RequestContext::new("/session".to_string());
        request_context.mark_request_data_access(RequestDataAccessScope::Metadata);
        for value in [
            r#"public, max-age=60, ext="a, private, b""#,
            r#"public, max-age=60, ext="a\", no-store, b""#,
        ] {
            let mut response = Response::new(Body::empty());
            response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static(value));
            let response = apply_request_cache_policy(response, &request_context);
            assert_eq!(response.headers()[CACHE_CONTROL], "private, no-cache", "{value}");
        }
    }

    #[test]
    fn request_metadata_preserves_explicit_private_policy() {
        let request_context = RequestContext::new("/p".to_string());
        request_context.mark_request_data_access(RequestDataAccessScope::Metadata);
        let mut response = Response::new(Body::empty());
        let policy = "max-age=3600, Private=\"set-cookie\"";
        response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static(policy));

        let response = apply_request_cache_policy(response, &request_context);
        assert_eq!(response.headers()[CACHE_CONTROL], policy);

        request_context.disable_cache_writes();
        let response = apply_request_cache_policy(response, &request_context);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    }

    #[test]
    fn request_metadata_does_not_override_route_no_store_policy() {
        let request_context = RequestContext::new("/session".to_string());
        request_context.mark_request_data_access(RequestDataAccessScope::Metadata);
        let mut response = Response::new(Body::empty());
        response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("public, no-store"));

        let response = apply_request_cache_policy(response, &request_context);

        assert_eq!(response.headers()[CACHE_CONTROL], "public, no-store");
    }
}
