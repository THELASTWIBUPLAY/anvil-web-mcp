//! Alat web nyata: panggil curl.exe lewat std::process::Command, lalu parse HTML-nya.
//!
//! Pencarian: DuckDuckGo adalah penyedia utama. Jaringan di sekitar ini kadang memberi
//! halaman "anomaly challenge" (`cc=botnet` / HTTP 202) untuk endpoint DuckDuckGo, jadi ada
//! penyedia cadangan (DDG html + cookie jar per permintaan, lalu Bing) dan penyedia yang
//! dipakai dilaporkan balik ke pemanggil secara transparan.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(windows)]
pub const CURL: &str = "curl.exe";
#[cfg(not(windows))]
pub const CURL: &str = "curl";

const UA_SAFARI: &str =
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Safari/605.1.15";
const UA_CHROME: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
const ACCEPT_HTML: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";

const SEARCH_TIMEOUT: &str = "25";
const FETCH_TIMEOUT: &str = "30";
const MAX_FETCH_BYTES: &str = "5242880"; // 5 MB
/// Batas bawaan teks yang dikembalikan fetch_url agar konteks model lokal tidak cepat penuh.
const MAX_TEXT_CHARS: usize = 16_000;
const MAX_LINKS: usize = 25;
const MAX_FORMS: usize = 8;
const MAX_BATCH_URLS: usize = 6;

/// Penanda unik pemisah body dan metadata curl (bekerja meski body tanpa newline akhir).
const TAIL_PREFIX: &str = "\n__MCP_CURL_META__:";
const TAIL_FLAG: &str = "\n__MCP_CURL_META__:%{http_code}\t%{content_type}\t%{url_effective}";

static COOKIE_SEQ: AtomicU64 = AtomicU64::new(1);

pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn next_temp_file(prefix: &str, ext: &str) -> TempFileGuard {
    let seq = COOKIE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    TempFileGuard(std::env::temp_dir().join(format!("{prefix}_{pid}_{seq}.{ext}")))
}

fn next_cookie_jar() -> TempFileGuard {
    next_temp_file("mcp_server_ddg", "txt")
}

// ---------------------------------------------------------------- curl

struct Raw {
    body: String,
    body_bytes_len: usize,
    looks_binary: bool,
    status: String,
    ctype: String,
    final_url: String,
}

#[cfg(windows)]
pub(crate) fn apply_no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub(crate) fn apply_no_window(_cmd: &mut Command) {}

/// Jalankan curl.exe dan tunggu sampai selesai. Dipanggil hanya dari dalam spawn_blocking.
fn curl(args: &[&str]) -> Result<Raw, String> {
    let mut cmd = Command::new(CURL);
    cmd.args(args);
    apply_no_window(&mut cmd);
    let out = cmd
        .output()
        .map_err(|e| format!("gagal menjalankan {CURL}: {e}"))?;
    parse_curl_output(&out.stdout, &out.stderr, out.status.code())
}

fn parse_curl_output(
    stdout: &[u8],
    stderr: &[u8],
    exit_code: Option<i32>,
) -> Result<Raw, String> {
    let all = String::from_utf8_lossy(stdout);
    let (body_str, tail) = match all.rsplit_once(TAIL_PREFIX) {
        Some((b, t)) => (b, Some(t)),
        None => (all.as_ref(), None),
    };

    let (status, ctype, final_url) = match tail {
        Some(t) => {
            let mut parts = t.splitn(3, '\t');
            let s = parts.next().unwrap_or("?").trim().to_string();
            let c = parts.next().unwrap_or("").trim().to_string();
            let u = parts.next().unwrap_or("").trim().to_string();
            (
                if s.is_empty() { "?".into() } else { s },
                if c.is_empty() { "?".into() } else { c },
                u,
            )
        }
        None => ("?".to_string(), "?".to_string(), String::new()),
    };

    let body_raw_len = if tail.is_some() {
        stdout
            .windows(TAIL_PREFIX.len())
            .rposition(|w| w == TAIL_PREFIX.as_bytes())
            .unwrap_or(stdout.len())
    } else {
        stdout.len()
    };
    let raw_body_bytes = &stdout[..body_raw_len];
    let looks_binary = detect_binary(raw_body_bytes, &ctype);

    if body_str.trim().is_empty() && (status == "000" || status == "?") {
        let err_msg = String::from_utf8_lossy(stderr).trim().to_string();
        let detail = if exit_code == Some(63) {
            "ukuran respons melebihi batas 5 MB".to_string()
        } else if !err_msg.is_empty() {
            err_msg
        } else if let Some(code) = exit_code {
            format!("exit code {code}")
        } else {
            "respons kosong".to_string()
        };
        return Err(format!("{CURL} gagal (status {status}): {detail}"));
    }

    Ok(Raw {
        body: body_str.to_string(),
        body_bytes_len: body_raw_len,
        looks_binary,
        status,
        ctype,
        final_url,
    })
}

