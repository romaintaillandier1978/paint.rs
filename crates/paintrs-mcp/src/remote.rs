//! Client for the local paint.rs MCP control socket (GUI attach).
use pdn_core::control::wire::{self, Request, Response};
use serde_json::Value;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const CONNECT_MS: u64 = 200;

pub type Stream = interprocess::local_socket::Stream;

fn private_directory() -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::fs;
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        fn uid() -> u32 {
            // SAFETY: geteuid has no arguments or memory contract.
            unsafe { libc::geteuid() }
        }
        fn validate(dir: &std::path::Path) -> io::Result<()> {
            let m = fs::symlink_metadata(dir)?;
            if !m.is_dir() || m.uid() != uid() || m.mode() & 0o777 != 0o700 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe paint.rs MCP IPC directory",
                ));
            }
            Ok(())
        }
        let root = if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            let runtime = PathBuf::from(runtime);
            validate(&runtime)?;
            runtime
        } else {
            let root = PathBuf::from(if cfg!(target_os = "macos") {
                "/private/tmp"
            } else {
                "/tmp"
            });
            let base = fs::symlink_metadata(&root)?;
            if !base.is_dir()
                || (base.uid() != 0 && base.uid() != uid())
                || base.mode() & 0o1000 == 0
            {
                return Err(io::Error::other("unsafe MCP IPC parent"));
            }
            root
        };
        let dir = root.join(format!("paint.rs-{}", uid()));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        validate(&dir)?;
        Ok(dir)
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| io::Error::other("LOCALAPPDATA unavailable"))?;
        Ok(PathBuf::from(base).join("paint.rs-launch"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(io::Error::other("MCP control unsupported"))
    }
}

fn endpoint_name() -> io::Result<interprocess::local_socket::Name<'static>> {
    #[cfg(unix)]
    {
        use interprocess::local_socket::{GenericFilePath, ToFsName};
        private_directory()?
            .join(wire::ENDPOINT_LEAF)
            .to_fs_name::<GenericFilePath>()
    }
    #[cfg(windows)]
    {
        use interprocess::local_socket::{GenericNamespaced, ToNsName};
        "paint.rs-mcp-control".to_ns_name::<GenericNamespaced>()
    }
}

/// Tries to connect to a running GUI. Returns Err if none is listening (fallback to headless).
pub fn try_connect() -> io::Result<Stream> {
    let until = Instant::now() + Duration::from_millis(CONNECT_MS);
    let name = endpoint_name()?;
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "MCP control connect",
        ));
    }
    let stream = interprocess::local_socket::ConnectOptions::new()
        .name(name)
        .wait_mode(interprocess::ConnectWaitMode::Timeout(left))
        .nonblocking_stream(false)
        .connect_sync()?;
    Ok(stream)
}

pub fn call(stream: &mut Stream, id: u64, op: &str, params: Value) -> Result<String, String> {
    let req = Request {
        id,
        op: op.to_string(),
        params,
    };
    wire::write_frame(stream, &req).map_err(|e| e.to_string())?;
    let resp: Response = wire::read_response(stream).map_err(|e| e.to_string())?;
    if resp.id != id {
        return Err(format!(
            "control response id mismatch: expected {id}, got {}",
            resp.id
        ));
    }
    match (resp.ok, resp.error) {
        (Some(v), _) => Ok(v.to_string()),
        (None, Some(e)) => Err(e),
        (None, None) => Err("empty control response".into()),
    }
}
