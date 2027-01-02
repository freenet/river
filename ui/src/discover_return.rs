//! The way back to the Discover list from a room opened there: the "Back to
//! Discover" control, the browser's Back and Forward, and the search, tags and
//! scroll position the list is shown with again.
//!
//! River runs in the gateway's sandboxed iframe, whose opaque origin forbids
//! changing the address but not adding history entries without one. Opening a
//! card marks the current entry as Discover's and adds one for the room, so
//! Back reaches this page as a `popstate` and nothing reloads: the shell around
//! the iframe sees no navigation of its own. The shell's own `hash` message
//! cannot do this, because it replaces the entry.
//!
//! All of it lasts only as long as the page: browsing leaves no trace in
//! storage (see [`crate::discover_view`]).

use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use std::sync::Mutex;

/// The room on screen that was opened from a Discover card, if that is how it
/// was opened. Cleared wherever the viewer closes.
pub static FROM_DISCOVER: GlobalSignal<Option<VerifyingKey>> = Global::new(|| None);

/// Where the reader was in the list.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Place {
    pub query: String,
    pub tags: Vec<String>,
    pub all_tags: bool,
    pub scroll_top: f64,
}

/// Not a signal: the view keeps its own signals and only starts from this, so
/// recording a scroll position draws nothing again.
static PLACE: Mutex<Option<Place>> = Mutex::new(None);

pub fn place() -> Place {
    PLACE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

pub fn remember(change: impl FnOnce(&mut Place)) {
    change(
        PLACE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(Place::default),
    );
}

/// The list was left other than through a card: it starts over next time.
pub fn forget() {
    *PLACE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// What a browser history entry of ours shows.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    Discover,
    /// A room opened from a card, by its base58 owner key.
    Room(String),
}

const DISCOVER_ENTRY: &str = "river:discover";
const ROOM_ENTRY: &str = "river:discover-room:";

impl Entry {
    fn to_state(&self) -> String {
        match self {
            Entry::Discover => DISCOVER_ENTRY.to_string(),
            Entry::Room(owner) => format!("{ROOM_ENTRY}{owner}"),
        }
    }

    fn from_state(state: &str) -> Option<Entry> {
        if state == DISCOVER_ENTRY {
            return Some(Entry::Discover);
        }
        state
            .strip_prefix(ROOM_ENTRY)
            .map(|owner| Entry::Room(owner.to_string()))
    }
}

#[cfg(target_arch = "wasm32")]
fn history() -> Option<web_sys::History> {
    web_sys::window()?.history().ok()
}

/// The history entry the page is on, if it is one of ours.
fn current_entry() -> Option<Entry> {
    #[cfg(target_arch = "wasm32")]
    {
        Entry::from_state(&history()?.state().ok()?.as_string()?)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    /// The address a card was last opened at.
    static OPENED_AT: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(target_arch = "wasm32")]
fn address() -> Option<String> {
    web_sys::window()?.location().href().ok()
}

/// Whether Back from a card's room reached the list's entry without its state.
/// WebKit drops the state when the page around the iframe was reloaded while
/// the iframe had entries of its own. A step to another fragment has no state
/// either, but it changes the address.
#[cfg(target_arch = "wasm32")]
fn list_entry_lost_its_state() -> bool {
    let no_state = history()
        .and_then(|h| h.state().ok())
        .is_some_and(|state| state.is_null());
    let in_room = FROM_DISCOVER.try_peek().is_ok_and(|from| from.is_some());
    no_state && in_room && OPENED_AT.with_borrow(|at| at.is_some() && *at == address())
}

/// Record that a card was opened, so Back returns to the list. No address is
/// given: the sandboxed iframe may not change it.
pub fn room_opened(owner_key: &str) {
    // On a room's entry already (it was closed, and Discover opened again from
    // the rail): the one before it is Discover's, so reuse it.
    let reuse = matches!(current_entry(), Some(Entry::Room(_)));
    let room = Entry::Room(owner_key.to_string()).to_state();
    #[cfg(target_arch = "wasm32")]
    if let Some(history) = history() {
        OPENED_AT.set(address());
        let result = if reuse {
            history.replace_state(&room.into(), "")
        } else {
            history
                .replace_state(&Entry::Discover.to_state().into(), "")
                .and_then(|()| history.push_state(&room.into(), ""))
        };
        if let Err(e) = result {
            dioxus::logger::tracing::warn!("Discover: no history entry for the room: {e:?}");
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (reuse, room);
}

/// How long a second press of the control is ignored, in milliseconds.
#[cfg(target_arch = "wasm32")]
const REPEAT_PRESS_MS: f64 = 1000.0;

#[cfg(target_arch = "wasm32")]
thread_local! {
    /// When the control was last pressed, until a room is shown again.
    static PRESSED_AT: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
}

/// A room from a card is on screen, so the control may be pressed again.
pub fn room_shown() {
    #[cfg(target_arch = "wasm32")]
    PRESSED_AT.set(None);
}

/// The "Back to Discover" control: the browser's own Back when that leads to
/// the list, so using the control does not pile up entries.
pub fn back_to_discover() {
    // Back takes effect later, and until then this still looks like the room's
    // entry: a double click would go back twice, and so out of River.
    #[cfg(target_arch = "wasm32")]
    {
        let now = js_sys::Date::now();
        let repeat = |at: f64| (0.0..REPEAT_PRESS_MS).contains(&(now - at));
        if PRESSED_AT.get().is_some_and(repeat) {
            return;
        }
        PRESSED_AT.set(Some(now));
    }
    if matches!(current_entry(), Some(Entry::Room(_))) {
        #[cfg(target_arch = "wasm32")]
        if history().is_some_and(|h| h.back().is_ok()) {
            return;
        }
    }
    crate::components::discover::open_discover();
}

/// Follow the browser's Back and Forward between the list and a room opened
/// from it. Installed once, for the life of the page.
#[cfg(target_arch = "wasm32")]
pub fn install_history_listener() {
    use std::cell::Cell;
    use wasm_bindgen::prelude::*;
    thread_local! {
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
    }
    if INSTALLED.replace(true) {
        return;
    }
    let Some(window) = web_sys::window() else {
        return;
    };
    let cb = Closure::wrap(Box::new(move || match current_entry() {
        Some(Entry::Discover) => crate::components::discover::return_to_discover(),
        Some(Entry::Room(owner)) => {
            crate::util::defer(move || crate::components::discover::show_room(&owner))
        }
        None if list_entry_lost_its_state() => crate::components::discover::return_to_discover(),
        None => {}
    }) as Box<dyn Fn()>);
    let _ = window.add_event_listener_with_callback("popstate", cb.as_ref().unchecked_ref());
    cb.forget();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_history_entry_reads_back_as_written_and_others_are_ignored() {
        for entry in [Entry::Discover, Entry::Room("3xYz".into())] {
            assert_eq!(Entry::from_state(&entry.to_state()), Some(entry));
        }
        for other in ["", "river", "river:discover-rooms", "https://example.org"] {
            assert_eq!(Entry::from_state(other), None, "{other}");
        }
    }

    #[test]
    fn the_place_is_kept_until_forgotten() {
        forget();
        remember(|p| p.query = "garden".into());
        remember(|p| p.tags = vec!["hobby".into()]);
        remember(|p| p.all_tags = true);
        remember(|p| p.scroll_top = 120.0);
        assert_eq!(
            place(),
            Place {
                query: "garden".into(),
                tags: vec!["hobby".into()],
                all_tags: true,
                scroll_top: 120.0,
            }
        );
        forget();
        assert_eq!(place(), Place::default());
    }
}
