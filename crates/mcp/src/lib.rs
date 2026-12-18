//! Model Context Protocol (MCP) JSON-RPC 2.0 stdio server and async JobManager.

pub mod job_manager;
pub mod server;
pub mod tools;

pub use job_manager::JobManager;
pub use server::{run_mcp_stdio_server, McpServerConfig};
