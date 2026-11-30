# Context size is the harness's job

Laya does not compact conversations or shorten tool output. The harness owns the
history and resends it every turn, so OpenCode and Pi do their own compaction.

## What was removed on 2026-11-05

| Removed | Why |
|---------|-----|
| `compact`, `/compact`, and `yes` or `y` on a large session | The trim lasted one request, because the harness resent the full history next turn. It also dropped context with no summary, and any `yes` could trigger it. |
| The `[Laya Advisory]` footer | It added text to model replies, and that text then stayed in history. |
| Shortening old tool output and `LAYA_PRESERVE_PREFIX` | It was already off by default, because it rewrote bytes the provider had cached. |

Old `[Laya Advisory]` footers are still stripped from history. `MissReason::Compaction`
stays because `cache_stats.json` has earlier records of it.

## What is still measured

`context_chars` counts message text, both plain strings and text parts. Tier
selection, the Groq size check and telemetry use it. It leaves out tool call
arguments and images, so it underestimates.

`get_model_context_thresholds` lets failover skip models too small for the
conversation.
