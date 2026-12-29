//! Browser notification support for new chat messages.
//!
//! Sends desktop notifications when:
//! - Document is not visible (tab hidden or window not focused)
//! - Message is from another user (not self)
//! - Room is not currently active
//! - Permission has been granted

use crate::components::app::{MobileView, CURRENT_ROOM, MOBILE_VIEW, ROOMS};
use crate::room_data::{CurrentRoom, NotificationMode};
use crate::util::ecies::{decrypt_with_symmetric_key, unseal_text_or_placeholder};
use dioxus::logger::tracing::{debug, info, warn};
use dioxus::prelude::*;
use ed25519_dalek::VerifyingKey;
use river_core::room_state::member::MemberId;
use river_core::room_state::member_info::MemberInfoV1;
use river_core::room_state::message::{AuthorizedMessageV1, MessageId, RoomMessageBody};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    MessageEvent, Notification, NotificationOptions, NotificationPermission, VisibilityState,
};

const NOTIFICATION_PROMPTED_KEY: &str = "river_notification_prompted";

/// Test function to verify browser notifications work at all.
/// Can be called from browser console via: river_test_notification()
#[wasm_bindgen]
pub fn river_test_notification() {
    web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(
        "[River] Testing notification system...",
    ));

    let permission = get_permission();
    web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(&format!(
        "[River] Current permission: {:?}",
        permission
    )));

    if !notification_api_available() {
        web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(
            "[River] This browser has no Notifications API",
        ));
        return;
    }
    if permission == NotificationPermission::Granted {
        let options = NotificationOptions::new();
        options.set_body("If you see this, notifications are working!");

        match Notification::new_with_options("River Test Notification", &options) {
            Ok(_notification) => {
                web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(
                    "[River] Test notification created successfully! You should see it now.",
                ));
            }
            Err(e) => {
                web_sys::console::error_1(&wasm_bindgen::JsValue::from_str(&format!(
                    "[River] Failed to create test notification: {:?}",
                    e
                )));
            }
        }
    } else if permission == NotificationPermission::Default {
        web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(
            "[River] Permission not yet granted. Requesting permission...",
        ));
        wasm_bindgen_futures::spawn_local(async {
            let granted = request_permission().await;
            if granted {
                web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(
                    "[River] Permission granted! Run riverTestNotification() again to test.",
                ));
            } else {
                web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(
                    "[River] Permission denied or dismissed.",
                ));
            }
        });
    } else {
        web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(
            "[River] Notifications are denied. Please enable them in browser settings.",
        ));
    }
}

/// Tracks which rooms have completed initial sync (don't notify for initial message load)
pub static INITIAL_SYNC_COMPLETE: GlobalSignal<HashSet<VerifyingKey>> = Global::new(HashSet::new);

/// Check if the document is currently visible and focused
pub fn is_document_visible() -> bool {
    if let Some(window) = web_sys::window() {
        if let Some(document) = window.document() {
            let is_visible = document.visibility_state() == VisibilityState::Visible;
            let has_focus = document.has_focus().unwrap_or(false);
            return is_visible && has_focus;
        }
    }
    // Default to visible to avoid spurious notifications
    true
}

/// Get current notification permission status.
///
/// A browser without the Notifications API (iOS Safari, in a tab) is reported as
/// `Denied`: nothing can be shown and nothing can be asked, which is what every
/// caller does for `Denied`. The check comes first because reading `.permission`
/// off an undefined `Notification` raises a `ReferenceError` that aborts the WASM
/// module (see [`notification_api_available`]).
pub fn get_permission() -> NotificationPermission {
    if !notification_api_available() {
        return NotificationPermission::Denied;
    }
    Notification::permission()
}

/// Request notification permission from the user
/// Returns true if permission was granted
pub async fn request_permission() -> bool {
    if !notification_api_available() {
        return false;
    }
    match Notification::request_permission() {
        Ok(promise) => match JsFuture::from(promise).await {
            Ok(result) => {
                let permission_str = result.as_string().unwrap_or_default();
                info!("Notification permission result: {}", permission_str);
                permission_str == "granted"
            }
            Err(e) => {
                warn!("Failed to request notification permission: {:?}", e);
                false
            }
        },
        Err(e) => {
            warn!("Failed to request notification permission: {:?}", e);
            false
        }
    }
}

/// Check if we've already prompted the user for notification permission
fn has_prompted_for_permission() -> bool {
    if let Some(window) = web_sys::window() {
        if let Ok(Some(storage)) = window.local_storage() {
            return storage
                .get_item(NOTIFICATION_PROMPTED_KEY)
                .ok()
                .flatten()
                .is_some();
        }
    }
    false
}

/// Mark that we've prompted the user for notification permission
fn mark_prompted_for_permission() {
    if let Some(window) = web_sys::window() {
        if let Ok(Some(storage)) = window.local_storage() {
            let _ = storage.set_item(NOTIFICATION_PROMPTED_KEY, "true");
        }
    }
}

// --- Gateway shell-bridge notification proxy -----------------------------
//
// In the deployed gateway, River runs inside the shell's sandboxed iframe,
// which has an opaque (null) origin. Browsers block the Notifications API from
// opaque-origin iframes, so River can't request permission or show a
// notification directly (freenet/river#408; the iframe isolation was added in
// freenet-core#3254). Instead we hand the notification to the shell page (which
// is same-origin with the node, a real origin) over the existing
// `__freenet_shell__` postMessage bridge — the same channel that already
// carries title/favicon updates. The shell shows the notification and posts a
// `notification_click` reply back so we can route to the room.
//
// When River is served directly as a top-level page (dev / `no-sync`), it has a
// real origin and uses the Notifications API directly, so the direct path below
// is preserved for that case.

/// Only send the "offer notifications" request to the shell once per session
/// (the iframe's opaque origin can't persist a localStorage flag anyway).
/// Cleared again by a `notification_status` of `default` — see
/// [`status_rearms_auto_prompt`].
static ENABLE_PROMPT_SENT: AtomicBool = AtomicBool::new(false);
/// How many times [`ENABLE_PROMPT_SENT`] has been re-armed this session.
static ENABLE_PROMPT_REARMS: AtomicUsize = AtomicUsize::new(0);
/// Install the `notification_click` listener at most once.
static CLICK_LISTENER_INSTALLED: AtomicBool = AtomicBool::new(false);

/// How many times an unanswered prompt may re-arm the AUTOMATIC ask
/// ([`request_enable_via_shell`], fired when the user sends their first
/// message). One re-arm means at most two automatic asks per session.
///
/// A cap is needed because the shell re-shows its affordance every time River
/// asks: without one, a user who keeps closing the browser's permission dialog
/// would get the bar back on every single message they send. The manual
/// [`request_enable_now`] is deliberately NOT capped — an explicit click is a
/// direct request, not a nag.
const MAX_ENABLE_PROMPT_REARMS: usize = 1;

/// The permission outcomes the gateway shell reports back as
/// `notification_status` over the `__freenet_shell__` bridge.
///
/// River's iframe has an opaque origin and cannot read `Notification.permission`
/// at all, so in the gateway this message is the ONLY way it learns whether a
/// notification it hands to the shell will actually be shown. The variants
/// mirror `notifyStatusToIframe` in freenet-core's `shell_bridge.js`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationStatus {
    /// Permission granted and this contract has the shell's consent.
    Granted,
    /// The browser is blocking notifications for the origin. Only the user can
    /// undo this, in browser settings — asking again cannot help.
    Denied,
    /// The offer was declined ("Not now"), or is inside the shell's snooze
    /// window from an earlier decline.
    Dismissed,
    /// The permission prompt closed with no answer (the shell's `default`).
    /// Nothing is blocked, so asking again is still worthwhile.
    Undecided,
    /// Permission exists but nothing could display the notification — no
    /// service worker on mobile, an insecure-context origin, or no contract
    /// key to gate consent on.
    Undeliverable,
    /// The browser has no Notifications API at all.
    Unsupported,
}

impl NotificationStatus {
    /// Parse the shell's `status` string.
    ///
    /// An unrecognised value yields `None` and is then ignored rather than
    /// guessed at, so a newer shell adding a status can never overwrite a known
    /// one with a wrong reading.
    pub fn from_shell_status(status: &str) -> Option<Self> {
        Some(match status {
            "granted" => Self::Granted,
            "denied" => Self::Denied,
            "dismissed" => Self::Dismissed,
            "default" => Self::Undecided,
            "undeliverable" => Self::Undeliverable,
            "unsupported" => Self::Unsupported,
            _ => return None,
        })
    }
}

/// The last notification status River has learned, or `None` before it has
/// learned any. Written only by [`record_notification_status`].
pub static NOTIFICATION_STATUS: GlobalSignal<Option<NotificationStatus>> = Global::new(|| None);

/// What the bell modal tells the user about browser-level permission, and
/// whether it offers them a button to ask again.
pub struct PermissionNotice {
    pub message: &'static str,
    pub offer_enable: bool,
}

/// The notice for a given status. Pure, so the "can asking again help?"
/// decision is testable without a browser.
///
/// `offer_enable` is true exactly where a fresh ask can still change the
/// outcome. `Denied` and `Unsupported` are the browser's decision and River
/// cannot re-open them; `Undeliverable` means permission is already granted, so
/// asking for it again would do nothing.
pub fn permission_notice(status: Option<NotificationStatus>) -> PermissionNotice {
    let (message, offer_enable) = match status {
        None => (
            "Desktop notifications are not set up yet for this browser.",
            true,
        ),
        Some(NotificationStatus::Granted) => ("Desktop notifications are enabled.", false),
        Some(NotificationStatus::Denied) => (
            "Your browser is blocking notifications for this site. Turn them back on in the \
             browser's site settings — River can't ask again once they're blocked.",
            false,
        ),
        // Honest about the delay: `dismissed` also covers "inside the gateway's
        // snooze window from an earlier decline", during which asking again
        // provably shows nothing. Promising an immediate retry would put the
        // user back in front of a control that silently does nothing.
        Some(NotificationStatus::Dismissed) => (
            "You chose not to enable notifications. You can ask again, though the prompt may not \
             reappear straight away.",
            true,
        ),
        Some(NotificationStatus::Undecided) => (
            "The notification prompt closed without an answer, so nothing is enabled yet.",
            true,
        ),
        Some(NotificationStatus::Undeliverable) => (
            "This browser granted permission but couldn't display a notification. Unread badges \
             and the tab title still work.",
            false,
        ),
        Some(NotificationStatus::Unsupported) => (
            "This browser doesn't support desktop notifications. Unread badges and the tab title \
             still work.",
            false,
        ),
    };
    PermissionNotice {
        message,
        offer_enable,
    }
}

/// Whether the bell should carry a "these preferences aren't reaching you"
/// marker.
///
/// The per-room modes decide only WHEN River wants to notify. If the browser
/// won't deliver, every one of them is inert — and until now the only place
/// that said so was inside the modal, so a user with a blocked permission saw an
/// ordinary bell reading "Notifications: All messages" and learned nothing
/// unless they went looking. For an issue titled "fails silently", that is the
/// last place the silence lives.
///
/// Deliberately NOT flagged:
/// - [`NotificationMode::Muted`] — the user asked for no notifications, so
///   warning that they won't get any is noise.
/// - [`NotificationStatus::Unsupported`] — the platform has no Notifications API
///   at all (mobile Safari), so the marker could never be cleared by anything
///   the user does. A permanent badge is nagging, not informing; the modal still
///   explains it.
pub fn delivery_is_blocked(mode: NotificationMode, status: Option<NotificationStatus>) -> bool {
    !matches!(mode, NotificationMode::Muted)
        && matches!(
            status,
            Some(NotificationStatus::Denied | NotificationStatus::Undeliverable)
        )
}

/// Whether a reported status should re-arm the automatic enable prompt.
///
/// Only [`NotificationStatus::Undecided`] does: every other outcome is either
/// final (`Granted`, `Denied`, `Unsupported`, `Undeliverable`) or a decision the
/// user actively made (`Dismissed`, which the shell also snoozes for 24h — River
/// re-asking would just bounce off that snooze). Bounded by
/// [`MAX_ENABLE_PROMPT_REARMS`].
fn status_rearms_auto_prompt(status: NotificationStatus, rearms_used: usize) -> bool {
    matches!(status, NotificationStatus::Undecided) && rearms_used < MAX_ENABLE_PROMPT_REARMS
}

/// Whether River is running framed rather than as a top-level page. This
/// detects framing in general (`window.parent !== window`); River only ever
/// runs top-level (dev / `no-sync`) or inside the gateway's sandboxed iframe
/// (opaque origin, no Notifications API), so "framed" reliably means "in the
/// gateway shell" in practice. In the gateway `window.parent` is the shell page
/// — a different window; served directly, `window.parent === window`.
fn is_in_shell_iframe() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    match window.parent() {
        Ok(Some(parent)) => !js_sys::Object::is(parent.as_ref(), window.as_ref()),
        _ => false,
    }
}

/// Post a `__freenet_shell__` message to the parent shell page. Target origin
/// `"*"` because the shell's origin can't be named from here; the shell gates
/// on `event.source` being its own iframe.
fn post_to_shell(msg: &JsValue) {
    if let Some(window) = web_sys::window() {
        if let Ok(Some(parent)) = window.parent() {
            let _ = parent.post_message(msg, "*");
        }
    }
}

/// Build a `{__freenet_shell__: true, type: <kind>}` message object.
fn shell_message(kind: &str) -> js_sys::Object {
    let o = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&o, &JsValue::from_str("__freenet_shell__"), &JsValue::TRUE);
    let _ = js_sys::Reflect::set(&o, &JsValue::from_str("type"), &JsValue::from_str(kind));
    o
}

