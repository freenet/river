//! Focusing River's window through the compositor's own IPC, for the tray's Wayland fallback.
//!
//! A tray click on Wayland asks the compositor to activate River's window
//! (`xdg_activation_v1`). Tiling compositors that refuse it (Hyprland without an input serial
//! in the token, sway's default `focus_on_window_activation urgent`) leave the window where it
//! was, and the generic fallback then unmaps and re-maps it. A re-mapped toplevel is laid out
//! as a new window, so a floating River came back tiled (freenet/river#1202). Where the
//! compositor has a focus command over IPC, the tray uses it first: it switches to the
//! window's workspace if no monitor shows it (#1189) and leaves floating or tiling as it was.
//!
//! A window hidden to the tray has to be mapped anew, so [`crate::keep_floating`] asks the same
//! compositors how it was placed and puts it back.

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
    /// The compositor said it did what was asked: focused the window, or floated it.
    Focused,
    /// The request went out but no answer came back in time. The compositor may still focus
    /// the window, so the caller must not unmap it as well.
    Unknown(String),
    /// Our compositor refused, or a request to it failed before it was sent: nothing was done.
    Refused(String),
    /// The socket is not confirmed to be served by the process serving River's display: it is
    /// another session's compositor, or nobody answers it (a socket file a crashed compositor
    /// left). Nothing was sent, and the next candidate is tried.
    NotOurs,
}

/// One request's failure: before the request was fully sent, or after.
#[derive(Debug)]
pub(crate) enum SendError {
    NotSent(std::io::Error),
    NoAnswer(std::io::Error),
    /// Not confirmed to be the expected compositor: the connect failed (nobody listens), or
    /// another process serves the socket. Nothing was written.
    WrongServer,
}

/// Connect to a compositor's IPC socket, checking on the same connection, before anything is
/// written, that it is served by `expected_server` (the process serving River's display).
/// Nothing is written to another server (it may still see a connection open and close), and our
/// own compositor is never connected to without a request, since it answers even an empty one.
/// A socket nobody listens on is not ours either: an environment variable a crashed or earlier
/// session left must not stop the next candidate from being asked.
///
/// `None` skips the check, for i3: it does not serve the X display, so nothing can be matched.
pub(crate) fn connect_checked(
    path: &Path,
    expected_server: Option<i32>,
) -> Result<UnixStream, SendError> {
    let stream = UnixStream::connect(path).map_err(|_| SendError::WrongServer)?;
    if expected_server.is_some() && peer_pid(&stream) != expected_server {
        return Err(SendError::WrongServer);
    }
    stream
        .set_read_timeout(Some(TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(TIMEOUT)))
        .map_err(SendError::NotSent)?;
    Ok(stream)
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

/// Whether River was handed its Wayland connection as an fd (`$WAYLAND_SOCKET`) rather than a
/// display name. libwayland and winit remove the variable once they connect, so it is noted at
/// start by [`note_start_env`].
static STARTED_WITH_WAYLAND_SOCKET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Note what the environment said at start, before the window connects. Call first in `main`.
pub(crate) fn note_start_env() {
    STARTED_WITH_WAYLAND_SOCKET
        .get_or_init(|| std::env::var_os("WAYLAND_SOCKET").is_some_and(|s| !s.is_empty()));
}

/// The Wayland display socket River's window is on: `$WAYLAND_DISPLAY`, absolute or under
/// `$XDG_RUNTIME_DIR`, `wayland-0` when unset, as libwayland resolves it. An empty value names
/// the runtime directory itself to libwayland, which is no socket.
fn wayland_display_path(display: Option<&str>, runtime_dir: Option<&str>) -> Option<PathBuf> {
    let display = display.unwrap_or("wayland-0");
    if display.is_empty() {
        return None;
    }
    if display.starts_with('/') {
        return Some(PathBuf::from(display));
    }
    runtime_dir
        .filter(|d| !d.is_empty())
        .map(|d| Path::new(d).join(display))
}

/// The pid of the process serving a connected unix socket. That is the process that called
/// `listen()`: a compositor whose socket a display manager or systemd made for it does not
/// match, and then no compositor IPC is used (the generic fallback runs, as before).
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
    // A peer in another pid namespace reads as pid 0.
    (r == 0 && len as usize == std::mem::size_of::<libc::ucred>() && cred.pid > 0)
        .then_some(cred.pid)
}

