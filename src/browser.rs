//! Kontrol browser headless (Chrome / Edge) lewat Chrome DevTools Protocol (CDP)
//! tanpa dependensi eksternal (HTTP localhost + WebSocket RFC 6455 murni di atas tokio).
//! Mendukung: navigasi SPA, multi-tab (tabs/new_tab/switch_tab/close_tab), cookies & storage,
//! screenshot/PDF, console logs, hover/press_key, aksi interaktif DOM, auto-dismiss dialog JS,
//! network XHR/fetch sniffer, dan oneshot render untuk fallback otomatis.

use std::collections::{BTreeMap, VecDeque};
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
const MAX_ELEMENTS: usize = 65;
const MAX_NET_LOG: usize = 60;
const MAX_CONSOLE_LOG: usize = 60;
const CDP_TIMEOUT: Duration = Duration::from_secs(25);

static PROFILE_SEQ: AtomicU64 = AtomicU64::new(1);
static ARTIFACT_SEQ: AtomicU64 = AtomicU64::new(1);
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

#[derive(Clone, Debug)]
struct ConsoleEntry {
    level: String,
    text: String,
}

#[derive(Clone, Debug)]
struct TabInfo {
    index: usize,
    id: String,
    title: String,
    url: String,
    ws_url: String,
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
    active_target_id: String,
    known_target_ids: Vec<String>,
    ws: WsClient,
    next_id: u64,
    browser_name: String,
    net_log: VecDeque<NetEntry>,
    console_log: VecDeque<ConsoleEntry>,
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
    headers: Option<BTreeMap<String, String>>,
) -> Result<Value, String> {
    let target = normalize_url(url)?;
    if let Some(ref hdrs) = headers {
        for (k, v) in hdrs {
            if k.contains(['\r', '\n', '\0']) || v.contains(['\r', '\n', '\0']) {
                return Err("header mengandung karakter kontrol tidak valid".into());
            }
        }
    }

    let wait_ms = wait_ms.unwrap_or(800).min(10_000);
    let max_chars = max_chars.unwrap_or(DEFAULT_BROWSER_CHARS).clamp(500, 100_000);

    let mut guard = session_lock().lock().await;
    ensure_session(&mut guard).await?;
    let sess = guard.as_mut().unwrap();
    sess.net_log.clear();
    sess.console_log.clear();
    sess.last_dialog = None;

    let mut hdr_map = serde_json::Map::new();
    if let Some(hdrs) = headers {
        for (k, v) in hdrs {
            hdr_map.insert(k, Value::String(v));
        }
    }
    sess.cdp(
        "Network.setExtraHTTPHeaders",
        json!({ "headers": Value::Object(hdr_map) }),
    )
    .await?;

    let nav = sess.cdp("Page.navigate", json!({ "url": target })).await?;
    if let Some(err) = nav.get("errorText").and_then(Value::as_str) {
        if !err.is_empty() {
            return Err(format!("navigasi gagal ({err}) untuk {target}"));
        }
    }

    wait_for_ready(sess, wait_ms).await?;
    let mut snap = capture_snapshot(sess, 0, max_chars).await?;
    snap["browser"] = Value::String(sess.browser_name.clone());
    snap["tab_id"] = Value::String(sess.active_target_id.clone());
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
        "hover" => {
            let target = args
                .target
                .as_deref()
                .ok_or_else(|| "parameter 'target' wajib diisi untuk action='hover'".to_string())?;
            let wait_ms = args.wait_ms.unwrap_or(300).min(10_000);
            do_hover(sess, target, wait_ms).await?;
            capture_snapshot(sess, args.start_char, max_chars).await
        }
        "press_key" => {
            let key = args
                .text
                .as_deref()
                .or(args.target.as_deref())
                .ok_or_else(|| "parameter 'text' atau 'target' (nama tombol, mis. 'Enter'/'Escape'/'Tab') wajib diisi untuk action='press_key'".to_string())?;
            let wait_ms = args.wait_ms.unwrap_or(350).min(10_000);
            do_press_key(sess, key, wait_ms).await?;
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
        "tabs" => do_list_tabs(sess).await,
        "new_tab" => {
            let url = args
                .target
                .as_deref()
                .or(args.text.as_deref())
                .unwrap_or("about:blank");
            let wait_ms = args.wait_ms.unwrap_or(800).min(10_000);
            do_new_tab(sess, url, wait_ms, args.start_char, max_chars).await
        }
        "switch_tab" => {
            let which = args
                .target
                .as_deref()
                .or(args.text.as_deref())
                .ok_or_else(|| "parameter 'target' (nomor index/id/URL tab) wajib diisi untuk action='switch_tab'".to_string())?;
            let wait_ms = args.wait_ms.unwrap_or(200).min(10_000);
            do_switch_tab(sess, which, wait_ms, args.start_char, max_chars).await
        }
        "close_tab" => {
            let res = do_close_tab(
                sess,
                args.target.as_deref().or(args.text.as_deref()),
                args.start_char,
                max_chars,
            )
            .await?;
            if res.get("closed_browser").and_then(Value::as_bool) == Some(true) {
                *guard = None;
            }
            Ok(res)
        }
        "cookies" => {
            do_cookies(
                sess,
                args.target.as_deref(),
                args.text.as_deref(),
                max_chars,
            )
            .await
        }
        "storage" => {
            do_storage(
                sess,
                args.target.as_deref(),
                args.text.as_deref(),
                args.direction.as_deref(),
                max_chars,
            )
            .await
        }
        "screenshot" => {
            let full_page = args
                .direction
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case("full"))
                || args
                    .target
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("full"));
            let custom_path = args.text.as_deref().or_else(|| {
                args.target
                    .as_deref()
                    .filter(|t| !t.eq_ignore_ascii_case("full"))
            });
            do_capture_file(sess, CaptureKind::Png { full_page }, custom_path).await
        }
        "pdf" => {
            let custom_path = args.text.as_deref().or(args.target.as_deref());
            do_capture_file(sess, CaptureKind::Pdf, custom_path).await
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
        "console" => {
            sess.drain_events().await;
            let entries: Vec<Value> = sess
                .console_log
                .iter()
                .map(|e| json!({ "level": e.level, "text": e.text }))
                .collect();
            if args
                .target
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("clear"))
            {
                sess.console_log.clear();
            }
            Ok(json!({
                "count": entries.len(),
                "entries": entries,
            }))
        }
        other => Err(format!(
            "action '{other}' tidak dikenal (pakai click, type, select, hover, press_key, scroll, wait, back, forward, snapshot, tabs, new_tab, switch_tab, close_tab, cookies, storage, screenshot, pdf, network, console, atau close)"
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

async fn do_hover(sess: &mut BrowserSession, target: &str, wait_ms: u64) -> Result<(), String> {
    let selector = resolve_target_selector(target)?;
    let sel_json = serde_json::to_string(&selector).map_err(|e| e.to_string())?;
    let js = format!(
        r#"(() => {{
            const el = document.querySelector({sel_json});
            if (!el) return {{ ok: false, error: "elemen tidak ditemukan: " + {sel_json} }};
            el.scrollIntoView({{ block: "center", inline: "center" }});
            const r = el.getBoundingClientRect();
            const x = r.left + r.width / 2;
            const y = r.top + r.height / 2;
            for (const ev of ["mouseover", "mouseenter", "mousemove"]) {{
                el.dispatchEvent(new MouseEvent(ev, {{ bubbles: true, cancelable: true, clientX: x, clientY: y }}));
            }}
            return {{ ok: true, x, y }};
        }})()"#
    );
    let res = eval_json(sess, &js).await?;
    if res.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = res
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("gagal mengarahkan kursor ke elemen");
        return Err(msg.to_string());
    }
    let x = res.get("x").and_then(Value::as_f64).unwrap_or(0.0);
    let y = res.get("y").and_then(Value::as_f64).unwrap_or(0.0);
    let _ = sess
        .cdp(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": x, "y": y }),
        )
        .await;
    wait_for_ready(sess, wait_ms).await
}

