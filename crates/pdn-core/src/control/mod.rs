//! Shared document-control ops for the MCP server and the GUI attach socket.
//! Callers pass a mutable [`AppWorkspace`]; wire framing lives in [`wire`].
mod images;
pub mod wire;

use crate::action::{self, ActionOutcome, UiRequest};
use crate::app::AppWorkspace;
use crate::automation::{
    self, StrokeEvent, active_document_snapshot, color_hex, confirm_pending_ui, drive_stroke,
    ensure_document, parse_color, preview_png, set_text_layer,
};
use crate::document::layer::BlendMode;
use crate::document::text_layer::{self, TextSpec};
use crate::effect::{self, Control, EffectDef};
use crate::fonts::FontPolicy;
use crate::history::functions;
use crate::io::ops::{self, Anchor, CanvasFill, Transform};
use crate::pixel::mask::SelectionQuality;
use crate::resample::{Gamma, ResizeMode};
use crate::tool::text::TextSettings;
use crate::tool::types::ToolType;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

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
        Some(v) => ResizeMode::from_value(v).ok_or_else(|| format!("unknown resize mode: {v}")),
    }
}

fn parse_transform(id: &str) -> Result<Transform, String> {
    Transform::from_key(id).ok_or_else(|| {
        format!(
            "unknown transform: {id} (flipHorizontal|flipVertical|rotate90CW|rotate90CCW|rotate180)"
        )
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

fn require_object(params: &Value) -> Result<&serde_json::Map<String, Value>, String> {
    params
        .as_object()
        .ok_or_else(|| "params must be a JSON object".into())
}

fn opt_u32(map: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u32>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(|n| Some(n as u32))
            .ok_or_else(|| format!("{key} must be a u32")),
    }
}

fn opt_usize(map: &serde_json::Map<String, Value>, key: &str) -> Result<Option<usize>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(|n| Some(n as usize))
            .ok_or_else(|| format!("{key} must be a usize")),
    }
}

fn opt_f64(map: &serde_json::Map<String, Value>, key: &str) -> Result<Option<f64>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be a number")),
    }
}

fn opt_bool(map: &serde_json::Map<String, Value>, key: &str) -> Result<Option<bool>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("{key} must be a bool")),
    }
}

fn opt_string(map: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| format!("{key} must be a string")),
    }
}

fn req_string(map: &serde_json::Map<String, Value>, key: &str) -> Result<String, String> {
    opt_string(map, key)?.ok_or_else(|| format!("missing {key}"))
}

fn req_u32(map: &serde_json::Map<String, Value>, key: &str) -> Result<u32, String> {
    opt_u32(map, key)?.ok_or_else(|| format!("missing {key}"))
}

fn req_usize(map: &serde_json::Map<String, Value>, key: &str) -> Result<usize, String> {
    opt_usize(map, key)?.ok_or_else(|| format!("missing {key}"))
}

fn req_f64(map: &serde_json::Map<String, Value>, key: &str) -> Result<f64, String> {
    opt_f64(map, key)?.ok_or_else(|| format!("missing {key}"))
}

/// Parses stroke events from MCP / control JSON (`kind` + fields).
pub fn parse_stroke_events(events: &[Value]) -> Result<Vec<StrokeEvent>, String> {
    events
        .iter()
        .map(|e| {
            let map = e
                .as_object()
                .ok_or_else(|| "stroke event must be an object".to_string())?;
            let kind = req_string(map, "kind")?;
            Ok(match kind.as_str() {
                "down" => StrokeEvent::Down {
                    x: req_f64(map, "x")?,
                    y: req_f64(map, "y")?,
                    button: opt_string(map, "button")?.unwrap_or_else(|| "left".into()),
                    mods: opt_string(map, "mods")?,
                },
                "move" => StrokeEvent::Move {
                    x: req_f64(map, "x")?,
                    y: req_f64(map, "y")?,
                },
                "up" => StrokeEvent::Up {
                    x: req_f64(map, "x")?,
                    y: req_f64(map, "y")?,
                    button: opt_string(map, "button")?.unwrap_or_else(|| "left".into()),
                },
                "pen" => StrokeEvent::Pen {
                    phase: req_string(map, "phase")?,
                    x: req_f64(map, "x")?,
                    y: req_f64(map, "y")?,
                    pressure: opt_f64(map, "pressure")?.unwrap_or(0.5),
                },
                "key" => StrokeEvent::Key {
                    combo: req_string(map, "combo")?,
                },
                "wait" => StrokeEvent::Wait {
                    ms: opt_f64(map, "ms")?.unwrap_or(16.0),
                },
                "commit" => StrokeEvent::Commit,
                other => return Err(format!("unknown stroke event kind: {other}")),
            })
        })
        .collect()
}

