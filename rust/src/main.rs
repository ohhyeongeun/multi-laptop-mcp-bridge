use std::env;
use std::process;

use mcp_bridge::agent::{handle_agent_request, AgentConfig, AgentState};
use mcp_bridge::env::load_dotenv;
use mcp_bridge::http::serve_blocking;
use mcp_bridge::hub::{handle_hub_request, HubConfig, HubState, SERVER_NAME, SERVER_VERSION};

fn print_usage() {
    eprintln!(
        "{} v{} (Rust zero-dependency single binary)\n\
         \n\
         Usage:\n\
           mcp-bridge hub      Start the central MCP Streamable HTTP hub\n\
           mcp-bridge agent    Start the read-only laptop node agent\n\
           mcp-bridge --help   Show this help message\n\
           mcp-bridge --version\n\
         \n\
         Hub env vars:   HUB_TOKEN (required), HUB_HOST (127.0.0.1), HUB_PORT (8000),\n\
                         NODES_CONFIG (nodes.json), NODE_TIMEOUT_SECONDS (5.0)\n\
         Agent env vars: NODE_TOKEN (required), NODE_HOST (127.0.0.1), NODE_PORT (8765),\n\
                         NODE_NAME, NODE_ALLOW_ROOT (./shared), NODE_MAX_READ_BYTES (262144)",
        SERVER_NAME, SERVER_VERSION
    );
}

fn main() {
    load_dotenv();

    let mut args = env::args().skip(1);
    let Some(cmd) = args.next() else {
        print_usage();
        process::exit(1);
    };

    match cmd.as_str() {
        "hub" => {
            let config = match HubConfig::from_env() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("Error loading hub configuration: {}", e);
                    process::exit(1);
                }
            };
            if config.hub_token.is_empty() {
                eprintln!("Error: HUB_TOKEN environment variable must be set before starting hub.");
                process::exit(1);
            }
            let host = env::var("HUB_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
            let port = env::var("HUB_PORT").unwrap_or_else(|_| "8000".to_string());
            let bind = format!("{}:{}", host, port);
            let node_count = config.nodes.len();
            let state = HubState::new(config);
            eprintln!(
                "[mcp-bridge] Hub listening on http://{} ({} configured nodes)",
                bind, node_count
            );
            if let Err(e) = serve_blocking(&bind, move |req| handle_hub_request(&state, req)) {
                eprintln!("Hub server error: {}", e);
                process::exit(1);
            }
        }
        "agent" => {
            let config = AgentConfig::from_env();
            if config.token.is_empty() {
                eprintln!("Error: NODE_TOKEN environment variable must be set before starting agent.");
                process::exit(1);
            }
            let host = env::var("NODE_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
            let port = env::var("NODE_PORT").unwrap_or_else(|_| "8765".to_string());
            let bind = format!("{}:{}", host, port);
            let name = config.node_name.clone();
            let root = config.allow_root.display().to_string();
            let state = AgentState::new(config);
            eprintln!(
                "[mcp-bridge] Agent '{}' listening on http://{} (allow_root: {})",
                name, bind, root
            );
            if let Err(e) = serve_blocking(&bind, move |req| handle_agent_request(&state, req)) {
                eprintln!("Agent server error: {}", e);
                process::exit(1);
            }
        }
        "-h" | "--help" | "help" => print_usage(),
        "-V" | "--version" | "version" => {
            println!("{} {}", SERVER_NAME, SERVER_VERSION);
        }
        other => {
            eprintln!("Unknown subcommand '{}'\n", other);
            print_usage();
            process::exit(1);
        }
    }
}
