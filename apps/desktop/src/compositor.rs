//! Focusing River's window through the compositor's own IPC, for the tray's Wayland fallback.
//!
//! A tray click on Wayland asks the compositor to activate River's window
//! (`xdg_activation_v1`). Tiling compositors that refuse it (Hyprland without an input serial
//! in the token, sway's default `focus_on_window_activation urgent`) leave the window where it
//! was, and the generic fallback then unmaps and re-maps it. A re-mapped toplevel is laid out
//! as a new window, so a floating River came back tiled (freenet/river#1202). Where the
//! compositor has a focus command over IPC, the tray uses it first: it switches to the
//! window's workspace if no monitor shows it (#1189) and leaves floating or tiling as it was.

use std::path::PathBuf;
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

impl Compositor {
    /// The compositor this process runs under, if it is one with a focus command and its
    /// socket exists.
    pub(crate) fn detect() -> Option<Compositor> {
        crate::hyprland::socket()
            .map(Compositor::Hyprland)
            .or_else(|| crate::sway::socket().map(Compositor::Sway))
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
}
