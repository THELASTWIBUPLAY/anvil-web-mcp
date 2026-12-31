//! Lapisan JSON-RPC 2.0 + spesifikasi MCP (initialize, tools/list, tools/call).
//!
//! Ditulis tangan di atas serde_json supaya tidak ada resolver dependensi rmcp:
//! hanya axum, serde_json, dan tokio.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::{browser, web};

const SERVER_NAME: &str = "anvil-web-tools";
const SERVER_VERSION: &str = "0.4.0";
/// Versi protokol MCP yang didukung dan diiklankan server ini.
const PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2026-07-28"];

// kode error JSON-RPC 2.0
const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;

/// Tangani satu pesan JSON-RPC. `None` berarti notifikasi (tidak ada balasan).
pub async fn handle_message(msg: Value) -> Option<Value> {
    if !msg.is_object() {
        return Some(reply(
            None,
            Err(err_obj(INVALID_REQUEST, "pesan JSON-RPC harus berupa objek")),
        ));
    }

    let id = msg.get("id").cloned();
    // Menurut JSON-RPC 2.0, notifikasi adalah request tanpa field "id".
    let is_notification = id.is_none();

    let jsonrpc = msg.get("jsonrpc").and_then(Value::as_str).unwrap_or("");
    let method = msg.get("method").and_then(Value::as_str);

    if jsonrpc != "2.0" {
        return Some(reply(
            id,
            Err(err_obj(INVALID_REQUEST, "field 'jsonrpc' harus \"2.0\"")),
        ));
    }
    let Some(method) = method else {
        return Some(reply(
            id,
            Err(err_obj(INVALID_REQUEST, "field 'method' tidak ada")),
        ));
    };
    let params = msg
        .get("params")
        .cloned()
        .unwrap_or_else(|| Value::Object(Default::default()));

    let result = match method {
        "initialize" => Ok(handle_initialize(&params)),
        "notifications/initialized" | "initialized" | "notifications/cancelled" => Ok(Value::Null),
        m if is_notification && m.starts_with("notifications/") => Ok(Value::Null),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list()),
        "tools/call" => handle_tool_call(&params).await,
        "resources/list" => Ok(json!({ "resources": [] })),
        "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
        "prompts/list" => Ok(json!({ "prompts": [] })),
        other => Err(err_obj(
            METHOD_NOT_FOUND,
            &format!("metode tidak dikenal: {other}"),
        )),
    };

    match result {
        Ok(value) => {
            if is_notification {
                None
            } else {
                Some(reply(id, Ok(value)))
            }
        }
        Err(e) => {
            // error selalu dibalas agar pemanggil tahu penyebab kegagalannya
            Some(reply(id, Err(e)))
        }
    }
}

fn handle_initialize(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let negotiated = requested
        .filter(|v| SUPPORTED_VERSIONS.contains(v))
        .unwrap_or(PROTOCOL_VERSION);
    json!({
        "protocolVersion": negotiated,
        "capabilities": {
            "tools": { "listChanged": false },
        },
        "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
        "instructions": "Alat web hybrid: pakai jalur cepat (web_search multi-fallback, fetch_url pagination & auto-JS, fetch_many paralel, http_request) untuk riset/API; pakai browser_open, browser_act (DOM + multi-tab + cookies/storage + screenshot/pdf + network/console), dan browser_eval untuk web app/SPA penuh.",
    })
}

fn err_obj(code: i32, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

fn reply(id: Option<Value>, result: Result<Value, Value>) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("jsonrpc".into(), json!("2.0"));
    obj.insert("id".into(), id.unwrap_or(Value::Null));
    match result {
        Ok(v) => {
            obj.insert("result".into(), v);
        }
        Err(e) => {
            obj.insert("error".into(), e);
        }
    }
    Value::Object(obj)
}

// ---------------------------------------------------------------- definisi 7 alat ringkas

