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

## Usage principles for an LLM

1. Call `inspect_state` to learn the active document, layers, tool, and colors.
2. After a spatial gesture (`tool_stroke`, selection, healing…), call `inspect_preview` for a base64 PNG.
3. For an effect: `effect_schema`, then `effect_apply` with a JSON values object.
4. Tool ids are `ToolType` ids (`paintBrushTool`, `healingBrushTool`, …) — see `tool_list`.
5. `tool_stroke` coordinates are **canvas pixels at 100% zoom** (origin at the document’s top-left).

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

Clipboard: the engine’s **internal** clipboard only. No OS clipboard sync.

### Layers

| MCP tool | Role |
|---|---|
| `layer_list` | Layer metadata |
| `layer_add` | New blank layer |
| `layer_op` | `delete`, `duplicate`, `merge_down`, `rasterize_text` |
| `layer_set_active` | Active layer |
| `layer_reorder` | Swap indices |
| `layer_set_properties` | name, visible, opacity, blend_mode |

### Image (geometry)

| MCP tool | Role |
|---|---|
| `image_resize` | Resize all layers |
| `image_canvas_size` | Canvas size + anchor + fill |
| `image_transform` | Flip / rotate document |
| `image_crop_to_selection` | Crop to selection |
| `image_flatten` | Flatten |

### Parametric effects / adjustments

| MCP tool | Role |
|---|---|
| `effect_list` | Catalog (optional `query` filter) |
| `effect_schema` | Controls + JSON defaults |
| `effect_apply` | Apply with values merged over defaults |
| `effect_repeat` | Repeat the last successful effect |
| `content_aware_fill` | Shortcut to `contentAwareFill` (selection required) |

Covers **built-in** effects / adjustments (Paint.NET, PhotoCraft Extra, BoltBait-inspired, forum) whose `Control` schema can be exposed as JSON (sliders, checkbox, select, curve, color, text, …).

### Inspection (LLM feedback)

| MCP tool | Role |
|---|---|
| `inspect_state` | JSON session state |
| `inspect_preview` | Composite or layer PNG, base64 (`max_side`, default 512) |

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

