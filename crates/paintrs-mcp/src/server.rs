//! MCP tool surface for P0/P1 paint.rs operations.
use crate::session::Session;
use pdn_core::automation::StrokeEvent;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ServerCapabilities, ServerConfig};
use rmcp::{
    ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router, transport::stdio,
};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;

fn map_result(s: Result<String, String>) -> String {
    match s {
        Ok(v) => v,
        Err(e) => serde_json::json!({ "error": e }).to_string(),
    }
}

#[derive(Clone)]
pub struct PaintServer {
    session: Arc<Session>,
    #[allow(dead_code, reason = "tool_handler macro accesses this router field")]
    tool_router: ToolRouter<Self>,
}

impl Default for PaintServer {
    fn default() -> Self {
        Self::new()
    }
}

impl PaintServer {
    pub fn new() -> Self {
        Self {
            session: Arc::new(Session::new()),
            tool_router: Self::tool_router(),
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct DocumentNewParams {
    #[schemars(description = "Width in pixels")]
    width: u32,
    #[schemars(description = "Height in pixels")]
    height: u32,
    #[serde(default = "default_dpi")]
    #[schemars(description = "DPI (default 96)")]
    dpi: f64,
}

fn default_dpi() -> f64 {
    96.0
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PathParams {
    #[schemars(description = "Filesystem path")]
    path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct OptionalPathParams {
    #[schemars(description = "Filesystem path; omit to reuse the document's current path")]
    path: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct IndexParams {
    #[schemars(description = "Document or layer index")]
    index: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct OptionalIndexParams {
    index: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ActionParams {
    #[schemars(description = "Action id from pdn-core action registry, e.g. menu.edit.selectAll")]
    action_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct LayerOpParams {
    #[schemars(description = "delete | duplicate | merge_down | rasterize_text")]
    op: String,
    index: Option<usize>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct LayerReorderParams {
    from: usize,
    to: usize,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct LayerPropsParams {
    index: usize,
    name: Option<String>,
    visible: Option<bool>,
    opacity: Option<u8>,
    #[schemars(description = "Blend mode id, e.g. normal, multiply, overlay")]
    blend_mode: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ResizeParams {
    width: u32,
    height: u32,
    #[schemars(
        description = "adaptiveHighQuality|cubic|cubicSmooth|linear|linearLowQuality|lanczos3|fant|nearestNeighbor"
    )]
    mode: Option<String>,
    gamma_linear: Option<bool>,
    dpi: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct CanvasSizeParams {
    width: u32,
    height: u32,
    #[schemars(
        description = "topLeft|top|topRight|left|middle|right|bottomLeft|bottom|bottomRight"
    )]
    anchor: Option<String>,
    #[schemars(description = "transparent|primary|secondary|white|black")]
    fill: Option<String>,
    dpi: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TransformParams {
    #[schemars(description = "flipHorizontal|flipVertical|rotate90CW|rotate90CCW|rotate180")]
    transform: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct EffectQueryParams {
    #[schemars(description = "Optional substring filter on id or name")]
    query: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct EffectIdParams {
    #[schemars(description = "Effect id, e.g. invertColorsEffect or contentAwareFill")]
    id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct EffectApplyParams {
    id: String,
    #[schemars(description = "JSON object of control values; omitted keys keep defaults")]
    values: Option<Value>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PreviewParams {
    layer: Option<usize>,
    #[schemars(description = "Max side in pixels for the PNG preview (default 512, 0 = full)")]
    max_side: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ColorSetParams {
    #[schemars(description = "#RRGGBB or #RRGGBBAA")]
    primary: Option<String>,
    secondary: Option<String>,
    swap: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ToolIdParams {
    #[schemars(description = "Tool id, e.g. paintBrushTool, rectangleSelectTool")]
    tool_id: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ToolSettingsGetParams {
    tool_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ToolSettingsSetParams {
    tool_id: Option<String>,
    settings: Value,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct StrokeEventParam {
    #[schemars(description = "down|move|up|pen|key|wait|commit")]
    kind: String,
    x: Option<f64>,
    y: Option<f64>,
    #[schemars(description = "left|right|middle")]
    button: Option<String>,
    #[schemars(description = "Ctrl|Shift|Alt for down")]
    mods: Option<String>,
    #[schemars(description = "down|move|up for pen")]
    phase: Option<String>,
    pressure: Option<f64>,
    #[schemars(description = "Key combo, e.g. Enter or Shift+Enter")]
    combo: Option<String>,
    ms: Option<f64>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ToolStrokeParams {
    tool_id: Option<String>,
    events: Vec<StrokeEventParam>,
}

fn to_stroke_events(events: Vec<StrokeEventParam>) -> Result<Vec<StrokeEvent>, String> {
    events
        .into_iter()
        .map(|e| {
            Ok(match e.kind.as_str() {
                "down" => StrokeEvent::Down {
                    x: e.x.ok_or("down requires x")?,
                    y: e.y.ok_or("down requires y")?,
                    button: e.button.unwrap_or_else(|| "left".into()),
                    mods: e.mods,
                },
                "move" => StrokeEvent::Move {
                    x: e.x.ok_or("move requires x")?,
                    y: e.y.ok_or("move requires y")?,
                },
                "up" => StrokeEvent::Up {
                    x: e.x.ok_or("up requires x")?,
                    y: e.y.ok_or("up requires y")?,
                    button: e.button.unwrap_or_else(|| "left".into()),
                },
                "pen" => StrokeEvent::Pen {
                    phase: e.phase.ok_or("pen requires phase")?,
                    x: e.x.ok_or("pen requires x")?,
                    y: e.y.ok_or("pen requires y")?,
                    pressure: e.pressure.unwrap_or(0.5),
                },
                "key" => StrokeEvent::Key {
                    combo: e.combo.ok_or("key requires combo")?,
                },
                "wait" => StrokeEvent::Wait {
                    ms: e.ms.unwrap_or(16.0),
                },
                "commit" => StrokeEvent::Commit,
                other => return Err(format!("unknown stroke event kind: {other}")),
            })
        })
        .collect()
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TextCreateParams {
    text: String,
    x: f64,
    y: f64,
    #[schemars(description = "#RRGGBB")]
    color: Option<String>,
    editable: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct TextUpdateParams {
    layer: usize,
    text: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    color: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ValuesParams {
    values: Option<Value>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SelectionOpParams {
    #[schemars(description = "select_all|deselect|invert|erase|fill")]
    op: String,
}

#[tool_router]
impl PaintServer {
    #[tool(
        description = "Create a new blank document and make it active",
        annotations(
            title = "New document",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn document_new(&self, Parameters(p): Parameters<DocumentNewParams>) -> String {
        map_result(self.session.document_new(p.width, p.height, p.dpi))
    }

    #[tool(
        description = "Open an image file (png/jpeg/webp/pdn/psd/…) into a new tab",
        annotations(
            title = "Open document",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    fn document_open(&self, Parameters(p): Parameters<PathParams>) -> String {
        map_result(self.session.document_open(p.path))
    }

    #[tool(
        description = "Save the active document to path (format from extension)",
        annotations(
            title = "Save document",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    fn document_save(&self, Parameters(p): Parameters<OptionalPathParams>) -> String {
        map_result(self.session.document_save(p.path))
    }

    #[tool(
        description = "Close a document tab (active if index omitted)",
        annotations(
            title = "Close document",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn document_close(&self, Parameters(p): Parameters<OptionalIndexParams>) -> String {
        map_result(self.session.document_close(p.index))
    }

    #[tool(
        description = "List open documents",
        annotations(
            title = "List documents",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    fn document_list(&self) -> String {
        map_result(self.session.document_list())
    }

    #[tool(
        description = "Activate a document by index",
        annotations(
            title = "Activate document",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn document_activate(&self, Parameters(p): Parameters<IndexParams>) -> String {
        map_result(self.session.document_activate(p.index))
    }

    #[tool(
        description = "Run a registered menu action by id (undo/selectAll/…). Effect dialogs are short-circuited with defaults; prefer effect_apply for parameters",
        annotations(
            title = "Perform edit action",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn edit_perform(&self, Parameters(p): Parameters<ActionParams>) -> String {
        map_result(self.session.edit_perform(p.action_id))
    }

    #[tool(
        description = "Undo the last history entry",
        annotations(
            title = "Undo",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn edit_undo(&self) -> String {
        map_result(self.session.edit_undo())
    }

    #[tool(
        description = "Redo the next history entry",
        annotations(
            title = "Redo",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn edit_redo(&self) -> String {
        map_result(self.session.edit_redo())
    }

    #[tool(
        description = "Selection ops: select_all, deselect, invert, erase, fill (primary color)",
        annotations(
            title = "Selection operation",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn selection_op(&self, Parameters(p): Parameters<SelectionOpParams>) -> String {
        map_result(self.session.selection_op(p.op))
    }

    #[tool(
        description = "List layers and document metadata for the active document",
        annotations(
            title = "List layers",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    fn layer_list(&self) -> String {
        map_result(self.session.layer_list())
    }

    #[tool(
        description = "Add a new blank layer",
        annotations(
            title = "Add layer",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn layer_add(&self) -> String {
        map_result(self.session.layer_add())
    }

    #[tool(
        description = "Layer op: delete, duplicate, merge_down, or rasterize_text",
        annotations(
            title = "Layer operation",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn layer_op(&self, Parameters(p): Parameters<LayerOpParams>) -> String {
        map_result(self.session.layer_op(p.op, p.index))
    }

    #[tool(
        description = "Set the active layer index",
        annotations(
            title = "Set active layer",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn layer_set_active(&self, Parameters(p): Parameters<IndexParams>) -> String {
        map_result(self.session.layer_set_active(p.index))
    }

    #[tool(
        description = "Swap two layer indices (reorder)",
        annotations(
            title = "Reorder layers",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn layer_reorder(&self, Parameters(p): Parameters<LayerReorderParams>) -> String {
        map_result(self.session.layer_reorder(p.from, p.to))
    }

    #[tool(
        description = "Set layer name/visibility/opacity/blend_mode",
        annotations(
            title = "Set layer properties",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn layer_set_properties(&self, Parameters(p): Parameters<LayerPropsParams>) -> String {
        map_result(self.session.layer_set_properties(
            p.index,
            p.name,
            p.visible,
            p.opacity,
            p.blend_mode,
        ))
    }

    #[tool(
        description = "Resize the image (all layers)",
        annotations(
            title = "Resize image",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn image_resize(&self, Parameters(p): Parameters<ResizeParams>) -> String {
        map_result(
            self.session
                .image_resize(p.width, p.height, p.mode, p.gamma_linear, p.dpi),
        )
    }

    #[tool(
        description = "Change canvas size without resampling layer content",
        annotations(
            title = "Canvas size",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn image_canvas_size(&self, Parameters(p): Parameters<CanvasSizeParams>) -> String {
        map_result(
            self.session
                .image_canvas_size(p.width, p.height, p.anchor, p.fill, p.dpi),
        )
    }

    #[tool(
        description = "Flip or rotate the whole document",
        annotations(
            title = "Transform image",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn image_transform(&self, Parameters(p): Parameters<TransformParams>) -> String {
        map_result(self.session.image_transform(p.transform))
    }

    #[tool(
        description = "Crop the document to the current selection",
        annotations(
            title = "Crop to selection",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn image_crop_to_selection(&self) -> String {
        map_result(self.session.image_crop_to_selection())
    }

    #[tool(
        description = "Flatten all layers into one",
        annotations(
            title = "Flatten image",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn image_flatten(&self) -> String {
        map_result(self.session.image_flatten())
    }

    #[tool(
        description = "List built-in adjustments and effects (optional query filter)",
        annotations(
            title = "List effects",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    fn effect_list(&self, Parameters(p): Parameters<EffectQueryParams>) -> String {
        map_result(self.session.effect_list(p.query))
    }

    #[tool(
        description = "Get an effect's control schema and default values",
        annotations(
            title = "Effect schema",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    fn effect_schema(&self, Parameters(p): Parameters<EffectIdParams>) -> String {
        map_result(self.session.effect_schema(p.id))
    }

    #[tool(
        description = "Apply an effect/adjustment with JSON values (merges over defaults)",
        annotations(
            title = "Apply effect",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn effect_apply(&self, Parameters(p): Parameters<EffectApplyParams>) -> String {
        map_result(self.session.effect_apply(p.id, p.values))
    }

    #[tool(
        description = "Repeat the last successfully applied effect",
        annotations(
            title = "Repeat effect",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn effect_repeat(&self) -> String {
        map_result(self.session.effect_repeat())
    }

    #[tool(
        description = "Content-Aware Fill of the current selection (effect contentAwareFill). Requires a selection.",
        annotations(
            title = "Content-Aware Fill",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn content_aware_fill(&self, Parameters(p): Parameters<ValuesParams>) -> String {
        map_result(self.session.content_aware_fill(p.values))
    }

    #[tool(
        description = "JSON snapshot of session state (document, tool, colors)",
        annotations(
            title = "Inspect state",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    fn inspect_state(&self) -> String {
        map_result(self.session.inspect_state())
    }

    #[tool(
        description = "PNG preview of the composite (or a layer) as base64",
        annotations(
            title = "Inspect preview",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    fn inspect_preview(&self, Parameters(p): Parameters<PreviewParams>) -> String {
        map_result(self.session.inspect_preview(p.layer, p.max_side))
    }

    #[tool(
        description = "Get primary and secondary colors",
        annotations(
            title = "Get colors",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    fn color_get(&self) -> String {
        map_result(self.session.color_get())
    }

    #[tool(
        description = "Set primary/secondary colors (#RRGGBB) or swap them",
        annotations(
            title = "Set colors",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn color_set(&self, Parameters(p): Parameters<ColorSetParams>) -> String {
        map_result(self.session.color_set(p.primary, p.secondary, p.swap))
    }

    #[tool(
        description = "List all ToolType ids (Paint.NET + PhotoCraft extras)",
        annotations(
            title = "List tools",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    fn tool_list(&self) -> String {
        map_result(self.session.tool_list())
    }

    #[tool(
        description = "Select the active tool by id (e.g. paintBrushTool)",
        annotations(
            title = "Select tool",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn tool_select(&self, Parameters(p): Parameters<ToolIdParams>) -> String {
        map_result(self.session.tool_select(p.tool_id))
    }

    #[tool(
        description = "Read tool settings (active tool if tool_id omitted)",
        annotations(
            title = "Get tool settings",
            read_only_hint = true,
            open_world_hint = false
        )
    )]
    fn tool_get_settings(&self, Parameters(p): Parameters<ToolSettingsGetParams>) -> String {
        map_result(self.session.tool_get_settings(p.tool_id))
    }

    #[tool(
        description = "Update tool settings from a JSON object of key/value pairs",
        annotations(
            title = "Set tool settings",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn tool_set_settings(&self, Parameters(p): Parameters<ToolSettingsSetParams>) -> String {
        map_result(self.session.tool_set_settings(p.tool_id, p.settings))
    }

    #[tool(
        description = "Drive a tool with pointer/key events (down/move/up/pen/key/wait/commit). Coordinates are canvas pixels at zoom 100%. Healing/Remove/Patch/ObjectSelection are available as tools.",
        annotations(
            title = "Tool stroke",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn tool_stroke(&self, Parameters(p): Parameters<ToolStrokeParams>) -> String {
        match to_stroke_events(p.events) {
            Ok(events) => map_result(self.session.tool_stroke(p.tool_id, events)),
            Err(e) => map_result(Err(e)),
        }
    }

    #[tool(
        description = "Create an editable text layer at (x,y)",
        annotations(
            title = "Create text",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn text_create(&self, Parameters(p): Parameters<TextCreateParams>) -> String {
        map_result(
            self.session
                .text_create(p.text, p.x, p.y, p.color, p.editable),
        )
    }

    #[tool(
        description = "Update an existing text layer's text/position/color",
        annotations(
            title = "Update text",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn text_update(&self, Parameters(p): Parameters<TextUpdateParams>) -> String {
        map_result(
            self.session
                .text_update(p.layer, p.text, p.x, p.y, p.color),
        )
    }
}

#[tool_handler]
impl ServerHandler for PaintServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_instructions(
                "paint.rs MCP (P0/P1): attaches to a running paint.rs GUI when its title-bar MCP switch is on; otherwise headless. Prefer inspect_state then inspect_preview after spatial tools. Read-only tools are annotated readOnlyHint=true; pixel/file mutations are not. Do not retry a write after a connection error without re-checking state.",
            )
    }
}

pub async fn serve_stdio() -> anyhow::Result<()> {
    let server = PaintServer::new();
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
