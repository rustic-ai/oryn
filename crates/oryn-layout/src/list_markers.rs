//! Native marker numbering and physical placement. Marker IDs are generated
//! paint identities, never selectable DOM text nodes.
use super::*;
pub(super) fn ordinals(
    nodes: &BTreeMap<u64, LayoutNode>,
    styles: &ComputedStyles,
) -> BTreeMap<u64, i64> {
    let mut result = BTreeMap::new();
    let eligible = |id: &u64| {
        styles.get(id).is_some_and(|style| {
            style_value(style, "display", "inline")
                .split_ascii_whitespace()
                .any(|part| part == "list-item")
        })
    };
    // HTML list ownership crosses ordinary wrapper boxes, but stops at nested
    // lists. Source child order, not allocation order, determines ordinals.
    for parent in nodes
        .values()
        .filter(|node| matches!(node.tag.as_str(), "ol" | "ul" | "menu"))
    {
        let mut pending = parent.children.iter().rev().copied().collect::<Vec<_>>();
        let mut seen = BTreeSet::new();
        let mut items = Vec::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let Some(node) = nodes.get(&id) else { continue };
            if matches!(node.tag.as_str(), "ol" | "ul" | "menu") {
                continue;
            }
            if eligible(&id) {
                items.push(id);
            }
            pending.extend(node.children.iter().rev().copied());
        }
        let reversed = parent.tag == "ol" && parent.attributes.contains_key("reversed");
        let step = if reversed { -1i64 } else { 1 };
        let mut next = parent
            .attributes
            .get("start")
            .filter(|_| parent.tag == "ol")
            .and_then(|value| value.trim().parse::<i64>().ok())
            .unwrap_or(if reversed { items.len() as i64 } else { 1 });
        for id in items {
            if let Some(value) = nodes[&id]
                .attributes
                .get("value")
                .filter(|_| nodes[&id].tag == "li")
                .and_then(|value| value.trim().parse::<i64>().ok())
            {
                next = value;
            }
            result.insert(id, next);
            next = next.saturating_add(step);
        }
    }
    // CSS-created lists outside HTML list containers start sibling numbering.
    for parent in nodes.values() {
        let mut next = 1i64;
        for id in parent.children.iter().filter(|id| eligible(id)) {
            result.entry(*id).or_insert(next);
            next = next.saturating_add(1);
        }
    }
    result
}
pub(super) fn place_outside(
    nodes: &BTreeMap<u64, &LayoutNode>,
    styles: &ComputedStyles,
    geometry: &mut BTreeMap<u64, NodeGeometry>,
    text: &mut BTreeMap<u64, Vec<PaintTextFragment>>,
    engine: &mut TextEngine,
) {
    for marker in nodes.values().filter(|node| {
        styles
            .get(&node.id)
            .is_some_and(|style| style_value(style, "oryn-marker-position", "") == "outside")
    }) {
        let Some(owner) = marker.parent else { continue };
        let Some(parent) = geometry
            .get(&owner)
            .and_then(|geometry| geometry.box_model.clone())
        else {
            continue;
        };
        let Some(model) = geometry
            .get(&marker.id)
            .and_then(|geometry| geometry.box_model.clone())
        else {
            continue;
        };
        let Some(style) = styles.get(&owner) else {
            continue;
        };
        let axes = writing_mode::Axes::new(
            style_value(style, "writing-mode", "horizontal-tb"),
            style_value(style, "direction", "ltr") == "rtl",
        );
        let vertical = axes.vertical;
        let rtl = if vertical {
            axes.y_reverse
        } else {
            axes.x_reverse
        };
        let gap = 0.; // The marker suffix already supplies the typographic gap.
        // An outside marker sits outside the list item's principal box: its
        // inline position is taken from the item's border edge, so the item's
        // own inline-start padding and border separate marker and content.
        let (mut x, mut y) = if vertical {
            (
                parent.content_box.x,
                if rtl {
                    parent.border_box.bottom() + gap
                } else {
                    parent.border_box.y - model.border_box.height - gap
                },
            )
        } else {
            (
                if rtl {
                    parent.border_box.right() + gap
                } else {
                    parent.border_box.x - model.border_box.width - gap
                },
                parent.content_box.y,
            )
        };
        {
            let mut pending = vec![owner];
            let mut seen = BTreeSet::new();
            let mut first = None;
            while let Some(id) = pending.pop() {
                if id == marker.id || !seen.insert(id) {
                    continue;
                }
                if let Some(node) = nodes.get(&id) {
                    if id != owner
                        && styles.get(&id).is_some_and(|style| {
                            matches!(
                                style_value(style, "position", "static"),
                                "absolute" | "fixed"
                            )
                        })
                    {
                        continue;
                    }
                    if let (Some(offset), Some(model)) = (
                        engine.first_line_baselines.get(&id),
                        geometry.get(&id).and_then(|value| value.box_model.as_ref()),
                    ) && styles.get(&id).is_some_and(|style| {
                        (style_value(style, "writing-mode", "horizontal-tb") != "horizontal-tb")
                            == vertical
                    }) {
                        first = Some(if vertical {
                            model.content_box.x + offset
                        } else {
                            model.content_box.y + offset
                        });
                        break;
                    }
                    pending.extend(node.children.iter().rev().copied());
                }
            }
            if let Some(first) = first {
                if vertical {
                    x = if let Some(marker_offset) = engine.first_line_baselines.get(&marker.id) {
                        first - marker_offset - (model.content_box.x - model.border_box.x)
                    } else {
                        first - model.border_box.width / 2.
                    };
                } else {
                    y = if let Some(marker_offset) = engine.first_line_baselines.get(&marker.id) {
                        first - marker_offset - (model.content_box.y - model.border_box.y)
                    } else {
                        first - model.border_box.height
                    };
                }
            }
        }
        positioning::translate_subtree(
            marker.id,
            x - model.border_box.x,
            y - model.border_box.y,
            nodes,
            geometry,
            text,
            engine,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn list_input(nodes: serde_json::Value, css: &str) -> LayoutInput {
        serde_json::from_value(serde_json::json!({"nodes":nodes,"stylesheets":[css],"viewport":{"width":500,"height":300,"device_pixel_ratio":1},"scroll":ScrollState::default()}))
        .unwrap()
    }
    fn marker_text(output: &LayoutOutput, owner: u64) -> String {
        output
            .generated_nodes
            .iter()
            .find(|node| node.parent_id == Some(owner) && node.tag == "::marker")
            .map(|marker| marker.text.iter().map(|text| text.text.as_str()).collect())
            .unwrap_or_default()
    }
    #[test]
    fn outside_marker_is_placed_from_the_item_border_edge() {
        // Pinned Core grouping-li-reftest-002-ref.html: padding on the list
        // item separates the outside marker from the item's content.
        for (direction, css) in [
            ("ltr", "padding-left:30px;border-left:4px solid"),
            ("rtl", "padding-right:30px;border-right:4px solid"),
        ] {
            let input = list_input(
                serde_json::json!([
                    {"id":1,"parent":null,"children":[2],"tag":"div"},
                    {"id":2,"parent":1,"tag":"li","text":"Body"}
                ]),
                &format!(
                    "div{{margin:0 100px;direction:{direction}}}li{{display:list-item;list-style-position:outside;{css}}}"
                ),
            );
            let output = compute(&input, &LayoutLimits::default()).unwrap();
            let marker = output
                .generated_nodes
                .iter()
                .find(|node| node.parent_id == Some(2) && node.tag == "::marker")
                .unwrap();
            let rect = marker.geometry.box_model.as_ref().unwrap().border_box;
            let owner = output.geometry[&2].box_model.as_ref().unwrap();
            assert!((owner.content_box.width - (owner.border_box.width - 34.)).abs() < 0.01);
            if direction == "rtl" {
                assert!((rect.x - owner.border_box.right()).abs() < 0.01);
            } else {
                assert!((rect.right() - owner.border_box.x).abs() < 0.01);
            }
        }
    }
    #[test]
    fn ol_type_attribute_selects_the_marker_style_case_sensitively() {
        // Pinned Core grouping-ol-type-reftest-002.html.
        for (kind, expected) in [
            ("a", ["aa. ", "ab. "]),
            ("A", ["AA. ", "AB. "]),
            ("1", ["27. ", "28. "]),
            ("b", ["27. ", "28. "]),
        ] {
            let input = list_input(
                serde_json::json!([
                    {"id":1,"parent":null,"children":[2,3],"tag":"ol","attributes":{"type":kind,"start":"27"}},
                    {"id":2,"parent":1,"tag":"li"},
                    {"id":3,"parent":1,"tag":"li"}
                ]),
                "",
            );
            let output = compute(&input, &LayoutLimits::default()).unwrap();
            assert_eq!(marker_text(&output, 2), expected[0], "type={kind}");
            assert_eq!(marker_text(&output, 3), expected[1], "type={kind}");
        }
    }
    #[test]
    fn reversed_list_counts_only_its_own_items() {
        // Pinned Core grouping-ol-rev-reftest-001.html: a list item that
        // follows the reversed list as a sibling is not one of its items.
        let input = list_input(
            serde_json::json!([
                {"id":1,"parent":null,"children":[2,3,7],"tag":"div"},
                {"id":2,"parent":1,"tag":"p","text":"before"},
                {"id":3,"parent":1,"children":[4,5,6],"tag":"ol","attributes":{"reversed":"reversed"}},
                {"id":4,"parent":3,"tag":"li"},
                {"id":5,"parent":3,"tag":"li"},
                {"id":6,"parent":3,"tag":"li"},
                {"id":7,"parent":1,"tag":"p","text":"after"}
            ]),
            "p{display:list-item}",
        );
        let output = compute(&input, &LayoutLimits::default()).unwrap();
        for (owner, expected) in [(4, "3. "), (5, "2. "), (6, "1. ")] {
            assert_eq!(marker_text(&output, owner), expected);
        }
    }
    #[test]
    fn li_without_list_ancestor_is_numbered_within_its_parent() {
        // Pinned Core grouping-li-reftest-list-owner-parent.html.
        let input = list_input(
            serde_json::json!([
                {"id":1,"parent":null,"children":[2,3,4,7,9],"tag":"div"},
                {"id":2,"parent":1,"tag":"li","text":"A"},
                {"id":3,"parent":1,"tag":"li","text":"B"},
                {"id":4,"parent":1,"children":[5,6],"tag":"div"},
                {"id":5,"parent":4,"tag":"li","text":"C"},
                {"id":6,"parent":4,"children":[10],"tag":"span"},
                {"id":10,"parent":6,"tag":"li","text":"D"},
                {"id":7,"parent":1,"children":[8],"tag":"blockquote"},
                {"id":8,"parent":7,"tag":"li","text":"E"},
                {"id":9,"parent":1,"tag":"li","text":"F"}
            ]),
            "li{list-style-type:decimal;list-style-position:inside}",
        );
        let output = compute(&input, &LayoutLimits::default()).unwrap();
        for (owner, expected) in [
            (2, "1. "),
            (3, "2. "),
            (5, "1. "),
            (10, "1. "),
            (8, "1. "),
            (9, "3. "),
        ] {
            assert_eq!(marker_text(&output, owner), expected, "li {owner}");
        }
    }
}
