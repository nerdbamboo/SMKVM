//! Joining the clipboard exchange to this machine's clipboard and to the link.
//!
//! The exchange decides; this carries out. A change on the local clipboard
//! goes in, an offer to put on it comes out; a paste asks for contents, and
//! the answer arrives from another machine some time later. The clipboard
//! backends block -- on the display, on another application, on the person
//! -- so each lives on a thread of its own and talks to the daemon's loop
//! through channels.
//!
//! Files ride along. Where the clipboard would carry a list of paths -- which
//! mean nothing on another machine -- it carries a manifest of names and
//! sizes instead, and a paste pulls the files themselves, piece by piece,
//! into the transfer directory before the pasting application is handed
//! paths that exist.
//!
//! A drag is a copy that never touched the clipboard. Files picked up as the
//! cursor left one machine are announced exactly as a copy would be, with
//! their manifest kept here rather than read from the clipboard; the machine
//! the cursor arrived on is told that this offer is what the cursor carries,
//! pulls the files without waiting for a paste, and drops them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use smkvm_clipboard::files::{local_paths, uri_list};
use smkvm_clipboard::{Available, ClipboardError, Fetch, Read, Watch, Write};
use smkvm_core::exchange::{formats_from_names, Input, Output};
use smkvm_core::transfer::{Input as TransferInput, Output as TransferOutput};
use smkvm_core::{Exchange, Transfer};
use smkvm_layout::DeviceId;
use smkvm_proto::{Bulk, ClipError, ClipFormat, ClipSeq, FileOffer, Role, TransferId};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::pasted;
use crate::transfer::{self as disk, Arriving, Landing, Offered};

/// How many earlier pastes of files are remembered, so the same copy pasted
/// again is handed the files already here rather than fetched again.
const PASTES_KEPT: usize = 8;

/// The record of files fetched for pastes, in this machine's state directory.
const PASTED_LOG: &str = "pasted-files.tsv";

/// How long a paste waits for the far machine before giving up.
///
/// Long enough for a large image over a slow link; short enough that a paste
/// into an application that is waiting on it does not look hung for ever.
const FETCH_PATIENCE: Duration = Duration::from_secs(30);

/// How long a paste of files waits for all of them to arrive.
///
/// The pasting application is blocked for the duration, so this is bounded
/// by patience rather than by bandwidth; `transfer.max_bytes` is what keeps
/// the wait reasonable.
const FILES_PATIENCE: Duration = Duration::from_secs(10 * 60);

/// How many manifests this machine keeps serving after copying something
/// else. A paste that began just before the next copy still completes.
const OFFERED_KEPT: usize = 4;

/// The three things a platform provides.
pub struct Backends {
    pub watch: Box<dyn Watch + Send>,
    pub read: Box<dyn Read + Send>,
    pub write: Box<dyn Write + Send>,
}

/// Something on this machine is pasting, and needs the contents.
pub struct Wanted {
    seq: ClipSeq,
    format: ClipFormat,
    reply: std::sync::mpsc::Sender<Result<Vec<u8>, ClipError>>,
}

/// Something on this machine is pasting files, and needs them on disk.
pub struct PullFiles {
    offer: FileOffer,
    /// Answered with a `text/uri-list` of where they landed.
    reply: std::sync::mpsc::Sender<Result<Vec<u8>, String>>,
}

/// The local clipboard has been read.
pub struct ReadDone {
    seq: ClipSeq,
    format: ClipFormat,
    result: Result<Vec<u8>, ClipError>,
    /// For a file list read off the clipboard: the files it names, already
    /// described -- walked off the loop, because a folder can be large and
    /// the loop is the one carrying the person's input.
    described: Option<Result<Offered, Undescribed>>,
}

/// Why a file list read off the clipboard is not offered as files.
#[derive(Debug)]
enum Undescribed {
    /// It names nothing on this machine: a copied link, as a browser
    /// offers one. Expected, and the copy goes as its text.
    NothingHere,
    /// It names files that could not be looked at.
    Unreadable(String),
}

/// What the clipboard side of the daemon noticed.
pub enum Happened {
    Changed(Available),
    Wanted(Wanted),
    Read(ReadDone),
    PullFiles(PullFiles),
}

/// Fetches an offer's contents from the machine that holds them.
///
/// Called on the clipboard backend's thread when something pastes, so it
/// blocks there until the daemon's loop has fetched the answer over the link.
struct RemoteFetch {
    seq: ClipSeq,
    ask: mpsc::Sender<Wanted>,
    files: mpsc::Sender<PullFiles>,
}

impl Fetch for RemoteFetch {
    fn fetch(&self, format: &ClipFormat) -> smkvm_clipboard::Result<Vec<u8>> {
        let (reply, answer) = std::sync::mpsc::channel();
        self.ask
            .blocking_send(Wanted {
                seq: self.seq,
                format: format.clone(),
                reply,
            })
            .map_err(|_| ClipboardError::Display("the daemon has stopped".into()))?;
        let bytes = match answer.recv_timeout(FETCH_PATIENCE) {
            Ok(Ok(bytes)) => bytes,
            // Replaced, or its machine gone: no attempt can bring it back.
            Ok(Err(ClipError::Stale)) => return Err(ClipboardError::Gone),
            Ok(Err(why)) => return Err(ClipboardError::Display(describe(&why))),
            Err(_) => {
                return Err(ClipboardError::Display(
                    "the other machine did not hand the clipboard over in time".into(),
                ))
            }
        };
        if *format != ClipFormat::Uris {
            return Ok(bytes);
        }

        // What arrived is a manifest. The files are still on the other
        // machine, and the application pasting wants paths that exist here.
        let offer: FileOffer = smkvm_proto::decode(&bytes).map_err(|_| {
            ClipboardError::Display("the file list from the other machine is unreadable".into())
        })?;
        let (reply, landed) = std::sync::mpsc::channel();
        self.files
            .blocking_send(PullFiles { offer, reply })
            .map_err(|_| ClipboardError::Display("the daemon has stopped".into()))?;
        match landed.recv_timeout(FILES_PATIENCE) {
            Ok(Ok(uris)) => Ok(uris),
            Ok(Err(why)) => Err(ClipboardError::Display(why)),
            Err(_) => Err(ClipboardError::Display(
                "the files did not all arrive in time".into(),
            )),
        }
    }
}

