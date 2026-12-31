# anvil-web-mcp

Lightweight **hybrid** Rust MCP server and CLI web toolset built on `axum`, `tokio`, `serde_json`, system `curl`, and headless Chrome/Edge via Chrome DevTools Protocol (CDP) — with **zero API keys** and **offline-buildable minimal dependencies**.

## Hybrid Architecture (7 Token-Frugal MCP Tools)

### Fast Path (`curl` — low RAM, < 0.5s, token-efficient)
- **`web_search`** — Multi-fallback chain: DuckDuckGo Lite → DuckDuckGo HTML (isolated per-request cookie jar) → Bing HTML → Bing RSS (clean XML direct URLs) → optional headless browser fallback if curl endpoints are blocked.
- **`fetch_url`** — Fetches `http`/`https` pages as clean **Markdown**, plain text, or raw JSON/RSS/XML, supports **`start_char` pagination** (`start_char` / `end_char` / `total_chars`), prioritizes main-content links over `<nav>`/`<header>`/`<footer>`, extracts `<form>` metadata, and **auto-renders JS/SPA pages** (`render_js: "auto" | "always" | "never"`) via headless Chrome/Edge when needed.
- **`fetch_many`** — Fetches up to 6 URLs concurrently in a single call.
- **`http_request`** — Full HTTP client (`GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `HEAD`, `OPTIONS`) with custom headers, raw/JSON body, redirect control, response header inspection, and optional cookie sessions.

### Browser Path (On-demand Headless Chrome / Edge via CDP)
Built with a pure-Rust RFC 6455 WebSocket + localhost CDP client (`src/browser.rs`, zero extra WebSocket crates):
- **`browser_open`** — Navigates with full JavaScript/SPA execution (plus optional custom `headers` such as `Authorization`), and returns visible text plus up to 65 numbered interactive elements (`id`) including current input values and checkbox/radio states.
- **`browser_act`** — Unified interactive action tool covering:
  - **DOM & Input**: `click`, `type`, `select`, `hover`, `press_key` (`Enter`, `Escape`, `Tab`, `ArrowDown`, etc.), `scroll`, `wait`, `back`, `forward`, `snapshot`
  - **Multi-Tab**: `tabs`, `new_tab`, `switch_tab`, `close_tab` (plus automatic following of `target="_blank"` tabs)
  - **State & Export**: `cookies` (read including `HttpOnly`, set, delete, clear), `storage` (`localStorage` / `sessionStorage`), `screenshot` (viewport or `direction: "full"` PNG saved to file), `pdf` (saved to file)
  - **Observability & Lifecycle**: `network` (XHR/Fetch/Document traffic), `console` (browser console & uncaught JS exceptions), `close` (with auto-dismissal of JS dialogs)
- **`browser_eval`** — Evaluates JavaScript (including `Promise`s) in the active page.

*(Legacy aliases `browser_click`, `browser_type`, and `browser_close` remain supported in `tools/call` for backward compatibility.)*

Override the browser executable path anytime with `ANVIL_BROWSER_PATH`.

## Build & Test

```powershell
cargo test --offline --locked
cargo build --release --offline --locked
```

*(Omit `--offline` when building without a pre-populated Cargo cache.)*

## Usage

### 1. MCP Stdio Mode (Recommended for AnviLLM / Claude Desktop / Cline / Roo Code / OpenCode)
```powershell
.\target\release\mcp_server.exe --stdio
```

Example `mcpServers` config:
```json
{
  "mcpServers": {
    "anvil-web-tools": {
      "command": "C:\\path\\to\\mcp_server.exe",
      "args": ["--stdio"]
    }
  }
}
```

### 2. MCP HTTP Mode
```powershell
.\target\release\mcp_server.exe --port 8787
```
- `POST http://127.0.0.1:8787/mcp` — JSON-RPC 2.0 (`initialize`, `ping`, `tools/list`, `tools/call`, `resources/list`, `resources/templates/list`, `prompts/list`, `notifications/*`)
- `GET http://127.0.0.1:8787/health` — returns `200 ok`

### 3. Direct CLI Mode
```powershell
.\target\release\mcp_server.exe --search "rust async" --limit 5
.\target\release\mcp_server.exe --fetch "https://example.com" --max-chars 16000
.\target\release\mcp_server.exe --fetch-file url.txt --max-chars 8000 --no-links
```
