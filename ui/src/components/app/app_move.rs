//! River's move to a new web address (freenet/freenet-core#6568).
//!
//! The node tells a delegate which app address is calling, and the chat
//! delegate files everything under it. River moves once, to an address signed
//! with post-quantum keys. From [`LAST_GENERATION_BEFORE_MOVE`]'s successor on,
//! the delegate gives both addresses the same storage. Older generations never
//! heard of the new address and always answer it as if they held nothing. Only
//! a page at the old address can copy what they hold.
//!
//! So one record, [`MOVE_RECORD_KEY`], says that this was done. The page at the
//! old address writes it once its copying has settled. The page at the new
//! address stays closed ([`MoveGate`]) until it finds the record: a room joined
//! there before the copy would win over the older one, with its key. It opens
//! without the detour when the node holds no older generation at all.
//!
//! This is why the old address must keep serving River, not a page that only
//! forwards. Once [`MOVED`] is on, that page sends the user to the new address
//! when the record is written.

use super::freenet_api::archived_recovery::{self, ArchiveIo};
use super::freenet_api::delegate_migration::{
    get_current, put_current, NodeDelegateChannel, RiverDelegateChannel,
};
use super::freenet_api::migration_journal::JournalSession;
use super::freenet_api::{generation_watch, migration_journal};
use dioxus::logger::tracing::{info, warn};
use dioxus::prelude::*;
use freenet_migrate::JournalStatus;
use freenet_stdlib::prelude::{CodeHash, DelegateKey};

/// Whether River has moved: the page at the old address offers the new one, and
/// goes there by itself once everything is copied. Turn on only in the release
/// published at both addresses (backlog #1449).
pub(crate) const MOVED: bool = false;

/// River's first address, and the one it moves to. The chat delegate has the
/// same two (`app_address.rs`); a test keeps them equal.
pub(crate) const RIVER_APP: &str = "raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv";
pub(crate) const RIVER_APP_NEXT: &str = "GG5tGcBPGmRpGhNsyyo961pwxzjch4TmFBFkPtpvQacF";

/// The last registered delegate generation that does not know the new address
/// (V44). If another re-key is published before the one that knows it, this
/// must become that newer generation.
pub(crate) const LAST_GENERATION_BEFORE_MOVE: [u8; 32] = [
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
    #[cfg(test)]
    return tests::HERE.get();
    #[cfg(not(test))]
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
// The record
// ---------------------------------------------------------------------------

/// In the current delegate: what the generations up to
/// [`LAST_GENERATION_BEFORE_MOVE`] held was copied, or needs no copying. Its
/// value says why, for a reader of a bug report; only its presence counts.
pub(crate) const MOVE_RECORD_KEY: &[u8] = b"__river_address_move__";

const COPIED: &[u8] = b"copied";
const NOTHING_INSTALLED: &[u8] = b"nothing installed";
/// The user chose to go on although something may be left behind.
const CHOSEN: &[u8] = b"chosen";

/// Whether the record is in the current delegate, or in one of `earlier`
/// (newest first), from where it is copied: a re-key starts with an empty store.
async fn find_record<C: RiverDelegateChannel>(
    channel: &C,
    current: &DelegateKey,
    earlier: &[DelegateKey],
) -> Result<bool, String> {
    let key = || MOVE_RECORD_KEY.to_vec();
    if get_current(channel, current, key()).await?.is_some() {
        return Ok(true);
    }
    for generation in earlier {
        // One that is not installed or stays silent proves nothing.
        if let Ok(Some(value)) = get_current(channel, generation, key()).await {
            put_current(channel, current, key(), &value).await?;
            return Ok(true);
        }
    }
    Ok(false)
}

async fn write_record(value: &[u8]) -> Result<(), String> {
    let current = super::chat_delegate::current_delegate_key();
    put_current(
        &NodeDelegateChannel,
        &current,
        MOVE_RECORD_KEY.to_vec(),
        value,
    )
    .await
}

/// The journal of this page load was begun, so the current delegate answers.
pub(crate) fn on_journal_begun() {
    match here() {
        Address::Next => check_gate(),
        Address::First => settle(),
    }
}

// ---------------------------------------------------------------------------
// The new address: closed until the record is there
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    Checking,
    /// The node holds older generations, and nothing says they were copied.
    Fetch,
    /// The node did not answer.
    Failed,
    Open,
}

