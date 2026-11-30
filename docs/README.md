# ⚡ laya-toolkit

[![Rust](https://img.shields.io/badge/Gateway-Rust%202024-orange.svg)](crates/laya-gateway/)
(MIT %2F Apache-2.0 Dual)
[![VRAM](https://img.shields.io/badge/GPU%20VRAM-0%20MB%20(CPU%20AVX2)-brightgreen.svg)]()
[![Proxy](https://img.shields.io/badge/OpenAI%20API-Port%204000-blue.svg)]()

> **The Private Companion Suite & Control Plane for the Laya System 1 Decision Layer.**
> Fast, zero-token classification, dynamic 5-tier cost routing, live model market intelligence, continuous context micro-pruning, and repository triage for autonomous coding agents.

> **Scope note (2026-10-22, updated).** This repository is the product: Rust
> transport (proxy, MCP multiplexer, tier gating, provider failover) plus the
> decision surface — routing policy, guardrails, language detection, typed
> questions, shortlist, presets and the English ONNX decision model. Python is
> retained only as an on-demand fallback for the `multilingual` and
> `typed-decisions` checkpoints, which have no ONNX export in this repo.
> See [ARCHITECTURE.md](ARCHITECTURE.md) for the current design; the historical
> Rust/Python/TypeScript analysis is in
> [wiki/laya_rust_python_boundary.md](wiki/laya_rust_python_boundary.md).

---

## 🗺️ System Topology & How Everything Connects

The diagram below illustrates how client agents, CLI utilities, system services, the in-memory neural engine, and external model providers interconnect:

```mermaid
flowchart TD
    subgraph Clients["🤖 Supported Coding Harnesses"]
        CLAUDE["Claude Code (claude)<br><i>(Subscription + MCP Mode)</i>"]
        AGY["Antigravity CLI (agy)<br><i>(Direct Google API + MCP Tools)</i>"]
        OC["OpenCode (oc)<br><i>(Proxy Mode + MCP Tools)</i>"]
        AI["Aider (ai)<br><i>(Proxy Mode)</i>"]
        PI["Pi CLI (pi)<br><i>(Proxy + MCP Mode)</i>"]
    end

    subgraph UserInterface["🖥️ Shell & Service Control"]
        FISH_UP["laya-up (Fish)"]
        FISH_DOWN["laya-down (Fish)"]
        SYSTEMD["systemd user unit<br><code>laya-proxy.service</code>"]
    end

    subgraph Tooling["🛠️ CLI Management Utilities"]
        SYNC["laya-sync<br><i>Market & Steering</i>"]
        LIMITS["laya-limits<br><i>Rate & Quota Probe</i>"]
        FILES["laya-files<br><i>Repo Triage & Brief</i>"]
        AGY_ROUTE["agy-route<br><i>Pre-flight tier launcher</i>"]
    end

    subgraph StateStorage["💾 Local Storage & Config"]
        CONFIG["~/.local/share/laya/models_catalog.json<br><code>active_routing</code> overrides"]
        KEYS["~/.config/credentials/api_keys.env<br>or <code>/run/user/1000/credentials/</code>"]
        BRIEF["AI_TRIAGE.md<br><i>(Linked in AGENTS.md)</i>"]
    end

    subgraph Gateway["⚡ Laya Unified Rust Gateway (:4000)"]
        PROXY["laya-proxy<br><i>(Axum / Tokio / Hyper)</i>"]
        
        subgraph DecisionEngine["🧠 System 1 Decision Layer"]
            ONNX["ModernBERT ONNX<br><i>Level-3 Graph Opt (AVX2 CPU)</i><br><b>0 MB GPU VRAM</b>"]
            HEUR["Dual-Engine AST Heuristics<br><i>Diffs vs Scaffold / Size</i>"]
        end

        subgraph ContextEngine["✂️ Attention & Context Optimizer"]
            PRUNE["Continuous Micro-Pruning<br><i>(JSON Semantic Anchor + KV Prefix Stability)</i>"]
            CEIL["Model-Aware Context Ceilings<br><i>(DeepSeek / Claude / Gemini / Llama)</i>"]
            COMPACT["Session Compactor<br><i>(Preserves system + task + recent turns)</i>"]
        end

        subgraph Resilience["🛡️ Resiliency & Safeguards"]
            BREAKER["In-Memory 401 Circuit Breaker"]
            LOOP_BREAKER["Runaway Agent Loop Breaker<br><i>(Halts recursive tool error spirals)</i>"]
            TTFT_HEDGE["TTFT Streaming Hedging<br><i>(3.0s boundary fallback)</i>"]
            FAILOVER["Multi-Tier Failover Chain"]
            SANITIZER["Parameter Sanitizer & Token Clamp"]
            TRACE["Semantic Trace Engine<br><i>(X-Laya-Trace-Id Telemetry)</i>"]
        end
    end

    subgraph MCPServer["🔌 Native Laya MCP Server"]
        MCP["laya_preset<br>laya_predict<br>laya_status<br>laya_filter_tools"]
    end

    subgraph GoogleDirect["🌐 Google Cloud / DeepMind Infrastructure"]
        GOOGLE_API["Direct Google LLM Endpoints<br>(Gemini 3.8 Flash / 3.1 Pro)"]
    end

    subgraph Providers["☁️ External Upstream Providers (via :4000)"]
        FREE["Tier 1: Free Cloud Pool<br>• Groq (Llama 3.3 70B)<br>• OpenRouter :free<br>• Gemini 3.5 Flash-Lite / Free ($0.00)"]
        NORMAL["Tier 2: Dual Workhorse<br>• Gemini 3.8 Flash (Student Grant $0.00)<br>• DeepSeek V3 Direct ($0.27/1M)"]
        BRAIN["Tier 3: Deep Reasoner<br>• DeepSeek R1 Wholesale ($0.55/1M)"]
        HEAVY["Tier 4: Frontier Architect<br>• Claude Sonnet 4.5 ($3.00/1M)"]
        LOCAL["Tier 5: Local Offline<br><i>(Reserved for GPU >16 GB VRAM)</i>"]
    end

    %% Proxy Client Connections
    OC -->|"POST /v1/chat/completions"| PROXY
    AI -->|"POST /v1/chat/completions"| PROXY
    PI -->|"POST /v1/chat/completions"| PROXY
    OC -.->|"Dynamic MCP (stdio)"| MCP
    PI -.->|"Dynamic MCP (stdio)"| MCP
    CLAUDE -.->|"Dynamic MCP (:4100 / stdio)"| MCP

    %% AGY Connections: Direct to Google + Laya via MCP / Pre-flight
    AGY -->|"Direct completions (OAuth)"| GOOGLE_API
    AGY -.->|"Mid-flight queries"| MCP
    MCP -.->|"Evaluates via System 1"| ONNX
    AGY_ROUTE -->|"Pre-flight classification"| ONNX
    AGY_ROUTE -->|"Launches with chosen model"| AGY

    %% Management Connections
    FISH_UP -->|"systemctl --user start"| SYSTEMD
    FISH_DOWN -->|"systemctl --user stop"| SYSTEMD
    SYSTEMD -.->|"Manages Lifecycle"| PROXY

    SYNC -->|"Scans 450+ models / promos"| FREE
    SYNC -->|"Writes routing overrides"| CONFIG
    CONFIG -.->|"Hot-reloads on turn"| PROXY
    KEYS -.->|"Secure Key Ingestion"| PROXY
    KEYS -.->|"Health Probe"| LIMITS
    LIMITS -->|"Pings & Queries Quotas"| NORMAL

    FILES -->|"Scans repo & BIDS data"| BRIEF
    BRIEF -.->|"Read by agent on launch"| OC
    BRIEF -.->|"Read by agent on launch"| AI
    BRIEF -.->|"Read by agent on launch"| CLAUDE
    BRIEF -.->|"Read by agent on launch"| PI

    %% Gateway Internal Flow
    PROXY --> PRUNE
    PRUNE --> ONNX
    PRUNE --> HEUR
    ONNX --> SANITIZER
    HEUR --> SANITIZER
    SANITIZER --> BREAKER
    BREAKER --> FAILOVER

    %% Provider Routing
    FAILOVER -->|"Tier: free"| FREE
    FAILOVER -->|"Tier: normal"| NORMAL
    FAILOVER -->|"Tier: brain"| BRAIN
    FAILOVER -->|"Tier: heavy"| HEAVY
    FAILOVER -.->|"Tier: local (redirects to free)"| LOCAL

    %% Feedback loop
    FAILOVER --> CEIL
    CEIL --> COMPACT
```

---

## 🔄 Turn-by-Turn Request Lifecycle

Every completion request passing through `laya-proxy` is processed through the following deterministic pipeline:

```mermaid
sequenceDiagram
    autonumber
    actor Agent as Coding Agent (OpenCode / Aider / Pi)
    participant Gateway as laya-proxy (:4000)
    participant Context as Attention & Micro-Pruner
    participant Engine as ModernBERT ONNX (CPU)
    participant Sanitize as Sanitizer & Circuit Breaker
    participant Upstream as Target Provider (DeepSeek / Gemini / Claude)

    Agent->>Gateway: POST /v1/chat/completions (model="auto" or tier)
    Gateway->>Context: Inspect context size & history
    alt Context has stale tool logs (> 2 turns old, > 1500 chars)
        Context->>Context: Micro-prune logs to head (400 chars) + tail (400 chars)
    end

    Gateway->>Engine: Run sub-100ms classification forward pass
    Engine-->>Gateway: Chosen tier ('free', 'normal', 'brain', 'heavy')

    alt Tier is 'normal' (Workhorse)
        Gateway->>Gateway: Evaluate AST (Diff/patch vs Scaffold/size)
        Note over Gateway: Diffs -> DeepSeek V3 ($0.27/M)<br>Scaffold / Context >20k -> Gemini 3.8 Flash (Grant)
    end

    Gateway->>Sanitize: Sanitize parameters (clamp max_tokens, strip unsupported flags)
    Sanitize->>Sanitize: Filter disabled keys via In-Memory Circuit Breaker

    Gateway->>Upstream: Forward request (Stream or Unary)
    
    alt Upstream returns 401 / UNAUTHENTICATED
        Gateway->>Gateway: Mark key disabled in circuit breaker & failover to next backend
    else Upstream returns MALFORMED_FUNCTION_CALL
        Gateway->>Gateway: Failover to fallback workhorse
    end

    Upstream-->>Gateway: HTTP 200 Response stream / payload

    Gateway-->>Agent: Deliver completions response with custom headers<br>(x-laya-dispatched-model, x-laya-tier, x-laya-provider)
```

---

## 🗃️ Repository Structure

```
laya-toolkit/
├── bin/                          # Symlinked binaries (~/.local/bin)
│   ├── laya-proxy                # Unified Rust Gateway (compiled binary)
│   ├── laya-sync                 # Model market sync & dynamic steering (compiled binary)
│   ├── laya-limits               # Real-time provider quota & health inspector (compiled binary)
│   └── laya-files                # Task-aware repository triage & onboarding brief (Python 3)
│
├── config/
│   ├── fish/functions/           # Fish shell functions for 100% on-demand control
│   │   ├── laya-up.fish          # Starts gateway & verifies health (0 MB GPU VRAM)
│   │   └── laya-down.fish        # Shuts down services & frees all memory
│   └── systemd/user/             # Systemd user services
│       ├── laya-proxy.service    # Gateway service definition with libonnxruntime linking
│       └── laya-serve.service    # Rust policy + English inference on :8791
│
├── apps/                         # Thin binaries, one crate per executable
│   ├── laya-proxy/               # Unified Rust Gateway (OpenAI + Anthropic surface)
│   ├── laya-serve/               # Policy + guardrails + English ONNX inference
│   ├── laya-mcp-server/          # MCP multiplexer over stdio JSON-RPC
│   ├── laya-classify/            # Offline tier-classification console
│   ├── laya-limits/              # Provider quota & health inspector
│   └── laya-sync/                # Model market sync & dynamic steering
│
├── crates/                       # Libraries (business logic; no `main`)
│   ├── laya-gateway/             # Providers, routing, cache, credentials, security
│   │   ├── lib/
│   │   │   └── libonnxruntime.so # Embedded ONNX runtime dynamic library
│   │   ├── model_assets/         # Embedded zero-token System 1 model
│   │   │   ├── laya_model.onnx   # ModernBERT model weights
│   │   │   └── tokenizer.json    # Tokenizer definition
│   │   └── src/
│   │       ├── lib.rs            # Library exports
│   │       ├── cache/            # Response cache and provider usage records
│   │       ├── config/           # Secure RAM-disk & vault credential loaders
│   │       ├── credentials/      # Credential tags, account state, cooldown policy
│   │       ├── providers/        # Provider drivers (DeepSeek, Gemini, Groq, OpenRouter)
│   │       ├── routing/          # ONNX neural evaluator, AST heuristics, micro-pruner, catalog
│   │       └── security/         # Secret scrubbing
│   ├── laya-mcp/                 # MCP multiplexer, tool gating, KiCad catalog
│   ├── laya-routing/             # Deterministic routing policy (no weights)
│   └── laya-types/               # Shared contracts and error taxonomy
│
├── bin/                          # Launcher shims (symlinked into ~/.local/bin)
│   ├── laya-serve-rs             # Compatibility alias -> laya-serve
│   └── laya-mcp-rs               # Compatibility alias -> laya-mcp-server
│
├── skills/
│   └── laya-router/              # Coding agent skill (SKILL.md) for task classification
│
├── wiki/
│   └── laya_gatekeeper.md        # Technical architecture notes and operational runbook
│
├── install.sh                    # Symlink installer for ~/.local/bin, fish, and systemd
├── FEATURES.md                   # Complete exhaustive feature specification
└── README.md                     # Project documentation & topology maps
```

---

## 🌟 Core Component Breakdown

### 1. `laya-proxy` — Unified Gateway & Gatekeeper
* **Port**: `http://127.0.0.1:4000/v1`
* **Zero GPU VRAM Policy**: Runs the embedded ModernBERT ONNX decision engine entirely on CPU with AVX2 optimizations and 6 worker threads. Consumes **0 MB GPU VRAM**, leaving consumer GPUs (e.g. RTX 2060 6 GB) entirely available for desktop compositors, video rendering, and gaming.
* **Semantic Trace Engine**: Attaches `x-laya-trace-id: trc_<epoch_hex>_<rand_hex>` to all streaming and unary responses, tracking micro-prune byte deltas ($\Delta_{pruned}$), latency, and backend routing.
* **Continuous Micro-Pruning & Semantic Anchors**: Automatically compresses noisy tool execution outputs ($> 1500$ chars) older than 2 turns. If output is JSON, folds it into a valid JSON envelope (`{"_laya_semantic_anchor": true}`) to prevent bracket hallucination.
* **KV-Cache Prefix Protection**: System prompts and initial task goals are strictly protected from mutation or pruning, guaranteeing byte-exact prefix match for DeepSeek's automatic 64k prefix cache (90% discount).
* **The "Runaway Agent" Loop Breaker**: Detects recursive self-correction death spirals (3+ consecutive tool/compiler errors on the same target), halting execution and injecting a safeguard warning before wasting quota. Supports user override with `'force'`.
* **TTFT Streaming Hedging**: Enforces a 3.0s Time-To-First-Token boundary on workhorse streams, seamlessly failing over to backup engines if upstream queues stall, with automatic exemption for DeepSeek R1 reasoning.
* **Multi-Tier Routing Matrix**:
  * `free` $\rightarrow$ OpenRouter free pool, Groq Llama 3.3 70B, Gemini 3.5 Flash-Lite / Free.
  * `normal` $\rightarrow$ Intelligent dual workhorse: Gemini 3.8 Flash (Student Grant) for large context ($> 20\text{k}$) / scaffolds, DeepSeek V3 ($0.27/\text{M}$) for surgical diffs.
  * `brain` $\rightarrow$ DeepSeek R1 Reasoner Direct Wholesale ($0.55/\text{M}$).
  * `heavy` $\rightarrow$ Claude Sonnet 4.5 via OpenRouter ($3.00/\text{M}$).

### 2. `laya-sync` — Market Intelligence & Real-Time Steering
* Audits live model availability, pricing drops, and active promotions across 450+ models on OpenRouter.
* Provides **live hot-reload steering** without restarting the proxy:
  ```bash
  laya-sync --workhorse auto     # Restore smart dual-engine (diffs -> DeepSeek, scaffold -> Gemini)
  laya-sync --workhorse gemini   # Lock workhorse to Gemini 3.8 Flash (burn student grant)
  laya-sync --workhorse deepseek # Lock workhorse to DeepSeek V3 Direct ($0.27/M)
  laya-sync --prefer-free        # Steer normal coding turns to active free endpoints
  laya-sync -l                   # View recent calls, selected tiers, and context char counts
  ```

### 3. `laya-limits` — Provider Health & Quotas Inspector
* Pings Google AI Studio and DeepSeek Direct with live sub-token probes.
* Renders real-time RPM, TPM, and daily request caps (RPD) across Free and Paid accounts.
* Immediately identifies when a free key is quota-exhausted (`429 QUOTA EXHAUSTED`) versus rate-limited.

### 4. `laya-files` — Task-Aware Repository Triage
* Classifies repository files using Laya's decision engine to determine which belong in pair-programming context versus noisy artifacts.
* Automatically ignores over 50 binary/weight formats, lockfiles, and noise directories.
* Generates an actionable markdown onboarding brief (`AI_TRIAGE.md`):
  * Repository facts (branch, HEAD, remote origin).
  * Directory layout file distribution.
  * **Neuroimaging BIDS dataset inventory** with statistical power warnings when sample sizes are under-powered ($N \le 2$).
  * Relevance-ranked file table and suggested reading order.
  * Automatic link insertion into `AGENTS.md` via `--link`.

---

## 🚀 Quick Start

### Prerequisites
* Linux (x86_64 with AVX2 support)
* Rust & Cargo (edition 2024)
* Python 3.10+ (for `laya-files`)
* Systemd & Fish Shell (optional, for daemon & shell helpers)
* Provider API keys configured in `~/.config/credentials/api_keys.env` or environment:
  * `OPENROUTER_API_KEY`
  * `DEEPSEEK_API_KEY`
  * `GEMINI_API_KEY` (Free Tier)
  * `GEMINI_API_KEY_PAID` (Paid / Student Grant)
  * `GROQ_API_KEY`

### Installation
Run the installer to symlink all binaries, fish functions, and systemd units:

```bash
cd ~/git/laya
./install.sh
systemctl --user daemon-reload
```

To compile binaries from source after modifications:
```bash
cd ~/git/laya
cargo build --release
cp target/release/laya-proxy target/release/laya-sync target/release/laya-limits bin/
# Optional: laya-serve, laya-mcp-server, laya-classify are separate app crates
cargo build --release -p laya-serve -p laya-mcp-server -p laya-classify
```

`bin/laya-serve-rs` and `bin/laya-mcp-rs` are compatibility shims that exec the
renamed binaries, so older configs keep working.

### Render HTML video over MCP

`rdreh-mcp` exposes `render_html_video` in the `video` category. Search for
`hyperframes` on the meta surface or enable `video` with `laya_filter_tools`
on the category surface. The tool takes absolute `composition_path` and
`output_path` values and an optional `preset` of `draft`, `looks` (default),
or `delivery`. Use trusted local HTML and a new `.mp4` path. The result
includes the path and the duration measured by `ffprobe`.

Install HyperFrames under `~/.local/share/laya/hyperframes` with
`npm install --prefix ~/.local/share/laya/hyperframes hyperframes@0.9.104`,
provide `hyperframes` on the server's PATH, or set `LAYA_HYPERFRAMES_BIN` to
an executable. The host also needs Node.js 22+, FFmpeg with `ffprobe`, and
Chromium or a HyperFrames-compatible browser.

---

## 🎮 Daily Operational Cheat Sheet

### Starting & Stopping
Services are **100% on-demand** and never autostart on system boot:

```bash
laya-up       # Starts gateway on :4000 (verifies health, 0 MB GPU VRAM)
laya-down     # Terminates gateway & releases all memory back to OS
```

### Launching Coding Agents
```bash
claude        # Launch Claude Code (Anthropic subscription + Laya MCP on :4100/stdio)
agy           # Launch Antigravity CLI (Google OAuth + Laya MCP & agy-route)
oc            # Launch OpenCode routed through Laya Gateway (:4000)
ai            # Launch Aider routed through Laya Gateway (:4000)
pi            # Launch Pi CLI (routed through Laya Gateway / MCP)
```

### Supported Harnesses Matrix

| Harness | Primary Endpoint | Laya Integration Mode | Key Capabilities |
|---|---|---|---|
| **Claude Code (`claude`)** | Anthropic Direct (Subscription) | Native MCP (`:4100` HTTP or stdio) | Dynamic tool gating, repo triage (`laya-files`), System 1 verification |
| **Antigravity CLI (`agy`)** | Google DeepMind API (OAuth) | Native MCP + `agy-route` launcher | Pre-flight tier classification, meta-tools (`laya_route`, `laya_filter_tools`) |
| **OpenCode (`oc`)** | Laya Gateway (`:4000`) | Proxy + Native MCP (`stdio`) | Automatic tier routing, context micro-pruning, circuit breaker, tool gating |
| **Aider (`ai`)** | Laya Gateway (`:4000`) | Proxy (`/v1/chat/completions`) | Dual workhorse routing (diffs -> DeepSeek V3), prompt cache affinity |
| **Pi (`pi`)** | Laya Gateway (`:4000`) | Proxy + Native MCP (`stdio`) | Lightweight agent flow, token clamp, dynamic MCP tool dispatch |

### Monitoring & Telemetry
```bash
# Watch real-time decisions, character counts, and model routing in journalctl
journalctl --user -u laya-proxy -f

# Inspect the last 15 decisions without following
journalctl --user -u laya-proxy -n 15 --no-pager

# View formatted turn history table
laya-sync -l

# Check live provider quotas and endpoint health
laya-limits

# Query proxy status directly
curl -s http://127.0.0.1:4000/health | jq
```

### Onboarding an Agent to a New Task
```bash
# Generate orientation brief and link it into AGENTS.md
laya-files --repo ~/git/my-project --brief "Refactor auth middleware to JWT" --link
```

---

## 🔒 Secret Hygiene

Credentials and API keys are strictly forbidden from being committed to git.
Before pushing changes, run the audit scanner:

```bash
grep -rniE "sk-[a-z0-9]{16}|ghp_|client_secret['\"]?\s*[:=]\s*['\"]|BEGIN [A-Z ]*PRIVATE KEY" .
```

---

## 📚 Further Reading

* [FEATURES.md](FEATURES.md) — Comprehensive technical specification of all features and subsystems.
* [ROADMAP.md](ROADMAP.md) / [TODO.md](TODO.md) — Universal provider roadmap (Claude Code, OpenAI Codex, Anthropic Direct, Cerebras).
* [wiki/laya_gatekeeper.md](wiki/laya_gatekeeper.md) — Architectural deep-dive, hardware threshold guidelines, and runbooks.
* [skills/laya-router/SKILL.md](skills/laya-router/SKILL.md) — AI agent skill definition for mid-flight task routing.
