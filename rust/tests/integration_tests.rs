use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mcp_bridge::agent::{handle_agent_request, AgentConfig, AgentState, DEFAULT_MAX_READ_BYTES};
use mcp_bridge::http::{http_request, spawn_server, HttpResponse};
use mcp_bridge::hub::{handle_hub_request, HubConfig, HubState, NodeConfig};
use mcp_bridge::json::{parse_json, JsonValue};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn make_temp_shared_dir() -> (PathBuf, PathBuf) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!(
        "mcp_bridge_test_{}_{}_{}",
        std::process::id(),
        nanos,
        seq
    ));
    let shared = base.join("shared");
    fs::create_dir_all(shared.join("notes")).unwrap();
    fs::write(shared.join("hello.txt"), "hello from laptop").unwrap();
    fs::write(shared.join("notes").join("todo.md"), "- test mcp bridge\n").unwrap();
    fs::write(base.join("outside_secret.txt"), "TOP_SECRET").unwrap();
    (base, shared)
}

fn post_json(url: &str, token: Option<&str>, body: &JsonValue) -> HttpResponse {
    let payload = body.to_compact_string().into_bytes();
    let auth_val = token.map(|t| format!("Bearer {}", t));
    let mut headers: Vec<(&str, &str)> = vec![("Content-Type", "application/json")];
    if let Some(ref a) = auth_val {
        headers.push(("Authorization", a.as_str()));
    }
    http_request("POST", url, &headers, &payload, Duration::from_secs(5)).unwrap()
}

fn body_json(resp: &HttpResponse) -> JsonValue {
    let text = String::from_utf8_lossy(&resp.body);
    parse_json(&text).unwrap_or_else(|e| panic!("Invalid JSON '{}': {}", text, e))
}

