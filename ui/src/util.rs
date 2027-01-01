#![allow(dead_code)]

pub mod confusable;
pub mod display_name;
pub mod ecies;
pub mod message_copy;
pub mod name_collision;
pub mod open_admission;
pub mod send_time;
pub mod share_link;
pub mod signal_guard;

#[cfg(test)]
pub(crate) mod source_scan;

/// Set a signal that may already be dropped. Results of work that outlives a
/// dialog (a configuration edit being signed while the dialog closes) must
/// not write a dead component's signal: `Signal::set` on one panics, and the
/// release build aborts. A dropped signal is left alone. Returns whether the
/// value was written.
pub fn try_set<T: 'static>(mut signal: dioxus::prelude::Signal<T>, value: T) -> bool {
    use dioxus::prelude::WritableExt;
    match signal.try_write() {
        Ok(mut slot) => {
            *slot = value;
            true
        }
        Err(_) => false,
    }
}

/// When this UI was built (ISO 8601), set by `ui/build.rs`.
pub const BUILD_TIMESTAMP_ISO: &str = env!("BUILD_TIMESTAMP_ISO", "Build timestamp not set");

use ed25519_dalek::VerifyingKey;
use freenet_stdlib::prelude::{ContractCode, ContractKey, Parameters};
use std::time::*;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

/// Spawn an async task safely from any context (including inside another task's poll).
///
/// On Firefox mobile, calling `spawn_local` from inside a wasm-bindgen-futures task
/// poll causes a RefCell re-entrant borrow panic (singlethread.rs:132). This helper
/// defers the spawn via `setTimeout(0)` to break out of the current call stack,
/// ensuring the TASKS RefCell is not borrowed when spawn_local runs.
#[cfg(target_arch = "wasm32")]
pub fn safe_spawn_local<F>(f: F)
where
    F: std::future::Future<Output = ()> + 'static,
{
    // We need to wrap the future in a Box to make it 'static and sendable via closure
    let boxed: std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> = Box::pin(f);
    let cb = Closure::once_into_js(move || {
        wasm_bindgen_futures::spawn_local(boxed);
    });
    web_sys::window()
        .expect("no window")
        .set_timeout_with_callback(&cb.into())
        .ok();
}

/// Non-WASM fallback — just spawns normally (no-op since there's no async runtime)
#[cfg(not(target_arch = "wasm32"))]
pub fn safe_spawn_local<F>(_f: F)
where
    F: std::future::Future<Output = ()> + 'static,
{
    // No-op on non-WASM
}

/// Defer a synchronous closure to run outside the current call stack via `setTimeout(0)`.
///
/// This prevents `RefCell already borrowed` panics when mutating Dioxus signals
/// from inside `spawn_local` tasks or event handlers. The deferred closure runs
/// in a clean execution context where no signal borrows are active.
///
/// IMPORTANT: The deferred closure runs with the Dioxus runtime pushed via
/// `RuntimeGuard`, so GlobalSignal access (which calls `Runtime::current()`)
/// won't panic. The runtime is captured from `CAPTURED_RUNTIME` which must be
/// initialized at app startup via `capture_runtime()`.
#[cfg(target_arch = "wasm32")]
pub fn defer(f: impl FnOnce() + 'static) {
    let runtime = CAPTURED_RUNTIME.with(|rt| rt.borrow().clone());
    let cb = Closure::once_into_js(move || {
        if let Some(rt) = runtime {
            // Push the Dioxus runtime AND a root scope so both Runtime::current()
            // and current_scope_id() work from setTimeout callbacks
            rt.in_scope(dioxus::dioxus_core::ScopeId::ROOT, f);
        } else {
            // No captured runtime — run without guard (may panic on signal access)
            f();
        }
    });
    web_sys::window()
        .expect("no window")
        .set_timeout_with_callback(&cb.into())
        .ok();
}

/// Run `f` with the captured Dioxus runtime on the stack, so a `GlobalSignal`
/// read is safe from a task that did not start inside the runtime (a
/// `safe_spawn_local` future polled from the browser's microtask queue).
/// `GlobalSignal` access calls `Runtime::current()`, which panics without one.
#[cfg(target_arch = "wasm32")]
pub fn in_runtime<T>(f: impl FnOnce() -> T) -> T {
    match CAPTURED_RUNTIME.with(|rt| rt.borrow().clone()) {
        Some(rt) => rt.in_scope(dioxus::dioxus_core::ScopeId::ROOT, f),
        None => f(),
    }
}

/// Non-WASM fallback: runs the closure as it is.
#[cfg(not(target_arch = "wasm32"))]
pub fn in_runtime<T>(f: impl FnOnce() -> T) -> T {
    f()
}

/// Non-WASM fallback — runs the closure immediately.
#[cfg(not(target_arch = "wasm32"))]
pub fn defer(f: impl FnOnce() + 'static) {
    f();
}

// Thread-local storage for the captured Dioxus runtime.
// In WASM (single-threaded), this is effectively a global.
thread_local! {
    static CAPTURED_RUNTIME: std::cell::RefCell<Option<std::rc::Rc<dioxus::dioxus_core::Runtime>>> =
        const { std::cell::RefCell::new(None) };
}

