//! The clipboard travelling between machines, with the server as the hub.
//!
//! No sockets and no clipboards: offers, requests and chunks are handed from
//! one exchange to another by the test, which is what lets the awkward parts
//! -- a paste on a machine two hops from the copy, a machine vanishing with a
//! fetch in flight, a copy that supersedes an offer mid-transfer -- be pinned
//! down exactly.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use smkvm_core::exchange::{formats_from_names, Input, Output};
use smkvm_core::Exchange;
use smkvm_layout::DeviceId;
use smkvm_proto::{Bulk, ClipError, ClipFormat, ClipSeq, MAX_CHUNK_DATA};

fn dev(n: u8) -> DeviceId {
    DeviceId::from_bytes([n; 32])
}

const SERVER: u8 = 1;
const A: u8 = 2;
const B: u8 = 3;

const ALL: &[ClipFormat] = &[
    ClipFormat::Text,
    ClipFormat::Html,
    ClipFormat::Png,
    ClipFormat::Uris,
];

const LIMIT: u64 = 64 * 1024 * 1024;

/// What one machine did that was not a message to another.
#[derive(Debug, Default)]
struct Local {
    offered: Vec<(ClipSeq, Vec<ClipFormat>)>,
    released: u32,
    reads: Vec<(ClipSeq, ClipFormat)>,
    delivered: Vec<(u64, Result<Vec<u8>, ClipError>)>,
    /// Offers from elsewhere it left alone.
    ignored: Vec<ClipSeq>,
    /// Changes it found to hold what was already here.
    unchanged: u32,
    /// Copies here it could not read, and so did not announce.
    unreadable: u32,
}

/// A server and two clients, with every message between them delivered in
/// order until nothing is left to deliver.
struct Desk {
    machines: Vec<(DeviceId, Exchange, Local)>,
    /// Messages in flight: (from, to, message).
    wire: VecDeque<(DeviceId, DeviceId, Bulk)>,
    /// What each machine's clipboard would hand over when read.
    contents: Vec<(DeviceId, ClipFormat, Vec<u8>)>,
    /// Machines whose clipboard cannot be read just now, and how it fails.
    failing: Vec<(DeviceId, ClipError)>,
    now: Instant,
}

impl Desk {
    fn new() -> Desk {
        let mut desk = Desk {
            machines: [SERVER, A, B]
                .iter()
                .map(|n| {
                    (
                        dev(*n),
                        Exchange::new(dev(*n), ALL.to_vec(), LIMIT),
                        Local::default(),
                    )
                })
                .collect(),
            wire: VecDeque::new(),
            contents: Vec::new(),
            failing: Vec::new(),
            now: Instant::now(),
        };
        // The clients connect to the server and the server sees them arrive.
        for client in [A, B] {
            desk.feed(SERVER, Input::PeerUp(dev(client)));
            desk.feed(client, Input::PeerUp(dev(SERVER)));
        }
        desk
    }

    fn feed(&mut self, who: u8, input: Input) {
        self.feed_quietly(who, input);
        self.settle();
    }

    /// Like `feed`, but what it sends is left on the wire, so whatever the
    /// other machines send before the next `settle` crosses it.
    fn feed_quietly(&mut self, who: u8, input: Input) {
        let now = self.now;
        let (id, exchange, local) = self
            .machines
            .iter_mut()
            .find(|(d, _, _)| *d == dev(who))
            .expect("a known machine");
        let id = *id;
        for output in exchange.handle(input, now) {
            match output {
                Output::Send { to, msg } => self.wire.push_back((id, to, msg)),
                Output::OfferLocally { seq, formats } => local.offered.push((seq, formats)),
                Output::ReleaseLocally => local.released += 1,
                Output::ReadLocal { seq, format } => local.reads.push((seq, format)),
                Output::Deliver { ticket, result } => local.delivered.push((ticket, result)),
                Output::Ignored { seq } => local.ignored.push(seq),
                Output::Unchanged { .. } => local.unchanged += 1,
                Output::Unreadable { .. } => local.unreadable += 1,
            }
        }
    }

    /// Deliver everything in flight, and answer every local read, until the
    /// desk is quiet.
    fn settle(&mut self) {
        loop {
            if let Some((from, to, msg)) = self.wire.pop_front() {
                let now = self.now;
                let (_, exchange, local) = self
                    .machines
                    .iter_mut()
                    .find(|(d, _, _)| *d == to)
                    .expect("a known machine");
                for output in exchange.handle(Input::FromPeer { from, msg }, now) {
                    match output {
                        Output::Send { to: next, msg } => self.wire.push_back((to, next, msg)),
                        Output::OfferLocally { seq, formats } => local.offered.push((seq, formats)),
                        Output::ReleaseLocally => local.released += 1,
                        Output::ReadLocal { seq, format } => local.reads.push((seq, format)),
                        Output::Deliver { ticket, result } => {
                            local.delivered.push((ticket, result))
                        }
                        Output::Ignored { seq } => local.ignored.push(seq),
                        Output::Unchanged { .. } => local.unchanged += 1,
                        Output::Unreadable { .. } => local.unreadable += 1,
                    }
                }
                continue;
            }
            // Reads are answered from what each machine's clipboard holds.
            let pending = self
                .machines
                .iter_mut()
                .find_map(|(d, _, local)| local.reads.pop().map(|r| (*d, r)));
            let Some((who, (seq, format))) = pending else {
                return;
            };
            let result = match self.failing.iter().find(|(d, _)| *d == who) {
                Some((_, why)) => Err(why.clone()),
                None => self
                    .contents
                    .iter()
                    .find(|(d, f, _)| *d == who && *f == format)
                    .map(|(_, _, bytes)| bytes.clone())
                    .ok_or(ClipError::OwnerRefused),
            };
            let now = self.now;
            let (_, exchange, local) = self
                .machines
                .iter_mut()
                .find(|(d, _, _)| *d == who)
                .expect("a known machine");
            for output in exchange.handle(
                Input::ReadDone {
                    seq,
                    format,
                    result,
                },
                now,
            ) {
                match output {
                    Output::Send { to, msg } => self.wire.push_back((who, to, msg)),
                    Output::OfferLocally { seq, formats } => local.offered.push((seq, formats)),
                    Output::ReleaseLocally => local.released += 1,
                    Output::ReadLocal { seq, format } => local.reads.push((seq, format)),
                    Output::Deliver { ticket, result } => local.delivered.push((ticket, result)),
                    Output::Ignored { seq } => local.ignored.push(seq),
                    Output::Unchanged { .. } => local.unchanged += 1,
                    Output::Unreadable { .. } => local.unreadable += 1,
                }
            }
        }
    }

