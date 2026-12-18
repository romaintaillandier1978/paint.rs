//! Image transfers never switch tabs, grow the canvas or use the system clipboard.
use super::*;
use crate::canvas::ImageData;
use crate::document::layer::{Layer, LayerProperties};
use crate::history::{BitmapMemento, HistoryMemento, MementoKind};
use std::io::Write;

pub(super) fn load(path: &str) -> Result<ImageData, String> {
    let path = Path::new(path);
    if !path.is_absolute() || !path.is_file() {
        return Err(format!(
            "expected an absolute image file path: {}",
            path.display()
        ));
    }
    let (mut src, format) = automation::decode_path(path)?;
    if !matches!(format, "pdn" | "psd") {
        return src
            .layers
            .pop()
            .map(|(_, image)| image)
            .ok_or("empty image".into());
    }
    let doc = src.to_document();
    Ok(doc.composite().get_image_data(0, 0, doc.width, doc.height))
}

type Params = serde_json::Map<String, Value>;

pub(super) fn validate(kind: &str, map: &Params) -> Result<(), String> {
    if kind == "layer_replace" {
        req_usize(map, "index")?;
    }
    match (opt_string(map, "path")?, opt_usize(map, "source_document")?) {
        (Some(path), None)
            if Path::new(&path).is_absolute() && opt_usize(map, "source_layer")?.is_none() =>
        {
            ()
        }
        (None, Some(_)) => {
            opt_usize(map, "source_layer")?;
        }
        _ => {
            return Err(
                "supply either an absolute path or source_document with optional source_layer"
                    .into(),
            );
        }
    }
    parse_anchor(opt_string(map, "anchor")?.as_deref())?;
    match opt_string(map, "fit")?.as_deref() {
        None | Some("contain" | "cover" | "original" | "exact" | "stretch") => (),
        _ => return Err("unknown fit mode".into()),
    }
    opt_string(map, "name")?;
    if opt_u32(map, "opacity")?.is_some_and(|o| o > 255) {
        return Err("opacity must be 0..255".into());
    }
    Ok(())
}

fn source(app: &AppWorkspace, map: &Params) -> Result<ImageData, String> {
    if let Some(path) = opt_string(map, "path")? {
        return load(&path);
    }
    let doc = &app
        .documents
        .get(req_usize(map, "source_document")?)
        .ok_or("missing source document")?
        .document;
    Ok(match opt_usize(map, "source_layer")? {
        Some(i) => doc
            .layers
            .get_at(i)
            .ok_or("missing source layer")?
            .surface
            .get_image_data(0, 0, doc.width, doc.height),
        None => doc.composite().get_image_data(0, 0, doc.width, doc.height),
    })
}

fn dimensions((sw, sh): (u32, u32), (w, h): (u32, u32), fit: &str) -> Result<(u32, u32), String> {
    match fit {
        "exact" if (sw, sh) != (w, h) => Err(format!("expected {w}x{h}, got {sw}x{sh}")),
        "exact" | "original" => Ok((sw, sh)),
        "stretch" => Ok((w, h)),
        "contain" | "cover" => {
            let sx = w as f64 / sw as f64;
            let sy = h as f64 / sh as f64;
            let scale = if fit == "cover" {
                sx.max(sy)
            } else {
                sx.min(sy)
            };
            let side = |n: u32| (n as f64 * scale).round().max(1.) as u32;
            Ok((side(sw), side(sh)))
        }
        _ => Err("invalid fit".into()),
    }
}