static GATE: GlobalSignal<Gate> = Global::new(|| match here() {
    Address::First => Gate::Open,
    Address::Next => Gate::Checking,
});

/// Whether River may be used on this page.
pub(crate) fn gate_open() -> bool {
    crate::util::signal_guard::anchor();
    match GATE.try_read() {
        Ok(gate) => *gate == Gate::Open,
        Err(_) => {
            crate::util::signal_guard::schedule_nudge();
            here() == Address::First
        }
    }
}

/// Once open, it stays open: closing it would take River from under the user.
fn gate_after(now: Gate, found: Gate) -> Gate {
    if now == Gate::Open {
        now
    } else {
        found
    }
}

fn set_gate(gate: Gate) {
    crate::util::defer(move || {
        let now = *GATE.peek();
        let next = gate_after(now, gate);
        if next != now {
            *GATE.write() = next;
        }
    });
}

/// What the page at the new address finds. `blind`: the generations that
/// cannot answer it. They are only asked whether they are installed.
async fn gate_for<C: RiverDelegateChannel, IO: ArchiveIo>(
    channel: &C,
    io: &IO,
    current: &DelegateKey,
    earlier: &[DelegateKey],
    blind: &[DelegateKey],
) -> Result<Gate, String> {
    if find_record(channel, current, earlier).await? {
        return Ok(Gate::Open);
    }
    if archived_recovery::none_installed(io, blind).await? {
        let key = MOVE_RECORD_KEY.to_vec();
        put_current(channel, current, key, NOTHING_INSTALLED).await?;
        return Ok(Gate::Open);
    }
    Ok(Gate::Fetch)
}

fn check_gate() {
    crate::util::safe_spawn_local(async {
        let keys = |rows: Vec<([u8; 32], [u8; 32])>| -> Vec<DelegateKey> {
            let key = |(k, h)| DelegateKey::new(k, CodeHash::new(h));
            rows.into_iter().rev().map(key).collect()
        };
        let gate = gate_for(
            &NodeDelegateChannel,
            &archived_recovery::LiveIo,
            &super::chat_delegate::current_delegate_key(),
            &keys(archived_recovery::asked_pairs()),
            &keys(blind_generations()),
        )
        .await;
        set_gate(gate.unwrap_or_else(|e| {
            warn!("app move: could not check for older rooms: {e}");
            Gate::Failed
        }));
    });
}

/// The registered generations that cannot answer the new address, oldest
/// first, without those that never could run.
fn blind_generations() -> Vec<([u8; 32], [u8; 32])> {
    let table = super::chat_delegate::legacy_delegate_pairs();
    table[..first_to_answer_next(table)]
        .iter()
        .filter(|(key, _)| !archived_recovery::KNOWN_DEAD.contains(key))
        .copied()
        .collect()
}

/// How long "Checking" may show before the page says that the node is silent.
const CHECK_TIMEOUT_MS: u64 = 45_000;

fn arm_check_timeout() {
    use std::sync::atomic::{AtomicU32, Ordering};
    // Only the newest timer counts, so "Try again" gets its full time.
    static ARMED: AtomicU32 = AtomicU32::new(0);
    let mine = ARMED.fetch_add(1, Ordering::Relaxed) + 1;
    crate::util::safe_spawn_local(async move {
        crate::util::sleep(std::time::Duration::from_millis(CHECK_TIMEOUT_MS)).await;
        crate::util::defer(move || {
            if ARMED.load(Ordering::Relaxed) == mine && *GATE.peek() == Gate::Checking {
                *GATE.write() = Gate::Failed;
            }
        });
    });
}