/// Encode a room's owner key as the notification `tag` so a `notification_click`
/// reply from the shell can be routed back to the right room.
fn room_key_to_tag(room_key: &VerifyingKey) -> String {
    bs58::encode(room_key.as_bytes()).into_string()
}

/// Inverse of [`room_key_to_tag`]. Returns `None` for a malformed tag.
fn tag_to_room_key(tag: &str) -> Option<VerifyingKey> {
    let bytes = bs58::decode(tag).into_vec().ok()?;
    let arr: [u8; 32] = bytes.try_into().ok()?;
    VerifyingKey::from_bytes(&arr).ok()
}

/// Ask the shell to offer notifications (it owns the real-origin permission
/// prompt). Sent at most once per session.
fn request_enable_via_shell() {
    if ENABLE_PROMPT_SENT.swap(true, Ordering::SeqCst) {
        return;
    }
    post_to_shell(&shell_message("notification_enable_prompt"));
}

/// Ask for notification permission right now, carrying the user's click as the
/// fresh gesture browsers require. Backs the bell modal's "Enable
/// notifications" button.
///
/// Deliberately NOT latched: [`request_enable_via_shell`]'s once-per-session
/// latch exists so sending messages doesn't nag, and an explicit click is
/// exactly the retry that latch must not swallow. Without this, a prompt that
/// was blocked, snoozed, or mis-clicked could not be re-requested for the rest
/// of the session (freenet/river#510).
///
/// MUST be called synchronously from the click handler — see
/// [`request_permission_directly`] for why. It writes no signal synchronously
/// (every write goes through `defer`), so calling it directly from an `onclick`
/// is signal-safe.
pub fn request_enable_now() {
    if is_in_shell_iframe() {
        // Leave the automatic latch SET: the shell is being asked right now, and
        // its `notification_status` reply is what re-arms it.
        ENABLE_PROMPT_SENT.store(true, Ordering::SeqCst);
        post_to_shell(&shell_message("notification_enable_prompt"));
        return;
    }
    request_permission_directly();
}

/// Top-level (dev / `no-sync`) path for [`request_enable_now`]: River has a real
/// origin here, so it can call the Notifications API itself.
///
/// `Notification::request_permission()` is invoked SYNCHRONOUSLY so it runs
/// inside the click's transient user activation — Firefox and Safari reject the
/// request with `NotAllowedError` once that activation has lapsed. Only the
/// awaiting of the already-created promise is deferred, which is safe because
/// the browser has already seen the gesture by then.
fn request_permission_directly() {
    if !notification_api_available() {
        record_notification_status(NotificationStatus::Unsupported);
        return;
    }
    match Notification::request_permission() {
        Ok(promise) => {
            crate::util::safe_spawn_local(async move {
                let status = match JsFuture::from(promise).await {
                    Ok(result) => match result.as_string().as_deref() {
                        Some("granted") => NotificationStatus::Granted,
                        Some("denied") => NotificationStatus::Denied,
                        // "default" — the user closed the dialog without an answer.
                        _ => NotificationStatus::Undecided,
                    },
                    Err(e) => {
                        warn!("Notification permission request failed: {:?}", e);
                        NotificationStatus::Undecided
                    }
                };
                record_notification_status(status);
            });
        }
        Err(e) => {
            warn!("Notifications API unavailable: {:?}", e);
            record_notification_status(NotificationStatus::Unsupported);
        }
    }
}

/// Record a notification status and, when the prompt closed with no answer,
/// re-arm the automatic ask so a later gesture can offer again.
///
/// The re-arm touches only atomics, which need no Dioxus context, so it happens
/// immediately; only the signal write is deferred, as required for a write
/// originating in a JS callback (`.claude/rules/dioxus-signal-safety.md`).
fn record_notification_status(status: NotificationStatus) {
    if status_rearms_auto_prompt(status, ENABLE_PROMPT_REARMS.load(Ordering::SeqCst)) {
        ENABLE_PROMPT_REARMS.fetch_add(1, Ordering::SeqCst);
        ENABLE_PROMPT_SENT.store(false, Ordering::SeqCst);
    }
    crate::util::defer(move || {
        *NOTIFICATION_STATUS.write() = Some(status);
    });
}

/// The status the UI should display.
pub fn current_notification_status() -> Option<NotificationStatus> {
    // Read unconditionally, even on the path that then ignores the value: the
    // read is what subscribes this render to the signal, so the modal
    // re-renders when a permission request completes. `try_read`, not `read`,
    // because a concurrent write would otherwise panic (dioxus-signal-safety).
    let stored = NOTIFICATION_STATUS.try_read().ok().and_then(|s| *s);
    let framed = is_in_shell_iframe();
    resolve_status(framed, stored, (!framed).then(read_browser_permission))
}

/// Which answer the UI shows: the shell's last report when framed, the
/// browser's own when not.
///
/// Framed, River's origin is opaque and the shell's report is the only source
/// there is. Served top-level the browser is authoritative and STAYS
/// authoritative — the user can flip the permission in site settings at any
/// time, and a remembered answer from an earlier request would then be wrong
/// for the rest of the session. So `stored` is deliberately ignored there
/// rather than preferred; its only job on that path is to trigger the re-render.
///
/// `live` is `None` exactly when framed, since there is nothing to read.
fn resolve_status(
    framed: bool,
    stored: Option<NotificationStatus>,
    live: Option<NotificationStatus>,
) -> Option<NotificationStatus> {
    if framed {
        stored
    } else {
        live
    }
}

/// The browser's own answer. Top-level only — the framed path must not call
/// this, since an opaque origin has no meaningful permission to read.
fn read_browser_permission() -> NotificationStatus {
    if !notification_api_available() {
        return NotificationStatus::Unsupported;
    }
    match get_permission() {
        NotificationPermission::Granted => NotificationStatus::Granted,
        NotificationPermission::Denied => NotificationStatus::Denied,
        _ => NotificationStatus::Undecided,
    }
}

/// Whether this browser exposes the Notifications API at all.
///
/// Must be checked before [`get_permission`]: `Notification::permission()` is a
/// non-throwing binding, so reading `.permission` off an undefined `Notification`
/// raises a JS `ReferenceError` that aborts the WASM module rather than
/// returning an error. Only [`Notification::request_permission`] is a
/// `Result`-returning (try/catch-wrapped) binding.
fn notification_api_available() -> bool {
    js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("Notification"))
        .map(|v| !v.is_undefined() && !v.is_null())
        .unwrap_or(false)
}

/// Proxy a new-message notification to the shell (gateway iframe path).
fn post_notification_to_shell(room_key: VerifyingKey, room_name: &str, body: &str) {
    let o = shell_message("notification");
    let _ = js_sys::Reflect::set(
        &o,
        &JsValue::from_str("title"),
        &JsValue::from_str(room_name),
    );
    let _ = js_sys::Reflect::set(&o, &JsValue::from_str("body"), &JsValue::from_str(body));
    let _ = js_sys::Reflect::set(
        &o,
        &JsValue::from_str("tag"),
        &JsValue::from_str(&room_key_to_tag(&room_key)),
    );
    post_to_shell(&o);
}

/// Listen for the shell's replies: `notification_click` (route to the clicked
/// room) and `notification_status` (record the permission outcome).
/// No-op when not in the shell iframe, and installs the listener at most once.
/// Accepts messages only from the parent shell window and validates the payload
/// defensively.
pub fn install_shell_notification_listener() {
    if !is_in_shell_iframe() {
        return;
    }
    if CLICK_LISTENER_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(window) = web_sys::window() else {
        return;
    };
    let cb = Closure::wrap(Box::new(move |event: MessageEvent| {
        // Defense-in-depth: only act on messages from the parent shell window.
        // In the gateway only the shell holds a handle to this iframe's window,
        // but a source check keeps a stray postMessage from forcing a room
        // switch. Worst case if this ever mis-rejected is a dropped click.
        let from_parent = web_sys::window()
            .and_then(|w| w.parent().ok().flatten())
            .zip(event.source())
            .map(|(parent, src)| js_sys::Object::is(src.as_ref(), parent.as_ref()))
            .unwrap_or(false);
        if !from_parent {
            return;
        }
        let data = event.data();
        let is_shell = js_sys::Reflect::get(&data, &JsValue::from_str("__freenet_shell__"))
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !is_shell {
            return;
        }
        let kind = js_sys::Reflect::get(&data, &JsValue::from_str("type"))
            .ok()
            .and_then(|v| v.as_string())
            .unwrap_or_default();
        // The shell reports the outcome of its permission offer here. Without
        // this arm every outcome was discarded identically, so a blocked or
        // dismissed permission failed silently with no explanation and no
        // retry (freenet/river#510).
        if kind == "notification_status" {
            match js_sys::Reflect::get(&data, &JsValue::from_str("status"))
                .ok()
                .and_then(|v| v.as_string())
                .as_deref()
                .and_then(NotificationStatus::from_shell_status)
            {
                Some(status) => record_notification_status(status),
                // `warn!`, not `debug!`: `release_max_level_info` compiles
                // `debug!` out, and this fires exactly when the cross-repo
                // status contract has drifted — the failure that reverts #510
                // wholesale. It has to be diagnosable in the build users run.
                None => warn!("Ignoring unrecognised notification_status from shell"),
            }
            return;
        }
        if kind != "notification_click" {
            return;
        }
        let Some(room_key) = js_sys::Reflect::get(&data, &JsValue::from_str("tag"))
            .ok()
            .and_then(|v| v.as_string())
            .and_then(|tag| tag_to_room_key(&tag))
        else {
            return;
        };
        // Signal mutation from a JS event callback must be deferred to a clean
        // execution context (Dioxus signal-safety rules).
        crate::util::defer(move || {
            crate::public_room::close();
            *CURRENT_ROOM.write() = CurrentRoom {
                owner_key: Some(room_key),
            };
            // Mirror normal room selection: on mobile, switch to the chat panel
            // so the clicked conversation is actually shown (otherwise the user
            // stays on the Rooms/Members panel and the room may be marked read
            // without ever being displayed).
            *MOBILE_VIEW.write() = MobileView::Chat;
            if let Some(window) = web_sys::window() {
                let _ = window.focus();
            }
        });
    }) as Box<dyn Fn(MessageEvent)>);
    let _ = window.add_event_listener_with_callback("message", cb.as_ref().unchecked_ref());
    cb.forget();
}

/// Request notification permission on first user message.
///
/// This follows best practices:
/// - Only prompts once per browser (persisted in localStorage)
/// - Respects if user already granted or denied permission
/// - Triggered by user action (sending a message) for better UX
pub fn request_permission_on_first_message() {
    // In the gateway iframe we can't use the Notifications API directly; ask the
    // shell (real origin) to offer notifications via its affordance instead.
    if is_in_shell_iframe() {
        request_enable_via_shell();
        return;
    }

    let permission = get_permission();

    // Already have a definitive answer - don't prompt
    if permission == NotificationPermission::Granted {
        debug!("Notification permission already granted");
        return;
    }

    if permission == NotificationPermission::Denied {
        debug!("Notification permission already denied");
        return;
    }

    // Permission is "default" (not yet asked) - check if we've prompted before
    if has_prompted_for_permission() {
        debug!("Already prompted for notification permission previously");
        return;
    }

    // First time - request permission
    info!("Requesting notification permission on first message");
    mark_prompted_for_permission();

    crate::util::safe_spawn_local(async {
        let granted = request_permission().await;
        if granted {
            info!("User granted notification permission");
        } else {
            info!("User did not grant notification permission");
        }
    });
}

/// Every character a renderer may start a new line on, flattened to a space by
/// [`notification_body`]: LF, CR, U+0085 NEXT LINE, U+2028 LINE SEPARATOR and
/// U+2029 PARAGRAPH SEPARATOR.
const NOTIFICATION_LINE_BREAKS: [char; 5] = ['\n', '\r', '\u{0085}', '\u{2028}', '\u{2029}'];

/// Build the `sender: message` body a notification displays.
///
/// The body is ONE flat string, so a message that can start a new line lets its
/// author paint a second line reading exactly like a notification from someone
/// else, including a moderator with a 🛡 in it. Every line-break character is
/// therefore flattened to a space. The sender name needs no such treatment: it
/// arrives already sanitised from
/// [`crate::util::display_name::display_nickname`].
///
/// BOTH notification paths build their body here (the gateway shell bridge in
/// [`show_notification`], and the direct Notifications API in
/// [`create_notification_internal`]), so the guard cannot be half-applied and a
/// third path cannot ship without it. Pinned by
/// `both_notification_paths_go_through_notification_body`.
fn notification_body(sender_name: &str, message_preview: &str) -> String {
    let flattened = message_preview.replace(NOTIFICATION_LINE_BREAKS, " ");
    // An empty sender is the SUMMARY path's own literal ("3 new messages" has
    // no one sender), never a member's name: `display_nickname` routes every
    // nickname through `sanitize_display_name`, which returns "Unnamed" for an
    // empty or whitespace-only value. So dropping the prefix here cannot let a
    // member render a body that reads as a whole notification — the
    // impersonation case the `sender: ` prefix and the line-break flattening
    // exist to prevent. Without this, summaries read ": 3 new messages".
    if sender_name.is_empty() {
        return flattened;
    }
    format!("{sender_name}: {flattened}")
}

