"""Central MCP Streamable HTTP hub aggregating multiple laptop node agents.

Speaks MCP JSON-RPC 2.0 over HTTP at `/mcp` and enforces Bearer token auth
via the `HUB_TOKEN` environment variable.
"""

from __future__ import annotations

import asyncio
import json
import os
import secrets
import time
import uuid
from pathlib import Path
from typing import Any

import httpx
from dotenv import load_dotenv
from fastapi import Depends, FastAPI, Header, HTTPException, Request, Response, status
from fastapi.responses import JSONResponse
from pydantic import BaseModel, Field

load_dotenv()

PROTOCOL_VERSION = "2025-03-26"
SERVER_NAME = "multi-laptop-mcp-bridge"
SERVER_VERSION = "0.1.0"


class NodeConfig(BaseModel):
    id: str = Field(min_length=1, max_length=64)
    url: str = Field(min_length=1)
    token_env: str = Field(min_length=1)
    description: str = ""


class HubConfig(BaseModel):
    nodes: list[NodeConfig] = Field(default_factory=list)


MCP_TOOLS: list[dict[str, Any]] = [
    {
        "name": "list_nodes",
        "description": "List all configured laptop nodes with live health status and latency.",
        "inputSchema": {
            "type": "object",
            "properties": {},
            "additionalProperties": False,
        },
    },
    {
        "name": "node_ping",
        "description": "Ping a specific laptop node and measure round-trip latency.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "node_id": {
                    "type": "string",
                    "description": "Configured node ID (e.g. laptop-1).",
                }
            },
            "required": ["node_id"],
            "additionalProperties": False,
        },
    },
    {
        "name": "node_system_info",
        "description": "Fetch safe system metadata (OS, CPU count, disk usage, uptime) from a laptop node.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "node_id": {
                    "type": "string",
                    "description": "Configured node ID (e.g. laptop-1).",
                }
            },
            "required": ["node_id"],
            "additionalProperties": False,
        },
    },
    {
        "name": "node_list_files",
        "description": "List files inside the node's allowlisted root directory.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "node_id": {
                    "type": "string",
                    "description": "Configured node ID (e.g. laptop-1).",
                },
                "path": {
                    "type": "string",
                    "default": ".",
                    "description": "Relative directory path inside the allowlisted root.",
                },
                "recursive": {
                    "type": "boolean",
                    "default": False,
                    "description": "List files recursively.",
                },
                "max_entries": {
                    "type": "integer",
                    "default": 100,
                    "minimum": 1,
                    "maximum": 500,
                },
            },
            "required": ["node_id"],
            "additionalProperties": False,
        },
    },
    {
        "name": "node_read_file",
        "description": "Read a UTF-8 text file inside the node's allowlisted root directory.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "node_id": {
                    "type": "string",
                    "description": "Configured node ID (e.g. laptop-1).",
                },
                "path": {
                    "type": "string",
                    "description": "Relative file path inside the allowlisted root.",
                },
                "max_bytes": {
                    "type": "integer",
                    "default": 262144,
                    "minimum": 1,
                    "maximum": 1048576,
                },
            },
            "required": ["node_id", "path"],
            "additionalProperties": False,
        },
    },
]


def load_nodes_config(config_path: str | Path) -> list[NodeConfig]:
    """Load node definitions from a JSON file."""
    path = Path(config_path)
    if not path.exists():
        return []
    raw = json.loads(path.read_text(encoding="utf-8"))
    parsed = HubConfig.model_validate(raw)
    return parsed.nodes


def _jsonrpc_result(req_id: Any, result: Any) -> dict[str, Any]:
    return {"jsonrpc": "2.0", "id": req_id, "result": result}


def _jsonrpc_error(req_id: Any, code: int, message: str) -> dict[str, Any]:
    return {
        "jsonrpc": "2.0",
        "id": req_id,
        "error": {"code": code, "message": message},
    }


def _tool_text(payload: Any, is_error: bool = False) -> dict[str, Any]:
    text = payload if isinstance(payload, str) else json.dumps(payload, ensure_ascii=False, indent=2)
    return {
        "content": [{"type": "text", "text": text}],
        "isError": is_error,
    }


