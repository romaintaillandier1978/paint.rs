//! Thread-owned `AppWorkspace`: tools hold `Rc`-bearing state, so the engine lives on one
//! dedicated worker and MCP handlers talk to it through a channel.
use pdn_core::action::{self, ActionOutcome, UiRequest};
use pdn_core::app::AppWorkspace;
use pdn_core::automation::{
    self, StrokeEvent, active_document_snapshot, color_hex, confirm_pending_ui, drive_stroke,
    ensure_document, parse_color, preview_png, set_text_layer,
};
use pdn_core::document::layer::BlendMode;
use pdn_core::document::text_layer::{self, TextSpec};
use pdn_core::effect::{self, Control, EffectDef};
use pdn_core::fonts::FontPolicy;
use pdn_core::history::functions;
use pdn_core::io::ops::{self, Anchor, CanvasFill, Transform};
use pdn_core::pixel::mask::SelectionQuality;
use pdn_core::resample::{Gamma, ResizeMode};
use pdn_core::tool::text::TextSettings;
use pdn_core::tool::types::ToolType;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

type Job = Box<dyn FnOnce(&mut AppWorkspace) + Send>;

#[derive(Clone)]
pub struct Session {
    tx: Sender<Job>,
}

impl Session {
    pub fn new() -> Self {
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
        Self { tx }
    }

    pub fn call<R, F>(&self, f: F) -> R
    where
        R: Send + 'static,
        F: FnOnce(&mut AppWorkspace) -> R + Send + 'static,
    {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(Box::new(move |app| {
                let _ = rtx.send(f(app));
            }))
            .expect("MCP engine thread alive");
        rrx.recv().expect("MCP engine reply")
    }

    fn ok_json<F>(&self, f: F) -> Result<String, String>
    where
        F: FnOnce(&mut AppWorkspace) -> Result<Value, String> + Send + 'static,
    {
        self.call(f).map(|v| v.to_string())
    }
}

fn snapshot_active(app: &AppWorkspace) -> Value {
    app.active_ws()
        .map(active_document_snapshot)
        .unwrap_or(json!(null))
}

fn control_schema(c: &Control) -> Value {
    match c {
        Control::Range {
            key,
            label,
            min,
            max,
            default,
            step,
            ..
        } => json!({
            "type": "range", "key": key, "label": label,
            "min": min, "max": max, "default": default, "step": step
        }),
        Control::Checkbox { key, label, default } => {
            json!({ "type": "checkbox", "key": key, "label": label, "default": default })
        }
        Control::Select {
            key,
            label,
            default,
            choices,
        } => json!({
            "type": "select", "key": key, "label": label, "default": default,
            "choices": choices.iter().map(|(v, l)| json!({"value": v, "label": l})).collect::<Vec<_>>()
        }),
        Control::Curve { key, default } => {
            json!({ "type": "curve", "key": key, "default": default })
        }
        Control::Color { key, label, default } => json!({
            "type": "color", "key": key, "label": label,
            "default": format!("{default:?}")
        }),
        Control::Text {
            key,
            label,
            default,
            max_len,
            multiline,
        } => json!({
            "type": "text", "key": key, "label": label,
            "default": default, "max_len": max_len, "multiline": multiline
        }),
        Control::Label { key, label, .. } => {
            json!({ "type": "label", "key": key, "label": label })
        }
        Control::LayerSelect { key, label } => {
            json!({ "type": "layer_select", "key": key, "label": label })
        }
        Control::FontSelect {
            key,
            label,
            default,
        } => json!({ "type": "font_select", "key": key, "label": label, "default": default }),
        Control::File {
            key,
            label,
            filters,
            all_files,
        } => json!({
            "type": "file", "key": key, "label": label,
            "filters": filters, "all_files": all_files
        }),
        Control::Button { key, label } => {
            json!({ "type": "button", "key": key, "label": label })
        }
        Control::Value { key, .. } => json!({ "type": "value", "key": key }),
        other => json!({ "type": "other", "debug": format!("{other:?}") }),
    }
}

fn effect_summary(def: &EffectDef) -> Value {
    json!({
        "id": def.id,
        "name": def.display_name(),
        "category": format!("{:?}", def.category),
        "action_id": def.action_id(),
        "configurable": def.is_configurable(),
        "provenance": format!("{:?}", effect::provenance_of(def.id)),
    })
}

