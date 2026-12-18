# paint.rs MCP server

The `paintrs-mcp` MCP server exposes [`pdn-core`](crates/pdn-core) to an LLM through the [Model Context Protocol](https://modelcontextprotocol.io/) (**stdio** transport).

When the native `paintrs` GUI has **MCP on** (title-bar toggle left of Settings), the MCP process **attaches** to it over a local control socket and mutates the same `AppWorkspace` — edits show up live in the window. If the socket appears after `paintrs-mcp` started headless, the next tool call promotes to the GUI. If no GUI is listening, it uses a headless engine thread. Set `PAINTRS_MCP_HEADLESS=1` to force headless even when the GUI is open.

Current coverage: **P0 + P1** from the feasibility study (documents, editing, layers, image geometry, parametric effects, inspection, colors, canvas tools, text, content-aware / healing via tools).

## Run

```sh
cargo build -p paintrs-mcp --release
# binary: target/release/paintrs-mcp
```

Example MCP client config (Cursor / Claude Desktop):

```json
{
  "mcpServers": {
    "paint.rs": {
      "command": "/path/to/paint.rs/target/release/paintrs-mcp"
    }
  }
}
```

Object Selection with MobileSAM (optional, heavy):

```sh
cargo build -p paintrs-mcp --release --features sam
```

Logs go to **stderr**; stdout is reserved for MCP JSON-RPC.

Each tool advertises MCP `annotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`, `openWorldHint`) so clients can apply `writes` / approval policies. Inspect/list/schema getters are `readOnlyHint: true`; pixel and filesystem mutations are not.

JSON object parameters (`tool_set_settings.settings`, `effect_apply.values`, `content_aware_fill.values`) are advertised as explicit `type: "object"` schemas with dynamic keys (not schemars’ bare-boolean `true` for `serde_json::Value`), so strict clients such as ChatGPT Work accept `tools/list`.

## Usage principles for an LLM

1. Call `inspect_state` to learn the active document, layers, tool, and colors.
2. After a spatial gesture (`tool_stroke`, selection, healing…), call `inspect_preview` for a base64 PNG.
3. For an effect: `effect_schema`, then `effect_apply` with a JSON values object.
4. Tool ids are `ToolType` ids (`paintBrushTool`, `healingBrushTool`, …) — see `tool_list`.
5. `tool_stroke` coordinates are **canvas pixels at 100% zoom** (origin at the document’s top-left).
6. When several transforms / resizes / layer / effect steps can share one approval, prefer **`paint_batch`** over repeated unitary calls (ChatGPT Work validates per call).

---

## Supported (P0 / P1)

### Documents and files

| MCP tool | Role |
|---|---|
| `document_new` | New document (width, height, dpi) |
| `document_open` | Open a file (png, jpeg, webp, gif, bmp, tiff, tga, pdn, psd, dds, jxl, avif, heic, … depending on codecs) |
| `document_save` | Save the active document (format from extension) |
| `document_close` | Close a tab |
| `document_list` / `document_activate` | Multi-document |

**Out of scope here:** Print, Open Recent, Acquire / scanner, Batch Export GUI, native OS dialogs.

### Editing

| MCP tool | Role |
|---|---|
| `edit_undo` / `edit_redo` | History |
| `edit_perform` | Action registry (`menu.edit.selectAll`, cut/copy/paste ids, …). `EffectDialog` requests are short-circuited with **defaults** |
| `selection_op` | `select_all`, `deselect`, `invert`, `erase`, `fill` (primary color) |

Clipboard actions requiring the GUI are not a reliable image transfer. Use layer_import with source_document instead.

### Layers

| MCP tool | Role |
|---|---|
| `layer_list` | Layer metadata |
| `layer_add` | New blank layer |
| `layer_import` | Insert a file or open document above the active layer and activate the result |
| `layer_replace` | Replace the pixels of raster layer `index`, preserving its properties |
| `layer_export` | Export layer `index` to an absolute, new PNG `path`, without saving the document |
| `layer_op` | `delete`, `duplicate`, `merge_down`, `rasterize_text` |
| `layer_set_active` | Active layer |
| `layer_reorder` | Swap indices |
| `layer_set_properties` | name, visible, opacity, blend_mode |

### Generated images and transfers

Use an absolute local `path` or `source_document` (open tab index, optionally `source_layer` for raw pixels).
Import and replace preserve the canvas and selection and operate on the full layer.
Layered files are composited. Import accepts `name` and `opacity` (0–255).
The default `fit` is `contain` (proportional, transparent padding). Use `cover` for proportional cropping,
`original` for unscaled placement with clipping, `stretch` for independent scaling, or `exact` to reject a size mismatch.
The nine canvas anchors are supported via `anchor` (default `middle`).
Each transfer supports undo. Export does not overwrite existing files.

