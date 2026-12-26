//! Lightweight read-only MCP node agent run on each laptop.
//!
//! Restricts all filesystem access to an allowlisted root directory, blocks
//! path traversal and symlink escapes, and reports native OS/CPU/RAM/disk
//! metrics via `sysinfo`.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sysinfo::{Disks, System};

use crate::auth::verify_bearer_auth;

pub const DEFAULT_MAX_READ_BYTES: usize = 262_144; // 256 KiB
pub const MAX_ALLOWED_READ_BYTES: usize = 1_048_576; // 1 MiB
pub const MAX_LIST_ENTRIES: usize = 500;

#[derive(Debug, Clone)]
pub struct NodeAgentConfig {
    pub token: String,
    pub allow_root: PathBuf,
    pub node_name: String,
    pub max_read_bytes: usize,
}

impl NodeAgentConfig {
    pub fn new(
        token: impl Into<String>,
        allow_root: impl Into<PathBuf>,
        node_name: Option<String>,
        max_read_bytes: usize,
    ) -> Self {
        let name = node_name
            .filter(|s| !s.trim().is_empty())
            .or_else(System::host_name)
            .unwrap_or_else(|| "unknown-node".to_string());
        let clamped_max = max_read_bytes.clamp(1, MAX_ALLOWED_READ_BYTES);
        Self {
            token: token.into(),
            allow_root: allow_root.into(),
            node_name: name,
            max_read_bytes: clamped_max,
        }
    }
}

struct NodeState {
    config: NodeAgentConfig,
    started_at: Instant,
}

#[derive(Debug, Deserialize)]
pub struct ListFilesRequest {
    #[serde(default = "default_dot")]
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default = "default_max_entries")]
    pub max_entries: usize,
}

fn default_dot() -> String {
    ".".to_string()
}

fn default_max_entries() -> usize {
    100
}

#[derive(Debug, Deserialize)]
pub struct ReadFileRequest {
    pub path: String,
    #[serde(default = "default_read_bytes")]
    pub max_bytes: usize,
}

fn default_read_bytes() -> usize {
    DEFAULT_MAX_READ_BYTES
}

#[derive(Debug, Serialize)]
struct FileEntry {
    name: String,
    path: String,
    #[serde(rename = "type")]
    entry_type: &'static str,
    size_bytes: Option<u64>,
}

fn json_error(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({ "detail": detail.into() }))).into_response()
}

/// Resolve `rel_path` strictly inside `root`, blocking traversal, absolute paths,
/// Windows drive prefixes, null bytes, and symlink escapes.
pub fn resolve_safe_path(root: &Path, rel_path: &str) -> Result<PathBuf, (StatusCode, String)> {
    if rel_path.contains('\0') {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid path: null byte detected.".to_string(),
        ));
    }

    let cleaned = rel_path.trim();
    let cleaned = if cleaned.is_empty() { "." } else { cleaned };

    // Reject Windows-style drive prefixes (e.g. C:\...) on all platforms.
    let bytes = cleaned.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err((
            StatusCode::FORBIDDEN,
            "Drive-prefixed absolute paths are not allowed.".to_string(),
        ));
    }

    if cleaned.starts_with('/') || cleaned.starts_with('\\') || Path::new(cleaned).is_absolute() {
        return Err((
            StatusCode::FORBIDDEN,
            "Absolute paths are not allowed.".to_string(),
        ));
    }

    let root_resolved = fs::canonicalize(root).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            "Allowlisted root directory does not exist on this node.".to_string(),
        )
    })?;

    // Check lexical containment first so nonexistent traversal like `../missing` is 403.
    let mut normalized = root_resolved.clone();
    let mut depth: usize = 0;
    for comp in Path::new(cleaned).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                normalized.push(part);
                depth += 1;
            }
            Component::ParentDir => {
                if depth == 0 {
                    return Err((
                        StatusCode::FORBIDDEN,
                        "Path escapes allowlisted root directory.".to_string(),
                    ));
                }
                normalized.pop();
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Absolute paths are not allowed.".to_string(),
                ));
            }
        }
    }

    // If the target (or symlink) exists, canonicalize to defeat symlink escapes.
    if normalized.symlink_metadata().is_ok() {
        let target = fs::canonicalize(&normalized).map_err(|_| {
            (
                StatusCode::FORBIDDEN,
                "Path escapes allowlisted root directory.".to_string(),
            )
        })?;
        if !target.starts_with(&root_resolved) {
            return Err((
                StatusCode::FORBIDDEN,
                "Path escapes allowlisted root directory.".to_string(),
            ));
        }
        return Ok(target);
    }

    Ok(normalized)
}