fn parse_resize_mode(mode: Option<&str>) -> Result<ResizeMode, String> {
    match mode {
        None => Ok(ResizeMode::Bicubic),
        Some(v) => ResizeMode::from_value(v)
            .ok_or_else(|| format!("unknown resize mode: {v}")),
    }
}

fn parse_transform(id: &str) -> Result<Transform, String> {
    Transform::from_key(id).ok_or_else(|| {
        format!("unknown transform: {id} (flipHorizontal|flipVertical|rotate90CW|rotate90CCW|rotate180)")
    })
}

fn parse_anchor(id: Option<&str>) -> Result<Anchor, String> {
    match id {
        None => Ok(Anchor::Middle),
        Some(v) => Anchor::from_id(v).ok_or_else(|| format!("unknown anchor: {v}")),
    }
}

fn parse_fill(id: Option<&str>) -> Result<CanvasFill, String> {
    match id {
        None => Ok(CanvasFill::Transparent),
        Some(v) => CanvasFill::from_id(v).ok_or_else(|| format!("unknown fill: {v}")),
    }
}

impl Session {
    pub fn document_new(&self, width: u32, height: u32, dpi: f64) -> Result<String, String> {
        self.ok_json(move |app| {
            let i = app.create_blank_document_in_new_workspace(width, height, dpi, false);
            Ok(json!({ "index": i, "document": active_document_snapshot(&app.documents[i]) }))
        })
    }

    pub fn document_open(&self, path: String) -> Result<String, String> {
        self.ok_json(move |app| {
            let i = automation::open_path(app, Path::new(&path))?;
            Ok(json!({ "index": i, "document": active_document_snapshot(&app.documents[i]) }))
        })
    }

    pub fn document_save(&self, path: Option<String>) -> Result<String, String> {
        self.ok_json(move |app| {
            let path = match path {
                Some(p) => PathBuf::from(p),
                None => {
                    let ws = app.active_ws().ok_or_else(|| "no active document".to_string())?;
                    PathBuf::from(
                        ws.file_path
                            .clone()
                            .ok_or_else(|| "no path: pass path= for Save As".to_string())?,
                    )
                }
            };
            automation::save_path(app, &path)?;
            Ok(json!({ "saved": path.to_string_lossy(), "document": snapshot_active(app) }))
        })
    }

    pub fn document_close(&self, index: Option<usize>) -> Result<String, String> {
        self.ok_json(move |app| {
            let i = index.or(app.active).ok_or_else(|| "no document".to_string())?;
            if !app.close_document_workspace(i) {
                return Err(format!("could not close document {i}"));
            }
            if app.active_ws().is_none() {
                ensure_document(app, 800, 600, 96.0);
            }
            Ok(json!({ "closed": i, "active": app.active, "count": app.documents.len() }))
        })
    }

    pub fn document_list(&self) -> Result<String, String> {
        self.ok_json(|app| {
            let docs: Vec<Value> = app
                .documents
                .iter()
                .enumerate()
                .map(|(i, ws)| {
                    json!({
                        "index": i,
                        "active": app.active == Some(i),
                        "file_name": ws.file_name,
                        "width": ws.document.width,
                        "height": ws.document.height,
                        "dirty": ws.dirty,
                    })
                })
                .collect();
            Ok(json!({ "documents": docs, "active": app.active }))
        })
    }

    pub fn document_activate(&self, index: usize) -> Result<String, String> {
        self.ok_json(move |app| {
            if index >= app.documents.len() {
                return Err(format!("no document {index}"));
            }
            app.set_active_document_workspace(Some(index));
            Ok(json!({ "active": index, "document": snapshot_active(app) }))
        })
    }

