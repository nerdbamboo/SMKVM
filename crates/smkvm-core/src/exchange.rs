//! Carrying the clipboard between machines.
//!
//! Every machine watches its own clipboard. A copy produces an *offer* -- a
//! description of what is available, nothing more -- which travels to the
//! others, and each of them puts that offer on its own clipboard. Only when
//! something pastes are the contents fetched, one chunk at a time, from
//! wherever they actually are. A screenshot that is never pasted costs one
//! small message.
//!
//! The server is the hub. A client speaks only to the server; an offer from
//! one client reaches the others by way of the server, which holds the offer
//! itself and fetches on their behalf when they paste. That keeps a client
//! from ever needing to know how many other machines there are.
//!
//! Like the rest of this crate this is a state machine: inputs go in, outputs
//! come out, and nothing here touches a socket or a clipboard. The same code
//! runs on both ends -- a client is simply a hub with one peer.

use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

use smkvm_layout::DeviceId;
use smkvm_proto::{Bulk, ClipEntry, ClipError, ClipFormat, ClipOffer, ClipSeq, MAX_CHUNK_DATA};

/// Things that happen to the exchange.
#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// A machine's link is up and can carry clipboard traffic.
    PeerUp(DeviceId),
    PeerGone(DeviceId),
    /// Something was copied on this machine, and these formats are available.
    LocalChanged(Vec<ClipFormat>),
    /// A clipboard message arrived from a machine.
    FromPeer {
        from: DeviceId,
        msg: Bulk,
    },
    /// Something on this machine is pasting an offer we hold from elsewhere.
    ///
    /// `ticket` is the caller's; it comes back on [`Output::Deliver`].
    Wanted {
        ticket: u64,
        seq: ClipSeq,
        format: ClipFormat,
    },
    /// The local clipboard has been read, in answer to [`Output::ReadLocal`].
    ReadDone {
        seq: ClipSeq,
        format: ClipFormat,
        result: Result<Vec<u8>, ClipError>,
    },
    /// The cursor came to this machine (`true`) or left it (`false`).
    ///
    /// While it is here the person is here, and a copy announced by another
    /// machine is not one they made. Only a client says this; a hub that is
    /// never told takes and passes on every offer, as it always has.
    CursorHere(bool),
    /// The cursor arrived here carrying the offer `seq`, by dragging it. That
    /// makes it the person's, however late it arrived: an offer left alone is
    /// taken after all, and one still on its way will be let in.
    Carried(ClipSeq),
}

/// What should be done about it.
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    Send {
        to: DeviceId,
        msg: Bulk,
    },
    /// Put this offer on the local clipboard. Its contents are fetched through
    /// [`Input::Wanted`] when something pastes.
    OfferLocally {
        seq: ClipSeq,
        formats: Vec<ClipFormat>,
    },
    /// Stop offering: whatever was offered can no longer be fetched.
    ReleaseLocally,
    /// Read this format of the local clipboard and answer with
    /// [`Input::ReadDone`].
    ReadLocal {
        seq: ClipSeq,
        format: ClipFormat,
    },
    /// The answer to an [`Input::Wanted`].
    Deliver {
        ticket: u64,
        result: Result<Vec<u8>, ClipError>,
    },
    /// An offer from elsewhere was left alone, because the person has been at
    /// this machine since before it could have been made. Nothing to carry
    /// out; said so that it can be seen.
    Ignored {
        seq: ClipSeq,
    },
    /// The clipboard here changed hands but holds what it already held, so
    /// nothing was announced. Nothing to carry out; said so that it can be
    /// seen.
    Unchanged {
        formats: Vec<ClipFormat>,
    },
    /// A copy here could not be read, so it was not announced: nobody
    /// anywhere could have pasted it. Said so that it can be seen.
    Unreadable {
        formats: Vec<ClipFormat>,
        why: ClipError,
    },
}

/// Which spelling of a format the configuration uses.
///
/// Anything unrecognised is ignored rather than refused: a format this build
/// cannot carry is not a reason to carry nothing.
pub fn formats_from_names(names: &[String]) -> Vec<ClipFormat> {
    let mut out = Vec::new();
    for name in names {
        let format = match name.trim().to_ascii_lowercase().as_str() {
            "text" | "plain" => ClipFormat::Text,
            "html" => ClipFormat::Html,
            "image" | "png" | "images" => ClipFormat::Png,
            "files" | "uris" | "file" => ClipFormat::Uris,
            _ => continue,
        };
        if !out.contains(&format) {
            out.push(format);
        }
    }
    out
}

/// An offer this machine currently holds on its own clipboard, from elsewhere.
#[derive(Debug, Clone, PartialEq)]
struct Held {
    seq: ClipSeq,
    /// The machine to fetch from. Not necessarily the one that copied: a
    /// client fetches everything through the server.
    from: DeviceId,
    formats: Vec<ClipFormat>,
    /// The hashes the offer came with, by format, passed on as they came.
    hashes: Vec<(ClipFormat, Digest)>,
    /// When the offer was put on the local clipboard, so a change notice that
    /// is merely our own offer arriving can be told from a real copy.
    placed: Instant,
}

