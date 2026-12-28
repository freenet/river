//! Randomized fork-merge closure test for freenet/river#423 ("divergent states
//! permanently reject each other's deltas").
//!
//! Two peers start from a common room state and diverge by applying
//! independent, individually valid operation sequences through the REAL
//! `apply_delta` path: joins, messages, member-info/deputy updates, owner
//! configuration changes, owner/member bans, and inactivity pruning driven by
//! a small message cap. Then they gossip their full states to each other.
//!
//! The law checked is closure over time: two VALID states must reach a common
//! state. A merge `Err` leaves a peer on its own state, so if it recurs on
//! every exchange the peers never converge. That permanent fork is #423.
//!
//! The deterministic, minimised cases live in `mutual_rejection_test.rs`.
//!
//! Run it with `--features pq-kem-randomized`, as CI does. Without the
//! feature the post-quantum mode (`RichPq`: KEM keys, key wraps, v2 blobs)
//! is compiled out and a plain `cargo test -p river-core` runs a weaker
//! suite that still passes.

use ed25519_dalek::SigningKey;
use freenet_scaffold::ComposableState;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use river_core::room_state::ban::{AuthorizedUserBan, UserBan};
use river_core::room_state::configuration::{AuthorizedConfigurationV1, Configuration};
use river_core::room_state::member::{AuthorizedMember, Member, MemberId, MembersDelta};
use river_core::room_state::member_info::{AuthorizedMemberInfo, MemberInfo};
use river_core::room_state::message::{AuthorizedMessageV1, MessageV1, RoomMessageBody};
use river_core::room_state::{ChatRoomParametersV1, ChatRoomStateV1, ChatRoomStateV1Delta};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::{Duration, SystemTime};

thread_local! {
    /// Idempotence violations seen by `apply` / `merge` since the last drain.
    static NOT_IDEMPOTENT: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    /// Apply and merge outputs checked against the contract's whole-state
    /// rule (`validate_whole_state`: cleanup must leave the encoded bytes
    /// unchanged), and how many of them it would refuse.
    static FIXPOINT_CHECKS: Cell<usize> = const { Cell::new(0) };
    static FIXPOINT_REFUSED: Cell<usize> = const { Cell::new(0) };
    /// Most cleanup passes any apply's or merge's own cleanup ran. Measured
    /// only under `--cfg river_cleanup_counters` (see `note_cleanup_passes`).
    static MAX_CLEANUP_PASSES_SEEN: Cell<usize> = const { Cell::new(0) };
}

/// Record the passes the cleanup that just finished ran. Under
/// `--cfg river_cleanup_counters` this reads the library's counter; CI runs
/// this test file that way too, so the bound check below is not skipped there.
fn note_cleanup_passes() {
    #[cfg(river_cleanup_counters)]
    {
        let passes = river_core::room_state::cleanup_counters::read().2;
        MAX_CLEANUP_PASSES_SEEN.with(|m| m.set(m.get().max(passes)));
    }
}

/// Reset the per-run counters (see [`assert_no_refusals`]).
fn reset_fixpoint_counters() {
    FIXPOINT_CHECKS.with(|c| c.set(0));
    FIXPOINT_REFUSED.with(|c| c.set(0));
    MAX_CLEANUP_PASSES_SEEN.with(|c| c.set(0));
    #[cfg(river_cleanup_counters)]
    river_core::room_state::cleanup_counters::reset();
}

/// The contract's `validate_state` refuses a state cleanup would still
/// change, so it would refuse its own output if an apply or merge ever
/// produced one. Assert none did, and (under the counters cfg) that no
/// cleanup reached `MAX_CLEANUP_PASSES` with its last pass still changing
/// the state.
fn assert_no_refusals(what: &str) {
    let checks = FIXPOINT_CHECKS.with(|c| c.get());
    let refused = FIXPOINT_REFUSED.with(|c| c.get());
    let max_passes = MAX_CLEANUP_PASSES_SEEN.with(|c| c.get());
    eprintln!(
        "{what}: {checks} apply/merge outputs checked, {refused} not a cleanup fixpoint; \
         most cleanup passes {max_passes} (0 = not measured) of {}",
        river_core::room_state::MAX_CLEANUP_PASSES
    );
    assert!(checks > 0, "{what}: no outputs were checked");
    assert_eq!(
        refused, 0,
        "{what}: validate_state would refuse merge outputs"
    );
    #[cfg(river_cleanup_counters)]
    {
        assert!(max_passes > 0, "{what}: the pass counter did not run");
        assert_eq!(
            river_core::room_state::cleanup_counters::bound_reached(),
            0,
            "{what}: a cleanup reached MAX_CLEANUP_PASSES without converging"
        );
    }
}

/// `post_apply_cleanup` must be a fixpoint on every state a peer can hold:
/// Freenet runs it a variable number of times, and full-state PUTs bypass it,
/// so `cleanup(S) != S` for a stored `S` diverges peers. Repeated gossip hides
/// a pass-1/pass-2 difference (the next merge runs cleanup again), which is
/// why this is checked after EVERY apply and merge rather than inferred from
/// convergence (#702 review round 5). The contract's `validate_state` now
/// refuses such a state too, so the same check counts what it would refuse.
fn check_idempotent(s: &ChatRoomStateV1, p: &ChatRoomParametersV1, what: &str) {
    note_cleanup_passes();
    let mut again = s.clone();
    let cleanup_ok = again.post_apply_cleanup(p).is_ok();
    FIXPOINT_CHECKS.with(|c| c.set(c.get() + 1));
    if !cleanup_ok || ser(&again) != ser(s) {
        FIXPOINT_REFUSED.with(|c| c.set(c.get() + 1));
        NOT_IDEMPOTENT.with(|v| v.borrow_mut().push(what.to_string()));
    }
    // A state an apply or merge produced is normalized, so merging it with
    // itself leaves it as it is (merge law `state_idempotence`).
    let mut merged = s.clone();
    if merged.merge(s, p, s).is_err() || ser(&merged) != ser(s) {
        NOT_IDEMPOTENT.with(|v| v.borrow_mut().push(format!("self-merge after {what}")));
    }
    #[cfg(feature = "pq-kem")]
    if let Some(e) = pq_rule_violation(s, p) {
        PQ_VIOLATIONS.with(|v| v.borrow_mut().push(format!("after {what}: {e}")));
    }
}

thread_local! {
    /// `Mode::RichPq`: states an apply or merge produced that break a rule
    /// of `RoomSecretsV1::normalize_pq` (see [`pq_rule_violation`]).
    #[cfg(feature = "pq-kem")]
    static PQ_VIOLATIONS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// The fork CI step sets `RIVER_EXPECT_PQ_TESTS=1`: without `pq-kem` the
/// post-quantum fork modes are compiled out and the step still passes.
#[test]
fn the_post_quantum_fork_modes_are_compiled_in_where_ci_expects_them() {
    if std::env::var("RIVER_EXPECT_PQ_TESTS").as_deref() == Ok("1") && !cfg!(feature = "pq-kem") {
        panic!("RIVER_EXPECT_PQ_TESTS=1 but river-core was built without pq-kem");
    }
}

/// The rules `normalize_pq` promises of every state an apply or merge
/// produces, checked on the state itself: the convergence laws cannot see a
/// rule both peers break the same way (a stale-key wrap both keep, a v1 blob
/// both keep beside its v2 blob). The first rule broken, if any.
#[cfg(feature = "pq-kem")]
fn pq_rule_violation(s: &ChatRoomStateV1, p: &ChatRoomParametersV1) -> Option<String> {
    use river_core::pq_wire::kem_public_key_digest;
    use std::collections::BTreeSet;
    let sec = &s.secrets;
    let owner_id: MemberId = p.owner.into();
    let current =
        |id: MemberId| id == owner_id || s.members.members.iter().any(|m| m.member.id() == id);
    let digest = |id: MemberId| {
        s.member_info
            .kem_public_key_of(id)
            .map(kem_public_key_digest)
    };
    let mut wrap_members = BTreeSet::new();
    for w in &sec.member_key_wraps {
        let id = w.wrap.member_id;
        if !current(id) || digest(id) != Some(w.wrap.recipient_key_digest) {
            return Some(format!("wrap for {id} not for its current key or member"));
        }
        if !wrap_members.insert(id) {
            return Some(format!("two wraps for {id}"));
        }
    }
    let versions: BTreeSet<u32> = sec.versions.iter().map(|v| v.record.version).collect();
    let mut v2 = BTreeSet::new();
    for b in &sec.encrypted_secrets_v2 {
        let (v, id) = (b.secret.secret_version, b.secret.member_id);
        if !current(id)
            || !versions.contains(&v)
            || digest(id) != Some(b.secret.recipient_key_digest)
        {
            return Some(format!(
                "v2 blob ({v}, {id}) not for a held version, member or key"
            ));
        }
        if !v2.insert((v, id)) {
            return Some(format!("two v2 blobs for ({v}, {id})"));
        }
    }
    sec.encrypted_secrets
        .iter()
        .map(|b| (b.secret.secret_version, b.secret.member_id))
        .find(|k| v2.contains(k))
        .map(|(v, id)| format!("v1 blob ({v}, {id}) kept beside its v2 blob"))
}

/// The [`pq_rule_violation`]s seen since the last drain.
fn drain_pq_violations() -> Vec<String> {
    #[cfg(feature = "pq-kem")]
    return PQ_VIOLATIONS.with(|v| std::mem::take(&mut *v.borrow_mut()));
    #[cfg(not(feature = "pq-kem"))]
    Vec::new()
}

fn drain_not_idempotent() -> Vec<String> {
    NOT_IDEMPOTENT.with(|v| std::mem::take(&mut *v.borrow_mut()))
}

/// What the generator produced and what the real `apply_delta` accepted, per
/// delta shape, plus merge rejections and how many runs ended holding ban
/// evidence. The floors asserted on these keep a test from passing because the
/// generator stopped producing (or the contract stopped accepting) a shape.
#[derive(Default, Debug)]
struct Stats {
    /// For pairs holding different records for an id: how many still differ
    /// after gossip in each field, outside the contested ids.
    contested_outside: std::collections::BTreeMap<String, usize>,
    produced: std::collections::BTreeMap<String, usize>,
    accepted: std::collections::BTreeMap<String, usize>,
    merge_rejections: usize,
    other_merge_rejections: usize,
    runs: usize,
    runs_with_evidence: usize,
    /// Runs whose two forks together hold more bans than either fork's
    /// `max_user_bans`, owner bans and other bans among them: the merge
    /// runs the two-pool cap eviction over bans the forks judge apart
    /// (freenet/river#796).
    runs_over_ban_cap_with_both_pools: usize,
    /// Fork pairs that hold different records for one member id: the
    /// pairs each side of which keeps its own record, counted apart
    /// (freenet/river#703).
    runs_with_two_records_for_one_member: usize,
    /// Fork pairs whose `members` and evidence records together name two
    /// keys for one id (the member-member collision).
    runs_with_shared_id: usize,
    /// Runs whose forks end holding provisional entries, and provisional bans.
    runs_with_entries: usize,
    runs_with_provisional_bans: usize,
    /// Fork pairs that differ in the events held while one of them is at its
    /// event cap: what the event horizon decides.
    runs_with_a_full_event_window: usize,
    /// `Mode::RichPq`: what the post-quantum records exercised.
    #[cfg(feature = "pq-kem")]
    pq: PqStats,
}

/// `Mode::RichPq` counters. Each names a rule of `RoomSecretsV1::normalize_pq`
/// (or a key shape) that the floors in `rich_pq_forks_converge` require the
/// generator to have reached, so a green run cannot come from forks that never
/// held the records the rule acts on.
#[cfg(feature = "pq-kem")]
#[derive(Default, Debug)]
struct PqStats {
    /// Applies after which a (version, member) held as a v1 blob before (or
    /// delivered in the delta) is held only as a v2 blob.
    v1_superseded_by_v2: usize,
    /// Applies that dropped a wrap or v2 blob for a current member because
    /// it was made for a key that member no longer publishes.
    dropped_for_stale_key: usize,
    /// Owner distributions that skipped a member whose published key is
    /// shaped right but does not validate.
    invalid_key_skipped: usize,
    /// Owner distributions that sealed nothing because the owner's own record
    /// held no key yet (`PqDistribution::owner_key_pending`): the owner's
    /// client then publishes the key first, as the member_info heal does.
    owner_key_pending: usize,
    /// Member-info records generated with a wrong-length key (the room drops
    /// the record as inadmissible).
    misshaped_key_records: usize,
    /// Distributions built against a snapshot of an older state.
    stale_distributions: usize,
    /// Runs whose forks end holding wraps and v2 blobs.
    runs_with_pq_records: usize,
    /// Runs whose forks hold different wraps for one member, or different v2
    /// blobs for one (version, member).
    runs_with_contested_pq_records: usize,
}

thread_local! {
    static STATS: RefCell<Stats> = RefCell::new(Stats::default());
}

thread_local! {
    static WITH_EVENTS: Cell<bool> = const { Cell::new(false) };
}

/// Run `f` with some of the generated messages made join events: every one that
/// comes with a member's record (what a client sends when it accepts an
/// invitation), and every one at a time divisible by three, whoever its author
/// (so provisional authors sign events too, which no room keeps). Events have a
/// window of their own. The random draws are the same with and without, so the
/// pinned seeds of the plain runs keep their meaning.
fn with_events<T>(f: impl FnOnce() -> T) -> T {
    WITH_EVENTS.with(|e| e.set(true));
    let out = f();
    WITH_EVENTS.with(|e| e.set(false));
    out
}

fn take_stats() -> Stats {
    STATS.with(|s| std::mem::take(&mut *s.borrow_mut()))
}

/// A delta's shape: which fields it carries, and how many bans.
fn shape_of(d: &ChatRoomStateV1Delta) -> String {
    let mut parts = Vec::new();
    if d.configuration.is_some() {
        parts.push("config".to_string());
    }
    if let Some(b) = &d.bans {
        parts.push(format!("bans{}", b.len().min(3)));
    }
    if d.members.is_some() {
        parts.push("members".to_string());
    }
    if d.provisional.is_some() {
        parts.push("prov".to_string());
    }
    if d.member_info.is_some() {
        parts.push("info".to_string());
    }
    if d.secrets.is_some() {
        parts.push("secrets".to_string());
    }
    if let Some(m) = &d.recent_messages {
        let private = m.iter().any(|m| m.message.content.is_private());
        parts.push(if private { "pmsgs" } else { "msgs" }.to_string());
    }
    if let Some(dm) = &d.direct_messages {
        if !dm.new_messages.is_empty() {
            parts.push("dms".to_string());
        }
        if !dm.advanced_purges.is_empty() {
            parts.push("purges".to_string());
        }
    }
    if d.upgrade.is_some() {
        parts.push("upgrade".to_string());
    }
    if parts.is_empty() {
        "empty".to_string()
    } else {
        parts.join("+")
    }
}

struct PoolMember {
    sk: SigningKey,
    id: MemberId,
    inviter: Option<usize>, // None = invited by owner
    auth: AuthorizedMember,
}

struct World {
    owner_sk: SigningKey,
    owner_id: MemberId,
    params: ChatRoomParametersV1,
    pool: Vec<PoolMember>,
    base_time: SystemTime,
    /// `Mode::Provisional`: keys that are never in the pool, their ids, and
    /// for each a forged key with the same `MemberId`. Fixed bytes, not drawn
    /// from the generator, so the other modes' random streams are unchanged.
    prov: Vec<SigningKey>,
    prov_ids: Vec<MemberId>,
    forged: Vec<ed25519_dalek::VerifyingKey>,
    /// For each pool member, a forged key with the same `MemberId`, when
    /// one is found: the member-member collision.
    pool_forged: Vec<Option<ed25519_dalek::VerifyingKey>>,
}

fn key(rng: &mut StdRng) -> SigningKey {
    let mut b = [0u8; 32];
    rng.fill(&mut b);
    SigningKey::from_bytes(&b)
}

impl World {
    fn new(rng: &mut StdRng, pool_size: usize) -> Self {
        let owner_sk = key(rng);
        let owner_id: MemberId = owner_sk.verifying_key().into();
        let params = ChatRoomParametersV1 {
            owner: owner_sk.verifying_key(),
        };
        let mut pool: Vec<PoolMember> = Vec::new();
        for i in 0..pool_size {
            let sk = key(rng);
            let inviter = if i == 0 || rng.gen_bool(0.5) {
                None
            } else {
                Some(rng.gen_range(0..i))
            };
            let (inviter_id, inviter_sk) = match inviter {
                None => (owner_id, &owner_sk),
                Some(j) => (pool[j].id, &pool[j].sk),
            };
            let member = Member {
                owner_member_id: owner_id,
                invited_by: inviter_id,
                member_vk: sk.verifying_key(),
            };
            let auth = AuthorizedMember::new(member, inviter_sk);
            let id = sk.verifying_key().into();
            pool.push(PoolMember {
                sk,
                id,
                inviter,
                auth,
            });
        }
        let (mut prov, mut prov_ids, mut forged) = (Vec::new(), Vec::new(), Vec::new());
        let mut b = 1u8;
        while prov.len() < 6 {
            let k = SigningKey::from_bytes(&[b; 32]);
            b += 1;
            if let Some(f) = forged_vk_with_id_of(&k.verifying_key(), b.is_multiple_of(2)) {
                prov_ids.push(k.verifying_key().into());
                forged.push(f);
                prov.push(k);
            }
        }
        let pool_forged = pool
            .iter()
            .enumerate()
            .map(|(i, m)| forged_vk_with_id_of(&m.sk.verifying_key(), i.is_multiple_of(2)))
            .collect();
        World {
            owner_sk,
            owner_id,
            params,
            pool_forged,
            pool,
            base_time: SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            prov,
            prov_ids,
            forged,
        }
    }

    fn initial_state(
        &self,
        max_recent_messages: usize,
        max_user_bans: usize,
        mode: Mode,
    ) -> ChatRoomStateV1 {
        let public_admission = (mode == Mode::Provisional).then_some({
            river_core::room_state::provisional::PublicRoomPolicy {
                listed: false,
                max_provisional: 3,
                max_provisional_messages: 4,
                max_provisional_bans: 3,
                pow: Some(river_core::room_state::provisional::PowPolicy {
                    difficulty_bits: 2,
                    epoch: 1,
                }),
            }
        });
        ChatRoomStateV1 {
            configuration: AuthorizedConfigurationV1::new(
                Configuration {
                    owner_member_id: self.owner_id,
                    max_members: 50,
                    max_user_bans,
                    max_recent_messages,
                    max_message_size: 1000,
                    public_admission,
                    ..Default::default()
                },
                &self.owner_sk,
            ),
            ..Default::default()
        }
    }

    /// Pool index chain from the owner down to `i` (ancestors first).
    fn chain(&self, i: usize) -> Vec<usize> {
        let mut c = vec![i];
        let mut cur = i;
        while let Some(p) = self.pool[cur].inviter {
            c.push(p);
            cur = p;
        }
        c.reverse();
        c
    }

    /// A message, or under [`with_events`] sometimes a join event.
    fn msg(&self, author: Option<usize>, t: u64, text: &str) -> AuthorizedMessageV1 {
        let (author_id, sk) = match author {
            None => (self.owner_id, &self.owner_sk),
            Some(i) => (self.pool[i].id, &self.pool[i].sk),
        };
        AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: self.owner_id,
                author: author_id,
                time: (self.base_time + Duration::from_secs(t)).into(),
                content: if WITH_EVENTS.with(Cell::get)
                    && (text.starts_with("join ") || t.is_multiple_of(3))
                {
                    RoomMessageBody::join_event()
                } else {
                    RoomMessageBody::public(text.to_string())
                },
            },
            sk,
        )
    }
}