fn detect_binary(bytes: &[u8], ctype: &str) -> bool {
    let ct = ctype.to_ascii_lowercase();
    if ct.starts_with("image/")
        || ct.starts_with("audio/")
        || ct.starts_with("video/")
        || ct.starts_with("font/")
        || ct.contains("application/pdf")
        || ct.contains("application/zip")
        || ct.contains("application/gzip")
    {
        return true;
    }
    let sample = &bytes[..bytes.len().min(1024)];
    if sample.is_empty() {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    let ctrl = sample
        .iter()
        .filter(|&&b| b < 0x09 || (b > 0x0d && b < 0x20))
        .count();
    ctrl * 5 > sample.len()
}

fn is_ddg_challenge(raw: &Raw) -> bool {
    if raw.status == "202" {
        return true;
    }
    let lower = raw.body.to_ascii_lowercase();
    lower.contains("cc=botnet")
        || lower.contains("anomaly-modal")
        || lower.contains("challenge-form")
}

// ---------------------------------------------------------------- tool 1: web_search

async fn curl_search_get(
    url: String,
    ua: &'static str,
    accept: &'static str,
    cookie_jar: Option<String>,
) -> Result<Raw, String> {
    let accept_hdr = format!("Accept: {accept}");
    tokio::task::spawn_blocking(move || {
        let mut args: Vec<String> = vec![
            "-sL".into(),
            "--compressed".into(),
            "--proto".into(),
            "=http,https".into(),
            "--proto-redir".into(),
            "=http,https".into(),
            "--max-redirs".into(),
            "5".into(),
            "--connect-timeout".into(),
            "10".into(),
            "--max-time".into(),
            SEARCH_TIMEOUT.into(),
            "-A".into(),
            ua.into(),
            "-H".into(),
            accept_hdr,
            "-H".into(),
            "Accept-Language: en-US,en;q=0.9,id;q=0.8".into(),
        ];
        if let Some(jar) = cookie_jar {
            args.push("-c".into());
            args.push(jar.clone());
            args.push("-b".into());
            args.push(jar);
        }
        args.push("-w".into());
        args.push(TAIL_FLAG.into());
        args.push(url);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        curl(&refs)
    })
    .await
    .map_err(|e| format!("task: {e}"))?
}

pub async fn web_search(query: &str, limit: usize) -> Result<serde_json::Value, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("parameter 'query' kosong".into());
    }
    let limit = limit.clamp(1, 20);
    let eq = form_encode(q);

    let mut attempts: Vec<String> = Vec::new();

    // 1) DuckDuckGo Lite: markup paling bersih dan cepat.
    let lite_url = format!("https://lite.duckduckgo.com/lite/?q={eq}");
    match curl_search_get(lite_url.clone(), UA_SAFARI, ACCEPT_HTML, None).await {
        Ok(raw) => {
            if is_ddg_challenge(&raw) {
                attempts.push(format!(
                    "duckduckgo-lite: status {} (bot/anomaly challenge, {} byte)",
                    raw.status, raw.body_bytes_len
                ));
            } else {
                let hits = parse_ddg_lite(&raw.body);
                if !hits.is_empty() {
                    return Ok(search_json(q, "duckduckgo-lite", &hits, limit, &[]));
                }
                attempts.push(format!(
                    "duckduckgo-lite: status {} tanpa hasil yang bisa diparse ({} byte)",
                    raw.status, raw.body_bytes_len
                ));
            }
        }
        Err(e) => attempts.push(format!("duckduckgo-lite: {e}")),
    }

    // 2) DuckDuckGo HTML dengan cookie jar unik per permintaan (aman untuk panggilan paralel).
    let jar_guard = next_cookie_jar();
    let jar_s = jar_guard.0.to_string_lossy().to_string();
    let html_url = format!("https://html.duckduckgo.com/html/?q={eq}");
    for pass in 1..=2 {
        match curl_search_get(html_url.clone(), UA_CHROME, ACCEPT_HTML, Some(jar_s.clone())).await {
            Ok(raw) => {
                if is_ddg_challenge(&raw) {
                    attempts.push(format!(
                        "duckduckgo-html pass{pass}: status {} (bot/anomaly challenge, {} byte)",
                        raw.status, raw.body_bytes_len
                    ));
                    break;
                }
                let hits = parse_ddg_html(&raw.body);
                if !hits.is_empty() {
                    return Ok(search_json(q, "duckduckgo-html", &hits, limit, &attempts));
                }
                attempts.push(format!(
                    "duckduckgo-html pass{pass}: status {} tanpa hasil ({} byte)",
                    raw.status, raw.body_bytes_len
                ));
            }
            Err(e) => attempts.push(format!("duckduckgo-html pass{pass}: {e}")),
        }
    }
    drop(jar_guard);

    // 3) Bing HTML sebagai cadangan ke-3.
    let bing_url = format!("https://www.bing.com/search?q={eq}");
    match curl_search_get(bing_url, UA_CHROME, ACCEPT_HTML, None).await {
        Ok(raw) => {
            let hits = parse_bing(&raw.body);
            if !hits.is_empty() {
                return Ok(search_json(q, "bing", &hits, limit, &attempts));
            }
            attempts.push(format!(
                "bing: status {} tanpa hasil ({} byte)",
                raw.status, raw.body_bytes_len
            ));
        }
        Err(e) => attempts.push(format!("bing: {e}")),
    }

    // 4) Bing RSS: payload ringan XML dengan link langsung tanpa redirect ck/a.
    let bing_rss_url = format!("https://www.bing.com/search?q={eq}&format=rss");
    match curl_search_get(bing_rss_url, UA_CHROME, "application/rss+xml,application/xml,text/xml,*/*;q=0.8", None).await {
        Ok(raw) => {
            let hits = parse_bing_rss(&raw.body);
            if !hits.is_empty() {
                return Ok(search_json(q, "bing-rss", &hits, limit, &attempts));
            }
            attempts.push(format!(
                "bing-rss: status {} tanpa hasil ({} byte)",
                raw.status, raw.body_bytes_len
            ));
        }
        Err(e) => attempts.push(format!("bing-rss: {e}")),
    }

    // 5) Cadangan darurat lewat Chrome/Edge headless jika semua jalur curl terblokir.
    match crate::browser::oneshot_render(&lite_url, 900).await {
        Ok(rendered) => {
            let hits = parse_ddg_lite(&rendered.html);
            if !hits.is_empty() {
                return Ok(search_json(q, "duckduckgo-browser", &hits, limit, &attempts));
            }
            attempts.push("duckduckgo-browser: halaman ter-render tanpa hasil yang bisa diparse".into());
        }
        Err(e) => attempts.push(format!("duckduckgo-browser: {e}")),
    }

    Err(format!(
        "pencarian {q:?} gagal di semua penyedia:\n{}",
        attempts
            .iter()
            .map(|a| format!("  - {a}"))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

fn search_json(
    query: &str,
    provider: &str,
    hits: &[Hit],
    limit: usize,
    attempts: &[String],
) -> serde_json::Value {
    let results: Vec<serde_json::Value> = hits
        .iter()
        .take(limit)
        .map(|h| serde_json::json!({ "title": h.title, "url": h.url, "snippet": h.snippet }))
        .collect();
    let mut obj = serde_json::json!({
        "query": query,
        "provider": provider,
        "count": results.len(),
        "results": results,
    });
    if !attempts.is_empty() {
        obj["attempts_before_success"] = serde_json::Value::Array(
            attempts
                .iter()
                .map(|a| serde_json::Value::String(a.clone()))
                .collect(),
        );
    }
    obj
}

// ---------------------------------------------------------------- tool 2: fetch_url

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RenderJsMode {
    Auto,
    Always,
    Never,
}

pub async fn fetch_url(
    url: &str,
    max_chars: Option<usize>,
    include_links: bool,
) -> Result<serde_json::Value, String> {
    fetch_url_opts(url, 0, max_chars, include_links, true, RenderJsMode::Auto).await
}

pub async fn fetch_url_opts(
    url: &str,
    start_char: usize,
    max_chars: Option<usize>,
    include_links: bool,
    as_markdown: bool,
    render_js: RenderJsMode,
) -> Result<serde_json::Value, String> {
    let target = normalize_url(url)?;
    let max_chars = max_chars.unwrap_or(MAX_TEXT_CHARS).clamp(500, 200_000);
    let target_for_curl = target.clone();

    let raw = tokio::task::spawn_blocking(move || {
        curl(&[
            "-sL",
            "--compressed",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--max-redirs",
            "8",
            "--max-filesize",
            MAX_FETCH_BYTES,
            "--connect-timeout",
            "10",
            "--max-time",
            FETCH_TIMEOUT,
            "-A",
            UA_CHROME,
            "-H",
            &format!("Accept: {ACCEPT_HTML}"),
            "-H",
            "Accept-Language: en-US,en;q=0.9,id;q=0.8",
            "-w",
            TAIL_FLAG,
            &target_for_curl,
        ])
    })
    .await
    .map_err(|e| format!("task fetch gagal: {e}"))??;

    let status: u16 = raw.status.parse().unwrap_or(0);
    if !(200..400).contains(&status) {
        return Err(format!("HTTP {status} untuk {target}"));
    }

    let effective_url = if raw.final_url.is_empty() {
        target.clone()
    } else {
        raw.final_url.clone()
    };

    if raw.looks_binary {
        return Ok(serde_json::json!({
            "url": target,
            "final_url": effective_url,
            "http_status": status,
            "content_type": raw.ctype,
            "title": "",
            "text": format!("(konten biner {} byte bertipe '{}' tidak ditampilkan sebagai teks)", raw.body_bytes_len, raw.ctype),
            "truncated": false,
        }));
    }

    let ctype_lower = raw.ctype.to_ascii_lowercase();
    let trimmed_lower = raw.body.trim_start().to_ascii_lowercase();
    let looks_xml_feed = (ctype_lower.contains("xml")
        || ctype_lower.contains("rss")
        || ctype_lower.contains("atom"))
        && !ctype_lower.contains("xhtml");
    let looks_json_body = (trimmed_lower.starts_with('{') || trimmed_lower.starts_with('['))
        && serde_json::from_str::<serde_json::Value>(&raw.body).is_ok();
    let is_plain_format = ctype_lower.contains("json")
        || ctype_lower.contains("javascript")
        || ctype_lower.contains("text/plain")
        || ctype_lower.contains("markdown")
        || ctype_lower.contains("yaml")
        || ctype_lower.contains("csv")
        || looks_xml_feed
        || looks_json_body;
    let is_html = !is_plain_format
        && (ctype_lower.contains("html")
            || ctype_lower.contains("xhtml")
            || trimmed_lower.starts_with("<!doctype html")
            || trimmed_lower.starts_with("<html")
            || trimmed_lower.starts_with('<'));

    let (mut title, mut raw_text, mut links, mut forms) = if is_html {
        let title = extract_tag_text(&raw.body, "title");
        let text = if as_markdown {
            html_to_markdown(&raw.body)
        } else {
            html_to_text(&raw.body)
        };
        let links = if include_links {
            extract_links(&raw.body, &effective_url, MAX_LINKS)
        } else {
            Vec::new()
        };
        let forms = if include_links {
            extract_forms(&raw.body, &effective_url, MAX_FORMS)
        } else {
            Vec::new()
        };
        (title, text, links, forms)
    } else {
        (
            String::new(),
            normalize_plain_lines(&raw.body),
            Vec::new(),
            Vec::new(),
        )
    };

    let mut rendered_with_browser = false;
    let mut js_required = false;
    let mut final_url = effective_url.clone();

    if is_html {
        let spa_detected = looks_like_spa_shell(&raw.body, &raw_text);
        let should_render = match render_js {
            RenderJsMode::Always => true,
            RenderJsMode::Auto => spa_detected,
            RenderJsMode::Never => false,
        };
        if should_render {
            match crate::browser::oneshot_render(&effective_url, 900).await {
                Ok(rendered) => {
                    rendered_with_browser = true;
                    if !rendered.url.is_empty() {
                        final_url = rendered.url;
                    }
                    if !rendered.title.is_empty() {
                        title = rendered.title;
                    }
                    let converted = if as_markdown {
                        html_to_markdown(&rendered.html)
                    } else {
                        html_to_text(&rendered.html)
                    };
                    raw_text = if converted.chars().count() >= rendered.inner_text.chars().count() / 2
                        && !converted.is_empty()
                    {
                        converted
                    } else {
                        rendered.inner_text
                    };
                    if include_links {
                        links = extract_links(&rendered.html, &final_url, MAX_LINKS);
                        forms = extract_forms(&rendered.html, &final_url, MAX_FORMS);
                    }
                }
                Err(_) if spa_detected => {
                    js_required = true;
                }
                Err(e) => {
                    return Err(format!("render_js gagal: {e}"));
                }
            }
        } else if spa_detected {
            js_required = true;
        }
    }

    let (text, actual_start, end_char, total_chars, truncated) =
        slice_paginated_text(&raw_text, start_char, max_chars);

    let mut out = serde_json::json!({
        "url": target,
        "final_url": final_url,
        "http_status": status,
        "content_type": raw.ctype,
        "title": title,
        "text": text,
        "start_char": actual_start,
        "end_char": end_char,
        "total_chars": total_chars,
        "truncated": truncated,
    });
    if rendered_with_browser {
        out["rendered_with"] = serde_json::json!("browser");
    }
    if js_required {
        out["js_required"] = serde_json::json!(true);
    }
    if !links.is_empty() {
        out["links"] = serde_json::Value::Array(links);
    }
    if !forms.is_empty() {
        out["forms"] = serde_json::Value::Array(forms);
    }
    Ok(out)
}

fn slice_paginated_text(
    raw_text: &str,
    start_char: usize,
    max_chars: usize,
) -> (String, usize, usize, usize, bool) {
    let total_chars = raw_text.chars().count();
    if total_chars == 0 {
        return (
            "(halaman tidak menghasilkan teks apa pun setelah tag HTML dibuang)".to_string(),
            0,
            0,
            0,
            false,
        );
    }
    if start_char >= total_chars {
        return (
            format!("(sudah mencapai akhir teks, total {total_chars} karakter)"),
            total_chars,
            total_chars,
            total_chars,
            false,
        );
    }
    let slice: String = raw_text.chars().skip(start_char).take(max_chars).collect();
    let taken = slice.chars().count();
    let end_char = start_char + taken;
    let truncated = end_char < total_chars;
    let text = if truncated {
        format!(
            "{slice}\n\n[... menampilkan karakter {start_char}..{end_char} dari {total_chars}; gunakan start_char={end_char} untuk lanjut ...]"
        )
    } else {
        slice
    };
    (text, start_char, end_char, total_chars, truncated)
}

fn looks_like_spa_shell(html: &str, extracted_text: &str) -> bool {
    if extracted_text.chars().count() >= 350 {
        return false;
    }
    let lower = html.to_ascii_lowercase();
    let has_js_msg = lower.contains("enable javascript")
        || lower.contains("javascript is required")
        || lower.contains("javascript to run this app")
        || lower.contains("turn on javascript");
    let has_spa_root = lower.contains("id=\"root\"")
        || lower.contains("id='root'")
        || lower.contains("id=\"app\"")
        || lower.contains("id='app'")
        || lower.contains("id=\"__next\"")
        || lower.contains("__next_data__")
        || lower.contains("id=\"__nuxt\"")
        || lower.contains("data-reactroot");
    let has_script = lower.contains("<script");
    has_js_msg || (has_spa_root && has_script && extracted_text.chars().count() < 200)
}

// ---------------------------------------------------------------- tool 3: fetch_many

pub async fn fetch_many(
    urls: Vec<String>,
    max_chars_per_url: Option<usize>,
    include_links: bool,
) -> Result<serde_json::Value, String> {
    if urls.is_empty() {
        return Err("parameter 'urls' kosong".into());
    }
    let per_url_max = max_chars_per_url.unwrap_or(3_500).clamp(500, 50_000);
    let limited: Vec<String> = urls.into_iter().take(MAX_BATCH_URLS).collect();

    let mut handles = Vec::with_capacity(limited.len());
    for u in limited {
        handles.push((
            u.clone(),
            tokio::spawn(async move {
                fetch_url_opts(&u, 0, Some(per_url_max), include_links, true, RenderJsMode::Never)
                    .await
            }),
        ));
    }

    let mut results = Vec::with_capacity(handles.len());
    for (url, handle) in handles {
        match handle.await {
            Ok(Ok(mut val)) => {
                val["ok"] = serde_json::json!(true);
                results.push(val);
            }
            Ok(Err(e)) => {
                results.push(serde_json::json!({
                    "url": url,
                    "ok": false,
                    "error": e,
                }));
            }
            Err(e) => {
                results.push(serde_json::json!({
                    "url": url,
                    "ok": false,
                    "error": format!("task gagal: {e}"),
                }));
            }
        }
    }

    Ok(serde_json::json!({
        "count": results.len(),
        "results": results,
    }))
}

// ---------------------------------------------------------------- tool 4: http_request

pub struct HttpRequestArgs {
    pub url: String,
    pub method: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
    pub follow_redirects: bool,
    pub max_chars: usize,
    pub session: Option<String>,
}

pub async fn http_request(args: HttpRequestArgs) -> Result<serde_json::Value, String> {
    let target = normalize_url(&args.url)?;
    let method = args.method.trim().to_ascii_uppercase();
    const ALLOWED_METHODS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
    if !ALLOWED_METHODS.contains(&method.as_str()) {
        return Err(format!(
            "metode HTTP '{method}' tidak didukung (gunakan GET/POST/PUT/PATCH/DELETE/HEAD/OPTIONS)"
        ));
    }

    for (k, v) in &args.headers {
        if k.contains(['\r', '\n', '\0']) || v.contains(['\r', '\n', '\0']) {
            return Err("header mengandung karakter kontrol tidak valid".into());
        }
    }

    let max_chars = args.max_chars.clamp(500, 200_000);
    let session_jar = args.session.as_deref().and_then(|s| {
        let safe: String = s
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(32)
            .collect();
        if safe.is_empty() {
            None
        } else {
            Some(
                std::env::temp_dir()
                    .join(format!("mcp_server_sess_{}_{safe}.txt", std::process::id())),
            )
        }
    });

    let target_clone = target.clone();
    let method_clone = method.clone();
    let headers = args.headers;
    let body = args.body;
    let follow_redirects = args.follow_redirects;

    let (raw, resp_headers) = tokio::task::spawn_blocking(move || {
        let hdr_guard = next_temp_file("mcp_server_hdr", "txt");
        let hdr_path = hdr_guard.0.to_string_lossy().to_string();

        let body_guard = if let Some(ref b) = body {
            let g = next_temp_file("mcp_server_body", "bin");
            std::fs::write(&g.0, b.as_bytes())
                .map_err(|e| format!("gagal menulis body sementara: {e}"))?;
            Some(g)
        } else {
            None
        };

        let mut cmd_args: Vec<String> = vec![
            "-s".into(),
            "--compressed".into(),
            "--proto".into(),
            "=http,https".into(),
            "--proto-redir".into(),
            "=http,https".into(),
            "--max-filesize".into(),
            MAX_FETCH_BYTES.into(),
            "--connect-timeout".into(),
            "10".into(),
            "--max-time".into(),
            FETCH_TIMEOUT.into(),
            "-A".into(),
            UA_CHROME.into(),
            "-D".into(),
            hdr_path,
            "-w".into(),
            TAIL_FLAG.into(),
        ];

        if follow_redirects {
            cmd_args.push("-L".into());
            cmd_args.push("--max-redirs".into());
            cmd_args.push("8".into());
        }

        if method_clone == "HEAD" {
            cmd_args.push("-I".into());
        } else {
            cmd_args.push("-X".into());
            cmd_args.push(method_clone.clone());
        }

        for (k, v) in &headers {
            cmd_args.push("-H".into());
            cmd_args.push(format!("{k}: {v}"));
        }

        if let Some(ref jar) = session_jar {
            let jar_s = jar.to_string_lossy().to_string();
            cmd_args.push("-b".into());
            cmd_args.push(jar_s.clone());
            cmd_args.push("-c".into());
            cmd_args.push(jar_s);
        }

        if let Some(ref bg) = body_guard {
            cmd_args.push("--data-binary".into());
            cmd_args.push(format!("@{}", bg.0.to_string_lossy()));
        }

        cmd_args.push(target_clone);

        let str_refs: Vec<&str> = cmd_args.iter().map(String::as_str).collect();
        let raw = curl(&str_refs)?;
        let hdr_raw = std::fs::read_to_string(&hdr_guard.0).unwrap_or_default();
        let parsed_headers = parse_http_headers(&hdr_raw);
        Ok::<(Raw, serde_json::Value), String>((raw, parsed_headers))
    })
    .await
    .map_err(|e| format!("task http_request gagal: {e}"))??;

    let status: u16 = raw.status.parse().unwrap_or(0);
    let effective_url = if raw.final_url.is_empty() {
        target.clone()
    } else {
        raw.final_url.clone()
    };

    if raw.looks_binary {
        return Ok(serde_json::json!({
            "method": method,
            "url": target,
            "final_url": effective_url,
            "http_status": status,
            "content_type": raw.ctype,
            "headers": resp_headers,
            "body": format!("(konten biner {} byte bertipe '{}' tidak ditampilkan sebagai teks)", raw.body_bytes_len, raw.ctype),
            "truncated": false,
        }));
    }

    let (body_out, truncated) = if method == "HEAD" {
        (String::new(), false)
    } else {
        let total_chars = raw.body.chars().count();
        let truncated = total_chars > max_chars;
        let b = if truncated {
            let cut: String = raw.body.chars().take(max_chars).collect();
            format!("{cut}\n\n[... terpotong pada {max_chars} karakter dari {total_chars} ...]")
        } else {
            raw.body
        };
        (b, truncated)
    };

    Ok(serde_json::json!({
        "method": method,
        "url": target,
        "final_url": effective_url,
        "http_status": status,
        "content_type": raw.ctype,
        "headers": resp_headers,
        "body": body_out,
        "truncated": truncated,
    }))
}

/// Parse header respons HTTP (ambil blok terakhir jika terjadi redirect).
fn parse_http_headers(raw: &str) -> serde_json::Value {
    let normalized = raw.replace("\r\n", "\n");
    let last_block = normalized
        .trim_end()
        .rsplit("\n\n")
        .find(|b| b.trim_start().to_ascii_lowercase().starts_with("http/"))
        .unwrap_or(&normalized);

    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in last_block.lines() {
        let l = line.trim();
        if l.is_empty() || l.to_ascii_lowercase().starts_with("http/") {
            continue;
        }
        if let Some((k, v)) = l.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            map.entry(key).or_default().push(val);
        }
    }

    let mut obj = serde_json::Map::new();
    for (k, vals) in map {
        if vals.len() == 1 {
            obj.insert(k, serde_json::Value::String(vals.into_iter().next().unwrap()));
        } else {
            obj.insert(
                k,
                serde_json::Value::Array(vals.into_iter().map(serde_json::Value::String).collect()),
            );
        }
    }
    serde_json::Value::Object(obj)
}

pub fn normalize_url(url: &str) -> Result<String, String> {
    let u = url.trim();
    if u.is_empty() {
        return Err("parameter 'url' kosong".into());
    }
    let lower = u.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Ok(u.to_string());
    }
    if lower.contains("://") {
        let scheme = lower.split("://").next().unwrap_or("");
        return Err(format!(
            "skema '{scheme}://' tidak didukung; hanya http dan https"
        ));
    }
    Ok(format!("https://{u}"))
}