// ---------------------------------------------------------------------------
// The old address: copy, record, and go
// ---------------------------------------------------------------------------

/// Where this page load's copying stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Copying {
    Running,
    /// It ended, and something may be left: a generation was silent, an import
    /// was cut short or refused.
    Incomplete,
    /// Every generation on this node was copied or held nothing.
    Done,
}

/// What decides [`Copying`], as it stands now (`migration_journal::page_load`).
/// Whatever copies between generations must be in here.
#[derive(Clone, Debug)]
pub(crate) struct PageLoad {
    /// The journal was begun, and the walk and the top-up it calls for asked for.
    pub(crate) walk_decided: bool,
    /// The search of the archived generations ran, or was not needed.
    pub(crate) search_ended: bool,
    /// The current room set was read whole.
    pub(crate) rooms_read: bool,
    pub(crate) load_workers: u32,
    /// The sweep has generations left to ask.
    pub(crate) sweep_pacing: bool,
    /// A walk or a top-up is wanted or running.
    pub(crate) driver_busy: bool,
    /// An archived generation may hold something that was not copied or decided
    /// on (`archived_recovery::left_unread`).
    pub(crate) archived_unread: bool,
    pub(crate) journal: JournalSession,
}

pub(crate) fn copying(load: &PageLoad) -> Copying {
    let journal = &load.journal;
    let ended = load.walk_decided
        && load.search_ended
        && load.rooms_read
        && load.load_workers == 0
        && !load.sweep_pacing
        && !load.driver_busy
        && !journal.walk_in_flight
        && !journal.walk_status_unknown
        && !journal.sweep_flagged_since_status;
    let Some(status) = journal.status.as_ref().filter(|_| ended) else {
        return Copying::Running;
    };
    let begun = matches!(
        status,
        JournalStatus::Complete { .. } | JournalStatus::Incomplete { .. }
    );
    if begun
        && !load.archived_unread
        && !journal.topup_failed
        && !status.interrupted_import()
        && status.rejected_items() == 0
        && !migration_journal::a_pending_predecessor_may_hold_data(status)
    {
        Copying::Done
    } else {
        Copying::Incomplete
    }
}

/// Asks the page at the old address to look for rooms and to stay.
const LOOK_PARAM: &str = "_look";

/// The path of River at `id`, for a page opened with `search` and `hash`: the
/// same query and fragment, byte for byte, without the node's and River's own
/// parameters.
pub(crate) fn path_at(id: &str, search: &str, hash: &str) -> String {
    let query: Vec<&str> = search
        .trim_start_matches('?')
        .split('&')
        .filter(|pair| {
            let name = pair.split('=').next().unwrap_or("");
            !pair.is_empty() && !["__sandbox", "_rgen", "_reload", LOOK_PARAM].contains(&name)
        })
        .collect();
    let mark = if query.is_empty() { "" } else { "?" };
    format!("/v1/contract/web/{id}/{mark}{}{hash}", query.join("&"))
}

/// The query of this page's URL.
fn page_search() -> String {
    #[cfg(target_arch = "wasm32")]
    if let Some(search) = web_sys::window().and_then(|w| w.location().search().ok()) {
        return search;
    }
    String::new()
}

fn asked_to_look(search: &str) -> bool {
    let mut pairs = search.trim_start_matches('?').split('&');
    pairs.any(|pair| pair.split('=').next() == Some(LOOK_PARAM))
}

/// Whether an invitation in this page's link is left for the new address, which
/// gets the same link. Accepted here while older rooms are still being copied,
/// it could replace the user's key for a room they already have.
pub(crate) fn leaves_invitations_to_next() -> bool {
    MOVED && here() == Address::First && !asked_to_look(&page_search())
}

/// The user asked for rooms from older versions at the new address: only the
/// old one can look. Returns whether this page is the new one.
pub(crate) fn look_at_first_address() -> bool {
    if here() != Address::Next {
        return false;
    }
    open(|_, _| format!("{}?{LOOK_PARAM}=1", path_at(RIVER_APP, "", "")));
    true
}