#[derive(Default, Clone)]
struct ForkClock {
    info_version: HashMap<usize, u32>,
    config_offset: u32,
    /// `Mode::RichPq`: a state this fork (or the common prefix) held earlier,
    /// for owner distributions built against stale state.
    #[cfg(feature = "pq-kem")]
    pq_snapshot: Option<ChatRoomStateV1>,
}

/// `ForkClock::info_version` key for the owner's own `member_info`.
#[cfg(feature = "pq-kem")]
const OWNER_INFO: usize = usize::MAX;

/// One rich-mode operation (`Mode::Rich`): what an honest owner or member
/// client sends for the fields the other modes never touch. Fork B's owner
/// device uses a disjoint version stream for purges and pointers, as for the
/// configuration, except that secret rotations always go to the next
/// version, so the two forks can hold different records and blobs at one
/// version (as a UI and delegate rotating at once do).
fn random_op_rich(
    w: &World,
    rng: &mut StdRng,
    state: &ChatRoomStateV1,
    clock: &mut ForkClock,
    t: u64,
) -> ChatRoomStateV1Delta {
    use river_core::room_state::direct_messages::{
        sign_direct_message, sign_recipient_purges, DirectMessagesDelta, RecipientPurges,
    };
    use river_core::room_state::privacy::{
        PrivacyMode, RoomCipherSpec, RoomDisplayMetadata, SealedBytes,
    };
    use river_core::room_state::secret::{
        AuthorizedEncryptedSecretForMember, AuthorizedSecretVersionRecord,
        EncryptedSecretForMemberV1, SecretVersionRecordV1, SecretsDelta,
    };
    use river_core::room_state::upgrade::{AuthorizedUpgradeV1, UpgradeV1};

    let present: Vec<usize> = (0..w.pool.len())
        .filter(|&i| {
            state
                .members
                .members
                .iter()
                .any(|m| m.member.id() == w.pool[i].id)
        })
        .collect();
    let bump = if clock.config_offset > 0 {
        clock.config_offset as u64
    } else {
        1
    };
    let id_sk = |p: Option<usize>| match p {
        None => (w.owner_id, &w.owner_sk),
        Some(i) => (w.pool[i].id, &w.pool[i].sk),
    };
    match rng.gen_range(0..100) {
        // Secret rotation: the next version's record and a blob for the
        // owner and every present member.
        0..=24 => {
            let v = state.secrets.current_version + 1;
            let record = AuthorizedSecretVersionRecord::new(
                SecretVersionRecordV1 {
                    version: v,
                    cipher_spec: RoomCipherSpec::Aes256Gcm,
                    created_at: (w.base_time + Duration::from_secs(t)).into(),
                },
                &w.owner_sk,
            );
            let fill: u8 = rng.gen();
            let blob = |member: MemberId| {
                AuthorizedEncryptedSecretForMember::new(
                    EncryptedSecretForMemberV1 {
                        member_id: member,
                        secret_version: v,
                        ciphertext: vec![fill; 48],
                        nonce: [fill; 12],
                        sender_ephemeral_public_key: [fill; 32],
                        provider: w.owner_id,
                    },
                    &w.owner_sk,
                )
            };
            let mut blobs = vec![blob(w.owner_id)];
            blobs.extend(present.iter().map(|&i| blob(w.pool[i].id)));
            ChatRoomStateV1Delta {
                secrets: Some(SecretsDelta {
                    current_version: Some(v),
                    new_versions: vec![record],
                    new_encrypted_secrets: blobs,
                    new_encrypted_secrets_v2: Default::default(),
                    new_member_key_wraps: Default::default(),
                }),
                ..Default::default()
            }
        }
        // The owner makes the room private (sealed display name).
        25..=34 => {
            let mut c = state.configuration.configuration.clone();
            if c.privacy_mode == PrivacyMode::Private {
                return ChatRoomStateV1Delta::default();
            }
            c.configuration_version += bump as u32;
            c.privacy_mode = PrivacyMode::Private;
            c.display = RoomDisplayMetadata {
                name: SealedBytes::private(vec![7; 8], [0; 12], 1, 8),
                description: None,
            };
            ChatRoomStateV1Delta {
                configuration: Some(AuthorizedConfigurationV1::new(c, &w.owner_sk)),
                ..Default::default()
            }
        }
        // A private message from the owner or a present member at the
        // current secret version.
        35..=54 => {
            if state.secrets.versions.is_empty() {
                return ChatRoomStateV1Delta::default();
            }
            let author = if present.is_empty() || rng.gen_bool(0.3) {
                None
            } else {
                Some(present[rng.gen_range(0..present.len())])
            };
            let (author_id, sk) = id_sk(author);
            let fill: u8 = rng.gen();
            let msg = AuthorizedMessageV1::new(
                MessageV1 {
                    room_owner: w.owner_id,
                    author: author_id,
                    time: (w.base_time + Duration::from_secs(t)).into(),
                    content: RoomMessageBody::private(
                        1,
                        1,
                        vec![fill; 24],
                        [fill; 12],
                        state.secrets.current_version,
                    ),
                },
                sk,
            );
            ChatRoomStateV1Delta {
                recent_messages: Some(vec![msg]),
                ..Default::default()
            }
        }
        // A direct message between two of the owner and present members.
        55..=74 => {
            let mut people: Vec<Option<usize>> = vec![None];
            people.extend(present.iter().map(|&i| Some(i)));
            if people.len() < 2 {
                return ChatRoomStateV1Delta::default();
            }
            let a = rng.gen_range(0..people.len());
            let mut b = rng.gen_range(0..people.len() - 1);
            if b >= a {
                b += 1;
            }
            let (from_id, from_sk) = id_sk(people[a]);
            let (to_id, _) = id_sk(people[b]);
            let dm = sign_direct_message(
                from_sk,
                from_id,
                to_id,
                &w.params.owner,
                1_800_000_000 + t,
                vec![rng.gen(); 16],
            )
            .expect("sign dm");
            ChatRoomStateV1Delta {
                direct_messages: Some(DirectMessagesDelta {
                    new_messages: vec![dm],
                    advanced_purges: vec![],
                }),
                ..Default::default()
            }
        }
        // A recipient purges one of the DMs addressed to them, carrying
        // their earlier tombstones forward.
        75..=87 => {
            let held = &state.direct_messages.messages;
            if held.is_empty() {
                return ChatRoomStateV1Delta::default();
            }
            let target = &held[rng.gen_range(0..held.len())];
            let recipient = target.message.recipient;
            let sk = if recipient == w.owner_id {
                &w.owner_sk
            } else {
                match w.pool.iter().find(|p| p.id == recipient) {
                    Some(p) => &p.sk,
                    None => return ChatRoomStateV1Delta::default(),
                }
            };
            let prior = state
                .direct_messages
                .purges
                .iter()
                .find(|p| p.recipient_id == recipient);
            let mut purged = prior.map(|p| p.state.purged.clone()).unwrap_or_default();
            purged.push(target.purge_token());
            let version = prior.map_or(0, |p| p.state.version) + bump;
            let envelope = sign_recipient_purges(
                sk,
                recipient,
                &w.params.owner,
                RecipientPurges { version, purged },
            )
            .expect("sign purges");
            ChatRoomStateV1Delta {
                direct_messages: Some(DirectMessagesDelta {
                    new_messages: vec![],
                    advanced_purges: vec![envelope],
                }),
                ..Default::default()
            }
        }
        // The owner's upgrade pointer, at the next version.
        _ => {
            let held = state.upgrade.0.as_ref().map_or(0, |u| u.upgrade.version);
            let version = held.saturating_add(if bump > 1 { 100 } else { 1 });
            let mut address = [0u8; 32];
            rng.fill(&mut address);
            ChatRoomStateV1Delta {
                upgrade: Some(AuthorizedUpgradeV1::new(
                    UpgradeV1 {
                        owner_member_id: w.owner_id,
                        version,
                        new_chatroom_address: blake3::Hash::from(address),
                    },
                    &w.owner_sk,
                )),
                ..Default::default()
            }
        }
    }
}

/// A member's published and alternate KEM public keys.
#[cfg(feature = "pq-kem")]
type KemKeys = std::rc::Rc<(Vec<u8>, Vec<u8>)>;

/// A member's (or the owner's) two valid KEM public keys: the one its client
/// publishes, and a second one, as a re-keyed device would publish. Cached:
/// ML-KEM key generation is the slow part of `Mode::RichPq`. Derived from the
/// signing key, so drawing nothing from the generator.
#[cfg(feature = "pq-kem")]
fn kem_keys(sk: &SigningKey) -> KemKeys {
    use river_core::pq_kem::published_kem_public_key;
    thread_local! {
        static KEYS: RefCell<HashMap<[u8; 32], KemKeys>> =
            RefCell::new(HashMap::new());
    }
    KEYS.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() > 512 {
            c.clear();
        }
        c.entry(sk.to_bytes())
            .or_insert_with(|| {
                let alt = SigningKey::from_bytes(&blake3::derive_key(
                    "river fork-merge test alternate kem key",
                    sk.as_bytes(),
                ));
                std::rc::Rc::new((
                    published_kem_public_key(sk).expect("key"),
                    published_kem_public_key(&alt).expect("key"),
                ))
            })
            .clone()
    })
}

/// Members whose client never publishes a KEM key (about one in five).
#[cfg(feature = "pq-kem")]
fn never_publishes(sk: &SigningKey) -> bool {
    sk.as_bytes()[0].is_multiple_of(5)
}

/// The KEM key a `member_info` record publishes: usually the member's own,
/// sometimes a replacement (a stale key for every wrap made to the old one),
/// sometimes none, sometimes bytes shaped like a key that do not validate
/// (owner distributions must skip the member), and sometimes a wrong-length
/// value (the room drops the whole record as inadmissible).
#[cfg(feature = "pq-kem")]
fn choose_kem_key(rng: &mut StdRng, sk: &SigningKey) -> Option<Vec<u8>> {
    let keys = kem_keys(sk);
    match rng.gen_range(0..100) {
        0..=66 => Some(keys.0.clone()),
        67..=84 => Some(keys.1.clone()),
        85..=91 => None,
        92..=96 => {
            let mut k = keys.0.clone();
            rng.fill(&mut k[river_core::pq_wire::TAG_HEADER_LEN..]);
            Some(k)
        }
        _ => {
            STATS.with(|s| s.borrow_mut().pq.misshaped_key_records += 1);
            let len = rng.gen_range(1..64);
            Some(vec![rng.gen(); len])
        }
    }
}

/// `Mode::RichPq`: give the `member_info` records `random_op` built (joins,
/// updates) a KEM key, re-signed by the member.
#[cfg(feature = "pq-kem")]
fn with_kem_keys(w: &World, rng: &mut StdRng, d: &mut ChatRoomStateV1Delta) {
    let Some(infos) = d.member_info.as_mut() else {
        return;
    };
    for info in infos.iter_mut() {
        let Some(p) = w.pool.iter().find(|p| p.id == info.member_info.member_id) else {
            continue;
        };
        if never_publishes(&p.sk) {
            continue;
        }
        let mut m = info.member_info.clone();
        m.kem_public_key = choose_kem_key(rng, &p.sk);
        *info = AuthorizedMemberInfo::new_with_member_key(m, &p.sk);
    }
}