fn tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "web_search",
                "description": "Cari di web (DuckDuckGo Lite/HTML, Bing HTML/RSS, cadangan headless). Mengembalikan judul, URL, dan cuplikan.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Kata kunci pencarian." },
                        "limit": { "type": "integer", "description": "Maks hasil (1-20, bawaan 8)." }
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "fetch_url",
                "description": "Ambil URL (http/https) jadi Markdown bersih beserta tautan & form. Mendukung pagination (start_char) dan auto-render JS bila halaman SPA kosong.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "URL http/https." },
                        "start_char": { "type": "integer", "description": "Offset karakter awal untuk baca halaman terpotong (bawaan 0)." },
                        "max_chars": { "type": "integer", "description": "Batas teks per bagian (500-200000, bawaan 16000)." },
                        "include_links": { "type": "boolean", "description": "Sertakan tautan & form (bawaan true)." },
                        "format": { "type": "string", "description": "'markdown' (bawaan) atau 'text'." },
                        "render_js": { "type": "string", "description": "Render lewat Chrome headless: 'auto' (bawaan), 'always', atau 'never'." }
                    },
                    "required": ["url"]
                }
            },
            {
                "name": "fetch_many",
                "description": "Ambil hingga 6 URL secara paralel dan kembalikan Markdown ringkas per URL.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "urls": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Daftar URL (maks 6)."
                        },
                        "max_chars_per_url": { "type": "integer", "description": "Batas teks per URL (bawaan 3500)." },
                        "include_links": { "type": "boolean", "description": "Sertakan tautan (bawaan false)." }
                    },
                    "required": ["urls"]
                }
            },
            {
                "name": "http_request",
                "description": "Kirim HTTP request penuh (GET/POST/PUT/PATCH/DELETE/HEAD/OPTIONS) dengan header, body/JSON, redirect, cookie session, dan response headers.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "URL http/https." },
                        "method": { "type": "string", "description": "Metode HTTP (bawaan GET)." },
                        "headers": { "type": "object", "description": "Header tambahan." },
                        "body": { "type": "string", "description": "Body mentah." },
                        "json": { "description": "Body JSON (otomatis set Content-Type)." },
                        "follow_redirects": { "type": "boolean", "description": "Ikuti redirect (bawaan true)." },
                        "max_chars": { "type": "integer", "description": "Batas body respons (bawaan 12000)." },
                        "session": { "type": "string", "description": "Nama sesi cookie opsional." }
                    },
                    "required": ["url"]
                }
            },
            {
                "name": "browser_open",
                "description": "Buka URL di Chrome/Edge headless nyata (JS/SPA aktif), kembalikan teks & elemen interaktif bernomor (`id`).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "URL http/https." },
                        "wait_ms": { "type": "integer", "description": "Tunggu hidrasi JS (0-10000 ms, bawaan 800)." },
                        "max_chars": { "type": "integer", "description": "Batas teks snapshot (bawaan 12000)." },
                        "headers": { "type": "object", "description": "Header HTTP tambahan opsional (mis. Authorization)." }
                    },
                    "required": ["url"]
                }
            },
            {
                "name": "browser_act",
                "description": "Aksi browser: click, type, select, hover, press_key, scroll, wait, back, forward, snapshot, tabs, new_tab, switch_tab, close_tab, cookies, storage, screenshot, pdf, network, console, atau close.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "description": "Nama aksi (click|type|select|hover|press_key|scroll|wait|back|forward|snapshot|tabs|new_tab|switch_tab|close_tab|cookies|storage|screenshot|pdf|network|console|close)." },
                        "target": { "type": "string", "description": "id/CSS selector (click/type/select/hover/wait), index/id/URL tab (new_tab/switch_tab/close_tab), domain filter atau 'clear'/'delete' (cookies/storage/console), atau 'full' (screenshot)." },
                        "text": { "type": "string", "description": "Teks input/option (type/select), nama tombol (press_key), cookie JSON/'k=v' atau nilai storage, URL (new_tab), atau path output file (screenshot/pdf)." },
                        "direction": { "type": "string", "description": "scroll ('down'|'up'|'top'|'bottom'|px), storage ('local'|'session'|'both'), atau screenshot ('full')." },
                        "submit": { "type": "boolean", "description": "Tekan Enter/submit sesudah type (bawaan false)." },
                        "clear": { "type": "boolean", "description": "Kosongkan input sebelum type (bawaan true)." },
                        "wait_ms": { "type": "integer", "description": "Waktu tunggu ms (0-10000)." },
                        "start_char": { "type": "integer", "description": "Offset teks untuk snapshot halaman panjang." },
                        "max_chars": { "type": "integer", "description": "Batas output karakter (bawaan 12000)." }
                    },
                    "required": ["action"]
                }
            },
            {
                "name": "browser_eval",
                "description": "Evaluasi ekspresi/fungsi JavaScript (mendukung Promise) di halaman browser aktif.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "script": { "type": "string", "description": "Kode JS yang dijalankan." },
                        "max_chars": { "type": "integer", "description": "Batas output JSON (bawaan 12000)." }
                    },
                    "required": ["script"]
                }
            }
        ]
    })
}

