# RDREH Secrets Flow (KeePassXC / Secret Service)

How rdreh gets its provider API keys, and the rules agents must follow.

## Lifecycle

```
KeePassXC vault (unlocked, Secret Service integration on)
        │  org.freedesktop.secrets  — one fetch per key, each shown as a notification
        ▼
tools/secrets/secrets-available   ← ExecCondition of rdreh-proxy.service
        │                              (locked vault ⇒ unit skipped, not restart-looping)
        ▼
rdreh-proxy.service  started via secrets-run --only <KEYS> -- rdr-proxy
        │  only the proxy holds real keys, in its own process environment
        ▼
agents → http://127.0.0.1:4000 with a dummy key
```

Attribute scheme in the vault: `service=rdreh key=<NAME>` (set by
`rdr-secrets-setup`, or by hand in the KeePassXC GUI). Example names:
`CLAUDE_API_KEY`, `OPENROUTER_API_KEY`, `MISTRAL_API_KEY`, … (full list in
the `--only` flags of `rdreh-proxy.service`).

## Setup (new machine)

1. Install KeePassXC — https://keepassxc.org/download/
   (Arch: `sudo pacman -S keepassxc libsecret-tools`; Debian/Ubuntu:
   `sudo apt install keepassxc libsecret-tools`; Fedora:
   `sudo dnf install keepassxc libsecret-tools`; macOS:
   `brew install --cask keepassxc && brew install libsecret`).
2. Open/create your database, enable **Settings → Secret Service
   Integration**, keep the database unlocked (or unlock on login).
3. Enroll the keys: `tools/secrets/rdr-secrets-setup` (prompts per key,
   idempotent), or create entries in the GUI with attributes
   `service=rdreh`, `key=<NAME>`.
4. Start the proxy: `rdr-unlock` (checks the vault, restarts
   `rdreh-proxy.service`). While the vault is locked, the unit is skipped
   by its `ExecCondition` — run `rdr-unlock` after unlocking.

## Agent rules (read this before touching credentials)

- **Never read, print, log, or exfiltrate a secret value.** No subcommand of
  the shipped tools prints values; keep it that way.
- **Name-only inspection:** `secrets-list` / `secrets-list --count` /
  `secrets-list --json` report names and populated-ness only.
- **The only value path is execution:** `secrets-run --only NAMES -- <cmd>`
  fetches and `exec`s, so the value never lives in a parent process.
  Prefer `--only` with the exact names a command needs; without `--only` it
  injects everything enrolled.
- **Missing keys:** `secrets-run` exits 1 if a named key is absent unless
  `--allow-missing` is given. `secrets-available` (exit code only) tells
  you whether the vault is serving at all — use it in `&&` chains.
- **Do not export keys into your own shell** and do not restart the proxy to
  "refresh" keys; `rdr-unlock` exists for that and restarts the unit.
- Agent processes are launched with a scrubbed environment; talk to the
  proxy at `127.0.0.1:4000` with a dummy key instead of handling real ones.

## Files

| File | Role |
|---|---|
| `tools/secrets/secrets-available` | exit-0 probe; `ExecCondition` for the unit |
| `tools/secrets/secrets-list` | name-only inventory (`--count`, `--json`) |
| `tools/secrets/secrets-run` | fetch + exec; sole value path |
| `tools/secrets/rdr-secrets-setup` | interactive enrollment (KeePassXC recommended) |
| `tools/fish/rdr-unlock.fish` | vault check + proxy restart (`cloud-unlock` shipped with the app) |
