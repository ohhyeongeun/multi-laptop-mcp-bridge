//! Central MCP Streamable HTTP (`/mcp`) hub aggregating multiple laptop node agents.
//!
//! Speaks MCP JSON-RPC 2.0 over HTTP at `/mcp` and enforces constant-time Bearer auth
//! via `HUB_TOKEN`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::auth::verify_bearer_auth;
use crate::{PROTOCOL_VERSION, SERVER_NAME, SERVER_VERSION};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    pub id: String,
    pub url: String,
    pub token_env: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HubNodesFile {
    #[serde(default)]
    pub nodes: Vec<NodeConfig>,
}

/// Load node definitions from a JSON file (returns empty list if file does not exist).
pub fn load_nodes_config(path: impl AsRef<Path>) -> Result<Vec<NodeConfig>, String> {
    let p = path.as_ref();
    if !p.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(p).map_err(|e| format!("Failed to read {}: {e}", p.display()))?;
    let parsed: HubNodesFile =
        serde_json::from_str(&raw).map_err(|e| format!("Invalid nodes config {}: {e}", p.display()))?;
    Ok(parsed.nodes)
}

pub struct HubConfig {
    pub hub_token: String,
    pub nodes: Vec<NodeConfig>,
    pub timeout_seconds: f64,
    /// Optional explicit env map (used in tests); falls back to `std::env::var`.
    pub env_lookup: Option<HashMap<String, String>>,
}

struct HubState {
    hub_token: String,
    nodes: Vec<NodeConfig>,
    nodes_by_id: HashMap<String, NodeConfig>,
    env_lookup: Option<HashMap<String, String>>,
    client: reqwest::Client,
}

impl HubState {
    fn get_env(&self, name: &str) -> String {
        if let Some(map) = &self.env_lookup {
            map.get(name).cloned().unwrap_or_default()
        } else {
            std::env::var(name).unwrap_or_default()
        }
    }

    fn resolve_node(&self, node_id: &str) -> Result<&NodeConfig, String> {
        if let Some(node) = self.nodes_by_id.get(node_id) {
            return Ok(node);
        }
        let mut ids: Vec<&str> = self.nodes_by_id.keys().map(|s| s.as_str()).collect();
        ids.sort();
        let available = if ids.is_empty() {
            "none".to_string()
        } else {
            ids.join(", ")
        };
        Err(format!(
            "Unknown node_id '{node_id}'. Configured nodes: {available}"
        ))
    }

    async fn call_node(
        &self,
        node: &NodeConfig,
        endpoint: &str,
        payload: Option<Value>,
    ) -> Result<Value, NodeCallError> {
        let node_token = self.get_env(&node.token_env);
        if node_token.is_empty() {
            return Err(NodeCallError::Other(format!(
                "Missing token environment variable '{}' for node '{}'.",
                node.token_env, node.id
            )));
        }

        let url = format!(
            "{}/{}",
            node.url.trim_end_matches('/'),
            endpoint.trim_start_matches('/')
        );
        let body = payload.unwrap_or_else(|| json!({}));

        let started = Instant::now();
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&node_token)
            .json(&body)
            .send()
            .await
            .map_err(|err| {
                if err.is_timeout() {
                    NodeCallError::Timeout
                } else {
                    NodeCallError::Unreachable(err.to_string())
                }
            })?;
        let latency_ms = (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;

        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| NodeCallError::Other(e.to_string()))?;

