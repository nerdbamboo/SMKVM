//! Running as a machine that receives the cursor.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use smkvm_clipboard::{CatchDrag, Drive};
use smkvm_config::status::{Machine, MachineState, Status};
use smkvm_config::{paths, Config};
use smkvm_core::{Client, ClientAction};
use smkvm_input::{Inject, Monitors};
use smkvm_net::identity::Identity;
use smkvm_net::link::{Link, LinkReader};
use smkvm_net::session::Session;
use smkvm_net::trust::Peer;
use smkvm_proto::{Bulk, ClientControl, MouseButton, Role, ServerControl};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::clipboard::Sharing;
use crate::{hello, platform};

/// How many heartbeats the server may miss before the link is given up on.
const MISSED_HEARTBEATS: u32 = 3;

/// How often to look, while the cursor is here, at whether input can still
/// reach the screen; and, while it cannot, at whether it can again.
///
/// The secure desktop refuses nothing -- input to it goes nowhere -- so the
/// only way to know is to look. Twice a second is quick enough that a UAC
/// prompt hands the cursor back before the person has reached for the mouse
/// on the other machine, and cheap enough not to matter.
const LOOK_FOR_BLOCKAGE: Duration = Duration::from_millis(500);

/// Connect, stay connected, and reconnect when the link goes.
pub async fn run(identity: Identity, peer: Peer, address: String, config: Config) -> Result<()> {
    #[cfg(target_os = "linux")]
    if platform::wayland_session() {
        return crate::wayland_client::run(identity, peer, address, config).await;
    }
    reconnect(identity, peer, address, config, Backend::Native).await
}

pub(super) enum Backend {
    Native,
    #[cfg(target_os = "linux")]
    Wayland(crate::wayland_client::Devices),
}

pub(super) async fn reconnect(
    identity: Identity,
    peer: Peer,
    address: String,
    config: Config,
    backend: Backend,
) -> Result<()> {
    // Backoff with a ceiling: a machine that is merely asleep should be picked
    // up promptly when it wakes, without hammering the network meanwhile.
    let mut wait = Duration::from_millis(250);
    const LONGEST: Duration = Duration::from_secs(10);

    // The clipboard outlives any one session: what was copied here is still
    // worth offering once the link is back.
    let mut sharing = Sharing::start(
        identity.id(),
        Role::Client,
        &config.clipboard,
        &config.transfer,
        if matches!(backend, Backend::Native) {
            match platform::clipboard() {
                Ok(backends) => Some(backends),
                Err(e) => {
                    warn!("the clipboard on this machine cannot be shared: {e:#}");
                    None
                }
            }
        } else {
            None
        },
    );
    let status_path = paths::status_file();

    loop {
        write_status(&status_path, &config, &peer, MachineState::Away, false);
        let outcome = tokio::select! {
            outcome = session(&identity, &peer, &address, &config, &mut sharing, &status_path, &backend) => outcome,
            _ = crate::stopping() => {
                info!("stopping");
                Status::remove(&status_path);
                return Ok(());
            }
        };
        match outcome {
            Ok(()) => {
                info!("the server closed the link");
                wait = Duration::from_millis(250);
            }
            Err(e) => warn!("{e:#}"),
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = crate::stopping() => {
                info!("stopping");
                Status::remove(&status_path);
                return Ok(());
            }
        }
        wait = (wait * 2).min(LONGEST);
    }
}

