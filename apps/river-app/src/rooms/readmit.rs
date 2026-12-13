//! Rejoining an open (proof-of-work) room the room pruned you from, as the web UI does
//! (`ui/src/public_join.rs`: `readmit_note`, `start_readmit`) and riverctl does
//! (`cli/src/admission.rs`: `attachment_for_send`, `room join --pow`).
//!
//! An open room keeps a limited number of newcomers (provisional members) and their newest
//! messages; a newcomer whose messages newer activity pushed out loses their entry with them.
//! Their next message rejoins:
//! - with the entry this app last saw the room hold for them (or one it solved), re-attached to
//!   the message, when the room's current policy still accepts it;
//! - otherwise with a fresh proof of work for the same key, solved here off the UI thread with
//!   visible progress, and cancellable;
//! - not at all when the room has no free spot (`RoomFull`), the key is banned, another key holds
//!   its id (`Shadowed`), or the room stopped admitting this way: each said in the web UI's words.
//!
//! Every decision is river-core's (`admission_status`, `check_admission`, `PowSolver`): this
//! module only maps it to what the app does and says. The entry this app holds is the signed,
//! public record the room itself held (or would hold), kept in memory only, as the web UI keeps
//! its proofs; after a restart a proof is solved again, with the same key.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};

use ed25519_dalek::{SigningKey, VerifyingKey};
use river_core::room_state::admission::{
    AdmissionRequirements, AdmissionStatus, NeedsAdmissionReason, PowRequirement, PowSolver,
    PowStep, admission_status, check_admission,
};
use river_core::room_state::provisional::AuthorizedProvisionalMember;
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1};

use super::outbox::{Blocked, participation};
use super::room::LiveRoom;

/// An entry this app holds for the user in a room, and the difficulty the room asked for when
/// it was made or seen (to tell a raised difficulty from other policy changes, as the web UI's
/// `difficulty_raised`).
pub(super) type Held = (AuthorizedProvisionalMember, Option<u8>);

/// What sending a message needs before it can go out.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Readmit {
    /// Nothing: the user is the owner, listed, held by the room, or not a pruned open member.
    NotNeeded,
    /// Re-attach this entry: it still passes the room's policy and the room would keep it.
    Attach(Box<AuthorizedProvisionalMember>),
    /// A fresh proof of work for this requirement. `policy_changed`: an entry is held but the
    /// room's policy no longer accepts it.
    Solve {
        req: PowRequirement,
        policy_changed: bool,
    },
    /// The room will not take the user back this way now.
    Refused(Refusal),
}

/// Why the room will not take a pruned newcomer back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// The open-member slots are held by newer messages: solving again will not help.
    RoomFull,
    Banned,
    /// Another key holds this key's member id in the room.
    Shadowed,
    /// The room no longer admits by proof of work.
    NotOpen,
}

impl Refusal {
    /// The web UI's words (`JoinFailure::message`).
    pub(super) fn text(self) -> &'static str {
        match self {
            Refusal::RoomFull => {
                "This room has no free spot for a new person right now. Try again later, or ask \
                 a member for an invitation."
            }
            Refusal::Banned => "You are banned from this room.",
            Refusal::Shadowed => {
                "This room already has someone with the same identity as you, so trying again \
                 will not help. Ask a member for an invitation."
            }
            Refusal::NotOpen => {
                "This room no longer admits new members this way. Ask a member for an invitation."
            }
        }
    }

    /// Whether nothing the user does here can change it (the composer is blocked with it).
    /// A full room frees up as newer messages age out, so a send is still offered.
    pub(super) fn blocks(self) -> bool {
        !matches!(self, Refusal::RoomFull)
    }
}

/// The entry to try for the user in `room`: the first of `candidates` (newest first) whose key
/// is the room's identity and that the room's current policy accepts, else the first whose key
/// is (so a policy change is reported as one).
pub(super) fn pick<'a>(
    room: &LiveRoom,
    candidates: impl IntoIterator<Item = &'a Held>,
) -> Option<&'a Held> {
    let vk = room.stored.self_verifying_key()?;
    let params = room.params();
    let mine: Vec<&Held> = candidates
        .into_iter()
        .filter(|(e, _)| e.provisional.member_vk == vk)
        .collect();
    mine.iter()
        .copied()
        .find(|(e, _)| check_admission(&room.stored.room_state, &params, e).is_ok())
        .or_else(|| mine.first().copied())
}

