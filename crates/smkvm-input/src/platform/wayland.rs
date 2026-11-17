//! Injecting input into a Wayland session, and reading its monitors.
//!
//! Wayland gives no client the run of another's input, so there is no XTEST
//! to reach for. What it offers instead is the remote-desktop portal: the
//! desktop asks the person once whether this program may drive the keyboard
//! and pointer, and on a yes hands over a libei connection to its compositor.
//! The portal also hands back a token that lets the next start skip the
//! question, which is what makes this usable from a login item.
//!
//! The portal and libei are both conversations that need answering -- libei
//! pings, pauses and resumes devices, replaces them when the monitors change
//! -- so they live on a thread of their own with its own small runtime.
//! [`Inject`] calls only queue a command for it, which keeps the cost of a
//! pointer movement a channel send.
//!
//! The compositor's absolute pointer describes the desktop as regions, one
//! per monitor, in the same logical coordinates the session uses; those are
//! this machine's screens. Their names come from GNOME's display
//! configuration, so a monitor keeps the connector name it has in GNOME's own
//! settings. Elsewhere the regions are reported unnamed.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ashpd::desktop::remote_desktop::{
    ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode};
use ashpd::zbus::zvariant::OwnedValue;
use reis::{ei, PendingRequestResult};
use smkvm_layout::{Monitor, Rect};
use smkvm_proto::{Key, MouseButton, Scroll};
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::keymap::hid_to_evdev;
use crate::{Inject, InputError, Monitors, Parked, Result};

/// Linux's numbers for the pointer buttons, which is what libei carries.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

/// How long to wait for the compositor to offer its devices once connected.
///
/// They arrive within milliseconds; this only bounds how long a compositor
/// that never offers them can hold up the start.
const DEVICES_WITHIN: Duration = Duration::from_secs(5);

/// The interfaces this client speaks, all at their first version.
const INTERFACES: &[&str] = &[
    "ei_callback",
    "ei_connection",
    "ei_seat",
    "ei_device",
    "ei_pingpong",
    "ei_keyboard",
    "ei_pointer",
    "ei_pointer_absolute",
    "ei_button",
    "ei_scroll",
];

fn err(e: impl std::fmt::Display) -> InputError {
    InputError::Display(e.to_string())
}

/// Is this process in a Wayland session?
pub fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland")
}

enum Command {
    Move(f32, f32),
    Button(u32, bool),
    Scroll(i32, i32),
    Key(u32, bool),
}

/// What the input thread knows that the rest of the program asks about.
#[derive(Default)]
struct Shared {
    monitors: Vec<Monitor>,
    /// Why the connection to the compositor ended, once it has.
    gone: Option<String>,
}

pub struct WaylandInput {
    commands: mpsc::UnboundedSender<Command>,
    shared: Arc<Mutex<Shared>>,
    /// Where this program last put the pointer. Wayland will not say where
    /// the pointer is, so this is the only position there is to go back to.
    last: Option<(i32, i32)>,
    parked: Parked,
}

impl WaylandInput {
    /// Ask the desktop for the keyboard and pointer, and connect.
    ///
    /// `token` is where the portal's permission is kept between starts. With
    /// no usable token there the desktop shows its dialog, and this waits for
    /// the person to answer it.
    pub fn open(token: PathBuf) -> Result<Self> {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (commands, rx) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("wayland-input".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = ready_tx.send(Err(err(e)));
                        return;
                    }
                };
                runtime.block_on(run(token, rx, thread_shared, ready_tx));
            })
            .map_err(err)?;
        ready_rx
            .recv()
            .map_err(|_| err("the Wayland input thread ended before it was ready"))??;
        Ok(Self {
            commands,
            shared,
            last: None,
            parked: Parked::default(),
        })
    }

    fn send(&self, command: Command) -> Result<()> {
        if self.commands.send(command).is_err() {
            let why = self
                .shared
                .lock()
                .ok()
                .and_then(|s| s.gone.clone())
                .unwrap_or_else(|| "the connection to the compositor has ended".into());
            return Err(err(why));
        }
        Ok(())
    }

    /// The bottom-right corner of the desktop, out of the way.
    fn corner(&self) -> Option<(i32, i32)> {
        let shared = self.shared.lock().ok()?;
        shared
            .monitors
            .iter()
            .max_by_key(|m| (m.local.right(), m.local.bottom()))
            .map(|m| (m.local.right() - 1, m.local.bottom() - 1))
    }

    fn place(&mut self, x: i32, y: i32) -> Result<()> {
        self.send(Command::Move(x as f32, y as f32))?;
        self.last = Some((x, y));
        Ok(())
    }
}

