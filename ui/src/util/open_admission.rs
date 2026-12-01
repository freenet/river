//! The open-admission policy the UI sets when an owner ticks "Anyone can join".
//!
//! This mirrors `cli/src/admission.rs` (`DEFAULT_*` constants, `MIN_USER_BANS_WHEN_OPEN`,
//! `default_max_provisional_messages` and `apply_with_epochs`): riverctl and the UI open
//! admission with the same defaults, including raising `max_user_bans` to at least 100.
//! A test below reads those constants from the riverctl source, so drift fails CI.

use river_core::room_state::configuration::Configuration;
use river_core::room_state::privacy::PrivacyMode;
use river_core::room_state::provisional::{
    PowPolicy, PublicRoomPolicy, MAX_PROVISIONAL_MESSAGES_CEILING,
};

/// Shown under the checkbox when it is ticked.
pub const ANYONE_CAN_JOIN_WARNING: &str =
    "Anyone can join by solving a small proof-of-work puzzle. \
You moderate them yourself (ban bad members); no moderator is set up for you.";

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
pub const TURN_OFF_CONFIRMATION: &str =
    "Turning this off removes the open (provisional) members, their messages and their \
provisional bans. Full members keep their rights and their messages.";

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

/// Whether this build lets an owner OPEN admission (the create-room checkbox,
/// and turning the policy on in room details). Off until the open-admission
/// launch; see the `open-admission-ui` feature in `ui/Cargo.toml`. Closing an
/// already open room is never gated.
pub const OPEN_ACTIONS_ENABLED: bool = cfg!(feature = "open-admission-ui");

