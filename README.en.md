[한국어](README.md) | [English](README.en.md) | [简体中文](README.zh.md)

# multi-laptop-mcp-bridge

An ultra-lightweight Python bridge that securely connects 3 or more separate laptops via **MCP (Model Context Protocol)**.
A zero-bloat Python bridge that connects 3+ separate laptops through a single **MCP Streamable HTTP (`/mcp`)** hub.

## Architecture

```
[AI Client: Gemini / Claude Desktop / ChatGPT]
                      │  MCP Streamable HTTP (POST /mcp + Bearer token)
                      ▼
               [hub_server.py]  ← reads nodes.json
          ┌───────────┼───────────┐
          ▼           ▼           ▼
   [laptop-1]    [laptop-2]    [laptop-3]
  node_agent.py node_agent.py node_agent.py
  (allowlisted  (allowlisted  (allowlisted
   root only)    root only)    root only)
```

- **`node_agent.py`**: a lightweight read-only agent (FastAPI + uvicorn) running on each laptop. It can access only the explicitly specified allowed directory (`NODE_ALLOW_ROOT`), and `NODE_TOKEN` Bearer authentication is required.
- **`hub_server.py`**: a central hub that aggregates all laptops registered in `nodes.json` and exposes them over MCP Streamable HTTP (`/mcp`). It provides the `list_nodes`, `node_ping`, `node_system_info`, `node_list_files`, and `node_read_file` tools, and safely handles errors from offline or unresponsive nodes as well.

---

## Security Notice

> **Use only on trusted private networks.**
> - The default bind address is `127.0.0.1`. Bind to a **Tailscale / WireGuard** interface IP or a trusted internal LAN IP only when connecting from another laptop.
> - Do not expose it directly to the external internet. If you must connect an external AI client (Gemini/ChatGPT, etc.), always use an **HTTPS reverse proxy (Caddy, Nginx, Tailscale Funnel, etc.)** together with a strong random Bearer token.
> - `.env` and `nodes.json` are included in `.gitignore`. Do not commit real tokens, IPs, or personal paths to the repository.

---

## Network Choice: LAN vs Tailscale

| Item | Private LAN (same Wi-Fi) | Tailscale (recommended) |
| --- | --- | --- |
| Environment | Under the same router at home/office | Different Wi-Fi, a café, home–school, and other remote environments |
| Encryption | Plain HTTP (separate TLS required) | Built-in WireGuard end-to-end encryption |
| Address management | DHCP can change it (a fixed IP is needed) | MagicDNS (`laptop-1.tailnet.ts.net`) is maintained automatically |
| Port forwarding | Not needed (just allow it in the firewall) | Not needed |

---

## Quick Start

### 1. Install (common to all laptops)

```bash
git clone https://github.com/ohhyeongeun/multi-laptop-mcp-bridge.git
cd multi-laptop-mcp-bridge
python3 -m venv .venv
source .venv/bin/activate  # Windows PowerShell: .venv\Scripts\Activate.ps1
pip install -r requirements.txt
```

Generate strong random tokens:

```bash
python3 -c "import secrets; print(secrets.token_urlsafe(32))"
```

### 2. Run `node_agent.py` on each laptop (laptop-1, 2, 3)

On each laptop, designate only the folder to share as `NODE_ALLOW_ROOT`.

```bash
mkdir -p ./shared
export NODE_TOKEN=<laptop_token>
export NODE_NAME="laptop-1"
export NODE_ALLOW_ROOT="./shared"
export NODE_HOST="0.0.0.0"   # specifying a Tailscale IP is recommended if possible
export NODE_PORT="8765"

python3 node_agent.py
```

Run it the same way on `laptop-2` and `laptop-3`, each with its own unique `NODE_TOKEN` and `NODE_NAME`.

### 3. Run `hub_server.py` on the central hub laptop

```bash
cp nodes.example.json nodes.json
# Edit the url values in nodes.json to each laptop's Tailscale MagicDNS or private LAN address.

export HUB_TOKEN=<hub_token>
export NODE_TOKEN_LAPTOP_1="<laptop-1 token>"
export NODE_TOKEN_LAPTOP_2="<laptop-2 token>"
export NODE_TOKEN_LAPTOP_3="<laptop-3 token>"
export NODES_CONFIG="nodes.json"
export HUB_HOST="127.0.0.1"
export HUB_PORT="8000"

python3 hub_server.py
```

Smoke test:

```bash
curl -s http://127.0.0.1:8000/health
curl -s -H "Authorization: Bearer $HUB_TOKEN" http://127.0.0.1:8000/nodes
```

### 4. Run Tests

```bash
pytest -v
```

---

## Client Connection Examples

To connect from an external cloud AI client, put the hub's `/mcp` endpoint behind an HTTPS reverse proxy (e.g. `https://hub.example.ts.net/mcp`).

### Gemini (`customize/connectors`)
1. Add a new remote MCP connector in `customize/connectors`.
2. **Server URL**: `https://hub.example.ts.net/mcp`
3. **Authentication**: Bearer token (enter the `HUB_TOKEN` value)

### Claude Desktop (`claude_desktop_config.json`)
Example configuration using a Streamable HTTP bridge such as `mcp-remote`, or a remote connector:

```json
{
  "mcpServers": {
    "multi-laptop-bridge": {
      "command": "npx",
      "args": [
        "-y",
        "mcp-remote",
        "https://hub.example.ts.net/mcp",
        "--header",
        "Authorization: Bearer ${HUB_TOKEN}"
      ]
    }
  }
}
```

### ChatGPT (Custom MCP Connector / Developer Mode)
1. Enter the remote server URL in the MCP connector add menu.
2. **Endpoint**: `https://hub.example.ts.net/mcp`
3. **Auth Header**: `Authorization: Bearer <HUB_TOKEN>`

---

## Exposed Tools

| Tool name | Description |
| --- | --- |
| `list_nodes` | Look up whether all registered laptops are online and their latency (ms) |
| `node_ping` | Check the status and response speed of a specific laptop (`node_id`) |
| `node_system_info` | Look up the OS, Python version, CPU core count, and disk usage of the allowed path |
| `node_list_files` | List files/folders inside `NODE_ALLOW_ROOT` (path traversal is blocked) |
| `node_read_file` | Read a UTF-8 text file inside `NODE_ALLOW_ROOT` (size limit applies) |

---

## License

MIT License — see [LICENSE](./LICENSE).
