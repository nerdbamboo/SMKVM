//! Clipboard v1 extends the existing RemoteDesktop grant. Only the portal
//! task touches selection ownership. The link loop must stay free to answer
//! the blocking Fetch that a paste starts.
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use ashpd::desktop::{
    clipboard::{Clipboard, SetSelectionOptions},
    remote_desktop::RemoteDesktop,
    Session,
};
use futures_util::StreamExt;
use smkvm_clipboard::{Available, ClipboardError, Fetch, Read, Watch, Write};
use smkvm_proto::ClipFormat;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::pipe,
    runtime::Handle,
    sync::{watch, Mutex},
    task::JoinSet,
    time::timeout,
};
use tracing::{info, warn};

use crate::clipboard::Backends;

type Grant = Session<RemoteDesktop>;
type Selection = BTreeMap<ClipFormat, String>;
const PATIENCE: Duration = Duration::from_secs(30);
const MAX_TRANSFERS: usize = 8;

// In preference order. SelectionRead needs the owner's exact spelling.
const TYPES: &[(&str, ClipFormat)] = &[
    ("text/plain;charset=utf-8", ClipFormat::Text),
    ("text/plain", ClipFormat::Text),
    ("UTF8_STRING", ClipFormat::Text),
    ("text/html", ClipFormat::Html),
    ("image/png", ClipFormat::Png),
];

fn selection(ours: Option<bool>, names: &[String]) -> Selection {
    let mut found = Selection::new();
    if ours == Some(false) {
        for (mime, format) in TYPES {
            if let Some(name) = names.iter().find(|n| n.eq_ignore_ascii_case(mime)) {
                found.entry(format.clone()).or_insert_with(|| name.clone());
            }
        }
    }
    found
}

pub(super) async fn request(portal: &RemoteDesktop, session: &Grant) -> Option<Clipboard> {
    let request = async {
        let clip = Clipboard::with_connection(portal.connection().clone()).await?;
        clip.request(session, Default::default()).await?;
        Ok::<_, ashpd::Error>(clip)
    };
    match timeout(Duration::from_secs(3), request).await {
        Ok(Ok(clip)) => return Some(clip),
        Ok(Err(e)) => warn!("Wayland clipboard unavailable: {e}"),
        Err(_) => warn!("Wayland clipboard request timed out"),
    }
    None
}

struct Portal {
    clip: Clipboard,
    session: Arc<Grant>,
}

pub(super) fn start(clip: Clipboard, session: Arc<Grant>, limit: u64) -> Backends {
    let portal = Arc::new(Portal { clip, session });
    let (changes, local) = watch::channel(Selection::new());
    let (write, offers) = watch::channel(None);
    let listener = portal.clone();
    tokio::spawn(async move {
        if let Err(e) = listener.listen(changes, offers).await {
            warn!("Wayland clipboard stopped: {e:#}");
        }
    });
    Backends {
        watch: Box::new(Watcher(Handle::current(), local.clone())),
        read: Box::new(Reader {
            portal,
            local,
            limit,
        }),
        write: Box::new(Writer(write)),
    }
}

struct Watcher(Handle, watch::Receiver<Selection>);

impl Watch for Watcher {
    fn next_change(&mut self) -> Option<Available> {
        loop {
            self.0.block_on(self.1.changed()).ok()?;
            let current = self.1.borrow_and_update();
            if !current.is_empty() {
                return Some(Available {
                    formats: current.keys().cloned().collect(),
                });
            }
        }
    }
}

struct Reader {
    portal: Arc<Portal>,
    local: watch::Receiver<Selection>,
    limit: u64,
}

impl Read for Reader {
    fn read(&mut self, format: &ClipFormat) -> smkvm_clipboard::Result<Vec<u8>> {
        let mime = self
            .local
            .borrow_and_update()
            .get(format)
            .cloned()
            .ok_or(ClipboardError::NothingUsable)?;
        // Sharing calls Read on a blocking thread. Leave the extra byte for
        // the exchange to distinguish TooLarge from a valid exact fit.
        let read = async {
            let fd = self
                .portal
                .clip
                .selection_read(&self.portal.session, &mime)
                .await?;
            read_pipe(pipe::Receiver::from_owned_fd(fd.into())?, self.limit).await
        };
        let bytes = Handle::current()
            .block_on(async { timeout(PATIENCE, read).await })
            .map_err(|_| ClipboardError::Busy)?
            .map_err(|e| ClipboardError::Display(e.to_string()))?;
        if self.local.has_changed().unwrap_or(true) {
            return Err(ClipboardError::NothingUsable);
        }
        Ok(bytes)
    }
}

async fn read_pipe(pipe: pipe::Receiver, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    Ok(bytes)
}

#[derive(Clone)]
struct Offer {
    names: Vec<&'static str>,
    source: Arc<Mutex<Box<dyn Fetch>>>,
}

struct Writer(watch::Sender<Option<Offer>>);

impl Write for Writer {
    fn offer(
        &mut self,
        formats: &[ClipFormat],
        source: Box<dyn Fetch>,
    ) -> smkvm_clipboard::Result<()> {
        let names: Vec<_> = TYPES
            .iter()
            .filter(|(_, f)| formats.contains(f))
            .map(|(m, _)| *m)
            .collect();
        if names.is_empty() {
            return Err(ClipboardError::NothingUsable);
        }
        self.0
            .send(Some(Offer {
                names,
                source: Arc::new(Mutex::new(source)),
            }))
            .map_err(|_| ClipboardError::Display("Wayland clipboard stopped".into()))
    }

    fn release(&mut self) -> smkvm_clipboard::Result<()> {
        self.0.send_replace(None);
        Ok(())
    }
}