/// Elsewhere the server cannot be told, so no compositor socket is trusted.
#[cfg(not(target_os = "linux"))]
fn peer_pid(_stream: &UnixStream) -> Option<i32> {
    None
}

/// The pid of the process serving River's Wayland display socket. Connecting registers a
/// Wayland client that leaves at once, which every compositor handles.
fn display_server_pid(path: &Path) -> Option<i32> {
    peer_pid(&UnixStream::connect(path).ok()?)
}

/// The compositors to ask, and the process each must be served by.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    pub(crate) display_server: i32,
    pub(crate) candidates: Vec<Compositor>,
}

/// Environment variables can name another compositor than the one River's window is on (a
/// nested session, or variables a systemd user manager imported from an earlier session), and a
/// request sent there would focus nothing or, answered `ok`, stop the fallback from bringing
/// the window forward. So a candidate is asked only over a connection served by the process
/// that serves River's display ([`connect_checked`]).
fn plan_with(
    started_with_wayland_socket: bool,
    display: Option<&str>,
    runtime_dir: Option<&str>,
    candidates: Vec<Compositor>,
    display_server_pid: impl Fn(&Path) -> Option<i32>,
) -> Option<Plan> {
    // Handed an fd, River's display cannot be found by path, so nothing can be matched.
    if started_with_wayland_socket || candidates.is_empty() {
        return None;
    }
    let display_server = display_server_pid(&wayland_display_path(display, runtime_dir)?)?;
    Some(Plan {
        display_server,
        candidates,
    })
}

/// What to ask for this process, if anything. Blocking (a local connect): off the UI thread.
pub(crate) fn plan() -> Option<Plan> {
    let candidates = [
        crate::hyprland::socket().map(Compositor::Hyprland),
        crate::sway::socket().map(Compositor::Sway),
    ]
    .into_iter()
    .flatten()
    .collect();
    plan_with(
        STARTED_WITH_WAYLAND_SOCKET.get().copied().unwrap_or(false)
            || std::env::var_os("WAYLAND_SOCKET").is_some_and(|s| !s.is_empty()),
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
        candidates,
        display_server_pid,
    )
}

/// Ask each candidate in turn until one served by River's display server answers: its name and
/// what it said, or None when none is (the generic fallback then runs).
pub(crate) fn focus_first(
    plan: &Plan,
    mut focus: impl FnMut(&Compositor, i32) -> Outcome,
) -> Option<(&'static str, Outcome)> {
    plan.candidates
        .iter()
        .find_map(|c| match focus(c, plan.display_server) {
            Outcome::NotOurs => None,
            outcome => Some((c.name(), outcome)),
        })
}

/// A window's outer rectangle, in the compositor's own coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) x: i64,
    pub(crate) y: i64,
    pub(crate) w: i64,
    pub(crate) h: i64,
}

/// River's mapped window, as its compositor describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    /// The compositor's name for this mapping of the window. A later one may get the same.
    pub(crate) id: String,
    pub(crate) floating: bool,
    /// Full screen or maximized.
    pub(crate) fills_screen: bool,
    pub(crate) frame: Frame,
    /// The monitor it is on, with its place, size and scale (and in sway whether the window's
    /// workspace is the one showing there), only to be compared.
    pub(crate) screen: String,
}

/// What to give a window that is floated again. The compositor chooses what is None.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Geometry {
    pub(crate) size: Option<(i64, i64)>,
    pub(crate) position: Option<(i64, i64)>,
}

impl Compositor {
    /// This process's mapped window, if it has one. Blocking: call it off the UI thread.
    pub(crate) fn own_window(&self, display_server: i32) -> Result<Option<Seen>, SendError> {
        match self {
            Compositor::Hyprland(socket) => crate::hyprland::own_window(socket, display_server),
            Compositor::Sway(socket) => crate::sway::window(
                socket,
                Some(display_server),
                crate::sway::Who::Pid(std::process::id()),
            ),
        }
    }

