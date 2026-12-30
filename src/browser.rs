//! Kontrol browser headless (Chrome / Edge) lewat Chrome DevTools Protocol (CDP)
//! tanpa dependensi eksternal (HTTP localhost + WebSocket RFC 6455 murni di atas tokio).
//! Mendukung: navigasi SPA, aksi interaktif (click/type/select/scroll/wait/back/forward),
//! auto-dismiss dialog JS, deteksi tab baru (target=_blank), network XHR/fetch sniffer,
//! dan oneshot render untuk fallback otomatis fetch_url.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use crate::web::normalize_url;

const DEFAULT_BROWSER_CHARS: usize = 12_000;
const MAX_ELEMENTS: usize = 50;
const MAX_NET_LOG: usize = 60;
const CDP_TIMEOUT: Duration = Duration::from_secs(25);

static PROFILE_SEQ: AtomicU64 = AtomicU64::new(1);
static BROWSER: OnceLock<Mutex<Option<BrowserSession>>> = OnceLock::new();

fn session_lock() -> &'static Mutex<Option<BrowserSession>> {
    BROWSER.get_or_init(|| Mutex::new(None))
}

#[derive(Clone, Debug)]
struct NetEntry {
    request_id: String,
    method: String,
    url: String,
    resource_type: String,
    status: Option<u16>,
    mime_type: Option<String>,
}

pub struct RenderedPage {
    pub url: String,
    pub title: String,
    pub html: String,
    pub inner_text: String,
}

struct BrowserSession {
    child: Child,
    profile_dir: PathBuf,
    debug_port: u16,
    known_target_ids: Vec<String>,
    ws: WsClient,
    next_id: u64,
    browser_name: String,
    net_log: VecDeque<NetEntry>,
    last_dialog: Option<String>,
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for _ in 0..5 {
            if std::fs::remove_dir_all(&self.profile_dir).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    }
}

// ---------------------------------------------------------------- oneshot render untuk fetch_url

