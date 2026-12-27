//! This device's file of the Mentions & Replies log ([`crate::chat::mentions`]), so it survives a
//! restart.
//!
//! One JSON file, `inbox.json`, readable only by the user: it holds the text of messages, private
//! rooms' included. Each node has its own, in the directory its grant is kept in
//! ([`super::token::node_dir`]), because the rooms are the node's.
//!
//! Read when a node is taken up and written whole on every change. That is rare (a mention
//! arrives or is read) and the file is small (at most [`crate::chat::mentions::MAX_ITEMS`] short
//! items), so it is written where it changes, on the UI thread, and a quit has nothing to wait for.
//!
//! Nothing here logs what the file holds.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::token::{create_private_dir, private_file, sync_dir};
use crate::chat::mentions::MentionItem;

const FILE_NAME: &str = "inbox.json";

#[derive(Deserialize)]
struct Saved {
    mentions: Vec<MentionItem>,
}

#[derive(Serialize)]
struct Saving<'a> {
    mentions: &'a [MentionItem],
}

pub struct InboxStore {
    /// `None` when the file could not be read: it is then left alone for this run.
    path: Option<PathBuf>,
}

impl InboxStore {
    /// The store in `dir`, and what it holds. A file that is not an inbox is moved to
    /// `inbox.json.bad` and the store starts empty.
    pub fn open(dir: &Path) -> (Self, Vec<MentionItem>) {
        let path = dir.join(FILE_NAME);
        let mentions = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Saved>(&bytes) {
                Ok(saved) => saved.mentions,
                Err(_) => {
                    crate::diag!("River: the saved inbox was unreadable; moved aside");
                    let _ = fs::rename(&path, dir.join(format!("{FILE_NAME}.bad")));
                    Vec::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                crate::diag!(
                    "River: the saved inbox was not read, and is not saved this time: {}",
                    crate::diag::scrub(e.to_string())
                );
                return (InboxStore { path: None }, Vec::new());
            }
        };
        (InboxStore { path: Some(path) }, mentions)
    }

    /// Keep `mentions`. A failure is said in the log; the next change tries again.
    pub fn save(&self, mentions: &[MentionItem]) {
        let Some(path) = &self.path else {
            return;
        };
        if let Err(e) = write(path, mentions) {
            crate::diag!(
                "River: the inbox was not saved: {}",
                crate::diag::scrub(e.to_string())
            );
        }
    }
}

/// Write the file whole or not at all: to a temporary file, synced, then renamed over it.
fn write(path: &Path, mentions: &[MentionItem]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    create_private_dir(dir)?;
    let bytes = serde_json::to_vec(&Saving { mentions })?;
    let tmp: PathBuf = dir.join(format!(".{FILE_NAME}.tmp"));
    // Left by a run that died while writing; `private_file` only creates.
    let _ = fs::remove_file(&tmp);
    let mut file = private_file(&tmp)?;
    let written = file.write_all(&bytes).and_then(|()| file.sync_all());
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

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("river-inbox-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn saved(text: &str) -> Vec<MentionItem> {
        vec![MentionItem {
            room: "room".into(),
            me: 3,
            message: "1".into(),
            author: 7,
            author_name: "Ravon".into(),
            time: 5,
            snippet: text.into(),
            reply: false,
            read: false,
        }]
    }

    #[test]
    fn what_is_saved_is_there_after_a_restart() {
        let dir = temp_dir("restart").join("nodes").join("a");
        let (store, held) = InboxStore::open(&dir);
        assert!(held.is_empty());
        store.save(&saved("old"));
        store.save(&saved("new"));
        assert_eq!(InboxStore::open(&dir).1, saved("new"));
        let _ = fs::remove_dir_all(dir.parent().unwrap().parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn only_the_user_can_read_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        InboxStore::open(&dir).0.save(&saved("secret"));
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
        let (store, held) = InboxStore::open(&dir);
        assert!(held.is_empty());
        assert_eq!(
            fs::read(dir.join(format!("{FILE_NAME}.bad"))).unwrap(),
            b"not json"
        );
        store.save(&saved("x"));
        assert_eq!(InboxStore::open(&dir).1, saved("x"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_left_alone() {
        let dir = temp_dir("unreadable");
        // A directory where the file should be: it exists and reading it fails.
        fs::create_dir_all(dir.join(FILE_NAME)).unwrap();
        InboxStore::open(&dir).0.save(&saved("x"));
        assert!(dir.join(FILE_NAME).is_dir());
        let _ = fs::remove_dir_all(&dir);
    }
}
