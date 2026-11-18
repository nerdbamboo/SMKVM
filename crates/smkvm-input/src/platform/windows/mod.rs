//! Injecting input into Windows, and reading its displays.
//!
//! Keys are sent as scan codes rather than virtual keys, so the key that
//! arrives is the key at that physical position whatever layout the machine
//! has loaded. Virtual keys would be translated through the active layout and
//! two machines with different ones would disagree about what was pressed.

#![allow(unsafe_code)]

use smkvm_layout::{Monitor, Rect};
use smkvm_proto::{Key, MouseButton, Scroll};
use windows::Win32::Foundation::{BOOL, LPARAM, POINT, RECT, TRUE};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, DISPLAY_DEVICEW,
    DISPLAY_DEVICE_ACTIVE, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::Accessibility::MOUSEKEYS;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_NUMLOCK};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SystemParametersInfoW, EDD_GET_DEVICE_INTERFACE_NAME, MKF_AVAILABLE,
    MKF_MOUSEKEYSON, MKF_REPLACENUMBERS, MONITORINFOF_PRIMARY, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_MOUSEPRESENT, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SPIF_SENDCHANGE,
    SPI_GETMOUSEKEYS, SPI_SETMOUSEKEYS, XBUTTON1, XBUTTON2,
};

use crate::keymap::hid_to_scancode;
use crate::{Inject, InputError, Monitors, Parked, Result};

pub mod capture;
pub mod desktop;
pub mod privilege;

/// Stamped on every event this process injects.
///
/// The server's hook sees everything the system delivers, including what this
/// very process sent. Without a marker it would treat its own injections as
/// fresh input and feed them round again.
pub const INJECTED_MARKER: usize = 0x534D_4B56; // "SMKV"

/// Is this event one we sent?
pub fn is_ours(extra_info: usize) -> bool {
    extra_info == INJECTED_MARKER
}

/// The rectangle covering every display.
fn virtual_desktop() -> Rect {
    // SAFETY: reading system metrics takes no pointers and cannot fail.
    unsafe {
        Rect::new(
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

pub struct WindowsInput {
    /// Scroll finer than one notch, kept until it adds up to one.
    wheel_remainder: (i32, i32),
    /// Where the pointer was before it was moved out of the way.
    parked: Parked,
    /// The MouseKeys setting as it was before this forced the pointer to be
    /// drawn, kept so it can be put back. `None` while nothing is forced.
    mouse_keys_before: Option<MOUSEKEYS>,
}

impl Default for WindowsInput {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsInput {
    pub fn new() -> Self {
        Self {
            wheel_remainder: (0, 0),
            parked: Parked::default(),
            mouse_keys_before: None,
        }
    }

    /// Make Windows draw the pointer on a machine that has no mouse.
    ///
    /// Windows hides the pointer altogether when no mouse is attached --
    /// `GetCursorInfo` reports it hidden with no cursor handle at all, and
    /// injected motion moves an invisible point. A machine driven only from
    /// another machine has exactly no mouse. The one thing that persuades
    /// Windows a mouse is present is the MouseKeys accessibility setting,
    /// which is what Barrier did too, so it is switched on while the cursor
    /// is here and put back the moment it leaves.
    ///
    /// MouseKeys lets the number pad steer the pointer, which would eat the
    /// digits typed there. Which state of Num Lock it steers in is a flag,
    /// so it is set to the state Num Lock is *not* in right now: the digits
    /// keep typing, and steering needs a Num Lock press nobody makes.
    fn force_pointer_drawn(&mut self) {
        if self.mouse_keys_before.is_some() {
            return;
        }
        // SAFETY: a plain query of a system metric.
        if unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } != 0 {
            return;
        }
        let Some(before) = mouse_keys() else {
            return;
        };
        let mut wanted = before;
        wanted.dwFlags |= MKF_AVAILABLE | MKF_MOUSEKEYSON;
        // SAFETY: reading a key's toggle state takes no pointers.
        let num_lock_on = unsafe { GetKeyState(VK_NUMLOCK.0 as i32) } & 1 != 0;
        if num_lock_on {
            wanted.dwFlags &= !MKF_REPLACENUMBERS;
        } else {
            wanted.dwFlags |= MKF_REPLACENUMBERS;
        }
        if set_mouse_keys(&wanted) {
            self.mouse_keys_before = Some(before);
        }
    }

    /// Put the MouseKeys setting back as it was found.
    fn release_pointer_forcing(&mut self) {
        if let Some(before) = self.mouse_keys_before.take() {
            set_mouse_keys(&before);
        }
    }

    fn send(&self, inputs: &[INPUT]) -> Result<()> {
        // SAFETY: the slice is valid for the call and the size matches the
        // struct the API expects.
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            return Err(InputError::Display(
                "the system refused the input, which usually means a window of \
                 higher privilege has the foreground"
                    .into(),
            ));
        }
        Ok(())
    }

    fn mouse(&self, dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
        // The field is unsigned, but a wheel delta is signed and travels in
        // its bits, which is what the API expects.
        let data = data as u32;
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: INJECTED_MARKER,
                },
            },
        }
    }
}

