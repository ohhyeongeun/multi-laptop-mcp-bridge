# multi-laptop-mcp-bridge (Rust)

High-performance Rust implementation of `multi-laptop-mcp-bridge` providing both `mcp-node-agent` and `mcp-hub-server` binaries in a single crate with full protocol and security parity.

## Binaries

- **`mcp-node-agent`**: Lightweight read-only Axum server running on each laptop.
  - Constant-time Bearer token verification (`subtle`), failing closed (`503`) if `NODE_TOKEN` is unset.
  - Strict allowlisted-root containment blocking `..` traversal, absolute paths, Windows drive prefixes, null bytes, and symlink escapes.
  - Native OS, CPU, RAM, and disk metrics via `sysinfo`.
- **`mcp-hub-server`**: Central MCP Streamable HTTP (`/mcp`) JSON-RPC 2.0 hub.
  - Concurrent node health/status aggregation via `tokio` + `reqwest` (`rustls-tls`) with configurable timeout.
  - Exposes `list_nodes`, `node_ping`, `node_system_info`, `node_list_files`, and `node_read_file`.

## Build & Test

```bash
cargo test
cargo build --release
```

## Quick Start

```bash
# On each laptop (reads .env or CLI flags)
NODE_TOKEN=<token> NODE_NAME=laptop-1 NODE_ALLOW_ROOT=./shared ./target/release/mcp-node-agent

# On the hub laptop
HUB_TOKEN=<hub-token> NODES_CONFIG=../nodes.json ./target/release/mcp-hub-server
```