struct KeySpec {
    key: String,
    code: String,
    vk: i64,
    text: Option<String>,
}

fn resolve_key_spec(raw: &str) -> Result<KeySpec, String> {
    let t = raw.trim();
    if t.is_empty() && raw != " " {
        return Err("nama tombol untuk press_key kosong".into());
    }
    let spec = match t.to_ascii_lowercase().as_str() {
        "enter" | "return" => KeySpec {
            key: "Enter".into(),
            code: "Enter".into(),
            vk: 13,
            text: Some("\r".into()),
        },
        "escape" | "esc" => KeySpec {
            key: "Escape".into(),
            code: "Escape".into(),
            vk: 27,
            text: None,
        },
        "tab" => KeySpec {
            key: "Tab".into(),
            code: "Tab".into(),
            vk: 9,
            text: None,
        },
        "backspace" => KeySpec {
            key: "Backspace".into(),
            code: "Backspace".into(),
            vk: 8,
            text: None,
        },
        "delete" | "del" => KeySpec {
            key: "Delete".into(),
            code: "Delete".into(),
            vk: 46,
            text: None,
        },
        "space" => KeySpec {
            key: " ".into(),
            code: "Space".into(),
            vk: 32,
            text: Some(" ".into()),
        },
        "arrowup" | "up" => KeySpec {
            key: "ArrowUp".into(),
            code: "ArrowUp".into(),
            vk: 38,
            text: None,
        },
        "arrowdown" | "down" => KeySpec {
            key: "ArrowDown".into(),
            code: "ArrowDown".into(),
            vk: 40,
            text: None,
        },
        "arrowleft" | "left" => KeySpec {
            key: "ArrowLeft".into(),
            code: "ArrowLeft".into(),
            vk: 37,
            text: None,
        },
        "arrowright" | "right" => KeySpec {
            key: "ArrowRight".into(),
            code: "ArrowRight".into(),
            vk: 39,
            text: None,
        },
        "home" => KeySpec {
            key: "Home".into(),
            code: "Home".into(),
            vk: 36,
            text: None,
        },
        "end" => KeySpec {
            key: "End".into(),
            code: "End".into(),
            vk: 35,
            text: None,
        },
        "pageup" => KeySpec {
            key: "PageUp".into(),
            code: "PageUp".into(),
            vk: 33,
            text: None,
        },
        "pagedown" => KeySpec {
            key: "PageDown".into(),
            code: "PageDown".into(),
            vk: 34,
            text: None,
        },
        _ if raw == " " => KeySpec {
            key: " ".into(),
            code: "Space".into(),
            vk: 32,
            text: Some(" ".into()),
        },
        _ => {
            let mut chars = t.chars();
            let first = chars.next().unwrap();
            if chars.next().is_some() {
                return Err(format!(
                    "tombol '{t}' tidak dikenal (pakai Enter, Escape, Tab, Backspace, Delete, Space, ArrowUp/Down/Left/Right, Home/End, PageUp/PageDown, atau 1 karakter)"
                ));
            }
            let vk = if first.is_ascii() {
                first.to_ascii_uppercase() as i64
            } else {
                0
            };
            let code = if first.is_ascii_alphabetic() {
                format!("Key{}", first.to_ascii_uppercase())
            } else if first.is_ascii_digit() {
                format!("Digit{first}")
            } else {
                String::new()
            };
            KeySpec {
                key: first.to_string(),
                code,
                vk,
                text: Some(first.to_string()),
            }
        }
    };
    Ok(spec)
}

