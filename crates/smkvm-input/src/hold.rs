//! Telling a game that has taken hold of the pointer from everything else
//! that hides it.
//!
//! A backend reports what it can see -- that the pointer is hidden, where it
//! is, the rectangle of the window in front and of the monitor that window is
//! on -- and the decision is made here, where it can be tested without a
//! desktop.

use smkvm_layout::{Point, Rect};

/// Whether a hidden pointer is one the application in front has taken hold
/// of.
///
/// A game that steers by the mouse's motion fills its screen, hides the
/// pointer and puts it back in the middle of its window every frame, so the
/// window in front covers its monitor and the pointer is inside that window.
/// Both have to hold. A pointer hidden anywhere else was hidden by somebody
/// else: a program that draws its own pointer over one screen hides the
/// system's while it is there, which says nothing about a window that fills
/// some other screen -- one maximized where there is no taskbar, a video in
/// full screen.
///
/// `window` is the window's rectangle as drawn, `monitor` the whole of the
/// monitor it is on, and `pointer` where the pointer is; all in the same
/// desktop coordinates.
pub fn hidden_pointer_held(window: Rect, monitor: Rect, pointer: Point) -> bool {
    let fills = window.left() <= monitor.left()
        && window.top() <= monitor.top()
        && window.right() >= monitor.right()
        && window.bottom() >= monitor.bottom();
    fills && window.contains(pointer)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect::new(0, 0, 1920, 1080);
    /// A screen beside it with no taskbar, where a maximized window fills it.
    const BESIDE: Rect = Rect::new(-1920, 0, 1920, 1080);
    /// One standing upright on the other side.
    const UPRIGHT: Rect = Rect::new(1920, -420, 1080, 1920);

    #[test]
    fn a_game_filling_its_screen_with_the_pointer_in_the_middle_holds_it() {
        assert!(hidden_pointer_held(SCREEN, SCREEN, Point::new(960, 540)));
    }

    #[test]
    fn a_pointer_hidden_on_another_screen_is_not_held_by_the_window_in_front() {
        // A program draws its own pointer over the first screen and hides
        // the system's there; the window in front fills a different one.
        let pointer = Point::new(960, 540);
        assert!(!hidden_pointer_held(BESIDE, BESIDE, pointer));
        assert!(!hidden_pointer_held(UPRIGHT, UPRIGHT, pointer));
    }

    #[test]
    fn a_window_short_of_its_screen_holds_nothing() {
        // Maximized above a taskbar, with the pointer hidden by typing.
        let maximized = Rect::new(0, 0, 1920, 1032);
        assert!(!hidden_pointer_held(
            maximized,
            SCREEN,
            Point::new(960, 540)
        ));
    }

    #[test]
    fn a_window_drawn_past_its_screen_still_fills_it() {
        // The rectangle Windows reports when the compositor will not say
        // includes invisible borders.
        let bordered = Rect::new(-8, -8, 1936, 1096);
        assert!(hidden_pointer_held(bordered, SCREEN, Point::new(960, 540)));
    }

    #[test]
    fn the_last_pixel_of_the_window_is_inside_it_and_the_next_is_not() {
        assert!(hidden_pointer_held(SCREEN, SCREEN, Point::new(1919, 1079)));
        assert!(!hidden_pointer_held(SCREEN, SCREEN, Point::new(1920, 540)));
        assert!(!hidden_pointer_held(SCREEN, SCREEN, Point::new(-1, 540)));
    }
}