fn button_code(button: MouseButton) -> Result<u32> {
    Ok(match button {
        MouseButton::Left => BTN_LEFT,
        MouseButton::Middle => BTN_MIDDLE,
        MouseButton::Right => BTN_RIGHT,
        MouseButton::Back => BTN_SIDE,
        MouseButton::Forward => BTN_EXTRA,
        MouseButton::Other(_) => return Err(InputError::UnmappedButton(button)),
    })
}

impl Inject for WaylandInput {
    fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        self.parked.placed();
        self.place(x, y)
    }

    fn button(&mut self, button: MouseButton, down: bool) -> Result<()> {
        self.send(Command::Button(button_code(button)?, down))
    }

    fn wheel(&mut self, scroll: Scroll) -> Result<()> {
        // libei counts wheel notches in the same 120ths as the wire, but
        // points the vertical axis the other way: positive is down.
        let limit = 64 * Scroll::NOTCH;
        self.send(Command::Scroll(
            scroll.dx.clamp(-limit, limit),
            -scroll.dy.clamp(-limit, limit),
        ))
    }

    fn key(&mut self, key: Key, down: bool) -> Result<()> {
        let code = hid_to_evdev(key).ok_or(InputError::UnmappedKey(key.0))?;
        self.send(Command::Key(u32::from(code), down))
    }

    fn flush(&mut self) -> Result<()> {
        // Every command is framed and sent by the input thread as soon as it
        // has drained what is queued; there is nothing held back here.
        Ok(())
    }

    fn hide_cursor(&mut self) -> Result<()> {
        // A Wayland client cannot hide the pointer of a session it is not
        // drawing, so it is parked in the corner instead -- moved, never
        // confined, so the person's own mouse brings it straight back.
        let (Some(from), Some(corner)) = (self.last, self.corner()) else {
            return Ok(());
        };
        if !self.parked.park(from) {
            return Ok(());
        }
        if let Err(e) = self.place(corner.0, corner.1) {
            self.parked.placed();
            return Err(e);
        }
        Ok(())
    }

    fn show_cursor(&mut self) -> Result<()> {
        let Some((x, y)) = self.parked.restore() else {
            return Ok(());
        };
        self.place(x, y)
    }

    fn lost(&self) -> Option<String> {
        let said = self.shared.lock().ok().and_then(|s| s.gone.clone());
        // A thread that panicked never said why it ended; its end of the
        // channel going is how that shows.
        said.or_else(|| {
            self.commands
                .is_closed()
                .then(|| "the Wayland input thread has stopped".to_owned())
        })
    }
}

impl Monitors for WaylandInput {
    fn monitors(&mut self) -> Result<Vec<Monitor>> {
        let shared = self.shared.lock().map_err(err)?;
        if let Some(why) = &shared.gone {
            return Err(err(why));
        }
        Ok(shared.monitors.clone())
    }
}

/// One device the compositor offered.
#[derive(Default)]
struct Device {
    interfaces: HashMap<String, reis::Object>,
    regions: Vec<(i32, i32, i32, i32, f32)>,
    done: bool,
    resumed: bool,
    emulating: bool,
    /// Something was sent since the last frame.
    dirty: bool,
    /// When it was offered, counted; a later one replaces an earlier.
    order: u64,
}

impl Device {
    fn interface<T: reis::Interface>(&self) -> Option<T> {
        self.interfaces.get(T::NAME)?.clone().downcast()
    }

    fn has(&self, name: &str) -> bool {
        self.interfaces.contains_key(name)
    }
}

struct Ei {
    context: AsyncFd<ei::Context>,
    serial: u32,
    sequence: u32,
    seats: HashMap<ei::Seat, u64>,
    devices: HashMap<ei::Device, Device>,
    offered: u64,
    names: Vec<NamedMonitor>,
}

impl Ei {
    fn ctx(&self) -> &ei::Context {
        self.context.get_ref()
    }

    /// The device that has `interface`, the most recently offered first,
    /// since a replacement is offered before the old one is withdrawn.
    fn with(&self, interface: &str) -> Option<&ei::Device> {
        self.devices
            .iter()
            .filter(|(_, d)| d.done && d.has(interface))
            .max_by_key(|(_, d)| d.order)
            .map(|(dev, _)| dev)
    }

