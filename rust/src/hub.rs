//! Central MCP Streamable HTTP hub (Rust equivalent of `hub_server.py`).

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::env::check_bearer_auth;
use crate::http::{http_request, ClientError, HttpRequest, HttpResponse};
use crate::json::{parse_json, JsonValue};

pub const PROTOCOL_VERSION: &str = "2025-03-26";
pub const SERVER_NAME: &str = "multi-laptop-mcp-bridge";
pub const SERVER_VERSION: &str = "0.1.0";

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub id: String,
    pub url: String,
    pub token_env: String,
    pub description: String,
}

#[derive(Debug, Clone)]
pub struct HubConfig {
    pub hub_token: String,
    pub nodes: Vec<NodeConfig>,
    pub timeout: Duration,
    pub env_override: Option<HashMap<String, String>>,
}

impl HubConfig {
    pub fn from_env() -> Result<Self, String> {
        let hub_token = env::var("HUB_TOKEN").unwrap_or_default();
        let config_path = env::var("NODES_CONFIG").unwrap_or_else(|_| "nodes.json".to_string());
        let nodes = load_nodes_config(Path::new(&config_path))?;
        let timeout_secs: f64 = env::var("NODE_TIMEOUT_SECONDS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5.0);
        let timeout = Duration::from_secs_f64(timeout_secs.max(0.1));

        Ok(Self {
            hub_token,
            nodes,
            timeout,
            env_override: None,
        })
    }
}

pub struct HubState {
    pub config: HubConfig,
    nodes_by_id: HashMap<String, NodeConfig>,
}

impl HubState {
    pub fn new(config: HubConfig) -> Arc<Self> {
        let mut nodes_by_id = HashMap::new();
        for n in &config.nodes {
            nodes_by_id.insert(n.id.clone(), n.clone());
        }
        Arc::new(Self {
            config,
            nodes_by_id,
        })
    }

    fn get_env(&self, name: &str) -> String {
        if let Some(ref map) = self.config.env_override {
            return map.get(name).cloned().unwrap_or_default();
        }
        env::var(name).unwrap_or_default()
    }

    fn resolve_node(&self, node_id: &str) -> Result<&NodeConfig, String> {
        if let Some(n) = self.nodes_by_id.get(node_id) {
            return Ok(n);
        }
        let mut keys: Vec<&str> = self.nodes_by_id.keys().map(|s| s.as_str()).collect();
        keys.sort();
        let available = if keys.is_empty() {
            "none".to_string()
        } else {
            keys.join(", ")
        };
        Err(format!(
            "Unknown node_id '{}'. Configured nodes: {}",
            node_id, available
        ))
    }
}

pub fn load_nodes_config(path: &Path) -> Result<Vec<NodeConfig>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {}", path.display(), e))?;
    let parsed = parse_json(&raw)?;
    let Some(nodes_val) = parsed.get("nodes") else {
        return Ok(Vec::new());
    };
    let Some(arr) = nodes_val.as_array() else {
        return Err("'nodes' must be a JSON array".to_string());
    };

    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let id = item
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty() && s.len() <= 64)
            .ok_or_else(|| "Invalid or missing node 'id'".to_string())?
            .to_string();
        let url = item
            .get("url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("Invalid or missing 'url' for node '{}'", id))?
            .to_string();
        let token_env = item
            .get("token_env")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("Invalid or missing 'token_env' for node '{}'", id))?
            .to_string();
        let description = item
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.push(NodeConfig {
            id,
            url,
            token_env,
            description,
        });
    }
    Ok(out)
}

