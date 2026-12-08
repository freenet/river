use crate::components::icons::{
    line_icon, REACT_ICON_PATH, REPLY_TARGET_ICON_PATH, SEND_ICON_PATH,
};
use dioxus::prelude::*;
use std::cell::Cell;
use std::rc::Rc;
use wasm_bindgen::JsCast;

use super::emoji_picker::EmojiPicker;
use super::markdown::{truncate_accessible_snippet, ACCESSIBLE_SNIPPET_MAX_CHARS};
use super::mention::{
    apply_mention_selection, handle_mention_keydown, update_mention_from_input,
    MentionAutocomplete, MentionDropdown,
};
use super::{message_action_label, ReplyContext};
use river_core::room_state::member::MemberId;
use river_core::room_state::message::RoomMessageBody;

/// Encoded `content_len()` the draft will have when sent — the measure the
/// contract enforces (`max_message_size` bounds encoded bytes, not typed
/// text). Mirrors `handle_send_message`'s body construction: replies embed
/// the quoted author + preview, private rooms add the AES-GCM tag. Gating on
/// `text.len()` instead silently lost messages in the encoding-overhead gap
/// (the contract prunes them after the draft is already cleared).
fn measure_draft(text: &str, reply: Option<&ReplyContext>, is_private: bool) -> usize {
    match reply {
        Some(r) => RoomMessageBody::measure_reply(
            text,
            r.message_id.clone(),
            &r.author_name,
            &r.content_preview,
            is_private,
        ),
        None => RoomMessageBody::measure_text(text, is_private),
    }
}

/// Size the composer to its content on engines without `field-sizing: content`
/// (Firefox ESR 140 / Tor Browser, Safari < 26.2). CSS `max-height` is the cap.
///
/// This runs on every keystroke, so the DOM access pattern is the whole cost.
/// Collapsing to `height: auto` before every measurement — the obvious
/// implementation — puts a style write immediately before a `scrollHeight`
/// read, which forces a synchronous layout, and then writes again; measured at
/// ~3 layouts per keystroke and ~6.6 ms of layout + style per keystroke under a
/// 6x CPU throttle (freenet/river#468). The measuring read is unavoidable. Both
/// writes usually are not:
///
/// `scrollHeight` reports `max(content height, clientHeight)`, so it is exactly
/// the content height while the content OVERFLOWS the box, and saturates at the
/// box height once it fits. We set `height` to the content's padding-box height
/// while `box-sizing: border-box` counts the textarea's borders inside that
/// number, so a correctly-sized composer sits its border-width short of its own
/// content and keeps reporting `scrollHeight > clientHeight`. Typing therefore
/// measures in place: no collapse, and no write at all while the height is
/// unchanged.
///
/// `scrollHeight == clientHeight` means the content stopped overflowing, i.e.
/// it shrank below the box. That is the one case where the measurement carries
/// no information and the collapse has to be paid for.
///
/// Note the asymmetry that makes the fast path safe: it is taken only when the
/// content overflows, i.e. only when the box is too SHORT, so it can never
/// leave a stale too-tall composer behind.
///
/// # This is a trade, not a free win
///
/// When the fast path applies the cost is one forced layout and no writes; when
/// it does not, the probing read is wasted and the collapse forces a SECOND
/// layout, which is worse than collapsing unconditionally. So the fast path has
/// to be the common case, and that depends on the textarea's CSS, not on this
/// function. Four properties are load-bearing:
///
/// - `box-sizing: border-box` and a non-zero `border`, which together create the
///   slack that makes a content-sized box report `scrollHeight > clientHeight`;
/// - `min-height` and `line-height`, which must not conflict — one line of text
///   plus the vertical padding has to EXCEED `min-h-[44px]`, or min-height owns
///   the box, the two metrics come out equal, and the fast path never applies.
///
/// The `min-height` half is not hypothetical. `tailwind.css` clamps the body
/// font to 13px below 768px; at the default `line-height: 1.5` that is a 19.5px
/// line box, so a phone-width composer measured 41.5px natural against a 44px
/// minimum, and every keystroke on a phone paid two forced layouts instead of
/// one — the opposite of this function's purpose, on the weakest hardware. The
/// explicit `leading-6` on the textarea is what keeps one line above the
/// minimum at every body font size. Do not remove it as "cosmetic".
///
/// Pinned by the Playwright test `Composer auto-resize cost (#468, JS
/// fallback)`, which runs at BOTH a desktop and a phone viewport and asserts
/// `scrollHeight > clientHeight` before relying on it — pinning one viewport
/// is what let the mobile regression through, since `test.use({viewport})`
/// overrides the project's device viewport and so varies the engine without
/// varying the layout regime.
fn auto_resize_message_input() {
    let Some(el) = get_message_textarea() else {
        return;
    };
    if sizes_itself(&el) {
        return;
    }
    let style = el.style();

    // The reads come off one layout; no write separates them.
    let scroll_height = el.scroll_height();
    let cap = max_height_px(&el);
    let content_height = if scroll_height > el.client_height() {
        scroll_height
    } else {
        style.set_property("height", "auto").ok();
        el.scroll_height()
    };

    let target = format!("{content_height}px");
    // Skip a no-op write: its style invalidation is the bulk of the
    // per-keystroke cost. After a collapse the inline value is `auto`, so that
    // branch always writes.
    if style.get_property_value("height").unwrap_or_default() != target {
        style.set_property("height", &target).ok();
    }

    // Below the cap, `hidden` removes the border slack's ~2px scroll range.
    let overflow = if cap.is_some_and(|max| f64::from(content_height) >= max) {
        "auto"
    } else {
        "hidden"
    };
    if style.get_property_value("overflow-y").unwrap_or_default() != overflow {
        style.set_property("overflow-y", overflow).ok();
    }
}