After generation, pass the inspected `document.id` as `expected_document_id` to guard against a tab switch.
For a background and two unwanted layers at 1 and 2, import first above the top layer.
This keeps the originals intact if decoding or resizing fails. One `paint_batch` call can include the final preview.
The client controls approvals.

```json
{
  "expected_document_id": 42,
  "operations": [
    {"op":"layer_set_active","index":2},
    {"op":"layer_import","path":"/tmp/chat.png","name":"Chat","fit":"contain"},
    {"op":"layer_op","action":"delete","index":2},
    {"op":"layer_op","action":"delete","index":1},
    {"op":"layer_set_active","index":1}
  ],
  "preview":true
}
```

### Image (geometry)

| MCP tool | Role |
|---|---|
| `image_resize` | Resize all layers |
| `image_canvas_size` | Canvas size + anchor + fill |
| `image_transform` | Flip / rotate document |
| `image_crop_to_selection` | Crop to selection |
| `image_flatten` | Flatten |

### Batch retouch

| MCP tool | Role |
|---|---|
| `paint_batch` | Ordered, bounded list (max 32) of typed ops on the **active** document in one MCP call |

Supported ops (unitary tools remain available):

- `image_transform`, `image_resize`, `image_canvas_size`
- `layer_add`, `layer_op` (field `action`: `delete` \| `duplicate` \| `merge_down` \| `rasterize_text`), `layer_set_active`, `layer_reorder`, `layer_set_properties`
- `layer_import`, `layer_replace`, `text_create`, `text_update`, `effect_apply`

Not in this lot: nested `paint_batch`, file open/save/close, strokes, selection, layer export, arbitrary `edit_perform`.

Behaviour:

1. Checks operation syntax and decodes layer file inputs before editing (512 MiB total decoded). Document-dependent checks run at each step. A batch is not atomic.
2. Keeps the same session/document; stops if the active document index changes, MCP control is cut, or a step fails.
3. Response includes `ok`, `completed` (finished steps), `error_index` / `error` on failure, `document` / `active` as the known final state, and optional `preview` in the same shape as `inspect_preview` when `preview: true`.
4. **No automatic retry** after a broken control socket (a partial write may already have applied). Re-check with `inspect_state` before continuing.
5. Annotations: `destructiveHint=true`, `readOnlyHint=false` (pixel-mutating; data-loss risk).

**Undo:** history is the same as for individual calls. Layer activation and property changes do not create undo entries. There is **no** compound undo group for the batch. Undo/redo reverse completed steps one at a time; failed or skipped steps leave no entry.

Example (one approval for four edits):

```json
{
  "operations": [
    { "op": "image_transform", "transform": "rotate180" },
    { "op": "image_resize", "width": 512, "height": 384 },
    { "op": "layer_add" },
    { "op": "effect_apply", "id": "invertColorsEffect", "values": {} }
  ],
  "preview": true,
  "preview_max_side": 512
}
```

### Parametric effects / adjustments

| MCP tool | Role |
|---|---|
| `effect_list` | Catalog (optional `query` filter) |
| `effect_schema` | Controls + JSON defaults |
| `effect_apply` | Apply with values merged over defaults |
| `effect_repeat` | Repeat the last successful effect |
| `content_aware_fill` | Shortcut to `contentAwareFill` (selection required) |

`effect_list` uses the full lookup catalog. For `bbFillFromFile`, pass an absolute path in `values.file`. Clipboard-dependent effects return an explicit error.

Covers **built-in** effects / adjustments (Paint.NET, PhotoCraft Extra, BoltBait-inspired, forum) whose `Control` schema can be exposed as JSON (sliders, checkbox, select, curve, color, text, …).

### Inspection (LLM feedback)

| MCP tool | Role |
|---|---|
| `inspect_state` | JSON session state including `backend` (gui/headless) and `document.id` |
| `inspect_preview` | State plus composite or layer PNG, base64 (`max_side`, default 512) |

### Colors

| MCP tool | Role |
|---|---|
| `color_get` / `color_set` | Primary / secondary `#RRGGBB[AA]`, swap |

### Canvas tools (25 `ToolType`)

| MCP tool | Role |
|---|---|
| `tool_list` | Ids (`paintBrushTool`, `rectangleSelectTool`, PhotoCraft extras, …) |
| `tool_select` | Activate a tool |
| `tool_get_settings` / `tool_set_settings` | JSON settings |
| `tool_stroke` | Sequence `down` / `move` / `up` / `pen` / `key` / `wait` / `commit` |

