# Laya Architecture: Business Domains, Crates, and Repo Consolidation

Status: target design. Measured against the working trees on 2026-10-22.
Supersedes the crate layout section of `wiki/laya_architecture_graph.md`.

The rule this document enforces: **one crate per business capability, one file
per concern, and dependencies may only point one way.** File size is a symptom,
not the criterion. A 900-line file that does one job is fine; a 200-line file
that does two is not.

---

## 1. What exists today

Four codebases implement overlapping parts of Laya.

| Repo / tree | Language | LOC | Commits | Role | Fate |
|---|---|---|---|---|---|
| `~/git/laya` | Rust | 14,198 src | 67 | Gateway, MCP multiplexer, proxy, cache | **Canonical** |
| `~/.local/share/laya/laya` | Python | 8,957 | 413 (upstream fork) | Reference implementation | Frozen oracle, then retired |
| `~/.local/share/laya/laya-ts` | TypeScript | 4,070 | tracked in above | Third implementation | Decide: bindings or delete |
| `~/git/laya-agent-gateway` | Python | ~500 | 2 | Thin agent CLIs over Laya | Absorbed into `bin/` |

The names are misleading. `laya-agent-gateway` contains no Rust and is not the
gateway. `laya-toolkit` is the only Rust tree. Within it, `crates/laya-gateway` (formerly
`laya-gateway-rs`) is a library; the process boundaries now live in `apps/`.

### 1.1 The naming collision that must die

Two unrelated things are both called "routing":

- `src/routing/**` (6,484 LOC) — **gateway-side** tier classification
  (`p_qa`/`p_lite`/`p_med`/`p_pro`), provider dispatch, streaming, tool repair,
  inbound Anthropic translation. This is proxy plumbing.
- `router.py` / `core::policy` — **model-side** checkpoint selection
  (`english`/`multilingual`/`typed-decisions`). This is the product's core
  decision surface.

They share no vocabulary beyond the word. In the target layout the first is
`laya-gateway::tiering`, the second is the entire `laya-routing` crate. No crate
or module may be named bare `routing`.

---

## 2. Business domains

Seven capabilities plus a contracts crate and a dev-only harness. Each has a
single owner, explicit inputs/outputs, and invariants that tests pin.

### D0 `laya-types` — contracts
Shared data only, no behaviour beyond validation and serialisation.
Owns: error taxonomy, IDs, `Provider`/`ModelId`, MCP JSON-RPC envelope,
config schema, `RouteDecision`, request/response DTOs, `State` normalisation
rules.
Must not depend on anything. If a type is only used by one crate, it lives
there instead.

### D1 `laya-inference` — model execution
Load and run checkpoints. Owns ONNX session lifecycle, tokenizer, device
selection (CPU/CUDA/MPS), batch collation, prefix/KV cache, quantised kernels,
model revision pinning and digest verification.
Mirrors Python: `onnx_agent.py`, `fast.py`, `tl_kernels.py`, `revisions.py`,
the model-loading half of `agent.py`, and the inference half of `router.py`.
Invariants: a missing or unverifiable checkpoint is an error, never a default
verdict. No scores are synthesised anywhere in this crate.

### D2 `laya-routing` — the decision policy
Given state + questions, decide *what* to run and with which checkpoint.
Owns script/language detection, checkpoint selection, typed-decision workflow
matching, shortlist, structured schema handling, guardrails
(`MAX_QUESTIONS = 64`, `MAX_STATE_CHARS = 50000`).
Mirrors Python: `router.py` (policy half), `lang.py`, `shortlist.py`,
`structured.py`, and the question-shaping half of `presets.py`.
Invariants: `typed-decisions` is never auto-selected without explicit opt-in;
limits are exact; every decision carries a machine-readable reason string that
matches the Python oracle.

### D3 `laya-gateway` — transport and provider adaptation
Everything between a client protocol and an inference/routing call.
Owns inbound protocols (OpenAI chat, Anthropic messages, MCP), provider
adapters, SSE streaming, tier classification (`neural`, `heuristics`), tool-call
repair, response cache, credentials, security limits.
Mirrors Rust: `crates/laya-gateway/src/routing/**` (minus gating),
`crates/laya-gateway/src/providers/**`,
`crates/laya-gateway/src/cache/**`, `crates/laya-gateway/src/security/**`,
`crates/laya-gateway/src/config/**`.
Invariants: no fail-open verdicts; an unreachable backend yields an explicit
error, never `allow`. Provider quirks are isolated per file in `providers/`.