pub async fn oneshot_render(url: &str, wait_ms: u64) -> Result<RenderedPage, String> {
    let target = normalize_url(url)?;
    let mut session = launch_new_session().await?;

    let nav = session.cdp("Page.navigate", json!({ "url": target })).await?;
    if let Some(err) = nav.get("errorText").and_then(Value::as_str) {
        if !err.is_empty() {
            return Err(format!("navigasi gagal ({err})"));
        }
    }
    wait_for_ready(&mut session, wait_ms.min(10_000)).await?;

    let val = eval_json(
        &mut session,
        r#"(() => ({
            url: location.href || "",
            title: document.title || "",
            html: document.documentElement ? document.documentElement.outerHTML : "",
            inner_text: ((document.body ? document.body.innerText : "") || "")
                .split("\n")
                .map(l => l.replace(/\s+/g, " ").trim())
                .filter(l => l.length > 0)
                .join("\n"),
        }))()"#,
    )
    .await?;

    Ok(RenderedPage {
        url: val.get("url").and_then(Value::as_str).unwrap_or("").to_string(),
        title: val
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        html: val
            .get("html")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        inner_text: val
            .get("inner_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

// ---------------------------------------------------------------- publik API alat browser

pub async fn browser_open(
    url: &str,
    wait_ms: Option<u64>,
    max_chars: Option<usize>,
) -> Result<Value, String> {
    let target = normalize_url(url)?;
    let wait_ms = wait_ms.unwrap_or(800).min(10_000);
    let max_chars = max_chars.unwrap_or(DEFAULT_BROWSER_CHARS).clamp(500, 100_000);

    let mut guard = session_lock().lock().await;
    ensure_session(&mut guard).await?;
    let sess = guard.as_mut().unwrap();
    sess.net_log.clear();
    sess.last_dialog = None;

    let nav = sess.cdp("Page.navigate", json!({ "url": target })).await?;
    if let Some(err) = nav.get("errorText").and_then(Value::as_str) {
        if !err.is_empty() {
            return Err(format!("navigasi gagal ({err}) untuk {target}"));
        }
    }

    wait_for_ready(sess, wait_ms).await?;
    let mut snap = capture_snapshot(sess, 0, max_chars).await?;
    snap["browser"] = Value::String(sess.browser_name.clone());
    Ok(snap)
}

pub struct BrowserActArgs {
    pub action: String,
    pub target: Option<String>,
    pub text: Option<String>,
    pub direction: Option<String>,
    pub submit: bool,
    pub clear: bool,
    pub wait_ms: Option<u64>,
    pub start_char: usize,
    pub max_chars: Option<usize>,
}

pub async fn browser_act(args: BrowserActArgs) -> Result<Value, String> {
    let action = args.action.trim().to_ascii_lowercase();
    if action == "close" {
        return browser_close().await;
    }

    let max_chars = args
        .max_chars
        .unwrap_or(DEFAULT_BROWSER_CHARS)
        .clamp(500, 100_000);

    let mut guard = session_lock().lock().await;
    let sess = guard
        .as_mut()
        .ok_or_else(|| "browser belum dibuka; panggil browser_open dulu".to_string())?;
    if !sess.is_alive() {
        *guard = None;
        return Err("proses browser sudah berhenti; panggil browser_open lagi".into());
    }

    match action.as_str() {
        "click" => {
            let target = args
                .target
                .as_deref()
                .ok_or_else(|| "parameter 'target' wajib diisi untuk action='click'".to_string())?;
            let wait_ms = args.wait_ms.unwrap_or(800).min(10_000);
            do_click(sess, target, wait_ms).await?;
            capture_snapshot(sess, args.start_char, max_chars).await
        }
        "type" => {
            let target = args
                .target
                .as_deref()
                .ok_or_else(|| "parameter 'target' wajib diisi untuk action='type'".to_string())?;
            let text = args
                .text
                .as_deref()
                .ok_or_else(|| "parameter 'text' wajib diisi untuk action='type'".to_string())?;
            do_type(sess, target, text, args.submit, args.clear, args.wait_ms).await?;
            capture_snapshot(sess, args.start_char, max_chars).await
        }
        "select" => {
            let target = args
                .target
                .as_deref()
                .ok_or_else(|| "parameter 'target' wajib diisi untuk action='select'".to_string())?;
            let val = args
                .text
                .as_deref()
                .ok_or_else(|| "parameter 'text' (nilai/label option) wajib diisi untuk action='select'".to_string())?;
            do_select(sess, target, val).await?;
            let wait_ms = args.wait_ms.unwrap_or(400).min(10_000);
            wait_for_ready(sess, wait_ms).await?;
            capture_snapshot(sess, args.start_char, max_chars).await
        }
        "scroll" => {
            let dir = args
                .direction
                .as_deref()
                .or(args.text.as_deref())
                .unwrap_or("down");
            do_scroll(sess, dir).await?;
            let wait_ms = args.wait_ms.unwrap_or(350).min(10_000);
            if wait_ms > 0 {
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
            capture_snapshot(sess, args.start_char, max_chars).await
        }
        "wait" => {
            let wait_ms = args
                .wait_ms
                .unwrap_or_else(|| if args.target.is_some() { 5_000 } else { 1_500 })
                .min(10_000);
            if let Some(ref target) = args.target {
                wait_for_selector(sess, target, wait_ms).await?;
            } else if wait_ms > 0 {
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
            capture_snapshot(sess, args.start_char, max_chars).await
        }
        "back" | "forward" => {
            do_history_nav(sess, action == "forward").await?;
            let wait_ms = args.wait_ms.unwrap_or(600).min(10_000);
            wait_for_ready(sess, wait_ms).await?;
            capture_snapshot(sess, args.start_char, max_chars).await
        }
        "snapshot" => {
            sess.drain_events().await;
            capture_snapshot(sess, args.start_char, max_chars).await
        }
        "network" => {
            sess.drain_events().await;
            let entries: Vec<Value> = sess
                .net_log
                .iter()
                .map(|e| {
                    json!({
                        "method": e.method,
                        "url": e.url,
                        "type": e.resource_type,
                        "status": e.status,
                        "mime_type": e.mime_type,
                    })
                })
                .collect();
            Ok(json!({
                "count": entries.len(),
                "requests": entries,
            }))
        }
        other => Err(format!(
            "action '{other}' tidak dikenal (pakai click, type, select, scroll, wait, back, forward, snapshot, network, atau close)"
        )),
    }
}

pub async fn browser_click(
    target: &str,
    wait_ms: Option<u64>,
    max_chars: Option<usize>,
) -> Result<Value, String> {
    browser_act(BrowserActArgs {
        action: "click".into(),
        target: Some(target.into()),
        text: None,
        direction: None,
        submit: false,
        clear: true,
        wait_ms,
        start_char: 0,
        max_chars,
    })
    .await
}

pub async fn browser_type(
    target: &str,
    text: &str,
    submit: bool,
    clear: bool,
    max_chars: Option<usize>,
) -> Result<Value, String> {
    browser_act(BrowserActArgs {
        action: "type".into(),
        target: Some(target.into()),
        text: Some(text.into()),
        direction: None,
        submit,
        clear,
        wait_ms: None,
        start_char: 0,
        max_chars,
    })
    .await
}

pub async fn browser_eval(script: &str, max_chars: Option<usize>) -> Result<Value, String> {
    if script.trim().is_empty() {
        return Err("parameter 'script' kosong".into());
    }
    let max_chars = max_chars.unwrap_or(DEFAULT_BROWSER_CHARS).clamp(500, 100_000);

    let mut guard = session_lock().lock().await;
    let sess = guard
        .as_mut()
        .ok_or_else(|| "browser belum dibuka; panggil browser_open dulu".to_string())?;
    if !sess.is_alive() {
        *guard = None;
        return Err("proses browser sudah berhenti; panggil browser_open lagi".into());
    }

    let val = eval_json(sess, script).await?;
    let serialized = serde_json::to_string(&val).unwrap_or_else(|_| val.to_string());
    if serialized.chars().count() > max_chars {
        let cut: String = serialized.chars().take(max_chars).collect();
        Ok(json!({
            "truncated": true,
            "result_preview": format!("{cut}\n[... terpotong pada {max_chars} karakter dari {} ...]", serialized.chars().count()),
        }))
    } else {
        Ok(json!({
            "truncated": false,
            "result": val,
        }))
    }
}

pub async fn browser_close() -> Result<Value, String> {
    let mut guard = session_lock().lock().await;
    let was_open = guard.take().is_some();
    Ok(json!({ "closed": was_open }))
}

// ---------------------------------------------------------------- aksi DOM & navigasi

async fn do_click(sess: &mut BrowserSession, target: &str, wait_ms: u64) -> Result<(), String> {
    let selector = resolve_target_selector(target)?;
    let sel_json = serde_json::to_string(&selector).map_err(|e| e.to_string())?;
    let js = format!(
        r#"(() => {{
            const el = document.querySelector({sel_json});
            if (!el) return {{ ok: false, error: "elemen tidak ditemukan: " + {sel_json} }};
            el.scrollIntoView({{ block: "center", inline: "center" }});
            if (typeof el.focus === "function") el.focus();
            el.click();
            return {{ ok: true }};
        }})()"#
    );
    let res = eval_json(sess, &js).await?;
    if res.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = res
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("gagal mengklik elemen");
        return Err(msg.to_string());
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let _ = sess.switch_to_new_tab_if_opened().await;
    wait_for_ready(sess, wait_ms).await
}

async fn do_type(
    sess: &mut BrowserSession,
    target: &str,
    text: &str,
    submit: bool,
    clear: bool,
    wait_ms_opt: Option<u64>,
) -> Result<(), String> {
    let selector = resolve_target_selector(target)?;
    let sel_json = serde_json::to_string(&selector).map_err(|e| e.to_string())?;
    let text_json = serde_json::to_string(text).map_err(|e| e.to_string())?;
    let js = format!(
        r#"(() => {{
            const el = document.querySelector({sel_json});
            if (!el) return {{ ok: false, error: "elemen tidak ditemukan: " + {sel_json} }};
            el.scrollIntoView({{ block: "center", inline: "center" }});
            if (typeof el.focus === "function") el.focus();
            const val = {text_json};
            if (el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement) {{
                const proto = el instanceof HTMLTextAreaElement
                    ? HTMLTextAreaElement.prototype
                    : HTMLInputElement.prototype;
                const desc = Object.getOwnPropertyDescriptor(proto, "value");
                const nextVal = {clear} ? val : (el.value || "") + val;
                if (desc && desc.set) desc.set.call(el, nextVal);
                else el.value = nextVal;
                el.dispatchEvent(new Event("input", {{ bubbles: true }}));
                el.dispatchEvent(new Event("change", {{ bubbles: true }}));
            }} else if (el instanceof HTMLSelectElement) {{
                el.value = val;
                el.dispatchEvent(new Event("change", {{ bubbles: true }}));
            }} else if (el.isContentEditable) {{
                el.textContent = {clear} ? val : (el.textContent || "") + val;
                el.dispatchEvent(new Event("input", {{ bubbles: true }}));
            }} else {{
                return {{ ok: false, error: "elemen bukan input/textarea/select/contentEditable" }};
            }}
            if ({submit}) {{
                const evOpts = {{ key: "Enter", code: "Enter", keyCode: 13, which: 13, bubbles: true, cancelable: true }};
                const notCanceled = el.dispatchEvent(new KeyboardEvent("keydown", evOpts));
                el.dispatchEvent(new KeyboardEvent("keypress", evOpts));
                el.dispatchEvent(new KeyboardEvent("keyup", evOpts));
                if (notCanceled && el.form) {{
                    if (typeof el.form.requestSubmit === "function") el.form.requestSubmit();
                    else el.form.submit();
                }}
            }}
            return {{ ok: true }};
        }})()"#,
        clear = if clear { "true" } else { "false" },
        submit = if submit { "true" } else { "false" },
    );
    let res = eval_json(sess, &js).await?;
    if res.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = res
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("gagal mengetik ke elemen");
        return Err(msg.to_string());
    }
    if submit {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = sess.switch_to_new_tab_if_opened().await;
    }
    let wait_ms = wait_ms_opt
        .unwrap_or(if submit { 800 } else { 300 })
        .min(10_000);
    wait_for_ready(sess, wait_ms).await
}

