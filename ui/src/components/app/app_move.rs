//! River's move to a new web address (freenet/freenet-core#6568).
//!
//! The node tells a delegate which app address is calling, and the chat
//! delegate files everything under it. River moves once, to an address signed
//! with post-quantum keys. From [`LAST_GENERATION_BEFORE_MOVE`]'s successor on,
//! the delegate gives both addresses the same storage. Older generations never
//! heard of the new address and always answer it as if they held nothing.
//!
//! So at the new address River never asks them (an empty answer would be
//! recorded as "nothing to migrate", in storage the old address shares). If the
//! journal does not show that their data was copied, it links to the old
//! address, where they do answer. The page there copies the data as on any load
//! and then, once [`MOVED`] is on, sends the user to the new address.
//!
//! This is why the old address must keep serving River, not a page that only
//! forwards: it is the one place that can read the older generations.

use super::freenet_api::migration_journal;
use dioxus::logger::tracing::{info, warn};
use dioxus::prelude::*;
use freenet_migrate::JournalStatus;

/// Whether River has moved: the page at the old address offers the new one,
/// and goes there by itself once everything is copied. Turn on only in the
/// release published at both addresses (backlog #1449).
pub(crate) const MOVED: bool = false;

/// River's first address, and the one it moves to. The chat delegate has the
/// same two (`app_address.rs`); a test keeps them equal.
pub(crate) const RIVER_APP: &str = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
pub(crate) const RIVER_APP_NEXT: &str = "GG5tGcBPGmRpGhNsyyo961pwxzjch4TmFBFkPtpvQacF";

