use chartmelogne_core::candle_store::CandleStore;
use chartmelogne_core::synthetic::{generate_synthetic_candles, SyntheticDataOptions};
use chartmelogne_core::tooltip::compute_tooltip_placement;
use chartmelogne_core::types::{ChartMarker, MarkerTooltip, TooltipRow, TooltipTone};

fn make_store(bars: usize) -> CandleStore {
    let data = generate_synthetic_candles(SyntheticDataOptions {
        count: bars,
        start_price: 100.0,
        seed: 42,
        ..Default::default()
    });
    let mut store = CandleStore::new(bars, 330);
    store.set_data(&data, true).unwrap();
    store
}

#[test]
fn test_marker_payload_and_hit_testing_exact_and_miss() {
    let mut store = make_store(100);
    let m = ChartMarker::up(50)
        .with_id("opaque-1")
        .with_tooltip(MarkerTooltip::new(
            "Signal A",
            vec![
                TooltipRow::new("Level", "101.25").with_tone(TooltipTone::Neutral),
                TooltipRow::new("Delta", "+2.50").with_tone(TooltipTone::Positive),
                TooltipRow::new("Risk", "-1.00").with_tone(TooltipTone::Negative),
            ],
        ));
    store.add_marker(m);

    // Viewport showing bars 0..100 in 1000x500 logical px
    let plot_w = 1000.0f32;
    let plot_h = 500.0f32;
    let (y_min, y_max) = store.get_visible_min_max(0.0, 100.0);

    // Probe near bar 50 center x = 50.5 * 10 = 505, below candle low
    let probe_x = 505.0f32;
    // Find exact center via a wide-radius probe first, then test tight radius & miss
    let wide = store
        .hit_test_marker(probe_x, 250.0, 0.0, 100.0, y_min, y_max, plot_w, plot_h, 1.0, 500.0)
        .expect("should find marker with wide radius");
    assert_eq!(wide.marker_index, 0);
    assert_eq!(store.markers[0].id.as_deref(), Some("opaque-1"));
    assert_eq!(store.markers[0].tooltip.as_ref().unwrap().rows.len(), 3);

    // Exact hit within 10px radius
    let exact = store
        .hit_test_marker(
            wide.center_x_logical,
            wide.center_y_logical,
            0.0,
            100.0,
            y_min,
            y_max,
            plot_w,
            plot_h,
            1.0,
            10.0,
        )
        .expect("exact center should hit");
    assert_eq!(exact.marker_index, 0);

    // Miss outside 10px radius
    let miss = store.hit_test_marker(
        wide.center_x_logical + 25.0,
        wide.center_y_logical,
        0.0,
        100.0,
        y_min,
        y_max,
        plot_w,
        plot_h,
        1.0,
        10.0,
    );
    assert!(miss.is_none());
}

#[test]
fn test_marker_hit_testing_overlap_nearest_and_tie_goes_to_most_recent() {
    let mut store = make_store(100);
    // Two stacked Up markers on bar 50 -> different y centers
    store.add_marker(ChartMarker::up(50).with_id("older-stacked"));
    store.add_marker(ChartMarker::up(50).with_id("newer-stacked"));

    let (y_min, y_max) = store.get_visible_min_max(0.0, 100.0);
    let plot_w = 1000.0f32;
    let plot_h = 500.0f32;

    // First marker (stack 0) is closer to candle low (smaller screen y); second (stack 1) is further below (larger screen y)
    let hit0 = store
        .hit_test_marker(505.0, 100.0, 0.0, 100.0, y_min, y_max, plot_w, plot_h, 1.0, 400.0)
        .unwrap();
    // Query directly on stack 0's center -> stack 0 wins (nearest)
    let near0 = store
        .hit_test_marker(
            hit0.center_x_logical,
            hit0.center_y_logical - 2.0,
            0.0,
            100.0,
            y_min,
            y_max,
            plot_w,
            plot_h,
            1.0,
            12.0,
        )
        .unwrap();
    assert_eq!(near0.marker_index, 0);

    // Now test exact overlap tie: two markers at the exact same bar and opposite/same position?
    // Put two markers on bar 20? If both are Up on bar 20, stack_index differs.
    // Querying at the exact midpoint between two equidistant markers tests the tie-breaker!
    let mut store2 = make_store(100);
    store2.add_marker(ChartMarker::up(20).with_id("first"));
    store2.add_marker(ChartMarker::up(20).with_id("second"));
    let (ymin2, ymax2) = store2.get_visible_min_max(0.0, 100.0);
    // Find centers of marker 0 and marker 1
    let c0 = store2
        .hit_test_marker(205.0, 0.0, 0.0, 100.0, ymin2, ymax2, plot_w, plot_h, 1.0, 500.0)
        .unwrap();
    let c1 = store2
        .hit_test_marker(205.0, 499.0, 0.0, 100.0, ymin2, ymax2, plot_w, plot_h, 1.0, 500.0)
        .unwrap();
    assert_ne!(c0.marker_index, c1.marker_index);

    // Exact midpoint between c0 and c1 -> equidistant, tie goes to most recent (index 1)
    let mid_y = (c0.center_y_logical + c1.center_y_logical) * 0.5;
    let tie = store2
        .hit_test_marker(c0.center_x_logical, mid_y, 0.0, 100.0, ymin2, ymax2, plot_w, plot_h, 1.0, 20.0)
        .unwrap();
    assert_eq!(tie.marker_index, 1);
}