    fn local(&self, who: u8) -> &Local {
        &self
            .machines
            .iter()
            .find(|(d, _, _)| *d == dev(who))
            .expect("a known machine")
            .2
    }

    fn local_mut(&mut self, who: u8) -> &mut Local {
        &mut self
            .machines
            .iter_mut()
            .find(|(d, _, _)| *d == dev(who))
            .expect("a known machine")
            .2
    }

    fn exchange(&self, who: u8) -> &Exchange {
        &self
            .machines
            .iter()
            .find(|(d, _, _)| *d == dev(who))
            .expect("a known machine")
            .1
    }

    /// `who` copies `contents`.
    fn copy(&mut self, who: u8, contents: Vec<(ClipFormat, Vec<u8>)>) {
        // The copy happened after any offer that was placed earlier.
        self.copy_after(who, Duration::from_secs(2), contents);
    }

    /// `who` copies `contents`, `after` from now.
    fn copy_after(&mut self, who: u8, after: Duration, contents: Vec<(ClipFormat, Vec<u8>)>) {
        self.contents.retain(|(d, _, _)| *d != dev(who));
        let formats: Vec<ClipFormat> = contents.iter().map(|(f, _)| f.clone()).collect();
        for (format, bytes) in contents {
            self.contents.push((dev(who), format, bytes));
        }
        self.now += after;
        self.feed(who, Input::LocalChanged(formats));
    }

    /// `who` announces something without having read it, `after` from now:
    /// what a drag's files are, and what an older build's copies were. Such
    /// an offer carries no hash.
    fn phantom_after(&mut self, who: u8, after: Duration, formats: Vec<ClipFormat>) {
        self.contents.retain(|(d, _, _)| *d != dev(who));
        self.now += after;
        let now = self.now;
        let (id, exchange, local) = self
            .machines
            .iter_mut()
            .find(|(d, _, _)| *d == dev(who))
            .expect("a known machine");
        let id = *id;
        let (_, outputs) = exchange.announce(formats, now);
        for output in outputs {
            match output {
                Output::Send { to, msg } => self.wire.push_back((id, to, msg)),
                Output::OfferLocally { seq, formats } => local.offered.push((seq, formats)),
                Output::ReleaseLocally => local.released += 1,
                Output::ReadLocal { seq, format } => local.reads.push((seq, format)),
                Output::Deliver { ticket, result } => local.delivered.push((ticket, result)),
                Output::Ignored { seq } => local.ignored.push(seq),
                Output::Unchanged { .. } => local.unchanged += 1,
                Output::Unreadable { .. } => local.unreadable += 1,
            }
        }
        self.settle();
    }

    /// `who`'s daemon stops and starts again: its link to the server goes,
    /// and comes back with a fresh exchange behind it.
    fn restart(&mut self, who: u8) {
        self.feed(SERVER, Input::PeerGone(dev(who)));
        let slot = self
            .machines
            .iter_mut()
            .find(|(d, _, _)| *d == dev(who))
            .expect("a known machine");
        slot.1 = Exchange::new(dev(who), ALL.to_vec(), LIMIT);
        slot.2 = Local::default();
        self.feed(SERVER, Input::PeerUp(dev(who)));
        self.feed(who, Input::PeerUp(dev(SERVER)));
    }

    /// The offer `who` currently holds from elsewhere.
    fn held(&self, who: u8) -> ClipSeq {
        self.exchange(who)
            .held_offer()
            .unwrap_or_else(|| panic!("{who} holds nothing"))
    }

    /// Something on `who` pastes `format`, and this is what it gets.
    fn paste(&mut self, who: u8, format: ClipFormat) -> Result<Vec<u8>, ClipError> {
        let seq = self.held(who);
        let ticket = 7000 + u64::from(who);
        self.feed(
            who,
            Input::Wanted {
                ticket,
                seq,
                format,
            },
        );
        let delivered = &mut self.local_mut(who).delivered;
        let at = delivered
            .iter()
            .position(|(t, _)| *t == ticket)
            .expect("something was delivered");
        delivered.remove(at).1
    }
}

#[test]
fn a_copy_on_a_client_is_offered_on_every_other_machine() {
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);

    let seq = desk.exchange(A).local_offer().expect("A is offering");
    assert_eq!(seq.device, dev(A));
    assert_eq!(desk.held(SERVER), seq, "the server holds A's offer");
    assert_eq!(desk.held(B), seq, "and passed it on to B");
    assert_eq!(
        desk.local(SERVER).offered.last().unwrap().1,
        vec![ClipFormat::Text]
    );
    assert_eq!(
        desk.local(B).offered.last().unwrap().1,
        vec![ClipFormat::Text]
    );
    assert!(
        desk.local(A).offered.is_empty(),
        "the machine that copied does not get its own clipboard back"
    );
}

#[test]
fn a_paste_two_hops_from_the_copy_fetches_through_the_server() {
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);

    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"hello".to_vec()));
    assert_eq!(
        desk.local(A).reads.len(),
        0,
        "reads are answered as they are asked, so none is left over"
    );
    // A second paste is served from what the server already fetched.
    let before = desk.wire.len();
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"hello".to_vec()));
    assert_eq!(desk.wire.len(), before);
}

#[test]
fn a_copy_on_the_server_reaches_both_clients_and_pastes_on_either() {
    let mut desk = Desk::new();
    desk.copy(SERVER, vec![(ClipFormat::Html, b"<b>x</b>".to_vec())]);
    assert_eq!(desk.paste(A, ClipFormat::Html), Ok(b"<b>x</b>".to_vec()));
    assert_eq!(desk.paste(B, ClipFormat::Html), Ok(b"<b>x</b>".to_vec()));
}

