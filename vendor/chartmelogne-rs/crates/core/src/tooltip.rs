/// Edge-aware tooltip placement result in chart-rect coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TooltipPlacement {
    pub x: f32,
    pub y: f32,
}

/// Compute edge-aware tooltip placement inside `[0..rect_w, 0..rect_h]`.
///
/// Default placement is to the right (`anchor_x + offset`) and above (`anchor_y - tooltip_h - offset`)
/// the anchor point.
/// - If extending past the right edge (`x + tooltip_w + margin > rect_w`), flips to the left of the anchor.
/// - If extending past the top edge (`y < margin`), flips below the anchor.
/// - Finally clamps `(x, y)` to `[margin, max(margin, rect_size - tooltip_size - margin)]` so the tooltip
///   always remains inside the chart rect at all four edges and corners, regardless of DPI scale.
pub fn compute_tooltip_placement(
    anchor_x: f32,
    anchor_y: f32,
    tooltip_w: f32,
    tooltip_h: f32,
    rect_w: f32,
    rect_h: f32,
    offset: f32,
    margin: f32,
) -> TooltipPlacement {
    let mut x = anchor_x + offset;
    if x + tooltip_w + margin > rect_w {
        x = anchor_x - tooltip_w - offset;
    }

    let mut y = anchor_y - tooltip_h - offset;
    if y < margin {
        y = anchor_y + offset;
    }

    let max_x = (rect_w - tooltip_w - margin).max(margin);
    let max_y = (rect_h - tooltip_h - margin).max(margin);

    TooltipPlacement {
        x: x.clamp(margin, max_x),
        y: y.clamp(margin, max_y),
    }
}
