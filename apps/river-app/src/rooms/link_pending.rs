//! The rooms this device joined from their link whose first message the room has not taken yet
//! ([`super::create::link_join`]). Kept in a file of this app's own, beside the node's token:
//! nothing in the room tells such a room from a newcomer the room pruned (its cleanup drops a
//! newcomer's entry and record with their last message), so the fact is remembered here. Not in
//! the stored room, which the web UI also writes: it is this device's join, and a room the web UI
//! rewrites would lose a field it does not know.
//!
//! One room key (base58) per line. A missing file is an empty set, and so is a line that isn't a
//! key: the room is then told the rejoin wording, which is what the web UI tells them. A file
//! that exists but can't be read is left alone: nothing is written over it until it reads again,
//! so a transient error can't wipe the other rooms' records.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use ed25519_dalek::VerifyingKey;

const FILE: &str = "link-joins-pending";

#[derive(Default)]
pub struct LinkPending {
    path: Option<PathBuf>,
    rooms: HashSet<VerifyingKey>,
    /// The file exists but could not be read: `rooms` holds only what this run added, and the
    /// file is read again (and merged) before anything is written.
    unreadable: bool,
    /// Rooms removed while the file was unreadable, left out of the merge.
    removed: HashSet<VerifyingKey>,
}

impl LinkPending {
    /// The set kept in `dir`, read now unless it is kept there already (the file is not read
    /// again). `None`: kept in memory only (tests, no config dir).
    pub fn open(&mut self, dir: Option<&Path>) {
        let path = dir.map(|d| d.join(FILE));
        if path == self.path {
            return;
        }
        let read = path.as_deref().map(read);
        self.unreadable = matches!(read, Some(None));
        self.rooms = read.flatten().unwrap_or_default();
        self.removed.clear();
        self.path = path;
    }

    /// [`Self::open`] in `dir` unless it is kept somewhere already (the app's config directory,
    /// opened before the session starts).
    pub fn open_if_unset(&mut self, dir: Option<&Path>) {
        if self.path.is_none() {
            self.open(dir);
        }
    }

    pub fn contains(&self, room: &VerifyingKey) -> bool {
        self.rooms.contains(room)
    }

    pub fn insert(&mut self, room: VerifyingKey) {
        self.removed.remove(&room);
        if self.rooms.insert(room) {
            self.write();
        }
    }

    pub fn remove(&mut self, room: &VerifyingKey) {
        let had = self.rooms.remove(room);
        if self.unreadable {
            self.removed.insert(*room);
        }
        if had || self.unreadable {
            self.write();
        }
    }

    /// Forget every room not in `shown`: the rooms the stored list no longer holds (left or
    /// removed from another device or the web UI), whose records nothing else would clear.
    /// Only for a complete read of that list.
    pub fn retain(&mut self, shown: &HashSet<VerifyingKey>) {
        let before = self.rooms.len();
        self.rooms.retain(|r| shown.contains(r));
        if self.rooms.len() != before {
            self.write();
        }
    }

    fn write(&mut self) {
        let Some(path) = &self.path else { return };
        if self.unreadable {
            // Merge what the file holds now, if it reads this time; otherwise leave it alone.
            let Some(file) = read(path) else {
                crate::diag!(
                    "River: couldn't read the rooms joined from their link; not changing them"
                );
                return;
            };
            let removed = &self.removed;
            self.rooms
                .extend(file.into_iter().filter(|r| !removed.contains(r)));
            self.removed.clear();
            self.unreadable = false;
        }
        let mut keys: Vec<String> = self
            .rooms
            .iter()
            .map(|r| bs58::encode(r.to_bytes()).into_string())
            .collect();
        keys.sort();
        let text: String = keys.iter().map(|k| format!("{k}\n")).collect();
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| {
                use std::io::Write;
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(text.as_bytes())?;
                // On disk before the rename makes it the file, or a crash leaves it empty.
                f.sync_all()
            })
            .and_then(|()| std::fs::rename(&tmp, path));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            crate::diag!(
                "River: couldn't keep the rooms joined from their link: {}",
                crate::diag::scrub(&e)
            );
        }
    }
}

/// The rooms in the file: empty when it is missing, `None` when it can't be read.
fn read(path: &Path) -> Option<HashSet<VerifyingKey>> {
    // Bytes, read lossily: a corrupt (non-UTF-8) file is bad lines, skipped and rewritten, not
    // an unreadable file that would never be written again.
    let text = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(HashSet::new()),
        Err(_) => return None,
    };
    Some(
        text.lines()
            .filter_map(|l| bs58::decode(l.trim()).into_vec().ok())
            .filter_map(|b| <[u8; 32]>::try_from(b).ok())
            .filter_map(|b| VerifyingKey::from_bytes(&b).ok())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_set_is_kept_across_runs_and_a_bad_line_is_skipped() {
        let dir = std::env::temp_dir().join(format!("link-pending-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = ed25519_dalek::SigningKey::from_bytes(&[1; 32]).verifying_key();
        let b = ed25519_dalek::SigningKey::from_bytes(&[2; 32]).verifying_key();
        let mut p = LinkPending::default();
        p.open(Some(&dir));
        p.insert(a);
        p.insert(b);
        p.remove(&b);
        let mut again = LinkPending::default();
        again.open(Some(&dir));
        assert!(again.contains(&a) && !again.contains(&b));
        std::fs::write(dir.join(FILE), "junk\n").unwrap();
        let mut bad = LinkPending::default();
        bad.open(Some(&dir));
        assert!(!bad.contains(&a));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file that can't be read (here a directory where the file belongs) is not an empty set to
    /// write over: it is left alone, and once it reads again what it holds and what this run
    /// added are both kept.
    #[test]
    fn an_unreadable_file_is_not_written_over() {
        let dir = std::env::temp_dir().join(format!("link-pending-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(FILE)).unwrap();
        let [a, b, c] =
            [1u8, 2, 3].map(|n| ed25519_dalek::SigningKey::from_bytes(&[n; 32]).verifying_key());
        let line = |k: &VerifyingKey| format!("{}\n", bs58::encode(k.to_bytes()).into_string());
        let mut p = LinkPending::default();
        p.open(Some(&dir));
        p.insert(a);
        assert!(dir.join(FILE).is_dir(), "left alone");
        assert!(p.contains(&a), "kept in memory for this run");
        // It reads again: what it held and what this run added are both kept.
        std::fs::remove_dir(dir.join(FILE)).unwrap();
        std::fs::write(dir.join(FILE), line(&b)).unwrap();
        p.insert(c);
        let mut again = LinkPending::default();
        again.open(Some(&dir));
        assert!(again.contains(&a) && again.contains(&b) && again.contains(&c));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A corrupt file (not UTF-8) is not unreadable: its good lines are kept and it is rewritten.
    #[test]
    fn a_corrupt_file_is_read_around_and_rewritten() {
        let dir = std::env::temp_dir().join(format!("link-pending-corrupt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let [a, b] =
            [4u8, 5].map(|n| ed25519_dalek::SigningKey::from_bytes(&[n; 32]).verifying_key());
        let mut bytes = format!("{}\n", bs58::encode(b.to_bytes()).into_string()).into_bytes();
        bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
        std::fs::write(dir.join(FILE), &bytes).unwrap();
        let mut p = LinkPending::default();
        p.open(Some(&dir));
        assert!(p.contains(&b), "the good line is read");
        p.insert(a);
        let mut again = LinkPending::default();
        again.open(Some(&dir));
        assert!(
            again.contains(&a) && again.contains(&b),
            "rewritten with both"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
