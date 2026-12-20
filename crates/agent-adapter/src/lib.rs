//! Operator adapter above `app-host`: it projects the workspace operation
//! table as an MCP server over Streamable HTTP.
//!
//! The adapter is a layer above the host, not part of it. It reads the current
//! workspace through [`HostContext`] on every request, authenticates each
//! connection with a bearer token, and invokes workspace operations as the
//! bound actor. Hosted shell turns also expose an isolated command runner.
//! It never depends on the desktop shell or its UI toolkit.

pub mod acp;
mod adapter;
mod auth;
mod dev_mcp;
mod host;
pub mod projection;
mod registry;
mod server;

pub use adapter::{AdapterError, AgentAdapter};
pub use dev_mcp::{AgentAdapterState, start_dev_from_env};
pub use host::HostContext;
pub use registry::{ConnectionBinding, ConnectionRegistry, ConnectionScope, MIN_TOKEN_BYTES};
