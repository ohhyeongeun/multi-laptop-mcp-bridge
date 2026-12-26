//! Integration tests mirroring `tests/test_hub.py`:
//! - Node health & constant-time Bearer auth enforcement
//! - Fail-closed behavior without token
//! - Path traversal, absolute path, Windows drive prefix, null byte, and symlink escape blocking
//! - File read truncation
//! - Full MCP Streamable HTTP hub + live node agent aggregation (online + offline nodes)

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use multi_laptop_mcp_bridge::hub::{create_hub_router, HubConfig, NodeConfig};
use multi_laptop_mcp_bridge::node::{
    create_node_router, NodeAgentConfig, DEFAULT_MAX_READ_BYTES,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tower::ServiceExt;

fn setup_shared_dir() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("shared");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("hello.txt"), "hello from laptop").unwrap();
    let sub = root.join("notes");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("todo.md"), "- test mcp bridge\n").unwrap();

    // Outside file used to verify traversal & symlink escape blocking
    let secret = tmp.path().join("outside_secret.txt");
    fs::write(&secret, "TOP_SECRET").unwrap();

    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(&secret, root.join("escape_link.txt"));
    }
    #[cfg(windows)]
    {
        let _ = std::os::windows::fs::symlink_file(&secret, root.join("escape_link.txt"));
    }

    (tmp, root)
}

async fn send_req(
    app: &Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(a) = auth {
        builder = builder.header("authorization", a);
    }
    let req = if let Some(b) = body {
        builder
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };

    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let json_val = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, json_val)
}

