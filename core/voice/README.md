# rdreh-voice

Minimal zero-dependency voice, TTS, and notification PWA companion for [rdreh](https://github.com/JohnGF/rdreh).

## Install

```sh
# From the rdreh repository root
uv tool install ./voice
```

Or run directly from a local checkout:

```fish
python3 voice/server.py --host 127.0.0.1 --port 8765
```

### Systemd user service

A unit template is provided at [systemd/rdreh-voice.service](systemd/rdreh-voice.service):

```sh
mkdir -p ~/.config/systemd/user
cp voice/systemd/rdreh-voice.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now rdreh-voice
```

## Run

```fish
python3 voice/server.py --host 127.0.0.1 --port 8765
```

To access from your phone over WireGuard (`wg0` at `10.0.0.100`):

```fish
env RDR_VOICE_TOKEN=mysecret python3 voice/server.py --host 10.0.0.100 --port 8765
```

Then open `http://10.0.0.100:8765/?token=mysecret` on your phone.

For full PWA install, Wake Lock, and browser Notifications (which Android Chrome only enables on `https://` or `localhost`), keep the server on `127.0.0.1` and forward the port over SSH from Termux:

```sh
ssh -N -L 8765:127.0.0.1:8765 john@10.0.0.100
```

Then open `http://localhost:8765` on your phone.

## How Voice & Alerts Work

When an agent finishes a turn (`working` -> `idle`) or when you tap `Read`:

- **Agent replies**: If an rdreh hook reports `rdr state idle --reply ...` or
  `rdr state idle --question ... --option ...`, the bridge reads that report.
  Panes without a report use filtered terminal output.
- **Clean Speech**: Strips ANSI codes, box-drawing, spinners, markdown/path punctuation, and TUI footer chrome (`auto mode on`, `Baked for ...`, `Esc to cancel`, prompt bars) so TTS only reads spoken words.
- **Job Context**: Announces which agent and project/chat finished or needs input (for example, `Agent 1 in rdreh-voice` or `Agent 2 in bci projects, Fix EEG filter`).
- **Questions & Options**: If the agent is asking a question or presenting a numbered menu, it announces `is asking a question` or `needs action` and reads the question plus `Option 1: ... Option 2: ...` so you can reply verbally.
- **Completion Prompt**: When an agent finishes normally, it reads the concluding summary followed by `What are your actions?`.

## Topbar Toggles

- **Auto-Read**: Automatically speaks when an agent transitions from `working` to `idle`.
- **Notify**: Requests browser notification permission and sends a system notification when an agent finishes or needs action.
- **Auto-Send**: Automatically sends the composer text after a short pause in typing/dictation.
- **Wake**: Keeps the phone screen awake via Screen Wake Lock.

## Agent Center

The web and Android dashboards show panes across windows. Filter by **All**,
**Needs you**, **Working**, **Ready**, or **Inactive**. Use **Reply** on a pane
to send a follow-up to that conversation.

## Supported Voice Commands

Spoken numbers (`one` through `ten`) are normalized automatically (e.g. `agent one` -> `agent 1`).

- **Approve / Reject / Control**:
  - `yes to agent 1` / `approve agent 1`
  - `no to agent 2` / `reject agent 2`
  - `cancel agent 1` / `stop agent 1`
  - `enter to agent 1` / `continue agent 1`
- **Read & Status**:
  - `status` / `counts` / `summary`
  - `read agent 1` / `what did agent 1 say`
  - `read decision` / `read options from agent 1` / `what needs my input` reads the current question or choices for the selected or named pane.
  - `which agents need me` reads pending questions and approvals across windows.
  - `read all` / `read finished`
  - `compact all` requests compaction in ready Codex panes across the rdreh session
  - `repeat` / `say again`
  - `tokens` / `token usage`
  - `what changed` / `what changed in agent 1`
- **Switch Views & Directories**:
  - `agent center` / `show agents`
  - `focus agent 1` / `select pane 2`
  - `window 2` / `switch to window 2` selects an existing window for follow-ups in the web app or the current Android voice session.
  - `window 2 rerun the tests` sends to that window's focused pane. `window 2 pane 1: rerun the tests` addresses a specific pane.
  - `list projects` / `list folders in bci projects`
  - `open rdreh voice` reuses a window with a pane in that folder when available. `open project dotfiles quad` creates a window with the requested layout.
  - `ls` lists folders in the selected pane's directory. `ls rdreh` lists folders in rdreh.
  - `window 2 cd rdreh in pane 1` changes a shell pane's directory.
  - `start Gemini in rdreh` opens a new window. `window 2 start Pi in rdreh` adds a pane to window 2.
  - Prefix any command with `window <N>` (e.g. `window 2 read pane 1`).
- **Send Message**:
  - `send to agent 1: <message>` / `tell agent 1 <message>` / `agent 1: <message>`
  - Anything else sends directly to the currently selected pane.

## Tests

```fish
python3 -m unittest discover -s voice -v
```

## Android App

A native Kotlin Android client lives in `voice/android/`, adding:

- **More → Show terminal** opens selectable terminal text for debugging. It
  loads the pane's retained scrollback with current rdreh and bridge builds,
  or up to the latest 500 lines with older builds.
- **New pane** opens a folder picker on the rdreh host, then offers Shell, Codex,
  Claude Code, Gemini, OpenCode, Pi, and Aider. The final step selects a new or
  existing window. Agents must be discoverable on the bridge's PATH or in
  `~/.local/bin`. Use **More → New pane here** to start browsing from a
  pane's current directory. Launching panes requires rdreh's `spawn` command.
- Persistent foreground SSE monitor (`RdrVoiceService`) over WireGuard
- Actionable notifications with **Approve**, **Reject**, and **Reply** (`RemoteInput`)
- Bluetooth SCO headset mic + TTS routing and media-button PTT (`MediaSessionCompat`)
- Quick Settings Tile (`RdrTileService`) and Android Assistant (`android.intent.action.ASSIST`) launch

Build the debug APK:

```fish
cd voice/android
./gradlew assembleDebug
```

Before building a new APK for the updater, increment `voiceVersionCode` and set
`voiceVersionName` in `voice/android/app/build.gradle.kts`. The app shows the installed
version and offers an update when the server APK has a higher build number.
Keep the same signing key so Android can install it over the existing app.
The default server APK is `voice/android/app/build/outputs/apk/debug/app-debug.apk` when running the bridge from source.
For a packaged bridge, set `RDR_VOICE_APK` to the absolute APK path.

The voice filtering and command routing run on the bridge, so the updated
`server.py` is needed for those changes even after installing the APK.