#[test]
fn something_larger_than_one_chunk_arrives_whole_and_one_chunk_at_a_time() {
    let mut desk = Desk::new();
    let big: Vec<u8> = (0..(MAX_CHUNK_DATA * 3 + 17) as u32)
        .map(|i| (i % 251) as u8)
        .collect();
    desk.copy(A, vec![(ClipFormat::Png, big.clone())]);

    // Watch the wire as B fetches: after every chunk the next request goes
    // out, and never more than one chunk is outstanding.
    let seq = desk.held(B);
    let mut exchange_b = Exchange::new(dev(B), ALL.to_vec(), LIMIT);
    exchange_b.handle(Input::PeerUp(dev(SERVER)), desk.now);
    let offer = Bulk::ClipOffer(smkvm_proto::ClipOffer {
        seq,
        entries: vec![smkvm_proto::ClipEntry {
            format: ClipFormat::Png,
            bytes: None,
            hash: None,
        }],
    });
    exchange_b.handle(
        Input::FromPeer {
            from: dev(SERVER),
            msg: offer,
        },
        desk.now,
    );
    let first = exchange_b.handle(
        Input::Wanted {
            ticket: 1,
            seq,
            format: ClipFormat::Png,
        },
        desk.now,
    );
    assert_eq!(
        first,
        vec![Output::Send {
            to: dev(SERVER),
            msg: Bulk::ClipRequest {
                seq,
                format: ClipFormat::Png,
                offset: 0
            }
        }]
    );
    let mut offset = 0usize;
    loop {
        let end = (offset + MAX_CHUNK_DATA).min(big.len());
        let last = end >= big.len();
        let out = exchange_b.handle(
            Input::FromPeer {
                from: dev(SERVER),
                msg: Bulk::ClipChunk {
                    seq,
                    format: ClipFormat::Png,
                    offset: offset as u64,
                    data: big[offset..end].to_vec(),
                    last,
                },
            },
            desk.now,
        );
        if last {
            assert_eq!(
                out,
                vec![Output::Deliver {
                    ticket: 1,
                    result: Ok(big.clone())
                }]
            );
            break;
        }
        assert_eq!(
            out,
            vec![Output::Send {
                to: dev(SERVER),
                msg: Bulk::ClipRequest {
                    seq,
                    format: ClipFormat::Png,
                    offset: end as u64
                }
            }],
            "exactly one more chunk is asked for"
        );
        offset = end;
    }

    // And end to end through the hub it arrives intact.
    assert_eq!(desk.paste(B, ClipFormat::Png), Ok(big));
}

#[test]
fn a_new_copy_makes_the_old_offer_stale() {
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"first".to_vec())]);
    let old = desk.held(B);
    desk.copy(A, vec![(ClipFormat::Text, b"second".to_vec())]);
    assert_ne!(desk.held(B), old);

    // Somebody pasting the old one is told so rather than given the new one.
    desk.feed(
        B,
        Input::Wanted {
            ticket: 99,
            seq: old,
            format: ClipFormat::Text,
        },
    );
    assert_eq!(
        desk.local(B).delivered.last(),
        Some(&(99, Err(ClipError::Stale)))
    );
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"second".to_vec()));
}

#[test]
fn a_copy_elsewhere_replaces_what_this_machine_was_offering() {
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"from a".to_vec())]);
    desk.copy(B, vec![(ClipFormat::Text, b"from b".to_vec())]);

    assert_eq!(desk.exchange(A).local_offer(), None, "A's offer is over");
    assert_eq!(desk.held(A).device, dev(B));
    assert_eq!(desk.paste(A, ClipFormat::Text), Ok(b"from b".to_vec()));
}

#[test]
fn the_offer_coming_back_as_a_change_is_not_a_new_copy() {
    // Putting an offer on the clipboard changes the clipboard, and the watcher
    // may well say so. Taking that as a copy would send the offer straight
    // back where it came from, and round again.
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);
    let seq = desk.held(B);

    desk.now += Duration::from_millis(50);
    desk.feed(B, Input::LocalChanged(vec![ClipFormat::Text]));

    assert_eq!(
        desk.exchange(B).local_offer(),
        None,
        "B did not start offering"
    );
    assert_eq!(desk.held(B), seq, "and still holds A's offer");
}

#[test]
fn a_real_copy_a_little_later_is_taken_as_one() {
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);
    desk.copy(B, vec![(ClipFormat::Text, b"other".to_vec())]);
    assert!(desk.exchange(B).local_offer().is_some());
    assert_eq!(desk.paste(A, ClipFormat::Text), Ok(b"other".to_vec()));
}

#[test]
fn a_copy_announced_elsewhere_while_the_person_is_here_is_left_alone() {
    // A machine nobody was using once announced its own clipboard as a copy
    // a few hundred times a day. Each time, what had just been copied on the
    // machine the person was at was replaced with something nobody could
    // paste, and a paste there stalled and came back empty.
    let mut desk = Desk::new();
    desk.feed(A, Input::CursorHere(true));
    desk.copy(A, vec![(ClipFormat::Text, b"mine".to_vec())]);
    let mine = desk.exchange(A).local_offer().expect("A offers its copy");
    assert_eq!(
        desk.held(B),
        mine,
        "a copy made where the person is still goes everywhere"
    );

    desk.phantom_after(B, Duration::from_secs(10), vec![ClipFormat::Text]);
    let theirs = desk.exchange(B).local_offer().expect("B announced it");

    assert_eq!(
        desk.exchange(A).local_offer(),
        Some(mine),
        "A still offers what was copied there"
    );
    assert!(
        desk.local(A).offered.is_empty(),
        "A's clipboard was not taken"
    );
    assert_eq!(
        desk.local(A).ignored,
        vec![theirs],
        "and A says what it left"
    );
}

#[test]
fn a_copy_made_just_before_the_cursor_crossed_is_still_taken() {
    // The offer is sent when the copy is noticed, which can be a moment after
    // the person copied and moved on: the cursor gets here first.
    let mut desk = Desk::new();
    desk.feed(A, Input::CursorHere(true));
    desk.copy_after(
        B,
        Duration::from_millis(500),
        vec![(ClipFormat::Text, b"copied on the way".to_vec())],
    );
    assert!(desk.local(A).ignored.is_empty());
    assert_eq!(
        desk.paste(A, ClipFormat::Text),
        Ok(b"copied on the way".to_vec())
    );
}

#[test]
fn once_the_cursor_has_left_a_copy_elsewhere_is_taken_again() {
    let mut desk = Desk::new();
    desk.feed(A, Input::CursorHere(true));
    desk.phantom_after(B, Duration::from_secs(10), vec![ClipFormat::Text]);
    assert_eq!(desk.local(A).ignored.len(), 1);

    desk.feed(A, Input::CursorHere(false));
    desk.copy_after(
        B,
        Duration::from_secs(10),
        vec![(ClipFormat::Text, b"after it left".to_vec())],
    );
    assert_eq!(desk.held(A).device, dev(B));
    assert_eq!(
        desk.paste(A, ClipFormat::Text),
        Ok(b"after it left".to_vec())
    );
}

