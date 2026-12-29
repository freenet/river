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

/// Shown under or beside the "List in Discover" toggle.
pub const LIST_IN_DISCOVER_NOTE: &str =
    "Once enabled, sharing the room link in River Lobby or another listed room lets Atlas pick it up.";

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
pub const TURN_OFF_CONFIRMATION: &str =
    "Turning this off removes the newcomers (people who joined without an invitation and \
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

/// Whether this build lets an owner OPEN admission (the create-room checkbox,
/// and turning the policy on in room details). On in published builds through the
/// `open-admission-ui` default feature in `ui/Cargo.toml`. Closing an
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

/// How many bits "Make joining harder" adds (each bit doubles the work).
pub const DIFFICULTY_STEP_BITS: u8 = 2;

/// The highest difficulty the UI sets. The contract allows 32 (riverctl too), but
/// a browser solves a proof by hashing. Measured on a phone proxy
/// (`pow-difficulty.md`): about 42 s median at 24 bits, ~11 minutes at 28, and a
/// real phone can be slower. Past this an honest newcomer on a phone is locked
/// out while a GPU still solves it in a blink; what stops a raid is the NEW
/// EPOCH (see [`new_round`]), not more bits.
pub const MAX_JOIN_DIFFICULTY_BITS: u8 = 24;

/// Median seconds to solve `bits` of proof of work on the measured phone proxy
/// (6x CPU throttle, the UI's solver loop): 2.6 s at 20 bits, doubling per bit.
pub fn phone_median_seconds(bits: u8) -> f64 {
    2.6 * 2f64.powi(bits as i32 - 20)
}

/// A rough figure for the confirmation text: how long a phone takes. Exact
/// figures stop where they stop being believable (a hidden tab freezes, a phone
/// can be several times slower than the proxy), and nothing past the ceiling is
/// given a number.
pub fn phone_wait_phrase(bits: u8) -> String {
    let secs = phone_median_seconds(bits);
    if bits > MAX_JOIN_DIFFICULTY_BITS {
        "can take a long time on phones".to_string()
    } else if secs < 10.0 {
        format!(
            "about {} seconds on a phone, and longer on a slow one",
            secs.round().max(1.0)
        )
    } else if secs < 30.0 {
        format!(
            "about {} seconds on a phone, and longer on a slow one",
            (secs / 5.0).round() * 5.0
        )
    } else {
        "usually under a minute on a phone, sometimes a few minutes".to_string()
    }
}

/// The difficulty "Make joining harder" would set from `current`, `None` when
/// `current` is already at (or above) the top.
pub fn harder_bits(current: u8) -> Option<u8> {
    (current < MAX_JOIN_DIFFICULTY_BITS)
        .then(|| (current + DIFFICULTY_STEP_BITS).min(MAX_JOIN_DIFFICULTY_BITS))
}

/// The room's policy was removed (the room was closed) or has no proof of work,
/// so there is nothing to change.
pub const NOT_OPEN: &str = "This room is no longer open to anyone, so there is nothing to change.";
/// Joining was already at least as hard as asked (made harder elsewhere meanwhile).
pub const ALREADY_THERE: &str = "Joining is already at least that hard, so nothing was changed.";
/// Joining was already at the default or easier.
pub const ALREADY_EASY: &str =
    "Joining is already at the default difficulty or easier, so nothing was changed.";

fn pow_of(
    config: &mut Configuration,
) -> Result<&mut river_core::room_state::provisional::PowPolicy, &'static str> {
    config
        .public_admission
        .as_mut()
        .and_then(|p| p.pow.as_mut())
        .ok_or(NOT_OPEN)
}

fn fresh_epoch(held: u32, mut next_epoch: impl FnMut() -> u32) -> u32 {
    let mut epoch = next_epoch();
    while epoch == held {
        epoch = next_epoch();
    }
    epoch
}

/// Make joining harder: `to` bits (never above the ceiling) and a NEW epoch, so a
/// proof made earlier (stockpiled ahead of a raid) no longer counts. Every other
/// setting is kept. Refuses when the room has no open policy (closed meanwhile);
/// when it is already at least `to` (another device got there first) nothing
/// changes and [`ALREADY_THERE`] says so, which callers treat as done, so a retry
/// cannot step it up a second time. The epoch is drawn until it differs from the
/// held one.
pub fn make_harder_to(
    config: &mut Configuration,
    to: u8,
    next_epoch: impl FnMut() -> u32,
) -> Result<(), &'static str> {
    let pow = pow_of(config)?;
    let to = to.min(MAX_JOIN_DIFFICULTY_BITS);
    if pow.difficulty_bits >= to {
        return Err(ALREADY_THERE);
    }
    pow.epoch = fresh_epoch(pow.epoch, next_epoch);
    pow.difficulty_bits = to;
    Ok(())
}