/// Where this process starts numbering its copies.
///
/// Not at zero. A copy that has arrived on another machine outlives the link
/// it came over, and a machine takes an offer whose number it already holds
/// as the same copy, contents and all -- so a restarted machine numbering
/// from zero again had its first new copy pasted elsewhere as the old one,
/// with nothing said. Microseconds of the wall clock do not repeat across
/// restarts, even a clock hours wrong at boot: a clash needs the very same
/// number, not merely a smaller one.
pub fn first_counter() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// BLAKE3 of some contents: what [`ClipEntry::hash`] carries.
type Digest = [u8; 32];

fn digest(bytes: &[u8]) -> Digest {
    blake3::hash(bytes).into()
}

/// A copy noticed here, being read before anybody is told of it.
///
/// A change notice says only that the clipboard changed hands. Another
/// program that shares clipboards between the same machines -- a remote
/// desktop, a phone link -- takes it again with exactly what it held, every
/// time this program puts something on it, and the compositor on Linux takes
/// it again once or twice for every copy. Announced, each of those is a new
/// copy for the other machines, which take it, which the other program sees
/// and sends back: a loop, four to six times a second, in which every paste
/// asks for a copy already replaced. So the contents are looked at first, and
/// a change to what is already here is not news.
#[derive(Debug, Clone, PartialEq)]
struct Probe {
    seq: ClipSeq,
    formats: Vec<ClipFormat>,
    /// The one format read to decide.
    format: ClipFormat,
}

/// Which format to read to tell a copy from the same contents again: the
/// one that says what was copied. A file list comes first when there is
/// one: a file manager offers the paths as text beside it, and the same
/// path copied again after the file was edited is a new copy.
fn probe_format(formats: &[ClipFormat]) -> Option<ClipFormat> {
    [
        ClipFormat::Uris,
        ClipFormat::Text,
        ClipFormat::Html,
        ClipFormat::Png,
    ]
    .into_iter()
    .find(|f| formats.contains(f))
}

/// The hash that stands for `bytes` of `format`.
///
/// A file list travels as a manifest, and a manifest is made afresh on every
/// read, under a new transfer number. What identifies the copy is the files
/// it names -- their names, sizes and which are folders -- so that is what
/// is hashed. Explorer puts one file copy on the clipboard twice, a second
/// or so apart; hashing the number too made those two copies, and the
/// machines that took both fetched the files twice.
fn digest_of(format: &ClipFormat, bytes: &[u8]) -> Digest {
    if *format == ClipFormat::Uris {
        if let Ok(offer) = smkvm_proto::decode::<smkvm_proto::FileOffer>(bytes) {
            let mut hasher = blake3::Hasher::new();
            for file in &offer.files {
                hasher.update(&(file.path.len() as u64).to_le_bytes());
                hasher.update(file.path.as_bytes());
                hasher.update(&file.bytes.to_le_bytes());
                hasher.update(&[u8::from(file.is_dir)]);
            }
            return hasher.finalize().into();
        }
    }
    if matches!(format, ClipFormat::Text | ClipFormat::Html) {
        // The same text with Windows' line endings or with Linux's: another
        // program carrying clipboards between the two converts them on the
        // way, and the loop this hash exists to stop would go on.
        let mut hasher = blake3::Hasher::new();
        let mut rest = bytes;
        while let Some(at) = rest.windows(2).position(|w| w == b"\r\n") {
            hasher.update(&rest[..at]);
            hasher.update(b"\n");
            rest = &rest[at + 2..];
        }
        hasher.update(rest);
        return hasher.finalize().into();
    }
    digest(bytes)
}

/// Contents on their way from another machine.
#[derive(Debug)]
struct Fetching {
    from: DeviceId,
    buf: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
enum Waiter {
    /// Something on this machine pasting.
    Ticket(u64),
    /// Another machine asking for a chunk.
    Relay { to: DeviceId, offset: u64 },
}

#[derive(Debug, Clone, PartialEq)]
struct Waiting {
    seq: ClipSeq,
    format: ClipFormat,
    who: Waiter,
}

/// How long after placing an offer a change notice is taken to be that very
/// offer coming back round, rather than somebody copying something new.
///
/// The platform backends already suppress their own notices where they can;
/// this catches the ones they cannot, and is short enough that a real copy a
/// moment later still gets through.
const ECHO_WINDOW: Duration = Duration::from_millis(750);

/// How long after the cursor arrives an offer from elsewhere is still taken.
///
/// A copy is announced when it is noticed, which can be a moment after the
/// person copied and moved on, so the cursor may get here first. Past this,
/// the person has been here since before anything elsewhere could have been
/// copied by them. A copy noticed later still -- an X11 application slow to
/// say what it holds can take up to five seconds -- and carried across at
/// once is left alone; a drag is not, since its notice says whose it is.
const ARRIVAL_GRACE: Duration = Duration::from_secs(2);

pub struct Exchange {
    me: DeviceId,
    peers: BTreeSet<DeviceId>,
    counter: u64,
    allowed: Vec<ClipFormat>,
    max_bytes: u64,
    enabled: bool,