/// Show a notification for new messages in a room
///
/// # Arguments
/// * `room_key` - The room's owner verifying key
/// * `room_name` - Display name of the room
/// * `sender_name` - Name of the message sender
/// * `message_preview` - Truncated message content
pub fn show_notification(
    room_key: VerifyingKey,
    room_name: &str,
    sender_name: &str,
    message_preview: &str,
) {
    // Gateway iframe: hand the notification to the shell (real origin) over the
    // postMessage bridge — the sandboxed iframe can't use the Notifications API.
    if is_in_shell_iframe() {
        let body = notification_body(sender_name, message_preview);
        post_notification_to_shell(room_key, room_name, &body);
        return;
    }

    // Check permission
    let permission = get_permission();
    info!(
        "show_notification called for room '{}', permission: {:?}",
        room_name, permission
    );

    if permission == NotificationPermission::Denied {
        info!("Notifications denied by browser, skipping");
        return;
    }

    // If permission is default (not yet asked), request it first
    if permission == NotificationPermission::Default {
        let room_name = room_name.to_string();
        let sender_name = sender_name.to_string();
        let message_preview = message_preview.to_string();
        wasm_bindgen_futures::spawn_local(async move {
            let granted = request_permission().await;
            if granted {
                // Try again after permission granted
                create_notification_internal(room_key, &room_name, &sender_name, &message_preview);
            }
        });
        return;
    }

    // Permission is granted, show notification
    create_notification_internal(room_key, room_name, sender_name, message_preview);
}

fn create_notification_internal(
    room_key: VerifyingKey,
    room_name: &str,
    sender_name: &str,
    message_preview: &str,
) {
    if !notification_api_available() {
        return;
    }
    let body = notification_body(sender_name, message_preview);
    info!(
        "Creating notification - title: '{}', body: '{}'",
        room_name, body
    );

    // Log to browser console for debugging
    let console_msg = format!("[River] Creating notification: {} - {}", room_name, body);
    web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(&console_msg));

    let options = NotificationOptions::new();
    options.set_body(&body);
    // Could add icon here: options.icon("/assets/river_logo.svg");

    match Notification::new_with_options(room_name, &options) {
        Ok(notification) => {
            // Log to browser console for confirmation
            web_sys::console::log_1(&wasm_bindgen::JsValue::from_str(
                "[River] Notification object created successfully",
            ));

            // Set up click handler to focus window and switch to room
            let onclick = Closure::wrap(Box::new(move || {
                info!("Notification clicked, switching to room");

                // Switch to the room
                crate::public_room::close();
                *CURRENT_ROOM.write() = CurrentRoom {
                    owner_key: Some(room_key),
                };

                // Focus the window
                if let Some(window) = web_sys::window() {
                    let _ = window.focus();
                }
            }) as Box<dyn Fn()>);

            notification.set_onclick(Some(onclick.as_ref().unchecked_ref()));

            // Prevent the closure from being dropped
            onclick.forget();

            info!(
                "Notification created for room: {} (check browser console)",
                room_name
            );
        }
        Err(e) => {
            warn!("Failed to create notification: {:?}", e);
            // Also log to console
            let err_msg = format!("[River] FAILED to create notification: {:?}", e);
            web_sys::console::error_1(&wasm_bindgen::JsValue::from_str(&err_msg));
        }
    }
}

/// Whether `msg` is a candidate for a browser notification to the local
/// user: authored by someone else, and not a room event.
///
/// Room events ("X joined the room", `CONTENT_TYPE_EVENT`) are ambient
/// activity, not something waiting to be read.
/// [`crate::components::app::document_title::count_unread_in_room_data`]
/// excludes them from every unread surface (freenet/river#500), so notifying
/// on one would make the notification and the badge disagree by construction:
/// a join would pop a browser notification while contributing to no badge and
/// no title count.
///
/// Action messages (edits, reactions, deletes — `is_action()`) pass this
/// predicate but are narrowed further by [`action_notifies_self`] at the call
/// site, which is where the "only reactions to my own messages" rule lives.
/// The two are deliberately separate: this one needs nothing but the message,
/// while the action rule needs the room's self-authored message ids.
pub(crate) fn is_notifiable_external_message(
    msg: &AuthorizedMessageV1,
    self_member_id: MemberId,
) -> bool {
    msg.message.author != self_member_id && !msg.message.content.is_event()
}

/// The action a message carries, if it is one, decrypting a private body when
/// the room secret for its version is available.
///
/// Mirrors `conversation::extract_reply_target_id` for the action content type:
/// `RoomMessageBody::target_id` only decodes a PUBLIC body, so a private room's
/// reactions would otherwise all read as "no target" — and the gate would then
/// wave every private-room action through instead of checking authorship.
///
/// This lives in the UI rather than extending `RoomMessageBody::target_id`
/// itself because that type is in `common/`, which is compiled into the room
/// contract WASM: touching it re-keys the contract and forces a migration
/// (`.claude/rules/delegate-migration.md`) for what is a client-side display
/// decision. The duplication is the cheaper of the two costs.
pub(crate) fn extract_action_content(
    content: &RoomMessageBody,
    room_secrets: &std::collections::HashMap<u32, [u8; 32]>,
) -> Option<river_core::room_state::content::ActionContentV1> {
    use river_core::room_state::content::{ActionContentV1, CONTENT_TYPE_ACTION};

    match content {
        RoomMessageBody::Public {
            content_type, data, ..
        } if *content_type == CONTENT_TYPE_ACTION => ActionContentV1::decode(data).ok(),
        RoomMessageBody::Private {
            content_type,
            ciphertext,
            nonce,
            secret_version,
            ..
        } if *content_type == CONTENT_TYPE_ACTION => room_secrets
            .get(secret_version)
            .and_then(|secret| {
                decrypt_with_symmetric_key(secret, ciphertext.as_slice(), nonce).ok()
            })
            .and_then(|plaintext| ActionContentV1::decode(&plaintext).ok()),
        _ => None,
    }
}

/// Whether an action message is worth a browser notification: it is a
/// REACTION, and it targets a message `self_authored` says the local user
/// wrote.
///
/// freenet/river#598. Before this, every action from another member popped a
/// notification — so a 🎉 on someone else's message read as "Reacted with 🎉"
/// with nothing to open: the reaction is not the user's, contributes to no
/// unread badge (`document_title::count_unread_in_room_data` skips
/// `is_action()` messages), and does not even mark the room unread. A
/// reaction to the user's OWN message is the one case where the notification
/// names something they can find.
///
/// Everything else about an action is deliberately silent:
/// - `ACTION_TYPE_REMOVE_REACTION` — an un-react is not news, even on one's
///   own message.
/// - `ACTION_TYPE_EDIT` / `ACTION_TYPE_DELETE` — both are author-only. The
///   contract's `rebuild_actions_state_with_decrypted` applies an edit or a
///   delete ONLY when the action's author matches the target message's
///   author, so there is no moderator-delete path here (moderation is by ban,
///   which surfaces as inline text, not a notification). Suppressing these
///   therefore withholds nothing from anyone but the person who just did it.
///
/// Two conservative misses, both "no notification" rather than a wrong one,
/// and both matching how the reply check in
/// [`text_mentions_or_replies_to_self`] already fails:
/// - the target scrolled out of the recent window, so authorship cannot be
///   confirmed;
/// - a private room whose secret for the reaction's version is not (yet)
///   available, so the target id cannot be read at all.
pub(crate) fn action_notifies_self(
    msg: &AuthorizedMessageV1,
    room_secrets: &std::collections::HashMap<u32, [u8; 32]>,
    self_authored: &SelfAuthoredIndex<'_>,
) -> bool {
    use river_core::room_state::content::ACTION_TYPE_REACTION;

    let Some(action) = extract_action_content(&msg.message.content, room_secrets) else {
        return false;
    };
    action.action_type == ACTION_TYPE_REACTION && self_authored.contains(&action.target)
}

/// [`action_notifies_self`] applied only to messages that ARE actions:
/// non-action messages pass through untouched.
///
/// This is a pure narrowing of the notification set — it can never make
/// something notify that did not before. Set-algebraically it would compose
/// with the per-room [`NotificationMode`] filter in either order, but the
/// ORDER IS LOAD-BEARING for a different reason and is pinned: run first, it
/// applies to `All` (the default, and where #598 was reported); moved after or
/// inside the mode match, `All` skips it entirely.
///
/// Under `MentionsAndReplies` a reaction to your own message passes this gate
/// and is then rejected by the mention/reply predicate (an action is neither a
/// mention nor a reply), so it does not notify. That is deliberate: this
/// change only ever REMOVES notifications, and adding one to a mode the user
/// chose to quiet down is a separate decision. Pinned by
/// `mentions_and_replies_mode_still_drops_reactions_to_own_messages`.
pub(crate) fn survives_action_gate(
    msg: &AuthorizedMessageV1,
    room_secrets: &std::collections::HashMap<u32, [u8; 32]>,
    self_authored: &SelfAuthoredIndex<'_>,
) -> bool {
    !msg.message.content.is_action() || action_notifies_self(msg, room_secrets, self_authored)
}

/// Lazily-built index of the ids of messages in `recent` authored by
/// `self_member_id` — the set a reply's or a reaction's target is tested
/// against.
///
/// Exists because `AuthorizedMessageV1::id()` is a 64-byte rolling hash, so
/// the naive `recent.iter().any(|m| m.id() == target)` per reply is O(N)
/// hashes *per candidate message* (O(N²) over a reply-heavy buffer). Scanning
/// a whole room's unread tail (freenet/river#500) makes that the hot path, so
/// the ids are hashed once per scan and reused.
///
/// Built lazily via `OnceCell`: a scan whose candidates contain no replies
/// (the common case) never pays for the index at all.
pub(crate) struct SelfAuthoredIndex<'a> {
    recent: &'a [AuthorizedMessageV1],
    self_member_id: MemberId,
    ids: std::cell::OnceCell<std::collections::HashSet<MessageId>>,
}

impl SelfAuthoredIndex<'static> {
    /// A pre-computed index, for a caller that built the id set itself.
    ///
    /// `notify_new_messages` uses this so it can hash the ids while it already
    /// holds the `ROOMS` read guard, instead of deep-cloning the whole
    /// `max_recent_messages` window (ciphertext included) out of the signal
    /// just to hash it afterwards.
    /// `OnceCell::from`, not `let _ = cell.set(ids)`: the discarded `Result`
    /// of a `set` is exactly how a future edit could leave the cell empty and
    /// silently fall back to initialising from `recent`, which is `&[]` here —
    /// making `contains` answer `false` for everything and quietly disabling
    /// both the action gate and the reply gate. Pinned by
    /// `from_ids_actually_carries_the_ids_it_was_given`.
    pub(crate) fn from_ids(
        ids: std::collections::HashSet<MessageId>,
        self_member_id: MemberId,
    ) -> Self {
        Self {
            recent: &[],
            self_member_id,
            ids: std::cell::OnceCell::from(ids),
        }
    }
}

impl<'a> SelfAuthoredIndex<'a> {
    pub(crate) fn new(recent: &'a [AuthorizedMessageV1], self_member_id: MemberId) -> Self {
        Self {
            recent,
            self_member_id,
            ids: std::cell::OnceCell::new(),
        }
    }

    /// The member this index treats as "self" — the single source of that
    /// answer for every caller, so no caller can supply a second one.
    pub(crate) fn self_member_id(&self) -> MemberId {
        self.self_member_id
    }

    /// Whether `target_id` names a message in `recent` authored by self.
    pub(crate) fn contains(&self, target_id: &MessageId) -> bool {
        self.ids
            .get_or_init(|| self_authored_ids(self.recent, self.self_member_id))
            .contains(target_id)
    }
}

/// The ids of the messages in `recent` authored by `self_member_id` that a
/// reply or a reaction can meaningfully TARGET.
///
/// Shared by [`SelfAuthoredIndex`]'s lazy path and by `notify_new_messages`,
/// which builds the set eagerly under the `ROOMS` read guard, so the two can
/// not drift on what "authored by self" means.
///
/// Action and event messages are excluded even when self-authored, because
/// neither can carry a VISIBLE reaction — so a reaction naming one is #598's
/// symptom all over again: "Reacted 🎉 to your message" with nothing on
/// screen. Both are deliberately reachable, not merely theoretical: every
/// input to `id()` is public to room members, so any member can aim a
/// reaction at one of them.
///
/// The two are excluded for DIFFERENT reasons, and the set that matters is
/// what the UI can RENDER, which is narrower than what the contract will
/// resolve:
/// - **Actions** are refused by the contract itself.
///   `rebuild_actions_state_with_decrypted` builds its `message_authors` map
///   from non-action messages only, and the REACTION arm requires the target
///   to be in it, so the reaction never enters `actions_state` at all.
/// - **Events** ARE resolvable by the contract (`message_authors` excludes
///   actions, not events), so the reaction really is recorded — but
///   `conversation.rs` renders an event as a merged `DisplayItem::Event` and
///   `continue`s before it ever looks up reactions, so it is invisible
///   regardless. Every member has a self-authored join event sitting in a
///   freshly-joined room's buffer, which makes this the easier of the two to
///   hit.
///
/// Excluding both is right for the reply gate too: `conversation.rs` already
/// refuses to quote an action or an event target, so a reply naming one
/// renders no quote strip either.
///
/// Known residual, not covered here: a reaction to a self-authored message
/// that has since been DELETED still notifies. Deletion is author-only, so
/// hitting it means receiving a reaction that was in flight when the user
/// deleted their own message — the notification names a message they know
/// about, rather than the unfindable stranger's message #598 is about.
/// Filtering it would need `actions_state.deleted`, which the lazy path
/// (`document_title`) does not have, and splitting this into two definitions
/// of "self-authored" is the drift this helper exists to prevent.
pub(crate) fn self_authored_ids(
    recent: &[AuthorizedMessageV1],
    self_member_id: MemberId,
) -> std::collections::HashSet<MessageId> {
    recent
        .iter()
        .filter(|m| {
            m.message.author == self_member_id
                && !m.message.content.is_action()
                && !m.message.content.is_event()
        })
        .map(|m| m.id())
        .collect()
}