### D4 `laya-mcp` — tool surface
Advertise tools and route calls to real owners.
Owns the multiplexer, downstream child-server client, category gating, the
KiCad/Jules/REA/cloud catalogs, device and native tools.
Mirrors Rust: `crates/laya-mcp/src/**` (multiplexer, downstream client, gating,
catalog), formerly `laya-gateway-rs/src/mcp/**` + `src/routing/gating.rs`.
Mirrors Python: `mcp/{server,tools,cloud,device,native}.py`.
Invariants: every advertised tool resolves to a real downstream tool or returns
an explicit unsupported error. No tool may return a constant that claims work
was performed.
Progress (phase 2a): extracted to `crates/laya-mcp`; depends on `laya-types`
only — the moved gating/multiplexer code does not need `laya-routing`.
Progress (phase 4): the remaining Python catalog surfaces are ported —
`catalog/cloud.rs` (wrapper table, blocked env, composed descriptions),
`catalog/device.rs` (status payload, device resolution, checkpoint choice),
`native.rs` (Jules credentials, transport trait, explicit unavailable errors) and
`cloud_runner.rs` (real subprocess execution with stable error codes). The two
Python sites that answered with a constant `status: success` now return
`isError: true` with the underlying reason.

### D5 `laya-agent` — orchestration surfaces
The ergonomic layer above routing and inference.
Owns the agent loop, hooks, presets, email body handling, and the `laya_*`
tool implementations exposed through MCP.
Mirrors Python: `agent.py`, `hooks.py`, `presets.py`, `email.py`,
`mcp/tools.py`.
Invariant: hooks may transform inputs, never post-hoc rewrite a routing verdict.
Progress (phase 4): `crates/laya-agent` exists with `hooks`, `presets`, `email`
and the `laya_*` tool layer. It depends on `laya-types` + `laya-routing` only;
inference is reached through a `Predictor` trait so the crate builds without
weights. Post-hoc rewriting is blocked structurally: `run_route` gives hooks a
JSON copy of the decision and returns the original verdict. Only synchronous
hooks are ported; Python's `AsyncHook` thread/timeout machinery is an artifact of
its executor. `agent.py`'s loop stays in phase 5.

### D6 `laya-integrations` — foreign runtimes
LangChain adapter today; optional N-API/WASM bindings if TypeScript is kept.
Mirrors Python: `integrations/langchain.py`; TS: `providers.ts`, `index.ts`.
Must depend on `laya-types` + `laya-routing` only. Never on gateway or MCP.

### D7 `laya-evals` — parity and benchmarks
Dev-only. Owns the Python oracle runner, golden fixtures, parity suites, and
the 17,416-question benchmark harness.
Mirrors Python: `evals.py`, `evals_cli.py`, `tests/parity/**`.
Not a runtime dependency of any crate. This crate is what makes "delete Python"
safe, so it lands before inference does.

### Apps — process boundaries
| Binary | Crate | Replaces |
|---|---|---|
| `laya-proxy` | `apps/laya-proxy` | `src/bin/laya-proxy.rs` (2,296 lines, split into 15 files) |
| `laya-serve` | `apps/laya-serve` | `src/bin/laya-serve-rs.rs`, `laya/serve.py` |
| `laya-mcp-server` | `apps/laya-mcp-server` | `src/bin/laya-mcp-rs.rs`, `laya/mcp/server.py` |
| `laya-classify` | `apps/laya-classify` | `src/bin/laya-classify.rs` |
| `laya-limits` | `apps/laya-limits` | `src/bin/laya-limits.rs` |
| `laya-sync` | `apps/laya-sync` | `src/bin/laya-sync.rs` |

`crates/laya-gateway` exports credential/cooldown policy separately so these
apps stay thin; the same module is what makes `laya-proxy`'s four failover
loops share one classifier.

---

## 3. Target layout

