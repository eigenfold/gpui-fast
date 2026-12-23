use gpui::{ScrollDelta, point, px};
use windows::Win32::UI::WindowsAndMessaging::WHEEL_DELTA;

// Sentinel returned by SPI_GETWHEELSCROLLLINES for one screen at a time.
const WHEEL_PAGESCROLL: u32 = u32::MAX;

pub(crate) fn scroll_delta(delta: i16, scroll_amount: u32, horizontal: bool) -> ScrollDelta {
    let detents = f32::from(delta) / WHEEL_DELTA as f32;
    if !horizontal && scroll_amount == WHEEL_PAGESCROLL {
        return ScrollDelta::Pages(point(0., detents));
    }
    let lines = if horizontal {
        point(detents * scroll_amount as f32, 0.)
    } else {
        point(0., detents * scroll_amount as f32)
    };
    // marklore patch: a wheel notch is a multiple of WHEEL_DELTA; a
    // precision touchpad sends arbitrary small deltas, reported in
    // pixels (Chromium's 100/3 px a line) so that apps can follow them
    // as touchpad input, as Chromium's wheel events tell them apart.
    if i32::from(delta) % WHEEL_DELTA as i32 == 0 {
        ScrollDelta::Lines(lines)
    } else {
        ScrollDelta::Pixels(point(px(lines.x * 100.0 / 3.0), px(lines.y * 100.0 / 3.0)))
    }
}

#[cfg(test)]
mod tests {
    use gpui::{ScrollDelta, point, px};

    use super::{WHEEL_PAGESCROLL, scroll_delta};

    #[test]
    fn page_mode_preserves_signed_fractional_detents() {
        for (delta, pages) in [(120, 1.), (-240, -2.), (30, 0.25), (-60, -0.5)] {
            let ScrollDelta::Pages(actual) = scroll_delta(delta, WHEEL_PAGESCROLL, false) else {
                panic!("expected a page delta");
            };
            assert_eq!(actual, point(0., pages));
        }
    }

    #[test]
    fn line_mode_respects_the_configured_scroll_amount() {
        for (delta, amount, horizontal, expected) in [
            (120, 3, false, point(0., 3.)),
            (120, 0, false, point(0., 0.)),
            (-240, 5, true, point(-10., 0.)),
        ] {
            let ScrollDelta::Lines(actual) = scroll_delta(delta, amount, horizontal) else {
                panic!("expected a line delta");
            };
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn sub_notch_deltas_report_pixels_in_line_mode() {
        for (delta, amount, horizontal, expected) in [
            (60, 3, false, point(px(0.), px(50.))),
            (-60, 5, true, point(px(-2.5 * 100.0 / 3.0), px(0.))),
        ] {
            let ScrollDelta::Pixels(actual) = scroll_delta(delta, amount, horizontal) else {
                panic!("expected a pixel delta");
            };
            assert_eq!(actual, expected);
        }
    }
}
