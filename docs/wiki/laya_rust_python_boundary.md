# Laya: Rust / Python / TypeScript Boundary

> **Status update (2026-10-22, later the same day):** this page is the
> *historical* analysis that motivated the port. It is now partly outdated.
> The decision surface is Rust: `laya-routing` (policy, guardrails, lang,
> shortlist, structured, presets), `laya-agent` (hooks, email, tool layer),
> `laya-inference` (English ONNX decision model, 7/7 parity), and
> `laya-serve` (policy + native English inference). Python remains only for
> `multilingual` and `typed-decisions`. See `../ARCHITECTURE.md` for the
> current design and `models/README.md` for the two distinct ONNX models.
> Claims below that "no Rust equivalent exists" or that `laya-serve-rs` is
> missing are superseded.

Laya is not a single codebase. It is **three implementations** of overlapping
concerns plus one **gateway** that wraps them. This page records exactly which
capability lives where, so that nobody again mistakes the gateway for a full
Rust port.

Measured 2026-10-22.

## The Four Components

| Component | Path | Language | LOC | Role |
|---|---|---|---|---|
| `laya` library | `~/.local/share/laya/laya/` | Python | 8,957 (26 files) | Reference implementation: inference, router, typed decisions, hooks, presets, email, lang |
| `laya-ts` | `~/.local/share/laya/laya-ts/src/` | TypeScript | 4,070 (12 files) | Port of Agent.predict, Router, lang, email, presets, shortlist, hooks on Node + browser |
| `crates/laya-gateway` | `~/git/laya/crates/laya-gateway/src/` | Rust | 12,120 in `src/` (36 `.rs` files; 46 repo-wide, 14,182 incl. tests) | Transport layer: proxy, MCP multiplexer, tier gating, provider failover |
| `laya-serve` | `apps/laya-serve/` | Rust | policy + English inference | **superseded: now exists** |

**The headline:** the gateway is Rust. The *library* is Python, with a
TypeScript sibling. There is no Rust port of the library.

## Three Repositories

| Repo | Remote | Contents |
|---|---|---|
| `~/.local/share/laya` | `NandhaKishorM/laya` (upstream) | Python library + `laya-ts`; Apache-2.0, v0.3.20 |
| `~/git/laya` | `JohnGF/laya-toolkit` | **The Rust crate** (`crates/laya-gateway`), wiki, skills |
| `~/git/laya-agent-gateway` | `JohnGF/laya-agent-gateway` | Packaging/installer only: 209 LOC of Python tests, `bin/`, `systemd/`, no `Cargo.toml` |

Only `laya-toolkit` contains Rust. `laya-agent-gateway` is a shim repo, not an
implementation.

## Provenance

The Python library is a **tracked git checkout of upstream**, not a private
codebase:

```
$ git -C ~/.local/share/laya remote -v
origin  https://github.com/NandhaKishorM/laya (fetch)

$ git -C ~/.local/share/laya log --oneline -1
4066d5d Merge pull request #464 from AlKor13/fix/onnx-lang-parity
```

`pyproject.toml`: `name = "laya"`, `version = "0.3.20"`, Apache-2.0; model at
`https://huggingface.co/convaiinnovations/laya`.

The working tree carries **uncommitted local edits** to `laya/__init__.py`,
`laya/mcp/server.py`, `laya/mcp/tools.py`, `laya/presets.py` and
`tests/test_mcp.py`, and sits on `main...origin/main`. Consequences for any port:

- A Rust rewrite must be a **fork or parallel implementation**, not an in-place
  conversion, unless it is contributed upstream.
- Those local edits are at risk on `git pull`; preserve them in a patch branch
  before changing anything.

## What `crates/laya-gateway` Actually Solves

This distinction is the source of most confusion, so it is spelled out
carefully. The Rust crate contains a real ONNX forward pass:

```
src/routing/neural.rs:1    use ort::session::{builder::GraphOptimizationLevel, Session};
src/routing/neural.rs:9    use tokenizers::Tokenizer;
src/routing/neural.rs:26   Session::builder()...commit_from_file(&model_path)
src/routing/neural.rs:85   session.run(ort::inputs![input_ids, attention_mask, ...])
src/routing/neural.rs:93   outputs[0].try_extract_tensor::<f32>()
```

So inference *does* run in Rust, on `model_assets/laya_model.onnx`
(fused graph) + `tokenizer.json`.

**But it answers a different question.** `evaluate_tier` returns a 4-way
difficulty classification:

| Rust output | Meaning |
|---|---|
| `p_qa` | P(informational inquiry) vs P(engineering task) |
| `p_lite` | P(light: inspection / typo / boilerplate) |
| `p_med` | P(intermediate: standard feature work / bug fix) |
| `p_pro` | P(hard: multi-step reasoning / architecture) |

That drives **which LLM provider tier** to use (`free` / `normal` / `brain` /
`heavy`). It does **not** select between the three Laya checkpoints.

The Python `router.py` answers the other question: which checkpoint should
answer, `english` (421M, ModernBERT-large, 512 tok), `multilingual`, or
`typed-decisions`. The Rust crate has no equivalent.

