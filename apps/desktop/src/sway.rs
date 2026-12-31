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
//! `GET_TREE` (4) answers the tree of outputs, workspaces and windows. i3 itself is asked the same
//! way (`$I3SOCK`), but knows a window by its X11 id, not its pid.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::compositor::{Frame, Geometry, Outcome, Seen, SendError, connect_checked, loggable};

const MAGIC: &[u8; 6] = b"i3-ipc";
const RUN_COMMAND: u32 = 0;
const GET_TREE: u32 = 4;
/// A command's answer is a short JSON array.
const MAX_REPLY: u32 = 64 * 1024;
/// The tree is about 1 KiB a window.
const MAX_TREE: u32 = 4 * 1024 * 1024;

/// Which window is River's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Who {
    /// sway: the window of this process.
    Pid(u32),
    /// i3: the X11 window with this id.
    X11(u32),
}

impl Who {
    fn criteria(self) -> String {
        match self {
            Who::Pid(pid) => format!("[pid={pid}]"),
            Who::X11(id) => format!("[id={id}]"),
        }
    }

    fn is(self, node: &Value) -> bool {
        match self {
            Who::Pid(pid) => node["pid"].as_u64() == Some(pid.into()),
            // Ids repeat between X servers, and `$I3SOCK` may name another session's i3.
            Who::X11(id) => {
                node["window"].as_u64() == Some(id.into())
                    && node["window_properties"]["class"] == "org.freenet.River"
            }
        }
    }
}

/// The command that focuses the window of process `pid`.
pub(crate) fn focus_command(pid: u32) -> String {
    format!("{} focus", Who::Pid(pid).criteria())
}

/// The command that floats a window and gives it `geometry`.
pub(crate) fn float_command(who: Who, geometry: Geometry) -> String {
    let mut command = format!("{} floating enable", who.criteria());
    if let Some((w, h)) = geometry.size {
        command.push_str(&format!(", resize set width {w} px height {h} px"));
    }
    if let Some((x, y)) = geometry.position {
        command.push_str(&format!(", move absolute position {x} px {y} px"));
    }
    command
}

fn frame_of(rect: &Value) -> Option<Frame> {
    Some(Frame {
        x: rect["x"].as_i64()?,
        y: rect["y"].as_i64()?,
        w: rect["width"].as_i64()?,
        h: rect["height"].as_i64()?,
    })
}

/// `who`'s window at or under `node`, which is on `screen` and, in i3, may be in a floating
/// container with the outer rectangle `floating`.
fn find_window(node: &Value, who: Who, screen: &str, floating: Option<Frame>) -> Option<Seen> {
    let here;
    let screen = if node["type"] == "output" {
        here = format!("{} {}", node["name"], node["rect"]);
        &here
    } else {
        screen
    };
    let ours = who.is(node);
    // i3 wraps a floating window in a `floating_con`. In sway the window is one itself, and its
    // `rect` leaves out the title bar, which the resize and move commands count in.
    let floating = if node["type"] == "floating_con" {
        let mut frame = frame_of(&node["rect"])?;
        if ours {
            let title_bar = node["deco_rect"]["height"].as_i64().unwrap_or(0);
            frame.y -= title_bar;
            frame.h += title_bar;
        }
        Some(frame)
    } else {
        floating
    };
    if ours {
        return Some(Seen {
            id: node["id"].to_string(),
            floating: floating.is_some(),
            fills_screen: node["fullscreen_mode"].as_i64().unwrap_or(0) != 0,
            frame: floating.or_else(|| frame_of(&node["rect"]))?,
            // sway moves a window that is given a position to the workspace showing there, so one
            // that an `assign` rule put on another must not look to be where it was.
            screen: if node["visible"] == false {
                format!("{screen} out of sight")
            } else {
                screen.to_string()
            },
        });
    }
    ["nodes", "floating_nodes"]
        .iter()
        .filter_map(|children| node[children].as_array())
        .flatten()
        .find_map(|child| find_window(child, who, screen, floating))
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

/// i3's socket, which it names to the programs it starts. sway sets the variable too, so this is
/// only for a River on X11.
pub(crate) fn i3_socket() -> Option<PathBuf> {
    socket_from(std::env::var("I3SOCK").ok().as_deref())
}

fn socket_from(swaysock: Option<&str>) -> Option<PathBuf> {
    swaysock
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.exists())
}

