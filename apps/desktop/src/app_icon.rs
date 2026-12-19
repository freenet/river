//! The dolphin in the title bar of each River window, on the taskbar and in Alt+Tab on Windows.
//!
//! Explorer, the taskbar button and the tray already showed it, from the icon `build.rs` embeds
//! in `river.exe`, but a window gets an icon only when its maker asks for one, so the title bar
//! showed Windows' generic one. Rune gives each window it opens the icon named here. macOS takes
//! the icon from the `.app` bundle and Linux from the `.desktop` entry, so neither changes.

/// The name id of `packaging/icons/river.ico` among `river.exe`'s resources (`build.rs`).
/// Windows loads it at the size each place draws (32 px in the title bar, 128 px for the taskbar
/// and Alt+Tab, scaled for the display), from the bitmaps in the `.ico`.
#[cfg_attr(not(windows), allow(dead_code))]
pub const RESOURCE_ID: u16 = 1;

/// Every window opened after this shows River's icon. Call it before the first `rune::run*`.
pub fn set() {
    #[cfg(windows)]
    rune::set_app_icon_resource(RESOURCE_ID);
}

#[cfg(test)]
mod tests {
    use super::RESOURCE_ID;

    /// Code in `src`, with comment lines blanked so a mention in prose never counts as a call.
    fn code(src: &str) -> String {
        src.replace("\r\n", "\n")
            .lines()
            .map(|l| {
                if l.trim_start().starts_with("//") {
                    ""
                } else {
                    l
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The id Rune loads is the id `build.rs` gives the icon. A different id, or the icon left
    /// out, loads nothing and the title bar falls back to the generic icon.
    #[test]
    fn build_rs_embeds_river_ico_under_the_id_rune_loads() {
        let build = code(include_str!("../build.rs"));
        let call = format!("set_icon_with_id(\"packaging/icons/river.ico\", \"{RESOURCE_ID}\")");
        assert!(build.contains(&call), "build.rs must call {call}");
        assert!(
            !build.contains(".set_icon("),
            "only one icon, under the explicit id"
        );
    }

    /// Rune reads the icon when it creates a window, so the icon is named before every window
    /// River opens: the self-install screen, the uninstall prompt and the app itself. It is set
    /// on Windows, and only there.
    #[test]
    fn main_names_the_icon_before_any_window() {
        let main = code(include_str!("main.rs"));
        let set = main
            .find("    app_icon::set();")
            .expect("main calls app_icon::set()");
        for window in [
            "winstall::uninstall_command()",
            "winstall::maybe_offer()",
            "river_app::headless_app().run()",
            "rune::run_windows_with(",
        ] {
            let at = main
                .find(window)
                .unwrap_or_else(|| panic!("{window} in main.rs"));
            assert!(set < at, "app_icon::set() must come before {window}");
        }
        let module = code(include_str!("app_icon.rs"));
        let body = &module[module.find("pub fn set()").unwrap()..];
        let body = &body[..body.find("\n}").unwrap()];
        assert!(
            body.contains("#[cfg(windows)]")
                && body.contains("rune::set_app_icon_resource(RESOURCE_ID);"),
            "set() names the resource on Windows only: {body}"
        );
    }

    /// Rune asks Windows for the icon at 32 and 128 px and wants plain bitmaps up to 128 px (a
    /// PNG-compressed image goes through WIC on the UI thread). `generate-icons.sh` writes those;
    /// this keeps a regenerated `.ico` from dropping them.
    #[test]
    fn river_ico_has_bitmaps_at_the_sizes_rune_loads() {
        let ico = include_bytes!("../packaging/icons/river.ico");
        let u16_at = |i: usize| u16::from_le_bytes([ico[i], ico[i + 1]]);
        let u32_at = |i: usize| u32::from_le_bytes([ico[i], ico[i + 1], ico[i + 2], ico[i + 3]]);
        assert_eq!((u16_at(0), u16_at(2)), (0, 1), "an .ico header");
        let entries: Vec<(u32, bool)> = (0..usize::from(u16_at(4)))
            .map(|n| {
                let e = 6 + 16 * n;
                let px = if ico[e] == 0 { 256 } else { u32::from(ico[e]) };
                let offset = u32_at(e + 12) as usize;
                (px, ico[offset..].starts_with(b"\x89PNG"))
            })
            .collect();
        for px in [32, 128] {
            assert!(
                entries.contains(&(px, false)),
                "river.ico needs a {px} px bitmap: {entries:?}"
            );
        }
    }
}
