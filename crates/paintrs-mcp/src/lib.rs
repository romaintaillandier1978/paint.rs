//! MCP server exposing paint.rs (`pdn-core`) operations to LLM clients.
//! Attaches to a running GUI when the local control socket is up; otherwise headless.
pub mod remote;
pub mod server;
pub mod session;

pub use server::{PaintServer, serve_stdio};
pub use session::Session;