/// The banner at the old address: whether the copying is done (`None`: no
/// banner).
static OFFER: GlobalSignal<Option<bool>> = Global::new(|| None);

/// A move that the node's page refused (a link too long for it, say) or that
/// could not be recorded: offer an ordinary link to this path instead.
static PLAIN_LINK: GlobalSignal<Option<String>> = Global::new(|| None);

const POLL_MS: u64 = 1_000;
/// How long a page load may take to settle before the offer shows regardless.
const SETTLE_MAX_MS: u64 = 300_000;

/// Wait for this page load's copying to end and record it. Once [`MOVED`] is
/// on, then offer the new address or go there. Once per page load.
fn settle() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    crate::util::safe_spawn_local(async {
        let stay = asked_to_look(&page_search());
        if MOVED && stay {
            archived_recovery::look_again();
        }
        let mut waited = 0;
        let mut offered = false;
        loop {
            let over = match migration_journal::copying_now() {
                Copying::Done => break,
                Copying::Incomplete => true,
                Copying::Running => waited >= SETTLE_MAX_MS,
            };
            // Keep waiting: a reconnect, or a decision on an older identity,
            // may still end it.
            if MOVED && over && !offered {
                offered = true;
                crate::util::defer(|| *OFFER.write() = Some(false));
            }
            crate::util::sleep(std::time::Duration::from_millis(POLL_MS)).await;
            waited += POLL_MS;
        }
        let recorded = record_copied().await;
        if !MOVED {
            return;
        }
        crate::util::defer(move || *OFFER.write() = Some(recorded));
        // Not once the banner is up, or while the reader is writing something:
        // then they go when they choose to.
        if recorded && !stay && !offered && !generation_watch::user_is_busy_now() {
            go_to_next_address(COPIED).await;
        }
    });
}

/// Record that the copying is done, after saving what it brought.
async fn record_copied() -> bool {
    let current = super::chat_delegate::current_delegate_key();
    let result = match find_record(&NodeDelegateChannel, &current, &[]).await {
        Ok(true) => Ok(()),
        _ => save_and_record(COPIED).await,
    };
    if let Err(e) = &result {
        warn!("app move: could not record what was copied: {e}");
    }
    result.is_ok()
}

async fn save_and_record(value: &[u8]) -> Result<(), String> {
    // A save of no rooms still stores the room index, and the next re-key would
    // take that for data to copy.
    let (tx, rx) = futures::channel::oneshot::channel();
    crate::util::defer(move || {
        let rooms = super::ROOMS.peek();
        let _ = tx.send(rooms.map.is_empty() && rooms.removed_rooms.is_empty());
    });
    if !rx.await.unwrap_or(false) {
        super::chat_delegate::flush_rooms_to_delegate().await?;
    }
    write_record(value).await
}

async fn go_to_next_address(why: &[u8]) {
    match save_and_record(why).await {
        Ok(()) => open(|search, hash| path_at(RIVER_APP_NEXT, search, hash)),
        Err(e) => {
            warn!("app move: could not save before leaving: {e}");
            offer_plain_link(|search, hash| path_at(RIVER_APP_NEXT, search, hash));
        }
    }
}

/// Open another address in this tab, or offer a link to it if that fails.
fn open(path: impl Fn(&str, &str) -> String + Clone + 'static) {
    info!("app move: opening River's other address");
    if !generation_watch::open_path(path.clone()) {
        offer_plain_link(path);
    }
}

fn offer_plain_link(path: impl FnOnce(&str, &str) -> String) {
    let target = generation_watch::path_for_this_page(path);
    crate::util::defer(move || *PLAIN_LINK.write() = Some(target));
}

// ---------------------------------------------------------------------------
// What the user sees
// ---------------------------------------------------------------------------

const BUTTON: &str = "px-3 py-1.5 rounded-md bg-surface hover:bg-surface-hover border \
                      border-border-hover text-text font-medium";

