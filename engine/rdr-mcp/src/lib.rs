//! Laya MCP tool surface: the multiplexer, downstream child clients,
//! prompt/category gating and the static tool catalogs (KiCad, cloud, device).
//!
//! This crate owns what the gateway *advertises and forwards* to MCP servers.
//! It does not route models or talk to inference providers: routing policy
//! lives in `rdr-routing`, transport envelopes in `rdr-types`.
//!
//! Invariant: every advertised tool resolves to a real downstream tool or
//! returns an explicit unsupported/unavailable error. No tool may return a
//! constant that claims work was performed.

pub mod catalog;
pub mod cloud_runner;
pub mod downstream;
pub mod gating;
mod hyperframes;
pub mod hub_runner;
pub mod meta;
pub mod multiplexer;
pub mod native;
pub mod predictor;
pub mod registry;

pub use downstream::{ChildMcpClient, ChildServerConfig};
pub use multiplexer::{Hub, McpGateway, SessionConfig};
