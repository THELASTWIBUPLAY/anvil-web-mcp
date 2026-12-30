//! Alat web nyata: panggil curl.exe lewat std::process::Command, lalu parse HTML-nya.
//!
//! Pencarian: DuckDuckGo adalah penyedia utama. Jaringan di sekitar ini kadang memberi
//! halaman "anomaly challenge" (`cc=botnet` / HTTP 202) untuk endpoint DuckDuckGo, jadi ada
//! penyedia cadangan (DDG html + cookie jar per permintaan, lalu Bing) dan penyedia yang
//! dipakai dilaporkan balik ke pemanggil secara transparan.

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

fn next_cookie_jar() -> TempFileGuard {
    let seq = COOKIE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    TempFileGuard(std::env::temp_dir().join(format!("mcp_server_ddg_{pid}_{seq}.txt")))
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

/// Jalankan curl.exe dan tunggu sampai selesai. Dipanggil hanya dari dalam spawn_blocking.
fn curl(args: &[&str]) -> Result<Raw, String> {
    let out = Command::new(CURL)
        .args(args)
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
    match tokio::task::spawn_blocking(move || {
        curl(&[
            "-sL",
            "--compressed",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--max-redirs",
            "5",
            "--connect-timeout",
            "10",
            "--max-time",
            SEARCH_TIMEOUT,
            "-A",
            UA_SAFARI,
            "-H",
            &format!("Accept: {ACCEPT_HTML}"),
            "-H",
            "Accept-Language: en-US,en;q=0.9,id;q=0.8",
            "-w",
            TAIL_FLAG,
            &lite_url,
        ])
    })
    .await
    {
        Ok(Ok(raw)) => {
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
        Ok(Err(e)) => attempts.push(format!("duckduckgo-lite: {e}")),
        Err(e) => attempts.push(format!("duckduckgo-lite: task {e}")),
    }

    // 2) DuckDuckGo HTML dengan cookie jar unik per permintaan (aman untuk panggilan paralel).
    let jar_guard = next_cookie_jar();
    let jar_s = jar_guard.0.to_string_lossy().to_string();
    let html_url = format!("https://html.duckduckgo.com/html/?q={eq}");
    for pass in 1..=2 {
        let (jar_s2, url) = (jar_s.clone(), html_url.clone());
        match tokio::task::spawn_blocking(move || {
            curl(&[
                "-sL",
                "--compressed",
                "--proto",
                "=http,https",
                "--proto-redir",
                "=http,https",
                "--max-redirs",
                "5",
                "--connect-timeout",
                "10",
                "--max-time",
                SEARCH_TIMEOUT,
                "-A",
                UA_CHROME,
                "-H",
                &format!("Accept: {ACCEPT_HTML}"),
                "-H",
                "Accept-Language: en-US,en;q=0.9,id;q=0.8",
                "-c",
                &jar_s2,
                "-b",
                &jar_s2,
                "-w",
                TAIL_FLAG,
                &url,
            ])
        })
        .await
        {
            Ok(Ok(raw)) => {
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
            Ok(Err(e)) => attempts.push(format!("duckduckgo-html pass{pass}: {e}")),
            Err(e) => attempts.push(format!("duckduckgo-html pass{pass}: task {e}")),
        }
    }
    drop(jar_guard);

    // 3) Bing sebagai cadangan terakhir.
    let bing_url = format!("https://www.bing.com/search?q={eq}");
    match tokio::task::spawn_blocking(move || {
        curl(&[
            "-sL",
            "--compressed",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--max-redirs",
            "5",
            "--connect-timeout",
            "10",
            "--max-time",
            SEARCH_TIMEOUT,
            "-A",
            UA_CHROME,
            "-H",
            &format!("Accept: {ACCEPT_HTML}"),
            "-H",
            "Accept-Language: en-US,en;q=0.9,id;q=0.8",
            "-w",
            TAIL_FLAG,
            &bing_url,
        ])
    })
    .await
    {
        Ok(Ok(raw)) => {
            let hits = parse_bing(&raw.body);
            if !hits.is_empty() {
                return Ok(search_json(q, "bing", &hits, limit, &attempts));
            }
            attempts.push(format!(
                "bing: status {} tanpa hasil ({} byte)",
                raw.status, raw.body_bytes_len
            ));
        }
        Ok(Err(e)) => attempts.push(format!("bing: {e}")),
        Err(e) => attempts.push(format!("bing: task {e}")),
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

pub async fn fetch_url(
    url: &str,
    max_chars: Option<usize>,
    include_links: bool,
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
    let is_plain_format = ctype_lower.contains("json")
        || ctype_lower.contains("javascript")
        || ctype_lower.contains("text/plain")
        || ctype_lower.contains("markdown")
        || ctype_lower.contains("yaml")
        || ctype_lower.contains("csv");
    let is_html = !is_plain_format
        && (ctype_lower.contains("html")
            || ctype_lower.contains("xhtml")
            || trimmed_lower.starts_with("<!doctype html")
            || trimmed_lower.starts_with("<html")
            || trimmed_lower.starts_with('<'));

    let (title, raw_text, links) = if is_html {
        let title = extract_tag_text(&raw.body, "title");
        let text = html_to_text(&raw.body);
        let links = if include_links {
            extract_links(&raw.body, &effective_url, MAX_LINKS)
        } else {
            Vec::new()
        };
        (title, text, links)
    } else {
        (String::new(), normalize_plain_lines(&raw.body), Vec::new())
    };

    let total_chars = raw_text.chars().count();
    let truncated = total_chars > max_chars;
    let text = if raw_text.is_empty() {
        "(halaman tidak menghasilkan teks apa pun setelah tag HTML dibuang)".to_string()
    } else if truncated {
        let cut: String = raw_text.chars().take(max_chars).collect();
        format!("{cut}\n\n[... terpotong pada {max_chars} karakter dari {total_chars} ...]")
    } else {
        raw_text
    };

    let mut out = serde_json::json!({
        "url": target,
        "final_url": effective_url,
        "http_status": status,
        "content_type": raw.ctype,
        "title": title,
        "text": text,
        "truncated": truncated,
    });
    if !links.is_empty() {
        out["links"] = serde_json::Value::Array(links);
    }
    Ok(out)
}

fn normalize_url(url: &str) -> Result<String, String> {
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

fn extract_links(html: &str, base_url: &str, max_links: usize) -> Vec<serde_json::Value> {
    let lower = html.to_ascii_lowercase();
    let mut links = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut pos = 0usize;

    while links.len() < max_links {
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
        links.push(serde_json::json!({
            "text": truncate_with_ellipsis(&label, 120),
            "url": resolved,
        }));
    }

    links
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
}