pub(super) fn transfer(
    app: &mut AppWorkspace,
    kind: &str,
    map: &Params,
    prepared: Option<ImageData>,
) -> Result<Value, String> {
    validate(kind, map)?;
    let mut image = match prepared {
        Some(img) => img,
        None => source(app, map)?,
    };
    let ws = app.active_ws().ok_or("no document")?;
    let (w, h) = (ws.document.width, ws.document.height);
    let src = (image.width, image.height);
    let fit = opt_string(map, "fit")?.unwrap_or_else(|| "contain".into());
    let (dw, dh) = dimensions(src, (w, h), &fit)?;
    ops::check_sides(dw, dh).map_err(|e| format!("invalid scaled size: {e:?}"))?;
    if (dw, dh) != src {
        // Extreme aspect ratios in cover mode can otherwise allocate a huge intermediate.
        if u64::from(dw) * u64::from(dh) > 100_000_000 {
            return Err("scaled image exceeds 100 megapixels".into());
        }
        let data = crate::resample::resize(
            &image.data,
            src.0,
            src.1,
            dw,
            dh,
            ResizeMode::Lanczos3,
            Gamma::Linear,
        );
        if data.len() != dw as usize * dh as usize * 4 {
            return Err("image resize failed".into());
        }
        image = ImageData {
            width: dw,
            height: dh,
            data,
        };
    }
    let anchor = parse_anchor(opt_string(map, "anchor")?.as_deref())?;
    let (x, y) = ops::get_canvas_resize_offset(dw, dh, w, h, anchor);
    let mut surface = ops::try_surface(w, h).map_err(|e| format!("canvas allocation: {e:?}"))?;
    surface.put_image_data(&image, x, y);
    let name = opt_string(map, "name")?
        .or_else(|| {
            map.get("path")?
                .as_str()
                .and_then(|p| Path::new(p).file_stem()?.to_str().map(str::to_owned))
        })
        .unwrap_or_else(|| "Imported".into());
    let opacity = opt_u32(map, "opacity")?.unwrap_or(255) as u8;
    let replace = kind == "layer_replace";
    let index = if replace {
        req_usize(map, "index")?
    } else {
        ws.active_layer + 1
    };
    if replace
        && ws
            .document
            .layers
            .get_at(index)
            .ok_or("missing target layer")?
            .text
            .is_some()
    {
        return Err("rasterize the target text layer explicitly before replacement".into());
    }
    let expected = (ws.document.id, ws.document.layers.size());
    app.commit_tool_first(|app| {
        let ws = app.active_ws_mut().ok_or("no document")?;
        let d = &mut ws.document;
        if (d.id, d.layers.size()) != expected {
            return Err("document changed during import".into());
        }
        let history = if replace {
            let before = BitmapMemento::capture(d, index, None);
            d.layers
                .get_at_mut(index)
                .ok_or("missing target layer")?
                .surface = surface;
            d.invalidate(None);
            HistoryMemento::new("Replace layer pixels", "", MementoKind::Bitmap(before))
        } else {
            let layer = Layer {
                id: Layer::fresh_id(),
                properties: LayerProperties::new(&name, true, false, opacity),
                surface,
                text: None,
            };
            d.insert_layer_at(index, layer);
            HistoryMemento::new("Import image", "", MementoKind::NewLayer { index })
        };
        ws.set_active_layer(index);
        ws.push_memento(history);
        Ok(json!({
            "index": index,
            "source_size": src,
            "scaled_size": [dw,dh],
            "offset": [x,y],
            "document": active_document_snapshot(ws)
        }))
    })
}