/// Pure decision for [`crate::room_data::NotificationMode::MentionsAndReplies`]:
/// does `msg` @mention `self_member_id`, OR is it a reply to a message that
/// `self_member_id` authored among `recent`? No globals, so it is unit-testable.
///
/// The reply check resolves the reply's target id against `recent` and compares
/// that message's author to self. If the target has scrolled out of `recent` we
/// cannot confirm authorship, so we conservatively return `false` (miss rather
/// than spuriously notify).
///
/// Single-message convenience wrapper over
/// [`mentions_or_replies_to_self_indexed`].
///
/// `#[cfg(test)]`: production has no single-message caller left. The
/// notification gate and the unread counter both scan a batch against one
/// `recent`, so both build a [`SelfAuthoredIndex`] once and use the indexed
/// form; re-introducing a per-message wrapper on either path re-introduces the
/// per-message index rebuild it exists to avoid. Kept for the pure-decision
/// tests below, which are about the predicate rather than the batching.
///
/// `pub(crate)`: besides gating browser notifications here, this is the same
/// predicate the unread counters use for rooms in MentionsAndReplies mode
/// (`document_title::count_unread_in_room_data_with_mode`, freenet/river#500),
/// so the badge and the notification can't drift on what a mention or a reply
/// IS.
///
/// They do deliberately differ on one thing: a body that cannot be decrypted
/// at all. The counter counts it (see
/// `document_title::unreadable_body_may_become_readable`) because a wrong
/// number that resolves down is better than a badge that hides a mention. A
/// notification cannot be taken back, and every cold start of a private room
/// has an empty secrets map, so applying the same fail-safe here would fire a
/// burst of "you were mentioned" popups on every reload. The badge
/// over-reports; the notification under-reports; both fail toward the less
/// annoying error.
#[cfg(test)]
pub(crate) fn mentions_or_replies_to_self(
    msg: &AuthorizedMessageV1,
    self_member_id: MemberId,
    room_secrets: &std::collections::HashMap<u32, [u8; 32]>,
    recent: &[AuthorizedMessageV1],
) -> bool {
    mentions_or_replies_to_self_indexed(
        msg,
        room_secrets,
        &SelfAuthoredIndex::new(recent, self_member_id),
    )
}

/// [`mentions_or_replies_to_self`] against a pre-built (or lazily-built)
/// self-authored id index, so a multi-message scan hashes `recent` at most
/// once instead of once per candidate.
pub(crate) fn mentions_or_replies_to_self_indexed(
    msg: &AuthorizedMessageV1,
    room_secrets: &std::collections::HashMap<u32, [u8; 32]>,
    self_authored: &SelfAuthoredIndex<'_>,
) -> bool {
    use crate::components::conversation::decrypt_message_content;

    let text = decrypt_message_content(&msg.message.content, room_secrets);
    text_mentions_or_replies_to_self(msg, &text, room_secrets, self_authored)
}

/// [`mentions_or_replies_to_self_indexed`] against a body that has ALREADY
/// been decrypted, so a caller that needed the plaintext for its own reasons
/// does not pay to decrypt the same message again for the mention scan. (A
/// REPLY body is still decrypted a second time inside `extract_reply_target_id`
/// — that is pre-existing, and unchanged either way.)
///
/// This is the single definition of "qualifies" — the notification gate and
/// the unread counter both end up here, so they cannot drift on what counts
/// as a mention or a reply.
pub(crate) fn text_mentions_or_replies_to_self(
    msg: &AuthorizedMessageV1,
    text: &str,
    room_secrets: &std::collections::HashMap<u32, [u8; 32]>,
    self_authored: &SelfAuthoredIndex<'_>,
) -> bool {
    use crate::components::conversation::extract_reply_target_id;

    // "Self" is taken from the index and nowhere else. Passing it separately
    // as well let the mention arm and the reply arm disagree about whose
    // messages these are — the paired-field shape the project's bug-prevention
    // rules call out.
    if river_core::mention::contains_mention_of(text, self_authored.self_member_id()) {
        return true;
    }

    // (b) A reply to a message authored by self.
    if let Some(target_id) = extract_reply_target_id(&msg.message.content, room_secrets) {
        return self_authored.contains(&target_id);
    }
    false
}

// NOTE: there is deliberately no per-message `message_notifies_self` helper
// any more. It re-read `ROOMS` and rebuilt a `SelfAuthoredIndex` once per
// message, so a K-message delta did K signal reads and K index builds;
// `notify_new_messages` now reads once and builds one index for the batch.

/// Process new messages and show notifications if appropriate
/// Called from apply_delta when new messages are received
///
/// # Arguments
/// * `room_key` - The room's owner verifying key
/// * `new_messages` - New messages from the delta
/// * `self_member_id` - The current user's member ID (to filter out own messages)
/// * `member_info` - Member info for looking up sender names
/// * `room_secrets` - Map of secret_version -> decrypted secret for version-aware decryption
pub fn notify_new_messages(
    room_key: &VerifyingKey,
    new_messages: &[AuthorizedMessageV1],
    self_member_id: MemberId,
    member_info: &MemberInfoV1,
    room_secrets: &std::collections::HashMap<u32, [u8; 32]>,
) {
    // Skip if this room hasn't completed initial sync
    if !INITIAL_SYNC_COMPLETE.read().contains(room_key) {
        info!(
            "Initial sync not complete for room {:?}, skipping notification",
            MemberId::from(*room_key)
        );
        return;
    }
    info!(
        "notify_new_messages called for room {:?} with {} messages",
        MemberId::from(*room_key),
        new_messages.len()
    );

    // Skip if this is the currently active room AND document is visible
    // (user is looking at this room right now)
    let doc_visible = is_document_visible();
    if doc_visible {
        // The open room: the selected one, or none while a room opened from a
        // link is shown (the selected room is hidden behind it, so a message
        // there is not being looked at).
        if let Some(current_key) = super::document_title::open_room_key() {
            if is_active_room(&current_key, room_key) {
                info!(
                    "Room {:?} is currently active and visible, skipping notification",
                    MemberId::from(*room_key)
                );
                return;
            }
        }
    }
    info!(
        "Document visible: {}, proceeding with notification check",
        doc_visible
    );

    // Skip if document is visible and focused AND we're in a different room
    // This prevents notifications while actively using River, but allows them
    // when the app is in background (minimized, different tab, etc.)
    // Note: We still notify for other rooms because users want to know about
    // activity in other conversations even while using the app.
    // Uncomment this block to suppress ALL notifications while app is focused:
    // if is_document_visible() {
    //     debug!("Document visible, skipping notification");
    //     return;
    // }

    // Filter to messages from other users, excluding room events.
    let external_messages: Vec<_> = new_messages
        .iter()
        .filter(|msg| is_notifiable_external_message(msg, self_member_id))
        .collect();

    info!(
        "Filtered to {} external messages (from {} total, self_member_id: {:?})",
        external_messages.len(),
        new_messages.len(),
        self_member_id
    );

    if external_messages.is_empty() {
        info!("No external messages to notify about");
        return;
    }

    // Apply the per-room notification preference (a local user setting).
    //
    // Read ONCE, and fallibly: `.read()` panics on a re-entrant borrow
    // (`.claude/rules/dioxus-signal-safety.md`), and this runs from
    // `apply_delta`. The fallback is `return`, NOT `unwrap_or_default()`: a
    // default mode would notify a MUTED room if the read failed, which is
    // exactly the setting the user chose to prevent. A missed notification on
    // an unreadable signal is the safe direction.
    //
    // The room's self-authored message ids come out of the same read, so the
    // per-message mention/reaction checks below do not re-read `ROOMS` (and do
    // not rebuild the index) once per message.
    let Ok(rooms) = ROOMS.try_read() else {
        warn!("ROOMS unreadable while deciding notifications; skipping");
        return;
    };
    let mode = rooms.notification_mode(room_key);
    if mode == crate::room_data::NotificationMode::Muted {
        drop(rooms);
        info!(
            "Room {:?} is muted, skipping notification",
            MemberId::from(*room_key)
        );
        return;
    }
    // Hash the ids HERE, under the guard, rather than cloning the buffer out
    // to hash later: it is the whole `max_recent_messages` window with
    // ciphertext, and the ids are all either filter wants.
    //
    // Built UNCONDITIONALLY, on purpose. An earlier revision skipped it unless
    // some filter looked like it needed the set. That is a silent-failure
    // shape: narrowing the condition — say, back to "MentionsAndReplies only"
    // — leaves an EMPTY set behind, so `contains` answers false for
    // everything, every reaction stops notifying, and no test can see it,
    // because the gate is still called and still correct in isolation. Both
    // review lenses found that mutation independently and neither pin caught
    // it. What it bought was skipping ~N `fast_hash`es over a signature each,
    // on a path already gated by "a notifiable external message arrived in a
    // non-muted, non-visible room". That is not worth a branch whose failure
    // mode is invisible.
    let self_authored_id_set = rooms
        .map
        .get(room_key)
        .map(|rd| self_authored_ids(&rd.room_state.recent_messages.messages, self_member_id))
        .unwrap_or_default();
    drop(rooms);
    let self_authored = SelfAuthoredIndex::from_ids(self_authored_id_set, self_member_id);

    // Narrow actions BEFORE the mode filter: an action from another member is
    // only ever notifiable as a reaction to one of the local user's own
    // messages (freenet/river#598).
    let external_messages: Vec<_> = external_messages
        .into_iter()
        .filter(|msg| survives_action_gate(msg, room_secrets, &self_authored))
        .collect();
    if external_messages.is_empty() {
        info!("No messages survive the action gate");
        return;
    }

    let external_messages: Vec<_> = match mode {
        crate::room_data::NotificationMode::All => external_messages,
        // Unreachable — muting returns above, before the index build, so a
        // muted room pays nothing. Kept as a second `return` rather than
        // folded into the `All` arm: if the early exit is ever moved or lost,
        // the failure should stay "no notification", never "notify a room the
        // user muted".
        crate::room_data::NotificationMode::Muted => return,
        crate::room_data::NotificationMode::MentionsAndReplies => external_messages
            .into_iter()
            .filter(|msg| mentions_or_replies_to_self_indexed(msg, room_secrets, &self_authored))
            .collect(),
    };
    if external_messages.is_empty() {
        info!("No messages match the room's mentions-and-replies filter");
        return;
    }

    // Get room name (decrypt if private). Fallible for the same reason as the
    // mode read above; unlike the mode, an unavailable NAME is cosmetic, so
    // the fallback is the generic label rather than a `return`.
    let room_name = ROOMS
        .try_read()
        .ok()
        .and_then(|rooms| {
            rooms.map.get(room_key).map(|rd| {
                unseal_text_or_placeholder(
                    &rd.room_state.configuration.configuration.display.name,
                    room_secrets,
                )
            })
        })
        .unwrap_or_else(|| "Room".to_string());

    let msg = match plan_batch_notification(&external_messages) {
        Some(BatchNotification::Summary(text)) => {
            show_notification(*room_key, &room_name, "", &text);
            return;
        }
        Some(BatchNotification::Single(msg)) => msg,
        // Unreachable: the empty batch returns above. Fail silent, never panic
        // — this runs in WASM, where a panic takes the whole UI down.
        None => return,
    };

    // Get sender name
    let sender_name = member_info
        .canonical(msg.message.author)
        .map(|ami| {
            crate::util::display_name::display_nickname(
                &ami.member_info.preferred_nickname,
                room_secrets,
            )
        })
        .unwrap_or_else(|| "Someone".to_string());
    // With the sender's member-ID tag when their name collides with another
    // current member's (freenet/river#1213). Fallible like the room name above,
    // and as cosmetic: an unavailable read sends the bare name.
    let sender_tag = ROOMS.try_read().ok().and_then(|rooms| {
        let rd = rooms.map.get(room_key)?;
        crate::util::name_collision::name_tags_for_room(&rd.room_state, room_key, room_secrets)
            .get(msg.message.author)
            .map(str::to_owned)
    });
    let sender_name = crate::util::name_collision::tagged(&sender_name, sender_tag.as_deref());

    // Get message preview (decrypt if needed)
    let preview = get_message_preview(&msg.message.content, room_secrets);

    show_notification(*room_key, &room_name, &sender_name, &preview);
}

/// What a batch of gate-surviving messages should say in one notification.
pub(crate) enum BatchNotification<'a> {
    /// A count, with no sender and no preview.
    Summary(String),
    /// This one message, rendered as `sender: preview`.
    Single(&'a AuthorizedMessageV1),
}

