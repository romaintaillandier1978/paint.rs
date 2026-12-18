//! MCP tool surface for P0/P1 paint.rs operations.
use crate::session::Session;
use pdn_core::automation::StrokeEvent;
use pdn_core::control::PAINT_BATCH_MAX_OPS;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ServerCapabilities, ServerConfig};
use rmcp::schemars::{self, JsonSchema, Schema, SchemaGenerator, json_schema};
use rmcp::{
    ServerHandler, ServiceExt, tool, tool_handler, tool_router, transport::stdio,
};
use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::sync::Arc;

/// JSON object with dynamic string keys.
///
/// `serde_json::Value`'s schemars impl is the bare boolean `true`, which ChatGPT Work
/// rejects as `invalid_tool_schema`. This wrapper advertises an explicit object schema
/// while still deserializing to a map the engine understands.
#[derive(Debug, Clone, Default, Serialize)]
pub struct JsonDict(pub serde_json::Map<String, Value>);

impl From<JsonDict> for Value {
    fn from(value: JsonDict) -> Self {
        Value::Object(value.0)
    }
}

impl<'de> Deserialize<'de> for JsonDict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        match value {
            Value::Object(map) => Ok(Self(map)),
            other => Err(D::Error::custom(format!(
                "expected a JSON object, got {}",
                json_value_kind(&other)
            ))),
        }
    }
}

impl JsonSchema for JsonDict {
    /// Inline into property schemas so `tools/list` does not hide the object behind `$ref`
    /// (and so clients see `type: "object"` at `properties.settings` / `properties.values`).
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "JsonDict".into()
    }

    fn schema_id() -> Cow<'static, str> {
        "paintrs_mcp::JsonDict".into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        // `additionalProperties: {}` (empty schema) allows any JSON value per key
        // without emitting a bare boolean schema node.
        json_schema!({
            "type": "object",
            "additionalProperties": {},
            "description": "JSON object with dynamic string keys (engine settings / effect values)"
        })
    }
}

