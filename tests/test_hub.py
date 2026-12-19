"""Unit tests for node_agent path safety, auth enforcement, and hub aggregation."""

from __future__ import annotations

import json
from pathlib import Path

import httpx
import pytest
from fastapi.testclient import TestClient

from hub_server import NodeConfig, create_hub_app
from node_agent import create_app


@pytest.fixture()
def shared_dir(tmp_path: Path) -> Path:
    root = tmp_path / "shared"
    root.mkdir()
    (root / "hello.txt").write_text("hello from laptop", encoding="utf-8")
    sub = root / "notes"
    sub.mkdir()
    (sub / "todo.md").write_text("- test mcp bridge\n", encoding="utf-8")

    # Outside file used to verify traversal and symlink blocking
    secret = tmp_path / "outside_secret.txt"
    secret.write_text("TOP_SECRET", encoding="utf-8")
    link = root / "escape_link.txt"
    try:
        link.symlink_to(secret)
    except OSError:
        pass
    return root


def _auth_header(token: str) -> dict[str, str]:
    return {"Authorization": f"Bearer {token}"}


def test_node_health_and_auth_rejection(shared_dir: Path) -> None:
    app = create_app(token="node-secret-1", allow_root=shared_dir, node_name="laptop-1")
    client = TestClient(app)

    # /health is unauthenticated and reveals no sensitive info
    health = client.get("/health")
    assert health.status_code == 200
    assert health.json()["status"] == "ok"

    # Missing Authorization header -> 401
    assert client.post("/tools/ping").status_code == 401

    # Wrong scheme -> 401
    assert client.post("/tools/ping", headers={"Authorization": "Basic abc"}).status_code == 401

    # Wrong token -> 401
    assert client.post("/tools/ping", headers=_auth_header("wrong")).status_code == 401

    # Valid token -> 200
    ok = client.post("/tools/ping", headers=_auth_header("node-secret-1"))
    assert ok.status_code == 200
    assert ok.json()["node_name"] == "laptop-1"


def test_node_fails_closed_without_token(shared_dir: Path) -> None:
    app = create_app(token="", allow_root=shared_dir, node_name="unconfigured")
    client = TestClient(app)
    resp = client.post("/tools/ping", headers=_auth_header("anything"))
    assert resp.status_code == 503


def test_node_blocks_path_traversal_and_symlink_escape(shared_dir: Path) -> None:
    app = create_app(token="tok", allow_root=shared_dir, node_name="laptop-1")
    client = TestClient(app)
    headers = _auth_header("tok")

    # Parent traversal
    r1 = client.post("/tools/read_file", json={"path": "../outside_secret.txt"}, headers=headers)
    assert r1.status_code == 403

    # Absolute path
    r2 = client.post("/tools/read_file", json={"path": "/etc/passwd"}, headers=headers)
    assert r2.status_code == 403

    # Windows-style drive prefix
    r3 = client.post("/tools/read_file", json={"path": "C:\\Windows\\System32\\drivers\\etc\\hosts"}, headers=headers)
    assert r3.status_code == 403

    # Null byte
    r4 = client.post("/tools/read_file", json={"path": "hello.txt\x00.png"}, headers=headers)
    assert r4.status_code == 400

    # Symlink escape (if filesystem allowed creating symlink)
    if (shared_dir / "escape_link.txt").is_symlink():
        r5 = client.post("/tools/read_file", json={"path": "escape_link.txt"}, headers=headers)
        assert r5.status_code == 403

        # list_files must hide escaping symlinks
        listing = client.post("/tools/list_files", json={"path": "."}, headers=headers)
        assert listing.status_code == 200
        names = [e["name"] for e in listing.json()["entries"]]
        assert "escape_link.txt" not in names

    # Valid read inside allowlisted root
    ok = client.post("/tools/read_file", json={"path": "notes/todo.md"}, headers=headers)
    assert ok.status_code == 200
    assert "test mcp bridge" in ok.json()["content"]


def test_node_read_file_truncation(shared_dir: Path) -> None:
    (shared_dir / "big.txt").write_text("A" * 500, encoding="utf-8")
    app = create_app(token="tok", allow_root=shared_dir, node_name="laptop-1", max_read_bytes=120)
    client = TestClient(app)
    resp = client.post("/tools/read_file", json={"path": "big.txt", "max_bytes": 500}, headers=_auth_header("tok"))
    assert resp.status_code == 200
    body = resp.json()
    assert body["truncated"] is True
    assert len(body["content"]) == 120