```
laya/
  Cargo.toml                 # workspace, resolver = "2", shared lints
  rust-toolchain.toml
  crates/
    laya-types/
    laya-inference/
    laya-routing/
    laya-gateway/
      src/providers/         # one file per vendor
      src/credentials/       # credential tags, account state, cooldown policy (2b)
      src/tiering/           # former routing/{mod,neural,heuristics}
      src/inbound/           # former routing/anthropic + openai
      src/streaming/
      src/tool_repair/
      src/cache/
      src/security/
    laya-mcp/
      src/downstream/
      src/catalog/           # kicad.rs, jules.rs, rea.rs, cloud.rs
      src/gating.rs
      src/multiplexer.rs
    laya-agent/
      src/hooks/
      src/presets/
    laya-integrations/
    laya-evals/
  apps/
    laya-proxy/  laya-serve/  laya-mcp-server/
    laya-classify/  laya-limits/  laya-sync/
  python/                    # frozen oracle, upstream subtree, no service
  ts/                        # frozen, disposition pending
  models/                    # checksums + fetch script, weights NOT in git
  wiki/  config/  scripts/  tests/parity/
```

Progress (2a): `crates/laya-gateway/` and `crates/laya-mcp/` now exist.
`laya-mcp` landed flat (`src/lib.rs`, `src/multiplexer.rs`, `src/downstream.rs`,
`src/gating.rs`, `src/catalog/{mod,kicad}.rs`); the `src/downstream/`
sub-directory shown above is still a target, as is the multiplexer split.

Progress (2b): all six binaries left the gateway crate. `crates/laya-gateway/`
is library-only (`src/lib.rs`, no `src/bin/`, no `[[bin]]`), and each `apps/`
crate is a thin entrypoint:

| App crate | Lines | Shape |
|---|---|---|
| `apps/laya-proxy` | 1,798 | `main.rs`, `server.rs`, `state.rs`, `telemetry.rs`, `prelude.rs`, `handlers/` (9 files; largest 339, all under 500) |
| `apps/laya-serve` | 295 | `main.rs` only — CLI/bootstrap plus handlers over `laya-routing` |
| `apps/laya-sync` | 454 | `main.rs` only — CLI plus catalog I/O |
| `apps/laya-limits` | 257 | `main.rs` only — CLI plus probe loop |
| `apps/laya-classify` | 96 | `main.rs` only — CLI over `laya_gateway::routing::neural` |
| `apps/laya-mcp-server` | 66 | `main.rs` only — stdio loop over `laya_mcp::McpGateway` |

Renamed binaries: `laya-serve-rs` → `laya-serve`, `laya-mcp-rs` →
`laya-mcp-server`. `bin/laya-serve-rs` and `bin/laya-mcp-rs` remain as shims
that exec the new names, because external MCP client configs still reference
the old ones. `laya-serve --help` works with no model weights present;
`LAYA_RUST_INFERENCE=1` still answers `/v1/systemone` with an explicit 501.

Progress (4): the tree above is still aspirational in two places. `laya-agent`
landed flat (`src/{lib,hooks,presets,email}.rs`, `src/tools/mod.rs`), not as
`src/hooks/` + `src/presets/` directories. `laya-mcp/src/catalog/` holds
`mod.rs`, `kicad.rs`, `cloud.rs` and `device.rs`; the Jules and REA catalogs live
in `src/native.rs` and the multiplexer rather than `catalog/jules.rs` and
`catalog/rea.rs`.

### 3.1 Dependency DAG

```
laya-types
   ├── laya-inference
   ├── laya-routing
   │      └── laya-agent
   ├── laya-mcp
   ├── laya-gateway ──> laya-inference, laya-routing, laya-mcp   # mcp edge landed in 2a
   └── laya-integrations ──> laya-routing
apps/* ──> any of the above
laya-evals ──> all (dev-dependency only)
```

Forbidden edges, enforced by review and a `cargo-deny`-style check:
inference → routing; routing → gateway; routing → inference (policy must stay
testable without weights); mcp → gateway; anything → evals.

`laya-routing` depending on `laya-inference` is the subtle one. It must not:
deciding which checkpoint to load is not the same as loading it.

