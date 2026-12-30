//! Server MCP + CLI web di atas axum + serde_json + curl.
//!
//! Jalankan:
//!   mcp_server.exe [--port 8787]                   : server MCP HTTP (POST /mcp)
//!   mcp_server.exe --stdio                         : server MCP lewat stdin/stdout
//!   mcp_server.exe --search <query> [--limit 8]    : cari di web langsung dari CLI (JSON)
//!   mcp_server.exe --fetch <url> [--max-chars N] [--no-links] : ambil halaman dari CLI (JSON)

mod browser;
mod rpc;
mod web;

use axum::{
    Router,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};

fn router() -> Router {
    Router::new()
        .route("/mcp", post(handle_mcp))
        .route("/health", get(health))
        .route("/", get(index))
}

async fn index() -> impl IntoResponse {
    (
        StatusCode::OK,
        axum::http::HeaderMap::new(),
        "MCP server: POST JSON-RPC 2.0 ke /mcp (initialize, tools/list, tools/call)\n",
    )
}

async fn health() -> impl IntoResponse {
    (StatusCode::OK, "ok\n")
}

async fn handle_mcp(body: String) -> impl IntoResponse {
    let (status, payload) = rpc::handle_body(&body).await;
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    match payload {
        Some(v) => (code, axum::Json(v)).into_response(),
        None => code.into_response(),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CliMode {
    Help,
    Stdio,
    Http { port: u16 },
    Search { query: String, limit: usize },
    Fetch {
        url: String,
        max_chars: Option<usize>,
        include_links: bool,
    },
}

fn read_flag_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    if let Some(val) = args[*i].strip_prefix(&format!("{flag}=")) {
        return Ok(val.to_string());
    }
    let next = args
        .get(*i + 1)
        .ok_or_else(|| format!("argumen {flag} membutuhkan nilai"))?;
    *i += 1;
    Ok(next.clone())
}

fn parse_cli(args: &[String]) -> Result<CliMode, String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Ok(CliMode::Help);
    }
    if args.iter().any(|a| a == "--stdio") {
        return Ok(CliMode::Stdio);
    }

    let mut port: u16 = 8787;
    let mut search_query: Option<String> = None;
    let mut limit: usize = 8;
    let mut fetch_url: Option<String> = None;
    let mut max_chars: Option<usize> = None;
    let mut include_links = true;

    let mut i = 1usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--port" || arg.starts_with("--port=") {
            let val = read_flag_value(args, &mut i, "--port")?;
            port = val
                .parse::<u16>()
                .map_err(|_| format!("nomor port tidak valid: '{val}'"))?;
        } else if arg == "--search" {
            let mut parts = Vec::new();
            let first = args
                .get(i + 1)
                .ok_or_else(|| "argumen --search membutuhkan kata kunci".to_string())?;
            parts.push(first.as_str());
            i += 1;
            while let Some(next) = args.get(i + 1) {
                if next.starts_with("--") {
                    break;
                }
                parts.push(next.as_str());
                i += 1;
            }
            search_query = Some(parts.join(" "));
        } else if let Some(q) = arg.strip_prefix("--search=") {
            search_query = Some(q.to_string());
        } else if arg == "--limit" || arg.starts_with("--limit=") {
            let val = read_flag_value(args, &mut i, "--limit")?;
            let n = val
                .parse::<i64>()
                .map_err(|_| format!("nilai --limit tidak valid: '{val}'"))?;
            limit = n.clamp(1, 20) as usize;
        } else if arg == "--fetch" || arg.starts_with("--fetch=") {
            fetch_url = Some(read_flag_value(args, &mut i, "--fetch")?);
        } else if arg == "--fetch-file" || arg.starts_with("--fetch-file=") {
            // Harness run_command menolak argumen berisi URL, jadi URL boleh
            // dibaca dari file (baris pertama yang tidak kosong) sebagai
            // alternatif --fetch.
            let path = read_flag_value(args, &mut i, "--fetch-file")?;
            let content = std::fs::read_to_string(&path)
                .map_err(|e| format!("gagal membaca '{path}': {e}"))?;
            fetch_url = Some(first_nonempty_line(&content)
                .ok_or_else(|| format!("file '{path}' tidak berisi baris non-kosong"))?);
        } else if arg == "--max-chars" || arg.starts_with("--max-chars=") {
            let val = read_flag_value(args, &mut i, "--max-chars")?;
            let n = val
                .parse::<i64>()
                .map_err(|_| format!("nilai --max-chars tidak valid: '{val}'"))?;
            max_chars = Some(n.clamp(500, 200_000) as usize);
        } else if arg == "--no-links" {
            include_links = false;
        } else {
            return Err(format!("argumen tidak dikenal: '{arg}' (pakai --help)"));
        }
        i += 1;
    }

    if let Some(query) = search_query {
        return Ok(CliMode::Search { query, limit });
    }
    if let Some(url) = fetch_url {
        return Ok(CliMode::Fetch {
            url,
            max_chars,
            include_links,
        });
    }
    Ok(CliMode::Http { port })
}