fn describe(why: &ClipError) -> String {
    match why {
        ClipError::Stale => "that copy has since been replaced".into(),
        ClipError::OwnerRefused => "the application that copied it would not hand it over".into(),
        ClipError::TooLarge { bytes, limit } => {
            format!("it is {bytes} bytes and the limit is {limit}; raise clipboard.max_bytes")
        }
        ClipError::Cancelled => "the machine holding it went away".into(),
    }
}

/// What a failed read of this machine's clipboard means for whoever asked.
///
/// Two kinds, and the difference decides whether a copy is announced at all.
/// Nothing there, or the owner answering with nothing -- what a promise left
/// by a process that has gone does -- is `Stale` or `OwnerRefused`: nobody
/// could paste it. Busy, or an owner slow to answer, is `Cancelled`: a real
/// copy that could not be looked at just now. Under the service the reader's
/// failures arrive as text, so the owner's refusal is recognised by its words.
fn from_backend(e: ClipboardError) -> ClipError {
    match e {
        ClipboardError::NothingUsable | ClipboardError::Gone => ClipError::Stale,
        ClipboardError::Refused(_) | ClipboardError::Unsupported(_) => ClipError::OwnerRefused,
        ClipboardError::Display(said)
            if said.contains("would not hand over")
                || said.contains("in a form this can carry") =>
        {
            ClipError::OwnerRefused
        }
        ClipboardError::Busy | ClipboardError::Display(_) => ClipError::Cancelled,
    }
}

struct Live {
    write: Box<dyn Write + Send>,
    read: Arc<Mutex<Box<dyn Read + Send>>>,
}

/// What the configuration says about files.
#[derive(Debug, Clone)]
struct FileSettings {
    enabled: bool,
    directory: PathBuf,
    max_bytes: u64,
}

impl FileSettings {
    fn from(cfg: &smkvm_config::Transfer) -> FileSettings {
        FileSettings {
            enabled: cfg.enabled,
            directory: smkvm_config::paths::expand_home(&cfg.directory),
            max_bytes: cfg.max_bytes,
        }
    }
}

/// Who is waiting for files being pulled: an application pasting, or a drag
/// that will drop them once they are here.
enum Delivery {
    Paste(std::sync::mpsc::Sender<Result<Vec<u8>, String>>),
    Drop,
}

/// Files being pulled for a paste or a drop on this machine.
struct Incoming {
    id: TransferId,
    offer: FileOffer,
    landing: Landing,
    /// The entry being written, or the next to start.
    index: usize,
    current: Option<Arriving>,
    delivery: Delivery,
    /// More pastes of these same files, asked for while they were arriving:
    /// they get the same answer when they have.
    also: Vec<std::sync::mpsc::Sender<Result<Vec<u8>, String>>>,
    started: Instant,
}

/// Files that landed for a paste, so another paste of the same copy can be
/// given them without fetching them again.
struct Pasted {
    id: TransferId,
    /// What the manifest named, exactly: the number alone is not enough
    /// for something that has to be right.
    named: Vec<smkvm_proto::FileEntry>,
    top_level: Vec<PathBuf>,
    /// Every entry as landed, with whether it is a folder: written down
    /// again when handed to another paste.
    entries: Vec<(PathBuf, bool)>,
    /// Every file, with the size and modification time it landed with.
    files: Vec<(PathBuf, u64, Option<std::time::SystemTime>)>,
}

impl Pasted {
    /// Still there, every one, exactly as it arrived.
    fn intact(&self) -> bool {
        self.files.iter().all(|(path, bytes, modified)| {
            std::fs::symlink_metadata(path)
                .is_ok_and(|m| m.is_file() && m.len() == *bytes && m.modified().ok() == *modified)
        }) && self.top_level.iter().all(|p| p.exists())
    }
}

/// Hands over exactly what it was made with. For files that have landed from
/// a drop: their list goes on the clipboard so a paste places them too.
struct Fixed(Vec<u8>);

impl Fetch for Fixed {
    fn fetch(&self, format: &ClipFormat) -> smkvm_clipboard::Result<Vec<u8>> {
        match format {
            ClipFormat::Uris => Ok(self.0.clone()),
            other => Err(ClipboardError::Refused(other.clone())),
        }
    }
}