/// A real ECIES v1 blob, so the owner can read the version back and back-fill
/// it as v2 later.
#[cfg(feature = "pq-kem")]
fn v1_blob(
    w: &World,
    member_id: MemberId,
    vk: &ed25519_dalek::VerifyingKey,
    version: u32,
    secret: &[u8; 32],
) -> river_core::room_state::secret::AuthorizedEncryptedSecretForMember {
    use river_core::room_state::secret::{
        AuthorizedEncryptedSecretForMember, EncryptedSecretForMemberV1,
    };
    let (ciphertext, nonce, eph) = river_core::ecies::encrypt_secret_for_member(secret, vk);
    AuthorizedEncryptedSecretForMember::new(
        EncryptedSecretForMemberV1 {
            member_id,
            secret_version: version,
            ciphertext,
            nonce,
            sender_ephemeral_public_key: eph.to_bytes(),
            provider: w.owner_id,
        },
        &w.owner_sk,
    )
}

/// One post-quantum operation (`Mode::RichPq`): the owner publishing its own
/// KEM key, rotations carrying wraps and v2 blobs (with or without v1 blobs
/// beside them), v1-only rotations, back-fills, distributions built against
/// an older state, and members re-signing their record with another key.
#[cfg(feature = "pq-kem")]
fn random_op_pq(
    w: &World,
    rng: &mut StdRng,
    state: &ChatRoomStateV1,
    clock: &mut ForkClock,
    t: u64,
) -> ChatRoomStateV1Delta {
    use river_core::pq_secrets::{owner_distribution, PqDistribution};
    use river_core::room_state::privacy::RoomCipherSpec;
    use river_core::room_state::secret::{
        AuthorizedSecretVersionRecord, SecretVersionRecordV1, SecretsDelta,
    };
    use std::collections::BTreeSet;

    if rng.gen_bool(0.15) {
        clock.pq_snapshot = Some(state.clone());
    }
    let present: Vec<usize> = (0..w.pool.len())
        .filter(|&i| {
            state
                .members
                .members
                .iter()
                .any(|m| m.member.id() == w.pool[i].id)
        })
        .collect();
    let secrets_delta = |current_version, new_versions, v1, dist: PqDistribution| {
        if !dist.invalid_key.is_empty() {
            STATS.with(|s| s.borrow_mut().pq.invalid_key_skipped += 1);
        }
        ChatRoomStateV1Delta {
            secrets: Some(SecretsDelta {
                current_version,
                new_versions,
                new_encrypted_secrets: v1,
                new_member_key_wraps: dist.wraps,
                new_encrypted_secrets_v2: dist.blobs,
            }),
            ..Default::default()
        }
    };
    let record = |v: u32| {
        AuthorizedSecretVersionRecord::new(
            SecretVersionRecordV1 {
                version: v,
                cipher_spec: RoomCipherSpec::Aes256Gcm,
                created_at: (w.base_time + Duration::from_secs(t)).into(),
            },
            &w.owner_sk,
        )
    };
    // An owner whose record lacks its key seals nothing
    // (`PqDistribution::owner_key_pending`); the owner's own client publishes
    // the keyed record first (its member_info heal), so do that here.
    let publish_owner_key = |clock: &mut ForkClock| {
        let v = clock.info_version.entry(OWNER_INFO).or_insert(0);
        *v += 1;
        let mut info = MemberInfo::new_public(w.owner_id, *v, format!("owner{v}"));
        info.kem_public_key = Some(kem_keys(&w.owner_sk).0.clone());
        ChatRoomStateV1Delta {
            member_info: Some(vec![AuthorizedMemberInfo::new_with_member_key(
                info,
                &w.owner_sk,
            )]),
            ..Default::default()
        }
    };
    // The owner's client publishes its key promptly (its member_info heal
    // runs on every load), so most runs spend their time with a keyed owner.
    if !river_core::pq_secrets::owner_holds_key(&w.owner_sk, state) && rng.gen_bool(0.5) {
        return publish_owner_key(clock);
    }
    match rng.gen_range(0..100) {
        // The owner publishes (or re-publishes) its own record with a key.
        0..=9 => {
            let v = clock.info_version.entry(OWNER_INFO).or_insert(0);
            *v += 1;
            let mut info = MemberInfo::new_public(w.owner_id, *v, format!("owner{v}"));
            info.kem_public_key = if rng.gen_bool(0.8) {
                Some(kem_keys(&w.owner_sk).0.clone())
            } else {
                choose_kem_key(rng, &w.owner_sk)
            };
            ChatRoomStateV1Delta {
                member_info: Some(vec![AuthorizedMemberInfo::new_with_member_key(
                    info,
                    &w.owner_sk,
                )]),
                ..Default::default()
            }
        }
        // Rotation with wraps and v2 blobs; sometimes v1 blobs beside them
        // (for the owner, or everyone), sometimes keeping one member out as
        // a rotation for a ban not applied yet.
        10..=39 => {
            let v = state.secrets.current_version + 1;
            let secret: [u8; 32] = rng.gen();
            let mut excluded = BTreeSet::new();
            if !present.is_empty() && rng.gen_bool(0.2) {
                excluded.insert(w.pool[present[rng.gen_range(0..present.len())]].id);
            }
            let dist = owner_distribution(&w.owner_sk, state, Some((v, &secret)), &excluded);
            if dist.owner_key_pending {
                STATS.with(|s| s.borrow_mut().pq.owner_key_pending += 1);
                return publish_owner_key(clock);
            }
            let mut v1 = Vec::new();
            match rng.gen_range(0..10) {
                0..=4 => v1.push(v1_blob(w, w.owner_id, &w.params.owner, v, &secret)),
                5..=7 => {
                    v1.push(v1_blob(w, w.owner_id, &w.params.owner, v, &secret));
                    for &i in &present {
                        if !excluded.contains(&w.pool[i].id) {
                            let vk = w.pool[i].sk.verifying_key();
                            v1.push(v1_blob(w, w.pool[i].id, &vk, v, &secret));
                        }
                    }
                }
                _ => {}
            }
            secrets_delta(Some(v), vec![record(v)], v1, dist)
        }
        // A v1-only rotation (an old client), real ECIES blobs for the owner
        // and every present member: history a later back-fill re-seals as v2.
        40..=52 => {
            let v = state.secrets.current_version + 1;
            let secret: [u8; 32] = rng.gen();
            let mut v1 = vec![v1_blob(w, w.owner_id, &w.params.owner, v, &secret)];
            for &i in &present {
                let vk = w.pool[i].sk.verifying_key();
                v1.push(v1_blob(w, w.pool[i].id, &vk, v, &secret));
            }
            secrets_delta(Some(v), vec![record(v)], v1, PqDistribution::default())
        }
        // Back-fill: every keyed recipient gets what it is missing.
        53..=74 => {
            let dist = owner_distribution(&w.owner_sk, state, None, &BTreeSet::new());
            if dist.owner_key_pending {
                STATS.with(|s| s.borrow_mut().pq.owner_key_pending += 1);
                return publish_owner_key(clock);
            }
            if dist.is_empty() {
                return ChatRoomStateV1Delta::default();
            }
            secrets_delta(None, vec![], vec![], dist)
        }
        // A distribution built against an older state (a delegate that has
        // not seen the latest member_info, or a slow device): wraps and
        // blobs for keys since replaced, members since removed, or a version
        // this fork's other device sealed differently.
        75..=84 => {
            let Some(old) = clock.pq_snapshot.clone() else {
                return ChatRoomStateV1Delta::default();
            };
            let dist = if rng.gen_bool(0.5) || old.secrets.current_version == 0 {
                owner_distribution(&w.owner_sk, &old, None, &BTreeSet::new())
            } else {
                // A second sealing of the snapshot's current version, with a
                // different secret.
                let v = old.secrets.current_version;
                let secret: [u8; 32] = rng.gen();
                owner_distribution(&w.owner_sk, &old, Some((v, &secret)), &BTreeSet::new())
            };
            if dist.is_empty() {
                return ChatRoomStateV1Delta::default();
            }
            STATS.with(|s| s.borrow_mut().pq.stale_distributions += 1);
            secrets_delta(None, vec![], vec![], dist)
        }
        // A present member re-signs its record: the client's key upgrade, or
        // a new version publishing another (or a broken) key.
        _ => {
            if present.is_empty() {
                return ChatRoomStateV1Delta::default();
            }
            let i = present[rng.gen_range(0..present.len())];
            let sk = &w.pool[i].sk;
            if never_publishes(sk) {
                return ChatRoomStateV1Delta::default();
            }
            let info = if rng.gen_bool(0.5) {
                match state.member_info.kem_key_upgrade(sk) {
                    Some(info) => {
                        let v = clock.info_version.entry(i).or_insert(0);
                        *v = (*v).max(info.member_info.version);
                        info
                    }
                    None => return ChatRoomStateV1Delta::default(),
                }
            } else {
                let v = clock.info_version.entry(i).or_insert(0);
                *v += 1;
                let mut info = MemberInfo::new_public(w.pool[i].id, *v, format!("m{i}k{v}"));
                info.kem_public_key = choose_kem_key(rng, sk);
                AuthorizedMemberInfo::new_with_member_key(info, sk)
            };
            ChatRoomStateV1Delta {
                member_info: Some(vec![info]),
                ..Default::default()
            }
        }
    }
}

/// Build one random, individually valid operation for `state` as a delta.
///
/// The ORDER of RNG draws here is load-bearing for the seeds pinned in
/// `adversarial_forks_never_permanently_reject_each_other`: reordering a draw,
/// adding one, or changing a probability redraws every seed. Re-validate the
/// pinned seeds against the pre-fix code after any such edit.
fn random_op(
    w: &World,
    rng: &mut StdRng,
    state: &ChatRoomStateV1,
    clock: &mut ForkClock,
    t: u64,
    mode: Mode,
) -> ChatRoomStateV1Delta {
    let present: Vec<usize> = (0..w.pool.len())
        .filter(|&i| {
            state
                .members
                .members
                .iter()
                .any(|m| m.member.id() == w.pool[i].id)
        })
        .collect();
    let n = w.pool.len();
    match rng.gen_range(0..100) {
        // Join (or rejoin) pool member i with its whole invite chain, a
        // self-signed member_info, and a message so it survives cleanup.
        0..=34 => {
            let i = rng.gen_range(0..n);
            let chain = w.chain(i);
            let members: Vec<AuthorizedMember> =
                chain.iter().map(|&c| w.pool[c].auth.clone()).collect();
            let mut infos = Vec::new();
            let mut msgs = Vec::new();
            for &c in &chain {
                let v = clock.info_version.entry(c).or_insert(0);
                *v += 1;
                let mut info = MemberInfo::new_public(w.pool[c].id, *v, format!("m{c}"));
                if rng.gen_bool(0.3) {
                    let d = rng.gen_range(0..n);
                    info.deputies = vec![w.pool[d].id];
                }
                infos.push(AuthorizedMemberInfo::new_with_member_key(
                    info,
                    &w.pool[c].sk,
                ));
                msgs.push(w.msg(Some(c), t, &format!("join {c}@{t}")));
            }
            ChatRoomStateV1Delta {
                members: Some(MembersDelta::new(members)),
                member_info: Some(infos),
                recent_messages: Some(msgs),
                ..Default::default()
            }
        }
        // Message from a present member, or the owner (owner messages push
        // older ones out of the small cap, which drives inactivity pruning).
        35..=64 => {
            let author = if present.is_empty() || rng.gen_bool(0.4) {
                None
            } else {
                Some(present[rng.gen_range(0..present.len())])
            };
            ChatRoomStateV1Delta {
                recent_messages: Some(vec![w.msg(author, t, &format!("hi@{t}"))]),
                ..Default::default()
            }
        }
        // member_info update by a present member, possibly naming a deputy.
        65..=79 => {
            if present.is_empty() {
                return ChatRoomStateV1Delta::default();
            }
            let i = present[rng.gen_range(0..present.len())];
            let v = clock.info_version.entry(i).or_insert(0);
            *v += 1;
            let mut info = MemberInfo::new_public(w.pool[i].id, *v, format!("m{i}v{v}"));
            if rng.gen_bool(0.6) {
                let d = rng.gen_range(0..n);
                info.deputies = vec![w.pool[d].id];
            }
            ChatRoomStateV1Delta {
                member_info: Some(vec![AuthorizedMemberInfo::new_with_member_key(
                    info,
                    &w.pool[i].sk,
                )]),
                ..Default::default()
            }
        }
        // The owner changes the room's limits (a real owner action that
        // removes members / messages / bans on every peer that applies it).
        80..=84 => {
            let mut c = state.configuration.configuration.clone();
            // Fork B's owner device uses a disjoint version stream, except in
            // `Mode::Collide`, where both devices bump from the same base and
            // so sign DIFFERENT configurations at the SAME version
            // (freenet/river#703 defect 1).
            let bump = if clock.config_offset > 0 {
                clock.config_offset
            } else {
                1
            };
            c.configuration_version += bump;
            c.max_members = rng.gen_range(2..8);
            c.max_recent_messages = rng.gen_range(1..6);
            c.max_user_bans = rng.gen_range(1..5);
            ChatRoomStateV1Delta {
                configuration: Some(AuthorizedConfigurationV1::new(c, &w.owner_sk)),
                ..Default::default()
            }
        }
        // A ban. HONEST mode (the default): issued by the owner or by a
        // present member, against a present member that banner is authorized
        // to ban IN THIS FORK'S VIEW -- what an honest client would send.
        // ADVERSARIAL mode: any pool member may sign a ban on anyone.
        _ => {
            let honest = matches!(
                mode,
                Mode::Honest | Mode::Collide | Mode::Rich | Mode::RichPq
            );
            let by_id = state.members.members_by_member_id();
            let (banner, target) = if honest {
                let mut cands: Vec<(Option<usize>, usize)> = Vec::new();
                for &t in &present {
                    if river_core::room_state::member::MembersV1::is_ban_authorized(
                        w.owner_id,
                        w.pool[t].id,
                        &by_id,
                        &state.member_info,
                        w.owner_id,
                    ) {
                        cands.push((None, t));
                    }
                    for &b in &present {
                        if b != t
                            && river_core::room_state::member::MembersV1::is_ban_authorized(
                                w.pool[b].id,
                                w.pool[t].id,
                                &by_id,
                                &state.member_info,
                                w.owner_id,
                            )
                        {
                            cands.push((Some(b), t));
                        }
                    }
                }
                if cands.is_empty() {
                    return ChatRoomStateV1Delta::default();
                }
                // Prefer member-issued bans so deputy/ancestor authority is exercised.
                let member_cands: Vec<_> =
                    cands.iter().filter(|c| c.0.is_some()).cloned().collect();
                if !member_cands.is_empty() && rng.gen_bool(0.7) {
                    member_cands[rng.gen_range(0..member_cands.len())]
                } else {
                    cands[rng.gen_range(0..cands.len())]
                }
            } else {
                let b = if rng.gen_bool(0.4) {
                    None
                } else {
                    Some(rng.gen_range(0..n))
                };
                (b, rng.gen_range(0..n))
            };
            let ban = UserBan {
                owner_member_id: w.owner_id,
                banned_at: (w.base_time + Duration::from_secs(t)).into(),
                banned_user: w.pool[target].id,
            };
            let auth = match banner {
                None => AuthorizedUserBan::new(ban, w.owner_id, &w.owner_sk),
                Some(b) => AuthorizedUserBan::new(ban, w.pool[b].id, &w.pool[b].sk),
            };
            ChatRoomStateV1Delta {
                bans: Some(vec![auth]),
                ..Default::default()
            }
        }
    }
}

