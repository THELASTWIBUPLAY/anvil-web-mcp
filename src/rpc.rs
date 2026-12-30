//! Lapisan JSON-RPC 2.0 + spesifikasi MCP (initialize, tools/list, tools/call).
//!
//! Ditulis tangan di atas serde_json supaya tidak ada resolver dependensi rmcp:
//! hanya axum, serde_json, dan tokio.

use serde_json::{Value, json};

use crate::web;

const SERVER_NAME: &str = "anvil-web-tools";
const SERVER_VERSION: &str = "0.1.0";
/// Versi protokol MCP yang didukung dan diiklankan server ini.
const PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];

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
        "instructions": "Dua alat web: web_search(query, limit?) mencari lewat DuckDuckGo (cadangan: Bing) dan mengembalikan judul, URL, serta cuplikan; fetch_url(url, max_chars?, include_links?) mengambil isi halaman sebagai teks biasa beserta daftar tautan untuk navigasi lanjutan.",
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

// ---------------------------------------------------------------- definisi alat

fn tools_list() -> Value {
    json!({
        "tools": [
            {
                "name": "web_search",
                "description": "Cari di web lewat DuckDuckGo (cadangan: Bing). Mengembalikan judul, URL, dan cuplikan tiap hasil. Pakai ini untuk menemukan sumber, lalu fetch_url untuk membaca isinya.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Kata kunci pencarian." },
                        "limit": { "type": "integer", "description": "Jumlah hasil maksimum (1-20, bawaan 8)." }
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "fetch_url",
                "description": "Ambil satu URL (http/https) lewat curl -sL lalu bersihkan tag HTML-nya menjadi teks biasa (atau pertahankan baris untuk teks polos/JSON/Markdown). Kembalikan judul, status HTTP, isi teks, dan tautan halaman.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "URL http/https yang mau dibaca." },
                        "max_chars": { "type": "integer", "description": "Batas panjang teks (500-200000, bawaan 16000)." },
                        "include_links": { "type": "boolean", "description": "Sertakan daftar tautan yang ditemukan di halaman HTML (bawaan true, maks 25)." }
                    },
                    "required": ["url"]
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
            let max_chars = opt_i64(&args, "max_chars").map(|v| v.clamp(500, 200_000) as usize);
            let include_links = opt_bool(&args, "include_links").unwrap_or(true);
            match web::fetch_url(url, max_chars, include_links).await {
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
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        )
        .await;
        let init = init.unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");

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
        // query kosong memicu error alat sesudah limit di-clamp (dipastikan tidak panic)
        let (_, resp) = handle_body(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"web_search","arguments":{"query":"   ","limit":-5}}}"#,
        )
        .await;
        assert_eq!(resp.unwrap()["result"]["isError"], true);
        assert_eq!(opt_i64(&json!({"limit": -5}), "limit").map(|v| v.clamp(1, 20)), Some(1));
        assert_eq!(opt_i64(&json!({"limit": "12"}), "limit"), Some(12));
    }
}