async fn session(
    identity: &Identity,
    peer: &Peer,
    address: &str,
    config: &Config,
    sharing: &mut Sharing,
    status_path: &Path,
    backend: &Backend,
) -> Result<()> {
    let heartbeat = Duration::from_millis(u64::from(config.network.heartbeat_ms.max(500)));
    let mut injector = match backend {
        Backend::Native => platform::injector()?,
        #[cfg(target_os = "linux")]
        Backend::Wayland(devices) => devices.injector(),
    };
    let monitors = injector
        .monitors()
        .context("reading this machine's displays")?;

    let session = Session::connect(address, identity, peer)
        .await
        .with_context(|| format!("connecting to {address}"))?;
    let (mut reader, mut writer) = Link::from(session).split();
    let server = hello::as_client(&mut reader, &mut writer, identity, &config.identity.name)
        .await
        .with_context(|| format!("introducing this machine to {}", peer.name))?;
    info!(server = %server.name, "connected");

    let mut client = Client::new(injector);
    writer
        .send(&ClientControl::Monitors { monitors })
        .await
        .context("reporting displays")?;
    let mut catcher = if matches!(backend, Backend::Native) {
        match platform::drop_catcher() {
            Ok(catcher) => Some(catcher),
            Err(e) => {
                warn!("files cannot be dragged off this machine: {e:#}");
                None
            }
        }
    } else {
        None
    };

    let (incoming_tx, mut incoming) = mpsc::channel::<ServerControl>(256);
    let reading = tokio::spawn(read_loop(reader, incoming_tx));

    for (_, msg) in sharing.peer_up(peer.id, Instant::now()) {
        writer.send(&ClientControl::Bulk(msg)).await?;
    }

    let mut refresh = tokio::time::interval(Status::REFRESH_EVERY);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut look = tokio::time::interval(LOOK_FOR_BLOCKAGE);
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let silence = heartbeat * MISSED_HEARTBEATS;
    let mut had_cursor = client.is_active();
    write_status(
        status_path,
        config,
        peer,
        MachineState::Connected,
        had_cursor,
    );

    // UI refreshes and blockage probes must not extend the server's deadline.
    let mut deadline = tokio::time::Instant::now() + silence;
    let result = loop {
        let step = tokio::select! {
            heard = tokio::time::timeout_at(deadline, incoming.recv()) => match heard {
                Ok(Some(msg)) => {
                    deadline = tokio::time::Instant::now() + silence;
                    Step::Message(msg)
                },
                Ok(None) => break Ok(()),
                Err(_) => break Err(anyhow::anyhow!(
                    "nothing heard from the server for {} s; the link is presumed dead",
                    silence.as_secs()
                )),
            },
            happened = sharing.next() => Step::Clipboard(happened),
            _ = refresh.tick() => Step::Refresh,
            _ = look.tick() => Step::Look,
        };
        // The cursor leaving with the button held may be a drag. Looked into
        // before the leave is acted on, since acting on it lets go of the
        // button and parks the pointer, and the drag is under the pointer.
        if matches!(step, Step::Message(ServerControl::Leave)) {
            if let Err(e) = pick_up_drag(&mut client, catcher.as_mut(), sharing, &mut writer).await
            {
                break Err(e);
            }
        }
        let outcome: Result<()> = match step {
            Step::Message(ServerControl::Bulk(Bulk::Dragging { seq })) => {
                send_all(&mut writer, sharing.drop_here(seq, Instant::now())).await
            }
            Step::Message(ServerControl::Bulk(bulk)) => {
                send_all(
                    &mut writer,
                    sharing.peer_said(peer.id, bulk, Instant::now()),
                )
                .await
            }
            Step::Message(ServerControl::Goodbye) => {
                client.handle(ServerControl::Goodbye);
                break Ok(());
            }
            Step::Message(msg) => {
                let mut outcome = Ok(());
                for action in client.handle(msg) {
                    let ClientAction::Send(reply) = action;
                    if let Err(e) = writer.send(&reply).await {
                        outcome = Err(e.into());
                        break;
                    }
                }
                outcome
            }
            Step::Clipboard(happened) => {
                send_all(&mut writer, sharing.on(happened, Instant::now())).await
            }
            Step::Refresh => {
                write_status(
                    status_path,
                    config,
                    peer,
                    MachineState::Connected,
                    client.is_active(),
                );
                Ok(())
            }
            Step::Look => {
                let mut outcome = Ok(());
                for reply in look_at_blockage(&mut client, None) {
                    if let Err(e) = writer.send(&reply).await {
                        outcome = Err(e.into());
                        break;
                    }
                }
                outcome
            }
        };
        if let Err(e) = outcome {
            break Err(e);
        }
        settle_drops(&client, sharing);
        // An injection the platform refused is the one fault that is invisible
        // from every other angle: the pointer just stops. It is looked into at
        // once rather than waiting for the next look.
        if let Some(refusal) = client.take_refusal() {
            for reply in look_at_blockage(&mut client, Some(refusal)) {
                if writer.send(&reply).await.is_err() {
                    break;
                }
            }
        }
        if client.is_active() != had_cursor {
            had_cursor = client.is_active();
            write_status(
                status_path,
                config,
                peer,
                MachineState::Connected,
                had_cursor,
            );
        }
    };

    reading.abort();
    // Whatever ended the link, nothing may be left held down and the pointer
    // must be this machine's own again: no further message can arrive to do
    // either.
    client.disconnected();
    for (_, msg) in sharing.peer_gone(peer.id, Instant::now()) {
        // The link is gone; there is nobody to send these to.
        let _ = msg;
    }
    write_status(status_path, config, peer, MachineState::Away, false);
    result
}

enum Step {
    Message(ServerControl),
    Clipboard(crate::clipboard::Happened),
    Refresh,
    Look,
}

