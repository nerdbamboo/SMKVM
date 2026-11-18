//! A client whose displays change while it is connected.
//!
//! The server places screens only from what it is told, and the client used
//! to tell it once, on connecting: a screen added afterwards was never
//! reached, and one taken away was still sent the cursor. Driven with a fake
//! whose displays are whatever the test says, looked at on a clock the test
//! moves by hand.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use smkvm_core::{Client, ClientAction, DISPLAYS_SETTLE};
use smkvm_input::{Inject, InputError, Monitors, Result};
use smkvm_layout::{Monitor, Rect};
use smkvm_proto::{ClientControl, Key, MouseButton, Scroll};

/// How often the daemon looks: `LOOK_FOR_BLOCKAGE` in `smkvm-cli`.
const LOOK: Duration = Duration::from_millis(500);

/// This machine's displays as they stand, or why they cannot be read.
type Shown = Rc<RefCell<std::result::Result<Vec<Monitor>, String>>>;

struct Fake(Shown);

impl Inject for Fake {
    fn move_to(&mut self, _: i32, _: i32) -> Result<()> {
        Ok(())
    }
    fn button(&mut self, _: MouseButton, _: bool) -> Result<()> {
        Ok(())
    }
    fn wheel(&mut self, _: Scroll) -> Result<()> {
        Ok(())
    }
    fn key(&mut self, _: Key, _: bool) -> Result<()> {
        Ok(())
    }
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

impl Monitors for Fake {
    fn monitors(&mut self) -> Result<Vec<Monitor>> {
        self.0.borrow().clone().map_err(InputError::Display)
    }
}

fn glasses() -> Monitor {
    Monitor {
        primary: true,
        ..Monitor::new("glasses", Rect::new(0, 0, 1920, 1080))
    }
}

fn left() -> Monitor {
    Monitor::new("virtual-0", Rect::new(-1920, 0, 1920, 1080))
}

fn right() -> Monitor {
    Monitor::new("virtual-1", Rect::new(1920, 0, 1920, 1080))
}

/// A client that has told the server its displays are `start`, and the
/// handle that changes what they are.
fn connected(start: Vec<Monitor>) -> (Client<Fake>, Shown) {
    let shown: Shown = Rc::new(RefCell::new(Ok(start.clone())));
    let mut client = Client::new(Fake(shown.clone()));
    assert_eq!(
        client.report_monitors(start.clone()),
        ClientAction::Send(ClientControl::Monitors { monitors: start })
    );
    (client, shown)
}

/// Look every half second from `from` until `until` has passed, as the
/// daemon does, and collect what the server was told and how long after
/// `from`.
fn watch(
    client: &mut Client<Fake>,
    from: Instant,
    until: Duration,
) -> Vec<(Duration, Vec<Monitor>)> {
    let mut told = Vec::new();
    let mut after = Duration::ZERO;
    while after <= until {
        for ClientAction::Send(msg) in client.look_at_displays(from + after) {
            match msg {
                ClientControl::Monitors { monitors } => told.push((after, monitors)),
                other => panic!("only displays are told from here, not {other:?}"),
            }
        }
        after += LOOK;
    }
    told
}

/// Just what was told, without when.
fn what(told: &[(Duration, Vec<Monitor>)]) -> Vec<Vec<Monitor>> {
    told.iter().map(|(_, monitors)| monitors.clone()).collect()
}

#[test]
fn a_screen_added_while_connected_is_told_once_it_has_held_still() {
    let (mut client, shown) = connected(vec![glasses()]);
    let start = Instant::now();
    assert!(
        watch(&mut client, start, Duration::from_secs(10)).is_empty(),
        "nothing changed, so there is nothing to tell"
    );

    *shown.borrow_mut() = Ok(vec![left(), glasses()]);
    let told = watch(
        &mut client,
        start + Duration::from_secs(20),
        Duration::from_secs(10),
    );

    assert_eq!(what(&told), vec![vec![left(), glasses()]], "told once");
    let after = told[0].0;
    assert!(
        after >= DISPLAYS_SETTLE && after < DISPLAYS_SETTLE + LOOK,
        "told {after:?} after the change, not once it had held still"
    );
}

#[test]
fn a_screen_taken_away_while_connected_is_told_too() {
    // Otherwise the server goes on sending the cursor to where it was.
    let (mut client, shown) = connected(vec![left(), glasses(), right()]);
    *shown.borrow_mut() = Ok(vec![glasses()]);
    let told = watch(&mut client, Instant::now(), Duration::from_secs(10));
    assert_eq!(what(&told), vec![vec![glasses()]]);
}

#[test]
fn a_screen_moved_or_turned_upright_is_a_change() {
    let (mut client, shown) = connected(vec![glasses(), right()]);
    let start = Instant::now();

    let upright = Monitor::new("virtual-1", Rect::new(1920, -420, 1080, 1920));
    *shown.borrow_mut() = Ok(vec![glasses(), upright.clone()]);
    let told = watch(&mut client, start, Duration::from_secs(10));
    assert_eq!(what(&told), vec![vec![glasses(), upright]]);

    let below = Monitor::new("virtual-1", Rect::new(0, 1080, 1080, 1920));
    *shown.borrow_mut() = Ok(vec![glasses(), below.clone()]);
    let told = watch(
        &mut client,
        start + Duration::from_secs(20),
        Duration::from_secs(10),
    );
    assert_eq!(what(&told), vec![vec![glasses(), below]]);
}

#[test]
fn the_steps_of_a_rearrangement_are_not_told_only_where_it_ends() {
    // Two screens put beside the glasses: the first appears where the system
    // chooses, to the right, then the second, then both are moved into
    // place, each step under the settling time after the last. The server
    // keeps a screen's place when only its position here changes, so being
    // told of the first step would have left the left-hand screen on the
    // right.
    let first = Monitor::new("virtual-0", Rect::new(1920, 0, 1920, 1080));
    let second = Monitor::new("virtual-1", Rect::new(3840, 0, 1920, 1080));
    let steps = [
        vec![glasses(), first.clone()],
        vec![glasses(), first, second],
        vec![left(), glasses(), right()],
    ];
    let (mut client, shown) = connected(vec![glasses()]);
    let lasts = DISPLAYS_SETTLE - LOOK;

    let mut at = Instant::now();
    for step in &steps[..2] {
        *shown.borrow_mut() = Ok(step.clone());
        let told = watch(&mut client, at, lasts - LOOK);
        assert!(told.is_empty(), "a step on the way was told: {told:?}");
        at += lasts;
    }
    *shown.borrow_mut() = Ok(steps[2].clone());
    let told = watch(&mut client, at, Duration::from_secs(10));
    assert_eq!(what(&told), vec![vec![left(), glasses(), right()]]);
}

#[test]
fn a_change_undone_before_it_settled_is_never_told() {
    let (mut client, shown) = connected(vec![glasses()]);
    let start = Instant::now();

    *shown.borrow_mut() = Ok(vec![glasses(), right()]);
    assert!(watch(&mut client, start, DISPLAYS_SETTLE - LOOK).is_empty());

    *shown.borrow_mut() = Ok(vec![glasses()]);
    let told = watch(
        &mut client,
        start + DISPLAYS_SETTLE,
        Duration::from_secs(10),
    );
    assert!(
        told.is_empty(),
        "told of a change that was undone: {told:?}"
    );
}

#[test]
fn the_order_the_system_lists_displays_in_is_not_a_change() {
    let (mut client, shown) = connected(vec![left(), glasses(), right()]);
    *shown.borrow_mut() = Ok(vec![glasses(), right(), left()]);
    let told = watch(&mut client, Instant::now(), Duration::from_secs(10));
    assert!(told.is_empty(), "told of a reordering: {told:?}");
}

#[test]
fn displays_that_cannot_be_read_are_not_taken_for_none() {
    // A display server gone for a moment is not a machine without screens;
    // telling the server so would take the cursor away from here.
    let (mut client, shown) = connected(vec![glasses()]);
    let start = Instant::now();

    *shown.borrow_mut() = Err("the display server went away".into());
    assert!(watch(&mut client, start, Duration::from_secs(10)).is_empty());

    // Readable again, and changed meanwhile: told as any change is.
    *shown.borrow_mut() = Ok(vec![glasses(), right()]);
    let told = watch(
        &mut client,
        start + Duration::from_secs(20),
        Duration::from_secs(10),
    );
    assert_eq!(what(&told), vec![vec![glasses(), right()]]);
}