impl WindowsInput {
    /// Put the pointer at a desktop position, without touching the record of
    /// where it is owed back to.
    ///
    /// Injected rather than set with `SetCursorPos`, so it carries
    /// [`INJECTED_MARKER`] and the capture hook knows not to read this
    /// program's own placements back as though the person had moved the mouse.
    fn place(&self, x: i32, y: i32) -> Result<()> {
        let desk = virtual_desktop();
        if desk.w <= 1 || desk.h <= 1 {
            return Err(InputError::Display("no usable display".into()));
        }
        // Absolute mouse positions are given as a fraction of the virtual
        // desktop, scaled to 16 bits, rather than in pixels.
        let nx = ((x - desk.x) as i64 * 65535) / (desk.w - 1) as i64;
        let ny = ((y - desk.y) as i64 * 65535) / (desk.h - 1) as i64;
        let input = self.mouse(
            nx.clamp(0, 65535) as i32,
            ny.clamp(0, 65535) as i32,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        );
        self.send(&[input])
    }
}

impl Inject for WindowsInput {
    fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        self.place(x, y)?;
        // Being told where the pointer goes settles any debt from parking it:
        // putting it back afterwards would undo the position just asked for.
        self.parked.placed();
        Ok(())
    }

    fn button(&mut self, button: MouseButton, down: bool) -> Result<()> {
        let (flags, data) = match (button, down) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, i32::from(XBUTTON1)),
            (MouseButton::Back, false) => (MOUSEEVENTF_XUP, i32::from(XBUTTON1)),
            (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, i32::from(XBUTTON2)),
            (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, i32::from(XBUTTON2)),
            // Windows names only five buttons; anything further has nowhere to
            // go, and pressing the wrong one is worse than pressing none.
            (MouseButton::Other(_), _) => return Err(InputError::UnmappedButton(button)),
        };
        let input = self.mouse(0, 0, data, flags);
        self.send(&[input])
    }

    fn wheel(&mut self, scroll: Scroll) -> Result<()> {
        // Windows measures wheel motion in the same units the protocol does,
        // one notch being 120, so whole notches pass straight through and only
        // the remainder needs carrying.
        let dx = self.wheel_remainder.0.saturating_add(scroll.dx);
        let dy = self.wheel_remainder.1.saturating_add(scroll.dy);
        let (whole_x, whole_y) = (dx / Scroll::NOTCH, dy / Scroll::NOTCH);
        self.wheel_remainder = (dx % Scroll::NOTCH, dy % Scroll::NOTCH);

        let mut inputs = Vec::new();
        if whole_y != 0 {
            inputs.push(self.mouse(0, 0, whole_y * Scroll::NOTCH, MOUSEEVENTF_WHEEL));
        }
        if whole_x != 0 {
            inputs.push(self.mouse(0, 0, whole_x * Scroll::NOTCH, MOUSEEVENTF_HWHEEL));
        }
        if inputs.is_empty() {
            return Ok(());
        }
        self.send(&inputs)
    }

    fn key(&mut self, key: Key, down: bool) -> Result<()> {
        let scan = hid_to_scancode(key).ok_or(InputError::UnmappedKey(key.0))?;
        let mut flags = KEYEVENTF_SCANCODE;
        if scan & 0xFF00 == 0xE000 {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: scan & 0x00FF,
                    dwFlags: KEYBD_EVENT_FLAGS(flags.0),
                    time: 0,
                    dwExtraInfo: INJECTED_MARKER,
                },
            },
        };
        self.send(&[input])
    }

    fn flush(&mut self) -> Result<()> {
        // SendInput has already delivered; there is nothing held back.
        Ok(())
    }

    fn move_by(&mut self, dx: i32, dy: i32) -> Result<()> {
        // Without MOUSEEVENTF_ABSOLUTE the counts arrive as a mouse's would:
        // raw input reports them unchanged, which is what a game reads, and
        // the pointer itself moves by them through this machine's own speed
        // and acceleration settings.
        let input = self.mouse(dx, dy, 0, MOUSEEVENTF_MOVE);
        self.send(&[input])?;
        self.parked.placed();
        Ok(())
    }

    fn pointer_held(&mut self) -> bool {
        held::by_foreground()
    }

    fn pointer_position(&mut self) -> Option<(i32, i32)> {
        cursor_position().ok()
    }

    fn hide_cursor(&mut self) -> Result<()> {
        // Windows offers no way to hide the pointer for the whole desktop from
        // outside the application drawing it, so it goes to the very corner
        // instead of sitting in the middle of whatever is being read.
        //
        // It is deliberately not confined there. Confining it added nothing --
        // the hook already swallows movement while the cursor belongs to
        // another machine, so the pointer does not drift anyway -- and it
        // could strand someone with no pointer at all if the far machine
        // turned out not to take the cursor. Parking is recoverable; a cage is
        // not.
        //
        // Recoverable in two senses, and the weaker one is the one that
        // actually holds. `parked` keeps the position this was taken from so
        // [`Inject::show_cursor`] can put it back -- but that putting back is
        // an injection like any other and can be refused, so it is a courtesy,
        // not a guarantee. The guarantee is the one that matters: nothing here
        // takes the pointer away from the person. It has been moved, not
        // caged, so their own mouse brings it back whatever this program
        // manages to do.
        // The pointer is about to be on another machine; a number pad here
        // should type digits again whatever Num Lock does meanwhile.
        self.release_pointer_forcing();
        let desk = virtual_desktop();
        if desk.is_empty() {
            return Ok(());
        }
        if !self.parked.park(cursor_position()?) {
            return Ok(());
        }
        let corner = (desk.right() - 1, desk.bottom() - 1);
        if let Err(e) = self.place(corner.0, corner.1) {
            // Nothing was moved, so nothing is owed back.
            self.parked.placed();
            return Err(e);
        }
        Ok(())
    }

    fn show_cursor(&mut self) -> Result<()> {
        // Only the parking is undone, because on Windows that is all a
        // different process can undo.
        //
        // The tempting extra is `ShowCursor(TRUE)` to force a pointer some
        // other program hid. It does not work, and it fails quietly, which is
        // worse. Measured on a machine whose pointer another KVM program was
        // holding hidden:
        //
        //   * Called plainly, it counts up this thread's own queue -- the
        //     first call returned 0, then 1, 2, 3, 4 -- and the desktop's
        //     cursor never appeared. The display count belongs to a thread
        //     input queue, not to the screen.
        //   * Attached to the shell's queue with `AttachThreadInput`, the
        //     first call returned -1, so that queue really was at -2 and the
        //     other program really had driven it there. Raising it to 0 still
        //     left the cursor hidden, because the program holding it down goes
        //     on holding it down.
        //
        // So the loop everyone writes -- `while ShowCursor(TRUE) < 0 {}` --
        // would exit immediately having achieved nothing, and report success.
        // A pointer hidden by another program is that program's to show, and
        // the answer is to close it.
        self.force_pointer_drawn();
        let Some((x, y)) = self.parked.restore() else {
            return Ok(());
        };
        self.place(x, y)
    }
}