pub fn handle_hub_request(state: &HubState, req: &HttpRequest) -> HttpResponse {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => HttpResponse::json(
            200,
            &JsonValue::obj(vec![
                ("status", JsonValue::String("ok".to_string())),
                ("service", JsonValue::String(SERVER_NAME.to_string())),
                ("node_count", JsonValue::Int(state.config.nodes.len() as i64)),
            ]),
        ),
        ("GET", "/nodes") => {
            if let Some(err) = check_bearer_auth(
                req,
                &state.config.hub_token,
                "HUB_TOKEN is not configured on this hub server.",
            ) {
                return err;
            }
            let results = check_all_nodes(state);
            let count = results.len() as i64;
            HttpResponse::json(
                200,
                &JsonValue::obj(vec![
                    ("nodes", JsonValue::Array(results)),
                    ("count", JsonValue::Int(count)),
                ]),
            )
        }
        ("DELETE", "/mcp") => {
            if let Some(err) = check_bearer_auth(
                req,
                &state.config.hub_token,
                "HUB_TOKEN is not configured on this hub server.",
            ) {
                return err;
            }
            HttpResponse::empty(204)
        }
        ("GET", "/mcp") => {
            if let Some(err) = check_bearer_auth(
                req,
                &state.config.hub_token,
                "HUB_TOKEN is not configured on this hub server.",
            ) {
                return err;
            }
            HttpResponse::empty(405).with_header("Allow", "POST, DELETE")
        }
        ("POST", "/mcp") => {
            if let Some(err) = check_bearer_auth(
                req,
                &state.config.hub_token,
                "HUB_TOKEN is not configured on this hub server.",
            ) {
                return err;
            }
            handle_mcp_post(state, req)
        }
        _ => HttpResponse::json(
            404,
            &JsonValue::obj(vec![("detail", JsonValue::String("Not Found".to_string()))]),
        ),
    }
}

fn handle_mcp_post(state: &HubState, req: &HttpRequest) -> HttpResponse {
    let body_str = match std::str::from_utf8(&req.body) {
        Ok(s) => s,
        Err(_) => {
            return HttpResponse::json(
                400,
                &jsonrpc_error(JsonValue::Null, -32700, "Parse error: invalid JSON."),
            );
        }
    };

    let body = match parse_json(body_str) {
        Ok(v) => v,
        Err(_) => {
            return HttpResponse::json(
                400,
                &jsonrpc_error(JsonValue::Null, -32700, "Parse error: invalid JSON."),
            );
        }
    };

    if !body.is_object() || body.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
        let req_id = body.get("id").cloned().unwrap_or(JsonValue::Null);
        return HttpResponse::json(
            400,
            &jsonrpc_error(req_id, -32600, "Invalid JSON-RPC request."),
        );
    }

    let req_id = match body.get("id") {
        Some(JsonValue::Null) | None => {
            // Notifications have no `id` field and expect 202 Accepted.
            return HttpResponse::empty(202);
        }
        Some(id) => id.clone(),
    };

    let method = body
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let params = body
        .get("params")
        .cloned()
        .unwrap_or_else(|| JsonValue::Object(Vec::new()));

    let session_id = req
        .header("mcp-session-id")
        .map(|s| s.to_string())
        .unwrap_or_else(generate_session_id);

    let resp_json = match method {
        "initialize" => jsonrpc_result(
            req_id,
            JsonValue::obj(vec![
                ("protocolVersion", JsonValue::String(PROTOCOL_VERSION.to_string())),
                (
                    "capabilities",
                    JsonValue::obj(vec![(
                        "tools",
                        JsonValue::obj(vec![("listChanged", JsonValue::Bool(false))]),
                    )]),
                ),
                (
                    "serverInfo",
                    JsonValue::obj(vec![
                        ("name", JsonValue::String(SERVER_NAME.to_string())),
                        ("version", JsonValue::String(SERVER_VERSION.to_string())),
                    ]),
                ),
            ]),
        ),
        "ping" => jsonrpc_result(req_id, JsonValue::Object(Vec::new())),
        "tools/list" => jsonrpc_result(
            req_id,
            JsonValue::obj(vec![("tools", mcp_tools_schema())]),
        ),
        "tools/call" => {
            let Some(tool_name) = params.get("name").and_then(|v| v.as_str()) else {
                return HttpResponse::json(
                    200,
                    &jsonrpc_error(req_id, -32602, "Invalid params: 'name' is required."),
                )
                .with_header("Mcp-Session-Id", &session_id);
            };
            let arguments = match params.get("arguments") {
                None | Some(JsonValue::Null) => JsonValue::Object(Vec::new()),
                Some(v) if v.is_object() => v.clone(),
                Some(_) => {
                    return HttpResponse::json(
                        200,
                        &jsonrpc_error(req_id, -32602, "Invalid params: 'arguments' must be an object."),
                    )
                    .with_header("Mcp-Session-Id", &session_id);
                }
            };
            let result = execute_tool(state, tool_name, &arguments);
            jsonrpc_result(req_id, result)
        }
        _ => jsonrpc_error(req_id, -32601, &format!("Method not found: {}", method)),
    };

    HttpResponse::json(200, &resp_json).with_header("Mcp-Session-Id", &session_id)
}

