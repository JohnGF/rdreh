# rdreh

<img src="packaging/rdr.svg" width="96" align="right" alt="rdr icon">

**rdreh** is *herdr* spelled backwards, and the opposite of a herder. The command
is `rdr`.

It is a keyboard-first terminal multiplexer for running and tracking AI coding agents
(Claude Code, OpenCode, Gemini/agy, aider, ...). It is a single Rust binary:
PTY supervisor, vt100 emulation, a ratatui UI and a Unix-socket IPC server.

![Two Claude Code agents working side by side in rdreh, then both finishing](../docs/assets/demo.gif)

rdreh began as a rewrite of `agent-swarm`, a tmux + bash setup, and is now its
own project. agent-swarm continues separately for people who prefer tmux. The
two share the agent hook (`swarm-agent-state`), but nothing else.

- **No prefix for daily moves.** Alt+0..9 workspaces, Shift+Arrows panes, Alt+l layouts, Alt+z zoom.
- **Fixed layouts.** single, dual, tri (60/40 master-stack), quad, rows, and a 5-pane cockpit. Pane geometry is recomputed on every resize, so panes never drift.
- **Agent tracking.** Hooks call `rdr state working|idle`. The status bar shows `Finished: n/m`, finished panes are flagged until you look at them, the terminal title follows the counts, and a KDE/Unity taskbar badge is sent natively over D-Bus.
- **Config-driven.** Everything lives in `~/.config/rdr/config.toml` (`rdr default-config` prints an example).

Website: https://johngf.github.io/rdreh/
[Voice companion for Android and web](voice/README.md)

## Install

```sh
cargo install rdreh           # installs the `rdr` command (or: cargo install --path .)
rdr install                   # desktop entry + icon: KRunner, app menu, taskbar
rdr completions fish > ~/.config/fish/completions/rdr.fish   # also bash, zsh, elvish, powershell
```

The binary is self-contained. `rdr install` writes the embedded `rdr.desktop`
and `rdr.svg` icon into `$XDG_DATA_HOME`, and `rdr uninstall` removes them.
If either path is an existing symlink, `install` replaces the link rather than
writing through it.

### Terminals

`rdr` typed in any terminal (kitty, Ghostty, WezTerm, foot, Alacritty, Konsole,
GNOME Terminal, ...) runs right there. When it starts without a TTY, as from
KRunner or the app menu, or when given `--term`, it opens a new window. It
picks the terminal in this order:

1. `--term`
2. `general.terminal`
3. `$TERMINAL`
4. the first installed of ghostty, kitty, wezterm, foot, alacritty, konsole,
   gnome-terminal, xdg-terminal-exec, xterm

New windows get the app id (WM class) `rdr` where the terminal supports it
(Alacritty, kitty, WezTerm, foot).

KDE Plasma's task manager identifies a window by the file name of its
executable, not its app id. Without a workaround, an rdr window started through
Alacritty is grouped under Alacritty. To prevent this, rdr runs the terminal
from a copy of its binary named `rdr`, kept in `~/.local/share/rdr/identity/`.
On btrfs/xfs the copy is a free reflink. It is refreshed automatically when the
terminal is upgraded, and skipped for script-based terminals. Set
`general.taskbar_identity = false` to launch the terminal directly instead.

After the first `rdr install`, Plasma may need a re-login, or a plasmashell
restart, before the taskbar shows the new icon.

The kitty keyboard protocol is used when the terminal supports it. Elsewhere
rdr falls back to the standard key encoding.

## Usage

```sh
rdr                 # run in this terminal (opens a terminal window when started without a TTY)
rdr --term kitty    # open in a new window of that terminal (--alacritty / --konsole shortcuts)
rdr ~/proj -l tri   # extra workspace for a project; if rdr is already running, adds it there
rdr list            # JSON state of every workspace/pane
rdr counts          # "total busy finished"
rdr state working   # from inside a pane (agent hook)
rdr spawn ~/git/my-project   # start a shell in a new window
rdr spawn ~/git/my-project --executable /usr/bin/gemini --workspace 2
rdr layout quad | notif on | badge off | add <dir> | kill
rdr keys            # cheat sheet
```

### Token usage

```sh
rdr tokens                 # today / last 7 days / all time, per tool, largest first
rdr tokens --watch         # live dashboard, e.g. as a cockpit pane
rdr tokens --json
```

For subscription quota/balance (e.g. the OpenRouter credits laya routes
through), `tools/quota.sh` prints a snapshot; run it as a telemetry pane:

```toml
{ title = "Quota", cmd = "watch -c -n 300 /path/to/rdreh/tools/quota.sh" },
```