async fn do_select(sess: &mut BrowserSession, target: &str, choice: &str) -> Result<(), String> {
    let selector = resolve_target_selector(target)?;
    let sel_json = serde_json::to_string(&selector).map_err(|e| e.to_string())?;
    let val_json = serde_json::to_string(choice).map_err(|e| e.to_string())?;
    let js = format!(
        r#"(() => {{
            const el = document.querySelector({sel_json});
            if (!el || !(el instanceof HTMLSelectElement)) {{
                return {{ ok: false, error: "elemen <select> tidak ditemukan: " + {sel_json} }};
            }}
            const want = {val_json};
            const wantLow = want.trim().toLowerCase();
            const opt = Array.from(el.options).find(
                o => o.value === want || o.text.trim().toLowerCase() === wantLow
            );
            if (!opt) return {{ ok: false, error: "opsi tidak ditemukan: " + want }};
            el.value = opt.value;
            el.dispatchEvent(new Event("input", {{ bubbles: true }}));
            el.dispatchEvent(new Event("change", {{ bubbles: true }}));
            return {{ ok: true }};
        }})()"#
    );
    let res = eval_json(sess, &js).await?;
    if res.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = res
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("gagal memilih opsi");
        return Err(msg.to_string());
    }
    Ok(())
}

async fn do_scroll(sess: &mut BrowserSession, dir: &str) -> Result<(), String> {
    let d = dir.trim().to_ascii_lowercase();
    let js = if let Ok(px) = d.parse::<i64>() {
        format!("window.scrollBy(0, {px}); true")
    } else {
        match d.as_str() {
            "up" => "window.scrollBy(0, -Math.round(window.innerHeight * 0.75)); true".into(),
            "top" => "window.scrollTo(0, 0); true".into(),
            "bottom" => "window.scrollTo(0, document.body.scrollHeight); true".into(),
            _ => "window.scrollBy(0, Math.round(window.innerHeight * 0.75)); true".into(),
        }
    };
    let _ = eval_json(sess, &js).await?;
    Ok(())
}

