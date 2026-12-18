//! Headless helpers for driving `AppWorkspace` without the egui shell: pointer strokes, UI-request
//! auto-confirm, and document open/save shortcuts used by the MCP server and by tests.
use crate::action::UiRequest;
use crate::app::AppWorkspace;
use crate::canvas::ImageData;
use crate::document::layer::LayerProperties;
use crate::document::text_layer::{self, TextSpec};
use crate::document::workspace::DocumentWorkspace;
use crate::io::codecs::{self, Decoded};
use crate::io::encode::{self, SaveOptions};
use crate::io::pdn::{self, PdnDocument};
use crate::io::{ops, psd};
use crate::tool::{KeyPress, MouseButton, PointerInput, PointerSample, PointerType, ToolType};
use crate::util::color::Color;
use serde_json::Value;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PenPhase {
    Down,
    Move,
    Up,
}

/// One harness input. Coordinates are raw canvas pointer positions (a device pixel's top-left at
/// zoom 100 %); each tool applies its own Paint.NET pointer rule.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ev {
    Down(f64, f64, MouseButton),
    /// A press with `"Ctrl"`, `"Shift"` or `"Alt"` held until the next `Up`.
    DownMods(f64, f64, MouseButton, &'static str),
    Move(f64, f64),
    Up(f64, f64, MouseButton),
    /// A pen sample (left button) with this pressure.
    Pen(PenPhase, f64, f64, f64),
    /// A key press: `"Enter"`, `"Escape"`, `"Shift+Enter"` …
    Key(&'static str),
    /// Only advances the clock by this many ms.
    Wait(f64),
    /// `Tool::commit_pending`.
    Commit,
}

/// Owned stroke events for external callers (MCP); same semantics as [`Ev`].
#[derive(Clone, Debug, PartialEq)]
pub enum StrokeEvent {
    Down {
        x: f64,
        y: f64,
        button: String,
        mods: Option<String>,
    },
    Move {
        x: f64,
        y: f64,
    },
    Up {
        x: f64,
        y: f64,
        button: String,
    },
    Pen {
        phase: String,
        x: f64,
        y: f64,
        pressure: f64,
    },
    Key {
        combo: String,
    },
    Wait {
        ms: f64,
    },
    Commit,
}

fn parse_button(name: &str) -> Result<MouseButton, String> {
    match name.to_ascii_lowercase().as_str() {
        "left" | "l" | "0" => Ok(MouseButton::Left),
        "right" | "r" | "2" => Ok(MouseButton::Right),
        "middle" | "m" | "1" => Ok(MouseButton::Middle),
        other => Err(format!("unknown mouse button: {other}")),
    }
}

/// Activates `t` if needed, then delivers each event, advancing `app.now_ms` by 16 ms per event
/// (plus `Wait`'s amount) and running `Tool::on_frame` after each.
pub fn drive_tool(app: &mut AppWorkspace, t: ToolType, events: &[Ev]) {
    if app.tool_type != Some(t) {
        app.set_active_tool_from_type(t);
    }
    let input = |kind, x, y, pressure, time_ms| PointerInput {
        pointer_type: kind,
        samples: vec![PointerSample {
            x,
            y,
            pressure,
            time_ms,
        }],
    };
    for &ev in events {
        let now = app.now_ms + 16.0 + if let Ev::Wait(ms) = ev { ms } else { 0.0 };
        app.now_ms = now;
        match ev {
            Ev::Down(x, y, b) => {
                app.on_mouse_down(x, y, b, &input(PointerType::Mouse, x, y, None, now));
            }
            Ev::DownMods(x, y, b, m) => {
                app.set_modifier_keys(m == "Ctrl", m == "Shift", m == "Alt");
                app.on_mouse_down(x, y, b, &input(PointerType::Mouse, x, y, None, now));
            }
            Ev::Move(x, y) => {
                app.on_mouse_move(x, y, &input(PointerType::Mouse, x, y, None, now));
            }
            Ev::Up(x, y, b) => {
                app.on_mouse_up(x, y, b, &input(PointerType::Mouse, x, y, None, now));
                app.set_modifier_keys(false, false, false);
            }
            Ev::Pen(phase, x, y, p) => {
                let i = input(PointerType::Pen, x, y, Some(p), now);
                match phase {
                    PenPhase::Down => app.on_mouse_down(x, y, MouseButton::Left, &i),
                    PenPhase::Move => app.on_mouse_move(x, y, &i),
                    PenPhase::Up => app.on_mouse_up(x, y, MouseButton::Left, &i),
                };
            }
            Ev::Key(k) => {
                let parts: Vec<&str> = k.split('+').collect();
                let (key, mods) = parts.split_last().expect("a key");
                app.on_key_press(&KeyPress {
                    key: key.to_string(),
                    shift: mods.contains(&"Shift"),
                    ctrl: mods.contains(&"Ctrl"),
                    alt: mods.contains(&"Alt"),
                    meta: false,
                });
            }
            Ev::Wait(_) => {}
            Ev::Commit => {
                app.with_tool(|t, app| t.commit_pending(app));
            }
        }
        app.on_frame(now);
        confirm_pending_ui(app);
    }
}

/// Same as [`drive_tool`], with owned event payloads for MCP / external automation.
pub fn drive_stroke(
    app: &mut AppWorkspace,
    tool: ToolType,
    events: &[StrokeEvent],
) -> Result<(), String> {
    if app.tool_type != Some(tool) {
        app.set_active_tool_from_type(tool);
    }
    let input = |kind, x, y, pressure, time_ms| PointerInput {
        pointer_type: kind,
        samples: vec![PointerSample {
            x,
            y,
            pressure,
            time_ms,
        }],
    };
    for ev in events {
        let wait = if let StrokeEvent::Wait { ms } = ev { *ms } else { 0.0 };
        let now = app.now_ms + 16.0 + wait;
        app.now_ms = now;
        match ev {
            StrokeEvent::Down { x, y, button, mods } => {
                let b = parse_button(button)?;
                if let Some(m) = mods {
                    app.set_modifier_keys(m == "Ctrl", m == "Shift", m == "Alt");
                }
                app.on_mouse_down(*x, *y, b, &input(PointerType::Mouse, *x, *y, None, now));
            }
            StrokeEvent::Move { x, y } => {
                app.on_mouse_move(*x, *y, &input(PointerType::Mouse, *x, *y, None, now));
            }
            StrokeEvent::Up { x, y, button } => {
                let b = parse_button(button)?;
                app.on_mouse_up(*x, *y, b, &input(PointerType::Mouse, *x, *y, None, now));
                app.set_modifier_keys(false, false, false);
            }
            StrokeEvent::Pen {
                phase,
                x,
                y,
                pressure,
            } => {
                let i = input(PointerType::Pen, *x, *y, Some(*pressure), now);
                match phase.to_ascii_lowercase().as_str() {
                    "down" => app.on_mouse_down(*x, *y, MouseButton::Left, &i),
                    "move" => app.on_mouse_move(*x, *y, &i),
                    "up" => app.on_mouse_up(*x, *y, MouseButton::Left, &i),
                    other => return Err(format!("unknown pen phase: {other}")),
                };
            }
            StrokeEvent::Key { combo } => {
                let parts: Vec<&str> = combo.split('+').collect();
                let (key, mods) = parts
                    .split_last()
                    .ok_or_else(|| "empty key combo".to_string())?;
                app.on_key_press(&KeyPress {
                    key: (*key).to_string(),
                    shift: mods.contains(&"Shift"),
                    ctrl: mods.contains(&"Ctrl"),
                    alt: mods.contains(&"Alt"),
                    meta: false,
                });
            }
            StrokeEvent::Wait { .. } => {}
            StrokeEvent::Commit => {
                app.with_tool(|t, app| t.commit_pending(app));
            }
        }
        app.on_frame(now);
        confirm_pending_ui(app);
    }
    Ok(())
}

/// Auto-accepts MCP-safe `UiRequest`s (rasterize text prompts). Leaves dialogs alone.
pub fn confirm_pending_ui(app: &mut AppWorkspace) {
    loop {
        let Some(idx) = app.ui_requests.iter().position(|r| {
            matches!(r, UiRequest::RasterizeText { .. })
        }) else {
            break;
        };
        let UiRequest::RasterizeText { layer, then } = app.ui_requests.remove(idx) else {
            break;
        };
        text_layer::confirm(app, layer, then);
    }
}

fn single_layer(image: ImageData, dpi: Option<f64>) -> PdnDocument {
    PdnDocument {
        width: image.width,
        height: image.height,
        resolution: dpi.unwrap_or(96.0),
        layers: vec![(
            LayerProperties::new("Background", true, true, 255),
            image,
        )],
        texts: Vec::new(),
        header_xml: String::new(),
    }
}

pub(crate) fn decode_path(path: &Path) -> Result<(PdnDocument, &'static str), String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image");
    let format = codecs::detect_format(name, None, &bytes)
        .ok_or_else(|| format!("unsupported image format for {name}"))?;
    let doc = match format {
        "pdn" => pdn::decode(&bytes).map_err(|e| e.to_string())?,
        "psd" => psd::decode(&bytes).map_err(|e| e.to_string())?,
        other => {
            let Decoded { image, dpi } = codecs::decode(other, &bytes).map_err(|e| e.to_string())?;
            single_layer(image, dpi)
        }
    };
    Ok((doc, format))
}

/// Opens `path` into a new workspace tab (same shape as the GUI open flow, without dialogs).
pub fn open_path(app: &mut AppWorkspace, path: &Path) -> Result<usize, String> {
    let (pdn_doc, format) = decode_path(path)?;
    let document = pdn_doc.to_document();
    let i = app.create_blank_document_in_new_workspace(
        document.width,
        document.height,
        document.resolution,
        false,
    );
    let ws = &mut app.documents[i];
    ws.set_document_and_active_layer(document, 0);
    ws.view.fit_viewport();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image")
        .to_string();
    ws.set_file_info(
        Some(name),
        Some(path.to_string_lossy().into_owned()),
        Some(format.into()),
        Value::Null,
    );
    ws.set_dirty(false);
    Ok(i)
}

/// Saves the active document to `path`. Format from extension (default `pdn`).
pub fn save_path(app: &mut AppWorkspace, path: &Path) -> Result<(), String> {
    let ws = app.active_ws().ok_or_else(|| "no active document".to_string())?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("image");
    let format_owned: String = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .map(|e| match e.as_str() {
            "jpg" | "jpeg" | "jpe" => "jpeg".to_string(),
            "tif" => "tiff".to_string(),
            other => other.to_string(),
        })
        .unwrap_or_else(|| "pdn".to_string());
    let format = format_owned.as_str();
    let bytes = match format {
        "pdn" => pdn::encode(&ws.document).map_err(|e| e.to_string())?,
        "psd" => psd::encode(&ws.document).map_err(|e| e.to_string())?,
        other => {
            let image = ws
                .document
                .composite()
                .get_image_data(0, 0, ws.document.width, ws.document.height);
            let options = SaveOptions {
                dpi: ws.document.resolution,
                ..SaveOptions::default_for(other)
            };
            encode::encode(&image, other, &options).map_err(|e| e.to_string())?
        }
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, &bytes).map_err(|e| e.to_string())?;
    if let Some(ws) = app.active_ws_mut() {
        ws.set_file_info(
            Some(name.to_string()),
            Some(path.to_string_lossy().into_owned()),
            Some(format.into()),
            Value::Null,
        );
        ws.set_dirty(false);
    }
    Ok(())
}

/// PNG bytes of the active document's composite (or a single layer when `layer` is set).
pub fn preview_png(app: &AppWorkspace, layer: Option<usize>, max_side: u32) -> Result<Vec<u8>, String> {
    let ws = app.active_ws().ok_or_else(|| "no active document".to_string())?;
    let (w, h, data) = match layer {
        Some(i) => {
            let layer = ws
                .document
                .layers
                .get_at(i)
                .ok_or_else(|| format!("no layer {i}"))?;
            let (lw, lh) = (layer.surface.width(), layer.surface.height());
            (
                lw,
                lh,
                layer.surface.get_image_data(0, 0, lw, lh).data,
            )
        }
        None => {
            let (w, h) = (ws.document.width, ws.document.height);
            (
                w,
                h,
                ws.document.composite().get_image_data(0, 0, w, h).data,
            )
        }
    };
    let (out_w, out_h) = if max_side == 0 || w.max(h) <= max_side {
        (w, h)
    } else if w >= h {
        let out_w = max_side;
        let out_h = ((h as f64) * (max_side as f64) / (w as f64)).round().max(1.0) as u32;
        (out_w, out_h)
    } else {
        let out_h = max_side;
        let out_w = ((w as f64) * (max_side as f64) / (h as f64)).round().max(1.0) as u32;
        (out_w, out_h)
    };
    let rgba = if (out_w, out_h) == (w, h) {
        data
    } else {
        crate::resample::resize(
            &data,
            w,
            h,
            out_w,
            out_h,
            crate::resample::ResizeMode::Bilinear,
            crate::resample::Gamma::Linear,
        )
    };
    let img = ImageData {
        width: out_w,
        height: out_h,
        data: rgba,
    };
    encode::encode(&img, "png", &SaveOptions::default_for("png")).map_err(|e| e.to_string())
}

/// Parses `#RRGGBB` or `#RRGGBBAA` (AA ignored for Color::from_hex alpha quirk unless length 9).
pub fn parse_color(hex: &str) -> Result<Color, String> {
    let h = hex.trim();
    if !h.starts_with('#') || !(h.len() == 7 || h.len() == 9) {
        return Err(format!("expected #RRGGBB or #RRGGBBAA, got {hex}"));
    }
    let mut c = Color::from_hex(&h[..7]);
    if h.len() == 9 {
        c.alpha = u8::from_str_radix(&h[7..9], 16).map_err(|e| e.to_string())?;
    }
    Ok(c)
}

pub fn color_hex(c: Color) -> String {
    if c.alpha == 255 {
        format!("#{:02X}{:02X}{:02X}", c.red, c.green, c.blue)
    } else {
        format!(
            "#{:02X}{:02X}{:02X}{:02X}",
            c.red, c.green, c.blue, c.alpha
        )
    }
}

/// Creates or updates an editable text layer from a [`TextSpec`].
pub fn set_text_layer(app: &mut AppWorkspace, layer: Option<usize>, spec: TextSpec) -> Result<usize, String> {
    confirm_pending_ui(app);
    app.commit_tool_first(|app| {
        let ws = app
            .active_ws_mut()
            .ok_or_else(|| "no active document".to_string())?;
        let index = match layer {
            Some(i) => {
                if ws.document.layers.get_at(i).is_none() {
                    return Err(format!("no layer {i}"));
                }
                i
            }
            None => {
                ws.execute_function(crate::history::functions::add_new_blank_layer);
                ws.active_layer
            }
        };
        let (w, h) = (ws.document.width, ws.document.height);
        let layer = ws
            .document
            .layers
            .get_at_mut(index)
            .ok_or_else(|| format!("no layer {index}"))?;
        let name: String = spec
            .text
            .chars()
            .take(20)
            .map(|c| if c == '\n' { ' ' } else { c })
            .collect();
        if !name.is_empty() {
            layer.properties.name = name;
        }
        layer.surface = text_layer::render(&spec, w, h);
        layer.text = Some(spec);
        ws.invalidate(None);
        ws.set_dirty(true);
        Ok(index)
    })
}

/// Convenience: resize / canvas / transform wrappers that also confirm UI prompts.
pub fn resize_image(
    app: &mut AppWorkspace,
    w: u32,
    h: u32,
    mode: crate::resample::ResizeMode,
    gamma: crate::resample::Gamma,
    dpi: f64,
) -> Result<(), String> {
    confirm_pending_ui(app);
    ops::resize_image(app, w, h, mode, gamma, dpi).map_err(|e| format!("{e:?}"))
}

pub fn change_canvas_size(
    app: &mut AppWorkspace,
    w: u32,
    h: u32,
    anchor: ops::Anchor,
    fill: ops::CanvasFill,
    dpi: f64,
) -> Result<(), String> {
    confirm_pending_ui(app);
    ops::change_canvas_size(app, w, h, anchor, fill, dpi).map_err(|e| format!("{e:?}"))
}

pub fn transform_document(app: &mut AppWorkspace, t: ops::Transform) -> Result<(), String> {
    confirm_pending_ui(app);
    ops::transform_document(app, t).map_err(|e| format!("{e:?}"))
}

pub fn active_document_snapshot(ws: &DocumentWorkspace) -> Value {
    let layers: Vec<Value> = ws
        .document
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| {
            serde_json::json!({
                "index": i,
                "name": l.properties.name,
                "visible": l.properties.visible,
                "opacity": l.properties.opacity,
                "blend_mode": l.properties.blend_mode.value(),
                "is_text": l.text.is_some(),
                "is_background": l.properties.is_background,
            })
        })
        .collect();
    serde_json::json!({
        "id": ws.document.id,
        "width": ws.document.width,
        "height": ws.document.height,
        "dpi": ws.document.resolution,
        "dirty": ws.dirty,
        "file_name": ws.file_name,
        "file_path": ws.file_path,
        "file_format": ws.file_format,
        "active_layer": ws.active_layer,
        "selection_empty": ws.selection.is_empty(),
        "layers": layers,
    })
}

/// Ensures a blank document exists (for MCP session startup).
pub fn ensure_document(app: &mut AppWorkspace, w: u32, h: u32, dpi: f64) -> usize {
    if app.active_ws().is_some() {
        return app.active.unwrap_or(0);
    }
    app.create_blank_document_in_new_workspace(w, h, dpi, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::fresh_doc;

    #[test]
    fn drive_stroke_paints_a_line() {
        let mut app = fresh_doc(32, 32, None);
        drive_stroke(
            &mut app,
            ToolType::PaintBrush,
            &[
                StrokeEvent::Down {
                    x: 2.0,
                    y: 2.0,
                    button: "left".into(),
                    mods: None,
                },
                StrokeEvent::Move { x: 20.0, y: 20.0 },
                StrokeEvent::Up {
                    x: 20.0,
                    y: 20.0,
                    button: "left".into(),
                },
            ],
        )
        .unwrap();
        let png = preview_png(&app, Some(0), 0).unwrap();
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
    }
}
