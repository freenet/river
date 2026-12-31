//! Keeping a floating River window floating when it is hidden and shown again.
//!
//! Hiding the window (a tray click, or closing it to the tray) unmaps it: Wayland has no hidden
//! toplevel, and i3 lets go of an unmapped X11 window. Showing it maps a new one, which a tiling
//! window manager lays out as any new window: tiled. A program cannot ask to float, nor see that
//! it does, so River asks the window manager over its IPC (Hyprland, sway, i3): how the window is
//! placed just before it is hidden, and to float it there again once it is back.
//!
//! A tiled window is left to the window manager, and so is everything under another one: KDE,
//! GNOME and other X11 window managers have no tiling to lose, and Rune itself brings back the
//! size, maximized and full screen. On Wayland they choose the position of a new window, and give a
//! program no say in it.

use std::path::PathBuf;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::compositor::{self, Geometry, Outcome, Plan, Seen, SendError};
use crate::sway::{self, Who};

/// How long hiding the window waits to hear how it is placed. The answer takes a millisecond or
/// two; a compositor that does not give it in this time is not drawing either.
const HIDE_WAIT: Duration = Duration::from_millis(200);
/// How often to look for the window after showing it: often, since it is seen tiled until found.
const LOOK_EVERY: Duration = Duration::from_millis(8);
/// How long a window that looks just like the hidden one is taken to be that one, not gone yet.
const SETTLE: Duration = Duration::from_secs(1);
/// How often, and how many times at most, to check that the window took its geometry. sway floats
/// a window that is still drawing its first, tiled frames, and then takes over their size.
const CHECK_EVERY: Duration = Duration::from_millis(50);
const CHECKS: u32 = 10;
/// How long to look for the window before giving up (a slow start of the graphics).
const GIVE_UP: Duration = Duration::from_secs(10);

/// A window that was floating when it was hidden.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Floating {
    /// How it was placed when it last floated.
    placed: Seen,
    /// The window that was hidden: `placed`, unless it was hidden again before it was floated.
    hidden: Option<Seen>,
}

#[derive(Debug, Default)]
struct State {
    saved: Option<Floating>,
    /// The window was shown and is about to be floated.
    restoring: bool,
    /// Counts hides, so the thread restoring an earlier one stops.
    hides: u64,
}

impl State {
    /// The window is about to be hidden, placed as `seen` (None when nobody could say).
    fn hide(&mut self, seen: Option<Seen>) {
        self.hides += 1;
        // Hidden again before it was floated: what is on screen is not the person's choice.
        if std::mem::take(&mut self.restoring)
            && let Some(saved) = &mut self.saved
        {
            saved.hidden = seen;
            return;
        }
        self.saved = seen.filter(|s| s.floating).map(|s| Floating {
            placed: s.clone(),
            hidden: Some(s),
        });
    }

    /// The window was asked to show: what to restore, once.
    fn show(&mut self) -> Option<(u64, Floating)> {
        if self.restoring {
            return None;
        }
        let saved = self.saved.clone()?;
        self.restoring = true;
        Some((self.hides, saved))
    }

    /// Whether the window is still to be floated for the hide `hide`.
    fn wants(&self, hide: u64) -> bool {
        self.restoring && self.hides == hide
    }

    fn done(&mut self, hide: u64) {
        if self.wants(hide) {
            self.saved = None;
            self.restoring = false;
        }
    }
}

/// What to give the window now on screen, or None to look again: it is not there yet, or it may
/// still be the hidden one.
fn geometry_for(saved: &Floating, now: Option<&Seen>, waited: Duration) -> Option<Geometry> {
    let now = now?;
    if waited < SETTLE
        && saved
            .hidden
            .as_ref()
            .is_some_and(|h| h.id == now.id && h.floating == now.floating)
    {
        return None;
    }
    // Rune brings a full-screen window back full screen: float it under that, and leave its size.
    if now.fills_screen {
        return Some(Geometry::default());
    }
    let frame = saved.placed.frame;
    Some(Geometry {
        size: Some((frame.w, frame.h)),
        // On another monitor, or one that changed, the old position could be out of sight.
        position: (saved.placed.screen == now.screen).then_some((frame.x, frame.y)),
    })
}