Each row shows:
- **total**
- **share** of the window
- **in:** everything the model read, including cache reads and writes
- **out:** generated tokens, including thinking/reasoning
- **hit:** the share of input served from cache

`--json` reports the same figures, plus the raw breakdown (uncached input,
cache read, cache write). The numbers come from each tool's own local records:

| Tool | Source |
| --- | --- |
| Claude Code | `~/.claude/projects/**/*.jsonl` (or `$CLAUDE_CONFIG_DIR`). Streamed duplicates are counted once. |
| OpenCode | `$XDG_DATA_HOME/opencode/opencode.db` |
| agy (Antigravity CLI) | `~/.gemini/antigravity-cli/conversations/*.db`. *Unofficial:* usage is decoded from protobuf metadata and dated by the conversation file's modification time. |
| pi | `~/.pi/agent/sessions/**/*.jsonl`. Replies copied into a forked session are counted once. |

A tool shows up once its data folder exists.

#### Adding another harness

Most agent harnesses log one JSON object per line. Describe the format in
`config.toml` and rdreh counts it, with no code change (Claude Code and pi are
built-in definitions of exactly this):

```toml
[[tokens.jsonl]]
name = "mytool"                      # row label; "claude" or "pi" replaces a built-in
dir = "~/.mytool/sessions"           # searched recursively
ext = "jsonl"                        # default
when = { type = "message", "message.role" = "assistant" }  # lines that count
id = "message.responseId"            # dedup key (a list is joined); omit to count every line
time = "timestamp"                   # RFC 3339, or Unix seconds / milliseconds
input = "message.usage.input"        # a dotted path, or a list of paths to sum
output = "message.usage.output"      # should already include reasoning
cache_read = "message.usage.cacheRead"
cache_write = "message.usage.cacheWrite"
```

A line counts when it matches `when` and has at least one of the usage fields.
Unknown keys are an error, so typos don't silently count nothing.

Only the first scan ever reads the whole history. The scanner's state is cached
in `~/.cache/rdr/tokens.json`, so every later run (and every refresh of
`--watch`) reads only new transcript bytes and changed databases: about 15 ms
instead of a second on a large history. If a transcript is deleted or replaced,
Claude usage is recounted from scratch, so totals always match a fresh scan.
Set `RDR_TOKENS_CACHE=off` to skip the cache, or to a path to move it.

### Sessions

rdreh keeps running when its window closes, like tmux.

| Action | Effect |
| --- | --- |
| `rdr` | Starts the server if needed, then attaches. If it is already running, attaches. |
| `rdr <dir>` | Adds the project to the running server, then attaches. |
| Ctrl+b d, or closing the window | Detaches. Panes, agents, scrollback and layouts keep running. |
| Ctrl+b q, or `rdr kill` | Quits. Every pane ends. The session also ends when its last pane exits. |

- Only one terminal is attached at a time. Attaching from another window takes
  over, and the first window shows "detached".
- The server runs in its own systemd user scope (`rdreh-<session>-<pid>.scope`).
  That way, closing the window, or the KRunner service that launched it, doesn't
  take it down.
- The server logs to `~/.local/state/rdr/<session>.log`.
- Running `rdr` inside an rdreh pane never nests. With folders, it adds them to
  the running server instead.

### Agent hooks

Every pane gets `RDR_PANE`, `RDR_SOCKET` and `RDR_BIN` in its environment, so a
hook only needs this:

```sh
[ -n "$RDR_SOCKET" ] && "$RDR_BIN" state working   # on prompt submit
[ -n "$RDR_SOCKET" ] && "$RDR_BIN" state idle      # on stop
```

Hooks that have the assistant's response or decision can report it with the
idle state so rdreh-voice can read it directly:

```sh
"$RDR_BIN" state idle --reply "$assistant_reply"
"$RDR_BIN" state idle --question "Which file format?" --option CSV --option JSON
```

`rdr tail <pane> --json` includes the report as `agent_reply` alongside the
terminal text. A subsequent state report replaces or clears it.

### Update and resume chats

In KDE, open the contextual menu on the rdreh launcher and choose **Update and
Restore**. Run `rdr install` with the new binary to register the action. To
build your local edits each time you use the action, link the checkout once:

```sh
cargo run --release --offline -- install --update-source .
```

Run this from the source checkout to rebuild and restore rdreh:

```sh
cargo run --release -- update --restart --attach
```

From a pane, the command opens the configured terminal in a new window, runs
the update there, then attaches the restored session. From an outside terminal,
it reuses that terminal. With an already-built rdreh binary, run
`rdr update --restart` from a pane.

