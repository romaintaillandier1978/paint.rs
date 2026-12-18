//! MCP session: either a local headless `AppWorkspace` thread, or a remote attach to a running
//! `paintrs` GUI over the local control socket.
//!
//! When the GUI control socket appears later (user enables MCP in the window), a headless session
//! promotes itself to remote on the next tool call — unless `PAINTRS_MCP_HEADLESS` is set.
use crate::remote;
use pdn_core::app::AppWorkspace;
use pdn_core::automation::{StrokeEvent, ensure_document};
use pdn_core::control;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

type Job = Box<dyn FnOnce(&mut AppWorkspace) + Send>;

enum Backend {
    Local { tx: Sender<Job> },
    Remote { stream: Mutex<remote::Stream> },
}

#[derive(Clone)]
pub struct Session {
    backend: Arc<Mutex<Backend>>,
    next_id: Arc<AtomicU64>,
    force_headless: Arc<AtomicBool>,
}

impl Session {
    pub fn new() -> Self {
        let force_headless = std::env::var_os("PAINTRS_MCP_HEADLESS").is_some();
        if !force_headless
            && let Ok(stream) = remote::try_connect()
        {
            tracing::info!("attached to running paint.rs GUI");
            return Self {
                backend: Arc::new(Mutex::new(Backend::Remote {
                    stream: Mutex::new(stream),
                })),
                next_id: Arc::new(AtomicU64::new(1)),
                force_headless: Arc::new(AtomicBool::new(false)),
            };
        }
        tracing::info!("no GUI control socket; starting headless engine");
        let (tx, rx): (Sender<Job>, Receiver<Job>) = mpsc::channel();
        thread::Builder::new()
            .name("paintrs-mcp-engine".into())
            .spawn(move || {
                let mut app = AppWorkspace::default();
                ensure_document(&mut app, 800, 600, 96.0);
                while let Ok(job) = rx.recv() {
                    job(&mut app);
                }
            })
            .expect("spawn paint.rs MCP engine thread");
        Self {
            backend: Arc::new(Mutex::new(Backend::Local { tx })),
            next_id: Arc::new(AtomicU64::new(1)),
            force_headless: Arc::new(AtomicBool::new(force_headless)),
        }
    }

    pub fn is_remote(&self) -> bool {
        self.backend
            .lock()
            .map(|b| matches!(*b, Backend::Remote { .. }))
            .unwrap_or(false)
    }

