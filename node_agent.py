"""Lightweight MCP-compatible node agent run on each laptop.

Exposes safe, read-only, opt-in local tools restricted to an explicitly
configured allowlisted root directory and protected by Bearer token auth.
"""

from __future__ import annotations

import os
import platform
import secrets
import shutil
import socket
import time
from pathlib import Path
from typing import Any

from dotenv import load_dotenv
from fastapi import Depends, FastAPI, Header, HTTPException, status
from pydantic import BaseModel, Field

load_dotenv()

DEFAULT_MAX_READ_BYTES = 262_144  # 256 KiB
MAX_ALLOWED_READ_BYTES = 1_048_576  # 1 MiB
MAX_LIST_ENTRIES = 500


class ListFilesRequest(BaseModel):
    path: str = Field(default=".", description="Relative path inside the allowlisted root.")
    recursive: bool = Field(default=False, description="Whether to recurse into subdirectories.")
    max_entries: int = Field(default=100, ge=1, le=MAX_LIST_ENTRIES)


class ReadFileRequest(BaseModel):
    path: str = Field(description="Relative file path inside the allowlisted root.")
    max_bytes: int = Field(
        default=DEFAULT_MAX_READ_BYTES,
        ge=1,
        le=MAX_ALLOWED_READ_BYTES,
    )


def resolve_safe_path(root: Path, rel_path: str) -> Path:
    """Resolve `rel_path` strictly inside `root`, blocking traversal and symlink escapes."""
    if "\x00" in rel_path:
        raise HTTPException(
            status_code=status.HTTP_400_BAD_REQUEST,
            detail="Invalid path: null byte detected.",
        )

    cleaned = rel_path.strip() or "."
    candidate_input = Path(cleaned)

    if candidate_input.is_absolute():
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="Absolute paths are not allowed.",
        )

    # Reject Windows-style drive prefixes (e.g. C:\...) even on POSIX hosts.
    if len(cleaned) >= 2 and cleaned[1] == ":" and cleaned[0].isalpha():
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="Drive-prefixed absolute paths are not allowed.",
        )

    root_resolved = root.resolve()
    target = (root_resolved / candidate_input).resolve()

    if not target.is_relative_to(root_resolved):
        raise HTTPException(
            status_code=status.HTTP_403_FORBIDDEN,
            detail="Path escapes allowlisted root directory.",
        )

    return target


