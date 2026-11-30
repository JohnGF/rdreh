# Laya Architecture Graph: Services, Modules, Files

Measured 2026-10-22 from `/home/john/git/laya`.

**Totals:** 5 binaries, 2 systemd services, 8 MCP downstream servers,
36 Rust source files, 12,035 LOC, 9 integration test files, 29 crate deps.

---

## 1. Runtime Services (2 active, 1 on-demand fallback)

All under `config/systemd/user/`.

| Service | Binary | Role | State |
|---|---|---|---|
| `laya-proxy.service` | `laya-proxy` (13 MB, Rust) | OpenAI-compatible LLM gateway on `:4000` | active/running |
| `laya-serve.service` | `laya-serve` (Rust, `apps/laya-serve`) | System 1 policy, guardrails and **English inference**, `127.0.0.1:8791` | active/running |
| `laya-serve-python.service` | `python -m laya.serve` (`~/.local/share/laya/.venv`) | Non-English checkpoint fallback on `:8000` | inactive, start on demand |

Measured 2026-10-22 after native inference landed: `laya-serve` uses ~1.5 GB RSS
with the decision model loaded, versus ~6.7 GB for the Python fallback. It
validates the same guardrails (`MAX_QUESTIONS = 64`, `MAX_STATE_CHARS = 50000`),
computes the checkpoint decision natively, and runs the English decision model
in-process. `laya_preset('guard')` and `laya_predict` therefore work with no
Python process.

Two ONNX models exist and are not interchangeable: the gateway tier model
(`crates/laya-gateway/model_assets/laya_model.onnx`) and the decision model
(`crates/laya-inference/model_assets/laya_english.onnx`). See `models/README.md`;
parity is pinned by `scripts/check-inference-parity.sh` (7/7 cases, max
|delta| 1e-4 against the live Python service).

Checkpoints with no Rust export (`multilingual`, `typed-decisions`) proxy to
`LAYA_PY_BASE_URL` (default `:8000`).

Fallback is a one-liner, not a code change:

```
systemctl --user start laya-serve-python      # brings inference back on :8000
```

With the fallback down, a non-English request returns an explicit
`502 python_fallback_unreachable`; with `LAYA_INFERENCE=rust` it returns
`501 checkpoint_not_ported` including the Rust route decision. Neither path
fabricates a verdict. `/v1/route` is fully Rust and needs no fallback.

See [Laya: Rust / Python / TypeScript Boundary](laya_rust_python_boundary.md) for
the historical capability split. The decision surface is now Rust: language
detection and checkpoint policy (`laya-routing`), typed questions, shortlist and
presets, and the English decision model (`laya-inference`). Python remains only
for the `multilingual` and `typed-decisions` checkpoints, which have no ONNX
export in this repo.

Note also that `evaluate_tier` here classifies **task difficulty**
(`p_qa`/`p_lite`/`p_med`/`p_pro`) to pick an LLM provider tier; it does not
select between the `english` / `multilingual` / `typed-decisions` checkpoints.
Those are unrelated problems that happen to share the ONNX runtime.

`laya-mcp-rs` is **not** a systemd service. It is spawned per-client by the MCP
config, one process per opencode/agy session — 10 were running at time of
measurement.

## 2. Binaries (5)

Declared in `crates/laya-gateway/Cargo.toml`, each a thin entrypoint over the library.

| Binary | src file | LOC | Depends on |
|---|---|---|---|
| `laya-proxy` | `src/bin/laya-proxy.rs` | 2296 | routing, cache, providers, security, config |
| `laya-mcp-rs` | `src/bin/laya-mcp-rs.rs` | 58 | `mcp::McpGateway` |
| `laya-sync` | `src/bin/laya-sync.rs` | 481 | providers, config |
| `laya-limits` | `src/bin/laya-limits.rs` | 257 | providers |
| `laya-classify` | `src/bin/laya-classify.rs` | 86 | routing::neural |

All 5 are declared in `Cargo.toml` `[[bin]]` blocks: `laya-proxy`, `laya-sync`,
`laya-limits`, `laya-mcp-rs`, `laya-classify`.

## 3. Module Tree