/// One message and its answer's payload.
fn request(
    socket: &Path,
    expected_server: Option<i32>,
    kind: u32,
    payload: &str,
    max_reply: u32,
) -> Result<Vec<u8>, SendError> {
    let mut stream = connect_checked(socket, expected_server)?;
    stream
        .write_all(&frame(kind, payload))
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
    if len > max_reply {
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
    run(
        socket,
        Some(display_server),
        &focus_command(std::process::id()),
    )
}

/// `who`'s mapped window, if it has one. Blocking: call it off the UI thread.
pub(crate) fn window(
    socket: &Path,
    expected_server: Option<i32>,
    who: Who,
) -> Result<Option<Seen>, SendError> {
    let tree = request(socket, expected_server, GET_TREE, "", MAX_TREE)?;
    let tree = serde_json::from_slice(&tree).map_err(|e| SendError::NoAnswer(e.into()))?;
    Ok(find_window(&tree, who, "", None))
}

/// Float `who`'s window and give it `geometry`. Blocking: call it off the UI thread.
pub(crate) fn float_window(
    socket: &Path,
    expected_server: Option<i32>,
    who: Who,
    geometry: Geometry,
) -> Outcome {
    run(socket, expected_server, &float_command(who, geometry))
}

fn run(socket: &Path, expected_server: Option<i32>, command: &str) -> Outcome {
    match request(socket, expected_server, RUN_COMMAND, command, MAX_REPLY) {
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
    fn floating_names_the_window_its_size_and_its_place() {
        let geometry = Geometry {
            size: Some((700, 600)),
            position: Some((-100, 90)),
        };
        assert_eq!(
            float_command(Who::Pid(7), geometry),
            "[pid=7] floating enable, resize set width 700 px height 600 px, \
                 move absolute position -100 px 90 px"
        );
        assert_eq!(
            float_command(Who::X11(6291458), Geometry::default()),
            "[id=6291458] floating enable"
        );
    }

    const OUTER: Frame = Frame {
        x: 100,
        y: 90,
        w: 700,
        h: 600,
    };

    #[test]
    fn a_sway_window_is_found_with_its_title_bar() {
        // Trimmed from sway 1.12, after "resize set width 700 px height 600 px, move absolute
        // position 100 px 90 px".
        let tree = |list: &str, kind: &str| {
            serde_json::from_str::<Value>(&format!(
                r#"{{"type":"root","nodes":[
                {{"type":"output","name":"DP-1","rect":{{"x":0}},"nodes":[
                  {{"type":"workspace","{list}":[
                    {{"id":5,"type":"{kind}","pid":7,"fullscreen_mode":0,
                      "rect":{{"x":100,"y":115,"width":700,"height":575}},
                      "deco_rect":{{"x":100,"y":60,"width":700,"height":25}}}}]}}]}}]}}"#
            ))
            .unwrap()
        };
        let floating = tree("floating_nodes", "floating_con");
        let window = find_window(&floating, Who::Pid(7), "", None).unwrap();
        assert_eq!((window.floating, window.frame), (true, OUTER));
        assert_eq!(window.screen, r#""DP-1" {"x":0}"#);
        assert!(!window.fills_screen);
        assert_eq!(find_window(&floating, Who::Pid(8), "", None), None);
        let tiled = find_window(&tree("nodes", "con"), Who::Pid(7), "", None).unwrap();
        assert!(!tiled.floating);

        // The same window on a workspace that is not showing, and full screen.
        let mut node = floating["nodes"][0]["nodes"][0]["floating_nodes"][0].clone();
        node["visible"] = false.into();
        node["fullscreen_mode"] = 1.into();
        let unseen = find_window(&node, Who::Pid(7), &window.screen, None).unwrap();
        assert_ne!(unseen.screen, window.screen);
        assert!(unseen.fills_screen);
        // River on XWayland, known by its X11 id, has its title bar left out as well.
        node["window"] = 9.into();
        node["window_properties"] = serde_json::json!({ "class": "org.freenet.River" });
        let x11 = find_window(&node, Who::X11(9), "", None).unwrap();
        assert_eq!(x11.frame, OUTER);
    }

    #[test]
    fn an_i3_window_is_found_by_its_id_and_class_in_its_floating_container() {
        // Trimmed from i3 4.25.
        let tree = |class: &str| {
            serde_json::from_str::<Value>(&format!(
                r#"{{"type":"root","nodes":[{{"type":"output","name":"screen","nodes":[
                {{"type":"workspace","nodes":[],"floating_nodes":[
                  {{"id":1,"type":"floating_con","window":null,
                    "rect":{{"x":100,"y":90,"width":700,"height":600}},
                    "deco_rect":{{"height":0}},"nodes":[
                    {{"id":94213221538320,"type":"con","window":6291458,"fullscreen_mode":0,
                      "window_properties":{{"class":"{class}"}},
                      "rect":{{"x":102,"y":108,"width":696,"height":580}},
                      "deco_rect":{{"height":18}}}}]}}]}}]}}]}}"#
            ))
            .unwrap()
        };
        let who = Who::X11(6291458);
        let window = find_window(&tree("org.freenet.River"), who, "", None).unwrap();
        assert_eq!((window.floating, window.frame), (true, OUTER));
        assert_eq!(window.id, "94213221538320");
        // Another session's i3 has some other program's window under the same id.
        assert_eq!(find_window(&tree("XTerm"), who, "", None), None);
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