/// What a message stamped `send_time` needs in `room`, given the entry held for the user.
/// Only a pruned open member ([`Blocked::Pruned`]) is ever asked for anything.
pub(super) fn decide(
    room: &LiveRoom,
    stored: Option<&AuthorizedProvisionalMember>,
    send_time: SystemTime,
) -> Readmit {
    if !matches!(participation(room), Err(Blocked::Pruned { .. })) {
        return Readmit::NotNeeded;
    }
    let Some(vk) = room.stored.self_verifying_key() else {
        return Readmit::NotNeeded;
    };
    let params = ChatRoomParametersV1 {
        owner: room.stored.owner_vk,
    };
    match admission_status(&room.stored.room_state, &params, &vk, stored, send_time) {
        AdmissionStatus::Owner | AdmissionStatus::Member | AdmissionStatus::Provisional => {
            Readmit::NotNeeded
        }
        AdmissionStatus::Banned => Readmit::Refused(Refusal::Banned),
        AdmissionStatus::NeedsAdmission {
            reason,
            requirements,
        } => match reason {
            NeedsAdmissionReason::Pruned => match stored {
                Some(e) => Readmit::Attach(Box::new(e.clone())),
                // river-core gives `Pruned` only for a stored entry; refuse rather than
                // send without one if that ever changes.
                None => {
                    debug_assert!(false, "admission_status gave Pruned with no stored entry");
                    Readmit::Refused(Refusal::NotOpen)
                }
            },
            NeedsAdmissionReason::RoomFull => Readmit::Refused(Refusal::RoomFull),
            NeedsAdmissionReason::Shadowed => Readmit::Refused(Refusal::Shadowed),
            NeedsAdmissionReason::NeverAdmitted | NeedsAdmissionReason::PolicyChanged(_) => {
                match requirements {
                    AdmissionRequirements::Open { pow: Some(req), .. } => Readmit::Solve {
                        req,
                        policy_changed: matches!(reason, NeedsAdmissionReason::PolicyChanged(_)),
                    },
                    _ => Readmit::Refused(Refusal::NotOpen),
                }
            }
        },
    }
}

/// The difficulty `room`'s policy asks for now.
pub(super) fn policy_bits(room: &LiveRoom) -> Option<u8> {
    policy_bits_of(&room.stored.room_state)
}

/// The difficulty `state`'s policy asks for.
pub(super) fn policy_bits_of(state: &ChatRoomStateV1) -> Option<u8> {
    state
        .configuration
        .configuration
        .public_admission
        .as_ref()?
        .pow
        .as_ref()
        .map(|p| p.difficulty_bits)
}

/// What the composer says before the first message of a room joined from its link: the web UI's
/// `composer_note` for a room that admits by proof of work, less its "You're reading this
/// room." lead, which only the viewer's reader needs (pinned by
/// `the_first_message_wording_is_the_web_uis`). The web UI's `readmit_note` says the rejoin
/// wording for such a room stored here: nothing in the room tells it from a pruned newcomer.
pub(crate) const FIRST_MESSAGE_JOINS: &str = "Your first message joins you.";

/// Whether the user's next message in `room` is their first, which joins them, rather than a
/// rejoin: nothing shows they were ever in the room ([`Blocked::Pruned`]'s `never_joined`), and
/// the room has not refused them. Read from the room alone, so it holds through a proof solved
/// and waiting for the room to take it, a cancelled send, and a restart.
pub(super) fn first_join(room: &LiveRoom, decided: &Readmit) -> bool {
    !matches!(decided, Readmit::NotNeeded | Readmit::Refused(_))
        && participation(room) == Err(Blocked::Pruned { never_joined: true })
}

const PUSHED_OUT: &str = "The room keeps a limited number of newcomers and their recent messages, \
     and newer activity pushed yours out.";

