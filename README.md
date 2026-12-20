[한국어](README.md) | [English](README.en.md) | [简体中文](README.zh.md)

# multi-laptop-mcp-bridge

서로 다른 3대(이상)의 노트북을 **MCP (Model Context Protocol)** 로 안전하게 연결하는 초경량 Python 브리지입니다.  
A zero-bloat Python bridge that connects 3+ separate laptops through a single **MCP Streamable HTTP (`/mcp`)** hub.

## 아키텍처 / Architecture

```
[AI Client: Gemini / Claude Desktop / ChatGPT]
                      │  MCP Streamable HTTP (POST /mcp + Bearer HUB_TOKEN)
                      ▼
               [hub_server.py]  ← reads nodes.json
          ┌───────────┼───────────┐
          ▼           ▼           ▼
   [laptop-1]    [laptop-2]    [laptop-3]
  node_agent.py node_agent.py node_agent.py
  (allowlisted  (allowlisted  (allowlisted
   root only)    root only)    root only)
```

- **`node_agent.py`**: 각 노트북에서 실행되는 경량 읽기 전용 에이전트 (FastAPI + uvicorn). 명시적으로 지정된 허용 디렉터리(`NODE_ALLOW_ROOT`) 내부만 접근할 수 있으며 `NODE_TOKEN` Bearer 인증이 필수입니다.
- **`hub_server.py`**: `nodes.json`에 등록된 모든 노트북을 집계해 MCP Streamable HTTP(`/mcp`)로 노출하는 중앙 허브입니다. `list_nodes`, `node_ping`, `node_system_info`, `node_list_files`, `node_read_file` 도구를 제공하며, 오프라인/응답 없는 노드도 오류를 안전하게 처리합니다.

---

## 보안 경고 / Security Notice

> **신뢰할 수 있는 사설 네트워크에서만 사용하세요 / Use only on trusted private networks.**
> - 기본 바인딩 주소는 `127.0.0.1`입니다. 다른 노트북에서 접속할 때만 **Tailscale / WireGuard** 인터페이스 IP 또는 신뢰할 수 있는 내부 LAN IP로 바인딩하세요.
> - 외부 인터넷에 직접 노출하지 마세요. 부득이하게 외부 AI 클라이언트(Gemini/ChatGPT 등)와 연결할 경우 반드시 **HTTPS 리버스 프록시(Caddy, Nginx, Tailscale Funnel 등)** 와 강력한 랜덤 Bearer 토큰을 함께 사용하세요.
> - `.env`와 `nodes.json`은 `.gitignore`에 포함되어 있습니다. 실제 토큰, IP, 개인 경로를 저장소에 커밋하지 마세요.

---

## 네트워크 선택: LAN vs Tailscale

| 항목 | 사설 LAN (같은 Wi-Fi) | Tailscale (권장) |
| --- | --- | --- |
| 적용 환경 | 집/사무실의 같은 공유기 아래 | 서로 다른 Wi-Fi, 카페, 집-학교 등 원격 환경 |
| 암호화 | 평문 HTTP (별도 TLS 필요) | WireGuard 종단간 암호화 내장 |
| 주소 관리 | DHCP 변경 가능 (고정 IP 필요) | MagicDNS (`laptop-1.tailnet.ts.net`) 자동 유지 |
| 포트포워딩 | 필요 없음 (방화벽만 허용) | 필요 없음 |

---

## 빠른 시작 / Quick Start

### 1. 설치 / Install (모든 노트북 공통)

```bash
git clone https://github.com/ohhyeongeun/multi-laptop-mcp-bridge.git
cd multi-laptop-mcp-bridge
python3 -m venv .venv
source .venv/bin/activate  # Windows PowerShell: .venv\Scripts\Activate.ps1
pip install -r requirements.txt
```

강력한 랜덤 토큰 생성 / Generate strong random tokens:

```bash
python3 -c "import secrets; print(secrets.token_urlsafe(32))"
```

### 2. 각 노트북(laptop-1, 2, 3)에서 `node_agent.py` 실행

각 노트북에서 공유할 폴더만 `NODE_ALLOW_ROOT`로 지정합니다.

```bash
mkdir -p ./shared
export NODE_TOKEN="<laptop-1 전용 랜덤 토큰>"
export NODE_NAME="laptop-1"
export NODE_ALLOW_ROOT="./shared"
export NODE_HOST="0.0.0.0"   # 가능하면 Tailscale IP로 지정 권장
export NODE_PORT="8765"

python3 node_agent.py
```

`laptop-2`, `laptop-3`에서도 각각 고유한 `NODE_TOKEN`과 `NODE_NAME`으로 동일하게 실행하세요.

### 3. 중앙 허브 노트북에서 `hub_server.py` 실행

```bash
cp nodes.example.json nodes.json
# nodes.json의 url을 각 노트북의 Tailscale MagicDNS 또는 사설 LAN 주소로 수정하세요.

export HUB_TOKEN="<허브 전용 랜덤 토큰>"
export NODE_TOKEN_LAPTOP_1="<laptop-1 토큰>"
export NODE_TOKEN_LAPTOP_2="<laptop-2 토큰>"
export NODE_TOKEN_LAPTOP_3="<laptop-3 토큰>"
export NODES_CONFIG="nodes.json"
export HUB_HOST="127.0.0.1"
export HUB_PORT="8000"

python3 hub_server.py
```

동작 확인 / Smoke test:

```bash
curl -s http://127.0.0.1:8000/health
curl -s -H "Authorization: Bearer $HUB_TOKEN" http://127.0.0.1:8000/nodes
```

### 4. 테스트 실행 / Run Tests

```bash
pytest -v
```

---

## AI 클라이언트 MCP 연결 예시 / Client Connection Examples

외부 클라우드 AI 클라이언트에서 접속하려면 허브의 `/mcp` 엔드포인트를 HTTPS 리버스 프록시(예: `https://hub.example.ts.net/mcp`) 뒤에 두세요.

### Gemini (`customize/connectors`)
1. `customize/connectors`에서 새 원격 MCP 커넥터를 추가합니다.
2. **Server URL**: `https://hub.example.ts.net/mcp`
3. **Authentication**: Bearer Token (`HUB_TOKEN` 값 입력)

### Claude Desktop (`claude_desktop_config.json`)
`mcp-remote` 등 Streamable HTTP 브리지 또는 원격 커넥터 설정 예시:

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
1. MCP 커넥터 추가 메뉴에서 원격 서버 URL을 입력합니다.
2. **Endpoint**: `https://hub.example.ts.net/mcp`
3. **Auth Header**: `Authorization: Bearer <HUB_TOKEN>`

---

## 제공되는 MCP 도구 / Exposed Tools

| 도구 이름 | 설명 |
| --- | --- |
| `list_nodes` | 등록된 모든 노트북의 온라인 여부와 지연시간(ms) 조회 |
| `node_ping` | 특정 노트북(`node_id`) 상태 및 응답 속도 확인 |
| `node_system_info` | OS, Python 버전, CPU 코어 수, 허용 경로 디스크 사용량 조회 |
| `node_list_files` | `NODE_ALLOW_ROOT` 내부 파일/폴더 목록 조회 (경로 이탈 차단) |
| `node_read_file` | `NODE_ALLOW_ROOT` 내부 UTF-8 텍스트 파일 읽기 (용량 제한 적용) |

---

## License

MIT License — see [LICENSE](./LICENSE).
