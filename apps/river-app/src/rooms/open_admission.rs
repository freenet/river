//! The open-admission policy ("Anyone can join") an owner sets when creating a room or in the
//! room details dialog: the web UI's `ui/src/util/open_admission.rs`, which mirrors riverctl's
//! `cli/src/admission.rs`. The constants, texts and policy functions below are copied from the
//! web UI verbatim, and `the_policy_is_the_web_uis` fails when the two differ, so the desktop
//! opens a room with the same defaults (proof-of-work difficulty, newcomer slots, newcomer bans,
//! message share, and `max_user_bans` raised to at least 100) and asks with the same words.
//!
//! Where it differs from the web UI:
//! - The web UI gates OPENING a room behind its `open-admission-ui` build feature (on in every
//!   published build since #1160). This app has no such switch: opening is always offered, as in
//!   the published web UI. Closing is never gated in either.
//! - The owner of a PRIVATE room that has a policy (set elsewhere, e.g. by riverctl) gets the
//!   control too, so the room can be closed; the web UI shows it for public rooms only. Opening a
//!   private room is never offered and is refused when signed ([`open_allowed`]).

use river_core::room_state::configuration::Configuration;
use river_core::room_state::privacy::PrivacyMode;
use river_core::room_state::provisional::{
    MAX_PROVISIONAL_MESSAGES_CEILING, PowPolicy, PublicRoomPolicy,
};

/// Shown under the checkbox when it is ticked.
pub const ANYONE_CAN_JOIN_WARNING: &str = "Anyone can join by solving a small proof-of-work puzzle. \
You moderate them yourself (ban bad members); no moderator is set up for you.";

/// Shown under or beside the "List in Discover" toggle.
pub const LIST_IN_DISCOVER_NOTE: &str = "Once enabled, sharing the room link in River Lobby or another listed room lets Atlas pick it up.";

/// Said when a config edit asks to set `listed` on a closed or private room.
pub const LISTED_REQUIRES_OPEN: &str = "Only an open public room can be listed in Discover.";

/// Asked before the policy is switched on.
pub const TURN_ON_CONFIRMATION: &str = "Anyone will be able to join by solving a small \
proof-of-work puzzle. If nobody watches the room, someone can fill the newcomer slots with spam \
and keep real newcomers out until you turn this off. You moderate the room yourself: ban bad \
members. No moderator is set up for you.";

/// Asked before the policy is switched off. What the room does when the policy
/// goes (`common/src/room_state/provisional.rs`, cleanup step P0): the open
/// (provisional) members and the provisional bans are cleared, and an open
/// member's messages go with their entry, since a provisional author's message
/// is kept only while the room has a policy and the author an entry.
pub const TURN_OFF_CONFIRMATION: &str = "Turning this off removes the newcomers (people who joined without an invitation and \
have not been sponsored), their messages and the bans on newcomers. Full members keep their rights and their messages.";

pub const DEFAULT_MAX_PROVISIONAL: u32 = 8;
pub const DEFAULT_MAX_PROVISIONAL_BANS: u32 = 16;
pub const DEFAULT_DIFFICULTY_BITS: u8 = 20;
const DEFAULT_MESSAGE_SHARE_PERCENT: usize = 10;

/// Open-member message slots for a room with the given message window: 10% of
/// it, at least 1, within the contract's ceiling.
pub fn default_max_provisional_messages(max_recent_messages: usize) -> u32 {
    ((max_recent_messages * DEFAULT_MESSAGE_SHARE_PERCENT / 100) as u32)
        .clamp(1, MAX_PROVISIONAL_MESSAGES_CEILING)
}

/// The policy a room gets when its owner opens admission, with the given
/// proof-of-work epoch (a fresh random one in production).
pub fn default_policy(max_recent_messages: usize, epoch: u32) -> PublicRoomPolicy {
    PublicRoomPolicy {
        listed: false,
        max_provisional: DEFAULT_MAX_PROVISIONAL,
        max_provisional_messages: default_max_provisional_messages(max_recent_messages),
        max_provisional_bans: DEFAULT_MAX_PROVISIONAL_BANS,
        pow: Some(PowPolicy {
            difficulty_bits: DEFAULT_DIFFICULTY_BITS,
            epoch,
        }),
    }
}

/// Room-wide ban capacity an open room needs: the owner moderates newcomers
/// by banning them, so the default of a fresh room is too small. Raised when
/// admission is opened, never lowered.
pub const MIN_USER_BANS_WHEN_OPEN: usize = 100;

