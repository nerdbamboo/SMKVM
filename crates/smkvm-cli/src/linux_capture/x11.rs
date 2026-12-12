//! XI2 raw motion reveals pressure against an edge after X has clamped its
//! cursor. Core grabs and XFixes belong to one connection, so closing it also
//! rolls back a half-completed grab and restores the cursor.
use std::time::{Duration, Instant};

use anyhow::{ensure, Result};
use smkvm_core::Event;
use smkvm_input::{keymap::x11_keycode_to_hid, platform::x11::X11Input, Monitors};
use smkvm_layout::{Monitor, Point, Rect};
use smkvm_proto::{MouseButton, Scroll};
use x11rb::{
    connection::Connection,
    protocol::{
        xfixes::ConnectionExt as _,
        xinput::{ConnectionExt as _, Device, EventMask, RawMotionEvent, XIEventMask},
        xproto::{
            ConnectionExt as _, CreateWindowAux, EventMask as CoreMask, GrabMode, GrabStatus,
            Window, WindowClass,
        },
        Event as XEvent,
    },
    rust_connection::RustConnection,
    CURRENT_TIME, NONE,
};

use super::{key_event, Lease, Link, Watchdog};

pub struct Capture {
    conn: RustConnection,
    root: Window,
    grab_window: Window,
    screens: Vec<Rect>,
}

impl Capture {
    pub fn open() -> Result<(Vec<Monitor>, Self)> {
        Self::open_display(None)
    }

    fn open_display(display: Option<&str>) -> Result<(Vec<Monitor>, Self)> {
        let monitors = X11Input::open_display(display)?.monitors()?;
        let (conn, screen) = x11rb::connect(display)?;
        let root = conn.setup().roots[screen].root;
        let xi = conn.xinput_xi_query_version(2, 1)?.reply()?;
        ensure!(
            (xi.major_version, xi.minor_version) >= (2, 1),
            "XInput 2.1 is required for raw motion during a pointer grab"
        );
        conn.xfixes_query_version(4, 0)?.reply()?;
        conn.xinput_xi_select_events(
            root,
            &[EventMask {
                deviceid: Device::ALL_MASTER.into(),
                mask: vec![XIEventMask::RAW_MOTION],
            }],
        )?
        .check()?;
        // Xorg's FilterRawEvents skips root delivery to the owner of a
        // grab on that root. A core grab cannot deliver XI2 raw motion
        // itself. Grab on a mapped, off-screen child so motion, buttons
        // and keys still share one ordered event queue.
        let grab_window = conn.generate_id()?;
        conn.create_window(
            0,
            grab_window,
            root,
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new().override_redirect(1),
        )?
        .check()?;
        conn.map_window(grab_window)?.check()?;
        let screens = monitors.iter().map(|m| m.local).collect();
        Ok((
            monitors,
            Self {
                conn,
                root,
                grab_window,
                screens,
            },
        ))
    }