/// The clipboard side of a daemon, whichever role it plays.
pub struct Sharing {
    me: DeviceId,
    role: Role,
    exchange: Exchange,
    transfer: Transfer,
    files: FileSettings,
    live: Option<Live>,
    changes: mpsc::Receiver<Available>,
    /// Whether the watcher is still there to report changes.
    watching: bool,
    wanted_tx: mpsc::Sender<Wanted>,
    wanted: mpsc::Receiver<Wanted>,
    pulls_tx: mpsc::Sender<PullFiles>,
    pulls: mpsc::Receiver<PullFiles>,
    reads_tx: mpsc::Sender<ReadDone>,
    reads: mpsc::Receiver<ReadDone>,
    tickets: HashMap<u64, std::sync::mpsc::Sender<Result<Vec<u8>, ClipError>>>,
    next_ticket: u64,
    /// Manifests this machine has offered, newest last, and where the files are.
    offered: VecDeque<Offered>,
    next_transfer: u64,
    incoming: Option<Incoming>,
    /// Manifests offered for a drag. Nothing put them on the clipboard, so a
    /// request for them is answered from here.
    synthetic: HashMap<ClipSeq, Vec<u8>>,
    /// Requests whose answer is a manifest to drop here, not to paste.
    drop_tickets: HashSet<u64>,
    /// A drag the cursor arrived with, whose offer has not arrived yet.
    pending_drop: Option<ClipSeq>,
    /// Files that have just landed from a drop, for the daemon to take.
    landed: Option<Vec<PathBuf>>,
    /// Files that landed for recent pastes, newest last.
    pasted: VecDeque<Pasted>,
    /// Where the files landed for pastes are written down until they go.
    pasted_log: PathBuf,
    /// When that record was last swept; once an hour is plenty.
    swept_at: Option<Instant>,
}

impl Sharing {
    /// Start sharing, with whatever this platform can provide.
    ///
    /// Without backends the exchange still runs: a server with no clipboard of
    /// its own still carries offers between its clients.
    pub fn start(
        me: DeviceId,
        role: Role,
        cfg: &smkvm_config::Clipboard,
        files: &smkvm_config::Transfer,
        backends: Option<Backends>,
    ) -> Sharing {
        let (changes_tx, changes) = mpsc::channel(16);
        let (wanted_tx, wanted) = mpsc::channel(16);
        let (pulls_tx, pulls) = mpsc::channel(4);
        let (reads_tx, reads) = mpsc::channel(16);

        let mut exchange = Exchange::new(me, formats_from_names(&cfg.formats), cfg.max_bytes);
        exchange.set_enabled(cfg.enabled);

        let live = backends.map(|b| {
            let mut watch = b.watch;
            if let Err(e) = std::thread::Builder::new()
                .name("smkvm-clipboard-watch".into())
                .spawn(move || {
                    while let Some(available) = watch.next_change() {
                        if changes_tx.blocking_send(available).is_err() {
                            break;
                        }
                    }
                    debug!("the clipboard can no longer be watched");
                })
            {
                warn!("could not start watching the clipboard: {e}");
            }
            Live {
                write: b.write,
                read: Arc::new(Mutex::new(b.read)),
            }
        });
        if live.is_none() {
            info!("no clipboard on this machine; copies elsewhere are still carried between the others");
        }

        let sharing = Sharing {
            me,
            role,
            exchange,
            transfer: Transfer::new(me, None),
            files: FileSettings::from(files),
            watching: live.is_some(),
            live,
            changes,
            wanted_tx,
            wanted,
            pulls_tx,
            pulls,
            reads_tx,
            reads,
            tickets: HashMap::new(),
            next_ticket: 1,
            offered: VecDeque::new(),
            // Not from one: a transfer number that repeats after a restart
            // would let another machine hand over files from before it, as
            // a copy number repeating did. See `first_counter`.
            next_transfer: smkvm_core::exchange::first_counter(),
            incoming: None,
            synthetic: HashMap::new(),
            drop_tickets: HashSet::new(),
            pending_drop: None,
            landed: None,
            pasted: VecDeque::new(),
            pasted_log: smkvm_config::paths::state_dir().join(PASTED_LOG),
            swept_at: None,
        };
        let mut sharing = sharing;
        sharing.sweep_pasted();
        sharing
    }

    /// Delete the files fetched for pastes that have been kept long enough
    /// and are untouched; see [`pasted`].
    fn sweep_pasted(&mut self) {
        self.look_after_pasted(Vec::new());
    }