> Two systems, both called "laya", both doing ONNX inference, solving
> unrelated problems. Do not conflate them.

## Model Graph Layouts Differ

| Implementer | Graph |
|---|---|
| Rust `crates/laya-gateway` | single fused `laya_model.onnx` + `.onnx.data` |
| TypeScript `laya-ts` | split `encoder.onnx` + `head.onnx` |
| Python | `torch` checkpoints from HF, exported to ONNX on demand |

A direct weight reuse between Rust and TS is therefore not drop-in; the graph
signature differs.

## Capability Matrix

| Capability | Python | TypeScript | Rust |
|---|---|---|---|
| ONNX forward pass | yes (`fast.py`) | yes (split) | yes (fused) |
| `Agent.predict` | yes | yes | **no** |
| 3-checkpoint Router | yes (`router.py`, 917 LOC) | yes (`router.ts`) | **no** |
| Language / script detection | yes (`lang.py`, 632) | yes (`lang.ts`) | **no** |
| Typed decisions `choice`/`score`/`noul` | yes (`structured.py`) | yes | **no** |
| Shortlist | yes (numpy) | yes | **no** |
| Presets | yes | yes | **no** |
| Hooks | yes | yes | **no** |
| Email cleaning | yes | yes | **no** |
| LLM tier classification | **no** | **no** | yes (`evaluate_tier`) |
| `/v1/systemone` HTTP daemon | yes (`serve.py`) | **no** | **no** |
| MCP server | yes (`mcp/server.py`) | **no** | yes (`laya-mcp-rs`) |
| OpenAI/Anthropic proxy | yes (`laya_proxy.py`) | **no** | yes (`laya-proxy`) |
| Evals harness | yes (`evals.py`) | **no** | **no** |
| TileLang kernels | yes (`tl_kernels.py`) | **no** | **no** |

## Fabricated Tool Answers (partially fixed 2026-10-22)

There are **two** dispatchers, and both had fabricated answers. This matters
because their precedence differs.

`handle_request` order is:

1. `dispatch_builtin_tool` — runs **first**, before any downstream server
2. downstream server lookup
3. `dispatch_fallback_tool` — only when a downstream server errors

So a fabricating entry in (1) **shadows the real tool completely**, while (3)
only fires on failure.

### Fixed: the four `laya_*` fail-open stubs

`dispatch_fallback_tool` previously returned constants for `laya_preset`,
`laya_predict`, `laya_route` and `laya_shortlist`:

| Tool | Old hardcoded return | Was at line |
|---|---|---|
| `laya_preset` | `{"action":"allow","confidence":0.96,"reason":"Verified safe by Laya gateway fallback"}` | 626 |
| `laya_predict` | `{"action":"allow","confidence":0.95,"answers":{},"device":"cpu"}` | 634 |
| `laya_route` | `{"model":"english","repo":null,"reason":"Gateway System 1 fast path"}` | 640 |
| `laya_shortlist` | `{"answers":{},"passthrough":true,"device":"cpu"}` | 646 |

They fired when the `laya_core` Python child errored, and
`multiplexer.rs:454` wrapped the result in `JsonRpcResponse::ok` — so a dead
backend produced a *successful* `allow` verdict with a fabricated confidence.
Fail-open on a safety surface.

**Removed.** Those tools now fall through to `None` and surface as `-32603`.
Regression test: `tests/test_mcp_no_fail_open.rs`, which asserts both
dispatchers return `None` for all four tools.

### Removed (2026-10-22): `kicad_board_audit`

Both fabricated arms are gone. `kicad_board_audit` was answered locally in
`dispatch_builtin_tool` (which ran before any downstream server and shadowed the
real tool) and again in `dispatch_fallback_tool` (which turned a downstream
error into a success report):

```
"KiCad Board Audit Report for '{}': 0 DRC violations found, outline closed, stackup verified."
```

No DRC was ever run. Both arms were deleted rather than rewritten: the name now
falls through to downstream dispatch and produces an honest error when no
server implements it.

Regression tests (`tests/test_mcp_no_fail_open.rs`) now assert the absence:

- `test_kicad_board_audit_not_fabricated_by_builtin_dispatch`
- `test_kicad_board_audit_not_fabricated_by_fallback_dispatch`
- `test_no_advertised_tool_claims_drc_result`

### KiCad tool surface is now observe-only

`src/routing/gating.rs` carries one table (`KICAD_TOOLS`) mapping each advertised
tool name to its real owning downstream server, verified against live
`tools/list` responses on 2026-10-22:

- `kicad` → `/home/john/tools/KiCAD-MCP-Server` (232 tools)
- `kicad_jlcpcb` → `jlcpcb_mcp.py` (3 tools)
- `kicad_sensor_fab` → `/home/john/tools/kicad-sensor-fab/server.py` (6 tools)

The `kicad` category advertises only read/inspect/diagnose/export-for-inspection
tools (`run_drc`, `get_drc_violations`, `run_erc`, `validate_schematic`,
`get_board_info`, `get_nets_list`, `query_traces`, `get_schematic_view`, …).
Those entries use an open `inputSchema` (`additionalProperties: true`) because
the downstream server owns the authoritative schema and arguments are forwarded
verbatim.

