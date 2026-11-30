# Router Bench

`laya-routerbench` tests how a router handles upstream failures and what its cache
behaviour costs, from the client's side. It runs a mock of two providers, restarts the router for each scenario and
grades what the client receives. It knows nothing about the router under test, so
Laya and LiteLLM get the same scenarios.

## Run

```
tests/router-bench/run.sh
```

Results go to `target/router-bench/`: `laya.txt` and `litellm.txt` for failures,
`laya-replay.txt` and `litellm-replay.txt` for cache and cost. To see why a router
failed, run `laya-routerbench` with `ROUTER_BENCH_LOG=FILE` and `--only SCENARIO`.

## Safety

Both routers run under `bwrap` with no network, an empty home and `/run`, and fake
keys, so nothing can reach a real provider or read real credentials.

LiteLLM is pinned in `run.sh` and installed from wheels only. Do not float the
version: 1.82.7, 1.82.8 and 1.107.0 are reported as compromised PyPI releases. The
1.107.0 report and the advice to pin 1.106.2 come from a single source.

Laya's real upstream URLs are hardcoded, so the `bench-upstream` cargo feature
redirects requests to the mock through `LAYA_BENCH_UPSTREAM`
(`providers::upstream_url`). It is a build feature so that no normal binary can be
told by its environment to send provider keys elsewhere. Backends keep their real
URLs, because routing reads the provider from them.

## Scenarios

The primary (Mistral) misbehaves as listed and the fallback (Groq) always works.

| Scenario | Primary does | Passes when |
| :--- | :--- | :--- |
| `control_healthy_*` | Answers normally | The primary answers; a failure means the bench is wrong |
| `rate_limit_*`, `overloaded_503_stream`, `bad_key_401_stream` | Returns 429, 503 or 401 | A complete answer arrives |
| `context_overflow_stream` | Returns 400 context length | A complete answer arrives |
| `retry_after_respected` | Returns 429 with `Retry-After: 120` | Both requests answer and the second skips the primary |
| `cut_early_in_stream`, `cut_late_in_stream` | Drops the connection mid-stream | A complete answer arrives. An explicit error or missing `[DONE]` is partial; a cut answer presented as finished fails |
| `stalled_first_byte` | Never sends a byte | A complete answer arrives within 45 s |
| `held_open_after_done`\* | Sends `[DONE]` and keeps the connection open | The client finishes within 5 s |
| `refused_fields_stream`\* | Returns 422 for `store` and `reasoning_effort` | The primary answers; fallback is partial |
| `thought_tags_stream`\* | Wraps reasoning in `<thought>` tags | The text has no tags |

\* Written from incidents Laya already fixed, so these favour Laya. The report gives
a second score without them.

## Results, 2026-11-06

Laya with the overflow fix below, against LiteLLM 1.106.2 configured for these
failures in `tests/router-bench/litellm.yaml`.

| | Laya | LiteLLM |
| :--- | :--- | :--- |
| All 14 scenarios | 13.5 | 12.0 |
| Without Laya's 3 incident scenarios | 10.5 of 11 | 10.5 of 11 |
| `cut_late_in_stream` | partial | partial |
| `refused_fields_stream` | PASS | partial |
| `thought_tags_stream` | PASS | FAIL |

**What the bench found in Laya.** After an overflow, Laya only tries a model with a
larger window. It read that window from the model's name and ignored `context` in
`models.toml`, so it skipped a larger fallback and scored 9.5 of 11. It now uses
`free_pool::context_window`: the roster's declared `context`, or the name estimate
for a backend outside the roster.

## Cache and cost replay

`--replay` runs scripted synthetic sessions that resend a growing history, about 30k
tokens at the start, with the mock simulating a prompt cache for each provider. The
figures come from what the mock bills, not from what the router reports. Prices are
illustrative: $1 per million input tokens and $0.10 cached, for both providers. Laya's
roster is `models-replay.toml`; LiteLLM's config is `litellm-replay.yaml`.

| Session | Laya hit, cost, switches | LiteLLM hit, cost, switches |
| :--- | :--- | :--- |
| `steady`: 15 turns, no failure | 91%, $0.123, 0 | 91%, $0.123, 0 |
| `blip_3s`: 3 s outage at turn 6 | 85%, $0.161, 1 | 83%, $0.172, 2 |
| `outage_30s`: outlasts the session | 85%, $0.161, 1 | 85%, $0.161, 1 |
| `two_agents_blip_3s`: 2 sessions | 79%, $0.241, 2 | 77%, $0.251, 4 |

