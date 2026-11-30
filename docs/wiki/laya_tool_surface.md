# Laya MCP Tool Surface: What It Exposes and What It Does Not

`laya-mcp-rs` is **not** a tool server. It is an MCP **multiplexer**: it spawns a
set of downstream MCP servers as child processes and aggregates their tools
behind a single `laya.*` tool namespace, filtered by an active *profile*.

Source of truth: `crates/laya-gateway/src/mcp/multiplexer.rs` (`new_with_notifier_opt`).

This page exists because the tool surface was repeatedly misread as including
cloud provider tooling. It does not. See [No Cloud Tools](#no-cloud-provider-tools)
below.

---

## Downstream Server Registry

Every `laya.*` tool is a proxy to one of these child MCP servers, registered in
`multiplexer.rs:27-128`.

| # | ID | Category | Launch command |
|---|----|----------|----------------|
| 1 | `kicad` | `kicad` | `node /home/john/tools/KiCAD-MCP-Server/dist/index.js` |
| 2 | `kicad_jlcpcb` | `kicad` | `uv run --with mcp>=1.0.0,<2 /mnt/hdd_internal/Research/HospitalForRobots/PCBS_DIAS/jlcpcb_mcp.py` |
| 3 | `kicad_sensor_fab` | `kicad` | `/home/john/tools/kicad-sensor-fab/.venv/bin/python /home/john/tools/kicad-sensor-fab/server.py` |
| 4 | `rea` | `rea` | `npx -y --silent rea-agents mcp` |
| 5 | `jules` | `jules` | `npx -y @google/jules-mcp` |
| 6 | `linkedin` | `marketing` | `/home/john/tools/linkedin-mcp/run.sh` |
| 7 | `laya_core` | `core` | `/home/john/.local/share/laya/.venv/bin/python -m laya.mcp.server` |

`laya_core` is registered conditionally (`multiplexer.rs:113`) — if
`~/.local/share/laya/.venv/bin/python` is absent, the `core` category is not
populated at all.

## Profiles

`LAYA_MCP_PROFILE` sets the **category ceiling** (`multiplexer.rs`
`resolve_profile_categories`).

| Profile | Categories loaded | Measured tools | Typical use |
|---------|-------------------|----------------|-------------|
| `core` | `core` | 8 | Typed decision models only |
| `pcb` | `core` + `kicad` | 251 | KiCad board/schematic work |
| `rea` | `core` + `rea` | 217 | Reverse-engineering / binary analysis |
| `jules` | `core` + `jules` | 20 | Async Google Jules coding sessions |
| `media` | `core` + `marketing` | 13 | Social/content posting |
| `cloud` | `core` + `cloud` | 15 | AWS/GCP/Azure/tofu wrappers |
| `full` | all six | 484 | Everything |
| (unset / other) | `core` only | 8 | Fallback |

Counts measured 2026-10-22 against `laya-mcp-rs` via a real
`initialize` + `tools/list` handshake.

### Precedence: profile is a ceiling, not a default

`LAYA_MCP_CATEGORIES` (treats `all` as every category) **>** `LAYA_MCP_PROFILE`
**>** prompt-derived categories, which may only **narrow within** the profile.

A prompt can never widen past the profile. `core` plus a "review the kicad
board" prompt still yields 8 tools, not 251. If the prompt matches nothing the
profile allows, the profile baseline is used.


## What Each Category Provides

**`kicad`** — the bulk of the surface. Board layout (`add_net`, `add_via`,
`add_zone`, `add_board_outline`, `autoroute`, `fix_starved_thermals`), schematic
editing, DRC/rule checks (`drc_inspect`, `check_clearance`, `get_design_rules`),
fab exports (Gerber, drill, IPC-2581, ODB, POS, 3D), parts registry and JLCPCB
lookups, and sensor/electrode keepout generation.

**`core`** — typed Laya decision tools: `laya_predict`, `laya_preset`,
`laya_filter_tools`, plus `laya_status`. Routing/classification
only; no remote infrastructure.

> **`kicad` is observe-only.** `kicad_board_audit` was fabricated in both
> dispatchers and was deleted 2026-10-22; mutating tools now require the
> explicit `kicad_edit` category and are never advertised by default. See
> [Rust/Python Boundary](laya_rust_python_boundary.md).

**`rea`** — reverse-engineering agent: binary inspection, symbol/format analysis.

**`jules`** — create/query/reply to Google Jules async coding sessions.

**`marketing`** (server `linkedin`): draft and publish posts, tag management. Triggered by "linkedin", "marketing", "campaign", "social media". The former category name `linkedin` is still accepted as an alias (`CATEGORY_ALIASES` in `crates/laya-mcp/src/multiplexer.rs`).

## Cloud Provider Tools

There is a `cloud` category exposed natively by Laya MCP. It exposes 8 typed
tools:

| Tool | Bridges to |
|------|-----------|
| `cloud_status` | `cloud-status` (provider auth + plugin cache) |
| `cloud_aws` | `aws` -> ephemeral Podman amazon/aws-cli |
| `cloud_gcloud` | `gcloud` -> ephemeral Podman google-cloud-cli |
| `cloud_az` | `az` -> ephemeral Podman azure-cli |
| `cloud_tofu` | `tf` -> host OpenTofu + shared plugin cache |
| `cloud_dns` | `cf-dns` (Cloudflare DNS: list, ensure, rm across zones) |
| `cloud_wrangler` | `wrangler` -> ephemeral Podman wrangler (Workers, Pages, D1, KV, R2, AI) |
| `cloud_cloudflare` | `cf-api` (Cloudflare REST API v4: zones, purge cache, WAF, SSL, rules) |

**Credential policy:** the bridge never reads credentials. It runs the wrapper
via `fish -lc` so the fish function sources the tmpfs RAM disk itself. Provider
key variables are stripped from the child environment, so the MCP process
cannot inherit them. Only the 8 named wrappers are executable, and arguments
containing shell metacharacters (`;` `|` `&` `$` backtick `<` `>` `(` `)`) are
rejected before spawn — verified by test. The check runs on each whitespace-split
token and quotes are not parsed, so `--command 'cd /srv && ./run'` is refused too.
The refusal says so and tells the model not to retry with another separator: a bare
refusal left a model alternating `&&` and `;` for 70+ calls. The hub wrappers
share this behaviour and message.

Two remaining traps:

- **`get_bash_outputs` is not a shell.** It retrieves output of commands the host
  already executed. It cannot launch anything.
- **`jules` is a Google coding-agent API, not GCP control.** It drives async code
  sessions; it does not create buckets, VMs, IAM bindings or billing.

Credentials still live outside the gateway:

| Concern | Where it actually lives |
|---------|-------------------------|
| Provider CLIs | Fish functions, ephemeral Podman containers |
| Credentials | tmpfs via `cloud-unlock` -> `/run/user/1000/credentials/api_keys.env` |
| IaC | OpenTofu, `~/dotfiles/infra/{aws,gcp,azure}` |
| Docs | dotfiles `wiki/cloud_cli_wrappers.md` |

## Adding a Category

1. Register the child server in `multiplexer.rs` `new_with_notifier_opt` with a
   `ChildServerConfig { id, category, command, args, env }`.
2. Map a profile name to its categories in the `LAYA_MCP_PROFILE` match
   (`multiplexer.rs:182-199`).
3. Add prompt-gating terms in `routing/gating.rs` if the category should
   auto-activate from prompt text.
4. Update this table and the profile table above.

## Verifying Drift

The counts and registry rows above drift as servers gain tools. To regenerate
the inventory, enumerate the live namespace via the MCP client and diff against
this page. Check `laya_status` for the active profile and loaded downstream
servers.

---

Related: [Laya Gatekeeper](laya_gatekeeper.md) for routing tiers, gateway
telemetry, and orchestration patterns.