    pub fn edit_perform(&self, action_id: String) -> Result<String, String> {
        self.ok_json(move |app| {
            confirm_pending_ui(app);
            let outcome = action::perform(app, &action_id);
            let note = match outcome {
                ActionOutcome::Done => {
                    confirm_pending_ui(app);
                    "done".to_string()
                }
                ActionOutcome::Ui(UiRequest::EffectDialog(id) | UiRequest::EffectFinal(id)) => {
                    let def = effect::find(&id).ok_or_else(|| format!("unknown effect {id}"))?;
                    let values = effect::defaults(&def);
                    let ok = effect::session::EffectSession::begin(app, def)
                        .is_some_and(|s| s.commit(app, values));
                    confirm_pending_ui(app);
                    if ok {
                        format!("applied effect {id} with defaults (dialog short-circuited)")
                    } else {
                        return Err(format!("failed to apply effect {id}"));
                    }
                }
                ActionOutcome::Ui(other) => {
                    format!(
                        "action queued UI request {other:?} — use a dedicated MCP tool instead"
                    )
                }
                ActionOutcome::NotWired(msg) => return Err(format!("not wired: {msg}")),
            };
            Ok(json!({ "action_id": action_id, "result": note, "document": snapshot_active(app) }))
        })
    }

    pub fn edit_undo(&self) -> Result<String, String> {
        self.ok_json(|app| Ok(json!({ "undone": app.undo(), "document": snapshot_active(app) })))
    }

    pub fn edit_redo(&self) -> Result<String, String> {
        self.ok_json(|app| Ok(json!({ "redone": app.redo(), "document": snapshot_active(app) })))
    }

    pub fn layer_list(&self) -> Result<String, String> {
        self.ok_json(|app| Ok(snapshot_active(app)))
    }

    pub fn layer_add(&self) -> Result<String, String> {
        self.ok_json(|app| {
            confirm_pending_ui(app);
            app.commit_tool_first(|app| {
                let ws = app.active_ws_mut().ok_or_else(|| "no document".to_string())?;
                ws.execute_function(functions::add_new_blank_layer);
                Ok(json!({
                    "active_layer": ws.active_layer,
                    "document": active_document_snapshot(ws)
                }))
            })
        })
    }

    pub fn layer_op(&self, op: String, index: Option<usize>) -> Result<String, String> {
        self.ok_json(move |app| {
            confirm_pending_ui(app);
            if let Some(i) = index {
                app.set_active_layer(i);
            }
            match op.as_str() {
                "delete" | "duplicate" | "merge_down" => {
                    let result: Result<(), String> = app.commit_tool_first(|app| {
                        let ws = app.active_ws_mut().ok_or_else(|| "no document".to_string())?;
                        match op.as_str() {
                            "delete" => {
                                ws.execute_function(functions::delete_layer);
                            }
                            "duplicate" => {
                                ws.execute_function(functions::duplicate_layer);
                            }
                            _ => {
                                ws.execute_function(functions::merge_layer_down);
                            }
                        }
                        Ok(())
                    });
                    result?;
                }
                "rasterize_text" => {
                    let i = app
                        .active_ws()
                        .map(|ws| index.unwrap_or(ws.active_layer))
                        .ok_or_else(|| "no document".to_string())?;
                    text_layer::rasterize(app, i);
                }
                other => return Err(format!("unknown layer op: {other}")),
            }
            Ok(json!({ "op": op, "document": snapshot_active(app) }))
        })
    }

    pub fn layer_set_active(&self, index: usize) -> Result<String, String> {
        self.ok_json(move |app| {
            app.set_active_layer(index);
            Ok(json!({ "active_layer": index, "document": snapshot_active(app) }))
        })
    }

    pub fn layer_reorder(&self, from: usize, to: usize) -> Result<String, String> {
        self.ok_json(move |app| {
            confirm_pending_ui(app);
            app.commit_tool_first(|app| {
                let ws = app.active_ws_mut().ok_or_else(|| "no document".to_string())?;
                ws.execute_function(|t| functions::swap_layer(t, from, to));
                Ok(json!({ "from": from, "to": to, "document": active_document_snapshot(ws) }))
            })
        })
    }

    pub fn layer_set_properties(
        &self,
        index: usize,
        name: Option<String>,
        visible: Option<bool>,
        opacity: Option<u8>,
        blend_mode: Option<String>,
    ) -> Result<String, String> {
        self.ok_json(move |app| {
            confirm_pending_ui(app);
            let ws = app.active_ws_mut().ok_or_else(|| "no document".to_string())?;
            let layer = ws
                .document
                .layers
                .get_at_mut(index)
                .ok_or_else(|| format!("no layer {index}"))?;
            if let Some(n) = name {
                layer.properties.name = n;
            }
            if let Some(v) = visible {
                layer.properties.visible = v;
            }
            if let Some(o) = opacity {
                layer.properties.opacity = o;
            }
            if let Some(b) = blend_mode {
                layer.properties.blend_mode = BlendMode::from_value(&b);
            }
            ws.invalidate(None);
            ws.set_dirty(true);
            Ok(json!({ "index": index, "document": active_document_snapshot(ws) }))
        })
    }