/// Whether the window has what it was given.
fn has_geometry(now: &Seen, given: Geometry) -> bool {
    let frame = now.frame;
    now.floating
        && given.size.is_none_or(|size| size == (frame.w, frame.h))
        && given
            .position
            .is_none_or(|position| position == (frame.x, frame.y))
}

/// The window manager to ask.
enum Asked {
    Wayland(Plan),
    I3 { socket: PathBuf, window: u32 },
}

/// Where to look for it, found on the UI thread without blocking.
#[derive(Clone)]
enum Session {
    Wayland,
    I3 { socket: PathBuf, window: u32 },
}

impl Session {
    /// None under a window manager River cannot ask.
    fn current() -> Option<Session> {
        if crate::tray::is_wayland() {
            return (crate::hyprland::socket().is_some() || sway::socket().is_some())
                .then_some(Session::Wayland);
        }
        Some(Session::I3 {
            socket: sway::i3_socket()?,
            window: crate::window_place::x11_window()?,
        })
    }

    /// Blocking (a local connect).
    fn asked(self) -> Option<Asked> {
        Some(match self {
            Session::Wayland => Asked::Wayland(compositor::plan()?),
            Session::I3 { socket, window } => Asked::I3 { socket, window },
        })
    }
}

impl Asked {
    fn window(&self) -> Option<Seen> {
        match self {
            Asked::Wayland(plan) => plan
                .candidates
                .iter()
                .map(|c| c.own_window(plan.display_server))
                .find(|answer| !matches!(answer, Err(SendError::WrongServer)))?
                .ok()?,
            Asked::I3 { socket, window } => sway::window(socket, None, Who::X11(*window)).ok()?,
        }
    }

    fn float(&self, geometry: Geometry) -> Outcome {
        match self {
            Asked::Wayland(plan) => {
                compositor::focus_first(plan, |c, server| c.float_own_window(server, geometry))
                    .map_or(Outcome::NotOurs, |(_, outcome)| outcome)
            }
            Asked::I3 { socket, window } => {
                sway::float_window(socket, None, Who::X11(*window), geometry)
            }
        }
    }
}

static STATE: Mutex<State> = Mutex::new(State {
    saved: None,
    restoring: false,
    hides: 0,
});
/// The session as the last hide found it: a hidden Wayland window has nothing left to ask.
static SESSION: Mutex<Option<Session>> = Mutex::new(None);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The answer `ask` gives on a thread of its own, if it comes within `wait`.
fn answer_within<T: Send + 'static>(
    wait: Duration,
    ask: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("river-placement".into())
        .spawn(move || {
            let _ = tx.send(ask());
        })
        .ok()?;
    rx.recv_timeout(wait).ok().flatten()
}

/// Note how the window is placed. Call on the UI thread, just before hiding it: once the hide
/// goes out there is nothing to ask about, so this waits for the answer, but never longer than
/// [`HIDE_WAIT`]. Without one the window is hidden all the same, and comes back as a new window.
pub(crate) fn before_hide() {
    let session = Session::current();
    let seen = session
        .clone()
        .and_then(|s| answer_within(HIDE_WAIT, move || s.asked()?.window()));
    *lock(&SESSION) = session;
    lock(&STATE).hide(seen);
}

/// Float the window again if it was floating when it was hidden. Call after every request to show
/// it; does nothing for a window that was not hidden.
pub(crate) fn after_show() {
    let Some((hide, saved)) = lock(&STATE).show() else {
        return;
    };
    let session = lock(&SESSION).clone();
    let restore = move || {
        if let Some(asked) = session.and_then(Session::asked) {
            restore(&STATE, hide, &saved, || asked.window(), |g| asked.float(g));
        }
        lock(&STATE).done(hide);
    };
    if let Err(e) = std::thread::Builder::new()
        .name("river-placement".into())
        .spawn(restore)
    {
        river_app::diag!("river: couldn't float the window again: {e}");
        lock(&STATE).done(hide);
    }
}