enum CallError {
    Timeout,
    Unreachable(String),
    Other(String),
}

fn call_node(
    state: &HubState,
    node: &NodeConfig,
    endpoint: &str,
    payload: Option<JsonValue>,
) -> Result<JsonValue, CallError> {
    let node_token = state.get_env(&node.token_env);
    if node_token.is_empty() {
        return Err(CallError::Other(format!(
            "Missing token environment variable '{}' for node '{}'.",
            node.token_env, node.id
        )));
    }

    let url = format!(
        "{}/{}",
        node.url.trim_end_matches('/'),
        endpoint.trim_start_matches('/')
    );
    let body_bytes = payload
        .unwrap_or_else(|| JsonValue::Object(Vec::new()))
        .to_compact_string()
        .into_bytes();
    let auth_val = format!("Bearer {}", node_token);

    let started = Instant::now();
    let resp = http_request(
        "POST",
        &url,
        &[
            ("Authorization", &auth_val),
            ("Content-Type", "application/json"),
        ],
        &body_bytes,
        state.config.timeout,
    )
    .map_err(|e| match e {
        ClientError::Timeout(_) => CallError::Timeout,
        ClientError::Connect(m) => CallError::Unreachable(format!("ConnectError: {}", m)),
        ClientError::Io(m) => CallError::Unreachable(m),
        ClientError::InvalidUrl(m) => CallError::Other(m),
    })?;
    let latency_ms = (started.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0;

    let resp_text = String::from_utf8_lossy(&resp.body);
    if resp.status >= 400 {
        let detail = parse_json(&resp_text)
            .ok()
            .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(|s| s.to_string()))
            .unwrap_or_else(|| resp_text.to_string());
        return Err(CallError::Other(format!(
            "Node '{}' returned HTTP {}: {}",
            node.id, resp.status, detail
        )));
    }

    let mut data = parse_json(&resp_text)
        .map_err(|e| CallError::Other(format!("Invalid JSON from node '{}': {}", node.id, e)))?;
    data.set_default("node_id", JsonValue::String(node.id.clone()));
    data.set_default("latency_ms", JsonValue::Float(latency_ms));
    Ok(data)
}

fn check_node_status(state: &HubState, node: &NodeConfig) -> JsonValue {
    match call_node(state, node, "/tools/ping", None) {
        Ok(res) => {
            let latency = res.get("latency_ms").cloned().unwrap_or(JsonValue::Null);
            let node_name = res.get("node_name").cloned().unwrap_or(JsonValue::Null);
            JsonValue::obj(vec![
                ("id", JsonValue::String(node.id.clone())),
                ("url", JsonValue::String(node.url.clone())),
                ("description", JsonValue::String(node.description.clone())),
                ("online", JsonValue::Bool(true)),
                ("latency_ms", latency),
                ("error", JsonValue::Null),
                ("node_name", node_name),
            ])
        }
        Err(err) => {
            let err_msg = match err {
                CallError::Timeout => "Timed out".to_string(),
                CallError::Unreachable(m) => format!("Unreachable ({})", m),
                CallError::Other(m) => m,
            };
            JsonValue::obj(vec![
                ("id", JsonValue::String(node.id.clone())),
                ("url", JsonValue::String(node.url.clone())),
                ("description", JsonValue::String(node.description.clone())),
                ("online", JsonValue::Bool(false)),
                ("latency_ms", JsonValue::Null),
                ("error", JsonValue::String(err_msg)),
            ])
        }
    }
}