        if status.as_u16() >= 400 {
            let detail = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(String::from))
                .unwrap_or(text);
            return Err(NodeCallError::Other(format!(
                "Node '{}' returned HTTP {}: {}",
                node.id,
                status.as_u16(),
                detail
            )));
        }

        let mut data: Value = serde_json::from_str(&text)
            .map_err(|e| NodeCallError::Other(format!("Invalid JSON from node '{}': {e}", node.id)))?;
        if let Some(obj) = data.as_object_mut() {
            obj.entry("node_id").or_insert_with(|| json!(node.id));
            obj.entry("latency_ms").or_insert_with(|| json!(latency_ms));
        }
        Ok(data)
    }

    async fn check_node_status(&self, node: &NodeConfig) -> Value {
        let mut entry = Map::new();
        entry.insert("id".to_string(), json!(node.id));
        entry.insert("url".to_string(), json!(node.url));
        entry.insert("description".to_string(), json!(node.description));
        entry.insert("online".to_string(), json!(false));
        entry.insert("latency_ms".to_string(), Value::Null);
        entry.insert("error".to_string(), Value::Null);

        match self.call_node(node, "/tools/ping", None).await {
            Ok(res) => {
                entry.insert("online".to_string(), json!(true));
                if let Some(lat) = res.get("latency_ms") {
                    entry.insert("latency_ms".to_string(), lat.clone());
                }
                if let Some(name) = res.get("node_name") {
                    entry.insert("node_name".to_string(), name.clone());
                }
            }
            Err(NodeCallError::Timeout) => {
                entry.insert("error".to_string(), json!("Timed out"));
            }
            Err(NodeCallError::Unreachable(msg)) => {
                entry.insert("error".to_string(), json!(format!("Unreachable ({msg})")));
            }
            Err(NodeCallError::Other(msg)) => {
                entry.insert("error".to_string(), json!(msg));
            }
        }
        Value::Object(entry)
    }

    async fn check_all_nodes(self: &Arc<Self>) -> Vec<Value> {
        let mut set = JoinSet::new();
        for (idx, node) in self.nodes.iter().cloned().enumerate() {
            let state = Arc::clone(self);
            set.spawn(async move { (idx, state.check_node_status(&node).await) });
        }
        let mut ordered: Vec<(usize, Value)> = Vec::with_capacity(self.nodes.len());
        while let Some(res) = set.join_next().await {
            if let Ok(item) = res {
                ordered.push(item);
            }
        }
        ordered.sort_by_key(|(idx, _)| *idx);
        ordered.into_iter().map(|(_, v)| v).collect()
    }

    async fn execute_tool(self: &Arc<Self>, name: &str, args: &Map<String, Value>) -> Value {
        let outcome: Result<Value, NodeCallError> = match name {
            "list_nodes" => {
                let results = self.check_all_nodes().await;
                let count = results.len();
                Ok(json!({ "nodes": results, "count": count }))
            }
            "node_ping" => {
                let node_id = args
                    .get("node_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if node_id.is_empty() {
                    return tool_text_str("Missing required argument 'node_id'.", true);
                }
                match self.resolve_node(node_id) {
                    Ok(node) => self.call_node(node, "/tools/ping", None).await,
                    Err(msg) => return tool_text_str(&msg, true),
                }
            }
            "node_system_info" => {
                let node_id = args
                    .get("node_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if node_id.is_empty() {
                    return tool_text_str("Missing required argument 'node_id'.", true);
                }
                match self.resolve_node(node_id) {
                    Ok(node) => self.call_node(node, "/tools/system_info", None).await,
                    Err(msg) => return tool_text_str(&msg, true),
                }
            }
            "node_list_files" => {
                let node_id = args
                    .get("node_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if node_id.is_empty() {
                    return tool_text_str("Missing required argument 'node_id'.", true);
                }
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
                let recursive = args
                    .get("recursive")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let max_entries = args
                    .get("max_entries")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(100);
                match self.resolve_node(node_id) {
                    Ok(node) => {
                        self.call_node(
                            node,
                            "/tools/list_files",
                            Some(json!({
                                "path": path,
                                "recursive": recursive,
                                "max_entries": max_entries,
                            })),
                        )
                        .await
                    }
                    Err(msg) => return tool_text_str(&msg, true),
                }
            }
            "node_read_file" => {
                let node_id = args
                    .get("node_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                let rel_path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if node_id.is_empty() || rel_path.is_empty() {
                    return tool_text_str("Arguments 'node_id' and 'path' are required.", true);
                }
                let max_bytes = args
                    .get("max_bytes")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(262_144);
                match self.resolve_node(node_id) {
                    Ok(node) => {
                        self.call_node(
                            node,
                            "/tools/read_file",
                            Some(json!({
                                "path": rel_path,
                                "max_bytes": max_bytes,
                            })),
                        )
                        .await
                    }
                    Err(msg) => return tool_text_str(&msg, true),
                }
            }
            _ => return tool_text_str(&format!("Unknown tool '{name}'."), true),
        };

        match outcome {
            Ok(data) => tool_text_json(&data, false),
            Err(NodeCallError::Timeout) => {
                tool_text_str(&format!("Node timed out while executing '{name}'."), true)
            }
            Err(NodeCallError::Unreachable(detail)) => tool_text_str(
                &format!("Node is offline or unreachable while executing '{name}' ({detail})."),
                true,
            ),
            Err(NodeCallError::Other(msg)) => tool_text_str(&msg, true),
        }
    }
}

