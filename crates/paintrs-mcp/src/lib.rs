//! Headless MCP server exposing paint.rs (`pdn-core`) operations to LLM clients.
pub mod server;
pub mod session;

pub use server::{PaintServer, serve_stdio};
pub use session::Session;