/// Capture the current Dioxus runtime for use in `defer()` and `safe_spawn_local()`.
///
/// Must be called once from inside a Dioxus component or effect (where the runtime
/// is on the stack). After this, `defer()` callbacks will push the runtime via
/// `RuntimeGuard` so that `GlobalSignal` access works from `setTimeout` callbacks.
pub fn capture_runtime() {
    let rt = dioxus::dioxus_core::Runtime::current();
    CAPTURED_RUNTIME.with(|cell| {
        *cell.borrow_mut() = Some(rt);
    });
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(inline_js = "
export function get_current_time() {
    return Date.now();
}
// One formatter each, built on first use. `toLocaleTimeString` and
// `toLocaleString` with options build a new `Intl.DateTimeFormat` on every
// call, and a room's history formats several times per message per render:
// that was a large share of opening a busy room. The output is the same, since
// both methods format through such a formatter with these options. A formatter
// keeps the time zone it was built in, so a zone change shows in times after a
// reload (day separators, from `local_date_key`, follow it at once).
// One difference: `format` throws on an invalid date where the methods return
// 'Invalid Date', so an invalid date takes the method, which keeps that answer
// rather than throwing out of a render.
let time_format = null;
let full_datetime_format = null;
export function format_time_local(timestamp_ms) {
    const date = new Date(timestamp_ms);
    if (isNaN(date.getTime())) {
        return date.toLocaleTimeString();
    }
    time_format ??= new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit', hour12: false });
    return time_format.format(date);
}
export function format_full_datetime_local(timestamp_ms) {
    const date = new Date(timestamp_ms);
    if (isNaN(date.getTime())) {
        return date.toLocaleString();
    }
    full_datetime_format ??= new Intl.DateTimeFormat(undefined, {
        weekday: 'short',
        year: 'numeric',
        month: 'short',
        day: 'numeric',
        hour: '2-digit',
        minute: '2-digit',
        second: '2-digit',
        hour12: false
    });
    return full_datetime_format.format(date);
}
export function local_date_key(timestamp_ms) {
    // Local calendar date (viewer's timezone) as a zero-padded YYYY-MM-DD
    // string. Used to detect day boundaries for chat date separators.
    const date = new Date(timestamp_ms);
    const y = date.getFullYear();
    const m = String(date.getMonth() + 1).padStart(2, '0');
    const d = String(date.getDate()).padStart(2, '0');
    return y + '-' + m + '-' + d;
}
export function js_copy_to_clipboard(text) {
    // execCommand('copy') works in sandboxed iframes without allow-clipboard-write
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.style.position = 'fixed';
    ta.style.left = '-9999px';
    document.body.appendChild(ta);
    ta.select();
    document.execCommand('copy');
    document.body.removeChild(ta);
}
")]
extern "C" {
    fn get_current_time() -> f64;
    fn format_time_local(timestamp_ms: f64) -> String;
    fn format_full_datetime_local(timestamp_ms: f64) -> String;
    fn local_date_key(timestamp_ms: f64) -> String;
    fn js_copy_to_clipboard(text: &str);
}

/// Copy text to clipboard. Works in sandboxed iframes where the Clipboard API is blocked.
pub fn copy_to_clipboard(text: &str) {
    #[cfg(target_arch = "wasm32")]
    {
        js_copy_to_clipboard(text);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = text;
    }
}

/// Whether River runs in a frame rather than as the top-level page. River is
/// only ever top-level in development, or framed by the gateway's shell page,
/// so "framed" means "in the gateway shell".
pub fn is_framed() -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(window) = web_sys::window() else {
            return false;
        };
        match window.parent() {
            Ok(Some(parent)) => !js_sys::Object::is(parent.as_ref(), window.as_ref()),
            _ => false,
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        false
    }
}

/// Whether the media query `query` matches now; `None` where there is no
/// `matchMedia` (and off the web).
pub fn media_matches(query: &str) -> Option<bool> {
    #[cfg(target_arch = "wasm32")]
    {
        web_sys::window()?
            .match_media(query)
            .ok()
            .flatten()
            .map(|list| list.matches())
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = query;
        None
    }
}

/// Keep `signal` equal to whether `query` matches, from a `matchMedia` change
/// listener that lives as long as the page. The write is deferred, and made
/// only on a change (dioxus-signal-safety.md). Installs once per query.
pub fn watch_media(query: &'static str, signal: &'static dioxus::prelude::GlobalSignal<bool>) {
    #[cfg(target_arch = "wasm32")]
    {
        use dioxus::prelude::ReadableExt;
        use wasm_bindgen::JsCast;
        thread_local! {
            static WATCHED: std::cell::RefCell<Vec<&'static str>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        let installed = WATCHED.with(|watched| {
            let mut watched = watched.borrow_mut();
            let installed = watched.contains(&query);
            if !installed {
                watched.push(query);
            }
            installed
        });
        if installed {
            return;
        }
        let Some(list) = web_sys::window().and_then(|w| w.match_media(query).ok().flatten()) else {
            return;
        };
        let watched = list.clone();
        let on_change = Closure::<dyn FnMut()>::new(move || {
            let matches = watched.matches();
            defer(move || {
                if *signal.peek() != matches {
                    *signal.write() = matches;
                }
            });
        });
        let _ = list.add_event_listener_with_callback("change", on_change.as_ref().unchecked_ref());
        on_change.forget();
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (query, signal);
    }
}

/// Wasm-safe replacement for `std::time::SystemTime::now()`. On wasm32,
/// `SystemTime::now()` panics at runtime ("time not implemented on this
/// platform") because rustc's wasm stub is `unreachable!()`. This helper
/// routes through `Date.now()` via the `wasm_bindgen` shim above on wasm
/// and falls through to `SystemTime::now()` on native.
///
/// **Use this in all NEW UI code that needs wall-clock time.** A direct
/// `SystemTime::now()` slipping into a code path that runs on wasm will
/// crash the entire page (incident: PR #244 DM-thread composer). The
/// existing `#[cfg(not(target_arch = "wasm32"))]`-gated `SystemTime::now()`
/// call sites in this crate are intentional (native-only test helpers),
/// but anything reachable from a wasm code path MUST go through here.
pub fn get_current_system_time() -> SystemTime {
    #[cfg(target_arch = "wasm32")]
    {
        // Convert milliseconds since epoch to a Duration
        let millis = get_current_time();
        let duration_since_epoch = Duration::from_millis(millis as u64);
        UNIX_EPOCH + duration_since_epoch
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        SystemTime::now()
    }
}

/// Format a UTC timestamp as a local time string (HH:MM format)
pub fn format_utc_as_local_time(timestamp_ms: i64) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        format_time_local(timestamp_ms as f64)
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        use chrono::{Local, TimeZone, Utc};
        let utc_time = Utc.timestamp_millis_opt(timestamp_ms).unwrap();
        utc_time.with_timezone(&Local).format("%H:%M").to_string()
    }
}

/// Format a UTC timestamp as a full local datetime string for tooltips
pub fn format_utc_as_full_datetime(timestamp_ms: i64) -> String {
    #[cfg(target_arch = "wasm32")]
    {
        format_full_datetime_local(timestamp_ms as f64)
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        use chrono::{Local, TimeZone, Utc};
        let utc_time = Utc.timestamp_millis_opt(timestamp_ms).unwrap();
        utc_time
            .with_timezone(&Local)
            .format("%a, %b %d, %Y %H:%M:%S")
            .to_string()
    }
}

/// The local calendar date (viewer's timezone) on which a UTC timestamp
/// falls. Used to insert day-change separators into the message list.
///
/// On wasm the local-date computation MUST go through JS (`Date`), because
/// chrono's `Local` needs timezone data that isn't present in the wasm build
/// and would panic — the same reason `format_utc_as_local_time` routes through
/// the JS shim. The day boundary is the viewer's local midnight, so two
/// timestamps a minute apart across midnight correctly land on different days.
pub fn local_message_date(timestamp_ms: i64) -> chrono::NaiveDate {
    #[cfg(target_arch = "wasm32")]
    {
        let key = local_date_key(timestamp_ms as f64);
        chrono::NaiveDate::parse_from_str(&key, "%Y-%m-%d")
            .unwrap_or_else(|_| chrono::NaiveDate::from_ymd_opt(1970, 1, 1).unwrap())
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        use chrono::{Local, TimeZone, Utc};
        let utc_time = Utc.timestamp_millis_opt(timestamp_ms).unwrap();
        utc_time.with_timezone(&Local).date_naive()
    }
}

/// Today's local calendar date in the viewer's timezone.
pub fn local_today() -> chrono::NaiveDate {
    #[cfg(target_arch = "wasm32")]
    {
        local_message_date(get_current_time() as i64)
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        chrono::Local::now().date_naive()
    }
}