/// Terima integer JSON atau string angka (kadang model lokal mengirim angka sebagai string).
fn opt_i64(args: &Value, key: &str) -> Option<i64> {
    match args.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    match args.get(key) {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn parse_render_js(args: &Value) -> web::RenderJsMode {
    match args.get("render_js") {
        Some(Value::Bool(true)) => web::RenderJsMode::Always,
        Some(Value::Bool(false)) => web::RenderJsMode::Never,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "always" | "true" | "1" => web::RenderJsMode::Always,
            "never" | "false" | "0" => web::RenderJsMode::Never,
            _ => web::RenderJsMode::Auto,
        },
        _ => web::RenderJsMode::Auto,
    }
}

fn opt_target_str(args: &Value) -> Option<String> {
    args.get("target")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| opt_i64(args, "target").map(|n| n.to_string()))
}

fn opt_headers(args: &Value) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    if let Some(obj) = args.get("headers").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(vs) = v.as_str() {
                headers.insert(k.clone(), vs.to_string());
            }
        }
    }
    headers
}

async fn handle_tool_call(params: &Value) -> Result<Value, Value> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| err_obj(INVALID_PARAMS, "params.name tidak ada"))?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| Value::Object(Default::default()));

    let outcome = match name {
        "web_search" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| err_obj(INVALID_PARAMS, "arguments.query tidak ada"))?;
            let limit = opt_i64(&args, "limit")
                .map(|v| v.clamp(1, 20) as usize)
                .unwrap_or(8);
            match web::web_search(query, limit).await {
                Ok(v) => Ok(tool_text(&v.to_string())),
                Err(e) => Err(e),
            }
        }
        "fetch_url" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| err_obj(INVALID_PARAMS, "arguments.url tidak ada"))?;
            let start_char = opt_i64(&args, "start_char")
                .map(|v| v.max(0) as usize)
                .unwrap_or(0);
            let max_chars = opt_i64(&args, "max_chars").map(|v| v.clamp(500, 200_000) as usize);
            let include_links = opt_bool(&args, "include_links").unwrap_or(true);
            let as_markdown = args
                .get("format")
                .and_then(Value::as_str)
                .map(|f| !f.eq_ignore_ascii_case("text"))
                .unwrap_or(true);
            let render_js = parse_render_js(&args);
            match web::fetch_url_opts(url, start_char, max_chars, include_links, as_markdown, render_js)
                .await
            {
                Ok(v) => Ok(tool_text(&v.to_string())),
                Err(e) => Err(e),
            }
        }
        "fetch_many" => {
            let urls: Vec<String> = args
                .get("urls")
                .and_then(Value::as_array)
                .ok_or_else(|| err_obj(INVALID_PARAMS, "arguments.urls harus berupa array string"))?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            let max_chars = opt_i64(&args, "max_chars_per_url")
                .map(|v| v.clamp(500, 50_000) as usize);
            let include_links = opt_bool(&args, "include_links").unwrap_or(false);
            match web::fetch_many(urls, max_chars, include_links).await {
                Ok(v) => Ok(tool_text(&v.to_string())),
                Err(e) => Err(e),
            }
        }
        "http_request" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| err_obj(INVALID_PARAMS, "arguments.url tidak ada"))?
                .to_string();
            let method = args
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("GET")
                .to_string();
            let mut headers = opt_headers(&args);
            let body = if let Some(b) = args.get("body").and_then(Value::as_str) {
                Some(b.to_string())
            } else if let Some(j) = args.get("json") {
                if !j.is_null() {
                    if !headers.keys().any(|k| k.eq_ignore_ascii_case("content-type")) {
                        headers.insert("Content-Type".into(), "application/json".into());
                    }
                    Some(j.to_string())
                } else {
                    None
                }
            } else {
                None
            };
            let follow_redirects = opt_bool(&args, "follow_redirects").unwrap_or(true);
            let max_chars = opt_i64(&args, "max_chars")
                .map(|v| v.clamp(500, 200_000) as usize)
                .unwrap_or(12_000);
            let session = args
                .get("session")
                .and_then(Value::as_str)
                .map(str::to_string);
            match web::http_request(web::HttpRequestArgs {
                url,
                method,
                headers,
                body,
                follow_redirects,
                max_chars,
                session,
            })
            .await
            {
                Ok(v) => Ok(tool_text(&v.to_string())),
                Err(e) => Err(e),
            }
        }
        "browser_open" => {
            let url = args
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| err_obj(INVALID_PARAMS, "arguments.url tidak ada"))?;
            let wait_ms = opt_i64(&args, "wait_ms").map(|v| v.clamp(0, 10_000) as u64);
            let max_chars = opt_i64(&args, "max_chars").map(|v| v.clamp(500, 100_000) as usize);
            let hdrs = opt_headers(&args);
            let headers = if hdrs.is_empty() { None } else { Some(hdrs) };
            match browser::browser_open(url, wait_ms, max_chars, headers).await {
                Ok(v) => Ok(tool_text(&v.to_string())),
                Err(e) => Err(e),
            }
        }
        "browser_act" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .ok_or_else(|| err_obj(INVALID_PARAMS, "arguments.action tidak ada"))?
                .to_string();
            let target = opt_target_str(&args);
            let text = args.get("text").and_then(Value::as_str).map(str::to_string);
            let direction = args
                .get("direction")
                .and_then(Value::as_str)
                .map(str::to_string);
            let submit = opt_bool(&args, "submit").unwrap_or(false);
            let clear = opt_bool(&args, "clear").unwrap_or(true);
            let wait_ms = opt_i64(&args, "wait_ms").map(|v| v.clamp(0, 10_000) as u64);
            let start_char = opt_i64(&args, "start_char")
                .map(|v| v.max(0) as usize)
                .unwrap_or(0);
            let max_chars = opt_i64(&args, "max_chars").map(|v| v.clamp(500, 100_000) as usize);
            match browser::browser_act(browser::BrowserActArgs {
                action,
                target,
                text,
                direction,
                submit,
                clear,
                wait_ms,
                start_char,
                max_chars,
            })
            .await
            {
                Ok(v) => Ok(tool_text(&v.to_string())),
                Err(e) => Err(e),
            }
        }
        // Alias kompatibilitas bila pemanggil memakai nama v0.2.0
        "browser_click" => {
            let target = opt_target_str(&args)
                .ok_or_else(|| err_obj(INVALID_PARAMS, "arguments.target tidak ada"))?;
            let wait_ms = opt_i64(&args, "wait_ms").map(|v| v.clamp(0, 10_000) as u64);
            let max_chars = opt_i64(&args, "max_chars").map(|v| v.clamp(500, 100_000) as usize);
            match browser::browser_click(&target, wait_ms, max_chars).await {
                Ok(v) => Ok(tool_text(&v.to_string())),
                Err(e) => Err(e),
            }
        }
        "browser_type" => {
            let target = opt_target_str(&args)
                .ok_or_else(|| err_obj(INVALID_PARAMS, "arguments.target tidak ada"))?;
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| err_obj(INVALID_PARAMS, "arguments.text tidak ada"))?;
            let submit = opt_bool(&args, "submit").unwrap_or(false);
            let clear = opt_bool(&args, "clear").unwrap_or(true);
            let max_chars = opt_i64(&args, "max_chars").map(|v| v.clamp(500, 100_000) as usize);
            match browser::browser_type(&target, text, submit, clear, max_chars).await {
                Ok(v) => Ok(tool_text(&v.to_string())),
                Err(e) => Err(e),
            }
        }
        "browser_close" => match browser::browser_close().await {
            Ok(v) => Ok(tool_text(&v.to_string())),
            Err(e) => Err(e),
        },
        "browser_eval" => {
            let script = args
                .get("script")
                .and_then(Value::as_str)
                .ok_or_else(|| err_obj(INVALID_PARAMS, "arguments.script tidak ada"))?;
            let max_chars = opt_i64(&args, "max_chars").map(|v| v.clamp(500, 100_000) as usize);
            match browser::browser_eval(script, max_chars).await {
                Ok(v) => Ok(tool_text(&v.to_string())),
                Err(e) => Err(e),
            }
        }
        other => {
            return Err(err_obj(
                METHOD_NOT_FOUND,
                &format!("alat tidak dikenal: {other}"),
            ))
        }
    };

    // Kesalahan alat BUKAN error protokol: dibungkus isError supaya model bisa membaca pesannya.
    match outcome {
        Ok(content) => Ok(json!({ "content": content, "isError": false })),
        Err(e) => Ok(json!({
            "content": [{ "type": "text", "text": format!("alat '{name}' gagal: {e}") }],
            "isError": true,
        })),
    }
}

