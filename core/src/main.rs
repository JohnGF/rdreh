mod app;
mod client;
mod clipboard;
mod config;
mod desktop;
mod install;
mod ipc;
mod keys;
mod launcher;
mod layout;
mod links;
mod pane;
mod paste;
mod procinfo;
mod server;
mod tokens;
mod ui;

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand, ValueHint};
use crossterm::terminal;

use crate::config::Config;
use crate::ipc::{AgentReply, Request, ResumeInfo};

#[derive(Parser)]
#[command(
    name = "rdr",
    version,
    about = "rdreh: keyboard-first terminal multiplexer for AI coding agents"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Project folders to open as extra workspaces (sent to the running
    /// instance if one exists).
    #[arg(value_hint = ValueHint::DirPath)]
    dirs: Vec<PathBuf>,
    /// Layout for project workspaces: single, dual, tri, quad, rows.
    #[arg(short, long)]
    layout: Option<String>,
    /// Config file (default: ~/.config/rdr/config.toml).
    #[arg(long, global = true, value_hint = ValueHint::FilePath)]
    config: Option<PathBuf>,
    /// Session name (selects the socket); overrides config and $RDR_SESSION.
    #[arg(long, global = true)]
    session: Option<String>,
    /// Open in a new window of this terminal (e.g. kitty, ghostty, alacritty,
    /// "kitty -1"). Default when started without a TTY: general.terminal,
    /// then $TERMINAL, then the first installed known terminal.
    #[arg(long = "term", value_name = "TERMINAL")]
    term: Option<String>,
    /// Shortcut for --term alacritty.
    #[arg(long, conflicts_with_all = ["konsole", "term"])]
    alacritty: bool,
    /// Shortcut for --term konsole.
    #[arg(long, conflicts_with = "term")]
    konsole: bool,
    /// Always run in the current terminal (never spawn a window).
    #[arg(short = 't', long)]
    terminal: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Report agent state for the calling pane (used by agent hooks).
    State {
        state: String,
        /// Assistant's final response, when reporting idle.
        #[arg(long, conflicts_with = "question")]
        reply: Option<String>,
        /// Decision or question for the user, when reporting idle.
        #[arg(long)]
        question: Option<String>,
        /// A choice label, repeated in display order.
        #[arg(long = "option", requires = "question")]
        options: Vec<String>,
    },
    /// Print JSON describing every workspace and pane.
    List,
    /// Print "total busy finished" agent counts.
    Counts,
    /// Print the window title ("[Finished: n/m] rdreh").
    Title,
    /// Re-sync the taskbar badge, optionally forcing a count.
    SyncBadge { count: Option<i64> },
    /// Desktop notifications: on | off | toggle.
    #[command(alias = "popups")]
    Notif { action: Option<String> },
    /// Taskbar badge: on | off | toggle.
    Badge { action: Option<String> },
    /// Change the active workspace layout (single, dual, tri, quad, rows, cockpit, cycle, zoom, reset).
    Layout { preset: String },
    /// Add a project folder as a new workspace.
    Add {
        #[arg(value_hint = ValueHint::DirPath)]
        dir: PathBuf,
        layout: Option<String>,
    },
    /// Open a shell or executable in a new pane at the given directory.
    Spawn {
        #[arg(value_hint = ValueHint::DirPath)]
        dir: PathBuf,
        #[arg(long, value_hint = ValueHint::ExecutablePath)]
        executable: Option<PathBuf>,
        /// Add to this workspace. Omit to create a new workspace.
        #[arg(long, value_parser = clap::value_parser!(u8).range(0..10))]
        workspace: Option<u8>,
    },
    /// Send text (and optional Enter) to a pane by ID.
    Send {
        pane: u32,
        text: String,
        /// Do not append a trailing Enter (\r).
        #[arg(long)]
        no_enter: bool,
    },
    /// Request compaction in ready Codex panes across the session.
    CompactAll,
    /// Print the last N lines of a pane's output.
    Tail {
        pane: u32,
        #[arg(short = 'n', long, default_value_t = 40)]
        lines: usize,
        /// Return all retained scrollback and the current screen.
        #[arg(long)]
        history: bool,
        #[arg(long)]
        json: bool,
    },
    /// Save the current workspaces and pane directories to disk.
    Save {
        /// Record an exact chat for a pane as WORKSPACE:PANE=HARNESS:LOCATOR. Pane numbers start at 1.
        #[arg(long, value_name = "WORKSPACE:PANE=HARNESS:LOCATOR")]
        resume: Vec<String>,
    },
    /// Register a pane's exact saved conversation. Omit the locator to read a hook event from stdin.
    ResumeInfo { harness: String, locator: Option<String> },
    /// Check whether the current session and its agents can be restored.
    Doctor,
    /// Preview or restart the current session using this binary.
    Update {
        /// Apply the guarded restart. From a pane, reopen rdreh in a new terminal.
        #[arg(long)]
        restart: bool,
        /// Attach this terminal after restoring the workspace.
        #[arg(long, requires = "restart")]
        attach: bool,
        /// Open the desktop update and restore window.
        #[arg(long, conflicts_with = "restart")]
        launcher: bool,
        /// Build this checkout before updating from the desktop launcher.
        #[arg(long, requires = "launcher", value_hint = ValueHint::DirPath)]
        source: Option<PathBuf>,
    },
    /// Restore workspaces and shells from a saved snapshot.
    Restore {
        /// Resume recorded chats, with legacy continue-latest support.
        #[arg(long)]
        agents: bool,
        /// Resume only chats with an exact saved locator.
        #[arg(long, conflicts_with = "agents")]
        exact: bool,
        /// Restore an explicit recovery snapshot.
        #[arg(long)]
        from: Option<PathBuf>,
    },
    /// Shut down the running instance.
    Kill,
    /// Print the key cheat-sheet.
    Keys,
    /// Print an example config file.
    DefaultConfig,
    /// Install the desktop entry and icon (KRunner, app menu, taskbar).
    Install {
        /// Link a local checkout to the desktop Update and Restore action.
        #[arg(long, value_hint = ValueHint::DirPath)]
        update_source: Option<PathBuf>,
        /// Skip refreshing desktop/icon caches.
        #[arg(long)]
        no_refresh: bool,
    },
    /// Remove what `rdr install` put in place.
    Uninstall {
        #[arg(long)]
        no_refresh: bool,
    },
    /// Token usage per agent tool (claude, opencode, agy) for today, 7 days, all time.
    Tokens {
        /// Redraw continuously (for a cockpit pane).
        #[arg(long)]
        watch: bool,
        /// Seconds between refreshes in --watch mode.
        #[arg(long, default_value_t = 10)]
        interval: u64,
        /// Print JSON instead of the dashboard.
        #[arg(long, conflicts_with = "watch")]
        json: bool,
    },
    /// Run the rdreh server in the foreground (normally started by `rdr`).
    #[command(hide = true)]
    Server {
        #[arg(long, default_value_t = 160)]
        cols: u16,
        #[arg(long, default_value_t = 48)]
        rows: u16,
        #[arg(long)]
        layout: Option<String>,
        #[arg(long)]
        restore_file: Option<PathBuf>,
        dirs: Vec<PathBuf>,
    },
    /// Print shell completions (bash, zsh, fish, elvish, powershell).
    Completions { shell: clap_complete::Shell },
}