    /// Answer everything the compositor has sent. Returns why the connection
    /// ended, if it has.
    fn dispatch(&mut self) -> Option<String> {
        while let Some(result) = self.ctx().pending_event() {
            let event = match result {
                PendingRequestResult::Request(event) => event,
                PendingRequestResult::ParseError(e) => {
                    return Some(format!("the compositor sent something unreadable: {e}"))
                }
                PendingRequestResult::InvalidObject(_) => continue,
            };
            match event {
                ei::Event::Handshake(handshake, event) => match event {
                    ei::handshake::Event::HandshakeVersion { .. } => {
                        handshake.handshake_version(1);
                        handshake.name("smkvm");
                        handshake.context_type(ei::handshake::ContextType::Sender);
                        for interface in INTERFACES {
                            handshake.interface_version(interface, 1);
                        }
                        handshake.finish();
                    }
                    ei::handshake::Event::Connection { serial, .. } => self.serial = serial,
                    _ => {}
                },
                ei::Event::Connection(_, event) => match event {
                    ei::connection::Event::Seat { seat } => {
                        self.seats.insert(seat, 0);
                    }
                    ei::connection::Event::Ping { ping } => ping.done(0),
                    ei::connection::Event::Disconnected {
                        reason,
                        explanation,
                        ..
                    } => {
                        return Some(format!(
                            "the compositor ended the connection ({reason:?}{})",
                            explanation.map(|e| format!(": {e}")).unwrap_or_default()
                        ))
                    }
                    _ => {}
                },
                ei::Event::Seat(seat, event) => match event {
                    ei::seat::Event::Capability { mask, .. } => {
                        *self.seats.entry(seat).or_default() |= mask;
                    }
                    ei::seat::Event::Done => {
                        let all = self.seats.get(&seat).copied().unwrap_or(0);
                        seat.bind(all);
                    }
                    ei::seat::Event::Device { device } => {
                        self.offered += 1;
                        let order = self.offered;
                        self.devices.insert(
                            device,
                            Device {
                                order,
                                ..Device::default()
                            },
                        );
                    }
                    _ => {}
                },
                ei::Event::Device(device, event) => {
                    let Some(d) = self.devices.get_mut(&device) else {
                        continue;
                    };
                    match event {
                        ei::device::Event::Interface { object } => {
                            d.interfaces.insert(object.interface().to_owned(), object);
                        }
                        ei::device::Event::Region {
                            offset_x,
                            offset_y,
                            width,
                            hight,
                            scale,
                        } => d.regions.push((
                            offset_x as i32,
                            offset_y as i32,
                            width as i32,
                            hight as i32,
                            scale,
                        )),
                        ei::device::Event::Done => d.done = true,
                        ei::device::Event::Resumed { serial } => {
                            self.serial = serial;
                            d.resumed = true;
                            if !d.emulating {
                                device.start_emulating(serial, self.sequence);
                                self.sequence = self.sequence.wrapping_add(1);
                                d.emulating = true;
                            }
                        }
                        ei::device::Event::Paused { serial } => {
                            self.serial = serial;
                            d.resumed = false;
                            d.emulating = false;
                        }
                        ei::device::Event::Destroyed { serial } => {
                            self.serial = serial;
                            self.devices.remove(&device);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// This machine's screens, as the absolute pointer describes them.
    fn monitors(&self) -> Vec<Monitor> {
        let Some(device) = self.with("ei_pointer_absolute") else {
            return Vec::new();
        };
        let mut regions = self.devices[device].regions.clone();
        regions.sort_by_key(|r| (r.1, r.0));
        regions
            .iter()
            .enumerate()
            .map(|(i, &(x, y, w, h, scale))| {
                let named = self.names.iter().find(|n| (n.x, n.y) == (x, y));
                Monitor {
                    id: named
                        .map(|n| n.connector.clone())
                        .unwrap_or_else(|| format!("region-{i}"))
                        .into(),
                    local: Rect::new(x, y, w, h),
                    scale: named.map(|n| n.scale).unwrap_or(scale),
                    primary: named.map(|n| n.primary).unwrap_or(i == 0),
                    label: None,
                }
            })
            .collect()
    }

    /// Clamp a position into the region holding it, or the nearest one:
    /// the compositor ignores motion that falls outside every region.
    fn clamp(&self, device: &ei::Device, x: f32, y: f32) -> (f32, f32) {
        let regions = &self.devices[device].regions;
        let inside = |&&(rx, ry, w, h, _): &&(i32, i32, i32, i32, f32)| {
            x >= rx as f32 && x < (rx + w) as f32 && y >= ry as f32 && y < (ry + h) as f32
        };
        if regions.iter().any(|r| inside(&r)) {
            return (x, y);
        }
        let mut best = (x, y);
        let mut best_distance = f32::MAX;
        for &(rx, ry, w, h, _) in regions {
            let cx = x.clamp(rx as f32, (rx + w - 1) as f32);
            let cy = y.clamp(ry as f32, (ry + h - 1) as f32);
            let distance = (cx - x).powi(2) + (cy - y).powi(2);
            if distance < best_distance {
                best = (cx, cy);
                best_distance = distance;
            }
        }
        best
    }

    fn apply(&mut self, command: Command) {
        let interface = match command {
            Command::Move(..) => "ei_pointer_absolute",
            Command::Button(..) => "ei_button",
            Command::Scroll(..) => "ei_scroll",
            Command::Key(..) => "ei_keyboard",
        };
        // Buttons and wheel go with the absolute pointer when it has them, so
        // they land where it was put.
        let device = match command {
            Command::Button(..) | Command::Scroll(..) => self
                .with("ei_pointer_absolute")
                .filter(|d| self.devices[*d].has(interface))
                .or_else(|| self.with(interface)),
            _ => self.with(interface),
        };
        let Some(device) = device.cloned() else {
            debug!(interface, "no device for this yet; dropped");
            return;
        };
        let d = &self.devices[&device];
        if !d.emulating {
            debug!(interface, "the device is paused; dropped");
            return;
        }
        match command {
            Command::Move(x, y) => {
                let (x, y) = self.clamp(&device, x, y);
                if let Some(p) = d.interface::<ei::PointerAbsolute>() {
                    p.motion_absolute(x, y);
                }
            }
            Command::Button(code, down) => {
                if let Some(b) = d.interface::<ei::Button>() {
                    b.button(
                        code,
                        if down {
                            ei::button::ButtonState::Press
                        } else {
                            ei::button::ButtonState::Released
                        },
                    );
                }
            }
            Command::Scroll(dx, dy) => {
                if let Some(s) = d.interface::<ei::Scroll>() {
                    s.scroll_discrete(dx, dy);
                }
            }
            Command::Key(code, down) => {
                if let Some(k) = d.interface::<ei::Keyboard>() {
                    k.key(
                        code,
                        if down {
                            ei::keyboard::KeyState::Press
                        } else {
                            ei::keyboard::KeyState::Released
                        },
                    );
                }
            }
        }
        if let Some(d) = self.devices.get_mut(&device) {
            d.dirty = true;
        }
    }

    /// Close every frame that has something in it.
    fn frame(&mut self) {
        let now = monotonic_us();
        let serial = self.serial;
        for (device, d) in self.devices.iter_mut() {
            if d.dirty {
                device.frame(serial, now);
                d.dirty = false;
            }
        }
    }

    fn ready(&self) -> bool {
        let usable = |interface| {
            self.with(interface)
                .is_some_and(|d| self.devices[d].emulating)
        };
        usable("ei_pointer_absolute") && usable("ei_keyboard")
    }
}

fn monotonic_us() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1_000
}

async fn run(
    token: PathBuf,
    mut commands: mpsc::UnboundedReceiver<Command>,
    shared: Arc<Mutex<Shared>>,
    ready: std::sync::mpsc::Sender<Result<()>>,
) {
    let (portal, session, context) = match connect(&token).await {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let names = match display_names().await {
        Ok(names) => names,
        Err(e) => {
            debug!("no display names from GNOME, so screens are numbered: {e}");
            Vec::new()
        }
    };
    let context = match AsyncFd::new(context) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(err(e)));
            return;
        }
    };
    let mut ei = Ei {
        context,
        serial: 0,
        sequence: 1,
        seats: HashMap::new(),
        devices: HashMap::new(),
        offered: 0,
        names,
    };
    let _ = ei.ctx().handshake();
    let _ = ei.ctx().flush();

    let mut ready = Some(ready);
    let deadline = tokio::time::sleep(DEVICES_WITHIN);
    tokio::pin!(deadline);
    let gone = loop {
        tokio::select! {
            taken = take_in(&ei.context) => {
                if let Err(why) = taken {
                    break why;
                }
                if let Some(why) = ei.dispatch() {
                    break why;
                }
                let _ = ei.ctx().flush();
                let monitors = ei.monitors();
                if let Ok(mut s) = shared.lock() {
                    s.monitors = monitors;
                }
                if ei.ready() {
                    if let Some(ready) = ready.take() {
                        info!("Wayland: driving the keyboard and pointer through the desktop portal");
                        let _ = ready.send(Ok(()));
                    }
                }
            }
            command = commands.recv() => {
                let Some(command) = command else {
                    // The injector was dropped: this session is over.
                    break String::new();
                };
                ei.apply(command);
                while let Ok(command) = commands.try_recv() {
                    ei.apply(command);
                }
                ei.frame();
                if let Err(e) = ei.ctx().flush() {
                    break format!("the connection to the compositor failed: {e}");
                }
            }
            _ = &mut deadline, if ready.is_some() => {
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Err(err(
                        "the desktop granted access but offered no absolute pointer and keyboard",
                    )));
                }
                break String::new();
            }
        }
    };
    if !gone.is_empty() {
        warn!("Wayland input: {gone}");
        if let Ok(mut s) = shared.lock() {
            s.gone = Some(gone.clone());
        }
    }
    if let Some(ready) = ready.take() {
        let _ = ready.send(Err(err(gone)));
    }
    let _ = session.close().await;
    drop(portal);
}

/// Wait for the compositor to say something, and take in all it has said.
///
/// `read` keeps reading until the socket would block, and reports that as
/// success rather than as `WouldBlock`: a successful read is the moment the
/// socket is empty, and the moment to wait on it again. Left marked
/// readable, the next wait returned at once, for ever, and the input thread
/// spent a whole core asking an empty socket for more. A hang-up is not
/// hidden by this: once seen it stays readable, and the next read says so.
async fn take_in(context: &AsyncFd<ei::Context>) -> std::result::Result<(), String> {
    let mut guard = context.readable().await.map_err(|e| e.to_string())?;
    match guard.get_inner().read() {
        // `WouldBlock` is the same news, should a later `reis` say it that way.
        Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => {
            Err(format!("the connection to the compositor failed: {e}"))
        }
        _ => {
            guard.clear_ready();
            Ok(())
        }
    }
}

/// Open a remote-desktop session and the libei connection inside it.
async fn connect(
    token: &PathBuf,
) -> Result<(
    RemoteDesktop,
    ashpd::desktop::Session<RemoteDesktop>,
    ei::Context,
)> {
    // A bus connection of this thread's own. Left to itself ashpd shares one
    // across the process, made on whichever runtime asked first -- and that
    // runtime ends with its thread when an injector is dropped. The shared
    // connection could still send but never heard a reply, so the injector
    // made when the link came back waited on the portal for ever.
    let bus = ashpd::zbus::Connection::session()
        .await
        .map_err(|e| err(format!("reaching the session bus: {e}")))?;
    let portal = RemoteDesktop::with_connection(bus).await.map_err(|e| {
        err(format!(
            "the desktop has no remote-desktop portal, so input cannot be injected: {e}"
        ))
    })?;
    let session = portal
        .create_session(CreateSessionOptions::default())
        .await
        .map_err(err)?;
    let saved = std::fs::read_to_string(token)
        .ok()
        .map(|t| t.trim().to_owned());
    if saved.is_none() {
        info!(
            "Wayland: asking the desktop for permission to drive the keyboard and pointer; \
             answer the dialog on this machine's screen"
        );
    }
    portal
        .select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(saved.as_deref()),
        )
        .await
        .map_err(err)?;
    let selected = portal
        .start(&session, None, StartOptions::default())
        .await
        .map_err(err)?
        .response()
        .map_err(|e| {
            err(format!(
                "the desktop did not grant control of the keyboard and pointer: {e}"
            ))
        })?;
    // Each start spends the token it was given and hands out a new one.
    if let Some(new) = selected.restore_token() {
        if let Some(dir) = token.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(token, new) {
            warn!("could not keep the desktop's permission, so it will ask again next time: {e}");
        }
    }
    let fd = portal
        .connect_to_eis(&session, ConnectToEISOptions::default())
        .await
        .map_err(|e| {
            err(format!(
                "the desktop cannot hand over input through libei (GNOME 46 or later is needed): {e}"
            ))
        })?;
    let context = ei::Context::new(std::os::unix::net::UnixStream::from(fd)).map_err(err)?;
    Ok((portal, session, context))
}

