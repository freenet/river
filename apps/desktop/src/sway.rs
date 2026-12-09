//! Focusing River's window through sway's IPC socket (`$SWAYSOCK`), for the tray's Wayland
//! fallback. See [`crate::compositor`] for why.
//!
//! sway's default `focus_on_window_activation urgent` never focuses a window on activation, so
//! every tray "show" of a mapped, unfocused River reached the unmap and re-map, and a floating
//! River came back tiled. `[pid=N] focus` focuses the window, switching to its workspace, and
//! leaves it floating or tiled.
//!
//! The protocol is i3's: `i3-ipc`, the payload length and the message type as native-endian
//! `u32`s, then the payload. `RUN_COMMAND` (0) answers a JSON array with one
//! `{"success": bool, "error": ...}` per command; criteria that match nothing answer
//! `"No matching node."`. sway keeps the connection open, so the reply is read by its length.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::compositor::{Outcome, SendError, connect_checked, loggable};

const MAGIC: &[u8; 6] = b"i3-ipc";
const RUN_COMMAND: u32 = 0;
/// A command's answer is a short JSON array.
const MAX_REPLY: u32 = 64 * 1024;

/// The command that focuses the window of process `pid`.
pub(crate) fn focus_command(pid: u32) -> String {
    format!("[pid={pid}] focus")
}

/// One i3-ipc message.
pub(crate) fn frame(kind: u32, payload: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(14 + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    out.extend_from_slice(&kind.to_ne_bytes());
    out.extend_from_slice(payload.as_bytes());
    out
}

/// What a `RUN_COMMAND` answer says: focused only when every command succeeded.
pub(crate) fn outcome_of(reply: &[u8]) -> Outcome {
    let results: Vec<serde_json::Value> = match serde_json::from_slice(reply) {
        Ok(v) => v,
        Err(_) => {
            return Outcome::Refused(loggable(&String::from_utf8_lossy(reply)));
        }
    };
    if !results.is_empty()
        && results
            .iter()
            .all(|r| r.get("success").and_then(|s| s.as_bool()) == Some(true))
    {
        return Outcome::Focused;
    }
    let errors: Vec<String> = results
        .iter()
        .filter_map(|r| r.get("error").and_then(|e| e.as_str()).map(loggable))
        .collect();
    Outcome::Refused(if errors.is_empty() {
        "no success".to_string()
    } else {
        errors.join(" / ")
    })
}

/// sway's socket, when this process runs under sway and the socket exists.
pub(crate) fn socket() -> Option<PathBuf> {
    socket_from(std::env::var("SWAYSOCK").ok().as_deref())
}

fn socket_from(swaysock: Option<&str>) -> Option<PathBuf> {
    swaysock
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.exists())
}

/// One command and its answer's payload.
fn request(socket: &Path, expected_server: i32, command: &str) -> Result<Vec<u8>, SendError> {
    let mut stream = connect_checked(socket, expected_server)?;
    stream
        .write_all(&frame(RUN_COMMAND, command))
        .map_err(SendError::NotSent)?;
    let mut header = [0u8; 14];
    stream
        .read_exact(&mut header)
        .map_err(SendError::NoAnswer)?;
    let bad = |what: &str| SendError::NoAnswer(std::io::Error::other(what.to_string()));
    if &header[..6] != MAGIC {
        return Err(bad("not an i3-ipc reply"));
    }
    let len = u32::from_ne_bytes(header[6..10].try_into().expect("4 bytes"));
    if len > MAX_REPLY {
        return Err(bad("reply too long"));
    }
    let mut payload = vec![0u8; len as usize];
    stream
        .read_exact(&mut payload)
        .map_err(SendError::NoAnswer)?;
    Ok(payload)
}