// ---------------------------------------------------------------- util UTF-8 & HTML

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Pastikan tag yang cocok di `lower[i..]` benar-benar tag `<name` (diikuti spasi, '>', atau '/'),
/// bukan awalan tag lain (mis. `<p` tidak boleh cocok dengan `<pre>`).
fn is_tag_match(lower: &str, i: usize, name: &str) -> bool {
    let bytes = lower.as_bytes();
    let end = i + 1 + name.len();
    if !lower[i..].starts_with('<') || end > bytes.len() {
        return false;
    }
    if &lower[i + 1..end] != name {
        return false;
    }
    end == bytes.len()
        || bytes[end].is_ascii_whitespace()
        || bytes[end] == b'>'
        || bytes[end] == b'/'
}

struct Tag {
    name: String,
    close: bool,
    /// indeks tepat setelah karakter '>' penutup tag
    end: usize,
}

const SKIP_TAGS: [&str; 5] = ["script", "style", "noscript", "svg", "template"];
const BLOCK_TAGS: [&str; 30] = [
    "p",
    "div",
    "br",
    "hr",
    "li",
    "ul",
    "ol",
    "tr",
    "td",
    "th",
    "table",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "section",
    "article",
    "header",
    "footer",
    "nav",
    "main",
    "aside",
    "blockquote",
    "pre",
    "dt",
    "dd",
    "figcaption",
    "figure",
];