    fn grab(&self) -> Result<()> {
        let keys = self
            .conn
            .grab_keyboard(
                false,
                self.root,
                CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .reply()?;
        ensure!(
            keys.status == GrabStatus::SUCCESS,
            "another X client owns the keyboard grab"
        );
        let mouse = self
            .conn
            .grab_pointer(
                false,
                self.grab_window,
                CoreMask::BUTTON_PRESS | CoreMask::BUTTON_RELEASE,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                self.root,
                NONE,
                CURRENT_TIME,
            )?
            .reply()?;
        ensure!(
            mouse.status == GrabStatus::SUCCESS,
            "another X client owns the pointer grab"
        );
        self.conn.xfixes_hide_cursor(self.root)?.check()?;
        Ok(())
    }

    fn release(&self, position: Option<(i32, i32)>) -> Result<()> {
        if let Some((x, y)) = position {
            self.conn
                .warp_pointer(NONE, self.root, 0, 0, 0, 0, x.try_into()?, y.try_into()?)?
                .check()?;
        }
        self.conn.ungrab_pointer(CURRENT_TIME)?.check()?;
        self.conn.ungrab_keyboard(CURRENT_TIME)?.check()?;
        self.conn.xfixes_show_cursor(self.root)?.check()?;
        Ok(())
    }

    pub(super) async fn run(self, link: Link, watchdog: &Watchdog, mut lease: Lease) -> Result<()> {
        let mut grabbed = false;
        let mut ready = false;
        let mut motion = MotionLog::default();
        loop {
            let mut input = Vec::new();
            match self.conn.poll_for_event()? {
                None => tokio::time::sleep(Duration::from_millis(4)).await,
                Some(XEvent::XinputRawMotion(m)) if ready || grabbed => {
                    let (dx, dy) = axes(&m);
                    if grabbed {
                        motion.received(&m, dx, dy, ready);
                        if ready {
                            input.push(Event::PointerBy { dx, dy });
                        }
                    } else {
                        let pos = self.conn.query_pointer(self.root)?.reply()?;
                        let p = Point::new(pos.root_x.into(), pos.root_y.into());
                        input.push(Event::PointerAt { x: p.x, y: p.y });
                        if let Some((dx, dy)) = self
                            .screens
                            .iter()
                            .find(|r| r.contains(p))
                            .and_then(|r| outward(*r, p, dx, dy))
                        {
                            // A key/button pressed locally must also be released
                            // locally. Start only from a neutral keyboard/mouse.
                            if u16::from(pos.mask) & 0x1f00 == 0
                                && self.conn.query_keymap()?.reply()?.keys == [0; 32]
                            {
                                input.push(Event::PointerBy { dx, dy });
                            }
                        } else {
                            // Moving back inside cancels a delayed crossing.
                            input.push(Event::PointerBy { dx: 0, dy: 0 });
                        }
                    }
                }
                Some(XEvent::KeyPress(k)) if grabbed => {
                    input.extend(key_event(x11_keycode_to_hid(k.detail), true, false)?)
                }
                Some(XEvent::KeyRelease(k)) if grabbed => {
                    input.extend(key_event(x11_keycode_to_hid(k.detail), false, false)?)
                }
                Some(XEvent::ButtonPress(b)) if grabbed => input.extend(button(b.detail, true)),
                Some(XEvent::ButtonRelease(b)) if grabbed => input.extend(button(b.detail, false)),
                _ => {}
            }
            let state = link.update(input).await?;
            let now = Instant::now();
            let deadline = lease.deadline(&state, now)?;
            if state.remote || grabbed {
                watchdog.set(Some(deadline))?;
            }
            if state.remote && !grabbed {
                self.grab()?;
                motion = MotionLog::default();
            }
            if grabbed && !state.remote {
                self.release(state.return_to)?;
                watchdog.set(None)?;
            }
            if grabbed {
                motion.report(now, !state.remote);
            }
            if state.remote != grabbed || state.ready != ready {
                tracing::debug!(
                    ready = state.ready,
                    remote = state.remote,
                    return_to = ?state.return_to,
                    "X11 capture state changed"
                );
            }
            grabbed = state.remote;
            ready = state.ready;
        }
    }
}

// Report quiet seconds too. They distinguish a silent XI2 stream from
// raw motion rejected by the ready check or rounded to zero.
struct MotionLog {
    since: Instant,
    first: bool,
    raw: u64,
    pointer_by: u64,
    dx: i64,
    dy: i64,
}

impl Default for MotionLog {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            first: true,
            raw: 0,
            pointer_by: 0,
            dx: 0,
            dy: 0,
        }
    }
}

impl MotionLog {
    fn received(&mut self, event: &RawMotionEvent, dx: i32, dy: i32, ready: bool) {
        if self.first {
            tracing::debug!(
                device = event.deviceid,
                source = event.sourceid,
                dx,
                dy,
                ready,
                "X11 first raw motion after grab"
            );
            self.first = false;
        }
        self.raw += 1;
        if ready {
            self.pointer_by += 1;
            self.dx += i64::from(dx);
            self.dy += i64::from(dy);
        }
    }

