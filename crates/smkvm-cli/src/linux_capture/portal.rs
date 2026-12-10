//! GNOME's compositor supplies logical monitor coordinates, hides the cursor
//! during capture, and takes the desired return position in Release.
use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::time::Instant;

use anyhow::{bail, ensure, Context, Result};
use ashpd::desktop::input_capture::{
    ActivatedBarrier, Barrier, BarrierID, Capabilities, CreateSessionOptions, InputCapture,
    ReleaseOptions,
};
use ashpd::desktop::Session;
use futures_util::StreamExt;
use reis::Interface as _;
use reis::{
    ei,
    event::{DeviceCapability, EiEvent},
    tokio::EiConvertEventStream,
};
use smkvm_core::Event;
use smkvm_input::keymap::evdev_to_hid;
use smkvm_layout::{Monitor, Point, Rect};
use smkvm_proto::{MouseButton, Scroll};

use super::{key_event, Lease, Link, Watchdog, FIRST_CROSSING, POLL, STALL};

#[derive(Clone, Copy)]
struct Edge {
    rect: Rect,
    dx: i32,
    dy: i32,
}

impl Edge {
    fn line(self) -> (i32, i32, i32, i32) {
        let r = self.rect;
        if self.dx != 0 {
            let x = if self.dx < 0 { r.x } else { r.right() };
            (x, r.y, x, r.bottom() - 1)
        } else {
            let y = if self.dy < 0 { r.y } else { r.bottom() };
            (r.x, y, r.right() - 1, y)
        }
    }

    // A barrier may not cross the seam between local monitors. On staggered
    // monitors only part of that edge is a seam; keep its exposed ends.
    fn exposed(self, monitors: &[Monitor]) -> Vec<(i32, i32, i32, i32)> {
        let (x, y, x2, y2) = self.line();
        let vertical = self.dx != 0;
        let mut segments = if vertical {
            vec![(y, y2)]
        } else {
            vec![(x, x2)]
        };
        for neighbor in monitors.iter().map(|m| m.local) {
            let adjacent = match (self.dx, self.dy) {
                (-1, _) => neighbor.right() == x,
                (1, _) => neighbor.x == x,
                (_, -1) => neighbor.bottom() == y,
                _ => neighbor.y == y,
            };
            if !adjacent {
                continue;
            }
            let (start, end) = if vertical {
                (neighbor.y, neighbor.bottom() - 1)
            } else {
                (neighbor.x, neighbor.right() - 1)
            };
            let mut remaining = Vec::new();
            for (a, b) in segments {
                if end < a || start > b {
                    remaining.push((a, b));
                } else {
                    if a < start {
                        remaining.push((a, start - 1));
                    }
                    if b > end {
                        remaining.push((end + 1, b));
                    }
                }
            }
            segments = remaining;
        }
        segments
            .into_iter()
            .map(|(a, b)| if vertical { (x, a, x, b) } else { (a, y, b, y) })
            .collect()
    }

    fn entry(self, (x, y): (f32, f32)) -> Point {
        let (x1, y1, _, _) = self.line();
        self.rect.clamp_point(Point::new(
            if self.dx == 0 { x as i32 } else { x1 },
            if self.dy == 0 { y as i32 } else { y1 },
        ))
    }
}

pub struct Portal {
    portal: InputCapture,
    session: Session<InputCapture>,
    edges: HashMap<BarrierID, Edge>,
    connection: reis::event::Connection,
    events: EiConvertEventStream,
}