fn json_value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}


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
    values: Option<JsonDict>,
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
    #[schemars(description = "JSON object of tool setting key/value pairs")]
    settings: JsonDict,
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

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
struct TextCreateParams {
    text: String,
    x: f64,
    y: f64,
    #[schemars(description = "#RRGGBB")]
    color: Option<String>,
    editable: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
struct TextUpdateParams {
    layer: usize,
    text: Option<String>,
    x: Option<f64>,
    y: Option<f64>,
    color: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ValuesParams {
    #[schemars(description = "JSON object of effect control values; omitted keys keep defaults")]
    values: Option<JsonDict>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SelectionOpParams {
    #[schemars(description = "select_all|deselect|invert|erase|fill")]
    op: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
struct LayerImportParams {
    /// Absolute local image path. Alternatively set source_document.
    path: Option<String>,
    /// Open document index instead of path. Defaults to its composite.
    source_document: Option<usize>,
    /// Copy only this layer from source_document, including transparency.
    source_layer: Option<usize>,
    /// contain (default), cover, exact, original (clip), stretch.
    fit: Option<String>,
    /// topLeft|top|topRight|left|middle|right|bottomLeft|bottom|bottomRight
    anchor: Option<String>,
    name: Option<String>,
    opacity: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
struct LayerReplaceParams {
    index: usize,
    /// Absolute local image path. Alternatively set source_document.
    path: Option<String>,
    /// Open document index instead of path. Defaults to its composite.
    source_document: Option<usize>,
    /// Copy only this layer from source_document, including transparency.
    source_layer: Option<usize>,
    /// contain (default), cover, exact, original (clip), stretch.
    fit: Option<String>,
    /// topLeft|top|topRight|left|middle|right|bottomLeft|bottom|bottomRight
    anchor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
struct LayerExportParams {
    index: usize,
    /// Absolute output path, new PNG only.
    path: String,
}

/// One typed step inside [`PaintServer::paint_batch`].
///
/// The `op` discriminant is part of the submitted arguments so approval UIs show the plan.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op")]
enum BatchOperation {
    #[serde(rename = "image_transform")]
    ImageTransform {
        #[schemars(description = "flipHorizontal|flipVertical|rotate90CW|rotate90CCW|rotate180")]
        transform: String,
    },
    #[serde(rename = "image_resize")]
    ImageResize {
        width: u32,
        height: u32,
        #[schemars(
            description = "adaptiveHighQuality|cubic|cubicSmooth|linear|linearLowQuality|lanczos3|fant|nearestNeighbor"
        )]
        mode: Option<String>,
        gamma_linear: Option<bool>,
        dpi: Option<f64>,
    },
    #[serde(rename = "image_canvas_size")]
    ImageCanvasSize {
        width: u32,
        height: u32,
        #[schemars(
            description = "topLeft|top|topRight|left|middle|right|bottomLeft|bottom|bottomRight"
        )]
        anchor: Option<String>,
        #[schemars(description = "transparent|primary|secondary|white|black")]
        fill: Option<String>,
        dpi: Option<f64>,
    },
    #[serde(rename = "layer_import")]
    LayerImport(LayerImportParams),
    #[serde(rename = "layer_replace")]
    LayerReplace(LayerReplaceParams),
    #[serde(rename = "text_create")]
    TextCreate(TextCreateParams),
    #[serde(rename = "text_update")]
    TextUpdate(TextUpdateParams),
    #[serde(rename = "layer_add")]
    LayerAdd,
    #[serde(rename = "layer_op")]
    LayerOp {
        #[schemars(description = "delete|duplicate|merge_down|rasterize_text")]
        action: String,
        index: Option<usize>,
    },
    #[serde(rename = "layer_set_active")]
    LayerSetActive { index: usize },
    #[serde(rename = "layer_reorder")]
    LayerReorder { from: usize, to: usize },
    #[serde(rename = "layer_set_properties")]
    LayerSetProperties {
        index: usize,
        name: Option<String>,
        visible: Option<bool>,
        opacity: Option<u8>,
        #[schemars(description = "Blend mode id, e.g. normal, multiply, overlay")]
        blend_mode: Option<String>,
    },
    #[serde(rename = "effect_apply")]
    EffectApply {
        #[schemars(description = "Effect id, e.g. invertColorsEffect")]
        id: String,
        #[schemars(description = "JSON object of control values; omitted keys keep defaults")]
        values: Option<JsonDict>,
    },
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct PaintBatchParams {
    /// Pass document.id from inspection to reject a tab switch during generation.
    expected_document_id: Option<u64>,
    #[schemars(
        description = "Ordered list of typed ops (max 32). Visible in approval args. Local image reads allowed. No document open/save/close or nested batch."
    )]
    operations: Vec<BatchOperation>,
    #[schemars(description = "If true, include a final PNG preview (same shape as inspect_preview)")]
    preview: Option<bool>,
    preview_layer: Option<usize>,
    #[schemars(description = "Max side in pixels for the PNG preview (default 512, 0 = full)")]
    preview_max_side: Option<u32>,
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
        map_result(
            self.session
                .effect_apply(p.id, p.values.map(Value::from)),
        )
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
        map_result(
            self.session
                .content_aware_fill(p.values.map(Value::from)),
        )
    }