async fn do_press_key(sess: &mut BrowserSession, key_name: &str, wait_ms: u64) -> Result<(), String> {
    let spec = resolve_key_spec(key_name)?;
    sess.cdp(
        "Input.dispatchKeyEvent",
        json!({
            "type": "rawKeyDown",
            "key": spec.key,
            "code": spec.code,
            "windowsVirtualKeyCode": spec.vk,
            "nativeVirtualKeyCode": spec.vk,
        }),
    )
    .await?;
    if let Some(ref ch) = spec.text {
        sess.cdp(
            "Input.dispatchKeyEvent",
            json!({
                "type": "char",
                "text": ch,
                "unmodifiedText": ch,
                "key": spec.key,
                "code": spec.code,
                "windowsVirtualKeyCode": spec.vk,
            }),
        )
        .await?;
    }
    sess.cdp(
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyUp",
            "key": spec.key,
            "code": spec.code,
            "windowsVirtualKeyCode": spec.vk,
            "nativeVirtualKeyCode": spec.vk,
        }),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let _ = sess.switch_to_new_tab_if_opened().await;
    wait_for_ready(sess, wait_ms).await
}

async fn list_tabs(port: u16) -> Result<Vec<TabInfo>, String> {
    let body = http_get_localhost(port, "/json/list").await?;
    let Value::Array(arr) = serde_json::from_str::<Value>(&body).map_err(|e| e.to_string())? else {
        return Err("respons /json/list bukan array".into());
    };
    let mut tabs = Vec::new();
    for item in &arr {
        if item.get("type").and_then(Value::as_str) != Some("page") {
            continue;
        }
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(ws_url) = item.get("webSocketDebuggerUrl").and_then(Value::as_str) else {
            continue;
        };
        let url = item.get("url").and_then(Value::as_str).unwrap_or("");
        if url.starts_with("chrome://") || url.starts_with("devtools://") {
            continue;
        }
        let title = item.get("title").and_then(Value::as_str).unwrap_or("");
        tabs.push(TabInfo {
            index: tabs.len() + 1,
            id: id.to_string(),
            title: title.to_string(),
            url: url.to_string(),
            ws_url: ws_url.to_string(),
        });
    }
    Ok(tabs)
}

