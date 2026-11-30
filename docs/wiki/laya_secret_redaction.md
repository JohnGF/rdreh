# 🔒 Laya Secret Redaction (outbound DLP)

Laya scrubs credentials out of every request **before it leaves the machine** for an LLM provider.
It is one of three layers that keep secrets safe; each covers a leak path the others cannot see:

| Layer | Protects against | Tool |
| :--- | :--- | :--- |
| Storage | Keys sitting in env vars or config files | KeePassXC + `secrets-run --only NAME -- <cmd>` |
| Commit | Secrets getting into git history | gitleaks pre-commit hook (dotfiles `.githooks/pre-commit`) |
| **Outbound to the model** | Secrets in prompts or tool output reaching a provider | **Laya redaction (this page)** |

Using KeePassXC does **not** make redaction redundant: a token you paste into a chat, or a `.env`
an agent `cat`s, never passes through `secrets-run`.

---

## Where it runs

- `crates/laya-gateway/src/security/mod.rs`: patterns and the `RedactPolicy`.
- `crates/laya-gateway/src/routing/mod.rs` (`sanitize_history`, "Layer 0"): applies the policy to
  the outbound JSON payload, once per turn, for every backend in the failover chain.
- Provider error/log messages (e.g. IAedu) always go through `scrub_secrets`, which ignores the
  policy, so logs are scrubbed even when outbound redaction is off.
- The tier shadow log (`~/.local/state/laya/tier_shadow.jsonl`, `apps/laya-proxy/src/tier.rs`)
  stores the raw client prompt, so it is also always scrubbed and created `0600`.

## Scope: what this does *not* cover

Laya only guards what leaves for a provider (and its own logs). Local copies are out of scope:
agent transcripts (`~/.claude/projects/*.jsonl`, opencode/gemini session logs), shell history
(type secrets with `read -s`, never as a literal in `set -gx`), and `LAYA_CAPTURE_RAW=1` debug
captures of upstream responses. Those are covered by disk encryption, file permissions, and the
gitleaks hook keeping them out of dotfiles.

Matches become `[REDACTED_<PATTERN>_BY_LAYA]`. Each redaction logs
`[DLP] Redacted N sensitive secret(s) ...` at info level.

### Redaction notice (Layer 0b)

When the outbound payload contains any `[REDACTED_*_BY_LAYA]` placeholder (this turn or an earlier
one), Laya appends a `<laya-redaction>` note to the **last** message (user or tool turn) listing the
pattern names and telling the model the markers are not usable values: ask the user to expose the
credential as an env var and reference `$NAME` instead. This stops the model from sending the
placeholder to an API and getting an opaque 401.

- `security::append_redaction_notice`, called right after scrubbing in `sanitize_history`.
- Appended to the tail, so the cached prefix is untouched; the client never sees the note, so it does
  not accumulate. Skipped when the last message is an assistant prefill. Idempotent.
- Tier routing is unaffected: the prompt is extracted from the original messages before rendering.
- Logs `[DLP] Appended redaction notice (JWT_TOKEN,...)`.

## Patterns

| Name | Matches |
| :--- | :--- |
| `PRIVATE_KEY` | PEM `-----BEGIN ... PRIVATE KEY-----` blocks |
| `OPENAI_KEY` | `sk-...` / `sk-proj-...` |
| `GEMINI_KEY` | `AIza...` |
| `GITHUB_PAT` | `ghp_` / `gho_` / `ghu_` / `ghs_` / `ghr_` |
| `AWS_KEY_ID` | `AKIA...` and the other AWS key-id prefixes |
| `JWT_TOKEN` | three-part `eyJ...eyJ...sig` tokens |

## Configuration

Set in the `laya-proxy` environment (`systemctl --user edit laya-proxy`, then restart):

| Variable | Effect |
| :--- | :--- |
| *(unset)* | All patterns redacted (default) |
| `LAYA_REDACT=off` (`0`, `false`, `no`) | No outbound redaction |
| `LAYA_REDACT_SKIP=JWT_TOKEN,GITHUB_PAT` | Skip only the named patterns (comma list, case-insensitive) |

Read once at startup; the proxy logs a warning when anything is disabled.

### Runtime pause: `laya-redact`

Turn redaction off for a while without editing the unit or restarting:

```fish
laya-redact                 # status
laya-redact off             # pause 15 minutes (default)
laya-redact off 45          # pause 45 minutes
laya-redact off --until-on  # pause until resumed
laya-redact on              # resume now
```

- Endpoints on the proxy (127.0.0.1 only): `GET /v1/laya/redact`, `POST /v1/laya/redact/pause`
  (`{"minutes": N}` or `{"until_resumed": true}`), `POST /v1/laya/redact/resume`. `/health` shows the
  state under `dlp_scrubber`.
- In memory only (`security::pause_redaction`): a proxy restart always re-enables redaction, and an
  expired pause clears itself on the next request.
- Logs and the tier shadow log stay scrubbed while paused.
- Any local process can call the endpoint, including an agent with shell access; every pause is
  logged at WARN (`[DLP] Outbound redaction PAUSED`).
- The fish shim is `config/fish/functions/laya-redact.fish` (symlinked into `~/.config/fish/functions`).

## Giving an agent a token without disabling redaction

Keep the value out of the conversation and let the shell expand it:

```fish
set -gx API_TOKEN (read -s -P 'token: ')
# tell the agent: use "Authorization: Bearer $API_TOKEN"
```

The model only ever sees `$API_TOKEN`; the tool expands it locally. For short-lived tokens, store the
long-lived credential with `secret-add` and have a login script mint a token inside the command.

## Known gaps / roadmap

1. ~~Silent failure~~: done, see *Redaction notice* above.
2. **Reversible handles.** Replace secrets with a session-scoped handle (`⟦secret:jwt_1⟧`) on the way
   out and substitute the real value back into *tool-call arguments only* on the way back, so tools
   work while the provider never sees the secret. Needs streaming-aware buffering of tool-call deltas.
3. **Bigger rule set.** Load gitleaks' MIT-licensed rules (TOML, RE2-compatible) with keyword
   prefiltering; drop the entropy-based `generic-api-key` rule (too many false positives in chat).
4. **Per-request opt-out** header (e.g. `x-laya-redact: off`); the global runtime pause
   (`laya-redact off`) covers the common case.