/// What to tell a pruned newcomer, and what their next message does: the web UI's
/// `readmit_note`. `None` when the user is not a pruned open member.
/// `decided` is what [`decide`] said for them. For a first message ([`first_join`]), the web
/// UI's `composer_note` for a room that admits by proof of work.
pub(super) fn note(room: &LiveRoom, stored: Option<&Held>, decided: &Readmit) -> Option<String> {
    Some(match decided {
        Readmit::NotNeeded => return None,
        _ if first_join(room, decided) => FIRST_MESSAGE_JOINS.to_owned(),
        Readmit::Attach(_) => format!("{PUSHED_OUT} Your next message rejoins."),
        Readmit::Solve {
            policy_changed: true,
            ..
        } if matches!(
            (policy_bits(room), stored.and_then(|(_, b)| *b)),
            (Some(now), Some(then)) if now > then
        ) =>
        {
            "Room security was raised. Your next message rejoins after a short proof of work."
                .to_owned()
        }
        Readmit::Solve { .. } => {
            format!("{PUSHED_OUT} Your next message rejoins after a short proof of work.")
        }
        Readmit::Refused(r) => (*r).text().to_owned(),
    })
}

/// The proof of work could not start: for a rejoin, and for a first message ([`first_join`]).
pub(super) const NOT_STARTED: &str =
    "This computer could not start the proof of work that rejoins the room. Try again.";
pub(super) const NOT_STARTED_FIRST: &str =
    "This computer could not start the proof of work that joins the room. Try again.";

/// Nonces each solver thread tries between two looks at whether it was cancelled.
const SLICE: u64 = 4_096;

/// How often a paused solver thread looks at whether it may go on or was cancelled.
const PAUSED_LOOK: std::time::Duration = std::time::Duration::from_millis(50);

/// A proof-of-work search for one room, on threads of its own (one per core but one, so the
/// window and the connection keep a core). Cancelled when dropped.
pub(super) struct Solve {
    owner_vk: VerifyingKey,
    sk: SigningKey,
    req: PowRequirement,
    stop: Arc<AtomicBool>,
    tried: Arc<AtomicU64>,
    /// How many of its threads are still running (read by tests).
    #[cfg_attr(not(test), allow(dead_code))]
    alive: Arc<AtomicUsize>,
    found: Receiver<u64>,
    /// When progress was last reported as a change to what shows.
    pub(super) shown_at: Instant,
}

impl std::fmt::Debug for Solve {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Solve")
            .field("req", &self.req)
            .finish_non_exhaustive()
    }
}

impl Solve {
    /// Start solving `req` for `sk` in `owner_vk`'s room, or say why it could not start.
    pub(super) fn start(
        owner_vk: VerifyingKey,
        sk: SigningKey,
        req: PowRequirement,
        paused: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get().saturating_sub(1))
            .max(1);
        let stop = Arc::new(AtomicBool::new(false));
        let tried = Arc::new(AtomicU64::new(0));
        let alive = Arc::new(AtomicUsize::new(0));
        let (tx, found) = mpsc::channel();
        let member_vk = sk.verifying_key();
        let mut started = 0;
        for i in 0..threads {
            let (stop, tried, tx) = (stop.clone(), tried.clone(), tx.clone());
            let paused = paused.clone();
            let running = Running::new(alive.clone());
            let mut solver = PowSolver::new(&owner_vk, &member_vk, &req, req.difficulty_bits)
                .with_partition(i as u64, threads as u64);
            let spawned = std::thread::Builder::new()
                .name("river-pow".into())
                .spawn(move || {
                    let _running = running;
                    while !stop.load(Ordering::Relaxed) {
                        if paused.load(Ordering::Relaxed) {
                            std::thread::sleep(PAUSED_LOOK);
                            continue;
                        }
                        match solver.step(SLICE) {
                            PowStep::Found { nonce, .. } => {
                                stop.store(true, Ordering::Relaxed);
                                let _ = tx.send(nonce);
                                return;
                            }
                            PowStep::Progress { .. } => {
                                tried.fetch_add(SLICE, Ordering::Relaxed);
                            }
                        }
                    }
                });
            match spawned {
                Ok(_) => started += 1,
                Err(e) => crate::diag!(
                    "River: a proof-of-work thread did not start: {}",
                    crate::diag::scrub(&e)
                ),
            }
        }
        if started == 0 {
            return Err(NOT_STARTED.into());
        }
        Ok(Solve {
            owner_vk,
            sk,
            req,
            stop,
            tried,
            alive,
            found,
            shown_at: Instant::now(),
        })
    }

    /// Whether this search is for `req` with `vk`: a new epoch or difficulty, or a new identity,
    /// needs a new search.
    pub(super) fn is_for(&self, req: &PowRequirement, vk: &VerifyingKey) -> bool {
        self.req.epoch == req.epoch
            && self.req.difficulty_bits == req.difficulty_bits
            && self.sk.verifying_key() == *vk
    }

    /// The entry, once a nonce is found: signed by the member's own key over the room's
    /// signing bytes (river-core's `AuthorizedProvisionalMember::new`).
    pub(super) fn poll(&self) -> Option<Held> {
        let nonce = self.found.try_recv().ok()?;
        Some(self.entry(nonce))
    }

    fn entry(&self, nonce: u64) -> Held {
        let solver = PowSolver::new(
            &self.owner_vk,
            &self.sk.verifying_key(),
            &self.req,
            self.req.difficulty_bits,
        );
        (
            AuthorizedProvisionalMember::new(&self.owner_vk, solver.member(nonce), &self.sk),
            Some(self.req.difficulty_bits),
        )
    }

    /// How far along, in percent of the hashes expected (held below 100: a search can take
    /// longer than expected).
    pub(super) fn progress(&self) -> u8 {
        let tried = self.tried.load(Ordering::Relaxed) as f64;
        (100.0 * tried / self.req.expected_hashes.max(1.0)).min(99.0) as u8
    }

    /// Whether progress is worth showing again (at most twice a second).
    pub(super) fn due_to_show(&mut self, now: Instant) -> bool {
        if now.duration_since(self.shown_at) >= Duration::from_millis(500) {
            self.shown_at = now;
            true
        } else {
            false
        }
    }
}