#[test]
fn being_told_again_that_the_cursor_is_here_does_not_restart_the_grace() {
    let mut desk = Desk::new();
    desk.feed(A, Input::CursorHere(true));
    desk.now += Duration::from_secs(10);
    desk.feed(A, Input::CursorHere(true));
    desk.phantom_after(B, Duration::from_millis(500), vec![ClipFormat::Text]);
    assert_eq!(
        desk.local(A).ignored.len(),
        1,
        "the person has been here for ten seconds"
    );
}

#[test]
fn an_offer_already_held_here_is_not_left_alone_when_it_comes_again() {
    // A machine coming back tells the hub what it is offering, and the hub
    // passes that on: to a machine already holding it, nothing is new.
    let mut desk = Desk::new();
    desk.copy(B, vec![(ClipFormat::Text, b"from b".to_vec())]);
    let theirs = desk.held(A);
    desk.feed(A, Input::CursorHere(true));
    desk.now += Duration::from_secs(10);
    desk.feed(SERVER, Input::PeerGone(dev(B)));
    desk.feed(B, Input::PeerGone(dev(SERVER)));
    desk.feed(SERVER, Input::PeerUp(dev(B)));
    desk.feed(B, Input::PeerUp(dev(SERVER)));

    assert!(desk.local(A).ignored.is_empty(), "nothing new arrived");
    assert_eq!(desk.held(A), theirs);
    assert_eq!(desk.paste(A, ClipFormat::Text), Ok(b"from b".to_vec()));
}

#[test]
fn a_copy_left_alone_stays_alone_when_the_link_comes_back() {
    // A machine that left an offer alone keeps a copy of its own that the hub
    // has moved on from. When the link comes back each tells the other what
    // it holds, and the messages cross. Taking the hub's offer then, while
    // the hub takes this machine's, left each holding what the other had
    // forgotten, and every paste refused as stale.
    let mut desk = Desk::new();
    desk.feed(A, Input::CursorHere(true));
    desk.copy(A, vec![(ClipFormat::Text, b"mine".to_vec())]);
    let mine = desk.exchange(A).local_offer().expect("A offers its copy");
    desk.phantom_after(B, Duration::from_secs(10), vec![ClipFormat::Text]);
    assert_eq!(desk.held(SERVER).device, dev(B), "the hub moved on");

    desk.feed(A, Input::CursorHere(false));
    desk.feed(SERVER, Input::PeerGone(dev(A)));
    desk.feed(A, Input::PeerGone(dev(SERVER)));
    desk.feed_quietly(SERVER, Input::PeerUp(dev(A)));
    desk.feed_quietly(A, Input::PeerUp(dev(SERVER)));
    desk.settle();

    assert_eq!(
        desk.exchange(A).local_offer(),
        Some(mine),
        "A kept its copy"
    );
    assert_eq!(desk.held(SERVER), mine, "and the hub took it back");
    assert_eq!(desk.paste(SERVER, ClipFormat::Text), Ok(b"mine".to_vec()));
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"mine".to_vec()));
}

#[test]
fn files_carried_here_are_taken_though_their_offer_came_late() {
    // A drag is announced once it has been caught, which is after the cursor
    // has left the machine it began on -- for a large folder, longer after
    // than the grace. The drag notice says the person carried it here.
    let mut desk = Desk::new();
    desk.feed(A, Input::CursorHere(true));
    // A drag's files are announced without being read first, so the offer
    // carries no hash and falls under the rule for unread copies.
    desk.phantom_after(B, Duration::from_secs(3), vec![ClipFormat::Uris]);
    let seq = desk.exchange(B).local_offer().expect("B offers the files");
    assert_eq!(desk.local(A).ignored, vec![seq]);
    desk.contents
        .push((dev(B), ClipFormat::Uris, b"manifest".to_vec()));

    desk.feed(A, Input::Carried(seq));
    assert_eq!(desk.held(A), seq);
    assert_eq!(desk.paste(A, ClipFormat::Uris), Ok(b"manifest".to_vec()));
}

#[test]
fn a_drag_notice_ahead_of_its_offer_lets_the_offer_in() {
    let mut desk = Desk::new();
    desk.feed(A, Input::CursorHere(true));
    let seq = desk.exchange(B).next_seq();
    desk.now += Duration::from_secs(3);
    desk.feed(A, Input::Carried(seq));
    desk.phantom_after(B, Duration::from_millis(100), vec![ClipFormat::Uris]);

    assert_eq!(desk.exchange(B).local_offer(), Some(seq));
    assert!(desk.local(A).ignored.is_empty());
    assert_eq!(desk.held(A), seq);
}

#[test]
fn a_machine_arriving_is_given_the_current_offer() {
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);
    // B goes and comes back.
    desk.feed(SERVER, Input::PeerGone(dev(B)));
    desk.feed(B, Input::PeerGone(dev(SERVER)));
    assert_eq!(
        desk.local(B).released,
        1,
        "with nowhere to fetch from, B lets go"
    );
    desk.feed(SERVER, Input::PeerUp(dev(B)));
    desk.feed(B, Input::PeerUp(dev(SERVER)));
    assert_eq!(desk.held(B).device, dev(A));
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"hello".to_vec()));
}

#[test]
fn a_machine_that_vanishes_mid_fetch_fails_the_paste_rather_than_hanging_it() {
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);
    let seq = desk.held(SERVER);

    // The server starts fetching from A on its own behalf, but A's answer
    // never comes: A is gone.
    let mut server = Exchange::new(dev(SERVER), ALL.to_vec(), LIMIT);
    server.handle(Input::PeerUp(dev(A)), desk.now);
    server.handle(
        Input::FromPeer {
            from: dev(A),
            msg: Bulk::ClipOffer(smkvm_proto::ClipOffer {
                seq,
                entries: vec![smkvm_proto::ClipEntry {
                    format: ClipFormat::Text,
                    bytes: None,
                    hash: None,
                }],
            }),
        },
        desk.now,
    );
    let asked = server.handle(
        Input::Wanted {
            ticket: 5,
            seq,
            format: ClipFormat::Text,
        },
        desk.now,
    );
    assert!(matches!(asked[..], [Output::Send { .. }]));
    let gone = server.handle(Input::PeerGone(dev(A)), desk.now);
    assert!(gone.contains(&Output::Deliver {
        ticket: 5,
        result: Err(ClipError::Cancelled)
    }));
    assert!(gone.contains(&Output::ReleaseLocally));
}