fn check_all_nodes(state: &HubState) -> Vec<JsonValue> {
    thread::scope(|s| {
        let handles: Vec<_> = state
            .config
            .nodes
            .iter()
            .map(|node| s.spawn(move || check_node_status(state, node)))
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| {
                    JsonValue::obj(vec![
                        ("online", JsonValue::Bool(false)),
                        ("error", JsonValue::String("Worker thread panicked".to_string())),
                    ])
                })
            })
            .collect()
    })
}

fn execute_tool(state: &HubState, name: &str, args: &JsonValue) -> JsonValue {
    let format_call_err = |err: CallError| -> JsonValue {
        match err {
            CallError::Timeout => {
                tool_text_str(&format!("Node timed out while executing '{}'.", name), true)
            }
            CallError::Unreachable(m) => tool_text_str(
                &format!(
                    "Node is offline or unreachable while executing '{}' ({}).",
                    name, m
                ),
                true,
            ),
            CallError::Other(m) => tool_text_str(&m, true),
        }
    };

    match name {
        "list_nodes" => {
            let results = check_all_nodes(state);
            let count = results.len() as i64;
            tool_text_json(
                &JsonValue::obj(vec![
                    ("nodes", JsonValue::Array(results)),
                    ("count", JsonValue::Int(count)),
                ]),
                false,
            )
        }
        "node_ping" => {
            let node_id = args.get("node_id").and_then(|v| v.as_str()).unwrap_or("").trim();
            if node_id.is_empty() {
                return tool_text_str("Missing required argument 'node_id'.", true);
            }
            let node = match state.resolve_node(node_id) {
                Ok(n) => n,
                Err(m) => return tool_text_str(&m, true),
            };
            match call_node(state, node, "/tools/ping", None) {
                Ok(data) => tool_text_json(&data, false),
                Err(e) => format_call_err(e),
            }
        }
        "node_system_info" => {
            let node_id = args.get("node_id").and_then(|v| v.as_str()).unwrap_or("").trim();
            if node_id.is_empty() {
                return tool_text_str("Missing required argument 'node_id'.", true);
            }
            let node = match state.resolve_node(node_id) {
                Ok(n) => n,
                Err(m) => return tool_text_str(&m, true),
            };
            match call_node(state, node, "/tools/system_info", None) {
                Ok(data) => tool_text_json(&data, false),
                Err(e) => format_call_err(e),
            }
        }
        "node_list_files" => {
            let node_id = args.get("node_id").and_then(|v| v.as_str()).unwrap_or("").trim();
            if node_id.is_empty() {
                return tool_text_str("Missing required argument 'node_id'.", true);
            }
            let node = match state.resolve_node(node_id) {
                Ok(n) => n,
                Err(m) => return tool_text_str(&m, true),
            };
            let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            let recursive = args.get("recursive").and_then(|v| v.as_bool()).unwrap_or(false);
            let max_entries = args.get("max_entries").and_then(|v| v.as_i64()).unwrap_or(100);
            let payload = JsonValue::obj(vec![
                ("path", JsonValue::String(path.to_string())),
                ("recursive", JsonValue::Bool(recursive)),
                ("max_entries", JsonValue::Int(max_entries)),
            ]);
            match call_node(state, node, "/tools/list_files", Some(payload)) {
                Ok(data) => tool_text_json(&data, false),
                Err(e) => format_call_err(e),
            }
        }
        "node_read_file" => {
            let node_id = args.get("node_id").and_then(|v| v.as_str()).unwrap_or("").trim();
            let rel_path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            if node_id.is_empty() || rel_path.is_empty() {
                return tool_text_str("Arguments 'node_id' and 'path' are required.", true);
            }
            let node = match state.resolve_node(node_id) {
                Ok(n) => n,
                Err(m) => return tool_text_str(&m, true),
            };
            let max_bytes = args.get("max_bytes").and_then(|v| v.as_i64()).unwrap_or(262_144);
            let payload = JsonValue::obj(vec![
                ("path", JsonValue::String(rel_path.to_string())),
                ("max_bytes", JsonValue::Int(max_bytes)),
            ]);
            match call_node(state, node, "/tools/read_file", Some(payload)) {
                Ok(data) => tool_text_json(&data, false),
                Err(e) => format_call_err(e),
            }
        }
        _ => tool_text_str(&format!("Unknown tool '{}'.", name), true),
    }
}

