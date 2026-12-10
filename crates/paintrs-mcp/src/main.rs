//! paint.rs Model Context Protocol server (stdio).
//!
//! Logging goes to stderr so stdout stays free for JSON-RPC.
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into()))
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    tracing::info!("starting paintrs-mcp");
    paintrs_mcp::serve_stdio().await
}