impl Portal {
    pub async fn open() -> Result<(Vec<Monitor>, Self)> {
        let portal = InputCapture::new().await?;
        let caps = Capabilities::Keyboard | Capabilities::Pointer;
        let (session, granted) = portal
            .create_session(None, CreateSessionOptions::default().set_capabilities(caps))
            .await?;
        ensure!(
            granted.contains(caps),
            "grant both keyboard and pointer access to SMKVM"
        );
        let zones = portal
            .zones(&session, Default::default())
            .await?
            .response()?;
        let mut edges = HashMap::new();
        let mut barriers = Vec::new();
        let mut monitors = Vec::new();
        for (i, r) in zones.regions().iter().enumerate() {
            let rect = Rect::new(
                r.x_offset(),
                r.y_offset(),
                r.width().try_into()?,
                r.height().try_into()?,
            );
            ensure!(!rect.is_empty(), "the portal reported an empty screen");
            let mut monitor = Monitor::new(format!("portal-{}", i + 1), rect);
            monitor.primary = rect.contains(Point::new(0, 0));
            monitors.push(monitor);
        }
        for rect in monitors.iter().map(|m| m.local) {
            for (dx, dy) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
                let edge = Edge { rect, dx, dy };
                for line in edge.exposed(&monitors) {
                    let id = BarrierID::new(u32::try_from(barriers.len() + 1)?).unwrap();
                    barriers.push(Barrier::new(id, line));
                    edges.insert(id, edge);
                }
            }
        }
        let response = portal
            .set_pointer_barriers(&session, &barriers, zones.zone_set(), Default::default())
            .await?
            .response()?;
        for id in response.failed_barriers() {
            edges.remove(id);
        }
        ensure!(
            !edges.is_empty(),
            "the compositor refused every screen edge"
        );
        let fd = portal.connect_to_eis(&session, Default::default()).await?;
        let stream = UnixStream::from(fd);
        stream.set_nonblocking(true)?;
        let context = ei::Context::new(stream)?;
        let (connection, events) = context
            .handshake_tokio("SMKVM", ei::handshake::ContextType::Receiver)
            .await?;
        Ok((
            monitors,
            Self {
                portal,
                session,
                edges,
                connection,
                events,
            },
        ))
    }

    pub(super) async fn run(mut self, link: Link, watchdog: &Watchdog) -> Result<()> {
        let result = self.capture(link, watchdog).await;
        // Explicit close also works if another component has a session-bus connection.
        watchdog.set(Some(Instant::now() + STALL))?;
        self.session.close().await?;
        watchdog.set(None)?;
        result
    }

    async fn capture(&mut self, link: Link, watchdog: &Watchdog) -> Result<()> {
        let mut activated = std::pin::pin!(self.portal.receive_activated().await?);
        let mut deactivated = std::pin::pin!(self.portal.receive_deactivated().await?);
        let mut disabled = std::pin::pin!(self.portal.receive_disabled().await?);
        let mut changed = std::pin::pin!(self.portal.receive_zones_changed().await?);
        let mut closed = std::pin::pin!(self.session.receive_closed().await?);
        let mut active = None;
        let mut enabled = false;
        let mut keyboard = false;
        let mut pointer = false;
        // D-Bus and the EIS socket are independent. Pause an early EIS
        // sequence until Activated tells us which edge it belongs to. Ignore
        // the tail of a released sequence, even if another edge is active.
        let mut sequences = HashMap::new();
        let mut last_activation = None;
        let mut waiting_for = None;

        let mut lease = Lease::default();
        let mut pending_until = None;
        let mut motion = Remainder::default();
        let mut wheel = WheelFrame::default();
        let mut tick = tokio::time::interval(POLL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            let mut input = Vec::new();
            tokio::select! {
                biased;
                _ = closed.next() => bail!("desktop closed the input capture session"),
                _ = changed.next() => bail!("monitor geometry changed; restart the server to use the new edges"),
                d = disabled.next() => {
                    d.context("portal signals ended")?;
                    if enabled { bail!("desktop disabled input capture"); }
                }
                d = deactivated.next() => {
                    let d = d.context("portal signals ended")?;
                    if active.is_some_and(|(id, _)| Some(id) == d.activation_id()) {
                        bail!("desktop returned the input locally");
                    }
                }
                a = activated.next() => {
                    let a = a.context("portal activation stream ended")?;
                    let sequence = a.activation_id().context("desktop omitted EIS activation sequence")?;
                    if let Some((early, _)) = waiting_for.take() {
                        ensure!(early == sequence, "EIS and portal activations disagree");
                    }
                    last_activation = Some(sequence);
                    let Some(ActivatedBarrier::Barrier(id)) = a.barrier_id() else { bail!("desktop activated an unknown edge"); };
                    let edge = self.edges.get(&id).context("desktop activated an unregistered edge")?;
                    let p = edge.entry(a.cursor_position().context("desktop omitted cursor position")?);
                    // One physical pixel inside the edge prevents immediate reactivation.
                    pending_until = Some(Instant::now() + FIRST_CROSSING);
                    active = Some((sequence, (p.x - edge.dx, p.y - edge.dy)));
                    motion = Remainder::default();
                    wheel = WheelFrame::default();
                    input.push(Event::PointerAt { x: p.x, y: p.y });
                    input.push(Event::PointerBy { dx: edge.dx, dy: edge.dy });
                }
                _ = tick.tick() => {}
                ev = self.events.next(), if waiting_for.is_none() => {
                    match ev.context("EIS connection closed")?? {
                        EiEvent::SeatAdded(s) => {
                            s.seat.bind_capabilities(DeviceCapability::Pointer | DeviceCapability::Keyboard | DeviceCapability::Scroll | DeviceCapability::Button);
                            self.connection.flush()?;
                        }
                        EiEvent::DeviceResumed(d) => {
                            keyboard |= d.device.has_capability(DeviceCapability::Keyboard);
                            pointer |= d.device.has_capability(DeviceCapability::Pointer)
                                && d.device.has_capability(DeviceCapability::Button)
                                && d.device.has_capability(DeviceCapability::Scroll);
                        }
                        EiEvent::Disconnected(_) | EiEvent::SeatRemoved(_) | EiEvent::DeviceRemoved(_) | EiEvent::DevicePaused(_) => bail!("desktop input device paused or disconnected"),
                        EiEvent::DeviceStartEmulating(s) => {
                            sequences.insert(s.device.device().as_object().id(), s.sequence);
                            if Some(s.sequence) != last_activation {
                                waiting_for = Some((s.sequence, Instant::now() + STALL));
                            }
                        }
                        EiEvent::DeviceStopEmulating(s) => { sequences.remove(&s.device.device().as_object().id()); }
                        ev if active.is_some_and(|(id, _)| ev.device().and_then(|d| sequences.get(&d.device().as_object().id())) == Some(&id)) => {
                            if let Some(event) = translate(ev, &mut motion, &mut wheel)? { input.push(event); }
                        }
                        _ => {}
                    }
                }
            }
            if let Some((_, until)) = waiting_for {
                ensure!(Instant::now() < until, "portal activation never arrived");
            }
            let state = link.update(input).await?;
            let now = Instant::now();
            let mut deadline = lease.deadline(&state, now)?;
            if state.remote {
                pending_until = None;
            } else if state.pending {
                if let Some(at) = pending_until {
                    ensure!(now < at, "edge delay timed out; returning input locally");
                    deadline = deadline.min(at);
                }
            }
            if active.is_some() || enabled || state.ready {
                watchdog.set(Some(deadline))?;
            }
            if !state.remote && !state.pending {
                if let Some((id, fallback)) = active.take() {
                    let (x, y) = state.return_to.unwrap_or(fallback);
                    self.portal
                        .release(
                            &self.session,
                            ReleaseOptions::default()
                                .set_activation_id(id)
                                .set_cursor_position((f64::from(x), f64::from(y))),
                        )
                        .await?;
                }
            }
            let enable = state.ready && keyboard && pointer;
            if enable != enabled {
                if enable {
                    self.portal
                        .enable(&self.session, Default::default())
                        .await?;
                } else {
                    self.portal
                        .disable(&self.session, Default::default())
                        .await?;
                }
                enabled = enable;
            }
            if !enabled {
                watchdog.set(None)?;
            }
        }
    }
}

