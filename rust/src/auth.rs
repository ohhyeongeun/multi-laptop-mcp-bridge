//! Constant-time Bearer token authentication using `subtle`.

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;
use subtle::ConstantTimeEq;

/// Verify the `Authorization: Bearer <token>` header against `expected_token`
/// in constant time. Fails closed with `503` if `expected_token` is empty.
pub fn verify_bearer_auth(
    headers: &HeaderMap,
    expected_token: &str,
    token_env_name: &str,
    service_label: &str,
) -> Result<(), Response> {
    if expected_token.is_empty() {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "detail": format!("{token_env_name} is not configured on this {service_label}.")
            })),
        )
            .into_response());
    }

    let Some(raw) = headers.get(header::AUTHORIZATION) else {
        return Err(unauthorized("Missing Authorization header."));
    };
    let Ok(auth_str) = raw.to_str() else {
        return Err(unauthorized("Invalid Authorization header."));
    };

    let Some((scheme, rest)) = auth_str.split_once(' ') else {
        return Err(unauthorized("Authorization header must use Bearer scheme."));
    };
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(unauthorized("Authorization header must use Bearer scheme."));
    }

    let provided = rest.trim();
    let eq = provided.as_bytes().ct_eq(expected_token.as_bytes());
    if !bool::from(eq) {
        return Err(unauthorized("Invalid bearer token."));
    }

    Ok(())
}

fn unauthorized(detail: &str) -> Response {
    let mut resp = (StatusCode::UNAUTHORIZED, Json(json!({ "detail": detail }))).into_response();
    resp.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    resp
}
