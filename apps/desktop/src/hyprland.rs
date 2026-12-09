//! Focusing River's window through Hyprland's IPC socket, for the tray's Wayland fallback.
//!
//! A tray click on Wayland asks the compositor to activate the window (`xdg_activation_v1`).
//! Hyprland grants focus only to a token carrying a recent input serial of the client that
//! asked for it, and Waybar's tray passes none, so the click usually only marks River urgent.
//! The generic fallback then unmaps and re-maps the window, and Hyprland lays a re-mapped
//! toplevel out as a new window: tiled, whatever it was before (freenet/river#1202). Hyprland's
//! own focus dispatcher brings the window forward, switching to its workspace if no monitor
//! shows it, and leaves it floating or tiled as it was, so the tray uses it first when River
//! runs under Hyprland.
//!
//! Hyprland 0.57 moved its config, and with it `dispatch`, to Lua, so the Lua form is tried
//! first and the older `focuswindow` dispatcher second. Both answer `ok` on success.
//!
//! Accepted limit: a Hyprland that answers `ok` without focusing gets no unmap and re-map after
//! it, since doing one would bring the tiling bug back for every slow focus. That is a
//! `nofocus` window rule, or, on hyprlang releases whose `focuswindow` answered `ok`
//! unconditionally, a pid that matches no window of ours (River in a pid namespace). 0.57
//! answers that case with a warning, which counts as a refusal.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::compositor::{Outcome, SendError, connect_checked, loggable};

/// Hyprland's answer to a dispatch is a word or a line of error text.
const MAX_REPLY: u64 = 4 * 1024;

/// Hyprland's request socket paths for an instance, newest layout first: under
/// `$XDG_RUNTIME_DIR/hypr` since 0.40, under `/tmp/hypr` before. None without an instance
/// signature, which Hyprland sets for every client it starts.
pub(crate) fn socket_paths(runtime_dir: Option<&str>, signature: Option<&str>) -> Vec<PathBuf> {
    let Some(signature) =
        signature.filter(|s| !s.is_empty() && !s.contains('/') && *s != "." && *s != "..")
    else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    if let Some(dir) = runtime_dir.filter(|d| !d.is_empty()) {
        paths.push(
            PathBuf::from(dir)
                .join("hypr")
                .join(signature)
                .join(".socket.sock"),
        );
    }
    paths.push(
        PathBuf::from("/tmp/hypr")
            .join(signature)
            .join(".socket.sock"),
    );
    paths
}

/// The requests that focus the window of process `pid`, in the order to try them: Lua
/// (Hyprland 0.57 and later), then hyprlang.
pub(crate) fn focus_requests(pid: u32) -> [String; 2] {
    [
        format!("dispatch hl.dsp.focus({{ window = 'pid:{pid}' }})"),
        format!("dispatch focuswindow pid:{pid}"),
    ]
}

/// Focus the window of `pid`, sending each request through `send` until one answers `ok`.
/// Stops at the first transport error: the other form goes to the same socket.
pub(crate) fn focus_with(
    pid: u32,
    mut send: impl FnMut(&str) -> Result<String, SendError>,
) -> Outcome {
    let mut replies = Vec::new();
    for request in focus_requests(pid) {
        match send(&request) {
            Ok(reply) if reply.trim() == "ok" => return Outcome::Focused,
            Ok(reply) => replies.push(loggable(&reply)),
            Err(SendError::NoAnswer(e)) => {
                replies.push(e.to_string());
                return Outcome::Unknown(replies.join(" / "));
            }
            Err(SendError::NotSent(e)) => {
                replies.push(e.to_string());
                break;
            }
            // Nothing was sent to it. After ours already answered (the socket changed hands in
            // between), this compositor is still the one that refused.
            Err(SendError::WrongServer) if replies.is_empty() => return Outcome::NotOurs,
            Err(SendError::WrongServer) => break,
        }
    }
    Outcome::Refused(replies.join(" / "))
}

/// The socket of the Hyprland this process runs under, if it does.
pub(crate) fn socket() -> Option<PathBuf> {
    socket_paths(
        std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
        std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().as_deref(),
    )
    .into_iter()
    .find(|p| p.exists())
}

/// One request and its answer: Hyprland reads the request, writes the answer and closes.
fn request(socket: &Path, expected_server: i32, body: &str) -> Result<String, SendError> {
    let mut stream = connect_checked(socket, expected_server)?;
    stream
        .write_all(body.as_bytes())
        .map_err(SendError::NotSent)?;
    let mut reply = Vec::new();
    stream
        .take(MAX_REPLY)
        .read_to_end(&mut reply)
        .map_err(SendError::NoAnswer)?;
    Ok(String::from_utf8_lossy(&reply).into_owned())
}

