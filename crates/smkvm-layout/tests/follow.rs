//! Screens placed automatically beside one fixed in place.
//!
//! A machine shows a screen placed by hand or by the configuration -- AR
//! glasses, given 1280x720 of the desk for their 1920x1080 -- and a program
//! adds virtual screens around it, moves them, stands one upright and takes
//! them away again. Each lands beside the fixed screen at the scale that
//! screen is shown at, follows it, and makes way for a fixed sibling that
//! comes back. A machine with nothing fixed keeps the rule it always had.

mod common;

use common::{dev, mid};
use smkvm_layout::{Displaced, EdgeOverflow, Layout, Monitor, Rect};

/// Where the configuration puts the laptop's primary screen.
const GLASSES_AT: Rect = Rect::new(6400, 1800, 1280, 720);
/// Another machine's screen, ending where the laptop's row begins.
const DESKTOP_AT: Rect = Rect::new(2560, 1080, 2560, 1440);
/// Where the configuration puts the laptop's own panel: below the glasses.
const PANEL_AT: Rect = Rect::new(6400, 2520, 1280, 720);

fn screen(id: &str, x: i32, y: i32, w: i32, h: i32) -> Monitor {
    Monitor::new(id, Rect::new(x, y, w, h))
}

fn glasses() -> Monitor {
    Monitor {
        primary: true,
        ..screen("glasses", 0, 0, 1920, 1080)
    }
}

/// The desk with only the glasses on the laptop.
fn desk() -> Layout {
    let mut layout = Layout::new(EdgeOverflow::Block);
    layout.report_monitors(dev(1), "desktop", vec![screen("DP-4", 0, 0, 2560, 1440)]);
    assert!(layout.place_rect(dev(1), &mid("DP-4"), DESKTOP_AT));
    report(&mut layout, vec![glasses()]);
    layout
}

/// The laptop says what it has, the way the server takes it: its configured
/// placements first, then everything that follows them.
fn report(layout: &mut Layout, laptop: Vec<Monitor>) -> Vec<Displaced> {
    let panel_here = laptop.iter().any(|m| m.id == mid("panel"));
    layout.report_monitors(dev(2), "laptop", laptop);
    layout.place_rect(dev(2), &mid("glasses"), GLASSES_AT);
    if panel_here {
        layout.place_rect(dev(2), &mid("panel"), PANEL_AT);
    }
    layout.refollow(dev(2));
    layout.auto_place()
}

fn at(layout: &Layout, id: &str) -> Rect {
    layout
        .placement(dev(2), &mid(id))
        .unwrap_or_else(|| panic!("{id} was never placed"))
}

fn no_overlaps(layout: &Layout) {
    let cells = layout.cells();
    for (i, a) in cells.iter().enumerate() {
        for b in &cells[i + 1..] {
            assert!(
                !a.global.overlaps(&b.global),
                "{} at {:?} overlaps {} at {:?}",
                a.monitor,
                a.global,
                b.monitor,
                b.global
            );
        }
    }
}

#[test]
fn screens_beside_a_scaled_screen_are_placed_at_its_scale() {
    // The left-hand one listed first, as the system lists them: the fixed
    // screen is still the one it is placed against. At full size it would
    // have overlapped the desktop's screen and been sent to the far edge.
    let mut layout = desk();
    let displaced = report(
        &mut layout,
        vec![
            screen("left", -1920, 0, 1920, 1080),
            glasses(),
            screen("right", 1920, 0, 1920, 1080),
        ],
    );
    assert!(displaced.is_empty(), "{displaced:?}");
    assert_eq!(at(&layout, "left"), Rect::new(5120, 1800, 1280, 720));
    assert_eq!(at(&layout, "right"), Rect::new(7680, 1800, 1280, 720));
    assert!(layout.is_automatic(dev(2), &mid("right")));
    assert!(!layout.is_automatic(dev(2), &mid("glasses")));
    no_overlaps(&layout);
}

#[test]
fn a_screen_stood_upright_is_placed_upright_beside_the_fixed_one() {
    let mut layout = desk();
    report(
        &mut layout,
        vec![glasses(), screen("right", 1920, 0, 1920, 1080)],
    );
    assert_eq!(at(&layout, "right"), Rect::new(7680, 1800, 1280, 720));

    // 1080x1920 with its middle level with the glasses' middle.
    report(
        &mut layout,
        vec![glasses(), screen("right", 1920, -420, 1080, 1920)],
    );
    assert_eq!(at(&layout, "right"), Rect::new(7680, 1520, 720, 1280));
}

