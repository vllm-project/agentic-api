pub(crate) mod approval;
mod bounded_http;
pub mod client;
pub mod handler;
pub mod pool;
mod propagation;
pub mod registry;
mod server_connection;

pub use approval::McpApprovalError;
pub use client::{McpClient, McpError, McpOperation};
pub use handler::{McpDiscoveredHandler, McpHandler};
pub use pool::{McpClientPool, McpServerEntry};
pub(crate) use server_connection::McpServerConnection;

pub(crate) mod messages;
mod tool_choice;