/// `default_policy` with a fresh random epoch. A fixed epoch would let proofs
/// be computed in advance and revive old ones after admission is switched off
/// and on again.
pub fn new_default_policy(max_recent_messages: usize) -> PublicRoomPolicy {
    default_policy(max_recent_messages, rand::random::<u32>())
}

/// [`with_admission`] in place, for an edit applied to the configuration a
/// room holds.
pub fn apply_admission(config: &mut Configuration, on: bool) {
    if on && config.public_admission.is_some() {
        return;
    }
    config.public_admission = on.then(|| new_default_policy(config.max_recent_messages));
    if on {
        config.max_user_bans = config.max_user_bans.max(MIN_USER_BANS_WHEN_OPEN);
    }
}

/// `config` with open admission switched on (defaults) or off.
///
/// Switching on a room that already has a policy changes nothing, as with
/// `riverctl`: a repeated or queued confirm must not reset settings an owner
/// tuned, or draw a new epoch that invalidates proofs in progress.
///
/// Switching on a room without one also raises `max_user_bans` to [`MIN_USER_BANS_WHEN_OPEN`] if
/// it is lower; a higher value is kept, and switching off changes nothing else.
pub fn with_admission(mut config: Configuration, on: bool) -> Configuration {
    apply_admission(&mut config, on);
    config
}

/// Why opening is refused: only a public room can be opened to anyone. The web UI offers the
/// control only for a public room; this app also refuses it when the edit is signed, so a
/// change queued before the room went private cannot open it.
pub const ONLY_PUBLIC: &str = "Only a public room can be opened to anyone.";

/// Whether an edit that asks for admission `on` may be made to a room of this `privacy` that
/// does (`has_policy`) or doesn't have a policy now: closing, and keeping an open room open, are
/// always allowed; opening needs a public room.
pub fn open_allowed(on: bool, has_policy: bool, privacy: &PrivacyMode) -> bool {
    !on || has_policy || *privacy == PrivacyMode::Public
}

/// Set `listed` on an open room's policy. When there is no policy
/// (`public_admission` is `None`), nothing changes: a closed or private
/// room cannot be listed.
pub fn apply_listed(config: &mut Configuration, listed: bool) {
    if let Some(policy) = config.public_admission.as_mut() {
        policy.listed = listed;
    }
}

/// Whether "List in Discover" is offered: only for a Public room that already
/// has an open-admission policy ("Anyone can join"), to an owner whose device
/// can sign. Not gated on the open-admission build switch: an already-open room
/// can always adjust or turn off listing.
pub fn show_listed_control(privacy: &PrivacyMode, can_edit: bool, has_policy: bool) -> bool {
    can_edit && *privacy == PrivacyMode::Public && has_policy
}

