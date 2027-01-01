//! The Message history dialog: the messages saved on the user's own node for
//! one room ([`crate::message_history`]), newest at the bottom, loaded as the
//! reader scrolls up, and a search over all of them. Read-only.

use crate::components::app::{CURRENT_ROOM, ROOMS};
use crate::components::conversation::message_to_html_with_mentions;
use crate::message_history::{older, save_now};
use crate::util::display_name::sanitize_display_name;
use crate::util::name_collision::{room_names, tag_tooltip, tagged, tags_by_name};
use crate::util::{date_separator_labels, local_message_date, local_today, signal_guard};
use dioxus::prelude::*;
use dioxus_free_icons::icons::fa_solid_icons::FaXmark;
use dioxus_free_icons::Icon;
use ed25519_dalek::VerifyingKey;
use river_core::history::{matches, member_id, member_text, Reader, Record};
use std::collections::HashMap;
use std::rc::Rc;

/// The room whose history is open.
static OPEN: GlobalSignal<Option<VerifyingKey>> = Global::new(|| None);

/// Messages loaded at a time.
const PAGE: usize = 60;
/// Messages searched between two looks at whether the search still matters.
const SEARCH_STEP: usize = 100;
/// Matches shown before asking for more.
const MATCHES: usize = 100;
const TYPING_PAUSE_MS: u64 = 250;
/// How near the oldest loaded message the reader gets, in pixels, before
/// older ones are loaded.
const NEAR_OLDEST: f64 = 400.0;

/// Open the history of the room on screen.
pub(crate) fn open_current() {
    crate::util::defer(|| {
        let room = CURRENT_ROOM.peek().owner_key;
        *OPEN.write() = room;
    });
}

fn close() {
    crate::util::defer(|| *OPEN.write() = None);
}

/// Always mounted; renders nothing while closed.
#[component]
pub fn MessageHistory() -> Element {
    let Some(room) = *OPEN.read() else {
        return rsx! {};
    };
    rsx! { HistoryPanel { key: "{bs58::encode(room.as_bytes()).into_string()}", room } }
}

/// A list that fills from a [`Reader`], newest first.
#[derive(Clone, Copy, PartialEq)]
struct Feed {
    records: Signal<Vec<Rc<Record>>>,
    loading: Signal<bool>,
    done: Signal<bool>,
    failed: Signal<bool>,
}

fn use_feed() -> Feed {
    Feed {
        records: use_signal(Vec::new),
        loading: use_signal(|| false),
        done: use_signal(|| false),
        failed: use_signal(|| false),
    }
}

type SharedReader = Rc<futures::lock::Mutex<Reader>>;

impl Feed {
    fn clear(mut self) {
        self.records.write().clear();
        self.done.set(false);
        self.failed.set(false);
    }

    /// Load until `enough`, adding the records `keep` picks. Once `current`
    /// says the feed has moved on to another reader, stops and leaves it alone.
    async fn load(
        mut self,
        reader: SharedReader,
        step: usize,
        keep: impl Fn(&Record) -> bool,
        enough: impl Fn(&[Rc<Record>]) -> bool,
        current: impl Fn() -> bool,
    ) {
        let mut reader = reader.lock().await;
        if !current() {
            return;
        }
        self.loading.set(true);
        self.failed.set(false);
        while !reader.done() && !enough(&self.records.peek()) {
            let page = older(&mut reader, step).await;
            if !current() {
                return;
            }
            match page {
                Ok(page) => {
                    let kept: Vec<_> = page.into_iter().filter(&keep).map(Rc::new).collect();
                    if !kept.is_empty() {
                        self.records.write().extend(kept);
                    }
                }
                Err(e) => {
                    dioxus::logger::tracing::warn!("Message history not read: {e}");
                    self.failed.set(true);
                    break;
                }
            }
        }
        self.done.set(reader.done());
        self.loading.set(false);
    }
}

fn row_id(message: &[u8]) -> String {
    format!("history-message-{}", bs58::encode(message).into_string())
}