Included for P1 “AI / retouch” via tools:

- `objectSelectionTool` (GrabCut; MobileSAM with the `sam` feature)
- `removeTool`, `patchTool`, `healingBrushTool`, `spotHealingBrushTool`
- `magneticLassoTool`

Brush stroke example:

```json
{
  "tool_id": "paintBrushTool",
  "events": [
    { "kind": "down", "x": 10, "y": 10, "button": "left" },
    { "kind": "move", "x": 80, "y": 40 },
    { "kind": "up", "x": 80, "y": 40, "button": "left" }
  ]
}
```

### Structured text

| MCP tool | Role |
|---|---|
| `text_create` | New editable text layer at `(x,y)` |
| `text_update` | Change text / position / color |
| `layer_op` with `rasterize_text` | Rasterize |

“Rasterize text layer?” prompts are **auto-confirmed**.

---

## Unsupported (outside P0/P1 or too invasive)

### Interactive effects (P3)

Gestures captured mainly in `paintrs` dialogs:

- **Liquify** (preview + brushes in `dialogs/liquify.rs`)
- **Puppet Warp**
- **Vanishing Point** (dedicated UI)
- **Perspective Warp** canvas mode (partly in core, not exposed here)
- Rich Chart / Meme Maker editors (custom windows)

You can sometimes replay an effect if you already know the final JSON token (`effect_apply`), but you **cannot** drive the interactive mouse-in-dialog session.

### Plugins

| Kind | MCP status |
|---|---|
| IndirectUI / WASM effects already loaded in-process | No MCP install/remove; runtime catalog depends on the host |
| Install / remove plugins, ArtCraft Store | No |
| Custom WinForms windows (Curves+ plugin, Grid Warp, canvas plugin) | No |
| FileType plugins with import UI | No (built-in codecs only) |

### UI chrome / platform

- Zoom / grid / rulers / History–Layers–Colors egui panels
- App settings (keyboard, themes, icon packs, UI fonts)
- Print, DnD, OS tablet pressure (pressure **can** be simulated via `pen` events in `tool_stroke`)
- Web / wasm MCP build / GUI attach

### Still `NotWired` / UI-only action registry entries

Examples: Open Recent, Acquire, Color Profile, some Help links, open containing folder.

### Fade

The Fade dialog (blend the last effect) has no dedicated MCP tool; `menu.edit.fade` returns a `UiRequest` that is not short-circuited.

---

## Architecture

```
LLM client  --stdio MCP-->  paintrs-mcp
                              |
                    +---------+---------+
                    |                   |
              GUI socket?            else
                    |                   |
                    v                   v
           paint.rs mcp-control   headless thread
           (UI-thread drain)      AppWorkspace
                    |
                    v
              PaintApp.app  --AppEvent-->  canvas
```

Shared ops: [`pdn_core::control`](crates/pdn-core/src/control) (`dispatch`). Helpers: [`pdn_core::automation`](crates/pdn-core/src/automation.rs). GUI host: [`paintrs::platform::mcp_control`](crates/paintrs/src/platform/mcp_control).

## LLM limits

- Without `inspect_preview`, spatial tools stay “blind”.
- Effects with `File` / `PluginCanvas` controls or .NET host buttons are not fully operable.
- Without `--features sam`, Object Selection stays on the non-SAM segmenter (GrabCut per settings).
- One MCP client at a time on the GUI control socket; not multi-user.
- GUI attach is native-only (no wasm).

## Development

```sh
cargo test -p pdn-core control
cargo test -p paintrs-mcp
cargo test -p paintrs mcp_control
cargo run -p paintrs-mcp
```

### Deploy the local plugin binary

On macOS, `scripts/install-local-mcp.sh` builds both binaries and refreshes the installed local plugin and matching cache. Use `--built` to reuse release builds. Restart the GUI from `target/release/paintrs` too, as the attached GUI executes the control operations.

For manual installation, after `cargo build --locked --release -p paintrs -p paintrs-mcp`, replace the binary the local Codex/ChatGPT plugin launches (do **not** edit Codex approval settings or history sync to pick up this change):

```sh
cp -f target/release/paintrs-mcp ~/.agents/plugins/paintrs-mcp/bin/paintrs-mcp
# If a versioned Codex plugin cache is in use, refresh it the same way, e.g.:
# cp -f target/release/paintrs-mcp ~/.codex/plugins/cache/rtaillandier-local/paintrs-mcp/<version>/bin/paintrs-mcp
```

Then restart the MCP client (ChatGPT Work / Codex) so it reloads `tools/list`.