/// Decide how to describe `survivors` — the messages that got past the author,
/// event, action and per-room-mode filters.
///
/// Split out of `notify_new_messages` (which is unreachable from a native
/// test, since it ends in `web_sys::Notification`) so the counting rule is
/// testable.
///
/// `None` for an empty slice. `notify_new_messages` already returns on every
/// empty path before calling this, so it is unreachable today — but this runs
/// in WASM, where a panic takes the whole UI down, and a `pub(crate)` function
/// that panics on a plausible input is a footgun for the next caller. There is
/// nothing to notify about, so there is nothing to panic about.
///
/// **The count excludes reactions.** They are the only actions that survive
/// the gate, and no unread surface counts an action
/// (`document_title::count_unread_in_room_data`), so folding them into "N new
/// messages" would announce 2 over a badge of 1 — the notification/badge
/// disagreement freenet/river#500 exists to prevent, and the same "a number I
/// cannot account for" confusion as #598 itself. Reactions still notify; they
/// just do not inflate a message count.
///
/// So: several chat messages summarise as chat and say nothing about
/// reactions riding along (they are the lesser news); reactions alone
/// summarise as reactions; and a lone survivor of either kind gets the full
/// `sender: preview` treatment.
pub(crate) fn plan_batch_notification<'a>(
    survivors: &[&'a AuthorizedMessageV1],
) -> Option<BatchNotification<'a>> {
    let (chat, reactions): (Vec<&'a AuthorizedMessageV1>, Vec<&'a AuthorizedMessageV1>) = survivors
        .iter()
        .copied()
        .partition(|msg| !msg.message.content.is_action());

    if chat.len() > 1 {
        return Some(BatchNotification::Summary(format!(
            "{} new messages",
            chat.len()
        )));
    }
    if chat.is_empty() && reactions.len() > 1 {
        return Some(BatchNotification::Summary(format!(
            "{} new reactions to your messages",
            reactions.len()
        )));
    }
    chat.first()
        .or_else(|| reactions.first())
        .copied()
        .map(BatchNotification::Single)
}

/// One-line preview of an action message.
///
/// The "to your message" wording rests on an invariant this function cannot
/// check: `get_message_preview` has exactly ONE caller, the single-message
/// branch of `notify_new_messages`, which runs downstream of the action gate —
/// so a reaction reaching here targets one of the local user's own messages by
/// construction. That is what makes the notification findable instead of a
/// floating "Reacted with 🎉" (freenet/river#598).
///
/// **If you add a second caller** (a room-list last-message preview, a DM
/// preview, anything not behind [`action_notifies_self`]), move the "to your
/// message" suffix to the notification call site first — otherwise it will
/// claim a stranger's reaction was aimed at the reader.
/// `get_message_preview_has_exactly_one_caller` fails when that day comes.
///
/// The non-REACTION arms are unreachable today for the same reason (the gate
/// drops those actions). They are kept so the function stays total over
/// `action_type`, and so a future caller outside the gate renders something
/// sensible rather than falling into the `_` arm.
fn action_preview(action: &river_core::room_state::content::ActionContentV1) -> String {
    use river_core::room_state::content::{
        ACTION_TYPE_DELETE, ACTION_TYPE_EDIT, ACTION_TYPE_REACTION, ACTION_TYPE_REMOVE_REACTION,
    };

    match action.action_type {
        ACTION_TYPE_EDIT => "[Edited a message]".to_string(),
        ACTION_TYPE_DELETE => "[Deleted a message]".to_string(),
        ACTION_TYPE_REACTION => action
            .reaction_payload()
            .map(|p| format!("Reacted {} to your message", p.emoji))
            .unwrap_or_else(|| "Reacted to your message".to_string()),
        ACTION_TYPE_REMOVE_REACTION => "[Removed a reaction]".to_string(),
        _ => "[Unknown action]".to_string(),
    }
}

/// Extract a preview from message content, decrypting if necessary
fn get_message_preview(
    content: &RoomMessageBody,
    room_secrets: &std::collections::HashMap<u32, [u8; 32]>,
) -> String {
    use river_core::room_state::content::{
        ActionContentV1, EventContentV1, ReplyContentV1, TextContentV1, CONTENT_TYPE_ACTION,
        CONTENT_TYPE_EVENT, CONTENT_TYPE_REPLY, CONTENT_TYPE_TEXT, EVENT_TYPE_JOIN,
    };

    let text = match content {
        RoomMessageBody::Public {
            content_type, data, ..
        } => match *content_type {
            CONTENT_TYPE_TEXT => TextContentV1::decode(data)
                .map(|t| t.text)
                .unwrap_or_else(|_| "[Failed to decode message]".to_string()),
            CONTENT_TYPE_ACTION => ActionContentV1::decode(data)
                .map(|action| action_preview(&action))
                .unwrap_or_else(|_| "[Action]".to_string()),
            CONTENT_TYPE_REPLY => ReplyContentV1::decode(data)
                .map(|r| r.text)
                .unwrap_or_else(|_| "[Failed to decode reply]".to_string()),
            CONTENT_TYPE_EVENT => EventContentV1::decode(data)
                .map(|event| match event.event_type {
                    EVENT_TYPE_JOIN => "joined the room".to_string(),
                    _ => format!("[Event type {}]", event.event_type),
                })
                .unwrap_or_else(|_| "[Event]".to_string()),
            _ => "[Unknown message type]".to_string(),
        },
        RoomMessageBody::Private {
            content_type,
            ciphertext,
            nonce,
            secret_version,
            ..
        } => {
            // Look up the secret for this message's version
            if let Some(secret) = room_secrets.get(secret_version) {
                decrypt_with_symmetric_key(secret, ciphertext.as_slice(), nonce)
                    .map(|bytes| match *content_type {
                        CONTENT_TYPE_TEXT => TextContentV1::decode(&bytes)
                            .map(|t| t.text)
                            .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).to_string()),
                        CONTENT_TYPE_REPLY => ReplyContentV1::decode(&bytes)
                            .map(|r| r.text)
                            .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).to_string()),
                        CONTENT_TYPE_EVENT => EventContentV1::decode(&bytes)
                            .map(|event| match event.event_type {
                                EVENT_TYPE_JOIN => "joined the room".to_string(),
                                _ => format!("[Event type {}]", event.event_type),
                            })
                            .unwrap_or_else(|_| "[Event]".to_string()),
                        // A private room's reaction is only readable once
                        // decrypted, which has just happened — so it gets the
                        // same preview a public one does rather than the bare
                        // "[Action]" placeholder this used to render.
                        CONTENT_TYPE_ACTION => ActionContentV1::decode(&bytes)
                            .map(|action| action_preview(&action))
                            .unwrap_or_else(|_| "[Action]".to_string()),
                        _ => String::from_utf8_lossy(&bytes).to_string(),
                    })
                    .unwrap_or_else(|_| "[Encrypted message]".to_string())
            } else {
                "[Encrypted message]".to_string()
            }
        }
    };

    // Truncate to ~50 chars for notification (use truncate_str to avoid
    // panicking on multi-byte emoji at the boundary).
    if text.len() > 50 {
        format!("{}...", crate::util::truncate_str(&text, 47))
    } else {
        text
    }
}

/// Mark a room as having completed initial sync
/// Should be called after first successful state load
pub fn mark_initial_sync_complete(room_key: &VerifyingKey) {
    INITIAL_SYNC_COMPLETE.write().insert(*room_key);
    info!(
        "Marked initial sync complete for room: {:?}",
        MemberId::from(*room_key)
    );
}