fn resolve_tab_match<'a>(tabs: &'a [TabInfo], query: &str) -> Result<&'a TabInfo, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("target tab kosong".into());
    }
    if let Ok(idx) = q.parse::<usize>() {
        if idx >= 1 && idx <= tabs.len() {
            return Ok(&tabs[idx - 1]);
        }
    }
    let q_low = q.to_ascii_lowercase();
    if let Some(exact) = tabs.iter().find(|t| t.id.eq_ignore_ascii_case(q)) {
        return Ok(exact);
    }
    let prefix_matches: Vec<&TabInfo> = tabs
        .iter()
        .filter(|t| t.id.to_ascii_lowercase().starts_with(&q_low))
        .collect();
    if prefix_matches.len() == 1 {
        return Ok(prefix_matches[0]);
    }
    if let Some(sub) = tabs
        .iter()
        .find(|t| t.url.to_ascii_lowercase().contains(&q_low) || t.title.to_ascii_lowercase().contains(&q_low))
    {
        return Ok(sub);
    }
    let valid: Vec<String> = tabs
        .iter()
        .map(|t| format!("[{}] {}", t.index, t.url))
        .collect();
    Err(format!(
        "tab '{q}' tidak ditemukan (tab tersedia: {})",
        valid.join(", ")
    ))
}

fn sort_tabs_by_known_order(tabs: &mut Vec<TabInfo>, known_order: &mut Vec<String>) {
    known_order.retain(|id| tabs.iter().any(|t| &t.id == id));
    for t in &*tabs {
        if !known_order.iter().any(|id| id == &t.id) {
            known_order.push(t.id.clone());
        }
    }
    tabs.sort_by_key(|t| {
        known_order
            .iter()
            .position(|id| id == &t.id)
            .unwrap_or(usize::MAX)
    });
    for (i, t) in tabs.iter_mut().enumerate() {
        t.index = i + 1;
    }
}

async fn list_tabs_ordered(sess: &mut BrowserSession) -> Result<Vec<TabInfo>, String> {
    let mut tabs = list_tabs(sess.debug_port).await?;
    sort_tabs_by_known_order(&mut tabs, &mut sess.known_target_ids);
    Ok(tabs)
}

async fn do_list_tabs(sess: &mut BrowserSession) -> Result<Value, String> {
    let tabs = list_tabs_ordered(sess).await?;
    let list: Vec<Value> = tabs
        .iter()
        .map(|t| {
            json!({
                "index": t.index,
                "id": t.id,
                "active": t.id == sess.active_target_id,
                "title": t.title,
                "url": t.url,
            })
        })
        .collect();
    Ok(json!({
        "count": list.len(),
        "active_target": sess.active_target_id,
        "tabs": list,
    }))
}

