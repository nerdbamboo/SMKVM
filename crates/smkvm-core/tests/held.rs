//! A client whose pointer a game has taken hold of.
//!
//! The client looks, says so once per change, and moves the pointer by the
//! mouse's own motion while it lasts. Driven with a fake injector whose
//! "held" is whatever the test says.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use smkvm_core::{Client, ClientAction, LOOK_FOR_HOLD};
use smkvm_input::{Inject, Result};
use smkvm_layout::Point;
use smkvm_proto::{ClientControl, Key, MouseButton, Scroll, ServerControl, SuspendReason};

#[derive(Default)]
struct Desk {
    held: bool,
    at: (i32, i32),
    moved_by: Vec<(i32, i32)>,
    moved_to: Vec<(i32, i32)>,
}

struct Fake(Rc<RefCell<Desk>>);

impl Inject for Fake {
    fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        self.0.borrow_mut().moved_to.push((x, y));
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
    fn move_by(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.0.borrow_mut().moved_by.push((dx, dy));
        Ok(())
    }
    fn pointer_held(&mut self) -> bool {
        self.0.borrow().held
    }
    fn pointer_position(&mut self) -> Option<(i32, i32)> {
        Some(self.0.borrow().at)
    }
}

fn arrived() -> (Client<Box<dyn Inject>>, Rc<RefCell<Desk>>) {
    let desk = Rc::new(RefCell::new(Desk::default()));
    // Boxed, as the daemon has it, so the box's forwarding is tested too.
    let mut client: Client<Box<dyn Inject>> = Client::new(Box::new(Fake(desk.clone())));
    client.handle(ServerControl::Enter {
        at: Point::new(5, 5),
        pressed: Vec::new(),
        buttons: Vec::new(),
    });
    (client, desk)
}

fn said(actions: Vec<ClientAction>) -> Vec<ClientControl> {
    actions.into_iter().map(|ClientAction::Send(m)| m).collect()
}

#[test]
fn a_hold_is_said_once_and_its_end_says_where_the_pointer_is() {
    let (mut client, desk) = arrived();
    let t = Instant::now();
    assert!(said(client.look_for_hold(t)).is_empty());

    desk.borrow_mut().held = true;
    let later = t + LOOK_FOR_HOLD;
    assert_eq!(
        said(client.look_for_hold(later)),
        vec![ClientControl::PointerHeld {
            held: true,
            at: None
        }]
    );
    assert!(said(client.look_for_hold(later + LOOK_FOR_HOLD)).is_empty());

    {
        let mut d = desk.borrow_mut();
        d.held = false;
        d.at = (640, 360);
    }
    assert_eq!(
        said(client.look_for_hold(later + LOOK_FOR_HOLD * 2)),
        vec![ClientControl::PointerHeld {
            held: false,
            at: Some(Point::new(640, 360))
        }]
    );
}

#[test]
fn looking_is_rate_limited() {
    let (mut client, desk) = arrived();
    let t = Instant::now();
    client.look_for_hold(t);
    desk.borrow_mut().held = true;
    assert!(said(client.look_for_hold(t + Duration::from_millis(1))).is_empty());
    assert_eq!(said(client.look_for_hold(t + LOOK_FOR_HOLD)).len(), 1);
}

#[test]
fn nothing_is_looked_at_without_the_cursor() {
    let (mut client, desk) = arrived();
    client.handle(ServerControl::Leave);
    desk.borrow_mut().held = true;
    assert!(said(client.look_for_hold(Instant::now())).is_empty());
}

#[test]
fn leaving_forgets_the_hold_so_coming_back_says_it_again() {
    let (mut client, desk) = arrived();
    desk.borrow_mut().held = true;
    let t = Instant::now();
    assert_eq!(said(client.look_for_hold(t)).len(), 1);
    client.suspend(SuspendReason::SecureDesktop);
    client.resume();
    client.handle(ServerControl::Enter {
        at: Point::new(0, 0),
        pressed: Vec::new(),
        buttons: Vec::new(),
    });
    assert_eq!(
        said(client.look_for_hold(t + LOOK_FOR_HOLD)),
        vec![ClientControl::PointerHeld {
            held: true,
            at: None
        }]
    );
}

#[test]
fn motion_is_put_through_as_motion_only_while_the_cursor_is_here() {
    let (mut client, desk) = arrived();
    client.handle(ServerControl::MoveBy { dx: 3, dy: -2 });
    client.handle(ServerControl::Leave);
    client.handle(ServerControl::MoveBy { dx: 9, dy: 9 });
    assert_eq!(desk.borrow().moved_by, vec![(3, -2)]);
}
