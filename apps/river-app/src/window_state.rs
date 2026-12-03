//! Where the main window was and how big, so the next start opens it there.
//!
//! The desktop shell saves the window's frame and whether it was maximized when the window
//! closes or River quits (`capture`, `save`), and reads it at start (`load`, `plan`). The
//! frame is kept in the preferences file under [`PREF`], in physical pixels as Rune reports and
//! takes them. [`plan`] is what to apply given the displays there are now: a frame that no
//! longer lies on any display is not restored, and a size larger than the display is cut down
//! to it. Everything here is pure except `load` and `save`.

use serde::{Deserialize, Serialize};

/// The preference the window's place is kept under.
pub const PREF: &str = "window";

/// The least of a saved frame that must lie on a display for the frame to be restored: enough
/// of the title bar to grab, in physical pixels.
const MIN_VISIBLE: (u32, u32) = (100, 50);

/// The smallest window the app allows, in points (`AppSpec::min_size`).
const MIN_POINTS: (f64, f64) = (640.0, 480.0);

/// A rectangle on the desktop, in physical pixels. `x` and `y` may be negative: a display to the
/// left of or above the primary one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    fn right(&self) -> i64 {
        i64::from(self.x) + i64::from(self.w)
    }

    fn bottom(&self) -> i64 {
        i64::from(self.y) + i64::from(self.h)
    }

    /// The width and height of the part of `self` that lies on `other`, none when they do not
    /// overlap.
    fn overlap(&self, other: &Rect) -> Option<(u32, u32)> {
        let left = i64::from(self.x).max(i64::from(other.x));
        let top = i64::from(self.y).max(i64::from(other.y));
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        (right > left && bottom > top).then(|| ((right - left) as u32, (bottom - top) as u32))
    }
}

/// A display: where it is on the desktop and how many physical pixels a point is on it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Screen {
    pub rect: Rect,
    pub scale: f64,
}

/// What is kept between runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saved {
    /// The window's frame when it is not maximized; while maximized, the frame it returns to:
    /// where the system says it (Windows), else the last frame saved before it was maximized.
    pub frame: Option<Rect>,
    pub maximized: bool,
    /// The display the window was on, so a maximized window reopens on it.
    #[serde(default)]
    pub display: Option<Rect>,
}

/// What to open the window with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The frame's top-left; none leaves the placement to the system.
    pub position: Option<(i32, i32)>,
    /// The content size; none keeps the default.
    pub size: Option<(u32, u32)>,
    pub maximized: bool,
}

/// Rune reports no work area (the display less the taskbar), so the clamp keeps a fixed
/// allowance, in points (scaled by the display's factor): the title bar and top border above the
/// content, a taskbar's worth below it, and the side borders.
const TITLE_BAR: f64 = 32.0;
const TASKBAR: f64 = 48.0;
const SIDE_BORDERS: f64 = 16.0;

/// Windows reports a minimized window at about (-32000, -32000).
fn is_minimized_sentinel(p: (i32, i32)) -> bool {
    p.0 <= -30_000 || p.1 <= -30_000
}

/// Whether a window the system calls maximized really fills its display. Windows reports an
/// Aero Snap (vertical maximize, half-screen) with the maximized flag, and its restore frame is
/// the rectangle from before the snap. Rune exposes no work area, so the taskbar's size is not
/// known (a resized or multi-row taskbar can take 80 px or more, on any edge). The two
/// misreadings cost differently: a snap read as maximized only reopens the window maximized,
/// while a maximize read as snapped loses the maximized flag and the restore frame. So this errs
/// toward maximized: a window within [`FILL_SLACK`] logical px of the display's width and height
/// counts as filling it. A vertical maximize within that slack of the display's width reads as
/// maximized (a known residual). With no display to compare against it counts as maximized.
fn fills_display(p: &rune::WindowPlacement) -> bool {
    let Some((_, (w, h))) = p.display else {
        return true;
    };
    let (cw, ch) = p.content_size;
    let scale = if p.scale > 0.0 { p.scale } else { 1.0 };
    let slack = FILL_SLACK * scale;
    f64::from(cw) >= f64::from(w) - slack && f64::from(ch) >= f64::from(h) - slack
}