/// Focus this process's window through sway at `socket`, if `display_server` serves it.
/// Blocking: call it off the UI thread.
pub(crate) fn focus_own_window(socket: &Path, display_server: i32) -> Outcome {
    match request(socket, display_server, &focus_command(std::process::id())) {
        Ok(reply) => outcome_of(&reply),
        Err(SendError::WrongServer) => Outcome::NotOurs,
        Err(SendError::NotSent(e)) => Outcome::Refused(e.to_string()),
        // The command went out: sway may have run it, so this is not a refusal.
        Err(SendError::NoAnswer(e)) => Outcome::Unknown(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    /// The fake servers run in this process, so it is their server pid.
    fn me() -> i32 {
        std::process::id() as i32
    }

    #[test]
    fn the_command_names_our_pid_and_frames_as_i3_ipc() {
        assert_eq!(focus_command(4242), "[pid=4242] focus");
        let f = frame(RUN_COMMAND, "[pid=1] focus");
        assert_eq!(&f[..6], b"i3-ipc");
        assert_eq!(u32::from_ne_bytes(f[6..10].try_into().unwrap()), 13);
        assert_eq!(u32::from_ne_bytes(f[10..14].try_into().unwrap()), 0);
        assert_eq!(&f[14..], b"[pid=1] focus");
    }

    #[test]
    fn only_every_command_succeeding_counts_as_focused() {
        assert_eq!(outcome_of(br#"[ { "success": true } ]"#), Outcome::Focused);
        assert_eq!(
            outcome_of(
                br#"[ { "success": false, "parse_error": false, "error": "No matching node." } ]"#
            ),
            Outcome::Refused("No matching node.".into())
        );
        assert!(matches!(outcome_of(b"[]"), Outcome::Refused(_)));
        assert!(matches!(outcome_of(b"garbage"), Outcome::Refused(_)));
        assert!(matches!(
            outcome_of(br#"[ { "success": true }, { "success": false } ]"#),
            Outcome::Refused(_)
        ));
    }

    #[test]
    fn the_socket_comes_from_swaysock_only_when_it_exists() {
        assert_eq!(socket_from(None), None);
        assert_eq!(socket_from(Some("")), None);
        assert_eq!(socket_from(Some("/nonexistent/sway-ipc.sock")), None);
    }

    #[cfg(target_os = "linux")]
    /// A fake sway: reads one framed command, answers, and (like sway) keeps the connection open.
    fn fake_sway(
        name: &str,
        answer: Option<&'static [u8]>,
    ) -> (
        PathBuf,
        std::thread::JoinHandle<Vec<u8>>,
        std::sync::mpsc::Sender<()>,
    ) {
        let dir = std::env::temp_dir().join(format!("river-sway-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sway-ipc.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut header = [0u8; 14];
            conn.read_exact(&mut header).unwrap();
            let len = u32::from_ne_bytes(header[6..10].try_into().unwrap()) as usize;
            let mut body = vec![0u8; len];
            conn.read_exact(&mut body).unwrap();
            if let Some(answer) = answer {
                let s = std::str::from_utf8(answer).unwrap();
                conn.write_all(&frame(RUN_COMMAND, s)).unwrap();
            }
            let _ = done_rx.recv();
            body
        });
        (path, server, done_tx)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_command_round_trips_over_a_connection_sway_keeps_open() {
        let (path, server, done) = fake_sway("ok", Some(br#"[ { "success": true } ]"#));
        assert_eq!(focus_own_window(&path, me()), Outcome::Focused);
        let _ = done.send(());
        let sent = server.join().unwrap();
        assert_eq!(sent, focus_command(std::process::id()).as_bytes());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_sway_that_never_answers_is_unknown_and_a_missing_one_not_ours() {
        let (path, server, done) = fake_sway("mute", None);
        assert!(matches!(focus_own_window(&path, me()), Outcome::Unknown(_)));
        let _ = done.send(());
        server.join().unwrap();
        // No socket at all: not ours, so the next candidate is asked.
        let _ = std::fs::remove_file(&path);
        assert_eq!(focus_own_window(&path, me()), Outcome::NotOurs);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(target_os = "linux")]
    /// A server that reads the command and answers raw bytes.
    fn raw_server(name: &str, reply: Vec<u8>) -> (PathBuf, std::thread::JoinHandle<()>) {
        let dir = std::env::temp_dir().join(format!("river-sway-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sway-ipc.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut header = [0u8; 14];
            conn.read_exact(&mut header).unwrap();
            let len = u32::from_ne_bytes(header[6..10].try_into().unwrap()) as usize;
            let mut body = vec![0u8; len];
            conn.read_exact(&mut body).unwrap();
            conn.write_all(&reply).unwrap();
        });
        (path, server)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_reply_with_bad_magic_or_too_long_is_unknown() {
        // The command went out, so a reply that is not sway's cannot prove nothing was done.
        let mut bad_magic = frame(RUN_COMMAND, r#"[ { "success": true } ]"#);
        bad_magic[..6].copy_from_slice(b"xx-ipc");
        let mut too_long = b"i3-ipc".to_vec();
        too_long.extend_from_slice(&(MAX_REPLY + 1).to_ne_bytes());
        too_long.extend_from_slice(&RUN_COMMAND.to_ne_bytes());
        for (name, reply) in [("magic", bad_magic), ("long", too_long)] {
            let (path, server) = raw_server(name, reply);
            let r = focus_own_window(&path, me());
            server.join().unwrap();
            assert!(matches!(r, Outcome::Unknown(_)), "{name}: {r:?}");
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }
}
