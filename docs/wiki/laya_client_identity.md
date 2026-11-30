# Client identity in the proxy

The proxy names the tool behind a request so it can label logs and telemetry and
publish the prompt for that tool's MCP server. Routing, tier reuse and cache
affinity do not use the name: they key on the request body's fingerprint.

## How a client is named

For requests with no `x-opencode-client` header, `client_name` in
`apps/laya-proxy/src/handlers/prompt_path.rs` checks, in order:

1. The `x-laya-client` header, keeping only letters, digits, `-` and `_`.
2. A user agent starting `claude-cli`, or `x-app: cli`: `claude`.
3. A user agent starting `Anthropic/`: `pi` on the Anthropic API.
4. Anything else: `unknown`.

Before 2026-11-05, step 4 fell back to `agy` on chat completions and `claude` on
`/v1/messages`. Pi on the OpenAI API was labelled `agy`, so `pi.prompt` was never
written, and any unidentified request overwrote `agy.prompt`.

A tool on the OpenAI API must identify itself. Pi does this with a `headers` entry
in `~/dotfiles/config/pi/models.json`.

## Prompt channels

The proxy writes the latest prompt under `/tmp/laya_prompts/`, and the MCP server
reads it to rotate tool categories.

| Request | Channel |
|---------|---------|
| Has `x-opencode-directory` | `<workspace key>.prompt` |
| Named client | `<client>.prompt` |
| `unknown` | Nothing is written |

The MCP server picks the same file from `--client` or the `client` query parameter.
With no usable client name it reads `agy.prompt`.

## Known limit

Two sessions of the same tool share a channel unless the tool sends its workspace,
as OpenCode does. A per-session channel is not possible today, because a model
request and an MCP connection carry no shared session ID. Sessions on the fixed
`meta` tool surface do not rotate tools, so they are not affected by this.
