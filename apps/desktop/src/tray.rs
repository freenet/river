//! The tray (status bar) icon: "Open River" and "Quit" in its menu, a click to show the window.
//!
//! Linux uses the StatusNotifierItem protocol (`ksni`), which KDE, Xfce, Cinnamon, MATE and
//! GNOME with its AppIndicator extension all speak. A desktop without it has no tray, which
//! [`start`] reports, and River then quits when its window closes. Windows and macOS use
//! `tray-icon`, which must be made on the thread that runs the window system's events, so
//! [`start`] is called from the app's init there. Both draw the unread count on the icon (dimmed
//! while do not disturb is on), say it and the connection in the tooltip, toggle the window on a
//! left click, and build the menu from [`menu_model`].

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(any(test, not(target_os = "macos")))]
use std::time::{Duration, Instant};

use river_app::RiverApp;
use river_app::chat::node_status::Connection;
use river_app::notify::TrayMenu;
use rune::AppHandle;

const TOOLTIP: &str = "River";
const LOGO: &[u8] = include_bytes!("../packaging/icons/river.png");
/// The icon's side in pixels: trays draw it at 16 to 32.
const SIDE: usize = 64;

/// The logo shrunk to [`SIDE`] pixels square, as RGBA bytes. `None` if the PNG is not 8-bit RGBA
/// with a side [`SIDE`] divides.
fn icon_rgba() -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(LOGO));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba
        || info.bit_depth != png::BitDepth::Eight
        || info.width != info.height
    {
        return None;
    }
    shrink(&buf[..info.buffer_size()], info.width as usize, SIDE)
}

/// Average `from`-pixel-square RGBA into `to` pixels square, weighting colour by alpha so a
/// transparent edge does not darken it.
fn shrink(rgba: &[u8], from: usize, to: usize) -> Option<Vec<u8>> {
    if to == 0 || !from.is_multiple_of(to) || rgba.len() != from * from * 4 {
        return None;
    }
    let k = from / to;
    let mut out = Vec::with_capacity(to * to * 4);
    for y in 0..to {
        for x in 0..to {
            let (mut r, mut g, mut b, mut a) = (0u32, 0u32, 0u32, 0u32);
            for dy in 0..k {
                for dx in 0..k {
                    let i = ((y * k + dy) * from + x * k + dx) * 4;
                    let alpha = u32::from(rgba[i + 3]);
                    r += u32::from(rgba[i]) * alpha;
                    g += u32::from(rgba[i + 1]) * alpha;
                    b += u32::from(rgba[i + 2]) * alpha;
                    a += alpha;
                }
            }
            match r.checked_div(a) {
                // Nothing drawn in this block.
                None => out.extend_from_slice(&[0, 0, 0, 0]),
                Some(r) => out.extend_from_slice(&[
                    r as u8,
                    (g / a) as u8,
                    (b / a) as u8,
                    (a / (k * k) as u32) as u8,
                ]),
            }
        }
    }
    Some(out)
}

/// What the tray shows: the unread count the window title and the Dock or taskbar badge show
/// (it comes from the same `Notifier::set_unread` call), how the connection to the node
/// stands, and what the menu lists besides.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct View {
    pub unread: usize,
    pub connection: Option<Connection>,
    pub menu: TrayMenu,
}

/// What choosing a menu item does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Open,
    /// Show the window with this room (by key) open.
    OpenRoom(String),
    /// Show the window with the first thread that has unread direct messages open.
    OpenDms,
    MarkAllRead,
    ToggleDnd,
    ToggleLogin,
    /// Restart into the downloaded update.
    Update,
    Quit,
}

impl Action {
    /// The item's id on Windows and macOS: the same for the same action however often the menu
    /// is rebuilt, so a click on an item of an older menu still means what it did.
    #[cfg(any(test, windows, target_os = "macos"))]
    fn id(&self) -> String {
        match self {
            Action::Open => "open".into(),
            Action::OpenRoom(key) => format!("room:{key}"),
            Action::OpenDms => "dms".into(),
            Action::MarkAllRead => "mark-all-read".into(),
            Action::ToggleDnd => "dnd".into(),
            Action::ToggleLogin => "login".into(),
            Action::Update => "update".into(),
            Action::Quit => "quit".into(),
        }
    }

    #[cfg(any(test, windows, target_os = "macos"))]
    fn from_id(id: &str) -> Option<Action> {
        Some(match id {
            "open" => Action::Open,
            "dms" => Action::OpenDms,
            "mark-all-read" => Action::MarkAllRead,
            "dnd" => Action::ToggleDnd,
            "login" => Action::ToggleLogin,
            "update" => Action::Update,
            "quit" => Action::Quit,
            other => Action::OpenRoom(other.strip_prefix("room:")?.to_owned()),
        })
    }
}

/// One line of the tray menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// Text that does nothing when chosen.
    Status(String),
    Item {
        label: String,
        action: Action,
        /// `Some` for an item with a tick.
        checked: Option<bool>,
    },
    Separator,
}

/// The longest room name the menu shows before cutting it, in characters.
const ROOM_NAME_CHARS: usize = 40;