fn to_posix_relative(root_resolved: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root_resolved).unwrap_or(path);
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn unix_timestamp_millis() -> f64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    (secs * 1000.0).round() / 1000.0
}

fn uptime_tenths(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 10.0).round() / 10.0
}

fn collect_entries(
    dir: &Path,
    recursive: bool,
    out: &mut Vec<PathBuf>,
) -> Result<(), std::io::Error> {
    let mut children: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|res| res.ok().map(|e| e.path()))
        .collect();
    children.sort();
    for child in children {
        let is_dir = child
            .symlink_metadata()
            .map(|m| m.is_dir())
            .unwrap_or(false);
        out.push(child.clone());
        if recursive && is_dir {
            let _ = collect_entries(&child, true, out);
        }
    }
    Ok(())
}

/// Build the Axum router for the node agent.
pub fn create_node_router(config: NodeAgentConfig) -> Router {
    let state = Arc::new(NodeState {
        config,
        started_at: Instant::now(),
    });
    Router::new()
        .route("/health", get(health))
        .route("/tools/ping", post(tool_ping))
        .route("/tools/system_info", post(tool_system_info))
        .route("/tools/list_files", post(tool_list_files))
        .route("/tools/read_file", post(tool_read_file))
        .with_state(state)
}

async fn health() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "multi-laptop-node-agent",
    }))
}

async fn tool_ping(State(state): State<Arc<NodeState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_bearer_auth(&headers, &state.config.token, "NODE_TOKEN", "node agent") {
        return resp;
    }
    Json(json!({
        "node_name": state.config.node_name,
        "status": "ok",
        "timestamp": unix_timestamp_millis(),
        "uptime_seconds": uptime_tenths(state.started_at),
    }))
    .into_response()
}

async fn tool_system_info(State(state): State<Arc<NodeState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_bearer_auth(&headers, &state.config.token, "NODE_TOKEN", "node agent") {
        return resp;
    }

    let allow_root = state.config.allow_root.clone();
    let node_name = state.config.node_name.clone();
    let uptime = uptime_tenths(state.started_at);

    let info = tokio::task::spawn_blocking(move || {
        let mut sys = System::new();
        sys.refresh_memory();
        sys.refresh_cpu_list(sysinfo::CpuRefreshKind::nothing());

        let allow_root_exists = allow_root.exists();
        let disk_info = if allow_root_exists {
            let target_path = fs::canonicalize(&allow_root).unwrap_or(allow_root);
            let target_str = target_path.to_string_lossy();
            let target_clean = target_str.strip_prefix(r"\\?\").unwrap_or(&target_str);
            let target_norm = Path::new(target_clean);

            let disks = Disks::new_with_refreshed_list();
            disks
                .list()
                .iter()
                .filter(|d| target_norm.starts_with(d.mount_point()))
                .max_by_key(|d| d.mount_point().as_os_str().len())
                .map(|d| {
                    let total = d.total_space();
                    let free = d.available_space();
                    let used = total.saturating_sub(free);
                    json!({
                        "total_bytes": total,
                        "used_bytes": used,
                        "free_bytes": free,
                    })
                })
        } else {
            None
        };

        json!({
            "node_name": node_name,
            "hostname": System::host_name().unwrap_or_default(),
            "os": System::name().unwrap_or_else(|| std::env::consts::OS.to_string()),
            "os_release": System::os_version().unwrap_or_default(),
            "machine": System::cpu_arch(),
            "runtime": "rust",
            "cpu_count": sys.cpus().len(),
            "memory": {
                "total_bytes": sys.total_memory(),
                "used_bytes": sys.used_memory(),
                "available_bytes": sys.available_memory(),
            },
            "allow_root_exists": allow_root_exists,
            "disk": disk_info,
            "uptime_seconds": uptime,
            "timestamp": unix_timestamp_millis(),
        })
    })
    .await
    .unwrap_or_else(|e| json!({ "error": format!("Failed to collect system info: {e}") }));

    Json(info).into_response()
}

async fn tool_list_files(
    State(state): State<Arc<NodeState>>,
    headers: HeaderMap,
    Json(payload): Json<ListFilesRequest>,
) -> Response {
    if let Err(resp) = verify_bearer_auth(&headers, &state.config.token, "NODE_TOKEN", "node agent") {
        return resp;
    }
    if payload.max_entries < 1 || payload.max_entries > MAX_LIST_ENTRIES {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("max_entries must be between 1 and {MAX_LIST_ENTRIES}."),
        );
    }
    if !state.config.allow_root.exists() {
        return json_error(
            StatusCode::NOT_FOUND,
            "Allowlisted root directory does not exist on this node.",
        );
    }

    let target_dir = match resolve_safe_path(&state.config.allow_root, &payload.path) {
        Ok(p) => p,
        Err((status, msg)) => return json_error(status, msg),
    };
    if !target_dir.exists() {
        return json_error(StatusCode::NOT_FOUND, "Requested directory does not exist.");
    }
    if !target_dir.is_dir() {
        return json_error(StatusCode::BAD_REQUEST, "Requested path is not a directory.");
    }

    let root_resolved = match fs::canonicalize(&state.config.allow_root) {
        Ok(p) => p,
        Err(_) => {
            return json_error(
                StatusCode::NOT_FOUND,
                "Allowlisted root directory does not exist on this node.",
            )
        }
    };

    let mut raw_paths = Vec::new();
    if let Err(err) = collect_entries(&target_dir, payload.recursive, &mut raw_paths) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string());
    }

    // Sort by POSIX relative path for deterministic output matching Python.
    raw_paths.sort_by_key(|p| to_posix_relative(&root_resolved, p));

    let mut entries = Vec::new();
    let mut truncated = false;

    for entry in raw_paths {
        // Skip symlinks that escape the allowlisted root.
        let Ok(resolved_entry) = fs::canonicalize(&entry) else {
            continue;
        };
        if !resolved_entry.starts_with(&root_resolved) {
            continue;
        }

        if entries.len() >= payload.max_entries {
            truncated = true;
            break;
        }

        let name = entry
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let rel = to_posix_relative(&root_resolved, &entry);
        let is_dir = resolved_entry.is_dir();
        let size_bytes = if is_dir {
            None
        } else {
            fs::metadata(&resolved_entry).ok().map(|m| m.len())
        };
        entries.push(FileEntry {
            name,
            path: rel,
            entry_type: if is_dir { "dir" } else { "file" },
            size_bytes,
        });
    }

    let dir_rel = to_posix_relative(&root_resolved, &target_dir);
    Json(json!({
        "node_name": state.config.node_name,
        "path": dir_rel,
        "entries": entries,
        "count": entries.len(),
        "truncated": truncated,
    }))
    .into_response()
}

