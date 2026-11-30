mod http;

use rdr_mcp::McpGateway;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const PROMPT_DIR: &str = "/tmp/rdr_prompts";

/// `--client <name>` / `--client=<name>`, else `LAYA_CLIENT`.
fn client_arg() -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--client" {
            return args.next();
        }
        if let Some(v) = a.strip_prefix("--client=") {
            return Some(v.to_string());
        }
    }
    std::env::var("LAYA_CLIENT").ok().filter(|v| !v.is_empty())
}

/// `--http [ADDR]` / `--http=ADDR`: serve Streamable HTTP instead of stdio.
fn http_arg() -> Option<String> {
    let mut args = std::env::args().skip(1).peekable();
    while let Some(a) = args.next() {
        if a == "--http" {
            return Some(match args.peek() {
                Some(next) if !next.starts_with("--") => next.clone(),
                _ => http::DEFAULT_ADDR.to_string(),
            });
        }
        if let Some(v) = a.strip_prefix("--http=") {
            return Some(v.to_string());
        }
    }
    None
}

/// Prompt channel the proxy writes for this client (see rdr-proxy `prompt_path`).
///
/// OpenCode starts one MCP server per workspace, so its channel is keyed by the
/// canonical workspace directory (the cwd over stdio), sanitised exactly like
/// the proxy does.
pub(crate) fn prompt_channel(client: &str, workspace: Option<&std::path::Path>) -> std::path::PathBuf {
    let dir = std::path::PathBuf::from(PROMPT_DIR);
    match client {
        "opencode" => {
            let cwd = match workspace {
                Some(w) => w.canonicalize().unwrap_or_else(|_| w.to_path_buf()),
                None => std::env::current_dir().and_then(|d| d.canonicalize()).unwrap_or_default(),
            };
            let key: String = cwd
                .to_string_lossy()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
                .collect();
            dir.join(format!("{key}.prompt"))
        }
        // Same characters the proxy allows in `x-rdr-client`. The name comes
        // from a query string over HTTP, so it must not be able to leave the dir.
        _ => {
            let key: String = client.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect();
            dir.join(format!("{}.prompt", if key.is_empty() { "agy" } else { &key }))
        }
    }
}

/// The profile pinned by `~/dotfiles/config/agents/mcp_mode` (`static:<name>`,
/// maintained by `mcp-profile`; override the path with `LAYA_MCP_MODE_FILE`),
/// or `None` for `auto`: `full` with prompt-driven rotation.
pub(crate) fn pinned_profile() -> Option<String> {
    let mode_file = std::env::var("LAYA_MCP_MODE_FILE").unwrap_or_else(|_| {
        format!("{}/dotfiles/config/agents/mcp_mode", std::env::var("HOME").unwrap_or_default())
    });
    let mode = std::fs::read_to_string(mode_file).unwrap_or_else(|_| "auto".into());
    mode.trim().strip_prefix("static:").map(str::to_string)
}

/// OpenCode (Code Mode) and agy get the fixed meta surface: one tools block for
/// the whole session, downstream tools reached via rdr_search_tools. Claude
/// Code defers MCP tools behind its own tool search, so it keeps the category
/// surface.
pub(crate) fn default_meta(client: &str) -> bool {
    matches!(client, "opencode" | "agy")
}

pub(crate) fn ensure_prompt_dir() {
    let _ = std::fs::create_dir_all(PROMPT_DIR);
}