/// `default_policy` with a fresh random epoch. A fixed epoch would let proofs
/// be computed in advance and revive old ones after admission is switched off
/// and on again.
pub fn new_default_policy(max_recent_messages: usize) -> PublicRoomPolicy {
    default_policy(max_recent_messages, rand::random::<u32>())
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

/// Said when an open request is refused because this build cannot open rooms.
pub const OPEN_NOT_AVAILABLE: &str = "Opening a room to anyone is not available in this version.";

/// Whether an edit that asks for admission `on` may be made: turning it off is
/// always allowed, as is keeping an open room open; opening a room that has no
/// policy needs a build with the open actions (`enabled`).
pub fn open_allowed(on: bool, has_policy: bool, enabled: bool) -> bool {
    !on || has_policy || enabled
}

/// Whether the create-room checkbox is offered.
pub fn show_create_control(enabled: bool) -> bool {
    enabled
}

/// Whether the "Anyone can join" control is offered in the room-details
/// modal: only for a Public room, only to an owner whose device can sign, and
/// (when the room has no policy yet) only in a build that allows opening.
/// A room that already has a policy always gets it, so it can be closed.
pub fn show_edit_control(
    privacy: &PrivacyMode,
    can_edit: bool,
    has_policy: bool,
    enabled: bool,
) -> bool {
    can_edit && *privacy == PrivacyMode::Public && (has_policy || enabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_riverctl() {
        let p = default_policy(200, 7);
        assert!(!p.listed);
        assert_eq!(p.max_provisional, 8);
        assert_eq!(p.max_provisional_bans, 16);
        assert_eq!(p.max_provisional_messages, 20);
        let pow = p.pow.unwrap();
        assert_eq!((pow.difficulty_bits, pow.epoch), (20, 7));
    }

    #[test]
    fn a_new_rooms_default_window_gives_ten_open_message_slots() {
        let window = Configuration::default().max_recent_messages;
        assert_eq!(window, 100);
        assert_eq!(default_max_provisional_messages(window), 10);
    }

    #[test]
    fn message_share_is_ten_percent_within_bounds() {
        assert_eq!(default_max_provisional_messages(200), 20);
        assert_eq!(default_max_provisional_messages(5), 1);
        assert_eq!(default_max_provisional_messages(0), 1);
        assert_eq!(default_max_provisional_messages(1000), 100);
        assert_eq!(default_max_provisional_messages(1_000_000), 500);
    }

    #[test]
    fn with_admission_toggles_the_policy() {
        let c = Configuration::default();
        let on = with_admission(c.clone(), true);
        assert!(on.public_admission.is_some());
        assert!(with_admission(on, false).public_admission.is_none());
    }

    #[test]
    fn turning_on_an_open_room_changes_nothing() {
        let mut c = Configuration::default();
        apply_admission(&mut c, true);
        // An owner tuned it (as riverctl allows) and raised the ban list.
        let mut policy = c.public_admission.clone().unwrap();
        policy.max_provisional = 3;
        policy.pow.as_mut().unwrap().difficulty_bits = 12;
        c.public_admission = Some(policy);
        c.max_user_bans = 40;
        let before = c.clone();
        apply_admission(&mut c, true);
        assert_eq!(
            c, before,
            "a second turn-on must not reset the tuned policy"
        );
    }

    #[test]
    fn epochs_are_fresh() {
        let c = Configuration::default();
        let a = with_admission(c.clone(), true).public_admission.unwrap();
        let b = with_admission(c, true).public_admission.unwrap();
        assert_ne!(a.pow.unwrap().epoch, b.pow.unwrap().epoch);
    }

    #[test]
    fn edit_control_needs_public_and_can_edit() {
        for enabled in [true, false] {
            assert!(!show_edit_control(
                &PrivacyMode::Public,
                false,
                true,
                enabled
            ));
            assert!(!show_edit_control(
                &PrivacyMode::Private,
                true,
                true,
                enabled
            ));
            assert!(!show_edit_control(
                &PrivacyMode::Private,
                true,
                false,
                enabled
            ));
        }
        assert!(show_edit_control(&PrivacyMode::Public, true, false, true));
    }

    // A release build must not offer a way to open admission. Runs in the
    // featureless unit-test run CI does, and is compiled out when the feature is on.
    #[cfg(not(feature = "open-admission-ui"))]
    #[test]
    fn a_featureless_build_has_the_open_actions_off() {
        assert!(!std::hint::black_box(OPEN_ACTIONS_ENABLED));
    }

    #[cfg(feature = "open-admission-ui")]
    #[test]
    fn a_feature_build_has_the_open_actions_on() {
        assert!(std::hint::black_box(OPEN_ACTIONS_ENABLED));
    }

    /// The feature must stay out of the defaults that a release build uses:
    /// `ui/Cargo.toml`'s `default` and the base `UI_FEATURES` in `Makefile.toml`.
    /// (To launch, add it to `default`, and update this pin with that change.)
    #[test]
    fn the_release_defaults_leave_the_feature_off() {
        let cargo = include_str!("../../Cargo.toml");
        // The whole `default = [...]` array, however it is laid out.
        let start = cargo
            .lines()
            .scan(0usize, |offset, line| {
                let at = *offset;
                *offset += line.len() + 1;
                Some((at, line))
            })
            .find(|(_, l)| l.trim_start().starts_with("default ="))
            .map(|(at, _)| at)
            .expect("ui/Cargo.toml has a `default =` line");
        let end = cargo[start..]
            .find(']')
            .expect("the `default` array is closed")
            + start;
        let default = &cargo[start..=end];
        assert!(!default.contains("open-admission-ui"), "{default}");
        // Every task in Makefile.toml that sets `UI_FEATURES` and is not an
        // example/test build (no `example-data`) must leave the feature off; this
        // covers the base value and each task's own `env`. A positive control
        // checks that the example builds do turn it on, so the scan reads real lines.
        let makefile = include_str!("../../../Makefile.toml");
        let mut release_shaped = 0;
        let mut with_feature = 0;
        for line in makefile.lines().filter(|l| l.contains("UI_FEATURES =")) {
            let value = line
                .split("UI_FEATURES =")
                .nth(1)
                .and_then(|rest| rest.split('"').nth(1))
                .unwrap_or_else(|| panic!("cannot read UI_FEATURES from `{line}`"));
            if value.split(',').any(|f| f.trim() == "open-admission-ui") {
                with_feature += 1;
                assert!(
                    value.contains("example-data"),
                    "only example builds may turn on open-admission-ui: `{line}`"
                );
            } else if !value.contains("example-data") {
                release_shaped += 1;
            }
        }
        // Any other mention of the feature in a task (an `args` list, a script) must
        // belong to an example build too; test runs (`cargo test ...`) are exempt.
        for line in makefile.lines().filter(|l| {
            l.contains("open-admission-ui")
                && !l.contains("UI_FEATURES =")
                && !l.trim_start().starts_with('#')
                && !l.trim_start().starts_with("cargo test")
        }) {
            assert!(
                line.contains("example-data"),
                "only example builds may pass open-admission-ui: `{line}`"
            );
        }
        assert!(release_shaped >= 2, "the scan saw the release-shaped tasks");
        assert!(with_feature >= 2, "the scan saw the example builds");
        // Positive control: the feature exists, so the pins above scan something real.
        assert!(cargo.contains("open-admission-ui = []"));
    }

    #[test]
    fn opening_needs_the_build_switch_but_closing_and_staying_open_do_not() {
        assert!(!open_allowed(true, false, false));
        assert!(open_allowed(true, false, true));
        assert!(open_allowed(true, true, false));
        assert!(open_allowed(false, true, false));
        assert!(open_allowed(false, false, false));
    }

    /// The defaults here are riverctl's: read its constants from source.
    #[test]
    fn the_defaults_match_the_riverctl_source() {
        let cli = include_str!("../../../cli/src/admission.rs");
        let value = |name: &str| -> u64 {
            let marker = format!("const {name}:");
            let line = cli
                .lines()
                .find(|l| l.contains(&marker))
                .unwrap_or_else(|| panic!("cli/src/admission.rs has no `{name}`"));
            line.split('=')
                .nth(1)
                .and_then(|v| v.trim().trim_end_matches(';').trim().parse().ok())
                .unwrap_or_else(|| panic!("cannot read `{name}` from `{line}`"))
        };
        assert_eq!(
            value("DEFAULT_MAX_PROVISIONAL"),
            DEFAULT_MAX_PROVISIONAL as u64
        );
        assert_eq!(
            value("DEFAULT_MAX_PROVISIONAL_BANS"),
            DEFAULT_MAX_PROVISIONAL_BANS as u64
        );
        assert_eq!(
            value("DEFAULT_DIFFICULTY_BITS"),
            DEFAULT_DIFFICULTY_BITS as u64
        );
        assert_eq!(
            value("DEFAULT_MESSAGE_SHARE_PERCENT"),
            DEFAULT_MESSAGE_SHARE_PERCENT as u64
        );
        assert_eq!(
            value("MIN_USER_BANS_WHEN_OPEN"),
            MIN_USER_BANS_WHEN_OPEN as u64
        );
    }

    /// The call sites that decide whether the open actions are offered pass the
    /// build's switch, not a literal. A site that passed `true` would offer them
    /// in every build, and the gate tests above would not notice.
    #[test]
    fn the_open_actions_are_gated_on_the_build_switch() {
        let squash = |src: &str| -> String { src.chars().filter(|c| !c.is_whitespace()).collect() };
        let edit = squash(include_str!("../components/room_list/edit_room_modal.rs"));
        let create = squash(include_str!("../components/room_list/create_room_modal.rs"));
        let gate = "crate::util::open_admission::OPEN_ACTIONS_ENABLED";
        assert!(
            edit.contains(&format!(
                "show_edit_control(&config.privacy_mode,*user_can_edit.read(),config.public_admission.is_some(),{gate},)"
            )),
            "the room-details control must be gated on OPEN_ACTIONS_ENABLED"
        );
        assert!(
            edit.contains(&format!(
                "admission_edit(on,{gate}),"
            )),
            "the room-details commit must refuse opening a closed room without OPEN_ACTIONS_ENABLED"
        );
        // The decisions around the edit are made through their pure functions, at
        // these call sites (the unit tests cover the functions themselves).
        for call in [
            "settle_admission_refusal(refusal,on,room_open_state(&owner_key))",
            "confirm_withdrawn(confirming(),is_on)",
        ] {
            assert!(edit.contains(call), "edit_room_modal.rs must call `{call}`");
        }
        assert!(
            create.contains(&format!("show_create_control({gate})")),
            "the create-room checkbox must be gated on OPEN_ACTIONS_ENABLED"
        );
        assert!(
            create.contains(&format!(
                "letopen={gate}&&anyone_can_join()&&!is_private();"
            )),
            "creating with the box ticked must be gated on OPEN_ACTIONS_ENABLED"
        );
        // The create path itself refuses to open a room when the switch is off.
        let room_data = squash(include_str!("../room_data.rs"));
        assert!(
            room_data.contains(&format!("ifanyone_can_join&&!is_private&&{gate}{{")),
            "create_new_room_with_options must check OPEN_ACTIONS_ENABLED itself"
        );
    }

    /// Two edits in a row both survive: each is a mutation of what is held when it
    /// is signed, so the second does not undo the first.
    #[test]
    fn a_field_edit_then_the_checkbox_keeps_both() {
        use crate::components::room_list::edit_room_modal::held_after_edit;
        use river_core::room_state::ChatRoomParametersV1;
        let owner = ed25519_dalek::SigningKey::from_bytes(&[3u8; 32]);
        let params = ChatRoomParametersV1 {
            owner: owner.verifying_key(),
        };
        let held = Configuration {
            owner_member_id: owner.verifying_key().into(),
            ..Configuration::default()
        };
        let after_field = held_after_edit(
            &held,
            |c| {
                c.max_message_size = 1234;
                Ok(())
            },
            &params,
        )
        .unwrap()
        .unwrap();
        let after_both = held_after_edit(
            &after_field,
            |c| {
                apply_admission(c, true);
                Ok(())
            },
            &params,
        )
        .unwrap()
        .unwrap();
        assert_eq!(after_both.max_message_size, 1234);
        assert!(after_both.public_admission.is_some());
        assert_eq!(after_both.max_user_bans, 100);
        assert_eq!(
            after_both.configuration_version,
            held.configuration_version + 2
        );
    }

    #[test]
    fn the_open_gate_logic_offers_no_way_to_open_but_can_still_close() {
        // Feature off: no create checkbox, no control for a closed room...
        assert!(!show_create_control(false));
        assert!(!show_edit_control(&PrivacyMode::Public, true, false, false));
        // ...but an open room keeps its control, so it can be closed.
        assert!(show_edit_control(&PrivacyMode::Public, true, true, false));
        assert!(show_create_control(true));
    }

    #[test]
    fn opening_raises_max_user_bans_to_100_and_never_lowers() {
        let mut c = Configuration::default();
        assert!(c.max_user_bans < 100);
        c.max_user_bans = 40;
        assert_eq!(with_admission(c.clone(), true).max_user_bans, 100);
        c.max_user_bans = 250;
        assert_eq!(with_admission(c.clone(), true).max_user_bans, 250);
        c.max_user_bans = 40;
        assert_eq!(with_admission(c, false).max_user_bans, 40);
    }
}