---

## 4. File-to-domain migration map

### 4.1 Rust (current → target)

"Current" paths are relative to the gateway crate root, now
`crates/laya-gateway/`; target paths are final crate-relative layout.

| Current | Target |
|---|---|
| `src/lib.rs` | `laya-types/src/lib.rs` (facade) |
| `src/core/guardrails.rs` | `laya-routing/src/guardrails.rs` |
| `src/core/lang.rs` | `laya-routing/src/lang.rs` |
| `src/core/policy.rs` | `laya-routing/src/policy.rs` |
| `src/routing/mod.rs` | `laya-gateway/src/tiering/dispatch.rs` (+ split) |
| `src/routing/neural.rs` | `laya-gateway/src/tiering/neural.rs` |
| `src/routing/heuristics.rs` | `laya-gateway/src/tiering/heuristics.rs` |
| `src/routing/anthropic.rs` | `laya-gateway/src/inbound/anthropic.rs` |
| `src/routing/stream.rs` | `laya-gateway/src/streaming/mod.rs` |
| `src/routing/concurrency.rs` | `laya-gateway/src/streaming/concurrency.rs` |
| `src/routing/tool_repair/*` | `laya-gateway/src/tool_repair/*` |
| `src/routing/tool_adapter.rs` | `laya-gateway/src/tool_repair/adapter.rs` |
| `src/routing/gating.rs` | `crates/laya-mcp/src/gating.rs` — **moved (2a)** |
| `src/mcp/kicad_catalog.rs` | `crates/laya-mcp/src/catalog/kicad.rs` — **moved (2a)** |
| `src/mcp/multiplexer.rs` | `crates/laya-mcp/src/multiplexer.rs` — **moved (2a)**; still to split dispatch/builtin |
| `src/mcp/downstream.rs` | `crates/laya-mcp/src/downstream.rs` — **moved (2a)**; split to `downstream/client.rs` pending |
| `src/mcp/types.rs` | `laya-types/src/jsonrpc.rs` (**done**, re-exported as `laya_types::jsonrpc`) |
| `src/providers/**` | `laya-gateway/src/providers/**` |
| `src/cache/**` | `laya-gateway/src/cache/**` |
| `src/security/**` | `laya-gateway/src/security/**` |
| `src/config/**` | `laya-types/src/config.rs` |
| `src/bin/laya-proxy.rs` | `apps/laya-proxy/src/**` — **moved (2b)**: 2,296 lines to 15 files, all under 340; credential/cooldown logic now `laya-gateway/src/credentials/` |
| `src/bin/laya-serve-rs.rs` | `apps/laya-serve/src/main.rs` — **moved (2b)**, binary renamed `laya-serve` |
| `src/bin/laya-mcp-rs.rs` | `apps/laya-mcp-server/src/main.rs` — **moved (2b)**, binary renamed `laya-mcp-server` |
| `src/bin/laya-{classify,limits,sync}.rs` | `apps/laya-{classify,limits,sync}/src/main.rs` — **moved (2b)** |

### 4.2 Python (reference → Rust owner)

| Python | LOC | Rust owner | Port phase |
|---|---|---|---|
| `router.py` (policy) | ~300 | `laya-routing` | 3 (done) |
| `router.py` (inference) | ~600 | `laya-inference` | 5 |
| `lang.py` | 632 | `laya-routing` | 3 (done) |
| `shortlist.py` | 369 | `laya-routing` | 3 |
| `structured.py` | 281 | `laya-routing` | 3 |
| `presets.py` (questions) | ~250 | `laya-routing` | 3 |
| `presets.py` (definitions) | ~250 | `laya-agent` | 4 |
| `agent.py` | 1,157 | `laya-inference` + `laya-agent` | 5 |
| `onnx_agent.py` | 400 | `laya-inference` | 5 |
| `fast.py` | 226 | `laya-inference` | 5 |
| `tl_kernels.py` | 234 | `laya-inference` | 5 |
| `revisions.py` | 88 | `laya-inference` | 5 |
| `serve.py` | 405 | `apps/laya-serve` | 3 (HTTP shell done) |
| `hooks.py` | 487 | `laya-agent` | 4 |
| `email.py` | 207 | `laya-agent` | 4 |
| `mcp/server.py` | 291 | `apps/laya-mcp-server` | 4 |
| `mcp/tools.py` | 469 | `laya-agent` | 4 |
| `mcp/cloud.py` | 282 | `laya-mcp` | 4 |
| `mcp/device.py` | 125 | `laya-mcp` | 4 |
| `mcp/native.py` | 30 | `laya-mcp` | 4 |
| `evals.py` | 371 | `laya-evals` | 1 |
| `evals_cli.py` | 194 | `laya-evals` | 1 |
| `integrations/langchain.py` | 537 | `laya-integrations` | 6 |
| `common.py` | 437 | `laya-types` | 2 |
| `cli.py` | 160 | `apps/laya-classify` | 4 |
| `__init__.py` | 120 | facade, not ported | — |