Building leaves the current session running. When the server restarts, the
old desktop window closes and the updater attaches in the replacement window.
The restart is refused if agents are working, decisions are pending, a tracked
agent lacks a verified resume command, or pane state changes during the update.
The restart ends live processes, drafts, and terminal scrollback. Registered
chats resume exactly. Use `rdr doctor` or open Agent Center with Alt+a to
check restore readiness. Doctor lists blockers by workspace and pane, including
missing session-hook registration, unavailable executables or history files,
and active work or decisions. Use `rdr update` to preview what will reopen.

Have the agent's session hook register the exact chat in its pane. For a hook
that passes a JSON event containing `session_id` or `sessionId` on stdin, use
`"$RDR_BIN" resume-info codex` with the corresponding harness name. A hook
with a session ID or history path in a variable can pass it explicitly:

```sh
"$RDR_BIN" resume-info claude "$SESSION_ID"
"$RDR_BIN" resume-info aider "$CHAT_HISTORY_FILE"
```

Supported names are `codex`, `claude`, `opencode`, `gemini`, `pi`, and
`aider`. Pi accepts a session ID or an absolute session file path. Give each
Aider pane a separate absolute history file for independent recovery. The
first guarded restart requires a running rdreh version that supports this
feature. An older server can still be upgraded using the manual save, quit,
and restore commands. Use `rdr save --resume 1:2=codex:SESSION_ID` to add an
exact ID to workspace 1, pane 2 while saving from the older server. Repeat
`--resume` for each pane, then use `rdr restore --exact` after quitting.

After a failed restart, use `rdr restore --exact --from <snapshot>` with the
recovery path printed by the updater. Review any live panes before restoring,
since restore can replace them.

If `RDR_PANE` is missing (for example, the agent sanitised its environment),
the server finds the pane by walking the caller's process ancestry. It gets
the caller's PID with `SO_PEERCRED`.

A pane counts as an agent when its foreground process matches
`general.agent_commands`, or when it has reported a state. Claude Code's
version-number process title (`2.1.x`) also counts. Shell panes never count.

## Keys

Agent Center lists panes across workspaces. Use Left/Right or h/l to switch between
All, Needs you, Working, Ready, and Inactive, then Up/Down or j/k and Enter to focus a
pane. Press y in Agent Center to copy the selected pane's working directory.

Set `codex_auto_compact_percent = 85` under `[general]` in the rdreh config
to compact managed Codex sessions after a turn when context usage reaches 85%.
This applies to new Codex processes launched by rdreh (including from Voice)
and workspace panes whose configured command is exactly `codex`. It uses the
Codex CLI's native turn-end compaction in the same session and pane. Agent Center
shows the configured threshold. Use a Codex version that supports
`model_post_turn_compact_threshold_percent`. For Codex started from an interactive
shell or a custom command, set that native option in your Codex configuration.
Leaving the setting out preserves Codex's configuration. Set it to `0` to disable
turn-end compaction for managed launches while retaining Codex's usual auto-compaction.

Run `rdr compact-all` or say “compact all” in Voice to request compaction
across the current rdreh session. It sends `/compact` to Codex panes reporting
idle at an empty prompt and skips busy panes, pending decisions, and agents
whose state or input cannot be verified. The command reports pane IDs so you
can see where it sent the request.
Needs you shows decisions reported by agent hooks. At a recognized prompt
start, rdreh forwards Left to the pane and opens Agent Center if the cursor
stays put. Alt+a opens it directly.

| Keys | Action |
| --- | --- |
| Alt+0..9 | jump to workspace |
| Shift+Arrows | move between panes; Left/Right at the edge wrap workspaces |
| Alt+a | open Agent Center from any pane |
| Alt+y | copy the focused pane's working directory |
| Left at the start of a supported prompt | open Agent Center if the pane cursor stays in place |
| Alt+\` | cycle panes |
| Alt+l | cycle layout: single, dual, tri, quad, rows, cockpit |
| Alt+z | zoom the focused pane |
| Alt+v | copy / view mode (scroll, visual select, yank to clipboard) |
| Alt+= or Alt+r | reset the layout (unzoom) |
| Alt+t / Alt+f / Alt+n | track this workspace / finish scope / notifications |
| Shift+PgUp/PgDn, mouse wheel | scrollback |
| Shift+Enter | sends Meta+Enter (newline in agent prompts) |
| Mouse drag | select and copy text to clipboard inside pane |
| Ctrl+click | open the URL or file under the mouse with `xdg-open`. Relative paths resolve against the pane's working directory; `file.rs:12:3` suffixes are ignored |
| Ctrl+Shift+V | terminal paste. Files copied in a file manager arrive as escaped paths on one line, not `file://` lines (Konsole, kitty, WezTerm) |
| Ctrl+b ? or h | help overlay |
| Ctrl+b w | open Agent Center |
| Ctrl+b g, then h/j/k/l | move to a pane in that direction |
| Ctrl+b g, then [ or ] | jump to the previous or next workspace |
| Ctrl+b m | enter persistent Vim navigation |
| Ctrl+b y | copy the focused pane's working directory |
| Ctrl+b [ or v | enter copy / view mode |
| Ctrl+b ] or p | paste the clipboard from rdr itself; copied files become escaped paths. Use it in terminals that paste nothing for copied files (Alacritty) |
| Ctrl+b d | detach (everything keeps running; `rdr` reattaches) |
| Ctrl+b c / a / n / x / & / , / q | new workspace / add project / add pane / close pane / close workspace / rename / quit |
| Ctrl+b Ctrl+b | send a literal Ctrl+b |