async fn wait_for_selector(
    sess: &mut BrowserSession,
    target: &str,
    timeout_ms: u64,
) -> Result<(), String> {
    let selector = resolve_target_selector(target)?;
    let sel_json = serde_json::to_string(&selector).map_err(|e| e.to_string())?;
    let check_js = format!(
        r#"(() => {{
            const el = document.querySelector({sel_json});
            if (!el) return false;
            const st = window.getComputedStyle(el);
            return Boolean(st && st.display !== "none" && st.visibility !== "hidden");
        }})()"#
    );
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if let Ok(Value::Bool(true)) = eval_json(sess, &check_js).await {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timeout ({timeout_ms} ms) menunggu elemen '{selector}'"
            ));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn do_history_nav(sess: &mut BrowserSession, forward: bool) -> Result<(), String> {
    let hist = sess.cdp("Page.getNavigationHistory", json!({})).await?;
    let cur_idx = hist
        .get("currentIndex")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let entries = hist
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| "riwayat navigasi tidak tersedia".to_string())?;
    let next_idx = if forward { cur_idx + 1 } else { cur_idx - 1 };
    if next_idx < 0 || (next_idx as usize) >= entries.len() {
        return Err(if forward {
            "tidak ada halaman berikutnya".into()
        } else {
            "tidak ada halaman sebelumnya".into()
        });
    }
    let entry_id = entries[next_idx as usize]
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(|| "entryId navigasi tidak valid".to_string())?;
    sess.cdp("Page.navigateToHistoryEntry", json!({ "entryId": entry_id }))
        .await?;
    Ok(())
}

fn resolve_target_selector(target: &str) -> Result<String, String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("parameter 'target' kosong".into());
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        Ok(format!("[data-anvil-id=\"{t}\"]"))
    } else {
        Ok(t.to_string())
    }
}

async fn wait_for_ready(sess: &mut BrowserSession, settle_ms: u64) -> Result<(), String> {
    for _ in 0..80 {
        let state = eval_json(sess, "document.readyState").await;
        if let Ok(Value::String(s)) = state {
            if s == "complete" || s == "interactive" {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    if settle_ms > 0 {
        tokio::time::sleep(Duration::from_millis(settle_ms)).await;
    }
    sess.drain_events().await;
    Ok(())
}

async fn eval_json(sess: &mut BrowserSession, expression: &str) -> Result<Value, String> {
    let res = sess
        .cdp(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
            }),
        )
        .await?;

    if let Some(exc) = res.get("exceptionDetails") {
        let text = exc
            .get("exception")
            .and_then(|e| e.get("description").or_else(|| e.get("value")))
            .and_then(Value::as_str)
            .or_else(|| exc.get("text").and_then(Value::as_str))
            .unwrap_or("kesalahan JavaScript");
        return Err(format!("JS error: {text}"));
    }

    let r = res.get("result").cloned().unwrap_or(Value::Null);
    if let Some(v) = r.get("value") {
        Ok(v.clone())
    } else if r.get("type").and_then(Value::as_str) == Some("undefined") {
        Ok(Value::Null)
    } else {
        Ok(r)
    }
}

async fn capture_snapshot(
    sess: &mut BrowserSession,
    start_char: usize,
    max_chars: usize,
) -> Result<Value, String> {
    let js = format!(
        r#"(() => {{
            for (const old of document.querySelectorAll("[data-anvil-id]")) {{
                old.removeAttribute("data-anvil-id");
            }}
            const isVisible = (el) => {{
                const st = window.getComputedStyle(el);
                if (!st || st.display === "none" || st.visibility === "hidden" || parseFloat(st.opacity) === 0) return false;
                const rect = el.getBoundingClientRect();
                return rect.width > 0 && rect.height > 0;
            }};
            const elements = [];
            const candidates = document.querySelectorAll(
                "a[href], button, input:not([type=hidden]), textarea, select, [role=button], [role=link], [contenteditable=true]"
            );
            let nextId = 1;
            for (const el of candidates) {{
                if (elements.length >= {MAX_ELEMENTS}) break;
                if (!isVisible(el)) continue;
                const id = nextId++;
                el.setAttribute("data-anvil-id", String(id));
                const tag = el.tagName.toLowerCase();
                const item = {{ id, tag }};
                if (el.type) item.type = String(el.type);
                const name = el.getAttribute("name") || el.getAttribute("aria-label") || "";
                if (name) item.name = name.slice(0, 60);
                const ph = el.getAttribute("placeholder") || "";
                if (ph) item.placeholder = ph.slice(0, 60);
                const label = (el.innerText || el.value || "").replace(/\s+/g, " ").trim();
                if (label) item.text = label.slice(0, 90);
                if (tag === "a" && el.href) item.href = String(el.href).slice(0, 200);
                elements.push(item);
            }}
            const rawText = (document.body ? document.body.innerText : "") || "";
            const cleanText = rawText
                .split("\n")
                .map(l => l.replace(/\s+/g, " ").trim())
                .filter(l => l.length > 0)
                .join("\n");
            return {{
                url: location.href,
                title: document.title || "",
                text: cleanText,
                elements,
            }};
        }})()"#
    );

    let mut snap = eval_json(sess, &js).await?;
    let raw_text = snap
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let total_chars = raw_text.chars().count();
    let (final_text, actual_start, end_char, truncated) = if total_chars == 0 {
        (
            "(halaman tidak menghasilkan teks terlihat)".to_string(),
            0,
            0,
            false,
        )
    } else if start_char >= total_chars {
        (
            format!("(sudah mencapai akhir teks, total {total_chars} karakter)"),
            total_chars,
            total_chars,
            false,
        )
    } else {
        let cut: String = raw_text.chars().skip(start_char).take(max_chars).collect();
        let taken = cut.chars().count();
        let end_c = start_char + taken;
        let trunc = end_c < total_chars;
        let out_text = if trunc {
            format!(
                "{cut}\n\n[... menampilkan karakter {start_char}..{end_c} dari {total_chars}; pakai start_char={end_c} dengan action='snapshot' untuk lanjut ...]"
            )
        } else {
            cut
        };
        (out_text, start_char, end_c, trunc)
    };

    snap["text"] = Value::String(final_text);
    snap["start_char"] = json!(actual_start);
    snap["end_char"] = json!(end_char);
    snap["total_chars"] = json!(total_chars);
    snap["truncated"] = Value::Bool(truncated);
    if let Some(dialog_msg) = sess.last_dialog.take() {
        snap["dialog"] = Value::String(dialog_msg);
    }
    Ok(snap)
}