/// Human-readable day-separator label for `that_day` relative to `today`:
/// `"Today"`, `"Yesterday"`, `"Monday, June 3"` (same year) or
/// `"Monday, June 3, 2025"` (different year). Pure and deterministic so it can
/// be unit-tested on all targets; the timezone-dependent part lives in
/// [`local_message_date`]. Older-than-yesterday and any future-dated day both
/// fall through to the full weekday+date label.
pub fn format_date_separator_label(
    that_day: chrono::NaiveDate,
    today: chrono::NaiveDate,
) -> String {
    use chrono::Datelike;
    let diff = (today - that_day).num_days();
    if diff == 0 {
        "Today".to_string()
    } else if diff == 1 {
        "Yesterday".to_string()
    } else if that_day.year() == today.year() {
        that_day.format("%A, %B %-d").to_string()
    } else {
        that_day.format("%A, %B %-d, %Y").to_string()
    }
}

/// Given the local dates of consecutive chat display items (in display order)
/// and today's local date, return the day-change separator to render above
/// each item: `Some(label)` when that item's day differs from the previous
/// item's (the first item always gets one), `None` otherwise. Pure so the
/// "one divider per day, deduped across same-day groups" behaviour can be
/// unit-tested deterministically without a browser.
pub fn date_separator_labels(
    item_dates: &[chrono::NaiveDate],
    today: chrono::NaiveDate,
) -> Vec<Option<String>> {
    let mut out = Vec::with_capacity(item_dates.len());
    let mut prev: Option<chrono::NaiveDate> = None;
    for &date in item_dates {
        if prev != Some(date) {
            out.push(Some(format_date_separator_label(date, today)));
        } else {
            out.push(None);
        }
        prev = Some(date);
    }
    out
}

// Helper function to create a Duration from seconds
pub fn seconds(s: u64) -> Duration {
    Duration::from_secs(s)
}

// Helper function to create a Duration from milliseconds
pub fn millis(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// A WASM-compatible sleep function that works in both browser and native environments
pub async fn sleep(duration: Duration) {
    #[cfg(target_arch = "wasm32")]
    {
        let promise = js_sys::Promise::new(&mut |resolve, _| {
            let window = web_sys::window().unwrap();
            let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                &resolve,
                duration.as_millis() as i32,
            );
        });
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        // Use futures_timer for non-WASM environments to maintain compatibility
        let _ = futures_timer::Delay::new(duration).await;
    }
}

/// Let the browser run its other tasks (input, painting, messages), then
/// continue. Unlike `setTimeout(0)` a `MessageChannel` message is not held to
/// the 4 ms minimum Chromium applies to nested timers, so a solver that yields
/// often does not idle between slices. Works on the page and in a worker.
pub async fn yield_now() {
    #[cfg(target_arch = "wasm32")]
    {
        let Ok(channel) = web_sys::MessageChannel::new() else {
            return sleep(Duration::from_millis(0)).await;
        };
        let port = channel.port1();
        let promise = js_sys::Promise::new(&mut |resolve, _| {
            port.set_onmessage(Some(&resolve));
        });
        let _ = channel.port2().post_message(&wasm_bindgen::JsValue::NULL);
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
        port.set_onmessage(None);
        port.close();
        channel.port2().close();
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = futures_timer::Delay::new(Duration::from_millis(0)).await;
    }
}

#[cfg(feature = "example-data")]
mod name_gen;
#[cfg(all(test, feature = "example-data"))]
pub(crate) use name_gen::all_full_names;
#[cfg(feature = "example-data")]
pub use name_gen::random_full_name;

use crate::constants::ROOM_CONTRACT_WASM;
use river_core::room_state::ChatRoomParametersV1;

pub fn to_cbor_vec<T: serde::Serialize>(value: &T) -> Vec<u8> {
    let mut buffer = Vec::new();
    ciborium::ser::into_writer(value, &mut buffer).unwrap();
    buffer
}

/// Return a clone of `state` with any `OptionalUpgradeV1` forward pointer
/// removed (freenet/river#427).
///
/// Call this before every FORWARD write of room state onto the CURRENT
/// contract — the migration/backward-probe PUT (`put_state_to_current_key`),
/// the generic sync UPDATE (via `compute_update_data`), and the imported-room
/// seed PUT. The upgrade pointer is only meaningful on the OLD contract (it
/// tells stragglers where the new generation lives); carrying it forward poisons
/// the current generation with a pointer to an *older* one, which a later reader
/// then follows backward onto stale state. A device that absorbed the owner's
/// courtesy pointer while on an older generation keeps it locally (an incoming
/// `None` emits no delta, so the local pointer survives), so without this every
/// sync tick re-poisons the current key. Stripping to `None` emits no upgrade
/// delta, so it never clobbers a legitimate pointer already on the target — and
/// the one legitimate publish, the owner's pointer on the OLD contract, goes
/// through a dedicated path that does NOT use this helper.
pub fn strip_upgrade_pointer(
    state: &river_core::room_state::ChatRoomStateV1,
) -> river_core::room_state::ChatRoomStateV1 {
    let mut cleaned = state.clone();
    cleaned.upgrade = river_core::room_state::upgrade::OptionalUpgradeV1(None);
    cleaned
}

/// The bytes of a whole state sent to the room `owner_vk` owns, as a PUT or
/// as a full-state UPDATE: the state normalized by
/// `ChatRoomStateV1::normalized`. The room contract's `validate_state`
/// accepts only states cleanup leaves unchanged, and freenet-core validates
/// every incoming whole state before it merges it, so a raw local snapshot
/// cleanup would still change is refused on every path. A failed cleanup is
/// an error: the caller does not send, as riverctl does not.
pub fn whole_state_put_bytes(
    owner_vk: &VerifyingKey,
    state: &river_core::room_state::ChatRoomStateV1,
) -> Result<Vec<u8>, String> {
    let parameters = ChatRoomParametersV1 { owner: *owner_vk };
    state
        .normalized(&parameters)
        .map(|normalized| to_cbor_vec(&normalized))
        .map_err(|e| format!("room state cleanup failed: {e}"))
}

pub fn from_cbor_slice<T: serde::de::DeserializeOwned>(data: &[u8]) -> T {
    ciborium::de::from_reader(data).unwrap()
}

/// Like [`from_cbor_slice`] but returns `None` instead of panicking when the
/// bytes do not deserialize. Use this for bytes from a possibly-incompatible
/// source — e.g. a legacy room-contract generation whose `ChatRoomStateV1`
/// layout predates the current one (freenet/river#292).
pub fn try_from_cbor_slice<T: serde::de::DeserializeOwned>(data: &[u8]) -> Option<T> {
    ciborium::de::from_reader(data).ok()
}

/// Check if debug overlay is enabled via `?debug=1` query parameter.
#[cfg(target_arch = "wasm32")]
fn is_debug_enabled() -> bool {
    // Cache the result in a static to avoid repeated URL parsing
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        web_sys::window()
            .and_then(|w| w.location().search().ok())
            .map(|s| {
                web_sys::UrlSearchParams::new_with_str(&s)
                    .ok()
                    .and_then(|p| p.get("debug"))
                    .map(|v| v == "1" || v == "true")
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    })
}

