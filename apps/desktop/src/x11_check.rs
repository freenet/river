//! Preflight check for `libxkbcommon-x11` before entering Rune's X11 event loop on Linux/Unix.
//!
//! `winit` selects Wayland when `WAYLAND_DISPLAY` or `WAYLAND_SOCKET` is set and non-empty, and
//! falls back to X11 when `DISPLAY` is set and non-empty. On X11, `winit`'s `xkbcommon-dl`
//! bindings load `libxkbcommon-x11.so.0` (or `libxkbcommon-x11.so`) via `dlopen` and panic (on
//! older winit) or fail late after updater startup if neither library can be loaded. Checking up
//! front lets River report an actionable error via stderr and desktop notifications, release its
//! single-instance lock, and exit cleanly without counting a failed self-update start.

use std::ffi::{CStr, c_void};
use std::sync::{Mutex, MutexGuard};

/// Library names probed by `xkbcommon-dl`'s `xkbcommon_x11_option()`, in the same order.
const XKB_X11_LIBRARIES: &[&CStr] = &[c"libxkbcommon-x11.so.0", c"libxkbcommon-x11.so"];

/// Symbols `xkbcommon-dl`'s `XkbCommonX11::open` resolves from `libxkbcommon-x11`.
const XKB_X11_SYMBOLS: &[&CStr] = &[
    c"xkb_x11_setup_xkb_extension",
    c"xkb_x11_get_core_keyboard_device_id",
    c"xkb_x11_keymap_new_from_device",
    c"xkb_x11_state_new_from_device",
];

/// Dedicated token proving `DL_LOCK` (not an arbitrary `Mutex<()>`) is held.
struct DlLock;

/// Serialises `dlopen`/`dlsym`/`dlerror` calls (cheap: runs at most once at startup, and keeps
/// parallel unit tests free of `dlerror` races on any libc where `dlerror` is not thread-local).
static DL_LOCK: Mutex<DlLock> = Mutex::new(DlLock);

/// RAII wrapper around a non-null `dlopen` handle so it is always closed on exit.
struct DlHandle(*mut c_void);

impl Drop for DlHandle {
    fn drop(&mut self) {
        // SAFETY: `self.0` was returned non-null by `libc::dlopen` and has not been closed yet.
        unsafe {
            let _ = libc::dlclose(self.0);
        }
    }
}

/// Verify that `libxkbcommon-x11` can be loaded when winit will use the X11 backend.
///
/// Returns `Ok(())` on Wayland, when no display is configured (letting Rune report the normal
/// missing-display error), or when `libxkbcommon-x11` loads with all required symbols.
pub fn check() -> Result<(), String> {
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let wayland_socket = std::env::var("WAYLAND_SOCKET").ok();
    let display = std::env::var("DISPLAY").ok();
    if !needs_x11_xkb(
        wayland_display.as_deref(),
        wayland_socket.as_deref(),
        display.as_deref(),
    ) {
        return Ok(());
    }
    probe_libraries(XKB_X11_LIBRARIES, XKB_X11_SYMBOLS).map_err(|detail| format_error(&detail))
}

/// Matches winit's Unix backend selection (`winit::platform_impl::linux::EventLoop::new`):
/// Wayland wins whenever `WAYLAND_DISPLAY` or `WAYLAND_SOCKET` is non-empty; otherwise X11 is
/// chosen when `DISPLAY` is non-empty.
fn needs_x11_xkb(
    wayland_display: Option<&str>,
    wayland_socket: Option<&str>,
    display: Option<&str>,
) -> bool {
    let has_wayland = wayland_display.is_some_and(|v| !v.is_empty())
        || wayland_socket.is_some_and(|v| !v.is_empty());
    let has_x11 = display.is_some_and(|v| !v.is_empty());
    !has_wayland && has_x11
}

fn format_error(detail: &str) -> String {
    let detail = if detail.trim().is_empty() {
        "library not found"
    } else {
        detail.trim()
    };
    format!(
        "cannot start on X11: libxkbcommon-x11.so.0 could not be loaded ({detail}). \
         Install it with your package manager: libxkbcommon-x11-0 (Debian, Ubuntu) or \
         libxkbcommon-x11 (Fedora, Arch)."
    )
}