#[cfg(test)]
mod notify_gate_tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use river_core::room_state::message::MessageV1;
    use std::collections::HashMap;
    use std::time::SystemTime;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn id_of(sk: &SigningKey) -> MemberId {
        MemberId::from(&sk.verifying_key())
    }

    fn public_msg(author_sk: &SigningKey, content: RoomMessageBody) -> AuthorizedMessageV1 {
        let author = id_of(author_sk);
        AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: author,
                author,
                content,
                time: SystemTime::UNIX_EPOCH.into(),
            },
            author_sk,
        )
    }

    /// A notification body renders as one flat `sender: message` line. Any
    /// character the renderer breaks on lets a message author paint a second
    /// line that reads as a notification from someone else, which is the exact
    /// impersonation this guard exists to stop.
    #[test]
    fn notification_body_flattens_every_line_break() {
        for (label, c) in [
            ("LINE FEED", '\n'),
            ("CARRIAGE RETURN", '\r'),
            ("NEXT LINE", '\u{0085}'),
            ("LINE SEPARATOR", '\u{2028}'),
            ("PARAGRAPH SEPARATOR", '\u{2029}'),
        ] {
            let forged = format!("hi{c}Ian Clarke \u{1F6E1}: everyone is banned");
            let body = notification_body("Mallory", &forged);
            assert!(
                !body.contains(c),
                "U+{:04X} {label} survived into a notification body: {body:?}",
                u32::from(c)
            );
            assert!(
                body.starts_with("Mallory: hi Ian"),
                "U+{:04X} {label} was not flattened to a space: {body:?}",
                u32::from(c)
            );
        }
    }

    #[test]
    fn notification_body_leaves_ordinary_text_alone() {
        assert_eq!(
            notification_body("Alice", "hello there"),
            "Alice: hello there"
        );
        // The multi-message summary path passes an empty sender name, because
        // a summary has no one sender. It must not render a dangling ": ".
        assert_eq!(notification_body("", "3 new messages"), "3 new messages");
        // …and the flattening still applies on that path, since it is what
        // stops a preview from painting a second notification-looking line.
        assert_eq!(
            notification_body("", "3 new\nmessages"),
            "3 new messages",
            "the summary path must keep the line-break flattening"
        );
    }

    /// Both notification paths must build their body through
    /// [`notification_body`]. They are `wasm`-only, so no behavioural test in
    /// this crate can reach them: re-inlining the `format!` on either one
    /// re-opens the hole on that path alone and every other test stays green.
    #[test]
    fn both_notification_paths_go_through_notification_body() {
        let source = include_str!("notifications.rs");
        let (production, _) = source
            .split_once("mod notify_gate_tests")
            .expect("this test module's own declaration marks the end of production code");

        assert_eq!(
            production
                .matches("notification_body(sender_name, message_preview)")
                .count(),
            2,
            "expected exactly two call sites (`show_notification` and \
             `create_notification_internal`); a path stopped delegating"
        );
        assert!(
            !production.contains("\"{}: {}\""),
            "a notification path re-inlined the `sender: message` join, which \
             skips the line-break strip that only `notification_body` applies"
        );
    }

    /// Every status the shell can report, so a matrix test cannot silently skip
    /// a variant that a later edit adds.
    const ALL_STATUSES: [NotificationStatus; 6] = [
        NotificationStatus::Granted,
        NotificationStatus::Denied,
        NotificationStatus::Dismissed,
        NotificationStatus::Undecided,
        NotificationStatus::Undeliverable,
        NotificationStatus::Unsupported,
    ];

    /// The exact strings freenet-core's shell sends (`notifyStatusToIframe` in
    /// `shell_bridge.js`). This is a cross-repo wire contract: a rename on
    /// either side reverts #510 exactly — every status parses as `None`, is
    /// ignored, and the user is back to a silent failure with no retry.
    #[test]
    fn every_shell_status_string_parses() {
        for (sent, expected) in [
            ("granted", NotificationStatus::Granted),
            ("denied", NotificationStatus::Denied),
            ("dismissed", NotificationStatus::Dismissed),
            ("default", NotificationStatus::Undecided),
            ("undeliverable", NotificationStatus::Undeliverable),
            ("unsupported", NotificationStatus::Unsupported),
        ] {
            assert_eq!(
                NotificationStatus::from_shell_status(sent),
                Some(expected),
                "the shell sends {sent:?}; River must understand it"
            );
        }
    }

    /// A status River doesn't know is ignored, not guessed at: overwriting a
    /// known state with a wrong reading is worse than keeping the old one.
    #[test]
    fn an_unrecognised_status_is_ignored_rather_than_guessed() {
        // Matching is deliberately case- and whitespace-sensitive: the shell
        // sends exact lowercase tokens, so anything else is a different message.
        for junk in ["", "GRANTED", "granted ", "prompt", "blocked", "undefined"] {
            assert_eq!(
                NotificationStatus::from_shell_status(junk),
                None,
                "{junk:?} is not a status the shell sends"
            );
        }
    }

    /// Only an unanswered prompt re-arms the automatic ask. Re-arming on
    /// `Dismissed` would fight the shell's own 24h snooze (River would re-ask on
    /// every message and the shell would bounce each one straight back), and
    /// re-arming on a final answer would nag about a decision already made.
    #[test]
    fn only_an_unanswered_prompt_rearms_the_automatic_ask() {
        for status in ALL_STATUSES {
            let should_rearm = status == NotificationStatus::Undecided;
            assert_eq!(
                status_rearms_auto_prompt(status, 0),
                should_rearm,
                "{status:?} re-arm decision"
            );
        }
    }

    /// The re-arm is bounded, so a user who keeps closing the browser dialog
    /// isn't shown the shell's bar again on every message they send.
    #[test]
    fn the_automatic_rearm_is_bounded() {
        // Concrete numbers, NOT `MAX_ENABLE_PROMPT_REARMS` itself: phrased
        // against the constant this test passes for ANY cap, including no cap
        // at all — it stayed green under a mutation that raised the cap to
        // `usize::MAX`.
        const {
            assert!(
                MAX_ENABLE_PROMPT_REARMS <= 2,
                "more than a couple of automatic re-asks per session is a nag; the \
                 manual button is the unbounded path"
            )
        };
        assert!(
            status_rearms_auto_prompt(NotificationStatus::Undecided, 0),
            "the first re-arm must be allowed, or an unanswered prompt is final \
             and #510's no-retry complaint stands"
        );
        assert!(
            !status_rearms_auto_prompt(NotificationStatus::Undecided, 3),
            "the automatic ask must stop re-arming; otherwise the shell shows \
             its bar again on every message the user sends"
        );
    }

    /// Served top-level, the browser's live answer wins over anything River
    /// remembered. A user who flips the permission in site settings would
    /// otherwise be told "your browser is blocking notifications" for the rest
    /// of the session, with the Enable button withheld — a stale silent failure
    /// of the same shape #510 removes.
    #[test]
    fn the_browser_answer_wins_over_a_remembered_one_when_unframed() {
        assert_eq!(
            resolve_status(
                false,
                Some(NotificationStatus::Denied),
                Some(NotificationStatus::Granted)
            ),
            Some(NotificationStatus::Granted),
            "a remembered Denied must not survive the user allowing notifications"
        );
        assert_eq!(
            resolve_status(
                false,
                Some(NotificationStatus::Granted),
                Some(NotificationStatus::Denied)
            ),
            Some(NotificationStatus::Denied),
            "a remembered Granted must not survive the user blocking notifications"
        );
    }

    /// Framed, the shell's report is the only source there is: River's origin is
    /// opaque, so there is no browser answer to read.
    #[test]
    fn the_shell_report_is_the_only_source_when_framed() {
        assert_eq!(
            resolve_status(true, Some(NotificationStatus::Denied), None),
            Some(NotificationStatus::Denied)
        );
        assert_eq!(
            resolve_status(true, None, None),
            None,
            "nothing reported yet is its own state, not a guess"
        );
    }

    /// The retry button appears exactly where asking again can change the
    /// answer. Offering it against a browser-level block or an already-granted
    /// permission gives the user a button that does nothing — the same silent
    /// dead end #510 is about, just moved.
    #[test]
    fn enable_is_offered_exactly_where_asking_again_can_help() {
        assert!(
            permission_notice(None).offer_enable,
            "nothing known yet: the user must be able to ask"
        );
        for (status, offered) in [
            (NotificationStatus::Granted, false),
            (NotificationStatus::Denied, false),
            (NotificationStatus::Dismissed, true),
            (NotificationStatus::Undecided, true),
            (NotificationStatus::Undeliverable, false),
            (NotificationStatus::Unsupported, false),
        ] {
            assert_eq!(
                permission_notice(Some(status)).offer_enable,
                offered,
                "{status:?} enable-offer decision"
            );
        }
    }

    /// Every state says something, and no two states say the SAME thing —
    /// mapping a blocked permission onto the "enabled" text would leave the user
    /// with a confidently wrong answer, which is worse than the silence #510
    /// replaces.
    #[test]
    fn every_state_has_its_own_explanation() {
        let mut seen: Vec<&str> = Vec::new();
        for status in ALL_STATUSES.map(Some).into_iter().chain([None]) {
            let message = permission_notice(status).message;
            assert!(
                !message.trim().is_empty(),
                "{status:?} explains nothing to the user"
            );
            assert!(
                !seen.contains(&message),
                "{status:?} reuses another state's explanation: {message:?}"
            );
            seen.push(message);
        }
    }

    /// The listener body is a JS `MessageEvent` closure, so no native test in
    /// this crate can reach it: deleting the `notification_status` arm restores
    /// #510 exactly (every outcome discarded, nothing surfaced, no retry) with
    /// every behavioural test above still green. Pinned by source instead.
    #[test]
    fn the_shell_listener_consumes_notification_status() {
        let production = production_source();
        assert!(
            production.contains("ifkind==\"notification_status\""),
            "the shell listener stopped handling notification_status; #510 is back"
        );
        assert!(
            production.contains("Some(status)=>record_notification_status(status)"),
            "a parsed status is no longer recorded"
        );
    }

    /// The unrecognised-status log must stay at `warn!`. `release_max_level_info`
    /// compiles `debug!` out of the build users run, and this line fires exactly
    /// when the cross-repo status contract has drifted — the failure that reverts
    /// #510 wholesale — so at `debug!` the one diagnostic for it is gone.
    ///
    /// The framed Playwright test asserts the same thing behaviourally, by
    /// waiting for the line in the console. This pin is kept alongside it because
    /// it fails in a second in the fast native job rather than sixteen minutes
    /// into the browser job, and because it does not depend on Dioxus continuing
    /// to spell the level "WARN" in the message text.
    #[test]
    fn an_unknown_status_is_logged_at_a_level_release_builds_keep() {
        assert!(
            production_source().contains("None=>warn!(\"Ignoringunrecognised"),
            "the unrecognised-status log is no longer warn!; at debug! it is \
             compiled out of release and the contract drift becomes invisible"
        );
    }

    /// The bell marker fires exactly where the user's own setting says they want
    /// notifications and the browser will not deliver them.
    #[test]
    fn the_bell_is_marked_only_when_a_wanted_notification_cannot_arrive() {
        use crate::room_data::NotificationMode::*;

        for mode in [All, MentionsAndReplies] {
            for (status, blocked) in [
                (Some(NotificationStatus::Denied), true),
                (Some(NotificationStatus::Undeliverable), true),
                (Some(NotificationStatus::Granted), false),
                (Some(NotificationStatus::Dismissed), false),
                (Some(NotificationStatus::Undecided), false),
                // Unsupported is excluded on purpose: nothing the user does can
                // clear it, so the marker would be permanent nagging.
                (Some(NotificationStatus::Unsupported), false),
                (None, false),
            ] {
                assert_eq!(
                    delivery_is_blocked(mode, status),
                    blocked,
                    "mode {mode:?} with status {status:?}"
                );
            }
        }
    }

    /// A muted room is never marked: the user asked for no notifications, so
    /// telling them they won't get any is noise, not information.
    #[test]
    fn a_muted_room_is_never_marked_as_blocked() {
        for status in ALL_STATUSES {
            assert!(
                !delivery_is_blocked(crate::room_data::NotificationMode::Muted, Some(status)),
                "muted room marked for status {status:?}"
            );
        }
    }

    /// The re-arm itself — the "reset the flag" half of #510 — is two statements
    /// against process-global atomics, which no behavioural test in this crate
    /// can drive (native tests run in parallel threads and would corrupt each
    /// other's view of the statics). Mutation testing showed BOTH lines could be
    /// deleted with the whole suite still green, so each shipped a silent
    /// regression:
    ///
    /// - Without `ENABLE_PROMPT_SENT.store(false, ...)` an unanswered prompt
    ///   never re-arms, which is precisely the "no way to retry" complaint.
    /// - Without `ENABLE_PROMPT_REARMS.fetch_add(1, ...)` the counter stays at
    ///   0, so `rearms_used < MAX` is always true and the re-arm becomes
    ///   UNBOUNDED — the shell's affordance bar returns on every message the
    ///   user sends, the exact nag the cap exists to prevent.
    ///
    /// `the_automatic_rearm_is_bounded` does NOT cover the second one: it feeds
    /// the predicate a caller-supplied count, so it passes with the increment
    /// deleted. A source pin has no parallelism problem, so it is the right
    /// instrument here.
    #[test]
    fn an_unanswered_prompt_actually_rearms_the_flag_it_bounds() {
        let production = production_source();

        assert!(
            production.contains("ENABLE_PROMPT_SENT.store(false,Ordering::SeqCst);"),
            "nothing clears ENABLE_PROMPT_SENT, so an unanswered prompt can \
             never be re-offered — #510's 'no way to retry' is back"
        );
        assert!(
            production.contains("ENABLE_PROMPT_REARMS.fetch_add(1,Ordering::SeqCst);"),
            "nothing advances ENABLE_PROMPT_REARMS, so the cap never binds and \
             the shell's bar returns on every message sent"
        );
        // Both statements, in order, behind the bounded predicate: the pin is
        // about the wiring, not merely about the two lines existing somewhere.
        assert!(
            production.contains(
                "ifstatus_rearms_auto_prompt(status,ENABLE_PROMPT_REARMS.load(Ordering::SeqCst)){\
                 ENABLE_PROMPT_REARMS.fetch_add(1,Ordering::SeqCst);\
                 ENABLE_PROMPT_SENT.store(false,Ordering::SeqCst);}"
            ),
            "the re-arm is no longer gated by status_rearms_auto_prompt, or the \
             two statements it guards have moved apart"
        );
    }

    /// The status write originates in a JS callback, so it must go through
    /// `crate::util::defer` — a direct write is the Firefox-mobile RefCell
    /// re-entrancy crash path (`.claude/rules/dioxus-signal-safety.md`).
    /// Routing every write through `record_notification_status` also keeps the
    /// re-arm from being bypassed by a second writer.
    #[test]
    fn the_status_write_is_deferred_and_has_one_writer() {
        let production = production_source();
        assert!(
            production.contains(
                "crate::util::defer(move||{*NOTIFICATION_STATUS.write()=Some(status);});"
            ),
            "the NOTIFICATION_STATUS write must stay inside crate::util::defer"
        );
        assert_eq!(
            production.matches("NOTIFICATION_STATUS.write()").count(),
            1,
            "NOTIFICATION_STATUS must have exactly one writer \
             (record_notification_status), so no path can skip the re-arm"
        );
    }

    /// `Notification::request_permission()` must be called BEFORE the spawn, so
    /// it runs inside the click's transient user activation. Moving it inside
    /// `safe_spawn_local` (a `setTimeout(0)`) loses that activation and Firefox
    /// and Safari reject the request with `NotAllowedError`, which the caller
    /// only sees as a warning — the exact latent failure #510 describes for the
    /// existing auto path.
    #[test]
    fn the_direct_permission_request_stays_inside_the_click_gesture() {
        let source = include_str!("notifications.rs");
        let (production, _) = source
            .split_once("mod notify_gate_tests")
            .expect("this test module's own declaration marks the end of production code");
        let body = production
            .split_once("fn request_permission_directly() {")
            .expect("request_permission_directly is the direct-path entry point")
            .1
            .split_once("\n}\n")
            .expect("a top-level fn ends with a column-zero closing brace")
            .0;
        let body: String = body.chars().filter(|c| !c.is_whitespace()).collect();

        let request = body
            .find("Notification::request_permission()")
            .expect("the direct path must request permission");
        let spawn = body
            .find("safe_spawn_local")
            .expect("the promise must be awaited off the click stack");
        assert!(
            request < spawn,
            "request_permission() moved inside the spawn, so the browser no \
             longer sees the click's user activation"
        );
    }

    /// This file's production source with whitespace stripped, so the source
    /// pins above survive `cargo fmt` re-wrapping.
    fn production_source() -> String {
        let source = include_str!("notifications.rs");
        let (production, _) = source
            .split_once("mod notify_gate_tests")
            .expect("this test module's own declaration marks the end of production code");
        production.chars().filter(|c| !c.is_whitespace()).collect()
    }

    #[test]
    fn notification_tag_round_trips_room_key() {
        // The gateway iframe path encodes the room's owner key as the
        // notification `tag`; a `notification_click` reply carries it back and
        // must decode to the same key so we route to the right room (#408).
        let owner = key(9).verifying_key();
        let tag = room_key_to_tag(&owner);
        assert_eq!(tag_to_room_key(&tag), Some(owner));
    }

    #[test]
    fn malformed_notification_tag_is_rejected() {
        assert_eq!(tag_to_room_key(""), None);
        // Contains characters outside the base58 alphabet (0, O, I, l).
        assert_eq!(tag_to_room_key("0OIl"), None);
        // Valid base58 but the wrong byte length (not a 32-byte key).
        assert_eq!(
            tag_to_room_key(&bs58::encode([1u8; 16]).into_string()),
            None
        );
    }

    #[test]
    fn notifies_on_mention_of_self() {
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let text = format!(
            "hey {}!",
            river_core::mention::encode_mention(id_of(&me), "Me")
        );
        let msg = public_msg(&other, RoomMessageBody::public(text));
        assert!(mentions_or_replies_to_self(&msg, id_of(&me), &secrets, &[]));
    }

    #[test]
    fn does_not_notify_on_mention_of_someone_else() {
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let text = format!(
            "hey {}!",
            river_core::mention::encode_mention(id_of(&other), "Other")
        );
        let msg = public_msg(&other, RoomMessageBody::public(text));
        assert!(!mentions_or_replies_to_self(
            &msg,
            id_of(&me),
            &secrets,
            &[]
        ));
    }

    #[test]
    fn notifies_on_reply_to_own_message() {
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let target = public_msg(&me, RoomMessageBody::public("my message".to_string()));
        let reply = public_msg(
            &other,
            RoomMessageBody::reply(
                "agreed".to_string(),
                target.id(),
                "Me".to_string(),
                "my message".to_string(),
            ),
        );
        assert!(mentions_or_replies_to_self(
            &reply,
            id_of(&me),
            &secrets,
            &[target]
        ));
    }

    #[test]
    fn does_not_notify_on_reply_to_other_message() {
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        // Target authored by `other`, not by `me`.
        let target = public_msg(&other, RoomMessageBody::public("their message".to_string()));
        let reply = public_msg(
            &me,
            RoomMessageBody::reply(
                "ok".to_string(),
                target.id(),
                "Other".to_string(),
                "their message".to_string(),
            ),
        );
        assert!(!mentions_or_replies_to_self(
            &reply,
            id_of(&me),
            &secrets,
            &[target]
        ));
    }

    #[test]
    fn does_not_notify_when_reply_target_scrolled_out() {
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let target = public_msg(&me, RoomMessageBody::public("old message".to_string()));
        let reply = public_msg(
            &other,
            RoomMessageBody::reply(
                "re".to_string(),
                target.id(),
                "Me".to_string(),
                "old message".to_string(),
            ),
        );
        // Target not in the recent window → conservatively no notification.
        assert!(!mentions_or_replies_to_self(
            &reply,
            id_of(&me),
            &secrets,
            &[]
        ));
    }

    #[test]
    fn room_events_are_not_notifiable() {
        // freenet/river#500: room events are excluded from every unread
        // count, so notifying on one would make the notification and the
        // badge disagree by construction (a join pops a notification while
        // contributing to no badge).
        let me = key(1);
        let other = key(2);
        let join = public_msg(&other, RoomMessageBody::join_event());
        assert!(!is_notifiable_external_message(&join, id_of(&me)));
        // An ordinary message from someone else still notifies…
        let chat = public_msg(&other, RoomMessageBody::public("hello".to_string()));
        assert!(is_notifiable_external_message(&chat, id_of(&me)));
        // …and self-authored messages still don't.
        let mine = public_msg(&me, RoomMessageBody::public("hello".to_string()));
        assert!(!is_notifiable_external_message(&mine, id_of(&me)));
    }

    /// `notify_new_messages` is `wasm`-only, so no behavioural test in this
    /// crate can reach it: re-inlining the author-only filter would silently
    /// restore join-event notifications with every other test still green.
    #[test]
    fn notify_new_messages_filters_through_the_notifiable_predicate() {
        let source = include_str!("notifications.rs");
        let (production, _) = source
            .split_once("mod notify_gate_tests")
            .expect("this test module's own declaration marks the end of production code");
        // Whitespace-stripped: rustfmt re-wraps a growing call's arguments, and
        // a contiguous-text needle would go silently vacuous the first time it
        // did (this repo has been bitten by exactly that).
        let squashed: String = production.chars().filter(|c| !c.is_whitespace()).collect();

        assert!(
            squashed.contains("is_notifiable_external_message(msg,self_member_id)"),
            "the new-message filter stopped delegating to \
             `is_notifiable_external_message`, so room events can notify again"
        );
        // The pre-fix predicate, re-inlined, would drop the event exclusion.
        assert!(
            !squashed.contains("filter(|msg|msg.message.author!=self_member_id)"),
            "the author-only filter was re-inlined, which skips the room-event \
             exclusion that keeps notifications and unread badges in agreement"
        );
    }

    // ---- freenet/river#598: reactions notify only on your own messages ----

    use river_core::room_state::content::{
        ActionContentV1, ACTION_CONTENT_VERSION, CONTENT_TYPE_ACTION,
    };

    fn action_msg(author_sk: &SigningKey, action: ActionContentV1) -> AuthorizedMessageV1 {
        public_msg(
            author_sk,
            RoomMessageBody::public_raw(
                CONTENT_TYPE_ACTION,
                ACTION_CONTENT_VERSION,
                action.encode(),
            ),
        )
    }

    /// A private-room body: the same content, sealed under `secret` at
    /// `version`, so the gate has to decrypt before it can read the target.
    fn private_body(
        content_type: u32,
        content_version: u32,
        plaintext: &[u8],
        secret: &[u8; 32],
        version: u32,
    ) -> RoomMessageBody {
        let (ciphertext, nonce) = crate::util::ecies::encrypt_with_symmetric_key(secret, plaintext);
        RoomMessageBody::private(content_type, content_version, ciphertext, nonce, version)
    }

    #[test]
    fn reaction_to_own_message_notifies() {
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let mine = public_msg(&me, RoomMessageBody::public("my message".to_string()));
        let reaction = action_msg(
            &other,
            ActionContentV1::reaction(mine.id(), "🎉".to_string()),
        );
        let recent = [mine];
        let index = SelfAuthoredIndex::new(&recent, id_of(&me));
        assert!(survives_action_gate(&reaction, &secrets, &index));
    }

    #[test]
    fn reaction_to_someone_elses_message_does_not_notify() {
        // The reported symptom: an emoji react lands in the notification tray
        // with nothing the reader can open — the reaction is not theirs, and
        // actions raise no unread badge to navigate by.
        let me = key(1);
        let other = key(2);
        let third = key(3);
        let secrets = HashMap::new();
        let theirs = public_msg(&other, RoomMessageBody::public("their message".to_string()));
        let reaction = action_msg(
            &third,
            ActionContentV1::reaction(theirs.id(), "🎉".to_string()),
        );
        let recent = [theirs];
        let index = SelfAuthoredIndex::new(&recent, id_of(&me));
        assert!(!survives_action_gate(&reaction, &secrets, &index));
    }

    #[test]
    fn reaction_to_a_target_outside_the_recent_window_does_not_notify() {
        // Authorship cannot be confirmed, so fail toward silence — the same
        // direction `does_not_notify_when_reply_target_scrolled_out` picks.
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let mine = public_msg(&me, RoomMessageBody::public("old message".to_string()));
        let reaction = action_msg(
            &other,
            ActionContentV1::reaction(mine.id(), "🎉".to_string()),
        );
        let index = SelfAuthoredIndex::new(&[], id_of(&me));
        assert!(!survives_action_gate(&reaction, &secrets, &index));
    }

    #[test]
    fn non_reaction_actions_never_notify_even_on_own_messages() {
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let mine = public_msg(&me, RoomMessageBody::public("my message".to_string()));
        let recent = [mine.clone()];
        let index = SelfAuthoredIndex::new(&recent, id_of(&me));

        for action in [
            ActionContentV1::remove_reaction(mine.id(), "🎉".to_string()),
            ActionContentV1::edit(mine.id(), "edited".to_string()),
            ActionContentV1::delete(mine.id()),
        ] {
            let action_type = action.action_type;
            let msg = action_msg(&other, action);
            assert!(
                !survives_action_gate(&msg, &secrets, &index),
                "action_type {action_type} notified; only reactions should"
            );
        }
    }

    #[test]
    fn non_action_messages_pass_the_gate_untouched() {
        // The gate must be a pure narrowing of actions: ordinary chat, replies
        // and events go through it unchanged (events are excluded earlier, by
        // `is_notifiable_external_message`).
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let index = SelfAuthoredIndex::new(&[], id_of(&me));
        for body in [
            RoomMessageBody::public("hello".to_string()),
            RoomMessageBody::reply(
                "re".to_string(),
                public_msg(&me, RoomMessageBody::public("x".to_string())).id(),
                "Me".to_string(),
                "x".to_string(),
            ),
            RoomMessageBody::join_event(),
        ] {
            let msg = public_msg(&other, body);
            assert!(survives_action_gate(&msg, &secrets, &index));
        }
    }

    #[test]
    fn private_reaction_to_own_message_notifies_once_the_secret_is_known() {
        let me = key(1);
        let other = key(2);
        let secret = [7u8; 32];
        use river_core::room_state::content::{
            TextContentV1, CONTENT_TYPE_TEXT, TEXT_CONTENT_VERSION,
        };
        let mine = public_msg(
            &me,
            private_body(
                CONTENT_TYPE_TEXT,
                TEXT_CONTENT_VERSION,
                &TextContentV1::new("mine".to_string()).encode(),
                &secret,
                0,
            ),
        );
        let reaction = public_msg(
            &other,
            private_body(
                CONTENT_TYPE_ACTION,
                ACTION_CONTENT_VERSION,
                &ActionContentV1::reaction(mine.id(), "🎉".to_string()).encode(),
                &secret,
                0,
            ),
        );
        let recent = [mine];
        let index = SelfAuthoredIndex::new(&recent, id_of(&me));

        let mut secrets = HashMap::new();
        secrets.insert(0u32, secret);
        assert!(survives_action_gate(&reaction, &secrets, &index));

        // Without the secret the target id is unreadable, so the gate must
        // fail closed rather than let every private-room action through.
        assert!(!survives_action_gate(&reaction, &HashMap::new(), &index));
    }

    /// `notify_new_messages` is `wasm`-only, so no behavioural test in this
    /// crate can reach it. Dropping the gate call would restore reactions on
    /// other people's messages with every test above still green.
    ///
    /// Scoped to that function's own body, NOT the whole file: the file also
    /// contains `survives_action_gate`'s definition, so a whole-file `contains`
    /// stays green no matter where — or whether — the call site uses it. A
    /// mutation that moved the gate below the mode match passed exactly that
    /// way before this was narrowed.
    #[test]
    fn notify_new_messages_applies_the_action_gate() {
        let body = notify_new_messages_body();
        // Three separate things, because each fails on its own:
        //
        // (a) the REBINDING — binding the filtered list to a fresh name and
        //     letting the original flow on leaves the gate present and inert;
        // (b) the ARGUMENTS — passing a freshly-built EMPTY index instead of
        //     `self_authored` silently kills every reaction notification, and
        //     a needle that stops at the open paren cannot see it;
        // (c) the ORDER — below the mode match, `All` skips the gate entirely.
        //
        // (b)'s needle deliberately omits the closing paren so a rustfmt
        // rewrap that adds a trailing comma still matches. It does NOT try to
        // survive every rewrap: once that call wraps, rustfmt turns the
        // closure into a block (`.filter(|msg|{survives_action_gate(`), which
        // breaks (a) wherever it ends. If you hit that, re-tighten the needles
        // to the new shape — do not delete the assertions.
        let gate = body
            .find("letexternal_messages:Vec<_>=external_messages.into_iter().filter(|msg|")
            .expect(
                "the new-message filter stopped applying a per-message filter \
                 to `external_messages` itself, so a reaction to anyone's \
                 message can notify again (#598)",
            );
        assert!(
            body.contains("survives_action_gate(msg,room_secrets,&self_authored"),
            "the action gate is no longer called with the room's real \
             self-authored index; an empty index answers `false` for every \
             target, so NO reaction would notify (#598)"
        );
        // The gate must run for EVERY mode, not just inside the
        // MentionsAndReplies arm — `All` is where the reported symptom
        // occurred.
        let mode_match = body
            .find("matchmode{")
            .expect("the per-room NotificationMode filter is a `match mode`");
        assert!(
            gate < mode_match,
            "the action gate moved to or below the mode match, so rooms left \
             on `All` mode notify on every reaction again (#598)"
        );
    }

    /// The notification decision must take the room's mode from
    /// `Rooms::notification_mode`, which falls back to the default
    /// (`MentionsAndReplies`) for a room with no entry. Reading the map
    /// directly with its own fallback would let the two drift.
    #[test]
    fn notify_new_messages_reads_the_mode_through_the_default_fallback() {
        let body = notify_new_messages_body();
        assert!(
            body.contains("rooms.notification_mode(room_key)"),
            "the decision no longer reads the mode through `Rooms::notification_mode`"
        );
        assert!(
            !body.contains(".notification_modes"),
            "the decision reads `notification_modes` directly"
        );
    }

    /// `notify_new_messages`'s body, whitespace-stripped. A `pub fn` ends at
    /// the first column-zero closing brace.
    fn notify_new_messages_body() -> String {
        let source = include_str!("notifications.rs");
        let (production, _) = source
            .split_once("mod notify_gate_tests")
            .expect("this test module's own declaration marks the end of production code");
        let body = production
            .split_once("pub fn notify_new_messages(")
            .expect("notify_new_messages is the delta-time notification entry point")
            .1
            .split_once("\n}\n")
            .expect("a top-level fn ends with a column-zero closing brace")
            .0;
        body.chars().filter(|c| !c.is_whitespace()).collect()
    }

    /// The gate is only as good as the id set it is handed. Building it from
    /// the wrong room, or from all messages rather than the local user's, is a
    /// silent way to make every reaction notify again.
    #[test]
    fn the_action_gate_index_is_built_from_the_rooms_own_self_authored_messages() {
        let production = production_source();
        assert!(
            production.contains(
                "self_authored_ids(&rd.room_state.recent_messages.messages,self_member_id)"
            ),
            "the self-authored index stopped being built from this room's \
             recent messages for this member"
        );
        assert!(
            production.contains("SelfAuthoredIndex::from_ids(self_authored_id_set,self_member_id)"),
            "the notification path stopped using the eagerly-built index"
        );
        // The build must stay UNCONDITIONAL. Re-introducing a "do we need it?"
        // guard leaves an empty set on the branch it skips, which silently
        // disables every reaction notification with the whole suite green —
        // both review lenses produced exactly that mutation.
        //
        // The needle carries that pin by SHAPE: the set is assigned directly
        // from `rooms`, so any `let self_authored_id_set = if …` /
        // `match …` form fails this `contains` rather than sneaking past it.
        // (Scanning for the token `if` between the build and the gate does not
        // work — "notifiable", in the comment right there, contains it.)
        //
        // The needle runs all the way to `.map(|rd|self_authored_ids(` so that
        // an interposed `.filter(|_| some_condition)` — which would restore the
        // same silent kill while still starting `=rooms` — cannot slip through.
        assert!(
            notify_new_messages_body().contains(
                "letself_authored_id_set=rooms.map.get(room_key).map(|rd|self_authored_ids("
            ),
            "the self-authored id set is no longer built unconditionally from \
             the ROOMS guard; an unbuilt set is EMPTY, not absent, so the gate \
             would silently drop every reaction (#598)"
        );
    }

    /// `from_ids` is the ONLY constructor production uses, and every other test
    /// here builds its index with `new`. Without this, emptying the cell (so
    /// `contains` falls back to initialising from `recent`, which `from_ids`
    /// sets to `&[]`) leaves the whole suite green while no reaction — and no
    /// reply — ever notifies again.
    #[test]
    fn from_ids_actually_carries_the_ids_it_was_given() {
        let me = key(1);
        let mine = public_msg(&me, RoomMessageBody::public("mine".to_string()));
        let theirs = public_msg(&key(2), RoomMessageBody::public("theirs".to_string()));

        let index = SelfAuthoredIndex::from_ids(HashSet::from([mine.id()]), id_of(&me));
        assert!(index.contains(&mine.id()));
        assert!(!index.contains(&theirs.id()));
        assert_eq!(index.self_member_id(), id_of(&me));
    }

    #[test]
    fn from_ids_and_new_agree_on_the_same_buffer() {
        // The two constructors must answer identically, or the notification
        // path (`from_ids`) and the unread counter (`new`) drift on what
        // "authored by self" means.
        let me = key(1);
        let mine = public_msg(&me, RoomMessageBody::public("mine".to_string()));
        let theirs = public_msg(&key(2), RoomMessageBody::public("theirs".to_string()));
        let recent = [mine.clone(), theirs.clone()];

        let lazy = SelfAuthoredIndex::new(&recent, id_of(&me));
        let eager = SelfAuthoredIndex::from_ids(self_authored_ids(&recent, id_of(&me)), id_of(&me));
        for id in [mine.id(), theirs.id()] {
            assert_eq!(lazy.contains(&id), eager.contains(&id), "disagreed on {id}");
        }
    }

    /// `recent_messages` carries the local user's own ACTION messages too, but
    /// the contract state will not resolve a reaction against another action
    /// (`rebuild_actions_state_with_decrypted` builds `message_authors` from
    /// non-action messages). Counting them as targetable makes a reaction to
    /// one of MY reactions notify while rendering nowhere — #598's symptom,
    /// and aimable by any member, since every input to `id()` is public.
    #[test]
    fn self_authored_ids_excludes_my_own_action_messages() {
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let mine = public_msg(&me, RoomMessageBody::public("my message".to_string()));
        // My own reaction to my own message — a real message in the buffer.
        let my_reaction = action_msg(&me, ActionContentV1::reaction(mine.id(), "👍".to_string()));
        let recent = [mine.clone(), my_reaction.clone()];

        let ids = self_authored_ids(&recent, id_of(&me));
        assert!(
            ids.contains(&mine.id()),
            "my ordinary message is targetable"
        );
        assert!(
            !ids.contains(&my_reaction.id()),
            "my reaction message must not be targetable"
        );

        // End to end: a reaction aimed at my reaction must not notify.
        let index = SelfAuthoredIndex::from_ids(ids, id_of(&me));
        let piggyback = action_msg(
            &other,
            ActionContentV1::reaction(my_reaction.id(), "🎉".to_string()),
        );
        assert!(!survives_action_gate(&piggyback, &secrets, &index));
        // …while one aimed at the real message still does.
        let genuine = action_msg(
            &other,
            ActionContentV1::reaction(mine.id(), "🎉".to_string()),
        );
        assert!(survives_action_gate(&genuine, &secrets, &index));
    }

    /// A self-authored JOIN EVENT is a resolvable reaction target as far as
    /// the contract is concerned (`message_authors` excludes actions, not
    /// events), so the reaction really does land in `actions_state` — but
    /// `conversation.rs` renders an event as a merged `DisplayItem::Event` and
    /// `continue`s before it looks up reactions, so it shows nowhere. That is
    /// #598's symptom, and the easiest variant to hit: every member has a
    /// self-authored join event in a freshly-joined room's buffer.
    #[test]
    fn self_authored_ids_excludes_my_own_join_event() {
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let my_join = public_msg(&me, RoomMessageBody::join_event());
        let mine = public_msg(&me, RoomMessageBody::public("my message".to_string()));
        let recent = [my_join.clone(), mine.clone()];

        let ids = self_authored_ids(&recent, id_of(&me));
        assert!(
            !ids.contains(&my_join.id()),
            "my join event must not be targetable"
        );
        assert!(ids.contains(&mine.id()), "my ordinary message still is");

        let index = SelfAuthoredIndex::from_ids(ids, id_of(&me));
        let on_join = action_msg(
            &other,
            ActionContentV1::reaction(my_join.id(), "🎉".to_string()),
        );
        assert!(!survives_action_gate(&on_join, &secrets, &index));
    }

    /// Pins the deliberate choice that this change only ever REMOVES
    /// notifications: a reaction to your own message notifies under `All` but
    /// not under `MentionsAndReplies`, whose predicate rejects actions.
    #[test]
    fn mentions_and_replies_mode_still_drops_reactions_to_own_messages() {
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let mine = public_msg(&me, RoomMessageBody::public("my message".to_string()));
        let reaction = action_msg(
            &other,
            ActionContentV1::reaction(mine.id(), "🎉".to_string()),
        );
        let recent = [mine];
        let index = SelfAuthoredIndex::new(&recent, id_of(&me));

        assert!(
            survives_action_gate(&reaction, &secrets, &index),
            "the action gate itself allows it (this is the `All` behaviour)"
        );
        assert!(
            !mentions_or_replies_to_self_indexed(&reaction, &secrets, &index),
            "…but the mentions-and-replies predicate does not, so the mode \
             stays exactly as quiet as it was before #598"
        );
    }

    /// A private room's action body is ciphertext, so the preview has to
    /// decrypt it. Reverting this arm to the old bare `[Action]` placeholder
    /// brings the "notification that points at nothing" complaint straight
    /// back for the rooms it matters most in.
    #[test]
    fn private_room_reaction_preview_is_decrypted_not_a_placeholder() {
        let me = key(1);
        let secret = [7u8; 32];
        let target = public_msg(&me, RoomMessageBody::public("mine".to_string())).id();
        let body = private_body(
            CONTENT_TYPE_ACTION,
            ACTION_CONTENT_VERSION,
            &ActionContentV1::reaction(target, "🎉".to_string()).encode(),
            &secret,
            0,
        );

        let mut secrets = HashMap::new();
        secrets.insert(0u32, secret);
        assert_eq!(
            get_message_preview(&body, &secrets),
            "Reacted 🎉 to your message"
        );
        // Without the secret it stays a placeholder rather than leaking or
        // panicking.
        assert_eq!(
            get_message_preview(&body, &HashMap::new()),
            "[Encrypted message]"
        );
    }

    #[test]
    fn action_preview_covers_every_action_type() {
        let target = public_msg(&key(1), RoomMessageBody::public("x".to_string())).id();
        assert_eq!(
            action_preview(&ActionContentV1::edit(target.clone(), "e".to_string())),
            "[Edited a message]"
        );
        assert_eq!(
            action_preview(&ActionContentV1::delete(target.clone())),
            "[Deleted a message]"
        );
        assert_eq!(
            action_preview(&ActionContentV1::remove_reaction(
                target.clone(),
                "🎉".to_string()
            )),
            "[Removed a reaction]"
        );
        // Unknown action type — must not panic or claim a reaction.
        assert_eq!(
            action_preview(&ActionContentV1 {
                action_type: 9999,
                target: target.clone(),
                payload: Vec::new(),
            }),
            "[Unknown action]"
        );
        // A reaction whose payload will not decode still names the target.
        assert_eq!(
            action_preview(&ActionContentV1 {
                action_type: river_core::room_state::content::ACTION_TYPE_REACTION,
                target,
                payload: vec![0xff, 0xff],
            }),
            "Reacted to your message"
        );
    }

    #[test]
    fn a_batch_summary_counts_chat_messages_and_ignores_reactions() {
        let me = key(1);
        let other = key(2);
        let mine = public_msg(&me, RoomMessageBody::public("mine".to_string()));
        let chat_a = public_msg(&other, RoomMessageBody::public("a".to_string()));
        let chat_b = public_msg(&other, RoomMessageBody::public("b".to_string()));
        let react_a = action_msg(
            &other,
            ActionContentV1::reaction(mine.id(), "🎉".to_string()),
        );
        let react_b = action_msg(
            &other,
            ActionContentV1::reaction(mine.id(), "👍".to_string()),
        );

        let summary = |msgs: &[&AuthorizedMessageV1]| match plan_batch_notification(msgs) {
            Some(BatchNotification::Summary(text)) => text,
            Some(BatchNotification::Single(m)) => {
                panic!("expected a summary, got single {:?}", m.id())
            }
            None => panic!("expected a summary, got nothing"),
        };
        let single = |msgs: &[&AuthorizedMessageV1]| match plan_batch_notification(msgs) {
            Some(BatchNotification::Single(m)) => m.id(),
            Some(BatchNotification::Summary(text)) => {
                panic!("expected a single message, got summary {text:?}")
            }
            None => panic!("expected a single message, got nothing"),
        };

        // Empty batch: `None`, never a panic — this runs in WASM, where a
        // panic takes the whole UI down.
        assert!(plan_batch_notification(&[]).is_none());

        // Two chat messages plus a reaction: the badge will read 2, so must
        // the notification — the reaction rides along unmentioned.
        assert_eq!(summary(&[&chat_a, &chat_b, &react_a]), "2 new messages");
        // One chat message plus a reaction used to read "2 new messages" over
        // a badge of 1; now the chat message gets its own preview.
        assert_eq!(single(&[&chat_a, &react_a]), chat_a.id());
        // Reactions only: counted as reactions, never as messages.
        assert_eq!(
            summary(&[&react_a, &react_b]),
            "2 new reactions to your messages"
        );
        // A lone survivor of either kind gets the full sender+preview render.
        assert_eq!(single(&[&react_a]), react_a.id());
        assert_eq!(single(&[&chat_a]), chat_a.id());
    }

    /// The "to your message" wording is only true because the sole caller of
    /// `get_message_preview` sits downstream of the action gate. A second
    /// caller would render it for a stranger's reaction.
    #[test]
    fn get_message_preview_has_exactly_one_caller() {
        let production = production_source();
        assert_eq!(
            production.matches("get_message_preview(").count(),
            2,
            "expected the definition plus exactly one call site; if you added \
             a caller, move the \"to your message\" suffix out of \
             `action_preview` to the notification call site first (#598)"
        );
    }

    #[test]
    fn a_reaction_preview_names_the_message_it_hit() {
        // The whole complaint was a notification pointing at nothing. Since
        // only reactions to the reader's own messages get this far, the
        // preview can say so.
        let preview = action_preview(&ActionContentV1::reaction(
            public_msg(&key(1), RoomMessageBody::public("x".to_string())).id(),
            "🎉".to_string(),
        ));
        assert_eq!(preview, "Reacted 🎉 to your message");
    }

    #[test]
    fn plain_message_does_not_notify() {
        let me = key(1);
        let other = key(2);
        let secrets = HashMap::new();
        let msg = public_msg(&other, RoomMessageBody::public("just chatting".to_string()));
        assert!(!mentions_or_replies_to_self(
            &msg,
            id_of(&me),
            &secrets,
            &[]
        ));
    }
}