#[derive(Default)]
struct Remainder(f64, f64);

impl Remainder {
    fn take(&mut self, dx: f32, dy: f32) -> (i32, i32) {
        self.0 += f64::from(dx);
        self.1 += f64::from(dy);
        let whole = (self.0 as i32, self.1 as i32);
        self.0 -= f64::from(whole.0);
        self.1 -= f64::from(whole.1);
        whole
    }
}

#[derive(Default)]
struct WheelFrame {
    smooth: (f32, f32),
    discrete: Option<Scroll>,
    remainder: Remainder,
}

impl WheelFrame {
    fn finish(&mut self) -> Option<Event> {
        let (dx, dy) = std::mem::take(&mut self.smooth);
        // Both representations may describe the same notch in a frame.
        let scroll = self.discrete.take().unwrap_or_else(|| {
            let (dx, dy) = self.remainder.take(dx * 12., -dy * 12.);
            Scroll::new(dx, dy)
        });
        (scroll != Scroll::default()).then_some(Event::Wheel(scroll))
    }
}

fn translate(
    event: EiEvent,
    motion: &mut Remainder,
    wheel: &mut WheelFrame,
) -> Result<Option<Event>> {
    Ok(match event {
        EiEvent::PointerMotion(m) => {
            let (dx, dy) = motion.take(m.dx, m.dy);
            (dx != 0 || dy != 0).then_some(Event::PointerBy { dx, dy })
        }
        EiEvent::KeyboardKey(k) => key_event(
            u16::try_from(k.key).ok().and_then(evdev_to_hid),
            k.state == ei::keyboard::KeyState::Press,
            false,
        )?,
        EiEvent::Button(b) => {
            let button = match b.button {
                0x110 => MouseButton::Left,
                0x111 => MouseButton::Right,
                0x112 => MouseButton::Middle,
                0x113 => MouseButton::Back,
                0x114 => MouseButton::Forward,
                _ => return Ok(None),
            };
            Some(Event::Button {
                button,
                down: b.state == ei::button::ButtonState::Press,
            })
        }
        EiEvent::ScrollDiscrete(s) => {
            wheel.discrete = Some(Scroll::new(s.discrete_dx, -s.discrete_dy));
            None
        }
        EiEvent::ScrollDelta(s) => {
            wheel.smooth.0 += s.dx;
            wheel.smooth.1 += s.dy;
            None
        }
        EiEvent::Frame(_) => wheel.finish(),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn barrier_and_entry_use_logical_zone_coordinates() {
        let edge = Edge {
            rect: Rect::new(-1280, 40, 1280, 720),
            dx: 1,
            dy: 0,
        };
        assert_eq!(edge.line(), (0, 40, 0, 759));
        assert_eq!(edge.entry((0., 490.)), Point::new(-1, 490));
    }

    #[test]
    fn staggered_monitors_keep_the_exposed_parts_of_a_shared_edge() {
        let left = Rect::new(-100, 0, 100, 120);
        let right = Rect::new(0, 10, 200, 100);
        let monitors = [Monitor::new("left", left), Monitor::new("right", right)];
        let edge = Edge {
            rect: left,
            dx: 1,
            dy: 0,
        };
        assert_eq!(edge.exposed(&monitors), [(0, 0, 0, 9), (0, 110, 0, 119)]);
        let seam = Edge {
            rect: right,
            dx: -1,
            dy: 0,
        };
        assert!(seam.exposed(&monitors).is_empty());
    }

    #[test]
    fn high_resolution_motion_and_scroll_are_counted_once() {
        let mut m = Remainder::default();
        assert_eq!(m.take(0.5, -0.5), (0, 0));
        assert_eq!(m.take(0.5, -0.5), (1, -1));
        let mut w = WheelFrame {
            smooth: (0., 10.),
            discrete: Some(Scroll::new(0, -120)),
            ..Default::default()
        };
        assert_eq!(w.finish(), Some(Event::Wheel(Scroll::new(0, -120))));
        assert_eq!(w.finish(), None);
    }
}