    /// What this machine's own clipboard is offering, if anything.
    local: Option<(ClipSeq, Vec<ClipFormat>)>,
    /// The hash of one format of `local`, when it was read before being
    /// announced.
    local_digest: Option<(ClipFormat, Digest)>,
    /// A copy noticed here and being read before it is announced.
    probe: Option<Probe>,
    /// The offer from elsewhere that this machine's clipboard currently holds.
    remote: Option<Held>,
    /// Contents that can be served straight away: our own clipboard once read,
    /// and anything fetched from elsewhere. Only the current offers' entries
    /// are kept, so this never grows past a couple of pastes' worth.
    cache: HashMap<(ClipSeq, ClipFormat), Vec<u8>>,
    reading: BTreeSet<(ClipSeq, ClipFormat)>,
    fetching: HashMap<(ClipSeq, ClipFormat), Fetching>,
    waiting: Vec<Waiting>,
    /// Since when the cursor has been on this machine, while it is.
    here_since: Option<Instant>,
    /// The last offer from elsewhere that was left alone, and who passed it
    /// on: a drag carried here may yet claim it, and the same offer sent
    /// again is left alone again.
    left_alone: Option<(DeviceId, ClipOffer)>,
    /// An offer the cursor arrived carrying before the offer itself did.
    carried: Option<ClipSeq>,
}

impl Exchange {
    pub fn new(me: DeviceId, allowed: Vec<ClipFormat>, max_bytes: u64) -> Exchange {
        Exchange {
            me,
            peers: BTreeSet::new(),
            counter: first_counter(),
            allowed,
            max_bytes,
            enabled: true,
            local: None,
            local_digest: None,
            probe: None,
            remote: None,
            cache: HashMap::new(),
            reading: BTreeSet::new(),
            fetching: HashMap::new(),
            waiting: Vec::new(),
            here_since: None,
            left_alone: None,
            carried: None,
        }
    }

    /// Turn sharing on or off without losing track of the machines.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn set_allowed(&mut self, allowed: Vec<ClipFormat>) {
        self.allowed = allowed;
    }

    pub fn set_max_bytes(&mut self, max_bytes: u64) {
        self.max_bytes = max_bytes;
    }

    /// The offer this machine is currently making, if any.
    pub fn local_offer(&self) -> Option<ClipSeq> {
        self.local.as_ref().map(|(seq, _)| *seq)
    }

    /// The sequence the next copy here will travel under.
    pub fn next_seq(&self) -> ClipSeq {
        ClipSeq {
            device: self.me,
            counter: self.counter + 1,
        }
    }

    /// Whether a copy noticed here is being read before it is announced.
    pub fn reading_a_copy(&self) -> bool {
        self.probe.is_some()
    }

    /// The offer from elsewhere this machine currently holds, if any.
    pub fn held_offer(&self) -> Option<ClipSeq> {
        self.remote.as_ref().map(|h| h.seq)
    }

    pub fn handle(&mut self, input: Input, now: Instant) -> Vec<Output> {
        let mut out = Vec::new();
        match input {
            Input::PeerUp(peer) => self.peer_up(peer, &mut out),
            Input::PeerGone(peer) => self.peer_gone(peer, &mut out),
            Input::LocalChanged(formats) => self.local_changed(formats, now, &mut out),
            Input::FromPeer { from, msg } => self.peer_said(from, msg, now, &mut out),
            Input::Wanted {
                ticket,
                seq,
                format,
            } => self.wanted(ticket, seq, format, &mut out),
            Input::ReadDone {
                seq,
                format,
                result,
            } => self.read_done(seq, format, result, &mut out),
            // Only the arrival starts the clock; being told again that the
            // cursor is here must not hold the door open for longer.
            Input::CursorHere(true) => {
                self.here_since.get_or_insert(now);
            }
            Input::CursorHere(false) => self.here_since = None,
            Input::Carried(seq) => self.carried(seq, now, &mut out),
        }
        out
    }

    fn current_offer(&self) -> Option<ClipOffer> {
        if let Some((seq, formats)) = &self.local {
            let hashes: Vec<(ClipFormat, Digest)> = self.local_digest.iter().cloned().collect();
            return Some(offer(*seq, formats, &hashes));
        }
        self.remote
            .as_ref()
            .map(|h| offer(h.seq, &h.formats, &h.hashes))
    }

    /// The hash of `format` of the offer held from elsewhere: as it came with
    /// the offer, or of the contents once they have been fetched.
    fn held_digest(&self, format: &ClipFormat) -> Option<Digest> {
        let held = self.remote.as_ref()?;
        if let Some((_, d)) = held.hashes.iter().find(|(f, _)| f == format) {
            return Some(*d);
        }
        self.cache
            .get(&(held.seq, format.clone()))
            .map(|bytes| digest_of(format, bytes))
    }

