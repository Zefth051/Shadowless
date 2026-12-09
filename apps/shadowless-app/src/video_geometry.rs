//! Maps the video rectangle reported by the Slint page (window logical px) to libmpv `video-margin-ratio-*` values.
//! Pure so the contract is testable: the page owns the layout, Rust only converts.

/// x, y, width, height in logical pixels, window coordinates.
pub type Rect = (f32, f32, f32, f32);

/// [left, right, top, bottom] as ratios of the logical window size; `None` for a degenerate window or rectangle
/// (callers then keep their previous margins instead of collapsing the picture to nothing).
pub fn margins(rect: Rect, window: (f32, f32)) -> Option<[f64; 4]> {
    let (x, y, w, h) = rect;
    let (win_w, win_h) = window;
    if !(win_w > 0.0 && win_h > 0.0) || !(w.is_finite() && h.is_finite() && x.is_finite() && y.is_finite()) || w < 1.0 || h < 1.0 {
        return None;
    }
    // Clamp the rectangle into the window first, so the four ratios always describe a visible, non-negative area.
    let left = f64::from(x.clamp(0.0, win_w));
    let top = f64::from(y.clamp(0.0, win_h));
    let right = f64::from((x + w).clamp(0.0, win_w));
    let bottom = f64::from((y + h).clamp(0.0, win_h));
    if right - left < 1.0 || bottom - top < 1.0 {
        return None;
    }
    let (win_w, win_h) = (f64::from(win_w), f64::from(win_h));
    Some([left / win_w, (win_w - right) / win_w, top / win_h, (win_h - bottom) / win_h])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: [f64; 4], b: [f64; 4]) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-9)
    }

    #[test]
    fn the_whole_window_has_no_margins() {
        assert!(close(margins((0.0, 0.0, 1100.0, 700.0), (1100.0, 700.0)).unwrap(), [0.0; 4]));
    }

    #[test]
    fn a_centred_hole_leaves_symmetric_margins() {
        let m = margins((100.0, 80.0, 900.0, 400.0), (1100.0, 700.0)).unwrap();
        assert!(close(m, [100.0 / 1100.0, 100.0 / 1100.0, 80.0 / 700.0, 220.0 / 700.0]));
    }

    #[test]
    fn the_four_margins_and_the_rectangle_always_add_up_to_the_window() {
        for (rect, win) in [((20.0, 100.0, 1060.0, 200.0), (1100.0, 700.0)), ((300.0, 120.0, 1300.0, 700.0), (1920.0, 1080.0)), ((0.0, 80.0, 2560.0, 900.0), (2560.0, 1080.0))] {
            let m = margins(rect, win).unwrap();
            let w = (1.0 - m[0] - m[1]) * f64::from(win.0);
            let h = (1.0 - m[2] - m[3]) * f64::from(win.1);
            assert!((w - f64::from(rect.2)).abs() < 1e-3 && (h - f64::from(rect.3)).abs() < 1e-3, "{rect:?} in {win:?}");
        }
    }

    #[test]
    fn a_rectangle_sticking_out_of_the_window_is_clamped_not_negative() {
        let m = margins((-50.0, -20.0, 2000.0, 900.0), (1100.0, 700.0)).unwrap();
        assert!(close(m, [0.0, 0.0, 0.0, 0.0]));
    }

    #[test]
    fn degenerate_input_keeps_the_previous_margins() {
        assert_eq!(margins((0.0, 0.0, 0.0, 100.0), (1100.0, 700.0)), None);
        assert_eq!(margins((0.0, 0.0, 100.0, 100.0), (0.0, 700.0)), None);
        assert_eq!(margins((f32::NAN, 0.0, 100.0, 100.0), (1100.0, 700.0)), None);
        assert_eq!(margins((2000.0, 0.0, 100.0, 100.0), (1100.0, 700.0)), None); // entirely outside
    }
}