/// A monitor's name and place as GNOME's display configuration has it.
struct NamedMonitor {
    connector: String,
    x: i32,
    y: i32,
    scale: f32,
    primary: bool,
}

type MonitorSpec = (String, String, String, String);
type Mode = (
    String,
    i32,
    i32,
    f64,
    f64,
    Vec<f64>,
    HashMap<String, OwnedValue>,
);
type Physical = (MonitorSpec, Vec<Mode>, HashMap<String, OwnedValue>);
type Logical = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<MonitorSpec>,
    HashMap<String, OwnedValue>,
);

/// The connector names of the session's monitors, from Mutter.
async fn display_names() -> std::result::Result<Vec<NamedMonitor>, ashpd::zbus::Error> {
    let bus = ashpd::zbus::Connection::session().await?;
    let reply = bus
        .call_method(
            Some("org.gnome.Mutter.DisplayConfig"),
            "/org/gnome/Mutter/DisplayConfig",
            Some("org.gnome.Mutter.DisplayConfig"),
            "GetCurrentState",
            &(),
        )
        .await?;
    let (_serial, _physical, logical, _props): (
        u32,
        Vec<Physical>,
        Vec<Logical>,
        HashMap<String, OwnedValue>,
    ) = reply.body().deserialize()?;
    Ok(logical
        .into_iter()
        .filter_map(|(x, y, scale, _transform, primary, specs, _)| {
            let connector = specs.into_iter().next()?.0;
            Some(NamedMonitor {
                connector,
                x,
                y,
                scale: scale as f32,
                primary,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;

    /// A connection as the compositor's end would see it: `ours` is what this
    /// program reads, `theirs` what the compositor writes into.
    fn connection() -> (AsyncFd<ei::Context>, UnixStream) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let context = ei::Context::new(ours).unwrap();
        (AsyncFd::new(context).unwrap(), theirs)
    }

    /// An injector, and the end of its channel the input thread would hold.
    fn injector(gone: Option<&str>) -> (WaylandInput, mpsc::UnboundedReceiver<Command>) {
        let (commands, thread_end) = mpsc::unbounded_channel();
        let input = WaylandInput {
            commands,
            shared: Arc::new(Mutex::new(Shared {
                monitors: Vec::new(),
                gone: gone.map(str::to_owned),
            })),
            last: None,
            parked: Parked::default(),
        };
        (input, thread_end)
    }

    #[test]
    fn an_injector_whose_compositor_hung_up_says_it_is_lost() {
        // The desktop's portal crashed and GNOME ended every session it held;
        // the client went on handing commands to a connection that was gone.
        let why = "the compositor ended the connection (Disconnected)";
        let (input, _thread) = injector(Some(why));
        assert_eq!(input.lost().as_deref(), Some(why));
    }

    #[test]
    fn an_injector_whose_thread_stopped_unannounced_is_lost_too() {
        // A thread that panics never gets as far as saying why it ended.
        let (input, thread) = injector(None);
        drop(thread);
        assert!(input.lost().is_some());
    }

    #[test]
    fn an_injector_still_connected_is_not_lost() {
        let (input, _thread) = injector(None);
        assert_eq!(input.lost(), None);
    }

    #[tokio::test]
    async fn an_emptied_socket_is_waited_on_rather_than_read_again() {
        // Once everything the compositor sent has been taken in, the next
        // look must wait for it to send more. It once returned at once,
        // for ever: the input thread spent a whole core reading nothing.
        let (context, mut theirs) = connection();
        theirs.write_all(&[0; 16]).unwrap();
        take_in(&context).await.unwrap();

        let next = tokio::time::timeout(Duration::from_millis(100), take_in(&context)).await;
        assert!(
            next.is_err(),
            "with nothing more sent, there is nothing to take in"
        );
    }

    #[tokio::test]
    async fn a_hang_up_after_the_last_message_still_ends_the_wait() {
        // Waiting until the compositor says more must not mean waiting on a
        // compositor that has gone: its hanging up is news too.
        let (context, mut theirs) = connection();
        theirs.write_all(&[0; 16]).unwrap();
        drop(theirs);
        take_in(&context).await.unwrap();

        let next = tokio::time::timeout(Duration::from_secs(1), take_in(&context)).await;
        assert!(
            matches!(next, Ok(Err(_))),
            "the hang-up is reported, not waited through"
        );
    }
}