```
crates/laya-gateway/src/
├── lib.rs                        30    crate root, re-exports
├── mcp/                          —    MCP multiplexer (the tool surface)
│   ├── multiplexer.rs           848    registry, profiles, tools/list, tools/call
│   ├── downstream.rs            294    spawns + speaks stdio JSON-RPC to child servers
│   ├── types.rs                  55    JsonRpcRequest / Response / Error
│   └── mod.rs                      7    module decls + re-exports
├── routing/                   6,314    the largest subsystem
│   ├── mod.rs                   988    router core, tier selection
│   ├── anthropic.rs             866    Anthropic API dialect
│   ├── stream.rs                723    SSE streaming
│   ├── neural.rs                507    System 1 classifier (ModernBERT/ONNX)
│   ├── heuristics.rs            475    keyword/rule scoring
│   ├── catalog.rs                25    model catalog
│   ├── concurrency.rs            83    semaphore / limits
│   ├── tool_adapter.rs          464    rewrites tool schemas per provider
│   ├── gating.rs                508    prompt -> categories (PROFILE/PROMPT logic)
│   └── tool_repair/
│       ├── mod.rs                16
│       ├── dialect.rs           788    provider-specific tool-call dialects
│       ├── schema.rs            649    schema coercion
│       └── pipeline.rs          222    repair orchestration
├── cache/                       672    response cache
│   ├── mod.rs                   214
│   ├── hints.rs                 220
│   └── usage.rs                 238
├── providers/                   412    6 LLM backends
│   ├── mod.rs                   132    resolve_explicit_model, BackendTarget
│   ├── openrouter.rs            129
│   ├── gemini.rs                 65
│   ├── groq.rs                   40
│   ├── deepseek.rs               33
│   ├── anthropic.rs              23
│   └── openai.rs                 21
├── security/                    123    secret scrubbing
│   └── mod.rs                   123
├── config/                       71
│   ├── credentials.rs            68
│   └── mod.rs                     3
└── bin/                       3,178    5 entrypoints
```

## 4. The MCP Tool Path (what `laya.*` actually is)

```
opencode/agy client
   │  stdio JSON-RPC (initialize, tools/list, tools/call)
   ▼
laya-mcp-rs  .............. 58 lines, just calls McpGateway
   ▼
mcp/multiplexer.rs ........ 848 lines — the whole surface
   ├─ resolve_active_categories()   <-- profile vs prompt HERE
   ├─ routing/gating.rs             <-- prompt keyword triggers
   └─ mcp/downstream.rs ............ spawns 8 child processes
        ├── kicad              node KiCAD-MCP-Server/dist/index.js
        ├── kicad_jlcpcb       uv run jlcpcb_mcp.py
        ├── kicad_sensor_fab   python kicad-sensor-fab/server.py
        ├── rea                npx rea-agents mcp
        ├── jules              npx @google/jules-mcp
        ├── linkedin           tools/linkedin-mcp/run.sh
        ├── laya_core          python -m laya.mcp.server   (conditional)
        └── laya_cloud         python -m laya.mcp.cloud    (conditional)
```

**Critical:** the entire `laya.*` tool surface is 3 files —
`multiplexer.rs` (848) + `gating.rs` (508) + `downstream.rs` (294) = **1,650 LOC**.
That is the blast radius for any profile/gating change.

## 5. Support Files

| Path | Contents |
|---|---|
| `config/systemd/user/` | 2 units: `laya-proxy.service`, `laya-serve.service` |
| `config/fish/functions/` | 2 funcs: `laya-up.fish`, `laya-down.fish` |
| `bin/` | 5 prebuilt binaries + `laya-files` (Python, 28 KB) |
| `skills/laya-router/SKILL.md` | 1 skill (retired, reference only) |
| `tests/` (repo root) | `validate_gateway.py` |
| `crates/laya-gateway/tests/` | 9 integration files: routing, cache generation/telemetry, model fingerprint, prefix stability, tier ordering/routing, tool repair, mcp routing, anthropic endpoint |
| `crates/laya-gateway/model_assets/` | ONNX classifier weights |
| `wiki/` | `laya_gatekeeper.md`, `laya_tool_surface.md` |

## 6. Weight Distribution

| Subsystem | LOC | Share |
|---|---|---|
| `routing/` | 6,314 | 52% |
| `bin/` | 3,178 | 26% |
| `mcp/` | 1,204 | 10% |
| `cache/` | 672 | 6% |
| `providers/` | 443 | 4% |
| `security/`, `config/`, `lib.rs` | 224 | 2% |

Verified sum: 12,035 LOC. `routing/` dominates at 52% once `tool_repair/` is
included (dialect 788 + schema 649 + pipeline 222 = 1,659 of that).

Largest single file: `bin/laya-proxy.rs` at 2,296 LOC — the gateway loop,
dialect handling and streaming all in one file. Prime refactor candidate.

## 7. Resolved: Profile Was Not a Ceiling

Fixed 2026-10-22. `resolve_active_categories` used to consult the prompt before
the profile; because `filter_tools_by_prompt` always returns at least `["core"]`,
the profile branch was unreachable whenever a prompt was present. `core` plus
"review the kicad board" exposed 31 kicad tools instead of 8.

Now split into `resolve_profile_categories` (the ceiling),
`resolve_prompt_file_categories` (the narrowing input) and
`finalize_categories`. Prompt categories intersect with the ceiling; if the
prompt matches nothing the profile allows, the profile baseline is used.

Regression test: `tests/test_mcp_profile_ceiling.rs`. Measured after fix —
`core` = 8 with or without any prompt, `pcb` = 251, `full` = 484 narrowing to
251 / 13 / 20 depending on prompt.
