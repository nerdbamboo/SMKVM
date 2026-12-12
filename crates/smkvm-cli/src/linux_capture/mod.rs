//! The desktop owns the physical devices. Request exclusive delivery only for
//! a crossing, and let the existing server decide where every event belongs.
mod portal;
mod x11;

use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use smkvm_core::{Event, Server, Settings};
use smkvm_layout::{DeviceId, Layout, Monitor, Rect};
use smkvm_proto::{Key, MouseButton, Scroll};
use tokio::sync::{mpsc, oneshot};

const STALL: Duration = Duration::from_secs(2);
const FIRST_CROSSING: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(20);
const F12: Key = Key(0x45);

pub struct Request {
    pub events: Vec<Event>,
    pub reply: oneshot::Sender<Decision>,
}

#[derive(Default)]
pub struct Decision {
    pub remote: bool,
    pub ready: bool,
    pub pending: bool,
    pub return_to: Option<(i32, i32)>,
    pub heartbeat_deadline: Option<Instant>,
}

pub struct Link(mpsc::Sender<Request>);

pub fn channel() -> (Link, mpsc::Receiver<Request>) {
    let (tx, rx) = mpsc::channel(1);
    (Link(tx), rx)
}

impl Link {
    async fn update(&self, events: Vec<Event>) -> Result<Decision> {
        let (reply, rx) = oneshot::channel();
        self.0
            .send(Request { events, reply })
            .await
            .context("server stopped")?;
        Ok(rx.await?)
    }
}

// This thread owns no display or input handles. If the desktop API or daemon
// stalls while it can suppress input, process exit closes both the X client
// and the portal's D-Bus/EIS connections. A timer on the same loop could stall too.
struct Watchdog(std_mpsc::Sender<Option<Instant>>);

impl Watchdog {
    fn new() -> Result<Self> {
        let (tx, rx) = std_mpsc::channel();
        std::thread::Builder::new()
            .name("smkvm-input-watchdog".into())
            .spawn(move || {
                let mut deadline: Option<Instant> = None;
                loop {
                    deadline = match deadline {
                        Some(at) => {
                            match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                                Ok(next) => next,
                                Err(std_mpsc::RecvTimeoutError::Disconnected) => return,
                                Err(std_mpsc::RecvTimeoutError::Timeout) => {
                                    // Logging could be the very operation that stalled.
                                    std::process::exit(1);
                                }
                            }
                        }
                        None => match rx.recv() {
                            Ok(at) => at,
                            Err(_) => return,
                        },
                    };
                }
            })?;
        Ok(Self(tx))
    }

    fn set(&self, deadline: Option<Instant>) -> Result<()> {
        self.0.send(deadline).context("input watchdog stopped")
    }
}

struct Lease {
    limit_next_crossing: bool,
    first_until: Option<Instant>,
}

impl Lease {
    fn new(first_crossing_limit: bool) -> Self {
        Self {
            limit_next_crossing: first_crossing_limit,
            first_until: None,
        }
    }

    fn deadline(&mut self, state: &Decision, now: Instant) -> Result<Instant> {
        let mut deadline = now + STALL;
        if state.remote {
            if self.limit_next_crossing {
                self.first_until = Some(now + FIRST_CROSSING);
                self.limit_next_crossing = false;
            }
            if let Some(first) = self.first_until {
                ensure!(
                    now < first,
                    "first crossing reached 15 seconds; returning input locally"
                );
                deadline = deadline.min(first);
            }
            let peer = state
                .heartbeat_deadline
                .context("active client has no heartbeat")?;
            ensure!(
                now < peer,
                "active client heartbeat expired; returning input locally"
            );
            deadline = deadline.min(peer);
        } else {
            self.first_until = None;
        }
        Ok(deadline)
    }
}

pub enum Backend {
    Portal(Box<portal::Portal>),
    X11(Box<x11::Capture>),
}

pub async fn open() -> Result<(Vec<Monitor>, Backend)> {
    let wayland = std::env::var("XDG_SESSION_TYPE").map_or_else(
        |_| std::env::var_os("WAYLAND_DISPLAY").is_some(),
        |kind| kind == "wayland",
    );
    if wayland {
        let (monitors, portal) = portal::Portal::open()
            .await
            .context("opening GNOME InputCapture")?;
        Ok((monitors, Backend::Portal(Box::new(portal))))
    } else {
        let (monitors, capture) = x11::Capture::open()?;
        Ok((monitors, Backend::X11(Box::new(capture))))
    }
}