/// Ambil baris pertama yang tidak kosong (sudah di-trim) dari isi file.
fn first_nonempty_line(content: &str) -> Option<String> {
    content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

fn print_help() {
    println!(
        "Penggunaan:\n  mcp_server.exe [--port 8787]                   Server MCP HTTP (POST /mcp)\n  mcp_server.exe --stdio                         Server MCP lewat stdin/stdout\n  mcp_server.exe --search <query> [--limit 8]    Cari di web (output JSON)\n  mcp_server.exe --fetch <url> [--max-chars 16000] [--no-links]  Ambil halaman (output JSON)\n  mcp_server.exe --fetch-file <path> [...]                        Seperti --fetch, URL dibaca dari file"
    );
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = match parse_cli(&args) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    match mode {
        CliMode::Help => print_help(),
        CliMode::Stdio => {
            run_stdio().await;
            let _ = browser::browser_close().await;
        }
        CliMode::Search { query, limit } => match web::web_search(&query, limit).await {
            Ok(v) => println!("{v}"),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        },
        CliMode::Fetch {
            url,
            max_chars,
            include_links,
        } => match web::fetch_url(&url, max_chars, include_links).await {
            Ok(v) => println!("{v}"),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        },
        CliMode::Http { port } => {
            let app = router();
            let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
            let listener = match tokio::net::TcpListener::bind(addr).await {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("gagal bind {addr}: {e}");
                    std::process::exit(1);
                }
            };
            eprintln!("MCP server dengarkan di http://{addr}/mcp  (Ctrl-C untuk berhenti)");
            if let Err(e) = axum::serve(listener, app).await {
                eprintln!("server berhenti: {e}");
                std::process::exit(1);
            }
        }
    }
}

/// Transport stdio: satu pesan JSON per baris.
async fn run_stdio() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut out = tokio::io::stdout();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let line = line.trim().to_string();
                if line.is_empty() {
                    continue;
                }
                if let Some(v) = rpc::handle_body(&line).await.1 {
                    let mut s = v.to_string();
                    s.push('\n');
                    if out.write_all(s.as_bytes()).await.is_err() {
                        break;
                    }
                    let _ = out.flush().await;
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_cli_search_unquoted_dan_fetch() {
        assert_eq!(
            parse_cli(&s(&["app", "--search", "rust", "async", "--limit", "5"])).unwrap(),
            CliMode::Search {
                query: "rust async".into(),
                limit: 5
            }
        );
        assert_eq!(
            parse_cli(&s(&[
                "app",
                "--fetch=https://example.com",
                "--max-chars=2000",
                "--no-links"
            ]))
            .unwrap(),
            CliMode::Fetch {
                url: "https://example.com".into(),
                max_chars: Some(2000),
                include_links: false
            }
        );
        assert_eq!(
            parse_cli(&s(&["app", "--port=9090"])).unwrap(),
            CliMode::Http { port: 9090 }
        );
    }

    #[test]
    fn first_nonempty_line_ambil_baris_pertama_yang_tidak_kosong() {
        assert_eq!(
            first_nonempty_line("  https://a.example  \nhttps://b.example\n"),
            Some("https://a.example".into())
        );
        assert_eq!(
            first_nonempty_line("\n   \n\thttps://c.example\n"),
            Some("https://c.example".into())
        );
        assert_eq!(first_nonempty_line("\n  \n"), None);
        assert_eq!(first_nonempty_line(""), None);
    }

    #[test]
    fn parse_cli_fetch_file_dari_file_sementara() {
        let path = std::env::temp_dir().join(format!(
            "mcp_fetch_file_test_{}.txt",
            std::process::id()
        ));
        // Baris kosong di awal harus dilewati; baris setelah URL diabaikan.
        std::fs::write(&path, "\n  \nhttps://example.com/x\nhttps://lain.example\n")
            .expect("gagal menulis file tes");

        assert_eq!(
            parse_cli(&s(&["app", "--fetch-file", path.to_str().unwrap()])).unwrap(),
            CliMode::Fetch {
                url: "https://example.com/x".into(),
                max_chars: None,
                include_links: true
            }
        );

        // File tidak ada -> error yang jelas.
        let missing = path.with_extension("tidak-ada.txt");
        let err = parse_cli(&s(&["app", "--fetch-file", missing.to_str().unwrap()]))
            .unwrap_err();
        assert!(err.contains("gagal membaca"), "error tak terduga: {err}");

        // File ada tapi tidak berisi baris non-kosong -> error yang jelas.
        std::fs::write(&path, "\n   \n").expect("gagal menulis file tes");
        let err = parse_cli(&s(&["app", "--fetch-file", path.to_str().unwrap()])).unwrap_err();
        assert!(
            err.contains("tidak berisi baris non-kosong"),
            "error tak terduga: {err}"
        );

        std::fs::remove_file(&path).expect("gagal menghapus file tes");
    }
}