    /// If still headless and a GUI control socket is up, switch to remote for live edits.
    fn promote_if_gui_ready(&self) {
        if self.force_headless.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut backend) = self.backend.lock() else {
            return;
        };
        if matches!(*backend, Backend::Remote { .. }) {
            return;
        }
        let Ok(stream) = remote::try_connect() else {
            return;
        };
        tracing::info!("attached to running paint.rs GUI");
        *backend = Backend::Remote {
            stream: Mutex::new(stream),
        };
    }

    fn call_local<R, F>(&self, tx: &Sender<Job>, f: F) -> R
    where
        R: Send + 'static,
        F: FnOnce(&mut AppWorkspace) -> R + Send + 'static,
    {
        let (rtx, rrx) = mpsc::channel();
        tx.send(Box::new(move |app| {
            let _ = rtx.send(f(app));
        }))
        .expect("MCP engine thread alive");
        rrx.recv().expect("MCP engine reply")
    }

    fn call_op(&self, op: &str, params: Value) -> Result<String, String> {
        self.call_op_inner(op, params, /* retry_on_disconnect */ true)
    }

    /// Like [`Self::call_op`], but never retries after a broken control socket.
    /// Used for multi-step writes (`paint_batch`) where a reconnect could hide an
    /// uncertain partial mutation.
    fn call_op_no_retry(&self, op: &str, params: Value) -> Result<String, String> {
        self.call_op_inner(op, params, /* retry_on_disconnect */ false)
    }

    fn call_op_inner(
        &self,
        op: &str,
        params: Value,
        retry_on_disconnect: bool,
    ) -> Result<String, String> {
        self.promote_if_gui_ready();
        let backend = self
            .backend
            .lock()
            .map_err(|_| "MCP session lock poisoned".to_string())?;
        match &*backend {
            Backend::Local { tx } => {
                let op = op.to_string();
                let tx = tx.clone();
                drop(backend);
                self.call_local(&tx, move |app| control::dispatch(app, &op, params))
                    .map(|v| v.to_string())
            }
            Backend::Remote { stream } => {
                let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                let mut guard = stream
                    .lock()
                    .map_err(|_| "control socket lock poisoned".to_string())?;
                let result = remote::call(&mut guard, id, op, params.clone());
                drop(guard);
                drop(backend);
                // Socket died (GUI quit / MCP toggled off): optionally try one reconnect.
                // Never retry after an uncertain multi-step write.
                if result.is_err()
                    && retry_on_disconnect
                    && !self.force_headless.load(Ordering::Relaxed)
                    && let Ok(stream) = remote::try_connect()
                {
                    if let Ok(mut backend) = self.backend.lock() {
                        *backend = Backend::Remote {
                            stream: Mutex::new(stream),
                        };
                    }
                    let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                    let backend = self
                        .backend
                        .lock()
                        .map_err(|_| "MCP session lock poisoned".to_string())?;
                    if let Backend::Remote { stream } = &*backend {
                        let mut guard = stream
                            .lock()
                            .map_err(|_| "control socket lock poisoned".to_string())?;
                        return remote::call(&mut guard, id, op, params);
                    }
                }
                result
            }
        }
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Session {
    pub fn document_new(&self, width: u32, height: u32, dpi: f64) -> Result<String, String> {
        self.call_op("document_new", json!({ "width": width, "height": height, "dpi": dpi }))
    }

    pub fn document_open(&self, path: String) -> Result<String, String> {
        self.call_op("document_open", json!({ "path": path }))
    }

    pub fn document_save(&self, path: Option<String>) -> Result<String, String> {
        self.call_op("document_save", json!({ "path": path }))
    }

    pub fn document_close(&self, index: Option<usize>) -> Result<String, String> {
        self.call_op("document_close", json!({ "index": index }))
    }

    pub fn document_list(&self) -> Result<String, String> {
        self.call_op("document_list", Value::Null)
    }

    pub fn document_activate(&self, index: usize) -> Result<String, String> {
        self.call_op("document_activate", json!({ "index": index }))
    }

    pub fn edit_perform(&self, action_id: String) -> Result<String, String> {
        self.call_op("edit_perform", json!({ "action_id": action_id }))
    }

    pub fn edit_undo(&self) -> Result<String, String> {
        self.call_op("edit_undo", Value::Null)
    }

    pub fn edit_redo(&self) -> Result<String, String> {
        self.call_op("edit_redo", Value::Null)
    }

    pub fn layer_list(&self) -> Result<String, String> {
        self.call_op("layer_list", Value::Null)
    }

    pub fn layer_add(&self) -> Result<String, String> {
        self.call_op("layer_add", Value::Null)
    }

    pub fn layer_import(&self, params: Value) -> Result<String, String> {
        self.call_op_no_retry("layer_import", params)
    }

    pub fn layer_replace(&self, params: Value) -> Result<String, String> {
        self.call_op_no_retry("layer_replace", params)
    }

    pub fn layer_export(&self, params: Value) -> Result<String, String> {
        self.call_op_no_retry("layer_export", params)
    }

    pub fn layer_op(&self, op: String, index: Option<usize>) -> Result<String, String> {
        self.call_op("layer_op", json!({ "op": op, "index": index }))
    }

    pub fn layer_set_active(&self, index: usize) -> Result<String, String> {
        self.call_op("layer_set_active", json!({ "index": index }))
    }

    pub fn layer_reorder(&self, from: usize, to: usize) -> Result<String, String> {
        self.call_op("layer_reorder", json!({ "from": from, "to": to }))
    }

    pub fn layer_set_properties(
        &self,
        index: usize,
        name: Option<String>,
        visible: Option<bool>,
        opacity: Option<u8>,
        blend_mode: Option<String>,
    ) -> Result<String, String> {
        self.call_op(
            "layer_set_properties",
            json!({
                "index": index,
                "name": name,
                "visible": visible,
                "opacity": opacity,
                "blend_mode": blend_mode,
            }),
        )
    }

    pub fn image_resize(
        &self,
        width: u32,
        height: u32,
        mode: Option<String>,
        gamma_linear: Option<bool>,
        dpi: Option<f64>,
    ) -> Result<String, String> {
        self.call_op(
            "image_resize",
            json!({
                "width": width,
                "height": height,
                "mode": mode,
                "gamma_linear": gamma_linear,
                "dpi": dpi,
            }),
        )
    }

    pub fn image_canvas_size(
        &self,
        width: u32,
        height: u32,
        anchor: Option<String>,
        fill: Option<String>,
        dpi: Option<f64>,
    ) -> Result<String, String> {
        self.call_op(
            "image_canvas_size",
            json!({
                "width": width,
                "height": height,
                "anchor": anchor,
                "fill": fill,
                "dpi": dpi,
            }),
        )
    }

    pub fn image_transform(&self, transform: String) -> Result<String, String> {
        self.call_op("image_transform", json!({ "transform": transform }))
    }

    pub fn image_crop_to_selection(&self) -> Result<String, String> {
        self.call_op("image_crop_to_selection", Value::Null)
    }

    pub fn image_flatten(&self) -> Result<String, String> {
        self.call_op("image_flatten", Value::Null)
    }

    pub fn effect_list(&self, query: Option<String>) -> Result<String, String> {
        self.call_op("effect_list", json!({ "query": query }))
    }

    pub fn effect_schema(&self, id: String) -> Result<String, String> {
        self.call_op("effect_schema", json!({ "id": id }))
    }

    pub fn effect_apply(&self, id: String, values: Option<Value>) -> Result<String, String> {
        self.call_op("effect_apply", json!({ "id": id, "values": values }))
    }

    pub fn effect_repeat(&self) -> Result<String, String> {
        self.call_op("effect_repeat", Value::Null)
    }

    pub fn inspect_state(&self) -> Result<String, String> {
        let result = self.call_op("inspect_state", Value::Null)?;
        let mut state: Value = serde_json::from_str(&result).map_err(|e| e.to_string())?;
        state["backend"] = json!(if self.is_remote() { "gui" } else { "headless" });
        Ok(state.to_string())
    }

    pub fn inspect_preview(
        &self,
        layer: Option<usize>,
        max_side: Option<u32>,
    ) -> Result<String, String> {
        self.call_op(
            "inspect_preview",
            json!({ "layer": layer, "max_side": max_side }),
        )
    }

    pub fn color_get(&self) -> Result<String, String> {
        self.call_op("color_get", Value::Null)
    }

    pub fn color_set(
        &self,
        primary: Option<String>,
        secondary: Option<String>,
        swap: Option<bool>,
    ) -> Result<String, String> {
        self.call_op(
            "color_set",
            json!({ "primary": primary, "secondary": secondary, "swap": swap }),
        )
    }

    pub fn tool_list(&self) -> Result<String, String> {
        self.call_op("tool_list", Value::Null)
    }

    pub fn tool_select(&self, tool_id: String) -> Result<String, String> {
        self.call_op("tool_select", json!({ "tool_id": tool_id }))
    }

    pub fn tool_get_settings(&self, tool_id: Option<String>) -> Result<String, String> {
        self.call_op("tool_get_settings", json!({ "tool_id": tool_id }))
    }

    pub fn tool_set_settings(
        &self,
        tool_id: Option<String>,
        settings: Value,
    ) -> Result<String, String> {
        self.call_op(
            "tool_set_settings",
            json!({ "tool_id": tool_id, "settings": settings }),
        )
    }

    pub fn tool_stroke(
        &self,
        tool_id: Option<String>,
        events: Vec<StrokeEvent>,
    ) -> Result<String, String> {
        let events: Vec<Value> = events
            .into_iter()
            .map(|e| match e {
                StrokeEvent::Down { x, y, button, mods } => {
                    json!({ "kind": "down", "x": x, "y": y, "button": button, "mods": mods })
                }
                StrokeEvent::Move { x, y } => json!({ "kind": "move", "x": x, "y": y }),
                StrokeEvent::Up { x, y, button } => {
                    json!({ "kind": "up", "x": x, "y": y, "button": button })
                }
                StrokeEvent::Pen {
                    phase,
                    x,
                    y,
                    pressure,
                } => json!({ "kind": "pen", "phase": phase, "x": x, "y": y, "pressure": pressure }),
                StrokeEvent::Key { combo } => json!({ "kind": "key", "combo": combo }),
                StrokeEvent::Wait { ms } => json!({ "kind": "wait", "ms": ms }),
                StrokeEvent::Commit => json!({ "kind": "commit" }),
            })
            .collect();
        self.call_op(
            "tool_stroke",
            json!({ "tool_id": tool_id, "events": events }),
        )
    }

    pub fn text_create(
        &self,
        text: String,
        x: f64,
        y: f64,
        color: Option<String>,
        editable: Option<bool>,
    ) -> Result<String, String> {
        self.call_op(
            "text_create",
            json!({
                "text": text,
                "x": x,
                "y": y,
                "color": color,
                "editable": editable,
            }),
        )
    }

    pub fn text_update(
        &self,
        layer: usize,
        text: Option<String>,
        x: Option<f64>,
        y: Option<f64>,
        color: Option<String>,
    ) -> Result<String, String> {
        self.call_op(
            "text_update",
            json!({
                "layer": layer,
                "text": text,
                "x": x,
                "y": y,
                "color": color,
            }),
        )
    }

    pub fn content_aware_fill(&self, values: Option<Value>) -> Result<String, String> {
        self.call_op("content_aware_fill", json!({ "values": values }))
    }

    pub fn selection_op(&self, op: String) -> Result<String, String> {
        self.call_op("selection_op", json!({ "op": op }))
    }

    /// Ordered batch of typed ops on the active document (one control round-trip).
    /// Does not reconnect after a broken socket — an error may mean a partial write.
    pub fn paint_batch(
        &self,
        operations: Value,
        preview: Option<bool>,
        preview_layer: Option<usize>,
        preview_max_side: Option<u32>,
    ) -> Result<String, String> {
        self.paint_batch_for_document(None, operations, preview, preview_layer, preview_max_side)
    }

    pub fn paint_batch_for_document(
        &self,
        expected_document_id: Option<u64>,
        operations: Value,
        preview: Option<bool>,
        preview_layer: Option<usize>,
        preview_max_side: Option<u32>,
    ) -> Result<String, String> {
        self.call_op_no_retry(
            "paint_batch",
            json!({
                "expected_document_id": expected_document_id,
                "operations": operations,
                "preview": preview.unwrap_or(false),
                "preview_layer": preview_layer,
                "preview_max_side": preview_max_side,
            }),
        )
    }
}

#[cfg(test)]
impl Session {
    /// Builds a session that talks to a dead remote control socket (disconnect tests).
    fn from_remote_stream_for_test(stream: remote::Stream) -> Self {
        Self {
            backend: Arc::new(Mutex::new(Backend::Remote {
                stream: Mutex::new(stream),
            })),
            next_id: Arc::new(AtomicU64::new(1)),
            // Allow the reconnect path to be considered so call_op_no_retry is what blocks it.
            force_headless: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdn_core::automation::StrokeEvent;
    use pdn_core::control::wire;
    use std::sync::atomic::AtomicUsize;

    fn headless_session() -> Session {
        // SAFETY: test-only env to avoid attaching to a developer's open GUI.
        unsafe { std::env::set_var("PAINTRS_MCP_HEADLESS", "1") };
        Session::new()
    }

    #[test]
    fn png_roundtrip_in_one_document() {
        let s = headless_session();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.png");
        s.document_new(40, 30, 96.0).unwrap();
        s.color_set(Some("#FF0000".into()), None, None).unwrap();
        s.selection_op("select_all".into()).unwrap();
        s.selection_op("fill".into()).unwrap();
        let args = json!({"path":path,"index":0});
        s.layer_export(args.clone()).unwrap();
        assert!(s.layer_export(args).is_err());
        let before: Value = serde_json::from_str(&s.inspect_preview(Some(0), Some(0)).unwrap()).unwrap();
        s.document_new(40, 30, 96.0).unwrap();
        let out = s.paint_batch(json!([
            {"op":"text_create","text":"Salut","x":0,"y":0},
            {"op":"text_update","layer":1,"color":"#FF0000"},
            {"op":"layer_import","path":path,"fit":"exact","name":"Cat"},
            {"op":"layer_op","action":"delete","index":1},
            {"op":"layer_set_active","index":1}
        ]), Some(true), Some(1), Some(0)).unwrap();
        let result: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(result["ok"], true, "{result}");
        assert_eq!(result["preview"]["base64"], before["base64"]);
        assert_eq!(result["document"]["layers"][1]["name"], "Cat");
        s.layer_add().unwrap();
        s.effect_apply("bbFillFromFile".into(), Some(json!({"file":path,"nearest":true}))).unwrap();
        let filled: Value = serde_json::from_str(&s.inspect_preview(Some(2), Some(0)).unwrap()).unwrap();
        assert_eq!(filled["base64"], before["base64"]);
    }

    #[test]
    fn session_new_paint_and_preview() {
        let s = headless_session();
        s.document_new(64, 48, 96.0).unwrap();
        s.color_set(Some("#FF0000".into()), None, None).unwrap();
        s.tool_stroke(
            Some("paintBrushTool".into()),
            vec![
                StrokeEvent::Down {
                    x: 4.0,
                    y: 4.0,
                    button: "left".into(),
                    mods: None,
                },
                StrokeEvent::Move { x: 40.0, y: 30.0 },
                StrokeEvent::Up {
                    x: 40.0,
                    y: 30.0,
                    button: "left".into(),
                },
            ],
        )
        .unwrap();
        let preview = s.inspect_preview(None, Some(64)).unwrap();
        assert!(preview.contains("image/png"));
        let state = s.inspect_state().unwrap();
        assert!(state.contains("paintBrushTool"));
    }

    #[test]
    fn paint_batch_on_temp_document_is_one_control_call() {
        let s = headless_session();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("batch-src.png");
        s.document_new(64, 48, 96.0).unwrap();
        s.document_save(Some(path.to_string_lossy().into_owned()))
            .unwrap();
        // Re-open so we exercise a filesystem-backed temp document, then batch.
        s.document_close(None).unwrap();
        s.document_open(path.to_string_lossy().into_owned()).unwrap();

        let out = s
            .paint_batch(
                json!([
                    { "op": "image_transform", "transform": "rotate180" },
                    { "op": "image_resize", "width": 32, "height": 24 },
                    { "op": "layer_add" },
                    {
                        "op": "layer_set_properties",
                        "index": 1,
                        "name": "batch-layer",
                        "opacity": 200
                    },
                    { "op": "effect_apply", "id": "invertColorsEffect" }
                ]),
                Some(true),
                None,
                Some(64),
            )
            .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["completed"].as_array().unwrap().len(), 5);
        assert_eq!(v["document"]["width"], 32);
        assert_eq!(v["document"]["height"], 24);
        assert_eq!(v["preview"]["mime"], "image/png");
        assert!(
            v["preview"]["base64"].as_str().unwrap().len() > 16,
            "expected visual PNG payload"
        );
        // One MCP tool / one control op covers five unitary edits.
        assert_eq!(v["completed"][0]["op"], "image_transform");
        assert_eq!(v["completed"][4]["op"], "effect_apply");
    }

    #[test]
    fn paint_batch_invalid_params_do_not_mutate() {
        let s = headless_session();
        s.document_new(40, 40, 96.0).unwrap();
        let before: Value = serde_json::from_str(&s.inspect_state().unwrap()).unwrap();
        let err = s
            .paint_batch(
                json!([
                    { "op": "image_transform", "transform": "rotate180" },
                    { "op": "document_close" }
                ]),
                None,
                None,
                None,
            )
            .unwrap_err();
        assert!(err.contains("unsupported") || err.contains("disallowed"));
        let after: Value = serde_json::from_str(&s.inspect_state().unwrap()).unwrap();
        assert_eq!(before["document"], after["document"]);
    }

    #[test]
    fn paint_batch_partial_error_reports_index_and_state() {
        let s = headless_session();
        s.document_new(40, 40, 96.0).unwrap();
        let out = s
            .paint_batch(
                json!([
                    { "op": "image_transform", "transform": "flipVertical" },
                    { "op": "layer_set_properties", "index": 99, "name": "missing" }
                ]),
                Some(false),
                None,
                None,
            )
            .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["error_index"], 1);
        assert_eq!(v["completed"].as_array().unwrap().len(), 1);
        assert!(v["document"].is_object());
        assert!(v["error"].as_str().unwrap().contains("layer"));
    }

    #[test]
    fn paint_batch_disconnect_surfaces_error_without_retry() {
        use interprocess::local_socket::{ListenerOptions, prelude::*};

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_server = Arc::clone(&calls);
        let (ready_tx, ready_rx) = mpsc::channel::<String>();

        let server = thread::spawn(move || {
            let leaf = format!(
                "paint.rs-mcp-batch-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            #[cfg(unix)]
            let (listener, endpoint) = {
                use interprocess::local_socket::{GenericFilePath, ToFsName};
                let path = std::env::temp_dir().join(&leaf);
                let _ = std::fs::remove_file(&path);
                let fs_name = path.clone().to_fs_name::<GenericFilePath>().unwrap();
                let listener = ListenerOptions::new()
                    .name(fs_name)
                    .create_sync()
                    .unwrap();
                (listener, path.to_string_lossy().into_owned())
            };
            #[cfg(windows)]
            let (listener, endpoint) = {
                use interprocess::local_socket::{GenericNamespaced, ToNsName};
                let ns = leaf.clone().to_ns_name::<GenericNamespaced>().unwrap();
                let listener = ListenerOptions::new().name(ns).create_sync().unwrap();
                (listener, leaf)
            };
            ready_tx.send(endpoint.clone()).unwrap();
            // Accept the batch call, read the framed request, then drop — cut control mid-flight.
            let mut stream = listener.accept().unwrap();
            calls_server.fetch_add(1, Ordering::SeqCst);
            let _ = wire::read_request(&mut stream);
            drop(stream);
            endpoint
        });

        let endpoint = ready_rx.recv().unwrap();
        #[cfg(unix)]
        let client = {
            use interprocess::local_socket::{GenericFilePath, ToFsName};
            let name = std::path::PathBuf::from(&endpoint)
                .to_fs_name::<GenericFilePath>()
                .unwrap();
            interprocess::local_socket::ConnectOptions::new()
                .name(name)
                .connect_sync()
                .unwrap()
        };
        #[cfg(windows)]
        let client = {
            use interprocess::local_socket::{GenericNamespaced, ToNsName};
            let name = endpoint.to_ns_name::<GenericNamespaced>().unwrap();
            interprocess::local_socket::ConnectOptions::new()
                .name(name)
                .connect_sync()
                .unwrap()
        };

        let session = Session::from_remote_stream_for_test(client);
        let err = session
            .paint_batch(
                json!([{ "op": "layer_add" }]),
                None,
                None,
                None,
            )
            .expect_err("disconnected control must surface as an error");
        assert!(
            !err.is_empty(),
            "expected a connection/framing error, got empty"
        );
        // paint_batch uses call_op_no_retry, so a dead socket must not be masked by a
        // silent reconnect+replay (which could double-apply a partial batch).
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let endpoint = server.join().unwrap();
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(endpoint);
        }
    }
}