    /// Whether this machine's clipboard already holds what was just read off
    /// it: `formats`, with `format` hashing to `seen`.
    fn holds_already(
        &self,
        formats: &[ClipFormat],
        format: &ClipFormat,
        seen: &Digest,
        here: &Digest,
    ) -> bool {
        let within = |held: &[ClipFormat]| formats.iter().all(|f| held.contains(f));
        if let Some((_, local)) = &self.local {
            if within(local)
                && self
                    .local_digest
                    .as_ref()
                    .is_some_and(|(f, d)| f == format && d == here)
            {
                return true;
            }
        }
        if let Some(held) = &self.remote {
            if within(&held.formats) && self.held_digest(format) == Some(*seen) {
                return true;
            }
        }
        false
    }

    fn peer_up(&mut self, peer: DeviceId, out: &mut Vec<Output>) {
        self.peers.insert(peer);
        if !self.enabled {
            return;
        }
        // A machine arriving gets whatever is on the clipboard now, so it does
        // not have to wait for the next copy to join in.
        let skip = self.remote.as_ref().map(|h| h.from);
        if let Some(current) = self.current_offer() {
            if skip != Some(peer) {
                out.push(Output::Send {
                    to: peer,
                    msg: Bulk::ClipOffer(current),
                });
            }
        }
    }

    fn peer_gone(&mut self, peer: DeviceId, out: &mut Vec<Output>) {
        self.peers.remove(&peer);
        let gone: Vec<(ClipSeq, ClipFormat)> = self
            .fetching
            .iter()
            .filter(|(_, f)| f.from == peer)
            .map(|(k, _)| k.clone())
            .collect();
        for key in gone {
            self.fetching.remove(&key);
            self.fail_waiters(&key.0, &key.1, ClipError::Cancelled, out);
        }
        // Nothing waiting on that machine can be answered any more, and a
        // relay to it has nowhere to go.
        self.waiting
            .retain(|w| !matches!(w.who, Waiter::Relay { to, .. } if to == peer));
        if self.remote.as_ref().is_some_and(|h| h.from == peer) {
            // What has already arrived stays: the link going -- the server
            // restarting, a network blip, this daemon stopping -- used to
            // empty the clipboard here of a copy that was already in hand,
            // and the person pasted nothing. Only the forms that never
            // arrived go, because nothing can fetch them now.
            //
            // The clipboard is not touched: taking it again with fewer forms
            // would empty what the platform has already rendered and kept --
            // on Windows that is what a closing daemon hands over to stay on
            // the clipboard after it -- and a form that never arrived is
            // answered at once from here as one that cannot be fetched.
            let held = self.remote.as_ref().expect("checked");
            let arrived = held
                .formats
                .iter()
                .any(|f| self.cache.contains_key(&(held.seq, f.clone())));
            if arrived {
                return;
            }
            let seq = self.remote.take().map(|h| h.seq);
            if let Some(seq) = seq {
                self.forget(seq, out);
            }
            out.push(Output::ReleaseLocally);
        }
    }

    /// Offer something this machine has that is not on its clipboard -- files
    /// picked up from a drag as the cursor left. Announced to every peer like
    /// a copy; the caller answers [`Output::ReadLocal`] for it itself. Returns
    /// the sequence the offer travels under, or `None` if nothing was offered.
    pub fn announce(
        &mut self,
        formats: Vec<ClipFormat>,
        now: Instant,
    ) -> (Option<ClipSeq>, Vec<Output>) {
        let mut out = Vec::new();
        // Not read first: these are files the cursor carried off, not
        // something that appeared on the clipboard, so there is nothing a
        // second sharer could have put back.
        let seq = self
            .usable_change(formats, now)
            .map(|formats| self.commit_local(None, formats, None, &mut out));
        (seq, out)
    }

    /// The formats of a change notice worth acting on, or `None` for one that
    /// says nothing new.
    fn usable_change(&self, formats: Vec<ClipFormat>, now: Instant) -> Option<Vec<ClipFormat>> {
        if !self.enabled {
            return None;
        }
        let formats: Vec<ClipFormat> = formats
            .into_iter()
            .filter(|f| self.allowed.contains(f))
            .collect();
        // A notice with nothing usable in it says nothing about what is
        // held. It is what a watcher reports when the owner did not answer in
        // time -- our own owner, busy fetching, included -- and what a copy
        // of some form this cannot carry looks like. Taking `local` or
        // `remote` away on its strength left peers offering a sequence this
        // machine had forgotten, and their next paste refused as stale.
        if formats.is_empty() {
            return None;
        }

        // Our own offer coming back round as a change. The backends catch this
        // where they can; where they cannot, it arrives moments after the
        // offer was placed and says nothing new.
        if let Some(held) = &self.remote {
            let echo = now.duration_since(held.placed) <= ECHO_WINDOW
                && formats.iter().all(|f| held.formats.contains(f));
            if echo {
                return None;
            }
        }
        Some(formats)
    }

