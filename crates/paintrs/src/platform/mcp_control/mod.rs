//! Local MCP control socket: the running GUI hosts `pdn_core::control` ops for `paintrs-mcp`.
use crate::platform::launch;
use interprocess::local_socket::{ListenerNonblockingMode, ListenerOptions, Stream, prelude::*};
use pdn_core::app::AppWorkspace;
use pdn_core::control::{self, wire};
use serde_json::Value;
use std::collections::VecDeque;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

struct Pending {
    jobs: VecDeque<Job>,
    ctx: Option<egui::Context>,
}

struct Job {
    id: u64,
    op: String,
    params: Value,
    reply: std::sync::mpsc::Sender<wire::Response>,
}

#[derive(Clone, Default)]
pub struct Bridge(Arc<Mutex<Pending>>);

impl Default for Pending {
    fn default() -> Self {
        Self {
            jobs: VecDeque::new(),
            ctx: None,
        }
    }
}

impl Bridge {
    pub fn attach(&self, ctx: &egui::Context) {
        if let Ok(mut p) = self.0.lock() {
            p.ctx = Some(ctx.clone());
        }
    }

    fn wake(p: &Pending) {
        if let Some(ctx) = &p.ctx {
            ctx.request_repaint();
        }
    }

    fn enqueue(&self, job: Job) -> io::Result<()> {
        let mut p = self
            .0
            .lock()
            .map_err(|_| io::Error::other("MCP control queue unavailable"))?;
        if p.jobs.len() >= 64 {
            return Err(io::Error::other("MCP control queue full"));
        }
        p.jobs.push_back(job);
        Self::wake(&p);
        Ok(())
    }

    /// Runs queued control ops on the UI-thread `AppWorkspace`. Returns how many ran.
    pub fn drain(&self, app: &mut AppWorkspace, max: usize) -> usize {
        let mut ran = 0;
        while ran < max {
            let job = {
                let Ok(mut p) = self.0.lock() else {
                    break;
                };
                p.jobs.pop_front()
            };
            let Some(job) = job else {
                break;
            };
            let result = control::dispatch(app, &job.op, job.params);
            let resp = match result {
                Ok(v) => wire::Response::ok(job.id, v),
                Err(e) => wire::Response::err(job.id, e),
            };
            let _ = job.reply.send(resp);
            ran += 1;
        }
        ran
    }
}

pub struct Server {
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    pub bridge: Bridge,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Server {
    /// Starts listening for MCP control clients. `None` if the endpoint cannot be set up
    /// (GUI still runs; MCP stays headless).
    pub fn start(bridge: Bridge) -> Option<Self> {
        match Self::start_inner(bridge.clone()) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("paint.rs: MCP control socket unavailable: {e}");
                None
            }
        }
    }

    fn start_inner(bridge: Bridge) -> io::Result<Self> {
        let dir = launch::ipc_directory()?;
        remove_stale(&dir)?;
        let endpoint = endpoint(&dir)?;
        let options = launch::secure_listener(
            ListenerOptions::new()
                .name(endpoint)
                .nonblocking(ListenerNonblockingMode::Both),
        )?;
        let listener = options.create_sync()?;
        let stop = Arc::new(AtomicBool::new(false));
        let running = stop.clone();
        let incoming = bridge.clone();
        let worker = thread::Builder::new()
            .name("paint.rs mcp-control".into())
            .spawn(move || {
                while !running.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok(stream) => {
                            let bridge = incoming.clone();
                            let _ = thread::Builder::new()
                                .name("paint.rs mcp-client".into())
                                .spawn(move || {
                                    if let Err(e) = handle_client(stream, &bridge) {
                                        eprintln!("paint.rs MCP control client: {e}");
                                    }
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => {
                            eprintln!("paint.rs MCP control listener: {e}");
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
            bridge,
        })
    }
}

fn handle_client(mut stream: Stream, bridge: &Bridge) -> io::Result<()> {
    loop {
        let req = match wire::read_request(&mut stream) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        bridge.enqueue(Job {
            id: req.id,
            op: req.op,
            params: req.params,
            reply: tx,
        })?;
        let resp = rx
            .recv()
            .map_err(|_| io::Error::other("MCP control UI reply lost"))?;
        wire::write_frame(&mut stream, &resp)?;
    }
}

fn endpoint(dir: &Path) -> io::Result<interprocess::local_socket::Name<'static>> {
    #[cfg(unix)]
    {
        use interprocess::local_socket::{GenericFilePath, ToFsName};
        dir.join(wire::ENDPOINT_LEAF)
            .to_fs_name::<GenericFilePath>()
    }
    #[cfg(windows)]
    {
        use interprocess::local_socket::{GenericNamespaced, ToNsName};
        let _ = dir;
        "paint.rs-mcp-control".to_ns_name::<GenericNamespaced>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::{Duration, Instant};

    #[test]
    fn drain_runs_dispatch_on_workspace() {
        let bridge = Bridge::default();
        let mut app = AppWorkspace::default();
        let (tx, rx) = std::sync::mpsc::channel();
        bridge
            .enqueue(Job {
                id: 1,
                op: "color_set".into(),
                params: json!({ "primary": "#00FF00" }),
                reply: tx,
            })
            .unwrap();
        assert_eq!(bridge.drain(&mut app, 8), 1);
        let resp = rx.recv().unwrap();
        assert!(resp.error.is_none());
        assert_eq!(resp.ok.unwrap()["primary"], "#00FF00");
    }

    #[test]
    fn socket_roundtrip_color_set() {
        let bridge = Bridge::default();
        let server = Server::start(bridge.clone()).expect("MCP control listen");
        let mut app = AppWorkspace::default();
        let client = thread::spawn(|| {
            let dir = launch::ipc_directory().unwrap();
            let name = endpoint(&dir).unwrap();
            let mut stream = interprocess::local_socket::ConnectOptions::new()
                .name(name)
                .wait_mode(interprocess::ConnectWaitMode::Timeout(Duration::from_secs(1)))
                .connect_sync()
                .expect("connect MCP control");
            wire::write_frame(
                &mut stream,
                &wire::Request {
                    id: 42,
                    op: "color_set".into(),
                    params: json!({ "primary": "#0000FF" }),
                },
            )
            .unwrap();
            wire::read_response(&mut stream).unwrap()
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if bridge.drain(&mut app, 8) > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let resp = client.join().unwrap();
        assert_eq!(resp.id, 42);
        assert_eq!(resp.ok.unwrap()["primary"], "#0000FF");
        assert_eq!(app.primary_color.blue, 255);
        assert_eq!(app.primary_color.red, 0);
        drop(server);
    }
}

fn remove_stale(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::fs;
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        fn uid() -> u32 {
            // SAFETY: geteuid has no arguments or memory contract.
            unsafe { libc::geteuid() }
        }
        let file = dir.join(wire::ENDPOINT_LEAF);
        match fs::symlink_metadata(&file) {
            Ok(m) if m.file_type().is_socket() && m.uid() == uid() => fs::remove_file(file),
            Ok(_) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe stale MCP control endpoint",
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
    #[cfg(windows)]
    {
        let _ = dir;
        Ok(())
    }
}