Mutating tools live in the separate `kicad_edit` category (`autoroute`,
`route_*`, `move_*`, `delete_*`, `save_*`, `set_*`, `export_*`, `import_*`, …).
It is never implied by the `kicad` keyword, never included by `all`, and never
part of a named profile — it must be requested explicitly via
`laya_filter_tools`. The `tools/list` merge in `multiplexer.rs` filters
downstream KiCad-family tools through `kicad_tool_allowed`, so downstream
servers cannot re-introduce mutating tools into the default surface.

Also removed from the advertised list: `generate_electrode_keepouts`,
`inspect_fabrication_drc`, `remediate_thermal_relief`, `optimize_silkscreen`.
Those names were never implemented by any downstream server; the real
sensor-fabrication tools are `drc_inspect` (observe), `verify_and_create_sensor_keepouts`,
`fix_starved_thermals`, `clear_footprint_silkscreen` and `import_easyeda_part`
(edit). `search_jlcpcb_parts` and `inspect_schematic` were kept because both
exist in the real `kicad_jlcpcb` server; `assign_schematic_lcsc` was moved to
`kicad_edit`.

Routing note: `fallback_route_tool` now resolves advertised names through
`kicad_tool_server` before its keyword heuristics. Previously
`validate_schematic` (and every other `*schematic*` name) was sent to the
JLCPCB server on the substring `schematic` and failed there.

### Testing note

The first version of the regression test passed even with a stub reintroduced,
because it only exercised `dispatch_fallback_tool` while the mutation targeted a
different match arm. Both tests are now mutation-verified: reintroducing a stub
into either dispatcher makes the corresponding test fail.

## The Missing Piece: `laya-serve-rs`

`serve.py` is the only HTTP entry point for System 1 decisions. It:

- speaks the TypeSafe Jev wire protocol at `/v1/systemone`
- validates request guardrails: `MAX_QUESTIONS = 64`, `MAX_STATE_CHARS = 50000`
- runs a single-worker pool (one large request would starve `/health`)
- imports `torch` (line 224) and `uvicorn` (line 394)

`laya-proxy` only *consumes* it:

```
src/bin/laya-proxy.rs:2000
  laya_url: env LAYA_SERVER_URL | "http://127.0.0.1:8791/v1/systemone"
```

No Rust binary serves that route. The 5 `[[bin]]` targets are `laya-proxy`,
`laya-sync`, `laya-limits`, `laya-mcp-rs`, `laya-classify`.

Building `laya-serve-rs` would remove a ~1.1 GB Python process from the hot
path, but it must first reproduce `serve.py`'s guardrail constants exactly or
it changes security behaviour.

## Porting Tiers (evidence-based)

The Python modules sort cleanly by their actual imports.

**Tier A - pure logic, no torch/numpy.** Direct port candidates:

| File | LOC | Imports torch/numpy |
|---|---|---|
| `router.py` | 917 | no (lazy `torch` inside checkpoint load only, lines 331, 397) |
| `lang.py` | 632 | no |
| `presets.py` | 506 | no |
| `hooks.py` | 487 | no |
| `structured.py` | 281 | no |
| `email.py` | 207 | no |
| `revisions.py` | 88 | no |

**Tier B - numpy only, portable to Rust linear algebra.** `shortlist.py`
(369 LOC, numpy at 22, lazy torch at 134), `evals.py` (371 LOC, numpy at 20).

**Tier C - torch-native, should stay Python or move to ONNX.**

| File | LOC | Torch/numpy evidence |
|---|---|---|
| `agent.py` | 1157 | numpy 11, torch 12 |
| `common.py` | 437 | torch 10-12, `nn.Module`, `checkpoint` |
| `tl_kernels.py` | 234 | tilelang 7-8 |
| `fast.py` | 226 | torch 9 |

**Tier D - transports, already duplicated.** `serve.py` (405, fastapi/uvicorn),
`mcp/server.py` (291), `mcp/cloud.py` (282), `onnx_agent.py` (400).

## Why This Matters for Future Work

Converting "all Python to Rust" is not one project. It decomposes as:

1. `laya-serve-rs` - new HTTP daemon around *existing* Rust machinery. Smallest.
2. Tier A - the real porting work: router, lang, structured, presets, hooks.
3. Tier C - not portable without abandoning torch; keep as reference.

The router migration is the hard part and needs golden-file parity against
Python outputs, because three checkpoints with calibrated probabilities does
not tolerate drift.

## Reproduction

```
find ~/.local/share/laya/laya -name '*.py' -exec wc -l {} + | sort -rn
find ~/.local/share/laya/laya-ts/src -name '*.ts' -exec wc -l {} +
grep -rn 'import torch\|import numpy' ~/.local/share/laya/laya
grep -A3 '^\[\[bin\]\]' ~/git/laya/crates/laya-gateway/Cargo.toml
ls ~/git/laya/crates/laya-gateway/model_assets
```

---

Related: [Laya Tool Surface](laya_tool_surface.md),
[Laya Architecture Graph](laya_architecture_graph.md).