async fn tool_read_file(
    State(state): State<Arc<NodeState>>,
    headers: HeaderMap,
    Json(payload): Json<ReadFileRequest>,
) -> Response {
    if let Err(resp) = verify_bearer_auth(&headers, &state.config.token, "NODE_TOKEN", "node agent") {
        return resp;
    }
    if payload.max_bytes < 1 || payload.max_bytes > MAX_ALLOWED_READ_BYTES {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("max_bytes must be between 1 and {MAX_ALLOWED_READ_BYTES}."),
        );
    }
    if !state.config.allow_root.exists() {
        return json_error(
            StatusCode::NOT_FOUND,
            "Allowlisted root directory does not exist on this node.",
        );
    }

    let target_file = match resolve_safe_path(&state.config.allow_root, &payload.path) {
        Ok(p) => p,
        Err((status, msg)) => return json_error(status, msg),
    };
    if !target_file.exists() {
        return json_error(StatusCode::NOT_FOUND, "Requested file does not exist.");
    }
    if !target_file.is_file() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Requested path is not a regular file.",
        );
    }

    let root_resolved = match fs::canonicalize(&state.config.allow_root) {
        Ok(p) => p,
        Err(_) => {
            return json_error(
                StatusCode::NOT_FOUND,
                "Allowlisted root directory does not exist on this node.",
            )
        }
    };

    let limit = payload.max_bytes.min(state.config.max_read_bytes);
    let raw_size = match fs::metadata(&target_file) {
        Ok(m) => m.len(),
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let file = match File::open(&target_file) {
        Ok(f) => f,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let mut buf = Vec::with_capacity(limit.min(65_536) + 1);
    if let Err(e) = file.take((limit + 1) as u64).read_to_end(&mut buf) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let truncated = buf.len() > limit;
    if truncated {
        buf.truncate(limit);
    }
    let content = String::from_utf8_lossy(&buf).into_owned();

    Json(json!({
        "node_name": state.config.node_name,
        "path": to_posix_relative(&root_resolved, &target_file),
        "size_bytes": raw_size,
        "truncated": truncated,
        "content": content,
    }))
    .into_response()
}
