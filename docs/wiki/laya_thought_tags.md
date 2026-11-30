# `<thought>` tags and failover

Some models write reasoning into normal assistant text, for example
`<thought>Let's check foo.py</thought>`. Gemma 4 on AI Studio does this.

## The failure

On 2026-11-05 a Pi session ended early. Mistral rejected the turn, so it failed
over to Gemma, which wrote these tags next to its tool calls. When Gemma hit its
rate limit the session moved to Gemini 3.5 Flash, which wrote only a `<thought>`
block and stopped. Pi treats a turn with no tool call as finished.

Gemini copying the tag from history is the likely cause, not a proven one.

## What the gateway does

`crates/laya-gateway/src/routing/thought_tags.rs` handles blocks at the start of
a message only. Prose that mentions the tag is left alone.

| Where | Change |
|-------|--------|
| Assistant history sent upstream (`sanitize_history`) | Tags removed, text kept, so a message never becomes empty. |
| Streamed replies (`ManagedStream`) | Thoughts move from `delta.content` to `delta.reasoning_content`. |
| Unary replies (`chat_unary`) | Thoughts move from `message.content` to `message.reasoning_content`, before the response cache. |
| `/v1/messages` on a non-Anthropic backend | Same filter, run on the backend's OpenAI-format reply before translation. |

The history rewrite is the same on
every turn, so the prefix stays stable. A session whose history already has tags
misses the prompt cache once.

The stream filter holds a partial tag or a partial SSE line until it can decide.
After the first real text it passes bytes straight through, and streams with no
leading block keep their exact bytes. Replies from Anthropic itself are not rewritten.

There is no toggle.

## Known limits

- A reply that is only a thought, with no tool call, still ends the turn. It now
  shows up as reasoning instead of text. Retrying such replies on another model
  has not been built.
- Reasoning fields go back upstream if the client returns them. They are stripped
  for Groq and Mistral only.
- `/v1/messages` clients on a non-Anthropic backend never see the thought text,
  because the translation to Anthropic format drops `reasoning_content`.
- Only `<thought>` is handled. Add other tags when a model is seen using them.
