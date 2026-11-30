# ⚡ Laya Unified Rust Gateway & Dynamic Gatekeeper

The **Laya Gateway** (`http://127.0.0.1:4000/v1`) is a unified, high-performance **Rust binary** (`crates/laya-gateway`) that intercepts OpenAI-compatible agent requests (`opencode`, `aider`) and routes each turn in **< 100ms** using an embedded, in-memory **ModernBERT ONNX decision engine** (AVX2 CPU execution, 0 MB GPU VRAM).

---

## 🎯 5-Tier Architecture Overview

| Tier | Role | Target Model & Backend | Pricing & Limits | Typical Tasks |
| :--- | :--- | :--- | :--- | :--- |
| **1. `free`** | Zero-Cost Cloud | OpenRouter `:free` pool / Groq Llama 3.3 70B / Gemini Flash-Lite | **$0.00** | Conceptual questions, broad explanations, doc summaries |
| **2. `normal`** | Dual-Workhorse Coding | **Auto Dual-Engine**:<br>• **Gemini 3.8 Flash Paid**: Scaffold, large context (>20k), architecture doc (Burns $60 Student Grant until Jul 2027)<br>• **DeepSeek V3 Direct**: Precision diffs, patches, AST edits (Wholesale $0.27/M) | **$0.00** (Grant) / **$0.27/M** | Daily coding workhorse, scaffolding, full file generation, unit tests |
| **3. `brain`** | Deep Logic / R1 | Direct DeepSeek R1 (Reasoner Wholesale) | **$0.55 / 1M** | Algorithmic puzzles, math proofs, concurrency debugging |
| **4. `heavy`** | Frontier Architect | Claude Sonnet 4.5 via OpenRouter | **$3.00 / 1M** | System architecture, full multi-file SWE, repo refactors |

---

## ⚙️ Service Control (100% On-Demand)

None of the AI models autostart on system boot to conserve RAM and GPU VRAM.

```bash
# Start Laya Unified Rust Gateway on :4000 (includes embedded System 1 ModernBERT)
laya-up

# Stop all local AI services and release 100% of memory
laya-down

# Check real-time service status
systemctl --user status laya-proxy
```

---

## 🔍 Monitoring & Inspection

### 1. Watch Live Stream Logs
Watch real-time routing decisions, latency, prompt character counts, and tier choices as you use OpenCode or Aider:
```bash
journalctl --user -u laya-proxy -f
```

To see the last 15 decisions without following:
```bash
journalctl --user -u laya-proxy -n 15 --no-pager
```

### 2. Inspect Recent Turn History Table
View a formatted CLI table showing recent prompts, context length, selected tier, and dispatched model:
```bash
laya-sync -l
# or
laya-sync --history
```

### 3. Inspect Live Provider Rate Limits & Quotas
Inspect real-time RPM, TPM, and daily request caps across Free and Paid accounts:
```bash
laya-limits
```

### 4. Query Proxy Endpoints
```bash
# Check subsystem health and active tier bindings
curl -s http://127.0.0.1:4000/health | jq

# Return recent routing decisions as JSON
curl -s http://127.0.0.1:4000/history | jq

# Check OpenAI-compatible models catalog
curl -s http://127.0.0.1:4000/v1/models | jq
```

### 5. Multi-Project Swarm Workspace (`laya-swarm` / `agent-swarm`)
Launch the dedicated multi-agent cockpit connected directly to live Laya telemetry (Window 0):
```bash
laya-swarm        # or agent-swarm
```
See [agent_swarm.md](agent_swarm.md) for full workspace navigation, 4-shell quadrant layout, and single-key shortcuts.

### 6. Antigravity (`agy`) Context Ingestion Hook
While `agy` communicates directly with Google Cloud / DeepMind endpoints without proxying LLM tokens through Laya, Antigravity's lifecycle hook (`hooks.json` -> `laya-agy-hook`) automatically captures each prompt snippet, context size, model name, and conversation ID on `PreInvocation`. It ingests the telemetry into `http://127.0.0.1:4000/history` and logs to `~/.local/share/laya/agy_telemetry.jsonl`, giving Laya full session context without defining or intercepting the LLM model turns.

---

## 🎮 Agent Commands

- **OpenCode**: Launch with auto-boot and Laya gatekeeper:
  ```bash
  oc
  ```
- **Aider**: Launch with auto-boot and Laya gatekeeper:
  ```bash
  ai
  ```

---

## 🔄 Dynamic Steering via `laya-sync`

`laya-sync` scans 450+ models from OpenRouter, tracks promotions/free endpoints, and allows live routing overrides without restarting services:

```bash
laya-sync                     # Scan and display 4-tier market dashboard
laya-sync -l / --history      # View real-time table of recent calls, dispatched models & context size
laya-sync --workhorse free    # Lock workhorse to Gemini 3.5 Flash Free ($0.00 - 10k RPD / 1M Context)
laya-sync --workhorse groq    # Lock workhorse to Groq Cloud Free ($0.00 LPU)
laya-sync --workhorse gemini  # Lock workhorse to Gemini 3.8 Flash (burn $60 Student Grant)
laya-sync --workhorse deepseek# Lock workhorse to DeepSeek V3 Direct Wholesale ($0.27/M)
laya-sync --workhorse auto    # Restore heuristic dual-engine (diffs -> DeepSeek, scaffold/large -> Gemini)
laya-sync -a / --auto         # Auto-optimize tiers based on BYOK, promos & free tiers
laya-sync --set-heavy <slug>  # Override heavy tier (e.g. anthropic/claude-sonnet-4.5)
laya-sync --set-brain <slug>  # Override brain tier (e.g. deepseek/deepseek-r1)
laya-sync --set-normal <slug> # Override normal workhorse (e.g. deepseek/deepseek-chat)
laya-sync --set-free <slug>   # Override free tier (e.g. gemini-3.5-flash)
laya-sync --prefer-free       # Route normal & free tiers to Gemini 3.5 Flash Free ($0.00)
laya-sync --reset             # Reset all overrides back to clean defaults
```

---

## 💡 Future Local Inference Note (Hardware Upgrade: GPU > 16 GB VRAM)

- **Current State (RTX 2060 6 GB)**:
  - Local LLM daemon (`llama-server.service`) is disabled to enforce a strict **0 MB VRAM** policy.
  - A 3B local model would consume 2.5–3 GB VRAM and produces code far inferior to free cloud endpoints (`openrouter/free`, Groq 70B) or DeepSeek V3 ($0.27/M).
  - VRAM is preserved 100% for the Wayland desktop compositor, browser hardware acceleration, and graphic workflows.

- **Re-evaluation Trigger (GPU > 16 GB VRAM)**:
  - Once the system is upgraded to a dedicated GPU with **> 16 GB VRAM** (e.g., RTX 4080 16GB, RTX 3090/4090 24GB, or a high-VRAM workstation):
    1. Re-enable `llama-server.service` targeting high-quality local weights:
       - `Qwen 2.5 Coder 14B / 32B Instruct` (Q4_K_M or Q5_K_M).
       - `DeepSeek R1 Distill Qwen 14B / 32B`.
    2. Re-enable the `"local"` target in `laya-proxy.rs` (`resolve_explicit_model` and `resolve_tier_backend`) pointing to `:18080`.
    3. Update `laya-sync.rs` and `opencode.json` to expose local offline inference.

- **Strict Invariant: Explicit On-Demand Only**:
  - Heavy local LLMs must **never** be enabled at system boot (`systemctl --user enable` is strictly forbidden).
  - Memory/VRAM must remain 100% free for gaming, video rendering, CAD, and desktop workloads by default.
  - Local inference must only run when explicitly invoked by the user (via `laya-up` or manual command) and immediately stopped with `laya-down`.

---

## Multi-Agent Orchestration Patterns (agy & opencode)

The Laya gateway and companion tools enforce three core orchestration principles to eliminate context bloat and token waste across multi-agent sessions:

### 1. Thin Orchestrator -> Focused Workers (The Standard Pattern)
- **Coordinator context**: Holds high-level awareness (task goal, repo tree summary, interfaces/signatures, operational checklist). Never reads raw implementation files into its context.
- **Worker context**: Pass only target file(s), relevant interfaces/types (extracted via `laya-files --worker-scope`), and explicit constraints.
- **Return contract**: Workers return concise summaries, unified diffs, or structured JSON payloads; never dump intermediate tool traces or scratchpads.

### 2. Worker Fan-Out -> Consolidator (Map-Reduce)
- When auditing large codebases, searching call sites, or linting subtrees:
- Spawn parallel lightweight worker agents (`flash_lite` or `flash` tier) to inspect specific directories or AST branches.
- Workers distill findings into structured minimal reports; the orchestrator synthesizes the result without loading all source files into its parent window.

### 3. Context Inheritance Decision Gates
- Inheriting the full, large parent context is strictly restricted to:
  1. **Deep cross-module semantic coupling**: Diagnosing emergent bugs (race conditions, distributed tracing, cross-layer protocol mismatches).
  2. **Global architectural refactoring**: Enforcing stylistic consistency or migrating breaking API changes across hundreds of interdependent call sites in one coherent pass.

### CLI Tools
```bash
# Classify task topology and context scoping policy:
laya-router orchestrate "fix race condition in websocket session pool"
laya-router orchestrate "audit all repositories for security leaks and summarize"
laya-router orchestrate "add unit test for password hashing in auth.py"

# Extract strictly scoped worker context:
laya-files --worker-scope src/module_a.py src/types.ts --task "Implement retry logic"
```