    fn local_changed(&mut self, formats: Vec<ClipFormat>, now: Instant, out: &mut Vec<Output>) {
        let Some(formats) = self.usable_change(formats, now) else {
            return;
        };
        let Some(format) = probe_format(&formats) else {
            self.commit_local(None, formats, None, out);
            return;
        };
        // Read it before telling anybody: see [`Probe`]. A later notice
        // replaces this one, and the answer to this one is then ignored.
        self.counter += 1;
        let seq = ClipSeq {
            device: self.me,
            counter: self.counter,
        };
        self.probe = Some(Probe {
            seq,
            formats,
            format: format.clone(),
        });
        out.push(Output::ReadLocal { seq, format });
    }

    /// What reading a noticed copy found.
    fn probed(&mut self, probe: Probe, result: Result<Vec<u8>, ClipError>, out: &mut Vec<Output>) {
        if !self.enabled {
            return;
        }
        match result {
            Ok(bytes) => {
                let seen = digest_of(&probe.format, &bytes);
                // Against its own last copy a machine compares exactly what it
                // read. For a file list that is the manifest itself, which the
                // machine keeps the same only while the files are untouched
                // since -- the hash that travels cannot see an edit that kept
                // a file's size.
                let here = if probe.format == ClipFormat::Uris {
                    digest(&bytes)
                } else {
                    seen
                };
                if self.holds_already(&probe.formats, &probe.format, &seen, &here) {
                    out.push(Output::Unchanged {
                        formats: probe.formats,
                    });
                    return;
                }
                let keep = (bytes.len() as u64 <= self.max_bytes).then_some(bytes);
                self.commit_local(
                    Some(probe.seq),
                    probe.formats,
                    Some((probe.format, seen, here, keep)),
                    out,
                );
            }
            // A file list that names nothing here -- a browser offers a
            // copied link that way, beside its text -- cannot be pasted as
            // files anywhere, but the rest of the copy can. Read the next
            // form instead, and leave the list out of the offer.
            Err(ClipError::OwnerRefused | ClipError::Stale)
                if probe.format == ClipFormat::Uris
                    && probe.formats.iter().any(|f| *f != ClipFormat::Uris) =>
            {
                let formats: Vec<ClipFormat> = probe
                    .formats
                    .into_iter()
                    .filter(|f| *f != ClipFormat::Uris)
                    .collect();
                let format = probe_format(&formats).expect("something other than a list");
                self.probe = Some(Probe {
                    seq: probe.seq,
                    formats,
                    format: format.clone(),
                });
                out.push(Output::ReadLocal {
                    seq: probe.seq,
                    format,
                });
            }
            // Refused, or nothing there: not announced. A promise left
            // behind by a process that has gone answers every read with
            // nothing, and a restarted daemon took that for a copy and
            // replaced every other machine's good clipboard with it.
            Err(why @ (ClipError::OwnerRefused | ClipError::Stale)) => {
                out.push(Output::Unreadable {
                    formats: probe.formats,
                    why,
                })
            }
            // Busy, slow, or too big to read in one go: a real copy that
            // could not be looked at just now. Announced as it always was,
            // without a hash, and the paste will say what it finds.
            Err(_) => {
                self.commit_local(Some(probe.seq), probe.formats, None, out);
            }
        }
    }

    /// Make `formats` this machine's offer and tell every peer. `seq` is the
    /// one a probe already took, if there was one. Returns the offer's
    /// sequence.
    fn commit_local(
        &mut self,
        seq: Option<ClipSeq>,
        formats: Vec<ClipFormat>,
        read: Option<(ClipFormat, Digest, Digest, Option<Vec<u8>>)>,
        out: &mut Vec<Output>,
    ) -> ClipSeq {
        // A copy made since supersedes one still being read.
        self.probe = None;
        if let Some((old, _)) = self.local.take() {
            self.forget(old, out);
        }
        self.local_digest = None;
        // Whatever was held from elsewhere has been replaced on the clipboard
        // by the copy that just happened.
        if let Some(held) = self.remote.take() {
            self.forget(held.seq, out);
        }

        let seq = seq.unwrap_or_else(|| {
            self.counter += 1;
            ClipSeq {
                device: self.me,
                counter: self.counter,
            }
        });
        self.local = Some((seq, formats.clone()));
        let mut hashes = Vec::new();
        if let Some((format, seen, here, bytes)) = read {
            hashes.push((format.clone(), seen));
            self.local_digest = Some((format.clone(), here));
            // Already read, so the first paste anywhere need not read again.
            if let Some(bytes) = bytes {
                self.cache.insert((seq, format), bytes);
            }
        }
        let announcement = offer(seq, &formats, &hashes);
        for peer in &self.peers {
            out.push(Output::Send {
                to: *peer,
                msg: Bulk::ClipOffer(announcement.clone()),
            });
        }
        seq
    }