/// The cursor is leaving. If the button is held, find out whether something
/// is being dragged, and if so offer it and say so.
async fn pick_up_drag<I: Inject>(
    client: &mut Client<I>,
    catcher: Option<&mut Box<dyn CatchDrag>>,
    sharing: &mut Sharing,
    writer: &mut smkvm_net::link::LinkWriter,
) -> Result<()> {
    if !sharing.files_enabled() || !client.input().held_buttons().contains(&MouseButton::Left) {
        return Ok(());
    }
    let Some(catcher) = catcher else {
        return Ok(());
    };
    let input = client.input_mut();
    let paths = catcher.catch(&mut |drive| match drive {
        Drive::MoveTo(x, y) => {
            let _ = input.move_to(x, y);
            let _ = input.flush();
        }
        Drive::ReleaseLeft => {
            let _ = input.button(MouseButton::Left, false);
            let _ = input.flush();
        }
    });
    let Some(paths) = paths else {
        return Ok(());
    };
    let (seq, sends) = sharing.drag_started(paths, Instant::now());
    send_all(writer, sends).await?;
    if let Some(seq) = seq {
        writer
            .send(&ClientControl::Bulk(Bulk::Dragging { seq }))
            .await?;
    }
    Ok(())
}

/// Files that have just landed from a drop: drop them where the pointer is
/// if the button is still held and the platform can, and say where they are
/// either way.
fn settle_drops<I: Inject>(client: &Client<I>, sharing: &mut Sharing) {
    let Some(paths) = sharing.take_landed() else {
        return;
    };
    let still_dragging =
        client.is_active() && client.input().held_buttons().contains(&MouseButton::Left);
    if still_dragging && platform::native_drop(paths.clone()) {
        info!(
            files = paths.len(),
            "dropping the files where the pointer is"
        );
    } else {
        info!(
            files = paths.len(),
            first = %paths.first().map(|p| p.display().to_string()).unwrap_or_default(),
            "the dragged files have landed and are on the clipboard; paste to place them"
        );
    }
}

/// Is input reaching the screen? Suspend when it is not, and say what is in
/// the way; resume once it is again.
///
/// `refusal` is an injection the platform just turned down, which is looked
/// into whether or not the cursor is here. Without one, only a machine that
/// has the cursor is worth checking -- and only a suspended one worth
/// probing, since the probe is itself an injection.
fn look_at_blockage<I: smkvm_input::Inject>(
    client: &mut smkvm_core::Client<I>,
    refusal: Option<smkvm_input::InputError>,
) -> Vec<ClientControl> {
    if client.is_suspended() {
        if platform::injection_possible() {
            info!("input reaches the screen again; taking the cursor back");
            return client
                .resume()
                .into_iter()
                .map(|ClientAction::Send(msg)| msg)
                .collect();
        }
        return Vec::new();
    }
    if refusal.is_none() && !client.is_active() {
        return Vec::new();
    }
    match platform::injection_blocked() {
        Some((reason, why)) => {
            warn!(
                ?reason,
                "input is not reaching the screen, so the cursor is handed back to the server: {why}"
            );
            client
                .suspend(reason)
                .into_iter()
                .map(|ClientAction::Send(msg)| msg)
                .collect()
        }
        None => {
            if let Some(e) = refusal {
                warn!("an injection was refused, and nothing in front explains it: {e}");
            }
            Vec::new()
        }
    }
}

async fn send_all(
    writer: &mut smkvm_net::link::LinkWriter,
    sends: Vec<(smkvm_layout::DeviceId, smkvm_proto::Bulk)>,
) -> Result<()> {
    for (_, msg) in sends {
        writer.send(&ClientControl::Bulk(msg)).await?;
    }
    Ok(())
}

async fn read_loop(mut reader: LinkReader, out: mpsc::Sender<ServerControl>) {
    loop {
        match reader.recv::<ServerControl>().await {
            Ok(msg) => {
                if out.send(msg).await.is_err() {
                    return;
                }
            }
            Err(e) => {
                warn!("the link failed: {e}");
                return;
            }
        }
    }
}

/// Say how this machine stands: connected to the server or not, and whether
/// the cursor is here.
fn write_status(path: &Path, config: &Config, server: &Peer, state: MachineState, active: bool) {
    let mut here = Machine::new(config.identity.name.clone(), None, MachineState::Connected);
    here.active = active;
    let mut them = Machine::new(server.name.clone(), Some(server.id), state);
    them.active = state == MachineState::Connected && !active;
    let status = Status::new(Role::Client, config.identity.name.clone(), vec![here, them]);
    if let Err(e) = status.save(path) {
        warn!("could not write the status report: {e}");
    }
}

/// The machine to connect to, from the list of paired ones.
pub fn choose_server(trust: &smkvm_net::trust::Trust, config: &Config) -> Result<Peer> {
    let peers: Vec<&Peer> = trust.peers().collect();
    match peers.len() {
        0 => bail!("no machines are paired yet. Run `smkvm pair <server>` first."),
        1 => Ok(peers[0].clone()),
        _ => {
            // The configuration may name the server by the host it connects
            // to, which is not a machine name; so the one paired machine whose
            // name matches is preferred and otherwise the first is taken.
            let named = config.network.server.as_deref().unwrap_or("");
            peers
                .iter()
                .find(|p| p.name == named)
                .or(peers.first())
                .map(|p| (*p).clone())
                .context("which paired machine is the server? Name it in the configuration.")
        }
    }
}