No turn failed. Laya stays on the warm fallback after a blip, while LiteLLM returns to
the primary when its 3 s cooldown ends. So Laya re-caches once less, but also stays on
the fallback model, which may be the lesser one.

## Swarm under quota

`--swarm` runs 8 agents of 20 turns each, 4 s apart, against per-provider rolling-minute
quotas in the mock. `--tries N` sets how often an agent retries, 2 s apart, before it
gives up on a turn. `refused` counts requests the mock rejected for being over quota.
Costs use the same illustrative prices as the replay.

`swarm_tight_quota` (Mistral 30, DeepSeek 20, Gemini 15, OpenRouter 15 rpm), patient agents:

| Router | Turns served | Hit | Cost | Switches | Refused | Worst wait | Agents finish |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| Laya, `LAYA_FREE_WAIT_SECS=0` (3 runs, identical) | 160/160 | 75% | $2.663 | 56 | 0 | 20.3 s | 103-107 s |
| LiteLLM, `order` | 160/160 | 75% | $2.663 | 56 | 18 | 20.9 s | 104-108 s |
| LiteLLM, `simple-shuffle` | 160/160 | 71% | $2.92 | 116 | not recorded | 20.9 s | 105-111 s |
| Laya, wait 60 (default) | 160/160 | 85% | $1.917 | 18 | 0 | 54.7 s | 142-345 s |

Laya at wait 20 ran twice: once the same as wait 0, once 76%, $2.544, 44 switches, 52.8 s
worst wait and 115-146 s to finish. Two runs are too few to rate it.

With `--tries 5`, agents give up sooner. Laya at wait 60 served 160/160 in all 4 runs.
Laya at wait 0 served 147-152, and LiteLLM `order` and `simple-shuffle` served 152.

`swarm_provider_dies` (Mistral dies at 30 s), patient agents: Laya at wait 0 and LiteLLM
`order` tie at 160/160, 78%, $2.456 and 32 switches, finishing in 95-103 s and 95-104 s.
Laya at wait 60 with `--tries 5` reached 84% and $1.973, finishing in 131-177 s.

**Reading it.** With the same setup, the two routers take the same path and tie on turns,
cache and cost. The wait is the real difference: it trades about 3x longer agent runs for
a higher hit rate and about 28% lower cost. Laya also stays within quota because it counts
budgets itself, where LiteLLM's `order` run hit 18 refusals.

**What the bench found in Laya.** `Budgets::rule` in `credentials/budget.rs` flattened rules
across providers, so a `model = "*"` glob under one provider also matched other providers'
models. Earlier swarm numbers were invalid because of it. Each rule now applies only to its
own `providers.toml` section. The swarm config still uses exact model names, so the numbers
above were measured without the bug.

## Running cost

`--footprint` reads `/proc` for the router and its children: 5 minutes idle, then the
tight swarm with `--tries 30`. Laya ran with `LAYA_TIER_MODE=rules` at wait 60.

| | Laya rules | LiteLLM `order` |
| :--- | :--- | :--- |
| Idle RAM | 8 MB | 299 MB |
| Idle CPU, one core | 0.00% | 0.11% |
| Peak RAM under the swarm | 38 MB | 387 MB |
| CPU for the swarm | 0.6 s | 7.0 s |
| CPU per turn | 3.7 ms | 43.8 ms |
| Install size | 15 MB binary | 629 MB venv |

The live proxy with the classifier loaded (5.3 h uptime, real but light traffic) measured
274 MB RAM, 734 MB peak, 1,138 MiB VRAM and 0.4% of one core. That CPU figure was not split
between the classifier and everything else the live proxy does. GPU power was not measured
per process.

## Limits

- The replay is synthetic. It does not capture real prompts, tier changes or real
  provider cache rules such as TTLs and minimum sizes.
- LiteLLM's 3 s cooldown drives its second switch. A longer one would stay on the
  fallback like Laya, but hold a recovered primary out for longer.
- The mock does not price output or model quality, and free-tier turns cost nothing
  whatever their hit rate.
- The swarm mock bills cost but does not model output quality. It covers chat completions
  only, without `/v1/messages`, tool calls or real provider quota behaviour.
- A mock is not a provider. Real errors vary more, and the mock needed `service_tier`
  added before LiteLLM's Groq client accepted its unary response.
- The scenarios are few and hand-picked, and each runs once, on one LiteLLM version.
- `enable_mid_stream_fallback_continuation` is on, but LiteLLM did not continue after
  the late cut. The setting may need something this config lacks.
- Timings are not a latency benchmark: each first request follows a fresh router start.