fn shortened(name: &str) -> String {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.chars().count() <= ROOM_NAME_CHARS {
        return name;
    }
    let cut: String = name.chars().take(ROOM_NAME_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

/// The menu, top to bottom: the connection; the rooms with unread messages and Mark all as read
/// (when there are any); Open River, Do not disturb, Start River when I log in (where the shell
/// has it), Update available (when one is ready); Quit.
pub fn menu_model(view: &View) -> Vec<Entry> {
    let item = |label: &str, action: Action, checked: Option<bool>| Entry::Item {
        label: label.to_owned(),
        action,
        checked,
    };
    let m = &view.menu;
    let mut out = vec![Entry::Status(
        view.connection
            .map_or("Connecting", Connection::text)
            .to_owned(),
    )];
    if !m.unread_rooms.is_empty() || m.dm_unread > 0 {
        for r in &m.unread_rooms {
            out.push(item(
                &format!("{} ({})", shortened(&r.name), r.count),
                Action::OpenRoom(r.key.clone()),
                None,
            ));
        }
        if m.dm_unread > 0 {
            out.push(item(
                &format!("Direct messages ({})", m.dm_unread),
                Action::OpenDms,
                None,
            ));
        }
        out.push(item("Mark all as read", Action::MarkAllRead, None));
    }
    out.push(Entry::Separator);
    out.push(item("Open River", Action::Open, None));
    if m.dnd && !m.dnd_switch {
        // Only the daily schedule has it on: there is nothing here to untick.
        out.push(Entry::Status("Do Not Disturb (scheduled)".into()));
    } else {
        out.push(item(
            "Do Not Disturb",
            Action::ToggleDnd,
            Some(m.dnd_switch),
        ));
    }
    if let Some(on) = m.start_at_login {
        out.push(item(
            "Start River when I log in",
            Action::ToggleLogin,
            Some(on),
        ));
    }
    if m.update_ready {
        out.push(item("Update available - restart", Action::Update, None));
    }
    out.push(Entry::Separator);
    out.push(item("Quit", Action::Quit, None));
    out
}

/// Do what a chosen item says. Never blocks: the app's work runs on its UI thread.
fn run(handle: &AppHandle<RiverApp>, action: Action, token: Option<String>) {
    match action {
        Action::Open => show_from_tray(handle, token),
        Action::OpenRoom(key) => {
            // As a click on a notification does: a room that is gone just shows the window.
            handle.update(move |app, _| {
                app.open_message(&key, "");
            });
            show_from_tray(handle, token);
        }
        Action::OpenDms => {
            handle.update(|app, _| {
                app.tray_open_direct_messages();
            });
            show_from_tray(handle, token);
        }
        Action::MarkAllRead => handle.update(|app, _| app.tray_mark_all_read()),
        Action::ToggleDnd => handle.update(|app, _| {
            app.tray_toggle_dnd();
            app.resend_tray_menu();
        }),
        Action::ToggleLogin => handle.update(|app, _| {
            app.tray_toggle_start_at_login();
            app.resend_tray_menu();
        }),
        Action::Update => {
            // A restart that would lose something asks first, in the window.
            show_from_tray(handle, token);
            handle.update(|app, _| app.tray_restart_to_update());
        }
        Action::Quit => {
            cancel_wayland_remap();
            handle.quit();
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn show_from_tray(handle: &AppHandle<RiverApp>, _token: Option<String>) {
    handle.open();
}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn cancel_wayland_remap() {}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn show_seq_advance() -> u64 {
    0
}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn show_seq_is(_seq: u64) -> bool {
    true
}

/// Cancel any pending Wayland remap and open/activate the window from inside a UI-thread
/// `handle.update(...)` turn so `open`/`activate` cannot interleave between
/// `trigger_wayland_remap`'s Turn 1 `SHOW_SEQ` check and `window.hide()`.
///
/// Captures the updated sequence number on the caller thread and skips the open/activate if a
/// newer tray click or open request superseded it before this update drained on the UI thread.
pub(crate) fn open_serialized(handle: &AppHandle<RiverApp>, token: Option<String>) {
    let seq = show_seq_advance();
    let window = handle.clone();
    handle.update(move |_, _| {
        if !show_seq_is(seq) {
            return;
        }
        match token.filter(|t| !t.is_empty()) {
            Some(token) => window.activate(token),
            None => window.open(),
        }
        crate::keep_floating::after_show();
    });
}

/// The tooltip: "River", with the count when there is one and the connection state, in the
/// words of the node status dialog, when it is not live.
pub fn tooltip(view: &View) -> String {
    let mut text = String::from(TOOLTIP);
    match view.unread {
        0 => {}
        n => text.push_str(&format!(": {n} unread")),
    }
    // Example rooms and a live link need no remark; everything else is a state worth saying.
    if let Some(c) = view.connection
        && !matches!(c, Connection::Connected | Connection::Example)
    {
        text.push_str(&format!(" ({})", c.text()));
    }
    text
}

#[cfg(any(test, not(target_os = "macos")))]
/// What the tray does with a left click.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle {
    Show,
    Hide,
}

#[cfg(any(test, not(target_os = "macos")))]
/// A click hides the window (to the tray, as closing it does) when it is on screen and in
/// front, and shows it otherwise: hidden, minimised, or behind another window.
pub fn toggle_action(visible: bool, in_front: bool) -> Toggle {
    if visible && in_front {
        Toggle::Hide
    } else {
        Toggle::Show
    }
}

/// The text in the badge: the count up to 9, then "9+". Nothing for 0.
fn badge_text(count: usize) -> Option<&'static str> {
    const DIGITS: [&str; 9] = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
    match count {
        0 => None,
        1..=9 => Some(DIGITS[count - 1]),
        _ => Some("9+"),
    }
}

/// A 3 by 5 glyph, one bit per pixel, rows top to bottom, the leftmost pixel the highest bit.
fn glyph(c: char) -> [u8; 5] {
    match c {
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        '2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        '3' => [0b111, 0b001, 0b111, 0b001, 0b111],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        '6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b001, 0b001, 0b001],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        '+' => [0b000, 0b010, 0b111, 0b010, 0b000],
        _ => [0; 5],
    }
}

/// The badge's red, and the digits' white.
const BADGE_RED: [u8; 3] = [211, 47, 47];
/// The badge's height in pixels, and so its radius times two. It sits in the lower right.
const BADGE_H: f32 = 34.0;
/// Each font pixel is this many icon pixels, so a digit is 15 by 25.
const GLYPH_SCALE: usize = 5;
/// The icon pixels between two glyphs.
const GLYPH_GAP: usize = 3;

/// `plain` (the logo, [`SIDE`] pixels square RGBA) with the count in a red badge in its lower
/// right corner: the digit, or "9+" from 10 on. 0 is the plain logo, unchanged. Nothing else
/// marks the icon: only what notifies is counted.
fn badged(plain: &[u8], count: usize) -> Vec<u8> {
    let mut out = plain.to_vec();
    let Some(text) = badge_text(count) else {
        return out;
    };
    let r = BADGE_H / 2.0;
    let side = SIDE as f32;
    let (cy, right) = (side - r - 0.5, side - 0.5);
    let glyph_w = |n: usize| n * 3 * GLYPH_SCALE + n.saturating_sub(1) * GLYPH_GAP;
    let text_w = glyph_w(text.len());
    // A single digit sits in a circle; two glyphs in a pill as wide as they need.
    let left = if text.len() == 1 {
        right - BADGE_H
    } else {
        right - (text_w + 2 * (GLYPH_SCALE + GLYPH_GAP)) as f32
    };
    let (seg_a, seg_b) = (left + r, right - r);
    let mid = (left + right) / 2.0;
    let origin_x = (mid - text_w as f32 / 2.0).round() as usize;
    let origin_y = (cy - (5 * GLYPH_SCALE) as f32 / 2.0).round() as usize;
    for y in 0..SIDE {
        for x in 0..SIDE {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            // Distance from the pill's centre line, less its radius: negative inside.
            let dx = px.clamp(seg_a, seg_b) - px;
            let dist = (dx * dx + (py - cy) * (py - cy)).sqrt() - r;
            let cover = (0.5 - dist).clamp(0.0, 1.0);
            if cover == 0.0 {
                continue;
            }
            let i = (y * SIDE + x) * 4;
            let base_a = f32::from(out[i + 3]) / 255.0;
            let a = cover + base_a * (1.0 - cover);
            for k in 0..3 {
                let base = f32::from(out[i + k]) * base_a * (1.0 - cover);
                out[i + k] = ((f32::from(BADGE_RED[k]) * cover + base) / a).round() as u8;
            }
            out[i + 3] = (a * 255.0).round() as u8;
        }
    }
    for (n, c) in text.chars().enumerate() {
        let gx = origin_x + n * (3 * GLYPH_SCALE + GLYPH_GAP);
        for (row, bits) in glyph(c).into_iter().enumerate() {
            for col in 0..3 {
                if bits & (0b100 >> col) == 0 {
                    continue;
                }
                for dy in 0..GLYPH_SCALE {
                    for dx in 0..GLYPH_SCALE {
                        let (x, y) = (
                            gx + col * GLYPH_SCALE + dx,
                            origin_y + row * GLYPH_SCALE + dy,
                        );
                        if x < SIDE && y < SIDE {
                            let i = (y * SIDE + x) * 4;
                            out[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                        }
                    }
                }
            }
        }
    }
    out
}

/// How much of its opacity the logo keeps while do not disturb is on.
const DIMMED_ALPHA: f32 = 0.4;

/// `plain` with its opacity reduced to [`DIMMED_ALPHA`], colours unchanged.
fn dimmed(plain: &[u8]) -> Vec<u8> {
    let mut out = plain.to_vec();
    for px in out.as_chunks_mut::<4>().0 {
        px[3] = (f32::from(px[3]) * DIMMED_ALPHA).round() as u8;
    }
    out
}

/// The icon for `view`: the logo, dimmed while do not disturb is on, with the unread count in
/// its badge (drawn after dimming, so the count stays fully visible).
fn icon_for(plain: &[u8], view: &View) -> Vec<u8> {
    if view.menu.dnd {
        badged(&dimmed(plain), view.unread)
    } else {
        badged(plain, view.unread)
    }
}

/// The view the tray last showed, so it redraws only on a change. Cloned handles share it.
#[derive(Clone, Default)]
pub struct Tracker(std::sync::Arc<std::sync::Mutex<View>>);

impl Tracker {
    /// Fold a change in; the new view if anything changed, which is when the tray redraws.
    fn change(&self, f: impl FnOnce(&mut View)) -> Option<View> {
        let mut view = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let before = view.clone();
        f(&mut view);
        (*view != before).then(|| view.clone())
    }

    /// The unread count, from `Notifier::set_unread` on the UI thread.
    pub fn set_unread(&self, total: usize) {
        if let Some(view) = self.change(|v| v.unread = total) {
            refresh(view);
        }
    }

    /// The connection state, from `Notifier::set_connection` on the UI thread.
    pub fn set_connection(&self, connection: Connection) {
        if let Some(view) = self.change(|v| v.connection = Some(connection)) {
            refresh(view);
        }
    }

    /// Fold a new menu in: the view to draw. `forced` draws even if nothing changed, for after a
    /// check item was chosen (the menu may have flipped its own tick, and the choice may not
    /// have taken).
    fn apply_menu(&self, menu: TrayMenu, forced: bool) -> Option<View> {
        let changed = self.change(|v| v.menu = menu);
        match changed {
            Some(view) => Some(view),
            None if forced => Some(self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()),
            None => None,
        }
    }

    /// What the menu lists, from `Notifier::set_menu` on the UI thread.
    pub fn set_menu(&self, menu: TrayMenu) {
        if let Some(view) = self.apply_menu(menu, false) {
            refresh(view);
        }
    }

    /// [`Tracker::set_menu`], drawn even if nothing changed.
    pub fn set_menu_forced(&self, menu: TrayMenu) {
        if let Some(view) = self.apply_menu(menu, true) {
            refresh(view);
        }
    }

    #[cfg(test)]
    pub(crate) fn view(&self) -> View {
        self.0.lock().unwrap().clone()
    }
}

#[cfg(any(test, not(target_os = "macos")))]
/// How soon after the window lost focus a click on the icon still finds it in front. Pressing
/// a tray icon takes focus from the window on Windows and on some Linux panels before the
/// click arrives. Where focus is never reported at all, a window the tray (or the start)
/// showed counts as in front until the first focus event, so a click hides it. macOS has no
/// click toggle: its click opens the menu.
// Accepted edge: a window that is visible behind another app, and lost focus less than this long
// before the click, is hidden by that click instead of brought forward; the next click shows it.
const CLICK_GRACE: Duration = Duration::from_millis(500);

#[cfg(any(test, not(target_os = "macos")))]
/// The window, as the toggle drives it.
trait Window {
    fn visible(&self) -> bool;
    /// Hide it without running the close policy: closing quits when "closing hides to the
    /// tray" is off, and shows the first-time notice.
    fn hide(&self);
    fn open(&self);
    fn activate(&self, token: String);
}

#[cfg(any(test, not(target_os = "macos")))]
impl Window for AppHandle<RiverApp> {
    fn visible(&self) -> bool {
        self.is_visible()
    }
    fn hide(&self) {
        crate::keep_floating::before_hide();
        AppHandle::hide(self);
    }
    fn open(&self) {
        AppHandle::open(self);
        crate::keep_floating::after_show();
    }
    fn activate(&self, token: String) {
        AppHandle::activate(self, token);
        crate::keep_floating::after_show();
    }
}

#[cfg(any(test, not(target_os = "macos")))]
fn open_with(window: &impl Window, token: Option<String>) {
    match token.filter(|t| !t.is_empty()) {
        Some(token) => window.activate(token),
        None => window.open(),
    }
}

#[cfg(any(test, not(target_os = "macos")))]
/// Decide and act on a click, on the UI thread, where the app knows about focus.
fn apply_toggle(
    app: &mut RiverApp,
    window: &impl Window,
    now: Instant,
    token: Option<String>,
) -> Toggle {
    let action = toggle_action(window.visible(), app.recently_in_front(now, CLICK_GRACE));
    match action {
        Toggle::Hide => {
            window.hide();
            app.hidden_by_tray();
        }
        Toggle::Show => {
            open_with(window, token);
            app.shown_by_tray();
        }
    }
    action
}

// macOS has no click toggle (its click opens the menu), so nothing calls this there.
#[cfg(windows)]
/// A click on the icon: hide the window if it is showing and in front, else show it.
fn toggle(handle: &AppHandle<RiverApp>, token: Option<String>) {
    let window = handle.clone();
    handle.update(move |app, _| {
        apply_toggle(app, &window, Instant::now(), token);
    });
}

/// How long a Wayland tray activation gets to focus an already-mapped window before the fallback
/// focuses it through the compositor's IPC (Hyprland, sway) or else unmaps and recreates it on the
/// active workspace. Compositors that honor `xdg_activation_v1`
/// (KDE, GNOME, Hyprland with `focus_on_activate = true`) focus within a few milliseconds; those
/// that ignore it or mark the window urgent instead (Hyprland's default, or bars without
/// `ProvideXdgActivationToken`, or a token arriving after `Activate` on `ksni`'s single-threaded
/// `async-io` executor) leave the window unfocused on its old workspace.
#[cfg(all(unix, not(target_os = "macos")))]
const WAYLAND_ACTIVATE_FALLBACK: Duration = Duration::from_millis(250);

/// Best-effort match for vendored winit 0.30's Wayland selection (`env::var("WAYLAND_DISPLAY")`
/// or `env::var("WAYLAND_SOCKET")` valid UTF-8 and non-empty; `WINIT_UNIX_BACKEND` was removed
/// in winit 0.29 and Rune does not read it). `AppHandle` does not expose the active event-loop
/// backend; a false positive on X11 fallback is harmless because X11 focus cancels Turn 1.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn is_wayland_env(wayland_display: Option<&str>, wayland_socket: Option<&str>) -> bool {
    wayland_display.is_some_and(|v| !v.is_empty()) || wayland_socket.is_some_and(|v| !v.is_empty())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn is_wayland() -> bool {
    is_wayland_env(
        std::env::var("WAYLAND_DISPLAY").ok().as_deref(),
        std::env::var("WAYLAND_SOCKET").ok().as_deref(),
    )
}

/// Whether a tray "show" needs the Wayland hide-and-reopen fallback if activation fails to focus.
/// A hidden window already maps a fresh `xdg_toplevel` on the active workspace. Because Wayland
/// does not report which workspace a toplevel occupies, this also covers an already-mapped
/// unfocused window on the current workspace if the compositor ignores activation.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn needs_wayland_remap_fallback(is_wayland: bool, visible: bool, in_front: bool) -> bool {
    is_wayland && visible && !in_front
}

/// First UI-thread turn of the Wayland remap fallback: if nothing newer happened and the window
/// never gained OS focus since activation was requested, hide (unmap) it so the next turn can map
/// a fresh toplevel on the active workspace.
///
/// Checks `app.is_focused()` rather than `app.window_in_front()` so a window opened with
/// `focus_known == false` does not self-cancel after `shown_by_tray()` sets `window_shown = true`.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn finish_wayland_remap_turn1(
    app: &RiverApp,
    window: &impl Window,
    current_seq: u64,
    armed_seq: u64,
    armed_focus_gen: u64,
) -> bool {
    if !wayland_focus_still_missing(app, window, current_seq, armed_seq, armed_focus_gen) {
        return false;
    }
    window.hide();
    true
}

/// Whether the activation a tray "show" asked for has still not focused the window: nothing
/// newer happened, the window is still shown, and it has neither gained focus since nor got it
/// now. The fallback acts only then, by the compositor's focus command or by Turn 1's unmap.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn wayland_focus_still_missing(
    app: &RiverApp,
    window: &impl Window,
    current_seq: u64,
    armed_seq: u64,
    armed_focus_gen: u64,
) -> bool {
    current_seq == armed_seq
        && app.focus_generation() == armed_focus_gen
        && window.visible()
        && !app.is_focused()
}