/// Parse satu tag yang mulai di `html[i] == '<'`. None kalau tag tidak utuh.
fn parse_tag(html: &str, i: usize) -> Option<Tag> {
    let b = html.as_bytes();
    let mut j = i + 1;
    if j >= b.len() {
        return None;
    }
    // komentar / doctype / CDATA
    if b[j] == b'!' {
        if html[j..].starts_with("!--") {
            let rest = &html[j + 3..];
            let off = rest.find("-->")? + j + 3;
            return Some(Tag {
                name: String::new(),
                close: false,
                end: (off + 3).min(html.len()),
            });
        }
        let off = html[j..].find('>')? + j;
        return Some(Tag {
            name: String::new(),
            close: false,
            end: off + 1,
        });
    }
    let mut close = false;
    if b[j] == b'/' {
        close = true;
        j += 1;
    }
    let name_start = j;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'-') {
        j += 1;
    }
    if j == name_start {
        return None; // bukan tag yang wajar, mis. "< 5"
    }
    let name = html[name_start..j].to_string();
    // lewati atribut, hormati tanda kutip (bisa berisi '>')
    let mut quote: Option<u8> = None;
    while j < b.len() {
        let c = b[j];
        match quote {
            Some(q) if c == q => quote = None,
            None if c == b'"' || c == b'\'' => quote = Some(c),
            None if c == b'>' => {
                return Some(Tag {
                    name,
                    close,
                    end: j + 1,
                })
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn decode_entity_at(html: &str, i: usize) -> (String, usize) {
    let rest = &html[i + 1..];
    let scan = rest.char_indices().take_while(|(k, _)| *k < 12);
    let mut semi = None;
    for (k, c) in scan {
        if c == ';' {
            semi = Some(k);
            break;
        }
        if c == '&' {
            break;
        }
    }
    let Some(k) = semi else {
        return ("&".to_string(), i + 1);
    };
    let ent = &rest[..k];
    let decoded = if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
        u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
    } else if let Some(dec) = ent.strip_prefix('#') {
        dec.parse::<u32>().ok().and_then(char::from_u32)
    } else {
        match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some('\u{a0}'),
            "ldquo" => Some('\u{201c}'),
            "rdquo" => Some('\u{201d}'),
            "lsquo" => Some('\u{2018}'),
            "rsquo" => Some('\u{2019}'),
            "mdash" => Some('\u{2014}'),
            "ndash" => Some('\u{2013}'),
            "hellip" => Some('\u{2026}'),
            "copy" => Some('\u{a9}'),
            "reg" => Some('\u{ae}'),
            "trade" => Some('\u{2122}'),
            "deg" => Some('\u{b0}'),
            "middot" => Some('\u{b7}'),
            "bull" => Some('\u{2022}'),
            "laquo" => Some('\u{ab}'),
            "raquo" => Some('\u{bb}'),
            "times" => Some('\u{d7}'),
            _ => None,
        }
    };
    match decoded {
        Some(c) => (c.to_string(), i + k + 2),
        None => ("&".to_string(), i + 1),
    }
}

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'&' {
            let (t, next) = decode_entity_at(s, i);
            out.push_str(&t);
            i = next;
        } else {
            let c = s[i..].chars().next().unwrap_or('\u{fffd}');
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

/// Cari indeks akhir tag penutup `</name...>` untuk tag RAWTEXT seperti `<script>` / `<style>`.
fn find_rawtext_close(html: &str, from: usize, name: &str) -> Option<usize> {
    let lower = html.to_ascii_lowercase();
    let needle = format!("</{name}");
    let mut pos = from;
    while let Some(rel) = lower[pos..].find(&needle) {
        let idx = pos + rel;
        let after = idx + needle.len();
        let bytes = lower.as_bytes();
        if after < bytes.len() && (bytes[after] == b'>' || bytes[after].is_ascii_whitespace()) {
            if let Some(gt) = lower[after..].find('>') {
                return Some(after + gt + 1);
            }
        }
        pos = after;
    }
    None
}

/// Buang semua tag HTML jadi teks biasa: tag blok jadi baris baru, script/style dibuang,
/// entity didekode, spasi dirapikan per baris.
pub fn html_to_text(html: &str) -> String {
    let b = html.as_bytes();
    let mut out = String::with_capacity(html.len() / 3);
    let mut skip: Option<String> = None;
    let mut depth = 0usize;
    let mut i = 0usize;

    while i < b.len() {
        if b[i] == b'<' {
            if let Some(tag) = parse_tag(html, i) {
                let name = tag.name.to_ascii_lowercase();
                match skip.as_deref() {
                    None => {
                        if !tag.close && (name == "script" || name == "style") {
                            if let Some(close_end) = find_rawtext_close(html, tag.end, &name) {
                                i = close_end;
                                continue;
                            }
                            // tidak ada penutup sama sekali: hentikan agar sisa halaman tidak bocor
                            break;
                        } else if !tag.close && SKIP_TAGS.contains(&name.as_str()) {
                            skip = Some(name);
                            depth = 1;
                        } else if BLOCK_TAGS.contains(&name.as_str()) {
                            out.push('\n');
                        }
                    }
                    Some(cur) => {
                        if name == cur {
                            if tag.close {
                                depth = depth.saturating_sub(1);
                                if depth == 0 {
                                    skip = None;
                                }
                            } else {
                                depth += 1;
                            }
                        }
                    }
                }
                i = tag.end;
                continue;
            }
            // Bukan tag valid (mis. "2 < 3"): pertahankan '<' jika tidak sedang di-skip.
            if skip.is_none() {
                out.push('<');
            }
            i += 1;
            continue;
        }
        if b[i] == b'&' {
            if skip.is_none() {
                let (t, next) = decode_entity_at(html, i);
                out.push_str(&t);
                i = next;
                continue;
            }
            i += 1;
            continue;
        }
        if skip.is_none() {
            let c = html[i..].chars().next().unwrap_or('\u{fffd}');
            out.push(c);
            i += c.len_utf8();
        } else {
            let c = html[i..].chars().next().unwrap_or('\u{fffd}');
            i += c.len_utf8();
        }
    }

    normalize_plain_lines(&out)
}

/// Konversi HTML ke Markdown ringkas: pertahankan heading (#), list (-), blok kode (<pre>/<code>),
/// kutipan (>), dan baris tabel (|), sambil membuang script/style.
pub fn html_to_markdown(html: &str) -> String {
    let b = html.as_bytes();
    let mut out = String::with_capacity(html.len() / 3);
    let mut skip: Option<String> = None;
    let mut depth = 0usize;
    let mut in_pre = false;
    let mut in_row = false;
    let mut i = 0usize;

    while i < b.len() {
        if b[i] == b'<' {
            if let Some(tag) = parse_tag(html, i) {
                let name = tag.name.to_ascii_lowercase();
                match skip.as_deref() {
                    None => {
                        if !tag.close && (name == "script" || name == "style") {
                            if let Some(close_end) = find_rawtext_close(html, tag.end, &name) {
                                i = close_end;
                                continue;
                            }
                            break;
                        } else if !tag.close && SKIP_TAGS.contains(&name.as_str()) {
                            skip = Some(name);
                            depth = 1;
                        } else if name == "pre" {
                            if !tag.close && !in_pre {
                                in_pre = true;
                                out.push_str("\n```\n");
                            } else if tag.close && in_pre {
                                in_pre = false;
                                if !out.ends_with('\n') {
                                    out.push('\n');
                                }
                                out.push_str("```\n");
                            }
                        } else if name == "code" && !in_pre {
                            out.push('`');
                        } else if matches!(name.as_str(), "h1" | "h2" | "h3" | "h4" | "h5" | "h6") {
                            if !tag.close {
                                let level = name[1..].parse::<usize>().unwrap_or(1);
                                out.push_str("\n\n");
                                for _ in 0..level {
                                    out.push('#');
                                }
                                out.push(' ');
                            } else {
                                out.push_str("\n\n");
                            }
                        } else if name == "li" {
                            if !tag.close {
                                out.push_str("\n- ");
                            } else {
                                out.push('\n');
                            }
                        } else if name == "blockquote" {
                            if !tag.close {
                                out.push_str("\n> ");
                            } else {
                                out.push('\n');
                            }
                        } else if name == "hr" {
                            out.push_str("\n---\n");
                        } else if name == "tr" {
                            if !tag.close {
                                in_row = true;
                                out.push('\n');
                            } else {
                                if in_row {
                                    out.push('|');
                                }
                                in_row = false;
                                out.push('\n');
                            }
                        } else if name == "td" || name == "th" {
                            if !tag.close {
                                out.push_str("| ");
                            } else {
                                out.push(' ');
                            }
                        } else if !in_pre && BLOCK_TAGS.contains(&name.as_str()) {
                            out.push('\n');
                        }
                    }
                    Some(cur) => {
                        if name == cur {
                            if tag.close {
                                depth = depth.saturating_sub(1);
                                if depth == 0 {
                                    skip = None;
                                }
                            } else {
                                depth += 1;
                            }
                        }
                    }
                }
                i = tag.end;
                continue;
            }
            if skip.is_none() {
                out.push('<');
            }
            i += 1;
            continue;
        }
        if b[i] == b'&' {
            if skip.is_none() {
                let (t, next) = decode_entity_at(html, i);
                out.push_str(&t);
                i = next;
                continue;
            }
            i += 1;
            continue;
        }
        let c = html[i..].chars().next().unwrap_or('\u{fffd}');
        if skip.is_none() {
            if in_pre {
                if c != '\r' {
                    out.push(c);
                }
            } else if c == '\n' || c == '\r' || c == '\t' {
                out.push(' ');
            } else {
                out.push(c);
            }
        }
        i += c.len_utf8();
    }

    normalize_markdown_lines(&out)
}

fn normalize_markdown_lines(s: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut prev_empty = true;

    for raw_line in s.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed == "```" {
            if !in_fence {
                in_fence = true;
                prev_empty = false;
                lines.push("```".to_string());
            } else {
                in_fence = false;
                prev_empty = false;
                lines.push("```".to_string());
            }
            continue;
        }

        if in_fence {
            lines.push(raw_line.trim_end().to_string());
            prev_empty = false;
            continue;
        }

        let cleaned: String = trimmed
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if cleaned.is_empty() {
            if !prev_empty {
                lines.push(String::new());
                prev_empty = true;
            }
        } else {
            lines.push(cleaned);
            prev_empty = false;
        }
    }

    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn normalize_plain_lines(s: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in s.split('\n') {
        let cleaned: String = line
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !cleaned.is_empty() {
            lines.push(cleaned);
        }
    }
    lines.join("\n")
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Ambil isi di dalam elemen pertama `<name ...>...</name>` dengan menghitung kedalaman tag.
fn extract_tag_inner<'a>(html: &'a str, name: &str) -> Option<&'a str> {
    let lower = html.to_ascii_lowercase();
    let name_lower = name.to_ascii_lowercase();
    let needle = format!("<{name_lower}");
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(&needle) {
        let i = from + rel;
        if !is_tag_match(&lower, i, &name_lower) {
            from = i + 1;
            continue;
        }
        let Some(open_tag) = parse_tag(html, i) else {
            from = i + 1;
            continue;
        };
        if open_tag.close {
            from = open_tag.end;
            continue;
        }
        let close_end = find_matching_close(html, &lower, open_tag.end, &name_lower);
        return match close_end {
            Some(inner_end) => Some(&html[open_tag.end..inner_end]),
            None => None,
        };
    }
    None
}

fn find_matching_close(html: &str, lower: &str, start: usize, name_lower: &str) -> Option<usize> {
    let mut depth = 1usize;
    let mut pos = start;
    while let Some(rel) = lower[pos..].find('<') {
        let i = pos + rel;
        if is_tag_match(lower, i, name_lower) {
            if let Some(t) = parse_tag(html, i) {
                depth += 1;
                pos = t.end;
                continue;
            }
        } else if lower[i..].starts_with("</") {
            let close_prefix = format!("</{name_lower}");
            if lower[i..].starts_with(&close_prefix) {
                let after = i + close_prefix.len();
                let bytes = lower.as_bytes();
                if after == bytes.len()
                    || bytes[after].is_ascii_whitespace()
                    || bytes[after] == b'>'
                {
                    if let Some(t) = parse_tag(html, i) {
                        depth -= 1;
                        if depth == 0 {
                            return Some(i);
                        }
                        pos = t.end;
                        continue;
                    }
                }
            }
        }
        pos = i + 1;
    }
    None
}

/// Teks di dalam tag pertama bernama `name` (mis. <title>).
fn extract_tag_text(html: &str, name: &str) -> String {
    extract_tag_inner(html, name)
        .map(|inner| collapse_ws(&html_to_text(inner)))
        .unwrap_or_default()
}

/// Teks di dalam elemen dalam `block` yang tag pembukanya mengandung `marker`.
fn text_with_marker_in(block: &str, marker: &str, max: usize) -> Option<String> {
    let lower = block.to_ascii_lowercase();
    let marker_lower = marker.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(&marker_lower) {
        let hit = from + rel;
        let Some(start) = lower[..hit].rfind('<') else {
            from = hit + marker_lower.len();
            continue;
        };
        let Some(tag) = parse_tag(block, start) else {
            from = hit + marker_lower.len();
            continue;
        };
        if tag.close || hit >= tag.end {
            from = hit + marker_lower.len();
            continue;
        }
        let name_lower = tag.name.to_ascii_lowercase();
        let inner_end = find_matching_close(block, &lower, tag.end, &name_lower)?;
        let inner = &block[tag.end..inner_end];
        return Some(truncate_with_ellipsis(&collapse_ws(&html_to_text(inner)), max));
    }
    None
}

fn truncate_with_ellipsis(text: &str, max: usize) -> String {
    if text.chars().count() > max {
        let cut: String = text.chars().take(max).collect();
        format!("{cut}…")
    } else {
        text.to_string()
    }
}

/// Ambil nilai atribut `name` dari potongan tag pembuka `<tag ...>` dengan parsing token-by-token
/// agar nilai atribut bertanda kutip tidak pernah salah cocok.
fn attr(tag: &str, name: &str) -> Option<String> {
    let b = tag.as_bytes();
    let mut i = 0usize;
    if b.first() == Some(&b'<') {
        i += 1;
        if i < b.len() && b[i] == b'/' {
            i += 1;
        }
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'-') {
            i += 1;
        }
    }
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() || b[i] == b'>' || b[i] == b'/' {
            break;
        }
        let key_start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'>' {
            i += 1;
        }
        let key = &tag[key_start..i];
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= b.len() {
                break;
            }
            let val = if b[i] == b'"' || b[i] == b'\'' {
                let q = b[i];
                i += 1;
                let v_start = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                let v = &tag[v_start..i];
                if i < b.len() {
                    i += 1;
                }
                v
            } else {
                let v_start = i;
                while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                    i += 1;
                }
                &tag[v_start..i]
            };
            if key.eq_ignore_ascii_case(name) {
                return Some(decode_entities(val));
            }
        }
    }
    None
}