/// How far short of the display, in logical px, a maximized window's content may fall: a
/// taskbar, the title bar and the borders.
const FILL_SLACK: f64 = 200.0;

/// How far off the display a saved frame's outer position may lie and still count as fitting:
/// Windows 10 and 11 draw an invisible resize border (7 px at 100%) outside the visible frame,
/// so a window snapped to an edge reports its outer position that far past the edge.
const INVISIBLE_BORDER: f64 = 8.0;

/// What to save for the window as it is now, or none when the saved value should stay as it is:
/// full screen, a minimized window (or one reported at the minimized sentinel position) says
/// nothing about where the window lives. A maximized window with no restore frame (macOS,
/// Linux) keeps `previous`'s frame and records the display it is on.
pub fn capture(p: &rune::WindowPlacement, previous: Option<&Saved>) -> Option<Saved> {
    if p.full_screen || p.minimized || is_minimized_sentinel(p.position) {
        return None;
    }
    let rect = |((x, y), (w, h)): ((i32, i32), (u32, u32))| Rect { x, y, w, h };
    // A snapped window is not maximized, whatever the system flag says: what is worth saving is
    // where it is now, not the frame it would restore to.
    let snapped = p.maximized && p.restore.is_some() && !fills_display(p);
    let maximized = p.maximized && !snapped;
    let frame = if maximized {
        p.restore.map(rect).or(previous.and_then(|s| s.frame))
    } else {
        Some(rect((p.position, p.content_size)))
    };
    let display = p.display.map(rect).or(previous.and_then(|s| s.display));
    Some(Saved {
        frame,
        maximized,
        display,
    })
}

