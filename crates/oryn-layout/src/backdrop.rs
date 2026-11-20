//! Independently formatted viewport-containing backdrop boxes. Source owner
//! ancestry never contributes transforms or clips to a top-layer backdrop.
use super::*;
use oryn_common::v4::{PaintNodeSnapshot, TopLayerKind};
pub(super) fn append(
    input: &LayoutInput,
    limits: &LayoutLimits,
    output: &mut LayoutOutput,
) -> Result<(), LayoutError> {
    append_reserved(input, limits, output, &BTreeSet::new())
}
pub(super) fn append_reserved(
    input: &LayoutInput,
    limits: &LayoutLimits,
    output: &mut LayoutOutput,
    reserved: &BTreeSet<u64>,
) -> Result<(), LayoutError> {
    let mut used = input
        .nodes
        .iter()
        .map(|node| node.id)
        .chain(output.geometry.keys().copied())
        .collect::<BTreeSet<_>>();
    used.extend(reserved.iter().copied());
    for entry in &input.top_layer {
        if matches!(
            entry.kind,
            TopLayerKind::SelectPicker
                | TopLayerKind::TemporalPicker
                | TopLayerKind::PermissionPrompt
        ) {
            continue;
        }
        let Some(mut style) = output
            .pseudo_styles
            .get(&entry.node_id)
            .and_then(|styles| styles.get("backdrop"))
            .cloned()
        else {
            continue;
        };
        // A ::backdrop is a top-layer box: 'position' other than absolute or
        // fixed computes to absolute (CSS Positioned Layout 4, top layer).
        // Only the box used for layout, hit testing and paint is adjusted
        // here; the exported pseudo style is left as cascaded.
        if !matches!(
            style_value(&style, "position", "static"),
            "absolute" | "fixed"
        ) {
            Arc::make_mut(&mut style).insert("position".into(), "absolute".into());
        }
        if style_value(&style, "display", "block") == "none" {
            continue;
        }
        // visibility:hidden keeps the originating element's box (only
        // display:none has no box model), so its ::backdrop still exists and
        // may itself be visible. This box is what pointer hit testing and
        // the renderer's backdrop pass consume.
        if !output.geometry.get(&entry.node_id).is_some_and(|geometry| {
            geometry.availability == GeometryAvailability::Available
                || (geometry.availability == GeometryAvailability::Hidden
                    && geometry.box_model.is_some()
                    && style_value(&style, "visibility", "visible") == "visible")
        }) {
            continue;
        }
        if used.len() >= limits.max_nodes || output.backdrops.len() >= 1024 {
            return Err(LayoutError::StyleTraversal(
                "native backdrop count exceeds layout bound".into(),
            ));
        }
        let mut id = u64::MAX;
        while used.contains(&id) {
            id = id
                .checked_sub(1)
                .ok_or_else(|| LayoutError::StyleTraversal("backdrop identity exhausted".into()))?;
        }
        used.insert(id);
        let Some(owner) = input.nodes.iter().find(|node| node.id == entry.node_id) else {
            continue;
        };
        let mut node = owner.clone();
        node.id = id;
        node.parent = None;
        node.children.clear();
        node.content = Some(Vec::new());
        node.text.clear();
        node.tag = "oryn-native-backdrop".into();
        node.attributes.clear();
        node.namespaced_attributes.clear();
        node.checked = None;
        node.validity = None;
        node.disabled = None;
        let mut local = input.clone();
        local.nodes = vec![node];
        local.top_layer.clear();
        local.rendered_tree = None;
        local.scroll = ScrollState::default();
        local.element_scrolls.clear();
        let layout = compute_with_styles(&local, limits, [(id, style.clone())].into())?;
        let Some(geometry) = layout.geometry.get(&id).cloned() else {
            continue;
        };
        output.backdrops.insert(
            entry.node_id,
            PaintNodeSnapshot {
                builtin_image: None,
                backdrop: None,
                control: None,
                backdrop_style: None,
                top_layer: None,
                node_id: id,
                parent_id: Some(entry.node_id),
                tag: "oryn-native-backdrop".into(),
                geometry,
                projection: layout.paint_projections.get(&id).cloned(),
                style: oryn_common::v4::SharedMap::from(style.clone()),
                text: Vec::new(),
                image_resource: None,
            },
        );
        output.diagnostics.extend(layout.diagnostics);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn modal_input(css: &str) -> LayoutInput {
        let mut input: LayoutInput = serde_json::from_value(serde_json::json!({"nodes":[
            {"id":1,"parent":null,"children":[2],"tag":"body","attributes":{"style":"margin:0"}},
            {"id":2,"parent":1,"tag":"dialog","attributes":{"open":""}}
        ],"stylesheets":[css],"viewport":{"width":500,"height":300,"device_pixel_ratio":1},"scroll":ScrollState::default()}))
        .unwrap();
        input.top_layer.push(oryn_common::v4::TopLayerEntry {
            node_id: 2,
            kind: TopLayerKind::ModalDialog,
            anchor_source: None,
            picker: None,
        });
        input
    }
    #[test]
    fn visible_backdrop_of_hidden_owner_keeps_its_box_and_static_position_is_absolute() {
        // Pinned Core backdrop-in-flow.html: the owner is visibility:hidden,
        // its ::backdrop is visible and 'position: static' computes to absolute.
        let input = modal_input(
            "dialog{visibility:hidden}dialog::backdrop{visibility:visible;position:static;top:100px;left:100px;right:auto;bottom:auto;width:50px;height:100px;background:green}",
        );
        let output = compute(&input, &LayoutLimits::default()).unwrap();
        assert_eq!(
            output.geometry[&2].availability,
            GeometryAvailability::Hidden
        );
        let backdrop = &output.backdrops[&2];
        assert_eq!(backdrop.geometry.availability, GeometryAvailability::Available);
        assert_eq!(backdrop.style["position"], "absolute");
        let rect = backdrop.geometry.box_model.as_ref().unwrap().border_box;
        assert!((rect.x - 100.).abs() < 0.01 && (rect.y - 100.).abs() < 0.01);
        assert!((rect.width - 50.).abs() < 0.01 && (rect.height - 100.).abs() < 0.01);
    }
    #[test]
    fn display_none_owner_has_no_backdrop_box() {
        let none = modal_input("dialog{display:none}dialog::backdrop{background:green}");
        let output = compute(&none, &LayoutLimits::default()).unwrap();
        assert!(!output.backdrops.contains_key(&2));
    }
}