#[test]
fn an_automatic_screen_that_moves_on_its_machine_moves_on_the_desk() {
    // The system puts a new virtual screen to the right; the program that
    // made it then moves it to the left. Placed once and kept, it stayed on
    // the right for good.
    let mut layout = desk();
    report(
        &mut layout,
        vec![glasses(), screen("v", 1920, 0, 1920, 1080)],
    );
    assert_eq!(at(&layout, "v"), Rect::new(7680, 1800, 1280, 720));

    report(
        &mut layout,
        vec![screen("v", -1920, 0, 1920, 1080), glasses()],
    );
    assert_eq!(at(&layout, "v"), Rect::new(5120, 1800, 1280, 720));
    no_overlaps(&layout);
}

#[test]
fn a_three_by_three_grid_is_placed_around_the_fixed_screen() {
    let mut screens = vec![glasses()];
    for dy in [-1, 0, 1] {
        for dx in [-1, 0, 1] {
            if (dx, dy) != (0, 0) {
                screens.push(screen(
                    &format!("v{dx}{dy}"),
                    dx * 1920,
                    dy * 1080,
                    1920,
                    1080,
                ));
            }
        }
    }
    let mut layout = desk();
    let displaced = report(&mut layout, screens.clone());

    assert!(displaced.is_empty(), "{displaced:?}");
    for s in &screens[1..] {
        let want = Rect::new(
            GLASSES_AT.x + s.local.x * 2 / 3,
            GLASSES_AT.y + s.local.y * 2 / 3,
            1280,
            720,
        );
        assert_eq!(at(&layout, s.id.as_str()), want, "{}", s.id);
    }
    no_overlaps(&layout);
}

#[test]
fn a_grid_wider_than_the_space_beside_it_says_what_did_not_fit() {
    // Five by five: the leftmost column runs into the desktop's screen,
    // where it is level with it, and those two go to the right of
    // everything instead -- with a word about it, since nobody would find
    // them otherwise.
    let mut screens = vec![glasses()];
    for dy in -2..=2 {
        for dx in -2..=2 {
            if (dx, dy) != (0, 0) {
                screens.push(screen(
                    &format!("v{dx}{dy}"),
                    dx * 1920,
                    dy * 1080,
                    1920,
                    1080,
                ));
            }
        }
    }
    let mut layout = desk();
    let displaced = report(&mut layout, screens);

    let mut out: Vec<String> = displaced.iter().map(|d| d.monitor.to_string()).collect();
    out.sort();
    assert_eq!(out, vec!["v-2-1", "v-20"]);
    for d in &displaced {
        assert_eq!(d.overlapped, DESKTOP_AT);
        assert!(d.wanted.overlaps(&DESKTOP_AT));
        assert!(!d.placed.overlaps(&DESKTOP_AT));
        assert_eq!(at(&layout, d.monitor.as_str()), d.placed);
        // Still in the row it belonged in, at its scale.
        assert_eq!(
            (d.placed.y, d.placed.w, d.placed.h),
            (d.wanted.y, d.wanted.w, d.wanted.h)
        );
    }
    assert_eq!(at(&layout, "v-2-2"), Rect::new(3840, 360, 1280, 720));
    no_overlaps(&layout);
}

#[test]
fn what_does_not_fit_does_not_push_out_what_does() {
    // Another machine's screen above and to the left as well, which the
    // first screen of the grid -- listed first -- runs into. Sent to the
    // right of the desk at once, it stood where the grid's top-right
    // screens belonged and pushed them out after it.
    let mut layout = desk();
    layout.report_monitors(dev(3), "upstairs", vec![screen("m0", 0, 0, 1920, 1080)]);
    let upstairs = Rect::new(2952, 0, 1920, 1080);
    assert!(layout.place_rect(dev(3), &mid("m0"), upstairs));

    let mut screens = vec![glasses()];
    for dy in -2..=2 {
        for dx in -2..=2 {
            if (dx, dy) != (0, 0) {
                screens.push(screen(
                    &format!("v{dx}{dy}"),
                    dx * 1920,
                    dy * 1080,
                    1920,
                    1080,
                ));
            }
        }
    }
    let displaced = report(&mut layout, screens.clone());

    let mut out: Vec<String> = displaced.iter().map(|d| d.monitor.to_string()).collect();
    out.sort();
    assert_eq!(out, vec!["v-2-1", "v-2-2", "v-20"]);
    for s in &screens[1..] {
        if out.iter().any(|d| *d == s.id.as_str()) {
            continue;
        }
        let want = Rect::new(
            GLASSES_AT.x + s.local.x * 2 / 3,
            GLASSES_AT.y + s.local.y * 2 / 3,
            1280,
            720,
        );
        assert_eq!(at(&layout, s.id.as_str()), want, "{} was pushed out", s.id);
    }
    no_overlaps(&layout);
}

