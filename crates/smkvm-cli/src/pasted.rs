//! Files fetched from another machine for a paste, and when they may go.
//!
//! A paste of files from another machine lands them under the transfer
//! directory and hands the pasting application their paths, and the
//! application copies them to wherever it was pasting. What stays behind is
//! a second copy nobody asked for -- and the clipboard on the Linux box is
//! read the moment it changes, so every file copied anywhere landed there
//! whether or not it was ever pasted. Nothing ever took them away again:
//! hundreds of megabytes of them, many twice.
//!
//! So each file landed for a paste is written down when it lands, and after
//! [`KEEP`] it is deleted -- but only if it is still exactly as it landed,
//! same size and same modification time, and still a plain file under the
//! transfer directory. Anything changed, moved, replaced by a link or put
//! somewhere else is somebody's now and is left alone. Folders are removed
//! only once empty. Files landed by a drop are not written down at all: a
//! drop can hand an application the landed file itself, to keep.

use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long a file landed for a paste is kept.
pub const KEEP: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// What a sweep did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Swept {
    pub removed: usize,
    pub bytes: u64,
    /// Due, but changed since it landed, so left where it is.
    pub kept: usize,
}

/// One line of the record: a file or folder landed for a paste.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Landed {
    at: u64,
    folder: bool,
    bytes: u64,
    modified: u128,
    path: PathBuf,
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn nanos(t: SystemTime) -> u128 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

impl Landed {
    fn line(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\n",
            if self.folder { 'D' } else { 'F' },
            self.at,
            self.bytes,
            self.modified,
            self.path.display()
        )
    }

    fn parse(line: &str) -> Option<Landed> {
        let mut parts = line.splitn(5, '\t');
        let folder = match parts.next()? {
            "D" => true,
            "F" => false,
            _ => return None,
        };
        let at = parts.next()?.parse().ok()?;
        let bytes = parts.next()?.parse().ok()?;
        let modified = parts.next()?.parse().ok()?;
        let path = PathBuf::from(parts.next()?);
        Some(Landed {
            at,
            folder,
            bytes,
            modified,
            path,
        })
    }
}

/// Whether `path` is somewhere under `root`, by its words alone: absolute,
/// beginning with `root`, and with no `..` anywhere that could walk it out.
fn inside(root: &Path, path: &Path) -> bool {
    path.is_absolute()
        && path.starts_with(root)
        && path
            .components()
            .all(|c| !matches!(c, Component::ParentDir))
        && path != root
}

/// Whether anything between `root` and `path` is a link: a folder that was
/// landed here and then replaced by a link to somewhere else. What is under
/// it is not what landed, whatever its name.
fn through_a_link(root: &Path, path: &Path) -> bool {
    path.ancestors()
        .skip(1)
        .take_while(|a| *a != root && a.starts_with(root))
        .any(|a| fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink()))
}

/// Write down what just landed for a paste: `paths` in the manifest's
/// order, each with whether it is a folder.
pub fn record(log: &Path, paths: &[(PathBuf, bool)], now: SystemTime) -> std::io::Result<()> {
    let mut lines = String::new();
    for (path, folder) in paths {
        let (bytes, modified) = if *folder {
            (0, 0)
        } else {
            let meta = fs::symlink_metadata(path)?;
            (meta.len(), meta.modified().map(nanos).unwrap_or(0))
        };
        lines.push_str(
            &Landed {
                at: secs(now),
                folder: *folder,
                bytes,
                modified,
                path: path.clone(),
            }
            .line(),
        );
    }
    if let Some(parent) = log.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?
        .write_all(lines.as_bytes())
}

