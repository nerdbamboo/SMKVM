# Notes for whoever works on this next

What a new session needs that is not already written down. The design reasoning
is in the commit messages — `git log` reads as the record of why things are the
way they are, and is worth reading before changing any of it. This file covers
only the things that live outside the code: what is still broken, and the traps
that have already cost time.

The particulars of one installation — which machines, which accounts, which
addresses — are deliberately not here. Keep them in `docs/local/`, which is
ignored by git.

## Where it stands

Working, on real hardware: pairing, the encrypted link, input capture and
injection, a four-monitor arrangement across three machines, reconnection. The
cursor crosses between all four screens.

Written and tested without hardware, **not yet run on real machines**
(everything from `feat/clipboard-status` onwards):

- The clipboard travels over the link. The exchange is a state machine in
  `smkvm-core::exchange` with the server as hub; the daemon glue is
  `smkvm-cli/src/clipboard.rs`. Text, HTML, PNG and file lists, fetched one
  128 KiB chunk at a time only when something pastes. The X11 side has an
  Xvfb test end to end; the Windows side compiles and its pieces are the
  ones that were already tested, but the owner-and-render path has not been
  exercised on a Windows machine.
- The daemon writes `status.toml` (both roles), with every machine's screens
  where the daemon has them and which machine has the cursor. The GUI draws
  machines the configuration does not place, dashed, and dragging one pins
  it. `smkvm status` prints the report.
- The server re-reads `smkvm.toml` when it changes, so arranging screens in
  the GUI is felt within two seconds. Network and name changes still need a
  restart, and the log says so.
- Heartbeats both ways (`network.heartbeat_ms`, three misses), the same
  machine connecting again replaces its old session, and each side states
  its protocol version first (`PROTO_VERSION` is now 2). **Every machine
  must be updated together**: an old build is refused with a message naming
  the version.
- `smkvm init`, `smkvm run`, `smkvm status`; a second daemon refuses to start
  beside a live report; the log rolls over at 4 MiB.

Written and tested without hardware since the last run on the real machines
(everything from `feat/drag-drop` onwards):

- **Dragging files between screens.** The cursor leaving with the button
  held is looked into: a window of ours is stood under the pointer, the
  pointer nudged so the dragging application notices it, the file list read
  from what it offers, and the button released on its behalf so its drag
  ends there with nothing moved. On Windows that is an OLE drop target
  (`smkvm-clipboard::platform::windows_drag`); on X11 an XDND target
  (`DndCatcher` in `platform/x11.rs`, with an Xvfb test that plays the
  dragging application). The files are then offered exactly as a copy would
  be, with the manifest kept by the offerer since nothing put it on a
  clipboard, and a `Bulk::Dragging` notice goes through the server to the
  machine the cursor arrived on, which pulls the files at once into
  `transfer.directory`, puts their list on its clipboard, and on Windows
  starts a native drag (`DoDragDrop` with a shell data object) so letting
  go drops them where the pointer is. `PROTO_VERSION` is 3.
- **A refused injection is reported and acted on.** When Windows will not
  take injected input -- a window running as administrator in front, or the
  secure desktop -- the client now notices (every refusal, and a look twice
  a second), says which program is in the way and what to do, and suspends
  so the server takes the cursor home; it resumes the moment a probe
  injection lands again. `SuspendReason::Elevated` names the case.