impl Drop for WindowsInput {
    fn drop(&mut self) {
        self.release_pointer_forcing();
    }
}

/// The MouseKeys setting as it stands, or `None` if Windows will not say.
fn mouse_keys() -> Option<MOUSEKEYS> {
    let mut keys = MOUSEKEYS {
        cbSize: std::mem::size_of::<MOUSEKEYS>() as u32,
        ..Default::default()
    };
    // SAFETY: `keys` is correctly sized and lives for the call.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETMOUSEKEYS,
            keys.cbSize,
            Some(&mut keys as *mut MOUSEKEYS as *mut _),
            Default::default(),
        )
    };
    ok.is_ok().then_some(keys)
}

fn set_mouse_keys(keys: &MOUSEKEYS) -> bool {
    let mut keys = *keys;
    keys.cbSize = std::mem::size_of::<MOUSEKEYS>() as u32;
    // SAFETY: as above; the setting is broadcast so the shell picks it up.
    unsafe {
        SystemParametersInfoW(
            SPI_SETMOUSEKEYS,
            keys.cbSize,
            Some(&mut keys as *mut MOUSEKEYS as *mut _),
            SPIF_SENDCHANGE,
        )
    }
    .is_ok()
}

/// Collects displays during enumeration.
struct Collector {
    monitors: Vec<Monitor>,
}