#[test]
fn contents_over_the_limit_are_refused_and_said_so() {
    let mut desk = Desk::new();
    for (_, exchange, _) in &mut desk.machines {
        exchange.set_max_bytes(1000);
    }
    desk.copy(A, vec![(ClipFormat::Text, vec![b'x'; 5000])]);
    let got = desk.paste(B, ClipFormat::Text);
    assert_eq!(
        got,
        Err(ClipError::TooLarge {
            bytes: 5000,
            limit: 1000
        })
    );
}

#[test]
fn formats_not_shared_are_left_out_of_the_offer() {
    let mut desk = Desk::new();
    for (_, exchange, _) in &mut desk.machines {
        exchange.set_allowed(vec![ClipFormat::Text]);
    }
    desk.copy(
        A,
        vec![
            (ClipFormat::Text, b"t".to_vec()),
            (ClipFormat::Png, b"p".to_vec()),
        ],
    );
    assert_eq!(
        desk.local(B).offered.last().unwrap().1,
        vec![ClipFormat::Text]
    );
}

#[test]
fn sharing_switched_off_carries_nothing() {
    let mut desk = Desk::new();
    for (_, exchange, _) in &mut desk.machines {
        exchange.set_enabled(false);
    }
    desk.copy(A, vec![(ClipFormat::Text, b"t".to_vec())]);
    assert!(desk.exchange(A).local_offer().is_none());
    assert!(desk.exchange(SERVER).held_offer().is_none());
    assert!(desk.local(B).offered.is_empty());
}

#[test]
fn a_request_for_something_nobody_is_offering_is_answered_not_ignored() {
    let mut server = Exchange::new(dev(SERVER), ALL.to_vec(), LIMIT);
    server.handle(Input::PeerUp(dev(A)), Instant::now());
    let seq = ClipSeq {
        device: dev(B),
        counter: 9,
    };
    let out = server.handle(
        Input::FromPeer {
            from: dev(A),
            msg: Bulk::ClipRequest {
                seq,
                format: ClipFormat::Text,
                offset: 0,
            },
        },
        Instant::now(),
    );
    assert_eq!(
        out,
        vec![Output::Send {
            to: dev(A),
            msg: Bulk::ClipUnavailable {
                seq,
                format: ClipFormat::Text,
                reason: ClipError::Stale
            }
        }]
    );
}

#[test]
fn the_configuration_names_formats_in_plain_words() {
    let names: Vec<String> = ["text", "html", "image", "files", "bogus", "text"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(formats_from_names(&names), ALL.to_vec());
    assert!(formats_from_names(&[]).is_empty());
}

#[test]
fn a_change_notice_with_nothing_usable_in_it_leaves_what_is_held_alone() {
    // What the watcher reports when the clipboard's owner did not answer in
    // time, or when something was copied in a form this cannot carry. Seen on
    // the real machines: our own owner was busy fetching, the watcher gave up
    // asking it, and the empty report made the machine forget the offer it
    // was holding -- so the paste that had been waiting was refused as stale.
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);
    let seq = desk.held(B);

    desk.now += Duration::from_secs(5);
    desk.feed(B, Input::LocalChanged(vec![]));
    assert_eq!(desk.held(B), seq, "B still holds A's offer");
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"hello".to_vec()));

    // The same on the machine that copied: its own offer stands.
    desk.now += Duration::from_secs(5);
    desk.feed(A, Input::LocalChanged(vec![]));
    assert_eq!(desk.exchange(A).local_offer(), Some(seq));
    assert_eq!(desk.paste(SERVER, ClipFormat::Text), Ok(b"hello".to_vec()));
}

#[test]
fn files_picked_up_from_a_drag_are_offered_like_a_copy_and_read_from_the_offerer() {
    // A drag never touched the clipboard, so the offerer answers the read
    // itself; to every other machine it is a copy of files like any other.
    let mut desk = Desk::new();
    desk.now += Duration::from_secs(2);
    let (seq, outputs) = desk
        .machines
        .iter_mut()
        .find(|(d, _, _)| *d == dev(A))
        .map(|(_, exchange, _)| exchange.announce(vec![ClipFormat::Uris], desk.now))
        .expect("A is a machine");
    let seq = seq.expect("something was offered");
    assert_eq!(seq.device, dev(A));
    assert_eq!(outputs.len(), 1, "one peer, one announcement: {outputs:?}");
    for output in outputs {
        match output {
            Output::Send { to, msg } => desk.wire.push_back((dev(A), to, msg)),
            other => panic!("a drag offer only announces: {other:?}"),
        }
    }
    desk.settle();
    assert_eq!(desk.held(SERVER), seq);
    assert_eq!(desk.held(B), seq, "the hub passed it on");

    // A paste on B asks A to read the offer, exactly as for a copy.
    desk.contents
        .push((dev(A), ClipFormat::Uris, b"manifest".to_vec()));
    assert_eq!(desk.paste(B, ClipFormat::Uris), Ok(b"manifest".to_vec()));
}

#[test]
fn announcing_nothing_shareable_offers_nothing() {
    let mut exchange = Exchange::new(dev(A), vec![ClipFormat::Text], LIMIT);
    exchange.handle(Input::PeerUp(dev(SERVER)), Instant::now());
    let (seq, outputs) = exchange.announce(vec![ClipFormat::Uris], Instant::now());
    assert_eq!(seq, None);
    assert!(outputs.is_empty());
    assert_eq!(exchange.local_offer(), None);
}

// A second program sharing clipboards between the same machines -- a remote
// desktop with its own clipboard sharing, say -- takes a machine's clipboard
// again with exactly what it already held, whenever this program changes it.
// The compositor on Linux does the same once or twice for every copy. Each of
// those is a change notice like any other, and was announced as a new copy:
// the other machines took it, the other program saw that and sent it back,
// and round it went several times a second, with every paste asking for a
// copy already replaced. `copy` here is that program: it puts contents on a
// machine's clipboard and the machine notices.