#[test]
fn a_switched_off_sibling_does_not_keep_a_screen_out_of_its_place() {
    // The laptop's own panel is fixed below the glasses, and switched off
    // while virtual screens stand around them.
    let mut layout = desk();
    report(
        &mut layout,
        vec![glasses(), screen("panel", -1920, 0, 1920, 1080)],
    );
    assert_eq!(at(&layout, "panel"), PANEL_AT);

    let displaced = report(
        &mut layout,
        vec![glasses(), screen("below", 0, 1080, 1920, 1080)],
    );
    assert!(displaced.is_empty(), "{displaced:?}");
    assert_eq!(at(&layout, "below"), PANEL_AT);
}

#[test]
fn a_fixed_sibling_coming_back_takes_its_place_back() {
    let mut layout = desk();
    report(
        &mut layout,
        vec![glasses(), screen("panel", -1920, 0, 1920, 1080)],
    );
    report(
        &mut layout,
        vec![glasses(), screen("below", 0, 1080, 1920, 1080)],
    );
    assert_eq!(at(&layout, "below"), PANEL_AT);

    // The panel is switched on again with the virtual screen still there.
    // Neither moved on the laptop, but only one can have that spot.
    let displaced = report(
        &mut layout,
        vec![
            glasses(),
            screen("panel", -1920, 0, 1920, 1080),
            screen("below", 0, 1080, 1920, 1080),
        ],
    );
    assert_eq!(at(&layout, "panel"), PANEL_AT);
    assert_ne!(at(&layout, "below"), PANEL_AT);
    assert_eq!(displaced.len(), 1);
    assert_eq!(displaced[0].overlapped, PANEL_AT);
    no_overlaps(&layout);
}

#[test]
fn a_screen_that_goes_away_leaves_nothing_in_the_way() {
    let mut layout = desk();
    report(
        &mut layout,
        vec![glasses(), screen("v", 1920, 0, 1920, 1080)],
    );
    report(&mut layout, vec![glasses()]);
    assert_eq!(layout.placement(dev(2), &mid("v")), None);

    // And comes back to the same place.
    report(
        &mut layout,
        vec![glasses(), screen("v", 1920, 0, 1920, 1080)],
    );
    assert_eq!(at(&layout, "v"), Rect::new(7680, 1800, 1280, 720));
}

#[test]
fn a_machine_with_nothing_fixed_stays_put_when_all_its_screens_shift() {
    // Every screen placed automatically, so nothing to follow. When the
    // system picks the other screen as primary, every origin shifts by the
    // same amount; dropping and remaking the placements would start the
    // machine again at the far edge of the desk.
    let mut layout = Layout::new(EdgeOverflow::Block);
    layout.report_monitors(
        dev(3),
        "unarranged",
        vec![
            Monitor {
                primary: true,
                ..screen("a", 0, 0, 1920, 1080)
            },
            screen("b", 1920, 0, 1920, 1080),
        ],
    );
    layout.auto_place();
    let before = (
        layout.placement(dev(3), &mid("a")),
        layout.placement(dev(3), &mid("b")),
    );

    layout.report_monitors(
        dev(3),
        "unarranged",
        vec![
            screen("a", -1920, 0, 1920, 1080),
            Monitor {
                primary: true,
                ..screen("b", 0, 0, 1920, 1080)
            },
        ],
    );
    assert!(!layout.refollow(dev(3)), "nothing fixed to follow");
    layout.auto_place();

    let after = (
        layout.placement(dev(3), &mid("a")),
        layout.placement(dev(3), &mid("b")),
    );
    assert_eq!(after, before);
}
