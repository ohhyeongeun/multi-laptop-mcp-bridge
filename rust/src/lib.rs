//! Rust implementation of `multi-laptop-mcp-bridge`:
//! - [`auth`]: Constant-time Bearer token verification via `subtle`.
//! - [`node`]: Read-only laptop node agent with strict path-traversal & symlink containment and native `sysinfo` metrics.
//! - [`hub`]: Central MCP Streamable HTTP (`/mcp`) JSON-RPC 2.0 hub aggregating multiple laptop nodes.

pub mod auth;
pub mod hub;
pub mod node;

pub const PROTOCOL_VERSION: &str = "2025-03-26";
pub const SERVER_NAME: &str = "multi-laptop-mcp-bridge";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