    fn report(&mut self, now: Instant, released: bool) {
        let elapsed = now.duration_since(self.since);
        if released || elapsed >= Duration::from_secs(1) {
            tracing::debug!(
                ms = elapsed.as_millis(),
                raw = self.raw,
                pointer_by = self.pointer_by,
                dx = self.dx,
                dy = self.dy,
                released,
                "X11 grabbed motion"
            );
            *self = Self {
                since: now,
                first: self.first,
                ..Self::default()
            };
        }
    }
}

fn axes(m: &RawMotionEvent) -> (i32, i32) {
    let mask = m.valuator_mask.first().copied().unwrap_or(0);
    let mut values = m
        .axisvalues
        .iter()
        .map(|v| (f64::from(v.integral) + f64::from(v.frac) / 4294967296.).round() as i32);
    let x = if mask & 1 != 0 {
        values.next().unwrap_or(0)
    } else {
        0
    };
    let y = if mask & 2 != 0 {
        values.next().unwrap_or(0)
    } else {
        0
    };
    (x, y)
}

fn outward(r: Rect, p: Point, dx: i32, dy: i32) -> Option<(i32, i32)> {
    let x = if (p.x == r.x && dx < 0) || (p.x == r.right() - 1 && dx > 0) {
        dx.signum()
    } else {
        0
    };
    let y = if (p.y == r.y && dy < 0) || (p.y == r.bottom() - 1 && dy > 0) {
        dy.signum()
    } else {
        0
    };
    (x != 0 || y != 0).then_some((x, y))
}

fn button(code: u8, down: bool) -> Option<Event> {
    let b = match code {
        1 => MouseButton::Left,
        2 => MouseButton::Middle,
        3 => MouseButton::Right,
        4..=7 if down => {
            let (dx, dy) = [(0, 1), (0, -1), (-1, 0), (1, 0)][usize::from(code - 4)];
            return Some(Event::Wheel(Scroll::new(
                dx * Scroll::NOTCH,
                dy * Scroll::NOTCH,
            )));
        }
        4..=7 => return None,
        8 => MouseButton::Back,
        9 => MouseButton::Forward,
        n => MouseButton::Other(n),
    };
    Some(Event::Button { button: b, down })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_outward_pressure_on_a_real_edge_crosses() {
        let r = Rect::new(-20, 0, 20, 10);
        assert_eq!(outward(r, Point::new(-2, 3), 50, 0), None);
        assert_eq!(outward(r, Point::new(-1, 3), 50, 2), Some((1, 0)));
        assert_eq!(outward(r, Point::new(-1, 3), -2, 0), None);
        assert_eq!(button(7, true), Some(Event::Wheel(Scroll::new(120, 0))));
        assert_eq!(button(7, false), None);
    }
}

#[cfg(test)]
mod virtual_display {
    use super::*;
    use crate::linux_capture::{channel, Decision, F12};
    use smkvm_input::Inject;
    use smkvm_proto::Key;
    use std::io::{BufRead, BufReader, ErrorKind};
    use std::process::{Child, Command, Stdio};
    use x11rb::protocol::xtest::ConnectionExt as _;

    struct PrivateServer(Child);
    impl Drop for PrivateServer {
        fn drop(&mut self) {
            let _ = Command::new("kill")
                .args(["-TERM", &self.0.id().to_string()])
                .status();
            let _ = self.0.wait();
        }
    }