unsafe extern "system" fn collect(
    handle: HMONITOR,
    _dc: HDC,
    _clip: *mut RECT,
    data: LPARAM,
) -> BOOL {
    // SAFETY: `data` is the pointer handed to EnumDisplayMonitors below, which
    // outlives the enumeration.
    let collector = unsafe { &mut *(data.0 as *mut Collector) };

    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: `info` is correctly sized and lives for the call.
    let ok = unsafe { GetMonitorInfoW(handle, &mut info.monitorInfo as *mut _) };
    if !ok.as_bool() {
        return TRUE;
    }

    let r = info.monitorInfo.rcMonitor;
    let adapter = String::from_utf16_lossy(&info.szDevice)
        .trim_end_matches('\0')
        .to_string();
    collector.monitors.push(Monitor {
        id: stable_id(&info.szDevice).unwrap_or(adapter).into(),
        local: Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top),
        scale: 1.0,
        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        label: None,
    });
    TRUE
}

impl Monitors for WindowsInput {
    fn monitors(&mut self) -> Result<Vec<Monitor>> {
        let mut collector = Collector {
            monitors: Vec::new(),
        };
        // SAFETY: the callback matches the expected signature and the pointer
        // stays valid for the duration of the call.
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(collect),
                LPARAM(&mut collector as *mut Collector as isize),
            );
        }
        if collector.monitors.is_empty() {
            let desk = virtual_desktop();
            collector.monitors.push(Monitor {
                id: "display-0".into(),
                local: desk,
                scale: 1.0,
                primary: true,
                label: None,
            });
        }
        Ok(collector.monitors)
    }
}

/// A name for a monitor that survives being unplugged and plugged back in.
///
/// The obvious name, `\\.\DISPLAY3`, is a slot number: it depends on the order
/// displays were detected and shifts when one is added or removed. Placements
/// are keyed on this, so using it would quietly move a monitor's position on
/// the global desktop whenever Windows renumbered it.
///
/// The device interface path contains the monitor's own hardware identity and
/// the port it is on, so it stays put.
///
/// It is asked of the output, which can list monitors it is not showing --
/// see [`crate::output`] -- so every one is asked for and the one shown is
/// named.
fn stable_id(adapter: &[u16; 32]) -> Option<String> {
    // An output lists a handful at most; the bound only keeps a misbehaving
    // driver from making this go on for ever.
    const MOST: u32 = 16;
    let mut listed = Vec::new();
    for index in 0..MOST {
        let mut device = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: both arguments are correctly sized and live for the call.
        let ok = unsafe {
            EnumDisplayDevicesW(
                windows::core::PCWSTR(adapter.as_ptr()),
                index,
                &mut device,
                EDD_GET_DEVICE_INTERFACE_NAME,
            )
        };
        if !ok.as_bool() {
            break;
        }
        let id = String::from_utf16_lossy(&device.DeviceID);
        listed.push((
            (device.StateFlags & DISPLAY_DEVICE_ACTIVE) != 0,
            id.trim_end_matches('\0').trim().to_string(),
        ));
    }
    let listed: Vec<(bool, &str)> = listed
        .iter()
        .map(|(active, id)| (*active, id.as_str()))
        .collect();
    crate::output::shown(&listed).map(str::to_string)
}

/// Would an injection land right now?
///
/// Asked by sending a mouse movement of nothing at all -- carrying this
/// program's marker, so the capture hook lets it through -- and seeing whether
/// the system takes it. It is refused in exactly the situations that refuse
/// everything else: a window of higher privilege in front, or the input
/// desktop being one this process is not on. Nothing moves either way.
pub fn can_inject() -> bool {
    let probe = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: INJECTED_MARKER,
            },
        },
    };
    // SAFETY: the slice is valid for the call and the size matches the
    // struct the API expects.
    unsafe { SendInput(&[probe], std::mem::size_of::<INPUT>() as i32) == 1 }
}