    /// Write down `entries` just landed for a paste, if any, and sweep what
    /// is due, at most hourly -- both off the loop, which carries the
    /// person's input: a folder of thousands of files is thousands of lines
    /// to read and as many deletions.
    fn look_after_pasted(&mut self, entries: Vec<(PathBuf, bool)>) {
        let sweep = !self
            .swept_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(60 * 60));
        if sweep {
            self.swept_at = Some(Instant::now());
        }
        if entries.is_empty() && !sweep {
            return;
        }
        let log = self.pasted_log.clone();
        let root = self.files.directory.clone();
        let started = std::thread::Builder::new()
            .name("smkvm-pasted-files".into())
            .spawn(move || {
                // One at a time: a sweep rewrites the record whole, and a
                // line appended while it does would be lost.
                static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
                let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
                let now = std::time::SystemTime::now();
                if !entries.is_empty() {
                    if let Err(e) = pasted::record(&log, &entries, now) {
                        warn!(
                            log = %log.display(),
                            "could not write down the files fetched for a paste, so they will \
                             not be deleted in time: {e}"
                        );
                    }
                }
                if !sweep {
                    return;
                }
                match pasted::sweep(&log, &root, now, pasted::KEEP) {
                    Ok(swept) if swept.removed > 0 || swept.kept > 0 => info!(
                        removed = swept.removed,
                        bytes = swept.bytes,
                        kept_changed = swept.kept,
                        days = pasted::KEEP.as_secs() / 86_400,
                        "files fetched for pastes that long ago were deleted; any changed since \
                         were left where they are"
                    ),
                    Ok(_) => {}
                    Err(e) => warn!(
                        log = %log.display(),
                        "could not look after the files fetched for pastes: {e}"
                    ),
                }
            });
        if let Err(e) = started {
            warn!("could not start looking after the files fetched for pastes: {e}");
        }
    }

    pub fn files_enabled(&self) -> bool {
        self.files.enabled
    }

    /// Files were picked up from a drag as the cursor left this machine.
    ///
    /// Offered to every other machine exactly as a copy would be; the
    /// manifest is kept here since nothing put it on the clipboard. Returns
    /// the sequence the offer travels under, for telling the machine the
    /// cursor arrived on that this is what it is carrying.
    pub fn drag_started(
        &mut self,
        paths: Vec<PathBuf>,
        now: Instant,
    ) -> (Option<ClipSeq>, Vec<(DeviceId, Bulk)>) {
        if !self.files.enabled {
            return (None, Vec::new());
        }
        let id = TransferId {
            device: self.me,
            counter: self.next_transfer,
        };
        self.next_transfer += 1;
        let offered = match disk::describe(id, &paths) {
            Ok(offered) => offered,
            Err(e) => {
                warn!("could not describe the dragged files: {e}");
                return (None, Vec::new());
            }
        };
        let Ok(bytes) = smkvm_proto::encode_bare(&offered.offer) else {
            return (None, Vec::new());
        };
        info!(
            files = offered.offer.files.len(),
            bytes = offered.offer.total_bytes,
            "files picked up from a drag; offering them to the other machines"
        );
        self.offered.push_back(offered);
        while self.offered.len() > OFFERED_KEPT {
            self.offered.pop_front();
        }
        let (seq, outputs) = self.exchange.announce(vec![ClipFormat::Uris], now);
        if let Some(seq) = seq {
            self.synthetic.insert(seq, bytes);
            // The newest few by number, not those within a few numbers of
            // this one: every copy noticed takes a number, announced or not.
            while self.synthetic.len() > OFFERED_KEPT {
                let oldest = *self
                    .synthetic
                    .keys()
                    .min_by_key(|s| s.counter)
                    .expect("not empty");
                self.synthetic.remove(&oldest);
            }
        }
        let sends = self.apply(outputs);
        (seq, sends)
    }

    /// The cursor arrived here carrying the offer `seq`: pull its files now,
    /// without waiting for a paste, and drop them.
    pub fn drop_here(&mut self, seq: ClipSeq, now: Instant) -> Vec<(DeviceId, Bulk)> {
        if !self.files.enabled {
            debug!(
                ?seq,
                "the cursor arrived carrying files, but transfer is off here"
            );
            return Vec::new();
        }
        // The person carried this here, so it is theirs however late its
        // offer came: one already left alone is taken now, and one still on
        // its way will be let in.
        let outputs = self.exchange.handle(Input::Carried(seq), now);
        let mut sends = self.apply(outputs);
        if self.exchange.held_offer() != Some(seq) {
            // The notice can only follow the offer on the link, but the
            // server passes each on separately; the offer is moments away.
            self.pending_drop = Some(seq);
            return sends;
        }
        self.pending_drop = None;
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        self.drop_tickets.insert(ticket);
        info!(
            ?seq,
            "the cursor arrived carrying files; fetching them to drop here"
        );
        let outputs = self.exchange.handle(
            Input::Wanted {
                ticket,
                seq,
                format: ClipFormat::Uris,
            },
            now,
        );
        sends.extend(self.apply(outputs));
        sends
    }

    /// Files that have just landed from a drop, once.
    pub fn take_landed(&mut self) -> Option<Vec<PathBuf>> {
        self.landed.take()
    }

    /// Take a changed configuration into use.
    pub fn reconfigure(&mut self, cfg: &smkvm_config::Clipboard, files: &smkvm_config::Transfer) {
        self.exchange.set_enabled(cfg.enabled);
        self.exchange.set_allowed(formats_from_names(&cfg.formats));
        self.exchange.set_max_bytes(cfg.max_bytes);
        self.files = FileSettings::from(files);
    }

    /// Wait for the clipboard side to have something to say.
    pub async fn next(&mut self) -> Happened {
        loop {
            tokio::select! {
                change = self.changes.recv(), if self.watching => match change {
                    Some(available) => return Happened::Changed(available),
                    None => self.watching = false,
                },
                Some(wanted) = self.wanted.recv() => return Happened::Wanted(wanted),
                Some(read) = self.reads.recv() => return Happened::Read(read),
                Some(pull) = self.pulls.recv() => return Happened::PullFiles(pull),
            }
        }
    }

    /// Act on it. Returns what has to go over the link, and to whom.
    pub fn on(&mut self, happened: Happened, now: Instant) -> Vec<(DeviceId, Bulk)> {
        let announcing = matches!(happened, Happened::Changed(_));
        let input = match happened {
            Happened::Changed(available) => {
                // Info, not debug. This is once per copy a person
                // makes -- human pace by definition -- and it is the
                // one line that says a notice crossed from whatever
                // noticed it into the part that tells other
                // machines. With a reader in the picture that
                // crossing spans two processes and a pipe, and while
                // it sat at debug the only way to tell "the notice
                // arrived and was acted on" from "the notice arrived
                // and stopped" was to notice what did *not* happen
                // afterwards.
                let mut formats = available.formats;
                let files_dropped = !self.files.enabled && formats.contains(&ClipFormat::Uris);
                if !self.files.enabled {
                    formats.retain(|f| *f != ClipFormat::Uris);
                }
                info!(
                    formats = ?formats,
                    "the clipboard here changed; telling the other machines{}",
                    if files_dropped {
                        " (files are switched off, so the file list is not offered)"
                    } else {
                        ""
                    }
                );
                Input::LocalChanged(formats)
            }
            Happened::Wanted(wanted) => {
                debug!(seq = ?wanted.seq, format = ?wanted.format, "something here is pasting");
                let ticket = self.next_ticket;
                self.next_ticket += 1;
                self.tickets.insert(ticket, wanted.reply);
                Input::Wanted {
                    ticket,
                    seq: wanted.seq,
                    format: wanted.format,
                }
            }
            Happened::Read(read) => {
                // A drag's manifest was made here and is already one; only a
                // list read off the clipboard has to be turned into one.
                let result = match read.described {
                    Some(described) => read.result.and_then(|_| self.manifest_for(described)),
                    None => read.result,
                };
                Input::ReadDone {
                    seq: read.seq,
                    format: read.format,
                    result,
                }
            }
            Happened::PullFiles(pull) => {
                return self.begin_pull(pull.offer, Delivery::Paste(pull.reply))
            }
        };
        let outputs = self.exchange.handle(input, now);
        let sends = self.apply(outputs);
        // What came of it, either way. An announcement that reaches nobody
        // and an announcement that was never made look identical from the
        // far end, and telling those two apart is the whole of the question
        // this is for. A copy is read before it is announced, so the
        // announcement usually goes out when that read comes back rather
        // than with the notice.
        let offers = sends
            .iter()
            .filter(|(_, msg)| matches!(msg, Bulk::ClipOffer(_)))
            .count();
        if offers > 0 {
            info!("told {offers} machine(s) about the copy");
        } else if announcing && !self.exchange.reading_a_copy() {
            info!(
                "nothing went out about it: it was the copy just put here from another \
                 machine coming back, it held nothing this machine shares, or no other \
                 machine is connected"
            );
        }
        sends
    }

    /// The cursor came here, or left: see [`Input::CursorHere`].
    pub fn cursor_here(&mut self, here: bool, now: Instant) {
        let outputs = self.exchange.handle(Input::CursorHere(here), now);
        // It changes only what is taken from now on; nothing is ever sent.
        let sends = self.apply(outputs);
        debug_assert!(sends.is_empty());
    }

    pub fn peer_up(&mut self, peer: DeviceId, now: Instant) -> Vec<(DeviceId, Bulk)> {
        if self.role == Role::Client {
            // A client's one peer is the server, through which every file
            // is fetched.
            self.transfer.set_hub(Some(peer));
        }
        let outputs = self.transfer.handle(TransferInput::PeerUp(peer));
        let mut sends = self.apply_transfer(outputs);
        let outputs = self.exchange.handle(Input::PeerUp(peer), now);
        sends.extend(self.apply(outputs));
        sends
    }

    pub fn peer_gone(&mut self, peer: DeviceId, now: Instant) -> Vec<(DeviceId, Bulk)> {
        let outputs = self.transfer.handle(TransferInput::PeerGone(peer));
        let mut sends = self.apply_transfer(outputs);
        let outputs = self.exchange.handle(Input::PeerGone(peer), now);
        sends.extend(self.apply(outputs));
        sends
    }

    pub fn peer_said(&mut self, from: DeviceId, msg: Bulk, now: Instant) -> Vec<(DeviceId, Bulk)> {
        match &msg {
            Bulk::ClipOffer(offer) => {
                debug!(seq = ?offer.seq, entries = offer.entries.len(), "another machine copied")
            }
            Bulk::ClipRequest {
                seq,
                format,
                offset,
            } => {
                debug!(?seq, ?format, offset, "another machine is pasting")
            }
            Bulk::ClipUnavailable {
                seq,
                format,
                reason,
            } => {
                debug!(
                    ?seq,
                    ?format,
                    ?reason,
                    "another machine would not hand the clipboard over"
                )
            }
            Bulk::FileRequest { id, index, offset } => {
                debug!(
                    ?id,
                    index, offset, "another machine wants a piece of a file"
                )
            }
            Bulk::FileAbort { id, reason } => debug!(?id, reason, "a transfer was called off"),
            _ => {}
        }
        if matches!(
            msg,
            Bulk::FileOffer(_)
                | Bulk::FileRequest { .. }
                | Bulk::FileChunk { .. }
                | Bulk::FileDone { .. }
                | Bulk::FileAbort { .. }
        ) {
            let outputs = self.transfer.handle(TransferInput::FromPeer { from, msg });
            return self.apply_transfer(outputs);
        }
        let outputs = self.exchange.handle(Input::FromPeer { from, msg }, now);
        let mut sends = self.apply(outputs);
        // A drag notice that got here before its offer waits for exactly this.
        if let Some(seq) = self.pending_drop {
            if self.exchange.held_offer() == Some(seq) {
                sends.extend(self.drop_here(seq, now));
            }
        }
        sends
    }

    fn apply(&mut self, outputs: Vec<Output>) -> Vec<(DeviceId, Bulk)> {
        let mut sends = Vec::new();
        for output in outputs {
            match output {
                Output::Send { to, msg } => sends.push((to, msg)),
                Output::OfferLocally { seq, mut formats } => {
                    let Some(live) = self.live.as_mut() else {
                        continue;
                    };
                    if !self.files.enabled {
                        formats.retain(|f| *f != ClipFormat::Uris);
                        if formats.is_empty() {
                            continue;
                        }
                    }
                    let source = Box::new(RemoteFetch {
                        seq,
                        ask: self.wanted_tx.clone(),
                        files: self.pulls_tx.clone(),
                    });
                    match live.write.offer(&formats, source) {
                        Ok(()) => debug!(?formats, "offering another machine's clipboard here"),
                        Err(e) => warn!("could not offer the clipboard here: {e}"),
                    }
                }
                Output::ReleaseLocally => {
                    if let Some(live) = self.live.as_mut() {
                        if let Err(e) = live.write.release() {
                            warn!("could not give the clipboard back: {e}");
                        }
                    }
                }
                Output::ReadLocal { seq, format } => self.read_local(seq, format),
                Output::Unreadable { formats, why } => warn!(
                    ?formats,
                    "a copy here could not be read ({}), so it was not offered to the other \
                     machines; nothing could have pasted it",
                    describe(&why)
                ),
                Output::Unchanged { formats } => info!(
                    ?formats,
                    "the clipboard here was taken again with what it already held -- another \
                     program sharing clipboards, or the desktop keeping a copy -- so the other \
                     machines were not told of a new copy"
                ),
                Output::Ignored { seq } => info!(
                    device = %seq.device.short(),
                    "a copy announced by another machine was left alone: the cursor had \
                     been here since before it arrived, so it is not taken to be the \
                     person's"
                ),
                Output::Deliver { ticket, result } if self.drop_tickets.remove(&ticket) => {
                    match result {
                        Ok(bytes) => match smkvm_proto::decode::<FileOffer>(&bytes) {
                            Ok(offer) => sends.extend(self.begin_pull(offer, Delivery::Drop)),
                            Err(_) => warn!("the dragged files' list is unreadable"),
                        },
                        Err(why) => {
                            warn!("the dragged files could not be fetched: {}", describe(&why))
                        }
                    }
                }
                Output::Deliver { ticket, result } => {
                    if let Err(why) = &result {
                        debug!(
                            ticket,
                            ?why,
                            local = ?self.exchange.local_offer(),
                            held = ?self.exchange.held_offer(),
                            "a paste here could not be served"
                        );
                    }
                    if let Some(reply) = self.tickets.remove(&ticket) {
                        let _ = reply.send(result);
                    }
                }
            }
        }
        sends
    }

    /// Read the local clipboard off the loop, and report back when done.
    fn read_local(&mut self, seq: ClipSeq, format: ClipFormat) {
        if format == ClipFormat::Uris {
            if let Some(bytes) = self.synthetic.get(&seq) {
                // A drag's manifest: made here, never on the clipboard.
                let _ = self.reads_tx.try_send(ReadDone {
                    seq,
                    format,
                    result: Ok(bytes.clone()),
                    described: None,
                });
                return;
            }
        }
        let Some(live) = self.live.as_ref() else {
            // Nothing to read from. Said straight away rather than left to
            // time out on the other machine.
            let _ = self.reads_tx.try_send(ReadDone {
                seq,
                format,
                result: Err(ClipError::OwnerRefused),
                described: None,
            });
            return;
        };
        let reader = live.read.clone();
        let done = self.reads_tx.clone();
        // A file list is turned into a manifest under a number of its own,
        // decided here, and the walk that describes it happens with the
        // read, off the loop.
        let describe_as = (format == ClipFormat::Uris).then(|| {
            let id = TransferId {
                device: self.me,
                counter: self.next_transfer,
            };
            self.next_transfer += 1;
            id
        });
        tokio::task::spawn_blocking(move || {
            let read = || match reader.lock() {
                Ok(mut reader) => reader.read(&format),
                Err(_) => Err(ClipboardError::Busy),
            };
            // Once more after a moment: the clipboard is held open by other
            // programs for moments at a time, the clipboard history right
            // after every copy among them.
            let result = read()
                .or_else(|_| {
                    std::thread::sleep(Duration::from_millis(250));
                    read()
                })
                .map_err(|e| {
                    warn!(?format, "could not read the clipboard: {e}");
                    from_backend(e)
                });
            let described = describe_as.map(|id| {
                let paths = match &result {
                    Ok(bytes) => local_paths(bytes),
                    Err(_) => Vec::new(),
                };
                if paths.is_empty() {
                    return Err(Undescribed::NothingHere);
                }
                disk::describe(id, &paths).map_err(|e| {
                    Undescribed::Unreadable(format!("could not describe the copied files: {e}"))
                })
            });
            let _ = done.blocking_send(ReadDone {
                seq,
                format,
                result,
                described,
            });
        });
    }

    /// Turn the list of paths an application copied here into the manifest
    /// the other machines are given, and remember where the files are.
    fn manifest_for(
        &mut self,
        described: Result<Offered, Undescribed>,
    ) -> Result<Vec<u8>, ClipError> {
        let offered = match described {
            Ok(offered) => offered,
            Err(Undescribed::NothingHere) => {
                debug!("the copied list names nothing on this machine; it goes as its text");
                return Err(ClipError::OwnerRefused);
            }
            Err(Undescribed::Unreadable(why)) => {
                warn!("{why}");
                return Err(ClipError::OwnerRefused);
            }
        };
        // The same files offered already -- the copy read again before it
        // was announced, Explorer setting one copy twice -- are offered
        // under the manifest they already have. A new entry each time pushed
        // out the one an offer already made points at, and a paste of it
        // was then told the files were no longer on offer.
        if let Some(known) = self.offered.iter().find(|o| {
            o.offer.files == offered.offer.files
                && o.paths == offered.paths
                && o.modified == offered.modified
        }) {
            return smkvm_proto::encode_bare(&known.offer).map_err(|_| ClipError::OwnerRefused);
        }
        info!(
            files = offered.offer.files.len(),
            bytes = offered.offer.total_bytes,
            "offering copied files to the other machines"
        );
        // Bare, because this travels as the contents of a clipboard format,
        // not as a frame of its own; `decode` on the other side expects that.
        let bytes =
            smkvm_proto::encode_bare(&offered.offer).map_err(|_| ClipError::OwnerRefused)?;
        self.offered.push_back(offered);
        while self.offered.len() > OFFERED_KEPT {
            self.offered.pop_front();
        }
        Ok(bytes)
    }

    fn apply_transfer(&mut self, outputs: Vec<TransferOutput>) -> Vec<(DeviceId, Bulk)> {
        let mut sends = Vec::new();
        for output in outputs {
            match output {
                TransferOutput::Send { to, msg } => sends.push((to, msg)),
                TransferOutput::ReadFile {
                    to,
                    id,
                    index,
                    offset,
                } => sends.push((to, self.piece_of(id, index, offset))),
                TransferOutput::Chunk {
                    id,
                    index,
                    offset,
                    data,
                    last,
                } => sends.extend(self.piece_arrived(id, index, offset, data, last)),
                TransferOutput::Failed(id) => {
                    self.finish_pull(id, Err("the machine holding the files went away".into()))
                }
            }
        }
        sends
    }

    /// Read a piece of a file this machine offered, for another machine.
    fn piece_of(&self, id: TransferId, index: u32, offset: u64) -> Bulk {
        let refuse = |reason: &str| Bulk::FileAbort {
            id,
            reason: reason.to_owned(),
        };
        let Some(offered) = self.offered.iter().find(|o| o.offer.id == id) else {
            return refuse("those files are no longer on offer");
        };
        let Some((entry, path)) = offered
            .offer
            .files
            .get(index as usize)
            .zip(offered.paths.get(index as usize))
        else {
            return refuse("no such file in that copy");
        };
        if entry.is_dir {
            return refuse("that entry is a folder");
        }
        match disk::read_piece(path, offset) {
            Ok((data, last)) => Bulk::FileChunk {
                id,
                index,
                offset,
                data,
                last,
            },
            Err(e) => {
                warn!(path = %path.display(), "could not read a copied file: {e}");
                refuse("the file could not be read")
            }
        }
    }

    /// Files from elsewhere are wanted here -- pasted, or dropped: decide
    /// where they go and ask for the first piece.
    fn begin_pull(&mut self, offer: FileOffer, delivery: Delivery) -> Vec<(DeviceId, Bulk)> {
        let refuse = |delivery: Delivery, why: String| {
            warn!("{why}");
            if let Delivery::Paste(reply) = delivery {
                let _ = reply.send(Err(why));
            }
        };
        if !self.files.enabled {
            refuse(delivery, "file transfer is turned off here".into());
            return Vec::new();
        }
        if let Delivery::Paste(reply) = delivery {
            // The same copy pasted again: these files are here already.
            if let Some(earlier) = self
                .pasted
                .iter()
                .rev()
                .find(|p| p.id == offer.id && p.named == offer.files && p.intact())
            {
                info!(
                    files = offer.files.len(),
                    "pasting files already fetched for an earlier paste of the same copy"
                );
                let _ = reply.send(Ok(uri_list(&earlier.top_level)));
                // Wanted again, so kept from now.
                let entries = earlier.entries.clone();
                self.look_after_pasted(entries);
                return Vec::new();
            }
            // Asked for again while they are still on their way -- the
            // desktop reading a new clipboard at once, and then the person
            // pasting -- so this paste waits for the same files.
            if let Some(incoming) = self.incoming.as_mut().filter(|i| i.id == offer.id) {
                info!(
                    files = offer.files.len(),
                    "these files are already on their way here; this paste gets them too"
                );
                incoming.also.push(reply);
                return Vec::new();
            }
            return self.begin_pull_new(offer, Delivery::Paste(reply));
        }
        self.begin_pull_new(offer, delivery)
    }

    fn begin_pull_new(&mut self, offer: FileOffer, delivery: Delivery) -> Vec<(DeviceId, Bulk)> {
        let refuse = |delivery: Delivery, why: String| {
            warn!("{why}");
            if let Delivery::Paste(reply) = delivery {
                let _ = reply.send(Err(why));
            }
        };
        if self.incoming.is_some() {
            refuse(
                delivery,
                "another set of files is still arriving; try again when it has".into(),
            );
            return Vec::new();
        }
        let landing = match disk::plan_landing(&offer, &self.files.directory, self.files.max_bytes)
        {
            Ok(landing) => landing,
            Err(why) => {
                // Loud here as well as in the reply. The reply goes to
                // the machine that sent the files, whose log is the one
                // place the person will not look; without this, a
                // refused paste is a paste where nothing happened and
                // nothing anywhere says why.
                warn!(
                    files = offer.files.len(),
                    "files sent to this machine were refused: {why}"
                );
                refuse(delivery, format!("refusing the files: {why}"));
                return Vec::new();
            }
        };
        for (given, used) in &landing.renamed {
            // One line per file whose name had to change, so that a
            // person can tell why what they pasted is not called quite
            // what it was. This is the difference between a name that
            // is awkward and a name that is dangerous: awkward names
            // are cleaned and the file arrives.
            info!(
                given = %given,
                used = %used,
                "this name cannot be written here as it stands, so the file arrives renamed"
            );
        }
        info!(
            files = offer.files.len(),
            bytes = offer.total_bytes,
            into = %self.files.directory.display(),
            how = match delivery {
                Delivery::Paste(_) => "pasted",
                Delivery::Drop => "dropped",
            },
            "files are wanted here; fetching them"
        );
        self.incoming = Some(Incoming {
            id: offer.id,
            offer,
            landing,
            index: 0,
            also: Vec::new(),
            current: None,
            delivery,
            started: Instant::now(),
        });
        self.advance_pull()
    }

    /// Create whatever comes next -- folders and empty files need no bytes --
    /// and ask for the first piece of the next file that does.
    fn advance_pull(&mut self) -> Vec<(DeviceId, Bulk)> {
        let Some(incoming) = self.incoming.as_mut() else {
            return Vec::new();
        };
        while incoming.index < incoming.offer.files.len() {
            let entry = &incoming.offer.files[incoming.index];
            let path = &incoming.landing.paths[incoming.index];
            if entry.is_dir {
                if let Err(e) = std::fs::create_dir_all(path) {
                    let why = format!("could not create {}: {e}", path.display());
                    let id = incoming.id;
                    return self.fail_pull(id, why);
                }
                incoming.index += 1;
                continue;
            }
            match Arriving::create(path) {
                Ok(arriving) if entry.bytes == 0 => {
                    if let Err(e) = arriving.finish() {
                        let why = format!("could not write {}: {e}", path.display());
                        let id = incoming.id;
                        return self.fail_pull(id, why);
                    }
                    incoming.index += 1;
                }
                Ok(arriving) => {
                    incoming.current = Some(arriving);
                    let id = incoming.id;
                    let index = incoming.index as u32;
                    let outputs = self.transfer.handle(TransferInput::Pull {
                        id,
                        index,
                        offset: 0,
                    });
                    return self.apply_transfer(outputs);
                }
                Err(e) => {
                    let why = format!("could not create {}: {e}", path.display());
                    let id = incoming.id;
                    return self.fail_pull(id, why);
                }
            }
        }
        // Everything has landed.
        let incoming = self.incoming.take().expect("checked above");
        info!(
            files = incoming.offer.files.len(),
            bytes = incoming.offer.total_bytes,
            took_ms = incoming.started.elapsed().as_millis() as u64,
            into = %self.files.directory.display(),
            "the files have all arrived"
        );
        let list = uri_list(&incoming.landing.top_level);
        for reply in &incoming.also {
            let _ = reply.send(Ok(list.clone()));
        }
        if matches!(incoming.delivery, Delivery::Paste(_)) {
            self.remember_pasted(&incoming);
        }
        match incoming.delivery {
            Delivery::Paste(reply) => {
                let _ = reply.send(Ok(list));
            }
            Delivery::Drop => {
                // Whether or not the drop itself can be made where the
                // pointer is, the files are here now, and a paste places
                // them: so their list goes on the clipboard too.
                if let Some(live) = self.live.as_mut() {
                    if let Err(e) = live.write.offer(&[ClipFormat::Uris], Box::new(Fixed(list))) {
                        warn!("could not put the landed files on the clipboard: {e}");
                    }
                }
                self.landed = Some(incoming.landing.top_level);
            }
        }
        Vec::new()
    }

    fn piece_arrived(
        &mut self,
        id: TransferId,
        index: u32,
        offset: u64,
        data: Vec<u8>,
        last: bool,
    ) -> Vec<(DeviceId, Bulk)> {
        let Some(incoming) = self.incoming.as_mut() else {
            return Vec::new();
        };
        if incoming.id != id || incoming.index as u32 != index {
            return Vec::new();
        }
        let Some(current) = incoming.current.as_mut() else {
            return Vec::new();
        };
        if let Err(e) = current.append(offset, &data) {
            return self.fail_pull(id, format!("could not write the arriving file: {e}"));
        }
        let expected = incoming.offer.files[incoming.index].bytes;
        if current.written() > expected {
            return self.fail_pull(id, "a file arrived larger than it was said to be".into());
        }
        if !last {
            let offset = current.written();
            let outputs = self
                .transfer
                .handle(TransferInput::Pull { id, index, offset });
            return self.apply_transfer(outputs);
        }
        if current.written() != expected {
            return self.fail_pull(id, "a file arrived shorter than it was said to be".into());
        }
        if let Some(done) = incoming.current.take() {
            if let Err(e) = done.finish() {
                return self.fail_pull(id, format!("could not finish writing a file: {e}"));
            }
        }
        incoming.index += 1;
        self.advance_pull()
    }

    fn fail_pull(&mut self, id: TransferId, why: String) -> Vec<(DeviceId, Bulk)> {
        warn!("{why}");
        self.finish_pull(id, Err(why));
        let outputs = self.transfer.handle(TransferInput::Drop(id));
        self.apply_transfer(outputs)
    }

    fn finish_pull(&mut self, id: TransferId, result: Result<Vec<u8>, String>) {
        if self.incoming.as_ref().is_some_and(|i| i.id == id) {
            let incoming = self.incoming.take().expect("checked");
            // Whatever was half written is not left looking like a file.
            if incoming.current.is_some() {
                let _ = std::fs::remove_file(&incoming.landing.paths[incoming.index]);
            }
            for reply in &incoming.also {
                let _ = reply.send(result.clone());
            }
            if let Delivery::Paste(reply) = incoming.delivery {
                let _ = reply.send(result);
            }
        }
    }

    /// Files have landed for a paste: remember them for the next paste of
    /// the same copy, and write them down so they go in their time.
    fn remember_pasted(&mut self, incoming: &Incoming) {
        let entries: Vec<(PathBuf, bool)> = incoming
            .landing
            .paths
            .iter()
            .cloned()
            .zip(incoming.offer.files.iter().map(|f| f.is_dir))
            .collect();
        let files = incoming
            .landing
            .paths
            .iter()
            .zip(incoming.offer.files.iter())
            .filter(|(_, f)| !f.is_dir)
            .map(|(p, f)| {
                let modified = std::fs::symlink_metadata(p).and_then(|m| m.modified()).ok();
                (p.clone(), f.bytes, modified)
            })
            .collect();
        self.pasted.push_back(Pasted {
            id: incoming.id,
            named: incoming.offer.files.clone(),
            entries: entries.clone(),
            top_level: incoming.landing.top_level.clone(),
            files,
        });
        while self.pasted.len() > PASTES_KEPT {
            self.pasted.pop_front();
        }
        self.look_after_pasted(entries);
    }
}
