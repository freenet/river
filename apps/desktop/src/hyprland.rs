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

use crate::compositor::{Frame, Geometry, Outcome, Seen, SendError, connect_checked, loggable};

/// Hyprland's answer to a dispatch is a word or a line of error text.
const MAX_REPLY: u64 = 4 * 1024;
/// Its window list is about 1 KiB a window.
const MAX_LIST: u64 = 4 * 1024 * 1024;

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

/// The requests that float the window of process `pid` and give it `geometry`, in the order to
/// try them: Lua, then hyprlang. Each is one batch, which Hyprland runs without drawing a frame
/// in between. The size goes first: resizing keeps the centre, so it would undo the position.
pub(crate) fn float_requests(pid: u32, geometry: Geometry) -> [String; 2] {
    let mut lua = vec![format!(
        "dispatch hl.dsp.window.float({{ action = 'enable', window = 'pid:{pid}' }})"
    )];
    let mut hyprlang = vec![format!("dispatch setfloating pid:{pid}")];
    if let Some((w, h)) = geometry.size {
        lua.push(format!(
            "dispatch hl.dsp.window.resize({{ x = {w}, y = {h}, window = 'pid:{pid}' }})"
        ));
        hyprlang.push(format!(
            "dispatch resizewindowpixel exact {w} {h},pid:{pid}"
        ));
    }
    if let Some((x, y)) = geometry.position {
        lua.push(format!(
            "dispatch hl.dsp.window.move({{ x = {x}, y = {y}, window = 'pid:{pid}' }})"
        ));
        hyprlang.push(format!("dispatch movewindowpixel exact {x} {y},pid:{pid}"));
    }
    [lua, hyprlang].map(|requests| format!("[[BATCH]]{}", requests.join(";")))
}

/// Whether every dispatch of a request answered `ok` (a batch's answers come blank lines apart).
fn all_ok(reply: &str) -> bool {
    let mut words = reply.split_whitespace().peekable();
    words.peek().is_some() && words.all(|w| w == "ok")
}