pub fn document_new(app: &mut AppWorkspace, width: u32, height: u32, dpi: f64) -> Result<Value, String> {
    let i = app.create_blank_document_in_new_workspace(width, height, dpi, false);
    Ok(json!({ "index": i, "document": active_document_snapshot(&app.documents[i]) }))
}

pub fn document_open(app: &mut AppWorkspace, path: &str) -> Result<Value, String> {
    let i = automation::open_path(app, Path::new(path))?;
    Ok(json!({ "index": i, "document": active_document_snapshot(&app.documents[i]) }))
}

pub fn document_save(app: &mut AppWorkspace, path: Option<String>) -> Result<Value, String> {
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
}

pub fn document_close(app: &mut AppWorkspace, index: Option<usize>) -> Result<Value, String> {
    let i = index.or(app.active).ok_or_else(|| "no document".to_string())?;
    if !app.close_document_workspace(i) {
        return Err(format!("could not close document {i}"));
    }
    if app.active_ws().is_none() {
        ensure_document(app, 800, 600, 96.0);
    }
    Ok(json!({ "closed": i, "active": app.active, "count": app.documents.len() }))
}

pub fn document_list(app: &AppWorkspace) -> Result<Value, String> {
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
}

pub fn document_activate(app: &mut AppWorkspace, index: usize) -> Result<Value, String> {
    if index >= app.documents.len() {
        return Err(format!("no document {index}"));
    }
    app.set_active_document_workspace(Some(index));
    Ok(json!({ "active": index, "document": snapshot_active(app) }))
}

pub fn edit_perform(app: &mut AppWorkspace, action_id: &str) -> Result<Value, String> {
    confirm_pending_ui(app);
    let outcome = action::perform(app, action_id);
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
            format!("action queued UI request {other:?} — use a dedicated MCP tool instead")
        }
        ActionOutcome::NotWired(msg) => return Err(format!("not wired: {msg}")),
    };
    Ok(json!({ "action_id": action_id, "result": note, "document": snapshot_active(app) }))
}

pub fn edit_undo(app: &mut AppWorkspace) -> Result<Value, String> {
    Ok(json!({ "undone": app.undo(), "document": snapshot_active(app) }))
}

pub fn edit_redo(app: &mut AppWorkspace) -> Result<Value, String> {
    Ok(json!({ "redone": app.redo(), "document": snapshot_active(app) }))
}

pub fn layer_list(app: &AppWorkspace) -> Result<Value, String> {
    Ok(snapshot_active(app))
}

pub fn layer_add(app: &mut AppWorkspace) -> Result<Value, String> {
    confirm_pending_ui(app);
    app.commit_tool_first(|app| {
        let ws = app.active_ws_mut().ok_or_else(|| "no document".to_string())?;
        ws.execute_function(functions::add_new_blank_layer);
        Ok(json!({
            "active_layer": ws.active_layer,
            "document": active_document_snapshot(ws)
        }))
    })
}

