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
///
/// The displays are looked at on the same beat, the cursor here or not, so
/// that one added or taken away while connected reaches the server.
const LOOK_FOR_BLOCKAGE: Duration = Duration::from_millis(500);

/// The wait before connecting again after a first failure, and the longest
/// that failures one after another can make it.
const FIRST_WAIT: Duration = Duration::from_millis(250);
const LONGEST_WAIT: Duration = Duration::from_secs(10);

/// A session that lasted this long worked: what ended it is news, not one
/// more failure in a row. Longer than a handshake that never completes.
const WORKED_FOR: Duration = Duration::from_secs(30);

/// How long to wait before connecting again.
///
/// Backoff with a ceiling: a machine that is merely asleep should be picked
/// up promptly when it wakes, without hammering the network meanwhile.
struct Backoff {
    next: Duration,
}

impl Backoff {
    fn new() -> Backoff {
        Backoff { next: FIRST_WAIT }
    }

    /// The wait before the next attempt, now that one has ended -- closed by
    /// the server (`clean`) or not -- after running for `lasted`.
    fn after(&mut self, clean: bool, lasted: Duration) -> Duration {
        // Only a clean close used to start the wait over, so a client that
        // had once spent half a minute failing waited ten seconds after every
        // later hiccup, for good.
        if clean || lasted >= WORKED_FOR {
            self.next = FIRST_WAIT;
        }
        let wait = self.next;
        self.next = (self.next * 2).min(LONGEST_WAIT);
        wait
    }
}

