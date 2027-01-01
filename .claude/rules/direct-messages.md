---
description: When working on in-room direct messages — UI/CLI surface, ECIES envelope, outbound plaintext cache, archive (hide) state, or anything touching DirectMessagesV1
globs:
  - common/src/room_state/direct_messages.rs
  - common/src/ecies.rs
  - common/src/chat_delegate.rs
  - ui/src/components/direct_messages/**
  - cli/src/commands/dm.rs
  - cli/src/private_room.rs
  - common/src/pq_dm.rs
  - apps/river-app/src/rooms/dm_send.rs
paths:
  - "common/src/room_state/direct_messages.rs"
  - "common/src/ecies.rs"
  - "common/src/chat_delegate.rs"
  - "ui/src/components/direct_messages/**"
  - "cli/src/commands/dm.rs"
  - "cli/src/private_room.rs"
  - "common/src/pq_dm.rs"
  - "apps/river-app/src/rooms/dm_send.rs"
---

# In-Room Direct Messages

End-to-end-encrypted DMs between two members of the same room, carried
inside `ChatRoomStateV1` (NOT a separate contract). Types and validation
live in `common/src/room_state/direct_messages.rs`.

## Wire-format invariants

- Each DM is sender-signed over canonical bytes prefixed by domain tag
  `b'M'`; recipient purge envelopes use `b'P'`. Per-recipient purge
  envelopes are resolved by `PurgeRank` (the higher `version`, then the
  greater signature digest), as the configuration is, and the summary
  carries that rank, so peers holding different envelopes converge on one
  (freenet/river#703). The tombstone set is BLAKE3-derived `PurgeToken`s,
  which prevents signature-grinding attacks against tombstones.
- **Own-purge re-sign (client-side, no contract change).** A recipient's
  purge envelope is ONE record per recipient, so two devices of one member
  that purge at the same version each sign a version-`v` envelope and one
  wins by rank; the loser's tokens are no longer tombstoned. Each client
  records the tokens it purged (`river_core::own_purges::OwnPurges`, behind
  the client-only `own-purges` feature): the UI in `RoomData::own_purges`
  (recorded by `RoomData::apply_own_purge`, persisted with the room, unioned
  wherever two copies of the room merge), riverctl in
  `StoredRoomInfo::own_purges` (`rooms.json`, recorded by `dm purge` under
  the room's stored identity only). When the room's winning envelope for the
  member's own id omits a recorded token, `OwnPurges::heal` re-signs the
  union of the winning list and the recorded tokens at the next version with
  `advance_recipient_purges`, so the UI and riverctl sign byte-identical
  envelopes. It fires only when a recorded token is missing, only for the
  recipient id the token was recorded as, only while that id is a member, at
  most once per winning version observed (`healed_at`; a state older than that
  one does not fire it either), and never past the
  tombstone cap. `OwnPurges::prune` first drops the record of any recipient
  that is no longer a member (of a state whose configuration the owner
  signed). The envelope carries no room secret; it needs the room's own
  signing key, like every self-signed record, and riverctl skips it under a
  `--signing-key` override that is not the stored identity. riverctl stores
  the re-signed state and `healed_at` only once the publish succeeds, so an
  envelope that did not go out is signed again on the next read.
  Trigger points: in the UI every path that brings network state into a held
  room — the subscription paths (`apply_delta_inner`,
  `update_room_state_inner`) and the GET paths (re-accept refresh, join,
  imported-room replacement, refresh merge, a backward probe's recovered
  state) — each marking the room for sync; in riverctl, `get_room` (every
  read). A build without the field drops it when it saves the room
  (unknown fields are ignored). Pinned by `own_purges::tests`,
  `a_full_state_ingestion_re_signs_a_lost_purge`,
  `a_delta_ingestion_re_signs_a_lost_purge`,
  `every_get_ingestion_path_heals_own_purges`,
  `a_device_whose_purge_lost_re_signs_the_union`,
  `a_purge_that_lost_is_re_signed_as_the_union` and the riverctl
  `heal_own_purges_in` tests.
- Bans are NOT enforced in `DirectMessagesV1::verify` — instead,
  `ChatRoomStateV1::post_apply_cleanup` sweeps DMs whose sender or
  recipient is now banned or no longer a member. Mirrors `MessagesV1`'s
  precedent and keeps `verify` stable across ban-state changes.
- **ONE predicate, applied at TWO points, and the caps after both**
  (freenet/river#671, #675).
  `DirectMessagesV1::sweep_after_membership_change` is the only definition of
  "this DM survives", and it runs BOTH inside `apply_delta` and again as
  `post_apply_cleanup` step 6. The per-pair and global caps
  (`enforce_caps_and_sort`) run only in cleanup, AFTER the step-6 sweep, so a
  DM destined for deletion never takes a cap slot. (When the caps ran in the
  apply before the sweep, a DM destined for deletion won a slot in a
  saturated room and evicted a legitimate DM between two current members,
  measured on live Official-room state, and the merge stopped being
  commutative and associative.)
  - The apply-time call needs the enforced-ban set as of THAT point.
    `enforced_ban_set_of` derives it from `parent_state`, which is exact rather
    than approximate because the `#[composable]` macro applies fields in
    declaration order, so `configuration`, `bans`, `members` and `member_info`
    are all final by then. It reuses `BansV1::enforce_user_ban_cap` and
    `MembersV1::banned_member_ids`, the same two functions step 0-cap and step
    0 call, so nothing is re-implemented and the two sites cannot drift
    (a debug assertion in cleanup compares them).
  - Do NOT reintroduce a membership-only variant at apply time. An earlier
    revision of this fix did, on the belief that the enforced-ban set was not
    knowable there; that was false, and the gap it left was
    freenet/river#675: a DEPUTY-issued ban left its target a member through
    the DM field's apply. That is the flow the Official room's moderators
    actually use.
  - Cleanup's member prune counts a DM participant only from the DMs that
    survive the sweep AND the caps, computed on a copy before the members are
    decided (`prune_and_cap_members`), so the exemption is exactly the set
    step 6 keeps. Pinned by
    `cleanup_is_a_fixpoint_after_the_trim_discards_a_members_only_dm` and
    `post_apply_cleanup_stays_idempotent_under_the_global_cap`.

- **Envelope (freenet/river#43).** A new DM is a v2 envelope
  (`common/src/pq_dm.rs`): one hybrid X25519 + ML-KEM-1024 encapsulation
  per message to the key the recipient publishes in its own `MemberInfo`
  (`kem_public_key`), with fresh coins and a fresh AES-GCM nonce, bound to
  the sender and recipient keys. About 1.6 KB per message above the body.
  `DirectMessage::ciphertext` is a CBOR byte string (the legacy array of
  integers is still read; the sender's signature covers hand-built bytes, so
  the encoding is not signed), which keeps a v2 DM near 2 KB in state rather
  than 3.7 KB (`common/tests/pq_state_size_test.rs`).
  `compose_direct_message` REFUSES (`NO_PQ_KEY_REFUSAL`) when the recipient
  has published no key: there is no X25519-only fallback (Ian,
  2026-12-03), and each client shows its own refusal (the UI's
  `SendDmOutcome::RecipientNoPqKey`). The old X25519-only envelope
  (`seal_dm_for_recipient` / `unseal_dm_from_sender` in
  `common/src/ecies.rs`) is still OPENED, for history, and never written.
  `open_direct_message` is feature-gated on `ecies` so the room-contract
  WASM (which never decrypts) still builds. The recipient's KEM key is
  derived from its signing key and cached per identity
  (`pq_kem::member_kem_secret`), so a thread does not re-derive it per DM.
- UI and CLI emit byte-identical wire bytes via shared `river-core`
  helpers: `compose_direct_message`, `open_direct_message`,
  `advance_recipient_purges`.

## UI surface

`ui/src/components/direct_messages/` — thread modal opened from
member-info modal, inbox modal with unread badges, in-memory
`DM_LAST_SEEN` per `(room, peer)`. `seed_dm_last_seen_if_needed`
(called from `App()` via a `use_effect` that subscribes to `ROOMS`)
seeds `DM_LAST_SEEN` from the max inbound DM timestamp per
`(room, peer)` exactly once on first hydration; a one-shot
`DM_LAST_SEEN_SEEDED` flag prevents re-seeding — otherwise every
arriving inbound DM would be instantly marked seen and never surface as
unread. The seed is one-shot (a re-run inside the one-macrotask window before
its deferred latch lands seeds again, as it always has); in addition, both
delegate-load merge sites (the sweep's hydrate and the crate walk's import)
apply `dm_cutoff_plan` (freenet/river#801), because during a migration the
first hydration is usually the OLDEST generation's stale copy:

- A frozen snapshot (`MergeAuthority::OlderSnapshot`: a legacy generation, the
  walk's import, the `rooms_data` blob) advances the cutoffs, max-merged, to
  cover its inbound DMs that landed in the merged room under its identity.
  The current delegate's own copy (`Authoritative`) never advances: on a
  reload it may hold DMs received unread this session. Its one exception is
  the next bullet.
- A merge that REPLACES a room's identity resets ALL of that room's cutoffs
  (including ones read this session) to the adopted copy's landed DMs,
  whatever the adopting copy's authority, since cutoffs are keyed by
  `(room, peer)` and every other write max-merges. It does not add DMs the
  room held only from the network, though the one-shot seed does if it reads
  `ROOMS` after the adoption. The plan is committed through `defer`; it
  relies on same-delay timers running in queue order.

Cutoffs are per-peer timestamp maxima, so either rule also covers a DM from
that peer stamped at or below the cutoff, as the seed does. Residual: a tab
still open on the previous build keeps writing to the newest predecessor, so a
DM it saved unread there is marked seen when this session re-reads it.

**Read rule and scrolling.** The follow-at-end policy and its rationale live
in [history-scrolling.md](history-scrolling.md).
An open thread advances `DM_LAST_SEEN` (`mark_thread_read`) only up to an inbound DM
that was on screen while the thread was in the foreground (tab visible and
the thread laid out, `foreground::in_foreground`; its own confirmation dialog
does not count) — never from
render, since an arrival can render below the fold. `ThreadSeenWitness::check`
in `dm_thread_modal.rs` measures `dm-bottom-sentinel` against the thread's
view; it runs after the thread changes, when the tab becomes visible
(`DOCUMENT_VISIBLE`), from the newest-DM
observer, and after the opening, own-send, follow and Latest placements. An
inbound DM follows a reader at the end (newest DM's bottom within
`FOLLOW_BAND_PX` = 100px, the room's band, measured before the patch by
`HistoryDom::arrival_follows`); otherwise the Latest control (`dm-scroll-to-latest`)
shows while the newest DM's bottom is more than a few px off screen, and
jumps instantly. The modal body is keyed by `(room, peer)`, so opening
another thread remounts it (and its witness).

## Share-invite-via-DM picker

`INVITE_VIA_DM_PICKER` global signal opens
`invite_via_dm_picker_modal.rs`, which lists every other room the
local user is in and signs an invitation against the CANDIDATE room's
key (not the current room). `DM_DRAFT` carries the pre-composed body to
`DmThreadModalBody`, which drains it on mount, APPENDING to any text
the user has already typed (never overwriting).
`invite_member_modal::get_invitation_base_url()` is `pub(crate)` so the
picker produces byte-identical invitation URLs — any change to the URL
format must touch one place. The Invite-Member-modal "Send to a
co-member" entry and the cross-room "is target already a member" filter
are deferred (per-room identities make the filter structurally
infeasible without a global-identity layer).

**Accepting an invite DM.** The UI's invitation card Accept button decodes
the embedded `Invitation` and routes through `present_invitation`. The CLI
counterpart is `riverctl dm accept <carrier_room_id> [--from <sender>]
[--room <target>]` (`cli/src/commands/dm.rs::execute_accept`): it decrypts
the carrier room's inbound DMs, keeps the `Invite` bodies, validates each
embedded `Invitation`'s target against its advertised `room_owner_vk`
(`decode_invitation_from_payload`), selects a single valid invitation
(`select_invite_to_accept` — malformed candidates are skipped, not fatal),
and joins via the shared `ApiClient::accept_invitation_struct` — the same
core the base58 `invite accept` path uses, so the #308 re-accept guard and
`room_secrets` persistence are identical across both entry points.

The UI has its OWN, separate re-accept guard
(`receive_invitation_modal::accept_invitation`, freenet/river#365) that is
NOT the same as the CLI's #308 guard — do not assume they are
interchangeable. The CLI's #308 guard refuses re-accept whenever it has any
stored room credentials; the UI guard is identity-aware, refusing only when
the per-room key the user already holds (`RoomData.self_sk`) is itself a
member, which deliberately preserves the UI's restore-access branch. The UI
guard is best-effort (it falls through on an unreadable `ROOMS`); making the
invitation-accept GET handler structurally re-accept-proof is tracked as
freenet/river#367.

## Placeholder render

`BodyKind::{Plaintext, Placeholder}` in `dm_thread_modal.rs` routes
placeholder strings (`"sent — ciphertext only"`,
`"unable to decrypt: …"`) through a plain muted text node, skipping
markdown — the markdown crate's autolinker otherwise mangled the
`<scheme:...>` prefix into a broken anchor.

## Outbound-DM plaintext cache (issue #256)

The room contract carries DM bodies as ciphertext only the
recipient can decrypt, so the sender's UI / `riverctl dm list` cache
plaintext in the chat delegate.

- **Wire format** in `common/src/chat_delegate.rs`:
  `OUTBOUND_DMS_STORAGE_KEY = b"outbound_dms"`,
  `OutboundDmStore { entries: Vec<OutboundDmEntry> }` — `Vec` not
  `HashMap` so JSON serialisation works (per the "non-string map keys
  in JSON-serialized API types" bug-prevention pattern); JSON and CBOR
  round-trip tests pin both shapes.
- **UI in-memory cache**: `OUTBOUND_DMS: GlobalSignal<OutboundDmsCache>`
  keyed by `(VerifyingKey, MemberId, PurgeToken)`. Hydrated by
  `fire_load_outbound_dms_request`, and also by the crate walk's
  `LiveImportSeam::merge_outbound_dms`. The hydrate helpers come in two
  forms: the public `hydrate_*` wrappers defer their signal writes through
  `util::defer`, while the `hydrate_*_now` cores do NOT and must therefore
  only ever be called from inside a `defer` closure. The walk needs the
  `_now` form because it has to know when the write has landed before it
  flushes and seals a migration marker — deferring made `flush` snapshot
  the pre-merge cache and seal `Done` over DM data that was never saved.
- **Render path**: both `DmThreadModalBody` and `riverctl dm list` go
  through the shared pure helper
  `lookup_outbound_plaintext(cache, room, recipient, token)`. Cache
  hit → plaintext; miss → legacy placeholder. Pinned by
  `dm_outbound_lookup_returns_plaintext_on_hit` /
  `…_returns_err_on_miss`.
- **Save path**: `save_outbound_dm_now()` inserts into the cache at once
  (both senders call it inside the `defer` block that adds the DM to
  `ROOMS`, so the sent row never renders as a placeholder), enforces
  `MAX_DM_MESSAGES_PER_PAIR` eviction, and queues a coalesced save via
  `save_outbound_dms_to_delegate`. The coalesce primitive is the shared
  `coalesce_save` helper in `chat_delegate.rs`, driven by a
  `CoalesceState` (futures-Mutex + AtomicBool DIRTY +
  `Mutex<Result<(), String>>` last-result store). The last-result store
  propagates failures to queued callers whose own loop runs zero
  iterations, so e.g. the migration walk's flush (which seals a
  predecessor `Done` on `Ok`) can't see a false-`Ok` from a catch-up save
  that actually failed. A chain of N rapid mutations produces at most 2
  delegate writes. `save_outbound_dms_to_delegate` and
  `save_rooms_to_delegate` both share the helper — grep `CoalesceState`
  to find every caller.
  **Hydration gate (freenet/river#530):** before that, `save_outbound_dms_to_delegate`
  awaits the `OUTBOUND_DMS_HYDRATED` latch, so a save can never read `OUTBOUND_DMS`/`HIDDEN_DM_THREADS`
  before they've merged whatever the CURRENT delegate already has on disk —
  otherwise the save's full-blob overwrite would truncate it. The wait is
  bounded (`await_flag_with_bound`, 300 polls of 50 ms = 15 s), but the count
  runs only from the moment the current delegate's DM `GetRequest` is sent,
  and restarts for each new request (`OUTBOUND_DMS_HYDRATION_REQUEST`; each
  setup pass resets it before it sends anything, freenet/river#709). Before a
  request is out there is no bound: the save waits until a setup pass sends
  one, which since freenet/river#757 is once the room list is answered or the
  delegate has been registered. If a save does give up and the `GetResponse` arrives later,
  `mark_outbound_dms_hydrated()` runs one catch-up save of the merged store. The latch is set
  by `mark_outbound_dms_hydrated()`, called only from the CURRENT (non-legacy)
  delegate's `OUTBOUND_DMS_STORAGE_KEY` `GetResponse` handler in
  `response_handler.rs`, on every return path (no blob / parsed / parse
  failure). `Ok(())` from `save_outbound_dms_to_delegate` always means the
  write was actually attempted — this is load-bearing for
  `LiveImportSeam::flush` in `freenet_api/delegate_migration.rs`, which seals
  a predecessor as migrated on `Ok`. **The latch flip itself must go through
  `crate::util::defer`, never a bare synchronous call** — it is registered
  AFTER `hydrate_hidden_dm_threads` / `hydrate_outbound_dms_cache` in the
  same synchronous handler call, so `setTimeout(0)` FIFO ordering guarantees
  it can't run (and the latch can't become `true`) until those two have
  already executed their merges. A synchronous flip let a MICROTASK-resumed
  caller (e.g. `LiveImportSeam::flush`, which awaits this function directly)
  observe the latch as `true` before the merge had landed — reproducing the
  truncation bug in a rarer, timing-dependent form (round-2/3 review on
  PR #670; see `dioxus-signal-safety.md`'s readiness-latch rule for the
  general pattern).
- **Prune path**: `prune_outbound_dms_for_purges` (UI) and
  `prune_outbound_cache_for_room` (CLI) act ONLY on entries whose
  `(room, recipient, token)` appears in some recipient's
  `AuthorizedRecipientPurges` envelope — NEVER on the negative "no
  longer in `direct_messages.messages`" signal. The negative signal
  destroys the cache on cold-start when `outbound_dms` hydrates before
  `direct_messages` state has caught up. The texts set aside by an identity
  switch (`river_kept_dms:`) follow the same rule: `forget_purged` in
  `archived_recovery.rs` takes purged ones out on load, before anything is
  restored from there.
- **Legacy migration**: see `.claude/rules/river-publish.md` "How
  Delegate Migration Works". `outbound_dms` is a FIXED single key, so it
  must stay in the `storage_keys` probe array in
  `fire_legacy_migration_request`, keep its routing in
  `response_handler.rs`, AND stay in the crate walk's own fixed-probe list
  in `delegate_migration.rs` (three sites, not two). (Dynamic key families like `room:<vk>` are
  instead discovered via the legacy `ListRequest` path — see river-publish.md
  for that carve-out. `outbound_dms` is NOT dynamic, so the fixed probe
  is the right mechanism for it.)
- **Native app side** (`apps/river-app`, `src/rooms/dm_save.rs`, `dm_store.rs`): saves the text of
  a sent DM as soon as it is queued, by a compare-and-swap that re-reads the key, edits only the
  `entries` array of the CBOR it found (so `hidden_threads` and fields it does not know are kept
  value for value, and re-encoded canonically) and refuses a value it cannot decode, one that
  vanished since it was read, and any write before the key was read and decoded. It cannot stop
  the web UI's blind store from overwriting the blob; it notices when a read lacks an entry it
  saved and saves it again (3 times at most, only for a message still in the room, sent by the
  user's current identity, not purged, and inside its pair's newest 100). There is no
  purge-based pruning of absent messages; the user's own entries are evicted at the per-pair cap
  (and, past 4 MiB, oldest first), and an entry whose token a recipient's purge envelope NAMES
  (in a room read from the network) is removed, as the web UI does. "Delete their messages" is
  `src/rooms/dm_purge.rs` (envelope by `advance_recipient_purges` from the room's current
  envelope; own-purge healing through a per-device record file, `src/rooms/purge_record.rs`,
  river#945) See `.claude/rules/native-apps.md`.
  Invitation DMs are `src/rooms/dm_invite.rs`: send builds the same `Invite` body the web
  picker does (`encode_body` of an `InvitePayload` holding the CBOR of the user's `Invitation`)
  and caches only the `[Invitation]` summary; accept re-reads the invitation from the room,
  checks `invitation.room == payload.room_owner_vk`, and joins with the default nickname (cut to
  the room's limit, with a number added when a member uses it), as a NEW member only. Differences from the web UI: the picker offers only
  rooms the user can write in and is listed in, the card names the signed sender, a join from a
  message must add a new member (an invitee key the room holds already is refused), an
  invitation is size-bounded before it is decoded, and the note shown is cleaned of hidden and
  reordering characters.
- **Native app notifications** (`apps/river-app`, `src/chat/dm_view.rs` `DmUi::find_arrivals`,
  `src/notify.rs`, `src/notify_actions.rs`): unlike the web UI, the native app DOES raise an OS
  notification for a new DM (Ian's decision, PARITY-PLAN item 4). A message is news only when its
  purge token was never in a snapshot of a met room (`KnownTokens`: a reconnect re-delivery, a
  thread leaving and re-entering a snapshot, or a deletion that lagged and came back is not news;
  what a room held when met is seeded and never notifies), it is inbound from a current member,
  its SIGNED time is at most `MAX_NOTIFY_AGE_SECS` (1 hour) before now (older ones, from a stale
  first state or a long outage, count as unread but stay quiet; a time in the future counts as
  recent, so a forger only ever gets one notification per token; clock skew applies: a sender whose clock is more than an hour behind never notifies the receiver, and a receiver whose clock is fast does the same, unread still counting), the thread is not archived (a
  message past the archive cutoff revives it and notifies), no deletion of that peer's messages is
  waiting, and the row opened. A row that cannot be opened (placeholder) is unread, never
  remembered as known, and notifies once it opens if still recent. `network_seen` is set by the
  first successful merge of any network state, which can be a node's older copy, so a later
  fresher state can bring messages the user never saw here; the age bound limits their
  notifications to the last hour.
  **Privacy.** With the `notification_previews` preference off (its default; the switch is Settings > Notifications > "Show the sender and text in notifications")
  the limiter's `notify::Arrival` and every `Notification` built from it hold no sender, no text
  and no room name: title `River`, body `New direct message` (`N new direct messages` for
  several), no Reply button or reply field (the sender is hidden; click and Mark as read stay).
  This is true of the `Arrival`, not of everything on the way: the `DmArrival` in `DmUi.arrivals`
  holds the peer's name and a bounded preview until the next `RoomsUpdate::Dms` drains it, and
  the thread view model holds the text throughout. The notification KEY, `dm:<room key>:<peer
  FULL member id>` (`notify::dm_target`), is stored in OS notification identifiers (the macOS
  identifier, the xdg id map), so previews off hides what is DISPLAYED, not that a DM exists in a
  room. On, the title is `<nickname> · direct message` and the body a bounded plain-text preview
  (markdown stripped), or `Invitation to <room label>`; never an invitation payload (the view
  model holds none). The room's name is never shown. Nothing is logged.
  **Flood bound.** A DM cannot be told from a flood by sender (there is no block feature), so DM
  notifications are limited: the room cooldown (30 s) per thread, at most `DM_PER_ROOM` (3) per
  room per `DM_CAP_WINDOW` (a minute; the rest are held and counted into one notification when it
  frees), and DMs rank below real mentions for the shared per-minute budget. Residual: a member
  can still use the DM share of that budget (up to 3 a minute per room); muting the room is the
  control. A summary of many threads (`N new direct messages`, key `river-dm-summary`) names no
  one, never replaces a thread's notification, and its click only raises the window.
  **Rules.** `Muted` raises none (and wins over do not disturb); `MentionsAndReplies` still lets a
  DM through, since it is addressed to the user; do not disturb treats it as "for me" (so "allow
  mentions through" passes it, and a held one is dropped while it is on otherwise); none while
  that thread is open and the window is in front (an unknown focus counts as in front, as for
  marking read). Click opens the thread; the reply field sends through the composer's checks
  (`Chat::send_dm_reply`) and NEVER touches the open thread's live box: a refused reply (and a
  later refusal from the background work) goes to a per-thread stash merged into the draft when
  the thread is left by ANY path (Back, choosing a room, the room or peer going: `Chat::leave_dm` is the one place `dm.open` is cleared), or at once for a thread that is not open; text that does not fit the draft then stays in the stash, never dropped; a send from a notification never
  clears the box when it is answered, and an identical reply after an unanswered one is refused
  rather than sent twice (the thread's own box asks to confirm, as for its own sends). Mark as read reads the thread up to the message shown. The window title
  and tray count include DM unread, except for muted rooms and archived threads.
- **Native app archive** (`apps/river-app`, `src/rooms/dm_archive.rs`, `src/chat/dm_archive.rs`):
  the same data and rules as the web UI, written by the same compare-and-swap as the sent text but
  in writes of their own, with their own pacing (`DmOp::Archive`: add or raise an entry, remove
  one, or remove one only if its cutoff is below a given time; it edits only the entries of the
  one thread, keeping their other fields, and refuses on the text write's terms). Removals and
  new entries go in separate writes, removals first, because taking an entry out is never refused
  for size and a new one can be. Keyed by `(room owner key, peer's FULL member id)`, exactly what
  the web UI stores. The two invariants above are ported with their tests (`archive_cutoff_*`,
  the gate, the re-land case): the cutoff is the newest INBOUND time, the larger of the thread as
  shown and the room as it is, never clamped; inbound sync drops the entry only through the gate,
  as a conditional removal the write checks against the cutoff it finds (so a fresher archive
  from another device is not destroyed). **Raw times:** the cutoff, the rail's comparison and the
  gate use the time as the peer signed it (`DmThread::last_inbound_signed`), as the web UI does;
  the clamped time native shows (2100, `MAX_SHOWN_SECS`) is for display and read positions only.
  A peer who signs a far-future time keeps their thread archived until real time passes it: the
  same accepted residual as the web UI's. **Own send:** a send unarchives the thread
  unconditionally, but only when this app's copy of the list holds the thread or has not been
  read yet. The web UI asks on every send; native declines that (it would cost a delegate read
  per message), so a thread another device archived since the last read is not unarchived by a
  send from here. To keep the gap small, a send into a thread the copy does not hold asks for ONE
  re-read of the stored rooms at the next tick (at most one per 30 s), so the next send or the
  gated sync sees it. The list is recomputed from the last read on every snapshot, so entries the
  web UI writes show and ones it removes go. Not done: putting back an entry the web UI's blind
  save overwrote (it cannot be told from a deliberate Un-archive there, and would fight it); the
  thread shows again and archiving it again works. A change the user made shows at once and is
  owed until a write ends well; if writes never work (a value this build cannot read, a value too
  big for one more entry) it holds for the session and the failure is only logged, as the saved
  text's is.
- **"Move to my peer"** (`ui/src/components/app/moved_dms.rs`): the node keeps the peer's
  `outbound_dms` when both sides have one, so River on the website (`web.freenet.org`,
  `try.freenet.org`) also stores the sent texts under `outbound_dms_from_website`, after every
  `outbound_dms` save. A load there brings the copy up to date from the STORED `outbound_dms` and
  never writes `outbound_dms`: a tab's memory can be behind another tab's save, and before this no
  load saved it. River on a peer never writes the copy: when its delegate lists one, the load adds
  it to the stored `outbound_dms` by compare-and-swap, merges it into the cache, and only then
  deletes it. Sent DMs that do not decode are left alone. The copy holds the newest 256 KiB of
  texts and no archive entries (freenet/river#776). Limits:
  - the website user must have opened this build before the move, and the peer's node must have
    freenet-core #6923 (an older one stores the copy but does not list it);
  - a hosted node under another host name writes no copy;
  - the native app does not take the copy: the web UI must load once on the peer;
  - a second move brings newer texts only once the peer has taken the first copy (one it cannot
    decode stays, and blocks later ones);
  - a tab open on the peer since before the move, or one that saves while it is still loading as
    another tab takes the copy, can overwrite the merged store, as any two tabs can (the import page
    says to reload);
  - two website tabs can leave the copy one save behind until the next save or load, and one the
    delegate refused or did not answer stays behind until a load stores it;
  - near a full website quota, the copy can be what a later save is refused for;
  - texts sent under an identity the peer's room does not use are dropped, even when the peer keeps
    that identity to switch back to (`river_kept_identity:`): they are not added to its
    `river_kept_dms:`. So are texts of the identity a user switches away from before the peer has
    merged the copy;
  - texts a switch on the website set aside are not in the copy. They move in their own
    `river_kept_dms:` key, and the node keeps the peer's when both sides have that key.
- **CLI side**: persists the same `OutboundDmStore` shape into
  `outbound_dms.json` in the riverctl data dir (consistent with
  `rooms.json`'s plaintext-on-disk threat model).

## Archive-stale-DM-threads (issue #261)

Local-only view filter that takes a DM thread off the left rail. UX
label is "Archive" everywhere; the data shape and Rust APIs keep the
original "hide" / `hidden_threads` / `HIDDEN_DM_THREADS` names because
renaming would force a delegate migration for zero functional benefit.
Treat "Archive" as the UX label and "hide" as the implementation noun —
do NOT rename or the on-wire blob and the visible UI drift.

Storage piggybacks **the same** `OUTBOUND_DMS_STORAGE_KEY` blob —
`OutboundDmStore` has a `hidden_threads: Vec<HiddenDmThreadEntry>`
field with `#[serde(default)]` so old bytes still decode. **Do not add
a second top-level delegate storage key for hide state**: a new key
needs its own probe in `fire_legacy_migration_request` and routing in
`response_handler.rs`, AND splits the multi-device save path into two
writes that can race. Filter helper `direct_messages::is_thread_hidden_for`
uses strict `<=`; rail-side pure helper
`dm_rail_section::filter_rail_entries` is pinned by
`filter_rail_entries_*` tests; the "click Archive again after revival
must re-hide" branch is pinned by `hide_unhide_rehide_round_trip`.

### Two coupled invariants — do not change one without the other (#526)

**1. `hidden_at_ts` is the newest INBOUND message timestamp**, computed as
`max(rendered row value, live recompute from ROOMS)` and NOT clamped against
wall-clock time.

*Inbound-only.* `last_any_ts` also covers our OWN outbound DMs, whose
timestamp is our local wall clock — so a thread where we replied last would be
archived against OUR clock while the gate below compares a SENDER's timestamp,
and a peer DM already in flight across the click would land at or below the
cutoff and vanish from the rail, the unread badge, and everything else (the web UI
raises no notification for a DM; the native app does, see "Native app notifications"). Our own sends revive the thread through the
unconditional `unhide_dm_thread` in `do_send` / `send_structured_dm` — on the
SENDING DEVICE only: hydration never propagates a removal, and `riverctl dm
send` does not call it, so archiving on a laptop and replying from a phone
leaves the laptop archived until the peer writes.

*Live recompute.* The rendered row can lag (`LAST_GOOD_RAIL`, or a DM landing
between the memo's last clean pass and the click), and while the membership
sweep is atomic per pair, the RE-LAND is not — a peer may restore only a
subset. A cutoff below the pair's true inbound max lets the rest re-land
looking newer than the archive. Cost: the live read can cover an inbound DM
that was never rendered, so archiving may swallow one message until the peer
writes again.

*Not clamped.* An earlier revision clamped the cutoff at
`now + MAX_DM_FUTURE_SKEW_SECS`. That broke the load-bearing invariant **every
existing inbound DM satisfies `ts <= cutoff`**: the rail filter compares the
UNCLAMPED observed clock, so Archive became a visible no-op that still showed a
success toast, AND the next sweep-and-re-offer saw `ts > cutoff` and destroyed
the persisted archive — #526 itself, narrowed to skew-violating peers. Clamping
one side of a comparison is what created the hole. The forged-timestamp concern
is handled where it cannot break the invariant instead: the GATE bounds the
incoming timestamp. That bound is narrow — it binds only once a forgery has
already inflated the cutoff, stopping a peer escalating to a larger one; a
first forgery can still revive a normally-archived thread. It is
safe-directional regardless (the bounded value is never above the raw one, so
it can only make the gate more conservative).

The inbound-only anchoring works because `sweep_after_membership_change`
retains on `alive(sender) && alive(recipient)`, and every DM in a pair shares
the same sender/recipient set, so the sweep is **all-or-nothing per pair** and
cannot leave a thread partially swept. Note it now runs at TWO points — inside
`apply_delta`, and again as cleanup step 6 before the caps (freenet/river#671)
— so an argument that cites only step 6 is incomplete; the apply-time call is
the one that fires first in the common case. Both are the same function, so the
per-pair atomicity holds at either.

`trim_to_global_cap` (cleanup step 6, after the sweep) is NOT per-pair-atomic
and never was — it keeps the newest N room-wide, so it can leave a thread
partially present. That is a pre-existing
caveat this invariant has always carried rather than something #671 introduced;
the archive cutoff is anchored on the pair's inbound max, which is unaffected by
how many of the pair's DMs the global trim happened to keep.

The sweep is atomic; the RE-LAND is not. If a peer re-offers only part of a
swept pair and the rail memo refreshes cleanly in between, both the row and the
live read agree on a value below the pair's true max, and a later re-offer of
the rest fires the gate and destroys that archive. `max(row, live)` covers a
row stale from BEFORE the sweep, not a cutoff taken inside the partial window.
Narrow, but a residual — do not restate this invariant as absolute.

Pinned by `archive_cutoff_*`, `archive_row_uses_inbound_and_live_cutoff`,
`rail_row_passes_the_inbound_clock_to_archive_row`,
`rail_filter_compares_inbound_timestamp`, and
`archived_projections_use_the_inbound_clock`.

**2. Inbound-sync paths must use the cutoff-gated unhide; explicit user
actions must not.** The two `room_synchronizer` sites (`apply_delta_inner`,
`update_room_state_inner`) call `unhide_dm_thread_if_dm_is_newer`, which drops
the archive entry only when the DM's timestamp is strictly past
`hidden_at_ts`. Their "newly landed" predicate is a diff against **local
state**, which cannot distinguish a genuinely new DM from an old one the sweep
removed and a peer re-offered — nor, on the full-state path, from the case
where the pre-merge snapshot is empty because DM state has not hydrated yet
(there, *every* DM reads as newly landed). Calling the unconditional
`unhide_dm_thread` from either site destroys the archive on ordinary sync
churn and **persists** the destruction (it also writes a session
`RECENTLY_UNHIDDEN` tombstone, which then suppresses the entry when the
delegate blob hydrates).

The four explicit-user-action call sites — Undo toast and Archived-panel
Un-archive (`dm_rail_section.rs`), and the outbound sends in `do_send`
(`dm_thread_modal.rs`) and `send_structured_dm` (`direct_messages.rs`) — keep
the UNCONDITIONAL form. Routing any through the gated one makes it a silent
no-op, because at that moment the inbound clock is by construction at or below
the cutoff. Each file pins its own sites:
`explicit_user_actions_keep_the_unconditional_unhide` (rail) and
`outbound_send_keeps_the_unconditional_unhide` (both send files). Those pins
were briefly lost to a `git checkout` during mutation testing and restored —
if you touch them, confirm they still exist rather than trusting a green run.

Accepted residuals — all defer messages from one peer the user already chose
to archive, none destroys state: a new inbound DM in the same unix second as
the peer's previous one; a peer whose clock moves backward relative to their
own previous message; and a peer who stamps far in the future, whose later
genuine DMs wait until real time passes that stamp. Irreducible under
timestamp gating — the real remedy is a block/ignore list, #461.

Two narrower cases can still cost an archive ENTRY (not just defer a message):
a cutoff taken inside a partial re-land window, and a DM the live read missed
because `ROOMS` was contended AND the rendered row lagged. Both need an archive
clicked inside a specific race; neither is the systematic churn #526 is about.

The per-row rollover ✕ in `DmRailSection` is the archive control (the
old modal-header "Hide" button next to close ✕ was repeatedly
mis-clicked). "Delete their messages" goes through a Cancel/Delete
confirmation modal, not `purge_thread` directly. The "Archived (N)"
viewer at the bottom of `DmRailSection` surfaces every archived
`(room, peer)` with an Un-archive control; sorting/projection go
through `build_archived_rows`, pinned by
`build_archived_rows_projects_and_sorts` and
`build_archived_rows_falls_back_when_room_missing`.
