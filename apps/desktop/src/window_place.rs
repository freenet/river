//! The main window's place across runs: saved when the window closes and when River quits,
//! applied when the window is made (`river_app::window_state` holds the rules).
//!
//! Rune only lists the displays to a window factory (`rune::run_windows_with`), so `main` starts
//! River through one and `open_options` decides there where the window opens.

use std::sync::Mutex;

use river_app::window_state::{self, Plan, Rect, Saved, Screen};

/// The window Rune made, to read its place from (on the UI thread) when it closes.
static WINDOW: Mutex<Option<rune::WindowHandle>> = Mutex::new(None);

/// The window Rune made (or made again).
pub fn attach(window: &rune::WindowHandle) {
    *WINDOW.lock().unwrap_or_else(|e| e.into_inner()) = Some(window.clone());
}

/// The X11 id of the window Rune made, which hiding and showing it keeps. None on Wayland. Call on
/// the UI thread.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn x11_window() -> Option<u32> {
    use rune::raw_window_handle::RawWindowHandle;
    let window = WINDOW.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    window
        .with_raw_handle(|h| match h.as_raw() {
            RawWindowHandle::Xlib(w) => u32::try_from(w.window).ok(),
            RawWindowHandle::Xcb(w) => Some(w.window.get()),
            _ => None,
        })
        .ok()
        .flatten()
}

/// Keep where the window is now for the next start. Call on the UI thread. Where Rune cannot say
/// (Wayland hides window positions) or the window is full screen, nothing changes.
pub fn save_now() {
    let window = WINDOW.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let previous = window_state::load();
    if let Some(saved) = window
        .and_then(|w| w.placement())
        .and_then(|p| window_state::capture(&p, previous.as_ref()))
    {
        window_state::save(&saved);
    }
}

/// The displays as the rules see them.
fn screens(displays: &[rune::Display]) -> Vec<Screen> {
    displays
        .iter()
        .map(|d| Screen {
            rect: Rect {
                x: d.position.0,
                y: d.position.1,
                w: d.size.0,
                h: d.size.1,
            },
            scale: d.scale,
        })
        .collect()
}

/// What the window opens with: `options` with the saved place applied, and whether it opens
/// maximized.
pub fn open_options(
    mut options: rune::WindowOptions,
    saved: Option<Saved>,
    displays: &[rune::Display],
) -> (rune::WindowOptions, bool) {
    let Some(saved) = saved else {
        return (options, false);
    };
    let Plan {
        position,
        size,
        maximized,
    } = window_state::plan(&saved, &screens(displays));
    options.position = position;
    options.physical_size = size;
    (options, maximized)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(x: i32, y: i32, w: u32, h: u32) -> rune::Display {
        rune::Display {
            id: None,
            name: None,
            position: (x, y),
            size: (w, h),
            scale: 1.0,
            primary: x == 0 && y == 0,
        }
    }

    fn saved(x: i32, maximized: bool) -> Saved {
        Saved {
            frame: Some(Rect {
                x,
                y: 50,
                w: 1000,
                h: 700,
            }),
            maximized,
            display: None,
        }
    }

    #[test]
    fn nothing_saved_leaves_the_default_window() {
        let (o, maximized) = open_options(
            rune::WindowOptions::default(),
            None,
            &[display(0, 0, 1920, 1080)],
        );
        assert_eq!(
            (o.position, o.physical_size, maximized),
            (None, None, false)
        );
    }

    #[test]
    fn a_saved_place_on_a_display_is_applied_to_the_options() {
        let (o, maximized) = open_options(
            rune::WindowOptions::default(),
            Some(saved(1920 + 100, true)),
            &[display(0, 0, 1920, 1080), display(1920, 0, 1920, 1080)],
        );
        assert_eq!(o.position, Some((2020, 50)));
        assert_eq!(o.physical_size, Some((1000, 700)));
        assert!(maximized);
    }

    #[test]
    fn a_saved_place_on_a_display_that_is_gone_is_not_applied() {
        let (o, maximized) = open_options(
            rune::WindowOptions::default(),
            Some(saved(1920 + 100, false)),
            &[display(0, 0, 1920, 1080)],
        );
        assert_eq!(
            (o.position, o.physical_size, maximized),
            (None, None, false)
        );
    }

    /// Closing and quitting both save, and the app starts through the window factory that
    /// lists the displays (nothing else does).
    #[test]
    fn the_place_is_saved_on_close_and_quit_and_read_at_start() {
        // A Windows checkout has CRLF line endings.
        let main = include_str!("main.rs").replace("\r\n", "\n");
        // The inbox too: quitting runs no destructor, and a hidden window draws no frame.
        assert!(main.contains(
            ".on_quit(|s, _| {\n            window_place::save_now();\n            s.save_inbox();"
        ));
        assert!(main.contains("rune::run_windows_with("));
        assert!(main.contains("window_state::load()"));
        let background = include_str!("background.rs").replace("\r\n", "\n");
        let body = &background[background.find("pub fn on_close").unwrap()..];
        assert!(
            body.find("window_place::save_now()").unwrap()
                < body.find("match close_action").unwrap()
        );
    }
}