/// Second UI-thread turn of the Wayland remap fallback: runs on the drain after `hide()` unmapped
/// the old toplevel, opening a fresh window on the active workspace.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn finish_wayland_remap_turn2(
    app: &mut RiverApp,
    window: &impl Window,
    current_seq: u64,
    armed_seq: u64,
) -> bool {
    if current_seq != armed_seq {
        return false;
    }
    window.open();
    app.shown_by_tray();
    true
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
struct PendingRemap<T> {
    deadline: Instant,
    payload: T,
    seq: u64,
}

/// Single-slot deadline slot for the Wayland remap fallback: parks on a condvar at zero CPU when
/// empty, replaces older deadlines in place, and rechecks `seq_source` under the lock so a
/// concurrent cancel/supersede can never be overwritten by a stale arm.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
struct RemapSlot<T> {
    pending: std::sync::Mutex<Option<PendingRemap<T>>>,
    wake: std::sync::Condvar,
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
impl<T> RemapSlot<T> {
    fn new() -> Self {
        RemapSlot {
            pending: std::sync::Mutex::new(None),
            wake: std::sync::Condvar::new(),
        }
    }

    fn arm(&self, seq_source: &AtomicU64, seq: u64, deadline: Instant, payload: T) -> bool {
        let mut slot = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if seq_source.load(Ordering::Acquire) != seq {
            return false;
        }
        *slot = Some(PendingRemap {
            deadline,
            payload,
            seq,
        });
        drop(slot);
        self.wake.notify_one();
        true
    }

    fn clear(&self) {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.wake.notify_one();
    }

    fn take_due(&self) -> (u64, T) {
        let mut slot = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match slot.as_ref() {
                None => {
                    slot = self.wake.wait(slot).unwrap_or_else(|e| e.into_inner());
                }
                Some(p) => {
                    let now = Instant::now();
                    if now >= p.deadline {
                        let due = slot.take().expect("checked Some");
                        return (due.seq, due.payload);
                    }
                    let wait = p.deadline.saturating_duration_since(now);
                    let (guard, _) = self
                        .wake
                        .wait_timeout(slot, wait)
                        .unwrap_or_else(|e| e.into_inner());
                    slot = guard;
                }
            }
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
static SHOW_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(all(unix, not(target_os = "macos")))]
type AppRemapSlot = RemapSlot<(AppHandle<RiverApp>, u64)>;

#[cfg(all(unix, not(target_os = "macos")))]
static REMAP_TIMER: std::sync::Mutex<Option<std::sync::Arc<AppRemapSlot>>> =
    std::sync::Mutex::new(None);

#[cfg(all(unix, not(target_os = "macos")))]
fn next_show_seq() -> u64 {
    let seq = SHOW_SEQ.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    clear_pending_wayland_remap();
    seq
}

/// Cancel any pending Wayland remap fallback (called on quit and close-to-tray; notification
/// opens, single-instance activations, and `watcher_offline` advance the same sequence via
/// [`show_seq_advance`] and [`open_serialized`]).
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn cancel_wayland_remap() {
    let _ = next_show_seq();
}

/// Advance the tray/open sequence and clear any pending Wayland remap, returning the sequence
/// token so a UI-thread `handle.update` closure can skip superseded opens via [`show_seq_is`].
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn show_seq_advance() -> u64 {
    next_show_seq()
}

/// Whether `seq` is still the latest tray/open sequence.
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn show_seq_is(seq: u64) -> bool {
    SHOW_SEQ.load(Ordering::Acquire) == seq
}

#[cfg(all(unix, not(target_os = "macos")))]
fn clear_pending_wayland_remap() {
    let timer = REMAP_TIMER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(timer) = timer {
        timer.clear();
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn ensure_remap_timer() -> Option<std::sync::Arc<AppRemapSlot>> {
    let mut guard = REMAP_TIMER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Some(existing.clone());
    }
    let timer = std::sync::Arc::new(RemapSlot::new());
    let worker = timer.clone();
    match std::thread::Builder::new()
        .name("river-tray-map".into())
        .spawn(move || {
            loop {
                let (seq, (handle, focus_gen)) = worker.take_due();
                trigger_wayland_remap(handle, seq, focus_gen);
            }
        }) {
        Ok(_) => {
            *guard = Some(timer.clone());
            Some(timer)
        }
        Err(e) => {
            river_app::diag!("river: Wayland tray focus fallback unavailable: {e}");
            None
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn arm_wayland_remap(handle: AppHandle<RiverApp>, seq: u64, focus_gen: u64) {
    if SHOW_SEQ.load(Ordering::Acquire) != seq {
        return;
    }
    let Some(timer) = ensure_remap_timer() else {
        return;
    };
    timer.arm(
        &SHOW_SEQ,
        seq,
        Instant::now() + WAYLAND_ACTIVATE_FALLBACK,
        (handle, focus_gen),
    );
}

/// How long the fallback thread waits for the UI thread to say whether the window is still
/// unfocused. Long, so a busy UI thread (start-up, a long drain) delays the click rather than
/// losing it; a closure the UI thread drops unanswered ends the wait at once.
#[cfg(all(unix, not(target_os = "macos")))]
const UI_CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether the generic unmap and re-map should still run after the compositor's focus command.
/// Only when it surely did nothing: after a success, or a request that went out unanswered (it
/// may still act on it), an unmap would put the window back tiled (#1202), or hide it again
/// after the compositor switched to it.
#[cfg(all(unix, not(target_os = "macos")))]
fn remap_after_compositor_focus(outcome: &crate::compositor::Outcome) -> bool {
    matches!(
        outcome,
        crate::compositor::Outcome::Refused(_) | crate::compositor::Outcome::NotOurs
    )
}

/// Runs on the `river-tray-map` thread once the activation deadline passes.
///
/// Under a tiling compositor an unmap and re-map turns a floating window tiled
/// (freenet/river#1202), so where the compositor has a focus command over IPC (Hyprland, sway;
/// [`crate::compositor`]) the window is focused with it instead, which also switches to the
/// workspace it is on (#1189). Only when that is not possible (another compositor, or it
/// refuses or cannot be reached) does the generic unmap and re-map run.
#[cfg(all(unix, not(target_os = "macos")))]
fn trigger_wayland_remap(handle: AppHandle<RiverApp>, seq: u64, focus_gen: u64) {
    if SHOW_SEQ.load(Ordering::Acquire) != seq {
        return;
    }
    if let Some(plan) = crate::compositor::plan() {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let window = handle.clone();
        // `update_if` returning false: a check, not a state change, so nothing is rebuilt.
        handle.update_if(move |app, _| {
            let current = SHOW_SEQ.load(Ordering::Acquire);
            let _ = tx.send(wayland_focus_still_missing(
                app, &window, current, seq, focus_gen,
            ));
            false
        });
        if rx.recv_timeout(UI_CHECK_TIMEOUT) != Ok(true) {
            return;
        }
        if SHOW_SEQ.load(Ordering::Acquire) != seq {
            return;
        }
        if let Some((name, outcome)) =
            crate::compositor::focus_first(&plan, |c, server| c.focus_own_window(server))
        {
            if !remap_after_compositor_focus(&outcome) {
                if let crate::compositor::Outcome::Unknown(e) = &outcome {
                    river_app::diag!("river: {name} did not answer the focus request ({e})");
                }
                return;
            }
            if let crate::compositor::Outcome::Refused(e) = &outcome {
                river_app::diag!(
                    "river: {name} could not focus the window ({e}); showing it again instead"
                );
            }
        } else {
            river_app::diag!(
                "river: none of the compositor sockets the environment names serves River's \
                 display; showing the window again instead"
            );
        }
        if SHOW_SEQ.load(Ordering::Acquire) != seq {
            return;
        }
    }
    let window = handle.clone();
    let reopen = handle.clone();
    handle.update(move |app, _| {
        let current = SHOW_SEQ.load(Ordering::Acquire);
        if finish_wayland_remap_turn1(app, &window, current, seq, focus_gen) {
            let window2 = reopen.clone();
            reopen.update(move |app, _| {
                let current = SHOW_SEQ.load(Ordering::Acquire);
                finish_wayland_remap_turn2(app, &window2, current, seq);
            });
        }
    });
}

#[cfg(all(unix, not(target_os = "macos")))]
/// A click on the icon: hide the window if it is showing and in front, else show it.
fn toggle(handle: &AppHandle<RiverApp>, token: Option<String>) {
    let seq = next_show_seq();
    let window = handle.clone();
    let fallback = handle.clone();
    handle.update(move |app, _| {
        // Skip a superseded click queued in the same drain batch so rapid clicks cannot hide and
        // immediately reopen against stale `window.visible()` state.
        if SHOW_SEQ.load(Ordering::Acquire) != seq {
            return;
        }
        let was_visible = window.visible();
        let was_in_front = app.window_in_front();
        let focus_gen = app.focus_generation();
        if apply_toggle(app, &window, Instant::now(), token) == Toggle::Show
            && needs_wayland_remap_fallback(is_wayland(), was_visible, was_in_front)
        {
            arm_wayland_remap(fallback, seq, focus_gen);
        }
    });
}

#[cfg(all(unix, not(target_os = "macos")))]
/// Show the window from a tray menu action, forwarding any XDG activation token and arming the
/// Wayland remap fallback if the window is already mapped and unfocused.
fn show_from_tray(handle: &AppHandle<RiverApp>, token: Option<String>) {
    let seq = next_show_seq();
    let window = handle.clone();
    let fallback = handle.clone();
    handle.update(move |app, _| {
        if SHOW_SEQ.load(Ordering::Acquire) != seq {
            return;
        }
        let was_visible = window.visible();
        // Check `is_focused()` rather than `window_in_front()` because `show_from_tray` always
        // intends to show (never hide): a window mapped silently on an inactive Wayland workspace
        // before its first OS focus event still needs the remap fallback.
        let was_focused = app.is_focused();
        let focus_gen = app.focus_generation();
        open_with(&window, token);
        app.shown_by_tray();
        if needs_wayland_remap_fallback(is_wayland(), was_visible, was_focused) {
            arm_wayland_remap(fallback, seq, focus_gen);
        }
    });
}

/// The newest value put in, for a thread that applies it: older ones are replaced, so the
/// thread never works through a backlog and the putter never waits.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
struct Latest<T> {
    slot: std::sync::Mutex<Option<T>>,
    wake: std::sync::Condvar,
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
impl<T> Latest<T> {
    const fn new() -> Self {
        Latest {
            slot: std::sync::Mutex::new(None),
            wake: std::sync::Condvar::new(),
        }
    }

    fn put(&self, value: T) {
        *self.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
        self.wake.notify_one();
    }

    /// Wait for a value and take it.
    fn take(&self) -> T {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(v) = slot.take() {
                return v;
            }
            slot = self.wake.wait(slot).unwrap_or_else(|e| e.into_inner());
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod linux {
    use ksni::blocking::TrayMethods;

    use super::*;
    use crate::background;

    pub(super) struct RiverTray {
        handle: AppHandle<RiverApp>,
        /// The logo, RGBA, which the count is drawn on.
        pub(super) plain: Vec<u8>,
        view: View,
        /// Cached ARGB32 icon bytes for `view`, refreshed only when `view.unread` or
        /// `view.menu.dnd` changes so repeated D-Bus `IconPixmap` reads do not re-render the badge.
        argb: Vec<u8>,
    }

    impl RiverTray {
        pub(super) fn new(handle: AppHandle<RiverApp>, plain: Vec<u8>, view: View) -> Self {
            let argb = Self::render_argb(&plain, &view);
            RiverTray {
                handle,
                plain,
                view,
                argb,
            }
        }

        /// ARGB32, as the protocol wants.
        pub(super) fn render_argb(plain: &[u8], view: &View) -> Vec<u8> {
            icon_for(plain, view)
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[3], p[0], p[1], p[2]])
                .collect()
        }

        pub(super) fn set_view(&mut self, view: View) {
            let icon_changed =
                self.view.unread != view.unread || self.view.menu.dnd != view.menu.dnd;
            self.view = view;
            if icon_changed {
                self.argb = Self::render_argb(&self.plain, &self.view);
            }
        }
    }

    /// A label as the panel shows it: D-Bus menus read `_` as the mark of a shortcut letter, and
    /// `__` is a literal one.
    fn mnemonic_safe(label: &str) -> String {
        label.replace('_', "__")
    }

    /// The view waiting to be shown. ksni's blocking `update` waits for the tray service's
    /// D-Bus round trip, which must not hold up a frame, so a thread of its own applies the
    /// newest view.
    static LATEST: Latest<View> = Latest::new();

    /// Show a new view: ksni sends the new icon and tooltip to the panel. Never waits.
    pub fn refresh(view: View) {
        LATEST.put(view);
    }

    impl ksni::Tray for RiverTray {
        fn id(&self) -> String {
            "org.freenet.River".into()
        }

        fn title(&self) -> String {
            TOOLTIP.into()
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![ksni::Icon {
                width: SIDE as i32,
                height: SIDE as i32,
                data: self.argb.clone(),
            }]
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: tooltip(&self.view),
                ..Default::default()
            }
        }

        /// Read any token the SNI host sent ahead of `Activate` without sleeping: `ksni` runs
        /// `async-io` callbacks on a single executor thread, so sleeping here would block D-Bus
        /// dispatch of a late `ProvideXdgActivationToken`. If a token arrives late or never, the
        /// Wayland remap fallback handles bringing an already-mapped window forward.
        fn activate(&mut self, _x: i32, _y: i32) {
            toggle(&self.handle, ksni::current_xdg_activation_token());
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            use ksni::menu::{CheckmarkItem, StandardItem};
            menu_model(&self.view)
                .into_iter()
                .map(|entry| match entry {
                    Entry::Separator => ksni::MenuItem::Separator,
                    Entry::Status(label) => StandardItem {
                        label: mnemonic_safe(&label),
                        enabled: false,
                        ..Default::default()
                    }
                    .into(),
                    Entry::Item {
                        label,
                        action,
                        checked: None,
                    } => StandardItem {
                        label: mnemonic_safe(&label),
                        activate: Box::new(move |t: &mut Self| {
                            run(
                                &t.handle,
                                action.clone(),
                                ksni::current_xdg_activation_token(),
                            )
                        }),
                        ..Default::default()
                    }
                    .into(),
                    Entry::Item {
                        label,
                        action,
                        checked: Some(checked),
                    } => CheckmarkItem {
                        label: mnemonic_safe(&label),
                        checked,
                        activate: Box::new(move |t: &mut Self| {
                            run(
                                &t.handle,
                                action.clone(),
                                ksni::current_xdg_activation_token(),
                            )
                        }),
                        ..Default::default()
                    }
                    .into(),
                })
                .collect()
        }

        fn watcher_online(&self) {
            background::set_tray_up(true);
        }

        /// The desktop lost its tray while River runs (an extension turned off, a panel
        /// restarted). A hidden window could not be brought back, so show it.
        fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
            background::set_tray_up(false);
            open_serialized(&self.handle, None);
            true
        }
    }

    /// Show the icon. False when this desktop has no tray to show it in.
    pub fn start(handle: &AppHandle<RiverApp>) -> bool {
        let Some(rgba) = icon_rgba() else {
            river_app::diag!("river: the tray icon could not be read");
            return false;
        };
        let view = View::default();
        match RiverTray::new(handle.clone(), rgba, view).spawn() {
            Ok(h) => {
                let applier =
                    std::thread::Builder::new()
                        .name("river-tray".into())
                        .spawn(move || {
                            loop {
                                let view = LATEST.take();
                                if h.update(|t| t.set_view(view)).is_none() {
                                    // The tray service has shut down.
                                    return;
                                }
                            }
                        });
                if let Err(e) = applier {
                    river_app::diag!("river: the tray icon will not show the unread count: {e}");
                }
                background::set_tray_up(true);
                true
            }
            Err(e) => {
                river_app::diag!("river: no tray icon ({e}); closing the window will quit River");
                false
            }
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
mod native {
    use std::cell::RefCell;
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
    #[cfg(windows)]
    use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

    use super::*;
    use crate::background;

    thread_local! {
        /// The icon, kept alive on the thread that made it: dropping it takes it off the bar.
        static TRAY: RefCell<(Option<TrayIcon>, Vec<u8>)> = const { RefCell::new((None, Vec::new())) };
    }

    /// A label as the menu shows it: Windows reads `&` as the mark of a shortcut letter, and `&&`
    /// is a literal one.
    fn label_safe(label: &str) -> String {
        if cfg!(windows) {
            label.replace('&', "&&")
        } else {
            label.to_owned()
        }
    }

    /// The menu for `view`. Each item's id is its action's ([`Action::id`]), so a click on an
    /// item of a menu that has since been rebuilt still resolves.
    fn build_menu(view: &View) -> Result<Menu, tray_icon::menu::Error> {
        let menu = Menu::new();
        for entry in menu_model(view) {
            match entry {
                Entry::Separator => menu.append(&PredefinedMenuItem::separator())?,
                Entry::Status(label) => {
                    menu.append(&MenuItem::new(label_safe(&label), false, None))?
                }
                Entry::Item {
                    label,
                    action,
                    checked: None,
                } => menu.append(&MenuItem::with_id(
                    MenuId::new(action.id()),
                    label_safe(&label),
                    true,
                    None,
                ))?,
                Entry::Item {
                    label,
                    action,
                    checked: Some(on),
                } => menu.append(&CheckMenuItem::with_id(
                    MenuId::new(action.id()),
                    label_safe(&label),
                    true,
                    on,
                    None,
                ))?,
            }
        }
        Ok(menu)
    }

    /// Show a new view: the icon, the tooltip and the menu. Runs on the UI thread, which is the
    /// thread that made the icon (see [`TRAY`]); anywhere else there is no icon to change and
    /// this does nothing.
    pub fn refresh(view: View) {
        TRAY.with(|t| {
            let (tray, plain) = &*t.borrow();
            let Some(tray) = tray else { return };
            if let Ok(icon) = Icon::from_rgba(icon_for(plain, &view), SIDE as u32, SIDE as u32) {
                let _ = tray.set_icon(Some(icon));
            }
            let _ = tray.set_tooltip(Some(tooltip(&view)));
            match build_menu(&view) {
                Ok(menu) => tray.set_menu(Some(Box::new(menu))),
                Err(e) => river_app::diag!("river: the tray menu could not be updated: {e}"),
            }
        });
    }

    /// Show the icon. Call on the thread that runs the window system's events.
    pub fn start(handle: &AppHandle<RiverApp>) -> bool {
        let Some(rgba) = icon_rgba() else {
            river_app::diag!("river: the tray icon could not be read");
            return false;
        };
        let view = View::default();
        let icon = match Icon::from_rgba(icon_for(&rgba, &view), SIDE as u32, SIDE as u32) {
            Ok(i) => i,
            Err(e) => {
                river_app::diag!("river: the tray icon could not be made: {e}");
                return false;
            }
        };
        let menu = match build_menu(&view) {
            Ok(m) => m,
            Err(e) => {
                river_app::diag!("river: the tray menu could not be made: {e}");
                return false;
            }
        };
        let on_menu = handle.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            if let Some(action) = Action::from_id(&event.id.0) {
                run(&on_menu, action, None);
            }
        }));
        // Windows shows the window on a left click and the menu on a right one. The Mac's
        // menu bar opens the menu on a click, so there the click is the menu's, and the window
        // is not also opened.
        #[cfg(windows)]
        {
            let on_click = handle.clone();
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    toggle(&on_click, None);
                }
            }));
        }
        let built = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(cfg!(target_os = "macos"))
            .with_tooltip(tooltip(&view))
            .with_icon(icon)
            .build();
        match built {
            Ok(tray) => {
                *APP.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle.clone());
                TRAY.with(|t| *t.borrow_mut() = (Some(tray), rgba));
                background::set_tray_up(true);
                true
            }
            Err(e) => {
                river_app::diag!("river: no tray icon ({e}); closing the window will quit River");
                false
            }
        }
    }

    /// The app, kept so a thread that is about to end the process can have the UI thread remove
    /// the icon ([`remove_before_exit`]).
    static APP: std::sync::Mutex<Option<AppHandle<RiverApp>>> = std::sync::Mutex::new(None);

    /// For a thread other than the UI thread that is about to end the process with
    /// `std::process::exit` (which runs no destructors, so the icon would stay as a ghost until
    /// the pointer crosses it): have the UI thread take the icon off the bar, and wait for it,
    /// but no longer than [`REMOVE_WAIT`] so a stuck UI thread cannot hold the exit. Does
    /// nothing before the icon exists. Never call it on the UI thread: it would wait out the
    /// timeout.
    pub fn remove_before_exit() {
        let app = APP.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(app) = app else { return };
        let (done, wait) = std::sync::mpsc::channel();
        app.update(move |_, _| {
            stop();
            let _ = done.send(());
        });
        let _ = wait.recv_timeout(REMOVE_WAIT);
    }

    /// Take the icon off the bar, on the thread that made it (a Windows icon would otherwise
    /// stay until the pointer crosses it).
    pub fn stop() {
        background::set_tray_up(false);
        TRAY.with(|t| t.borrow_mut().0 = None);
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub use linux::{refresh, start};
#[cfg(any(windows, target_os = "macos"))]
pub use native::{refresh, remove_before_exit, start, stop};

/// The longest [`remove_before_exit`] waits for the UI thread.
#[cfg(any(windows, target_os = "macos"))]
const REMOVE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Linux's tray is not an icon this process must remove before it ends.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn remove_before_exit() {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rune's normal quit destroys its windows (the tray icon's message window among them),
    /// then ends the process without destructors or the code after `run_windows_with`. So the
    /// icon is removed in the `on_quit` hook, which runs before the windows go, with the
    /// fast-exit hook and the code after the loop as backstops. This only pins where `stop`
    /// is called from; that the icon really leaves the bar is verified on Windows only (quit,
    /// then hover the tray area for a ghost).
    #[test]
    fn the_tray_icon_is_removed_in_on_quit_with_fast_exit_and_after_loop_backstops() {
        let main = include_str!("main.rs");
        let on_quit = &main[main.find(".on_quit(|s, _| {").expect("on_quit hook")..];
        let body = &on_quit[..on_quit.find("});").unwrap()];
        assert!(body.contains("tray::stop();"));
        assert!(body.contains("cfg(any(windows, target_os = \"macos\"))"));
        let hook = main
            .find("rune::fast_exit(tray::stop)")
            .expect("fast-exit hook");
        let run = main.find("rune::run_windows_with(").unwrap();
        assert!(hook < run, "the hook is set before the app runs");
        assert!(main[run..].contains("tray::stop();"));
        let tray = include_str!("tray.rs");
        let stop = &tray[tray.find("pub fn stop()").unwrap()..];
        assert!(stop.contains("t.borrow_mut().0 = None"));
    }

    /// Every `process::exit(0)` of the update path (a restart on a worker thread, and the rollback
    /// at start) goes through `remove_before_exit` first, so no ghost icon is left. This pins
    /// the call order only; real removal is verified on Windows only.
    #[test]
    fn each_update_exit_removes_the_tray_first() {
        let host = include_str!("update/host.rs");
        let mut sites = 0;
        for (at, _) in host.match_indices("std::process::exit(0)") {
            let before = &host[..at];
            let line_start = before.rfind('\n').map_or(0, |i| i + 1);
            if before[line_start..].trim_start().starts_with("//") {
                continue;
            }
            sites += 1;
            let tail = &before[before.len().saturating_sub(700)..];
            assert!(
                tail.contains("tray::remove_before_exit()"),
                "an exit at byte {at} does not remove the tray first"
            );
        }
        assert_eq!(sites, 2);
    }

    #[test]
    fn the_logo_becomes_a_small_rgba_icon() {
        let px = icon_rgba().expect("the packaged logo is 8-bit RGBA");
        assert_eq!(px.len(), SIDE * SIDE * 4);
        assert!(
            px.as_chunks::<4>().0.iter().any(|p| p[3] > 0),
            "something is drawn"
        );
    }

    #[test]
    fn shrinking_averages_by_alpha_and_refuses_odd_sizes() {
        // A 2x2 with one opaque red pixel and three transparent black ones, to one pixel:
        // the colour stays red (not darkened by the transparent ones) at a quarter alpha.
        let px = [255, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(shrink(&px, 2, 1), Some(vec![255, 0, 0, 63]));
        assert_eq!(shrink(&px, 2, 3), None);
        assert_eq!(shrink(&px[..8], 2, 1), None);
    }

    /// The Linux menu entry: named for the window's app id so panels match the two, with the
    /// same id as `StartupWMClass` and the icon the packaging installs.
    #[test]
    fn the_desktop_entry_matches_the_window_app_id() {
        let entry = include_str!("../packaging/linux/org.freenet.River.desktop");
        let has = |line: &str| entry.lines().any(|l| l == line);
        assert!(has("Name=River"));
        assert!(has("Icon=river"));
        assert!(has("Exec=river"));
        assert!(has("StartupWMClass=org.freenet.River"));
        // Notifications name the same entry, or the shell cannot attribute them to it.
        let xdg = include_str!("notify/xdg.rs");
        assert!(xdg.contains("Hint::DesktopEntry(\"org.freenet.River\".into())"));
        let main = include_str!("main.rs");
        assert!(main.contains("rune::set_app_id(\"org.freenet.River\")"));
    }

    fn plain() -> Vec<u8> {
        icon_rgba().unwrap()
    }

    /// Whether any pixel of `a` and `b` differ inside (`inside`) or outside the badge's corner.
    fn differs(a: &[u8], b: &[u8], inside: bool) -> bool {
        (0..SIDE * SIDE).any(|p| {
            let (x, y) = (p % SIDE, p / SIDE);
            let corner = x >= SIDE - 52 && y >= SIDE - BADGE_H as usize - 1;
            corner == inside && a[p * 4..p * 4 + 4] != b[p * 4..p * 4 + 4]
        })
    }

    #[test]
    fn zero_unread_is_the_plain_logo() {
        assert_eq!(badged(&plain(), 0), plain());
    }

    #[test]
    fn a_count_draws_a_badge_in_the_corner_and_touches_nothing_else() {
        let plain = plain();
        for n in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 99, 1000] {
            let out = badged(&plain, n);
            assert_eq!(out.len(), plain.len(), "size unchanged for {n}");
            assert!(differs(&out, &plain, true), "{n} changes the corner");
            assert!(!differs(&out, &plain, false), "{n} leaves the rest alone");
            // The badge is opaque red/white in its middle: a pixel there is fully drawn.
            let mid = (SIDE - 18) * SIDE + SIDE - 18;
            assert_eq!(out[mid * 4 + 3], 255, "{n}: badge centre is opaque");
        }
    }

    #[test]
    fn each_count_looks_different_up_to_nine_and_ten_up_is_nine_plus() {
        let plain = plain();
        let shown: Vec<Vec<u8>> = (1..=9).map(|n| badged(&plain, n)).collect();
        for i in 0..shown.len() {
            for j in i + 1..shown.len() {
                assert_ne!(shown[i], shown[j], "{} and {} differ", i + 1, j + 1);
            }
        }
        assert_eq!(badged(&plain, 10), badged(&plain, 5000));
        assert!(shown.iter().all(|s| *s != badged(&plain, 10)));
        assert_eq!(badge_text(0), None);
        assert_eq!(badge_text(9), Some("9"));
        assert_eq!(badge_text(10), Some("9+"));
    }

    #[test]
    fn the_badge_has_white_digit_pixels_on_red() {
        let out = badged(&plain(), 8);
        let px = |i: usize| &out[i * 4..i * 4 + 3];
        let n = SIDE * SIDE;
        assert!((0..n).any(|i| px(i) == [255, 255, 255]), "a white digit");
        assert!((0..n).any(|i| px(i) == BADGE_RED), "a red field");
    }

    #[test]
    fn the_tray_hears_the_count_the_title_shows_and_redraws_only_on_a_change() {
        let t = Tracker::default();
        assert_eq!(
            t.change(|v| v.unread = 0),
            None,
            "0 is what it already shows"
        );
        assert_eq!(t.change(|v| v.unread = 3).map(|v| v.unread), Some(3));
        assert_eq!(t.change(|v| v.unread = 3), None, "an unchanged count");
        assert_eq!(t.change(|v| v.unread = 0).map(|v| v.unread), Some(0));
        let c = Some(Connection::Connected);
        assert!(t.change(|v| v.connection = c).is_some());
        assert_eq!(t.change(|v| v.connection = c), None);
    }

    #[test]
    fn the_tooltip_says_the_count_and_the_connection_when_it_is_not_live() {
        let v = |unread, connection| View {
            unread,
            connection,
            ..Default::default()
        };
        assert_eq!(tooltip(&v(0, None)), "River");
        assert_eq!(tooltip(&v(0, Some(Connection::Connected))), "River");
        assert_eq!(tooltip(&v(0, Some(Connection::Example))), "River");
        assert_eq!(
            tooltip(&v(1, Some(Connection::Connected))),
            "River: 1 unread"
        );
        assert_eq!(
            tooltip(&v(3, Some(Connection::Connected))),
            "River: 3 unread"
        );
        assert_eq!(tooltip(&v(12, None)), "River: 12 unread");
        assert_eq!(
            tooltip(&v(0, Some(Connection::Connecting))),
            "River (Connecting)"
        );
        assert_eq!(
            tooltip(&v(2, Some(Connection::Unreachable))),
            "River: 2 unread (Disconnected: nothing answers)"
        );
    }

    #[test]
    fn a_click_hides_a_window_in_front_and_shows_it_otherwise() {
        assert_eq!(toggle_action(true, true), Toggle::Hide);
        assert_eq!(toggle_action(true, false), Toggle::Show);
        assert_eq!(toggle_action(false, true), Toggle::Show);
        assert_eq!(toggle_action(false, false), Toggle::Show);
    }

    struct Spy(std::cell::RefCell<Vec<String>>, bool);
    impl Window for Spy {
        fn visible(&self) -> bool {
            self.1
        }
        fn hide(&self) {
            self.0.borrow_mut().push("hide".into());
        }
        fn open(&self) {
            self.0.borrow_mut().push("open".into());
        }
        fn activate(&self, token: String) {
            self.0.borrow_mut().push(format!("activate:{token}"));
        }
    }

    /// The window driver has no way to close or quit, so a click can only hide or open it, even
    /// with "closing hides to the tray" off. Hiding also tells the app it lost focus.
    #[test]
    fn a_click_on_a_focused_window_hides_it_without_the_close_policy() {
        let mut app = RiverApp::detached();
        app.focus_changed(true);
        let spy = Spy(Default::default(), true);
        assert_eq!(
            apply_toggle(&mut app, &spy, Instant::now(), Some("tok-ignore".into())),
            Toggle::Hide
        );
        assert_eq!(*spy.0.borrow(), ["hide"]);
        assert!(!app.window_in_front(), "hiding clears the focus");
        // Pinned: the toggle never goes through `close`, which is what quits with the setting off.
        let src = include_str!("tray.rs");
        let body = &src[src.find("fn apply_toggle").unwrap()..src.find("fn toggle(").unwrap()];
        assert!(!body.contains(".close()") && !body.contains("quit"));
    }

    #[test]
    fn a_click_a_moment_after_the_icon_took_focus_still_hides() {
        let mut app = RiverApp::detached();
        app.focus_changed(true);
        app.focus_changed(false);
        let spy = Spy(Default::default(), true);
        assert_eq!(
            apply_toggle(&mut app, &spy, Instant::now(), None),
            Toggle::Hide
        );
        assert_eq!(*spy.0.borrow(), ["hide"]);
        // Long after, a window that is visible but not focused is brought forward instead.
        let mut app = RiverApp::detached();
        app.focus_changed(true);
        app.focus_changed(false);
        let spy = Spy(Default::default(), true);
        assert_eq!(
            apply_toggle(
                &mut app,
                &spy,
                Instant::now() + Duration::from_secs(5),
                None,
            ),
            Toggle::Show
        );
        assert_eq!(*spy.0.borrow(), ["open"]);
    }

    #[test]
    fn a_window_the_tray_showed_hides_on_the_next_click_even_if_no_focus_event_comes() {
        let mut app = RiverApp::detached();
        let hidden = Spy(Default::default(), false);
        assert_eq!(
            apply_toggle(&mut app, &hidden, Instant::now(), None),
            Toggle::Show
        );
        assert_eq!(*hidden.0.borrow(), ["open"]);
        let shown = Spy(Default::default(), true);
        assert_eq!(
            apply_toggle(&mut app, &shown, Instant::now(), None),
            Toggle::Hide
        );
        assert_eq!(*shown.0.borrow(), ["hide"]);
    }

    #[test]
    fn a_tray_click_forwards_a_non_empty_xdg_activation_token() {
        let mut app = RiverApp::detached();
        app.focus_changed(true);
        app.focus_changed(false);
        let spy = Spy(Default::default(), true);
        assert_eq!(
            apply_toggle(
                &mut app,
                &spy,
                Instant::now() + Duration::from_secs(5),
                Some("tok-123".into()),
            ),
            Toggle::Show
        );
        assert_eq!(*spy.0.borrow(), ["activate:tok-123"]);

        // Empty token falls back to plain `open`.
        let mut app = RiverApp::detached();
        let spy = Spy(Default::default(), false);
        assert_eq!(
            apply_toggle(&mut app, &spy, Instant::now(), Some(String::new())),
            Toggle::Show
        );
        assert_eq!(*spy.0.borrow(), ["open"]);

        // Linux tray callbacks read the token from ksni (ignoring comment lines).
        let src = include_str!("tray.rs");
        let linux_code: String = src
            [src.find("mod linux {").unwrap()..src.find("mod native {").unwrap()]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            linux_code
                .matches("ksni::current_xdg_activation_token()")
                .count()
                >= 3,
            "activate and both menu item kinds must forward the XDG activation token"
        );
    }

    #[test]
    fn wayland_remap_fallback_runs_only_when_activation_fails_to_focus() {
        // Already-visible unfocused window on Wayland arms the fallback.
        assert!(needs_wayland_remap_fallback(true, true, false));
        // Hidden window, focused window, or non-Wayland session never arm it.
        assert!(!needs_wayland_remap_fallback(true, false, false));
        assert!(!needs_wayland_remap_fallback(true, true, true));
        assert!(!needs_wayland_remap_fallback(false, true, false));

        // Window stays unfocused (e.g. Hyprland default focus_on_activate=false):
        // turn 1 hides to unmap the old surface, turn 2 opens on the current workspace.
        let mut app = RiverApp::detached();
        app.focus_changed(true);
        app.focus_changed(false);
        let armed_gen = app.focus_generation();
        let spy = Spy(Default::default(), true);
        assert!(finish_wayland_remap_turn1(&app, &spy, 7, 7, armed_gen));
        assert_eq!(*spy.0.borrow(), ["hide"]);
        assert!(finish_wayland_remap_turn2(&mut app, &spy, 7, 7));
        assert_eq!(*spy.0.borrow(), ["hide", "open"]);

        // Window with focus_known == false where shown_by_tray() ran at t=0: window_in_front()
        // is true, yet is_focused() is still false and focus_generation() is unchanged, so turn 1
        // must NOT self-cancel; and turn 2 sets shown_by_tray() on a fresh app.
        let mut app = RiverApp::detached();
        let armed_gen = app.focus_generation();
        app.shown_by_tray();
        assert!(app.window_in_front() && !app.is_focused());
        let spy = Spy(Default::default(), true);
        assert!(finish_wayland_remap_turn1(&app, &spy, 11, 11, armed_gen));
        assert_eq!(*spy.0.borrow(), ["hide"]);
        let mut fresh = RiverApp::detached();
        assert!(!fresh.window_in_front());
        assert!(finish_wayland_remap_turn2(&mut fresh, &spy, 11, 11));
        assert!(fresh.window_in_front(), "turn 2 must call shown_by_tray()");

        // Directly focused window cancels turn 1 even if armed_gen happened to match.
        let mut app = RiverApp::detached();
        app.focus_changed(true);
        let current_gen = app.focus_generation();
        let spy = Spy(Default::default(), true);
        assert!(!finish_wayland_remap_turn1(&app, &spy, 12, 12, current_gen));
        assert!(spy.0.borrow().is_empty());

        // If the compositor honored activation and focused the window (KDE/GNOME), even if
        // focus moved elsewhere before the timer fired, focus_generation advanced so turn 1
        // must cancel without recreating the window.
        let mut app = RiverApp::detached();
        app.focus_changed(true);
        app.focus_changed(false);
        let armed_gen = app.focus_generation();
        app.focus_changed(true);
        app.focus_changed(false);
        let spy = Spy(Default::default(), true);
        assert!(!finish_wayland_remap_turn1(&app, &spy, 8, 8, armed_gen));
        assert!(spy.0.borrow().is_empty());

        // A newer click/hide/quit (seq changed) cancels both turn 1 and turn 2.
        let mut app = RiverApp::detached();
        app.focus_changed(true);
        app.focus_changed(false);
        let armed_gen = app.focus_generation();
        let spy = Spy(Default::default(), true);
        assert!(!finish_wayland_remap_turn1(&app, &spy, 10, 9, armed_gen));
        assert!(!finish_wayland_remap_turn2(&mut app, &spy, 10, 9));
        assert!(spy.0.borrow().is_empty());

        // A window that closed/hid before the timer fired must not be resurrected.
        let hidden = Spy(Default::default(), false);
        assert!(!finish_wayland_remap_turn1(&app, &hidden, 9, 9, armed_gen));
        assert!(hidden.0.borrow().is_empty());
    }

    #[test]
    fn the_focus_check_the_compositor_path_uses_never_touches_the_window() {
        let mut app = RiverApp::detached();
        app.focus_changed(true);
        app.focus_changed(false);
        let armed_gen = app.focus_generation();
        let spy = Spy(Default::default(), true);
        assert!(wayland_focus_still_missing(&app, &spy, 3, 3, armed_gen));
        // A newer click, a window that hid, or focus that came and went all say no.
        assert!(!wayland_focus_still_missing(&app, &spy, 4, 3, armed_gen));
        let hidden = Spy(Default::default(), false);
        assert!(!wayland_focus_still_missing(&app, &hidden, 3, 3, armed_gen));
        app.focus_changed(true);
        assert!(!wayland_focus_still_missing(&app, &spy, 3, 3, armed_gen));
        // Checking hides nothing: only Turn 1, after the compositor path failed, unmaps.
        assert!(spy.0.borrow().is_empty());
        assert!(hidden.0.borrow().is_empty());
    }

    /// Under a tiling compositor the unmap and re-map turns a floating window tiled (#1202), so
    /// the fallback must try the compositor's focus command before Turn 1 can hide the window.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn the_fallback_asks_the_compositor_before_it_unmaps() {
        // A Windows checkout has CRLF line endings.
        let tray = include_str!("tray.rs").replace("\r\n", "\n");
        let start = tray.find("fn trigger_wayland_remap(").unwrap();
        let body = &tray[start..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let ask = body.find("crate::compositor::focus_first(").unwrap();
        let unmap = body.find("finish_wayland_remap_turn1").unwrap();
        assert!(
            ask < unmap,
            "the compositor focus must come before the unmap"
        );
        assert!(
            body[..ask].contains("wayland_focus_still_missing"),
            "the compositor path must check focus is still missing first"
        );
        assert!(
            body[ask..unmap].contains("if !remap_after_compositor_focus(&outcome)"),
            "the unmap must be gated on remap_after_compositor_focus"
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn only_a_refusal_from_the_compositor_lets_the_unmap_run() {
        use crate::compositor::Outcome;
        assert!(!remap_after_compositor_focus(&Outcome::Focused));
        assert!(!remap_after_compositor_focus(&Outcome::Unknown(
            "timed out".into()
        )));
        assert!(remap_after_compositor_focus(&Outcome::Refused(
            "refused".into()
        )));
        assert!(remap_after_compositor_focus(&Outcome::NotOurs));
    }

    #[test]
    fn remap_slot_arms_supersedes_cancels_and_rejects_stale_sequences() {
        let seq = AtomicU64::new(1);
        let slot = std::sync::Arc::new(RemapSlot::new());

        // Stale sequence is rejected atomically under the lock when empty.
        assert!(!slot.arm(&seq, 0, Instant::now(), "stale"));

        // Drive `take_due()` from a real worker thread so empty-slot parking, supersede early
        // wakeup, stale-arm non-overwrite, and `clear()` cancellation past deadline are exercised.
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_slot = slot.clone();
        let worker = std::thread::spawn(move || {
            for _ in 0..2 {
                let item = worker_slot.take_due();
                tx.send(item).unwrap();
            }
        });

        // Give the worker a moment to park on the empty slot, then verify nothing fires.
        assert!(
            rx.recv_timeout(Duration::from_millis(25)).is_err(),
            "empty slot must park without delivering"
        );

        // Superseding a distant deadline wakes the parked worker for the shorter one; a stale
        // arm attempt while the valid entry is pending must be rejected without clobbering it.
        assert!(slot.arm(&seq, 1, Instant::now() + Duration::from_secs(60), "first"));
        seq.store(2, Ordering::Release);
        assert!(slot.arm(
            &seq,
            2,
            Instant::now() + Duration::from_millis(40),
            "second"
        ));
        assert!(
            !slot.arm(&seq, 1, Instant::now(), "stale-overwrite"),
            "stale sequence must not overwrite a valid pending entry"
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (2, "second")
        );

        // Clearing an armed item prevents delivery even past its original deadline (use a wide
        // pre-clear margin so VM timer jitter on CI cannot race `clear()`).
        seq.store(3, Ordering::Release);
        assert!(slot.arm(
            &seq,
            3,
            Instant::now() + Duration::from_millis(200),
            "cancelled"
        ));
        slot.clear();
        assert!(
            rx.recv_timeout(Duration::from_millis(260)).is_err(),
            "cleared item must not fire after its original deadline passes"
        );

        // Subsequent arm still wakes the worker and delivers cleanly.
        seq.store(4, Ordering::Release);
        assert!(slot.arm(&seq, 4, Instant::now(), "after-cancel"));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (4, "after-cancel")
        );
        worker.join().unwrap();
    }

    #[test]
    fn wayland_env_detection_matches_winit_rules() {
        assert!(is_wayland_env(Some("wayland-1"), None));
        assert!(is_wayland_env(None, Some("5")));
        assert!(!is_wayland_env(Some(""), Some("")));
        assert!(!is_wayland_env(None, None));
    }

    /// Pin that every off-thread open/close path cancels or serializes past a pending Wayland
    /// remap, and that `run()` routes every show action through `show_from_tray`.
    #[test]
    fn tray_and_shell_open_paths_serialize_past_wayland_remap() {
        let strip_comments = |src: &str| -> String {
            src.lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n")
        };

        // Normalize CRLF -> LF via `strip_comments` BEFORE slicing `#[cfg(test)]` so Windows
        // checkouts cannot silently fail the split and match test code against itself.
        let tray_clean = strip_comments(include_str!("tray.rs"));
        let (tray_prod, _) = tray_clean
            .split_once("#[cfg(test)]\nmod tests")
            .expect("production section of tray.rs");

        let run_body = tray_prod
            .split("fn run(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .expect("fn run body");
        assert!(
            run_body.contains("Action::Open => show_from_tray(handle, token)"),
            "Action::Open must route through show_from_tray"
        );
        assert_eq!(
            run_body.matches("show_from_tray(handle, token)").count(),
            4,
            "Open, OpenRoom, OpenDms, and Update must all route through show_from_tray"
        );
        assert!(
            run_body.contains("Action::Quit") && run_body.contains("cancel_wayland_remap();"),
            "Action::Quit must cancel any pending Wayland remap"
        );

        let offline_body = tray_prod
            .split("fn watcher_offline(")
            .nth(1)
            .and_then(|s| s.split("\n        }\n").next())
            .expect("watcher_offline body");
        assert!(
            offline_body.contains("open_serialized(&self.handle, None)"),
            "watcher_offline must serialize its open on the UI thread"
        );
        assert!(
            !offline_body.contains("self.handle.open()"),
            "watcher_offline must not call self.handle.open() off the UI thread"
        );

        let notify_clean = strip_comments(include_str!("notify/mod.rs"));
        let (notify_prod, _) = notify_clean
            .split_once("#[cfg(test)]")
            .expect("production section of notify/mod.rs");
        let perform_body = notify_prod
            .split("fn perform(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .expect("fn perform body");
        assert_eq!(
            perform_body
                .matches("crate::tray::show_seq_advance()")
                .count(),
            2,
            "both Intent::Open and Intent::OpenToReply must advance show_seq / cancel Wayland remap"
        );
        assert_eq!(
            perform_body
                .matches("crate::tray::show_seq_is(seq)")
                .count(),
            2,
            "both Intent::Open and Intent::OpenToReply must guard window.open() with show_seq_is"
        );
        assert_eq!(
            perform_body.matches("window.open();").count(),
            2,
            "both Intent::Open and Intent::OpenToReply must open inside handle.update"
        );
        assert!(
            !perform_body.contains("handle.open()"),
            "notification open paths must not call handle.open() outside handle.update"
        );

        let main_clean = strip_comments(include_str!("main.rs"));
        let main_prod = main_clean
            .split_once("#[cfg(test)]")
            .map_or(main_clean.as_str(), |(p, _)| p);
        assert!(
            main_prod.contains("tray::open_serialized(&show, activation)"),
            "single-instance activation must serialize cancel + open/activate on the UI thread"
        );

        let bg_clean = strip_comments(include_str!("background.rs"));
        let (bg_prod, _) = bg_clean
            .split_once("#[cfg(test)]")
            .expect("production section of background.rs");
        let on_close_body = bg_prod
            .split("pub fn on_close(")
            .nth(1)
            .and_then(|s| s.split("\n}\n").next())
            .expect("pub fn on_close body");
        assert!(
            on_close_body.contains("crate::tray::cancel_wayland_remap()"),
            "close-to-tray must cancel any pending Wayland remap inside on_close"
        );
    }

    /// A floating window comes back floating only if every hide notes how it was placed first and
    /// every show restores it (`keep_floating`).
    #[test]
    fn every_hide_and_show_goes_through_keep_floating() {
        let squeeze = |src: &str| src.split_whitespace().collect::<Vec<_>>().join(" ");
        let tray = squeeze(include_str!("tray.rs"));
        let tray = tray.split_once("mod tests {").expect("tests").0;
        for (path, count) in [
            ("keep_floating::before_hide(); AppHandle::hide(self);", 1),
            (
                "AppHandle::open(self); crate::keep_floating::after_show();",
                1,
            ),
            (
                "AppHandle::activate(self, token); crate::keep_floating::after_show();",
                1,
            ),
            // `open_serialized`.
            (
                "None => window.open(), } crate::keep_floating::after_show();",
                1,
            ),
        ] {
            assert_eq!(tray.matches(path).count(), count, "{path}");
        }
        let notify = squeeze(include_str!("notify/mod.rs"));
        assert_eq!(
            notify
                .matches("window.open(); crate::keep_floating::after_show();")
                .count(),
            2
        );
        // Before the close unmaps an X11 window, so not in `on_close`.
        assert!(
            include_str!("main.rs").contains(".on_close_request(background::on_close_request)")
        );
        let background = squeeze(include_str!("background.rs"));
        assert!(background.contains("== Close::Hide { crate::keep_floating::before_hide(); }"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn linux_tray_caches_argb_pixmap_and_refreshes_only_on_icon_change() {
        let plain = plain();
        let initial = View::default();
        let handle = river_app::app(|_| RiverApp::detached()).handle();
        let mut tray = linux::RiverTray::new(handle, plain.clone(), initial.clone());
        let first = ksni::Tray::icon_pixmap(&tray);
        assert_eq!(first.len(), 1);
        assert_eq!(
            first[0].data,
            linux::RiverTray::render_argb(&plain, &initial)
        );
        // Independently pin RGBA -> ARGB byte order on the first non-transparent pixel.
        let sample = plain
            .as_chunks::<4>()
            .0
            .iter()
            .position(|px| px[3] != 0)
            .expect("logo has at least one visible pixel");
        let rgba = &plain[sample * 4..sample * 4 + 4];
        let argb = &first[0].data[sample * 4..sample * 4 + 4];
        assert_eq!(argb, &[rgba[3], rgba[0], rgba[1], rgba[2]]);

        // Mutate `plain` to prove `icon_pixmap` and non-icon `set_view` return the cached buffer
        // without re-rendering from `plain`.
        tray.plain.fill(0);
        assert_eq!(ksni::Tray::icon_pixmap(&tray)[0].data, first[0].data);
        tray.set_view(View {
            connection: Some(Connection::Connected),
            ..initial.clone()
        });
        assert_eq!(
            ksni::Tray::icon_pixmap(&tray)[0].data,
            first[0].data,
            "connection-only change must not re-render the cached icon"
        );

        // Restore `plain`; unread and dnd changes MUST refresh the cached ARGB buffer.
        tray.plain = plain.clone();
        let unread = View {
            unread: 3,
            ..Default::default()
        };
        tray.set_view(unread.clone());
        let updated = ksni::Tray::icon_pixmap(&tray);
        assert_ne!(updated[0].data, first[0].data);
        assert_eq!(
            updated[0].data,
            linux::RiverTray::render_argb(&plain, &unread)
        );

        let mut dnd = unread;
        dnd.menu.dnd = true;
        tray.set_view(dnd.clone());
        let dimmed = ksni::Tray::icon_pixmap(&tray);
        assert_ne!(dimmed[0].data, updated[0].data);
        assert_eq!(dimmed[0].data, linux::RiverTray::render_argb(&plain, &dnd));
    }

    #[test]
    fn only_the_newest_pending_view_is_applied() {
        let latest = Latest::new();
        for unread in 1..=5 {
            latest.put(View {
                unread,
                ..Default::default()
            });
        }
        assert_eq!(latest.take().unread, 5);
        latest.put(View::default());
        assert_eq!(latest.take(), View::default());
    }

    struct Flip(std::cell::Cell<bool>, std::cell::RefCell<Vec<&'static str>>);
    impl Window for Flip {
        fn visible(&self) -> bool {
            self.0.get()
        }
        fn hide(&self) {
            self.0.set(false);
            self.1.borrow_mut().push("hide");
        }
        fn open(&self) {
            self.0.set(true);
            self.1.borrow_mut().push("open");
        }
        fn activate(&self, _token: String) {
            self.0.set(true);
            self.1.borrow_mut().push("activate");
        }
    }

    /// A platform that never reports focus: show, hide, show, hide, each click doing the
    /// opposite of the one before, and a hidden window never counted as in front.
    #[test]
    fn repeated_clicks_alternate_without_any_focus_event() {
        let mut app = RiverApp::detached();
        let w = Flip(std::cell::Cell::new(false), Default::default());
        for _ in 0..3 {
            apply_toggle(&mut app, &w, Instant::now(), None);
            assert!(app.window_in_front(), "shown");
            apply_toggle(&mut app, &w, Instant::now(), None);
            assert!(!app.window_in_front(), "a hidden window is not in front");
        }
        assert_eq!(
            *w.1.borrow(),
            ["open", "hide", "open", "hide", "open", "hide"]
        );
    }

    use river_app::notify::UnreadRoom;

    fn room(key: &str, name: &str, count: usize) -> UnreadRoom {
        UnreadRoom {
            key: key.into(),
            name: name.into(),
            count,
        }
    }

    fn labels(view: &View) -> Vec<String> {
        menu_model(view)
            .into_iter()
            .map(|e| match e {
                Entry::Status(t) => format!("status:{t}"),
                Entry::Separator => "---".into(),
                Entry::Item { label, checked, .. } => match checked {
                    None => label,
                    Some(on) => format!("{label}[{}]", if on { "x" } else { " " }),
                },
            })
            .collect()
    }

    fn live() -> View {
        View {
            connection: Some(Connection::Connected),
            menu: TrayMenu {
                start_at_login: Some(false),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn nothing_unread_has_no_room_lines_and_no_mark_all() {
        assert_eq!(
            labels(&live()),
            [
                "status:Connected",
                "---",
                "Open River",
                "Do Not Disturb[ ]",
                "Start River when I log in[ ]",
                "---",
                "Quit",
            ]
        );
    }

    #[test]
    fn unread_rooms_come_first_each_with_its_count_then_mark_all_read() {
        let mut v = live();
        v.menu.unread_rooms = vec![room("a", "Alpha", 3), room("b", "Beta", 12)];
        let l = labels(&v);
        assert_eq!(
            l[..5],
            [
                "status:Connected",
                "Alpha (3)",
                "Beta (12)",
                "Mark all as read",
                "---"
            ]
        );
        let m = menu_model(&v);
        assert!(matches!(&m[1], Entry::Item { action: Action::OpenRoom(k), .. } if k == "a"));
        assert!(matches!(
            &m[3],
            Entry::Item {
                action: Action::MarkAllRead,
                ..
            }
        ));
    }

    #[test]
    fn a_long_room_name_is_cut() {
        let mut v = live();
        v.menu.unread_rooms = vec![room("a", &"x".repeat(100), 1)];
        let Entry::Item { label, .. } = &menu_model(&v)[1] else {
            panic!("a room line")
        };
        assert!(label.chars().count() <= ROOM_NAME_CHARS + 4, "{label}");
        assert!(label.contains('…') && label.ends_with(" (1)"));
    }

    #[test]
    fn do_not_disturb_and_login_show_their_state_and_the_update_item_appears_when_ready() {
        let mut v = live();
        v.menu.dnd = true;
        v.menu.dnd_switch = true;
        v.menu.start_at_login = Some(true);
        v.menu.update_ready = true;
        assert_eq!(
            labels(&v),
            [
                "status:Connected",
                "---",
                "Open River",
                "Do Not Disturb[x]",
                "Start River when I log in[x]",
                "Update available - restart",
                "---",
                "Quit",
            ]
        );
        // Where the shell has no login item, there is no such line.
        v.menu.start_at_login = None;
        assert!(!labels(&v).iter().any(|l| l.starts_with("Start River")));
    }

    #[test]
    fn the_status_line_says_the_connection_in_the_tooltips_words() {
        for c in [
            Connection::Connecting,
            Connection::Reconnecting,
            Connection::Unreachable,
            Connection::NotApproved,
        ] {
            let mut v = live();
            v.connection = Some(c);
            assert_eq!(labels(&v)[0], format!("status:{}", c.text()));
            assert!(
                tooltip(&v).contains(c.text()),
                "same wording as the tooltip"
            );
        }
        let mut v = live();
        v.connection = None;
        assert_eq!(labels(&v)[0], "status:Connecting");
    }

    #[test]
    fn the_status_line_is_text_and_quit_is_last() {
        let m = menu_model(&live());
        assert!(matches!(m[0], Entry::Status(_)));
        assert!(matches!(
            m.last(),
            Some(Entry::Item {
                action: Action::Quit,
                ..
            })
        ));
    }

    #[test]
    fn the_menu_is_rebuilt_only_when_something_it_shows_changes() {
        let t = Tracker::default();
        let menu = |n| TrayMenu {
            unread_rooms: vec![room("a", "A", n)],
            ..Default::default()
        };
        assert!(t.change(|v| v.menu = menu(1)).is_some());
        assert_eq!(t.change(|v| v.menu = menu(1)), None, "the same menu");
        assert!(t.change(|v| v.menu = menu(2)).is_some());
        assert!(t.change(|v| v.menu.dnd = true).is_some());
        assert_eq!(t.change(|v| v.menu.dnd = true), None);
    }

    #[test]
    fn do_not_disturb_dims_the_logo_and_keeps_the_count_visible() {
        let plain = plain();
        let on = View {
            menu: TrayMenu {
                dnd: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let dim = icon_for(&plain, &on);
        assert_ne!(dim, plain);
        for (d, p) in dim.as_chunks::<4>().0.iter().zip(plain.as_chunks::<4>().0) {
            assert_eq!(d[..3], p[..3], "colour unchanged");
            assert!(d[3] < p[3] || p[3] == 0, "more transparent");
            assert!(f32::from(d[3]) <= f32::from(p[3]) * DIMMED_ALPHA + 1.0);
        }
        let off = View::default();
        assert_eq!(icon_for(&plain, &off), plain, "not dimmed without it");
        // The count stays as bright as on a plain icon.
        let counted = View {
            unread: 4,
            ..on.clone()
        };
        let badge = icon_for(&plain, &counted);
        let mid = (SIDE - 18) * SIDE + SIDE - 18;
        assert_eq!(badge[mid * 4 + 3], 255, "the badge is opaque");
        assert_eq!(
            badge[mid * 4..mid * 4 + 4],
            badged(&plain, 4)[mid * 4..mid * 4 + 4]
        );
    }

    #[test]
    fn direct_messages_get_a_row_and_count_toward_mark_all_read() {
        let mut v = live();
        v.menu.dm_unread = 2;
        assert_eq!(
            labels(&v)[..4],
            [
                "status:Connected",
                "Direct messages (2)",
                "Mark all as read",
                "---"
            ]
        );
        v.menu.unread_rooms = vec![room("a", "Alpha", 3)];
        assert_eq!(
            labels(&v)[1..4],
            ["Alpha (3)", "Direct messages (2)", "Mark all as read"]
        );
    }

    #[test]
    fn a_schedule_alone_is_a_line_of_text_and_a_switch_is_a_tick() {
        let mut v = live();
        v.menu.dnd = true;
        let l = labels(&v);
        assert!(
            l.contains(&"status:Do Not Disturb (scheduled)".to_owned()),
            "{l:?}"
        );
        assert!(!l.iter().any(|x| x.starts_with("Do Not Disturb[")));
        v.menu.dnd_switch = true;
        assert!(labels(&v).contains(&"Do Not Disturb[x]".to_owned()));
    }

    #[test]
    fn an_item_keeps_its_id_across_rebuilds_and_the_id_names_its_action() {
        let mut a = live();
        a.menu.unread_rooms = vec![room("k1", "One", 1)];
        let mut b = a.clone();
        b.menu.unread_rooms = vec![room("k1", "One", 9), room("k2", "Two", 1)];
        let ids = |v: &View| -> Vec<String> {
            menu_model(v)
                .into_iter()
                .filter_map(|e| match e {
                    Entry::Item { action, .. } => Some(action.id()),
                    _ => None,
                })
                .collect()
        };
        assert!(ids(&b).contains(&"room:k1".to_owned()));
        assert!(
            ids(&a)
                .iter()
                .all(|i| ids(&b).contains(i) || i.starts_with("room:"))
        );
        for v in [&a, &b] {
            for e in menu_model(v) {
                if let Entry::Item { action, .. } = e {
                    assert_eq!(Action::from_id(&action.id()), Some(action));
                }
            }
        }
        assert_eq!(
            Action::from_id("room:"),
            Some(Action::OpenRoom(String::new()))
        );
        assert_eq!(Action::from_id("nonsense"), None);
    }

    #[test]
    fn a_forced_menu_update_draws_even_if_nothing_changed_and_a_plain_one_does_not() {
        let t = Tracker::default();
        let menu = TrayMenu {
            dnd: true,
            ..Default::default()
        };
        assert!(t.apply_menu(menu.clone(), false).is_some(), "a change");
        assert!(
            t.apply_menu(menu.clone(), false).is_none(),
            "nothing changed"
        );
        let forced = t.apply_menu(menu.clone(), true).expect("forced");
        assert_eq!(forced.menu, menu);
    }
}