fn op_for(
    w: &World,
    rng: &mut StdRng,
    state: &ChatRoomStateV1,
    clock: &mut ForkClock,
    t: u64,
    mode: Mode,
) -> ChatRoomStateV1Delta {
    if mode == Mode::Extended && rng.gen_bool(0.5) {
        random_op_ext(w, rng, state, clock, t)
    } else if mode == Mode::Rich && rng.gen_bool(0.5) {
        random_op_rich(w, rng, state, clock, t)
    } else if mode == Mode::RichPq {
        op_for_rich_pq(w, rng, state, clock, t)
    } else if mode == Mode::Provisional && rng.gen_bool(0.65) {
        random_op_prov(w, rng, state, clock, t)
    } else {
        random_op(w, rng, state, clock, t, mode)
    }
}

/// `Mode::RichPq`: post-quantum operations, the rich operations, and the
/// honest ones with KEM keys in their `member_info` records.
#[cfg(feature = "pq-kem")]
fn op_for_rich_pq(
    w: &World,
    rng: &mut StdRng,
    state: &ChatRoomStateV1,
    clock: &mut ForkClock,
    t: u64,
) -> ChatRoomStateV1Delta {
    match rng.gen_range(0..100) {
        0..=39 => random_op_pq(w, rng, state, clock, t),
        40..=59 => random_op_rich(w, rng, state, clock, t),
        _ => {
            let mut d = random_op(w, rng, state, clock, t, Mode::RichPq);
            with_kem_keys(w, rng, &mut d);
            d
        }
    }
}

#[cfg(not(feature = "pq-kem"))]
fn op_for_rich_pq(
    _: &World,
    _: &mut StdRng,
    _: &ChatRoomStateV1,
    _: &mut ForkClock,
    _: u64,
) -> ChatRoomStateV1Delta {
    unreachable!("Mode::RichPq runs only with the pq-kem feature")
}

fn sign_ban(w: &World, by: Option<usize>, target: usize, at: u64) -> AuthorizedUserBan {
    let ban = UserBan {
        owner_member_id: w.owner_id,
        banned_at: (w.base_time + Duration::from_secs(at)).into(),
        banned_user: w.pool[target].id,
    };
    match by {
        None => AuthorizedUserBan::new(ban, w.owner_id, &w.owner_sk),
        Some(b) => AuthorizedUserBan::new(ban, w.pool[b].id, &w.pool[b].sk),
    }
}

/// The extra operation shapes of `Mode::Extended` (review round 5).
fn random_op_ext(
    w: &World,
    rng: &mut StdRng,
    state: &ChatRoomStateV1,
    clock: &mut ForkClock,
    t: u64,
) -> ChatRoomStateV1Delta {
    let n = w.pool.len();
    let present: Vec<usize> = (0..n)
        .filter(|&i| {
            state
                .members
                .members
                .iter()
                .any(|m| m.member.id() == w.pool[i].id)
        })
        .collect();
    let pick = |rng: &mut StdRng, from: &[usize]| -> Option<usize> {
        if from.is_empty() {
            None
        } else {
            Some(from[rng.gen_range(0..from.len())])
        }
    };
    let bans = |v: Vec<AuthorizedUserBan>| ChatRoomStateV1Delta {
        bans: Some(v),
        ..Default::default()
    };
    match rng.gen_range(0..10) {
        // A ban chain in one delta: A bans T and T bans Y, preferring an
        // ancestor A of T (ancestor authority) and T an ancestor of Y.
        0 => {
            let Some(y) = pick(rng, &present) else {
                return ChatRoomStateV1Delta::default();
            };
            let chain = w.chain(y);
            let tt = if chain.len() >= 2 {
                chain[chain.len() - 2]
            } else {
                rng.gen_range(0..n)
            };
            let a = if chain.len() >= 3 {
                Some(chain[chain.len() - 3])
            } else {
                pick(rng, &present)
            };
            bans(vec![sign_ban(w, a, tt, t), sign_ban(w, Some(tt), y, t)])
        }
        // A mutual pair or a 3-cycle among any pool members.
        1 => {
            let (a, b, c) = (
                rng.gen_range(0..n),
                rng.gen_range(0..n),
                rng.gen_range(0..n),
            );
            if rng.gen_bool(0.5) {
                bans(vec![sign_ban(w, Some(a), b, t), sign_ban(w, Some(b), a, t)])
            } else {
                bans(vec![
                    sign_ban(w, Some(a), b, t),
                    sign_ban(w, Some(b), c, t),
                    sign_ban(w, Some(c), a, t),
                ])
            }
        }
        // An ancestor ban on a present member.
        2 => {
            let Some(y) = pick(rng, &present) else {
                return ChatRoomStateV1Delta::default();
            };
            let chain = w.chain(y);
            if chain.len() < 2 {
                return ChatRoomStateV1Delta::default();
            }
            let a = chain[rng.gen_range(0..chain.len() - 1)];
            bans(vec![sign_ban(w, Some(a), y, t)])
        }
        // A rule-5 deputy grant and a ban under it, in one delta: A lists D,
        // and D bans someone in A's subtree.
        3 => {
            let Some(y) = pick(rng, &present) else {
                return ChatRoomStateV1Delta::default();
            };
            let chain = w.chain(y);
            if chain.len() < 2 {
                return ChatRoomStateV1Delta::default();
            }
            let a = chain[rng.gen_range(0..chain.len() - 1)];
            let d = rng.gen_range(0..n);
            let v = clock.info_version.entry(a).or_insert(0);
            *v += 1;
            let mut info = MemberInfo::new_public(w.pool[a].id, *v, format!("g{a}"));
            info.deputies = vec![w.pool[d].id];
            ChatRoomStateV1Delta {
                member_info: Some(vec![AuthorizedMemberInfo::new_with_member_key(
                    info,
                    &w.pool[a].sk,
                )]),
                bans: Some(vec![sign_ban(w, Some(d), y, t)]),
                ..Default::default()
            }
        }
        // Far-future sybil pairs under ban-cap pressure: two mutual pairs
        // dated a century ahead.
        4 => {
            let far = t + 3_000_000_000;
            let (a, b, c, d) = (
                rng.gen_range(0..n),
                rng.gen_range(0..n),
                rng.gen_range(0..n),
                rng.gen_range(0..n),
            );
            bans(vec![
                sign_ban(w, Some(a), b, far),
                sign_ban(w, Some(b), a, far),
                sign_ban(w, Some(c), d, far + 1),
                sign_ban(w, Some(d), c, far + 1),
            ])
        }
        // The owner bans anyone (often a member already banned by others).
        5 => bans(vec![sign_ban(w, None, rng.gen_range(0..n), t)]),
        // A self-removing ban: a self-ban or a ban on one's own ancestor.
        6 => {
            let x = rng.gen_range(0..n);
            let chain = w.chain(x);
            let target = chain[rng.gen_range(0..chain.len())];
            bans(vec![sign_ban(w, Some(x), target, t)])
        }
        // Joins that push the room over `max_members`, with a ban riding along.
        7 => {
            let mut members = Vec::new();
            let mut msgs = Vec::new();
            for _ in 0..3 {
                let i = rng.gen_range(0..n);
                for &c in &w.chain(i) {
                    members.push(w.pool[c].auth.clone());
                    msgs.push(w.msg(Some(c), t, &format!("flood {c}@{t}")));
                }
            }
            let (a, b) = (rng.gen_range(0..n), rng.gen_range(0..n));
            ChatRoomStateV1Delta {
                members: Some(MembersDelta::new(members)),
                recent_messages: Some(msgs),
                bans: Some(vec![sign_ban(w, Some(a), b, t)]),
                ..Default::default()
            }
        }
        // A second member record for an existing member, issued by a
        // different (present) inviter, with the inviter's chain and a message
        // by the member. Two validly signed records for one member must
        // resolve the same way on every peer (freenet/river#703).
        9 => {
            let Some(p) = pick(rng, &present) else {
                return ChatRoomStateV1Delta::default();
            };
            let m = rng.gen_range(0..n);
            if m == p {
                return ChatRoomStateV1Delta::default();
            }
            let mut members: Vec<AuthorizedMember> =
                w.chain(p).iter().map(|&c| w.pool[c].auth.clone()).collect();
            members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: w.owner_id,
                    invited_by: w.pool[p].id,
                    member_vk: w.pool[m].sk.verifying_key(),
                },
                &w.pool[p].sk,
            ));
            ChatRoomStateV1Delta {
                members: Some(MembersDelta::new(members)),
                recent_messages: Some(vec![w.msg(Some(m), t, &format!("reinvited {m}@{t}"))]),
                ..Default::default()
            }
        }
        // A removed member replays their own record (with its chain) and a
        // counter-ban on whoever banned them.
        _ => {
            let banned: Vec<(usize, MemberId)> = state
                .bans
                .0
                .iter()
                .filter_map(|b| {
                    let x = (0..n).find(|&i| w.pool[i].id == b.ban.banned_user)?;
                    (!present.contains(&x)).then_some((x, b.banned_by))
                })
                .collect();
            if banned.is_empty() {
                return ChatRoomStateV1Delta::default();
            }
            let (x, by) = banned[rng.gen_range(0..banned.len())];
            let Some(d) = (0..n).find(|&i| w.pool[i].id == by) else {
                return ChatRoomStateV1Delta::default();
            };
            let members = w.chain(x).iter().map(|&c| w.pool[c].auth.clone()).collect();
            ChatRoomStateV1Delta {
                members: Some(MembersDelta::new(members)),
                bans: Some(vec![sign_ban(w, Some(x), d, t)]),
                ..Default::default()
            }
        }
    }
}