// ---------------------------------------------------------------- ekstraksi tautan & resolusi URL

/// Ekstrak tautan unik dan resolve ke URL absolut; prioritaskan tautan dari konten utama
/// sebelum tautan di dalam <nav>/<header>/<footer>.
fn extract_links(html: &str, base_url: &str, max_links: usize) -> Vec<serde_json::Value> {
    let lower = html.to_ascii_lowercase();
    let mut main_links = Vec::new();
    let mut chrome_links = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut chrome_depth: usize = 0;
    let mut pos = 0usize;

    while main_links.len() < max_links {
        let Some(rel) = lower[pos..].find('<') else {
            break;
        };
        let i = pos + rel;
        if is_tag_match(&lower, i, "script") || is_tag_match(&lower, i, "style") {
            let tag_name = if is_tag_match(&lower, i, "script") {
                "script"
            } else {
                "style"
            };
            if let Some(tag) = parse_tag(html, i) {
                pos = find_rawtext_close(html, tag.end, tag_name).unwrap_or(html.len());
                continue;
            }
        }
        if is_tag_match(&lower, i, "nav")
            || is_tag_match(&lower, i, "header")
            || is_tag_match(&lower, i, "footer")
        {
            if let Some(tag) = parse_tag(html, i) {
                if !tag.close {
                    chrome_depth += 1;
                }
                pos = tag.end;
                continue;
            }
        }
        if lower[i..].starts_with("</nav")
            || lower[i..].starts_with("</header")
            || lower[i..].starts_with("</footer")
        {
            if let Some(tag) = parse_tag(html, i) {
                chrome_depth = chrome_depth.saturating_sub(1);
                pos = tag.end;
                continue;
            }
        }
        if !is_tag_match(&lower, i, "a") {
            pos = i + 1;
            continue;
        }
        let Some(tag) = parse_tag(html, i) else {
            pos = i + 1;
            continue;
        };
        if tag.close {
            pos = tag.end;
            continue;
        }
        let close_rel = match lower[tag.end..].find("</a>") {
            Some(c) => c,
            None => {
                pos = tag.end;
                continue;
            }
        };
        let inner = &html[tag.end..tag.end + close_rel];
        pos = tag.end + close_rel + 4;

        let Some(href) = attr(&html[i..tag.end], "href") else {
            continue;
        };
        let Some(resolved) = resolve_url(base_url, &href) else {
            continue;
        };
        if seen.iter().any(|u| u == &resolved) {
            continue;
        }
        let label = collapse_ws(&html_to_text(inner));
        if label.is_empty() {
            continue;
        }
        seen.push(resolved.clone());
        let obj = serde_json::json!({
            "text": truncate_with_ellipsis(&label, 120),
            "url": resolved,
        });
        if chrome_depth == 0 {
            main_links.push(obj);
        } else if chrome_links.len() < max_links {
            chrome_links.push(obj);
        }
    }

    for link in chrome_links {
        if main_links.len() >= max_links {
            break;
        }
        main_links.push(link);
    }
    main_links
}

