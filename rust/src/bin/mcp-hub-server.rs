//! Binary entry point for `mcp-hub-server`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use multi_laptop_mcp_bridge::hub::{create_hub_router, load_nodes_config, HubConfig};

#[derive(Parser)]
#[command(
    name = "mcp-hub-server",
    version,
    about = "Central MCP Streamable HTTP hub for multi-laptop-mcp-bridge"
)]
struct Args {
    /// Bearer token required for /mcp and /nodes requests
    #[arg(long, env = "HUB_TOKEN", default_value = "")]
    token: String,

    /// Path to nodes.json configuration file
    #[arg(long, env = "NODES_CONFIG", default_value = "nodes.json")]
    nodes_config: PathBuf,

    /// HTTP timeout in seconds when calling laptop node agents
    #[arg(long, env = "NODE_TIMEOUT_SECONDS", default_value_t = 5.0)]
    timeout_seconds: f64,

    /// Bind host address
    #[arg(long, env = "HUB_HOST", default_value = "127.0.0.1")]
    host: String,

    /// Bind port
    #[arg(long, env = "HUB_PORT", default_value_t = 8000)]
    port: u16,
}

#[tokio::main]
async fn main() -> ExitCode {
    let _ = dotenvy::dotenv();
    let args = Args::parse();

    if args.token.is_empty() {
        eprintln!("Error: HUB_TOKEN environment variable (or --token) must be set before starting mcp-hub-server.");
        return ExitCode::FAILURE;
    }

    let nodes = match load_nodes_config(&args.nodes_config) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("Error: {e}");
            return ExitCode::FAILURE;
        }
    };

    let addr: SocketAddr = match format!("{}:{}", args.host, args.port).parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("Error: invalid bind address '{}:{}': {e}", args.host, args.port);
            return ExitCode::FAILURE;
        }
    };

    let node_count = nodes.len();
    let app = create_hub_router(HubConfig {
        hub_token: args.token,
        nodes,
        timeout_seconds: args.timeout_seconds,
        env_lookup: None,
    });

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Error: failed to bind {addr}: {e}");
            return ExitCode::FAILURE;
        }
    };

    eprintln!("mcp-hub-server listening on http://{addr} ({node_count} nodes configured)");
    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("Server error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