#[test]
fn the_clipboard_taken_again_with_the_copy_already_offered_is_not_a_new_copy() {
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);
    let seq = desk.exchange(A).local_offer().expect("A is offering");
    let offers_on_b = desk.local(B).offered.len();

    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);

    assert_eq!(
        desk.exchange(A).local_offer(),
        Some(seq),
        "still the same offer"
    );
    assert_eq!(desk.local(A).unchanged, 1, "and A said why it told nobody");
    assert_eq!(desk.held(B), seq);
    assert_eq!(
        desk.local(B).offered.len(),
        offers_on_b,
        "B's clipboard left alone"
    );
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"hello".to_vec()));
}

#[test]
fn the_clipboard_taken_again_with_an_offer_from_elsewhere_is_not_a_copy_either() {
    // The case the loop actually ran through: B holds A's copy, and the other
    // program puts that same text on B's clipboard itself.
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);
    let seq = desk.held(B);

    desk.copy(B, vec![(ClipFormat::Text, b"hello".to_vec())]);

    assert_eq!(desk.exchange(B).local_offer(), None, "B announced nothing");
    assert_eq!(desk.local(B).unchanged, 1);
    assert_eq!(desk.held(B), seq, "and still holds A's offer");
    assert_eq!(desk.held(SERVER), seq);
    assert_eq!(
        desk.exchange(A).local_offer(),
        Some(seq),
        "A is still the source"
    );
}

#[test]
fn a_copy_with_fewer_forms_of_the_same_text_is_not_a_new_copy() {
    // Another program carrying text only takes the clipboard again with the
    // text of a copy that also had HTML.
    let mut desk = Desk::new();
    desk.copy(
        A,
        vec![
            (ClipFormat::Text, b"hello".to_vec()),
            (ClipFormat::Html, b"<b>hello</b>".to_vec()),
        ],
    );
    let seq = desk.held(B);

    desk.copy(B, vec![(ClipFormat::Text, b"hello".to_vec())]);

    assert_eq!(desk.exchange(B).local_offer(), None);
    assert_eq!(desk.held(B), seq);
}

#[test]
fn different_contents_are_a_copy_even_from_the_same_owner() {
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);
    let first = desk.held(B);
    desk.copy(B, vec![(ClipFormat::Text, b"hello, again".to_vec())]);

    let second = desk
        .exchange(B)
        .local_offer()
        .expect("B copied something new");
    assert_ne!(second, first);
    assert_eq!(desk.held(A), second);
    assert_eq!(
        desk.paste(A, ClipFormat::Text),
        Ok(b"hello, again".to_vec())
    );
}

#[test]
fn the_same_text_copied_again_after_something_else_is_a_copy() {
    // Only what is on this machine's clipboard now is compared: once a copy
    // elsewhere has replaced it, copying the old text again is news.
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"one".to_vec())]);
    desk.copy(B, vec![(ClipFormat::Text, b"two".to_vec())]);
    desk.copy(A, vec![(ClipFormat::Text, b"one".to_vec())]);

    let seq = desk.exchange(A).local_offer().expect("A copied again");
    assert_eq!(desk.held(B), seq);
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"one".to_vec()));
}

#[test]
fn two_sharers_racing_with_the_same_text_settle_without_a_loop() {
    // The other program reaches B before this one does: A's copy and B's
    // re-take of the same text are both announced, once. After that, every
    // re-take on either side is the same contents and nothing more goes out.
    let mut desk = Desk::new();
    desk.contents.retain(|(d, _, _)| *d != dev(A));
    desk.contents
        .push((dev(A), ClipFormat::Text, b"racing".to_vec()));
    desk.now += Duration::from_secs(2);
    desk.feed_quietly(A, Input::LocalChanged(vec![ClipFormat::Text]));
    desk.copy(B, vec![(ClipFormat::Text, b"racing".to_vec())]);
    let offers_after_race = desk.local(SERVER).offered.len();
    assert!(
        offers_after_race <= 2,
        "{offers_after_race} offers for one copy"
    );

    for _ in 0..5 {
        desk.copy(A, vec![(ClipFormat::Text, b"racing".to_vec())]);
        desk.copy(B, vec![(ClipFormat::Text, b"racing".to_vec())]);
    }
    assert_eq!(
        desk.local(SERVER).offered.len(),
        offers_after_race,
        "nothing went round again"
    );
    for who in [SERVER, A, B] {
        if desk.exchange(who).held_offer().is_some() {
            assert_eq!(desk.paste(who, ClipFormat::Text), Ok(b"racing".to_vec()));
        }
    }
}

#[test]
fn a_copy_noticed_again_while_still_being_read_is_announced_once() {
    // The compositor's second notice arriving before the first has been read.
    let mut desk = Desk::new();
    desk.contents
        .push((dev(A), ClipFormat::Text, b"second".to_vec()));
    desk.now += Duration::from_secs(2);
    desk.feed_quietly(A, Input::LocalChanged(vec![ClipFormat::Text]));
    desk.feed_quietly(A, Input::LocalChanged(vec![ClipFormat::Text]));
    desk.settle();

    assert_eq!(desk.local(B).offered.len(), 1, "one offer reached B");
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"second".to_vec()));
}

#[test]
fn a_copy_that_cannot_be_read_is_not_announced() {
    // A promise left on the clipboard by a process that has gone answers
    // every read with nothing. A restarted daemon took that for a copy, and
    // every other machine's good clipboard was replaced with it.
    let mut desk = Desk::new();
    desk.copy(B, vec![(ClipFormat::Text, b"good".to_vec())]);
    let good = desk.held(A);
    desk.contents.retain(|(d, _, _)| *d != dev(A));
    desk.now += Duration::from_secs(2);
    desk.feed(A, Input::LocalChanged(vec![ClipFormat::Text]));

    assert_eq!(desk.local(A).unreadable, 1, "said, not announced");
    assert_eq!(desk.exchange(A).local_offer(), None);
    assert_eq!(desk.held(A), good, "A still holds the good copy");
    assert_eq!(desk.exchange(B).local_offer(), Some(good));
    assert_eq!(desk.held(SERVER), good, "and so does everyone else");
}