#[test]
fn test_node_health_and_auth_rejection() {
    let (base, shared) = make_temp_shared_dir();
    let state = AgentState::new(AgentConfig {
        token: "node-secret-1".to_string(),
        allow_root: shared,
        node_name: "laptop-1".to_string(),
        max_read_bytes: DEFAULT_MAX_READ_BYTES,
    });
    let server = spawn_server("127.0.0.1:0", move |req| handle_agent_request(&state, req)).unwrap();
    let base_url = format!("http://{}", server.addr);

    // /health is unauthenticated
    let health = http_request("GET", &format!("{}/health", base_url), &[], &[], Duration::from_secs(5)).unwrap();
    assert_eq!(health.status, 200);
    assert_eq!(body_json(&health).get("status").and_then(|v| v.as_str()), Some("ok"));

    // Missing Authorization header -> 401
    let r_no_auth = post_json(&format!("{}/tools/ping", base_url), None, &JsonValue::Object(vec![]));
    assert_eq!(r_no_auth.status, 401);

    // Wrong scheme -> 401
    let r_basic = http_request(
        "POST",
        &format!("{}/tools/ping", base_url),
        &[("Authorization", "Basic abc")],
        b"{}",
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(r_basic.status, 401);

    // Wrong token -> 401
    let r_wrong = post_json(&format!("{}/tools/ping", base_url), Some("wrong"), &JsonValue::Object(vec![]));
    assert_eq!(r_wrong.status, 401);

    // Valid token -> 200
    let ok = post_json(&format!("{}/tools/ping", base_url), Some("node-secret-1"), &JsonValue::Object(vec![]));
    assert_eq!(ok.status, 200);
    assert_eq!(body_json(&ok).get("node_name").and_then(|v| v.as_str()), Some("laptop-1"));

    server.stop();
    let _ = fs::remove_dir_all(base);
}

#[test]
fn test_node_fails_closed_without_token() {
    let (base, shared) = make_temp_shared_dir();
    let state = AgentState::new(AgentConfig {
        token: String::new(),
        allow_root: shared,
        node_name: "unconfigured".to_string(),
        max_read_bytes: DEFAULT_MAX_READ_BYTES,
    });
    let server = spawn_server("127.0.0.1:0", move |req| handle_agent_request(&state, req)).unwrap();
    let resp = post_json(
        &format!("http://{}/tools/ping", server.addr),
        Some("anything"),
        &JsonValue::Object(vec![]),
    );
    assert_eq!(resp.status, 503);

    server.stop();
    let _ = fs::remove_dir_all(base);
}

#[test]
fn test_node_blocks_path_traversal_and_reads_valid_files() {
    let (base, shared) = make_temp_shared_dir();
    let state = AgentState::new(AgentConfig {
        token: "tok".to_string(),
        allow_root: shared,
        node_name: "laptop-1".to_string(),
        max_read_bytes: DEFAULT_MAX_READ_BYTES,
    });
    let server = spawn_server("127.0.0.1:0", move |req| handle_agent_request(&state, req)).unwrap();
    let url = format!("http://{}/tools/read_file", server.addr);

    // Parent traversal -> 403
    let r1 = post_json(&url, Some("tok"), &JsonValue::obj(vec![("path", JsonValue::String("../outside_secret.txt".to_string()))]));
    assert_eq!(r1.status, 403);

    // Absolute POSIX path -> 403
    let r2 = post_json(&url, Some("tok"), &JsonValue::obj(vec![("path", JsonValue::String("/etc/passwd".to_string()))]));
    assert_eq!(r2.status, 403);

    // Windows drive prefix -> 403
    let r3 = post_json(
        &url,
        Some("tok"),
        &JsonValue::obj(vec![("path", JsonValue::String("C:\\Windows\\System32\\drivers\\etc\\hosts".to_string()))]),
    );
    assert_eq!(r3.status, 403);

    // Null byte -> 400
    let r4 = post_json(&url, Some("tok"), &JsonValue::obj(vec![("path", JsonValue::String("hello.txt\0.png".to_string()))]));
    assert_eq!(r4.status, 400);

    // Valid read inside allowlisted root -> 200
    let ok = post_json(&url, Some("tok"), &JsonValue::obj(vec![("path", JsonValue::String("notes/todo.md".to_string()))]));
    assert_eq!(ok.status, 200);
    let content = body_json(&ok).get("content").and_then(|v| v.as_str()).unwrap().to_string();
    assert!(content.contains("test mcp bridge"));

    server.stop();
    let _ = fs::remove_dir_all(base);
}

#[test]
fn test_node_read_file_truncation() {
    let (base, shared) = make_temp_shared_dir();
    fs::write(shared.join("big.txt"), "A".repeat(500)).unwrap();

    let state = AgentState::new(AgentConfig {
        token: "tok".to_string(),
        allow_root: shared,
        node_name: "laptop-1".to_string(),
        max_read_bytes: 120,
    });
    let server = spawn_server("127.0.0.1:0", move |req| handle_agent_request(&state, req)).unwrap();
    let resp = post_json(
        &format!("http://{}/tools/read_file", server.addr),
        Some("tok"),
        &JsonValue::obj(vec![
            ("path", JsonValue::String("big.txt".to_string())),
            ("max_bytes", JsonValue::Int(500)),
        ]),
    );
    assert_eq!(resp.status, 200);
    let body = body_json(&resp);
    assert_eq!(body.get("truncated").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(body.get("content").and_then(|v| v.as_str()).unwrap().len(), 120);

    server.stop();
    let _ = fs::remove_dir_all(base);
}

#[test]
fn test_hub_auth_and_mcp_protocol_end_to_end() {
    let (base1, shared1) = make_temp_shared_dir();
    let (base2, shared2) = make_temp_shared_dir();

    // Start two real Rust node agents
    let agent1_state = AgentState::new(AgentConfig {
        token: "tok-1".to_string(),
        allow_root: shared1,
        node_name: "laptop-1".to_string(),
        max_read_bytes: DEFAULT_MAX_READ_BYTES,
    });
    let agent1 = spawn_server("127.0.0.1:0", move |req| handle_agent_request(&agent1_state, req)).unwrap();

    let agent2_state = AgentState::new(AgentConfig {
        token: "tok-2".to_string(),
        allow_root: shared2,
        node_name: "laptop-2".to_string(),
        max_read_bytes: DEFAULT_MAX_READ_BYTES,
    });
    let agent2 = spawn_server("127.0.0.1:0", move |req| handle_agent_request(&agent2_state, req)).unwrap();

    // Reserve a closed port for offline laptop-3
    let unused_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };

    let mut env_map = HashMap::new();
    env_map.insert("NODE_TOKEN_1".to_string(), "tok-1".to_string());
    env_map.insert("NODE_TOKEN_2".to_string(), "tok-2".to_string());
    env_map.insert("NODE_TOKEN_3".to_string(), "tok-3".to_string());

    let hub_state = HubState::new(HubConfig {
        hub_token: "hub-secret".to_string(),
        nodes: vec![
            NodeConfig {
                id: "laptop-1".to_string(),
                url: format!("http://{}", agent1.addr),
                token_env: "NODE_TOKEN_1".to_string(),
                description: "Primary laptop".to_string(),
            },
            NodeConfig {
                id: "laptop-2".to_string(),
                url: format!("http://{}", agent2.addr),
                token_env: "NODE_TOKEN_2".to_string(),
                description: "Secondary laptop".to_string(),
            },
            NodeConfig {
                id: "laptop-3".to_string(),
                url: format!("http://127.0.0.1:{}", unused_port),
                token_env: "NODE_TOKEN_3".to_string(),
                description: "Offline laptop".to_string(),
            },
        ],
        timeout: Duration::from_secs(2),
        env_override: Some(env_map),
    });
    let hub = spawn_server("127.0.0.1:0", move |req| handle_hub_request(&hub_state, req)).unwrap();
    let hub_url = format!("http://{}", hub.addr);

    // Auth required on /mcp and /nodes
    let unauth_mcp = post_json(
        &format!("{}/mcp", hub_url),
        None,
        &JsonValue::obj(vec![
            ("jsonrpc", JsonValue::String("2.0".to_string())),
            ("id", JsonValue::Int(1)),
            ("method", JsonValue::String("ping".to_string())),
        ]),
    );
    assert_eq!(unauth_mcp.status, 401);

    let unauth_nodes = http_request("GET", &format!("{}/nodes", hub_url), &[], &[], Duration::from_secs(5)).unwrap();
    assert_eq!(unauth_nodes.status, 401);

    // initialize
    let init_resp = post_json(
        &format!("{}/mcp", hub_url),
        Some("hub-secret"),
        &JsonValue::obj(vec![
            ("jsonrpc", JsonValue::String("2.0".to_string())),
            ("id", JsonValue::Int(1)),
            ("method", JsonValue::String("initialize".to_string())),
            ("params", JsonValue::Object(vec![])),
        ]),
    );
    assert_eq!(init_resp.status, 200);
    assert!(init_resp.header("Mcp-Session-Id").is_some());
    let init_json = body_json(&init_resp);
    assert_eq!(
        init_json
            .get("result")
            .and_then(|r| r.get("serverInfo"))
            .and_then(|s| s.get("name"))
            .and_then(|n| n.as_str()),
        Some("multi-laptop-mcp-bridge")
    );

    // notifications/initialized -> 202
    let notif = post_json(
        &format!("{}/mcp", hub_url),
        Some("hub-secret"),
        &JsonValue::obj(vec![
            ("jsonrpc", JsonValue::String("2.0".to_string())),
            ("method", JsonValue::String("notifications/initialized".to_string())),
        ]),
    );
    assert_eq!(notif.status, 202);

    // DELETE /mcp -> 204, GET /mcp -> 405
    let del = http_request(
        "DELETE",
        &format!("{}/mcp", hub_url),
        &[("Authorization", "Bearer hub-secret")],
        &[],
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(del.status, 204);

    let get_mcp = http_request(
        "GET",
        &format!("{}/mcp", hub_url),
        &[("Authorization", "Bearer hub-secret")],
        &[],
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(get_mcp.status, 405);

    // tools/list
    let tools_resp = post_json(
        &format!("{}/mcp", hub_url),
        Some("hub-secret"),
        &JsonValue::obj(vec![
            ("jsonrpc", JsonValue::String("2.0".to_string())),
            ("id", JsonValue::Int(2)),
            ("method", JsonValue::String("tools/list".to_string())),
        ]),
    );
    let tools_json = body_json(&tools_resp);
    let tools = tools_json
        .get("result")
        .and_then(|r| r.get("tools"))
        .and_then(|t| t.as_array())
        .unwrap();
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(|n| n.as_str()))
        .collect();
    for expected in ["list_nodes", "node_ping", "node_system_info", "node_list_files", "node_read_file"] {
        assert!(names.contains(&expected), "Missing tool {}", expected);
    }

    // list_nodes aggregates online + offline nodes gracefully
    let list_resp = post_json(
        &format!("{}/mcp", hub_url),
        Some("hub-secret"),
        &JsonValue::obj(vec![
            ("jsonrpc", JsonValue::String("2.0".to_string())),
            ("id", JsonValue::Int(3)),
            ("method", JsonValue::String("tools/call".to_string())),
            (
                "params",
                JsonValue::obj(vec![
                    ("name", JsonValue::String("list_nodes".to_string())),
                    ("arguments", JsonValue::Object(vec![])),
                ]),
            ),
        ]),
    );
    assert_eq!(list_resp.status, 200);
    let list_text = body_json(&list_resp)
        .get("result")
        .and_then(|r| r.get("content"))
        .and_then(|c| c.as_array())
        .unwrap()[0]
        .get("text")
        .and_then(|t| t.as_str())
        .unwrap()
        .to_string();
    let list_payload = parse_json(&list_text).unwrap();
    let nodes = list_payload.get("nodes").and_then(|n| n.as_array()).unwrap();
    let find_node = |id: &str| nodes.iter().find(|n| n.get("id").and_then(|v| v.as_str()) == Some(id)).unwrap();
    assert_eq!(find_node("laptop-1").get("online").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(find_node("laptop-2").get("online").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(find_node("laptop-3").get("online").and_then(|v| v.as_bool()), Some(false));
    let err3 = find_node("laptop-3")
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap();
    assert!(
        err3.contains("Unreachable") || err3.contains("Timed out"),
        "Unexpected error for offline node: {}",
        err3
    );

    // node_read_file on online node succeeds
    let read_resp = post_json(
        &format!("{}/mcp", hub_url),
        Some("hub-secret"),
        &JsonValue::obj(vec![
            ("jsonrpc", JsonValue::String("2.0".to_string())),
            ("id", JsonValue::Int(4)),
            ("method", JsonValue::String("tools/call".to_string())),
            (
                "params",
                JsonValue::obj(vec![
                    ("name", JsonValue::String("node_read_file".to_string())),
                    (
                        "arguments",
                        JsonValue::obj(vec![
                            ("node_id", JsonValue::String("laptop-1".to_string())),
                            ("path", JsonValue::String("hello.txt".to_string())),
                        ]),
                    ),
                ]),
            ),
        ]),
    );
    let read_res = body_json(&read_resp).get("result").unwrap().clone();
    assert_eq!(read_res.get("isError").and_then(|v| v.as_bool()), Some(false));
    assert!(read_res
        .get("content")
        .and_then(|c| c.as_array())
        .unwrap()[0]
        .get("text")
        .and_then(|t| t.as_str())
        .unwrap()
        .contains("hello from laptop"));

    // node_ping on offline node returns graceful MCP error
    let offline_resp = post_json(
        &format!("{}/mcp", hub_url),
        Some("hub-secret"),
        &JsonValue::obj(vec![
            ("jsonrpc", JsonValue::String("2.0".to_string())),
            ("id", JsonValue::Int(5)),
            ("method", JsonValue::String("tools/call".to_string())),
            (
                "params",
                JsonValue::obj(vec![
                    ("name", JsonValue::String("node_ping".to_string())),
                    ("arguments", JsonValue::obj(vec![("node_id", JsonValue::String("laptop-3".to_string()))])),
                ]),
            ),
        ]),
    );
    let off_res = body_json(&offline_resp).get("result").unwrap().clone();
    assert_eq!(off_res.get("isError").and_then(|v| v.as_bool()), Some(true));
    let off_text = off_res
        .get("content")
        .and_then(|c| c.as_array())
        .unwrap()[0]
        .get("text")
        .and_then(|t| t.as_str())
        .unwrap()
        .to_lowercase();
    assert!(
        off_text.contains("unreachable") || off_text.contains("timed out"),
        "Unexpected offline ping message: {}",
        off_text
    );

    // Unknown node returns graceful MCP error
    let unknown_resp = post_json(
        &format!("{}/mcp", hub_url),
        Some("hub-secret"),
        &JsonValue::obj(vec![
            ("jsonrpc", JsonValue::String("2.0".to_string())),
            ("id", JsonValue::Int(6)),
            ("method", JsonValue::String("tools/call".to_string())),
            (
                "params",
                JsonValue::obj(vec![
                    ("name", JsonValue::String("node_ping".to_string())),
                    ("arguments", JsonValue::obj(vec![("node_id", JsonValue::String("laptop-99".to_string()))])),
                ]),
            ),
        ]),
    );
    assert_eq!(
        body_json(&unknown_resp)
            .get("result")
            .and_then(|r| r.get("isError"))
            .and_then(|v| v.as_bool()),
        Some(true)
    );

    hub.stop();
    agent1.stop();
    agent2.stop();
    let _ = fs::remove_dir_all(base1);
    let _ = fs::remove_dir_all(base2);
}