- **`smkvm service install|uninstall|start|stop|status`.** Windows: a
  scheduled task named `SMKVM` in the desktop session, "run with highest
  privileges", `smkvm run` at logon, restarted on failure; registering it
  needs an administrator prompt, and `--user` names the account sitting at
  the desk when it is not the one registering. The principal is registered
  by SID, looked up in the profile list when the name cannot be resolved (a
  cloud or domain account with no line to its directory fails the name
  lookup with 0x80070534 although it logs in fine). The action runs through
  `conhost.exe --headless`, so nothing appears at logon: the console window
  the first version put up got closed by the person, which killed the
  daemon (the task's last result reads 0xC000013A). The action says `run
  --unattended`: a task's process has a console, headless or not, and stderr
  looks like a terminal from inside it, so without the flag the log went to
  a console nobody could see while the file stopped at the last hand-started
  run. Linux: a login item in
  `~/.config/autostart/`, since a systemd user service does not reliably see
  the display. `start` and `stop` go by the status report's pid only when
  that process is still alive, so stopping and starting again within the
  report's 15 s does not get refused; `stop` also ends a daemon that was
  started by hand. `stop` on a server ends the hooks and gives the keyboard
  back, so it is the recovery command too.
- **The daemon says at startup how far its input reaches.** On Windows a
  daemon at an ordinary integrity level works everywhere except a window
  running as administrator, where `SendInput` returns zero and the capture
  hook stops being called, both without a word from the system. The first
  lines of the log now say which of the two it is, so the limit is readable
  on the day of installation rather than the first time a PowerShell is
  clicked. `platform::report_rank` says it; `privilege::our_level` reads it.
- **A client tells the server when its displays change.** It used to say
  once, on connecting, so a screen added later was never reached and one
  taken away went on being sent the cursor. It now looks twice a second and
  reports a change once it has held still for two seconds
  (`DISPLAYS_SETTLE`); its log says `this machine's displays changed;
  telling the server` with the rectangles, and on connecting what it told.
  Only the client changed. Where the server puts a screen nobody has placed
  is the next problem, below.

## Running on Windows

**Anything started over ssh lands in session 0 and cannot see or touch the real
desktop.** It will appear to run and do nothing. The daemon has to be started
in the interactive session — a scheduled task with an interactive principal, or
a shortcut the person runs. Session 0 is also why `smkvm monitors` over ssh
reports a display that is not the one on the desk.

A task has no console, so a failure reported only by returning it goes nowhere.
This is why every error is also logged, and why the log lives in
`%LOCALAPPDATA%\smkvm\smkvm.log` rather than on stderr.

Build for Windows from Linux:

```
cargo xwin build --release --target x86_64-pc-windows-msvc -p smkvm-cli -p smkvm-gui
```

**The server swallows the keyboard and mouse while the cursor is on another
machine.** A fault there can leave the person unable to use their own computer.
Stopping the server process always recovers it, because the hooks go when the
process does. Keep a way to do that from another machine within reach, and say
so before doing anything that might strand them.

**A pointer another program has hidden or caged is that program's.** The
invisible pointer that cost the most time was a leftover Barrier client, still
retrying a server that had stopped answering, holding the pointer confined
(`ClipCursor`) to one pixel — the same corner SMKVM parks at, which is why it
looked like ours. `GetClipCursor` proved it; SMKVM calls `ClipCursor` nowhere,
and `ShowCursor(TRUE)` cannot undo another process's hide (measured; see the
comment in `smkvm-input/src/platform/windows/mod.rs`). If a pointer is
invisible, look for other KVM software first.

## What is still wrong

Everything on `main` has run on the real machines: input, the clipboard in
both directions including images, and files pasted both ways. Each fault
found there was pinned with a test that failed first; the commit messages
say what each one was. What remains:

- **Dragging has not run on the real machines.** What to watch, in the log
  on the machine the drag left: `files picked up from a drag` means the
  catcher worked; nothing at all after `the cursor left` with the button
  held means the dragging application never noticed our window (on
  Windows, look at whether `DragEnter` needs the window activated; on X11,
  whether the toolkit sends `XdndEnter` on an XTEST motion). On the machine
  it arrived on: `the cursor arrived carrying files; fetching them` then
  `the files have all arrived`, then either `dropping the files where the
  pointer is` or `...are on the clipboard; paste to place them`. Two
  things known to be imperfect: the destination presses the button on
  arrival before it knows a drag is coming, so the window under the pointer
  may begin a selection of its own until `DoDragDrop` takes the capture; and
  an X11 destination makes no native drop -- the files land and are on the
  clipboard, and that is all.
- **An elevated window in front stops the client, by design of Windows.**
  UIPI refuses injected input to a process of higher integrity, so a
  PowerShell run as administrator on a client freezes the pointer there
  until the foreground changes. The client now says so and hands the cursor
  back; the cure is to run the client's scheduled task with "run with
  highest privileges" so it outranks everything it has to type into.
- **A paste of files blocks the pasting application until they arrive.**
  Explorer or Nautilus asks for the list and gets it only once every file
  is on disk, so a large paste looks hung for the duration. `transfer.max_bytes`
  bounds the wait; the fix is Windows' virtual-file form
  (`CFSTR_FILEDESCRIPTOR`), which lets Explorer show its own progress.
- **The pointer on a machine with no mouse relies on MouseKeys.** Windows
  hides the pointer outright when no mouse is attached; the client switches
  the MouseKeys accessibility setting on while the cursor is there, which is
  the only thing that makes Windows draw it (Barrier did the same). It is put
  back when the cursor leaves. While on, the number pad steers the pointer
  in whichever Num Lock state it was *not* in when the cursor arrived, so
  toggling Num Lock while there makes the digits move the pointer.
- **The X11 owner thread blocks on the network.** Serving a paste calls
  `Fetch::fetch`, which waits on the far machine, and a replacement offer is
  taken up only once it returns. Ownership now continues across the
  replacement and stale clears are recognised, so nothing is lost -- but a
  slow fetch still delays the next offer. The Windows side has the same shape
  inside `WM_RENDERFORMAT`.
- **The GUI on a client shows only that client.** A client's status report
  carries no desk -- `monitor = []` even for its own screens -- so the desk
  view is complete only on the server. Either the server sends the desk to
  its clients or the GUI reads the server's report over the link.
- **Under Wayland the clipboard and dragging still go through Xwayland.**
  Input goes through the portal, but `smkvm-clipboard` has no Wayland
  backend: it sees the clipboard only as Xwayland mirrors it, and the drag
  catcher is an X11 window. The portal's own `Clipboard` interface is the way
  forward. Untested on the real machines.
- **A Windows client on the service build announces copies nobody made.**
  That build (`smkvm service install --system`, on `origin/main` from late
  September) fails every paste that has to fetch. Its log has the service
  hearing the worker's request in the same millisecond the worker gives
  up, 2.5 s after the paste began -- `a paste waited on the service ...
  waited_ms=2508`, then `asking the far machine` and `paste N came back with
  nobody waiting for it` -- so the far machine answers at once and nobody
  is listening. Each failure promises the formats again, the reader takes
  that re-promise for a copy made on the desktop, and the machine announces
  it. On the desk it was found on, that was 899 announcements in ten days,
  49 of them with the cursor on that machine, and each replaced the other
  machines' clipboards with something nobody could fetch: a paste stalled
  and came back empty. Clipboard sharing is off on that machine
  (`[clipboard] enabled = false`) until both halves are fixed.
- **The Windows clipboard in this tree takes its own offer for a copy.**
  `ours` is set on taking the clipboard and cleared by the first notice,
  but one take produces several, and each later one throws away the offer
  and its cache. `origin/main` asks `GetClipboardOwner` instead (20aeb60);
  a server built from this tree still has it.
- **A Windows client on the service build still sits on a dead link.**
  `origin/main`'s `client.rs` has the silence check described under the
  traps below, so after the server restarts without closing its links that
  client waits on its old one until its service is restarted.
- **A client's silence is counted against its own heartbeat, not the
  server's.** It gives up after three of *its* `network.heartbeat_ms`, while
  the server pings at *its* own; nothing in the handshake carries the
  number. Set it the same on every machine (all are 3000 now), or a client
  set lower than its server drops and reconnects whenever things are quiet.
- **Every reconnect while the server is away makes a new portal session.** A
  Wayland client builds its injector before it connects, so while the server
  is off it starts and ends a remote-desktop session at each retry -- up to
  every ten seconds -- and GNOME's indicator for it comes and goes. Keeping
  the injector across sessions, and rebuilding it only once it is lost,
  would stop that.
- **GNOME's own "stop" for remote control does not stick.** It ends the
  session the same way the portal crashing did, and the client makes a new
  one from the saved permission within a second. To stop smkvm driving the
  machine, stop smkvm.
- **`smkvm service stop` on Linux is not the polite request it says it is.**
  It sends SIGTERM, but the daemon stops in order only on SIGINT, so it dies
  where it stands and leaves its report to go stale. `kill -INT` with the
  pid from `status.toml` stops it properly.
- **Log lines print `DeviceId` as thirty-two decimal bytes.** Hex, or the
  machine's name, would make the clipboard lines readable.
- **Screens nobody placed follow a fixed one only on a machine that has
  one.** A screen placed by hand or by the configuration is fixed; the rest
  are placed by `Layout::auto_place`. On a machine with a fixed screen here,
  the rest go beside it -- the primary first -- at the scale it is shown at,
  and are placed again on every report and every change of configuration
  (`Layout::refollow`), so a virtual screen that moves, stands upright or
  comes and goes is put where it now belongs, and its machine's screens
  that are not here do not keep it out of their place. Three things to know.
  A machine with nothing fixed keeps the old rule -- beside the first placed
  sibling, at full size, kept for good -- because remaking its placements
  when every origin shifts at once would send it to the far edge of the
  desk. A spot that overlaps another machine's screen still sends the screen
  to the right of everything, now with a warning naming it (`a screen's
  place beside its siblings is taken`): a grid wider than the space beside
  the fixed screen ends there. And dragging any screen of a machine in the
  GUI writes every screen of it into the configuration, which fixes them all
  and stops them following; take their entries out again to undo that.
- **The server reads its own displays once, at startup.** Clients now
  report a change; a change to the server's own screens still needs a
  restart.
- **A program that draws its own pointer can still pass for a game.** A
  Windows client takes the pointer to be held -- and the server then sends
  it the mouse's motion rather than positions, and keeps the cursor there
  until it is let go -- when the pointer is confined, or hidden inside a
  window in front that fills its monitor. A program that hides the system
  pointer to draw its own over one screen, as one mirroring screens into a
  headset does, used to pass for a game whenever any window in front filled
  any screen; now the hidden pointer has to be inside that window. What is
  left is the window in front filling the very screen the program hides the
  pointer on -- a video or a browser in full screen there. What would
  settle it is the program saying that the pointer is hidden on its behalf.

## Traps that have already cost time

**A Linux login can come back as Wayland.** On Ubuntu with the NVIDIA driver,
GDM chooses between Xorg and Wayland at every boot, and a driver or kernel
update was enough to flip it. Under Wayland `$DISPLAY` is Xwayland: XTEST is
accepted and the cursor "arrives" in the log, but the pointer on the screen
never moves. So a Wayland session is driven through the remote-desktop portal
and libei instead (`smkvm-input::platform::wayland`), chosen when
`WAYLAND_DISPLAY` or `XDG_SESSION_TYPE` says so; the X11 backend refuses an
Xwayland display outright, since reaching it means the environment lied. The
portal asks once and the answer is kept in `portal-token` beside the log;
deleting that file makes it ask again. Two consequences of a flip remain.
Monitor names differ between the two -- Mutter uses the kernel's connector
names (`DP-1`, `DP-2`), the NVIDIA X driver its own (`DP-0`, `DP-2`) -- so the
server's arrangement has to be redone for the screens it no longer recognises.
And GNOME keys its own monitor settings (`~/.config/monitors.xml`) by the same
names, so refresh rates and positions set in one session are not found in the
other.

**A machine nobody is using can still change the clipboard.** Every platform
has had a way to report the clipboard this program put there as somebody
copying -- the X11 SelectionClear echo, the Windows flag above, the service
build above -- and the exchange carried each to every machine. A client now
leaves alone an offer that arrives once the cursor has been on it for more
than two seconds (`Input::CursorHere` in `smkvm-core::exchange`): the keyboard
the person would have copied with is typing there. The log says `a copy
announced by another machine was left alone`. Two things keep that from
splitting the desk: a drag notice claims its offer however late the offer
came (`Input::Carried`), and an offer left alone once is left alone when it
comes again -- which it does when the link comes back, crossing this
machine's own copy on its way to the hub. What it costs: a copy made on
another machine by anything but the shared keyboard -- its own mouse or
keyboard, a program, a phone's clipboard landing there -- does not reach a
client the person is at; and an offer the client already held from
elsewhere can be pasted afterwards only in the formats it had already
fetched, since the hub has moved on. The server is not told where the
cursor is, so as the hub it still takes and passes on every offer: its own
clipboard and the other clients' are not protected. Telling it would protect
every machine, at the same price.

**`reis` reports an emptied socket as success.** `ei::Context::read` reads
until the socket would block and returns `Ok`, never `WouldBlock`. Clearing
readiness only on `WouldBlock` -- the usual shape -- meant it was never
cleared, and the Wayland input thread spun on a whole core for as long as the
session lasted. It is cleared after every successful read now; a hang-up is
still seen, because tokio never clears the closed bit.

**A timeout started afresh on every pass of a `select!` never runs out.** The
client's "nothing heard for 9 s" was `timeout(silence, incoming.recv())`
beside a 500 ms look for blockage, so it was restarted twice a second. An idle
client sends nothing, so when the server rebooted without closing its links
both clients sat on dead ones for hours and the server listened to nobody. The
silence now counts from the last thing heard (`next_step` in `client.rs`, with
tests on a paused clock). Any wait that has to outlast the loop around it
needs its deadline kept outside the loop.

**ashpd shares one D-Bus connection, and it belongs to the runtime that made
it.** `RemoteDesktop::new()` goes through a connection cached for the whole
process; ours was made on the injector thread's own runtime, which ends when
the injector is dropped. The connection could still send but never heard a
reply, so the injector a reconnect made waited on the portal for ever. Each
injector makes its own connection now (`RemoteDesktop::with_connection`).

**The portal can go away under a running session.** `xdg-desktop-portal-gnome`
crashed once (SIGSEGV), and GNOME ended every remote-desktop session it held;
the client went on handing commands to a connection that was gone. The
injector says so (`Inject::lost`), and the client ends the session so the next
one makes a new injector. `systemctl --user restart xdg-desktop-portal-gnome`
reproduces it.

**Check that a string replacement applied.** Editing by search-and-replace and
not verifying cost several rounds twice. The worst instance: a log line in
`cross_to` was written up in a commit message but never actually landed in the
file, so crossings appeared never to happen. Hours went into chasing a phantom
in the geometry while the real fault was elsewhere entirely. `git log -S` will
tell you whether a line was ever really there. Assert after every edit.

**Do not clear a log before reading it.** The deploy sequence cleared the log and
restarted, so every reading was of a fresh file and the evidence from the last
test was gone. This is what made the phantom above so persistent.

**`scp` fails while the binary is running.** Windows locks it. Stop the daemon
first, and check the hash on both ends afterwards — a stale binary produces
behaviour that matches no source you can read.

**Windows makes its own firewall rules**, and when the prompt goes unanswered it
makes *Block* ones, which beat any Allow. The port looked open from inside and
was unreachable from outside. Remove the automatic rules and add an explicit
allow.

**Keystrokes must never be logged.** Debug logging briefly recorded every key to
a file on disk, which is how a password would leak. The key identity is not
recorded at any level now; an unmapped key reports only its code, once, and
produces no text anywhere by definition.

**Two encodings, two rules.** The wire format is not self-describing, so
`skip_serializing_if` on anything that crosses it desynchronises the stream —
one type is shared with the config, where it looks harmless. There is a test
pinning it.

**Adding a message means classifying it.** `ServerControl::may_be_dropped`
decides which queue a message goes to and so what happens when a machine falls
behind, and `smkvm-proto/tests/dropping.rs` matches every variant exhaustively
so a new one does not compile until somebody has decided. Only pointer motion
and wheel notches may be lost.

**A refused injection is silent.** `SendInput` returns zero and Windows says
nothing more; the client used to discard the error, so a pointer stopped by
an administrator window in front looked identical to every other stopped
pointer. Every refusal is now noticed and explained in the log. If a pointer
stops on a Windows client and the log says nothing, look there first.

**A Windows display output lists monitors it is not showing.** A monitor's
name is asked of the output it is on, and an output goes on listing a
monitor that was once there, attached but not active. With a laptop's own
panel switched off, every output of its GPU listed the panel, and the one
showing the AR glasses listed it first; taking the first named the glasses
after the panel, in the server's log, its placements and the GUI alike.
`stable_id` now names the active one (`smkvm-input::output`). When a
machine's screens are reported under the wrong names, list each output's
monitors with their state flags (`EnumDisplayDevices` on `\\.\DISPLAYn`)
before suspecting anything else.

**Flushing an X message is not the same as the server having acted on it.**
The catcher sent `XdndFinished` and let its connection go; a server that
reads those bytes together with the end of the connection may drop them, and
about a third of the time on a loaded machine it did. The application is then
left holding a drag that never ended. A round trip after the last thing said
on a connection is what makes it stick -- `get_input_focus().reply()` is the
cheap one. The same applies anywhere a connection is closed right after a
send.

**A scheduled task's process has a console even when nothing is on screen.**
The daemon decided where to log by asking whether stderr was a terminal, and
from inside a task it looked like one, so two deployments logged into a
console nobody could see while their log files stopped at the last
hand-started run. The task now says `--unattended`, which settles it rather
than guessing.

**The image of a program stays locked for a moment after it exits.** A deploy
that stops the daemon and immediately moves the new binary over the old one
fails, and `Move-Item` says so in a way that scrolls past; the task then
restarts the *old* binary and everything looks deployed. Wait for the process
to be gone and retry the move, and check the hash afterwards.

**Two daemons on one machine.** Before the guard in `smkvm serve`/`connect`,
starting a second `smkvm connect` left the first attached and forgotten,
holding whatever it did last. The guard reads `status.toml`; if a daemon was
killed hard, its report goes stale after 15 s and the next start is allowed.

**BLAKE3 and MASM.** Its assembly needs an assembler that does not exist when
cross-compiling from Linux, hence the `pure` feature. Anything else pulling in
assembly will need the same treatment.

## Verifying a change

```
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --target x86_64-pc-windows-msvc -- -D warnings
cargo test --workspace
```

Both targets, always: most of the platform code exists only on one of them,
and linting only the host let its problems accumulate unseen. Clippy does not
link; a release cross-build (above) is what proves the Windows binaries do.

A test written for a fix should be confirmed to fail against the old code —
revert, watch it fail, restore. Two tests have already been caught claiming to
cover something they never exercised.