fn extract_forms(html: &str, base_url: &str, max_forms: usize) -> Vec<serde_json::Value> {
    let lower = html.to_ascii_lowercase();
    let mut forms = Vec::new();
    let mut pos = 0usize;

    while forms.len() < max_forms {
        let Some(rel) = lower[pos..].find("<form") else {
            break;
        };
        let i = pos + rel;
        if !is_tag_match(&lower, i, "form") {
            pos = i + 5;
            continue;
        }
        let Some(open_tag) = parse_tag(html, i) else {
            pos = i + 5;
            continue;
        };
        if open_tag.close {
            pos = open_tag.end;
            continue;
        }
        let form_end = lower[open_tag.end..]
            .find("</form>")
            .map(|r| open_tag.end + r)
            .unwrap_or_else(|| floor_char_boundary(html, open_tag.end + 8000));
        let tag_slice = &html[i..open_tag.end];
        let action_raw = attr(tag_slice, "action").unwrap_or_default();
        let action = if action_raw.trim().is_empty() {
            base_url.to_string()
        } else {
            resolve_url(base_url, &action_raw).unwrap_or(action_raw)
        };
        let method = attr(tag_slice, "method")
            .map(|m| m.trim().to_ascii_uppercase())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "GET".to_string());

        let inner = &html[open_tag.end..form_end];
        let inner_lower = &lower[open_tag.end..form_end];
        let mut fields = Vec::new();
        let mut fpos = 0usize;
        while fields.len() < 20 {
            let Some(frel) = inner_lower[fpos..].find('<') else {
                break;
            };
            let fi = fpos + frel;
            let is_field = is_tag_match(inner_lower, fi, "input")
                || is_tag_match(inner_lower, fi, "textarea")
                || is_tag_match(inner_lower, fi, "select");
            if !is_field {
                fpos = fi + 1;
                continue;
            }
            let Some(ftag) = parse_tag(inner, fi) else {
                fpos = fi + 1;
                continue;
            };
            fpos = ftag.end;
            if ftag.close {
                continue;
            }
            let fslice = &inner[fi..ftag.end];
            let fname = attr(fslice, "name")
                .or_else(|| attr(fslice, "id"))
                .unwrap_or_default();
            if fname.is_empty() {
                continue;
            }
            let ftype = attr(fslice, "type")
                .unwrap_or_else(|| ftag.name.to_ascii_lowercase());
            let mut fobj = serde_json::json!({
                "name": fname,
                "type": ftype,
            });
            if let Some(ph) = attr(fslice, "placeholder") {
                if !ph.is_empty() {
                    fobj["placeholder"] = serde_json::Value::String(ph);
                }
            }
            fields.push(fobj);
        }

        forms.push(serde_json::json!({
            "method": method,
            "action": action,
            "fields": fields,
        }));
        pos = form_end;
    }

    forms
}

fn resolve_url(base: &str, href: &str) -> Option<String> {
    let h = href.trim();
    if h.is_empty() || h.starts_with('#') {
        return None;
    }
    let h_lower = h.to_ascii_lowercase();
    if h_lower.starts_with("http://") || h_lower.starts_with("https://") {
        return Some(h.to_string());
    }
    if h_lower.starts_with("javascript:")
        || h_lower.starts_with("mailto:")
        || h_lower.starts_with("tel:")
        || h_lower.starts_with("data:")
        || h_lower.starts_with("blob:")
    {
        return None;
    }

    let scheme_end = base.find("://")?;
    let scheme = &base[..scheme_end];
    let after_scheme = &base[scheme_end + 3..];
    let (authority, base_path_full) = match after_scheme.find('/') {
        Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
        None => (after_scheme, "/"),
    };
    let origin = format!("{scheme}://{authority}");

    if h.starts_with("//") {
        return Some(format!("{scheme}:{h}"));
    }
    if h.starts_with('/') {
        let (rel_path, suffix) = split_path_suffix(h);
        let normalized = normalize_path_segments(&[], rel_path);
        return Some(format!("{origin}/{normalized}{suffix}"));
    }
    if h.starts_with('?') {
        let base_no_q = base.split(['?', '#']).next().unwrap_or(base);
        return Some(format!("{base_no_q}{h}"));
    }

    // Relatif terhadap direktori path saat ini
    let path_only = base_path_full.split(['?', '#']).next().unwrap_or("/");
    let dir = match path_only.rfind('/') {
        Some(idx) => &path_only[..=idx],
        None => "/",
    };
    let (rel_path, suffix) = split_path_suffix(h);
    let base_segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    let normalized = normalize_path_segments(&base_segs, rel_path);
    Some(format!("{origin}/{normalized}{suffix}"))
}

fn split_path_suffix(s: &str) -> (&str, &str) {
    match s.find(['?', '#']) {
        Some(idx) => (&s[..idx], &s[idx..]),
        None => (s, ""),
    }
}

fn normalize_path_segments(base_segs: &[&str], rel_path: &str) -> String {
    let mut segs: Vec<&str> = base_segs.to_vec();
    for seg in rel_path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segs.pop();
            }
            s => segs.push(s),
        }
    }
    let joined = segs.join("/");
    // Pertahankan trailing slash bila path relatif aslinya diakhiri '/'
    if rel_path.ends_with('/') && !joined.is_empty() {
        format!("{joined}/")
    } else {
        joined
    }
}

// ---------------------------------------------------------------- parser mesin pencari

fn is_ad_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("duckduckgo.com/y.js")
        || lower.contains("duckduckgo.com/duckduckgo-help-pages/")
        || lower.contains("ads-by-microsoft-on-duckduckgo")
        || lower.contains("bing.com/aclick")
        || lower.contains("googleadservices.com")
}

/// Ambil href + teks dari tag <a> yang memuat posisi `marker_idx` di dalam atribut pembukanya.
fn anchor_containing_marker(html: &str, lower: &str, marker_idx: usize) -> Option<(String, String)> {
    let tag_start = lower[..marker_idx].rfind("<a")?;
    if !is_tag_match(lower, tag_start, "a") {
        return None;
    }
    let tag = parse_tag(html, tag_start)?;
    if tag.close || marker_idx >= tag.end {
        return None;
    }
    let href = attr(&html[tag_start..tag.end], "href")?;
    let close_rel = lower[tag.end..].find("</a>")?;
    let inner = &html[tag.end..tag.end + close_rel];
    if href.is_empty() {
        return None;
    }
    Some((href, collapse_ws(&html_to_text(inner))))
}

// ---- parser DuckDuckGo Lite: <a class='result-link'> lalu <td class='result-snippet'>

fn parse_ddg_lite(html: &str) -> Vec<Hit> {
    let lower = html.to_ascii_lowercase();
    let mut hits: Vec<Hit> = Vec::new();
    let mut positions: Vec<usize> = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("result-link") {
        let idx = from + rel;
        positions.push(idx);
        from = idx + 11;
    }

    for (pos_i, &idx) in positions.iter().enumerate() {
        let Some((href, title)) = anchor_containing_marker(html, &lower, idx) else {
            continue;
        };
        let url = clean_ddg_url(&href);
        if !url.starts_with("http") || is_ad_url(&url) {
            continue;
        }
        let block_end = positions
            .get(pos_i + 1)
            .copied()
            .unwrap_or_else(|| floor_char_boundary(html, idx + 4000));
        let block = &html[idx..block_end.max(idx)];
        let snippet = text_with_marker_in(block, "result-snippet", 400).unwrap_or_default();
        if hits.iter().any(|h: &Hit| h.url == url) {
            continue;
        }
        hits.push(Hit {
            title: if title.is_empty() { url.clone() } else { title },
            url,
            snippet,
        });
    }
    hits
}

// ---- parser DuckDuckGo HTML: <a class="result__a" href="//duckduckgo.com/l/?uddg=...">