/// Truncate a string to at most `max_bytes` bytes without splitting a
/// multi-byte UTF-8 character.  Returns the longest prefix whose byte
/// length is ≤ `max_bytes` and that ends on a char boundary.
pub fn truncate_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    // Walk backwards from `max_bytes` to find a char boundary.
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Append a debug message to a floating on-screen log overlay.
/// Only active when `?debug=1` is in the URL query string.
/// On mobile browsers where console is inaccessible, this lets the user
/// see (and screenshot) what the app is doing during message send, etc.
#[cfg(target_arch = "wasm32")]
pub fn debug_log(msg: &str) {
    use dioxus::logger::tracing::info;
    info!("{}", msg);

    if !is_debug_enabled() {
        return;
    }

    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };

    // Create or find the debug container (wrapper with toggle button + log)
    let container = match document.get_element_by_id("river-debug-container") {
        Some(el) => el,
        None => {
            let el = document.create_element("div").unwrap();
            el.set_id("river-debug-container");
            el.set_attribute(
                "style",
                "position:fixed;bottom:0;left:0;right:0;z-index:999998;\
                 pointer-events:auto;",
            )
            .ok();

            // Toggle button
            let btn = document.create_element("div").unwrap();
            btn.set_id("river-debug-toggle");
            btn.set_attribute(
                "style",
                "background:#222;color:#0f0;font-family:monospace;font-size:11px;\
                 padding:2px 8px;cursor:pointer;text-align:right;border-top:1px solid #333;\
                 user-select:none;-webkit-user-select:none;",
            )
            .ok();
            btn.set_inner_html("[debug] tap to minimize");
            btn.set_attribute(
                "onclick",
                "var log=document.getElementById('river-debug-log');\
                 var btn=document.getElementById('river-debug-toggle');\
                 if(log.style.display==='none'){\
                   log.style.display='block';btn.innerHTML='[debug] tap to minimize';\
                 }else{\
                   log.style.display='none';btn.innerHTML='[debug] tap to expand';\
                 }",
            )
            .ok();
            el.append_child(&btn).ok();

            // Log area
            let log = document.create_element("div").unwrap();
            log.set_id("river-debug-log");
            log.set_attribute(
                "style",
                "max-height:25vh;background:rgba(0,0,0,0.85);color:#0f0;\
                 font-family:monospace;font-size:11px;overflow:auto;\
                 padding:4px 8px;white-space:pre-wrap;word-break:break-all;",
            )
            .ok();
            el.append_child(&log).ok();

            if let Some(body) = document.body() {
                body.append_child(&el).ok();
            }
            el
        }
    };

    // Get the log element
    let Some(overlay) = document.get_element_by_id("river-debug-log") else {
        return;
    };
    let _ = container; // keep container alive

    // Timestamp
    let now = js_sys::Date::new_0();
    let ts = format!(
        "{:02}:{:02}:{:02}",
        now.get_hours(),
        now.get_minutes(),
        now.get_seconds()
    );

    // Append the new line (keep last 50 lines)
    let current = overlay.inner_html();
    let lines: Vec<&str> = current.lines().collect();
    let trimmed = if lines.len() > 49 {
        lines[lines.len() - 49..].join("\n")
    } else {
        current.clone()
    };
    let new_content = format!(
        "{}{}{} {}",
        trimmed,
        if trimmed.is_empty() { "" } else { "\n" },
        ts,
        msg.replace('<', "&lt;").replace('>', "&gt;")
    );
    overlay.set_inner_html(&new_content);

    // Auto-scroll to bottom
    overlay.set_scroll_top(overlay.scroll_height());
}

#[cfg(not(target_arch = "wasm32"))]
pub fn debug_log(msg: &str) {
    dioxus::logger::tracing::info!("{}", msg);
}

pub fn owner_vk_to_contract_key(owner_vk: &VerifyingKey) -> ContractKey {
    let params = ChatRoomParametersV1 { owner: *owner_vk };
    let params_bytes = to_cbor_vec(&params);
    let parameters = Parameters::from(params_bytes);
    let contract_code = ContractCode::from(ROOM_CONTRACT_WASM);
    // Use the full ContractKey constructor that includes the code hash
    ContractKey::from_params_and_code(parameters, &contract_code)
}

/// Contract keys for `owner_vk` under every previous room-contract WASM
/// generation, newest-first (freenet/river#292).
pub fn owner_vk_to_legacy_contract_keys(owner_vk: &VerifyingKey) -> Vec<ContractKey> {
    river_core::migration::legacy_contract_keys_for_owner(owner_vk)
}