// ---------------------------------------------------------------- launch, CDP & events

impl BrowserSession {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn handle_event(&mut self, ev: &Value) {
        let Some(method) = ev.get("method").and_then(Value::as_str) else {
            return;
        };
        let params = ev.get("params").unwrap_or(&Value::Null);
        match method {
            "Page.javascriptDialogOpening" => {
                let msg = params
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("(dialog)")
                    .to_string();
                self.last_dialog = Some(msg);
                self.next_id += 1;
                let cmd = json!({
                    "id": self.next_id,
                    "method": "Page.handleJavaScriptDialog",
                    "params": { "accept": true },
                })
                .to_string();
                let _ = self.ws.send_text(&cmd).await;
            }
            "Network.requestWillBeSent" => {
                let rtype = params
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("Other");
                if !matches!(rtype, "XHR" | "Fetch" | "Document") {
                    return;
                }
                let req = params.get("request").unwrap_or(&Value::Null);
                let url = req.get("url").and_then(Value::as_str).unwrap_or("");
                if !url.starts_with("http") {
                    return;
                }
                let req_id = params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let http_method = req
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .to_string();
                if self.net_log.len() >= MAX_NET_LOG {
                    self.net_log.pop_front();
                }
                self.net_log.push_back(NetEntry {
                    request_id: req_id,
                    method: http_method,
                    url: url.chars().take(240).collect(),
                    resource_type: rtype.to_string(),
                    status: None,
                    mime_type: None,
                });
            }
            "Network.responseReceived" => {
                let req_id = params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let resp = params.get("response").unwrap_or(&Value::Null);
                let status = resp.get("status").and_then(Value::as_u64).map(|s| s as u16);
                let mime = resp
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(entry) = self
                    .net_log
                    .iter_mut()
                    .rev()
                    .find(|e| e.request_id == req_id)
                {
                    entry.status = status;
                    entry.mime_type = mime;
                }
            }
            _ => {}
        }
    }

