#![allow(non_snake_case)]
// Clippy and the unit tests build for the host, where the code called only from
// `cfg(target_arch = "wasm32")` blocks looks dead. The wasm build still warns.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
// Size and shape limits that components and test tables pass on purpose.
#![allow(
    clippy::large_enum_variant,
    clippy::too_many_arguments,
    clippy::type_complexity
)]

use dioxus::prelude::*;

#[cfg(test)]
mod a11y_audit;
mod avatar_salt;
mod components;
mod constants;
// Some of the reader's API is used only by its tests.
#[allow(dead_code)]
mod discover_index;
mod discover_return;
mod discover_view;
#[cfg(feature = "example-data")]
mod example_data;
mod fonts;
mod invite_preview;
mod invite_qr;
mod invites;
mod mentions_log;
mod message_history;
mod modal_a11y;
mod nickname;
#[allow(dead_code)]
mod pending_invites;
mod pow_worker;
mod public_join;
mod public_room;
mod room_data;
mod short_handle;
mod short_resolve;
pub mod signing;
#[cfg(all(target_arch = "wasm32", feature = "example-data", feature = "no-sync"))]
mod test_hooks;
mod util;

use components::app::App;

// Custom implementation for getrandom when targeting wasm32-unknown-unknown
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[no_mangle]
unsafe extern "Rust" fn __getrandom_v02_custom(
    dest: *mut u8,
    len: usize,
) -> Result<(), getrandom::Error> {
    use std::num::NonZeroU32;
    use web_sys::window;

    // Get the window object
    let window = window().ok_or_else(|| getrandom::Error::from(NonZeroU32::new(1).unwrap()))?;

    // Get the crypto object directly from window
    let crypto = window
        .crypto()
        .map_err(|_| getrandom::Error::from(NonZeroU32::new(1).unwrap()))?;

    // Create a buffer to hold the random bytes
    let mut buffer = vec![0u8; len];

    // Fill the buffer with random values
    match crypto.get_random_values_with_u8_array(&mut buffer) {
        Ok(_) => {
            // Copy the random bytes to the destination buffer
            let dest_slice = core::slice::from_raw_parts_mut(dest, len);
            dest_slice.copy_from_slice(&buffer);
            Ok(())
        }
        Err(_) => Err(getrandom::Error::from(NonZeroU32::new(1).unwrap())),
    }
}

fn main() {
    // The same wasm module runs the proof-of-work solver inside a Web Worker
    // (see `pow_worker`); a worker has no page to start.
    #[cfg(target_arch = "wasm32")]
    if web_sys::window().is_none() {
        pow_worker::worker_main();
        return;
    }

    dioxus::logger::initialize_default();

    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::prelude::*;

        #[wasm_bindgen]
        extern "C" {
            #[wasm_bindgen(js_namespace = console)]
            fn log(s: &str);
        }

        // Install a panic hook that shows a visible error overlay on the page.
        // On mobile browsers, console output is invisible, so WASM panics would
        // cause a blank screen with no feedback. This overlay lets the user
        // see and report the crash message.
        std::panic::set_hook(Box::new(|info| {
            let msg = info.to_string();
            // Log to console for desktop debugging
            web_sys::console::error_1(&wasm_bindgen::JsValue::from_str(&msg));
            // Create a visible overlay on the page
            if let Some(window) = web_sys::window() {
                if let Some(document) = window.document() {
                    if let Ok(overlay) = document.create_element("div") {
                        overlay
                            .set_attribute(
                                "style",
                                "position:fixed;top:0;left:0;right:0;bottom:0;\
                                 background:rgba(0,0,0,0.92);color:#ff6b6b;\
                                 padding:24px;z-index:999999;font-family:monospace;\
                                 font-size:14px;overflow:auto;white-space:pre-wrap;\
                                 word-break:break-all;",
                            )
                            .ok();
                        let html = format!(
                            "<h2 style='color:#ff6b6b;margin-top:0'>River crashed</h2>\
                             <p style='color:#ccc'>Please report this error:</p>\
                             <pre style='color:#fff;background:#333;padding:12px;\
                             border-radius:4px;overflow:auto;max-height:60vh'>{}</pre>\
                             <p style='color:#888;margin-top:16px'>Tap and hold the \
                             error text above to copy it. Refresh the page to restart.</p>",
                            msg.replace('<', "&lt;").replace('>', "&gt;")
                        );
                        overlay.set_inner_html(&html);
                        if let Some(body) = document.body() {
                            body.append_child(&overlay).ok();
                        }
                    }
                }
            }
        }));

        // Register river_test_notification on window for easy console access
        if let Some(window) = web_sys::window() {
            let test_fn = Closure::wrap(Box::new(|| {
                components::app::notifications::river_test_notification();
            }) as Box<dyn Fn()>);

            js_sys::Reflect::set(
                &window,
                &JsValue::from_str("riverTestNotification"),
                test_fn.as_ref(),
            )
            .ok();

            // Don't drop the closure
            test_fn.forget();

            log("[River] Notification test function registered. Call window.riverTestNotification() to test.");
        }
    }

    launch(App);
}