    fn peer_said(&mut self, from: DeviceId, msg: Bulk, now: Instant, out: &mut Vec<Output>) {
        match msg {
            Bulk::ClipOffer(offer) => self.offered(from, offer, now, out),
            Bulk::ClipRequest {
                seq,
                format,
                offset,
            } => self.requested(from, seq, format, offset, out),
            Bulk::ClipChunk {
                seq,
                format,
                offset,
                data,
                last,
            } => self.chunk_arrived(from, seq, format, offset, data, last, out),
            Bulk::ClipUnavailable {
                seq,
                format,
                reason,
            } => {
                if self
                    .fetching
                    .get(&(seq, format.clone()))
                    .is_some_and(|f| f.from == from)
                {
                    self.fetching.remove(&(seq, format.clone()));
                    self.fail_waiters(&seq, &format, reason, out);
                }
            }
            Bulk::ClipCancel { .. } => {}
            // Files travel through `Transfer`, and which machine a drag lands
            // on is the daemon's to know; neither is decided here.
            Bulk::FileOffer(_)
            | Bulk::FileRequest { .. }
            | Bulk::FileChunk { .. }
            | Bulk::FileDone { .. }
            | Bulk::FileAbort { .. }
            | Bulk::Dragging { .. } => {}
        }
    }

    fn offered(&mut self, from: DeviceId, offer: ClipOffer, now: Instant, out: &mut Vec<Output>) {
        if !self.enabled {
            return;
        }
        let formats = self.shareable(&offer);
        if formats.is_empty() {
            return;
        }
        let held = self.remote.as_ref().is_some_and(|h| h.seq == offer.seq);
        if self.carried == Some(offer.seq) {
            self.carried = None;
        } else if !held {
            // Left alone once, left alone again: the same offer sent a second
            // time is the hub saying what it holds to a machine that has just
            // come back. Taking it then -- while the hub took this machine's
            // own copy, sent the other way at the same moment -- left each
            // holding what the other had forgotten.
            if self
                .left_alone
                .as_ref()
                .is_some_and(|(_, o)| o.seq == offer.seq)
            {
                return;
            }
            // While the person is here, a copy elsewhere that could not even
            // be read where it was made is not theirs. One machine nobody was
            // using once announced its own clipboard a few hundred times a
            // day -- a promise of its own it could not keep, taken for a copy
            // -- and each time what had just been copied here was replaced
            // with something nobody could paste.
            //
            // A copy that was read and hashed where it was made is real, and
            // is taken wherever the cursor is: a machine with a keyboard of
            // its own -- a laptop -- is copied on directly while the cursor
            // shared by the desk is somewhere else, and refusing those left
            // the person pasting whatever they had copied before.
            let settled_here = self
                .here_since
                .is_some_and(|since| now.saturating_duration_since(since) > ARRIVAL_GRACE);
            let read_where_made = offer.entries.iter().any(|e| e.hash.is_some());
            if settled_here && !read_where_made {
                out.push(Output::Ignored { seq: offer.seq });
                self.left_alone = Some((from, offer));
                return;
            }
        }
        let hashes = hashes_of(&offer, &formats);
        self.take(from, offer.seq, formats, hashes, now, out);
    }

    /// The formats of an offer that this machine shares.
    fn shareable(&self, offer: &ClipOffer) -> Vec<ClipFormat> {
        offer
            .entries
            .iter()
            .map(|e| e.format.clone())
            .filter(|f| self.allowed.contains(f))
            .collect()
    }

    fn carried(&mut self, seq: ClipSeq, now: Instant, out: &mut Vec<Output>) {
        if self.remote.as_ref().is_some_and(|h| h.seq == seq) {
            return;
        }
        match self.left_alone.take() {
            Some((from, offer)) if offer.seq == seq => {
                let formats = self.shareable(&offer);
                if self.enabled && !formats.is_empty() {
                    let hashes = hashes_of(&offer, &formats);
                    self.take(from, seq, formats, hashes, now, out);
                }
            }
            other => {
                self.left_alone = other;
                self.carried = Some(seq);
            }
        }
    }

    /// Put an offer from elsewhere on this machine's clipboard, and pass it on.
    fn take(
        &mut self,
        from: DeviceId,
        seq: ClipSeq,
        formats: Vec<ClipFormat>,
        hashes: Vec<(ClipFormat, Digest)>,
        now: Instant,
        out: &mut Vec<Output>,
    ) {
        // A copy noticed here and still being read is older than this offer,
        // which has already replaced it on the clipboard.
        self.probe = None;
        // Whatever this machine was offering is superseded by the copy that
        // just happened elsewhere, exactly as a local copy would supersede it.
        if let Some((old, _)) = self.local.take() {
            self.forget(old, out);
        }
        self.local_digest = None;
        if let Some(held) = self.remote.take() {
            if held.seq != seq {
                self.forget(held.seq, out);
            }
        }
        self.remote = Some(Held {
            seq,
            from,
            formats: formats.clone(),
            hashes: hashes.clone(),
            placed: now,
        });
        out.push(Output::OfferLocally {
            seq,
            formats: formats.clone(),
        });
        // The hub passes it on. A client has no other peers, so this does
        // nothing there.
        let forwarded = offer(seq, &formats, &hashes);
        for peer in self.peers.iter().filter(|p| **p != from) {
            out.push(Output::Send {
                to: *peer,
                msg: Bulk::ClipOffer(forwarded.clone()),
            });
        }
    }