/// Delete what has been kept long enough and is untouched, under `root`.
pub fn sweep(log: &Path, root: &Path, now: SystemTime, keep: Duration) -> std::io::Result<Swept> {
    let text = match fs::read_to_string(log) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Swept::default()),
        Err(e) => return Err(e),
    };
    let cutoff = secs(now).saturating_sub(keep.as_secs());
    // The latest record of each path decides: a file handed to another
    // paste is written down again then, and is kept from that day.
    let mut latest: std::collections::HashMap<PathBuf, Landed> = std::collections::HashMap::new();
    for landed in text.lines().filter_map(Landed::parse) {
        match latest.get(&landed.path) {
            Some(known) if known.at > landed.at => {}
            _ => {
                latest.insert(landed.path.clone(), landed);
            }
        }
    }
    let (due, waiting): (Vec<Landed>, Vec<Landed>) =
        latest.into_values().partition(|l| l.at <= cutoff);

    let mut swept = Swept::default();
    for file in due.iter().filter(|l| !l.folder) {
        if !inside(root, &file.path) || through_a_link(root, &file.path) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&file.path) else {
            // Gone already: moved, or deleted by the person.
            continue;
        };
        let untouched = meta.file_type().is_file()
            && meta.len() == file.bytes
            && meta.modified().map(nanos).unwrap_or(0) == file.modified;
        if !untouched {
            swept.kept += 1;
            continue;
        }
        if fs::remove_file(&file.path).is_ok() {
            swept.removed += 1;
            swept.bytes += file.bytes;
        }
    }
    // Folders last, deepest first, and only those left empty.
    let mut folders: Vec<&Landed> = due.iter().filter(|l| l.folder).collect();
    folders.sort_by_key(|l| std::cmp::Reverse(l.path.components().count()));
    for folder in folders {
        if !inside(root, &folder.path) || through_a_link(root, &folder.path) {
            continue;
        }
        let is_dir = fs::symlink_metadata(&folder.path).is_ok_and(|m| m.file_type().is_dir());
        // `remove_dir` refuses one that is not empty, which is the check.
        if is_dir && fs::remove_dir(&folder.path).is_ok() {
            swept.removed += 1;
        }
    }

    // Keep only what is still waiting; written whole and swapped in, so a
    // crash halfway leaves the old record rather than half of one.
    let rest: String = waiting.iter().map(Landed::line).collect();
    let fresh = log.with_extension("new");
    fs::write(&fresh, rest)?;
    fs::rename(&fresh, log)?;
    Ok(swept)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "smkvm-pasted-{tag}-{}-{}",
            std::process::id(),
            nanos(SystemTime::now())
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    #[test]
    fn a_file_kept_long_enough_and_untouched_goes() {
        let root = scratch("goes");
        let log = root.join("state").join("pasted.tsv");
        let landed = root.join("SMKVM");
        fs::create_dir_all(&landed).unwrap();
        let file = landed.join("talk.m4a");
        fs::write(&file, b"twelve bytes").unwrap();
        let then = SystemTime::now();
        record(&log, &[(file.clone(), false)], then).unwrap();

        // Not yet.
        let early = sweep(&log, &landed, then + DAY, KEEP).unwrap();
        assert_eq!(early, Swept::default());
        assert!(file.exists());

        let late = sweep(&log, &landed, then + KEEP + DAY, KEEP).unwrap();
        assert_eq!(late.removed, 1);
        assert_eq!(late.bytes, 12);
        assert!(!file.exists());
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "",
            "nothing left to track"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_file_changed_since_it_landed_is_somebodys_now() {
        let root = scratch("changed");
        let log = root.join("pasted.tsv");
        let landed = root.join("SMKVM");
        fs::create_dir_all(&landed).unwrap();
        let file = landed.join("notes.txt");
        fs::write(&file, b"as it came").unwrap();
        let then = SystemTime::now();
        record(&log, &[(file.clone(), false)], then).unwrap();
        fs::write(&file, b"as somebody edited it").unwrap();

        let swept = sweep(&log, &landed, then + KEEP + DAY, KEEP).unwrap();
        assert_eq!(swept.removed, 0);
        assert_eq!(swept.kept, 1);
        assert!(file.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn nothing_outside_the_transfer_directory_is_touched() {
        let root = scratch("outside");
        let log = root.join("pasted.tsv");
        let landed = root.join("SMKVM");
        fs::create_dir_all(&landed).unwrap();
        let elsewhere = root.join("precious.txt");
        fs::write(&elsewhere, b"keep me").unwrap();
        let sneaky = landed.join("..").join("precious.txt");
        let then = SystemTime::now();
        record(&log, &[(elsewhere.clone(), false), (sneaky, false)], then).unwrap();

        let swept = sweep(&log, &landed, then + KEEP + DAY, KEEP).unwrap();
        assert_eq!(swept.removed, 0);
        assert!(elsewhere.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folder_goes_only_once_everything_in_it_has() {
        let root = scratch("folder");
        let log = root.join("pasted.tsv");
        let landed = root.join("SMKVM");
        let folder = landed.join("slides");
        fs::create_dir_all(folder.join("img")).unwrap();
        let a = folder.join("a.pdf");
        let b = folder.join("img").join("b.png");
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"b").unwrap();
        let then = SystemTime::now();
        record(
            &log,
            &[
                (folder.clone(), true),
                (a.clone(), false),
                (folder.join("img"), true),
                (b.clone(), false),
            ],
            then,
        )
        .unwrap();
        // Somebody saved something of their own in there meanwhile.
        let theirs = folder.join("mine.txt");
        fs::write(&theirs, b"mine").unwrap();

        let swept = sweep(&log, &landed, then + KEEP + DAY, KEEP).unwrap();
        assert!(!a.exists() && !b.exists());
        assert!(!folder.join("img").exists(), "the emptied folder went");
        assert!(
            theirs.exists() && folder.exists(),
            "the one with their file stayed"
        );
        assert_eq!(swept.removed, 3);
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_put_where_a_file_was_is_not_followed() {
        let root = scratch("link");
        let log = root.join("pasted.tsv");
        let landed = root.join("SMKVM");
        fs::create_dir_all(&landed).unwrap();
        let file = landed.join("x.txt");
        fs::write(&file, b"x").unwrap();
        let then = SystemTime::now();
        record(&log, &[(file.clone(), false)], then).unwrap();
        let target = root.join("target.txt");
        fs::write(&target, b"x").unwrap();
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&target, &file).unwrap();

        sweep(&log, &landed, then + KEEP + DAY, KEEP).unwrap();
        assert!(target.exists());
        assert!(
            fs::symlink_metadata(&file).is_ok(),
            "the link itself is left too"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn nothing_under_a_folder_replaced_by_a_link_is_touched() {
        let root = scratch("linkdir");
        let log = root.join("pasted.tsv");
        let landed = root.join("SMKVM");
        let folder = landed.join("slides");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("a.pdf");
        fs::write(&file, b"a").unwrap();
        let then = SystemTime::now();
        record(&log, &[(folder.clone(), true), (file.clone(), false)], then).unwrap();
        // The folder is moved elsewhere and a link left in its place.
        let elsewhere = root.join("kept");
        fs::rename(&folder, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &folder).unwrap();
        // Same size and time as recorded, because it is the very file.
        sweep(&log, &landed, then + KEEP + DAY, KEEP).unwrap();
        assert!(elsewhere.join("a.pdf").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_file_handed_to_another_paste_is_kept_from_then() {
        let root = scratch("again");
        let log = root.join("pasted.tsv");
        let landed = root.join("SMKVM");
        fs::create_dir_all(&landed).unwrap();
        let file = landed.join("x.txt");
        fs::write(&file, b"x").unwrap();
        let then = SystemTime::now();
        record(&log, &[(file.clone(), false)], then).unwrap();
        record(&log, &[(file.clone(), false)], then + 6 * DAY).unwrap();

        sweep(&log, &landed, then + KEEP + DAY, KEEP).unwrap();
        assert!(file.exists(), "kept seven days from the second paste");
        sweep(&log, &landed, then + 6 * DAY + KEEP + DAY, KEEP).unwrap();
        assert!(!file.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_record_that_cannot_be_read_line_by_line_loses_only_those_lines() {
        let root = scratch("garbled");
        let log = root.join("pasted.tsv");
        fs::write(&log, "not a line\nF\tx\t1\t2\t/nowhere\n").unwrap();
        let swept = sweep(&log, &root.join("SMKVM"), SystemTime::now(), KEEP).unwrap();
        assert_eq!(swept, Swept::default());
        fs::remove_dir_all(&root).unwrap();
    }
}
