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
                // Socket died (GUI quit / MCP toggled off): try one reconnect.
                if result.is_err()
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
        self.call_op("inspect_state", Value::Null)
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdn_core::automation::StrokeEvent;

    #[test]
    fn session_new_paint_and_preview() {
        // SAFETY: test-only env to avoid attaching to a developer's open GUI.
        unsafe { std::env::set_var("PAINTRS_MCP_HEADLESS", "1") };
        let s = Session::new();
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
}