/// A new puzzle round: a new epoch with the difficulty as it is. It is what
/// stops stockpiled proofs, whatever the difficulty, so it is offered whenever the
/// room is open, at or above the ceiling too (riverctl can set up to 32).
pub fn new_round(
    config: &mut Configuration,
    next_epoch: impl FnMut() -> u32,
) -> Result<(), &'static str> {
    let pow = pow_of(config)?;
    pow.epoch = fresh_epoch(pow.epoch, next_epoch);
    Ok(())
}

/// Make joining easier again: down to `floor` bits (the UI passes riverctl's
/// default). The epoch stays: nothing needs invalidating, and entries made at more
/// bits still satisfy fewer. At or below `floor` nothing changes
/// ([`ALREADY_EASY`]).
pub fn make_easier_to(config: &mut Configuration, floor: u8) -> Result<(), &'static str> {
    let pow = pow_of(config)?;
    if pow.difficulty_bits <= floor {
        return Err(ALREADY_EASY);
    }
    pow.difficulty_bits = floor;
    Ok(())
}

/// Whether the raid control ("Make joining harder") is offered in the
/// room-details modal: a Public room that HAS an open policy, to an owner whose
/// device can sign. Deliberately not behind the build switch: like closing, it
/// is a defensive control for a room that is already open.
pub fn show_harder_control(privacy: &PrivacyMode, can_edit: bool, has_policy: bool) -> bool {
    can_edit && *privacy == PrivacyMode::Public && has_policy
}