fn jsonrpc_result(req_id: JsonValue, result: JsonValue) -> JsonValue {
    JsonValue::obj(vec![
        ("jsonrpc", JsonValue::String("2.0".to_string())),
        ("id", req_id),
        ("result", result),
    ])
}

fn jsonrpc_error(req_id: JsonValue, code: i64, message: &str) -> JsonValue {
    JsonValue::obj(vec![
        ("jsonrpc", JsonValue::String("2.0".to_string())),
        ("id", req_id),
        (
            "error",
            JsonValue::obj(vec![
                ("code", JsonValue::Int(code)),
                ("message", JsonValue::String(message.to_string())),
            ]),
        ),
    ])
}

fn tool_text_str(text: &str, is_error: bool) -> JsonValue {
    JsonValue::obj(vec![
        (
            "content",
            JsonValue::Array(vec![JsonValue::obj(vec![
                ("type", JsonValue::String("text".to_string())),
                ("text", JsonValue::String(text.to_string())),
            ])]),
        ),
        ("isError", JsonValue::Bool(is_error)),
    ])
}

fn tool_text_json(payload: &JsonValue, is_error: bool) -> JsonValue {
    tool_text_str(&payload.to_pretty_string(), is_error)
}

fn generate_session_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed) as u128;
    let pid = std::process::id() as u128;
    format!("{:016x}{:016x}", nanos as u64, ((pid << 32) ^ seq) as u64)
}

