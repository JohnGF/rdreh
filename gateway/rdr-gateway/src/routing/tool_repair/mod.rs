//! Modular tool-call repair pipeline.
//!
//! - T1 (`dialect`): deterministic extraction of tool calls from every upstream
//!   encoding we have observed (XML tags, Hermes/Qwen JSON, Qwen3-Coder
//!   parameters, Mistral `[TOOL_CALLS]`, fenced JSON, bare JSON, flattened
//!   `Executed tool …` markers, `Tool Call:` markers).
//! - T2 (`schema`): argument repair for near-JSON payloads (trailing commas,
//!   single quotes, Python literals, object-vs-string arguments).
//! - `pipeline`: the client-aware façade used by the streaming layer.

pub mod dialect;
pub mod pipeline;
pub mod schema;

pub use pipeline::{extract_all_tool_calls, repair_tool_call, Extractor};
pub use dialect::{extract_history_safe, ExtractOrigin};