impl Portal {
    async fn listen(
        self: Arc<Self>,
        changes: watch::Sender<Selection>,
        mut offers: watch::Receiver<Option<Offer>>,
    ) -> Result<()> {
        // The portal unicasts these to the connection that created our
        // single RemoteDesktop session.
        let mut owners = std::pin::pin!(
            self.clip
                .receive_selection_owner_changed::<RemoteDesktop>()
                .await?
        );
        let mut transfers = std::pin::pin!(
            self.clip
                .receive_selection_transfer::<RemoteDesktop>()
                .await?
        );
        let mut current = None;
        let mut writes = JoinSet::new();
        info!("Wayland clipboard ready");
        loop {
            tokio::select! {
                changed = offers.changed() => {
                    if changed.is_err() { return Ok(()); }
                    let offer = offers.borrow_and_update().clone();
                    // No mime_types key asks Mutter to release our source.
                    let names = offer.as_ref().map_or(&[][..], |o| o.names.as_slice());
                    let options = SetSelectionOptions::default().set_mime_types(names);
                    match self.clip.set_selection(&self.session, options).await {
                        Ok(()) => current = offer,
                        Err(e) => warn!("could not set Wayland clipboard: {e}"),
                    }
                }
                event = owners.next() => {
                    let (_, owner) = event.context("clipboard owner stream ended")?;
                    changes.send_replace(selection(owner.session_is_owner(), owner.mime_types()));
                }
                event = transfers.next() => {
                    let (_, mime, serial) = event.context("clipboard transfer stream ended")?;
                    if writes.len() >= MAX_TRANSFERS {
                        self.done(serial, false).await;
                        continue;
                    }
                    let portal = self.clone();
                    let offer = current.clone();
                    writes.spawn(async move {
                        let result = timeout(PATIENCE, portal.write(offer, mime, serial)).await;
                        portal.done(serial, matches!(result, Ok(Ok(())))).await;
                        match result {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => warn!("Wayland clipboard paste failed: {e:#}"),
                            Err(_) => warn!("Wayland clipboard paste timed out"),
                        }
                    });
                }
                Some(_) = writes.join_next(), if !writes.is_empty() => {}
            }
        }
    }

    async fn write(&self, offer: Option<Offer>, mime: String, serial: u32) -> Result<()> {
        let offer = offer.context("selection released")?;
        ensure!(offer.names.contains(&mime.as_str()), "format not offered");
        let (_, format) = TYPES
            .iter()
            .find(|(name, _)| *name == mime)
            .context("unknown format")?;
        let fd = self.clip.selection_write(&self.session, serial).await?;
        let mut pipe = pipe::Sender::from_owned_fd(fd.into())?;
        // Wait for other readers asynchronously so timeouts do not leave
        // blocked threads queued on the same source.
        let source = offer.source.lock_owned().await;
        let bytes = tokio::task::spawn_blocking(move || source.fetch(format)).await??;
        pipe.write_all(&bytes).await?;
        Ok(())
    }

    async fn done(&self, serial: u32, success: bool) {
        if let Err(e) = self
            .clip
            .selection_write_done(&self.session, serial, success)
            .await
        {
            warn!("could not finish Wayland clipboard transfer: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_announce_another_owners_supported_formats() {
        let names = [
            "text/plain",
            "UTF8_STRING",
            "text/plain;charset=UTF-8",
            "text/html",
            "image/png",
            "text/uri-list",
            "image/jpeg",
        ]
        .map(String::from);
        assert!(selection(Some(true), &names).is_empty());
        assert!(selection(None, &names).is_empty());
        assert!(selection(Some(false), &[]).is_empty());
        let local = selection(Some(false), &names);
        assert_eq!(local.len(), 3);
        assert_eq!(local[&ClipFormat::Text], "text/plain;charset=UTF-8");
        assert_eq!(local[&ClipFormat::Html], "text/html");
        assert_eq!(local[&ClipFormat::Png], "image/png");
    }

    struct NeverFetch;

    impl Fetch for NeverFetch {
        fn fetch(&self, _: &ClipFormat) -> smkvm_clipboard::Result<Vec<u8>> {
            panic!("an announcement must not read the remote clipboard")
        }
    }

    #[test]
    fn offers_are_lazy_replaceable_and_released_on_disconnect() {
        let (tx, rx) = watch::channel(None);
        let mut writer = Writer(tx);
        writer
            .offer(&[ClipFormat::Text, ClipFormat::Uris], Box::new(NeverFetch))
            .unwrap();
        assert_eq!(
            rx.borrow().as_ref().unwrap().names,
            ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING"]
        );
        writer
            .offer(&[ClipFormat::Png, ClipFormat::Html], Box::new(NeverFetch))
            .unwrap();
        assert_eq!(
            rx.borrow().as_ref().unwrap().names,
            ["text/html", "image/png"]
        );
        writer.release().unwrap();
        assert!(rx.borrow().is_none());
        assert!(writer
            .offer(&[ClipFormat::Uris], Box::new(NeverFetch))
            .is_err());
    }

    #[tokio::test]
    async fn reads_stop_at_one_byte_over_budget_even_without_eof() {
        let (mut tx, rx) = pipe::pipe().unwrap();
        tx.write_all(b"abcdef").await.unwrap();
        let bytes = timeout(Duration::from_secs(1), read_pipe(rx, 3))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"abcd");
        let (mut tx, rx) = pipe::pipe().unwrap();
        tx.write_all(b"abc").await.unwrap();
        drop(tx);
        assert_eq!(read_pipe(rx, 3).await.unwrap(), b"abc");
    }
}