def create_app(
    token: str | None = None,
    allow_root: str | Path | None = None,
    node_name: str | None = None,
    max_read_bytes: int | None = None,
) -> FastAPI:
    """Create and configure the FastAPI node agent application."""
    expected_token = token if token is not None else os.getenv("NODE_TOKEN", "")
    configured_root = Path(
        allow_root if allow_root is not None else os.getenv("NODE_ALLOW_ROOT", "./shared")
    ).resolve()
    configured_name = node_name or os.getenv("NODE_NAME") or socket.gethostname()
    default_max_bytes = (
        max_read_bytes
        if max_read_bytes is not None
        else int(os.getenv("NODE_MAX_READ_BYTES", str(DEFAULT_MAX_READ_BYTES)))
    )
    default_max_bytes = max(1, min(default_max_bytes, MAX_ALLOWED_READ_BYTES))
    started_at = time.time()

    app = FastAPI(
        title="Multi-Laptop MCP Node Agent",
        version="0.1.0",
        docs_url=None,
        redoc_url=None,
    )

    def require_bearer_auth(authorization: str | None = Header(default=None)) -> None:
        if not expected_token:
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail="NODE_TOKEN is not configured on this node agent.",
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

    @app.get("/health")
    async def health() -> dict[str, Any]:
        return {
            "status": "ok",
            "service": "multi-laptop-node-agent",
        }

    @app.post("/tools/ping", dependencies=[Depends(require_bearer_auth)])
    async def tool_ping() -> dict[str, Any]:
        return {
            "node_name": configured_name,
            "status": "ok",
            "timestamp": round(time.time(), 3),
            "uptime_seconds": round(time.time() - started_at, 1),
        }

    @app.post("/tools/system_info", dependencies=[Depends(require_bearer_auth)])
    async def tool_system_info() -> dict[str, Any]:
        disk_info: dict[str, int] | None = None
        if configured_root.exists():
            usage = shutil.disk_usage(configured_root)
            disk_info = {
                "total_bytes": usage.total,
                "used_bytes": usage.used,
                "free_bytes": usage.free,
            }

        return {
            "node_name": configured_name,
            "hostname": socket.gethostname(),
            "os": platform.system(),
            "os_release": platform.release(),
            "machine": platform.machine(),
            "python_version": platform.python_version(),
            "cpu_count": os.cpu_count(),
            "allow_root_exists": configured_root.exists(),
            "disk": disk_info,
            "uptime_seconds": round(time.time() - started_at, 1),
            "timestamp": round(time.time(), 3),
        }

    @app.post("/tools/list_files", dependencies=[Depends(require_bearer_auth)])
    async def tool_list_files(payload: ListFilesRequest) -> dict[str, Any]:
        if not configured_root.exists():
            raise HTTPException(
                status_code=status.HTTP_404_NOT_FOUND,
                detail="Allowlisted root directory does not exist on this node.",
            )

        target_dir = resolve_safe_path(configured_root, payload.path)
        if not target_dir.exists():
            raise HTTPException(
                status_code=status.HTTP_404_NOT_FOUND,
                detail="Requested directory does not exist.",
            )
        if not target_dir.is_dir():
            raise HTTPException(
                status_code=status.HTTP_400_BAD_REQUEST,
                detail="Requested path is not a directory.",
            )

        root_resolved = configured_root.resolve()
        entries: list[dict[str, Any]] = []
        truncated = False

        iterator = target_dir.rglob("*") if payload.recursive else target_dir.iterdir()
        for entry in sorted(iterator, key=lambda p: p.as_posix()):
            # Skip symlinks that escape the allowlisted root.
            try:
                resolved_entry = entry.resolve()
                if not resolved_entry.is_relative_to(root_resolved):
                    continue
            except OSError:
                continue

            if len(entries) >= payload.max_entries:
                truncated = True
                break

            rel = entry.relative_to(root_resolved).as_posix()
            entry_type = "dir" if entry.is_dir() else "file"
            size_bytes = entry.stat().st_size if entry.is_file() else None
            entries.append(
                {
                    "name": entry.name,
                    "path": rel,
                    "type": entry_type,
                    "size_bytes": size_bytes,
                }
            )

        return {
            "node_name": configured_name,
            "path": target_dir.relative_to(root_resolved).as_posix() or ".",
            "entries": entries,
            "count": len(entries),
            "truncated": truncated,
        }

    @app.post("/tools/read_file", dependencies=[Depends(require_bearer_auth)])
    async def tool_read_file(payload: ReadFileRequest) -> dict[str, Any]:
        if not configured_root.exists():
            raise HTTPException(
                status_code=status.HTTP_404_NOT_FOUND,
                detail="Allowlisted root directory does not exist on this node.",
            )

        target_file = resolve_safe_path(configured_root, payload.path)
        if not target_file.exists():
            raise HTTPException(
                status_code=status.HTTP_404_NOT_FOUND,
                detail="Requested file does not exist.",
            )
        if not target_file.is_file():
            raise HTTPException(
                status_code=status.HTTP_400_BAD_REQUEST,
                detail="Requested path is not a regular file.",
            )

        limit = min(payload.max_bytes, default_max_bytes)
        raw_size = target_file.stat().st_size
        with target_file.open("rb") as fh:
            data = fh.read(limit + 1)

        truncated = len(data) > limit
        chunk = data[:limit]
        content = chunk.decode("utf-8", errors="replace")

        return {
            "node_name": configured_name,
            "path": target_file.relative_to(configured_root.resolve()).as_posix(),
            "size_bytes": raw_size,
            "truncated": truncated,
            "content": content,
        }

    return app


app = create_app()


def main() -> None:
    import uvicorn

    if not os.getenv("NODE_TOKEN"):
        raise SystemExit("Error: NODE_TOKEN environment variable must be set before starting node_agent.")

    host = os.getenv("NODE_HOST", "127.0.0.1")
    port = int(os.getenv("NODE_PORT", "8765"))
    uvicorn.run("node_agent:app", host=host, port=port, reload=False)


if __name__ == "__main__":
    main()