/// Computed `field-sizing == "content"`, cached on the first call. Computed style,
/// not `CSS.supports`, so a stylesheet (the #468 test's) can force the fallback.
fn sizes_itself(el: &web_sys::HtmlTextAreaElement) -> bool {
    thread_local! {
        static NATIVE: std::cell::OnceCell<bool> = const { std::cell::OnceCell::new() };
    }
    NATIVE.with(|native| {
        *native.get_or_init(|| computed_style(el, "field-sizing").is_some_and(|v| v == "content"))
    })
}

/// The composer's resolved `max-height` in px, or `None` for `none`.
fn max_height_px(el: &web_sys::HtmlTextAreaElement) -> Option<f64> {
    computed_style(el, "max-height")?
        .strip_suffix("px")?
        .parse()
        .ok()
}

/// One computed-style property of `el`, or `None` if it can't be read.
fn computed_style(el: &web_sys::Element, prop: &str) -> Option<String> {
    web_sys::window()?
        .get_computed_style(el)
        .ok()??
        .get_property_value(prop)
        .ok()
}

fn get_message_textarea() -> Option<web_sys::HtmlTextAreaElement> {
    web_sys::window()?
        .document()?
        .get_element_by_id("message-input")?
        .dyn_into::<web_sys::HtmlTextAreaElement>()
        .ok()
}

fn focus_element_by_id(id: &str) {
    if let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
        .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
    {
        let _ = el.focus();
    }
}

fn focus_is_element(id: &str) -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
        .is_some_and(|active| active.id() == id)
}

fn focus_is_inside_element(id: &str) -> bool {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return false;
    };
    let Some(container) = doc.get_element_by_id(id) else {
        return false;
    };
    let Some(active) = doc.active_element() else {
        return false;
    };
    container.contains(Some(&active))
}

/// Compute the live-region status text and `#message-input` `aria-label` for
/// the current reply state.
fn composer_reply_status(reply: Option<&ReplyContext>, cancelled: bool) -> (String, String) {
    match reply {
        Some(ctx) => {
            let snippet =
                truncate_accessible_snippet(&ctx.content_preview, ACCESSIBLE_SNIPPET_MAX_CHARS);
            let announcement = message_action_label("Replying", "to", &ctx.author_name, &snippet);
            let author = ctx.author_name.trim();
            let label = if author.is_empty() {
                "Reply".to_string()
            } else {
                format!("Reply to {author}")
            };
            (announcement, label)
        }
        None => {
            let announcement = if cancelled {
                "Reply cancelled".to_string()
            } else {
                String::new()
            };
            (announcement, "Message".to_string())
        }
    }
}