fn offer_text(done: bool) -> &'static str {
    if done {
        "River has moved to a new address. Your rooms come with you."
    } else {
        "River has moved to a new address. Something from older versions may still be only here. \
         Reload this page to try again. If you go on without it and join a room you had before, \
         you will be a new member there."
    }
}

/// The link that replaces a button whose move failed.
#[component]
fn PlainLink() -> Element {
    let target = PLAIN_LINK.try_read().ok().and_then(|t| t.clone());
    rsx! {
        if let Some(target) = target {
            a {
                "data-testid": "move-plain-link",
                class: "text-accent hover:underline",
                href: target,
                target: "_blank",
                rel: "noopener noreferrer",
                "Open it in a new tab"
            }
        }
    }
}

/// At the old address, once the copying has ended.
#[component]
pub fn MoveBanner() -> Element {
    crate::util::signal_guard::anchor();
    let Ok(offer) = OFFER.try_read().map(|o| *o) else {
        crate::util::signal_guard::schedule_nudge();
        return rsx! {};
    };
    let Some(done) = offer else {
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
            span { class: "flex-1 min-w-[12rem]", {offer_text(done)} }
            button {
                "data-testid": "move-banner-open",
                class: BUTTON,
                onclick: move |_| {
                    let why = if done { COPIED } else { CHOSEN };
                    crate::util::safe_spawn_local(go_to_next_address(why));
                },
                "Open the new address"
            }
            PlainLink {}
        }
    }
}

/// `(heading, explanation)` of the closed page.
fn gate_text(gate: Gate) -> (&'static str, &'static str) {
    match gate {
        Gate::Checking | Gate::Open => ("Opening River", "Checking this node for your rooms."),
        Gate::Fetch => (
            "River has a new address",
            "River was used on this node before. Open its old address once: it brings your rooms \
             here and then sends you back.",
        ),
        Gate::Failed => (
            "Your node did not answer",
            "River could not check this node for your rooms. Make sure Freenet is running, then \
             try again.",
        ),
    }
}

/// The whole page at the new address until [`gate_open`].
#[component]
pub fn MoveGate() -> Element {
    use_hook(arm_check_timeout);
    crate::util::signal_guard::anchor();
    let Ok(gate) = GATE.try_read().map(|g| *g) else {
        crate::util::signal_guard::schedule_nudge();
        return rsx! {};
    };
    let (heading, text) = gate_text(gate);
    rsx! {
        main {
            "data-testid": "move-gate",
            class: "app-root bg-bg flex flex-col items-center justify-center gap-4 px-6 text-center",
            div { role: "status", "aria-live": "polite", class: "max-w-md space-y-2",
                h1 { class: "text-lg font-semibold text-text", "{heading}" }
                p { class: "text-sm text-text-muted", "{text}" }
            }
            if gate == Gate::Fetch {
                button {
                    "data-testid": "move-gate-fetch",
                    class: BUTTON,
                    onclick: move |_| open(|search, hash| path_at(RIVER_APP, search, hash)),
                    "Bring my rooms here"
                }
                button {
                    "data-testid": "move-gate-skip",
                    class: "text-xs text-text-muted hover:text-text",
                    onclick: move |_| crate::util::safe_spawn_local(async {
                        set_gate(match write_record(CHOSEN).await {
                            Ok(()) => Gate::Open,
                            Err(_) => Gate::Failed,
                        });
                    }),
                    "Start without my older rooms"
                }
                p { class: "text-xs text-text-muted max-w-md",
                    "If you start without them and join a room you had before, you will be a new \
                     member there."
                }
            }
            if gate == Gate::Failed {
                button {
                    "data-testid": "move-gate-retry",
                    class: BUTTON,
                    onclick: move |_| {
                        set_gate(Gate::Checking);
                        arm_check_timeout();
                        check_gate();
                    },
                    "Try again"
                }
            }
            PlainLink {}
        }
    }
}

#[cfg(test)]
#[path = "app_move_tests.rs"]
pub(super) mod tests;
