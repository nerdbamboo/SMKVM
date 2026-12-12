# Receiving input on GNOME Wayland

Use an unlocked GNOME session with the RemoteDesktop v2 portal and Mutter's
EIS absolute pointer support. The session must have a keyboard and a pointer
with button, wheel and monitor regions. SMKVM uses the Rust EI implementation
in `reis`. It needs neither root access nor a screen recording. It chooses
Wayland from `XDG_SESSION_TYPE`, using `WAYLAND_DISPLAY` when the type is
unset. An X11 session keeps using XTEST.

## First login

1. Build the CLI, configure the client and pair it with the server as in
   [Getting started](../README.md#getting-started). An already paired client
   can keep its identity and trust files.
2. From the source tree, install the binary and the [user unit](smkvm-client.service).
   Use one login mechanism. Skip `smkvm service install` when using this unit.

   ```sh
   install -Dm755 target/release/smkvm ~/.local/bin/smkvm
   install -Dm644 docs/smkvm-client.service ~/.config/systemd/user/smkvm-client.service
   systemctl --user daemon-reload
   systemctl --user start smkvm-client.service
   ```

3. In GNOME's **Remote Desktop** dialog, enable **Allow Remote Interaction**
   and **Remember This Selection**, then click **Share**. Labels may vary.
   Grant this only when you just started the client. Anyone controlling the
   paired server can type and click in your session.
4. Check `~/.local/share/smkvm/smkvm.log` for `RemoteDesktop restore token saved`,
   `Wayland input ready` and `connected`. Run `~/.local/bin/smkvm status` on
   the server to see the reported monitors. In a single-display setup use
   `id = "primary"` in the server placement. The client orders EIS regions
   from top to bottom, then left to right, starting at `eis-1`. Coordinates
   are logical pixels. The region containing (0, 0) is marked primary.
5. Test the return edge, click, both wheel axes and a modified key in an
   empty editor. Restart the client and check for automatic permission
   restoration before enabling it at login.

   ```sh
   systemctl --user restart smkvm-client.service
   systemctl --user enable smkvm-client.service
   ```

## Recovery and limits

SMKVM requests persistent permission and replaces the single-use token in
`$XDG_DATA_HOME/smkvm/remote-desktop.token` (normally under
`~/.local/share`) with mode 0600. Keep it private. GNOME decides whether to
grant persistence. A missing or revoked token may require another approval.
If you cancel, start the unit again when ready. To stop automatic control
use `systemctl --user disable --now smkvm-client.service`.

The portal stays open across network reconnects. Leaving or losing the link
releases held input. GNOME controls pointer visibility. SMKVM moves the
pointer on arrival and leaves the local pointer available after departure.
If the compositor replaces a device or changes the layout the client exits
and the unit can restart it. Check placement after changing displays.
The Wayland client does not share the clipboard, files or drags.