    fn requested(
        &mut self,
        from: DeviceId,
        seq: ClipSeq,
        format: ClipFormat,
        offset: u64,
        out: &mut Vec<Output>,
    ) {
        let key = (seq, format.clone());
        if let Some(data) = self.cache.get(&key) {
            out.push(Output::Send {
                to: from,
                msg: chunk(seq, format, data, offset),
            });
            return;
        }

        let ours = self
            .local
            .as_ref()
            .is_some_and(|(s, formats)| *s == seq && formats.contains(&format));
        if ours {
            self.waiting.push(Waiting {
                seq,
                format: format.clone(),
                who: Waiter::Relay { to: from, offset },
            });
            if self.reading.insert(key) {
                out.push(Output::ReadLocal { seq, format });
            }
            return;
        }

        let held_from = self
            .remote
            .as_ref()
            .filter(|h| h.seq == seq && h.formats.contains(&format) && h.from != from)
            .map(|h| h.from);
        if let Some(owner) = held_from {
            self.waiting.push(Waiting {
                seq,
                format: format.clone(),
                who: Waiter::Relay { to: from, offset },
            });
            self.start_fetch(owner, seq, format, out);
            return;
        }

        out.push(Output::Send {
            to: from,
            msg: Bulk::ClipUnavailable {
                seq,
                format,
                reason: ClipError::Stale,
            },
        });
    }

    fn wanted(&mut self, ticket: u64, seq: ClipSeq, format: ClipFormat, out: &mut Vec<Output>) {
        let key = (seq, format.clone());
        if let Some(data) = self.cache.get(&key) {
            out.push(Output::Deliver {
                ticket,
                result: Ok(data.clone()),
            });
            return;
        }
        let owner = self
            .remote
            .as_ref()
            .filter(|h| h.seq == seq && h.formats.contains(&format))
            .map(|h| h.from);
        let Some(owner) = owner else {
            out.push(Output::Deliver {
                ticket,
                result: Err(ClipError::Stale),
            });
            return;
        };
        self.waiting.push(Waiting {
            seq,
            format: format.clone(),
            who: Waiter::Ticket(ticket),
        });
        self.start_fetch(owner, seq, format, out);
    }

