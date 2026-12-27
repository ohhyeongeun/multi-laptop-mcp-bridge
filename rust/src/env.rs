//! Environment loading (.env) and constant-time Bearer token authentication.

use std::env;
use std::fs;
use std::path::Path;

use crate::http::{HttpRequest, HttpResponse};
use crate::json::JsonValue;

/// Load `.env` from the current directory if present without overwriting existing env vars.
pub fn load_dotenv() {
    let path = Path::new(".env");
    let Ok(contents) = fs::read_to_string(path) else {
        return;
    };
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() || env::var_os(key).is_some() {
            continue;
        }
        let mut val = v.trim();
        if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            val = &val[1..val.len() - 1];
        }
        env::set_var(key, val);
    }
}

/// Constant-time byte slice comparison to prevent timing side-channels on bearer tokens.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Verify Bearer token auth. Returns `None` if authorized, or an error `HttpResponse`.
pub fn check_bearer_auth(
    req: &HttpRequest,
    expected_token: &str,
    unconfigured_detail: &str,
) -> Option<HttpResponse> {
    if expected_token.is_empty() {
        return Some(HttpResponse::json(
            503,
            &JsonValue::obj(vec![("detail", JsonValue::String(unconfigured_detail.to_string()))]),
        ));
    }

    let Some(auth_header) = req.header("authorization") else {
        return Some(
            HttpResponse::json(
                401,
                &JsonValue::obj(vec![("detail", JsonValue::String("Missing Authorization header.".to_string()))]),
            )
            .with_header("WWW-Authenticate", "Bearer"),
        );
    };

    let Some((scheme, rest)) = auth_header.split_once(' ') else {
        return Some(
            HttpResponse::json(
                401,
                &JsonValue::obj(vec![(
                    "detail",
                    JsonValue::String("Authorization header must use Bearer scheme.".to_string()),
                )]),
            )
            .with_header("WWW-Authenticate", "Bearer"),
        );
    };

    if !scheme.eq_ignore_ascii_case("bearer") {
        return Some(
            HttpResponse::json(
                401,
                &JsonValue::obj(vec![(
                    "detail",
                    JsonValue::String("Authorization header must use Bearer scheme.".to_string()),
                )]),
            )
            .with_header("WWW-Authenticate", "Bearer"),
        );
    }

    let provided = rest.trim();
    if !constant_time_eq(provided.as_bytes(), expected_token.as_bytes()) {
        return Some(
            HttpResponse::json(
                401,
                &JsonValue::obj(vec![("detail", JsonValue::String("Invalid bearer token.".to_string()))]),
            )
            .with_header("WWW-Authenticate", "Bearer"),
        );
    }

    None
}