    pub fn image_resize(
        &self,
        width: u32,
        height: u32,
        mode: Option<String>,
        gamma_linear: Option<bool>,
        dpi: Option<f64>,
    ) -> Result<String, String> {
        self.ok_json(move |app| {
            let mode = parse_resize_mode(mode.as_deref())?;
            let gamma = if gamma_linear.unwrap_or(true) {
                Gamma::Linear
            } else {
                Gamma::Companded
            };
            let dpi = dpi.unwrap_or_else(|| {
                app.active_ws()
                    .map(|ws| ws.document.resolution)
                    .unwrap_or(96.0)
            });
            automation::resize_image(app, width, height, mode, gamma, dpi)?;
            Ok(json!({ "document": snapshot_active(app) }))
        })
    }

    pub fn image_canvas_size(
        &self,
        width: u32,
        height: u32,
        anchor: Option<String>,
        fill: Option<String>,
        dpi: Option<f64>,
    ) -> Result<String, String> {
        self.ok_json(move |app| {
            let anchor = parse_anchor(anchor.as_deref())?;
            let fill = parse_fill(fill.as_deref())?;
            let dpi = dpi.unwrap_or_else(|| {
                app.active_ws()
                    .map(|ws| ws.document.resolution)
                    .unwrap_or(96.0)
            });
            automation::change_canvas_size(app, width, height, anchor, fill, dpi)?;
            Ok(json!({ "document": snapshot_active(app) }))
        })
    }

    pub fn image_transform(&self, transform: String) -> Result<String, String> {
        self.ok_json(move |app| {
            let t = parse_transform(&transform)?;
            automation::transform_document(app, t)?;
            Ok(json!({ "document": snapshot_active(app) }))
        })
    }

    pub fn image_crop_to_selection(&self) -> Result<String, String> {
        self.ok_json(|app| {
            confirm_pending_ui(app);
            let ok = ops::crop_to_selection(app);
            Ok(json!({ "cropped": ok, "document": snapshot_active(app) }))
        })
    }

    pub fn image_flatten(&self) -> Result<String, String> {
        self.ok_json(|app| {
            confirm_pending_ui(app);
            let ok = ops::flatten_document(app);
            Ok(json!({ "flattened": ok, "document": snapshot_active(app) }))
        })
    }

    pub fn effect_list(&self, query: Option<String>) -> Result<String, String> {
        self.ok_json(move |_app| {
            let q = query.unwrap_or_default().to_ascii_lowercase();
            let effects: Vec<Value> = effect::definitions()
                .into_iter()
                .filter(|d| {
                    q.is_empty()
                        || d.id.to_ascii_lowercase().contains(&q)
                        || d.display_name().to_ascii_lowercase().contains(&q)
                })
                .map(|d| effect_summary(&d))
                .collect();
            Ok(json!({ "count": effects.len(), "effects": effects }))
        })
    }

    pub fn effect_schema(&self, id: String) -> Result<String, String> {
        self.ok_json(move |_app| {
            let def = effect::find(&id).ok_or_else(|| format!("unknown effect: {id}"))?;
            let controls: Vec<Value> = def.controls.iter().map(control_schema).collect();
            let defaults = effect::defaults(&def);
            Ok(json!({
                "effect": effect_summary(&def),
                "controls": controls,
                "defaults": defaults,
            }))
        })
    }

    pub fn effect_apply(&self, id: String, values: Option<Value>) -> Result<String, String> {
        self.ok_json(move |app| {
            confirm_pending_ui(app);
            let def = effect::find(&id).ok_or_else(|| format!("unknown effect: {id}"))?;
            let mut merged = effect::defaults(&def);
            if let Some(Value::Object(map)) = values {
                for (k, v) in map {
                    merged.insert(k, v);
                }
            }
            let ok = effect::session::EffectSession::begin(app, def)
                .is_some_and(|s| s.commit(app, merged.clone()));
            confirm_pending_ui(app);
            if !ok {
                return Err(format!("failed to apply effect {id}"));
            }
            Ok(json!({ "id": id, "values": merged, "document": snapshot_active(app) }))
        })
    }