    // -displayfd allocates a fresh display. Even when DISPLAY names the
    // user's session, all three connections below use only the returned ID.
    #[tokio::test]
    async fn fake_devices_cross_forward_and_release_on_f12() -> Result<()> {
        let child = Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "320x240x24",
                "-noreset",
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut xvfb = match child {
            Ok(child) => PrivateServer(child),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut number = String::new();
        BufReader::new(xvfb.0.stdout.take().unwrap()).read_line(&mut number)?;
        let display = format!(":{}", number.trim().parse::<u16>()?);
        let (monitors, capture) = Capture::open_display(Some(&display))?;
        let (conn, screen) = x11rb::connect(Some(&display))?;
        let root = conn.setup().roots[screen].root;
        let mut fake = X11Input::open_display(Some(&display))?;
        let (link, mut rx) = channel();
        let watchdog = Watchdog::new()?;
        let driver = async {
            let mut crossed = false;
            let mut injected = false;
            let mut wheel = false;
            let mut button = false;
            let mut typed = false;
            let mut moved = false;
            while let Some(r) = rx.recv().await {
                for event in r.events {
                    match event {
                        Event::PointerBy { dx, .. } if dx > 0 && !crossed => crossed = true,
                        Event::PointerBy { dx: -7, dy: 11 } if injected => moved = true,
                        Event::Wheel(s) if s.dy == 120 => wheel = true,
                        Event::Button {
                            button: MouseButton::Left,
                            down: true,
                        } => button = true,
                        Event::Key {
                            key: Key(4),
                            down: true,
                            ..
                        } => typed = true,
                        Event::Key { key, .. } if key == F12 => panic!("emergency key forwarded"),
                        _ => {}
                    }
                }
                if !crossed {
                    fake.move_to(monitors[0].local.right() - 1, 100)?;
                    // Relative XTEST motion attempts to push past the clamped edge.
                    conn.xtest_fake_input(
                        x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                        1,
                        0,
                        root,
                        4,
                        0,
                        0,
                    )?
                    .check()?;
                    fake.sync()?;
                } else if !injected {
                    // The first reply saying "remote" causes the actual grabs.
                    // Inject only once the next request proves they completed.
                    let reply = conn
                        .grab_keyboard(false, root, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?
                        .reply()?;
                    if reply.status == GrabStatus::ALREADY_GRABBED {
                        // Require this exact relative motion after the grab. A
                        // queued edge event can otherwise look like a move.
                        conn.xtest_fake_input(
                            x11rb::protocol::xproto::MOTION_NOTIFY_EVENT,
                            1,
                            0,
                            root,
                            -7,
                            11,
                            0,
                        )?
                        .check()?;
                        fake.key(Key(4), true)?;
                        fake.key(Key(4), false)?;
                        fake.button(MouseButton::Left, true)?;
                        fake.button(MouseButton::Left, false)?;
                        fake.wheel(Scroll::new(0, 120))?;
                        fake.key(F12, true)?;
                        fake.key(F12, false)?;
                        fake.sync()?;
                        injected = true;
                    } else {
                        conn.ungrab_keyboard(CURRENT_TIME)?.check()?;
                    }
                }
                let _ = r.reply.send(Decision {
                    remote: crossed,
                    ready: true,
                    heartbeat_deadline: Some(Instant::now() + Duration::from_secs(3)),
                    ..Default::default()
                });
            }
            ensure!(crossed && moved && typed && wheel && button, "observed crossing={crossed} motion={moved} key={typed} wheel={wheel} button={button}");
            Ok::<_, anyhow::Error>(())
        };
        let (result, observed) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(capture.run(link, &watchdog, Lease::new(false)), driver)
        })
        .await?;
        assert!(result.unwrap_err().to_string().contains("F12"));
        observed?;
        assert_eq!(
            conn.grab_keyboard(false, root, CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?
                .reply()?
                .status,
            GrabStatus::SUCCESS
        );
        assert_eq!(
            conn.grab_pointer(
                false,
                root,
                CoreMask::BUTTON_PRESS,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                NONE,
                NONE,
                CURRENT_TIME
            )?
            .reply()?
            .status,
            GrabStatus::SUCCESS
        );
        Ok(())
    }
}