In **Vim navigation**, use `h/j/k/l` for pane focus, `[` and `]` for
workspaces, and `y` to copy the focused pane's path. Press `i` or Esc to
return to typing in the pane. The status bar shows **VIM** while the mode is active.

| Vim navigation keys | Action |
| --- | --- |
| Space or Space ? | show key hints |
| Space w, then - or \| | add a pane in a row or column layout |
| Space w, then d / m / w | close pane / toggle zoom / focus last pane |
| Space Tab, then Tab / [ / ] / l | new / previous / next / last workspace |
| Space f a | filter agents by directory, title, command, or status |

Inside **Copy mode** (`Alt+v` or `Ctrl+b [`):
* `hjkl` or arrows move the cursor; `Ctrl+u`/`Ctrl+d` or `PgUp`/`PgDn` jump half pages; `g`/`G` jump to top/bottom; `0`/`$` jump to start/end of line.
* `v` starts character selection; `V` starts line selection; `Space` starts selection.
* `y` or `Enter` copies selected text to system clipboard (via OSC 52 and `wl-copy`/`xclip`) and exits copy mode.
* `q` or `Esc` cancels copy mode.
* `/` searches literal text within each terminal row. `n` and `N` move to the next and previous match.
* In shells, clicking and dragging with the mouse within a pane also selects and automatically copies to the clipboard upon release.

## Platforms

| Platform | Status |
| --- | --- |
| Linux, KDE Plasma | Tested daily: badge, notifications, own taskbar icon. |
| Linux, other desktops / tiling WMs / SSH | Core works anywhere. Notifications need a freedesktop notification daemon; the taskbar badge needs a dock that supports it (e.g. Ubuntu Dock). Missing pieces are skipped silently. Works without systemd. |
| macOS | Not yet supported (agent detection reads `/proc`). See [TODO.md](TODO.md). |
| Windows | Use WSL2. A native PowerShell / Windows Terminal port is planned in [TODO.md](TODO.md). |

## Testing

```sh
cargo test                 # unit + end-to-end
cargo test --test e2e      # end-to-end only (~3.5 s)
```

- **Unit tests** (`src/*`) cover layout geometry and neighbour search, key and
  mouse encoding, config parsing, the terminal-query replies, `/proc` helpers,
  and the IPC wire format.
- **End-to-end tests** (`tests/e2e.rs`) run the real binary inside a PTY. They
  type keystrokes, read the rendered screen through a vt100 parser, and query
  state with `rdr list`.
- Each test gets its own `XDG_RUNTIME_DIR` and session name, so the tests run
  in parallel and never touch a live rdr.
- A pane counts as an agent when its process name matches, so tests copy
  `sleep` to a file named `claude` to create a fake agent.

New features should come with an e2e test that uses the `Harness` helpers:
`send`, `wait_screen`, `wait_until`, `list` and `rdr_ok`.

## Design notes

- Each pane has a blocking reader thread that feeds a `vt100::Parser`, so
  hidden panes stay accurate. Redraw requests are coalesced, and frames are
  capped at about 120 fps.
- Fresh shell panes start clean (`clear_on_start`). Once startup output has
  been quiet for 300 ms, rdr sends Ctrl+L, which shells handle by clearing the
  screen and redrawing the prompt, and drops the scrollback. Nothing goes into
  shell history. The clear is skipped if you've already typed, and command
  panes are never cleared.
- rdr answers device queries that vt100 ignores: DA1/DA2, DSR cursor position,
  and OSC 10/11 colours. Without these, fish 4 and some TUIs stall at startup.
- A background server owns every pane; terminals attach to it (see
  [Sessions](#sessions)). Frames are rendered server-side at the attached
  terminal's size, and the client only forwards input and writes output.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