/// Whether the "Anyone can join" control is offered in the room details dialog: the web UI's
/// `show_edit_control` with its build switch on. Only for a public room, only to an owner whose
/// device can sign. A private room that somehow has a policy (unused there) gets it too, as the
/// statement that the policy is unused and a "Remove it" button rather than the checkbox.
pub fn show_edit_control(private: bool, can_edit: bool, has_policy: bool) -> bool {
    can_edit && (!private || has_policy)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The web UI's module, whose items this copies.
    const WEB: &str = include_str!("../../../../ui/src/util/open_admission.rs");
    const OURS: &str = include_str!("open_admission.rs");

    /// The item starting at `head` in `src`, whitespace removed: a `const` up to its `;`, a
    /// `fn` up to the closing brace at the start of a line. Line ends are made `\n` first: a
    /// Windows checkout (`core.autocrlf`) gives `\r\n`.
    pub(super) fn item(src: &str, head: &str) -> String {
        let src = src.replace("\r\n", "\n");
        let start = src
            .find(head)
            .unwrap_or_else(|| panic!("`{head}` is not in the source"));
        let rest = &src[start..];
        let end = if head.contains(" fn ") || head.starts_with("fn ") {
            rest.find("\n}\n").map(|i| i + 2)
        } else {
            rest.find(";\n").map(|i| i + 1)
        }
        .unwrap_or_else(|| panic!("`{head}` has no end"));
        rest[..end].split_whitespace().collect()
    }

    #[test]
    fn the_policy_is_the_web_uis() {
        for head in [
            "pub const ANYONE_CAN_JOIN_WARNING",
            "pub const TURN_ON_CONFIRMATION",
            "pub const TURN_OFF_CONFIRMATION",
            "pub const DEFAULT_MAX_PROVISIONAL:",
            "pub const DEFAULT_MAX_PROVISIONAL_BANS",
            "pub const DEFAULT_DIFFICULTY_BITS",
            "const DEFAULT_MESSAGE_SHARE_PERCENT",
            "pub const MIN_USER_BANS_WHEN_OPEN",
            "pub fn default_max_provisional_messages",
            "pub fn default_policy",
            "pub fn new_default_policy",
            "pub fn apply_admission",
            "pub fn with_admission",
            "pub const LIST_IN_DISCOVER_NOTE",
            "pub const LISTED_REQUIRES_OPEN",
            "pub fn apply_listed",
            "pub fn show_listed_control",
        ] {
            assert_eq!(
                item(OURS, head),
                item(WEB, head),
                "`{head}` differs from ui/src/util/open_admission.rs; copy the web UI's"
            );
        }
        // The web UI's control rule. `show_edit_control` here is it with the switch on, plus the
        // owner of a private room with a policy (to close it; see the module doc): keep that
        // difference when following a change here.
        assert!(
            item(WEB, "pub fn show_edit_control")
                .contains("can_edit&&*privacy==PrivacyMode::Public&&(has_policy||enabled)"),
            "the web UI changed who gets the Anyone can join control; follow it here"
        );
    }

    /// The web UI's module is compiled into this app's tests, so CI must run them when it
    /// changes.
    #[test]
    fn apps_yml_runs_when_the_web_uis_policy_changes() {
        const WORKFLOW: &str = include_str!("../../../../.github/workflows/apps.yml");
        assert_eq!(
            WORKFLOW
                .matches("- 'ui/src/util/open_admission.rs'")
                .count(),
            2,
            "in the pull_request and push path lists"
        );
    }

    fn config() -> Configuration {
        Configuration {
            max_user_bans: 10,
            max_recent_messages: 100,
            ..Configuration::default()
        }
    }

    #[test]
    fn opening_sets_the_defaults_and_raises_the_ban_list() {
        let c = with_admission(config(), true);
        let p = c.public_admission.as_ref().expect("a policy");
        assert_eq!(p.max_provisional, 8);
        assert_eq!(p.max_provisional_bans, 16);
        assert_eq!(p.max_provisional_messages, 10);
        assert!(!p.listed);
        assert_eq!(p.pow.as_ref().map(|w| w.difficulty_bits), Some(20));
        assert_eq!(c.max_user_bans, MIN_USER_BANS_WHEN_OPEN);
        // A higher ban list is kept.
        let big = with_admission(
            Configuration {
                max_user_bans: 500,
                ..config()
            },
            true,
        );
        assert_eq!(big.max_user_bans, 500);
    }

    #[test]
    fn opening_an_open_room_keeps_its_policy_and_closing_keeps_the_rest() {
        let open = with_admission(config(), true);
        let again = with_admission(open.clone(), true);
        assert_eq!(again.public_admission, open.public_admission, "same epoch");
        let closed = with_admission(open.clone(), false);
        assert_eq!(closed.public_admission, None);
        assert_eq!(closed.max_user_bans, open.max_user_bans);
    }

    #[test]
    fn only_a_public_room_is_opened_and_any_room_can_be_closed() {
        assert!(open_allowed(true, false, &PrivacyMode::Public));
        assert!(!open_allowed(true, false, &PrivacyMode::Private));
        assert!(open_allowed(false, true, &PrivacyMode::Private));
        assert!(open_allowed(true, true, &PrivacyMode::Private));
        assert!(show_edit_control(false, true, false));
        assert!(!show_edit_control(true, true, false));
        assert!(show_edit_control(true, true, true), "so it can be closed");
        assert!(!show_edit_control(false, false, true), "not to a member");
    }
}

#[cfg(test)]
mod crlf_tests {
    /// The drift test reads both sources with whatever line ends the checkout gave them.
    #[test]
    fn items_are_found_with_windows_line_ends() {
        let lf = "pub const A: u32 = 1;\npub fn f() -> u32 {\n    A\n}\n";
        let crlf = lf.replace('\n', "\r\n");
        for head in ["pub const A", "pub fn f"] {
            assert_eq!(
                super::tests::item(&crlf, head),
                super::tests::item(lf, head)
            );
        }
    }
}
