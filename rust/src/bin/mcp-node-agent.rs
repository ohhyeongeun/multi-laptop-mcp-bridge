//! Binary entry point for `mcp-node-agent`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use multi_laptop_mcp_bridge::node::{
    create_node_router, NodeAgentConfig, DEFAULT_MAX_READ_BYTES,
};

#[derive(Parser)]
#[command(
    name = "mcp-node-agent",
    version,
    about = "Read-only laptop node agent for multi-laptop-mcp-bridge"
)]
struct Args {
    /// Bearer token required to authenticate requests
    #[arg(long, env = "NODE_TOKEN", default_value = "")]
    token: String,

    /// Human-readable name for this laptop node
    #[arg(long, env = "NODE_NAME")]
    name: Option<String>,

    /// Allowlisted root directory exposed to the hub
    #[arg(long, env = "NODE_ALLOW_ROOT", default_value = "./shared")]
    allow_root: PathBuf,

    /// Maximum bytes returned per read_file request
    #[arg(long, env = "NODE_MAX_READ_BYTES", default_value_t = DEFAULT_MAX_READ_BYTES)]
    max_read_bytes: usize,

    /// Bind host address (default 127.0.0.1; use Tailscale or LAN IP for remote access)
    #[arg(long, env = "NODE_HOST", default_value = "127.0.0.1")]
    host: String,

    /// Bind port
    #[arg(long, env = "NODE_PORT", default_value_t = 8765)]
    port: u16,
}

#[tokio::main]
async fn main() -> ExitCode {
    let _ = dotenvy::dotenv();
    let args = Args::parse();

    if args.token.is_empty() {
        eprintln!("Error: NODE_TOKEN environment variable (or --token) must be set before starting mcp-node-agent.");
        return ExitCode::FAILURE;
    }

    let addr: SocketAddr = match format!("{}:{}", args.host, args.port).parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Error: invalid bind address '{}:{}': {e}", args.host, args.port);
            return ExitCode::FAILURE;
        }
    };

    let config = NodeAgentConfig::new(args.token, args.allow_root, args.name, args.max_read_bytes);
    let node_name = config.node_name.clone();
    let app = create_node_router(config);

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Error: failed to bind {addr}: {e}");
            return ExitCode::FAILURE;
        }
    };

    eprintln!("mcp-node-agent ({node_name}) listening on http://{addr}");
    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("Server error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