pub(super) fn export(app: &AppWorkspace, map: &Params) -> Result<Value, String> {
    let path = req_string(map, "path")?;
    let p = Path::new(&path);
    if !p.is_absolute() || !p.extension().is_some_and(|s| s.eq_ignore_ascii_case("png")) {
        return Err("expected an absolute .png path".into());
    }
    let i = req_usize(map, "index")?;
    let bytes = preview_png(app, Some(i), 0)?;
    let mut file = std::fs::File::create_new(p).map_err(|e| e.to_string())?;
    if let Err(e) = file.write_all(&bytes) {
        let _ = std::fs::remove_file(p);
        return Err(e.to_string());
    }
    Ok(json!({"index":i,"path":path,"bytes":bytes.len()}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{fresh_doc, layer_bytes};

    #[test]
    fn sizing_and_clipping() {
        for (fit, size) in [
            ("contain", (8, 4)),
            ("stretch", (8, 8)),
            ("original", (4, 2)),
            ("cover", (16, 8)),
        ] {
            assert_eq!(dimensions((4, 2), (8, 8), fit).unwrap(), size);
        }
        assert!(dimensions((4, 2), (8, 8), "exact").is_err());
        let mut app = fresh_doc(2, 1, None);
        app.documents[0]
            .document
            .layers
            .get_at_mut(0)
            .unwrap()
            .surface
            .data_mut()
            .copy_from_slice(&[50, 10, 100, 128, 200, 30, 40, 255]);
        app.documents[0].is_initial_workspace = false;
        document_new(&mut app, 1, 1, 96.).unwrap();
        let out = dispatch(
            &mut app,
            "layer_import",
            json!({"source_document":0,"source_layer":0,"fit":"original","anchor":"right"}),
        )
        .unwrap();
        assert_eq!(out["offset"], json!([-1, 0]));
        assert_eq!(layer_bytes(&app, None), [200, 30, 40, 255]);
    }

    #[test]
    fn cross_document_import_and_replace_are_undoable() {
        let mut app = fresh_doc(8, 6, Some(12));
        let src = layer_bytes(&app, None);
        app.documents[0].is_initial_workspace = false;
        document_new(&mut app, 8, 6, 96.).unwrap();
        let bg = layer_bytes(&app, None);
        let id = app.active_ws().unwrap().document.id;
        let args = json!({"source_document":0,"source_layer":0,"fit":"exact","name":"Cat"});
        dispatch(&mut app, "layer_import", args).unwrap();
        assert_eq!(app.active_ws().unwrap().document.id, id);
        assert_eq!(app.documents.len(), 2);
        assert_eq!(layer_bytes(&app, Some(1)), src);
        assert_eq!(layer_bytes(&app, Some(0)), bg);
        assert!(app.undo());
        assert_eq!(app.active_ws().unwrap().document.layers.size(), 1);
        assert!(app.redo());
        assert_eq!(layer_bytes(&app, Some(1)), src);
        dispatch(
            &mut app,
            "layer_replace",
            json!({"index":1,"source_document":1,"source_layer":0}),
        )
        .unwrap();
        assert_eq!(layer_bytes(&app, Some(1)), bg);
        assert_eq!(snapshot_active(&app)["layers"][1]["name"], "Cat");
        assert!(app.undo());
        assert_eq!(layer_bytes(&app, Some(1)), src);
    }

    #[test]
    fn bad_inputs_leave_original_intact() {
        let mut app = fresh_doc(8, 6, Some(23));
        let before = layer_bytes(&app, None);
        let wrong_id = app.active_ws().unwrap().document.id + 1;
        let stale = json!({"expected_document_id":wrong_id,"operations":[{"op":"layer_add"}]});
        assert!(dispatch(&mut app, "paint_batch", stale).is_err());
        let ops = json!({"operations":[{"op":"layer_add"},{"op":"layer_import","path":"/missing-paint-test/file.png"}]});
        assert!(dispatch(&mut app, "paint_batch", ops).is_err());
        assert!(
            dispatch(
                &mut app,
                "layer_import",
                json!({"source_document":0,"fit":"typo"})
            )
            .is_err()
        );
        assert!(
            dispatch(
                &mut app,
                "layer_replace",
                json!({"index":99,"source_document":0})
            )
            .is_err()
        );
        assert!(dispatch(&mut app, "layer_op", json!({"index":0,"op":"delete"})).is_err());
        assert_eq!(app.active_ws().unwrap().document.layers.size(), 1);
        assert_eq!(layer_bytes(&app, None), before);
    }

    #[test]
    fn effect_catalog_matches_lookup() {
        let out = effect_list(Some("bbFillFromFile")).unwrap();
        assert_eq!(out["effects"][0]["id"], "bbFillFromFile");
        let mut app = fresh_doc(8, 6, None);
        assert!(effect_apply(&mut app, "bbFillFromFile", None).is_err());
        assert!(effect_apply(&mut app, "bbFillFromClipboard", None).is_err());
    }
}