#[test]
fn test_marker_hit_testing_edges_and_dpi_scaling() {
    let mut store = make_store(100);
    store.add_marker(ChartMarker::up(0).with_id("left-edge"));
    store.add_marker(ChartMarker::down(99).with_id("right-edge"));
    let (y_min, y_max) = store.get_visible_min_max(0.0, 100.0);
    let plot_w = 1000.0f32;
    let plot_h = 500.0f32;

    let left = store
        .hit_test_marker(5.0, 250.0, 0.0, 100.0, y_min, y_max, plot_w, plot_h, 2.0, 500.0)
        .expect("left edge marker should be hit at dpr=2.0");
    assert_eq!(left.marker_index, 0);

    let right = store
        .hit_test_marker(995.0, 250.0, 0.0, 100.0, y_min, y_max, plot_w, plot_h, 2.0, 500.0)
        .expect("right edge marker should be hit at dpr=2.0");
    assert_eq!(right.marker_index, 1);

    // At dpr=2.0, logical coordinates remain consistent and hit radius scales with DPI
    let hit_dpr2 = store.hit_test_marker(
        left.center_x_logical + 8.0,
        left.center_y_logical,
        0.0,
        100.0,
        y_min,
        y_max,
        plot_w,
        plot_h,
        2.0,
        10.0,
    );
    assert!(hit_dpr2.is_some());
}

#[test]
fn test_tooltip_placement_all_edges_and_corners() {
    let rect_w = 800.0;
    let rect_h = 600.0;
    let tw = 160.0;
    let th = 90.0;
    let offset = 10.0;
    let margin = 6.0;

    // 1. Center: placed to the right and above anchor
    let center = compute_tooltip_placement(400.0, 300.0, tw, th, rect_w, rect_h, offset, margin);
    assert_eq!(center.x, 410.0);
    assert_eq!(center.y, 200.0);

    // 2. Right edge: flips left
    let right = compute_tooltip_placement(790.0, 300.0, tw, th, rect_w, rect_h, offset, margin);
    assert!(right.x + tw <= rect_w - margin);
    assert!(right.x < 790.0);

    // 3. Left edge: stays clamped >= margin
    let left = compute_tooltip_placement(2.0, 300.0, tw, th, rect_w, rect_h, offset, margin);
    assert!(left.x >= margin);

    // 4. Top edge: flips below
    let top = compute_tooltip_placement(400.0, 10.0, tw, th, rect_w, rect_h, offset, margin);
    assert!(top.y >= 10.0 + offset);
    assert!(top.y + th <= rect_h - margin);

    // 5. Bottom edge: stays clamped <= rect_h - th - margin
    let bottom = compute_tooltip_placement(400.0, 595.0, tw, th, rect_w, rect_h, offset, margin);
    assert!(bottom.y + th <= rect_h - margin);

    // 6. All four corners stay inside [margin, rect - size - margin]
    for &(ax, ay) in &[(0.0, 0.0), (rect_w, 0.0), (0.0, rect_h), (rect_w, rect_h)] {
        let p = compute_tooltip_placement(ax, ay, tw, th, rect_w, rect_h, offset, margin);
        assert!(p.x >= margin && p.x + tw <= rect_w - margin, "corner ({ax},{ay}) x={}", p.x);
        assert!(p.y >= margin && p.y + th <= rect_h - margin, "corner ({ax},{ay}) y={}", p.y);
    }
}