/// Whether `room_key` is the room the reader has open.
fn is_active_room(
    open: &ed25519_dalek::VerifyingKey,
    room_key: &ed25519_dalek::VerifyingKey,
) -> bool {
    open == room_key
}

#[cfg(test)]
mod active_room_tests {
    use super::*;

    #[test]
    fn only_the_open_room_is_active() {
        let a = ed25519_dalek::SigningKey::from_bytes(&[1; 32]).verifying_key();
        let b = ed25519_dalek::SigningKey::from_bytes(&[2; 32]).verifying_key();
        assert!(is_active_room(&a, &a));
        assert!(!is_active_room(&a, &b));
    }

    /// A message in the room selected before a link room opened is not being
    /// looked at, so notification suppression must use the same "open room"
    /// as the title and the unread counts, never `CURRENT_ROOM` directly.
    #[test]
    fn suppression_uses_the_open_room_not_the_selected_one() {
        let src = include_str!("notifications.rs");
        let prod = src
            .rsplit_once("#[cfg(test)]\nmod active_room_tests")
            .unwrap()
            .0;
        let at = prod
            .find("pub fn notify_new_messages(")
            .expect("notify_new_messages");
        let body = &prod[at..at + 4000.min(prod.len() - at)];
        let body = &body[..body.find("\n}\n").unwrap_or(body.len())];
        assert!(body.contains("open_room_key()"));
        assert!(!body.contains("CURRENT_ROOM.read()"));
    }
}

