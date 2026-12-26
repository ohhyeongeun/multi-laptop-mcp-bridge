//! Lightweight MCP-compatible node agent (Rust equivalent of `node_agent.py`).

use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::env::check_bearer_auth;
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{parse_json, JsonValue};

pub const DEFAULT_MAX_READ_BYTES: usize = 262_144; // 256 KiB
pub const MAX_ALLOWED_READ_BYTES: usize = 1_048_576; // 1 MiB
pub const MAX_LIST_ENTRIES: usize = 500;

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub token: String,
    pub allow_root: PathBuf,
    pub node_name: String,
    pub max_read_bytes: usize,
}

impl AgentConfig {
    pub fn from_env() -> Self {
        let token = env::var("NODE_TOKEN").unwrap_or_default();
        let allow_root = PathBuf::from(
            env::var("NODE_ALLOW_ROOT").unwrap_or_else(|_| "./shared".to_string()),
        );
        let node_name = env::var("NODE_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(get_hostname);
        let raw_max = env::var("NODE_MAX_READ_BYTES")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_READ_BYTES);
        let max_read_bytes = raw_max.clamp(1, MAX_ALLOWED_READ_BYTES);

        Self {
            token,
            allow_root,
            node_name,
            max_read_bytes,
        }
    }
}

pub struct AgentState {
    pub config: AgentConfig,
    pub started_at: Instant,
}

impl AgentState {
    pub fn new(mut config: AgentConfig) -> Arc<Self> {
        config.max_read_bytes = config.max_read_bytes.clamp(1, MAX_ALLOWED_READ_BYTES);
        Arc::new(Self {
            config,
            started_at: Instant::now(),
        })
    }
}

pub fn handle_agent_request(state: &AgentState, req: &HttpRequest) -> HttpResponse {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => HttpResponse::json(
            200,
            &JsonValue::obj(vec![
                ("status", JsonValue::String("ok".to_string())),
                ("service", JsonValue::String("multi-laptop-node-agent".to_string())),
            ]),
        ),
        ("POST", "/tools/ping") => {
            if let Some(err) = check_bearer_auth(
                req,
                &state.config.token,
                "NODE_TOKEN is not configured on this node agent.",
            ) {
                return err;
            }
            tool_ping(state)
        }
        ("POST", "/tools/system_info") => {
            if let Some(err) = check_bearer_auth(
                req,
                &state.config.token,
                "NODE_TOKEN is not configured on this node agent.",
            ) {
                return err;
            }
            tool_system_info(state)
        }
        ("POST", "/tools/list_files") => {
            if let Some(err) = check_bearer_auth(
                req,
                &state.config.token,
                "NODE_TOKEN is not configured on this node agent.",
            ) {
                return err;
            }
            tool_list_files(state, req)
        }
        ("POST", "/tools/read_file") => {
            if let Some(err) = check_bearer_auth(
                req,
                &state.config.token,
                "NODE_TOKEN is not configured on this node agent.",
            ) {
                return err;
            }
            tool_read_file(state, req)
        }
        _ => HttpResponse::json(
            404,
            &JsonValue::obj(vec![("detail", JsonValue::String("Not Found".to_string()))]),
        ),
    }
}

fn unix_timestamp_rounded() -> f64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    (secs * 1000.0).round() / 1000.0
}

fn uptime_rounded(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 10.0).round() / 10.0
}

