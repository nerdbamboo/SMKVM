# A Linux machine with the keyboard and mouse

Run SMKVM as the user sitting at the graphical desktop. On GNOME Wayland,
the InputCapture portal asks that user for keyboard and pointer permission.
Mutter owns the screen-edge barriers and the cursor, and delivers input
through EIS. The portal supplies the logical monitor coordinates, including
on scaled displays. On X11, SMKVM uses XI2 motion at the actual pointer edge
and grabs the X keyboard and pointer only while a client owns the cursor.
Both paths use the same layout, encrypted connection and physical-key mapping.
The Linux server shares its clipboard through X11 (Xwayland on GNOME).

This approach needs no access to the kernel input devices, no udev rule, no
`input` group and no `uinput`. It runs in an unlocked desktop session.
GNOME needs the InputCapture interface, a working EIS transport and Xwayland
for clipboard sharing. X11 needs XI 2.1 or later, XFixes and XTEST. Configure monitor
placements using the server's reported IDs or `primary`. X11 starts a
crossing with keys and buttons up. On Wayland, keys held before the compositor
activates capture may be unavailable. File clipboard formats use the existing
transfer path. Initiating a file drag from the Linux server is unsupported.

## Set up Ubuntu

1. On the server, install the desktop packages if missing. In the graphical
   session, check the session type and, on Wayland, the portal version. A
   version of at least 1 for InputCapture is required.

   ```sh
   sudo apt install xdg-desktop-portal xdg-desktop-portal-gnome xwayland
   echo "$XDG_SESSION_TYPE"
   gdbus call --session --dest org.freedesktop.portal.Desktop \
     --object-path /org/freedesktop/portal/desktop \
     --method org.freedesktop.DBus.Properties.Get \
     org.freedesktop.portal.InputCapture version
   ```

2. From the checkout with current stable Rust, build the CLI. Run the synthetic
   check before pairing. It requires no display, device, config or network.

   ```sh
   cargo build --locked --release -p smkvm-cli
   target/release/smkvm capture-dry-run
   ```

3. Use the server's actual LAN address in `init`. Add another `--listen` only
   if that address exists on this Linux installation. A dual-boot machine's
   VPN address may differ between operating systems. Use the same server name
   if reusing a screen layout.

   ```sh
   target/release/smkvm init --role server --name desktop --listen 192.168.1.10
   ```

   In `~/.config/smkvm/smkvm.toml` keep `[network]` with `role = "server"`,
   the required `listen` addresses and `port = 24810`. Under `[clipboard]`
   set `enabled = true`. Use the same port at both ends.

4. For a new pair, run `smkvm pair` on the server and
   `smkvm pair 192.168.1.10` on the test client. Compare the six digits on
   both screens before accepting. For an **already running client** pinned
   to the Windows server, an identical address or name alone cannot
   authenticate a fresh Ubuntu key. To keep that client running, provision
   the dual-boot server from the owner's **existing offline backup** of
   `device.toml` and `peers.toml` belonging to the active Windows server
   identity, before starting Ubuntu SMKVM. From a private backup directory,
   on a fresh Ubuntu profile:

   ```sh
   install -d -m 700 ~/.local/share/smkvm
   install -m 600 device.toml peers.toml ~/.local/share/smkvm/
   target/release/smkvm devices
   ```

   Check the identity and client fingerprint against the owner's records.
   Both boots now hold the same private key and should be protected equally.
   If keeping separate keys, use a separately paired test client/profile
   first. The existing client pins one server when it starts, and adding a
   second pairing alone does not switch a running daemon.

## At the desk

Keep the default 15-second first crossing limit for these initial checks.
Once they pass, you can disable just that limit on a permanent Linux server
by setting `first_crossing_limit = false` under `[behavior]` in `smkvm.toml`
and restarting the server.

1. Start with a single connected monitor and the client to its right in the
   layout. Keep the server terminal visible. From that terminal run
   `timeout --kill-after=2s 60s target/release/smkvm run` and grant the GNOME
   dialog. Check `smkvm status` for both monitors and the active machine.
2. Cross the shared edge and **wait without touching either machine**. The
   first continuous remote capture after each launch lasts at most 15 seconds
   by default.
   The Linux daemon exits on expiry and the OS returns input. Verify local
   typing and the pointer. Restart in the foreground, cross, press **F12**
   and verify the same result. F12 is reserved during capture.
3. Restart. Cross and return across the shared edge within 15 seconds. Check
   that the cursor returns at the expected height. Cross again. Test both
   Shift keys, a shortcut, clicks, dragging a selection, vertical scrolling
   and horizontal scrolling if supported. After returning, type locally and
   verify that no key or button remains held on either machine.
4. With a disposable editor on each machine, copy distinct text in each
   direction and paste. Allow one second between directions. The existing
   clipboard exchange filters matching formats for 750 ms after a remote
   offer and can suppress a genuinely new copy during that interval.
   On GNOME use a native Wayland application for one
   end of the check. Repeat with an image if image sharing is enabled.
5. During a later crossing, hold a modifier and temporarily unplug the
   **test server's** network cable (ensure there is no alternate route).
   The local cursor and typing should return within three server heartbeat
   intervals, normally 9 seconds and at most 15 seconds. Release the key.
   Restore the cable, restart the server if it exited, and check the client
   for a stuck modifier and a successful reconnect.
6. Repeat on X11 if that session is installed. If a Wayland monitor or
   input device is removed or the portal revokes capture, the server stops.
   Restart it after the display configuration settles. In all runs a separate
   watchdog closes the daemon if a capture operation or its event loop stalls
   for two seconds. The desktop reclaims the connection's input resources on
   process exit. Autostart can wait until these checks pass on the target OS.

The capture lifecycle and coordinate system follow the
[XDG InputCapture specification](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.InputCapture.html).