    #[tool(
        description = "Session backend (gui/headless), document id, layers, tool and colors",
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
        description = "Session state plus PNG preview of the composite (or a layer) as base64",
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
        map_result(
            self.session
                .tool_set_settings(p.tool_id, Value::from(p.settings)),
        )
    }

    #[tool(
        description = "Insert a local image or another document as a new layer above the active layer. Preserves canvas and selection. Use paint_batch for a preview in the same call.",
        annotations(
            title = "Layer import",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn layer_import(&self, Parameters(p): Parameters<LayerImportParams>) -> String {
        map_result(self.session.layer_import(serde_json::json!(p)))
    }

    #[tool(
        description = "Replace all pixels of one raster layer, keeping its properties. Ignores selection. Undoable.",
        annotations(
            title = "Layer replace",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn layer_replace(&self, Parameters(p): Parameters<LayerReplaceParams>) -> String {
        map_result(self.session.layer_replace(serde_json::json!(p)))
    }

    #[tool(
        description = "Write an isolated full-size layer to a new PNG without changing the document or overwriting files.",
        annotations(
            title = "Layer export",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn layer_export(&self, Parameters(p): Parameters<LayerExportParams>) -> String {
        map_result(self.session.layer_export(serde_json::json!(p)))
    }

    #[tool(
        description = "Run an ordered, bounded batch of typed retouch ops (transforms, resize/canvas, layers including layer_import/replace, text_create/update, effect_apply) on the active document in one MCP call. Validates the whole list before mutating. Stops if the active document changes, MCP control drops, or a step fails; returns completed steps, error_index, and known final state. Local image reads allowed. No document open/save/close or nested batch. Each successful step has its own undo history entry (no compound undo group). Do not retry after a connection error without re-checking state — a partial write may have already applied.",
        annotations(
            title = "Batch retouch",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    fn paint_batch(&self, Parameters(p): Parameters<PaintBatchParams>) -> String {
        if p.operations.len() > PAINT_BATCH_MAX_OPS {
            return map_result(Err(format!(
                "paint_batch accepts at most {PAINT_BATCH_MAX_OPS} operations, got {}",
                p.operations.len()
            )));
        }
        if p.operations.is_empty() {
            return map_result(Err(
                "paint_batch requires a non-empty operations list".into()
            ));
        }
        match serde_json::to_value(&p.operations) {
            Ok(operations) => map_result(self.session.paint_batch_for_document(
                p.expected_document_id,
                operations,
                p.preview,
                p.preview_layer,
                p.preview_max_side,
            )),
            Err(e) => map_result(Err(format!("failed to encode batch operations: {e}"))),
        }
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
                "paint.rs MCP (P0/P1): attaches to a running paint.rs GUI when its title-bar MCP switch is on; otherwise headless. inspect_preview includes state. Use paint_batch with preview=true for edits in one call. Import generated files with layer_import (absolute path, fit=contain), never clipboard or document_open. Pass expected_document_id from inspect_state when generating. Import before deleting old layers. Read-only tools are annotated readOnlyHint=true; pixel/file mutations are not. Do not retry a write after a connection error without re-checking state.",
            )
    }
}

pub async fn serve_stdio() -> anyhow::Result<()> {
    let server = PaintServer::new();
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::handler::server::common::schema_for_input;
    use serde_json::json;

    fn property_schema<'a>(root: &'a Value, name: &str) -> &'a Value {
        root.get("properties")
            .and_then(|p| p.get(name))
            .unwrap_or_else(|| panic!("missing property schema for {name}"))
    }

    fn schema_contains_bare_boolean(node: &Value) -> bool {
        match node {
            Value::Bool(_) => true,
            Value::Array(items) => items.iter().any(schema_contains_bare_boolean),
            Value::Object(map) => map.values().any(schema_contains_bare_boolean),
            _ => false,
        }
    }

    #[test]
    fn tool_settings_and_values_schemas_are_objects_not_bare_booleans() {
        let settings = serde_json::Value::Object(
            (*schema_for_input::<ToolSettingsSetParams>().unwrap()).clone(),
        );
        let values = serde_json::Value::Object((*schema_for_input::<ValuesParams>().unwrap()).clone());
        let effect = serde_json::Value::Object(
            (*schema_for_input::<EffectApplyParams>().unwrap()).clone(),
        );

        for (label, root, prop) in [
            ("tool_set_settings", &settings, "settings"),
            ("content_aware_fill", &values, "values"),
            ("effect_apply", &effect, "values"),
        ] {
            let schema = property_schema(root, prop);
            assert!(
                !matches!(schema, Value::Bool(_)),
                "{label}.{prop} must not be a bare boolean schema, got {schema}"
            );
            let type_includes_object = match schema.get("type") {
                Some(Value::String(t)) => t == "object",
                // Option<T> may advertise ["object","null"] under draft 2020-12.
                Some(Value::Array(items)) => {
                    items.iter().any(|t| t.as_str() == Some("object"))
                }
                _ => false,
            };
            assert!(
                type_includes_object,
                "{label}.{prop} should include type=object, got {schema}"
            );
            // Nested schema nodes must also avoid bare booleans (ChatGPT Work).
            assert!(
                !schema_contains_bare_boolean(schema),
                "{label}.{prop} still embeds a bare boolean: {schema}"
            );
        }
    }

    #[test]
    fn json_dict_deserializes_objects_and_rejects_scalars() {
        let ok: JsonDict = serde_json::from_value(json!({ "brushWidth": 12, "aa": true })).unwrap();
        assert_eq!(ok.0.get("brushWidth"), Some(&json!(12)));
        assert!(serde_json::from_value::<JsonDict>(json!(true)).is_err());
        assert!(serde_json::from_value::<JsonDict>(json!("x")).is_err());
        let params: ToolSettingsSetParams = serde_json::from_value(json!({
            "tool_id": "paintBrushTool",
            "settings": { "brushWidth": 8 }
        }))
        .unwrap();
        assert_eq!(params.settings.0["brushWidth"], 8);
        let effect: EffectApplyParams = serde_json::from_value(json!({
            "id": "invertColorsEffect",
            "values": { "amount": 1 }
        }))
        .unwrap();
        assert_eq!(effect.values.unwrap().0["amount"], 1);
        let caf: ValuesParams = serde_json::from_value(json!({ "values": null })).unwrap();
        assert!(caf.values.is_none());
    }

    #[test]
    fn tools_list_advertises_paint_batch_and_fixed_schemas() {
        let tools = PaintServer::tool_router().list_all();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert!(names.contains(&"paint_batch"));
        for name in ["layer_import", "layer_replace", "layer_export"] {
            assert!(names.contains(&name));
        }
        assert!(names.contains(&"tool_set_settings"));
        assert!(names.contains(&"content_aware_fill"));

        let settings_tool = tools
            .iter()
            .find(|t| t.name == "tool_set_settings")
            .expect("tool_set_settings");
        let settings_schema = Value::Object((*settings_tool.input_schema).clone());
        let settings_prop = property_schema(&settings_schema, "settings");
        assert!(!matches!(settings_prop, Value::Bool(_)));
        assert_eq!(settings_prop["type"], "object");

        let batch = tools
            .iter()
            .find(|t| t.name == "paint_batch")
            .expect("paint_batch");
        assert_eq!(batch.annotations.as_ref().unwrap().destructive_hint, Some(true));
        assert_eq!(batch.annotations.as_ref().unwrap().read_only_hint, Some(false));
        let batch_schema = Value::Object((*batch.input_schema).clone());
        assert!(batch_schema["properties"].get("operations").is_some());
    }

    #[test]
    fn paint_batch_params_keep_operations_visible() {
        let params: PaintBatchParams = serde_json::from_value(json!({
            "operations": [
                { "op": "image_transform", "transform": "flipHorizontal" },
                { "op": "layer_op", "action": "duplicate" },
                { "op": "effect_apply", "id": "invertColorsEffect", "values": {} }
            ],
            "preview": true,
            "preview_max_side": 64
        }))
        .unwrap();
        assert_eq!(params.operations.len(), 3);
        let encoded = serde_json::to_value(&params.operations).unwrap();
        assert_eq!(encoded[0]["op"], "image_transform");
        assert_eq!(encoded[1]["action"], "duplicate");
        assert_eq!(encoded[2]["id"], "invertColorsEffect");
    }
}
