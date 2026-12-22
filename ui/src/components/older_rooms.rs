//! The rail's part of recovering rooms from older versions of River
//! (`app::freenet_api::archived_recovery`): the way to ask, what came of it, and
//! the older identities on offer.

use dioxus::prelude::*;

use crate::components::app::freenet_api::archived_recovery::{
    claim_switch, decline, look_again, switch_identity, LookStatus, Offer, LOOK_STATUS, OFFERS,
};

/// What the rail says about a look, if anything. Pure.
fn status_line(status: LookStatus) -> Option<&'static str> {
    match status {
        LookStatus::Idle => None,
        LookStatus::Looking => Some("Looking for rooms from older versions…"),
        LookStatus::Found => {
            Some("An older version of River left data on this node. Any rooms in it are added to your list.")
        }
        LookStatus::Nothing => Some("No older version of River has data on this node."),
        LookStatus::Failed => Some("The look did not finish. Try again in a moment."),
    }
}

/// The question an offer puts. Pure.
fn offer_line(offer: &Offer) -> String {
    let old = match &offer.old_name {
        Some(name) => format!(
            "You were \u{201c}{name}\u{201d} in {} before.",
            offer.room_name
        ),
        None => format!("You had another identity in {} before.", offer.room_name),
    };
    match &offer.current_name {
        Some(name) => format!("{old} You are \u{201c}{name}\u{201d} now."),
        None => old,
    }
}

/// `offer_button`: show the "look" button here (the empty list has its own).
#[component]
pub(crate) fn OlderRooms(offer_button: bool) -> Element {
    let status = *LOOK_STATUS.read();
    let offers = OFFERS.read().clone();
    let line = status_line(status);
    if !offer_button && line.is_none() && offers.is_empty() {
        return rsx! {};
    }
    rsx! {
        div { class: "px-3 pt-2 space-y-2 flex-shrink-0",
            for offer in offers {
                OlderIdentityOffer {
                    key: "{bs58::encode(offer.owner.to_bytes()).into_string()}:{bs58::encode(offer.identity.to_bytes()).into_string()}",
                    offer,
                }
            }
            if let Some(line) = line {
                p {
                    "data-testid": "older-rooms-status",
                    role: "status",
                    class: "text-xs text-text-muted text-center",
                    "{line}"
                }
            }
            if offer_button {
                button {
                    r#type: "button",
                    "data-testid": "older-rooms-button",
                    class: "w-full px-3 py-1 rounded-lg text-xs text-text-muted hover:text-text transition-colors disabled:opacity-50",
                    disabled: status == LookStatus::Looking,
                    onclick: move |_| look_again(),
                    "Look for rooms from older versions"
                }
            }
        }
    }
}

#[component]
fn OlderIdentityOffer(offer: Offer) -> Element {
    let mut busy = use_signal(|| false);
    let mut error = use_signal(|| None::<String>);
    let (owner, identity) = (offer.owner, offer.identity);
    let line = offer_line(&offer);
    rsx! {
        div {
            "data-testid": "older-identity-offer",
            class: "rounded-lg border border-border p-2.5 space-y-2 text-xs text-text",
            p { "{line}" }
            p { class: "text-text-muted",
                "If you switch, River keeps your current identity, with the direct messages you sent under it. To switch back, look for rooms from older versions again. Close River in other tabs, and the River desktop app, first."
            }
            if let Some(error) = error.read().as_ref() {
                p { role: "alert", class: "text-red-500", "{error}" }
            }
            div { class: "flex gap-2",
                button {
                    r#type: "button",
                    "data-testid": "older-identity-switch",
                    class: "px-2.5 py-1 rounded-lg bg-accent text-white hover:opacity-90 disabled:opacity-50",
                    disabled: *busy.read(),
                    onclick: move |_| {
                        if !claim_switch() {
                            return;
                        }
                        crate::util::defer(move || {
                            if let Ok(mut b) = busy.try_write() {
                                *b = true;
                            }
                            if let Ok(mut slot) = error.try_write() {
                                *slot = None;
                            }
                        });
                        crate::util::safe_spawn_local(async move {
                            let result = switch_identity(owner, identity).await;
                            crate::util::defer(move || {
                                // The offer is gone, and this component with it,
                                // once the switch succeeded.
                                if let Err(e) = result {
                                    if let Ok(mut b) = busy.try_write() {
                                        *b = false;
                                    }
                                    if let Ok(mut slot) = error.try_write() {
                                        *slot = Some(e);
                                    }
                                }
                            });
                        });
                    },
                    "Use the old identity"
                }
                button {
                    r#type: "button",
                    "data-testid": "older-identity-decline",
                    class: "px-2.5 py-1 rounded-lg text-text-muted hover:text-text",
                    disabled: *busy.read(),
                    onclick: move |_| decline(identity),
                    "Keep the current one"
                }
            }
        }
    }
}