/// How to open the window given what was saved and the displays now. A frame that shows less
/// than [`MIN_VISIBLE`] on every display (the one it was on is unplugged) is dropped, so the
/// system places the window. Otherwise it is kept on the display that shows most of it, cut
/// down so the whole outer frame (title bar and borders included) fits above a taskbar's
/// allowance, but not below the app's minimum, and moved to lie on it with its top edge on the
/// display. A maximized window with no frame to restore reopens on the display it was on, if
/// that display is still there.
/// A frame that already lies on that display (the invisible resize border Windows reports past
/// the left, right and bottom edges allowed for) is restored exactly as saved, taskbar or not:
/// the user left it there. Only a frame that does not fit is cut down as above.
pub fn plan(saved: &Saved, screens: &[Screen]) -> Plan {
    let nowhere = Plan {
        position: None,
        size: None,
        maximized: saved.maximized,
    };
    // A maximized window belongs to the display it was on, wherever the old frame lay.
    let home = saved
        .display
        .filter(|_| saved.maximized)
        .and_then(|d| screens.iter().find(|s| s.rect == d));
    let candidates: Vec<&Screen> = match home {
        Some(h) => vec![h],
        None => screens.iter().collect(),
    };
    let on_home = |h: &Screen| Plan {
        // Inside the display, so the system opens it there and maximizes it there.
        position: Some((h.rect.x + 40, h.rect.y + 40)),
        size: None,
        maximized: saved.maximized,
    };
    let best = saved.frame.and_then(|frame| {
        candidates
            .iter()
            .filter_map(|s| {
                let (w, h) = frame.overlap(&s.rect)?;
                (w >= MIN_VISIBLE.0 && h >= MIN_VISIBLE.1)
                    .then_some((u64::from(w) * u64::from(h), *s))
            })
            .max_by_key(|(area, _)| *area)
            .map(|(_, s)| (frame, s))
    });
    let Some((frame, screen)) = best else {
        return home.map_or(nowhere, on_home);
    };
    let d = screen.rect;
    let sc = screen.scale;
    let (title, taskbar, sides) = (
        (TITLE_BAR * sc).ceil() as i64,
        (TASKBAR * sc).ceil() as i64,
        (SIDE_BORDERS * sc).ceil() as i64,
    );
    // A frame that already lies on this display is restored exactly as it was. A window snapped
    // to the left or right edge has its outer position 7 px past that edge (Windows' invisible
    // resize border, on the left, right and bottom only), which the clamp below would move back
    // on every start (freenet/river#1122). The frame is the outer top-left plus the content size,
    // so the outer frame also holds the title bar above the content and the side borders.
    let edge = (INVISIBLE_BORDER * sc).ceil() as i64;
    if !saved.maximized
        && i64::from(frame.x) >= i64::from(d.x) - edge
        && i64::from(frame.y) >= i64::from(d.y)
        && i64::from(frame.x) + i64::from(frame.w) + sides <= d.right() + edge
        && i64::from(frame.y) + title + i64::from(frame.h) <= d.bottom() + edge
        && frame.w >= (MIN_POINTS.0 * sc).ceil() as u32
        && frame.h >= (MIN_POINTS.1 * sc).ceil() as u32
    {
        return Plan {
            position: Some((frame.x, frame.y)),
            size: Some((frame.w, frame.h)),
            maximized: false,
        };
    }
    let min_w = (MIN_POINTS.0 * sc).ceil() as i64;
    let min_h = (MIN_POINTS.1 * sc).ceil() as i64;
    let max_w = (i64::from(d.w) - sides).max(1);
    let max_h = (i64::from(d.h) - title - taskbar).max(1);
    let w = i64::from(frame.w).max(min_w).min(max_w);
    let h = i64::from(frame.h).max(min_h).min(max_h);
    // The outer frame is the content plus the title bar and side borders.
    let x_hi = (d.right() - w - sides).max(i64::from(d.x));
    let y_hi = (d.bottom() - taskbar - h - title).max(i64::from(d.y));
    let x = i64::from(frame.x).clamp(i64::from(d.x), x_hi) as i32;
    let y = i64::from(frame.y).clamp(i64::from(d.y), y_hi) as i32;
    Plan {
        position: Some((x, y)),
        size: Some((w as u32, h as u32)),
        maximized: saved.maximized,
    }
}

/// The saved place, if there is one.
pub fn load() -> Option<Saved> {
    rune::prefs::Prefs::open("org.freenet.River").get::<Saved>(PREF)
}

