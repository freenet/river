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
    /// The window's frame when it is not maximized; while maximized, the frame it returns to
    /// when restored, where the system says it (Windows), else none.
    pub frame: Option<Rect>,
    pub maximized: bool,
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

/// What to save for the window as it is now, or none when nothing should change: full screen
/// and a minimized window with no frame to restore to say nothing about where the window lives.
pub fn capture(p: &rune::WindowPlacement) -> Option<Saved> {
    if p.full_screen {
        return None;
    }
    let frame = if p.maximized || p.minimized {
        p.restore
    } else {
        Some((p.position, p.content_size))
    };
    if p.minimized && frame.is_none() {
        return None;
    }
    Some(Saved {
        frame: frame.map(|((x, y), (w, h))| Rect { x, y, w, h }),
        maximized: p.maximized,
    })
}

/// How to open the window given what was saved and the displays now. A frame that shows less
/// than [`MIN_VISIBLE`] on every display (the one it was on is unplugged) is dropped, so the
/// system places the window. Otherwise it is kept on the display that shows most of it, cut
/// down to that display's size (but not below the app's minimum) and moved to lie wholly on it.
pub fn plan(saved: &Saved, screens: &[Screen]) -> Plan {
    let nowhere = Plan {
        position: None,
        size: None,
        maximized: saved.maximized,
    };
    let Some(frame) = saved.frame else {
        return nowhere;
    };
    let best = screens
        .iter()
        .filter_map(|s| {
            let (w, h) = frame.overlap(&s.rect)?;
            (w >= MIN_VISIBLE.0 && h >= MIN_VISIBLE.1).then_some((u64::from(w) * u64::from(h), s))
        })
        .max_by_key(|(area, _)| *area);
    let Some((_, screen)) = best else {
        return nowhere;
    };
    let d = screen.rect;
    let min_w = (MIN_POINTS.0 * screen.scale).ceil() as u32;
    let min_h = (MIN_POINTS.1 * screen.scale).ceil() as u32;
    let w = frame.w.max(min_w).min(d.w);
    let h = frame.h.max(min_h).min(d.h);
    let x = i64::from(frame.x).clamp(i64::from(d.x), d.right() - i64::from(w)) as i32;
    let y = i64::from(frame.y).clamp(i64::from(d.y), d.bottom() - i64::from(h)) as i32;
    Plan {
        position: Some((x, y)),
        size: Some((w, h)),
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
        assert_eq!(p.position, Some((920, 100)));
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
        assert_eq!(p.size, Some((1366, 768)));
        assert_eq!(p.position, Some((0, 0)));
    }

    #[test]
    fn a_frame_hanging_over_an_edge_is_moved_wholly_onto_the_display() {
        let p = plan(&saved(r(-300, 900, 1000, 700)), &[screen(0, 0, 1920, 1080)]);
        assert_eq!(p.position, Some((0, 380)));
        assert_eq!(p.size, Some((1000, 700)));
    }

    #[test]
    fn the_display_that_shows_most_of_the_frame_decides() {
        let screens = [screen(0, 0, 1000, 800), screen(1000, 0, 1000, 800)];
        // 300 px on the first display, 700 on the second.
        let p = plan(&saved(r(700, 100, 1000, 600)), &screens);
        assert_eq!(p.position, Some((1000, 100)));
        assert_eq!(p.size, Some((1000, 600)));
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
        };
        let p = plan(&with, &screens);
        assert!(p.maximized);
        assert_eq!(p.size, Some((1000, 700)), "what restoring returns to");
        let without = Saved {
            frame: None,
            maximized: true,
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
    fn capture_takes_the_frame_of_a_normal_window() {
        assert_eq!(
            capture(&placement()),
            Some(Saved {
                frame: Some(r(10, 20, 1100, 750)),
                maximized: false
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
            capture(&p),
            Some(Saved {
                frame: Some(r(300, 200, 1000, 700)),
                maximized: true
            })
        );
        // Where the system keeps no such record the maximized frame is not a restore frame.
        p.restore = None;
        assert_eq!(
            capture(&p),
            Some(Saved {
                frame: None,
                maximized: true
            })
        );
    }

    #[test]
    fn capture_says_nothing_for_full_screen_or_a_minimized_window_with_no_frame() {
        let mut p = placement();
        p.full_screen = true;
        assert_eq!(capture(&p), None);
        let mut p = placement();
        p.minimized = true;
        assert_eq!(capture(&p), None);
        p.restore = Some(((5, 6), (900, 600)));
        assert_eq!(capture(&p).unwrap().frame, Some(r(5, 6, 900, 600)));
    }

    #[test]
    fn the_saved_place_survives_the_preferences_file() {
        let s = Saved {
            frame: Some(r(-1200, -100, 900, 600)),
            maximized: true,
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