    async fn drain_events(&mut self) {
        for _ in 0..32 {
            match self.ws.try_read_message(Duration::from_millis(45)).await {
                Ok(Some(raw)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                        if v.get("id").is_none() {
                            self.handle_event(&v).await;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    async fn switch_to_new_tab_if_opened(&mut self) -> Result<bool, String> {
        let body = http_get_localhost(self.debug_port, "/json/list").await?;
        let Value::Array(arr) = serde_json::from_str::<Value>(&body).map_err(|e| e.to_string())?
        else {
            return Ok(false);
        };

        for item in &arr {
            if item.get("type").and_then(Value::as_str) != Some("page") {
                continue;
            }
            let Some(tid) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let url = item.get("url").and_then(Value::as_str).unwrap_or("");
            if !self.known_target_ids.iter().any(|k| k == tid) && !url.starts_with("chrome://") {
                let Some(ws_url) = item.get("webSocketDebuggerUrl").and_then(Value::as_str) else {
                    continue;
                };
                self.known_target_ids.push(tid.to_string());
                let new_ws = WsClient::connect_url(ws_url).await?;
                self.ws = new_ws;
                self.cdp("Page.enable", json!({})).await?;
                self.cdp("Runtime.enable", json!({})).await?;
                let _ = self.cdp("Network.enable", json!({})).await;
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn cdp(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let payload = json!({
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        self.ws.send_text(&payload).await?;

        let deadline = tokio::time::Instant::now() + CDP_TIMEOUT;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(format!("timeout menunggu CDP {method}"));
            }
            let raw = self.ws.read_message_deadline(deadline).await?;
            let v: Value = match serde_json::from_str(&raw) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = v.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("CDP error");
                    return Err(format!("CDP {method}: {msg}"));
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            if v.get("id").is_none() {
                self.handle_event(&v).await;
            }
        }
    }
}

async fn ensure_session(slot: &mut Option<BrowserSession>) -> Result<(), String> {
    if let Some(s) = slot.as_mut() {
        if s.is_alive() {
            return Ok(());
        }
        *slot = None;
    }
    let session = launch_new_session().await?;
    *slot = Some(session);
    Ok(())
}

async fn launch_new_session() -> Result<BrowserSession, String> {
    let exe = find_browser_exe().ok_or_else(|| {
        "Chrome atau Edge tidak ditemukan (set ANVIL_BROWSER_PATH atau instal Chrome/Edge)".to_string()
    })?;
    let browser_name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("browser")
        .to_string();

    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("gagal mencari port bebas untuk browser: {e}"))?;
        listener
            .local_addr()
            .map_err(|e| format!("gagal membaca port browser: {e}"))?
            .port()
    };

    let seq = PROFILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let profile_dir =
        std::env::temp_dir().join(format!("mcp_server_browser_{}_{seq}", std::process::id()));
    std::fs::create_dir_all(&profile_dir)
        .map_err(|e| format!("gagal membuat direktori profil browser: {e}"))?;

    let child = Command::new(&exe)
        .args([
            "--headless=new",
            &format!("--remote-debugging-port={port}"),
            "--remote-allow-origins=*",
            &format!("--user-data-dir={}", profile_dir.to_string_lossy()),
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-gpu",
            "--disable-extensions",
            "--disable-background-networking",
            "--disable-sync",
            "--mute-audio",
            "--window-size=1280,800",
            "about:blank",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            let _ = std::fs::remove_dir_all(&profile_dir);
            format!("gagal menjalankan {}: {e}", exe.display())
        })?;

    let mut temp_guard = Some((child, profile_dir.clone()));

    let (target_id, ws_url) = match wait_for_ws_target(port).await {
        Ok(u) => u,
        Err(e) => {
            if let Some((mut c, dir)) = temp_guard.take() {
                let _ = c.kill();
                let _ = c.wait();
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err(e);
        }
    };

    let ws = match WsClient::connect_url(&ws_url).await {
        Ok(w) => w,
        Err(e) => {
            if let Some((mut c, dir)) = temp_guard.take() {
                let _ = c.kill();
                let _ = c.wait();
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err(e);
        }
    };

    let (child, profile_dir) = temp_guard.take().unwrap();
    let mut session = BrowserSession {
        child,
        profile_dir,
        debug_port: port,
        known_target_ids: vec![target_id],
        ws,
        next_id: 0,
        browser_name,
        net_log: VecDeque::with_capacity(MAX_NET_LOG),
        last_dialog: None,
    };

    session.cdp("Page.enable", json!({})).await?;
    session.cdp("Runtime.enable", json!({})).await?;
    let _ = session.cdp("Network.enable", json!({})).await;
    Ok(session)
}

async fn wait_for_ws_target(port: u16) -> Result<(String, String), String> {
    for _ in 0..50 {
        if let Ok(body) = http_get_localhost(port, "/json/list").await {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&body) {
                if let Some(target) = arr
                    .iter()
                    .find(|t| t.get("type").and_then(Value::as_str) == Some("page"))
                {
                    if let (Some(id), Some(ws)) = (
                        target.get("id").and_then(Value::as_str),
                        target.get("webSocketDebuggerUrl").and_then(Value::as_str),
                    ) {
                        return Ok((id.to_string(), ws.to_string()));
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    Err("timeout menunggu DevTools WebSocket URL dari browser".into())
}

fn find_browser_exe() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("ANVIL_BROWSER_PATH") {
        let p = PathBuf::from(custom.trim());
        if p.is_file() {
            return Some(p);
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(windows)]
    {
        for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(env_key) {
                let b = PathBuf::from(base);
                candidates.push(b.join("Google\\Chrome\\Application\\chrome.exe"));
                candidates.push(b.join("Microsoft\\Edge\\Application\\msedge.exe"));
            }
        }
    }
    #[cfg(not(windows))]
    {
        for p in [
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/microsoft-edge",
        ] {
            candidates.push(PathBuf::from(p));
        }
    }

    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }

    if let Ok(path_env) = std::env::var("PATH") {
        #[cfg(windows)]
        let names = ["chrome.exe", "msedge.exe"];
        #[cfg(not(windows))]
        let names = ["google-chrome", "chromium", "chromium-browser", "microsoft-edge"];
        for dir in std::env::split_paths(&path_env) {
            for name in names {
                let p = dir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------- HTTP & WebSocket RFC 6455 murni

async fn http_get_localhost(port: u16, path: &str) -> Result<String, String> {
    let mut stream = tokio::time::timeout(
        Duration::from_secs(2),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .map_err(|_| "timeout konek localhost".to_string())?
    .map_err(|e| format!("gagal konek localhost:{port}: {e}"))?;

    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("gagal kirim request: {e}"))?;
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);

    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]);
            let body_start = pos + 4;
            if let Some(cl) = parse_content_length(&head) {
                if buf.len() >= body_start + cl {
                    buf.truncate(body_start + cl);
                    break;
                }
            } else if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
                if buf[body_start..].windows(5).any(|w| w == b"0\r\n\r\n") {
                    break;
                }
            }
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err("timeout baca HTTP localhost".into());
        }
        let n = tokio::time::timeout(deadline - now, stream.read(&mut tmp))
            .await
            .map_err(|_| "timeout baca HTTP localhost".to_string())?
            .map_err(|e| format!("gagal baca HTTP localhost: {e}"))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }

    parse_http_response(&buf)
}

fn parse_content_length(head: &str) -> Option<usize> {
    for line in head.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                return v.trim().parse::<usize>().ok();
            }
        }
    }
    None
}

fn parse_http_response(raw: &[u8]) -> Result<String, String> {
    let pos = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "respons HTTP tanpa pemisah header".to_string())?;
    let head = String::from_utf8_lossy(&raw[..pos]);
    let body = &raw[pos + 4..];

    if head.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        return decode_chunked(body);
    }
    Ok(String::from_utf8_lossy(body).to_string())
}

fn decode_chunked(mut data: &[u8]) -> Result<String, String> {
    let mut out = Vec::new();
    loop {
        let Some(crlf) = data.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = String::from_utf8_lossy(&data[..crlf]);
        let hex = size_str.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16)
            .map_err(|_| format!("ukuran chunk tidak valid: '{hex}'"))?;
        data = &data[crlf + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size {
            out.extend_from_slice(data);
            break;
        }
        out.extend_from_slice(&data[..size]);
        data = if data.len() >= size + 2 {
            &data[size + 2..]
        } else {
            &[]
        };
    }
    Ok(String::from_utf8_lossy(&out).to_string())
}

struct WsClient {
    stream: TcpStream,
    read_buf: Vec<u8>,
    mask_counter: u64,
}

impl WsClient {
    async fn connect_url(ws_url: &str) -> Result<Self, String> {
        let rest = ws_url
            .strip_prefix("ws://")
            .ok_or_else(|| format!("hanya skema ws:// yang didukung: {ws_url}"))?;
        let (host_port, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, "/"),
        };
        let (host, port_s) = host_port
            .split_once(':')
            .ok_or_else(|| format!("port tidak ada di WS URL: {ws_url}"))?;
        let port: u16 = port_s
            .parse()
            .map_err(|_| format!("port WS tidak valid: '{port_s}'"))?;

        let mut stream = tokio::time::timeout(
            Duration::from_secs(5),
            TcpStream::connect((host, port)),
        )
        .await
        .map_err(|_| format!("timeout konek WebSocket {host}:{port}"))?
        .map_err(|e| format!("gagal konek WebSocket {host}:{port}: {e}"))?;

        let nonce = format!(
            "{:08x}{:08x}",
            std::process::id(),
            PROFILE_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let key = base64_encode(nonce.as_bytes());
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("gagal kirim handshake WS: {e}"))?;

        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 512];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if buf.len() > 16_384 {
                return Err("header handshake WebSocket terlalu besar".into());
            }
            let n = stream
                .read(&mut tmp)
                .await
                .map_err(|e| format!("gagal baca handshake WS: {e}"))?;
            if n == 0 {
                return Err("koneksi WebSocket putus saat handshake".into());
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let head = String::from_utf8_lossy(&buf[..header_end]);
        if !head.starts_with("HTTP/1.1 101") {
            let first = head.lines().next().unwrap_or("");
            return Err(format!("handshake WS ditolak: {first}"));
        }

        let leftover = buf[header_end + 4..].to_vec();
        Ok(Self {
            stream,
            read_buf: leftover,
            mask_counter: 1,
        })
    }

    async fn ensure_buffered(&mut self, n: usize) -> Result<(), String> {
        while self.read_buf.len() < n {
            let mut tmp = [0u8; 4096];
            let got = self
                .stream
                .read(&mut tmp)
                .await
                .map_err(|e| format!("gagal baca frame WS: {e}"))?;
            if got == 0 {
                return Err("koneksi WebSocket ditutup oleh browser".into());
            }
            self.read_buf.extend_from_slice(&tmp[..got]);
        }
        Ok(())
    }

    async fn read_exact_bytes(&mut self, n: usize) -> Result<Vec<u8>, String> {
        self.ensure_buffered(n).await?;
        let out: Vec<u8> = self.read_buf.drain(..n).collect();
        Ok(out)
    }

    fn next_mask(&mut self) -> [u8; 4] {
        self.mask_counter = self.mask_counter.wrapping_add(0x9e3779b97f4a7c15);
        let x = self.mask_counter ^ (self.mask_counter >> 17);
        (x as u32).to_le_bytes()
    }

    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mask = self.next_mask();
        let frame = encode_ws_client_frame(opcode, payload, mask);
        self.stream
            .write_all(&frame)
            .await
            .map_err(|e| format!("gagal kirim frame WS: {e}"))?;
        self.stream
            .flush()
            .await
            .map_err(|e| format!("gagal flush frame WS: {e}"))
    }

    async fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_frame(0x1, text.as_bytes()).await
    }

