[한국어](README.md) | [English](README.en.md) | [简体中文](README.zh.md)

# multi-laptop-mcp-bridge

一个超轻量 Python 桥接工具，通过 **MCP（Model Context Protocol）** 安全地连接 3 台（或更多）不同的笔记本电脑。
A zero-bloat Python bridge that connects 3+ separate laptops through a single **MCP Streamable HTTP (`/mcp`)** hub.

## 架构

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

- **`node_agent.py`**：在每台笔记本电脑上运行的轻量只读代理（FastAPI + uvicorn）。只能访问明确指定的允许目录（`NODE_ALLOW_ROOT`），且必须进行 `NODE_TOKEN` Bearer 认证。
- **`hub_server.py`**：中央枢纽，汇总 `nodes.json` 中注册的所有笔记本电脑，并通过 MCP Streamable HTTP（`/mcp`）对外暴露。提供 `list_nodes`、`node_ping`、`node_system_info`、`node_list_files`、`node_read_file` 工具，并能安全处理离线或无响应节点的错误。

---

## 安全警告

> **仅在可信的私有网络中使用。**
> - 默认绑定地址为 `127.0.0.1`。仅在从其他笔记本电脑连接时，才绑定到 **Tailscale / WireGuard** 接口 IP 或可信的内部 LAN IP。
> - 不要直接暴露到外部互联网。如不得已要连接外部 AI 客户端（Gemini/ChatGPT 等），务必同时使用 **HTTPS 反向代理（Caddy、Nginx、Tailscale Funnel 等）** 和强随机 Bearer 令牌。
> - `.env` 和 `nodes.json` 已包含在 `.gitignore` 中。不要将真实令牌、IP 或个人路径提交到仓库。

---

## 网络选择：LAN 与 Tailscale

| 项目 | 私有 LAN（同一 Wi-Fi） | Tailscale（推荐） |
| --- | --- | --- |
| 适用环境 | 家庭/办公室同一路由器下 | 不同 Wi-Fi、咖啡馆、家庭—学校等远程环境 |
| 加密 | 明文 HTTP（需要单独的 TLS） | 内置 WireGuard 端到端加密 |
| 地址管理 | DHCP 可能更改（需要固定 IP） | MagicDNS（`laptop-1.tailnet.ts.net`）自动维护 |
| 端口转发 | 不需要（只需在防火墙中放行） | 不需要 |

---

## 快速开始

### 1. 安装（所有笔记本电脑通用）

```bash
git clone https://github.com/ohhyeongeun/multi-laptop-mcp-bridge.git
cd multi-laptop-mcp-bridge
python3 -m venv .venv
source .venv/bin/activate  # Windows PowerShell: .venv\Scripts\Activate.ps1
pip install -r requirements.txt
```

生成强随机令牌：

```bash
python3 -c "import secrets; print(secrets.token_urlsafe(32))"
```

### 2. 在每台笔记本电脑（laptop-1、2、3）上运行 `node_agent.py`

在每台笔记本电脑上，仅将要共享的文件夹指定为 `NODE_ALLOW_ROOT`。

```bash
mkdir -p ./shared
export NODE_TOKEN=<laptop_token>
export NODE_NAME="laptop-1"
export NODE_ALLOW_ROOT="./shared"
export NODE_HOST="0.0.0.0"   # 如有可能，建议指定为 Tailscale IP
export NODE_PORT="8765"

python3 node_agent.py
```

在 `laptop-2`、`laptop-3` 上也以各自唯一的 `NODE_TOKEN` 和 `NODE_NAME` 以相同方式运行。

### 3. 在中央枢纽笔记本电脑上运行 `hub_server.py`

```bash
cp nodes.example.json nodes.json
# 将 nodes.json 中的 url 修改为各笔记本电脑的 Tailscale MagicDNS 或私有 LAN 地址。

export HUB_TOKEN=<hub_token>
export NODE_TOKEN_LAPTOP_1="<laptop-1 令牌>"
export NODE_TOKEN_LAPTOP_2="<laptop-2 令牌>"
export NODE_TOKEN_LAPTOP_3="<laptop-3 令牌>"
export NODES_CONFIG="nodes.json"
export HUB_HOST="127.0.0.1"
export HUB_PORT="8000"

python3 hub_server.py
```

运行确认 / Smoke test：

```bash
curl -s http://127.0.0.1:8000/health
curl -s -H "Authorization: Bearer $HUB_TOKEN" http://127.0.0.1:8000/nodes
```

### 4. 运行测试

```bash
pytest -v
```

---

## AI 客户端 MCP 连接示例

如要从外部云端 AI 客户端连接，请将枢纽的 `/mcp` 端点置于 HTTPS 反向代理（例如 `https://hub.example.ts.net/mcp`）之后。

### Gemini（`customize/connectors`）
1. 在 `customize/connectors` 中添加新的远程 MCP 连接器。
2. **Server URL**：`https://hub.example.ts.net/mcp`
3. **Authentication**：Bearer 令牌（输入 `HUB_TOKEN` 的值）

### Claude Desktop（`claude_desktop_config.json`）
使用 `mcp-remote` 等 Streamable HTTP 桥接或远程连接器的配置示例：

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

### ChatGPT（Custom MCP Connector / Developer Mode）
1. 在 MCP 连接器添加菜单中输入远程服务器 URL。
2. **Endpoint**：`https://hub.example.ts.net/mcp`
3. **Auth Header**：`Authorization: Bearer <HUB_TOKEN>`

---

## 提供的 MCP 工具

| 工具名称 | 说明 |
| --- | --- |
| `list_nodes` | 查询所有已注册笔记本电脑的在线状态与延迟（ms） |
| `node_ping` | 确认特定笔记本电脑（`node_id`）的状态与响应速度 |
| `node_system_info` | 查询 OS、Python 版本、CPU 核心数、允许路径的磁盘使用量 |
| `node_list_files` | 查询 `NODE_ALLOW_ROOT` 内部的文件/文件夹列表（阻止路径穿越） |
| `node_read_file` | 读取 `NODE_ALLOW_ROOT` 内部的 UTF-8 文本文件（适用容量限制） |

---

## 许可证

MIT License — 见 [LICENSE](./LICENSE)。
