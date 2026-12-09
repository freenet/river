//! Focusing River's window through the compositor's own IPC, for the tray's Wayland fallback.
//!
//! A tray click on Wayland asks the compositor to activate River's window
//! (`xdg_activation_v1`). Tiling compositors that refuse it (Hyprland without an input serial
//! in the token, sway's default `focus_on_window_activation urgent`) leave the window where it
//! was, and the generic fallback then unmaps and re-maps it. A re-mapped toplevel is laid out
//! as a new window, so a floating River came back tiled (freenet/river#1202). Where the
//! compositor has a focus command over IPC, the tray uses it first: it switches to the
//! window's workspace if no monitor shows it (#1189) and leaves floating or tiling as it was.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long one read or write on a compositor socket may take. Compositors answer on their
/// main loop, normally in well under a millisecond; this runs on the tray's fallback thread,
/// never on the UI thread.
pub(crate) const TIMEOUT: Duration = Duration::from_millis(500);

/// What a focus request came to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The compositor said it focused the window.
    Focused,
    /// The request went out but no answer came back in time. The compositor may still focus
    /// the window, so the caller must not unmap it as well.
    Unknown(String),
    /// The compositor refused, or could not be reached: nothing was done.
    Refused(String),
}

/// One request's failure: before the request was fully sent, or after.
#[derive(Debug)]
pub(crate) enum SendError {
    NotSent(std::io::Error),
    NoAnswer(std::io::Error),
}

/// A reply fit for one log line: its first line, without control characters, at most 120
/// characters.
pub(crate) fn loggable(reply: &str) -> String {
    reply
        .trim()
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect()
}

/// A compositor River can ask to focus its window, found from the environment it set.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Compositor {
    Hyprland(PathBuf),
    Sway(PathBuf),
}

/// The Wayland display socket River's window is on: `$WAYLAND_DISPLAY`, absolute or under
/// `$XDG_RUNTIME_DIR`, as libwayland resolves it (default `wayland-0`).
fn wayland_display_path(display: Option<&str>, runtime_dir: Option<&str>) -> Option<PathBuf> {
    let display = display.filter(|d| !d.is_empty()).unwrap_or("wayland-0");
    if display.starts_with('/') {
        return Some(PathBuf::from(display));
    }
    runtime_dir
        .filter(|d| !d.is_empty())
        .map(|d| Path::new(d).join(display))
}

/// The pid of the process serving a connected unix socket.
#[cfg(target_os = "linux")]
fn peer_pid(stream: &UnixStream) -> Option<i32> {
    use std::os::fd::AsRawFd;
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes of the sizes given, and the fd is open for
    // the call's duration.
    let r = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (r == 0 && cred.pid > 0).then_some(cred.pid)
}

/// Elsewhere the server cannot be told, so no compositor socket is trusted.
#[cfg(not(target_os = "linux"))]
fn peer_pid(_stream: &UnixStream) -> Option<i32> {
    None
}

/// The pid of the process listening on `path`, by connecting and asking the kernel.
fn server_pid(path: &Path) -> Option<i32> {
    peer_pid(&UnixStream::connect(path).ok()?)
}

/// The first candidate served by the process that serves River's display. Environment variables
/// can name another compositor than the one River's window is on (a nested session, or ones a
/// systemd user manager imported from an earlier session), and a request sent there would focus
/// nothing or, answered `ok`, stop the fallback from bringing the window forward.
fn pick(display_server: i32, candidates: Vec<(Compositor, Option<i32>)>) -> Option<Compositor> {
    candidates
        .into_iter()
        .find(|(_, pid)| *pid == Some(display_server))
        .map(|(c, _)| c)
}

impl Compositor {
    /// The compositor River's window is on, if it is one with a focus command: a candidate
    /// socket from the environment counts only when the process serving it also serves
    /// River's Wayland display.
    pub(crate) fn detect() -> Option<Compositor> {
        // Handed a connected socket instead of a display name: which server it is cannot be
        // checked by path, so no compositor socket is trusted.
        if std::env::var_os("WAYLAND_SOCKET").is_some_and(|s| !s.is_empty()) {
            return None;
        }
        let display = wayland_display_path(
            std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
            std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
        )?;
        let display_server = server_pid(&display)?;
        let candidates = [
            crate::hyprland::socket().map(Compositor::Hyprland),
            crate::sway::socket().map(Compositor::Sway),
        ]
        .into_iter()
        .flatten()
        .map(|c| {
            let pid = server_pid(c.socket());
            (c, pid)
        })
        .collect();
        pick(display_server, candidates)
    }

    fn socket(&self) -> &Path {
        match self {
            Compositor::Hyprland(p) | Compositor::Sway(p) => p,
        }
    }

    /// Ask it to focus this process's window. Blocking: call it off the UI thread.
    pub(crate) fn focus_own_window(&self) -> Outcome {
        match self {
            Compositor::Hyprland(socket) => crate::hyprland::focus_own_window(socket),
            Compositor::Sway(socket) => crate::sway::focus_own_window(socket),
        }
    }

    pub(crate) fn name(&self) -> &'static str {
        match self {
            Compositor::Hyprland(_) => "Hyprland",
            Compositor::Sway(_) => "sway",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_is_logged_as_one_clean_line() {
        assert_eq!(loggable("  ok\n"), "ok");
        assert_eq!(
            loggable("warning: bad\n\n → Note: x\x1b[31m"),
            "warning: bad"
        );
        assert_eq!(loggable("a\x07b"), "ab");
        assert_eq!(loggable(&"x".repeat(500)).len(), 120);
    }

    #[test]
    fn the_display_socket_resolves_as_libwayland_does() {
        assert_eq!(
            wayland_display_path(Some("wayland-1"), Some("/run/user/1000")),
            Some(PathBuf::from("/run/user/1000/wayland-1"))
        );
        assert_eq!(
            wayland_display_path(None, Some("/run/user/1000")),
            Some(PathBuf::from("/run/user/1000/wayland-0"))
        );
        assert_eq!(
            wayland_display_path(Some("/tmp/w"), None),
            Some(PathBuf::from("/tmp/w"))
        );
        assert_eq!(wayland_display_path(Some("wayland-1"), None), None);
    }

    #[test]
    fn only_the_compositor_serving_rivers_display_is_used() {
        let hypr = || Compositor::Hyprland(PathBuf::from("/h"));
        let sway = || Compositor::Sway(PathBuf::from("/s"));
        // sway nested in Hyprland: River is on sway, Hyprland's signature was inherited.
        assert_eq!(
            pick(200, vec![(hypr(), Some(100)), (sway(), Some(200))]),
            Some(sway())
        );
        // A stale socket (nobody listening) or one served by someone else is never used.
        assert_eq!(pick(100, vec![(hypr(), None), (sway(), Some(300))]), None);
        assert_eq!(pick(100, vec![(hypr(), Some(100))]), Some(hypr()));
        assert_eq!(pick(100, vec![]), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_server_pid_is_read_from_the_kernel() {
        let dir = std::env::temp_dir().join(format!("river-peer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        let _ = std::fs::remove_file(&path);
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert_eq!(server_pid(&path), Some(std::process::id() as i32));
        drop(_listener);
        let _ = std::fs::remove_file(&path);
        assert_eq!(server_pid(&path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