### 4.3 TypeScript

`router.ts`/`lang.ts`/`structured.ts`/`shortlist.ts` duplicate `laya-routing`
already ported. `tokenizer.ts` duplicates inference. Keeping a second
implementation of the decision surface is a correctness liability, not a
feature. Options in section 7.

---

## 5. Migration phases and exit criteria

Each phase is a green build plus a parity gate. No phase deletes Python.

| Phase | Work | Exit criterion |
|---|---|---|
| 0 | Freeze: tag all four trees; move weights out of git; archive `laya-agent-gateway` | `git gc` brings toolkit `.git` under 200 MB; every tree has a tag |
| 1 | Workspace scaffold; extract `laya-types`; `laya-evals` owns the parity harness | `cargo test --workspace` green; no behaviour change |
| 2 | Split `laya-gateway`: tiering / inbound / streaming / tool_repair / providers / cache / security | every file < 600 lines and one concern; existing tests unmodified |
| 2a | Extract `laya-mcp`; rename `laya-gateway-rs` → `crates/laya-gateway` | **done** — `cargo build/test --workspace` green, MCP catalog JSON byte-identical |
| 2b | Move the six binaries into `apps/`; split the 2,296-line `laya-proxy`; extract credential/cooldown policy | **done** — gateway is library-only, no proxy file > 339 lines, six `--help` paths verified |
| 3 | Finish `laya-routing`: shortlist, structured, presets questions, serve shell | policy+shortlist+structured parity > 1,000 cases |
| 4 | `laya-mcp` extraction; port `mcp/{cloud,device,native}`, agent hooks/email/presets | no advertised tool without a real owner; MCP routing tests green |
| 5 | `laya-inference`: ONNX session, tokenizer, batching, revisions; router inference | benchmark parity on the 17,416-question set, scores within tolerance |
| 6 | Integrations + TS disposition; switch systemd to Rust binaries | Python runs only as an oracle under `LAYA_ORACLE=1` |
| 7 | Delete `python/` service path; keep fixtures | fallback removed from `laya-serve`; docs updated |

Progress (2026-10-22): phases 1, 2a, 2b, 4 and 5a are done. `crates/laya-inference`
runs the English decision checkpoint in Rust (ONNX + tokenizer + sequence
builder + typed answer decoding). `laya-serve` serves it natively on :8791 and
proxies only checkpoints that have no Rust export (multilingual,
typed-decisions) to the Python fallback. Parity against the live Python service:
7/7 captured guard cases, max |delta| 1e-4 (`scripts/check-inference-parity.sh`).
Measured RSS: 1.5 GB for the Rust service vs 6.7 GB for the Python fallback.
On the RTX 2060 the decision model runs under CUDA: five-question guard ~65-75 ms
after warm-up versus 1.26 s on CPU, ~2.1 GB VRAM (`--device auto|cpu|cuda`,
`LAYA_DEVICE`). The gateway's tier model also runs on CUDA: a live request takes
~40 ms versus 2.2 s on CPU, ~1.1 GB VRAM with the fp16 export
(`LAYA_TIER_DEVICE`).

Two ONNX models exist and are NOT interchangeable: the gateway tier model
(`crates/laya-gateway/model_assets/laya_model.onnx`) and the decision model
(`crates/laya-inference/model_assets/laya_english.onnx`). On identical input
they return materially different probabilities. See `models/README.md`.