def test_hub_auth_and_mcp_protocol(shared_dir: Path) -> None:
    def mock_handler(request: httpx.Request) -> httpx.Response:
        if request.url.host == "laptop-1.local":
            if request.headers.get("authorization") != "Bearer tok-1":
                return httpx.Response(401, json={"detail": "Invalid bearer token."})
            if request.url.path == "/tools/ping":
                return httpx.Response(200, json={"node_name": "laptop-1", "status": "ok"})
            if request.url.path == "/tools/system_info":
                return httpx.Response(200, json={"node_name": "laptop-1", "os": "Linux", "cpu_count": 8})
            if request.url.path == "/tools/list_files":
                return httpx.Response(
                    200,
                    json={"node_name": "laptop-1", "path": ".", "entries": [{"name": "hello.txt", "type": "file"}], "count": 1},
                )
            if request.url.path == "/tools/read_file":
                return httpx.Response(
                    200,
                    json={"node_name": "laptop-1", "path": "hello.txt", "content": "hello from laptop-1", "truncated": False},
                )
        if request.url.host == "laptop-2.local":
            if request.url.path == "/tools/ping":
                return httpx.Response(200, json={"node_name": "laptop-2", "status": "ok"})
        # laptop-3 is offline
        raise httpx.ConnectError("Connection refused", request=request)

    nodes = [
        NodeConfig(id="laptop-1", url="http://laptop-1.local:8765", token_env="NODE_TOKEN_1"),
        NodeConfig(id="laptop-2", url="http://laptop-2.local:8765", token_env="NODE_TOKEN_2"),
        NodeConfig(id="laptop-3", url="http://laptop-3.local:8765", token_env="NODE_TOKEN_3"),
    ]
    env = {
        "NODE_TOKEN_1": "tok-1",
        "NODE_TOKEN_2": "tok-2",
        "NODE_TOKEN_3": "tok-3",
    }
    hub = create_hub_app(
        hub_token="hub-secret",
        nodes=nodes,
        transport=httpx.MockTransport(mock_handler),
        env_lookup=env,
    )
    client = TestClient(hub)

    # Auth required on /mcp and /nodes
    assert client.post("/mcp", json={"jsonrpc": "2.0", "id": 1, "method": "ping"}).status_code == 401
    assert client.get("/nodes").status_code == 401

    headers = _auth_header("hub-secret")

    # initialize
    init_resp = client.post(
        "/mcp",
        json={"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        headers=headers,
    )
    assert init_resp.status_code == 200
    assert "Mcp-Session-Id" in init_resp.headers
    assert init_resp.json()["result"]["serverInfo"]["name"] == "multi-laptop-mcp-bridge"

    # notifications/initialized -> 202
    notif = client.post(
        "/mcp",
        json={"jsonrpc": "2.0", "method": "notifications/initialized"},
        headers=headers,
    )
    assert notif.status_code == 202

    # tools/list
    tools_resp = client.post(
        "/mcp",
        json={"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        headers=headers,
    )
    tool_names = [t["name"] for t in tools_resp.json()["result"]["tools"]]
    assert {"list_nodes", "node_ping", "node_system_info", "node_list_files", "node_read_file"}.issubset(tool_names)

    # list_nodes aggregates online + offline nodes gracefully
    list_resp = client.post(
        "/mcp",
        json={"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_nodes", "arguments": {}}},
        headers=headers,
    )
    assert list_resp.status_code == 200
    payload = json.loads(list_resp.json()["result"]["content"][0]["text"])
    by_id = {n["id"]: n for n in payload["nodes"]}
    assert by_id["laptop-1"]["online"] is True
    assert by_id["laptop-2"]["online"] is True
    assert by_id["laptop-3"]["online"] is False
    assert "Unreachable" in by_id["laptop-3"]["error"]

    # node_read_file on online node succeeds
    read_resp = client.post(
        "/mcp",
        json={
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "node_read_file", "arguments": {"node_id": "laptop-1", "path": "hello.txt"}},
        },
        headers=headers,
    )
    result = read_resp.json()["result"]
    assert result["isError"] is False
    assert "hello from laptop-1" in result["content"][0]["text"]

    # node_ping on offline node returns graceful MCP error
    offline_resp = client.post(
        "/mcp",
        json={
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {"name": "node_ping", "arguments": {"node_id": "laptop-3"}},
        },
        headers=headers,
    )
    off_result = offline_resp.json()["result"]
    assert off_result["isError"] is True
    assert "unreachable" in off_result["content"][0]["text"].lower()

    # Unknown node returns graceful MCP error
    unknown_resp = client.post(
        "/mcp",
        json={
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {"name": "node_ping", "arguments": {"node_id": "laptop-99"}},
        },
        headers=headers,
    )
    assert unknown_resp.json()["result"]["isError"] is True