pub fn layer_op(app: &mut AppWorkspace, op: &str, index: Option<usize>) -> Result<Value, String> {
    confirm_pending_ui(app);
    let ws = app.active_ws().ok_or("no document")?;
    let target = index.unwrap_or(ws.active_layer);
    if target >= ws.document.layers.size() || (op == "delete" && ws.document.layers.size() == 1)
        || (op == "merge_down" && target == 0) {
        return Err(format!("invalid target {target} for {op}"));
    }
    if let Some(i) = index {
        app.set_active_layer(i);
    }
    match op {
        "delete" | "duplicate" | "merge_down" => {
            let result: Result<(), String> = app.commit_tool_first(|app| {
                let ws = app.active_ws_mut().ok_or_else(|| "no document".to_string())?;
                match op {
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
}

pub fn layer_set_active(app: &mut AppWorkspace, index: usize) -> Result<Value, String> {
    if app.active_ws().and_then(|ws| ws.document.layers.get_at(index)).is_none() {
        return Err(format!("no layer {index}"));
    }
    app.set_active_layer(index);
    Ok(json!({ "active_layer": index, "document": snapshot_active(app) }))
}

pub fn layer_reorder(app: &mut AppWorkspace, from: usize, to: usize) -> Result<Value, String> {
    confirm_pending_ui(app);
    app.commit_tool_first(|app| {
        let ws = app.active_ws_mut().ok_or_else(|| "no document".to_string())?;
        ws.execute_function(|t| functions::swap_layer(t, from, to));
        Ok(json!({ "from": from, "to": to, "document": active_document_snapshot(ws) }))
    })
}

pub fn layer_set_properties(
    app: &mut AppWorkspace,
    index: usize,
    name: Option<String>,
    visible: Option<bool>,
    opacity: Option<u8>,
    blend_mode: Option<String>,
) -> Result<Value, String> {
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
}

pub fn image_resize(
    app: &mut AppWorkspace,
    width: u32,
    height: u32,
    mode: Option<&str>,
    gamma_linear: Option<bool>,
    dpi: Option<f64>,
) -> Result<Value, String> {
    let mode = parse_resize_mode(mode)?;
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
}

pub fn image_canvas_size(
    app: &mut AppWorkspace,
    width: u32,
    height: u32,
    anchor: Option<&str>,
    fill: Option<&str>,
    dpi: Option<f64>,
) -> Result<Value, String> {
    let anchor = parse_anchor(anchor)?;
    let fill = parse_fill(fill)?;
    let dpi = dpi.unwrap_or_else(|| {
        app.active_ws()
            .map(|ws| ws.document.resolution)
            .unwrap_or(96.0)
    });
    automation::change_canvas_size(app, width, height, anchor, fill, dpi)?;
    Ok(json!({ "document": snapshot_active(app) }))
}

pub fn image_transform(app: &mut AppWorkspace, transform: &str) -> Result<Value, String> {
    let t = parse_transform(transform)?;
    automation::transform_document(app, t)?;
    Ok(json!({ "document": snapshot_active(app) }))
}

pub fn image_crop_to_selection(app: &mut AppWorkspace) -> Result<Value, String> {
    confirm_pending_ui(app);
    let ok = ops::crop_to_selection(app);
    Ok(json!({ "cropped": ok, "document": snapshot_active(app) }))
}

pub fn image_flatten(app: &mut AppWorkspace) -> Result<Value, String> {
    confirm_pending_ui(app);
    let ok = ops::flatten_document(app);
    Ok(json!({ "flattened": ok, "document": snapshot_active(app) }))
}

pub fn effect_list(query: Option<&str>) -> Result<Value, String> {
    let q = query.unwrap_or("").to_ascii_lowercase();
    let effects: Vec<Value> = effect::all()
        .filter(|d| {
            q.is_empty()
                || d.id.to_ascii_lowercase().contains(&q)
                || d.display_name().to_ascii_lowercase().contains(&q)
        })
        .map(|d| effect_summary(&d))
        .collect();
    Ok(json!({ "count": effects.len(), "effects": effects }))
}

pub fn effect_schema(id: &str) -> Result<Value, String> {
    let def = effect::find(id).ok_or_else(|| format!("unknown effect: {id}"))?;
    let controls: Vec<Value> = def.controls.iter().map(control_schema).collect();
    let defaults = effect::defaults(&def);
    Ok(json!({
        "effect": effect_summary(&def),
        "controls": controls,
        "defaults": defaults,
    }))
}

pub fn effect_apply(
    app: &mut AppWorkspace,
    id: &str,
    values: Option<Value>,
) -> Result<Value, String> {
    confirm_pending_ui(app);
    let def = effect::find(id).ok_or_else(|| format!("unknown effect: {id}"))?;
    let mut merged = effect::defaults(&def);
    if let Some(Value::Object(map)) = values {
        for (k, v) in map {
            merged.insert(k, v);
        }
    }
    let image = match id {
        "bbFillFromFile" => Some(images::load(
            merged.get("file").and_then(Value::as_str).ok_or("missing values.file")?
        )?),
        "bbFillFromClipboard" | "bbPasteAlpha" => {
            return Err("clipboard image unavailable over MCP; use layer_import or bbFillFromFile".into());
        }
        _ => None,
    };
    let ok = effect::session::EffectSession::begin(app, def).is_some_and(|mut s| {
        if let Some(img) = image {
            s.set_image(Some(std::sync::Arc::new(img)));
        }
        s.commit(app, merged.clone())
    });
    confirm_pending_ui(app);
    if !ok {
        return Err(format!("failed to apply effect {id}"));
    }
    Ok(json!({ "id": id, "values": merged, "document": snapshot_active(app) }))
}

pub fn effect_repeat(app: &mut AppWorkspace) -> Result<Value, String> {
    confirm_pending_ui(app);
    let ok = effect::session::repeat_last(app);
    Ok(json!({ "repeated": ok, "document": snapshot_active(app) }))
}

pub fn inspect_state(app: &AppWorkspace) -> Result<Value, String> {
    Ok(json!({
        "active": app.active,
        "document_count": app.documents.len(),
        "tool": app.tool_type.map(|t| t.id()),
        "primary": color_hex(app.primary_color),
        "secondary": color_hex(app.secondary_color),
        "document": snapshot_active(app),
    }))
}

pub fn inspect_preview(
    app: &AppWorkspace,
    layer: Option<usize>,
    max_side: Option<u32>,
) -> Result<Value, String> {
    let max_side = max_side.unwrap_or(512);
    let png = preview_png(app, layer, max_side)?;
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    Ok(json!({
        "state": inspect_state(app)?,
        "mime": "image/png",
        "max_side": max_side,
        "layer": layer,
        "base64": b64,
        "bytes": png.len(),
    }))
}

pub fn color_get(app: &AppWorkspace) -> Result<Value, String> {
    Ok(json!({
        "primary": color_hex(app.primary_color),
        "secondary": color_hex(app.secondary_color),
    }))
}

pub fn color_set(
    app: &mut AppWorkspace,
    primary: Option<String>,
    secondary: Option<String>,
    swap: Option<bool>,
) -> Result<Value, String> {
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
}

pub fn tool_list() -> Result<Value, String> {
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
}

pub fn tool_select(app: &mut AppWorkspace, tool_id: &str) -> Result<Value, String> {
    let tool = ToolType::from_id(tool_id).ok_or_else(|| format!("unknown tool: {tool_id}"))?;
    app.set_active_tool_from_type(tool);
    Ok(json!({ "tool": tool.id() }))
}

pub fn tool_get_settings(app: &AppWorkspace, tool_id: Option<&str>) -> Result<Value, String> {
    let tool = match tool_id {
        Some(id) => ToolType::from_id(id).ok_or_else(|| format!("unknown tool: {id}"))?,
        None => app.tool_type.ok_or_else(|| "no active tool".to_string())?,
    };
    let defs = crate::tool::types::option_definitions(tool, &app.tool_settings);
    let mut settings = serde_json::Map::new();
    for d in &defs {
        settings.insert(d.key.to_string(), app.tool_settings.get(tool, d.key));
    }
    Ok(json!({ "tool": tool.id(), "settings": settings }))
}

pub fn tool_set_settings(
    app: &mut AppWorkspace,
    tool_id: Option<&str>,
    settings: Value,
) -> Result<Value, String> {
    let tool = match tool_id {
        Some(id) => ToolType::from_id(id).ok_or_else(|| format!("unknown tool: {id}"))?,
        None => app.tool_type.ok_or_else(|| "no active tool".to_string())?,
    };
    let Value::Object(map) = settings else {
        return Err("settings must be a JSON object".into());
    };
    for (k, v) in map {
        app.update_tool_setting(tool, &k, v);
    }
    Ok(json!({ "tool": tool.id(), "ok": true }))
}

pub fn tool_stroke(
    app: &mut AppWorkspace,
    tool_id: Option<&str>,
    events: &[StrokeEvent],
) -> Result<Value, String> {
    let tool = match tool_id {
        Some(id) => ToolType::from_id(id).ok_or_else(|| format!("unknown tool: {id}"))?,
        None => app
            .tool_type
            .ok_or_else(|| "no active tool — pass tool_id".to_string())?,
    };
    drive_stroke(app, tool, events)?;
    Ok(json!({
        "tool": tool.id(),
        "events": events.len(),
        "document": snapshot_active(app)
    }))
}

pub fn text_create(
    app: &mut AppWorkspace,
    text: String,
    x: f64,
    y: f64,
    color: Option<String>,
    editable: Option<bool>,
) -> Result<Value, String> {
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
        settings: TextSettings::from_tool_settings(&app.tool_settings, FontPolicy::Bundled),
        origin: (x, y),
        color,
        dpi,
    };
    let index = set_text_layer(app, None, spec)?;
    Ok(json!({ "layer": index, "document": snapshot_active(app) }))
}

pub fn text_update(
    app: &mut AppWorkspace,
    layer: usize,
    text: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    color: Option<String>,
) -> Result<Value, String> {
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
}

pub fn content_aware_fill(app: &mut AppWorkspace, values: Option<Value>) -> Result<Value, String> {
    effect_apply(app, "contentAwareFill", values)
}

/// Upper bound on `paint_batch` operations (first-lot surface).
pub const PAINT_BATCH_MAX_OPS: usize = 32;

fn batch_op_name(map: &serde_json::Map<String, Value>) -> Result<String, String> {
    req_string(map, "op")
}

fn validate_batch_values_field(
    map: &serde_json::Map<String, Value>,
    index: usize,
) -> Result<(), String> {
    match map.get("values") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Object(_)) => Ok(()),
        Some(_) => Err(format!(
            "operations[{index}].values must be a JSON object when present"
        )),
    }
}

fn validate_batch_operation(op: &Value, index: usize) -> Result<(), String> {
    let map = op.as_object().ok_or_else(|| {
        format!("operations[{index}] must be a JSON object with an \"op\" field")
    })?;
    let kind = batch_op_name(map)?;
    match kind.as_str() {
        "image_transform" => {
            parse_transform(&req_string(map, "transform")?)?;
        }
        "image_resize" => {
            let width = req_u32(map, "width")?;
            let height = req_u32(map, "height")?;
            if width == 0 || height == 0 {
                return Err(format!(
                    "operations[{index}]: width and height must be non-zero"
                ));
            }
            parse_resize_mode(opt_string(map, "mode")?.as_deref())?;
            let _ = opt_bool(map, "gamma_linear")?;
            let _ = opt_f64(map, "dpi")?;
        }
        "image_canvas_size" => {
            let width = req_u32(map, "width")?;
            let height = req_u32(map, "height")?;
            if width == 0 || height == 0 {
                return Err(format!(
                    "operations[{index}]: width and height must be non-zero"
                ));
            }
            parse_anchor(opt_string(map, "anchor")?.as_deref())?;
            parse_fill(opt_string(map, "fill")?.as_deref())?;
            let _ = opt_f64(map, "dpi")?;
        }
        "layer_import" | "layer_replace" => images::validate(&kind, map)?,
        "text_create" | "text_update" => {
            if kind == "text_create" {
                req_string(map, "text")?;
                req_f64(map, "x")?;
                req_f64(map, "y")?;
                opt_bool(map, "editable")?;
            } else {
                req_usize(map, "layer")?;
                opt_string(map, "text")?;
                opt_f64(map, "x")?;
                opt_f64(map, "y")?;
            }
            if let Some(c) = opt_string(map, "color")? {
                parse_color(&c)?;
            }
        }
        "layer_add" => {}
        "layer_op" => {
            // `op` is the batch discriminant; the layer action lives in `action`.
            let action = req_string(map, "action")?;
            match action.as_str() {
                "delete" | "duplicate" | "merge_down" | "rasterize_text" => {}
                other => {
                    return Err(format!(
                        "operations[{index}]: unknown layer action: {other}"
                    ));
                }
            }
            let _ = opt_usize(map, "index")?;
        }
        "layer_set_active" => {
            let _ = req_usize(map, "index")?;
        }
        "layer_reorder" => {
            let _ = req_usize(map, "from")?;
            let _ = req_usize(map, "to")?;
        }
        "layer_set_properties" => {
            let _ = req_usize(map, "index")?;
            let _ = opt_string(map, "name")?;
            let _ = opt_bool(map, "visible")?;
            let _ = opt_u32(map, "opacity")?;
            let _ = opt_string(map, "blend_mode")?;
        }
        "effect_apply" => {
            let id = req_string(map, "id")?;
            effect::find(&id).ok_or_else(|| format!("operations[{index}]: unknown effect: {id}"))?;
            validate_batch_values_field(map, index)?;
        }
        "paint_batch" => {
            return Err("paint_batch cannot nest another paint_batch".into());
        }
        other => {
            return Err(format!(
                "operations[{index}]: unsupported or disallowed batch op \"{other}\" \
                 (first lot: image_transform, image_resize, image_canvas_size, layer_*, effect_apply)"
            ));
        }
    }
    Ok(())
}

fn run_batch_operation(app: &mut AppWorkspace, map: &serde_json::Map<String, Value>) -> Result<Value, String> {
    let kind = batch_op_name(map)?;
    match kind.as_str() {
        "image_transform" => image_transform(app, &req_string(map, "transform")?),
        "image_resize" => image_resize(
            app,
            req_u32(map, "width")?,
            req_u32(map, "height")?,
            opt_string(map, "mode")?.as_deref(),
            opt_bool(map, "gamma_linear")?,
            opt_f64(map, "dpi")?,
        ),
        "image_canvas_size" => image_canvas_size(
            app,
            req_u32(map, "width")?,
            req_u32(map, "height")?,
            opt_string(map, "anchor")?.as_deref(),
            opt_string(map, "fill")?.as_deref(),
            opt_f64(map, "dpi")?,
        ),
        "text_create" | "text_update" => dispatch(app, &kind, Value::Object(map.clone())),
        "layer_add" => layer_add(app),
        "layer_op" => {
            layer_op(app, &req_string(map, "action")?, opt_usize(map, "index")?)
        }
        "layer_set_active" => layer_set_active(app, req_usize(map, "index")?),
        "layer_reorder" => layer_reorder(app, req_usize(map, "from")?, req_usize(map, "to")?),
        "layer_set_properties" => {
            let opacity = opt_u32(map, "opacity")?.map(|o| o.min(255) as u8);
            layer_set_properties(
                app,
                req_usize(map, "index")?,
                opt_string(map, "name")?,
                opt_bool(map, "visible")?,
                opacity,
                opt_string(map, "blend_mode")?,
            )
        }
        "effect_apply" => effect_apply(
            app,
            &req_string(map, "id")?,
            map.get("values").cloned(),
        ),
        other => Err(format!("unsupported batch op: {other}")),
    }
}

/// Runs an ordered, bounded list of typed document ops after full validation.
///
/// Stops if the active document index changes or a step fails. Does not include
/// document open/save/close or arbitrary commands. Each successful step keeps its own undo history
/// entry (same as the unitary control op); there is no compound undo group.
pub fn paint_batch(
    app: &mut AppWorkspace,
    operations: &[Value],
    preview: bool,
    preview_layer: Option<usize>,
    preview_max_side: Option<u32>,
) -> Result<Value, String> {
    if operations.len() > PAINT_BATCH_MAX_OPS {
        return Err(format!(
            "paint_batch accepts at most {PAINT_BATCH_MAX_OPS} operations, got {}",
            operations.len()
        ));
    }
    if operations.is_empty() {
        return Err("paint_batch requires a non-empty operations list".into());
    }
    for (i, op) in operations.iter().enumerate() {
        validate_batch_operation(op, i)?;
    }

    let target = app
        .active
        .ok_or_else(|| "paint_batch requires an active document".to_string())?;

    // Decode external layers before any destructive steps. Never read a file twice.
    let mut prepared = Vec::with_capacity(operations.len());
    let mut bytes = 0usize;
    for op in operations {
        let image = match (op["op"].as_str(), op["path"].as_str()) {
            (Some("layer_import" | "layer_replace"), Some(path)) => {
                let img = images::load(path)?;
                bytes = bytes.saturating_add(img.data.len());
                if bytes > 512 << 20 {
                    return Err("batch image inputs exceed 512 MiB decoded".into());
                }
                Some(img)
            }
            _ => None,
        };
        prepared.push(image);
    }
    let mut completed = Vec::new();
    for (i, op) in operations.iter().enumerate() {
        if app.active != Some(target) {
            return Ok(json!({
                "ok": false,
                "completed": completed,
                "error_index": i,
                "error": format!(
                    "active document changed during batch (expected index {target}, got {:?})",
                    app.active
                ),
                "active": app.active,
                "document": snapshot_active(app),
                "preview": Value::Null,
                "undo_note": "Completed steps each have their own history entry; undo them one at a time. No automatic retry after an uncertain write.",
            }));
        }
        let map = op
            .as_object()
            .ok_or_else(|| format!("operations[{i}] must be an object"))?;
        let op_name = batch_op_name(map)?;
        let outcome = match op_name.as_str() {
            "layer_import" | "layer_replace" => images::transfer(app, &op_name, map, prepared[i].take()),
            _ => run_batch_operation(app, map),
        };
        match outcome {
            Ok(result) => {
                completed.push(json!({
                    "index": i,
                    "op": op_name,
                    "result": result,
                }));
            }
            Err(error) => {
                return Ok(json!({
                    "ok": false,
                    "completed": completed,
                    "error_index": i,
                    "error": error,
                    "active": app.active,
                    "document": snapshot_active(app),
                    "preview": Value::Null,
                    "undo_note": "Completed steps each have their own history entry; undo them one at a time. No automatic retry after an uncertain write.",
                }));
            }
        }
    }

    let preview_value = if preview {
        Some(inspect_preview(app, preview_layer, preview_max_side)?)
    } else {
        None
    };

    Ok(json!({
        "ok": true,
        "completed": completed,
        "error_index": Value::Null,
        "error": Value::Null,
        "active": app.active,
        "document": snapshot_active(app),
        "preview": preview_value,
        "undo_note": "Each completed step has its own history entry (same as the unitary tool). Undo reverses them one at a time; paint_batch does not create a single compound undo group.",
    }))
}

pub fn selection_op(app: &mut AppWorkspace, op: &str) -> Result<Value, String> {
    confirm_pending_ui(app);
    let quality = SelectionQuality::from_value(&app.tool_settings.rendering_quality);
    let fill_px = {
        let c = app.primary_color;
        [c.red, c.green, c.blue, c.alpha]
    };
    app.commit_tool_first(|app| {
        let ws = app.active_ws_mut().ok_or_else(|| "no document".to_string())?;
        match op {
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
}

/// Runs a named control op with JSON params (GUI attach socket / remote Session).
pub fn dispatch(app: &mut AppWorkspace, op: &str, params: Value) -> Result<Value, String> {
    let empty = Value::Object(Default::default());
    let params = if params.is_null() { &empty } else { &params };
    let map = if matches!(
        op,
        "document_list"
            | "edit_undo"
            | "edit_redo"
            | "layer_list"
            | "layer_add"
            | "image_crop_to_selection"
            | "image_flatten"
            | "effect_repeat"
            | "inspect_state"
            | "color_get"
            | "tool_list"
    ) {
        None
    } else {
        Some(require_object(params)?)
    };

    match op {
        "document_new" => {
            let map = map.unwrap();
            let dpi = opt_f64(map, "dpi")?.unwrap_or(96.0);
            document_new(app, req_u32(map, "width")?, req_u32(map, "height")?, dpi)
        }
        "document_open" => document_open(app, &req_string(map.unwrap(), "path")?),
        "document_save" => document_save(app, opt_string(map.unwrap(), "path")?),
        "document_close" => document_close(app, opt_usize(map.unwrap(), "index")?),
        "document_list" => document_list(app),
        "document_activate" => document_activate(app, req_usize(map.unwrap(), "index")?),
        "edit_perform" => edit_perform(app, &req_string(map.unwrap(), "action_id")?),
        "edit_undo" => edit_undo(app),
        "edit_redo" => edit_redo(app),
        "selection_op" => selection_op(app, &req_string(map.unwrap(), "op")?),
        "layer_list" => layer_list(app),
        "layer_import" | "layer_replace" => images::transfer(app, op, map.unwrap(), None),
        "layer_export" => images::export(app, map.unwrap()),
        "layer_add" => layer_add(app),
        "layer_op" => {
            let map = map.unwrap();
            layer_op(app, &req_string(map, "op")?, opt_usize(map, "index")?)
        }
        "layer_set_active" => layer_set_active(app, req_usize(map.unwrap(), "index")?),
        "layer_reorder" => {
            let map = map.unwrap();
            layer_reorder(app, req_usize(map, "from")?, req_usize(map, "to")?)
        }
        "layer_set_properties" => {
            let map = map.unwrap();
            let opacity = opt_u32(map, "opacity")?.map(|o| o.min(255) as u8);
            layer_set_properties(
                app,
                req_usize(map, "index")?,
                opt_string(map, "name")?,
                opt_bool(map, "visible")?,
                opacity,
                opt_string(map, "blend_mode")?,
            )
        }
        "image_resize" => {
            let map = map.unwrap();
            image_resize(
                app,
                req_u32(map, "width")?,
                req_u32(map, "height")?,
                opt_string(map, "mode")?.as_deref(),
                opt_bool(map, "gamma_linear")?,
                opt_f64(map, "dpi")?,
            )
        }
        "image_canvas_size" => {
            let map = map.unwrap();
            image_canvas_size(
                app,
                req_u32(map, "width")?,
                req_u32(map, "height")?,
                opt_string(map, "anchor")?.as_deref(),
                opt_string(map, "fill")?.as_deref(),
                opt_f64(map, "dpi")?,
            )
        }
        "image_transform" => image_transform(app, &req_string(map.unwrap(), "transform")?),
        "image_crop_to_selection" => image_crop_to_selection(app),
        "image_flatten" => image_flatten(app),
        "effect_list" => {
            let map = require_object(params)?;
            effect_list(opt_string(map, "query")?.as_deref())
        }
        "effect_schema" => effect_schema(&req_string(map.unwrap(), "id")?),
        "effect_apply" => {
            let map = map.unwrap();
            effect_apply(app, &req_string(map, "id")?, map.get("values").cloned())
        }
        "effect_repeat" => effect_repeat(app),
        "content_aware_fill" => {
            let map = require_object(params)?;
            content_aware_fill(app, map.get("values").cloned())
        }
        "inspect_state" => inspect_state(app),
        "inspect_preview" => {
            let map = require_object(params)?;
            inspect_preview(app, opt_usize(map, "layer")?, opt_u32(map, "max_side")?)
        }
        "color_get" => color_get(app),
        "color_set" => {
            let map = map.unwrap();
            color_set(
                app,
                opt_string(map, "primary")?,
                opt_string(map, "secondary")?,
                opt_bool(map, "swap")?,
            )
        }
        "tool_list" => tool_list(),
        "tool_select" => tool_select(app, &req_string(map.unwrap(), "tool_id")?),
        "tool_get_settings" => {
            let map = require_object(params)?;
            let id = opt_string(map, "tool_id")?;
            tool_get_settings(app, id.as_deref())
        }
        "tool_set_settings" => {
            let map = map.unwrap();
            let id = opt_string(map, "tool_id")?;
            let settings = map
                .get("settings")
                .cloned()
                .ok_or_else(|| "missing settings".to_string())?;
            tool_set_settings(app, id.as_deref(), settings)
        }
        "tool_stroke" => {
            let map = map.unwrap();
            let id = opt_string(map, "tool_id")?;
            let events = map
                .get("events")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "missing events array".to_string())?;
            let events = parse_stroke_events(events)?;
            tool_stroke(app, id.as_deref(), &events)
        }
        "text_create" => {
            let map = map.unwrap();
            text_create(
                app,
                req_string(map, "text")?,
                req_f64(map, "x")?,
                req_f64(map, "y")?,
                opt_string(map, "color")?,
                opt_bool(map, "editable")?,
            )
        }
        "text_update" => {
            let map = map.unwrap();
            text_update(
                app,
                req_usize(map, "layer")?,
                opt_string(map, "text")?,
                opt_f64(map, "x")?,
                opt_f64(map, "y")?,
                opt_string(map, "color")?,
            )
        }
        "paint_batch" => {
            let map = map.unwrap();
            if let Some(expected) = map.get("expected_document_id").filter(|v| !v.is_null()) {
                let id = expected.as_u64().ok_or("invalid expected_document_id")?;
                if app.active_ws().map(|ws| ws.document.id) != Some(id) {
                    return Err("active document changed; inspect_state before editing".into());
                }
            }
            let operations = map
                .get("operations")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "missing operations array".to_string())?;
            let preview = opt_bool(map, "preview")?.unwrap_or(false);
            paint_batch(
                app,
                operations,
                preview,
                opt_usize(map, "preview_layer")?,
                opt_u32(map, "preview_max_side")?,
            )
        }
        other => Err(format!("unknown control op: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fresh_doc;

    #[test]
    fn dispatch_document_new_and_stroke() {
        let mut app = fresh_doc(32, 32, None);
        dispatch(
            &mut app,
            "color_set",
            json!({ "primary": "#FF0000" }),
        )
        .unwrap();
        dispatch(
            &mut app,
            "tool_stroke",
            json!({
                "tool_id": "paintBrushTool",
                "events": [
                    { "kind": "down", "x": 2.0, "y": 2.0, "button": "left" },
                    { "kind": "move", "x": 20.0, "y": 20.0 },
                    { "kind": "up", "x": 20.0, "y": 20.0, "button": "left" }
                ]
            }),
        )
        .unwrap();
        let preview = dispatch(&mut app, "inspect_preview", json!({ "max_side": 32 })).unwrap();
        assert_eq!(preview["mime"], "image/png");
    }

    #[test]
    fn paint_batch_runs_ordered_ops_with_preview() {
        let mut app = fresh_doc(64, 48, None);
        let out = dispatch(
            &mut app,
            "paint_batch",
            json!({
                "operations": [
                    { "op": "image_transform", "transform": "rotate180" },
                    { "op": "image_resize", "width": 32, "height": 24 },
                    { "op": "layer_add" },
                    { "op": "effect_apply", "id": "invertColorsEffect" }
                ],
                "preview": true,
                "preview_max_side": 32
            }),
        )
        .unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["completed"].as_array().unwrap().len(), 4);
        assert_eq!(out["document"]["width"], 32);
        assert_eq!(out["document"]["height"], 24);
        assert_eq!(out["preview"]["mime"], "image/png");
        assert!(out["preview"]["base64"].as_str().unwrap().len() > 8);
    }

    #[test]
    fn paint_batch_rejects_invalid_params_before_mutation() {
        let mut app = fresh_doc(40, 40, None);
        let before = snapshot_active(&app);
        let err = dispatch(
            &mut app,
            "paint_batch",
            json!({
                "operations": [
                    { "op": "image_transform", "transform": "rotate180" },
                    { "op": "document_save", "path": "/tmp/x.png" }
                ]
            }),
        )
        .unwrap_err();
        assert!(err.contains("unsupported") || err.contains("disallowed"));
        assert_eq!(snapshot_active(&app), before);
    }

    #[test]
    fn paint_batch_reports_partial_failure() {
        let mut app = fresh_doc(40, 40, None);
        let out = dispatch(
            &mut app,
            "paint_batch",
            json!({
                "operations": [
                    { "op": "image_transform", "transform": "flipHorizontal" },
                    { "op": "layer_set_properties", "index": 99, "name": "missing" }
                ]
            }),
        )
        .unwrap();
        assert_eq!(out["ok"], false);
        assert_eq!(out["error_index"], 1);
        assert_eq!(out["completed"].as_array().unwrap().len(), 1);
        assert!(out["document"].is_object());
        assert!(out["error"].as_str().unwrap().contains("layer"));
    }

    #[test]
    fn paint_batch_requires_active_document() {
        let mut app = AppWorkspace::default();
        let err = paint_batch(
            &mut app,
            &[json!({ "op": "layer_add" })],
            false,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("active document"));
    }
}