fn get_hostname() -> String {
    env::var("COMPUTERNAME")
        .or_else(|_| env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown-host".to_string())
}

fn tool_ping(state: &AgentState) -> HttpResponse {
    HttpResponse::json(
        200,
        &JsonValue::obj(vec![
            ("node_name", JsonValue::String(state.config.node_name.clone())),
            ("status", JsonValue::String("ok".to_string())),
            ("timestamp", JsonValue::Float(unix_timestamp_rounded())),
            ("uptime_seconds", JsonValue::Float(uptime_rounded(state.started_at))),
        ]),
    )
}

fn tool_system_info(state: &AgentState) -> HttpResponse {
    let cpu_count = std::thread::available_parallelism()
        .map(|n| n.get() as i64)
        .unwrap_or(1);
    let allow_root_exists = state.config.allow_root.exists();

    HttpResponse::json(
        200,
        &JsonValue::obj(vec![
            ("node_name", JsonValue::String(state.config.node_name.clone())),
            ("hostname", JsonValue::String(get_hostname())),
            ("os", JsonValue::String(env::consts::OS.to_string())),
            ("machine", JsonValue::String(env::consts::ARCH.to_string())),
            ("runtime", JsonValue::String("rust".to_string())),
            ("cpu_count", JsonValue::Int(cpu_count)),
            ("allow_root_exists", JsonValue::Bool(allow_root_exists)),
            ("uptime_seconds", JsonValue::Float(uptime_rounded(state.started_at))),
            ("timestamp", JsonValue::Float(unix_timestamp_rounded())),
        ]),
    )
}

/// Resolve `rel_path` strictly inside `root`, blocking traversal and symlink escapes.
pub fn resolve_safe_path(root: &Path, rel_path: &str) -> Result<PathBuf, HttpResponse> {
    if rel_path.contains('\0') {
        return Err(error_json(400, "Invalid path: null byte detected."));
    }

    let cleaned = rel_path.trim();
    let cleaned = if cleaned.is_empty() { "." } else { cleaned };

    // Reject Windows-style drive prefixes (e.g. C:\...) even on POSIX hosts.
    let bytes = cleaned.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(error_json(403, "Drive-prefixed absolute paths are not allowed."));
    }

    if cleaned.starts_with('/') || cleaned.starts_with('\\') || Path::new(cleaned).is_absolute() {
        return Err(error_json(403, "Absolute paths are not allowed."));
    }

    let root_resolved = fs::canonicalize(root)
        .map_err(|_| error_json(404, "Allowlisted root directory does not exist on this node."))?;

    // Check logical lexical traversal first so non-existent escape paths like `../outside.txt` return 403.
    let mut normalized = root_resolved.clone();
    for comp in Path::new(cleaned).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                if normalized == root_resolved || !normalized.pop() || !normalized.starts_with(&root_resolved) {
                    return Err(error_json(403, "Path escapes allowlisted root directory."));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(error_json(403, "Absolute paths are not allowed."));
            }
        }
    }

    // If the target exists (or is a symlink), canonicalize it to block symlink escapes.
    if normalized.exists() || normalized.symlink_metadata().is_ok() {
        let canonical = fs::canonicalize(&normalized)
            .map_err(|_| error_json(403, "Path escapes allowlisted root directory."))?;
        if !canonical.starts_with(&root_resolved) {
            return Err(error_json(403, "Path escapes allowlisted root directory."));
        }
        Ok(canonical)
    } else {
        Ok(normalized)
    }
}

fn tool_list_files(state: &AgentState, req: &HttpRequest) -> HttpResponse {
    let body = match parse_optional_json_object(&req.body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let rel_path = body
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or(".");
    let recursive = body
        .get("recursive")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let max_entries_raw = body
        .get("max_entries")
        .and_then(|v| v.as_i64())
        .unwrap_or(100);
    if max_entries_raw < 1 || max_entries_raw > MAX_LIST_ENTRIES as i64 {
        return error_json(422, "max_entries must be between 1 and 500.");
    }
    let max_entries = max_entries_raw as usize;

    if !state.config.allow_root.exists() {
        return error_json(404, "Allowlisted root directory does not exist on this node.");
    }

    let root_resolved = match fs::canonicalize(&state.config.allow_root) {
        Ok(p) => p,
        Err(_) => return error_json(404, "Allowlisted root directory does not exist on this node."),
    };

    let target_dir = match resolve_safe_path(&state.config.allow_root, rel_path) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    if !target_dir.exists() {
        return error_json(404, "Requested directory does not exist.");
    }
    if !target_dir.is_dir() {
        return error_json(400, "Requested path is not a directory.");
    }

    let mut raw_paths = Vec::new();
    collect_entries(&target_dir, recursive, &mut raw_paths);

    // Pair with POSIX relative path and sort
    let mut sortable: Vec<(String, PathBuf)> = raw_paths
        .into_iter()
        .filter_map(|p| {
            // Skip symlinks that escape the allowlisted root
            let resolved = fs::canonicalize(&p).ok()?;
            if !resolved.starts_with(&root_resolved) {
                return None;
            }
            let rel = to_posix_rel(&p, &root_resolved)?;
            Some((rel, p))
        })
        .collect();
    sortable.sort_by(|a, b| a.0.cmp(&b.0));

    let mut entries = Vec::new();
    let mut truncated = false;
    for (rel, path) in sortable {
        if entries.len() >= max_entries {
            truncated = true;
            break;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let meta = fs::metadata(&path).ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let entry_type = if is_dir { "dir" } else { "file" };
        let size_bytes = if !is_dir {
            meta.map(|m| JsonValue::Int(m.len() as i64)).unwrap_or(JsonValue::Null)
        } else {
            JsonValue::Null
        };

        entries.push(JsonValue::obj(vec![
            ("name", JsonValue::String(name)),
            ("path", JsonValue::String(rel)),
            ("type", JsonValue::String(entry_type.to_string())),
            ("size_bytes", size_bytes),
        ]));
    }

    let dir_rel = to_posix_rel(&target_dir, &root_resolved)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ".".to_string());
    let count = entries.len() as i64;

    HttpResponse::json(
        200,
        &JsonValue::obj(vec![
            ("node_name", JsonValue::String(state.config.node_name.clone())),
            ("path", JsonValue::String(dir_rel)),
            ("entries", JsonValue::Array(entries)),
            ("count", JsonValue::Int(count)),
            ("truncated", JsonValue::Bool(truncated)),
        ]),
    )
}

fn collect_entries(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let path = entry.path();
        out.push(path.clone());
        if recursive {
            // Only recurse into real directories (avoid symlink loops)
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if meta.is_dir() {
                    collect_entries(&path, true, out);
                }
            }
        }
    }
}