fn parse_ddg_html(html: &str) -> Vec<Hit> {
    let lower = html.to_ascii_lowercase();
    let mut hits: Vec<Hit> = Vec::new();
    let mut positions: Vec<usize> = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("result__a") {
        let idx = from + rel;
        positions.push(idx);
        from = idx + 9;
    }

    for (pos_i, &idx) in positions.iter().enumerate() {
        // Lewati hasil iklan bertanda result--ad di container terdekat sebelumnya.
        let lookback = floor_char_boundary(html, idx.saturating_sub(300));
        if lower[lookback..idx].contains("result--ad") {
            continue;
        }
        let Some((href, title)) = anchor_containing_marker(html, &lower, idx) else {
            continue;
        };
        let url = clean_ddg_url(&href);
        if !url.starts_with("http") || is_ad_url(&url) {
            continue;
        }
        let block_end = positions
            .get(pos_i + 1)
            .copied()
            .unwrap_or_else(|| floor_char_boundary(html, idx + 4000));
        let block = &html[idx..block_end.max(idx)];
        let snippet = text_with_marker_in(block, "result__snippet", 400).unwrap_or_default();
        if hits.iter().any(|h: &Hit| h.url == url) {
            continue;
        }
        hits.push(Hit {
            title: if title.is_empty() { url.clone() } else { title },
            url,
            snippet,
        });
    }
    hits
}

/// href DDG bisa berupa "//duckduckgo.com/l/?uddg=<pct>&rut=..." atau URL langsung.
fn clean_ddg_url(href: &str) -> String {
    let h = href.trim();
    if let Some(q) = h.find("uddg=") {
        let rest = &h[q + 5..];
        let end = rest.find('&').unwrap_or(rest.len());
        return percent_decode(&rest[..end]);
    }
    if h.starts_with("//") {
        return format!("https:{h}");
    }
    h.to_string()
}

// ---- parser Bing: <li class="b_algo"> ... <h2><a href="https://www.bing.com/ck/a?...u=a1<base64url>">

fn parse_bing(html: &str) -> Vec<Hit> {
    let lower = html.to_ascii_lowercase();
    let mut li_starts: Vec<usize> = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("b_algo") {
        let hit = from + rel;
        from = hit + 6;
        let Some(tag_start) = lower[..hit].rfind('<') else {
            continue;
        };
        if !is_tag_match(&lower, tag_start, "li") {
            continue;
        }
        let Some(tag) = parse_tag(html, tag_start) else {
            continue;
        };
        if !tag.close && hit < tag.end {
            if let Some(cls) = attr(&html[tag_start..tag.end], "class") {
                if cls.split_whitespace().any(|c| c.eq_ignore_ascii_case("b_algo")) {
                    li_starts.push(tag_start);
                }
            }
        }
    }

    let mut hits: Vec<Hit> = Vec::new();
    for (idx_pos, &li_start) in li_starts.iter().enumerate() {
        let max_end = floor_char_boundary(html, li_start + 16_000);
        let block_end = li_starts
            .get(idx_pos + 1)
            .copied()
            .unwrap_or(max_end)
            .min(max_end);
        if block_end <= li_start {
            continue;
        }
        let block = &html[li_start..block_end];

        // Prioritaskan <h2><a> agar judul asli tidak tertukar dengan breadcrumb <a class="tilk">.
        let heading_anchor = extract_tag_inner(block, "h2")
            .and_then(|h2_inner| first_anchor_in(h2_inner, false));
        let Some((href, title)) =
            heading_anchor.or_else(|| first_anchor_in(block, true))
        else {
            continue;
        };

        let url = clean_bing_url(&href);
        if !url.starts_with("http") || is_ad_url(&url) {
            continue;
        }
        let snippet = text_with_marker_in(block, "b_lineclamp", 400)
            .or_else(|| text_with_marker_in(block, "b_caption", 400))
            .or_else(|| {
                extract_tag_inner(block, "p")
                    .map(|p| truncate_with_ellipsis(&collapse_ws(&html_to_text(p)), 400))
            })
            .unwrap_or_default();
        if hits.iter().any(|h: &Hit| h.url == url) {
            continue;
        }
        hits.push(Hit {
            title: if title.is_empty() { url.clone() } else { title },
            url,
            snippet,
        });
    }
    hits
}

fn first_anchor_in(fragment: &str, skip_tilk: bool) -> Option<(String, String)> {
    let lower = fragment.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("<a") {
        let i = from + rel;
        if !is_tag_match(&lower, i, "a") {
            from = i + 2;
            continue;
        }
        let Some(tag) = parse_tag(fragment, i) else {
            from = i + 2;
            continue;
        };
        if tag.close {
            from = tag.end;
            continue;
        }
        let tag_slice = &fragment[i..tag.end];
        if skip_tilk {
            if let Some(cls) = attr(tag_slice, "class") {
                if cls.split_whitespace().any(|c| c.eq_ignore_ascii_case("tilk")) {
                    from = tag.end;
                    continue;
                }
            }
        }
        let Some(href) = attr(tag_slice, "href") else {
            from = tag.end;
            continue;
        };
        let Some(close_rel) = lower[tag.end..].find("</a>") else {
            from = tag.end;
            continue;
        };
        let inner = &fragment[tag.end..tag.end + close_rel];
        return Some((href, collapse_ws(&html_to_text(inner))));
    }
    None
}

/// Bing membungkus URL asli: /ck/a?...&u=a1<base64url>&...
fn clean_bing_url(href: &str) -> String {
    let h = href.trim();
    if let Some(q) = h.find("u=a1") {
        let rest = &h[q + 4..];
        let end = rest.find('&').unwrap_or(rest.len());
        let enc = &rest[..end];
        if let Some(dec) = base64_decode(enc) {
            let dec = dec.trim().to_string();
            if dec.starts_with("http") {
                return dec;
            }
        }
    }
    if h.starts_with("//") {
        return format!("https:{h}");
    }
    h.to_string()
}

// ---- parser Bing RSS: <item><title>...</title><link>https://...</link><description>...</description></item>

fn xml_field_text(block: &str, tag: &str) -> String {
    let Some(raw) = extract_tag_inner(block, tag) else {
        return String::new();
    };
    let trimmed = raw.trim();
    let unwrapped = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(trimmed);
    collapse_ws(&html_to_text(&decode_entities(unwrapped)))
}

fn parse_bing_rss(xml: &str) -> Vec<Hit> {
    let lower = xml.to_ascii_lowercase();
    let mut hits = Vec::new();
    let mut seen_urls: Vec<String> = Vec::new();
    let mut pos = 0usize;

    while let Some(rel) = lower[pos..].find("<item>") {
        let start = pos + rel + "<item>".len();
        let Some(end_rel) = lower[start..].find("</item>") else {
            break;
        };
        let block = &xml[start..start + end_rel];
        pos = start + end_rel + "</item>".len();

        let url = xml_field_text(block, "link");
        if !url.starts_with("http") || is_ad_url(&url) || seen_urls.iter().any(|u| u == &url) {
            continue;
        }
        let title = xml_field_text(block, "title");
        if title.is_empty() {
            continue;
        }
        let snippet = truncate_with_ellipsis(&xml_field_text(block, "description"), 320);
        seen_urls.push(url.clone());
        hits.push(Hit {
            title,
            url,
            snippet,
        });
    }
    hits
}