/// Focus this process's window through Hyprland at `socket`, if `display_server` serves it.
/// Blocking: call it off the UI thread. Reads and writes are bounded by the compositor
/// timeout; the connect is not, but a local socket's connect blocks only while the accept
/// backlog is full, when the desktop is frozen anyway.
pub(crate) fn focus_own_window(socket: &Path, display_server: i32) -> Outcome {
    focus_with(std::process::id(), |body| {
        request(socket, display_server, body)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_socket_is_found_from_the_runtime_dir_and_signature() {
        assert_eq!(
            socket_paths(Some("/run/user/1000"), Some("abc_1_2")),
            [
                PathBuf::from("/run/user/1000/hypr/abc_1_2/.socket.sock"),
                PathBuf::from("/tmp/hypr/abc_1_2/.socket.sock"),
            ]
        );
        assert_eq!(
            socket_paths(None, Some("abc")),
            [PathBuf::from("/tmp/hypr/abc/.socket.sock")]
        );
        // Not under Hyprland, or a signature that would walk out of its directory.
        assert!(socket_paths(Some("/run/user/1000"), None).is_empty());
        assert!(socket_paths(Some("/run/user/1000"), Some("")).is_empty());
        assert!(socket_paths(Some("/run/user/1000"), Some("../x")).is_empty());
        assert!(socket_paths(Some("/run/user/1000"), Some("..")).is_empty());
        assert!(socket_paths(Some("/run/user/1000"), Some(".")).is_empty());
    }

    #[test]
    fn the_lua_form_goes_first_and_the_hyprlang_form_second() {
        assert_eq!(
            focus_requests(4242),
            [
                "dispatch hl.dsp.focus({ window = 'pid:4242' })".to_string(),
                "dispatch focuswindow pid:4242".to_string(),
            ]
        );
    }

    #[test]
    fn focus_stops_at_the_first_ok_and_reports_every_refusal() {
        let not_sent = || SendError::NotSent(std::io::ErrorKind::ConnectionRefused.into());
        // Lua Hyprland: the first form works.
        let mut sent = Vec::new();
        let r = focus_with(7, |b| {
            sent.push(b.to_string());
            Ok("ok".into())
        });
        assert_eq!(r, Outcome::Focused);
        assert_eq!(sent.len(), 1);

        // Hyprlang Hyprland refuses the Lua form and takes the old dispatcher.
        let mut sent = Vec::new();
        let r = focus_with(7, |b| {
            sent.push(b.to_string());
            Ok(if b.contains("focuswindow") {
                "ok\n"
            } else {
                "Invalid dispatcher"
            }
            .into())
        });
        assert_eq!(r, Outcome::Focused);
        assert_eq!(sent.len(), 2);

        // No window of ours mapped: both refuse, on one log line each, and the caller falls
        // back. Lua Hyprland's multi-line note is cut to its first line.
        let r = focus_with(7, |b| {
            Ok(if b.contains("focuswindow") {
                "warning: bad\n\n → Note: dispatch in lua\x1b[31m"
            } else {
                "warning: hl.focus: window not found"
            }
            .into())
        });
        assert_eq!(
            r,
            Outcome::Refused("warning: hl.focus: window not found / warning: bad".into())
        );

        // A dead socket is not tried twice.
        let mut calls = 0;
        let r = focus_with(7, |_| {
            calls += 1;
            Err(not_sent())
        });
        assert!(matches!(r, Outcome::Refused(_)));
        assert_eq!(calls, 1);

        // Another session's Hyprland: nothing is sent to it, and nothing more is tried.
        let mut calls = 0;
        let r = focus_with(7, |_| {
            calls += 1;
            Err(SendError::WrongServer)
        });
        assert_eq!(r, Outcome::NotOurs);
        assert_eq!(calls, 1);

        // Ours refused the Lua form, then the socket changed hands: still ours that refused, so
        // the generic fallback runs rather than another compositor being asked.
        let mut calls = 0;
        let r = focus_with(7, |_| {
            calls += 1;
            if calls == 1 {
                Ok("Invalid dispatcher".into())
            } else {
                Err(SendError::WrongServer)
            }
        });
        assert_eq!(r, Outcome::Refused("Invalid dispatcher".into()));
        assert_eq!(calls, 2);

        // Sent but unanswered: Hyprland may still focus, so this is not a refusal, and the
        // other form is not sent on top of it.
        let mut calls = 0;
        let r = focus_with(7, |_| {
            calls += 1;
            Err(SendError::NoAnswer(std::io::ErrorKind::WouldBlock.into()))
        });
        assert!(matches!(r, Outcome::Unknown(_)));
        assert_eq!(calls, 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_that_takes_the_request_but_never_answers_is_unknown() {
        let dir = std::env::temp_dir().join(format!("river-hypr-mute-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".socket.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            // Hold the connection open without answering until the client gave up.
            let _ = done_rx.recv();
            drop(conn);
        });
        let r = focus_own_window(&path, std::process::id() as i32);
        let _ = done_tx.send(());
        server.join().unwrap();
        assert!(matches!(r, Outcome::Unknown(_)), "{r:?}");
        // No socket at all: not ours, so the next candidate is asked.
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            focus_own_window(&path, std::process::id() as i32),
            Outcome::NotOurs
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_request_round_trips_over_a_unix_socket() {
        let dir = std::env::temp_dir().join(format!("river-hypr-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".socket.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0u8; 256];
            let n = conn.read(&mut buf).unwrap();
            let got = String::from_utf8_lossy(&buf[..n]).into_owned();
            conn.write_all(b"ok").unwrap();
            got
        });
        assert_eq!(
            request(
                &path,
                std::process::id() as i32,
                "dispatch focuswindow pid:1"
            )
            .ok()
            .as_deref(),
            Some("ok")
        );
        assert_eq!(server.join().unwrap(), "dispatch focuswindow pid:1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