/// One running solver thread, counted in `Solve::alive` until it ends (or never starts).
struct Running(Arc<AtomicUsize>);

impl Running {
    fn new(alive: Arc<AtomicUsize>) -> Self {
        alive.fetch_add(1, Ordering::SeqCst);
        Running(alive)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Solve {
    /// How many of its threads are still running (tests: a dropped search must end them).
    #[cfg(test)]
    pub(super) fn threads(&self) -> Arc<AtomicUsize> {
        self.alive.clone()
    }

    /// How many nonces its threads have tried (tests).
    #[cfg(test)]
    pub(super) fn tried(&self) -> u64 {
        self.tried.load(Ordering::Relaxed)
    }
}

impl Drop for Solve {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod wording_tests {
    use super::*;

    /// The web UI's source, with Rust's `\` line continuations joined, as its strings read.
    fn web_ui_text() -> String {
        joined(include_str!("../../../../ui/src/public_join.rs"))
    }

    /// `src` with its `\` line continuations joined. Line ends are made `\n` first: a Windows
    /// checkout has `\r\n`, which would leave every continuation unjoined.
    fn joined(src: &str) -> String {
        let src = src.replace("\r\n", "\n").replace('\r', "\n");
        let mut out = String::new();
        let mut rest = src.as_str();
        while let Some(i) = rest.find("\\\n") {
            out.push_str(&rest[..i]);
            rest = rest[i + 2..].trim_start();
        }
        out.push_str(rest);
        out
    }

    /// The composer's words before a first message are the web UI's for a visitor.
    #[test]
    fn the_first_message_wording_is_the_web_uis() {
        let web = include_str!("../../../../ui/src/public_room.rs");
        // The whole quoted sentence, so a comment cannot satisfy it.
        assert!(web.contains(&format!(
            "\"You're reading this room. {FIRST_MESSAGE_JOINS}\""
        )));
    }

    /// The same source with Windows line ends reads the same.
    #[test]
    fn the_web_ui_wording_reads_the_same_from_a_windows_checkout() {
        let src = include_str!("../../../../ui/src/public_join.rs").replace("\r\n", "\n");
        assert_eq!(joined(&src.replace('\n', "\r\n")), joined(&src));
    }

    /// Every rejoin note and refusal this app shows is word for word one the web UI shows
    /// (`readmit_note`, `JoinFailure::message`), so the two cannot drift apart unnoticed.
    #[test]
    fn the_rejoin_wording_is_the_web_uis() {
        let web = web_ui_text();
        let ours = [
            format!("{PUSHED_OUT} Your next message rejoins."),
            "Room security was raised. Your next message rejoins after a short proof of work."
                .to_owned(),
            format!("{PUSHED_OUT} Your next message rejoins after a short proof of work."),
            Refusal::RoomFull.text().to_owned(),
            Refusal::Banned.text().to_owned(),
            Refusal::Shadowed.text().to_owned(),
            Refusal::NotOpen.text().to_owned(),
        ];
        for text in ours {
            assert!(web.contains(&text), "not in ui/src/public_join.rs: {text}");
        }
    }
}
