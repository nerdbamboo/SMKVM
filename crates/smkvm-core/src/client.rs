//! The client: a machine that receives the cursor rather than owning it.
//!
//! Its job is narrow. It puts input where it is told, reports its displays,
//! and — the part that matters most — lets go of everything the moment it
//! stops being in charge. A key still held on a machine the user has walked
//! away from is the failure this is built around.

use std::time::{Duration, Instant};

use smkvm_input::{Inject, InputError, Monitors, Tracked};
use smkvm_layout::{Monitor, Point};
use smkvm_proto::{ClientControl, ServerControl, SuspendReason};

/// How often, while the cursor is here, to look at whether an application has
/// taken hold of the pointer. A game that has and is still being sent
/// positions turns its view by nothing, and lets the cursor slide off the
/// screen, for as long as nobody has looked; a twentieth of a second of that
/// goes unnoticed, and the look itself costs a few system calls.
pub const LOOK_FOR_HOLD: Duration = Duration::from_millis(50);

/// How long a change to this machine's displays must hold still before the
/// server is told of it.
///
/// Rearranging displays takes several steps: a screen is added, the system
/// puts it somewhere of its own choosing, a second follows, and whatever
/// added them moves them where they belong, each a fraction of a second after
/// the last. A step on the way is not where the screens end up, and the
/// server keeps a screen's place on the desk when only its position here
/// changes, so being told of one could leave a screen where it stood for a
/// moment. Two seconds is longer than those steps are apart, and a screen
/// that has only just appeared is seldom reached for sooner.
pub const DISPLAYS_SETTLE: Duration = Duration::from_secs(2);

/// What the client should send back.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientAction {
    Send(ClientControl),
}

pub struct Client<I: Inject> {
    input: Tracked<I>,
    /// Whether this machine currently has the cursor.
    active: bool,
    suspended: Option<SuspendReason>,
    /// The last injection that the platform refused while the cursor was
    /// here, kept until somebody asks. A refusal means nothing sent is
    /// landing, which from the person's side is a pointer that has stopped;
    /// throwing the error away is how that went unexplained.
    refused: Option<InputError>,
    /// Whether the server was last told an application here holds the
    /// pointer, and when that was last looked at.
    held: bool,
    hold_looked: Option<Instant>,
    /// What the server has been told of this machine's displays, and what
    /// they have been seen to be since.
    displays: Displays,
}

/// This machine's displays as the server knows them, and as they stand.
#[derive(Debug, Default)]
struct Displays {
    /// As last reported; `None` until the first report.
    told: Option<Vec<Monitor>>,
    /// A different arrangement seen since, and when it was first seen as it
    /// stands.
    seen: Option<(Vec<Monitor>, Instant)>,
    /// The last look could not read them, so that a failure is said once
    /// rather than twice a second.
    unreadable: bool,
}

/// The same displays, in whatever order the system happened to list them.
fn same(a: &[Monitor], b: &[Monitor]) -> bool {
    a.len() == b.len() && a.iter().all(|m| b.contains(m))
}

impl<I: Inject> Client<I> {
    pub fn new(input: I) -> Self {
        Self {
            input: Tracked::new(input),
            active: false,
            suspended: None,
            refused: None,
            held: false,
            hold_looked: None,
            displays: Displays::default(),
        }
    }

    /// The most recent injection the platform refused, if any since the last
    /// time this was asked. The caller decides what that means here -- on
    /// Windows, most often a window of higher privilege in front.
    pub fn take_refusal(&mut self) -> Option<InputError> {
        self.refused.take()
    }

