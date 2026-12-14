//! GNOME RemoteDesktop grants a sender socket. Keep that grant across TCP
//! reconnects, but never carry a key or a button across a link boundary.
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use ashpd::desktop::{
    remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions},
    PersistMode,
};
use futures_util::StreamExt;
use reis::{
    ei,
    event::{Connection, Device, DeviceCapability as Cap, EiEvent, EiEventConverter, Region},
    handshake::EiHandshaker,
    PendingRequestResult,
};
use rustix::time::{clock_gettime, ClockId};
use smkvm_config::{paths, Config};
use smkvm_input::{keymap::hid_to_evdev, Inject, InputError, Monitors, Result as InputResult};
use smkvm_layout::{Monitor, Point, Rect};
use smkvm_net::{identity::Identity, trust::Peer};
use smkvm_proto::{Key, MouseButton, Scroll};
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::{client, platform::InjectAndReport};

mod clipboard;

fn save_token(path: &Path, token: &str) -> Result<()> {
    // Restore tokens rotate. Replace atomically, including the permissions
    // of any pre-existing file. NamedTempFile is private from creation.
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().context("missing state directory")?)?;
    tmp.write_all(token.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

pub async fn run(
    identity: Identity,
    peer: Peer,
    address: String,
    mut config: Config,
) -> Result<()> {
    let path = paths::state_dir().join("remote-desktop.token");
    let restore = match fs::read_to_string(&path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).context("reading RemoteDesktop restore token"),
    };
    let portal = RemoteDesktop::new()
        .await
        .context("opening RemoteDesktop portal")?;
    ensure!(
        portal.version() >= 2,
        "RemoteDesktop v2 with ConnectToEIS is required"
    );
    let session = Arc::new(portal.create_session(Default::default()).await?);
    let mut closed = std::pin::pin!(session.receive_closed().await?);
    let both = DeviceType::Keyboard | DeviceType::Pointer;
    portal
        .select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(both)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(restore.as_deref()),
        )
        .await?
        .response()?;
    let requested = if config.clipboard.enabled {
        clipboard::request(&portal, &session).await
    } else {
        None
    };
    info!("requesting Wayland keyboard and pointer access through RemoteDesktop");
    let selected = match portal
        .start(&session, None, Default::default())
        .await?
        .response()
    {
        Ok(selected) if selected.devices().contains(both) => selected,
        Ok(_) | Err(ashpd::Error::Response(_)) => {
            // A user declining control must not trigger a systemd restart loop.
            warn!("RemoteDesktop access declined. Restart the client to try again");
            return Ok(());
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(token) = selected.restore_token() {
        save_token(&path, token).context("saving RemoteDesktop restore token")?;
        info!("RemoteDesktop restore token saved");
    } else {
        warn!("no RemoteDesktop restore token. GNOME may prompt at the next login");
    }
    let fd = portal.connect_to_eis(&session, Default::default()).await?;
    let (devices, mut events) = tokio::time::timeout(Duration::from_secs(10), open(fd.into()))
        .await
        .context("waiting for an EIS keyboard and absolute pointer with monitor regions")??;
    info!(count = devices.monitors.len(), "Wayland input ready");
    let clipboard = requested.and_then(|clip| {
        if selected.is_clipboard_enabled() {
            Some(clipboard::start(clip, session.clone(), config.clipboard.max_bytes))
        } else {
            warn!("Wayland clipboard access not granted. For an input-only grant, see docs/linux-client.md");
            None
        }
    });
    config.clipboard.enabled = clipboard.is_some();
    config.transfer.enabled = false;
    let failed = devices.failed.clone();
    let connection = devices.connection.clone();
    let result = tokio::select! {
        biased;
        _ = closed.next() => {
            warn!("RemoteDesktop closed. Restart the client to grant access again");
            Ok(())
        }
        _ = failed.notified() => Err(anyhow::anyhow!("writing to the EIS socket failed")),
        result = monitor(&mut events) => result,
        result = client::reconnect(identity, peer, address, config, client::Backend::Wayland(devices), clipboard) => result,
    };
    smkvm_config::status::Status::remove(&paths::status_file());
    connection.connection().disconnect();
    let _ = connection.flush();
    let _ = session.close().await;
    result
}

// reis 0.7.1's Tokio stream can return Pending without registering a
// waker when a readiness notification yields no complete event (e.g. a
// partial message). Always await readability again after draining the
// socket, both during the handshake and once devices are active.
struct Events {
    socket: AsyncFd<ei::Context>,
    converter: EiEventConverter,
}

impl Events {
    async fn read(socket: &AsyncFd<ei::Context>) -> Result<ei::Event> {
        loop {
            if let Some(event) = socket.get_ref().pending_event() {
                match event {
                    PendingRequestResult::Request(event) => return Ok(event),
                    PendingRequestResult::ParseError(e) => return Err(reis::Error::Parse(e).into()),
                    // A late event for an object already destroyed.
                    PendingRequestResult::InvalidObject(_) => continue,
                }
            }
            let mut ready = socket.readable().await?;
            // Context::read drains through WouldBlock, returning a byte count
            // (possibly zero) or an error, including EOF.
            socket.get_ref().read().context("reading from EIS")?;
            ready.clear_ready();
        }
    }

    async fn sender(socket: UnixStream) -> Result<Self> {
        let socket =
            AsyncFd::with_interest(ei::Context::new(socket)?, tokio::io::Interest::READABLE)?;
        let mut handshake = EiHandshaker::new("SMKVM", ei::handshake::ContextType::Sender);
        loop {
            if let Some(response) = handshake.handle_event(Self::read(&socket).await?)? {
                let converter = EiEventConverter::new(socket.get_ref(), response);
                return Ok(Self { socket, converter });
            }
        }
    }

    async fn next(&mut self) -> Result<EiEvent> {
        loop {
            if let Some(event) = self.converter.next_event() {
                return Ok(event);
            }
            self.converter
                .handle_event(Self::read(&self.socket).await?)?;
        }
    }
}

// Mutter exposes all logical monitors as regions on one shared absolute
// device in an input-only session. No ScreenCast stream or Xwayland needed.
async fn open(socket: UnixStream) -> Result<(Devices, Events)> {
    let mut events = Events::sender(socket).await?;
    let connection = events.converter.connection().clone();
    let mut keyboard = None;
    let mut pointer = None;
    loop {
        match events.next().await? {
            EiEvent::SeatAdded(s) => {
                s.seat.bind_capabilities(
                    Cap::PointerAbsolute | Cap::Keyboard | Cap::Scroll | Cap::Button,
                );
                connection.flush()?;
            }
            EiEvent::DeviceResumed(d) => {
                let device = d.device;
                if device.has_capability(Cap::Keyboard) {
                    keyboard = Some(device.clone());
                }
                if device.has_capability(Cap::PointerAbsolute)
                    && device.has_capability(Cap::Button)
                    && device.has_capability(Cap::Scroll)
                {
                    pointer = Some(device);
                }
                if let (Some(keyboard), Some(pointer)) = (&keyboard, &pointer) {
                    let monitors = monitors(pointer.regions())?;
                    keyboard.device().start_emulating(connection.serial(), 1);
                    if pointer != keyboard {
                        pointer.device().start_emulating(connection.serial(), 1);
                    }
                    connection.flush()?;
                    return Ok((
                        Devices {
                            connection,
                            keyboard: keyboard.clone(),
                            pointer: pointer.clone(),
                            monitors,
                            failed: Arc::new(Notify::new()),
                        },
                        events,
                    ));
                }
            }
            event => check_event(event)?,
        }
    }
}

fn check_event(event: EiEvent) -> Result<()> {
    match event {
        EiEvent::Disconnected(_)
        | EiEvent::SeatRemoved(_)
        | EiEvent::DeviceRemoved(_)
        | EiEvent::DevicePaused(_) => bail!("EIS device paused or disconnected"),
        _ => Ok(()),
    }
}

async fn monitor(events: &mut Events) -> Result<()> {
    loop {
        check_event(events.next().await?)?;
    }
}

fn monitors(regions: &[Region]) -> Result<Vec<Monitor>> {
    ensure!(
        !regions.is_empty(),
        "the EIS pointer has no monitor regions"
    );
    let mut regions: Vec<_> = regions.iter().collect();
    regions.sort_by_key(|r| (r.y, r.x));
    let mut monitors = Vec::new();
    for (i, r) in regions.into_iter().enumerate() {
        let rect = Rect::new(
            r.x.try_into()?,
            r.y.try_into()?,
            r.width.try_into()?,
            r.height.try_into()?,
        );
        ensure!(
            !rect.is_empty()
                && rect.x.checked_add(rect.w).is_some()
                && rect.y.checked_add(rect.h).is_some(),
            "invalid EIS region"
        );
        let mut monitor = Monitor::new(format!("eis-{}", i + 1), rect);
        monitor.scale = r.scale;
        monitor.primary = rect.contains(Point::new(0, 0));
        monitors.push(monitor);
    }
    Ok(monitors)
}

#[derive(Clone)]
pub struct Devices {
    connection: Connection,
    keyboard: Device,
    pointer: Device,
    monitors: Vec<Monitor>,
    failed: Arc<Notify>,
}

impl Devices {
    pub fn injector(&self) -> Box<dyn InjectAndReport> {
        Box::new(Sender {
            devices: self.clone(),
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            wheel: Scroll::default(),
        })
    }

    // An interface may disappear even before the entire device is removed.
    fn interface<T: ei::Interface>(&self, device: &Device) -> InputResult<T> {
        device.interface().ok_or_else(|| {
            self.failed.notify_one();
            InputError::Display("EIS interface removed".into())
        })
    }

    fn frame(&self, device: &Device) {
        let now = clock_gettime(ClockId::Monotonic);
        let us = now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1_000;
        device.device().frame(self.connection.serial(), us);
    }
}

struct Sender {
    devices: Devices,
    // The core forwards even repeated downs. EI accepts only transitions,
    // and Wayland applications repeat locally while a key remains pressed.
    keys: BTreeSet<Key>,
    buttons: BTreeSet<MouseButton>,
    wheel: Scroll,
}

impl Monitors for Sender {
    fn monitors(&mut self) -> InputResult<Vec<Monitor>> {
        Ok(self.devices.monitors.clone())
    }
}

fn button_code(button: MouseButton) -> InputResult<u32> {
    Ok(match button {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
        MouseButton::Back => 0x113,
        MouseButton::Forward => 0x114,
        MouseButton::Other(_) => return Err(InputError::UnmappedButton(button)),
    })
}

// Mutter truncates partial discrete notches. Retain the fraction for the
// next frame and invert Y (SMKVM positive is up, EI positive is down).
fn discrete(remainder: &mut Scroll, scroll: Scroll) -> Scroll {
    fn axis(rest: &mut i32, delta: i32) -> i32 {
        let sum = rest.saturating_add(delta);
        *rest = sum % Scroll::NOTCH;
        sum - *rest
    }
    Scroll::new(
        axis(&mut remainder.dx, scroll.dx),
        -axis(&mut remainder.dy, scroll.dy),
    )
}

impl Inject for Sender {
    fn move_to(&mut self, x: i32, y: i32) -> InputResult<()> {
        let d = &self.devices;
        if !d
            .monitors
            .iter()
            .any(|m| m.local.contains(Point::new(x, y)))
        {
            return Err(InputError::Display("outside the EIS desktop".into()));
        }
        // A real absolute motion on Enter also wakes the compositor cursor.
        d.interface::<ei::PointerAbsolute>(&d.pointer)?
            .motion_absolute(x as f32, y as f32);
        d.frame(&d.pointer);
        Ok(())
    }

    fn button(&mut self, button: MouseButton, down: bool) -> InputResult<()> {
        use ei::button::ButtonState::{Press, Released};
        let code = button_code(button)?;
        let changed = if down {
            self.buttons.insert(button)
        } else {
            self.buttons.remove(&button)
        };
        if changed {
            let d = &self.devices;
            d.interface::<ei::Button>(&d.pointer)?
                .button(code, if down { Press } else { Released });
            d.frame(&d.pointer);
        }
        Ok(())
    }

    fn wheel(&mut self, scroll: Scroll) -> InputResult<()> {
        let s = discrete(&mut self.wheel, scroll);
        if s != Scroll::default() {
            let d = &self.devices;
            d.interface::<ei::Scroll>(&d.pointer)?
                .scroll_discrete(s.dx, s.dy);
            d.frame(&d.pointer);
        }
        Ok(())
    }

    fn key(&mut self, key: Key, down: bool) -> InputResult<()> {
        use ei::keyboard::KeyState::{Press, Released};
        let code = hid_to_evdev(key).ok_or(InputError::UnmappedKey(key.0))?;
        let changed = if down {
            self.keys.insert(key)
        } else {
            self.keys.remove(&key)
        };
        if changed {
            let d = &self.devices;
            d.interface::<ei::Keyboard>(&d.keyboard)?
                .key(code.into(), if down { Press } else { Released });
            d.frame(&d.keyboard);
        }
        Ok(())
    }

    fn flush(&mut self) -> InputResult<()> {
        self.devices.connection.flush().map_err(|e| {
            self.devices.failed.notify_one();
            InputError::Display(e.to_string())
        })
    }

    fn hide_cursor(&mut self) -> InputResult<()> {
        // Leave visibility to GNOME. Never strand the local pointer offscreen.
        self.wheel = Scroll::default();
        Ok(())
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        // Leave and disconnect normally release via Tracked. Also cover a
        // cancelled network future, e.g. an interrupted write during shutdown.
        for key in self.keys.clone() {
            let _ = self.key(key, false);
        }
        for button in self.buttons.clone() {
            let _ = self.button(button, false);
        }
        let _ = self.flush();
    }
}

#[cfg(test)]
mod tests;