/// `Mode::Provisional` (freenet/river#974): open admission. The operations
/// are what an honest client or owner device sends, plus what a member can
/// produce at will: policy changes (difficulty up and down, a new epoch,
/// caps, removing the policy, Private and back), entries with their first
/// message in one delta, later messages (some future-dated), sponsorship,
/// provisional bans and `UserBan`s by the owner, a deputy and a non-deputy,
/// deputy grants, and forged `MemberId` collisions (an invited member's
/// record for a forged key with a provisional member's id, kept by a DM, with
/// and without a ban on the id).
fn random_op_prov(
    w: &World,
    rng: &mut StdRng,
    state: &ChatRoomStateV1,
    clock: &mut ForkClock,
    t: u64,
) -> ChatRoomStateV1Delta {
    use river_core::room_state::direct_messages::{sign_direct_message, DirectMessagesDelta};
    use river_core::room_state::privacy::{PrivacyMode, RoomDisplayMetadata, SealedBytes};
    use river_core::room_state::provisional::{
        AdmissionEvidence, AuthorizedProvisionalBan, AuthorizedProvisionalMember, PowPolicy,
        ProvisionalBan, ProvisionalDelta, ProvisionalMember,
    };
    let n = w.pool.len();
    let np = w.prov.len();
    let present: Vec<usize> = (0..n)
        .filter(|&i| {
            state
                .members
                .members
                .iter()
                .any(|m| m.member.id() == w.pool[i].id)
        })
        .collect();
    let pick = |rng: &mut StdRng, from: &[usize]| -> Option<usize> {
        if from.is_empty() {
            None
        } else {
            Some(from[rng.gen_range(0..from.len())])
        }
    };
    let cfg = &state.configuration.configuration;
    let prov_msg = |j: usize, at: u64, text: &str| {
        AuthorizedMessageV1::new(
            MessageV1 {
                room_owner: w.owner_id,
                author: w.prov_ids[j],
                time: (w.base_time + Duration::from_secs(at)).into(),
                content: RoomMessageBody::public(text.to_string()),
            },
            &w.prov[j],
        )
    };
    let bump = if clock.config_offset > 0 {
        clock.config_offset
    } else {
        1
    };
    match rng.gen_range(0..21) {
        // An entry with its member_info and first message, solved against the
        // policy this fork holds.
        0..=4 => {
            let Some(pow) = cfg.public_admission.as_ref().and_then(|p| p.pow.clone()) else {
                return ChatRoomStateV1Delta::default();
            };
            let j = rng.gen_range(0..np);
            let nonce = (0u64..)
                .find(|nn| {
                    river_core::room_state::provisional::leading_zero_bits(
                        &river_core::room_state::provisional::pow_hash(
                            &w.params.owner,
                            &w.prov[j].verifying_key(),
                            pow.epoch,
                            *nn,
                        ),
                    ) >= pow.difficulty_bits as u32
                })
                .unwrap();
            let entry = AuthorizedProvisionalMember::new(
                &w.params.owner,
                ProvisionalMember {
                    member_vk: w.prov[j].verifying_key(),
                    evidence: AdmissionEvidence::Pow { nonce },
                },
                &w.prov[j],
            );
            let v = clock.info_version.entry(n + j).or_insert(0);
            *v += 1;
            let info = MemberInfo::new_public(w.prov_ids[j], *v, format!("p{j}v{v}"));
            ChatRoomStateV1Delta {
                provisional: Some(ProvisionalDelta {
                    entries: vec![entry],
                    bans: vec![],
                }),
                member_info: Some(vec![AuthorizedMemberInfo::new_with_member_key(
                    info, &w.prov[j],
                )]),
                recent_messages: Some(vec![prov_msg(j, t, &format!("prov {j}@{t}"))]),
                ..Default::default()
            }
        }
        // A later message by a provisional author, sometimes future-dated.
        5..=7 => {
            let j = rng.gen_range(0..np);
            let at = if rng.gen_bool(0.25) { t + 1_000_000 } else { t };
            ChatRoomStateV1Delta {
                recent_messages: Some(vec![prov_msg(j, at, &format!("again {j}@{at}"))]),
                ..Default::default()
            }
        }
        // The owner changes the policy (or the room's mode and caps).
        8..=9 => {
            let mut c = cfg.clone();
            c.configuration_version += bump;
            match rng.gen_range(0..9) {
                0 | 1 => {
                    // Difficulty up or down, same epoch.
                    let mut p = c.public_admission.clone().unwrap_or({
                        river_core::room_state::provisional::PublicRoomPolicy {
                            listed: false,
                            max_provisional: 3,
                            max_provisional_messages: 4,
                            max_provisional_bans: 3,
                            pow: Some(PowPolicy {
                                difficulty_bits: 2,
                                epoch: 1,
                            }),
                        }
                    });
                    let bits = rng.gen_range(0..=6u8);
                    let epoch = p.pow.as_ref().map_or(1, |x| x.epoch);
                    p.pow = Some(PowPolicy {
                        difficulty_bits: bits,
                        epoch,
                    });
                    c.public_admission = Some(p);
                }
                2 => {
                    // A new random epoch.
                    if let Some(p) = c.public_admission.as_mut() {
                        let bits = p.pow.as_ref().map_or(2, |x| x.difficulty_bits);
                        p.pow = Some(PowPolicy {
                            difficulty_bits: bits,
                            epoch: rng.gen(),
                        });
                    }
                }
                3 => {
                    // Caps.
                    if let Some(p) = c.public_admission.as_mut() {
                        p.max_provisional = rng.gen_range(1..=4);
                        p.max_provisional_messages = rng.gen_range(1..=6);
                        p.max_provisional_bans = rng.gen_range(0..=4);
                    }
                }
                4 => c.public_admission = None,
                5 => {
                    // No proof of work admits nobody.
                    if let Some(p) = c.public_admission.as_mut() {
                        p.pow = None;
                    }
                }
                6 => {
                    // Private and back.
                    if c.privacy_mode == PrivacyMode::Private {
                        c.privacy_mode = PrivacyMode::Public;
                        c.display = RoomDisplayMetadata {
                            name: SealedBytes::public(b"Room".to_vec()),
                            description: None,
                        };
                    } else {
                        c.privacy_mode = PrivacyMode::Private;
                        c.display = RoomDisplayMetadata {
                            name: SealedBytes::private(vec![7; 8], [0; 12], 1, 8),
                            description: None,
                        };
                    }
                }
                7 => {
                    c.max_recent_messages = rng.gen_range(1..8);
                    c.max_members = rng.gen_range(2..8);
                }
                _ => {
                    // Back to a sane open policy.
                    c.privacy_mode = PrivacyMode::Public;
                    c.display = RoomDisplayMetadata {
                        name: SealedBytes::public(b"Room".to_vec()),
                        description: None,
                    };
                    c.public_admission =
                        Some(river_core::room_state::provisional::PublicRoomPolicy {
                            listed: false,
                            max_provisional: rng.gen_range(1..=4),
                            max_provisional_messages: rng.gen_range(1..=6),
                            max_provisional_bans: rng.gen_range(0..=4),
                            pow: Some(PowPolicy {
                                difficulty_bits: rng.gen_range(0..=5),
                                epoch: rng.gen_range(0..3),
                            }),
                        });
                }
            }
            ChatRoomStateV1Delta {
                configuration: Some(AuthorizedConfigurationV1::new(c, &w.owner_sk)),
                ..Default::default()
            }
        }
        // Sponsorship: the owner or a present member invites a provisional
        // key (with the inviter's chain), with a message by the new member.
        10..=11 => {
            // Keys 0..3 are sponsored; op 15 shadows any key with a forged
            // record, so a sponsored key (later evidence) meets a forged
            // record for its id: the member-member collision.
            let j = rng.gen_range(0..np / 2);
            let inviter = pick(rng, &present);
            let (inviter_id, inviter_sk, mut members) = match inviter {
                None => (w.owner_id, &w.owner_sk, Vec::new()),
                Some(i) => (
                    w.pool[i].id,
                    &w.pool[i].sk,
                    w.chain(i).iter().map(|&c| w.pool[c].auth.clone()).collect(),
                ),
            };
            members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: w.owner_id,
                    invited_by: inviter_id,
                    member_vk: w.prov[j].verifying_key(),
                },
                inviter_sk,
            ));
            ChatRoomStateV1Delta {
                members: Some(MembersDelta::new(members)),
                recent_messages: Some(vec![prov_msg(j, t, &format!("sponsored {j}@{t}"))]),
                ..Default::default()
            }
        }
        // A provisional ban by the owner, a deputy or anyone, on a
        // provisional id (or, now and then, a pool member's).
        12..=13 => {
            let target = if rng.gen_bool(0.85) {
                w.prov_ids[rng.gen_range(0..np)]
            } else {
                w.pool[rng.gen_range(0..n)].id
            };
            let (by_id, by_sk) = if rng.gen_bool(0.4) {
                (w.owner_id, &w.owner_sk)
            } else {
                let b = rng.gen_range(0..n);
                (w.pool[b].id, &w.pool[b].sk)
            };
            let ban = AuthorizedProvisionalBan::new(
                &w.params.owner,
                ProvisionalBan {
                    banned_by: by_id,
                    banned_at: (w.base_time + Duration::from_secs(t)).into(),
                    target,
                },
                by_sk,
            );
            ChatRoomStateV1Delta {
                provisional: Some(ProvisionalDelta {
                    entries: vec![],
                    bans: vec![ban],
                }),
                ..Default::default()
            }
        }
        // A `UserBan` on a provisional id by the owner or a pool member.
        14 => {
            let target = w.prov_ids[rng.gen_range(0..np)];
            let (by_id, by_sk) = if rng.gen_bool(0.5) {
                (w.owner_id, &w.owner_sk)
            } else {
                let b = rng.gen_range(0..n);
                (w.pool[b].id, &w.pool[b].sk)
            };
            let ban = UserBan {
                owner_member_id: w.owner_id,
                banned_at: (w.base_time + Duration::from_secs(t)).into(),
                banned_user: target,
            };
            ChatRoomStateV1Delta {
                bans: Some(vec![AuthorizedUserBan::new(ban, by_id, by_sk)]),
                ..Default::default()
            }
        }
        // A forged collision: a present member invites a forged key with a
        // provisional member's id, keeps it with a DM, and sometimes bans the id.
        15..=16 => {
            let Some(p) = pick(rng, &present) else {
                return ChatRoomStateV1Delta::default();
            };
            // A provisional or sponsored key's id, or (now and then) a pool
            // member's: the forged record then collides with a member who
            // has a record, messages and member_info.
            let pool_victim = (0..n)
                .filter(|&v| v != p && w.pool_forged[v].is_some())
                .collect::<Vec<_>>();
            let (victim_id, forged) = match pick(rng, &pool_victim) {
                Some(v) if rng.gen_bool(0.3) => (w.pool[v].id, w.pool_forged[v].unwrap()),
                _ => {
                    let j = rng.gen_range(0..np);
                    (w.prov_ids[j], w.forged[j])
                }
            };
            let mut members: Vec<AuthorizedMember> =
                w.chain(p).iter().map(|&c| w.pool[c].auth.clone()).collect();
            members.push(AuthorizedMember::new(
                Member {
                    owner_member_id: w.owner_id,
                    invited_by: w.pool[p].id,
                    member_vk: forged,
                },
                &w.pool[p].sk,
            ));
            let dm = sign_direct_message(
                &w.pool[p].sk,
                w.pool[p].id,
                victim_id,
                &w.params.owner,
                t,
                b"x".to_vec(),
            )
            .unwrap();
            let bans = rng.gen_bool(0.4).then(|| {
                vec![AuthorizedUserBan::new(
                    UserBan {
                        owner_member_id: w.owner_id,
                        banned_at: (w.base_time + Duration::from_secs(t)).into(),
                        banned_user: victim_id,
                    },
                    w.pool[p].id,
                    &w.pool[p].sk,
                )]
            });
            ChatRoomStateV1Delta {
                members: Some(MembersDelta::new(members)),
                direct_messages: Some(DirectMessagesDelta {
                    new_messages: vec![dm],
                    advanced_purges: vec![],
                }),
                bans,
                ..Default::default()
            }
        }
        // The owner lists deputies (a pool member, sometimes a provisional id).
        17 => {
            let v = clock.info_version.entry(n + np).or_insert(0);
            *v += 1;
            let mut info = MemberInfo::new_public(w.owner_id, *v + 100, "owner".to_string());
            let d = if rng.gen_bool(0.2) {
                w.prov_ids[rng.gen_range(0..np)]
            } else {
                w.pool[rng.gen_range(0..n)].id
            };
            info.deputies = vec![d];
            ChatRoomStateV1Delta {
                member_info: Some(vec![AuthorizedMemberInfo::new(info, &w.owner_sk)]),
                ..Default::default()
            }
        }
        // The owner bans a pool member (their subtree, DMs and bans go).
        18 => ChatRoomStateV1Delta {
            bans: Some(vec![sign_ban(w, None, rng.gen_range(0..n), t)]),
            ..Default::default()
        },
        // A sponsored provisional key banned directly by its inviter or by
        // an owner deputy (a `UserBan` that moves its record to ban evidence
        // under its own key), sometimes with the key's entry, `member_info`
        // and a message in the same delta. Only an owner or deputy ban keeps
        // the key out; the inviter's ban does not (Ian, 2026-11-22). The
        // merge laws are what is checked here, whichever way P2 decides.
        20 => {
            let j = rng.gen_range(0..np / 2);
            let Some(record) = state
                .members
                .members
                .iter()
                .find(|m| m.member.id() == w.prov_ids[j])
            else {
                return ChatRoomStateV1Delta::default();
            };
            let inviter = record.member.invited_by;
            let deputies = state.member_info.deputies_of(w.owner_id);
            let issuer = if inviter != w.owner_id && rng.gen_bool(0.6) {
                w.pool.iter().position(|p| p.id == inviter)
            } else {
                (0..n).find(|&i| deputies.contains(&w.pool[i].id))
            };
            let Some(b) = issuer else {
                return ChatRoomStateV1Delta::default();
            };
            let ban = AuthorizedUserBan::new(
                UserBan {
                    owner_member_id: w.owner_id,
                    banned_at: (w.base_time + Duration::from_secs(t)).into(),
                    banned_user: w.prov_ids[j],
                },
                w.pool[b].id,
                &w.pool[b].sk,
            );
            let mut d = ChatRoomStateV1Delta {
                bans: Some(vec![ban]),
                ..Default::default()
            };
            if let Some(pow) = cfg.public_admission.as_ref().and_then(|p| p.pow.clone()) {
                if rng.gen_bool(0.5) {
                    let nonce = (0u64..)
                        .find(|nn| {
                            river_core::room_state::provisional::leading_zero_bits(
                                &river_core::room_state::provisional::pow_hash(
                                    &w.params.owner,
                                    &w.prov[j].verifying_key(),
                                    pow.epoch,
                                    *nn,
                                ),
                            ) >= pow.difficulty_bits as u32
                        })
                        .unwrap();
                    d.provisional = Some(ProvisionalDelta {
                        entries: vec![AuthorizedProvisionalMember::new(
                            &w.params.owner,
                            ProvisionalMember {
                                member_vk: w.prov[j].verifying_key(),
                                evidence: AdmissionEvidence::Pow { nonce },
                            },
                            &w.prov[j],
                        )],
                        bans: vec![],
                    });
                    d.recent_messages = Some(vec![prov_msg(j, t, &format!("back {j}@{t}"))]);
                }
            }
            d
        }
        // A pool member (re)joins with a message, so members and provisional
        // authors compete for the window.
        _ => {
            let i = rng.gen_range(0..n);
            let chain = w.chain(i);
            let members: Vec<AuthorizedMember> =
                chain.iter().map(|&c| w.pool[c].auth.clone()).collect();
            let msgs = chain
                .iter()
                .map(|&c| w.msg(Some(c), t, &format!("pj {c}@{t}")))
                .collect();
            ChatRoomStateV1Delta {
                members: Some(MembersDelta::new(members)),
                recent_messages: Some(msgs),
                ..Default::default()
            }
        }
    }
}

/// A key whose `MemberId` equals `victim`'s and whose bytes differ (see the
/// `MemberId` docs), ordering after `victim`'s bytes when `after` is set and
/// before them otherwise, or `None` if none is found. It has no secret key.
/// Both orders are generated: a read of the first or the last record stored
/// for an id is caught only by the order that puts the wrong one there.
fn forged_vk_with_id_of(
    victim: &ed25519_dalek::VerifyingKey,
    after: bool,
) -> Option<ed25519_dalek::VerifyingKey> {
    let target: MemberId = victim.into();
    let base = victim.to_bytes();
    for i in 0..31 {
        let mut bytes = base;
        if after {
            if bytes[i] == 255 || bytes[i + 1] < 31 {
                continue;
            }
            bytes[i] += 1;
            bytes[i + 1] -= 31;
        } else {
            if bytes[i] == 0 || bytes[i + 1] > 255 - 31 {
                continue;
            }
            bytes[i] -= 1;
            bytes[i + 1] += 31;
        }
        if let Ok(vk) = ed25519_dalek::VerifyingKey::from_bytes(&bytes) {
            if MemberId::from(&vk) == target && vk != *victim {
                return Some(vk);
            }
        }
    }
    None
}

fn apply(
    state: &mut ChatRoomStateV1,
    params: &ChatRoomParametersV1,
    d: ChatRoomStateV1Delta,
) -> bool {
    let shape = shape_of(&d);
    STATS.with(|s| *s.borrow_mut().produced.entry(shape.clone()).or_default() += 1);
    let parent = state.clone();
    let mut next = state.clone();
    #[cfg(feature = "pq-kem")]
    let pq_in = d.secrets.clone();
    match next.apply_delta(&parent, params, &Some(d)) {
        Ok(()) if next.verify(&next, params).is_ok() => {
            #[cfg(feature = "pq-kem")]
            count_pq_effects(&parent, pq_in.as_ref(), &next);
            check_idempotent(&next, params, "apply");
            *state = next;
            STATS.with(|s| *s.borrow_mut().accepted.entry(shape).or_default() += 1);
            true
        }
        _ => false, // a real peer rejects it and keeps its state
    }
}

/// What an accepted apply did to post-quantum records (see [`PqStats`]).
#[cfg(feature = "pq-kem")]
fn count_pq_effects(
    before: &ChatRoomStateV1,
    delta: Option<&river_core::room_state::secret::SecretsDelta>,
    after: &ChatRoomStateV1,
) {
    use river_core::pq_wire::kem_public_key_digest;
    use std::collections::BTreeSet;
    let v1_in: BTreeSet<(u32, MemberId)> = before
        .secrets
        .encrypted_secrets
        .iter()
        .chain(delta.iter().flat_map(|d| &d.new_encrypted_secrets))
        .map(|b| (b.secret.secret_version, b.secret.member_id))
        .collect();
    let v1_out: BTreeSet<(u32, MemberId)> = after
        .secrets
        .encrypted_secrets
        .iter()
        .map(|b| (b.secret.secret_version, b.secret.member_id))
        .collect();
    let superseded = after.secrets.encrypted_secrets_v2.iter().any(|b| {
        let k = (b.secret.secret_version, b.secret.member_id);
        v1_in.contains(&k) && !v1_out.contains(&k)
    });
    // A wrap or blob held or delivered for a member whose canonical key, after
    // the apply, has another digest, and gone afterwards.
    let current_digest = |id: MemberId| {
        after
            .member_info
            .kem_public_key_of(id)
            .map(kem_public_key_digest)
    };
    let stale = |id: MemberId, digest| current_digest(id).is_some_and(|c| c != digest);
    let dropped_wrap = before
        .secrets
        .member_key_wraps
        .iter()
        .chain(delta.iter().flat_map(|d| &d.new_member_key_wraps))
        .any(|w| {
            stale(w.wrap.member_id, w.wrap.recipient_key_digest)
                && !after.secrets.member_key_wraps.contains(w)
        });
    let dropped_blob = before
        .secrets
        .encrypted_secrets_v2
        .iter()
        .chain(delta.iter().flat_map(|d| &d.new_encrypted_secrets_v2))
        .any(|b| {
            stale(b.secret.member_id, b.secret.recipient_key_digest)
                && !after.secrets.encrypted_secrets_v2.contains(b)
        });
    STATS.with(|s| {
        let mut s = s.borrow_mut();
        s.pq.v1_superseded_by_v2 += superseded as usize;
        s.pq.dropped_for_stale_key += (dropped_wrap || dropped_blob) as usize;
    });
}