fn tool_text(text: &str) -> Vec<Value> {
    vec![json!({ "type": "text", "text": text })]
}

/// Tangani body HTTP yang boleh berupa satu pesan atau array pesan (batch).
pub async fn handle_body(body: &str) -> (u16, Option<Value>) {
    let parsed: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => {
            return (
                200,
                Some(reply(None, Err(err_obj(PARSE_ERROR, &format!("JSON rusak: {e}"))))),
            )
        }
    };

    if let Some(arr) = parsed.as_array() {
        if arr.is_empty() {
            return (
                200,
                Some(reply(None, Err(err_obj(INVALID_REQUEST, "batch JSON-RPC kosong")))),
            );
        }
        let mut out = Vec::new();
        for item in arr {
            if let Some(r) = handle_message(item.clone()).await {
                out.push(r);
            }
        }
        if out.is_empty() {
            return (202, None);
        }
        return (200, Some(Value::Array(out)));
    }

    match handle_message(parsed).await {
        Some(r) => (200, Some(r)),
        None => (202, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn initialize_dan_list_sesuai_skema_mcp() {
        let (_, init) = handle_body(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28"}}"#,
        )
        .await;
        let init = init.unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2026-07-28");
        assert_eq!(init["result"]["serverInfo"]["version"], "0.4.0");

        let (_, res) = handle_body(r#"{"jsonrpc":"2.0","id":2,"method":"resources/list"}"#).await;
        assert_eq!(res.unwrap()["result"]["resources"], json!([]));

        let (_, prompts) = handle_body(r#"{"jsonrpc":"2.0","id":3,"method":"prompts/list"}"#).await;
        assert_eq!(prompts.unwrap()["result"]["prompts"], json!([]));
    }

    #[tokio::test]
    async fn notifikasi_dan_batch_kosong() {
        let (code, body) = handle_body(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await;
        assert_eq!(code, 202);
        assert!(body.is_none());

        let (code, body) = handle_body(r#"{"jsonrpc":"2.0","method":"notifications/roots/list_changed"}"#).await;
        assert_eq!(code, 202);
        assert!(body.is_none());

        let (code, body) = handle_body("[]").await;
        assert_eq!(code, 200);
        assert_eq!(body.unwrap()["error"]["code"], INVALID_REQUEST);
    }

    #[tokio::test]
    async fn parameter_negatif_tidak_wrap_jadi_maksimum() {
        let (_, resp) = handle_body(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"web_search","arguments":{"query":"   ","limit":-5}}}"#,
        )
        .await;
        assert_eq!(resp.unwrap()["result"]["isError"], true);
        assert_eq!(opt_i64(&json!({"limit": -5}), "limit").map(|v| v.clamp(1, 20)), Some(1));
        assert_eq!(opt_i64(&json!({"limit": "12"}), "limit"), Some(12));
    }

    #[tokio::test]
    async fn tools_list_berisi_tujuh_alat_hemat_token() {
        let (_, resp) = handle_body(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await;
        let tools = resp.unwrap()["result"]["tools"].as_array().unwrap().clone();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(
            names,
            vec![
                "web_search",
                "fetch_url",
                "fetch_many",
                "http_request",
                "browser_open",
                "browser_act",
                "browser_eval",
            ]
        );
        let browser_act_schema = &tools[5]["inputSchema"]["properties"]["action"]["description"];
        let act_desc = browser_act_schema.as_str().unwrap();
        for expected in ["tabs", "new_tab", "switch_tab", "close_tab", "cookies", "storage", "screenshot", "pdf", "console", "hover", "press_key"] {
            assert!(act_desc.contains(expected), "aksi {expected} hilang di skema");
        }
        assert!(tools[4]["inputSchema"]["properties"].get("headers").is_some());
    }
}