The MCP decision surface is now Python-free. The `laya_*` tools execute in Rust through
`laya-agent`; inference is reached over HTTP by `laya-mcp::predictor` at
`LAYA_PY_BASE_URL` (default `http://127.0.0.1:8000`). No Laya Python child
server is spawned: `laya_core` and `laya_cloud` were removed, and cloud tools
run through `cloud_runner`. When inference is absent, `laya_predict`,
`laya_preset` and `laya_shortlist` return `unavailable` with `isError: true` —
never a fabricated answer; `laya_route` and `laya_status` need no backend.
`scripts/check-python-free.sh` pins this at three layers (static, unit, and a
stdio run with no `python` on `PATH`). Remaining Python dependency: inference
only, pending phase 5.
`crates/laya-gateway` is the renamed gateway crate (package `laya-gateway`, lib
`laya_gateway`) and is now library-only: `src/credentials/` holds the credential
tag, persisted account state and cooldown policy that the proxy's failover loops
call. All six executables live in `apps/`. The remainder of phase 2 is the
`laya-gateway` internal reorganisation (`routing/` → `tiering/` + `inbound/` +
`streaming/`), which is still outstanding.

Phase 4 progress (2026-10-22): `crates/laya-agent` landed (hooks, presets, email,
tool layer) and `crates/laya-mcp` gained the cloud/device/native catalogs plus a
real cloud runner. Oracle parity is covered by `crates/laya-agent/tests/parity_*`
fixtures generated from `python/` with `uv run --no-project python`.

Ordering rationale: phases 1–4 are deterministic and testable without weights,
so they can proceed now. Phase 5 is the only one blocked on model assets and
benchmark hardware. Phase 6 is blocked on phase 5.

---

## 6. Repo consolidation

Canonical repo: **`laya`** (rename of `laya-toolkit`).

```
laya/
  crates/ apps/ models/ wiki/ config/ scripts/ tests/
```

- `~/.local/share/laya` became `python/` via `git subtree add --prefix=python`
  on a pinned upstream tag. It kept upstream attribution and its 413-commit
  history. **Retired 2026-10-22**: `python/` and `ts/` now live in
  [`JohnGF/laya-archive`](https://github.com/JohnGF/laya-archive) —
  branch `main` is the frozen Python oracle (415 commits), branch `typescript`
  is the frozen TS snapshot. The main repo is Rust only.
- `~/git/laya-agent-gateway` merged into `legacy/laya-agent-gateway/`; its 2
  commits are preserved with a subtree merge.
- Weights leave git. `models/` holds `SHA256SUMS` + `fetch.sh`; the 1.68 GB
  `.onnx.data` file is what makes `.git` 2.9 GB.
- One remote, one CI, one issue tracker.
- Restoring the oracle is `scripts/restore-python-fallback.sh`, which checks
  local tags first and falls back to cloning the archive.

---

## 7. Open decisions (need an owner call)

1. **Canonical repo name/location** — rename `laya-toolkit` → `laya` in place, or
   create a fresh repo and subtree-merge all four.
2. **History strategy** — subtree merge (preserves 413 + 67 + 2 commits, larger
   repo) vs fresh import (clean, loses Python upstream history). Recommend
   subtree; the attribution is worth the size.
3. **TypeScript disposition** — delete after Rust parity, or keep as
   `laya-integrations` WASM/N-API bindings for npm users. Recommend: freeze now,
   decide at phase 6; do not maintain a third policy implementation.
4. **Weights** — Git LFS vs `fetch.sh` + checksums. Recommend fetch + checksums;
   LFS still bloats clones and the file is a build artifact.

---

## 8. Invariants that survive every refactor

1. No fabricated tool result, verdict, or score on any path, including error
   paths. A missing backend is an explicit error.
2. `MAX_QUESTIONS = 64` and `MAX_STATE_CHARS = 50000`, byte-for-byte.
3. `typed-decisions` requires explicit opt-in; never inferred.
4. Every routing decision carries a reason string comparable to the Python
   oracle.
5. `laya-routing` builds and tests without model weights.
6. One business capability per crate; one concern per file; dependencies point
   down the DAG only.