/// Whether an application has taken hold of the pointer.
///
/// Two signs, either enough. The pointer confined to less than the whole
/// desktop: a game in full screen does that, and so does one that keeps the
/// pointer in its window. Or the pointer hidden inside a window in front that
/// fills its monitor: a game that steers by the mouse's motion hides it and
/// puts it back in the middle every frame. A pointer hidden over an ordinary
/// window is someone typing with "hide pointer while typing" on, and does
/// not count; nor does one hidden outside the window in front, which is a
/// program drawing its own pointer over some other screen; nor one Windows
/// suppressed after touch or pen input, nor any on a machine with no mouse,
/// where hidden is simply how Windows leaves the pointer. The rectangles are
/// weighed in [`crate::hold::hidden_pointer_held`]. A window's own rectangle
/// is taken from the compositor, since the one Windows reports includes
/// invisible borders that make a maximized window look larger than its
/// monitor.
mod held {
    use smkvm_layout::{Point, Rect};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClipCursor, GetCursorInfo, GetDesktopWindow, GetForegroundWindow, GetShellWindow,
        GetSystemMetrics, GetWindowRect, CURSORINFO, SM_MOUSEPRESENT,
    };

    use super::virtual_desktop;
    use crate::hold::hidden_pointer_held;

    fn rect(r: RECT) -> Rect {
        Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top)
    }

    pub(super) fn by_foreground() -> bool {
        confined() || hidden_over_full_screen()
    }

    fn confined() -> bool {
        let mut clip = RECT::default();
        // SAFETY: `clip` is a valid out-parameter.
        if unsafe { GetClipCursor(&mut clip) }.is_err() {
            return false;
        }
        let desk = virtual_desktop();
        if desk.is_empty() {
            return false;
        }
        clip.left > desk.x
            || clip.top > desk.y
            || clip.right < desk.right()
            || clip.bottom < desk.bottom()
    }

    fn hidden_over_full_screen() -> bool {
        let mut cursor = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `cursor` is a valid out-parameter with its size filled in.
        if unsafe { GetCursorInfo(&mut cursor) }.is_err() {
            return false;
        }
        // Hidden means no flag at all: CURSOR_SUPPRESSED is touch or pen.
        if cursor.flags.0 != 0 {
            return false;
        }
        // SAFETY: a plain query of a system metric.
        if unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } == 0 {
            return false;
        }
        let pointer = Point::new(cursor.ptScreenPos.x, cursor.ptScreenPos.y);
        // SAFETY: plain queries of window handles and their rectangles.
        unsafe {
            let window = GetForegroundWindow();
            if window.is_invalid() || window == GetDesktopWindow() || window == GetShellWindow() {
                return false;
            }
            let mut drawn = RECT::default();
            let framed = DwmGetWindowAttribute(
                window,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut drawn as *mut RECT as *mut _,
                std::mem::size_of::<RECT>() as u32,
            );
            if framed.is_err() && GetWindowRect(window, &mut drawn).is_err() {
                return false;
            }
            let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONULL);
            if monitor.is_invalid() {
                return false;
            }
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                return false;
            }
            hidden_pointer_held(rect(drawn), rect(info.rcMonitor), pointer)
        }
    }
}

/// Ask Windows for this process's coordinates in real pixels on every
/// monitor.
///
/// Without it a process is "DPI unaware", and on a machine whose monitors
/// are scaled differently -- a laptop panel at 150% beside AR glasses at
/// 100% -- Windows scales every rectangle and position it hands over by one
/// factor while absolute injection is measured against the real desktop. The
/// two disagree, and the pointer stops short of the edges of the screen it
/// was sent to. Must be called before anything asks about displays; asking
/// twice, or after a manifest has already said so, fails harmlessly.
pub fn declare_dpi_aware() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    // SAFETY: takes a constant and changes only this process's awareness.
    if let Err(e) =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
    {
        tracing::debug!("could not declare per-monitor DPI awareness: {e}");
    }
}

/// Where the pointer is now, in desktop coordinates.
pub fn cursor_position() -> Result<(i32, i32)> {
    let mut point = POINT::default();
    // SAFETY: `point` is a valid out-parameter for the call.
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point)
            .map_err(|e| InputError::Display(e.to_string()))?;
    }
    Ok((point.x, point.y))
}
