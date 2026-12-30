# anvil-web-mcp

Lightweight Rust MCP server and CLI web toolset (`web_search` + `fetch_url`) built on top of `axum`, `tokio`, `serde_json`, and the system `curl` binary.

Designed to build offline with minimal dependencies (no `rmcp`, `reqwest`, or `scraper`) and work without any search API keys.

## Features

- **Zero API keys required:** `web_search` tries DuckDuckGo Lite, falls back to DuckDuckGo HTML (with an isolated per-request temporary cookie jar), and falls back to Bing (with Base64URL destination decoding).
- **Minimal dependencies:** Only `axum = "0.8"`, `serde_json = "1"`, and `tokio = "1"` (without `tokio/process` — executes `curl` / `curl.exe` via `std::process::Command` inside `spawn_blocking`).
- **Dual MCP transport + direct CLI modes:**
  - **Stdio MCP** (`--stdio`) for standard MCP clients
  - **HTTP MCP** (`POST /mcp`, `GET /health`)
  - **Direct CLI** (`--search`, `--fetch`, `--fetch-file`) returning JSON to stdout — handy for restricted sandboxes without an MCP client
- **Safe & compact `fetch_url`:**
  - Enforces `http`/`https` schemes and redirect protocols (`--proto =http,https --proto-redir =http,https`), max 8 redirects, and 5 MB max response size
  - Converts HTML to clean plain text (strips `script`/`style`/`noscript`/`svg`/`template`, decodes HTML entities), preserves line breaks for plain text/JSON/Markdown, detects binary responses, and optionally extracts up to 25 resolved page links

## Build & Test

```powershell
cargo test --offline
cargo build --release --offline
```

*(Omit `--offline` if building in a normal environment without a pre-populated Cargo cache.)*

## Usage

### 1. MCP Stdio Mode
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
# Search the web
.\target\release\mcp_server.exe --search "rust async" --limit 5

# Fetch a URL
.\target\release\mcp_server.exe --fetch "https://example.com" --max-chars 16000

# Fetch a URL from the first non-empty line of a file
.\target\release\mcp_server.exe --fetch-file url.txt --max-chars 8000 --no-links
```

Or via `cargo run` from a restricted environment:
```powershell
cargo run -q --offline --release --manifest-path path\to\mcp_server\Cargo.toml -- --search "rust async" --limit 5
cargo run -q --offline --release --manifest-path path\to\mcp_server\Cargo.toml -- --fetch-file url.txt
```

## Tools Exposed over MCP

- **`web_search`**:
  - `query` (string, required)
  - `limit` (integer, optional, `1..=20`, default `8`)
- **`fetch_url`**:
  - `url` (string, required)
  - `max_chars` (integer, optional, `500..=200000`, default `16000`)
  - `include_links` (boolean, optional, default `true`, up to 25 unique resolved links)