    /// Tunggu 1 pesan lengkap dengan batas waktu idle hanya pada awal frame pertama.
    async fn try_read_message(&mut self, idle_wait: Duration) -> Result<Option<String>, String> {
        if self.read_buf.len() < 2 {
            let mut tmp = [0u8; 4096];
            match tokio::time::timeout(idle_wait, self.stream.read(&mut tmp)).await {
                Ok(Ok(0)) => return Err("koneksi WebSocket ditutup".into()),
                Ok(Ok(n)) => self.read_buf.extend_from_slice(&tmp[..n]),
                Ok(Err(e)) => return Err(format!("gagal baca frame WS: {e}")),
                Err(_) => return Ok(None),
            }
            if self.read_buf.len() < 2 {
                return Ok(None);
            }
        }
        self.read_full_message().await.map(Some)
    }

    async fn read_message_deadline(&mut self, deadline: tokio::time::Instant) -> Result<String, String> {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err("timeout baca pesan WS".into());
        }
        tokio::time::timeout(deadline - now, self.read_full_message())
            .await
            .map_err(|_| "timeout baca pesan WS".to_string())?
    }

    async fn read_full_message(&mut self) -> Result<String, String> {
        let mut msg_bytes: Vec<u8> = Vec::new();
        let mut collecting = false;

        loop {
            let hdr = self.read_exact_bytes(2).await?;
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0f;
            let masked = (hdr[1] & 0x80) != 0;
            let len7 = (hdr[1] & 0x7f) as u64;

            let payload_len: usize = if len7 < 126 {
                len7 as usize
            } else if len7 == 126 {
                let ext = self.read_exact_bytes(2).await?;
                u16::from_be_bytes([ext[0], ext[1]]) as usize
            } else {
                let ext = self.read_exact_bytes(8).await?;
                let len64 = u64::from_be_bytes([
                    ext[0], ext[1], ext[2], ext[3], ext[4], ext[5], ext[6], ext[7],
                ]);
                if len64 > 32 * 1024 * 1024 {
                    return Err("frame WebSocket melebihi batas 32 MB".into());
                }
                len64 as usize
            };

            let mask_key = if masked {
                Some(self.read_exact_bytes(4).await?)
            } else {
                None
            };

            let mut payload = if payload_len > 0 {
                self.read_exact_bytes(payload_len).await?
            } else {
                Vec::new()
            };

            if let Some(m) = mask_key {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= m[i % 4];
                }
            }

            match opcode {
                0x8 => return Err("browser menutup koneksi DevTools".into()),
                0x9 => {
                    self.send_frame(0xA, &payload).await?;
                }
                0xA => {}
                0x1 | 0x2 => {
                    msg_bytes.clear();
                    msg_bytes.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(msg_bytes)
                            .map_err(|e| format!("pesan WS bukan UTF-8 valid: {e}"));
                    }
                    collecting = true;
                }
                0x0 if collecting => {
                    msg_bytes.extend_from_slice(&payload);
                    if fin {
                        return String::from_utf8(msg_bytes)
                            .map_err(|e| format!("pesan WS bukan UTF-8 valid: {e}"));
                    }
                }
                _ => {}
            }
        }
    }
}