/// Whether two states hold different wraps for one member, or different v2
/// blobs for one (version, member).
#[cfg(feature = "pq-kem")]
fn contested_pq_records(a: &ChatRoomStateV1, b: &ChatRoomStateV1) -> bool {
    let wraps = |s: &ChatRoomStateV1| -> HashMap<MemberId, Vec<u8>> {
        s.secrets
            .member_key_wraps
            .iter()
            .map(|w| (w.wrap.member_id, ser_any(w)))
            .collect()
    };
    let blobs = |s: &ChatRoomStateV1| -> HashMap<(u32, MemberId), Vec<u8>> {
        s.secrets
            .encrypted_secrets_v2
            .iter()
            .map(|b| ((b.secret.secret_version, b.secret.member_id), ser_any(b)))
            .collect()
    };
    let (wa, wb, ba, bb) = (wraps(a), wraps(b), blobs(a), blobs(b));
    wa.iter().any(|(k, v)| wb.get(k).is_some_and(|o| o != v))
        || ba.iter().any(|(k, v)| bb.get(k).is_some_and(|o| o != v))
}

#[cfg(feature = "pq-kem")]
fn ser_any<T: serde::Serialize>(t: &T) -> Vec<u8> {
    let mut v = vec![];
    ciborium::ser::into_writer(t, &mut v).unwrap();
    v
}

fn merge(
    a: &ChatRoomStateV1,
    b: &ChatRoomStateV1,
    p: &ChatRoomParametersV1,
) -> Result<ChatRoomStateV1, String> {
    let mut s = a.clone();
    let parent = s.clone();
    if let Err(e) = s.merge(&parent, p, b) {
        STATS.with(|st| {
            let mut st = st.borrow_mut();
            st.merge_rejections += 1;
            // Until freenet/river#703 honest peers produced one rejection: a
            // ban delta over a `max_user_bans` the receiver had already
            // lowered (the `BansV1::apply_delta` flood guard). The guard now
            // has a floor above every shape's cap, so honest merges are never
            // rejected; the split is kept to name a flood-guard rejection if
            // one comes back.
            if !e.contains("refusing to process a flood") {
                st.other_merge_rejections += 1;
            }
        });
        return Err(e);
    }
    s.verify(&s, p)
        .map_err(|e| format!("merged state fails verify: {e}"))?;
    check_idempotent(&s, p, "merge");
    // `ChatRoomStateV1::merge` skips the open-horizon pass when it cannot
    // change the result; check that claim against the open pass itself.
    let open = a.summarize(a, p).without_retention_horizons();
    let mut o = a.clone();
    if o.apply_delta(a, p, &b.delta(b, p, &open)).is_ok() && ser(&o) != ser(&s) {
        NOT_IDEMPOTENT.with(|v| {
            v.borrow_mut()
                .push("merge differs from the open-horizon merge".to_string())
        });
    }
    Ok(s)
}

fn ser(s: &ChatRoomStateV1) -> Vec<u8> {
    let mut v = vec![];
    ciborium::ser::into_writer(s, &mut v).unwrap();
    v
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    /// Every operation is one an honest client would send in its own view.
    Honest,
    /// Any pool member may also sign bans on anyone, present or not. Every
    /// record is still validly signed by its claimed author: this is what a
    /// current or former member can produce at will, not a forgery.
    Adversarial,
    /// Adversarial, plus the ban shapes review round 5 found the generator
    /// never produced: several bans in one delta (chains, mutual pairs,
    /// 3-cycles), ancestor bans, a deputy grant and a ban under it in one
    /// delta, far-future sybil cycles under ban-cap pressure, owner bans on
    /// banned members, self-removing bans, joins that push the room over
    /// `max_members` together with a ban, and a removed member replaying their
    /// own record with a counter-ban. See `random_op_ext`.
    Extended,
    /// Public-room open admission (freenet/river#974): entries, policy
    /// changes, sponsorship, provisional bans, forged `MemberId` collisions.
    /// See `random_op_prov`.
    Provisional,
    /// Honest operations, but fork B's owner device bumps the configuration
    /// version from the same base as fork A's, so the two forks can hold
    /// different owner-signed configurations at an EQUAL version
    /// (freenet/river#703 defect 1).
    Collide,
    /// Honest operations plus the fields the other modes never touch:
    /// secret rotations (version records and per-member blobs), the owner
    /// making the room private, private messages, direct messages and
    /// recipient purges, and upgrade pointers. See `random_op_rich`.
    Rich,
    /// `Rich`, plus post-quantum secret distribution (freenet/river#43): KEM
    /// keys in `member_info` (replaced, missing, invalid, misshaped), key
    /// wraps and v2 blobs from `owner_distribution` at rotations and
    /// back-fills, stale distributions, and v1 blobs beside them. A separate
    /// mode so `Rich`'s draws, and its pinned seed, stay as they are. See
    /// `random_op_pq`.
    #[cfg_attr(not(feature = "pq-kem"), allow(dead_code))]
    RichPq,
}

/// Shapes: (pool size, common-prefix ops, ops per fork, max_recent_messages,
/// max_user_bans). Small caps force inactivity pruning and ban-cap eviction,
/// which is where divergence comes from. The last shape starts at
/// `max_recent_messages = 1`, so nearly every configuration change RAISES the
/// cap: the case where a receiver's retention horizon, computed against its
/// own pre-merge cap, withholds messages the merged cap keeps
/// (freenet/river#703 defect 3).
const SHAPES: [(usize, usize, usize, usize, usize); 4] = [
    (6, 8, 8, 4, 3),
    (8, 12, 12, 3, 2),
    (5, 4, 16, 2, 5),
    (6, 8, 8, 1, 3),
];

/// Build two forks from a common prefix.
fn fork_pair(
    seed: u64,
    shape: (usize, usize, usize, usize, usize),
    mode: Mode,
) -> (World, ChatRoomStateV1, ChatRoomStateV1) {
    let (w, _base, a, b) = fork_pair_with_base(seed, shape, mode);
    (w, a, b)
}

/// [`fork_pair`], also returning the common state the forks split from.
fn fork_pair_with_base(
    seed: u64,
    shape: (usize, usize, usize, usize, usize),
    mode: Mode,
) -> (World, ChatRoomStateV1, ChatRoomStateV1, ChatRoomStateV1) {
    let (pool, prefix, fork_ops, cap, bans) = shape;
    let mut rng = StdRng::seed_from_u64(seed);
    let w = World::new(&mut rng, pool);
    let mut base = w.initial_state(cap, bans, mode);
    let mut clock = ForkClock::default();
    let mut t = 0u64;
    for _ in 0..prefix {
        t += 1;
        let d = op_for(&w, &mut rng, &base, &mut clock, t, mode);
        apply(&mut base, &w.params, d);
    }
    let (mut a, mut b) = (base.clone(), base.clone());
    let (mut ca, mut cb) = (clock.clone(), clock);
    // Offset fork B's member_info and configuration versions so the two
    // forks' re-signed records differ, as two devices' would. Only members
    // already known at the split get the offset; one first seen after it
    // starts at version 1 on both forks, and the rank tie-break settles it.
    for v in cb.info_version.values_mut() {
        *v += 1000;
    }
    cb.config_offset = if mode == Mode::Collide { 0 } else { 1000 };
    for _ in 0..fork_ops {
        t += 1;
        let d = op_for(&w, &mut rng, &a, &mut ca, t, mode);
        apply(&mut a, &w.params, d);
        t += 1;
        let d = op_for(&w, &mut rng, &b, &mut cb, t, mode);
        apply(&mut b, &w.params, d);
    }
    (w, base, a, b)
}

/// How a fork pair ends after gossiping both ways.
enum Ending {
    Converged,
    /// A merge still fails on the last exchange: a PERMANENT rejection, which
    /// is #423 itself.
    Rejecting(String),
    /// Every merge succeeds but the peers still differ. See the adversarial
    /// test for the one residual shape this is known to take.
    SilentlyDiverged,
}

/// The top-level fields on which two states differ.
fn differing_fields(a: &ChatRoomStateV1, b: &ChatRoomStateV1) -> Vec<&'static str> {
    fn f<T: serde::Serialize>(t: &T) -> Vec<u8> {
        let mut v = vec![];
        ciborium::ser::into_writer(t, &mut v).unwrap();
        v
    }
    let mut out = Vec::new();
    let checks: [(&str, bool); 11] = [
        ("configuration", f(&a.configuration) != f(&b.configuration)),
        ("bans", f(&a.bans) != f(&b.bans)),
        ("members", f(&a.members) != f(&b.members)),
        ("ban_evidence", f(&a.ban_evidence) != f(&b.ban_evidence)),
        ("provisional", f(&a.provisional) != f(&b.provisional)),
        ("member_info", f(&a.member_info) != f(&b.member_info)),
        ("secrets", f(&a.secrets) != f(&b.secrets)),
        (
            "recent_messages",
            f(&a.recent_messages) != f(&b.recent_messages),
        ),
        (
            "direct_messages",
            f(&a.direct_messages) != f(&b.direct_messages),
        ),
        ("upgrade", f(&a.upgrade) != f(&b.upgrade)),
        ("version", f(&a.version) != f(&b.version)),
    ];
    for (name, differs) in checks {
        if differs {
            out.push(name);
        }
    }
    out
}

/// Associativity (`merge(merge(A, B), C) == merge(A, merge(B, C))`) is NOT
/// checked, deliberately: a room keeps a bounded window (newest
/// `max_recent_messages`, `max_members`, `max_user_bans`), and a bounded
/// window cannot be associative once anything can later free a slot. Two
/// minimal cases, cap 1, each peer holding one record:
///
/// * A = {P's message @1}, B = {Q's message @2}, C = {owner's ban on Q}.
///   `(AB)C` drops P's message when AB keeps only @2, then the ban empties
///   the window; `A(BC)` keeps P's message. No merge rule can recover a record
///   an earlier merge discarded.
/// * No removal: A = {msg @1}, B = {msg @2}, C raises the cap to 2. `(AB)C`
///   holds {@2}; `A(BC)` holds {@1, @2}.
///
/// Both are structural, not a River bug; the law is being revisited in
/// freenet-core (freenet/river#703). Commutativity, which these tests
/// do assert, holds.
///
/// Gossip both ways until the two peers agree. A peer whose merge fails keeps
/// its own state, exactly as a node does.
///
/// Also returns whether the FIRST exchange was commutative: freenet-core's
/// merge-law verifier compares `merge(A, B)` with `merge(B, A)` after ONE
/// exchange (`state_commutativity`), and a difference there is an
/// enforceable violation even when the next exchange heals it
/// (freenet/river#703). `Some(fields)` names the fields that differed.
fn ending(w: &World, a: &ChatRoomStateV1, b: &ChatRoomStateV1) -> (Ending, Option<String>) {
    let (mut x, mut y) = (a.clone(), b.clone());
    let mut last_err = None;
    let mut not_commutative = None;
    for round in 0..6 {
        if ser(&x) == ser(&y) {
            return (Ending::Converged, not_commutative);
        }
        last_err = None;
        let (rx, ry) = (merge(&x, &y, &w.params), merge(&y, &x, &w.params));
        if round == 0 {
            match (&rx, &ry) {
                (Ok(nx), Ok(ny)) if ser(nx) != ser(ny) => {
                    not_commutative = Some(differing_fields(nx, ny).join("+"));
                }
                (Err(_), _) | (_, Err(_)) => {
                    not_commutative = Some("rejected".to_string());
                }
                _ => {}
            }
        }
        let nx = match rx {
            Ok(s) => s,
            Err(e) => {
                last_err = Some(e);
                x.clone()
            }
        };
        let ny = match ry {
            Ok(s) => s,
            Err(e) => {
                last_err = Some(e);
                y.clone()
            }
        };
        x = nx;
        y = ny;
    }
    let end = if ser(&x) == ser(&y) {
        Ending::Converged
    } else {
        match last_err {
            Some(e) => Ending::Rejecting(e),
            None => Ending::SilentlyDiverged,
        }
    };
    (end, not_commutative)
}