/// Try each candidate shared library in `libraries` until one loads and exposes every symbol in
/// `symbols`. Returns the first candidate's error message if none succeed.
fn probe_libraries(libraries: &[&CStr], symbols: &[&CStr]) -> Result<(), String> {
    let lock = DL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut first_error: Option<String> = None;

    for lib in libraries {
        match probe_one(lib, symbols, &lock) {
            Ok(()) => return Ok(()),
            Err(err) => {
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }

    Err(first_error.unwrap_or_else(|| "library not found".to_owned()))
}

fn probe_one(lib: &CStr, symbols: &[&CStr], lock: &MutexGuard<'_, DlLock>) -> Result<(), String> {
    // SAFETY: `lib` is a valid NUL-terminated C string; `lock` proves `DL_LOCK` is held across
    // `dlerror`, `dlopen`, and `dlsym`.
    let handle = unsafe {
        let _ = libc::dlerror();
        let raw = libc::dlopen(lib.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
        if raw.is_null() {
            return Err(last_dlerror(lock).unwrap_or_else(|| "library not found".to_owned()));
        }
        DlHandle(raw)
    };

    for sym in symbols {
        // SAFETY: `handle.0` is an open `dlopen` handle, `sym` is NUL-terminated, and `lock` is held.
        let ptr = unsafe {
            let _ = libc::dlerror();
            libc::dlsym(handle.0, sym.as_ptr())
        };
        if ptr.is_null() {
            // SAFETY: `lock` is held and `dlsym` just returned null.
            let err = unsafe { last_dlerror(lock) }
                .unwrap_or_else(|| format!("missing symbol {}", sym.to_string_lossy()));
            return Err(err);
        }
    }

    Ok(())
}

/// SAFETY: Caller must call immediately after a failing `dlopen`/`dlsym` while holding `DL_LOCK`
/// (enforced by `_lock`).
unsafe fn last_dlerror(_lock: &MutexGuard<'_, DlLock>) -> Option<String> {
    let ptr = unsafe { libc::dlerror() };
    if ptr.is_null() {
        None
    } else {
        Some(
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{XKB_X11_LIBRARIES, XKB_X11_SYMBOLS, format_error, needs_x11_xkb, probe_libraries};

    #[test]
    fn backend_selection_matches_winit() {
        // Pure X11 session.
        assert!(needs_x11_xkb(None, None, Some(":0")));
        assert!(needs_x11_xkb(Some(""), Some(""), Some(":99")));

        // Wayland wins even when XWayland sets DISPLAY.
        assert!(!needs_x11_xkb(Some("wayland-0"), None, Some(":0")));
        assert!(!needs_x11_xkb(None, Some("3"), Some(":0")));
        assert!(!needs_x11_xkb(Some(""), Some("3"), Some(":0")));
        assert!(!needs_x11_xkb(Some("wayland-0"), None, None));

        // No display at all: let Rune report the standard missing-display error.
        assert!(!needs_x11_xkb(None, None, None));
        assert!(!needs_x11_xkb(None, None, Some("")));
    }

    #[test]
    fn probe_reports_error_when_libraries_do_not_exist() {
        let err = probe_libraries(
            &[
                c"libnonexistent_river_xkb_test_0.so.0",
                c"libnonexistent_river_xkb_test_1.so",
            ],
            XKB_X11_SYMBOLS,
        )
        .expect_err("nonexistent libraries must fail probe");
        assert!(
            err.contains("libnonexistent_river_xkb_test_0.so.0"),
            "error should report the primary SONAME failure: {err}"
        );
        assert_eq!(
            probe_libraries(&[], XKB_X11_SYMBOLS).unwrap_err(),
            "library not found"
        );
    }

    #[test]
    fn host_libxkbcommon_x11_exposes_all_required_symbols_when_installed() {
        // When the host has libxkbcommon-x11 installed, verify all 4 symbol names in
        // XKB_X11_SYMBOLS resolve cleanly (catching typos in symbols[1..]).
        if probe_libraries(XKB_X11_LIBRARIES, &[]).is_ok() {
            probe_libraries(XKB_X11_LIBRARIES, XKB_X11_SYMBOLS)
                .expect("installed libxkbcommon-x11 must expose all XKB_X11_SYMBOLS");
        }
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn probe_succeeds_on_valid_library_and_fallback_and_checks_all_symbols() {
        // Non-vacuous positive path: libc.so.6 exports strlen on glibc Linux.
        probe_libraries(&[c"libc.so.6"], &[c"strlen"])
            .expect("valid library and symbol must pass probe");

        // Candidate fallback: first candidate missing, second candidate succeeds.
        probe_libraries(
            &[c"libnonexistent_river_xkb_test_0.so.0", c"libc.so.6"],
            &[c"strlen"],
        )
        .expect("probe must fall back to subsequent candidates when the first fails");

        // First symbol missing.
        let err_first = probe_libraries(&[c"libc.so.6"], XKB_X11_SYMBOLS)
            .expect_err("library without xkb_x11 symbols must fail probe");
        assert!(
            err_first.contains("xkb_x11_setup_xkb_extension"),
            "error should identify the missing first symbol: {err_first}"
        );

        // Non-first symbol missing: proves the symbol loop checks past index 0.
        let err_later = probe_libraries(
            &[c"libc.so.6"],
            &[c"strlen", c"xkb_x11_setup_xkb_extension"],
        )
        .expect_err("missing non-first symbol must fail probe");
        assert!(
            err_later.contains("xkb_x11_setup_xkb_extension"),
            "error should identify the missing non-first symbol: {err_later}"
        );
    }

    #[test]
    fn formatted_error_names_library_and_distro_packages() {
        let msg = format_error("cannot open shared object file: No such file or directory");
        assert!(msg.contains("libxkbcommon-x11.so.0"), "{msg}");
        assert!(msg.contains("libxkbcommon-x11-0"), "{msg}");
        assert!(msg.contains("libxkbcommon-x11 (Fedora, Arch)"), "{msg}");
        assert!(msg.contains("cannot open shared object file"), "{msg}");

        let empty = format_error("   ");
        assert!(empty.contains("library not found"), "{empty}");
    }
}