fn encode_ws_client_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let len = payload.len();
    let mut out = Vec::with_capacity(len + 14);
    out.push(0x80 | (opcode & 0x0f));
    if len < 126 {
        out.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i % 4]);
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_selector_angka_dan_css() {
        assert_eq!(
            resolve_target_selector("12").unwrap(),
            "[data-anvil-id=\"12\"]"
        );
        assert_eq!(resolve_target_selector("  #btn-login ").unwrap(), "#btn-login");
        assert!(resolve_target_selector("   ").is_err());
    }

    #[test]
    fn base64_encode_standar() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello world"), "aGVsbG8gd29ybGQ=");
    }

    #[test]
    fn ws_client_frame_masking_dan_panjang_16bit() {
        let mask = [0x11, 0x22, 0x33, 0x44];
        let short = encode_ws_client_frame(0x1, b"hi", mask);
        assert_eq!(short[0], 0x81);
        assert_eq!(short[1], 0x82);
        assert_eq!(&short[2..6], &mask);
        assert_eq!(short[6], b'h' ^ 0x11);
        assert_eq!(short[7], b'i' ^ 0x22);

        let big_payload = vec![b'a'; 300];
        let big = encode_ws_client_frame(0x1, &big_payload, mask);
        assert_eq!(big[1], 0x80 | 126);
        assert_eq!(u16::from_be_bytes([big[2], big[3]]), 300);
        assert_eq!(big.len(), 2 + 2 + 4 + 300);
    }

    #[test]
    fn parse_http_chunked_dan_plain() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n[{}]";
        assert_eq!(parse_http_response(plain).unwrap(), "[{}]");

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n[{}]\r\n0\r\n\r\n";
        assert_eq!(parse_http_response(chunked).unwrap(), "[{}]");
    }

    #[test]
    fn browser_ditemukan_di_windows() {
        #[cfg(windows)]
        assert!(find_browser_exe().is_some(), "Chrome/Edge tidak terdeteksi");
    }
}