/// Send each request through `send` until one answers `ok`.
/// Stops at the first transport error: the other form goes to the same socket.
fn first_ok(
    requests: [String; 2],
    mut send: impl FnMut(&str) -> Result<String, SendError>,
) -> Outcome {
    let mut replies = Vec::new();
    for request in requests {
        match send(&request) {
            Ok(reply) if all_ok(&reply) => return Outcome::Focused,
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

/// Focus the window of `pid`, through `send`.
pub(crate) fn focus_with(pid: u32, send: impl FnMut(&str) -> Result<String, SendError>) -> Outcome {
    first_ok(focus_requests(pid), send)
}

/// The mapped window of `pid` in Hyprland's `j/clients` and `j/monitors` answers. None when it
/// has none, or when the first answer is not what is expected. A window on no known monitor (0.53
/// lists none, in broken JSON, while no real one is connected) has an empty `screen`.
fn find_window(clients: &str, monitors: &str, pid: u32) -> Option<Seen> {
    let clients: Vec<serde_json::Value> = serde_json::from_str(clients).ok()?;
    let monitors: Vec<serde_json::Value> = serde_json::from_str(monitors).unwrap_or_default();
    let window = clients
        .iter()
        .find(|c| c["pid"].as_u64() == Some(pid.into()) && c["mapped"].as_bool() == Some(true))?;
    let pair = |key: &str| Some((window[key][0].as_i64()?, window[key][1].as_i64()?));
    let ((x, y), (w, h)) = (pair("at")?, pair("size")?);
    let screen = monitors
        .iter()
        .find(|m| m["id"] == window["monitor"])
        .map(|m| {
            ["name", "x", "y", "width", "height", "scale", "transform"]
                .map(|key| m[key].to_string())
                .join(" ")
        })
        .unwrap_or_default();
    Some(Seen {
        // `stableId` is never used again, but older releases have only the address.
        id: window
            .get("stableId")
            .unwrap_or(&window["address"])
            .to_string(),
        floating: window["floating"].as_bool()?,
        // A number since 0.42, a boolean before.
        fills_screen: !matches!(
            window["fullscreen"],
            serde_json::Value::Null | serde_json::Value::Bool(false)
        ) && window["fullscreen"].as_i64() != Some(0),
        frame: Frame { x, y, w, h },
        screen,
    })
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
fn request(
    socket: &Path,
    expected_server: i32,
    body: &str,
    max_reply: u64,
) -> Result<String, SendError> {
    let mut stream = connect_checked(socket, Some(expected_server))?;
    stream
        .write_all(body.as_bytes())
        .map_err(SendError::NotSent)?;
    let mut reply = Vec::new();
    stream
        .take(max_reply)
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
        request(socket, display_server, body, MAX_REPLY)
    })
}

/// This process's mapped window, if it has one. Blocking, as [`focus_own_window`] is.
pub(crate) fn own_window(socket: &Path, display_server: i32) -> Result<Option<Seen>, SendError> {
    let ask = |body| request(socket, display_server, body, MAX_LIST);
    Ok(find_window(
        &ask("j/clients")?,
        &ask("j/monitors")?,
        std::process::id(),
    ))
}

/// Float this process's window and give it `geometry`. Blocking, as [`focus_own_window`] is.
pub(crate) fn float_own_window(socket: &Path, display_server: i32, geometry: Geometry) -> Outcome {
    first_ok(float_requests(std::process::id(), geometry), |body| {
        request(socket, display_server, body, MAX_REPLY)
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

    #[test]
    fn floating_sets_the_size_before_the_position_in_one_batch() {
        let geometry = Geometry {
            size: Some((700, 500)),
            position: Some((-50, 77)),
        };
        assert_eq!(
            float_requests(7, geometry),
            [
                "[[BATCH]]dispatch hl.dsp.window.float({ action = 'enable', window = 'pid:7' });\
                 dispatch hl.dsp.window.resize({ x = 700, y = 500, window = 'pid:7' });\
                 dispatch hl.dsp.window.move({ x = -50, y = 77, window = 'pid:7' })",
                "[[BATCH]]dispatch setfloating pid:7;\
                 dispatch resizewindowpixel exact 700 500,pid:7;\
                 dispatch movewindowpixel exact -50 77,pid:7",
            ]
        );
        assert_eq!(
            float_requests(7, Geometry::default())[1],
            "[[BATCH]]dispatch setfloating pid:7"
        );
    }

    #[test]
    fn a_batch_succeeds_only_when_every_dispatch_does() {
        assert!(all_ok("ok"));
        assert!(all_ok("ok\n\n\nok\n\n\nok"));
        assert!(!all_ok("ok\n\n\nInvalid dispatcher"));
        assert!(!all_ok(""));
    }

    #[test]
    fn our_window_is_read_from_the_client_list() {
        // Trimmed from Hyprland 0.57.2.
        let clients = r#"[
            {"address":"0x1","mapped":true,"at":[0,0],"size":[9,9],"floating":false,"monitor":0,
             "pid":5,"fullscreen":0,"stableId":"18000001"},
            {"address":"0x2","mapped":false,"at":[0,0],"size":[9,9],"floating":false,"monitor":0,
             "pid":187,"fullscreen":0,"stableId":"18000002"},
            {"address":"0x3","mapped":true,"at":[123,77],"size":[700,500],"floating":true,
             "monitor":1,"pid":187,"fullscreen":0,"stableId":"18000003"}]"#;
        let monitors = r#"[
            {"id":0,"name":"DP-1","x":0,"y":0,"width":1400,"height":900,"scale":1,"transform":0},
            {"id":1,"name":"DP-2","x":1400,"y":0,"width":1280,"height":800,"scale":1.5,
             "transform":0}]"#;
        let window = find_window(clients, monitors, 187).unwrap();
        assert_eq!(
            window,
            Seen {
                id: "\"18000003\"".into(),
                floating: true,
                fills_screen: false,
                frame: Frame {
                    x: 123,
                    y: 77,
                    w: 700,
                    h: 500
                },
                screen: "\"DP-2\" 1400 0 1280 800 1.5 0".into(),
            }
        );
        assert_eq!(find_window(clients, monitors, 6), None);
        assert_eq!(find_window("unknown request", monitors, 187), None);
        for full in ["1", "2", "true"] {
            let clients = clients.replace("\"fullscreen\":0", &format!("\"fullscreen\":{full}"));
            assert!(find_window(&clients, monitors, 187).unwrap().fills_screen);
        }
    }

    #[test]
    fn an_older_hyprland_without_monitors_or_stable_ids_is_read_too() {
        let clients = r#"[{"address":"0x64f1a255bd60","mapped":true,"at":[123,77],
            "size":[700,500],"floating":true,"monitor":-1,"pid":71,"fullscreen":false}]"#;
        let window = find_window(clients, "]", 71).unwrap();
        assert_eq!(window.id, "\"0x64f1a255bd60\"");
        assert!(window.floating && !window.fills_screen);
        assert_eq!(window.screen, "");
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
                "dispatch focuswindow pid:1",
                MAX_REPLY,
            )
            .ok()
            .as_deref(),
            Some("ok")
        );
        assert_eq!(server.join().unwrap(), "dispatch focuswindow pid:1");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