/// Whether the create-room checkbox is offered.
pub fn show_create_control(enabled: bool) -> bool {
    enabled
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

/// Whether "Anyone can join" is offered in the room-details modal: only for a
/// Public room, only to an owner whose device can sign, and (when the room has
/// no policy yet) only in a build that allows opening. A room that already has
/// a policy always gets it, so it can be closed.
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

    fn open_config(bits: u8, epoch: u32) -> Configuration {
        let mut c = Configuration::default();
        let mut p = default_policy(c.max_recent_messages, epoch);
        p.pow.as_mut().unwrap().difficulty_bits = bits;
        c.public_admission = Some(p);
        c
    }

    fn pow(c: &Configuration) -> (u8, u32) {
        let p = c.public_admission.as_ref().unwrap().pow.as_ref().unwrap();
        (p.difficulty_bits, p.epoch)
    }

    #[test]
    fn making_joining_harder_sets_the_target_bits_and_draws_a_new_epoch() {
        let mut c = open_config(20, 7);
        let before = c.clone();
        let mut draws = vec![7, 7, 9].into_iter(); // the first two repeat the held epoch
        assert_eq!(make_harder_to(&mut c, 22, || draws.next().unwrap()), Ok(()));
        assert_eq!(pow(&c), (22, 9), "the target bits, an epoch that differs");
        // Every other setting is as it was.
        let (mut a, mut b) = (before, c);
        a.public_admission.as_mut().unwrap().pow = None;
        b.public_admission.as_mut().unwrap().pow = None;
        assert_eq!(a, b);
    }

    #[test]
    fn making_joining_harder_stops_at_the_ceiling() {
        assert_eq!(harder_bits(20), Some(22));
        assert_eq!(harder_bits(22), Some(24));
        assert_eq!(harder_bits(23), Some(24)); // never past the ceiling
        assert_eq!(harder_bits(24), None);
        assert_eq!(harder_bits(32), None);
        assert_eq!(
            MAX_JOIN_DIFFICULTY_BITS, 24,
            "28 locks phones out (~11 min median)"
        );
        // A target above the ceiling is clamped to it.
        let mut c = open_config(20, 1);
        assert_eq!(make_harder_to(&mut c, 30, || 2), Ok(()));
        assert_eq!(pow(&c).0, 24);
        // At the ceiling, or above it (riverctl sets up to 32), nothing changes.
        for bits in [24, 28, 32] {
            let mut c = open_config(bits, 1);
            let before = c.clone();
            assert_eq!(make_harder_to(&mut c, 24, || 2), Err(ALREADY_THERE));
            assert_eq!(
                c, before,
                "{bits} bits: nothing changes, the epoch included"
            );
        }
    }

    /// Another device made it harder first: this edit does not step it up again.
    #[test]
    fn a_room_already_at_least_as_hard_is_left_alone() {
        let mut c = open_config(22, 5);
        let before = c.clone();
        assert_eq!(make_harder_to(&mut c, 22, || 9), Err(ALREADY_THERE));
        assert_eq!(make_harder_to(&mut c, 20, || 9), Err(ALREADY_THERE));
        assert_eq!(c, before);
    }

    #[test]
    fn a_new_round_changes_only_the_epoch_at_any_difficulty() {
        for bits in [20, 24, 29, 32] {
            let mut c = open_config(bits, 3);
            let before = c.clone();
            let mut draws = vec![3, 4].into_iter();
            assert_eq!(new_round(&mut c, || draws.next().unwrap()), Ok(()));
            assert_eq!(pow(&c), (bits, 4), "{bits} bits kept, the epoch replaced");
            let (mut a, mut b) = (before, c);
            a.public_admission.as_mut().unwrap().pow = None;
            b.public_admission.as_mut().unwrap().pow = None;
            assert_eq!(a, b);
        }
    }

    /// The room was closed while the edit waited: it refuses, and changes nothing.
    #[test]
    fn a_closed_room_cannot_be_changed_by_any_raid_edit() {
        let mut closed = Configuration::default();
        assert_eq!(make_harder_to(&mut closed, 22, || 5), Err(NOT_OPEN));
        assert_eq!(new_round(&mut closed, || 5), Err(NOT_OPEN));
        assert_eq!(
            make_easier_to(&mut closed, DEFAULT_DIFFICULTY_BITS),
            Err(NOT_OPEN)
        );
        assert!(closed.public_admission.is_none());
        // An open policy with no proof of work admits nobody: nothing to tune.
        let mut no_pow = open_config(20, 1);
        no_pow.public_admission.as_mut().unwrap().pow = None;
        assert_eq!(make_harder_to(&mut no_pow, 22, || 5), Err(NOT_OPEN));
    }

    #[test]
    fn making_joining_easier_goes_to_the_floor_and_keeps_the_epoch() {
        let mut c = open_config(24, 11);
        assert_eq!(make_easier_to(&mut c, DEFAULT_DIFFICULTY_BITS), Ok(()));
        assert_eq!(pow(&c), (DEFAULT_DIFFICULTY_BITS, 11));
        assert_eq!(
            make_easier_to(&mut c, DEFAULT_DIFFICULTY_BITS),
            Err(ALREADY_EASY)
        );
        let mut below = open_config(10, 3);
        assert_eq!(
            make_easier_to(&mut below, DEFAULT_DIFFICULTY_BITS),
            Err(ALREADY_EASY)
        );
        assert_eq!(pow(&below), (10, 3));
    }

    #[test]
    fn the_phone_wait_follows_the_measurements() {
        // pow-difficulty.md, phone proxy: 2.6 s median at 20 bits, 42 s at 24.
        assert!((phone_median_seconds(20) - 2.6).abs() < 0.01);
        assert!((phone_median_seconds(24) - 41.6).abs() < 0.1);
        assert_eq!(
            phone_wait_phrase(20),
            "about 3 seconds on a phone, and longer on a slow one"
        );
        assert_eq!(
            phone_wait_phrase(22),
            "about 10 seconds on a phone, and longer on a slow one"
        );
        assert_eq!(
            phone_wait_phrase(24),
            "usually under a minute on a phone, sometimes a few minutes"
        );
        // Past the ceiling there is no figure, however large the exponent.
        for bits in [25, 28, 32] {
            assert_eq!(phone_wait_phrase(bits), "can take a long time on phones");
        }
    }

    #[test]
    fn the_raid_control_is_for_open_public_rooms_the_owner_can_sign_for() {
        assert!(show_harder_control(&PrivacyMode::Public, true, true));
        assert!(
            !show_harder_control(&PrivacyMode::Public, true, false),
            "closed"
        );
        assert!(
            !show_harder_control(&PrivacyMode::Private, true, true),
            "private"
        );
        assert!(
            !show_harder_control(&PrivacyMode::Public, false, true),
            "not the owner"
        );
    }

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

    // The gated-off shape (`--no-default-features`, which CI and `cargo make test-ui`
    // run) must not offer a way to open admission; compiled out when the feature is on.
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

    /// Published builds must have the feature: it is in `ui/Cargo.toml`'s `default`,
    /// and no task that builds a release bundle turns default features off (a
    /// `--no-default-features` in `Makefile.toml` would silently launch without it).
    #[test]
    fn the_release_defaults_turn_the_feature_on() {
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
        assert!(default.contains("\"open-admission-ui\""), "{default}");
        let makefile = include_str!("../../../Makefile.toml");
        // The publish build takes its features from the base `UI_FEATURES`; it must
        // stay empty, so the default feature is what turns the control on.
        assert!(
            makefile.lines().any(|l| l.trim() == "UI_FEATURES = \"\""),
            "the base UI_FEATURES in Makefile.toml is no longer empty"
        );
        // No build may drop the defaults, in the Makefile, scripts or workflows.
        // `cargo test` lines and lines marked `gated-off` are exempt: they build
        // the gated-off shape on purpose.
        for (name, text) in [
            ("Makefile.toml", makefile),
            (
                "build.yml",
                include_str!("../../../.github/workflows/build.yml"),
            ),
            (
                "serve-playwright-ui.sh",
                include_str!("../../../scripts/serve-playwright-ui.sh"),
            ),
            (
                "check-release-bundle-open-admission.sh",
                include_str!("../../../scripts/check-release-bundle-open-admission.sh"),
            ),
            (
                "publish-readback.sh",
                include_str!("../../../scripts/publish-readback.sh"),
            ),
            (
                "local-republish.sh",
                include_str!("../../../scripts/local-republish.sh"),
            ),
        ] {
            if let Some(line) = text.lines().find(|l| {
                l.contains("no-default-features")
                    && !l.trim_start().starts_with('#')
                    && !l.trim_start().starts_with("cargo test")
                    && !l.contains("gated-off")
            }) {
                panic!("{name} drops the default features: `{line}`");
            }
        }
        // Positive control: the feature exists, so the pins above scan something real.
        assert!(cargo.contains("open-admission-ui = []"));
        assert!(
            makefile
                .lines()
                .filter(|l| l.contains("UI_FEATURES ="))
                .count()
                >= 2,
            "the scan saw the UI_FEATURES lines"
        );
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

    /// The raid control renders through `show_harder_control` with the room's own
    /// policy and the owner gate, and never mentions the build switch: it must
    /// stay available in a release build, for a room that is already open.
    #[test]
    fn the_raid_control_is_gated_on_an_open_room_and_the_owner_only() {
        let edit: String =
            crate::util::strip_comments(include_str!("../components/room_list/edit_room_modal.rs"))
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
        let call = "show_harder_control(&config.privacy_mode,*user_can_edit.read(),config.public_admission.is_some(),){MakeJoiningHarderField";
        // Exactly the owner gate and the room's own policy: a build-switch term
        // added to the condition would no longer match.
        assert!(edit.contains(call), "the control's gate changed");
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

    #[test]
    fn list_in_discover_note_and_listed_controls() {
        assert!(!LIST_IN_DISCOVER_NOTE.contains('\u{2014}'), "no em-dashes");
        assert!(LIST_IN_DISCOVER_NOTE.contains("River Lobby"));
        assert!(LIST_IN_DISCOVER_NOTE.contains("Atlas"));

        // Closed or private: show_listed_control is false and apply_listed is a no-op.
        assert!(!show_listed_control(&PrivacyMode::Public, true, false));
        assert!(!show_listed_control(&PrivacyMode::Private, true, true));
        assert!(!show_listed_control(&PrivacyMode::Public, false, true));
        assert!(show_listed_control(&PrivacyMode::Public, true, true));

        let mut closed = Configuration::default();
        apply_listed(&mut closed, true);
        assert!(closed.public_admission.is_none());

        let mut open = with_admission(Configuration::default(), true);
        assert!(!open.public_admission.as_ref().unwrap().listed);
        apply_listed(&mut open, true);
        assert!(open.public_admission.as_ref().unwrap().listed);
        apply_listed(&mut open, false);
        assert!(!open.public_admission.as_ref().unwrap().listed);
    }
}