#[test]
fn one_file_copy_put_on_the_clipboard_twice_is_announced_once() {
    // Explorer sets one file copy on the clipboard twice, a second apart.
    // The machine gives untouched files the manifest they already have, so
    // the second read is the same manifest.
    fn manifest(counter: u64) -> Vec<u8> {
        smkvm_proto::encode_bare(&smkvm_proto::FileOffer {
            id: smkvm_proto::TransferId {
                device: dev(A),
                counter,
            },
            files: vec![smkvm_proto::FileEntry {
                path: "talk.m4a".into(),
                bytes: 6_745_269,
                is_dir: false,
            }],
            total_bytes: 6_745_269,
        })
        .expect("encodes")
    }
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Uris, manifest(1))]);
    let seq = desk.exchange(A).local_offer().expect("announced");
    desk.copy(A, vec![(ClipFormat::Uris, manifest(1))]);

    assert_eq!(desk.exchange(A).local_offer(), Some(seq), "once");
    assert_eq!(desk.local(A).unchanged, 1);
    assert_eq!(desk.local(B).offered.len(), 1);

    // Different files are a different copy.
    let mut other = smkvm_proto::decode::<smkvm_proto::FileOffer>(&manifest(3)).unwrap();
    other.files[0].bytes += 1;
    desk.copy(
        A,
        vec![(ClipFormat::Uris, smkvm_proto::encode_bare(&other).unwrap())],
    );
    assert_ne!(desk.exchange(A).local_offer(), Some(seq));
}

#[test]
fn an_offer_passed_on_by_the_server_keeps_the_hash_it_came_with() {
    // A client can tell the same text put back on its clipboard from a copy
    // only if the hash the copier made reaches it through the hub.
    let now = Instant::now();
    let mut a = Exchange::new(dev(A), ALL.to_vec(), LIMIT);
    a.handle(Input::PeerUp(dev(SERVER)), now);
    let read = a.handle(Input::LocalChanged(vec![ClipFormat::Text]), now);
    let [Output::ReadLocal { seq, format }] = read.as_slice() else {
        panic!("a copy is read before it is announced: {read:?}");
    };
    let announced = a.handle(
        Input::ReadDone {
            seq: *seq,
            format: format.clone(),
            result: Ok(b"hello".to_vec()),
        },
        now,
    );
    let [Output::Send {
        msg: Bulk::ClipOffer(made),
        ..
    }] = announced.as_slice()
    else {
        panic!("announced once: {announced:?}");
    };
    let hash = made.entries[0]
        .hash
        .expect("the copier says what it hashed to");

    let mut server = Exchange::new(dev(SERVER), ALL.to_vec(), LIMIT);
    server.handle(Input::PeerUp(dev(A)), now);
    server.handle(Input::PeerUp(dev(B)), now);
    let passed = server.handle(
        Input::FromPeer {
            from: dev(A),
            msg: Bulk::ClipOffer(made.clone()),
        },
        now,
    );
    // And a machine that connects afterwards is told the same.
    let late = server.handle(Input::PeerUp(dev(3 + 1)), now);
    let sent: Vec<_> = passed
        .into_iter()
        .chain(late)
        .filter_map(|o| match o {
            Output::Send {
                msg: Bulk::ClipOffer(o),
                ..
            } => Some(o),
            _ => None,
        })
        .collect();
    assert_eq!(sent.len(), 2, "to B, and to the late arrival");
    for o in sent {
        assert_eq!(o.seq, made.seq);
        assert_eq!(o.entries[0].hash, Some(hash), "passed on as it came");
    }
}

#[test]
fn a_copy_made_on_another_machines_own_keyboard_is_taken_where_the_cursor_is() {
    // A laptop has a keyboard of its own. The person copies on it directly
    // while the cursor the desk shares sits on another machine, then pastes
    // there: the copy was read where it was made, so it is theirs.
    let mut desk = Desk::new();
    desk.feed(A, Input::CursorHere(true));
    desk.copy_after(
        B,
        Duration::from_secs(10),
        vec![(ClipFormat::Text, b"typed on B itself".to_vec())],
    );

    assert!(desk.local(A).ignored.is_empty(), "nothing left alone");
    assert_eq!(desk.held(A).device, dev(B));
    assert_eq!(
        desk.paste(A, ClipFormat::Text),
        Ok(b"typed on B itself".to_vec())
    );
}

// The link to the machine a copy came from going away -- the server
// restarting, a network blip, this daemon stopping -- used to empty the
// clipboard here even when the copy had already arrived, and the person
// pasted nothing.

#[test]
fn a_link_going_keeps_a_copy_that_had_already_arrived() {
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);
    let seq = desk.held(B);
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"hello".to_vec()));

    desk.feed(B, Input::PeerGone(dev(SERVER)));

    assert_eq!(desk.local(B).released, 0, "the clipboard was not emptied");
    assert_eq!(desk.held(B), seq);
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"hello".to_vec()));

    // And when the link is back the same copy is simply carried on with.
    desk.feed(SERVER, Input::PeerUp(dev(B)));
    desk.feed(B, Input::PeerUp(dev(SERVER)));
    assert_eq!(desk.held(B), seq);
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"hello".to_vec()));
}

#[test]
fn only_the_forms_that_arrived_are_kept_and_the_rest_fail_at_once() {
    let mut desk = Desk::new();
    desk.copy(
        A,
        vec![
            (ClipFormat::Text, b"hello".to_vec()),
            (ClipFormat::Html, b"<b>hello</b>".to_vec()),
        ],
    );
    let seq = desk.held(B);
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"hello".to_vec()));

    let offers = desk.local(B).offered.len();
    desk.feed(B, Input::PeerGone(dev(SERVER)));

    assert_eq!(
        desk.local(B).offered.len(),
        offers,
        "the clipboard is not taken again: that would empty what is kept"
    );
    assert_eq!(desk.held(B), seq);
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"hello".to_vec()));
    assert_eq!(
        desk.paste(B, ClipFormat::Html),
        Err(ClipError::Stale),
        "answered at once, not left to time out"
    );
}

#[test]
fn a_link_going_before_anything_arrived_still_lets_the_clipboard_go() {
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"hello".to_vec())]);
    desk.feed(B, Input::PeerGone(dev(SERVER)));
    assert_eq!(desk.local(B).released, 1);
    assert_eq!(desk.exchange(B).held_offer(), None);
}