fn tool_read_file(state: &AgentState, req: &HttpRequest) -> HttpResponse {
    let body = match parse_optional_json_object(&req.body) {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let Some(rel_path) = body.get("path").and_then(|v| v.as_str()) else {
        return error_json(422, "Field 'path' is required.");
    };

    let max_bytes_raw = body
        .get("max_bytes")
        .and_then(|v| v.as_i64())
        .unwrap_or(DEFAULT_MAX_READ_BYTES as i64);
    if max_bytes_raw < 1 || max_bytes_raw > MAX_ALLOWED_READ_BYTES as i64 {
        return error_json(422, "max_bytes must be between 1 and 1048576.");
    }

    if !state.config.allow_root.exists() {
        return error_json(404, "Allowlisted root directory does not exist on this node.");
    }

    let root_resolved = match fs::canonicalize(&state.config.allow_root) {
        Ok(p) => p,
        Err(_) => return error_json(404, "Allowlisted root directory does not exist on this node."),
    };

    let target_file = match resolve_safe_path(&state.config.allow_root, rel_path) {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    if !target_file.exists() {
        return error_json(404, "Requested file does not exist.");
    }
    if !target_file.is_file() {
        return error_json(400, "Requested path is not a regular file.");
    }

    let limit = (max_bytes_raw as usize).min(state.config.max_read_bytes);
    let raw_size = fs::metadata(&target_file).map(|m| m.len() as i64).unwrap_or(0);

    let mut fh = match File::open(&target_file) {
        Ok(f) => f,
        Err(_) => return error_json(500, "Failed to open requested file."),
    };

    let mut buf = Vec::with_capacity(limit.min(65536) + 1);
    let mut handle = fh.by_ref().take((limit + 1) as u64);
    if handle.read_to_end(&mut buf).is_err() {
        return error_json(500, "Failed to read requested file.");
    }

    let truncated = buf.len() > limit;
    let slice = if truncated { &buf[..limit] } else { &buf[..] };
    let content = String::from_utf8_lossy(slice).into_owned();
    let rel = to_posix_rel(&target_file, &root_resolved).unwrap_or_else(|| rel_path.to_string());

    HttpResponse::json(
        200,
        &JsonValue::obj(vec![
            ("node_name", JsonValue::String(state.config.node_name.clone())),
            ("path", JsonValue::String(rel)),
            ("size_bytes", JsonValue::Int(raw_size)),
            ("truncated", JsonValue::Bool(truncated)),
            ("content", JsonValue::String(content)),
        ]),
    )
}

fn to_posix_rel(path: &Path, root: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    Some(parts.join("/"))
}

fn parse_optional_json_object(bytes: &[u8]) -> Result<JsonValue, HttpResponse> {
    if bytes.is_empty() {
        return Ok(JsonValue::Object(Vec::new()));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| error_json(400, "Invalid UTF-8 request body."))?;
    let val = parse_json(text).map_err(|_| error_json(400, "Invalid JSON request body."))?;
    if !val.is_object() {
        return Err(error_json(400, "Request body must be a JSON object."));
    }
    Ok(val)
}

fn error_json(status: u16, detail: &str) -> HttpResponse {
    HttpResponse::json(
        status,
        &JsonValue::obj(vec![("detail", JsonValue::String(detail.to_string()))]),
    )
}