/// Dekode Base64 standar (+/) maupun Base64URL (-_), dengan atau tanpa padding '='.
fn base64_decode(s: &str) -> Option<String> {
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    let mut out = Vec::new();
    for c in s.bytes() {
        let v: u32 = match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a' + 26) as u32,
            b'0'..=b'9' => (c - b'0' + 52) as u32,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    String::from_utf8(out).ok()
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        if b[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Encoding bentuk form untuk nilai kueri.
pub fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => out.push(c),
            ' ' => out.push('+'),
            _ => {
                for byte in c.to_string().as_bytes() {
                    out.push_str(&format!("%{byte:02X}"));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixture persis seperti yang dikembalikan example.com.
    const EXAMPLE: &str = "<!doctype html><html lang=en><head><meta charset=utf-8><link rel=icon href=data:,><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>Example Domain</title><style>html{color-scheme:light dark;background:light-dark(#eee,#222)}body{font:16px/1.6 system-ui,sans-serif;max-width:26em;margin:auto;padding:25vh 2em 2em;text-align:center}</style></head><body><p>This domain is for use in documentation examples without needing permission.</p><script src=/s.js></script></body></html>";

    #[test]
    fn style_dan_script_terbuang() {
        let t = html_to_text(EXAMPLE);
        assert!(!t.contains("color-scheme"), "CSS bocor: {t}");
        assert!(!t.contains("system-ui"), "CSS bocor: {t}");
        assert!(!t.contains("s.js"), "src script bocor: {t}");
        assert!(t.contains("This domain is for use"), "teks hilang: {t}");
        assert_eq!(extract_tag_text(EXAMPLE, "title"), "Example Domain");
    }

    #[test]
    fn script_berisi_string_script_dan_kurang_dari_tetap_aman() {
        let html = "<div><script>const s = '<script>'; if (a < b) {}</script><p>2 &lt; 3 dan 4 < 5</p></div>";
        let t = html_to_text(html);
        assert!(t.contains("2 < 3 dan 4 < 5"), "teks hilang atau '<' terbuang: {t}");
    }

    #[test]
    fn entity_dan_tag_blok() {
        let t = html_to_text("<p>a&nbsp;b&#x27;c&#39;d&amp;e&ldquo;f&rdquo;</p><div>x<br>y</div>");
        assert!(t.contains("a b"), "{t}");
        assert!(t.contains("x\ny"), "br harus jadi baris baru: {t}");
        assert!(t.contains("d&e\u{201c}f\u{201d}"), "entity tidak tepat: {t}");
    }

    #[test]
    fn atribut_dengan_gt_dan_entity() {
        let html = "<a title=\"href=fake\" href=\"/x?a=1&amp;b=2>3\">teks</a>";
        assert_eq!(
            attr("<a title=\"href=fake\" href=\"/x?a=1&amp;b=2>3\">", "href").as_deref(),
            Some("/x?a=1&b=2>3")
        );
        assert!(html_to_text(html).contains("teks"));
    }

    #[test]
    fn curl_tail_tanpa_trailing_newline_dan_markdown_heading() {
        let payload = b"## Heading\nIsi tanpa newline\n__MCP_CURL_META__:200\ttext/plain; charset=utf-8\thttps://api.github.com/zen";
        let raw = parse_curl_output(payload, b"", Some(0)).unwrap();
        assert_eq!(raw.status, "200");
        assert_eq!(raw.ctype, "text/plain; charset=utf-8");
        assert_eq!(raw.final_url, "https://api.github.com/zen");
        assert_eq!(raw.body, "## Heading\nIsi tanpa newline");
    }

    #[test]
    fn url_ddg_dan_bing_base64url_dibuka() {
        assert_eq!(
            clean_ddg_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F&rut=abc"),
            "https://rust-lang.org/"
        );
        assert_eq!(clean_ddg_url("https://a.example/x"), "https://a.example/x");

        // URL dengan karakter '_' pada base64url (tanpa padding '=')
        assert_eq!(
            clean_bing_url("https://www.bing.com/ck/a?!&&u=a1aHR0cHM6Ly9leGFtcGxlLm9yZy9hP3g9Pj8_&ntb=1"),
            "https://example.org/a?x=>??"
        );
        // URL dengan karakter '-' pada base64url ("https://a.test/?~") -> aHR0cHM6Ly9hLnRlc3QvP34-? bukan, 0x3f 0x3e
        assert_eq!(
            clean_bing_url("https://www.bing.com/ck/a?!&&u=a1aHR0cHM6Ly9leGFtcGxlLm9yZy8_P34-&ntb=1"),
            "https://example.org/??~>"
        );
    }

    #[test]
    fn parse_bing_ambil_h2_dan_aman_utf8() {
        let pad = "é".repeat(3100); // > 6000 byte UTF-8 multi-byte
        let html = format!(
            r#"<ol><li class="b_algo"><div class="b_tpcn"><a class="tilk" href="https://www.bing.com/ck/a?!&&u=a1aHR0cHM6Ly9leGFtcGxlLm9yZy9wYWdl&ntb=1">example.org</a></div><h2><a href="https://www.bing.com/ck/a?!&&p=1&amp;u=a1aHR0cHM6Ly9leGFtcGxlLm9yZy9wYWdl&amp;ntb=1">Judul Asli Halaman</a></h2><div class="b_caption"><p>Ringkasan hasil</p></div><!-- {pad} --></li></ol>"#
        );
        let hits = parse_bing(&html);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Judul Asli Halaman");
        assert_eq!(hits[0].url, "https://example.org/page");
        assert_eq!(hits[0].snippet, "Ringkasan hasil");
    }

    #[test]
    fn parse_ddg_lite_saring_iklan_dan_tidak_bocor_snippet() {
        let html = r#"
        <table>
          <tr><td><a rel="nofollow" href="https://duckduckgo.com/y.js?ad_domain=x" class='result-link'>Iklan</a> (<a href="https://duckduckgo.com/duckduckgo-help-pages/company/ads-by-microsoft-on-duckduckgo-private-search/" class="result-link">more info</a>)</td></tr>
          <tr><td><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fone.test%2F" class='result-link'>Satu</a></td></tr>
          <tr><td><a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Ftwo.test%2F" class='result-link'>Dua</a></td></tr>
          <tr><td class='result-snippet'>Snippet Dua</td></tr>
        </table>"#;
        let hits = parse_ddg_lite(html);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].url, "https://one.test/");
        assert_eq!(hits[0].snippet, ""); // tidak mencuri snippet milik "Dua"
        assert_eq!(hits[1].url, "https://two.test/");
        assert_eq!(hits[1].snippet, "Snippet Dua");
    }

    #[test]
    fn resolve_dan_ekstrak_links() {
        let html = r#"<a href="/docs/../guide/intro.html?v=1">Panduan</a><a href="javascript:void(0)">JS</a><a href="https://other.test/x">Luar</a>"#;
        let links = extract_links(html, "https://example.com/sub/page.html", 10);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0]["url"], "https://example.com/guide/intro.html?v=1");
        assert_eq!(links[1]["url"], "https://other.test/x");
    }

    #[test]
    fn form_encode_benar() {
        assert_eq!(form_encode("rust async & more"), "rust+async+%26+more");
    }

    #[test]
    fn markdown_dan_form_extraction() {
        let html = r#"
        <html><body>
          <h1>Judul Utama</h1>
          <p>Paragraf dengan <code>inline_fn()</code> dan <b>tebal</b>.</p>
          <ul><li>Item satu</li><li>Item dua</li></ul>
          <pre>fn main() {
    println!("halo");
}</pre>
          <table><tr><th>Nama</th><th>Nilai</th></tr><tr><td>A</td><td>1</td></tr></table>
          <form action="/login" method="post">
            <input type="text" name="username" placeholder="User">
            <input type="password" name="password">
          </form>
        </body></html>"#;
        let md = html_to_markdown(html);
        assert!(md.contains("# Judul Utama"), "{md}");
        assert!(md.contains("`inline_fn()`"), "{md}");
        assert!(md.contains("- Item satu"), "{md}");
        assert!(md.contains("```\nfn main() {\n    println!(\"halo\");\n}\n```"), "{md}");
        assert!(md.contains("| Nama | Nilai |"), "{md}");

        let forms = extract_forms(html, "https://app.test/auth", 5);
        assert_eq!(forms.len(), 1);
        assert_eq!(forms[0]["method"], "POST");
        assert_eq!(forms[0]["action"], "https://app.test/login");
        assert_eq!(forms[0]["fields"][0]["name"], "username");
    }

    #[test]
    fn parse_http_headers_redirect_dan_multi_cookie() {
        let raw = "HTTP/1.1 302 Found\r\nLocation: https://example.com/\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: application/json\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\n\r\n";
        let hdrs = parse_http_headers(raw);
        assert_eq!(hdrs["content-type"], "application/json");
        assert_eq!(hdrs["set-cookie"], serde_json::json!(["a=1", "b=2"]));
    }

    #[test]
    fn pagination_dan_deteksi_spa_serta_prioritas_links() {
        let (p1, s1, e1, tot1, t1) = slice_paginated_text("abcdefghij", 0, 4);
        assert_eq!((s1, e1, tot1, t1), (0, 4, 10, true));
        assert!(p1.starts_with("abcd") && p1.contains("start_char=4"));

        let (p2, s2, e2, tot2, t2) = slice_paginated_text("abcdefghij", 4, 10);
        assert_eq!((p2.as_str(), s2, e2, tot2, t2), ("efghij", 4, 10, 10, false));

        let (p3, s3, e3, _, t3) = slice_paginated_text("abcdefghij", 99, 5);
        assert_eq!((s3, e3, t3), (10, 10, false));
        assert!(p3.contains("akhir teks"));

        let spa = "<html><body><div id=\"root\"></div><script src=\"app.js\"></script></body></html>";
        assert!(looks_like_spa_shell(spa, ""));
        assert!(!looks_like_spa_shell("<p>artikel</p>", &"a".repeat(400)));

        let nav_heavy = "<header><nav><a href=\"/n1\">Nav1</a><a href=\"/n2\">Nav2</a></nav></header><main><a href=\"/artikel\">Artikel Utama</a></main>";
        let links = extract_links(nav_heavy, "https://site.test/", 2);
        assert_eq!(links[0]["url"], "https://site.test/artikel");
        assert_eq!(links[1]["url"], "https://site.test/n1");
    }

    #[test]
    fn parse_bing_rss_ambil_item_cdata_dan_hindari_duplikat() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <rss version="2.0"><channel>
          <title>Bing: rust</title>
          <item>
            <title><![CDATA[Rust Programming &amp; Async]]></title>
            <link>https://rust-lang.org/</link>
            <description>Fast &amp; reliable language.</description>
          </item>
          <item>
            <title>Duplicate</title>
            <link>https://rust-lang.org/</link>
            <description>Should skip</description>
          </item>
          <item>
            <title>Ad Skip</title>
            <link>https://duckduckgo.com/y.js?ad_domain=foo</link>
            <description>Ad</description>
          </item>
        </channel></rss>"#;
        let hits = parse_bing_rss(xml);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Rust Programming & Async");
        assert_eq!(hits[0].url, "https://rust-lang.org/");
        assert_eq!(hits[0].snippet, "Fast & reliable language.");
    }
}