fn session_name(cli: &Cli, cfg: &Config) -> String {
    cli.session
        .clone()
        .or_else(|| std::env::var("RDR_SESSION").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| cfg.general.session_name.clone())
}

fn client(cli: &Cli, cfg: &Config, cmd: &Cmd) -> Result<()> {
    let socket = ipc::socket_path(&session_name(cli, cfg));
    let action = |a: &Option<String>| a.clone().unwrap_or_else(|| "toggle".into());
    let req = match cmd {
        Cmd::State { state, reply, question, options } => Request::State {
            state: state.clone(),
            pane: std::env::var("RDR_PANE").ok().and_then(|p| p.parse().ok()),
            reply: if let Some(question) = question {
                Some(AgentReply::Decision { question: question.clone(), options: options.clone() })
            } else {
                reply.clone().map(|text| AgentReply::Reply { text })
            },
        },
        Cmd::ResumeInfo { harness, locator } => {
            let locator = match locator {
                Some(locator) => locator.clone(),
                None => {
                    let event: serde_json::Value = serde_json::from_reader(std::io::stdin().lock())
                        .context("reading agent hook event")?;
                    event.get("session_id").or_else(|| event.get("sessionId"))
                        .and_then(serde_json::Value::as_str)
                        .context("hook event has no session ID")?.to_string()
                }
            };
            Request::ResumeInfo {
                pane: std::env::var("RDR_PANE").ok().and_then(|p| p.parse().ok()),
                info: ResumeInfo { harness: harness.clone(), locator },
            }
        }
        Cmd::List => Request::List,
        Cmd::Counts | Cmd::Title => Request::Counts,
        Cmd::SyncBadge { count } => Request::SyncBadge { count: *count },
        Cmd::Notif { action: a } => Request::Notif { action: action(a) },
        Cmd::Badge { action: a } => Request::Badge { action: action(a) },
        Cmd::Layout { preset } => Request::Layout { preset: preset.clone() },
        Cmd::Add { dir, layout } => Request::Add {
            dir: std::fs::canonicalize(dir).unwrap_or_else(|_| dir.clone()).display().to_string(),
            layout: layout.clone(),
        },
        Cmd::Spawn { dir, executable, workspace } => Request::Spawn {
            dir: std::fs::canonicalize(dir)?.to_string_lossy().into_owned(),
            executable: executable.as_ref().map(|path| path.to_string_lossy().into_owned()),
            workspace: *workspace,
        },
        Cmd::CompactAll => Request::CompactAll,
        Cmd::Send { pane, text, no_enter } => Request::Send {
            pane: *pane,
            text: text.clone(),
            enter: !no_enter,
        },
        Cmd::Tail { pane, lines, history, .. } => Request::Tail {
            pane: *pane,
            lines: Some(*lines),
            history: *history,
        },
        Cmd::Kill => Request::Kill,
        Cmd::Save { .. }
        | Cmd::Doctor
        | Cmd::Update { .. }
        | Cmd::Restore { .. }
        | Cmd::Keys
        | Cmd::DefaultConfig
        | Cmd::Install { .. }
        | Cmd::Uninstall { .. }
        | Cmd::Completions { .. }
        | Cmd::Tokens { .. }
        | Cmd::Server { .. } => {
            unreachable!()
        }
    };
    let resp = ipc::request(&socket, &req)?;
    if !resp.ok {
        bail!(resp.message.unwrap_or_else(|| "request failed".into()));
    }
    match (cmd, resp.data) {
        (Cmd::Counts, Some(d)) => println!("{} {} {}", d["total"], d["busy"], d["finished"]),
        (Cmd::Title, Some(d)) => println!("{}", d["title"].as_str().unwrap_or("")),
        (Cmd::Tail { json: false, .. }, Some(d)) => println!("{}", d["text"].as_str().unwrap_or("")),
        (_, Some(d)) => println!("{}", serde_json::to_string_pretty(&d)?),
        (Cmd::State { .. }, None) => {} // hooks want silence
        (_, None) => {
            if let Some(m) = resp.message {
                println!("{m}");
            }
        }
    }
    Ok(())
}