fn mcp_tools_schema() -> JsonValue {
    let node_id_prop = JsonValue::obj(vec![
        ("type", JsonValue::String("string".to_string())),
        (
            "description",
            JsonValue::String("Configured node ID (e.g. laptop-1).".to_string()),
        ),
    ]);

    JsonValue::Array(vec![
        JsonValue::obj(vec![
            ("name", JsonValue::String("list_nodes".to_string())),
            (
                "description",
                JsonValue::String(
                    "List all configured laptop nodes with live health status and latency.".to_string(),
                ),
            ),
            (
                "inputSchema",
                JsonValue::obj(vec![
                    ("type", JsonValue::String("object".to_string())),
                    ("properties", JsonValue::Object(Vec::new())),
                    ("additionalProperties", JsonValue::Bool(false)),
                ]),
            ),
        ]),
        JsonValue::obj(vec![
            ("name", JsonValue::String("node_ping".to_string())),
            (
                "description",
                JsonValue::String("Ping a specific laptop node and measure round-trip latency.".to_string()),
            ),
            (
                "inputSchema",
                JsonValue::obj(vec![
                    ("type", JsonValue::String("object".to_string())),
                    ("properties", JsonValue::obj(vec![("node_id", node_id_prop.clone())])),
                    ("required", JsonValue::Array(vec![JsonValue::String("node_id".to_string())])),
                    ("additionalProperties", JsonValue::Bool(false)),
                ]),
            ),
        ]),
        JsonValue::obj(vec![
            ("name", JsonValue::String("node_system_info".to_string())),
            (
                "description",
                JsonValue::String(
                    "Fetch safe system metadata (OS, CPU count, disk usage, uptime) from a laptop node."
                        .to_string(),
                ),
            ),
            (
                "inputSchema",
                JsonValue::obj(vec![
                    ("type", JsonValue::String("object".to_string())),
                    ("properties", JsonValue::obj(vec![("node_id", node_id_prop.clone())])),
                    ("required", JsonValue::Array(vec![JsonValue::String("node_id".to_string())])),
                    ("additionalProperties", JsonValue::Bool(false)),
                ]),
            ),
        ]),
        JsonValue::obj(vec![
            ("name", JsonValue::String("node_list_files".to_string())),
            (
                "description",
                JsonValue::String("List files inside the node's allowlisted root directory.".to_string()),
            ),
            (
                "inputSchema",
                JsonValue::obj(vec![
                    ("type", JsonValue::String("object".to_string())),
                    (
                        "properties",
                        JsonValue::obj(vec![
                            ("node_id", node_id_prop.clone()),
                            (
                                "path",
                                JsonValue::obj(vec![
                                    ("type", JsonValue::String("string".to_string())),
                                    ("default", JsonValue::String(".".to_string())),
                                    (
                                        "description",
                                        JsonValue::String(
                                            "Relative directory path inside the allowlisted root.".to_string(),
                                        ),
                                    ),
                                ]),
                            ),
                            (
                                "recursive",
                                JsonValue::obj(vec![
                                    ("type", JsonValue::String("boolean".to_string())),
                                    ("default", JsonValue::Bool(false)),
                                    (
                                        "description",
                                        JsonValue::String("List files recursively.".to_string()),
                                    ),
                                ]),
                            ),
                            (
                                "max_entries",
                                JsonValue::obj(vec![
                                    ("type", JsonValue::String("integer".to_string())),
                                    ("default", JsonValue::Int(100)),
                                    ("minimum", JsonValue::Int(1)),
                                    ("maximum", JsonValue::Int(500)),
                                ]),
                            ),
                        ]),
                    ),
                    ("required", JsonValue::Array(vec![JsonValue::String("node_id".to_string())])),
                    ("additionalProperties", JsonValue::Bool(false)),
                ]),
            ),
        ]),
        JsonValue::obj(vec![
            ("name", JsonValue::String("node_read_file".to_string())),
            (
                "description",
                JsonValue::String(
                    "Read a UTF-8 text file inside the node's allowlisted root directory.".to_string(),
                ),
            ),
            (
                "inputSchema",
                JsonValue::obj(vec![
                    ("type", JsonValue::String("object".to_string())),
                    (
                        "properties",
                        JsonValue::obj(vec![
                            ("node_id", node_id_prop),
                            (
                                "path",
                                JsonValue::obj(vec![
                                    ("type", JsonValue::String("string".to_string())),
                                    (
                                        "description",
                                        JsonValue::String(
                                            "Relative file path inside the allowlisted root.".to_string(),
                                        ),
                                    ),
                                ]),
                            ),
                            (
                                "max_bytes",
                                JsonValue::obj(vec![
                                    ("type", JsonValue::String("integer".to_string())),
                                    ("default", JsonValue::Int(262_144)),
                                    ("minimum", JsonValue::Int(1)),
                                    ("maximum", JsonValue::Int(1_048_576)),
                                ]),
                            ),
                        ]),
                    ),
                    (
                        "required",
                        JsonValue::Array(vec![
                            JsonValue::String("node_id".to_string()),
                            JsonValue::String("path".to_string()),
                        ]),
                    ),
                    ("additionalProperties", JsonValue::Bool(false)),
                ]),
            ),
        ]),
    ])
}