/// Connect, stay connected, and reconnect when the link goes.
pub async fn run(identity: Identity, peer: Peer, address: String, config: Config) -> Result<()> {
    #[cfg(target_os = "linux")]
    if platform::wayland_session() {
        return crate::wayland_client::run(identity, peer, address, config).await;
    }
    let clipboard = match platform::clipboard() {
        Ok(backends) => Some(backends),
        Err(e) => {
            warn!("the clipboard on this machine cannot be shared: {e:#}");
            None
        }
    };
    reconnect(identity, peer, address, config, Backend::Native, clipboard).await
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
    clipboard: Option<crate::clipboard::Backends>,
) -> Result<()> {
    let mut backoff = Backoff::new();

    // The clipboard outlives any one session: what was copied here is still
    // worth offering once the link is back.
    let mut sharing = Sharing::start(
        identity.id(),
        Role::Client,
        &config.clipboard,
        &config.transfer,
        clipboard,
    );
    let status_path = paths::status_file();

    loop {
        write_status(&status_path, &config, &peer, MachineState::Away, false);
        let began = Instant::now();
        let outcome = tokio::select! {
            outcome = session(&identity, &peer, &address, &config, &mut sharing, &status_path, &backend) => outcome,
            _ = crate::stopping() => {
                info!("stopping");
                Status::remove(&status_path);
                return Ok(());
            }
        };
        let clean = outcome.is_ok();
        match outcome {
            Ok(()) => info!("the server closed the link"),
            Err(e) => warn!("{e:#}"),
        }
        let wait = backoff.after(clean, began.elapsed());
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = crate::stopping() => {
                info!("stopping");
                Status::remove(&status_path);
                return Ok(());
            }
        }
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
    let screens: Vec<(i32, i32, i32, i32)> = monitors
        .iter()
        .map(|m| (m.local.x, m.local.y, m.local.w, m.local.h))
        .collect();
    info!(?screens, "telling the server about this machine's displays");
    // Through the client, which remembers what was said: a later change is
    // told from there (`look_at_displays`, below).
    let ClientAction::Send(report) = client.report_monitors(monitors);
    writer.send(&report).await.context("reporting displays")?;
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
    sharing.cursor_here(had_cursor, Instant::now());
    write_status(
        status_path,
        config,
        peer,
        MachineState::Connected,
        had_cursor,
    );

    let mut last_heard = tokio::time::Instant::now();
    let result = loop {
        let waited = next_step(
            &mut incoming,
            &mut last_heard,
            silence,
            sharing,
            &mut refresh,
            &mut look,
        );
        let step = match waited.await {
            Ok(step) => step,
            Err(Ended::Closed) => break Ok(()),
            Err(Ended::Quiet) => {
                break Err(anyhow::anyhow!(
                    "nothing heard from the server for {} s; the link is presumed dead",
                    silence.as_secs()
                ))
            }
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
                let mut replies = look_at_blockage(&mut client, None);
                replies.extend(
                    client
                        .look_at_displays(Instant::now())
                        .into_iter()
                        .map(|ClientAction::Send(msg)| msg),
                );
                let mut outcome = Ok(());
                for reply in replies {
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
        // A backend whose connection has ended -- the desktop's portal crashed
        // and took every session it held with it -- injects nothing until it
        // is made again, and only a new session makes it again. Looked at
        // before any refusal, each of which it would otherwise explain with a
        // warning of its own.
        if let Some(why) = client.input().inner().lost() {
            break Err(anyhow::anyhow!(
                "{why}; connecting again to get the keyboard and pointer back"
            ));
        }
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
        // A game taking hold of the pointer changes what the server should
        // send, so it is looked at between messages -- rate-limited inside,
        // since every movement is a message.
        let mut told = Ok(());
        for ClientAction::Send(reply) in client.look_for_hold(Instant::now()) {
            if let Err(e) = writer.send(&reply).await {
                told = Err(e);
                break;
            }
        }
        if let Err(e) = told {
            break Err(e.into());
        }
        if client.is_active() != had_cursor {
            had_cursor = client.is_active();
            sharing.cursor_here(had_cursor, Instant::now());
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
    sharing.cursor_here(false, Instant::now());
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

/// Why a session stopped waiting for the server.
#[derive(Debug, PartialEq)]
enum Ended {
    /// The link closed.
    Closed,
    /// Nothing was heard for the whole of the silence allowed.
    Quiet,
}

/// Wait for whatever the session acts on next.
///
/// The link is given up on once nothing has been heard for `silence`,
/// counted from `last_heard` -- the last thing heard -- and not from the
/// start of this wait. The loop also wakes for the clipboard, for the status
/// report, and twice a second to look for blockage, and a silence counted
/// afresh on every wake never ran out: a server rebooted without closing its
/// links left both clients waiting on dead ones for hours.
async fn next_step(
    incoming: &mut mpsc::Receiver<ServerControl>,
    last_heard: &mut tokio::time::Instant,
    silence: Duration,
    sharing: &mut Sharing,
    refresh: &mut tokio::time::Interval,
    look: &mut tokio::time::Interval,
) -> std::result::Result<Step, Ended> {
    tokio::select! {
        heard = incoming.recv() => match heard {
            Some(msg) => {
                *last_heard = tokio::time::Instant::now();
                Ok(Step::Message(msg))
            }
            None => Err(Ended::Closed),
        },
        // A step that ran longer than the silence leaves this and a message
        // that arrived meanwhile ready together, and `select!` picks between
        // ready branches at random: what is waiting is looked at first.
        () = tokio::time::sleep_until(*last_heard + silence) => match incoming.try_recv() {
            Ok(msg) => {
                *last_heard = tokio::time::Instant::now();
                Ok(Step::Message(msg))
            }
            Err(mpsc::error::TryRecvError::Empty) => Err(Ended::Quiet),
            Err(mpsc::error::TryRecvError::Disconnected) => Err(Ended::Closed),
        },
        happened = sharing.next() => Ok(Step::Clipboard(happened)),
        _ = refresh.tick() => Ok(Step::Refresh),
        _ = look.tick() => Ok(Step::Look),
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use smkvm_layout::DeviceId;

    /// What the session waits on besides the server, with nothing to say.
    struct Waiting {
        sharing: Sharing,
        refresh: tokio::time::Interval,
        look: tokio::time::Interval,
    }

    impl Waiting {
        fn new() -> Waiting {
            Waiting {
                sharing: Sharing::start(
                    DeviceId::from_bytes([9; 32]),
                    Role::Client,
                    &Default::default(),
                    &Default::default(),
                    None,
                ),
                refresh: tokio::time::interval(Status::REFRESH_EVERY),
                look: tokio::time::interval(LOOK_FOR_BLOCKAGE),
            }
        }

        async fn step(
            &mut self,
            incoming: &mut mpsc::Receiver<ServerControl>,
            last_heard: &mut tokio::time::Instant,
            silence: Duration,
        ) -> std::result::Result<Step, Ended> {
            next_step(
                incoming,
                last_heard,
                silence,
                &mut self.sharing,
                &mut self.refresh,
                &mut self.look,
            )
            .await
        }
    }

    const SILENCE: Duration = Duration::from_secs(9);

    #[tokio::test(start_paused = true)]
    async fn a_server_gone_quiet_is_given_up_on_though_other_timers_keep_firing() {
        // A server that is switched off or rebooted closes nothing: the link
        // simply goes quiet. The look for blockage wakes the loop twice a
        // second, and a silence counted afresh on every wake never ran out --
        // both clients sat on dead links for hours after the server rebooted.
        let (_server, mut incoming) = mpsc::channel(8);
        let mut waiting = Waiting::new();
        let started = tokio::time::Instant::now();
        let mut last_heard = started;
        let ended = loop {
            assert!(started.elapsed() < Duration::from_secs(60), "never gave up");
            if let Err(ended) = waiting.step(&mut incoming, &mut last_heard, SILENCE).await {
                break ended;
            }
        };
        let after = started.elapsed();
        assert_eq!(ended, Ended::Quiet);
        assert!(
            after >= SILENCE && after < SILENCE + Duration::from_secs(1),
            "gave up after {after:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_heard_from_is_waited_on() {
        let (server, mut incoming) = mpsc::channel(8);
        tokio::spawn(async move {
            for id in 0..10 {
                tokio::time::sleep(Duration::from_secs(3)).await;
                if server.send(ServerControl::Ping { id }).await.is_err() {
                    return;
                }
            }
            // Gone quiet, not gone: holding on to the sender keeps the link
            // open.
            let _open = server;
            std::future::pending::<()>().await;
        });
        // Heard from every three seconds for thirty, then nothing.
        let mut waiting = Waiting::new();
        let started = tokio::time::Instant::now();
        let mut last_heard = started;
        let mut heard_last = None;
        loop {
            assert!(started.elapsed() < Duration::from_secs(60), "never gave up");
            match waiting.step(&mut incoming, &mut last_heard, SILENCE).await {
                Ok(Step::Message(_)) => heard_last = Some(started.elapsed()),
                Ok(_) => {}
                Err(ended) => {
                    let heard_last = heard_last.expect("something was heard");
                    assert_eq!(ended, Ended::Quiet);
                    assert!(heard_last >= Duration::from_secs(30));
                    assert!(started.elapsed() >= heard_last + SILENCE);
                    return;
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn what_arrived_during_a_long_step_is_not_taken_for_silence() {
        // A step that takes longer than the silence -- a large folder walked
        // in one go -- leaves the deadline passed and the heartbeats sent
        // meanwhile waiting, both at once, and the wait chose between them
        // at random.
        let (server, mut incoming) = mpsc::channel(8);
        let mut waiting = Waiting::new();
        let mut last_heard = tokio::time::Instant::now();
        for id in 0..100 {
            server.send(ServerControl::Ping { id }).await.unwrap();
            tokio::time::advance(SILENCE + Duration::from_secs(1)).await;
            loop {
                match waiting.step(&mut incoming, &mut last_heard, SILENCE).await {
                    Ok(Step::Message(_)) => break,
                    Ok(_) => {}
                    Err(ended) => panic!("round {id}: {ended:?}, with a message waiting"),
                }
            }
        }
    }

    #[test]
    fn attempts_that_keep_failing_back_off_to_ten_seconds() {
        let mut backoff = Backoff::new();
        let waits: Vec<u128> = (0..8)
            .map(|_| backoff.after(false, Duration::from_millis(5)).as_millis())
            .collect();
        assert_eq!(waits, vec![250, 500, 1000, 2000, 4000, 8000, 10000, 10000]);
    }

    #[test]
    fn a_session_that_ran_for_a_while_is_followed_at_once() {
        // The wait went back to the start only when the server closed the
        // link itself. A client that had once spent half a minute failing
        // waited ten seconds after every later hiccup, for good.
        let mut backoff = Backoff::new();
        for _ in 0..8 {
            backoff.after(false, Duration::from_millis(5));
        }
        assert_eq!(backoff.after(false, Duration::from_secs(3600)), FIRST_WAIT);
    }

    #[test]
    fn a_link_the_server_closed_is_followed_at_once() {
        let mut backoff = Backoff::new();
        for _ in 0..8 {
            backoff.after(false, Duration::from_millis(5));
        }
        assert_eq!(backoff.after(true, Duration::from_millis(5)), FIRST_WAIT);
    }
}