    /// Float this process's window. Blocking: call it off the UI thread.
    pub(crate) fn float_own_window(&self, display_server: i32, geometry: Geometry) -> Outcome {
        match self {
            Compositor::Hyprland(socket) => {
                crate::hyprland::float_own_window(socket, display_server, geometry)
            }
            Compositor::Sway(socket) => crate::sway::float_window(
                socket,
                Some(display_server),
                crate::sway::Who::Pid(std::process::id()),
                geometry,
            ),
        }
    }

    /// Ask it to focus this process's window, over a connection served by `display_server`.
    /// Blocking: call it off the UI thread.
    pub(crate) fn focus_own_window(&self, display_server: i32) -> Outcome {
        match self {
            Compositor::Hyprland(socket) => {
                crate::hyprland::focus_own_window(socket, display_server)
            }
            Compositor::Sway(socket) => crate::sway::focus_own_window(socket, display_server),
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
        assert_eq!(wayland_display_path(Some(""), Some("/run/user/1000")), None);
        assert_eq!(
            wayland_display_path(Some("/tmp/w"), None),
            Some(PathBuf::from("/tmp/w"))
        );
        assert_eq!(wayland_display_path(Some("wayland-1"), None), None);
    }

    #[test]
    fn the_plan_needs_candidates_and_a_display_server_and_no_handed_fd() {
        let hypr = || Compositor::Hyprland(PathBuf::from("/h"));
        let sway = || Compositor::Sway(PathBuf::from("/s"));
        let server = |p: &Path| (p == Path::new("/run/user/1/wayland-1")).then_some(42);
        assert_eq!(
            plan_with(
                false,
                Some("wayland-1"),
                Some("/run/user/1"),
                vec![hypr(), sway()],
                server
            ),
            Some(Plan {
                display_server: 42,
                candidates: vec![hypr(), sway()]
            })
        );
        // No candidates: the display is not even connected to.
        let never = |_: &Path| -> Option<i32> { panic!("connected with no candidates") };
        assert_eq!(
            plan_with(false, Some("wayland-1"), Some("/run/user/1"), vec![], never),
            None
        );
        // Handed an fd at start, or no display server to compare with.
        assert_eq!(
            plan_with(
                true,
                Some("wayland-1"),
                Some("/run/user/1"),
                vec![hypr()],
                server
            ),
            None
        );
        assert_eq!(
            plan_with(
                false,
                Some("wayland-9"),
                Some("/run/user/1"),
                vec![hypr()],
                server
            ),
            None
        );
        assert_eq!(
            plan_with(false, Some(""), Some("/run/user/1"), vec![hypr()], server),
            None
        );
    }

    #[test]
    fn a_compositor_served_by_another_process_is_passed_over() {
        let plan = Plan {
            display_server: 200,
            candidates: vec![
                Compositor::Hyprland(PathBuf::from("/h")),
                Compositor::Sway(PathBuf::from("/s")),
            ],
        };
        // sway nested in Hyprland: River is on sway, Hyprland's signature was inherited.
        let mut asked = Vec::new();
        let r = focus_first(&plan, |c, server| {
            asked.push(c.name());
            assert_eq!(server, 200);
            match c {
                Compositor::Hyprland(_) => Outcome::NotOurs,
                Compositor::Sway(_) => Outcome::Focused,
            }
        });
        assert_eq!(r, Some(("sway", Outcome::Focused)));
        assert_eq!(asked, ["Hyprland", "sway"]);
        // A refusal from ours stops there: it is the compositor River is on.
        let r = focus_first(&plan, |_, _| Outcome::Refused("no".into()));
        assert_eq!(r, Some(("Hyprland", Outcome::Refused("no".into()))));
        // A Hyprland socket that cannot be reached (gone, or left by an earlier session with
        // nobody listening): sway is still asked.
        let r = focus_first(&plan, |c, _| match c {
            Compositor::Hyprland(p) => crate::hyprland::focus_own_window(p, 200),
            Compositor::Sway(_) => Outcome::Focused,
        });
        assert_eq!(r, Some(("sway", Outcome::Focused)));

        // None of them ours: the generic fallback runs.
        assert_eq!(focus_first(&plan, |_, _| Outcome::NotOurs), None);
    }

    /// Set in the child [`another_process_serves_the_socket`] starts: the socket to serve.
    #[cfg(target_os = "linux")]
    const CHILD_SOCKET: &str = "RIVER_TEST_PEER_CHILD_SOCKET";

    /// Not a test of its own: the server half of [`another_process_serves_the_socket`], run in
    /// a child process. Accepts five connections and writes how many bytes they carried.
    #[cfg(target_os = "linux")]
    #[test]
    fn peer_child_server() {
        let Some(path) = std::env::var_os(CHILD_SOCKET) else {
            return;
        };
        let path = PathBuf::from(path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        // Never outlive a parent that failed before connecting five times.
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut total = 0usize;
        for _ in 0..5 {
            let mut conn = loop {
                match listener.accept() {
                    Ok((conn, _)) => break conn,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(std::time::Instant::now() < deadline, "parent never came");
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            conn.set_nonblocking(false).unwrap();
            conn.set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut buf = Vec::new();
            use std::io::Read;
            conn.read_to_end(&mut buf).unwrap();
            total += buf.len();
        }
        std::fs::write(path.with_extension("bytes"), total.to_string()).unwrap();
    }

    /// The pid check reads the peer's pid, not this process's: a socket another process serves
    /// is that process's, ours gets `WrongServer`, and nothing is written to it.
    #[cfg(target_os = "linux")]
    #[test]
    fn another_process_serves_the_socket() {
        let dir = std::env::temp_dir().join(format!("river-peer-child-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        /// Kills the child if the test fails before it is waited for.
        struct Reap(std::process::Child);
        impl Drop for Reap {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = Reap(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "compositor::tests::peer_child_server",
                    "--test-threads=1",
                ])
                .env(CHILD_SOCKET, &path)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while UnixStream::connect(&path).is_err() {
            if let Ok(Some(status)) = child.0.try_wait() {
                panic!("the child server exited before listening: {status}");
            }
            assert!(std::time::Instant::now() < deadline, "child never listened");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // That probe was the child's first connection (0 bytes).
        let me = std::process::id() as i32;
        let them = child.0.id() as i32;
        assert_eq!(display_server_pid(&path), Some(them));
        assert!(matches!(
            connect_checked(&path, Some(me)),
            Err(SendError::WrongServer)
        ));
        // And the callers that write: neither sends anything to it.
        assert_eq!(
            crate::hyprland::focus_own_window(&path, me),
            Outcome::NotOurs
        );
        assert_eq!(crate::sway::focus_own_window(&path, me), Outcome::NotOurs);
        assert!(child.0.wait().unwrap().success(), "the child server failed");
        let bytes = std::fs::read_to_string(path.with_extension("bytes")).unwrap();
        assert_eq!(
            bytes, "0",
            "nothing may be written to another process's socket"
        );
        assert_ne!(me, them);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_connection_is_checked_against_its_server() {
        let dir = std::env::temp_dir().join(format!("river-peer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let me = std::process::id() as i32;
        assert_eq!(display_server_pid(&path), Some(me));
        assert!(connect_checked(&path, Some(me)).is_ok());
        assert!(matches!(
            connect_checked(&path, Some(me + 1)),
            Err(SendError::WrongServer)
        ));
        drop(listener);
        // A stale socket file nobody listens on (a compositor that crashed). Not made by dropping
        // the listener above: a child another test forks at that moment holds a copy of the
        // listening fd until it execs, so a connect could still succeed and read our pid. A
        // datagram socket never listens, whoever holds it.
        std::fs::remove_file(&path).unwrap();
        drop(std::os::unix::net::UnixDatagram::bind(&path).unwrap());
        assert!(path.exists());
        assert_eq!(display_server_pid(&path), None);
        assert!(matches!(
            connect_checked(&path, Some(me)),
            Err(SendError::WrongServer)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