/// Message input component that owns its own state.
/// This isolates keystroke handling from the parent component,
/// preventing expensive re-renders of the message list on each keystroke.
#[component]
pub fn MessageInput(
    handle_send_message: EventHandler<(String, Option<ReplyContext>)>,
    replying_to: Signal<Option<ReplyContext>>,
    reply_focus_seq: Signal<u64>,
    on_request_edit_last: EventHandler<()>,
    /// Maximum message content size in bytes (from room configuration).
    /// Bounds the ENCODED content (`RoomMessageBody::content_len`), which is
    /// what the contract validates — not the raw typed text.
    max_message_size: usize,
    /// Whether the room is private (encrypted): private bodies carry the
    /// AES-GCM tag, which counts toward the encoded size.
    is_private: bool,
    /// Mentionable members (id, current nickname), excluding self, sorted by
    /// name. Drives the `@` autocomplete. Changes only when membership changes,
    /// so it does not affect keystroke-level re-rendering.
    members: Vec<(MemberId, String)>,
) -> Element {
    // Own the message state locally - keystrokes only re-render this component
    let mut message_text = use_signal(crate::public_join::take_carried_draft);
    let mut show_emoji_picker = use_signal(|| false);
    let mut mention = use_signal(|| None as Option<MentionAutocomplete>);
    let mut reply_cancelled_notice = use_signal(|| false);
    let mut cancel_focus_seq = use_signal(|| 0u64);
    let mut emoji_btn_focus_seq = use_signal(|| 0u64);

    // Move focus AFTER Dioxus commits the updated DOM (both when starting or
    // switching a reply, when cancelling via the Cancel reply button or Escape,
    // and when Escape closes the emoji picker from inside the picker), so
    // screen readers announce the updated `aria-label` and never lose focus to
    // `document.body`. Each cursor is wrapped in `Rc<Cell<u64>>` so `use_hook`
    // clones the `Rc` handle rather than detaching a fresh `Cell` each render.
    {
        let applied_reply_seq = use_hook(|| Rc::new(Cell::new(*reply_focus_seq.peek())));
        let applied_cancel_seq = use_hook(|| Rc::new(Cell::new(0u64)));
        let applied_emoji_seq = use_hook(|| Rc::new(Cell::new(0u64)));
        use_effect(move || {
            let r_seq = *reply_focus_seq.read();
            let c_seq = *cancel_focus_seq.read();
            let e_seq = *emoji_btn_focus_seq.read();
            let mut focus_textarea = false;
            if r_seq != applied_reply_seq.get() {
                applied_reply_seq.set(r_seq);
                if reply_cancelled_notice.try_peek().is_ok_and(|n| *n) {
                    if let Ok(mut n) = reply_cancelled_notice.try_write() {
                        *n = false;
                    }
                }
                focus_textarea = true;
            }
            if c_seq != applied_cancel_seq.get() {
                applied_cancel_seq.set(c_seq);
                focus_textarea = true;
            }
            let focus_emoji_btn = e_seq != applied_emoji_seq.get();
            applied_emoji_seq.set(e_seq);
            if focus_textarea {
                if let Some(el) = get_message_textarea() {
                    let _ = el.focus();
                }
            } else if focus_emoji_btn {
                focus_element_by_id("composer-emoji-button");
            }
        });
    }

    let mut send_message = move || {
        let text = message_text.peek().to_string();
        let within_limit =
            measure_draft(&text, replying_to.peek().as_ref(), is_private) <= max_message_size;
        if !text.is_empty() && within_limit {
            let reply_ctx = replying_to.peek().clone();
            message_text.set(String::new());
            replying_to.set(None);
            reply_cancelled_notice.set(false);
            mention.set(None);
            handle_send_message.call((text, reply_ctx));
            // Defer resize so it runs after Dioxus flushes the cleared value to the DOM;
            // measuring scrollHeight synchronously here still sees the pre-send content.
            crate::util::defer(auto_resize_message_input);
        }
    };

    // Handle emoji selection - insert at end of message
    let handle_emoji_select = move |emoji: String| {
        let current = message_text.peek().to_string();
        message_text.set(format!("{}{}", current, emoji));
        if *reply_cancelled_notice.peek() {
            reply_cancelled_notice.set(false);
        }
    };

    // Once per render, for the counter and Send; `send_message` re-measures on click.
    let encoded_bytes = measure_draft(
        &message_text.read(),
        replying_to.read().as_ref(),
        is_private,
    );
    let over_limit = encoded_bytes > max_message_size;

    let (reply_announcement, composer_aria_label) =
        composer_reply_status(replying_to.read().as_ref(), *reply_cancelled_notice.read());
    let (mention_open, mention_active_desc) = {
        let mention_state = mention.read();
        (
            mention_state.is_some(),
            super::mention::active_option_id("message-input-mention-listbox", &mention_state),
        )
    };

    rsx! {
        // Backdrop for emoji picker - outside the message bar to avoid z-index issues
        if show_emoji_picker() {
            div {
                class: "fixed inset-0 z-40",
                onclick: move |_| crate::util::defer(move || show_emoji_picker.set(false)),
            }
        }
        // Backdrop for the @mention dropdown: a click anywhere outside the
        // message bar dismisses it (the bar sits at z-50, above this z-40
        // layer, so clicks inside the textarea/buttons are unaffected).
        if mention.read().is_some() {
            div {
                class: "fixed inset-0 z-40",
                // Defer the signal mutation off the event tick per the Dioxus
                // WASM signal-safety rule (.claude/rules/dioxus-signal-safety.md).
                onclick: move |_| crate::util::defer(move || mention.set(None)),
            }
        }
        div {
            class: "flex-shrink-0 bg-panel relative z-50",
            "data-testid": "message-composer",
            // Escape anywhere inside the composer follows:
            // @mention dropdown (handled first on textarea with stop_propagation)
            // -> emoji picker (restoring focus to the emoji button if focus was inside)
            // -> active reply (announcing cancellation and returning focus to the textarea).
            onkeydown: move |evt: KeyboardEvent| {
                if evt.key() != Key::Escape || evt.is_auto_repeating() {
                    return;
                }
                if mention.try_peek().is_ok_and(|m| m.is_some()) {
                    evt.prevent_default();
                    let focus_textarea = !focus_is_element("message-input");
                    crate::util::defer(move || {
                        if let Ok(mut m) = mention.try_write() {
                            *m = None;
                        }
                        if focus_textarea {
                            if let Ok(mut seq) = cancel_focus_seq.try_write() {
                                *seq = seq.wrapping_add(1);
                            }
                        }
                    });
                    return;
                }
                if show_emoji_picker.try_peek().is_ok_and(|open| *open) {
                    evt.prevent_default();
                    let return_to_emoji_btn = focus_is_inside_element("composer-emoji-picker");
                    crate::util::defer(move || {
                        if let Ok(mut open) = show_emoji_picker.try_write() {
                            *open = false;
                        }
                        if return_to_emoji_btn {
                            if let Ok(mut seq) = emoji_btn_focus_seq.try_write() {
                                *seq = seq.wrapping_add(1);
                            }
                        }
                    });
                    return;
                }
                if replying_to.try_peek().is_ok_and(|r| r.is_some()) {
                    evt.prevent_default();
                    let focus_textarea = !focus_is_element("message-input");
                    crate::util::defer(move || {
                        if replying_to.try_peek().is_ok_and(|r| r.is_some()) {
                            if let Ok(mut r) = replying_to.try_write() {
                                *r = None;
                            }
                            if let Ok(mut n) = reply_cancelled_notice.try_write() {
                                *n = true;
                            }
                            if focus_textarea {
                                if let Ok(mut seq) = cancel_focus_seq.try_write() {
                                    *seq = seq.wrapping_add(1);
                                }
                            }
                        }
                    });
                }
            },
            // Spans the conversation column (`.conversation-column`, centred
            // on a wide window), on the header's left edge otherwise.
            div { class: "px-3 md:px-5 pt-1 pb-3 md:pb-[18px] conversation-column",
                // Always-mounted polite live region so screen readers announce
                // the reply target as soon as a reply starts or switches.
                div {
                    "data-testid": "reply-status-announcement",
                    class: "sr-only",
                    role: "status",
                    "aria-live": "polite",
                    "aria-atomic": "true",
                    "{reply_announcement}"
                }
                // Reply preview strip
                {
                    let reply = replying_to.read();
                    if let Some(ctx) = reply.as_ref() {
                        let author = ctx.author_name.clone();
                        let preview = ctx.content_preview.clone();
                        rsx! {
                            div {
                                "data-testid": "reply-preview-strip",
                                class: "flex items-center gap-2 mb-1.5 px-1 text-[13px] text-text-quote",
                                span { "aria-hidden": "true", class: "flex-shrink-0 inline-flex", {line_icon(REPLY_TARGET_ICON_PATH, 14)} }
                                span { class: "flex-1 truncate",
                                    span { class: "font-bold text-text-secondary", "Replying to {author} " }
                                    "{preview}"
                                }
                                button {
                                    r#type: "button",
                                    "data-testid": "cancel-reply-button",
                                    class: "text-text-muted hover:text-text transition-colors flex-shrink-0",
                                    title: "Cancel reply",
                                    "aria-label": "Cancel reply",
                                    onclick: move |_| {
                                        crate::util::defer(move || {
                                            if replying_to.try_peek().is_ok_and(|r| r.is_some()) {
                                                if let Ok(mut r) = replying_to.try_write() {
                                                    *r = None;
                                                }
                                                if let Ok(mut n) = reply_cancelled_notice.try_write() {
                                                    *n = true;
                                                }
                                                if let Ok(mut seq) = cancel_focus_seq.try_write() {
                                                    *seq = seq.wrapping_add(1);
                                                }
                                            }
                                        });
                                    },
                                    span { "aria-hidden": "true", "\u{00d7}" }
                                }
                            }
                        }
                    } else {
                        rsx! {}
                    }
                }
                // One rounded box: emoji, the draft, Send. The box takes the
                // focus ring, so the textarea inside needs none of its own.
                form {
                    "data-testid": "message-composer-box",
                    class: "flex items-end gap-0.5 px-1.5 bg-surface border border-border rounded-xl focus-within:border-text-muted transition-colors",
                    onsubmit: move |evt| {
                        evt.prevent_default();
                        send_message();
                    },
                    // Emoji picker button and popup
                    div {
                        class: "relative flex-shrink-0 mb-1",
                        button {
                            r#type: "button",
                            id: "composer-emoji-button",
                            "data-testid": "composer-emoji-button",
                            class: "inline-flex items-center justify-center w-9 h-9 rounded-lg text-text-muted hover:text-text hover:bg-surface-hover transition-colors",
                            title: "Insert emoji",
                            "aria-label": "Insert emoji",
                            "aria-expanded": if show_emoji_picker() { "true" } else { "false" },
                            onclick: move |_| {
                                crate::util::defer(move || {
                                    let open = *show_emoji_picker.peek();
                                    show_emoji_picker.set(!open);
                                })
                            },
                            {line_icon(REACT_ICON_PATH, 20)}
                        }
                        // Emoji picker popup (appears above the button)
                        if show_emoji_picker() {
                            div {
                                id: "composer-emoji-picker",
                                "data-testid": "composer-emoji-picker",
                                class: "absolute bottom-full left-0 mb-2",
                                EmojiPicker {
                                    on_select: handle_emoji_select,
                                    on_close: move |_| show_emoji_picker.set(false),
                                }
                            }
                        }
                    }
                    // Textarea with optional byte counter. `relative` anchors the
                    // @mention autocomplete dropdown.
                    div {
                        class: "flex-1 flex flex-col relative",
                        onfocusout: move |_| {
                            super::mention::dismiss_mention_if_unfocused(
                                "message-input".to_string(),
                                "message-input-mention-listbox".to_string(),
                                mention,
                            );
                        },
                        // @mention autocomplete dropdown (floats above the textarea)
                        MentionDropdown {
                            input_id: "message-input".to_string(),
                            listbox_id: "message-input-mention-listbox".to_string(),
                            mention,
                            on_pick: move |i| apply_mention_selection(
                                "message-input".to_string(),
                                message_text,
                                mention,
                                i,
                                auto_resize_message_input,
                            ),
                        }
                        textarea {
                            id: "message-input",
                            "data-testid": "message-input",
                            role: "combobox",
                            "aria-autocomplete": "list",
                            "aria-haspopup": "listbox",
                            "aria-expanded": if mention_open { "true" } else { "false" },
                            "aria-controls": if mention_open { Some("message-input-mention-listbox") } else { None },
                            "aria-activedescendant": mention_active_desc,
                            // `field-sizing-content` grows the box natively;
                            // `max-h-[50dvh]` caps it, or a long draft scrolls the
                            // whole app shell, header and Send with it. Phones cap
                            // at `30dvh`: `dvh` ignores the on-screen keyboard, so
                            // half of it would leave almost no history visible
                            // above the keyboard while a long draft is typed. The
                            // 50dvh cap needs height as well as width, or a
                            // landscape phone (844x390) passes a width-only `md:`.
                            // `leading-6` is load-bearing on the JS fallback, not
                            // cosmetic: see `auto_resize_message_input`. It pins the
                            // line box to 24px so one line of text plus `py-2.5`
                            // always exceeds `min-h-[44px]`, at every body font size.
                            // The border is transparent (the box around the
                            // textarea draws the visible one) but must stay: see
                            // `auto_resize_message_input` for the slack it makes.
                            // Without it the mobile font clamp (`tailwind.css`: 13px
                            // below 768px) leaves the natural height under the
                            // minimum, min-height takes over the box, and the
                            // in-place measurement stops working — costing an EXTRA
                            // forced layout per keystroke instead of saving one.
                            class: "w-full px-2 py-2.5 leading-6 text-[15px] bg-transparent border border-transparent text-text placeholder-text-muted focus:outline-hidden resize-none min-h-[44px] field-sizing-content max-h-[30dvh] [@media(min-width:48rem)_and_(min-height:40rem)]:max-h-[50dvh] overflow-y-auto",
                            placeholder: "Type your message...",
                            "aria-label": "{composer_aria_label}",
                            value: "{message_text}",
                            rows: "1",
                            oninput: move |evt| {
                                let value = evt.value().to_string();
                                message_text.set(value.clone());
                                if *reply_cancelled_notice.peek() {
                                    reply_cancelled_notice.set(false);
                                }
                                auto_resize_message_input();
                                // Detect / update the @mention autocomplete.
                                update_mention_from_input("message-input", &value, &members, mention);
                            },
                            onkeydown: move |evt| {
                                let key = evt.key();
                                // @mention navigation takes precedence while the dropdown is open.
                                if handle_mention_keydown(
                                    "message-input",
                                    &evt,
                                    message_text,
                                    mention,
                                    auto_resize_message_input,
                                ) {
                                    evt.stop_propagation();
                                    return;
                                }
                                // Enter without Shift sends the message
                                // Shift+Enter creates a new line (default textarea behavior)
                                if key == Key::Enter && !evt.modifiers().shift() {
                                    evt.prevent_default();
                                    send_message();
                                }
                                // Up arrow in empty input: edit last sent message
                                if key == Key::ArrowUp && message_text.peek().is_empty() {
                                    evt.prevent_default();
                                    on_request_edit_last.call(());
                                }
                            },
                        }
                        // Byte counter — shown when approaching the limit (>80%).
                        // Counts ENCODED bytes (what the contract enforces), so
                        // it stays truthful for replies, private rooms, and
                        // multi-byte characters.
                        {
                            // `/ 5 * 4` (not `* 4 / 5`): max_message_size is
                            // room-config-controlled, so multiply-first can
                            // overflow on a hostile/corrupt config.
                            let threshold = max_message_size / 5 * 4; // 80%
                            if encoded_bytes > threshold {
                                if over_limit {
                                    rsx! {
                                        div { class: "text-xs text-right mt-1 pr-1 text-danger font-medium",
                                            "Message too long \u{2014} {encoded_bytes}/{max_message_size} bytes"
                                        }
                                    }
                                } else {
                                    rsx! {
                                        div { class: "text-xs text-right mt-1 pr-1 text-text-muted",
                                            "{encoded_bytes}/{max_message_size}"
                                        }
                                    }
                                }
                            } else {
                                rsx! {}
                            }
                        }
                    }
                    {
                        // An accent-coloured icon, no solid fill.
                        let btn_class = if over_limit {
                            "flex-shrink-0 mb-1 inline-flex items-center justify-center w-9 h-9 rounded-lg text-text-muted opacity-50 cursor-not-allowed"
                        } else {
                            "flex-shrink-0 mb-1 inline-flex items-center justify-center w-9 h-9 rounded-lg text-link hover:bg-surface-hover transition-colors cursor-pointer"
                        };
                        let tooltip = if over_limit {
                            format!("Message exceeds the {} byte limit", max_message_size)
                        } else {
                            "Send".to_string()
                        };
                        rsx! {
                            button {
                                r#type: "button",
                                "data-testid": "send-message-button",
                                class: "{btn_class}",
                                disabled: over_limit,
                                title: "{tooltip}",
                                // Use explicit onclick instead of form submit — on iOS Safari,
                                // tapping a submit button while the keyboard is visible causes
                                // the keyboard to dismiss first, which triggers a viewport resize
                                // that cancels the click→submit event chain.
                                onclick: move |_| send_message(),
                                "aria-label": "Send",
                                {line_icon(SEND_ICON_PATH, 20)}
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freenet_scaffold::util::FastHash;
    use river_core::room_state::message::MessageId;

    fn reply_ctx() -> ReplyContext {
        ReplyContext {
            message_id: MessageId(FastHash(42)),
            author_name: "Alice".to_string(),
            content_preview: "préview 🎉 of the quoted message".to_string(),
        }
    }

    /// Pins the gate's plumbing: `measure_draft` must select the reply
    /// measurement when a reply is active and thread `is_private` through —
    /// a revert to `text.len()` (the HostFat message-loss bug) or a dropped
    /// reply/private branch fails here without needing a browser.
    #[test]
    fn measure_draft_matches_room_message_body_measures() {
        let texts = ["", "short", &"a".repeat(998), &"é".repeat(499)];
        for text in texts {
            for is_private in [false, true] {
                assert_eq!(
                    measure_draft(text, None, is_private),
                    RoomMessageBody::measure_text(text, is_private),
                    "text branch: bytes={} private={}",
                    text.len(),
                    is_private
                );
                let r = reply_ctx();
                assert_eq!(
                    measure_draft(text, Some(&r), is_private),
                    RoomMessageBody::measure_reply(
                        text,
                        r.message_id.clone(),
                        &r.author_name,
                        &r.content_preview,
                        is_private
                    ),
                    "reply branch: bytes={} private={}",
                    text.len(),
                    is_private
                );
            }
        }
        // The branches must actually differ (reply embeds metadata) and
        // private must cost more (AES-GCM tag): guards against collapsing
        // the match into a single arm.
        assert!(measure_draft("hi", Some(&reply_ctx()), false) > measure_draft("hi", None, false));
        assert!(measure_draft("hi", None, true) > measure_draft("hi", None, false));
    }

    #[test]
    fn composer_reply_status_handles_active_empty_author_cancelled_and_idle() {
        assert_eq!(
            composer_reply_status(None, false),
            (String::new(), "Message".to_string())
        );
        assert_eq!(
            composer_reply_status(None, true),
            ("Reply cancelled".to_string(), "Message".to_string())
        );
        let ctx = reply_ctx();
        assert_eq!(
            composer_reply_status(Some(&ctx), true),
            (
                "Replying to Alice: préview 🎉 of the quoted message".to_string(),
                "Reply to Alice".to_string()
            ),
            "active reply takes precedence over a prior cancelled flag"
        );
        let empty_author = ReplyContext {
            message_id: ctx.message_id.clone(),
            author_name: "   ".to_string(),
            content_preview: "orphan text".to_string(),
        };
        assert_eq!(
            composer_reply_status(Some(&empty_author), false),
            ("Replying: orphan text".to_string(), "Reply".to_string())
        );
        let long_preview = ReplyContext {
            message_id: ctx.message_id,
            author_name: "Alice".to_string(),
            content_preview: "this is a very long preview string that definitely exceeds sixty characters altogether".to_string(),
        };
        assert_eq!(
            composer_reply_status(Some(&long_preview), false),
            (
                "Replying to Alice: this is a very long preview string that definitely exceeds\u{2026}"
                    .to_string(),
                "Reply to Alice".to_string()
            ),
            "live-region reply announcement truncates long previews at ACCESSIBLE_SNIPPET_MAX_CHARS"
        );
    }
}
