//! Inbound endpoint families, one module per family. `*_stream` / `*_unary`
//! hold the failover executors that the public handlers delegate to.

// Upstream generation can pause between chunks, especially during tool calls.
const STREAM_IDLE_TIMEOUT_SECS: u64 = 60;

pub(crate) mod anthropic;
pub(crate) mod anthropic_stream;
pub(crate) mod anthropic_unary;
pub(crate) mod cache;
pub(crate) mod chat;
pub(crate) mod chat_stream;
pub(crate) mod chat_unary;
pub(crate) mod credentials;
pub(crate) mod free_pool;
pub(crate) mod gemini_proxy;
pub(crate) mod models;
pub(crate) mod prompt_path;
pub(crate) mod redact;
pub(crate) mod system;
pub(crate) mod tool_filter;