enum NodeCallError {
    Timeout,
    Unreachable(String),
    Other(String),
}

fn mcp_tools() -> Value {
    json!([
        {
            "name": "list_nodes",
            "description": "List all configured laptop nodes with live health status and latency.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "node_ping",
            "description": "Ping a specific laptop node and measure round-trip latency.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "node_id": {
                        "type": "string",
                        "description": "Configured node ID (e.g. laptop-1)."
                    }
                },
                "required": ["node_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "node_system_info",
            "description": "Fetch safe system metadata (OS, CPU count, memory, disk usage, uptime) from a laptop node.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "node_id": {
                        "type": "string",
                        "description": "Configured node ID (e.g. laptop-1)."
                    }
                },
                "required": ["node_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "node_list_files",
            "description": "List files inside the node's allowlisted root directory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "node_id": {
                        "type": "string",
                        "description": "Configured node ID (e.g. laptop-1)."
                    },
                    "path": {
                        "type": "string",
                        "default": ".",
                        "description": "Relative directory path inside the allowlisted root."
                    },
                    "recursive": {
                        "type": "boolean",
                        "default": false,
                        "description": "List files recursively."
                    },
                    "max_entries": {
                        "type": "integer",
                        "default": 100,
                        "minimum": 1,
                        "maximum": 500
                    }
                },
                "required": ["node_id"],
                "additionalProperties": false
            }
        },
        {
            "name": "node_read_file",
            "description": "Read a UTF-8 text file inside the node's allowlisted root directory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "node_id": {
                        "type": "string",
                        "description": "Configured node ID (e.g. laptop-1)."
                    },
                    "path": {
                        "type": "string",
                        "description": "Relative file path inside the allowlisted root."
                    },
                    "max_bytes": {
                        "type": "integer",
                        "default": 262144,
                        "minimum": 1,
                        "maximum": 1048576
                    }
                },
                "required": ["node_id", "path"],
                "additionalProperties": false
            }
        }
    ])
}

fn jsonrpc_result(req_id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "result": result,
    })
}

fn jsonrpc_error(req_id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn tool_text_str(text: &str, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

fn tool_text_json(payload: &Value, is_error: bool) -> Value {
    let text = serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string());
    tool_text_str(&text, is_error)
}

fn with_session_header(body: Value, session_id: &str) -> Response {
    let mut resp = Json(body).into_response();
    if let Ok(val) = HeaderValue::from_str(session_id) {
        resp.headers_mut()
            .insert(HeaderName::from_static("mcp-session-id"), val);
    }
    resp
}

/// Build the Axum router for the MCP Hub Server.
pub fn create_hub_router(config: HubConfig) -> Router {
    let timeout = Duration::from_secs_f64(config.timeout_seconds.max(0.1));
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .no_proxy()
        .build()
        .expect("Failed to build reqwest client");
    let nodes_by_id = config
        .nodes
        .iter()
        .cloned()
        .map(|n| (n.id.clone(), n))
        .collect();

    let state = Arc::new(HubState {
        hub_token: config.hub_token,
        nodes: config.nodes,
        nodes_by_id,
        env_lookup: config.env_lookup,
        client,
    });

    Router::new()
        .route("/health", get(health))
        .route("/nodes", get(nodes_status))
        .route("/mcp", post(mcp_post).get(mcp_get).delete(mcp_delete))
        .with_state(state)
}

async fn health(State(state): State<Arc<HubState>>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": SERVER_NAME,
        "node_count": state.nodes.len(),
    }))
}