def create_hub_app(
    hub_token: str | None = None,
    nodes: list[NodeConfig] | None = None,
    config_path: str | Path | None = None,
    timeout_seconds: float | None = None,
    transport: httpx.AsyncBaseTransport | None = None,
    env_lookup: dict[str, str] | None = None,
) -> FastAPI:
    """Create the central MCP Streamable HTTP hub application."""
    expected_token = hub_token if hub_token is not None else os.getenv("HUB_TOKEN", "")
    resolved_config_path = config_path if config_path is not None else os.getenv("NODES_CONFIG", "nodes.json")
    node_list = nodes if nodes is not None else load_nodes_config(resolved_config_path)
    nodes_by_id = {n.id: n for n in node_list}
    timeout = timeout_seconds if timeout_seconds is not None else float(os.getenv("NODE_TIMEOUT_SECONDS", "5.0"))

    def get_env(name: str) -> str:
        if env_lookup is not None:
            return env_lookup.get(name, "")
        return os.getenv(name, "")

    app = FastAPI(
        title="Multi-Laptop MCP Hub",
        version=SERVER_VERSION,
        docs_url=None,
        redoc_url=None,
    )

    def require_hub_auth(authorization: str | None = Header(default=None)) -> None:
        if not expected_token:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail="HUB_TOKEN is not configured on this hub server.",
            )
        if not authorization:
            raise HTTPException(
                status_code=status.HTTP_401_UNAUTHORIZED,
                detail="Missing Authorization header.",
                headers={"WWW-Authenticate": "Bearer"},
            )
        parts = authorization.split(" ", 1)
        if len(parts) != 2 or parts[0].lower() != "bearer":
            raise HTTPException(
                status_code=status.HTTP_401_UNAUTHORIZED,
                detail="Authorization header must use Bearer scheme.",
                headers={"WWW-Authenticate": "Bearer"},
            )
        provided = parts[1].strip()
        if not secrets.compare_digest(provided, expected_token):
            raise HTTPException(
                status_code=status.HTTP_401_UNAUTHORIZED,
                detail="Invalid bearer token.",
                headers={"WWW-Authenticate": "Bearer"},
            )

    def _resolve_node(node_id: str) -> NodeConfig:
        node = nodes_by_id.get(node_id)
        if node is None:
            available = ", ".join(sorted(nodes_by_id.keys())) or "none"
            raise ValueError(f"Unknown node_id '{node_id}'. Configured nodes: {available}")
        return node

    async def _call_node(node: NodeConfig, endpoint: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        node_token = get_env(node.token_env)
        if not node_token:
            raise RuntimeError(
                f"Missing token environment variable '{node.token_env}' for node '{node.id}'."
            )

        url = f"{node.url.rstrip('/')}/{endpoint.lstrip('/')}"
        headers = {"Authorization": f"Bearer {node_token}"}

        started = time.perf_counter()
        async with httpx.AsyncClient(timeout=timeout, transport=transport) as client:
            resp = await client.post(url, json=payload or {}, headers=headers)
        latency_ms = round((time.perf_counter() - started) * 1000, 1)

        if resp.status_code >= 400:
            detail = resp.text
            try:
                body = resp.json()
                detail = body.get("detail", detail)
            except ValueError:
                pass
            raise RuntimeError(f"Node '{node.id}' returned HTTP {resp.status_code}: {detail}")

        data = resp.json()
        if isinstance(data, dict):
            data.setdefault("node_id", node.id)
            data.setdefault("latency_ms", latency_ms)
        return data

    async def _check_node_status(node: NodeConfig) -> dict[str, Any]:
        entry: dict[str, Any] = {
            "id": node.id,
            "url": node.url,
            "description": node.description,
            "online": False,
            "latency_ms": None,
            "error": None,
        }
        try:
            res = await _call_node(node, "/tools/ping")
            entry["online"] = True
            entry["latency_ms"] = res.get("latency_ms")
            entry["node_name"] = res.get("node_name")
        except httpx.TimeoutException:
            entry["error"] = "Timed out"
        except httpx.RequestError as exc:
            entry["error"] = f"Unreachable ({exc.__class__.__name__})"
        except Exception as exc:
            entry["error"] = str(exc)
        return entry

    async def _execute_tool(name: str, args: dict[str, Any]) -> dict[str, Any]:
        try:
            if name == "list_nodes":
                results = await asyncio.gather(*(_check_node_status(n) for n in node_list))
                return _tool_text({"nodes": list(results), "count": len(results)})

            if name == "node_ping":
                node_id = str(args.get("node_id", "")).strip()
                if not node_id:
                    return _tool_text("Missing required argument 'node_id'.", is_error=True)
                node = _resolve_node(node_id)
                return _tool_text(await _call_node(node, "/tools/ping"))

            if name == "node_system_info":
                node_id = str(args.get("node_id", "")).strip()
                if not node_id:
                    return _tool_text("Missing required argument 'node_id'.", is_error=True)
                node = _resolve_node(node_id)
                return _tool_text(await _call_node(node, "/tools/system_info"))

            if name == "node_list_files":
                node_id = str(args.get("node_id", "")).strip()
                if not node_id:
                    return _tool_text("Missing required argument 'node_id'.", is_error=True)
                node = _resolve_node(node_id)
                payload = {
                    "path": str(args.get("path", ".")),
                    "recursive": bool(args.get("recursive", False)),
                    "max_entries": int(args.get("max_entries", 100)),
                }
                return _tool_text(await _call_node(node, "/tools/list_files", payload))

            if name == "node_read_file":
                node_id = str(args.get("node_id", "")).strip()
                rel_path = args.get("path")
                if not node_id or not rel_path:
                    return _tool_text("Arguments 'node_id' and 'path' are required.", is_error=True)
                node = _resolve_node(node_id)
                payload = {
                    "path": str(rel_path),
                    "max_bytes": int(args.get("max_bytes", 262144)),
                }
                return _tool_text(await _call_node(node, "/tools/read_file", payload))

            return _tool_text(f"Unknown tool '{name}'.", is_error=True)
        except httpx.TimeoutException:
            return _tool_text(f"Node timed out while executing '{name}'.", is_error=True)
        except httpx.RequestError as exc:
            return _tool_text(
                f"Node is offline or unreachable while executing '{name}' ({exc.__class__.__name__}).",
                is_error=True,
            )
        except Exception as exc:
            return _tool_text(str(exc), is_error=True)

    @app.get("/health")
    async def health() -> dict[str, Any]:
        return {
            "status": "ok",
            "service": SERVER_NAME,
            "node_count": len(node_list),
        }

    @app.get("/nodes", dependencies=[Depends(require_hub_auth)])
    async def nodes_status() -> dict[str, Any]:
        results = await asyncio.gather(*(_check_node_status(n) for n in node_list))
        return {"nodes": list(results), "count": len(results)}

    @app.delete("/mcp", dependencies=[Depends(require_hub_auth)])
    async def mcp_delete() -> Response:
        return Response(status_code=status.HTTP_204_NO_CONTENT)

    @app.get("/mcp", dependencies=[Depends(require_hub_auth)])
    async def mcp_get() -> Response:
        return Response(
            status_code=status.HTTP_405_METHOD_NOT_ALLOWED,
            headers={"Allow": "POST, DELETE"},
        )

    @app.post("/mcp", dependencies=[Depends(require_hub_auth)])
    async def mcp_post(request: Request) -> Response:
        try:
            body = await request.json()
        except ValueError:
            return JSONResponse(
                _jsonrpc_error(None, -32700, "Parse error: invalid JSON."),
                status_code=status.HTTP_400_BAD_REQUEST,
            )

        if not isinstance(body, dict) or body.get("jsonrpc") != "2.0":
            return JSONResponse(
                _jsonrpc_error(body.get("id") if isinstance(body, dict) else None, -32600, "Invalid JSON-RPC request."),
                status_code=status.HTTP_400_BAD_REQUEST,
            )

        method = body.get("method")
        req_id = body.get("id")
        params = body.get("params") or {}

        # Notifications have no `id` field and expect 202 Accepted.
        if req_id is None:
            return Response(status_code=status.HTTP_202_ACCEPTED)

        session_id = request.headers.get("Mcp-Session-Id") or uuid.uuid4().hex
        headers = {"Mcp-Session-Id": session_id}

        if method == "initialize":
            return JSONResponse(
                _jsonrpc_result(
                    req_id,
                    {
                        "protocolVersion": PROTOCOL_VERSION,
                        "capabilities": {"tools": {"listChanged": False}},
                        "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
                    },
                ),
                headers=headers,
            )

        if method == "ping":
            return JSONResponse(_jsonrpc_result(req_id, {}), headers=headers)

        if method == "tools/list":
            return JSONResponse(_jsonrpc_result(req_id, {"tools": MCP_TOOLS}), headers=headers)

        if method == "tools/call":
            if not isinstance(params, dict) or not params.get("name"):
                return JSONResponse(
                    _jsonrpc_error(req_id, -32602, "Invalid params: 'name' is required."),
                    headers=headers,
                )
            tool_name = str(params["name"])
            arguments = params.get("arguments") or {}
            if not isinstance(arguments, dict):
                return JSONResponse(
                    _jsonrpc_error(req_id, -32602, "Invalid params: 'arguments' must be an object."),
                    headers=headers,
                )
            result = await _execute_tool(tool_name, arguments)
            return JSONResponse(_jsonrpc_result(req_id, result), headers=headers)

        return JSONResponse(
            _jsonrpc_error(req_id, -32601, f"Method not found: {method}"),
            headers=headers,
        )

    return app


app = create_hub_app()


def main() -> None:
    import uvicorn

    if not os.getenv("HUB_TOKEN"):
        raise SystemExit("Error: HUB_TOKEN environment variable must be set before starting hub_server.")

    host = os.getenv("HUB_HOST", "127.0.0.1")
    port = int(os.getenv("HUB_PORT", "8000"))
    uvicorn.run("hub_server:app", host=host, port=port, reload=False)


if __name__ == "__main__":
    main()