/// The last registered delegate generation that does not know the new address
/// (V44). If another re-key is published before the one that knows it, this
/// must become that newer generation.
const LAST_GENERATION_BEFORE_MOVE: [u8; 32] = [
    0x58, 0x6a, 0x64, 0x18, 0x1e, 0x33, 0x4b, 0x72, 0x35, 0x53, 0xfc, 0x02, 0x52, 0x98, 0x21, 0x5d,
    0x91, 0xa3, 0x44, 0x6c, 0x8d, 0xa4, 0x4e, 0xed, 0x29, 0x1e, 0xc0, 0xff, 0x7a, 0x80, 0xb6, 0x10,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Address {
    /// The first address, or a page that is not served by a node (a
    /// development server, a native test).
    First,
    Next,
}

/// The contract id in a page path the node serves (`/v1/contract/web/<id>/`).
pub(crate) fn contract_id_in(pathname: &str) -> Option<&str> {
    let rest = ["/v1/contract/web/", "/v2/contract/web/"]
        .iter()
        .find_map(|marker| pathname.strip_prefix(marker))?;
    let id = rest.split(['/', '?', '#']).next()?;
    (!id.is_empty()).then_some(id)
}

/// Whether `id` is one of River's own addresses.
pub(crate) fn is_river(id: &str) -> bool {
    id == RIVER_APP || id == RIVER_APP_NEXT
}

fn address_of(pathname: &str) -> Address {
    match contract_id_in(pathname) {
        Some(RIVER_APP_NEXT) => Address::Next,
        _ => Address::First,
    }
}

/// The address this page was opened from.
#[cfg(target_arch = "wasm32")]
pub(crate) fn here() -> Address {
    static HERE: std::sync::OnceLock<Address> = std::sync::OnceLock::new();
    *HERE.get_or_init(|| {
        let path = web_sys::window().and_then(|w| w.location().pathname().ok());
        address_of(&path.unwrap_or_default())
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn here() -> Address {
    Address::First
}

/// The registry index of the first generation that answers the new address. A
/// registry without [`LAST_GENERATION_BEFORE_MOVE`] has none.
fn first_to_answer_next(table: &[([u8; 32], [u8; 32])]) -> usize {
    table
        .iter()
        .position(|(key, _)| *key == LAST_GENERATION_BEFORE_MOVE)
        .map_or(table.len(), |last| last + 1)
}

/// The generations in `asked` (registry indexes) that can answer a page at
/// `address`.
pub(crate) fn answering(
    address: Address,
    table: &[([u8; 32], [u8; 32])],
    mut asked: Vec<usize>,
) -> Vec<usize> {
    if address == Address::Next {
        let first = first_to_answer_next(table);
        asked.retain(|&i| i >= first);
    }
    asked
}

// ---------------------------------------------------------------------------
// What was copied
// ---------------------------------------------------------------------------

/// What is known of the older generations' data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Copied {
    /// Some generation that may hold data has not been copied in full.
    No,
    /// Every generation was copied, held nothing, or was not on this node when
    /// last asked.
    Yes,
    /// The same, and every absent one was absent often enough to believe it.
    ForGood,
}

/// By the migration journal, and by whether the generations it leaves out (the
/// archived ones, `archived_recovery`) are still to be searched.
pub(crate) fn copied(status: &JournalStatus, archived_pending: bool) -> Copied {
    if archived_pending {
        return Copied::No;
    }
    match status {
        JournalStatus::Complete { .. } => Copied::ForGood,
        JournalStatus::Incomplete { pending, .. } => {
            let least_absent = pending.iter().map(|p| p.absent_streak).min().unwrap_or(0);
            if status.interrupted_import() || least_absent == 0 {
                Copied::No
            } else if least_absent < migration_journal::CADENCE_ABSENT_STREAK {
                Copied::Yes
            } else {
                Copied::ForGood
            }
        }
        _ => Copied::No,
    }
}

/// At the new address: whether the older generations' data reached the shared
/// storage. `None` until the journal was read.
pub(crate) static COPIED_HERE: GlobalSignal<Option<Copied>> = Global::new(|| None);

/// At the new address: whether to tell the user that older rooms may still
/// have to be fetched from the old one. An unread journal counts: an empty
/// list must not look final while nothing says it is.
pub(crate) fn rooms_may_be_at_first_address(address: Address, copied: Option<Copied>) -> bool {
    address == Address::Next && !matches!(copied, Some(Copied::Yes | Copied::ForGood))
}

/// [`rooms_may_be_at_first_address`] from the live state.
pub(crate) fn show_first_address_link() -> bool {
    if here() != Address::Next {
        return false;
    }
    crate::util::signal_guard::anchor();
    let Ok(copied) = COPIED_HERE.try_read().map(|c| *c) else {
        crate::util::signal_guard::schedule_nudge();
        return false;
    };
    rooms_may_be_at_first_address(Address::Next, copied)
}

/// The path of River at its first address.
pub(crate) fn first_address_path() -> String {
    format!("/v1/contract/web/{RIVER_APP}/")
}

/// The journal of this page load was begun. At the new address, read what it
/// says of the generations that cannot answer here. At the old one, start
/// waiting for the moment the user can be sent on.
pub(crate) fn on_journal_begun() {
    match here() {
        Address::Next => crate::util::safe_spawn_local(async {
            let result = migration_journal::copied_from_every_generation().await;
            let result = result.unwrap_or_else(|e| {
                warn!("app move: could not read what was copied: {e}");
                Copied::No
            });
            crate::util::defer(move || *COPIED_HERE.write() = Some(result));
        }),
        Address::First if MOVED => leave_when_copied(),
        Address::First => {}
    }
}

// ---------------------------------------------------------------------------
// Leaving the old address
// ---------------------------------------------------------------------------

/// What the page at the old address knows when it decides whether to leave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Settled {
    /// This load read every stored room, and no load worker, sweep or search
    /// for archived generations runs.
    pub(crate) loaded: bool,
    /// A walk is running, or the sweep merged something the journal does not
    /// show yet.
    pub(crate) copying: bool,
    pub(crate) copied: Option<Copied>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Leave {
    /// Still copying: say nothing yet.
    Wait,
    /// Offer the new address, but leave the choice to the user.
    Offer(Copied),
    /// Save, read back, and go.
    Go,
}

pub(crate) fn leave(s: Settled) -> Leave {
    match s.copied {
        Some(copied) if s.loaded && !s.copying => match copied {
            Copied::ForGood => Leave::Go,
            other => Leave::Offer(other),
        },
        _ => Leave::Wait,
    }
}

/// The new address's path for a page opened with `search` and `hash`: the same
/// query and fragment, byte for byte, without the node's and River's own
/// parameters.
pub(crate) fn next_address_path(search: &str, hash: &str) -> String {
    let query: Vec<&str> = search
        .trim_start_matches('?')
        .split('&')
        .filter(|pair| {
            let name = pair.split('=').next().unwrap_or("");
            !pair.is_empty() && !["__sandbox", "_rgen", "_reload"].contains(&name)
        })
        .collect();
    let mark = if query.is_empty() { "" } else { "?" };
    format!(
        "/v1/contract/web/{RIVER_APP_NEXT}/{mark}{}{hash}",
        query.join("&")
    )
}

/// The banner at the old address (`None`: none).
pub(crate) static MOVE_OFFER: GlobalSignal<Option<Copied>> = Global::new(|| None);

const POLL_MS: u32 = 1_000;

/// Wait for the load and the copying to settle, then offer the new address or
/// go there. Once per page load.
fn leave_when_copied() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    crate::util::safe_spawn_local(async {
        loop {
            crate::util::sleep(std::time::Duration::from_millis(POLL_MS.into())).await;
            let offer = match leave(migration_journal::settled_now()) {
                Leave::Wait => continue,
                Leave::Offer(copied) => copied,
                Leave::Go => Copied::ForGood,
            };
            crate::util::defer(move || *MOVE_OFFER.write() = Some(offer));
            // A reader who is writing something keeps the page and the banner.
            if offer == Copied::ForGood && !super::freenet_api::generation_watch::user_is_busy_now()
            {
                match save_and_check().await {
                    Ok(()) => go_to_next_address(),
                    Err(e) => warn!("app move: staying at the old address: {e}"),
                }
            }
            break;
        }
    });
}

/// Save, read back, and ask the stored records once more: they know of a
/// generation that was found since the last walk.
async fn save_and_check() -> Result<(), String> {
    super::chat_delegate::save_rooms_and_read_back().await?;
    match migration_journal::copied_from_every_generation().await? {
        Copied::ForGood => Ok(()),
        other => Err(format!("the stored records say otherwise ({other:?})")),
    }
}

/// Open River at its new address in this tab.
pub(crate) fn go_to_next_address() {
    info!("app move: opening River's new address");
    super::freenet_api::generation_watch::open_path(next_address_path);
}

fn offer_text(copied: Copied) -> &'static str {
    match copied {
        Copied::No => {
            "River has moved to a new address. Your rooms come with you, but some from older \
             versions may not have been copied yet. You can come back here for them."
        }
        Copied::Yes | Copied::ForGood => {
            "River has moved to a new address. Your rooms come with you."
        }
    }
}

/// Shown at the old address once the user's data is where the new one reads it.
#[component]
pub fn MoveBanner() -> Element {
    crate::util::signal_guard::anchor();
    let Ok(offer) = MOVE_OFFER.try_read().map(|o| *o) else {
        crate::util::signal_guard::schedule_nudge();
        return rsx! {};
    };
    let Some(offer) = offer else {
        return rsx! {};
    };
    rsx! {
        div {
            role: "status",
            "aria-live": "polite",
            "data-testid": "move-banner",
            class: "fixed top-[4.5rem] left-1/2 -translate-x-1/2 z-50 w-[calc(100%-1rem)] max-w-xl \
                    px-4 py-3 rounded-lg shadow-lg bg-surface border border-border text-text text-sm \
                    flex flex-wrap items-center gap-3",
            span { class: "flex-1 min-w-[12rem]", {offer_text(offer)} }
            button {
                "data-testid": "move-banner-open",
                class: "px-3 py-1.5 rounded-md bg-surface hover:bg-surface-hover border border-border-hover text-text font-medium",
                onclick: move |_| go_to_next_address(),
                "Open the new address"
            }
        }
    }
}

/// At the new address, in the room list: the way to rooms it cannot read.
#[component]
pub fn FirstAddressLink() -> Element {
    rsx! {
        a {
            "data-testid": "room-list-first-address-link",
            class: "mt-1 px-3 py-1 rounded-lg text-xs text-accent hover:underline",
            href: first_address_path(),
            target: "_blank",
            rel: "noopener noreferrer",
            "Get rooms from River's old address"
        }
    }
}

#[cfg(test)]
#[path = "app_move_tests.rs"]
mod tests;
