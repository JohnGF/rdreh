//! Contracts shared by the Laya crates: data shapes and error taxonomy only.
//!
//! No I/O, no business logic, and no dependency on any other Laya crate. Anything that
//! decides, validates or talks to a backend belongs in `rdr-routing`, `rdr-inference` or
//! an app crate instead.

pub mod error;
pub mod jsonrpc;

pub use error::{LayaError, Result};
pub use jsonrpc::{JsonRpcError, JsonRpcRequest, JsonRpcResponse};