/// Keep `saved` for the next start.
pub fn save(saved: &Saved) {
    crate::save_pref(PREF, saved);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    fn screen(x: i32, y: i32, w: u32, h: u32) -> Screen {
        Screen {
            rect: r(x, y, w, h),
            scale: 1.0,
        }
    }

    fn saved(frame: Rect) -> Saved {
        Saved {
            frame: Some(frame),
            maximized: false,
            display: None,
        }
    }

    #[test]
    fn a_frame_on_a_display_is_restored_as_it_was() {
        let p = plan(&saved(r(200, 100, 1000, 700)), &[screen(0, 0, 1920, 1080)]);
        assert_eq!(
            p,
            Plan {
                position: Some((200, 100)),
                size: Some((1000, 700)),
                maximized: false
            }
        );
    }

    #[test]
    fn a_frame_on_an_unplugged_display_falls_back_to_the_default_placement() {
        // Saved on a second display to the right; only the first is left.
        let p = plan(&saved(r(2000, 100, 1000, 700)), &[screen(0, 0, 1920, 1080)]);
        assert_eq!((p.position, p.size), (None, None));
        // Above the primary one.
        let p = plan(&saved(r(0, -1200, 1000, 700)), &[screen(0, 0, 1920, 1080)]);
        assert_eq!((p.position, p.size), (None, None));
        // No displays reported at all.
        let p = plan(&saved(r(0, 0, 1000, 700)), &[]);
        assert_eq!((p.position, p.size), (None, None));
    }

    #[test]
    fn a_frame_with_only_a_sliver_on_a_display_counts_as_off_it() {
        let p = plan(&saved(r(1900, 100, 1000, 700)), &[screen(0, 0, 1920, 1080)]);
        assert_eq!(p.position, None);
        // Enough of the title bar to grab, restored and pulled wholly onto the display.
        let p = plan(&saved(r(1800, 100, 1000, 700)), &[screen(0, 0, 1920, 1080)]);
        assert_eq!(p.position, Some((904, 100)));
    }

    #[test]
    fn a_frame_on_a_second_display_is_restored_there() {
        let screens = [screen(0, 0, 1920, 1080), screen(-1280, -200, 1280, 1024)];
        let p = plan(&saved(r(-1200, -100, 900, 600)), &screens);
        assert_eq!(p.position, Some((-1200, -100)));
        assert_eq!(p.size, Some((900, 600)));
    }

    #[test]
    fn a_size_larger_than_the_display_is_cut_to_it() {
        // Saved on a big display, now only a small one: size and position come down to it.
        let p = plan(&saved(r(100, 50, 2400, 1300)), &[screen(0, 0, 1366, 768)]);
        // The whole outer frame fits: title bar above, a taskbar's allowance below.
        assert_eq!(p.size, Some((1350, 688)));
        assert_eq!(p.position, Some((0, 0)));
    }

    #[test]
    fn a_frame_hanging_over_an_edge_is_moved_wholly_onto_the_display() {
        let p = plan(&saved(r(-300, 900, 1000, 700)), &[screen(0, 0, 1920, 1080)]);
        assert_eq!(p.position, Some((0, 300)));
        assert_eq!(p.size, Some((1000, 700)));
    }

    #[test]
    fn the_display_that_shows_most_of_the_frame_decides() {
        let screens = [screen(0, 0, 1000, 800), screen(1000, 0, 1000, 800)];
        // 300 px on the first display, 700 on the second.
        let p = plan(&saved(r(700, 100, 1000, 600)), &screens);
        assert_eq!(p.position, Some((1000, 100)));
        assert_eq!(p.size, Some((984, 600)));
    }

    #[test]
    fn a_tiny_saved_size_is_not_below_the_minimum_window() {
        let mut s = screen(0, 0, 3840, 2160);
        s.scale = 2.0;
        let p = plan(&saved(r(100, 100, 300, 200)), &[s]);
        assert_eq!(p.size, Some((1280, 960)));
    }

    #[test]
    fn maximized_is_kept_with_or_without_a_frame() {
        let screens = [screen(0, 0, 1920, 1080)];
        let with = Saved {
            frame: Some(r(200, 100, 1000, 700)),
            maximized: true,
            display: None,
        };
        let p = plan(&with, &screens);
        assert!(p.maximized);
        assert_eq!(p.size, Some((1000, 700)), "what restoring returns to");
        let without = Saved {
            frame: None,
            maximized: true,
            display: None,
        };
        assert_eq!(
            plan(&without, &screens),
            Plan {
                position: None,
                size: None,
                maximized: true
            }
        );
        // Maximized on a display that is gone: still maximized, wherever the system puts it.
        let gone = Saved {
            frame: Some(r(5000, 0, 1000, 700)),
            maximized: true,
            display: None,
        };
        let p = plan(&gone, &screens);
        assert!(p.maximized);
        assert_eq!(p.position, None);
    }

    fn placement() -> rune::WindowPlacement {
        rune::WindowPlacement {
            position: (10, 20),
            content_size: (1100, 750),
            scale: 1.0,
            ..Default::default()
        }
    }

    #[test]
    fn capture_takes_the_frame_and_display_of_a_normal_window() {
        let mut p = placement();
        p.display = Some(((0, 0), (1920, 1080)));
        assert_eq!(
            capture(&p, None),
            Some(Saved {
                frame: Some(r(10, 20, 1100, 750)),
                maximized: false,
                display: Some(r(0, 0, 1920, 1080)),
            })
        );
    }

    #[test]
    fn capture_of_a_maximized_window_keeps_the_frame_it_restores_to() {
        let mut p = placement();
        p.maximized = true;
        p.content_size = (1920, 1040);
        p.restore = Some(((300, 200), (1000, 700)));
        assert_eq!(
            capture(&p, None).unwrap().frame,
            Some(r(300, 200, 1000, 700))
        );
    }

    #[test]
    fn a_snapped_window_saves_where_it_is_not_where_it_restores_to() {
        let display = Some(((0, 0), (1920, 1080)));
        // Vertical snap: full height, normal width; Windows still flags it maximized.
        let mut p = placement();
        p.maximized = true;
        p.display = display;
        p.position = (300, 0);
        p.content_size = (1000, 1000);
        p.restore = Some(((300, 200), (1000, 700)));
        let saved = capture(&p, None).unwrap();
        assert_eq!(saved.frame, Some(r(300, 0, 1000, 1000)));
        assert!(!saved.maximized);
        // Half-screen snap.
        p.position = (960, 0);
        p.content_size = (944, 1000);
        let saved = capture(&p, None).unwrap();
        assert_eq!(saved.frame, Some(r(960, 0, 944, 1000)));
        assert!(!saved.maximized);
    }

    /// `capture` of a window the system flags maximized, on a `w` x `h` display at `scale`,
    /// with content of `content`; whether it reads as maximized.
    fn reads_maximized(display: (u32, u32), scale: f64, content: (u32, u32)) -> bool {
        let mut p = placement();
        p.maximized = true;
        p.scale = scale;
        p.display = Some(((0, 0), display));
        p.content_size = content;
        p.restore = Some(((300, 200), (1000, 600)));
        let saved = capture(&p, None).unwrap();
        if saved.maximized {
            assert_eq!(saved.frame, Some(r(300, 200, 1000, 600)));
        } else {
            assert_eq!(saved.frame, Some(r(10, 20, content.0, content.1)));
        }
        saved.maximized
    }

    #[test]
    fn a_real_maximize_stays_maximized_with_a_big_or_scaled_taskbar() {
        // An 80 px taskbar, a 45 px title bar.
        assert!(reads_maximized((1920, 1080), 1.0, (1920, 1080 - 80 - 32)));
        // 1366x768 at 150%, a 48 px taskbar.
        assert!(reads_maximized((1366, 768), 1.5, (1366, 768 - 48 - 45)));
    }

    #[test]
    fn a_half_screen_or_narrower_vertical_maximize_reads_as_snapped() {
        assert!(!reads_maximized((1920, 1080), 1.0, (944, 1000)));
        assert!(!reads_maximized((1920, 1080), 1.0, (1200, 1000)));
    }

    /// The known residual: within the slack of the display's width, a vertical maximize cannot
    /// be told from a maximize, and reopens maximized.
    #[test]
    fn a_near_full_width_vertical_maximize_reads_as_maximized() {
        assert!(reads_maximized((1920, 1080), 1.0, (1800, 1000)));
    }

    #[test]
    fn a_window_filling_the_display_is_maximized_even_with_a_taskbar() {
        let mut p = placement();
        p.maximized = true;
        p.display = Some(((0, 0), (1920, 1080)));
        p.position = (-8, -8);
        p.content_size = (1904, 1000);
        p.restore = Some(((300, 200), (1000, 700)));
        let saved = capture(&p, None).unwrap();
        assert!(saved.maximized);
        assert_eq!(saved.frame, Some(r(300, 200, 1000, 700)));
    }

    #[test]
    fn a_maximized_window_without_a_restore_frame_keeps_the_last_good_frame_and_its_display() {
        let previous = Saved {
            frame: Some(r(300, 200, 1000, 700)),
            maximized: false,
            display: Some(r(0, 0, 1920, 1080)),
        };
        let mut p = placement();
        p.maximized = true;
        p.content_size = (2560, 1380);
        p.position = (1920, 0);
        p.display = Some(((1920, 0), (2560, 1440)));
        assert_eq!(
            capture(&p, Some(&previous)),
            Some(Saved {
                frame: Some(r(300, 200, 1000, 700)),
                maximized: true,
                display: Some(r(1920, 0, 2560, 1440)),
            })
        );
        // With nothing before it, the frame is unknown, not the maximized one.
        assert_eq!(capture(&p, None).unwrap().frame, None);
    }

    #[test]
    fn capture_never_replaces_the_saved_place_for_full_screen_or_a_minimized_window() {
        let mut p = placement();
        p.full_screen = true;
        assert_eq!(capture(&p, None), None);
        let mut p = placement();
        p.minimized = true;
        p.restore = Some(((5, 6), (900, 600)));
        assert_eq!(capture(&p, None), None);
        // Windows' minimized position, with the minimized flag not reported.
        let mut p = placement();
        p.position = (-32000, -32000);
        assert_eq!(capture(&p, None), None);
    }

    /// A window snapped to the left or right edge reopens exactly where it was: Windows reports
    /// its outer position 7 px past the edge, which the clamp used to move back (#1122).
    #[test]
    fn a_frame_that_fits_the_display_is_restored_exactly() {
        let d = screen(0, 0, 1920, 1080);
        // Left half: the outer position is 7 px left of the display (fails without the fix).
        let left = r(-7, 0, 960 - 2, 1080 - 48 - 32 - 7);
        let p = plan(&saved(left), &[d]);
        assert_eq!((p.position, p.size), (Some((-7, 0)), Some((958, 993))));
        // Right half at 150%: its right border 11 px past the right edge (fails without the fix).
        let mut hi = screen(0, 0, 2880, 1620);
        hi.scale = 1.5;
        // Half the display, less the visible 1 px borders.
        let right = r(1440 - 11, 0, 1438, 1620 - 72 - 48 - 11);
        let p = plan(&saved(right), &[hi]);
        assert_eq!((p.position, p.size), (Some((1429, 0)), Some((1438, 1489))));
        assert!(!p.maximized);
        // A window left partly over a bottom taskbar is restored as the user left it.
        let low = r(100, 100, 1000, 950);
        assert_eq!(plan(&saved(low), &[d]).position, Some((100, 100)));
    }

    /// A manual vertical snap on Windows 10 at 100% (taskbar 40 px, not Windows 11's 48): the
    /// content is the work area's height less the title bar and the 1 px bottom border. The old
    /// clamp, which reserved 32 + 48 px, cut 8 px off it, leaving the bottom edge above the
    /// taskbar (freenet/river#1122, reported on 0.1.3).
    #[test]
    fn a_windows_10_vertical_snap_reopens_touching_the_taskbar() {
        let d = screen(0, 0, 1920, 1080);
        let snapped = r(500, 0, 900, 1080 - 40 - 31 - 1);
        let p = plan(&saved(snapped), &[d]);
        assert_eq!((p.position, p.size), (Some((500, 0)), Some((900, 1008))));
    }

    /// Frames that do not fit are still clamped: more than the invisible border off an edge, above
    /// the top, across two displays, smaller than the minimum, or on a negative-origin display.
    #[test]
    fn a_frame_that_does_not_fit_is_still_clamped() {
        let d = screen(0, 0, 1920, 1080);
        assert_ne!(
            plan(&saved(r(-30, 0, 900, 900)), &[d]).position,
            Some((-30, 0))
        );
        assert_ne!(
            plan(&saved(r(100, -5, 900, 900)), &[d]).position,
            Some((100, -5))
        );
        assert_ne!(
            plan(&saved(r(1600, 100, 900, 700)), &[d]).position,
            Some((1600, 100))
        );
        let two = [screen(0, 0, 1920, 1080), screen(1920, 0, 1920, 1080)];
        let across = plan(&saved(r(1500, 100, 900, 700)), &two);
        assert!(across.position != Some((1500, 100)) || across.size != Some((900, 700)));
        assert_eq!(
            plan(&saved(r(100, 100, 300, 200)), &[d])
                .size
                .map(|s| s.0 >= 640),
            Some(true)
        );
        let left = screen(-1920, 0, 1920, 1080);
        assert_eq!(
            plan(&saved(r(-1500, 100, 900, 700)), &[left]).position,
            Some((-1500, 100))
        );
        assert_ne!(
            plan(&saved(r(-1945, 100, 900, 700)), &[left]).position,
            Some((-1945, 100))
        );
    }

    #[test]
    fn a_big_frame_on_a_small_display_keeps_its_title_bar_and_bottom_above_the_taskbar() {
        let d = screen(0, 0, 1366, 768);
        let p = plan(&saved(r(0, 0, 1366, 768)), &[d]);
        let (size, pos) = (p.size.unwrap(), p.position.unwrap());
        // Outer frame: 32 points of title bar above the content; 48 points of taskbar below.
        assert!(pos.1 >= 0, "top edge on the display");
        assert!(i64::from(pos.1) + 32 + i64::from(size.1) <= 768 - 48);
        assert!(i64::from(pos.0) + i64::from(size.0) + 16 <= 1366);
        // Scaled with the display.
        let mut d = screen(0, 0, 2560, 1440);
        d.scale = 2.0;
        let p = plan(&saved(r(0, 0, 2560, 1440)), &[d]);
        assert_eq!(p.size, Some((2560 - 32, 1440 - 64 - 96)));
        // A frame saved above the display's top is brought down to it.
        let p = plan(&saved(r(100, -40, 1000, 700)), &[screen(0, 0, 1920, 1080)]);
        assert_eq!(p.position, Some((100, 0)));
    }

    #[test]
    fn a_maximized_window_reopens_on_its_display_when_it_is_there() {
        let screens = [screen(0, 0, 1920, 1080), screen(1920, 0, 2560, 1440)];
        let s = Saved {
            frame: Some(r(300, 200, 1000, 700)),
            maximized: true,
            display: Some(r(1920, 0, 2560, 1440)),
        };
        // The kept frame is on the first display, the window was on the second.
        let p = plan(&s, &screens);
        assert_eq!(p.position, Some((1960, 40)));
        assert_eq!(p.size, None);
        assert!(p.maximized);
        // Without a frame at all.
        let p = plan(&Saved { frame: None, ..s }, &screens);
        assert_eq!(p.position, Some((1960, 40)));
        // Its display is gone: the frame on a display that is there, else the system's choice.
        let p = plan(&s, &screens[..1]);
        assert_eq!(p.position, Some((300, 200)));
        let p = plan(&Saved { frame: None, ..s }, &screens[..1]);
        assert_eq!((p.position, p.maximized), (None, true));
    }

    #[test]
    fn the_saved_place_survives_the_preferences_file() {
        let s = Saved {
            frame: Some(r(-1200, -100, 900, 600)),
            maximized: true,
            display: Some(r(-1280, -200, 1280, 1024)),
        };
        let json = serde_json::to_value(s).unwrap();
        assert_eq!(serde_json::from_value::<Saved>(json).unwrap(), s);
        // Through the same merge-and-write the other preferences use, and Rune's reader.
        let dir = std::env::temp_dir().join(format!("river-window-state-{}", std::process::id()));
        let path = dir.join("prefs.json");
        crate::merge_pref(&path, "zoom_percent", &125).unwrap();
        crate::merge_pref(&path, PREF, &s).unwrap();
        let map: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(map["zoom_percent"], 125, "the other preferences are kept");
        assert_eq!(
            serde_json::from_value::<Saved>(map[PREF].clone()).unwrap(),
            s
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_saved_value_that_is_not_a_place_reads_as_none() {
        assert!(serde_json::from_value::<Saved>(serde_json::json!("big")).is_err());
        assert!(serde_json::from_value::<Saved>(serde_json::json!({"frame": 3})).is_err());
    }
}