#[tokio::test]
async fn test_node_health_and_auth_rejection() {
    let (_tmp, root) = setup_shared_dir();
    let app = create_node_router(NodeAgentConfig::new(
        "node-secret-1",
        root,
        Some("laptop-1".to_string()),
        DEFAULT_MAX_READ_BYTES,
    ));

    // /health is unauthenticated
    let (status, _, body) = send_req(&app, "GET", "/health", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");

    // Missing auth -> 401
    let (status, _, _) = send_req(&app, "POST", "/tools/ping", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Wrong scheme -> 401
    let (status, _, _) = send_req(&app, "POST", "/tools/ping", Some("Basic abc"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Wrong token -> 401
    let (status, _, _) = send_req(&app, "POST", "/tools/ping", Some("Bearer wrong"), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Valid token -> 200
    let (status, _, body) =
        send_req(&app, "POST", "/tools/ping", Some("Bearer node-secret-1"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["node_name"], "laptop-1");

    // system_info returns native metrics
    let (status, _, sys) = send_req(
        &app,
        "POST",
        "/tools/system_info",
        Some("Bearer node-secret-1"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sys["node_name"], "laptop-1");
    assert_eq!(sys["allow_root_exists"], true);
    assert!(sys["cpu_count"].as_u64().unwrap_or(0) >= 1);
    assert!(sys["memory"]["total_bytes"].as_u64().unwrap_or(0) > 0);
}

#[tokio::test]
async fn test_node_fails_closed_without_token() {
    let (_tmp, root) = setup_shared_dir();
    let app = create_node_router(NodeAgentConfig::new(
        "",
        root,
        Some("unconfigured".to_string()),
        DEFAULT_MAX_READ_BYTES,
    ));

    let (status, _, _) = send_req(&app, "POST", "/tools/ping", Some("Bearer anything"), None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn test_node_blocks_path_traversal_and_symlink_escape() {
    let (_tmp, root) = setup_shared_dir();
    let link_path = root.join("escape_link.txt");
    let app = create_node_router(NodeAgentConfig::new(
        "tok",
        root,
        Some("laptop-1".to_string()),
        DEFAULT_MAX_READ_BYTES,
    ));
    let auth = Some("Bearer tok");

    // Parent traversal -> 403
    let (s1, _, _) = send_req(
        &app,
        "POST",
        "/tools/read_file",
        auth,
        Some(json!({ "path": "../outside_secret.txt" })),
    )
    .await;
    assert_eq!(s1, StatusCode::FORBIDDEN);

    // Absolute path -> 403
    let (s2, _, _) = send_req(
        &app,
        "POST",
        "/tools/read_file",
        auth,
        Some(json!({ "path": "/etc/passwd" })),
    )
    .await;
    assert_eq!(s2, StatusCode::FORBIDDEN);

    // Windows drive prefix -> 403
    let (s3, _, _) = send_req(
        &app,
        "POST",
        "/tools/read_file",
        auth,
        Some(json!({ "path": "C:\\Windows\\System32\\drivers\\etc\\hosts" })),
    )
    .await;
    assert_eq!(s3, StatusCode::FORBIDDEN);

    // Null byte -> 400
    let (s4, _, _) = send_req(
        &app,
        "POST",
        "/tools/read_file",
        auth,
        Some(json!({ "path": "hello.txt\u{0000}.png" })),
    )
    .await;
    assert_eq!(s4, StatusCode::BAD_REQUEST);

    // Symlink escape (if OS allowed creating symlink)
    if link_path.symlink_metadata().map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        let (s5, _, _) = send_req(
            &app,
            "POST",
            "/tools/read_file",
            auth,
            Some(json!({ "path": "escape_link.txt" })),
        )
        .await;
        assert_eq!(s5, StatusCode::FORBIDDEN);

        let (ls, _, listing) = send_req(
            &app,
            "POST",
            "/tools/list_files",
            auth,
            Some(json!({ "path": "." })),
        )
        .await;
        assert_eq!(ls, StatusCode::OK);
        let names: Vec<&str> = listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["name"].as_str())
            .collect();
        assert!(!names.contains(&"escape_link.txt"));
    }

    // Valid read inside allowlisted root
    let (ok_status, _, body) = send_req(
        &app,
        "POST",
        "/tools/read_file",
        auth,
        Some(json!({ "path": "notes/todo.md" })),
    )
    .await;
    assert_eq!(ok_status, StatusCode::OK);
    assert!(body["content"].as_str().unwrap().contains("test mcp bridge"));
}

#[tokio::test]
async fn test_node_read_file_truncation() {
    let (_tmp, root) = setup_shared_dir();
    fs::write(root.join("big.txt"), "A".repeat(500)).unwrap();

    let app = create_node_router(NodeAgentConfig::new(
        "tok",
        root,
        Some("laptop-1".to_string()),
        120,
    ));

    let (status, _, body) = send_req(
        &app,
        "POST",
        "/tools/read_file",
        Some("Bearer tok"),
        Some(json!({ "path": "big.txt", "max_bytes": 500 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["truncated"], true);
    assert_eq!(body["content"].as_str().unwrap().len(), 120);
}

#[tokio::test]
async fn test_hub_auth_and_mcp_protocol_end_to_end() {
    let (_tmp1, root1) = setup_shared_dir();
    let (_tmp2, root2) = setup_shared_dir();

    // Spin up two real local node agents on ephemeral ports
    let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr1 = l1.local_addr().unwrap();
    let app1 = create_node_router(NodeAgentConfig::new(
        "tok-1",
        root1,
        Some("laptop-1".to_string()),
        DEFAULT_MAX_READ_BYTES,
    ));
    tokio::spawn(async move {
        let _ = axum::serve(l1, app1).await;
    });

    let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = l2.local_addr().unwrap();
    let app2 = create_node_router(NodeAgentConfig::new(
        "tok-2",
        root2,
        Some("laptop-2".to_string()),
        DEFAULT_MAX_READ_BYTES,
    ));
    tokio::spawn(async move {
        let _ = axum::serve(l2, app2).await;
    });

    // Reserve and drop a listener to guarantee an offline port for laptop-3
    let offline_port = {
        let l3 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l3.local_addr().unwrap().port()
    };

    let nodes = vec![
        NodeConfig {
            id: "laptop-1".to_string(),
            url: format!("http://{addr1}"),
            token_env: "NODE_TOKEN_1".to_string(),
            description: "Primary".to_string(),
        },
        NodeConfig {
            id: "laptop-2".to_string(),
            url: format!("http://{addr2}"),
            token_env: "NODE_TOKEN_2".to_string(),
            description: "Secondary".to_string(),
        },
        NodeConfig {
            id: "laptop-3".to_string(),
            url: format!("http://127.0.0.1:{offline_port}"),
            token_env: "NODE_TOKEN_3".to_string(),
            description: "Offline".to_string(),
        },
    ];
    let env_lookup = HashMap::from([
        ("NODE_TOKEN_1".to_string(), "tok-1".to_string()),
        ("NODE_TOKEN_2".to_string(), "tok-2".to_string()),
        ("NODE_TOKEN_3".to_string(), "tok-3".to_string()),
    ]);

    let hub = create_hub_router(HubConfig {
        hub_token: "hub-secret".to_string(),
        nodes,
        timeout_seconds: 5.0,
        env_lookup: Some(env_lookup),
    });

    // Auth required on /mcp and /nodes
    let (s, _, _) = send_req(
        &hub,
        "POST",
        "/mcp",
        None,
        Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" })),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let (s, _, _) = send_req(&hub, "GET", "/nodes", None, None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);

    let auth = Some("Bearer hub-secret");

    // GET /mcp -> 405, DELETE /mcp -> 204
    let (s, headers, _) = send_req(&hub, "GET", "/mcp", auth, None).await;
    assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers.get("allow").unwrap(), "POST, DELETE");

    let (s, _, _) = send_req(&hub, "DELETE", "/mcp", auth, None).await;
    assert_eq!(s, StatusCode::NO_CONTENT);

    // initialize
    let (s, headers, body) = send_req(
        &hub,
        "POST",
        "/mcp",
        auth,
        Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(headers.contains_key("mcp-session-id"));
    assert_eq!(body["result"]["serverInfo"]["name"], "multi-laptop-mcp-bridge");

    // notifications/initialized -> 202
    let (s, _, _) = send_req(
        &hub,
        "POST",
        "/mcp",
        auth,
        Some(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);

    // tools/list
    let (s, _, body) = send_req(
        &hub,
        "POST",
        "/mcp",
        auth,
        Some(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let tool_names: HashSet<&str> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for expected in [
        "list_nodes",
        "node_ping",
        "node_system_info",
        "node_list_files",
        "node_read_file",
    ] {
        assert!(tool_names.contains(expected));
    }

    // list_nodes aggregates online + offline nodes gracefully
    let (s, _, body) = send_req(
        &hub,
        "POST",
        "/mcp",
        auth,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "list_nodes", "arguments": {} }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let payload: Value =
        serde_json::from_str(body["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let by_id: HashMap<&str, &Value> = payload["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| (n["id"].as_str().unwrap(), n))
        .collect();
    assert_eq!(by_id["laptop-1"]["online"], true);
    assert_eq!(by_id["laptop-2"]["online"], true);
    assert_eq!(by_id["laptop-3"]["online"], false);
    let err_str = by_id["laptop-3"]["error"].as_str().unwrap();
    assert!(
        err_str.contains("Unreachable") || err_str.contains("Timed out"),
        "unexpected offline error: {err_str}"
    );

    // node_read_file on online node succeeds
    let (s, _, body) = send_req(
        &hub,
        "POST",
        "/mcp",
        auth,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "node_read_file",
                "arguments": { "node_id": "laptop-1", "path": "hello.txt" }
            }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["result"]["isError"], false);
    assert!(body["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("hello from laptop"));

    // node_ping on offline node returns graceful MCP error
    let (s, _, body) = send_req(
        &hub,
        "POST",
        "/mcp",
        auth,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "node_ping", "arguments": { "node_id": "laptop-3" } }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["result"]["isError"], true);
    let off_msg = body["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_lowercase();
    assert!(
        off_msg.contains("unreachable") || off_msg.contains("timed out"),
        "unexpected offline tool error: {off_msg}"
    );

    // Unknown node returns graceful MCP error
    let (s, _, body) = send_req(
        &hub,
        "POST",
        "/mcp",
        auth,
        Some(json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": { "name": "node_ping", "arguments": { "node_id": "laptop-99" } }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["result"]["isError"], true);
}