    fn note(&mut self, result: smkvm_input::Result<()>) {
        if let Err(e) = result {
            self.refused = Some(e);
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn is_suspended(&self) -> bool {
        self.suspended.is_some()
    }

    pub fn input(&self) -> &Tracked<I> {
        &self.input
    }

    pub fn input_mut(&mut self) -> &mut Tracked<I> {
        &mut self.input
    }

    /// Look, at most every [`LOOK_FOR_HOLD`], at whether an application has
    /// taken hold of the pointer or let it go, and say so when that changes.
    ///
    /// Only while the cursor is here: a pointer this machine has hidden
    /// because the cursor went elsewhere is not one anything is holding. The
    /// server forgets a hold when the cursor leaves, so this does too,
    /// without a word.
    pub fn look_for_hold(&mut self, now: Instant) -> Vec<ClientAction> {
        if !self.deliverable() {
            self.held = false;
            return Vec::new();
        }
        if let Some(then) = self.hold_looked {
            if now.saturating_duration_since(then) < LOOK_FOR_HOLD {
                return Vec::new();
            }
        }
        self.hold_looked = Some(now);
        let held = self.input.inner_mut().pointer_held();
        if held == self.held {
            return Vec::new();
        }
        self.held = held;
        let at = if held {
            tracing::info!(
                "an application has taken hold of the pointer; moving it by the mouse's own motion"
            );
            None
        } else {
            let at = self.input.inner_mut().pointer_position();
            tracing::info!(?at, "the pointer has been let go");
            at.map(|(x, y)| Point::new(x, y))
        };
        vec![ClientAction::Send(ClientControl::PointerHeld { held, at })]
    }

    /// Tell the server what displays this machine has, and remember having
    /// told it: [`Client::look_at_displays`] reports a change from this.
    pub fn report_monitors(&mut self, monitors: Vec<Monitor>) -> ClientAction {
        self.displays.told = Some(monitors.clone());
        self.displays.seen = None;
        ClientAction::Send(ClientControl::Monitors { monitors })
    }

    /// Injection has stopped reaching the screen.
    ///
    /// On Windows this is a UAC prompt or the lock screen taking over: the
    /// session is fine, but nothing sent will land. Saying so lets the server
    /// keep the cursor rather than the pointer fighting an invisible wall.
    pub fn suspend(&mut self, reason: SuspendReason) -> Vec<ClientAction> {
        if self.suspended == Some(reason) {
            return Vec::new();
        }
        self.suspended = Some(reason);
        self.held = false;
        // Anything held would otherwise stay held for as long as the prompt is
        // up, and possibly past it.
        let _ = self.input.release_all();
        self.active = false;
        vec![ClientAction::Send(ClientControl::Suspended { reason })]
    }

    pub fn resume(&mut self) -> Vec<ClientAction> {
        if self.suspended.take().is_none() {
            return Vec::new();
        }
        vec![ClientAction::Send(ClientControl::Resumed)]
    }

    /// The link went away.
    ///
    /// Nothing can arrive to release what is held, so it is released here. A
    /// dropped connection in the middle of a chord is the commonest way a key
    /// gets stranded.
    pub fn disconnected(&mut self) {
        self.active = false;
        self.held = false;
        let _ = self.input.release_all();
        // Whatever happened to the link, this machine's own pointer is its own
        // again: leaving it out of the way would strand the person without one,
        // and this is the last moment anything will be done about it.
        if let Err(e) = self.input.inner_mut().show_cursor() {
            tracing::warn!("the pointer could not be brought back: {e}");
        }
    }

    pub fn handle(&mut self, msg: ServerControl) -> Vec<ClientAction> {
        match msg {
            ServerControl::Enter {
                at,
                pressed,
                buttons,
            } => {
                self.active = true;
                tracing::info!(at = ?(at.x, at.y), "the cursor arrived");
                // Position first, then state: a press that lands before the
                // pointer has arrived goes to whatever was under it.
                if let Err(e) = self.input.move_to(at.x, at.y) {
                    // Worth saying: this is the person watching a machine they
                    // have just been given not show them a pointer.
                    tracing::warn!("the pointer could not be put where it arrived: {e}");
                    self.refused = Some(e);
                }
                // After the placement, not before. Anything owed from being
                // parked is settled by having been put somewhere on purpose --
                // unless the placement failed, in which case going back to
                // where it was parked from beats leaving it in a corner.
                if let Err(e) = self.input.inner_mut().show_cursor() {
                    tracing::warn!("the pointer could not be brought back: {e}");
                }
                let _ = self.input.sync(&pressed, &buttons);
                Vec::new()
            }
            ServerControl::Leave => {
                self.active = false;
                self.held = false;
                let _ = self.input.release_all();
                tracing::info!("the cursor left");
                // Out of sight, so it stops looking like a pointer the person
                // could still move.
                if let Err(e) = self.input.inner_mut().hide_cursor() {
                    tracing::warn!("the pointer could not be put out of the way: {e}");
                }
                Vec::new()
            }
            ServerControl::MoveTo { x, y } => {
                if self.deliverable() {
                    let moved = self.input.move_to(x, y);
                    self.note(moved);
                    let _ = self.input.flush();
                }
                Vec::new()
            }
            ServerControl::MoveBy { dx, dy } => {
                if self.deliverable() {
                    let moved = self.input.move_by(dx, dy);
                    self.note(moved);
                    let _ = self.input.flush();
                }
                Vec::new()
            }
            ServerControl::Button { button, down } => {
                if self.deliverable() {
                    let pressed = self.input.button(button, down);
                    self.note(pressed);
                    let _ = self.input.flush();
                }
                Vec::new()
            }
            ServerControl::Wheel(scroll) => {
                if self.deliverable() {
                    let scrolled = self.input.wheel(scroll);
                    self.note(scrolled);
                    let _ = self.input.flush();
                }
                Vec::new()
            }
            ServerControl::KeyEvent { key, down, repeat } => {
                if self.deliverable() {
                    // A repeat is the same physical key going down again; the
                    // held set does not change.
                    let typed = if repeat && down {
                        self.input.inner_mut().key(key, true)
                    } else {
                        self.input.key(key, down)
                    };
                    // A key this platform has no way to send is not a refusal;
                    // it is reported once by the capture side already.
                    if !matches!(typed, Err(InputError::UnmappedKey(_))) {
                        self.note(typed);
                    }
                    let _ = self.input.flush();
                }
                Vec::new()
            }
            ServerControl::SyncKeys { pressed, buttons } => {
                let _ = self.input.sync(&pressed, &buttons);
                Vec::new()
            }
            // Always obeyed, active or not, suspended or not: being told to
            // let go is never something to second-guess.
            ServerControl::ReleaseAll => {
                let _ = self.input.release_all();
                Vec::new()
            }
            ServerControl::Ping { id } => vec![ClientAction::Send(ClientControl::Pong { id })],
            ServerControl::Pong { .. } => Vec::new(),
            ServerControl::Goodbye => {
                self.disconnected();
                Vec::new()
            }
            // Handshake messages are the session layer's business, and the
            // clipboard is the exchange's: both are dealt with before anything
            // reaches here.
            ServerControl::Hello(_) | ServerControl::Rejected { .. } | ServerControl::Bulk(_) => {
                Vec::new()
            }
        }
    }

    /// Should input actually be put on this screen right now?
    fn deliverable(&self) -> bool {
        self.active && self.suspended.is_none()
    }
}

impl<I: Inject + Monitors> Client<I> {
    /// Look at this machine's displays, and tell the server once they differ
    /// from what it was last told and have held still for
    /// [`DISPLAYS_SETTLE`].
    ///
    /// The server places screens only from what it is told, and it used to be
    /// told once, on connecting. A screen added afterwards -- a virtual one,
    /// a projector, a monitor plugged in -- was never reached, the cursor
    /// going no further than the screens there had been at the start, and one
    /// taken away went on being sent the cursor. Added, taken away, moved and
    /// resized are all changes; the order the system lists them in is not,
    /// and a change undone before it settled is no change at all.
    pub fn look_at_displays(&mut self, now: Instant) -> Vec<ClientAction> {
        // Until the first report there is nothing to correct; making it is
        // the session's job.
        let Some(told) = &self.displays.told else {
            return Vec::new();
        };
        let current = match self.input.inner_mut().monitors() {
            Ok(current) => {
                self.displays.unreadable = false;
                current
            }
            // Not the same as having none: telling the server there are no
            // screens here would take the cursor away for nothing.
            Err(e) => {
                if !self.displays.unreadable {
                    tracing::warn!(
                        "this machine's displays could not be read, so a change to them cannot reach the server: {e}"
                    );
                }
                self.displays.unreadable = true;
                return Vec::new();
            }
        };
        if same(&current, told) {
            self.displays.seen = None;
            return Vec::new();
        }
        let since = self
            .displays
            .seen
            .as_ref()
            .filter(|(seen, _)| same(&current, seen))
            .map(|&(_, since)| since);
        let Some(since) = since else {
            // A change, or a further step of one still under way: the wait
            // starts again from here.
            self.displays.seen = Some((current, now));
            return Vec::new();
        };
        if now.saturating_duration_since(since) < DISPLAYS_SETTLE {
            return Vec::new();
        }
        let screens: Vec<(i32, i32, i32, i32)> = current
            .iter()
            .map(|m| (m.local.x, m.local.y, m.local.w, m.local.h))
            .collect();
        tracing::info!(
            ?screens,
            "this machine's displays changed; telling the server"
        );
        vec![self.report_monitors(current)]
    }
}