#[cfg(test)]
mod notification_api_guard_tests {
    use std::path::Path;

    /// Every use of the browser's `Notification` object in the UI sits behind
    /// `notification_api_available()`: a browser without the API (iOS Safari in
    /// a tab) raises a `ReferenceError` on touching it, which aborts the WASM
    /// module. The only file that may touch it is `notifications.rs`, and there
    /// each call is in a function that checks first.
    #[test]
    fn every_notification_api_use_is_behind_the_availability_check() {
        const CALLS: [&str; 4] = [
            "Notification::permission(",
            "Notification::request_permission(",
            "Notification::new_with_options(",
            "Notification::new(",
        ];
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut guarded_calls = 0;
        for path in crate::util::source_scan::rust_files(&src_dir) {
            let source = std::fs::read_to_string(&path).expect("readable source file");
            let is_notifications = path.ends_with("components/app/notifications.rs");
            let production = if is_notifications {
                // The file's later test modules quote these names in strings.
                let head = source
                    .split_once("\nmod notify_gate_tests")
                    .map_or(source.as_str(), |(h, _)| h);
                crate::util::strip_comments(head)
            } else {
                crate::util::source_scan::production_only(&source)
            };
            for call in CALLS {
                for (at, _) in production.match_indices(call) {
                    // `web_sys::Notification::permission(` and `Notification::permission(`.
                    assert!(
                        is_notifications,
                        "{}: `{call}` outside notifications.rs; go through get_permission, \
                         request_permission or show_notification",
                        path.display()
                    );
                    let fn_start = ["\nfn ", "\npub fn ", "\npub async fn ", "\nasync fn "]
                        .iter()
                        .filter_map(|h| production[..at].rfind(h))
                        .max()
                        .expect("the call is inside a function");
                    let before_call = &production[fn_start..at];
                    assert!(
                        before_call.contains("notification_api_available()"),
                        "`{call}` is used in a function that does not check \
                         `notification_api_available()` first:\n{}",
                        &production[fn_start..at.min(fn_start + 200)]
                    );
                    guarded_calls += 1;
                }
            }
        }
        // Positive control: the scan found the real call sites.
        assert!(
            guarded_calls >= 4,
            "found {guarded_calls} guarded call sites"
        );
    }
}