async fn do_new_tab(
    sess: &mut BrowserSession,
    raw_url: &str,
    wait_ms: u64,
    start_char: usize,
    max_chars: usize,
) -> Result<Value, String> {
    let target_url = if raw_url.trim().is_empty() || raw_url.trim().eq_ignore_ascii_case("about:blank") {
        "about:blank".to_string()
    } else {
        normalize_url(raw_url)?
    };

    let created = sess
        .cdp("Target.createTarget", json!({ "url": "about:blank" }))
        .await?;
    let tid = created
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Target.createTarget tidak mengembalikan targetId".to_string())?
        .to_string();

    let mut ws_url: Option<String> = None;
    for _ in 0..25 {
        if let Ok(tabs) = list_tabs(sess.debug_port).await {
            if let Some(t) = tabs.into_iter().find(|t| t.id == tid) {
                ws_url = Some(t.ws_url);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    let ws_url = ws_url.ok_or_else(|| format!("timeout menemukan WebSocket untuk tab baru {tid}"))?;

    let _ = sess
        .cdp("Target.activateTarget", json!({ "targetId": tid }))
        .await;
    sess.attach_to_target(&tid, &ws_url).await?;
    sess.last_dialog = None;

    if target_url != "about:blank" {
        let nav = sess
            .cdp("Page.navigate", json!({ "url": target_url }))
            .await?;
        if let Some(err) = nav.get("errorText").and_then(Value::as_str) {
            if !err.is_empty() {
                return Err(format!("navigasi gagal ({err}) untuk {target_url}"));
            }
        }
        wait_for_ready(sess, wait_ms).await?;
    }
    let mut snap = capture_snapshot(sess, start_char, max_chars).await?;
    snap["tab_id"] = Value::String(tid);
    Ok(snap)
}

async fn do_switch_tab(
    sess: &mut BrowserSession,
    which: &str,
    wait_ms: u64,
    start_char: usize,
    max_chars: usize,
) -> Result<Value, String> {
    let tabs = list_tabs_ordered(sess).await?;
    let matched = resolve_tab_match(&tabs, which)?.clone();
    if matched.id != sess.active_target_id {
        let _ = sess
            .cdp("Target.activateTarget", json!({ "targetId": matched.id }))
            .await;
        sess.attach_to_target(&matched.id, &matched.ws_url).await?;
        sess.last_dialog = None;
    }
    if wait_ms > 0 {
        wait_for_ready(sess, wait_ms).await?;
    }
    let mut snap = capture_snapshot(sess, start_char, max_chars).await?;
    snap["tab_id"] = Value::String(matched.id);
    Ok(snap)
}

async fn do_close_tab(
    sess: &mut BrowserSession,
    which: Option<&str>,
    start_char: usize,
    max_chars: usize,
) -> Result<Value, String> {
    let tabs = list_tabs_ordered(sess).await?;
    let target = match which.map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => resolve_tab_match(&tabs, q)?.clone(),
        None => tabs
            .iter()
            .find(|t| t.id == sess.active_target_id)
            .or_else(|| tabs.first())
            .cloned()
            .ok_or_else(|| "tidak ada tab aktif untuk ditutup".to_string())?,
    };

    let remaining: Vec<TabInfo> = tabs.into_iter().filter(|t| t.id != target.id).collect();
    if remaining.is_empty() {
        return Ok(json!({
            "closed_tab": target.id,
            "closed_browser": true,
            "remaining_tabs": 0,
        }));
    }

    if target.id == sess.active_target_id {
        let next = &remaining[0];
        let _ = sess
            .cdp("Target.activateTarget", json!({ "targetId": next.id }))
            .await;
        sess.attach_to_target(&next.id, &next.ws_url).await?;
    }

    sess.cdp("Target.closeTarget", json!({ "targetId": target.id }))
        .await?;
    sess.known_target_ids.retain(|id| id != &target.id);
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut snap = capture_snapshot(sess, start_char, max_chars).await?;
    snap["closed_tab"] = Value::String(target.id);
    snap["tab_id"] = Value::String(sess.active_target_id.clone());
    snap["remaining_tabs"] = json!(remaining.len());
    Ok(snap)
}

fn parse_cookie_input(raw: &str, default_url: &str) -> Result<Value, String> {
    let t = raw.trim();
    if t.starts_with('{') {
        let mut obj: serde_json::Map<String, Value> =
            serde_json::from_str(t).map_err(|e| format!("JSON cookie tidak valid: {e}"))?;
        let name_ok = obj
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !name_ok || !obj.get("value").is_some_and(Value::is_string) {
            return Err("JSON cookie wajib punya field string 'name' dan 'value'".into());
        }
        if !obj.contains_key("url") && !obj.contains_key("domain") && default_url.starts_with("http")
        {
            obj.insert("url".into(), Value::String(default_url.to_string()));
        }
        return Ok(Value::Object(obj));
    }

    let Some((name, val)) = t.split_once('=') else {
        return Err("format cookie harus 'nama=nilai' atau objek JSON cookie".into());
    };
    let name = name.trim();
    if name.is_empty() {
        return Err("nama cookie tidak boleh kosong".into());
    }
    if !default_url.starts_with("http") {
        return Err("buka URL http/https dulu atau sertakan field 'url'/'domain' di JSON cookie".into());
    }
    Ok(json!({
        "name": name,
        "value": val.trim(),
        "url": default_url,
    }))
}

async fn do_cookies(
    sess: &mut BrowserSession,
    target: Option<&str>,
    text: Option<&str>,
    max_chars: usize,
) -> Result<Value, String> {
    let tgt = target.map(str::trim).unwrap_or("");
    if tgt.eq_ignore_ascii_case("clear") {
        sess.cdp("Network.clearBrowserCookies", json!({})).await?;
        return Ok(json!({ "cleared": true }));
    }

    let current_url = eval_json(sess, "location.href || ''")
        .await
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();

    if tgt.eq_ignore_ascii_case("delete") {
        let name = text
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "parameter 'text' (nama cookie) wajib diisi saat target='delete'".to_string())?;
        if !current_url.starts_with("http") {
            return Err("tidak ada URL http/https aktif untuk menghapus cookie".into());
        }
        sess.cdp(
            "Network.deleteCookies",
            json!({ "name": name, "url": current_url }),
        )
        .await?;
        return Ok(json!({ "deleted": name, "url": current_url }));
    }

    if let Some(raw_cookie) = text.map(str::trim).filter(|s| !s.is_empty()) {
        let params = parse_cookie_input(raw_cookie, &current_url)?;
        let res = sess.cdp("Network.setCookie", params).await?;
        let success = res.get("success").and_then(Value::as_bool).unwrap_or(false);
        return Ok(json!({ "set": true, "success": success }));
    }

    let current_host = eval_json(sess, "location.hostname || ''")
        .await
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();

    let all = sess.cdp("Network.getAllCookies", json!({})).await?;
    let filter_low = if tgt.eq_ignore_ascii_case("current") {
        current_host.to_ascii_lowercase()
    } else {
        tgt.to_ascii_lowercase()
    };

    let mut cookies = Vec::new();
    let mut total_matching = 0usize;
    let mut used_chars = 0usize;
    let mut truncated = false;

    if let Some(arr) = all.get("cookies").and_then(Value::as_array) {
        for c in arr {
            let domain = c.get("domain").and_then(Value::as_str).unwrap_or("");
            let name = c.get("name").and_then(Value::as_str).unwrap_or("");
            if !filter_low.is_empty() {
                let d_low = domain.trim_start_matches('.').to_ascii_lowercase();
                let n_low = name.to_ascii_lowercase();
                let host_match = filter_low == d_low || filter_low.ends_with(&format!(".{d_low}"));
                let sub_match = d_low.contains(&filter_low) || n_low.contains(&filter_low);
                if !(host_match || sub_match) {
                    continue;
                }
            }
            total_matching += 1;
            let entry = json!({
                "name": name,
                "value": c.get("value").and_then(Value::as_str).unwrap_or(""),
                "domain": domain,
                "path": c.get("path").and_then(Value::as_str).unwrap_or("/"),
                "httpOnly": c.get("httpOnly").and_then(Value::as_bool).unwrap_or(false),
                "secure": c.get("secure").and_then(Value::as_bool).unwrap_or(false),
                "sameSite": c.get("sameSite"),
                "expires": c.get("expires"),
            });
            let est = entry.to_string().len();
            if !cookies.is_empty() && used_chars + est > max_chars {
                truncated = true;
                continue;
            }
            used_chars += est;
            cookies.push(entry);
        }
    }

    Ok(json!({
        "url": current_url,
        "count": cookies.len(),
        "total_matching": total_matching,
        "truncated": truncated,
        "cookies": cookies,
    }))
}

async fn do_storage(
    sess: &mut BrowserSession,
    target: Option<&str>,
    text: Option<&str>,
    direction: Option<&str>,
    max_chars: usize,
) -> Result<Value, String> {
    let scope = match direction.map(|d| d.trim().to_ascii_lowercase()).as_deref() {
        Some("session") => "session",
        Some("local") => "local",
        _ => "both",
    };
    let tgt = target.map(str::trim).unwrap_or("");
    let tgt_json = serde_json::to_string(tgt).map_err(|e| e.to_string())?;
    let val_json = serde_json::to_string(text.unwrap_or("")).map_err(|e| e.to_string())?;
    let has_text = text.is_some();

    let js = format!(
        r#"(() => {{
            try {{
                const dump = (st) => {{
                    const out = {{}};
                    for (let i = 0; i < st.length; i++) {{
                        const k = st.key(i);
                        out[k] = st.getItem(k);
                    }}
                    return out;
                }};
                const mode = {scope_json};
                const tgt = {tgt_json};
                const val = {val_json};
                const hasText = {has_text};
                const storeObj = mode === "session" ? window.sessionStorage : window.localStorage;
                if (tgt.toLowerCase() === "clear") {{
                    if (mode === "session" || mode === "both") window.sessionStorage.clear();
                    if (mode === "local" || mode === "both") window.localStorage.clear();
                    return {{ cleared: mode, origin: location.origin }};
                }}
                if (tgt.toLowerCase() === "delete" && hasText && val) {{
                    storeObj.removeItem(val);
                    return {{ deleted: val, scope: mode === "session" ? "sessionStorage" : "localStorage", origin: location.origin }};
                }}
                if (tgt && hasText) {{
                    storeObj.setItem(tgt, val);
                    return {{ set: tgt, scope: mode === "session" ? "sessionStorage" : "localStorage", origin: location.origin }};
                }}
                const res = {{ origin: location.origin }};
                if (mode === "local" || mode === "both") res.localStorage = dump(window.localStorage);
                if (mode === "session" || mode === "both") res.sessionStorage = dump(window.sessionStorage);
                return res;
            }} catch (e) {{
                return {{ _err: (e && e.message) ? e.message : String(e) }};
            }}
        }})()"#,
        scope_json = serde_json::to_string(scope).unwrap(),
    );

    let val = eval_json(sess, &js).await?;
    if let Some(err) = val.get("_err").and_then(Value::as_str) {
        return Err(format!("storage tidak dapat diakses pada halaman ini: {err}"));
    }
    let serialized = serde_json::to_string(&val).unwrap_or_else(|_| val.to_string());
    if serialized.chars().count() > max_chars {
        let cut: String = serialized.chars().take(max_chars).collect();
        Ok(json!({
            "truncated": true,
            "preview": format!("{cut}\n[... terpotong pada {max_chars} karakter dari {} ...]", serialized.chars().count()),
        }))
    } else {
        Ok(val)
    }
}

