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
    /// When false, enqueue fails and drain rejects remaining jobs without mutating the document.
    accepting: bool,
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
            accepting: true,
        }
    }
}

impl Bridge {
    pub fn attach(&self, ctx: &egui::Context) {
        if let Ok(mut p) = self.0.lock() {
            p.ctx = Some(ctx.clone());
        }
    }

    /// Allows control ops again (new MCP server session).
    pub fn open(&self) {
        if let Ok(mut p) = self.0.lock() {
            p.accepting = true;
        }
    }

    /// Rejects queued and future ops immediately (MCP off / server drop).
    pub fn reject_all(&self) {
        let jobs = if let Ok(mut p) = self.0.lock() {
            p.accepting = false;
            std::mem::take(&mut p.jobs)
        } else {
            VecDeque::new()
        };
        for job in jobs {
            let _ = job
                .reply
                .send(wire::Response::err(job.id, "MCP control disabled"));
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
        if !p.accepting {
            return Err(io::Error::other("MCP control disabled"));
        }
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
                if !p.accepting {
                    let rejected = std::mem::take(&mut p.jobs);
                    drop(p);
                    for job in rejected {
                        let _ = job
                            .reply
                            .send(wire::Response::err(job.id, "MCP control disabled"));
                    }
                    break;
                }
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

/// Tracks live client streams so "MCP off" can wake / drop them, not only stop accept().
struct ClientHub {
    stop: AtomicBool,
    /// Clones of connected streams. On Unix they share the open-file description, so flipping
    /// non-blocking / recv timeout here unblocks a read on the handler's stream.
    peers: Mutex<Vec<Stream>>,
}

impl ClientHub {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            stop: AtomicBool::new(false),
            peers: Mutex::new(Vec::new()),
        })
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn track(&self, stream: &Stream) -> io::Result<()> {
        use interprocess::TryClone;
        let peer = stream.try_clone()?;
        self.peers
            .lock()
            .map_err(|_| io::Error::other("MCP client hub lock poisoned"))?
            .push(peer);
        Ok(())
    }

    /// Stops accepting work and wakes idle readers so established sessions disconnect.
    fn disconnect_all(&self) {
        self.stop.store(true, Ordering::Release);
        let peers = self
            .peers
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        for peer in peers {
            // Shared open-file description on Unix: unblocks a blocking read on the original.
            let _ = peer.set_recv_timeout(Some(Duration::from_millis(1)));
            let _ = peer.set_nonblocking(true);
            drop(peer);
        }
    }
}

pub struct Server {
    hub: Arc<ClientHub>,
    worker: Option<thread::JoinHandle<()>>,
    pub bridge: Bridge,
}

impl Drop for Server {
    fn drop(&mut self) {
        // Fail queued ops and refuse new ones before waking sockets, so an in-flight client
        // cannot still mutate the document after "MCP off".
        self.bridge.reject_all();
        self.hub.disconnect_all();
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
                // Poll accept for shutdown, but keep each client's stream blocking:
                // an idle MCP client must not be disconnected with WouldBlock.
                .nonblocking(ListenerNonblockingMode::Accept),
        )?;
        let listener = options.create_sync()?;
        bridge.open();
        let hub = ClientHub::new();
        let accept_hub = hub.clone();
        let incoming = bridge.clone();
        let worker = thread::Builder::new()
            .name("paint.rs mcp-control".into())
            .spawn(move || {
                while !accept_hub.stopped() {
                    match listener.accept() {
                        Ok(stream) => {
                            if accept_hub.stopped() {
                                break;
                            }
                            let bridge = incoming.clone();
                            let client_hub = accept_hub.clone();
                            let _ = thread::Builder::new()
                                .name("paint.rs mcp-client".into())
                                .spawn(move || {
                                    if let Err(e) = handle_client(stream, &bridge, &client_hub) {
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
            hub,
            worker: Some(worker),
            bridge,
        })
    }
}

fn idle_read_retry(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn handle_client(mut stream: Stream, bridge: &Bridge, hub: &ClientHub) -> io::Result<()> {
    // macOS may inherit O_NONBLOCK from the listening socket on accept.
    stream.set_nonblocking(false)?;
    // Periodic wake so "MCP off" can observe `stop` even while paintrs-mcp is idle.
    let _ = stream.set_recv_timeout(Some(Duration::from_millis(200)));
    let _ = hub.track(&stream);
    loop {
        if hub.stopped() {
            return Ok(());
        }
        let req = match wire::read_request(&mut stream) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) if idle_read_retry(&e) => {
                if hub.stopped() {
                    return Ok(());
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        if hub.stopped() {
            return Ok(());
        }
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
        if hub.stopped() {
            return Ok(());
        }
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
    use std::sync::Mutex as StdMutex;
    use std::time::{Duration, Instant};

    /// The control endpoint is process-global; socket tests must not overlap.
    static IPC: StdMutex<()> = StdMutex::new(());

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
        let _ipc = IPC.lock().unwrap();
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
            // MCP initialization and user turns leave the connection idle.
            thread::sleep(Duration::from_millis(100));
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

    #[test]
    fn drop_server_disconnects_idle_client() {
        let _ipc = IPC.lock().unwrap();
        let bridge = Bridge::default();
        let server = Server::start(bridge).expect("MCP control listen");
        let connected = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let flag = connected.clone();
        let finished = done.clone();
        let client = thread::spawn(move || {
            let dir = launch::ipc_directory().unwrap();
            let name = endpoint(&dir).unwrap();
            let mut stream = interprocess::local_socket::ConnectOptions::new()
                .name(name)
                .wait_mode(interprocess::ConnectWaitMode::Timeout(Duration::from_secs(1)))
                .connect_sync()
                .expect("connect MCP control");
            flag.store(true, Ordering::Release);
            // Block in a framed read until the server tears the session down.
            let err = wire::read_response(&mut stream).expect_err("idle client must disconnect");
            assert!(
                matches!(
                    err.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::Other
                ),
                "unexpected disconnect error: {err:?}"
            );
            finished.store(true, Ordering::Release);
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !connected.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(connected.load(Ordering::Acquire), "client never connected");
        // Give the server thread time to accept + track the client before teardown.
        thread::sleep(Duration::from_millis(50));
        drop(server);
        client.join().expect("client thread");
        assert!(done.load(Ordering::Acquire));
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