/// Re-exec ourselves inside a new terminal window, detached.
fn launch_window(cli: &Cli, cfg: &Config) -> Result<()> {
    // Our own arguments minus the window-selection ones.
    let mut inner = vec![std::env::current_exe()?.display().to_string(), "--terminal".into()];
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--alacritty" | "--konsole" => {}
            "--term" => {
                args.next();
            }
            _ if a.starts_with("--term=") => {}
            _ => inner.push(a),
        }
    }

    spawn_terminal(cli, cfg, &inner, false)
}

fn spawn_terminal(cli: &Cli, cfg: &Config, inner: &[String], clear_pane_env: bool) -> Result<()> {
    let flag = cli.term.clone().or_else(|| {
        if cli.konsole {
            Some("konsole".into())
        } else if cli.alacritty {
            Some("alacritty".into())
        } else {
            None
        }
    });
    let env_terminal = std::env::var("TERMINAL").ok();
    let base = launcher::resolve(
        flag.as_deref(),
        cfg.general.terminal.as_deref(),
        env_terminal.as_deref(),
        launcher::on_path,
    )
    .context("no terminal found: set general.terminal in the config, $TERMINAL, or pass --term")?;

    let argv = launcher::argv(&base, inner);
    let mut program = PathBuf::from(&argv[0]);
    if cfg.general.taskbar_identity
        && let Some(src) = launcher::find_in_path(&argv[0])
        && let Some(data) = dirs::data_dir()
    {
        match launcher::identity_binary(&src, &data) {
            Ok(Some(copy)) => program = copy,
            Ok(None) => {}
            Err(e) => eprintln!("rdr: taskbar identity unavailable ({e}); using {}", argv[0]),
        }
    }
    let mut cmd = std::process::Command::new(&program);
    cmd.args(&argv[1..]);
    if clear_pane_env {
        cmd.env_remove("RDR_PANE").env_remove("RDR_SOCKET");
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // SAFETY: setsid is async-signal-safe; detaches the window from our session.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().with_context(|| format!("launching {} ({})", argv[0], program.display()))?;
    Ok(())
}

fn parse_layout(l: Option<&str>) -> Result<Option<layout::Layout>> {
    l.map(|l| layout::Layout::parse(l).with_context(|| format!("unknown layout {l:?}"))).transpose()
}

fn is_live(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// Start the server detached from this terminal and wait for its socket.
/// It gets its own systemd scope, so closing the window that started it
/// (or the KRunner service it ran in) does not take it down.
fn start_server(cli: &Cli, session: &str, socket: &Path, restore_file: Option<&Path>) -> Result<()> {
    // Panes are created at this size; a missing or degenerate terminal (0x0)
    // would start them at 1x1, which some programs (watch) never recover from.
    let (cols, rows) = terminal::size().ok().filter(|(c, r)| *c >= 20 && *r >= 5).unwrap_or((160, 48));
    let exe = std::env::current_exe()?;
    let mut args: Vec<OsString> = vec!["--session".into(), session.into()];
    if let Some(c) = &cli.config {
        args.push("--config".into());
        args.push(std::fs::canonicalize(c).unwrap_or_else(|_| c.clone()).into());
    }
    args.extend(["server", "--cols", &cols.to_string(), "--rows", &rows.to_string()].map(OsString::from));
    if let Some(path) = restore_file {
        args.extend([OsString::from("--restore-file"), path.as_os_str().to_owned()]);
    }
    if let Some(l) = &cli.layout {
        args.extend(["--layout".into(), l.into()]);
    }
    for d in &cli.dirs {
        args.push(std::fs::canonicalize(d).unwrap_or_else(|_| d.clone()).into());
    }

    let log_dir = dirs::state_dir().unwrap_or_else(std::env::temp_dir).join("rdr");
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join(format!("{session}.log"));
    let log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)?;

    let runtime = dirs::runtime_dir().unwrap_or_default();
    let use_scope = std::env::var_os("RDR_NO_SCOPE").is_none()
        && launcher::on_path("systemd-run")
        && runtime.join("systemd/private").exists();
    let mut cmd = if use_scope {
        let unit: String = session.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let mut c = std::process::Command::new("systemd-run");
        c.args(["--user", "--scope", "--quiet", "--collect"])
            .arg(format!("--unit=rdreh-{unit}-{}", std::process::id()))
            .arg("--")
            .arg(&exe);
        c
    } else {
        std::process::Command::new(&exe)
    };
    cmd.args(&args)
        .env_remove("RDR_PANE")
        .env_remove("RDR_SOCKET")
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe; the server leaves our session.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("starting the rdreh server")?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        if is_live(socket) {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            let tail = std::fs::read_to_string(&log_path).unwrap_or_default();
            let tail: Vec<&str> = tail.lines().rev().take(8).collect();
            bail!(
                "rdreh server exited ({status}). Log {}:\n{}",
                log_path.display(),
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("rdreh server did not come up; see {}", log_path.display())
}

fn add_dirs(cli: &Cli, socket: &Path) -> Result<()> {
    for d in &cli.dirs {
        let dir = std::fs::canonicalize(d).unwrap_or_else(|_| d.clone());
        let req = Request::Add { dir: dir.display().to_string(), layout: cli.layout.clone() };
        let r = ipc::request(socket, &req)?;
        if !r.ok {
            bail!(r.message.unwrap_or_else(|| "add failed".into()));
        }
        println!("{}", r.message.unwrap_or_default());
    }
    Ok(())
}

/// "2 working · 1 done / 4 agents" from the running swarm, if reachable.
fn swarm_line(cli: &Cli, cfg: &Config) -> Option<String> {
    let resp = ipc::request(&ipc::socket_path(&session_name(cli, cfg)), &Request::Counts).ok()?;
    let d = resp.data?;
    let (total, busy, done) = (d["total"].as_u64()?, d["busy"].as_u64()?, d["finished"].as_u64()?);
    Some(if total == 0 {
        "swarm: standby".into()
    } else {
        format!("swarm: {busy} working · {done} done / {total}")
    })
}

fn run_tokens(cli: &Cli, cfg: &Config, watch: bool, interval: u64, json: bool) -> Result<()> {
    let mut scanner = tokens::Scanner::with_cache(tokens::Sources::detect(&cfg.tokens), tokens::default_cache_path());
    if watch {
        // The first scan reads every transcript (seconds on a large history).
        print!("\x1b[?25l\x1b[H\x1b[2J \x1b[1;36mrdreh · tokens\x1b[0m  \x1b[2mscanning agent history…\x1b[0m");
        std::io::stdout().flush()?;
    }
    scanner.refresh();
    if json {
        println!("{}", serde_json::to_string_pretty(&tokens::summary_json(&scanner, tokens::now_ms()))?);
        return Ok(());
    }
    let width = || terminal::size().map(|(w, _)| usize::from(w)).unwrap_or(80);
    if !watch {
        print!("{}", tokens::render(&scanner, tokens::now_ms(), width(), swarm_line(cli, cfg).as_deref()));
        return Ok(());
    }
    let mut out = std::io::stdout();
    loop {
        let frame = tokens::render(&scanner, tokens::now_ms(), width(), swarm_line(cli, cfg).as_deref());
        write!(out, "\x1b[?25l\x1b[H\x1b[2J{frame}")?;
        out.flush()?;
        std::thread::sleep(Duration::from_secs(interval.max(1)));
        scanner.refresh();
    }
}

const EXAMPLE_CONFIG: &str = include_str!("../config.example.toml");

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(cli.config.as_deref())?;

    match &cli.cmd {
        Some(Cmd::Keys) => {
            println!("{}", ui::HELP);
            return Ok(());
        }
        Some(Cmd::DefaultConfig) => {
            print!("{EXAMPLE_CONFIG}");
            return Ok(());
        }
        Some(Cmd::Install { no_refresh, update_source }) => {
            for p in install::install(!no_refresh, update_source.as_deref())? {
                println!("installed {}", p.display());
            }
            return Ok(());
        }
        Some(Cmd::Uninstall { no_refresh }) => {
            for p in install::uninstall(!no_refresh)? {
                println!("removed {}", p.display());
            }
            return Ok(());
        }
        Some(Cmd::Tokens { watch, interval, json }) => {
            return run_tokens(&cli, &cfg, *watch, *interval, *json);
        }
        Some(Cmd::Server { cols, rows, layout, dirs, restore_file }) => {
            let restore = restore_file.as_ref().map(|path| -> Result<_> {
                let snap = serde_json::from_slice(&std::fs::read(path)?)?;
                Ok(build_restore_workspaces(snap, &cfg, true, true))
            }).transpose()?;
            let args = server::ServerArgs {
                cols: *cols,
                rows: *rows,
                dirs: dirs.clone(),
                layout: parse_layout(layout.as_deref())?,
                restore,
            };
            let session = session_name(&cli, &cfg);
            let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
            return rt.block_on(server::run(cfg, session, args));
        }
        Some(Cmd::Save { resume }) => {
            return save_session(&cli, &cfg, resume);
        }
        Some(Cmd::Doctor) => return update_session(&cli, &cfg, false, false, true),
        Some(Cmd::Update { restart, attach, launcher, source }) => {
            if *launcher {
                anyhow::ensure!(!cli.terminal, "the desktop updater needs a separate terminal");
                return launch_update_window(&cli, &cfg, &session_name(&cli, &cfg), source.as_deref());
            }
            return update_session(&cli, &cfg, *restart, *attach, false);
        }
        Some(Cmd::Restore { agents, exact, from }) => {
            return restore_session(&cli, &cfg, *agents, *exact, from.as_deref());
        }
        Some(Cmd::Completions { shell }) => {
            clap_complete::generate(*shell, &mut Cli::command(), "rdr", &mut std::io::stdout());
            return Ok(());
        }
        Some(cmd) => return client(&cli, &cfg, cmd),
        None => {}
    }

    let session = session_name(&cli, &cfg);
    let socket = ipc::socket_path(&session);

    // Inside an rdreh pane: never nest. Folders go to the running server.
    if let Ok(pane) = std::env::var("RDR_PANE") {
        if !cli.dirs.is_empty() && is_live(&socket) {
            return add_dirs(&cli, &socket);
        }
        bail!("already inside rdreh (pane {pane}). Use Ctrl+b c for a new workspace, or `rdr <dir>` to add a project.");
    }

    // Started from KRunner/.desktop (no TTY) or asked explicitly: open a
    // window running `rdr --terminal`, which attaches (or starts) the server.
    let want_window = cli.term.is_some()
        || cli.alacritty
        || cli.konsole
        || (!cli.terminal && !std::io::stdin().is_terminal());
    if want_window {
        return launch_window(&cli, &cfg);
    }

    if is_live(&socket) {
        add_dirs(&cli, &socket)?;
    } else {
        start_server(&cli, &session, &socket, None)?;
    }
    if !std::io::stdin().is_terminal() {
        if cli.dirs.is_empty() {
            bail!("attaching needs a terminal: run `rdr` from one (the server is running)");
        }
        return Ok(()); // e.g. `rdr -t <dir>` from a script: folders added, nothing to attach
    }

    attach_terminal(&socket)
}

fn attach_terminal(socket: &Path) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    match rt.block_on(client::attach(socket))? {
        client::End::Detached => println!("[detached from rdreh: run `rdr` to reattach]"),
        client::End::Exited => println!("[rdreh exited]"),
        client::End::Lost => {}
    }
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedSession {
    version: u32,
    session: String,
    workspaces: Vec<SavedWorkspace>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedWorkspace {
    index: u8,
    name: String,
    layout: String,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    focus: usize,
    #[serde(default)]
    zoomed: bool,
    #[serde(default)]
    tracked: Option<bool>,
    panes: Vec<SavedPane>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedPane {
    cwd: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    agent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume: Option<ResumeInfo>,
}

fn snapshot_path(session: &str) -> PathBuf {
    let base = dirs::state_dir().unwrap_or_else(std::env::temp_dir).join("rdr").join("sessions");
    let safe: String = session
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    base.join(format!("{safe}.json"))
}

/// Allowlisted resume commands for known coding agents (never executes arbitrary saved commands).
fn resume_cmd_for(command: &str) -> Option<&'static str> {
    match command.trim() {
        "agy" => Some("agy --continue"),
        "claude" => Some("claude --continue"),
        "codex" => Some("codex resume --last"),
        "opencode" => Some("opencode -c"),
        _ => None,
    }
}

fn live_session(socket: &Path) -> Result<serde_json::Value> {
    let resp = ipc::request(socket, &Request::List)?;
    if !resp.ok {
        bail!(resp.message.unwrap_or_else(|| "list failed".into()));
    }
    resp.data.context("missing list data")
}

fn snapshot_session(session: String, data: &serde_json::Value) -> SavedSession {
    let mut workspaces = Vec::new();
    if let Some(arr) = data["workspaces"].as_array() {
        for ws in arr {
            let index = ws["index"].as_u64().unwrap_or(1) as u8;
            let name = ws["name"].as_str().unwrap_or("ws").to_string();
            let layout = ws["layout"].as_str().unwrap_or("quad").to_string();
            let active = ws["active"].as_bool().unwrap_or(false);
            let mut panes = Vec::new();
            if let Some(parr) = ws["panes"].as_array() {
                for p in parr {
                    panes.push(SavedPane {
                        cwd: p["cwd"].as_str().unwrap_or("").to_string(),
                        command: p["command"].as_str().unwrap_or("").to_string(),
                        title: p["title"].as_str().map(str::to_string),
                        agent: p["agent"].as_bool().unwrap_or(false),
                        resume: serde_json::from_value(p["resume"].clone()).ok().flatten(),
                    });
                }
            }
            let focus = ws["panes"].as_array().and_then(|panes| {
                panes.iter().position(|p| p["focused"].as_bool() == Some(true))
            }).unwrap_or_default();
            let zoomed = ws["zoomed"].as_bool().unwrap_or(false);
            let tracked = ws["tracked"].as_bool();
            workspaces.push(SavedWorkspace { index, name, layout, active, focus, zoomed, tracked, panes });
        }
    }
    SavedSession { version: 1, session, workspaces }
}

fn write_snapshot(path: &Path, snap: &SavedSession) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(snap)?;
    let staging = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&staging)?;
    let result = (|| -> Result<()> {
        file.write_all(&json)?;
        file.sync_all()?;
        std::fs::rename(&staging, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(staging);
    }
    result
}

fn set_snapshot_resume(snap: &mut SavedSession, spec: &str) -> Result<()> {
    let (target, info) = spec.split_once('=').context("expected WORKSPACE:PANE=HARNESS:LOCATOR")?;
    let (workspace, pane) = target.split_once(':').context("expected WORKSPACE:PANE")?;
    let (harness, locator) = info.split_once(':').context("expected HARNESS:LOCATOR")?;
    let workspace: u8 = workspace.parse().context("invalid workspace number")?;
    let pane = pane.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).context("invalid pane number")?;
    let saved = snap.workspaces.iter_mut().find(|ws| ws.index == workspace)
        .and_then(|ws| ws.panes.get_mut(pane))
        .with_context(|| format!("unknown workspace/pane {target}"))?;
    let info = ResumeInfo { harness: harness.into(), locator: locator.into() };
    if info.command().is_none() {
        bail!("invalid resume locator for {harness}");
    }
    saved.agent = true;
    saved.resume = Some(info);
    Ok(())
}

fn save_session(cli: &Cli, cfg: &Config, resumes: &[String]) -> Result<()> {
    let session = session_name(cli, cfg);
    let data = live_session(&ipc::socket_path(&session))?;
    let path = snapshot_path(&session);
    let mut snap = snapshot_session(session, &data);
    for resume in resumes {
        set_snapshot_resume(&mut snap, resume)?;
    }
    write_snapshot(&path, &snap)?;
    println!("saved {} workspaces to {}", snap.workspaces.len(), path.display());
    Ok(())
}

fn launch_update_window(cli: &Cli, cfg: &Config, session: &str, source: Option<&Path>) -> Result<()> {
    // Keep the terminal open on refusal so the user can read the reason.
    let mut inner = vec![
        "/bin/sh".into(),
        "-c".into(),
        r#""$@" || { printf '\nPress Enter to close. '; read -r answer; }"#.into(),
        "rdreh-update".into(),
    ];
    if let Some(source) = source {
        let manifest = source.canonicalize()?.join("Cargo.toml");
        anyhow::ensure!(manifest.is_file(), "no Cargo.toml in {}", source.display());
        let cargo = launcher::find_in_path("cargo")
            .or_else(|| dirs::home_dir().map(|home| home.join(".cargo/bin/cargo")).filter(|path| path.is_file()))
            .context("cargo is needed to build the update checkout")?;
        inner.extend([
            cargo.to_string_lossy().into_owned(), "run".into(), "--release".into(),
            "--offline".into(), "--manifest-path".into(), manifest.to_string_lossy().into_owned(),
            "--".into(),
        ]);
    } else {
        inner.push(std::env::current_exe()?.to_string_lossy().into_owned());
    }
    inner.extend(["--session".into(), session.into()]);
    if let Some(config) = &cli.config {
        inner.push("--config".into());
        inner.push(std::fs::canonicalize(config)?.to_string_lossy().into_owned());
    }
    inner.extend(["update", "--restart", "--attach"].map(String::from));
    spawn_terminal(cli, cfg, &inner, true)?;
    println!("Opened the rdreh updater in a new terminal.");
    Ok(())
}

fn update_session(cli: &Cli, cfg: &Config, restart: bool, attach: bool, doctor: bool) -> Result<()> {
    let session = session_name(cli, cfg);
    let socket = ipc::socket_path(&session);
    if restart && std::env::var_os("RDR_PANE").is_some() {
        if cli.terminal {
            bail!("updating from a pane needs a separate terminal; omit --terminal");
        }
        return launch_update_window(cli, cfg, &session, None);
    }
    if attach && !std::io::stdin().is_terminal() {
        bail!("update --attach needs a terminal");
    }
    let data = live_session(&socket)?;
    let mut snap = snapshot_session(session.clone(), &data);
    if snap.workspaces.is_empty() || snap.workspaces.iter().all(|ws| ws.panes.is_empty()) {
        bail!("there are no panes to restore");
    }
    if doctor {
        println!("Restore readiness for {session}");
    } else {
        println!("Restart {session} using {}", std::env::current_exe()?.display());
        println!("Live processes, drafts and terminal scrollback will end.");
    }
    let live_workspaces = data["workspaces"].as_array().context("missing workspaces")?;
    let mut missing_directory = false;
    let mut missing_resume = Vec::new();
    let mut busy = false;
    for (ws, live_ws) in snap.workspaces.iter_mut().zip(live_workspaces) {
        let live_panes = live_ws["panes"].as_array().context("missing panes")?;
        for (i, (pane, live)) in ws.panes.iter_mut().zip(live_panes).enumerate() {
            let manual = pane.agent || pane.resume.is_some();
            let resume_issue = pane.resume.as_ref()
                .map_or(Some("no chat registered; check the agent session hook"), ResumeInfo::restore_issue);
            if resume_issue.is_some() {
                pane.resume = None;
            }
            pane.agent = manual;
            let status = if !Path::new(&pane.cwd).is_dir() {
                missing_directory = true;
                "working directory unavailable".to_string()
            } else if let Some(info) = &pane.resume {
                format!("resume exact {} chat", info.harness)
            } else if pane.agent {
                missing_resume.push(format!("{}:{}", ws.index, i + 1));
                format!("{}: {}", pane.command, resume_issue.unwrap_or_default())
            } else if !pane::SHELLS.contains(&pane.command.as_str()) {
                format!("{} will stop; reopen pane", pane.command)
            } else {
                "reopen pane".to_string()
            };
            let activity = match (live["center_status"].as_str(), live["state"].as_str()) {
                (Some("needs_input"), _) => " · needs input",
                (Some("working"), _) | (_, Some("working")) => " · working",
                (None, Some("unknown")) if pane.agent && live["recent_output"].as_bool() == Some(true) => {
                    " · recently active"
                }
                _ if live["needs_input"].as_bool() == Some(true) => " · needs input",
                _ => "",
            };
            busy |= !activity.is_empty();
            println!("  {}:{} / {}  {}  {}{}", ws.index, ws.name, i + 1, pane.cwd, status, activity);
        }
    }
    if doctor {
        if missing_directory || !missing_resume.is_empty() || busy {
            println!("Restore blocked. Resolve the pane issues above before updating.");
        } else {
            println!("Ready to restore. The server will recheck the session before restarting.");
        }
        return Ok(());
    }
    if !restart {
        println!("Run rdr update --restart when ready.");
        return Ok(());
    }
    if missing_directory {
        bail!("a pane working directory is unavailable; resolve it before restarting");
    }
    if !missing_resume.is_empty() {
        bail!(
            "restart requires verified agent resume information for workspace:pane {}",
            missing_resume.join(", ")
        );
    }

    let recovery = snapshot_path(&session);
    let staged = recovery.with_extension(format!("update-{}.json", std::process::id()));
    write_snapshot(&staged, &snap)?;
    let response = ipc::request(&socket, &Request::RestartIfIdle { expected: data })
        .context("requesting guarded restart; the running rdreh may need a one-time manual upgrade")?;
    if !response.ok {
        let reason = response.message.unwrap_or_else(|| "restart refused".into());
        if reason.starts_with("bad request:") {
            bail!(
                "running rdreh does not support guarded restart. No panes were stopped.\n\
                 To attach exact chat IDs on the old server, use rdr save --resume WORKSPACE:PANE=HARNESS:LOCATOR.\n\
                 Once idle, quit rdreh and use rdr restore --exact.\n\
                 Preview snapshot saved to {}",
                staged.display(),
            );
        }
        let _ = std::fs::remove_file(&staged);
        bail!(reason);
    }
    let start = Instant::now();
    while is_live(&socket) {
        if start.elapsed() >= Duration::from_secs(10) {
            bail!("rdreh did not stop; recovery snapshot: {}", staged.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    start_server(cli, &session, &socket, Some(&staged))
        .with_context(|| format!("restart failed; recovery snapshot: {}", staged.display()))?;
    let restored = live_session(&socket)?;
    let restored = snapshot_session(session, &restored);
    let pane_count = |snap: &SavedSession| snap.workspaces.iter().map(|ws| ws.panes.len()).sum::<usize>();
    if pane_count(&restored) != pane_count(&snap) {
        bail!("rdreh restarted but some panes could not be reopened; recovery snapshot: {}", staged.display());
    }
    std::fs::rename(&staged, &recovery)?;
    println!("rdreh restarted. Recovery snapshot: {}", recovery.display());
    if attach {
        attach_terminal(&socket)?;
    } else {
        println!("Run rdr to attach.");
    }
    Ok(())
}

fn build_restore_workspaces(snap: SavedSession, cfg: &Config, agents: bool, only_exact: bool) -> Vec<ipc::RestoreWorkspace> {
    snap.workspaces
        .into_iter()
        .map(|ws| {
            let wc = cfg
                .workspaces
                .get(&ws.index.to_string())
                .filter(|wc| wc.name.as_deref().is_none_or(|n| n == ws.name));
            ipc::RestoreWorkspace {
                index: ws.index,
                name: ws.name,
                layout: ws.layout,
                active: ws.active,
                focus: ws.focus,
                zoomed: ws.zoomed,
                tracked: ws.tracked,
                panes: ws
                    .panes
                    .into_iter()
                    .enumerate()
                    .map(|(i, p)| {
                        let resume = p.resume.filter(|info| agents && info.command().is_some());
                        let agent_cmd = resume.as_ref().and_then(ResumeInfo::command).or_else(|| {
                            (agents && !only_exact).then(|| resume_cmd_for(&p.command)).flatten().map(str::to_string)
                        });
                        let (cmd, hold) = if let Some(cmd) = agent_cmd {
                            (Some(cmd), Some(true))
                        } else if only_exact && p.agent {
                            (None, None)
                        } else if let Some(wc) = wc {
                            if let Some(pc) = wc.panes.get(i) {
                                (pc.cmd.clone(), Some(pc.hold))
                            } else if wc.panes.is_empty() && wc.cmd.is_some() {
                                (wc.cmd.clone(), Some(true))
                            } else {
                                (None, None)
                            }
                        } else {
                            (None, None)
                        };
                        ipc::RestorePane { cwd: p.cwd, cmd, hold, title: p.title, resume }
                    })
                    .collect(),
            }
        })
        .collect()
}

fn restore_session(cli: &Cli, cfg: &Config, agents: bool, exact: bool, from: Option<&Path>) -> Result<()> {
    let session = session_name(cli, cfg);
    let path = from.map(Path::to_path_buf).unwrap_or_else(|| snapshot_path(&session));
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("no saved session at {} (run `rdr save` first)", path.display()))?;
    let snap: SavedSession = serde_json::from_str(&raw)?;
    let workspaces = build_restore_workspaces(snap, cfg, agents || exact, exact);

    let socket = ipc::socket_path(&session);
    if !is_live(&socket) {
        start_server(cli, &session, &socket, None)?;
    }
    let resp = ipc::request(&socket, &Request::Restore { workspaces, replace: true })?;
    if !resp.ok {
        bail!(resp.message.unwrap_or_else(|| "restore failed".into()));
    }
    if let Some(m) = resp.message {
        println!("{m}");
    }
    if std::io::stdin().is_terminal() {
        attach_terminal(&socket)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_attach_requires_restart() {
        assert!(Cli::try_parse_from(["rdr", "update", "--attach"]).is_err());
        let cli = Cli::try_parse_from(["rdr", "update", "--restart", "--attach"]).unwrap();
        assert!(matches!(cli.cmd, Some(Cmd::Update { restart: true, attach: true, .. })));
    }

    #[test]
    fn restore_preserves_configured_pane_commands() {
        let cfg: Config = toml::from_str(
            r#"
[workspaces.0]
name = "telemetry"
layout = "cockpit"
tracked = false
panes = [
  { title = "Logs", cmd = "journalctl -f" },
  { title = "Shell", cmd = "fish", hold = false },
]

[workspaces.1]
name = "agents"
layout = "quad"
count = 2
"#,
        )
        .unwrap();

        let snap = SavedSession {
            version: 1,
            session: "rdr".into(),
            workspaces: vec![
                SavedWorkspace {
                    index: 0,
                    name: "telemetry".into(),
                    layout: "cockpit".into(),
                    active: false,
                    focus: 0,
                    zoomed: false,
                    tracked: None,
                    panes: vec![
                        SavedPane {
                            cwd: "/home/john".into(),
                            command: "journalctl".into(),
                            title: Some("Logs".into()),
                            agent: false,
                            resume: None,
                        },
                        SavedPane {
                            cwd: "/home/john".into(),
                            command: "fish".into(),
                            title: Some("Shell".into()),
                            agent: false,
                            resume: None,
                        },
                    ],
                },
                SavedWorkspace {
                    index: 1,
                    name: "agents".into(),
                    layout: "quad".into(),
                    active: true,
                    focus: 0,
                    zoomed: false,
                    tracked: None,
                    panes: vec![SavedPane {
                        cwd: "/home/john/git".into(),
                        command: "claude".into(),
                        title: Some("claude".into()),
                        agent: true,
                        resume: None,
                    }],
                },
            ],
        };

        let restored = build_restore_workspaces(snap, &cfg, false, false);
        assert_eq!(restored[0].panes[0].cmd.as_deref(), Some("journalctl -f"));
        assert_eq!(restored[0].panes[0].hold, Some(true));
        assert_eq!(restored[0].panes[1].cmd.as_deref(), Some("fish"));
        assert_eq!(restored[0].panes[1].hold, Some(false));
        assert_eq!(restored[1].panes[0].cmd, None);

        assert_eq!(resume_cmd_for("agy"), Some("agy --continue"));
        assert_eq!(resume_cmd_for("claude"), Some("claude --continue"));
    }
}
    #[test]
    fn exact_restore_keeps_two_chats_in_the_same_directory_distinct() {
        let data = serde_json::json!({
            "workspaces": [{
                "index": 1, "name": "agents", "layout": "dual", "active": true,
                "panes": [
                    {"cwd": "/project", "command": "codex", "agent": true,
                     "resume": {"harness": "codex", "locator": "chat-a"}},
                    {"cwd": "/project", "command": "codex", "agent": true, "focused": true,
                     "resume": {"harness": "codex", "locator": "chat-b"}},
                    {"cwd": "/project", "command": "codex", "agent": true}
                ]
            }]
        });
        let mut snapshot = snapshot_session("test".into(), &data);
        assert!(set_snapshot_resume(&mut snapshot, "1:0=codex:invalid").is_err());
        set_snapshot_resume(&mut snapshot, "1:2=codex:exact-manual-id").unwrap();
        let restored = build_restore_workspaces(snapshot, &Config::default(), true, true);
        let workspace = &restored[0];
        assert_eq!(workspace.focus, 1);
        assert_eq!(workspace.panes[0].cmd.as_deref(), Some("codex resume 'chat-a'"));
        assert_eq!(workspace.panes[1].cmd.as_deref(), Some("codex resume 'exact-manual-id'"));
        assert!(workspace.panes[2].cmd.is_none());
        assert!(ResumeInfo { harness: "codex".into(), locator: "--last".into() }.command().is_none());
        assert_eq!(
            ResumeInfo { harness: "aider".into(), locator: "/tmp/O'Brien/chat.md".into() }.command().as_deref(),
            Some("aider --restore-chat-history --chat-history-file '/tmp/O'\\''Brien/chat.md'"),
        );
    }
