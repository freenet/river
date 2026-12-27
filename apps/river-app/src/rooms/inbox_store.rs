//! This device's file of the inbox: the Mentions & Replies log and how far each room was read
//! ([`crate::chat::mentions`]), so both survive a restart.
//!
//! One JSON file, `inbox.json`, in the app's config directory, readable only by the user: it holds
//! the text of messages, private rooms' included. The content is kept per node, because the rooms
//! (and who the user is in them) are the node's.
//!
//! Only one River runs over a config directory (the desktop shell's instance check), so the file
//! is read once at start and what is in memory is then written whole, on a thread of its own:
//! the caller is the UI thread. Writes that queue up are folded into the last one.
//!
//! Nothing here logs what the file holds.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use serde::{Deserialize, Serialize};

use super::token::{create_private_dir, private_file, sync_dir};
use crate::chat::mentions::Saved;

const FILE_NAME: &str = "inbox.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Book {
    /// By the node's address (`host:port`).
    #[serde(default)]
    nodes: BTreeMap<String, Saved>,
}

pub struct InboxStore {
    book: Book,
    /// `None` when the file could not be read: it is then left alone for this run.
    writer: Option<(mpsc::Sender<Vec<u8>>, std::thread::JoinHandle<()>)>,
}

impl InboxStore {
    /// The store kept in `dir`, the app's config directory. A file that does not hold an inbox is
    /// moved to `inbox.json.bad` and the store starts empty.
    pub fn open(dir: &Path) -> Self {
        let path = dir.join(FILE_NAME);
        let book = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                crate::diag!("River: the saved inbox was unreadable; moved aside");
                let _ = fs::rename(&path, dir.join(format!("{FILE_NAME}.bad")));
                Book::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Book::default(),
            Err(e) => {
                crate::diag!(
                    "River: the saved inbox was not read, and is not saved this time: {}",
                    crate::diag::scrub(e.to_string())
                );
                return InboxStore {
                    book: Book::default(),
                    writer: None,
                };
            }
        };
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let thread = std::thread::Builder::new()
            .name("inbox-store".into())
            .spawn(move || {
                while let Ok(mut bytes) = rx.recv() {
                    while let Ok(newer) = rx.try_recv() {
                        bytes = newer;
                    }
                    if let Err(e) = write(&path, &bytes) {
                        crate::diag!(
                            "River: the inbox was not saved: {}",
                            crate::diag::scrub(e.to_string())
                        );
                    }
                }
            });
        InboxStore {
            book,
            writer: thread.ok().map(|t| (tx, t)),
        }
    }

    /// What is kept for the node at `node`.
    pub fn load(&self, node: &str) -> Saved {
        self.book.nodes.get(node).cloned().unwrap_or_default()
    }

    /// Keep `saved` for the node at `node`. Returns at once; the file is written soon after.
    pub fn save(&mut self, node: &str, saved: Saved) {
        self.book.nodes.insert(node.to_owned(), saved);
        let Some((tx, _)) = &self.writer else {
            return;
        };
        match serde_json::to_vec(&self.book) {
            Ok(bytes) => {
                let _ = tx.send(bytes);
            }
            Err(_) => crate::diag!("River: the inbox could not be encoded"),
        }
    }
}

/// Waits for what was saved to be on disk.
impl Drop for InboxStore {
    fn drop(&mut self) {
        if let Some((tx, thread)) = self.writer.take() {
            drop(tx);
            let _ = thread.join();
        }
    }
}

/// Write the file whole or not at all: to a temporary file, synced, then renamed over it.
fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    create_private_dir(dir)?;
    let tmp: PathBuf = dir.join(format!(".{FILE_NAME}.tmp"));
    // Left by a run that died while writing; `private_file` only creates.
    let _ = fs::remove_file(&tmp);
    let mut file = private_file(&tmp)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written.and_then(|()| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::mentions::{MentionItem, SavedMark};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("river-inbox-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn saved(text: &str) -> Saved {
        Saved {
            mentions: vec![MentionItem {
                room: "room".into(),
                message: "1".into(),
                author: 7,
                author_name: "Ravon".into(),
                time: 5,
                snippet: text.into(),
                reply: false,
                read: false,
            }],
            read: BTreeMap::from([(
                "room".to_owned(),
                SavedMark {
                    message: "1".into(),
                    time: 5,
                },
            )]),
        }
    }

    #[test]
    fn what_is_saved_is_there_after_a_restart_and_each_node_has_its_own() {
        let dir = temp_dir("restart");
        let mut store = InboxStore::open(&dir);
        assert_eq!(store.load("a:1"), Saved::default());
        store.save("a:1", saved("old"));
        store.save("b:2", saved("other"));
        store.save("a:1", saved("new"));
        drop(store);
        let store = InboxStore::open(&dir);
        assert_eq!(store.load("a:1"), saved("new"));
        assert_eq!(store.load("b:2"), saved("other"));
        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_can_read_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        let mut store = InboxStore::open(&dir);
        store.save("a:1", saved("secret"));
        drop(store);
        let mode = fs::metadata(dir.join(FILE_NAME))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_is_not_an_inbox_is_moved_aside_and_saving_works_again() {
        let dir = temp_dir("bad");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(FILE_NAME), b"not json").unwrap();
        let mut store = InboxStore::open(&dir);
        assert_eq!(store.load("a:1"), Saved::default());
        assert_eq!(
            fs::read(dir.join(format!("{FILE_NAME}.bad"))).unwrap(),
            b"not json"
        );
        store.save("a:1", saved("x"));
        drop(store);
        assert_eq!(InboxStore::open(&dir).load("a:1"), saved("x"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        let dir = temp_dir("unreadable");
        // A directory where the file should be: it exists and reading it fails.
        fs::create_dir_all(dir.join(FILE_NAME)).unwrap();
        let mut store = InboxStore::open(&dir);
        store.save("a:1", saved("x"));
        drop(store);
        assert!(dir.join(FILE_NAME).is_dir());
        let _ = fs::remove_dir_all(&dir);
    }
}