/// Wait for the shown window and float it, unless it is hidden again first.
fn restore(
    state: &Mutex<State>,
    hide: u64,
    saved: &Floating,
    mut window: impl FnMut() -> Option<Seen>,
    mut float: impl FnMut(Geometry) -> Outcome,
) {
    let start = Instant::now();
    while start.elapsed() < GIVE_UP {
        let now = window();
        if !lock(state).wants(hide) {
            return;
        }
        if let Some(geometry) = geometry_for(saved, now.as_ref(), start.elapsed()) {
            let outcome = float(geometry);
            if outcome != Outcome::Focused {
                river_app::diag!("river: couldn't float the window again: {outcome:?}");
                return;
            }
            // Right twice running, since the first look can come before the window's own frame.
            let mut right = 0;
            for _ in 0..CHECKS {
                std::thread::sleep(CHECK_EVERY);
                let now = window();
                if !lock(state).wants(hide) {
                    return;
                }
                match now {
                    Some(now) if has_geometry(&now, geometry) => {
                        right += 1;
                        if right == 2 {
                            return;
                        }
                    }
                    Some(_) => {
                        right = 0;
                        float(geometry);
                    }
                    None => return,
                }
            }
            return;
        }
        std::thread::sleep(LOOK_EVERY);
    }
    river_app::diag!("river: the window did not come back in time to float it again");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compositor::Frame;

    fn seen(id: &str, floating: bool) -> Seen {
        let (x, y, w, h) = if floating {
            (123, 77, 700, 500)
        } else {
            (21, 51, 1358, 828)
        };
        Seen {
            id: id.into(),
            floating,
            fills_screen: false,
            frame: Frame { x, y, w, h },
            screen: "A".into(),
        }
    }

    const PLACED: Geometry = Geometry {
        size: Some((700, 500)),
        position: Some((123, 77)),
    };
    const NOW: Duration = Duration::ZERO;

    fn hidden(seen: Seen) -> Floating {
        let mut state = State::default();
        state.hide(Some(seen));
        state.show().expect("a floating window is restored").1
    }

    #[test]
    fn only_a_window_that_floated_is_restored_and_only_once() {
        let mut state = State::default();
        assert_eq!(state.show(), None, "never hidden");
        state.hide(Some(seen("1", false)));
        assert_eq!(state.show(), None, "tiled is left alone");
        state.hide(None);
        assert_eq!(state.show(), None, "nobody could say");

        state.hide(Some(seen("1", true)));
        let (hide, saved) = state.show().unwrap();
        assert_eq!(saved.placed, seen("1", true));
        assert_eq!(state.show(), None, "a second open while it is on its way");
        state.done(hide);
        assert_eq!(
            state.show(),
            None,
            "an open of a window that is already back"
        );
    }

    #[test]
    fn the_latest_mode_wins() {
        let mut state = State::default();
        state.hide(Some(seen("1", true)));
        let (hide, _) = state.show().unwrap();
        state.done(hide);
        // Tiled by the person after it came back.
        state.hide(Some(seen("2", false)));
        assert_eq!(state.show(), None);
    }

    #[test]
    fn hiding_it_again_before_it_floats_keeps_the_mode() {
        let mut state = State::default();
        state.hide(Some(seen("1", true)));
        let (first, _) = state.show().unwrap();
        // Its new window is still tiled, which nobody chose.
        state.hide(Some(seen("2", false)));
        assert!(!state.wants(first), "the first restore stops");
        state.done(first);
        let (second, saved) = state.show().unwrap();
        assert!(state.wants(second));
        assert_eq!(saved.placed, seen("1", true));
        assert_eq!(saved.hidden, Some(seen("2", false)));
    }

    #[test]
    fn the_new_window_gets_the_old_size_and_place() {
        let saved = hidden(seen("1", true));
        assert_eq!(geometry_for(&saved, None, NOW), None, "not there yet");
        assert_eq!(
            geometry_for(&saved, Some(&seen("2", false)), NOW),
            Some(PLACED)
        );
        // i3 and older Hyprland name a window by its address, which the next one can get.
        assert_eq!(
            geometry_for(&saved, Some(&seen("1", false)), NOW),
            Some(PLACED)
        );
    }

    #[test]
    fn a_window_like_the_hidden_one_is_given_time_to_go() {
        let saved = hidden(seen("1", true));
        assert_eq!(geometry_for(&saved, Some(&seen("1", true)), NOW), None);
        assert_eq!(
            geometry_for(&saved, Some(&seen("1", true)), SETTLE),
            Some(PLACED)
        );
    }

    #[test]
    fn another_monitor_gets_the_size_and_a_full_screen_window_only_floats() {
        let saved = hidden(seen("1", true));
        let mut now = seen("2", false);
        now.screen = "B".into();
        assert_eq!(
            geometry_for(&saved, Some(&now), NOW),
            Some(Geometry {
                position: None,
                ..PLACED
            })
        );
        now.fills_screen = true;
        assert_eq!(
            geometry_for(&saved, Some(&now), NOW),
            Some(Geometry::default())
        );
    }

    /// A window manager that shows `looks` in turn (the last one for good), and what it was told.
    fn run(state: &Mutex<State>, looks: Vec<Option<Seen>>) -> Vec<Geometry> {
        let (hide, saved) = lock(state).show().unwrap();
        let mut looks = looks.into_iter().peekable();
        let mut told = Vec::new();
        restore(
            state,
            hide,
            &saved,
            || {
                let look = looks.next().unwrap();
                if looks.peek().is_none() {
                    lock(state).hides += 1;
                }
                look
            },
            |g| {
                told.push(g);
                Outcome::Focused
            },
        );
        told
    }

    fn hidden_state() -> Mutex<State> {
        let mut state = State::default();
        state.hide(Some(seen("1", true)));
        Mutex::new(state)
    }

    #[test]
    fn it_is_floated_when_it_appears_and_again_if_the_size_did_not_take() {
        let mut too_big = seen("2", true);
        too_big.frame.w = 1400;
        let right = || Some(seen("2", true));
        let told = run(
            &hidden_state(),
            vec![
                Some(seen("1", true)),
                None,
                Some(seen("2", false)),
                right(),
                Some(too_big),
                right(),
                right(),
                // Not looked at: right twice running is enough.
                Some(seen("2", false)),
                None,
            ],
        );
        assert_eq!(told, [PLACED, PLACED]);
    }

    #[test]
    fn one_right_look_between_wrong_ones_is_not_enough() {
        let wrong = || Some(seen("2", false));
        let right = || Some(seen("2", true));
        let looks = vec![wrong(), right(), wrong(), right(), wrong(), None];
        assert_eq!(run(&hidden_state(), looks), [PLACED; 3]);
    }

    #[test]
    fn a_window_manager_that_refuses_is_asked_once() {
        let state = hidden_state();
        let (hide, saved) = lock(&state).show().unwrap();
        let mut asked = 0;
        let float = |_| {
            asked += 1;
            Outcome::Refused("no".into())
        };
        restore(&state, hide, &saved, || Some(seen("2", false)), float);
        assert_eq!(asked, 1);
    }

    #[test]
    fn a_window_hidden_again_is_left_alone() {
        // `run` counts a hide at the last look.
        assert_eq!(run(&hidden_state(), vec![Some(seen("2", false))]), []);
        assert_eq!(
            run(
                &hidden_state(),
                vec![Some(seen("2", false)), Some(seen("2", false))]
            ),
            [PLACED]
        );
    }

    #[test]
    fn hiding_does_not_wait_for_a_compositor_that_does_not_answer() {
        let start = Instant::now();
        let (_keep, never) = mpsc::channel::<()>();
        let answer = answer_within(Duration::from_millis(20), move || {
            let _ = never.recv();
            Some(())
        });
        assert_eq!(answer, None);
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(answer_within(Duration::from_secs(30), || Some(7)), Some(7));
    }
}