    fn start_fetch(
        &mut self,
        from: DeviceId,
        seq: ClipSeq,
        format: ClipFormat,
        out: &mut Vec<Output>,
    ) {
        let key = (seq, format.clone());
        if self.fetching.contains_key(&key) {
            return;
        }
        if !self.peers.contains(&from) {
            // Kept after its machine went, for what had arrived; this form
            // had not, and nobody can fetch it now. Said at once rather than
            // left to time out.
            self.fail_waiters(&seq, &format, ClipError::Stale, out);
            return;
        }
        self.fetching.insert(
            key,
            Fetching {
                from,
                buf: Vec::new(),
            },
        );
        out.push(Output::Send {
            to: from,
            msg: Bulk::ClipRequest {
                seq,
                format,
                offset: 0,
            },
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn chunk_arrived(
        &mut self,
        from: DeviceId,
        seq: ClipSeq,
        format: ClipFormat,
        offset: u64,
        data: Vec<u8>,
        last: bool,
        out: &mut Vec<Output>,
    ) {
        let key = (seq, format.clone());
        let Some(fetching) = self.fetching.get_mut(&key) else {
            return;
        };
        if fetching.from != from {
            return;
        }
        if offset != fetching.buf.len() as u64 {
            // Out of step. Nothing resynchronises a stream that has lost a
            // piece, so the fetch is given up rather than delivered wrong.
            self.fetching.remove(&key);
            out.push(Output::Send {
                to: from,
                msg: Bulk::ClipCancel {
                    seq,
                    format: format.clone(),
                },
            });
            self.fail_waiters(&seq, &format, ClipError::Cancelled, out);
            return;
        }
        fetching.buf.extend_from_slice(&data);
        let have = fetching.buf.len() as u64;
        if have > self.max_bytes {
            self.fetching.remove(&key);
            out.push(Output::Send {
                to: from,
                msg: Bulk::ClipCancel {
                    seq,
                    format: format.clone(),
                },
            });
            self.fail_waiters(
                &seq,
                &format,
                ClipError::TooLarge {
                    bytes: have,
                    limit: self.max_bytes,
                },
                out,
            );
            return;
        }
        if !last {
            out.push(Output::Send {
                to: from,
                msg: Bulk::ClipRequest {
                    seq,
                    format,
                    offset: have,
                },
            });
            return;
        }
        let done = self.fetching.remove(&key).expect("just looked it up");
        self.serve_waiters(seq, format, done.buf, out);
    }

    fn read_done(
        &mut self,
        seq: ClipSeq,
        format: ClipFormat,
        result: Result<Vec<u8>, ClipError>,
        out: &mut Vec<Output>,
    ) {
        if self
            .probe
            .as_ref()
            .is_some_and(|p| p.seq == seq && p.format == format)
        {
            let probe = self.probe.take().expect("just looked");
            self.probed(probe, result, out);
            return;
        }
        let key = (seq, format.clone());
        self.reading.remove(&key);
        let still_ours = self.local.as_ref().is_some_and(|(s, _)| *s == seq);
        match result {
            Ok(_) if !still_ours => self.fail_waiters(&seq, &format, ClipError::Stale, out),
            Ok(data) if data.len() as u64 > self.max_bytes => self.fail_waiters(
                &seq,
                &format,
                ClipError::TooLarge {
                    bytes: data.len() as u64,
                    limit: self.max_bytes,
                },
                out,
            ),
            Ok(data) => self.serve_waiters(seq, format, data, out),
            Err(e) => self.fail_waiters(&seq, &format, e, out),
        }
    }

    /// Contents have arrived: keep them, and answer everyone waiting.
    fn serve_waiters(
        &mut self,
        seq: ClipSeq,
        format: ClipFormat,
        data: Vec<u8>,
        out: &mut Vec<Output>,
    ) {
        let (ready, rest): (Vec<Waiting>, Vec<Waiting>) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition(|w| w.seq == seq && w.format == format);
        self.waiting = rest;
        for waiter in ready {
            match waiter.who {
                Waiter::Ticket(ticket) => out.push(Output::Deliver {
                    ticket,
                    result: Ok(data.clone()),
                }),
                Waiter::Relay { to, offset } => out.push(Output::Send {
                    to,
                    msg: chunk(seq, format.clone(), &data, offset),
                }),
            }
        }
        self.cache.insert((seq, format), data);
    }

    fn fail_waiters(
        &mut self,
        seq: &ClipSeq,
        format: &ClipFormat,
        why: ClipError,
        out: &mut Vec<Output>,
    ) {
        let (failed, rest): (Vec<Waiting>, Vec<Waiting>) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition(|w| w.seq == *seq && w.format == *format);
        self.waiting = rest;
        for waiter in failed {
            match waiter.who {
                Waiter::Ticket(ticket) => out.push(Output::Deliver {
                    ticket,
                    result: Err(why.clone()),
                }),
                Waiter::Relay { to, .. } => out.push(Output::Send {
                    to,
                    msg: Bulk::ClipUnavailable {
                        seq: *seq,
                        format: format.clone(),
                        reason: why.clone(),
                    },
                }),
            }
        }
    }

    /// An offer is over: nothing about it will be asked for or answered again.
    fn forget(&mut self, seq: ClipSeq, out: &mut Vec<Output>) {
        self.cache.retain(|(s, _), _| *s != seq);
        self.reading.retain(|(s, _)| *s != seq);
        let fetches: Vec<(ClipSeq, ClipFormat)> = self
            .fetching
            .keys()
            .filter(|(s, _)| *s == seq)
            .cloned()
            .collect();
        for key in fetches {
            if let Some(f) = self.fetching.remove(&key) {
                out.push(Output::Send {
                    to: f.from,
                    msg: Bulk::ClipCancel {
                        seq,
                        format: key.1.clone(),
                    },
                });
            }
        }
        let stale: Vec<ClipFormat> = self
            .waiting
            .iter()
            .filter(|w| w.seq == seq)
            .map(|w| w.format.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for format in stale {
            self.fail_waiters(&seq, &format, ClipError::Stale, out);
        }
    }
}

fn offer(seq: ClipSeq, formats: &[ClipFormat], hashes: &[(ClipFormat, Digest)]) -> ClipOffer {
    ClipOffer {
        seq,
        entries: formats
            .iter()
            .map(|f| ClipEntry {
                format: f.clone(),
                bytes: None,
                hash: hashes.iter().find(|(h, _)| h == f).map(|(_, d)| *d),
            })
            .collect(),
    }
}

/// The hashes an offer came with, for the formats this machine takes.
fn hashes_of(offer: &ClipOffer, formats: &[ClipFormat]) -> Vec<(ClipFormat, Digest)> {
    offer
        .entries
        .iter()
        .filter(|e| formats.contains(&e.format))
        .filter_map(|e| e.hash.map(|d| (e.format.clone(), d)))
        .collect()
}

/// The one chunk that answers a request for `offset`.
fn chunk(seq: ClipSeq, format: ClipFormat, data: &[u8], offset: u64) -> Bulk {
    let start = (offset as usize).min(data.len());
    let end = (start + MAX_CHUNK_DATA).min(data.len());
    Bulk::ClipChunk {
        seq,
        format,
        offset: start as u64,
        data: data[start..end].to_vec(),
        last: end >= data.len(),
    }
}

impl std::fmt::Debug for Exchange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Exchange")
            .field("peers", &self.peers.len())
            .field("local", &self.local.as_ref().map(|(s, _)| s))
            .field("held", &self.remote.as_ref().map(|h| h.seq))
            .field("cached", &self.cache.len())
            .field("fetching", &self.fetching.len())
            .field("waiting", &self.waiting.len())
            .finish()
    }
}