/// Applies the shared MCP mode and this client's prompt channel.
///
/// The mode comes from `~/dotfiles/config/agents/mcp_mode` (maintained by
/// `mcp-profile`; override the path with `LAYA_MCP_MODE_FILE`): `static:<name>`
/// pins one profile, anything else is `full` with prompt-driven rotation.
/// Variables already set in the environment win, so a client config can still
/// pin `LAYA_MCP_PROFILE` or `LAYA_ACTIVE_PROMPT` directly.
fn apply_client_env(client: &str) {
    let set = |k: &str, v: &str| {
        if std::env::var_os(k).is_none() {
            // SAFETY: called before any thread reads the environment.
            unsafe { std::env::set_var(k, v) };
        }
    };
    if std::env::var_os("LAYA_MCP_PROFILE").is_none() {
        match pinned_profile() {
            Some(profile) => set("LAYA_MCP_PROFILE", &profile),
            None => {
                set("LAYA_MCP_PROFILE", "full");
                set("LAYA_MCP_DYNAMIC", "1");
            }
        }
    }
    // `LAYA_MCP_SURFACE=full|meta` overrides the per-client default.
    if default_meta(client) {
        set("LAYA_MCP_SURFACE", "meta");
    }
    set("LAYA_CLIENT", client);
    set("LAYA_ACTIVE_PROMPT", &prompt_channel(client, None).to_string_lossy());
    ensure_prompt_dir();
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().skip(1).any(|a| a == "-h" || a == "--help") {
        println!("Laya MCP server (stdio JSON-RPC)\n");
        println!("Usage: rdr-mcp-server [--client opencode|claude|agy|pi]");
        println!("       rdr-mcp-server --http [ADDR]   (default {})\n", http::DEFAULT_ADDR);
        println!("Reads newline-delimited JSON-RPC on stdin and writes responses on stdout.");
        println!("--client (or LAYA_CLIENT) selects the shared MCP mode and that client's");
        println!("prompt channel under /tmp/rdr_prompts; without it the environment is used as-is.");
        println!("opencode and agy default to LAYA_MCP_SURFACE=meta (fixed tools block plus");
        println!("rdr_search_tools / rdr_describe_tool / rdr_call_tool); set it to override.");
        println!("--http serves Streamable HTTP at http://ADDR/mcp: one process and one set of");
        println!("downstream servers for every harness. Per-client settings come from the URL:");
        println!("  /mcp?client=claude[&surface=meta|full][&profile=pcb][&categories=kicad,rea][&workspace=DIR]");
        println!("Credentials are loaded from the Laya vault and exported into the environment.");
        return Ok(());
    }

    let http_addr = http_arg();
    let client = client_arg();
    if let (Some(c), None) = (&client, &http_addr) {
        apply_client_env(c);
    }

    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(tracing::Level::INFO.into()),
        )
        .init();

    let env = |k: &str| std::env::var(k).unwrap_or_else(|_| "-".into());
    tracing::info!(
        "rdr-mcp-server client={} profile={} dynamic={} prompt={}",
        client.as_deref().unwrap_or("-"),
        env("LAYA_MCP_PROFILE"),
        env("LAYA_MCP_DYNAMIC"),
        env("LAYA_ACTIVE_PROMPT"),
    );

    let creds = rdr_gateway::load_credentials();
    for (k, v) in creds {
        if std::env::var(&k).is_err() {
            unsafe {
                std::env::set_var(k, v);
            }
        }
    }

    if let Some(addr) = http_addr {
        return http::serve(&addr).await;
    }

    // Responses and notifications share one writer. Requests run as their own
    // tasks, so a 45s downstream call does not hold up `ping`, `tools/list`
    // or other calls; JSON-RPC replies are matched by id, not order.
    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
    let gateway = Arc::new(McpGateway::new_with_notifier(out_tx.clone()));
    let _dynamic_watcher = gateway.start_dynamic_watcher();
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            // Empty line: shutdown sentinel, sent after in-flight requests finish.
            if line.is_empty() {
                break;
            }
            if stdout.write_all(line.as_bytes()).await.is_err()
                || stdout.write_all(b"\n").await.is_err()
                || stdout.flush().await.is_err()
            {
                break;
            }
        }
    });

    let mut inflight = tokio::task::JoinSet::new();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let gateway = Arc::clone(&gateway);
        let out = out_tx.clone();
        inflight.spawn(async move {
            if let Some(resp) = gateway.handle_line(&trimmed).await {
                let _ = out.send(resp).await;
            }
        });
    }
    // stdin closed: let in-flight requests reply (a piped batch ends with
    // EOF right after its last request), then flush and exit.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(50), async {
        while inflight.join_next().await.is_some() {}
    })
    .await;
    let _ = out_tx.send(String::new()).await;
    let _ = writer.await;

    Ok(())
}