fn scroll_to_row(id: &str) {
    #[cfg(target_arch = "wasm32")]
    if let Some(row) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
    {
        row.scroll_into_view();
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = id;
}

fn room_name(room: &VerifyingKey) -> String {
    signal_guard::anchor();
    let Ok(rooms) = ROOMS.try_read() else {
        signal_guard::schedule_nudge();
        return String::new();
    };
    rooms
        .map
        .get(room)
        .map(|r| r.display_name())
        .unwrap_or_default()
}

#[component]
fn HistoryPanel(room: VerifyingKey) -> Element {
    let history = use_feed();
    let found = use_feed();
    let mut query = use_signal(String::new);
    // Which search is the current one.
    let mut search = use_signal(|| 0u32);
    // The match the reader asked to see among its neighbours.
    let mut target = use_signal(|| None::<Vec<u8>>);
    let reader: SharedReader =
        use_hook(|| Rc::new(futures::lock::Mutex::new(Reader::new(room.as_bytes()))));
    let mut search_reader = use_signal(|| None::<SharedReader>);
    let on_close = use_callback(move |_| close());

    let load_page = use_callback({
        let reader = reader.clone();
        move |_: ()| {
            if *history.loading.peek() || *history.done.peek() {
                return;
            }
            let want = history.records.peek().len() + PAGE;
            let reader = reader.clone();
            spawn(async move {
                history
                    .load(reader, PAGE, |_| true, |r| r.len() >= want, || true)
                    .await;
            });
        }
    });
    use_hook(|| {
        let reader = reader.clone();
        let mut loading = history.loading;
        loading.set(true);
        spawn(async move {
            // So that there is no gap between the room and its history.
            save_now().await;
            history
                .load(reader, PAGE, |_| true, |r| r.len() >= PAGE, || true)
                .await;
        })
    });

    let load_matches = use_callback(move |_: ()| {
        let Some(reader) = search_reader.peek().clone() else {
            return;
        };
        let run = *search.peek();
        let words = query.peek().clone();
        let want = found.records.peek().len() + MATCHES;
        spawn(async move {
            found
                .load(
                    reader,
                    SEARCH_STEP,
                    |m| matches(m, &words),
                    |r| r.len() >= want,
                    || *search.peek() == run,
                )
                .await;
        });
    });
    let mut set_query = move |text: String| {
        query.set(text);
        let run = *search.peek() + 1;
        search.set(run);
        target.set(None);
        found.clear();
        let wanted = !query.peek().trim().is_empty();
        let mut loading = found.loading;
        loading.set(wanted);
        if !wanted {
            return;
        }
        search_reader.set(Some(Rc::new(futures::lock::Mutex::new(Reader::new(
            room.as_bytes(),
        )))));
        spawn(async move {
            crate::util::sleep(crate::util::millis(TYPING_PAUSE_MS)).await;
            if *search.peek() == run {
                load_matches.call(());
            }
        });
    };
    let show_in_history = use_callback({
        move |id: Vec<u8>| {
            set_query(String::new());
            target.set(Some(id.clone()));
            let reader = reader.clone();
            spawn(async move {
                let wanted = || target.peek().as_ref() == Some(&id);
                // A page read is always kept: the reader does not go back.
                let enough = |r: &[Rc<Record>]| !wanted() || r.iter().any(|m| m.id == id);
                history.load(reader, PAGE, |_| true, enough, || true).await;
                // Once the rows are in the page.
                crate::util::sleep(crate::util::millis(50)).await;
                if wanted() {
                    scroll_to_row(&row_id(&id));
                }
            });
        }
    });

    let searching = !query.read().trim().is_empty();
    let feed = if searching { found } else { history };
    let records = feed.records.read().clone();
    let (loading, done, failed) = ((feed.loading)(), (feed.done)(), (feed.failed)());
    let count = records.len();
    let status = match (searching, loading, failed) {
        (_, _, true) => "Some messages could not be read from your node.".to_string(),
        (true, true, _) => "Searching\u{2026}".to_string(),
        (true, _, _) if count == 0 => "No saved message matches.".to_string(),
        (true, _, _) if !done => format!("The newest {count} matches"),
        (true, _, _) if count == 1 => "1 match".to_string(),
        (true, _, _) => format!("{count} matches"),
        (false, true, _) => "Loading\u{2026}".to_string(),
        (false, _, _) if count == 0 => "No messages saved yet.".to_string(),
        (false, _, _) => String::new(),
    };

    // Oldest first, for the day above a message.
    let dates: Vec<_> = records
        .iter()
        .rev()
        .map(|m| local_message_date(m.time))
        .collect();
    let mut days = date_separator_labels(&dates, local_today());
    days.reverse();
    // The list starts mid-day until everything is loaded.
    let names = shown_names(&room, &records);
    let quoted: HashMap<&[u8], &Rc<Record>> =
        records.iter().map(|m| (m.id.as_slice(), m)).collect();
    let rows: Vec<(Rc<Record>, ShownName, Option<String>, Option<String>)> = records
        .iter()
        .zip(days)
        .map(|(m, day)| {
            let quote = m
                .reply_to
                .as_ref()
                .and_then(|id| quoted.get(id.as_slice()))
                .map(|q| format!("{}: {}", names[&person(q)].plain(), snippet(&q.text)));
            (m.clone(), names[&person(m)].clone(), day, quote)
        })
        .collect();
    let name = room_name(&room);

    rsx! {
        div { class: "fixed inset-0 z-50 flex items-center justify-center",
            crate::modal_a11y::DialogA11yGuard {
                dialog_id: "message-history".to_string(),
                on_close: Some(on_close),
            }
            div { class: "absolute inset-0 bg-black/50", onclick: move |_| close() }
            div {
                id: "message-history",
                "data-testid": "message-history",
                role: "dialog",
                "aria-modal": "true",
                "aria-label": "Message history",
                tabindex: "-1",
                class: "relative z-10 w-full max-w-2xl mx-3 h-[85dvh] flex flex-col bg-panel rounded-xl shadow-xl border border-border outline-none",
                div { class: "flex items-center justify-between px-5 pt-4 pb-2",
                    div { class: "min-w-0",
                        h1 { class: "text-[16px] font-semibold text-text", "Message history" }
                        p { class: "text-[13px] text-text-muted truncate", "{name}" }
                    }
                    button {
                        r#type: "button",
                        "data-testid": "message-history-close",
                        class: "p-1.5 rounded-lg text-text-muted hover:text-text hover:bg-surface transition-colors",
                        title: "Close",
                        "aria-label": "Close",
                        onclick: move |_| close(),
                        span { "aria-hidden": "true", Icon { icon: FaXmark, width: 16, height: 16 } }
                    }
                }
                div { class: "px-5 pb-3 border-b border-border",
                    input {
                        r#type: "search",
                        "data-testid": "message-history-search",
                        class: "w-full px-3 py-2 rounded-xl bg-surface border border-border text-text text-[15px] placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent",
                        placeholder: "Search messages and names",
                        "aria-label": "Search messages and names",
                        value: "{query}",
                        oninput: move |evt| set_query(evt.value()),
                    }
                    p {
                        "data-testid": "message-history-note",
                        class: "mt-2 text-[13px] text-text-muted",
                        "River saves the messages it sees while it is open. Any that came and went while it was closed are missing."
                    }
                }
                // Above the list, so that a reader at the newest message sees it.
                div {
                    "data-testid": "message-history-status",
                    role: "status",
                    class: if status.is_empty() { "sr-only" } else { "px-5 py-2 text-[13px] text-text-muted" },
                    "{status}"
                }
                // Newest first in the page, drawn from the bottom up: older
                // messages added at the end do not move what is on screen.
                ul {
                    "data-testid": "message-history-list",
                    class: "flex-1 min-h-0 overflow-y-auto flex flex-col-reverse px-5 py-3",
                    onscroll: move |evt: Event<ScrollData>| {
                        // Counted from the bottom, so zero or below.
                        let scrolled = evt.scroll_top().abs();
                        let room = f64::from(evt.scroll_height() - evt.client_height());
                        if !searching && !failed && room - scrolled < NEAR_OLDEST {
                            load_page.call(());
                        }
                    },
                    for (m , name , day , quote) in rows {
                        HistoryRow {
                            key: "{row_id(&m.id)}",
                            marked: target.read().as_ref() == Some(&m.id),
                            record: m,
                            name,
                            day,
                            quote,
                            on_open: searching.then_some(show_in_history),
                        }
                    }
                    if !done && (count > 0 || failed) && !(searching && loading) {
                        li { class: "flex justify-center py-2",
                            button {
                                r#type: "button",
                                "data-testid": "message-history-more",
                                class: "px-3 py-1.5 rounded-lg text-[13px] text-link hover:bg-surface transition-colors",
                                // Scrolling to it loads more; the click is for
                                // a list too short to scroll, and after an error.
                                onvisible: move |evt: Event<VisibleData>| {
                                    let seen = evt.data().is_intersecting().unwrap_or(false);
                                    if seen && !searching && !failed {
                                        load_page.call(());
                                    }
                                },
                                onclick: move |_| {
                                    if searching { load_matches.call(()) } else { load_page.call(()) }
                                },
                                if failed {
                                    "Try again"
                                } else if searching {
                                    "Older matches"
                                } else {
                                    "Older messages"
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// An author as the dialog names them.
#[derive(Clone, PartialEq)]
struct ShownName {
    name: String,
    /// The start of their member id, if another name looks like theirs.
    tag: Option<String>,
}

impl ShownName {
    fn plain(&self) -> String {
        tagged(&self.name, self.tag.as_deref())
    }
}

/// The author's id and the name saved with the message.
fn person(m: &Record) -> (&[u8], &str) {
    (&m.author, &m.nickname)
}

/// The names of the authors of `records`, tagged where one looks like another
/// author's or another current member's.
fn shown_names<'a>(
    room: &VerifyingKey,
    records: &'a [Rc<Record>],
) -> HashMap<(&'a [u8], &'a str), ShownName> {
    signal_guard::anchor();
    let members: Vec<(Vec<u8>, String)> = match ROOMS.try_read() {
        Ok(rooms) => rooms.map.get(room).map_or(Vec::new(), |r| {
            room_names(&r.room_state, room, &r.secrets)
                .names()
                .filter_map(|(id, name)| Some((member_id(&id), name?.to_string())))
                .collect()
        }),
        Err(_) => {
            signal_guard::schedule_nudge();
            Vec::new()
        }
    };
    let authors: HashMap<(&[u8], &str), String> = records
        .iter()
        .map(|m| person(m))
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .map(|(id, name)| {
            let shown = if name.trim().is_empty() {
                String::new()
            } else {
                sanitize_display_name(name)
            };
            ((id, name), shown)
        })
        .collect();
    let people = members
        .iter()
        .map(|(id, name)| (id.as_slice(), name.as_str()))
        .chain(authors.iter().map(|((id, _), name)| (*id, name.as_str())))
        .filter(|(_, name)| !name.is_empty());
    let tags = tags_by_name(people, member_text);
    authors
        .iter()
        .map(|(author, name)| {
            let shown = ShownName {
                name: if name.is_empty() {
                    "Member".to_string()
                } else {
                    name.clone()
                },
                tag: tags.get(&(author.0, name.as_str())).cloned(),
            };
            (*author, shown)
        })
        .collect()
}

/// The start of a message on one line, with mentions as `@name`.
fn snippet(text: &str) -> String {
    let plain = river_core::mention::render_plaintext_transformed(
        text,
        |_| None,
        |name| sanitize_display_name(&name),
    );
    let line = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut short: String = line.chars().take(100).collect();
    if short.len() < line.len() {
        short.push('\u{2026}');
    }
    short
}

#[component]
fn HistoryRow(
    record: Rc<Record>,
    name: ShownName,
    day: Option<String>,
    quote: Option<String>,
    marked: bool,
    on_open: Option<Callback<Vec<u8>>>,
) -> Element {
    let html = message_to_html_with_mentions(&record.text, &HashMap::new(), None);
    let time = crate::util::format_utc_as_local_time(record.time);
    let full = crate::util::format_utc_as_full_datetime(record.time);
    let plain = name.plain();
    let id = record.id.clone();
    rsx! {
        li {
            id: "{row_id(&record.id)}",
            "data-testid": "message-history-item",
            "data-marked": if marked { "true" },
            class: if marked { "py-1.5 px-2 -mx-2 rounded-lg bg-surface" } else { "py-1.5" },
            if let Some(day) = day {
                div {
                    "data-testid": "message-history-day",
                    class: "pb-2 text-center text-xs text-text-muted",
                    "{day}"
                }
            }
            div { class: "flex items-baseline gap-2 text-[13px]",
                span { class: "min-w-0 truncate font-semibold text-text", "{name.name}" }
                if let Some(tag) = &name.tag {
                    span {
                        "data-testid": "message-history-name-tag",
                        class: "flex-shrink-0 text-xs text-text-muted",
                        title: tag_tooltip(&name.name),
                        "\u{b7} {tag}"
                    }
                }
                span { class: "flex-shrink-0 text-xs text-text-muted", title: "{full}", "{time}" }
                if let Some(on_open) = on_open {
                    button {
                        r#type: "button",
                        "data-testid": "message-history-show",
                        class: "ml-auto flex-shrink-0 text-xs text-link hover:underline",
                        "aria-label": "Show this message by {plain} in the history",
                        onclick: move |_| on_open.call(id.clone()),
                        "Show in history"
                    }
                }
            }
            if let Some(quote) = quote {
                div {
                    "data-testid": "message-history-quote",
                    class: "pl-2 border-l-2 border-border text-[13px] text-text-muted truncate",
                    "{quote}"
                }
            }
            div { class: "msg-body text-[15px] leading-[22px] text-text-message",
                div {
                    class: "prose prose-sm dark:prose-invert max-w-none [overflow-wrap:anywhere]",
                    dangerous_inner_html: "{html}",
                }
                if record.edited.is_some() {
                    span { class: "text-xs text-text-muted", "(edited)" }
                }
            }
        }
    }
}