impl Backend {
    pub async fn run(self, link: Link, first_crossing_limit: bool) -> Result<()> {
        if !first_crossing_limit {
            tracing::info!("the 15-second first crossing limit is disabled");
        }
        let lease = Lease::new(first_crossing_limit);
        let watchdog = Watchdog::new()?;
        match self {
            Self::Portal(portal) => portal.run(link, &watchdog, lease).await,
            Self::X11(capture) => capture.run(link, &watchdog, lease).await,
        }
    }
}

fn key_event(key: Option<Key>, down: bool, repeat: bool) -> Result<Option<Event>> {
    if key == Some(F12) && down {
        bail!("F12 released local input and stopped the Linux server");
    }
    Ok(key.map(|key| Event::Key { key, down, repeat }))
}

/// Verify the same decisions used for a capture, without a display, config,
/// device, identity, clipboard, listener or status file.
pub fn dry_run() -> Result<()> {
    use smkvm_core::Action;
    use smkvm_proto::ServerControl;
    let local = DeviceId::from_bytes([1; 32]);
    let peer = DeviceId::from_bytes([2; 32]);
    let now = Instant::now();
    let mut server = Server::new(
        local,
        "local",
        Layout::new(Default::default()),
        Settings::default(),
    );
    let monitor = || vec![Monitor::new("monitor", Rect::new(0, 0, 100, 100))];
    server.handle(
        Event::ClientMonitors {
            device: local,
            monitors: monitor(),
        },
        now,
    );
    server.handle(
        Event::ClientUp {
            device: peer,
            name: "client".into(),
        },
        now,
    );
    server.handle(
        Event::ClientMonitors {
            device: peer,
            monitors: monitor(),
        },
        now,
    );
    server.handle(Event::PointerAt { x: 99, y: 50 }, now);
    server.handle(Event::PointerBy { dx: 2, dy: 0 }, now);
    ensure!(
        server.active() == peer,
        "no crossing to the synthetic client"
    );
    for (event, expected) in [
        (
            key_event(Some(Key(4)), true, false)?.unwrap(),
            ServerControl::KeyEvent {
                key: Key(4),
                down: true,
                repeat: false,
            },
        ),
        (
            Event::Button {
                button: MouseButton::Left,
                down: true,
            },
            ServerControl::Button {
                button: MouseButton::Left,
                down: true,
            },
        ),
        (
            Event::Wheel(Scroll::new(0, 120)),
            ServerControl::Wheel(Scroll::new(0, 120)),
        ),
    ] {
        ensure!(
            server.handle(event, now).contains(&Action::Send {
                to: peer,
                msg: expected
            }),
            "synthetic event not forwarded"
        );
    }
    let mut lease = Lease::new(true);
    let state = Decision {
        remote: true,
        heartbeat_deadline: Some(now + Duration::from_secs(1)),
        ..Default::default()
    };
    lease.deadline(&state, now)?;
    ensure!(
        lease
            .deadline(&state, now + Duration::from_secs(1))
            .is_err(),
        "heartbeat loss was missed"
    );
    ensure!(
        key_event(Some(F12), true, false).is_err(),
        "emergency key was missed"
    );
    server.handle(Event::ClientDown { device: peer }, now);
    ensure!(
        server.active() == local,
        "disconnect did not recall the cursor"
    );
    println!(
        "PASS: synthetic edge crossing, key, button, wheel, heartbeat expiry, F12 and local recall"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_run() {
        dry_run().unwrap();
    }

    #[test]
    fn heartbeat_cannot_extend_the_first_capture_by_default() {
        let now = Instant::now();
        let mut lease = Lease::new(smkvm_config::Behavior::default().first_crossing_limit);
        let state = Decision {
            remote: true,
            heartbeat_deadline: Some(now + FIRST_CROSSING * 3),
            ..Default::default()
        };
        lease.deadline(&state, now).unwrap();
        assert!(lease.deadline(&state, now + FIRST_CROSSING).is_err());
        lease
            .deadline(&Decision::default(), now + FIRST_CROSSING)
            .unwrap();
        assert!(lease.deadline(&state, now + FIRST_CROSSING * 2).is_ok());
    }

    #[test]
    fn opting_out_keeps_the_stall_and_heartbeat_deadlines() {
        let now = Instant::now();
        let mut lease = Lease::new(false);
        let later = now + FIRST_CROSSING + Duration::from_secs(1);
        let heartbeat = later + STALL + Duration::from_secs(1);
        let state = Decision {
            remote: true,
            heartbeat_deadline: Some(heartbeat),
            ..Default::default()
        };
        lease.deadline(&state, now).unwrap();
        assert_eq!(lease.deadline(&state, later).unwrap(), later + STALL);
        assert_eq!(lease.deadline(&state, later + STALL).unwrap(), heartbeat);
        assert!(lease.deadline(&state, heartbeat).is_err());
    }
}