fn seeds_from_env(default: u64) -> u64 {
    std::env::var("FORK_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

/// `FORK_SEEDS=N` seeds starting at `FORK_SEED_BASE` (default 0), so a run
/// can cover a range no earlier run did (`FORK_SEED_BASE=100000`).
fn default_seeds(n: u64) -> Vec<(u64, usize)> {
    let base: u64 = std::env::var("FORK_SEED_BASE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (base..base + n)
        .flat_map(|s| (0..SHAPES.len()).map(move |sh| (s, sh)))
        .collect()
}

/// Every way a set of fork pairs failed, each as a readable line.
#[derive(Default)]
struct Failures {
    /// Permanent rejections (#423).
    rejecting: Vec<String>,
    /// Silent divergence, or cleanup that was not idempotent at some apply or
    /// merge (with the reason).
    silent: Vec<String>,
    /// First exchanges where `merge(A, B) != merge(B, A)` (freenet/river#703).
    not_commutative: Vec<String>,
}

impl Failures {
    fn is_empty(&self) -> bool {
        self.rejecting.is_empty() && self.silent.is_empty() && self.not_commutative.is_empty()
    }

    /// How many first exchanges were not commutative, per differing-field set.
    fn not_commutative_by_cause(&self) -> std::collections::BTreeMap<String, usize> {
        let mut by = std::collections::BTreeMap::new();
        for line in &self.not_commutative {
            let cause = line.rsplit(": ").next().unwrap_or("").to_string();
            *by.entry(cause).or_default() += 1;
        }
        by
    }

    fn report(&self, what: &str, runs: usize) -> String {
        format!(
            "{what} fork pairs that fail, of {runs}:\nPERMANENTLY REJECTING:\n{}\nsilent or non-idempotent:\n{}\nnot one-shot commutative ({} by cause {:?}):\n{}",
            self.rejecting.join("\n"),
            self.silent.join("\n"),
            self.not_commutative.len(),
            self.not_commutative_by_cause(),
            self.not_commutative.join("\n"),
        )
    }
}

/// Whether the two states hold DIFFERENT records for one member id. Each peer
/// keeps the record it took first (`MembersV1::resolve_records`): a different
/// member record for a held id, and a record under another key for an id it
/// holds as a member or as ban evidence, is skipped. A `MemberId` is a
/// non-cryptographic hash, so two keys can share one, and two peers that took
/// different keys first keep them. Such a pair does not converge on that
/// member, and the tests count it apart instead of as a failure
/// (freenet/river#703); it must still never be refused, and every state must
/// verify and be a cleanup fixpoint.
fn hold_different_records_for_one_member(a: &ChatRoomStateV1, b: &ChatRoomStateV1) -> bool {
    let members: std::collections::HashMap<MemberId, &AuthorizedMember> = a
        .members
        .members
        .iter()
        .map(|m| (m.member.id(), m))
        .collect();
    let keys =
        |s: &ChatRoomStateV1| -> std::collections::HashMap<MemberId, ed25519_dalek::VerifyingKey> {
            s.members
                .members
                .iter()
                .chain(&s.ban_evidence.members)
                .map(|m| (m.member.id(), m.member.member_vk))
                .collect()
        };
    let (ka, kb) = (keys(a), keys(b));
    b.members
        .members
        .iter()
        .any(|m| members.get(&m.member.id()).is_some_and(|h| *h != m))
        || kb
            .iter()
            .any(|(id, vk)| ka.get(id).is_some_and(|other| other != vk))
}

/// The ids two states hold different records for (different keys, or a
/// different member record under one key), with every id invited under them
/// in either state.
fn contested_ids(a: &ChatRoomStateV1, b: &ChatRoomStateV1) -> std::collections::HashSet<MemberId> {
    let records = |s: &ChatRoomStateV1| -> Vec<AuthorizedMember> {
        s.members
            .members
            .iter()
            .chain(&s.ban_evidence.members)
            .cloned()
            .collect()
    };
    let (ra, rb) = (records(a), records(b));
    let mut by_id: std::collections::HashMap<MemberId, Vec<&AuthorizedMember>> =
        std::collections::HashMap::new();
    for m in ra.iter().chain(&rb) {
        by_id.entry(m.member.id()).or_default().push(m);
    }
    let mut out: std::collections::HashSet<MemberId> = by_id
        .iter()
        .filter(|(_, rs)| {
            rs.iter()
                .any(|r| r.member.member_vk != rs[0].member.member_vk)
        })
        .map(|(id, _)| *id)
        .collect();
    let in_members = |s: &ChatRoomStateV1, m: &AuthorizedMember| s.members.members.contains(m);
    for m in &rb {
        if a.members
            .members
            .iter()
            .any(|h| h.member.id() == m.member.id() && h != m)
            && in_members(b, m)
        {
            out.insert(m.member.id());
        }
    }
    loop {
        let before = out.len();
        for m in ra.iter().chain(&rb) {
            if out.contains(&m.member.invited_by) {
                out.insert(m.member.id());
            }
        }
        if out.len() == before {
            break;
        }
    }
    out
}

/// `s` without what is tied to the ids in `contested`: their member and
/// evidence records, `member_info`, messages, DMs and purge records they
/// sent or received, bans they issued or that name them, provisional entries
/// and bans for them, and secret blobs for them.
fn without_contested(
    s: &ChatRoomStateV1,
    contested: &std::collections::HashSet<MemberId>,
) -> ChatRoomStateV1 {
    let mut s = s.clone();
    let c = |id: &MemberId| contested.contains(id);
    s.members.members.retain(|m| !c(&m.member.id()));
    s.ban_evidence.members.retain(|m| !c(&m.member.id()));
    s.member_info
        .member_info
        .retain(|i| !c(&i.member_info.member_id));
    s.recent_messages.messages.retain(|m| !c(&m.message.author));
    s.direct_messages
        .messages
        .retain(|m| !c(&m.message.sender) && !c(&m.message.recipient));
    s.direct_messages.purges.retain(|p| !c(&p.recipient_id));
    s.bans
        .0
        .retain(|b| !c(&b.banned_by) && !c(&b.ban.banned_user));
    s.provisional.entries.retain(|e| !c(&e.member_id()));
    s.provisional
        .bans
        .retain(|b| !c(&b.ban.banned_by) && !c(&b.ban.target));
    s.secrets
        .encrypted_secrets
        .retain(|e| !c(&e.secret.member_id));
    s
}

/// A pair holding different records for some ids (see
/// `hold_different_records_for_one_member`): such a pair does not converge
/// on those ids, and the difference is not confined to them. The side that
/// holds the other key lacks the contested member's messages, so its message
/// window reaches further back and keeps members the other side prunes; bans
/// the contested member issued take effect on one side only. What must hold
/// is that the pair settles: after gossip, one more exchange in both
/// directions leaves both states unchanged, with no merge refused. The
/// fields that still differ outside the contested ids are reported under
/// `FORK_CONTESTED_REPORT` (freenet/river#991 tracks closing the split).
fn contested_converges(w: &World, a: &ChatRoomStateV1, b: &ChatRoomStateV1) -> Result<(), String> {
    let (mut x, mut y) = (a.clone(), b.clone());
    for _ in 0..6 {
        let (nx, ny) = match (merge(&x, &y, &w.params), merge(&y, &x, &w.params)) {
            (Ok(nx), Ok(ny)) => (nx, ny),
            _ => return Err("a merge was refused".to_string()),
        };
        x = nx;
        y = ny;
    }
    let (nx, ny) = match (merge(&x, &y, &w.params), merge(&y, &x, &w.params)) {
        (Ok(nx), Ok(ny)) => (nx, ny),
        _ => return Err("a merge was refused after gossip".to_string()),
    };
    let contested = contested_ids(a, b);
    let outside = differing_fields(
        &without_contested(&x, &contested),
        &without_contested(&y, &contested),
    );
    STATS.with(|s| {
        let mut s = s.borrow_mut();
        for f in &outside {
            *s.contested_outside.entry(f.to_string()).or_default() += 1;
        }
    });
    if std::env::var("FORK_CONTESTED_REPORT").is_ok() {
        println!("contested pair: outside the contested ids differs in {outside:?}");
    }
    if ser(&nx) != ser(&x) || ser(&ny) != ser(&y) {
        return Err(format!(
            "a pair holding different records for an id does not settle: another exchange changes {}",
            differing_fields(&nx, &x)
                .into_iter()
                .chain(differing_fields(&ny, &y))
                .collect::<Vec<_>>()
                .join("+")
        ));
    }
    Ok(())
}

fn endings(mode: Mode, seeds: &[(u64, usize)]) -> Failures {
    reset_fixpoint_counters();
    let mut out = Failures::default();
    for &(seed, shape) in seeds {
        drain_not_idempotent();
        drain_pq_violations();
        let (w, a, b) = fork_pair(seed, SHAPES[shape], mode);
        let (end, not_commutative) = ending(&w, &a, &b);
        let own_records = hold_different_records_for_one_member(&a, &b);
        STATS.with(|s| {
            let mut s = s.borrow_mut();
            s.runs += 1;
            if own_records {
                s.runs_with_two_records_for_one_member += 1;
            }
            let mut keys: std::collections::HashMap<MemberId, std::collections::HashSet<[u8; 32]>> =
                std::collections::HashMap::new();
            for m in [&a, &b]
                .iter()
                .flat_map(|st| st.members.members.iter().chain(&st.ban_evidence.members))
            {
                keys.entry(m.member.id())
                    .or_default()
                    .insert(m.member.member_vk.to_bytes());
            }
            if keys.values().any(|k| k.len() > 1) {
                s.runs_with_shared_id += 1;
                if std::env::var("FORK_PRINT_SHARED").is_ok() {
                    println!("shared id: seed {seed} shape {shape}");
                }
            }
            if !a.ban_evidence.is_empty() || !b.ban_evidence.is_empty() {
                s.runs_with_evidence += 1;
            }
            if !a.provisional.entries.is_empty() || !b.provisional.entries.is_empty() {
                s.runs_with_entries += 1;
            }
            if !a.provisional.bans.is_empty() || !b.provisional.bans.is_empty() {
                s.runs_with_provisional_bans += 1;
            }
            let events = |s: &ChatRoomStateV1| -> Vec<_> {
                let held = s.recent_messages.messages.iter();
                held.filter(|m| m.message.content.is_event())
                    .map(|m| m.id())
                    .collect()
            };
            let full = |s: &ChatRoomStateV1| {
                events(s).len()
                    == s.configuration
                        .configuration
                        .max_recent_messages
                        .div_ceil(2)
            };
            if events(&a) != events(&b) && (full(&a) || full(&b)) {
                s.runs_with_a_full_event_window += 1;
            }
            #[cfg(feature = "pq-kem")]
            {
                let held = |s: &ChatRoomStateV1| {
                    !s.secrets.member_key_wraps.is_empty()
                        && !s.secrets.encrypted_secrets_v2.is_empty()
                };
                if held(&a) || held(&b) {
                    s.pq.runs_with_pq_records += 1;
                }
                if contested_pq_records(&a, &b) {
                    s.pq.runs_with_contested_pq_records += 1;
                }
            }
            let mut union: Vec<_> = a.bans.0.clone();
            union.extend(b.bans.0.iter().filter(|x| !a.bans.0.contains(x)).cloned());
            let cap = a
                .configuration
                .configuration
                .max_user_bans
                .min(b.configuration.configuration.max_user_bans);
            let owner_bans = union.iter().filter(|x| x.banned_by == w.owner_id).count();
            if union.len() > cap && owner_bans > 0 && owner_bans < union.len() {
                s.runs_over_ban_cap_with_both_pools += 1;
            }
        });
        let pq = drain_pq_violations();
        if !pq.is_empty() {
            out.silent.push(format!(
                "seed {seed} shape {shape}: PQ rule broken {} times, first {}",
                pq.len(),
                pq[0]
            ));
            drain_not_idempotent();
            continue;
        }
        let broken = drain_not_idempotent();
        if !broken.is_empty() {
            out.silent.push(format!(
                "seed {seed} shape {shape}: cleanup not idempotent after {} ({} times)",
                broken[0],
                broken.len()
            ));
            continue;
        }
        // Such a pair keeps its own member record on each side (see
        // `hold_different_records_for_one_member`). It must still never be
        // refused or leave cleanup unsettled, and everything not tied to the
        // contested ids must still converge, with a commutative first
        // exchange (`contested_converges`).
        if own_records {
            if let Ending::Rejecting(e) = end {
                out.rejecting.push(format!(
                    "seed {seed} shape {shape}: {}",
                    &e[..e.len().min(200)]
                ));
            } else if let Err(e) = contested_converges(&w, &a, &b) {
                out.silent.push(format!("seed {seed} shape {shape}: {e}"));
            }
            continue;
        }
        if let Some(fields) = not_commutative {
            out.not_commutative
                .push(format!("seed {seed} shape {shape}: {fields}"));
        }
        match end {
            Ending::Converged => {}
            Ending::Rejecting(e) => out.rejecting.push(format!(
                "seed {seed} shape {shape}: {}",
                &e[..e.len().min(200)]
            )),
            Ending::SilentlyDiverged => out.silent.push(format!("seed {seed} shape {shape}")),
        }
    }
    assert_no_refusals(&format!("{mode:?}"));
    out
}

/// The run produced, and the contract accepted, every shape in `required`;
/// with `all_accepted`, every delta produced was accepted.
fn assert_floors(mode: Mode, stats: &Stats, required: &[&str], all_accepted: bool) {
    for shape in required {
        assert!(
            stats.accepted.get(*shape).copied().unwrap_or(0) > 0,
            "{mode:?}: no accepted `{shape}` delta: {stats:?}"
        );
    }
    if all_accepted {
        assert_eq!(
            stats.produced, stats.accepted,
            "{mode:?}: a delta was rejected"
        );
    }
}

/// Honest divergence: every fork pair must fully converge, with the first
/// exchange already commutative and no merge rejected. `FORK_SEEDS=N` runs
/// more (0 of 4000 failed at N=1000, freenet/river#703).
#[test]
fn honest_forks_always_converge() {
    let seeds = default_seeds(seeds_from_env(3));
    let failures = endings(Mode::Honest, &seeds);
    let stats = take_stats();
    assert_floors(
        Mode::Honest,
        &stats,
        &["bans1", "config", "info", "members+info+msgs", "msgs"],
        true,
    );
    assert!(
        stats.runs_over_ban_cap_with_both_pools > 0,
        "no run put both ban pools over the cap: {stats:?}"
    );
    // The full report first: it names every failing pair and its cause,
    // which a bare rejection count does not.
    assert!(
        failures.is_empty(),
        "{}",
        failures.report("honest", seeds.len())
    );
    assert_eq!(
        stats.merge_rejections,
        0,
        "an honest merge was rejected ({} by the flood guard): {stats:?}",
        stats.merge_rejections - stats.other_merge_rejections
    );
}

/// Adversarial-but-validly-signed divergence must never end in a PERMANENT
/// REJECTION (#423). The pinned seeds are pairs that did exactly that before
/// the fix, each with "Banning member not found in member list", so this test
/// fails on that code even at the default seed count.
///
/// The pinned seeds are only meaningful while `random_op` draws from the RNG
/// in exactly the order it does today (`StdRng` under the committed
/// `Cargo.lock`). If you change the generator or bump `rand`, re-check that
/// they still fail on the pre-fix code, or pick new ones: `FORK_SEEDS=1000`
/// against `a3e63c8c`'s `ban.rs` lists them.
///
/// Silent divergence (every merge succeeds, the states differ) must not
/// happen either. With the apply-time orphaned-ban drop (#702 review rounds
/// 1-3) it did, in 6 of 3006 pairs at `FORK_SEEDS=1000`: a member kept on
/// one peer only by the banner prune exemption, dropped as orphaned on the
/// other. Since bans are resolved from converged state
/// (`MembersV1::resolve_bans`) and nothing is dropped at apply time, the same
/// run finds 0.
#[test]
fn adversarial_forks_never_permanently_reject_each_other() {
    let mut seeds = default_seeds(seeds_from_env(3));
    seeds.extend([(40, 1), (60, 2), (83, 2), (201, 2), (252, 2), (292, 2)]);
    let failures = endings(Mode::Adversarial, &seeds);
    let stats = take_stats();
    assert_floors(
        Mode::Adversarial,
        &stats,
        &["bans1", "config", "info", "members+info+msgs", "msgs"],
        true,
    );
    assert!(
        stats.runs_with_evidence > 0,
        "no run held ban evidence: {stats:?}"
    );
    assert!(
        stats.runs_over_ban_cap_with_both_pools > 0,
        "no run put both ban pools over the cap: {stats:?}"
    );
    assert!(
        failures.is_empty(),
        "{}",
        failures.report("adversarial", seeds.len())
    );
}

/// `Mode::Extended` (review round 5): the ban shapes the adversarial mode
/// never produced. Every pair must converge, and cleanup must be a fixpoint
/// after every apply and merge.
#[test]
fn extended_forks_converge_and_cleanup_is_idempotent() {
    let mut seeds = default_seeds(seeds_from_env(3));
    // Two ban-evidence records for one member from different inviters, one
    // whose inviter the merge removes: not one-shot commutative before
    // `BanEvidenceV1::apply_delta` stopped letting an unresolvable held
    // record block a resolvable one (freenet/river#703). Only
    // meaningful while `random_op_ext` draws as it does today.
    seeds.push((272, 2));
    // A record kept as ban evidence only because an owner-removed descendant
    // referenced it: kept by cleanup but unreferenced for `verify`, until
    // cleanup walked references through the keepable records only.
    seeds.push((121, 2));
    let failures = endings(Mode::Extended, &seeds);
    let stats = take_stats();
    assert_floors(
        Mode::Extended,
        &stats,
        &[
            "bans1",
            "bans2",
            "bans3",
            "bans1+info",
            "bans1+members",
            "bans1+members+msgs",
            "members+info+msgs",
            // Only `random_op_ext`'s second-record shape (op 9) produces it.
            "members+msgs",
        ],
        false,
    );
    assert!(
        stats.runs_with_evidence > 0,
        "no run held ban evidence: {stats:?}"
    );
    // Op 9 still produces forks holding different records for
    // one member, which must merge without a refusal (checked in `endings`).
    assert!(
        stats.runs_with_two_records_for_one_member > 0,
        "no run held two records for one member: {stats:?}"
    );
    assert!(
        failures.is_empty(),
        "{}",
        failures.report("extended", seeds.len())
    );
}

/// The other modes again with join events among the messages. Joins and other
/// messages are capped apart, each with its own retention horizon, and each
/// must merge the same way round whichever fork is short of which.
#[test]
fn forks_with_events_converge() {
    let seeds = default_seeds(seeds_from_env(3));
    for mode in [
        Mode::Honest,
        Mode::Adversarial,
        Mode::Extended,
        Mode::Provisional,
        Mode::Collide,
        Mode::Rich,
    ] {
        let failures = with_events(|| endings(mode, &seeds));
        let stats = take_stats();
        assert!(
            stats.runs_with_a_full_event_window > 0,
            "{mode:?}: no fork pair was at its event cap: {stats:?}"
        );
        assert!(
            failures.is_empty(),
            "{}",
            failures.report(&format!("{mode:?} with events"), seeds.len())
        );
    }
}

/// Honest forks that also rotate secrets, make the room private, post
/// private messages, exchange and purge direct messages and publish upgrade
/// pointers: every pair converges, the first exchange is commutative, no
/// merge is rejected, and every state an apply or merge produces is a
/// fixpoint of cleanup and of `merge(S, S)` (`check_idempotent`).
#[test]
fn rich_forks_converge() {
    let mut seeds = default_seeds(seeds_from_env(3));
    // A pair whose apply removes a member in cleanup while their secret blob
    // is held: red without cleanup dropping that blob in the same apply.
    // Only meaningful while `random_op_rich` draws as it does today.
    seeds.push((30, 1));
    let failures = endings(Mode::Rich, &seeds);
    let stats = take_stats();
    assert_floors(
        Mode::Rich,
        &stats,
        &[
            "secrets", "config", "pmsgs", "dms", "purges", "upgrade", "bans1",
        ],
        false,
    );
    assert!(
        failures.is_empty(),
        "{}",
        failures.report("rich", seeds.len())
    );
    assert_eq!(
        stats.merge_rejections, 0,
        "a rich-mode merge was rejected: {stats:?}"
    );
}

/// `Mode::RichPq`: rich forks that also carry post-quantum secret records
/// (freenet/river#43). The same laws as `rich_forks_converge`, with floors
/// requiring that the runs reached each rule of `normalize_pq`: a v1 blob
/// dropped once a v2 blob covers it, wraps or blobs dropped once their
/// member's key changed, forks holding different PQ records for one member,
/// an invalid published key skipped, and distributions built against an
/// older state.
#[cfg(feature = "pq-kem")]
#[test]
fn rich_pq_forks_converge() {
    // 12 seeds: a distribution skips an invalid key only once the owner holds its own
    // key (`owner_key_pending` otherwise), which takes more runs than 3 to reach.
    let seeds = default_seeds(seeds_from_env(12));
    let failures = endings(Mode::RichPq, &seeds);
    let stats = take_stats();
    println!("rich-pq stats: {:?}", stats.pq);
    assert_floors(
        Mode::RichPq,
        &stats,
        &["secrets", "info", "pmsgs", "dms", "members+info+msgs"],
        false,
    );
    let pq = &stats.pq;
    for (what, n) in [
        ("a v1 blob superseded by a v2 blob", pq.v1_superseded_by_v2),
        (
            "a wrap or blob dropped for a stale key",
            pq.dropped_for_stale_key,
        ),
        (
            "an invalid key skipped by a distribution",
            pq.invalid_key_skipped,
        ),
        (
            "a distribution held back by an owner record with no key",
            pq.owner_key_pending,
        ),
        ("a misshaped key record", pq.misshaped_key_records),
        ("a stale distribution", pq.stale_distributions),
        ("a run ending with PQ records", pq.runs_with_pq_records),
        (
            "forks holding different PQ records for one member",
            pq.runs_with_contested_pq_records,
        ),
    ] {
        assert!(n > 0, "rich-pq: no {what}: {pq:?}");
    }
    assert!(
        failures.is_empty(),
        "{}",
        failures.report("rich-pq", seeds.len())
    );
    assert_eq!(
        stats.merge_rejections, 0,
        "a rich-pq merge was rejected: {stats:?}"
    );
}

/// freenet/river#703 defect 1: two owner devices sign DIFFERENT
/// configurations at the SAME version. Every pair must converge, and the
/// first exchange must already be commutative.
#[test]
fn colliding_owner_configurations_converge() {
    let seeds = default_seeds(seeds_from_env(3));
    // The mode is only a test of equal-version configurations if it produces
    // them: count the pairs that end their forks holding two different
    // configurations at one version.
    let colliding = seeds
        .iter()
        .filter(|&&(seed, shape)| {
            let (_, a, b) = fork_pair(seed, SHAPES[shape], Mode::Collide);
            let (ca, cb) = (&a.configuration, &b.configuration);
            ca.configuration.configuration_version == cb.configuration.configuration_version
                && ca != cb
        })
        .count();
    let _ = take_stats();
    drain_not_idempotent();
    assert!(colliding > 0, "no fork pair held colliding configurations");
    let failures = endings(Mode::Collide, &seeds);
    let stats = take_stats();
    assert_floors(
        Mode::Collide,
        &stats,
        &["bans1", "config", "info", "members+info+msgs", "msgs"],
        true,
    );
    assert!(
        failures.is_empty(),
        "{}",
        failures.report("colliding", seeds.len())
    );
}

/// A rejection reason with its ids and numbers blanked, so counts group by
/// cause.
fn reason_class(e: &str) -> String {
    let mut out = String::new();
    let mut rest = e;
    while let Some(i) = rest.find("MemberId(") {
        out.push_str(&rest[..i]);
        out.push_str("MemberId(_)");
        rest = rest[i..].split_once(')').map_or("", |(_, r)| r);
    }
    out.push_str(rest);
    let blanked: String = out
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .collect();
    blanked.chars().take(90).collect()
}

/// freenet/river#703 defect 2 (the `delta_idempotence` law): freenet-core
/// sends a delta computed against its cached belief of the receiver's
/// summary, which may predate changes the receiver has since made. Here the
/// belief is the summary of the state both forks split from, so the delta
/// re-delivers records the receiver already holds, or has since pruned,
/// alongside new ones. Every such delta from a validly-evolved peer must
/// apply, and the result must verify with cleanup at its fixpoint.
#[test]
fn stale_summary_deltas_apply() {
    let seeds = default_seeds(seeds_from_env(3));
    let mut rejected: std::collections::BTreeMap<String, usize> = Default::default();
    let mut examples: Vec<String> = Vec::new();
    let mut applied = 0usize;
    let mut changed = 0usize;
    #[allow(unused_mut)]
    let mut modes = vec![
        Mode::Honest,
        Mode::Adversarial,
        Mode::Collide,
        Mode::Extended,
        Mode::Rich,
        Mode::Provisional,
    ];
    #[cfg(feature = "pq-kem")]
    modes.push(Mode::RichPq);
    for mode in modes {
        for &(seed, shape) in &seeds {
            drain_not_idempotent();
            drain_pq_violations();
            let (w, base, a, b) = fork_pair_with_base(seed, SHAPES[shape], mode);
            let base_summary = base.summarize(&base, &w.params);
            for (sender, receiver, dir) in [(&a, &b, "a->b"), (&b, &a, "b->a")] {
                let Some(d) = sender.delta(sender, &w.params, &base_summary) else {
                    continue;
                };
                let mut r = receiver.clone();
                let parent = r.clone();
                let outcome = r
                    .apply_delta(&parent, &w.params, &Some(d))
                    .and_then(|()| r.verify(&r, &w.params).map_err(|e| format!("verify: {e}")));
                match outcome {
                    Ok(()) => {
                        applied += 1;
                        check_idempotent(&r, &w.params, "stale apply");
                        if ser(&r) != ser(receiver) {
                            changed += 1;
                        }
                        // What the stale delta left must still converge with
                        // the sender, the first exchange already commutative:
                        // a delta that applied by silently dropping records
                        // would pass the checks above and fail here.
                        let (end, not_commutative) = ending(&w, &r, sender);
                        let own_records = hold_different_records_for_one_member(&r, sender);
                        if own_records && matches!(end, Ending::Rejecting(_)) {
                            *rejected
                                .entry(
                                    "after a stale apply, a pair holding different member records was refused".to_string(),
                                )
                                .or_default() += 1;
                        } else if !own_records
                            && (!matches!(end, Ending::Converged) || not_commutative.is_some())
                        {
                            *rejected
                                .entry(format!(
                                    "after a stale apply, no clean convergence ({})",
                                    not_commutative.unwrap_or_default()
                                ))
                                .or_default() += 1;
                        }
                    }
                    Err(e) => {
                        *rejected.entry(reason_class(&e)).or_default() += 1;
                        if examples.len() < 20 {
                            examples.push(format!(
                                "{mode:?} seed {seed} shape {shape} {dir}: {}",
                                &e[..e.len().min(160)]
                            ));
                        }
                    }
                }
            }
            let broken = drain_not_idempotent();
            if !broken.is_empty() {
                *rejected
                    .entry("cleanup not idempotent after a stale apply".to_string())
                    .or_default() += 1;
            }
            for e in drain_pq_violations() {
                *rejected.entry("PQ rule broken".to_string()).or_default() += 1;
                if examples.len() < 20 {
                    examples.push(format!("{mode:?} seed {seed} shape {shape}: {e}"));
                }
            }
        }
    }
    let _ = take_stats();
    assert!(applied > 0, "no stale delta was produced");
    assert!(
        changed > 0,
        "no stale delta changed its receiver ({applied} applied)"
    );
    assert!(
        rejected.is_empty(),
        "stale-summary deltas rejected ({} applied), by cause: {:#?}\nexamples:\n{}",
        applied,
        rejected,
        examples.join("\n")
    );
}

/// Delivery-split equivalence: the same few bans (extended shapes) delivered
/// as one delta to one peer, and one ban per peer to three others, must end in
/// one state after gossip, with cleanup idempotent throughout.
///
/// Red on the round-4 tombstone design (`c6c41bf8`, run with this test as
/// introduced in `f0b748d2`): at `FORK_SEEDS=10`, seed 0 shape 1 leaves
/// cleanup not idempotent. `extended_forks_converge_and_cleanup_is_idempotent`
/// passes there at the same seed count, so this is the extended-mode test
/// that separates the two designs.
#[test]
fn split_delivery_converges() {
    let mut failures = Vec::new();
    for seed in 0..seeds_from_env(3) {
        for (shape_ix, shape) in SHAPES.iter().enumerate() {
            drain_not_idempotent();
            let (pool, prefix, _, cap, max_bans) = *shape;
            let mut rng = StdRng::seed_from_u64(seed ^ 0x5eed);
            let w = World::new(&mut rng, pool);
            let mut base = w.initial_state(cap, max_bans, Mode::Extended);
            let mut clock = ForkClock::default();
            let mut t = 0;
            for _ in 0..prefix {
                t += 1;
                let d = op_for(&w, &mut rng, &base, &mut clock, t, Mode::Extended);
                apply(&mut base, &w.params, d);
            }
            let mut pieces: Vec<AuthorizedUserBan> = Vec::new();
            while pieces.len() < 3 {
                t += 1;
                if let Some(b) = random_op_ext(&w, &mut rng, &base, &mut clock, t).bans {
                    pieces.extend(b);
                }
            }
            // At most the room's `max_user_bans`: a larger ban delta is
            // refused as a flood, and the combined peer must apply it.
            pieces.truncate(4.min(base.configuration.configuration.max_user_bans));
            let mut peers = vec![base.clone()];
            let combined_ok = apply(
                &mut peers[0],
                &w.params,
                ChatRoomStateV1Delta {
                    bans: Some(pieces.clone()),
                    ..Default::default()
                },
            );
            if !combined_ok {
                failures.push(format!(
                    "seed {seed} shape {shape_ix}: the combined delta was rejected"
                ));
            }
            for b in &pieces {
                let mut p = base.clone();
                apply(
                    &mut p,
                    &w.params,
                    ChatRoomStateV1Delta {
                        bans: Some(vec![b.clone()]),
                        ..Default::default()
                    },
                );
                peers.push(p);
            }
            for _round in 0..6 {
                for i in 0..peers.len() {
                    for j in 0..peers.len() {
                        if i != j {
                            if let Ok(m) = merge(&peers[i], &peers[j], &w.params) {
                                peers[i] = m;
                            }
                        }
                    }
                }
            }
            let broken = drain_not_idempotent();
            if !broken.is_empty() {
                failures.push(format!(
                    "seed {seed} shape {shape_ix}: cleanup not idempotent"
                ));
            } else if peers.iter().any(|p| ser(p) != ser(&peers[0])) {
                failures.push(format!("seed {seed} shape {shape_ix}: peers differ"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// `Mode::Provisional` (freenet/river#974): open admission. Every pair must
/// converge with the first exchange commutative, no merge refused, and cleanup
/// a fixpoint of itself and of `merge(S, S)` after every apply and merge
/// (`check_idempotent`, which also counts what `validate_state` would refuse
/// and, under `--cfg river_cleanup_counters`, that no cleanup reaches
/// `MAX_CLEANUP_PASSES` unconfirmed). `FORK_SEEDS=1000` before merging.
///
/// The default (3 seeds) is a smoke test only: the mutation check found that
/// deleting C2, P2 or the deputy-authority half of P1 is not caught at that
/// count (the deterministic tests in `public_admission_test.rs` catch each).
/// Use `FORK_SEED_BASE` to cover seed ranges earlier runs did not: review
/// finding 2 on #979 was found only at `FORK_SEED_BASE=100000`.
#[test]
fn provisional_forks_converge() {
    let seeds = default_seeds(seeds_from_env(3));
    let failures = endings(Mode::Provisional, &seeds);
    let stats = take_stats();
    println!("provisional stats: {stats:?}");
    assert_floors(
        Mode::Provisional,
        &stats,
        &["prov+info+msgs", "config", "bans1", "members+msgs", "prov"],
        false,
    );
    assert!(
        stats.runs_with_entries > 0,
        "no run ended holding a provisional entry: {stats:?}"
    );
    assert!(
        stats.runs_with_provisional_bans > 0,
        "no run ended holding a provisional ban: {stats:?}"
    );
    // The default seeds give three pairs holding two keys for one id; the
    // floor fails if a generator change stops exercising the collision.
    assert!(
        stats.runs_with_shared_id >= 2,
        "fewer than two fork pairs held two keys for one member id: {stats:?}"
    );
    assert!(
        failures.is_empty(),
        "{}",
        failures.report("provisional", seeds.len())
    );
    assert_eq!(
        stats.merge_rejections, 0,
        "a provisional-mode merge was rejected: {stats:?}"
    );
}

/// How far the split between two peers holding different records for one id
/// reaches outside that id, pinned at fixed seeds so a change that leaves
/// such pairs settled but further apart fails. The pairs are counted per
/// field that still differs after gossip outside the contested ids (see
/// `contested_converges`). Each bound is the count measured when this test
/// was written (at seeds 0..60) plus a margin of 2; lower it when the split narrows
/// (freenet/river#991 tracks closing it).
#[test]
fn the_split_around_a_contested_id_stays_bounded() {
    let seeds: Vec<(u64, usize)> = (0..60u64)
        .flat_map(|s| (0..SHAPES.len()).map(move |sh| (s, sh)))
        .collect();
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    for mode in [Mode::Provisional, Mode::Extended] {
        let _ = endings(mode, &seeds);
        for (f, n) in take_stats().contested_outside {
            *counts.entry(f).or_default() += n;
        }
    }
    println!("split outside contested ids at seeds 0..60: {counts:?}");
    // Measured at seeds 0..60 (Provisional and Extended modes): members 2,
    // member_info 1, recent_messages 6, every other field 0. Each bound is
    // that count plus 2.
    let bounds: &[(&str, usize)] = &[
        ("members", 4),
        ("member_info", 3),
        ("recent_messages", 8),
        ("bans", 2),
        ("ban_evidence", 2),
        ("provisional", 2),
        ("direct_messages", 2),
        ("secrets", 2),
    ];
    for (field, n) in &counts {
        let bound = bounds
            .iter()
            .find(|(f, _)| f == field)
            .map_or(0, |(_, b)| *b);
        assert!(
            *n <= bound,
            "{n} pairs differ in {field} outside the contested ids (bound {bound}): {counts:?}"
        );
    }
}