#[cfg(test)]
/// Source text with `//` and (nested) `/* */` comments removed, outside string,
/// raw-string and quote-char literals, so commented-out code cannot satisfy a
/// wiring pin. Newlines inside block comments are kept so line structure
/// survives.
pub(crate) fn strip_comments(src: &str) -> String {
    let out = src
        .bytes()
        .zip(lex(src))
        .filter(|&(c, kind)| kind != Lexeme::Comment || c == b'\n')
        .map(|(c, _)| c)
        .collect();
    String::from_utf8(out).expect("only ASCII-delimited ranges are removed")
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Lexeme {
    Code,
    Literal,
    Comment,
}

/// What each byte of `src` is part of, for the source-scan pins: code, a
/// string / raw-string / quote-char literal, or a comment. A comment's
/// trailing newline counts as code.
#[cfg(test)]
pub(crate) fn lex(src: &str) -> Vec<Lexeme> {
    let b = src.as_bytes();
    let mut kinds = vec![Lexeme::Code; b.len()];
    let mut i = 0;
    while i < b.len() {
        let rest = &b[i..];
        let (kind, len) = if rest.starts_with(b"//") {
            let len = rest.iter().position(|&c| c == b'\n').unwrap_or(rest.len());
            (Lexeme::Comment, len)
        } else if rest.starts_with(b"/*") {
            (Lexeme::Comment, block_comment_len(rest))
        } else if let Some(len) = char_literal_len(rest) {
            (Lexeme::Literal, len)
        } else if let Some(len) = raw_string_len(b, i) {
            (Lexeme::Literal, len)
        } else if b[i] == b'"' {
            (Lexeme::Literal, string_len(rest))
        } else {
            (Lexeme::Code, 1)
        };
        kinds[i..i + len].fill(kind);
        i += len;
    }
    kinds
}

/// Length of the char literal `rest` starts with (`'x'`, `'é'`, `'{'`, or an
/// escape: `'\''`, `'\\'`, `'\n'`, `'\x41'`, `'\u{1F600}'`), or `None` when the
/// `'` opens a lifetime or a loop label (`'a`, `'static`, `'outer:`), which
/// are code. A `'{'` or `'}'` read as code would shift every brace count after
/// it. A byte literal `b'x'` lexes as the code `b` and this literal.
#[cfg(test)]
fn char_literal_len(rest: &[u8]) -> Option<usize> {
    if rest.first() != Some(&b'\'') {
        return None;
    }
    let body = if rest.get(1) == Some(&b'\\') {
        match rest.get(2)? {
            b'u' => {
                if rest.get(3) != Some(&b'{') {
                    return None;
                }
                rest[3..].iter().position(|&c| c == b'}')? + 4
            }
            b'x' => 5,
            _ => 3,
        }
    } else {
        let lead = *rest.get(1)?;
        if lead == b'\'' || lead == b'\n' {
            return None;
        }
        // The UTF-8 width of the char, from its leading byte.
        1 + match lead {
            0x00..=0x7F => 1,
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            _ => 4,
        }
    };
    (rest.get(body) == Some(&b'\'')).then_some(body + 1)
}

/// Length of the (nested) block comment `rest` starts with, or all of `rest`
/// if it never closes.
#[cfg(test)]
fn block_comment_len(rest: &[u8]) -> usize {
    let mut depth = 0usize;
    let mut i = 0;
    while i < rest.len() {
        if rest[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if rest[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    rest.len()
}

/// Length of the `"`-delimited string `rest` starts with, escapes included.
#[cfg(test)]
fn string_len(rest: &[u8]) -> usize {
    let mut i = 1;
    while i < rest.len() {
        match rest[i] {
            b'\\' => i += 2,
            b'"' => return i + 1,
            _ => i += 1,
        }
    }
    rest.len()
}

/// Length of the raw string (`r"…"`, `r#"…"#`, with an optional `b` or `c`
/// prefix) starting at `b[i]`, if one does. Escapes mean nothing inside a raw
/// string, so treating `r"\"` as a normal string would leave the scanner
/// believing a string is still open (freenet/river#716).
#[cfg(test)]
fn raw_string_len(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_') {
        return None;
    }
    let rest = &b[i..];
    let prefix = if rest.starts_with(b"r") {
        1
    } else if rest.starts_with(b"br") || rest.starts_with(b"cr") {
        2
    } else {
        return None;
    };
    let hashes = rest[prefix..].iter().take_while(|&&c| c == b'#').count();
    if rest.get(prefix + hashes) != Some(&b'"') {
        return None;
    }
    let body = prefix + hashes + 1;
    let close: Vec<u8> = std::iter::once(b'"')
        .chain(std::iter::repeat_n(b'#', hashes))
        .collect();
    Some(
        rest[body..]
            .windows(close.len())
            .position(|w| w == close.as_slice())
            .map_or(rest.len(), |p| body + p + close.len()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    /// The kind `lex` gives the byte at the first occurrence of `needle`.
    fn kind_at(src: &str, needle: &str) -> Lexeme {
        lex(src)[src.find(needle).expect(needle)]
    }

    /// Char literals are literals, braces and quotes inside them included, so
    /// a brace count over `lex` is not shifted by `'{'` or `'}'`.
    #[test]
    fn lex_reads_char_literals() {
        for (src, inner) in [
            ("let c = '{'; x();", "{'"),
            ("let c = '}'; x();", "}'"),
            ("let c = '\"'; x();", "\"'"),
            (r"let c = '\''; x();", r"\''"),
            (r"let c = '\\'; x();", r"\\'"),
            (r"let c = '\n'; x();", r"\n'"),
            (r"let c = '\x7B'; x();", r"\x7B'"),
            (r"let c = '\u{1F600}'; x();", r"\u{1F600}'"),
            ("let c = 'é'; x();", "é'"),
            ("let c = b'{'; x();", "{'"),
        ] {
            assert_eq!(kind_at(src, inner), Lexeme::Literal, "{src}");
            assert_eq!(kind_at(src, "x();"), Lexeme::Code, "{src}: code after it");
        }
    }

    /// A lifetime or a loop label is code, and does not swallow what follows.
    #[test]
    fn lex_does_not_take_lifetimes_or_labels_for_char_literals() {
        for (src, code) in [
            ("fn f<'a>(x: &'a str) -> &'a str { x }", "x }"),
            ("const S: &'static str = \"s\"; fn g() {}", "fn g"),
            ("'outer: loop { break 'outer; } h();", "h();"),
            ("fn f<'a, 'b>(x: &'a u8, y: &'b u8) { y; }", "y; }"),
            ("impl<'de> Visitor<'de> for V { fn k() {} }", "fn k"),
        ] {
            assert_eq!(kind_at(src, code), Lexeme::Code, "{src}");
            assert_eq!(kind_at(src, "'"), Lexeme::Code, "{src}: the quote itself");
        }
        // A brace right after a lifetime stays a brace.
        let src = "impl<'a> T for S<'a> { fn f() {} }";
        assert_eq!(kind_at(src, "{ fn"), Lexeme::Code);
    }

    /// freenet/river#716: a raw string ending in a backslash used to leave the
    /// scanner inside a string, so a later `"/*"` literal opened a phantom
    /// block comment that hid real code from the pins.
    #[test]
    fn strip_comments_keeps_code_after_raw_strings() {
        let src = r##"let _ = seal_for_room(is_private, room_secret_ref, Vec::new());
let _a = r"\";
let _b = "/*";
let s = Some(SealedBytes::public(new_name.clone().into_bytes()));
let _c = "*/";
let h = r#"quote " and // and /* inside"#; a();
let bs = br"\"; b(); // c();
let cs = cr#"\"#; d();
let r#type = 1; let bar = "x"; e(); // f();
let esc = "\"/*"; k(); // m();
let id = ar"\"; // n();
";
/* g(); */ h();"##;
        let out = strip_comments(src);
        for kept in [
            "SealedBytes::public(new_name",
            r##"r#"quote " and // and /* inside"#"##,
            "a();",
            "b();",
            "d();",
            "e();",
            "h();",
            "k();",
            // `ar"` is not a raw string, so `n();` is still inside the string.
            "n();",
        ] {
            assert!(out.contains(kept), "`{kept}` must survive: {out}");
        }
        for dropped in ["c();", "f();", "g();", "m();"] {
            assert!(
                !out.contains(dropped),
                "`{dropped}` must be stripped: {out}"
            );
        }
        assert_eq!(out.lines().count(), src.lines().count());
    }

    fn ymd(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    /// Every event handler that writes a global signal must go through
    /// [`defer`] (freenet/river#539).
    ///
    /// A signal write's Drop fires subscriber notifications synchronously, and
    /// Firefox mobile runs them during Drop, so a memo doing `try_read()` on
    /// the same signal can hit a re-entrant `RefCell already borrowed` panic.
    /// `defer` also supplies the Dioxus runtime + root scope that a bare
    /// handler lacks. `.claude/rules/dioxus-signal-safety.md` spells this out
    /// and names `onclick: move |_| { ROOMS.write()... }` as the wrong shape.
    ///
    /// This is a source scan rather than a behavioural test because both
    /// shapes look identical from the outside — the modal closes either way.
    /// It replaced seven hand-written violations across four files; pinning
    /// them individually would not have stopped the eighth.
    #[test]
    fn event_handlers_never_write_a_global_signal_without_defer() {
        use crate::util::source_scan::rust_files;
        use std::path::Path;

        /// `IDENT.write(` / `IDENT.with_mut(` where IDENT is SCREAMING_CASE,
        /// i.e. a `GlobalSignal`. Local `use_signal` handles are lowercase and
        /// are deliberately NOT matched — they have no external subscribers,
        /// and the existing copy buttons set them directly in `onclick`.
        fn writes_global_signal(body: &str) -> bool {
            for marker in [".write(", ".with_mut("] {
                let mut from = 0usize;
                while let Some(idx) = body[from..].find(marker) {
                    let abs = from + idx;
                    let ident: String = body[..abs]
                        .chars()
                        .rev()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    // Reversed, but case/length checks are order-independent.
                    if ident.len() >= 3
                        && ident
                            .chars()
                            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
                        && ident.chars().any(|c| c.is_ascii_uppercase())
                    {
                        return true;
                    }
                    from = abs + marker.len();
                }
            }
            false
        }

        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let files = rust_files(&src);
        assert!(files.len() > 20, "source walk found suspiciously few files");

        let mut offenders: Vec<String> = Vec::new();
        for path in files {
            // Skip this module: its own source contains the handler markers
            // below as string literals, which would match itself.
            if path.ends_with("util.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("readable source file");
            let rel = path
                .strip_prefix(&src)
                .unwrap_or(&path)
                .display()
                .to_string();

            for marker in ["onclick:", "onmousedown:", "onkeydown:"] {
                let mut from = 0usize;
                while let Some(idx) = source[from..].find(marker) {
                    let abs = from + idx;
                    from = abs + marker.len();

                    // Parse the closure precisely. Finding "the next `{`" is
                    // NOT good enough: a brace-less handler like
                    // `onclick: move |_| show_confirm.set(true),` would then
                    // swallow the next unrelated block and report it as this
                    // handler's body — a false positive that cost a debugging
                    // round when this test was written.
                    let rest = &source[from..];
                    let Some(bar) = rest.find('|') else { continue };
                    // Between `onclick:` and the params there may only be
                    // whitespace and `move`; anything else means this is not
                    // an inline closure (e.g. `onclick: some_handler,`).
                    if !rest[..bar].trim().is_empty() && rest[..bar].trim() != "move" {
                        continue;
                    }
                    let Some(close_bar) = rest[bar + 1..].find('|') else {
                        continue;
                    };
                    let after_params = from + bar + 1 + close_bar + 1;
                    let body_start = after_params + source[after_params..].len()
                        - source[after_params..].trim_start().len();
                    if body_start >= source.len() {
                        continue;
                    }

                    let body = if source[body_start..].starts_with('{') {
                        // Braced body: brace-match it.
                        let mut depth = 0usize;
                        let mut end = body_start;
                        for (off, ch) in source[body_start..].char_indices() {
                            match ch {
                                '{' => depth += 1,
                                '}' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        end = body_start + off;
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        &source[body_start..=end]
                    } else {
                        // Expression body: runs to the first `,` at depth 0.
                        // These write signals too (`onclick: move |_|
                        // MODAL.write().show = true,`), so they must be scanned.
                        let mut depth = 0i32;
                        let mut end = source.len();
                        for (off, ch) in source[body_start..].char_indices() {
                            match ch {
                                '(' | '[' | '{' => depth += 1,
                                ')' | ']' | '}' => {
                                    if depth == 0 {
                                        end = body_start + off;
                                        break;
                                    }
                                    depth -= 1;
                                }
                                ',' if depth == 0 => {
                                    end = body_start + off;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        &source[body_start..end]
                    };

                    if writes_global_signal(body) && !body.contains("defer(") {
                        let line = source[..abs].matches('\n').count() + 1;
                        offenders.push(format!("{rel}:{line} ({marker})"));
                    }
                }
            }

            // Handlers passed by NAME (`onclick: handle_close,`) rather than
            // inline. There are 20+ of these and the loop above cannot see
            // them, so without this the guard would have a hole big enough to
            // drive the next violation through. For each such name, find its
            // `let <name> = move |…| { … }` binding in the same file and scan
            // that body instead.
            for marker in [
                "onclick:",
                "onmousedown:",
                "onkeydown:",
                "onchange:",
                "oninput:",
                "onsubmit:",
            ] {
                let mut from = 0usize;
                while let Some(idx) = source[from..].find(marker) {
                    let abs = from + idx;
                    from = abs + marker.len();

                    let tail = &source[from..];
                    let name: String = tail
                        .trim_start()
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_')
                        .collect();
                    // Lowercase identifier only; an inline closure starts with
                    // `move`/`|` and is already covered above.
                    if name.is_empty()
                        || name == "move"
                        || !name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
                    {
                        continue;
                    }
                    let after = tail.trim_start()[name.len()..].trim_start();
                    if !after.starts_with(',')
                        && !after.starts_with('}')
                        && !after.starts_with('\n')
                    {
                        continue;
                    }

                    // Locate `let <name> = ... |` and brace-match its body.
                    let Some(decl) = source
                        .find(&format!("let {name} = "))
                        .or_else(|| source.find(&format!("let mut {name} = ")))
                    else {
                        continue;
                    };
                    let Some(bar) = source[decl..].find('|') else {
                        continue;
                    };
                    let Some(open) = source[decl + bar..].find('{') else {
                        continue;
                    };
                    let open = decl + bar + open;
                    let mut depth = 0usize;
                    let mut end = open;
                    for (off, ch) in source[open..].char_indices() {
                        match ch {
                            '{' => depth += 1,
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    end = open + off;
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    let body = &source[open..=end];
                    if writes_global_signal(body) && !body.contains("defer(") {
                        let line = source[..decl].matches('\n').count() + 1;
                        offenders.push(format!("{rel}:{line} (handler `{name}`)"));
                    }
                }
            }
        }

        // A named handler used at several call sites is one defect, not N.
        offenders.sort();
        offenders.dedup();

        assert!(
            offenders.is_empty(),
            "event handler(s) write a GlobalSignal without crate::util::defer(), \
             which is the Firefox-mobile RefCell re-entrancy crash path \
             (freenet/river#539, .claude/rules/dioxus-signal-safety.md). \
             Wrap the write in `crate::util::defer(move || {{ ... }})`:\n  {}",
            offenders.join("\n  ")
        );
    }

    #[test]
    fn date_separator_today() {
        let today = ymd(2026, 6, 1);
        assert_eq!(format_date_separator_label(today, today), "Today");
    }

    #[test]
    fn date_separator_yesterday() {
        let today = ymd(2026, 6, 1);
        assert_eq!(
            format_date_separator_label(ymd(2026, 5, 31), today),
            "Yesterday"
        );
    }

    #[test]
    fn date_separator_same_year_uses_weekday_and_date() {
        let today = ymd(2026, 6, 1);
        assert_eq!(
            format_date_separator_label(ymd(2026, 5, 25), today),
            "Monday, May 25"
        );
    }

    #[test]
    fn date_separator_different_year_includes_year() {
        let today = ymd(2026, 1, 2);
        assert_eq!(
            format_date_separator_label(ymd(2025, 12, 30), today),
            "Tuesday, December 30, 2025"
        );
    }

    #[test]
    fn date_separator_future_date_falls_through_to_full_label() {
        // A day "after" today (diff < 0) is not Today/Yesterday — it should
        // render the full weekday+date label, never "Tomorrow".
        let today = ymd(2026, 6, 1);
        assert_eq!(
            format_date_separator_label(ymd(2026, 6, 3), today),
            "Wednesday, June 3"
        );
    }

    #[test]
    fn date_separator_single_digit_day_not_zero_padded() {
        let today = ymd(2026, 6, 20);
        assert_eq!(
            format_date_separator_label(ymd(2026, 6, 3), today),
            "Wednesday, June 3"
        );
    }

    #[test]
    fn date_separator_labels_emits_once_per_day_and_dedupes_within_a_day() {
        let today = ymd(2026, 6, 1);
        let yesterday = ymd(2026, 5, 31);
        // Display order: 3 groups yesterday, then 2 groups today.
        let dates = vec![yesterday, yesterday, yesterday, today, today];
        let labels = date_separator_labels(&dates, today);
        assert_eq!(
            labels,
            vec![
                Some("Yesterday".to_string()),
                None,
                None,
                Some("Today".to_string()),
                None,
            ]
        );
    }

    #[test]
    fn date_separator_labels_first_item_always_labeled() {
        let today = ymd(2026, 6, 1);
        assert_eq!(
            date_separator_labels(&[today], today),
            vec![Some("Today".to_string())]
        );
    }

    #[test]
    fn date_separator_labels_empty_input() {
        let today = ymd(2026, 6, 1);
        assert!(date_separator_labels(&[], today).is_empty());
    }

    #[test]
    fn date_separator_labels_relabels_when_day_recurs() {
        // A later item that lands back on an earlier day still gets its own
        // separator (the comparison is against the immediately preceding
        // item's day, not a set of seen days).
        let today = ymd(2026, 6, 2);
        let d1 = ymd(2026, 5, 31);
        let d2 = ymd(2026, 6, 1);
        let labels = date_separator_labels(&[d1, d2, d1], today);
        assert_eq!(
            labels,
            vec![
                Some("Sunday, May 31".to_string()),
                Some("Yesterday".to_string()),
                Some("Sunday, May 31".to_string()),
            ]
        );
    }

    #[test]
    fn truncate_str_ascii_shorter_than_max() {
        assert_eq!(truncate_str("hello", 10), "hello");
    }

    #[test]
    fn truncate_str_ascii_at_max() {
        assert_eq!(truncate_str("hello", 5), "hello");
    }

    #[test]
    fn truncate_str_ascii_longer_than_max() {
        assert_eq!(truncate_str("hello world", 5), "hello");
    }

    #[test]
    fn truncate_str_emoji_at_boundary() {
        // 👀 is 4 bytes (F0 9F 91 80). "Hello 👀 world" has 👀 at bytes 6..10.
        // Truncating at 8 should back up to byte 6 (before the emoji).
        assert_eq!(truncate_str("Hello 👀 world", 8), "Hello ");
    }

    #[test]
    fn truncate_str_the_actual_bug() {
        // The exact crash: "That moment when you...👀👀👀!" truncated at 30
        // "That moment when you..." = 23 bytes, each 👀 = 4 bytes.
        // Byte 30 is inside the second 👀 (bytes 27..31), so we back up to 27.
        let msg = "That moment when you...\u{1F440}\u{1F440}\u{1F440}!";
        let result = truncate_str(msg, 30);
        assert_eq!(result, "That moment when you...👀");
        assert!(std::panic::catch_unwind(|| truncate_str(msg, 30)).is_ok());
    }

    #[test]
    fn truncate_str_all_emoji() {
        // Each 👀 is 4 bytes. 5 bytes should return one emoji (4 bytes).
        assert_eq!(truncate_str("👀👀👀", 5), "👀");
    }

    #[test]
    fn truncate_str_max_zero() {
        assert_eq!(truncate_str("hello", 0), "");
    }

    #[test]
    fn truncate_str_empty() {
        assert_eq!(truncate_str("", 10), "");
    }

    #[test]
    fn truncate_str_two_byte_utf8() {
        // 'é' is 2 bytes (C3 A9). "café" = [63 61 66 C3 A9] = 5 bytes.
        // Truncating at 4 should back up to byte 3 (before 'é').
        assert_eq!(truncate_str("café", 4), "caf");
    }

    #[test]
    fn truncate_str_three_byte_utf8() {
        // '€' is 3 bytes (E2 82 AC). "a€b" = [61 E2 82 AC 62] = 5 bytes.
        // Truncating at 3 should back up to byte 1 (before '€').
        assert_eq!(truncate_str("a€b", 3), "a");
    }

    /// Codex P1 finding on PR #276 round 2: any caller that needs to
    /// know "what contract id will the delegate see after the next
    /// `Rooms::merge()`" MUST derive that id via this helper (which
    /// hashes the CURRENT bundled `ROOM_CONTRACT_WASM`), NOT by reading
    /// `room_data.contract_key.id()` on a pre-merge `RoomData` (which
    /// can be stale across WASM rebuilds). Pin: for the same
    /// `owner_vk`, `owner_vk_to_contract_key` returns the same id as
    /// `regenerate_contract_key()` writes onto a `RoomData` — both call
    /// `ContractKey::from_params_and_code(<params>, ROOM_CONTRACT_WASM)`,
    /// so a drift between the two functions would re-introduce the
    /// "subscribe to stale contract id" bug that this finding fixes.
    #[test]
    fn owner_vk_to_contract_key_matches_regenerate_contract_key() {
        use crate::room_data::RoomData;
        use ed25519_dalek::SigningKey;
        use river_core::ChatRoomStateV1;
        use std::collections::HashMap;

        let owner_sk = SigningKey::from_bytes(&[7u8; 32]);
        let owner_vk = owner_sk.verifying_key();

        // Build a RoomData with an intentionally bogus contract_key (any
        // value that's not the live derivation). `regenerate_contract_key()`
        // must then overwrite it with the same id `owner_vk_to_contract_key`
        // produces.
        let bogus_params = Parameters::from(b"bogus".to_vec());
        let bogus_code = ContractCode::from(b"bogus".to_vec());
        let bogus_key = ContractKey::from_params_and_code(bogus_params, &bogus_code);
        let mut room_data = RoomData {
            owner_vk,
            room_state: ChatRoomStateV1::default(),
            self_sk: Some(owner_sk),
            self_vk: None,
            contract_key: bogus_key,
            last_read_message_id: None,
            secrets: HashMap::new(),
            current_secret_version: None,
            last_secret_rotation: None,
            key_migrated_to_delegate: false,
            self_authorized_member: None,
            invite_chain: vec![],
            self_member_info: None,
            self_nickname: None,
            previous_contract_key: None,
            rekey_merge: Default::default(),
            own_purges: Default::default(),
            read_ahead: Default::default(),
            invitation_secrets: std::collections::BTreeMap::new(),
        };
        room_data.regenerate_contract_key();

        let derived = owner_vk_to_contract_key(&owner_vk);
        assert_eq!(
            room_data.contract_key.id(),
            derived.id(),
            "owner_vk_to_contract_key MUST agree with RoomData::regenerate_contract_key — \
             otherwise the response_handler load-rooms path can subscribe the delegate \
             to a stale contract id after a room-contract WASM rebuild (PR #276 round 2 \
             Codex P1)"
        );
    }

    /// freenet/river#292: the `river_core::migration` legacy-key derivation
    /// (`contract_key_for_code_hash`, used by the backward-probe path) MUST
    /// agree with the live `owner_vk_to_contract_key` derivation when fed the
    /// CURRENT bundled WASM's code hash. If they drift, a probe that recovers
    /// a stranded room would PUT it forward onto a contract id that is NOT the
    /// one the rest of the UI subscribes to.
    #[test]
    fn legacy_derivation_matches_live_key_for_current_wasm() {
        use ed25519_dalek::SigningKey;

        let owner = SigningKey::from_bytes(&[7u8; 32]).verifying_key();
        let current_code_hash = blake3::hash(ROOM_CONTRACT_WASM);
        let derived_via_migration =
            river_core::migration::contract_key_for_code_hash(&owner, current_code_hash.as_bytes());
        assert_eq!(
            derived_via_migration.id(),
            owner_vk_to_contract_key(&owner).id(),
            "river_core::migration::contract_key_for_code_hash on the current WASM's \
             code hash MUST produce the same contract id as owner_vk_to_contract_key \
             (freenet/river#292)"
        );
    }

    /// freenet/river#292: the current bundled WASM's code hash must NOT appear
    /// in the legacy registry. If it did, the backward probe would re-derive
    /// the current key as a "legacy" key and GET it redundantly.
    #[test]
    fn current_wasm_not_in_legacy_registry() {
        let current_code_hash = blake3::hash(ROOM_CONTRACT_WASM);
        assert!(
            !river_core::migration::LEGACY_ROOM_CONTRACT_CODE_HASHES
                .contains(current_code_hash.as_bytes()),
            "the current room-contract WASM's code hash must not be in \
             LEGACY_ROOM_CONTRACT_CODE_HASHES (freenet/river#292)"
        );
    }

    /// `ui/build.rs` bakes `LEGACY_DELEGATES` from `../legacy_delegates.toml`,
    /// which lives OUTSIDE this package — so Cargo's default re-run heuristic
    /// (files in the package) never covers it, and only an explicit
    /// `rerun-if-changed` keeps the baked table fresh. Without it,
    /// `scripts/add-migration.sh` records a migration entry and the next build
    /// ships a bundle whose table omits the outgoing delegate: the startup
    /// sweep asks nobody and every returning user silently loses their rooms
    /// (the delta#52 failure mode; reproduced in this repo 2026-08-11).
    ///
    /// Source scan, not a behavioural test: both shapes build identically —
    /// the difference only shows up as a stale artifact in a NON-worktree
    /// checkout, which no test harness here runs under. Only non-comment lines
    /// count, so a commented-out directive cannot satisfy the pin (Delta's
    /// first version of this pin had exactly that hole).
    #[test]
    fn build_script_declares_registry_and_timestamp_inputs() {
        let src = include_str!("../build.rs");
        let active: Vec<&str> = src
            .lines()
            .map(str::trim_start)
            .filter(|l| !l.starts_with("//"))
            .collect();
        let has = |needle: &str| active.iter().any(|l| l.contains(needle));
        let line_starts = |prefix: &str| active.iter().any(|l| l.starts_with(prefix));

        // The registry directive itself is emitted by freenet-migrate-build;
        // pin that build.rs explicitly opts IN and that nothing opts back out.
        assert!(
            has(".rerun_if_changed(true)"),
            "ui/build.rs must keep .rerun_if_changed(true) on the codegen \
             builder — the registry lives outside the package, so this \
             directive is the ONLY thing keeping the baked LEGACY_DELEGATES \
             fresh after scripts/add-migration.sh edits it"
        );
        assert!(
            !has(".rerun_if_changed(false)"),
            "ui/build.rs must not disable the registry rerun-if-changed \
             directive — that re-opens the stale-migration-table bug (delta#52)"
        );

        // Emitting ANY rerun-if-changed disables Cargo's default heuristic,
        // so the script's other inputs must be declared explicitly.
        assert!(
            line_starts(r#"println!("cargo:rerun-if-changed=build.rs")"#),
            "ui/build.rs must declare itself as an input (the default \
             heuristic is disabled once any directive is emitted)"
        );
        assert!(
            has("rerun-if-env-changed=FORCE_REBUILD_TIMESTAMP"),
            "ui/build.rs must keep the FORCE_REBUILD_TIMESTAMP escape hatch \
             so BUILD_TIMESTAMP_ISO can be refreshed on demand"
        );

        // Git paths must be resolved via `git rev-parse --git-path`: a literal
        // ../.git/HEAD does not resolve in a worktree (where .git is a file),
        // and Cargo treats an unresolvable path as permanently dirty.
        assert!(
            has(r#""--git-path""#),
            "ui/build.rs must resolve git metadata paths via \
             `git rev-parse --git-path` so they work in both a worktree and a \
             normal checkout"
        );
        assert!(
            !has("../.git/"),
            "ui/build.rs must not hardcode ../.git/ paths — they do not \
             resolve in a worktree and make the script permanently dirty there"
        );

        // A missing registry must FAIL a normal build; the empty-table
        // fallback is scoped to docs.rs only.
        assert!(
            has(".allow_missing_registry(docs_rs_build())"),
            "ui/build.rs must gate the missing-registry leniency on docs.rs"
        );
        assert!(
            !has(".allow_missing_registry(true)"),
            "ui/build.rs must not blanket-allow a missing registry — an empty \
             LEGACY_DELEGATES is silent total migration failure"
        );
    }
}

/// `t` as a `chrono` time, for display. A time past chrono's range (a peer can sign any
/// `u64` of seconds) becomes the latest time chrono holds: `DateTime::from(SystemTime)`
/// panics there.
pub fn utc_datetime(t: river_core::SignedTime) -> chrono::DateTime<chrono::Utc> {
    let secs = i64::try_from(t.secs()).unwrap_or(i64::MAX);
    chrono::DateTime::from_timestamp(secs, t.nanos())
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC)
}

#[cfg(test)]
mod utc_datetime_tests {
    use super::utc_datetime;
    use river_core::SignedTime;

    #[test]
    fn out_of_range_times_clamp_instead_of_panicking() {
        for t in [
            SignedTime::MAX,
            SignedTime::new(1 << 63, 0).unwrap(),
            SignedTime::new(i64::MAX as u64, 5).unwrap(),
        ] {
            assert_eq!(utc_datetime(t), chrono::DateTime::<chrono::Utc>::MAX_UTC);
        }
        let t = SignedTime::new(1_700_000_000, 123_456_789).unwrap();
        assert_eq!(utc_datetime(t).timestamp(), 1_700_000_000);
        assert_eq!(utc_datetime(t).timestamp_subsec_nanos(), 123_456_789);
        assert_eq!(utc_datetime(SignedTime::UNIX_EPOCH).timestamp(), 0);
        // In chrono's range: exact.
        let far = SignedTime::new(u32::MAX as u64 * 1000, 0).unwrap();
        assert_eq!(utc_datetime(far).timestamp(), u32::MAX as i64 * 1000);
    }
}