    pub fn effect_repeat(&self) -> Result<String, String> {
        self.ok_json(|app| {
            confirm_pending_ui(app);
            let ok = effect::session::repeat_last(app);
            Ok(json!({ "repeated": ok, "document": snapshot_active(app) }))
        })
    }

    pub fn inspect_state(&self) -> Result<String, String> {
        self.ok_json(|app| {
            Ok(json!({
                "active": app.active,
                "document_count": app.documents.len(),
                "tool": app.tool_type.map(|t| t.id()),
                "primary": color_hex(app.primary_color),
                "secondary": color_hex(app.secondary_color),
                "document": snapshot_active(app),
            }))
        })
    }

    pub fn inspect_preview(
        &self,
        layer: Option<usize>,
        max_side: Option<u32>,
    ) -> Result<String, String> {
        self.ok_json(move |app| {
            let max_side = max_side.unwrap_or(512);
            let png = preview_png(app, layer, max_side)?;
            let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png);
            Ok(json!({
                "mime": "image/png",
                "max_side": max_side,
                "layer": layer,
                "base64": b64,
                "bytes": png.len(),
            }))
        })
    }

    pub fn color_get(&self) -> Result<String, String> {
        self.ok_json(|app| {
            Ok(json!({
                "primary": color_hex(app.primary_color),
                "secondary": color_hex(app.secondary_color),
            }))
        })
    }

    pub fn color_set(
        &self,
        primary: Option<String>,
        secondary: Option<String>,
        swap: Option<bool>,
    ) -> Result<String, String> {
        self.ok_json(move |app| {
            if swap.unwrap_or(false) {
                app.swap_colors();
            }
            let primary = match primary {
                Some(h) => parse_color(&h)?,
                None => app.primary_color,
            };
            let secondary = match secondary {
                Some(h) => parse_color(&h)?,
                None => app.secondary_color,
            };
            app.set_colors(primary, secondary);
            Ok(json!({
                "primary": color_hex(app.primary_color),
                "secondary": color_hex(app.secondary_color),
            }))
        })
    }

    pub fn tool_list(&self) -> Result<String, String> {
        self.ok_json(|_app| {
            let tools: Vec<Value> = ToolType::VALUES
                .iter()
                .map(|t| {
                    json!({
                        "id": t.id(),
                        "extra": t.is_extra(),
                    })
                })
                .collect();
            Ok(json!({ "tools": tools }))
        })
    }

    pub fn tool_select(&self, tool_id: String) -> Result<String, String> {
        self.ok_json(move |app| {
            let tool =
                ToolType::from_id(&tool_id).ok_or_else(|| format!("unknown tool: {tool_id}"))?;
            app.set_active_tool_from_type(tool);
            Ok(json!({ "tool": tool.id() }))
        })
    }

    pub fn tool_get_settings(&self, tool_id: Option<String>) -> Result<String, String> {
        self.ok_json(move |app| {
            let tool = match tool_id {
                Some(id) => {
                    ToolType::from_id(&id).ok_or_else(|| format!("unknown tool: {id}"))?
                }
                None => app
                    .tool_type
                    .ok_or_else(|| "no active tool".to_string())?,
            };
            let defs = pdn_core::tool::types::option_definitions(tool, &app.tool_settings);
            let mut settings = serde_json::Map::new();
            for d in &defs {
                settings.insert(d.key.to_string(), app.tool_settings.get(tool, d.key));
            }
            Ok(json!({ "tool": tool.id(), "settings": settings }))
        })
    }

    pub fn tool_set_settings(
        &self,
        tool_id: Option<String>,
        settings: Value,
    ) -> Result<String, String> {
        self.ok_json(move |app| {
            let tool = match tool_id {
                Some(id) => {
                    ToolType::from_id(&id).ok_or_else(|| format!("unknown tool: {id}"))?
                }
                None => app
                    .tool_type
                    .ok_or_else(|| "no active tool".to_string())?,
            };
            let Value::Object(map) = settings else {
                return Err("settings must be a JSON object".into());
            };
            for (k, v) in map {
                app.update_tool_setting(tool, &k, v);
            }
            Ok(json!({ "tool": tool.id(), "ok": true }))
        })
    }

    pub fn tool_stroke(
        &self,
        tool_id: Option<String>,
        events: Vec<StrokeEvent>,
    ) -> Result<String, String> {
        self.ok_json(move |app| {
            let tool = match tool_id {
                Some(id) => {
                    ToolType::from_id(&id).ok_or_else(|| format!("unknown tool: {id}"))?
                }
                None => app
                    .tool_type
                    .ok_or_else(|| "no active tool — pass tool_id".to_string())?,
            };
            drive_stroke(app, tool, &events)?;
            Ok(json!({
                "tool": tool.id(),
                "events": events.len(),
                "document": snapshot_active(app)
            }))
        })
    }

    pub fn text_create(
        &self,
        text: String,
        x: f64,
        y: f64,
        color: Option<String>,
        editable: Option<bool>,
    ) -> Result<String, String> {
        self.ok_json(move |app| {
            if editable.unwrap_or(true) {
                app.update_tool_setting(ToolType::Text, "editableText", json!(true));
            }
            let color = match color {
                Some(h) => {
                    let c = parse_color(&h)?;
                    [c.red, c.green, c.blue, c.alpha]
                }
                None => {
                    let c = app.primary_color;
                    [c.red, c.green, c.blue, c.alpha]
                }
            };
            let dpi = app
                .active_ws()
                .map(|ws| ws.document.resolution)
                .unwrap_or(96.0);
            let spec = TextSpec {
                text,
                settings: TextSettings::from_tool_settings(
                    &app.tool_settings,
                    FontPolicy::Bundled,
                ),
                origin: (x, y),
                color,
                dpi,
            };
            let index = set_text_layer(app, None, spec)?;
            Ok(json!({ "layer": index, "document": snapshot_active(app) }))
        })
    }

    pub fn text_update(
        &self,
        layer: usize,
        text: Option<String>,
        x: Option<f64>,
        y: Option<f64>,
        color: Option<String>,
    ) -> Result<String, String> {
        self.ok_json(move |app| {
            let mut spec = app
                .active_ws()
                .and_then(|ws| ws.document.layers.get_at(layer))
                .and_then(|l| l.text.clone())
                .ok_or_else(|| format!("layer {layer} is not a text layer"))?;
            if let Some(t) = text {
                spec.text = t;
            }
            if let (Some(x), Some(y)) = (x, y) {
                spec.origin = (x, y);
            } else if let Some(x) = x {
                spec.origin.0 = x;
            } else if let Some(y) = y {
                spec.origin.1 = y;
            }
            if let Some(h) = color {
                let c = parse_color(&h)?;
                spec.color = [c.red, c.green, c.blue, c.alpha];
            }
            let index = set_text_layer(app, Some(layer), spec)?;
            Ok(json!({ "layer": index, "document": snapshot_active(app) }))
        })
    }

    pub fn content_aware_fill(&self, values: Option<Value>) -> Result<String, String> {
        self.effect_apply("contentAwareFill".into(), values)
    }

    pub fn selection_op(&self, op: String) -> Result<String, String> {
        self.ok_json(move |app| {
            confirm_pending_ui(app);
            let quality = SelectionQuality::from_value(&app.tool_settings.rendering_quality);
            let fill_px = {
                let c = app.primary_color;
                [c.red, c.green, c.blue, c.alpha]
            };
            app.commit_tool_first(|app| {
                let ws = app.active_ws_mut().ok_or_else(|| "no document".to_string())?;
                match op.as_str() {
                    "select_all" => {
                        ws.execute_function(functions::select_all);
                    }
                    "deselect" => {
                        ws.execute_function(functions::deselect);
                    }
                    "invert" => {
                        ws.execute_function(|t| functions::invert_selection(t, quality));
                    }
                    "erase" => {
                        ws.execute_function(|t| functions::erase_selection(t, quality));
                    }
                    "fill" => {
                        ws.execute_function(|t| functions::fill_selection(t, fill_px, quality));
                    }
                    other => {
                        return Err(format!(
                            "unknown selection op: {other} (select_all|deselect|invert|erase|fill)"
                        ));
                    }
                }
                Ok(json!({ "op": op, "document": active_document_snapshot(ws) }))
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdn_core::automation::StrokeEvent;

    #[test]
    fn session_new_paint_and_preview() {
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