#[test]
fn a_copy_made_after_its_machine_restarted_is_not_mistaken_for_the_one_before() {
    // A copy that has arrived now outlives the link it came over, so the
    // numbering of copies has to outlive the process that made them: a
    // restarted machine's first copy must not reuse the number of one still
    // held elsewhere, or the paste gives the old one with nothing said.
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"before".to_vec())]);
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"before".to_vec()));

    desk.restart(A);
    desk.copy(A, vec![(ClipFormat::Text, b"after".to_vec())]);

    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"after".to_vec()));
    assert_eq!(desk.paste(SERVER, ClipFormat::Text), Ok(b"after".to_vec()));
}

#[test]
fn a_copy_that_is_busy_rather_than_empty_is_still_announced() {
    // The clipboard held open by somebody else, or an owner slow to answer:
    // a real copy that could not be looked at just now.
    let mut desk = Desk::new();
    desk.contents
        .push((dev(A), ClipFormat::Text, b"slow".to_vec()));
    desk.failing.push((dev(A), ClipError::Cancelled));
    desk.now += Duration::from_secs(2);
    desk.feed(A, Input::LocalChanged(vec![ClipFormat::Text]));

    let seq = desk
        .exchange(A)
        .local_offer()
        .expect("announced, without a hash");
    assert_eq!(desk.local(A).unreadable, 0);
    desk.failing.clear();
    assert_eq!(desk.held(B), seq);
    assert_eq!(desk.paste(B, ClipFormat::Text), Ok(b"slow".to_vec()));
}

#[test]
fn the_same_text_with_other_line_endings_is_the_same_copy() {
    // Another program carrying clipboards between Windows and Linux turns
    // one's line endings into the other's on the way.
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Text, b"one\ntwo\n".to_vec())]);
    let seq = desk.held(B);
    desk.copy(B, vec![(ClipFormat::Text, b"one\r\ntwo\r\n".to_vec())]);
    assert_eq!(desk.exchange(B).local_offer(), None);
    assert_eq!(desk.held(B), seq);
}

#[test]
fn a_file_copied_again_after_it_changed_is_a_new_copy_whatever_its_path_says() {
    // A file manager offers the path as text beside the file list. The same
    // path copied again after the file was edited is a new copy, so it is
    // the file list that is compared.
    fn manifest(bytes: u64) -> Vec<u8> {
        smkvm_proto::encode_bare(&smkvm_proto::FileOffer {
            id: smkvm_proto::TransferId {
                device: dev(A),
                counter: 1,
            },
            files: vec![smkvm_proto::FileEntry {
                path: "draft.txt".into(),
                bytes,
                is_dir: false,
            }],
            total_bytes: bytes,
        })
        .expect("encodes")
    }
    let mut desk = Desk::new();
    let path = b"/home/someone/draft.txt".to_vec();
    desk.copy(
        A,
        vec![
            (ClipFormat::Uris, manifest(100)),
            (ClipFormat::Text, path.clone()),
        ],
    );
    let first = desk.exchange(A).local_offer().expect("announced");
    desk.copy(
        A,
        vec![(ClipFormat::Uris, manifest(140)), (ClipFormat::Text, path)],
    );
    let second = desk.exchange(A).local_offer().expect("announced");
    assert_ne!(first, second, "the edited file is a new copy");
}

#[test]
fn a_link_copied_in_a_browser_still_goes_as_its_text() {
    // A browser copying a link offers it as a URI list beside the text. The
    // list names nothing on this machine, so it cannot be read as files --
    // and that must not keep the text from going.
    let mut desk = Desk::new();
    desk.contents.push((
        dev(A),
        ClipFormat::Text,
        b"https://example.org/page".to_vec(),
    ));
    desk.now += Duration::from_secs(2);
    desk.feed(
        A,
        Input::LocalChanged(vec![ClipFormat::Uris, ClipFormat::Text]),
    );

    let seq = desk.exchange(A).local_offer().expect("the text went");
    assert_eq!(desk.local(A).unreadable, 0);
    assert_eq!(desk.held(B), seq);
    assert_eq!(
        desk.local(B).offered.last().map(|(_, f)| f.clone()),
        Some(vec![ClipFormat::Text]),
        "without the list nobody could have pasted"
    );
    assert_eq!(
        desk.paste(B, ClipFormat::Text),
        Ok(b"https://example.org/page".to_vec())
    );
}

#[test]
fn a_file_edited_without_changing_its_size_is_a_new_copy_when_copied_again() {
    // The machine that copied gives the same files the same manifest only
    // while they are untouched; an edit that kept the size gets a new one.
    // Against its own last copy it compares the manifest itself.
    fn manifest(counter: u64) -> Vec<u8> {
        smkvm_proto::encode_bare(&smkvm_proto::FileOffer {
            id: smkvm_proto::TransferId {
                device: dev(A),
                counter,
            },
            files: vec![smkvm_proto::FileEntry {
                path: "report.txt".into(),
                bytes: 100,
                is_dir: false,
            }],
            total_bytes: 100,
        })
        .expect("encodes")
    }
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Uris, manifest(1))]);
    let first = desk.exchange(A).local_offer().expect("announced");
    desk.copy(A, vec![(ClipFormat::Uris, manifest(1))]);
    assert_eq!(
        desk.exchange(A).local_offer(),
        Some(first),
        "the same manifest"
    );
    desk.copy(A, vec![(ClipFormat::Uris, manifest(2))]);
    assert_ne!(desk.exchange(A).local_offer(), Some(first), "edited since");
}

#[test]
fn another_machine_putting_back_the_files_it_received_is_not_a_copy() {
    // On the machine that received them the list reads as a manifest of its
    // own, under its own number; the names and sizes are what it shares with
    // the hash that came with the offer.
    fn manifest(device: u8, counter: u64) -> Vec<u8> {
        smkvm_proto::encode_bare(&smkvm_proto::FileOffer {
            id: smkvm_proto::TransferId {
                device: dev(device),
                counter,
            },
            files: vec![smkvm_proto::FileEntry {
                path: "talk.m4a".into(),
                bytes: 6_745_269,
                is_dir: false,
            }],
            total_bytes: 6_745_269,
        })
        .expect("encodes")
    }
    let mut desk = Desk::new();
    desk.copy(A, vec![(ClipFormat::Uris, manifest(A, 1))]);
    let seq = desk.held(B);
    desk.copy(B, vec![(ClipFormat::Uris, manifest(B, 77))]);
    assert_eq!(desk.exchange(B).local_offer(), None);
    assert_eq!(desk.held(B), seq);
}
