use super::*;

fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

#[test]
fn default_corner_survives_expansion_and_return_to_mini() {
    let work = rect(-1920, -120, 0, 920);
    let mini = rect(-404, 652, -12, 908);
    assert!(at_default_position(work, mini, 12));
    let expanded_origin = position(work, [800, 560], mini, true, 12);
    assert_eq!(expanded_origin, (-812, 348));
    let expanded = rect(-812, 348, -12, 908);
    assert!(at_default_position(work, expanded, 12));
    assert_eq!(position(work, [392, 256], expanded, true, 12), (-404, 652));
}

#[test]
fn moved_windows_keep_their_origin_and_only_shift_to_fit() {
    let work = rect(0, 0, 1920, 1040);
    let moved = rect(100, 80, 492, 336);
    assert!(!at_default_position(work, moved, 12));
    assert_eq!(position(work, [800, 560], moved, false, 12), (100, 80));
    assert_eq!(
        position(work, [800, 560], rect(1700, 900, 2092, 1156), false, 12),
        (1120, 480)
    );
}

#[test]
fn scaled_gap_and_small_work_areas_stay_on_screen() {
    let work = rect(0, 0, 3840, 2080);
    let origin = position(work, [784, 512], RECT::default(), true, 24);
    assert_eq!(origin, (3032, 1544));
    assert!(at_default_position(work, rect(3032, 1544, 3816, 2056), 24));
    assert_eq!(
        position(rect(0, 48, 320, 240), [392, 256], RECT::default(), true, 12),
        (0, 48)
    );
    assert!(at_default_position(
        rect(0, 48, 320, 240),
        rect(0, 48, 392, 304),
        12
    ));
}

#[test]
fn outer_size_uses_live_border_delta_and_dpi_scale() {
    use gpui::{px, size};

    assert_eq!(dpi_scale(0), 1.0);
    assert_eq!(dpi_scale(96), 1.0);
    assert_eq!(dpi_scale(144), 1.5);
    assert_eq!(dpi_scale(192), 2.0);

    let logical = size(px(392.), px(256.));
    // Borderless mini mode has zero non-client delta.
    assert_eq!(
        outer_size(logical, 1.0, rect(100, 100, 492, 356), rect(0, 0, 392, 256)),
        [392, 256]
    );
    // Thick-frame expanded mode adds the live non-client border delta.
    assert_eq!(
        outer_size(
            size(px(800.), px(560.)),
            1.0,
            rect(92, 100, 908, 668),
            rect(0, 0, 800, 560)
        ),
        [816, 568]
    );
    // 150% DPI scaling rounds cleanly.
    assert_eq!(
        outer_size(logical, 1.5, rect(0, 0, 588, 384), rect(0, 0, 588, 384)),
        [588, 384]
    );
}