enum CaptureKind {
    Png { full_page: bool },
    Pdf,
}

async fn do_capture_file(
    sess: &mut BrowserSession,
    kind: CaptureKind,
    custom_path: Option<&str>,
) -> Result<Value, String> {
    let (cdp_method, params, fmt, ext) = match kind {
        CaptureKind::Png { full_page } => (
            "Page.captureScreenshot",
            json!({
                "format": "png",
                "fromSurface": true,
                "captureBeyondViewport": full_page,
            }),
            "png",
            "png",
        ),
        CaptureKind::Pdf => (
            "Page.printToPDF",
            json!({
                "printBackground": true,
                "preferCSSPageSize": true,
            }),
            "pdf",
            "pdf",
        ),
    };

    let res = sess.cdp(cdp_method, params).await?;
    let b64 = res
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("CDP {cdp_method} tidak mengembalikan data base64"))?;
    let bytes = base64_decode(b64)?;

    let out_path = match custom_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => {
            let seq = ARTIFACT_SEQ.fetch_add(1, Ordering::Relaxed);
            std::env::temp_dir().join(format!("anvil_{fmt}_{}_{seq}.{ext}", std::process::id()))
        }
    };
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("gagal membuat folder '{}': {e}", parent.display()))?;
    }
    std::fs::write(&out_path, &bytes)
        .map_err(|e| format!("gagal menulis file '{}': {e}", out_path.display()))?;

    let meta = eval_json(
        sess,
        "({ url: location.href || '', title: document.title || '' })",
    )
    .await
    .unwrap_or(Value::Null);

    let mut out = json!({
        "path": out_path.to_string_lossy(),
        "format": fmt,
        "bytes": bytes.len(),
        "url": meta.get("url").and_then(Value::as_str).unwrap_or(""),
        "title": meta.get("title").and_then(Value::as_str).unwrap_or(""),
    });
    if let CaptureKind::Png { full_page } = kind {
        out["full_page"] = Value::Bool(full_page);
    }
    Ok(out)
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
                "a[href], button, input:not([type=hidden]), textarea, select, [role=button], [role=link], [role=textbox], [role=tab], [role=menuitem], [role=checkbox], [role=switch], [contenteditable=true]"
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
                const label = (el.innerText || "").replace(/\s+/g, " ").trim();
                if (label) item.text = label.slice(0, 90);
                if (el instanceof HTMLInputElement && (el.type === "checkbox" || el.type === "radio")) {{
                    item.checked = Boolean(el.checked);
                }} else if ((el instanceof HTMLInputElement || el instanceof HTMLTextAreaElement || el instanceof HTMLSelectElement) && el.type !== "password") {{
                    const val = String(el.value || "").replace(/\s+/g, " ").trim();
                    if (val) item.value = val.slice(0, 60);
                }}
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
            "Runtime.consoleAPICalled" => {
                let level = params
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("log")
                    .to_string();
                let text = params
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|a| {
                                if let Some(v) = a.get("value") {
                                    match v {
                                        Value::String(s) => s.clone(),
                                        other => other.to_string(),
                                    }
                                } else if let Some(d) = a.get("description").and_then(Value::as_str) {
                                    d.to_string()
                                } else {
                                    a.get("type")
                                        .and_then(Value::as_str)
                                        .unwrap_or("?")
                                        .to_string()
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                let trimmed: String = text.chars().take(400).collect();
                if self.console_log.len() >= MAX_CONSOLE_LOG {
                    self.console_log.pop_front();
                }
                self.console_log.push_back(ConsoleEntry {
                    level,
                    text: trimmed,
                });
            }
            "Runtime.exceptionThrown" => {
                let details = params.get("exceptionDetails").unwrap_or(&Value::Null);
                let text = details
                    .get("exception")
                    .and_then(|e| e.get("description").or_else(|| e.get("value")))
                    .and_then(Value::as_str)
                    .or_else(|| details.get("text").and_then(Value::as_str))
                    .unwrap_or("uncaught exception")
                    .chars()
                    .take(400)
                    .collect();
                if self.console_log.len() >= MAX_CONSOLE_LOG {
                    self.console_log.pop_front();
                }
                self.console_log.push_back(ConsoleEntry {
                    level: "exception".into(),
                    text,
                });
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

    async fn attach_to_target(&mut self, tid: &str, ws_url: &str) -> Result<(), String> {
        let new_ws = WsClient::connect_url(ws_url).await?;
        self.ws = new_ws;
        self.active_target_id = tid.to_string();
        if !self.known_target_ids.iter().any(|k| k == tid) {
            self.known_target_ids.push(tid.to_string());
        }
        self.cdp("Page.enable", json!({})).await?;
        self.cdp("Runtime.enable", json!({})).await?;
        let _ = self.cdp("Network.enable", json!({})).await;
        Ok(())
    }

    async fn switch_to_new_tab_if_opened(&mut self) -> Result<bool, String> {
        let tabs = list_tabs(self.debug_port).await?;
        for t in tabs {
            if !self.known_target_ids.iter().any(|k| k == &t.id) {
                self.attach_to_target(&t.id, &t.ws_url).await?;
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
        active_target_id: target_id.clone(),
        known_target_ids: vec![target_id],
        ws,
        next_id: 0,
        browser_name,
        net_log: VecDeque::with_capacity(MAX_NET_LOG),
        console_log: VecDeque::with_capacity(MAX_CONSOLE_LOG),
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

fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for c in s.bytes() {
        if c.is_ascii_whitespace() {
            continue;
        }
        if c == b'=' {
            break;
        }
        let v: u32 = match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a' + 26) as u32,
            b'0'..=b'9' => (c - b'0' + 52) as u32,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(format!("karakter base64 tidak valid: {}", c as char)),
        };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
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
    fn base64_encode_dan_decode_roundtrip() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"hello world"), "aGVsbG8gd29ybGQ=");

        for raw in [b"".as_slice(), b"f", b"fo", b"foo", b"hello world", &[0u8, 255, 137, 80, 78, 71]] {
            let enc = base64_encode(raw);
            assert_eq!(base64_decode(&enc).unwrap(), raw);
        }
        assert_eq!(base64_decode("aGVs\nbG8g d29ybGQ=").unwrap(), b"hello world");
        assert!(base64_decode("invalid$base64").is_err());
    }

    #[test]
    fn resolve_tab_dan_parse_cookie_serta_key_spec() {
        let tabs = vec![
            TabInfo {
                index: 1,
                id: "AAA111".into(),
                title: "Docs Rust".into(),
                url: "https://doc.rust-lang.org/".into(),
                ws_url: "ws://127.0.0.1:1/a".into(),
            },
            TabInfo {
                index: 2,
                id: "BBB222".into(),
                title: "GitHub".into(),
                url: "https://github.com/".into(),
                ws_url: "ws://127.0.0.1:1/b".into(),
            },
        ];
        let mut reversed = vec![
            TabInfo {
                index: 1,
                id: "BBB222".into(),
                title: "GitHub".into(),
                url: "https://github.com/".into(),
                ws_url: "ws://127.0.0.1:1/b".into(),
            },
            TabInfo {
                index: 2,
                id: "AAA111".into(),
                title: "Docs Rust".into(),
                url: "https://doc.rust-lang.org/".into(),
                ws_url: "ws://127.0.0.1:1/a".into(),
            },
        ];
        let mut known = vec!["AAA111".into(), "BBB222".into(), "GONE999".into()];
        sort_tabs_by_known_order(&mut reversed, &mut known);
        assert_eq!(known, vec!["AAA111", "BBB222"]);
        assert_eq!((reversed[0].index, reversed[0].id.as_str()), (1, "AAA111"));
        assert_eq!((reversed[1].index, reversed[1].id.as_str()), (2, "BBB222"));

        assert_eq!(resolve_tab_match(&tabs, "2").unwrap().id, "BBB222");
        assert_eq!(resolve_tab_match(&tabs, "aaa").unwrap().id, "AAA111");
        assert_eq!(resolve_tab_match(&tabs, "github").unwrap().index, 2);
        assert!(resolve_tab_match(&tabs, "tidak-ada").is_err());

        let c1 = parse_cookie_input("sid=abc=123", "https://example.com/app").unwrap();
        assert_eq!(c1["name"], "sid");
        assert_eq!(c1["value"], "abc=123");
        assert_eq!(c1["url"], "https://example.com/app");

        let c2 = parse_cookie_input(
            r#"{"name":"tok","value":"v","domain":".example.com","httpOnly":true}"#,
            "https://example.com/",
        )
        .unwrap();
        assert_eq!(c2["httpOnly"], true);
        assert!(c2.get("url").is_none());
        assert!(parse_cookie_input("=no-name", "https://example.com/").is_err());

        let k_enter = resolve_key_spec("Enter").unwrap();
        assert_eq!(k_enter.vk, 13);
        assert_eq!(k_enter.text.as_deref(), Some("\r"));
        assert_eq!(resolve_key_spec("esc").unwrap().code, "Escape");
        assert_eq!(resolve_key_spec("a").unwrap().code, "KeyA");
        assert!(resolve_key_spec("UnknownKeyName").is_err());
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