async fn nodes_status(State(state): State<Arc<HubState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_bearer_auth(&headers, &state.hub_token, "HUB_TOKEN", "hub server") {
        return resp;
    }
    let results = state.check_all_nodes().await;
    let count = results.len();
    Json(json!({ "nodes": results, "count": count })).into_response()
}

async fn mcp_delete(State(state): State<Arc<HubState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_bearer_auth(&headers, &state.hub_token, "HUB_TOKEN", "hub server") {
        return resp;
    }
    StatusCode::NO_CONTENT.into_response()
}

async fn mcp_get(State(state): State<Arc<HubState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = verify_bearer_auth(&headers, &state.hub_token, "HUB_TOKEN", "hub server") {
        return resp;
    }
    let mut resp = StatusCode::METHOD_NOT_ALLOWED.into_response();
    resp.headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("POST, DELETE"));
    resp
}

async fn mcp_post(
    State(state): State<Arc<HubState>>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    if let Err(resp) = verify_bearer_auth(&headers, &state.hub_token, "HUB_TOKEN", "hub server") {
        return resp;
    }

    let body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(jsonrpc_error(
                    Value::Null,
                    -32700,
                    "Parse error: invalid JSON.",
                )),
            )
                .into_response();
        }
    };

    let Some(obj) = body.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(jsonrpc_error(
                Value::Null,
                -32600,
                "Invalid JSON-RPC request.",
            )),
        )
            .into_response();
    };

    if obj.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
        let req_id = obj.get("id").cloned().unwrap_or(Value::Null);
        return (
            StatusCode::BAD_REQUEST,
            Json(jsonrpc_error(req_id, -32600, "Invalid JSON-RPC request.")),
        )
            .into_response();
    }

    let req_id = match obj.get("id") {
        None | Some(Value::Null) => {
            // Notifications have no `id` and expect 202 Accepted.
            return StatusCode::ACCEPTED.into_response();
        }
        Some(id) => id.clone(),
    };

    let session_id = headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| Uuid::new_v4().simple().to_string());

    let method = obj.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = obj.get("params");

    match method {
        "initialize" => with_session_header(
            jsonrpc_result(
                req_id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
                }),
            ),
            &session_id,
        ),
        "ping" => with_session_header(jsonrpc_result(req_id, json!({})), &session_id),
        "tools/list" => with_session_header(
            jsonrpc_result(req_id, json!({ "tools": mcp_tools() })),
            &session_id,
        ),
        "tools/call" => {
            let Some(params_obj) = params.and_then(|v| v.as_object()) else {
                return with_session_header(
                    jsonrpc_error(req_id, -32602, "Invalid params: 'name' is required."),
                    &session_id,
                );
            };
            let Some(tool_name) = params_obj.get("name").and_then(|v| v.as_str()) else {
                return with_session_header(
                    jsonrpc_error(req_id, -32602, "Invalid params: 'name' is required."),
                    &session_id,
                );
            };
            let empty_map = Map::new();
            let arguments = match params_obj.get("arguments") {
                None | Some(Value::Null) => &empty_map,
                Some(Value::Object(map)) => map,
                Some(_) => {
                    return with_session_header(
                        jsonrpc_error(
                            req_id,
                            -32602,
                            "Invalid params: 'arguments' must be an object.",
                        ),
                        &session_id,
                    );
                }
            };
            let result = state.execute_tool(tool_name, arguments).await;
            with_session_header(jsonrpc_result(req_id, result), &session_id)
        }
        _ => with_session_header(
            jsonrpc_error(req_id, -32601, format!("Method not found: {method}")),
            &session_id,
        ),
    }
}
