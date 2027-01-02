---
description: When working on private rooms — secret rotation, encrypted_secrets distribution, member_info coupling, invitation-carried secrets, or CLI parity for private-room paths
globs:
  - common/src/room_state/privacy.rs
  - common/src/room_state/secret.rs
  - common/src/room_state/configuration.rs
  - common/src/key_derivation.rs
  - common/src/ecies.rs
  - ui/src/util/ecies.rs
  - ui/src/room_data.rs
  - cli/src/private_room.rs
  - cli/src/storage.rs
  - delegates/chat-delegate/src/subscription.rs
  - common/tests/private_room_test.rs
  - common/src/room_state/member_info.rs
  - common/src/room_state/member.rs
  - common/src/pq_secrets.rs
  - common/src/pq_kem.rs
  - common/src/pq_wire.rs
  - common/tests/pq_room_secrets_test.rs
  - apps/river-app/src/rooms/bans.rs
  - apps/river-app/src/rooms/outbox.rs
  - apps/river-app/src/rooms/session.rs
paths:
  - "common/src/room_state/privacy.rs"
  - "common/src/room_state/secret.rs"
  - "common/src/room_state/configuration.rs"
  - "common/src/key_derivation.rs"
  - "common/src/ecies.rs"
  - "ui/src/util/ecies.rs"
  - "ui/src/room_data.rs"
  - "cli/src/private_room.rs"
  - "cli/src/storage.rs"
  - "delegates/chat-delegate/src/subscription.rs"
  - "common/tests/private_room_test.rs"
  - "common/src/room_state/member_info.rs"
  - "common/src/room_state/member.rs"
  - "common/src/pq_secrets.rs"
  - "common/src/pq_kem.rs"
  - "common/src/pq_wire.rs"
  - "common/tests/pq_room_secrets_test.rs"
  - "apps/river-app/src/rooms/bans.rs"
  - "apps/river-app/src/rooms/outbox.rs"
  - "apps/river-app/src/rooms/session.rs"
---

# Private Room Support

- Messages, metadata, and member nicknames are encrypted with AES-256-GCM.
- Room secrets distributed two ways: (a) owner-signed records in the room
  contract, sealed per member with hybrid X25519 + ML-KEM-1024
  (freenet/river#43): one `MemberKeyWrapV1` per member, sealed to the
  post-quantum key the member publishes in its own `MemberInfo`
  (`kem_public_key`), and one `EncryptedSecretForMemberV2` per (member,
  version), sealed under that wrap's key; (b) for a new invitee, the secrets
  are also embedded in the `Invitation` artifact so they can read the room
  immediately on join without waiting for the owner's delegate to back-fill.
  The contract records are authoritative and supersede the invitation-carried
  copy.
- The older X25519-only `encrypted_secrets` blobs are still READ (history),
  never written: no client or delegate emits a new one, and one is dropped once
  a v2 blob covers its (member, version). A member who has not published a
  post-quantum key receives nothing new, no secret version and no DM, until it
  does (Ian, 2026-12-03). Every client publishes the key in each self-signed
  `MemberInfo`, and re-signs an older record without one through the
  member_info heal (`MemberInfoV1::kem_key_upgrade`).

## Secret rotation

Two converging paths:

- **UI synchronous fast-path** (`RoomData::rotate_secret`): runs while the
  owner is actively driving a state change — banning a member, clicking the
  manual "Rotate" button. Synchronous because we need the next owner-sent
  message to use the new key before the just-banned member can decrypt it.
- **Delegate asynchronous catch-up**
  (`chat-delegate::handle_contract_notification`): runs when the UI isn't
  actively driving — auto-prune from message lifecycle, peer state updates
  received in the background. Triggered by `ContractNotification` from the
  runtime when a subscribed contract's state changes. Owner does NOT need
  the UI open.
- Both paths derive the new secret deterministically via
  `river_core::key_derivation::derive_room_secret(seed, owner_vk, new_version)`,
  so they produce **byte-identical** secrets for the same target version.
  Concurrent rotation by both paths therefore converges in
  `RoomSecretsV1::apply_delta`: the encrypted blobs are byte-identical (a
  held blob is a no-op), and the two version RECORDS are not (the UI stamps
  `created_at` with the wall clock, the delegate with `UNIX_EPOCH`), so the
  record with the greater signature digest wins at that version. Until
  freenet/river#703 the second record was rejected as "Duplicate secret
  version", failing the whole delta.

## Shared distribution builder (issues #110, #43)

`river_core::pq_secrets::owner_distribution(owner_sk, state, new_version,
excluded)` is the single source of truth for the wraps and v2 blobs the owner
emits, at room creation, at every rotation and at every back-fill. The UI
(`RoomData::rotate_secret`, room creation, `generate_missing_member_secrets`),
the chat delegate (`handle_contract_notification`: a rotation when the member
set changed or the last rotation is not in the room yet, `backfill` otherwise) and riverctl all call it, and its
records are deterministic in their inputs, so the UI and the delegate emit
**byte-identical** records. Convergence depends on this: if two paths drift,
concurrent rotation produces different records for one (member, version) and
the contract keeps one by its tie-break rule instead of seeing a no-op.

- Prior secrets are recovered from what the owner itself can open in the
  state (v2 first, then the owner's v1 blobs), never re-derived: the UI
  generates v0 randomly.
- It covers the versions in the room's version records, never the numeric
  range `0..=new_version`, so a sparse high `current_version` costs nothing.
- It emits only what the state lacks, and returns at once, opening nothing,
  when every recipient with a key already holds a wrap and a blob for every
  version. The delegate calls it on every notification, so that check is what
  keeps the back-fill cheap.
- It seals nothing until the owner's own record carries the owner's
  post-quantum key (`pq_secrets::owner_holds_key`); it then returns an empty
  distribution with `owner_key_pending` set. A version the owner could not
  read would be lost for good, since prior secrets are re-read only from the
  owner's own records.
- Only the owner's own clients sign the owner's record: the member_info heal
  (UI, riverctl, the desktop app's background record fix) publishes the key,
  or a first record when the room holds none for the owner
  (`MemberInfoV1::own_record_if_missing`, the one builder every client
  uses: the chosen name if it fits, else the placeholder, sealed under the
  current secret), and the UI's `rotate_secret` publishes the key itself
  before rotating, a first record's name sealed under the version the
  rotation publishes (the member being banned holds the current one). The UI re-runs the owner's heal
  on every subscription update, not only on load, so a lost key UPDATE is
  sent again. The chat delegate and the desktop app's moderation never sign
  it: a copy made from the state they see, at the version above the room's,
  could tie with an edit the owner's UI has on its way (a deputy removed)
  and undo it. The delegate sends nothing and waits (the member-set cache is
  not updated, so an owed rotation still happens); the desktop app refuses
  the ban with `OWNER_KEY_PENDING` until its record fix publishes the key.
  So a rotation owed for a ban waits for the owner's key, as it always waited
  for an owner's client to run: until the owner's updated client has
  published its key, a member banned meanwhile can still read new messages
  (not only the owner's nickname, below).
- Residual: the background key upgrade (UI heal, riverctl heal, desktop
  app) re-signs the member's canonical record one version up. A record edit
  the same member signed on another device at that version, not yet seen
  here (a nickname, or a deputy removed), ties with it, and the contract
  keeps one by signature digest, so the edit can be undone. This is the
  existing concurrent-edit tie between two devices; the upgrade adds one
  side of it automatically, once per member, at the switch. The web UI's
  rejoin (`build_rejoin_delta`) does the same when it adds the key to a
  stored record. The desktop app
  queues no upgrade while an edit of its own is queued or out; a device
  cannot see another device's edit in flight.
- Accepted residual (Ian, 2026-12-04): an owner the room holds no record
  for, whose first record the heal publishes while a ban's rotation is still
  owed (a deputy's ban, or riverctl's, which never rotates; the delegate
  waits for the owner's key), seals the chosen name under the current
  version, which the banned member still holds. No client can tell that a
  rotation is owed (only the delegate's member-set cache knows), and a name
  sealed under a version never published could never be read. Rooms carry
  the owner's record from creation, so this needs an old or damaged room.
- `excluded` is the set a rotation is banning: the UI passes its enforced-ban
  set, since the ban may not be applied to the state yet.
- `pq_secrets::secrets_for_member` is the single READER (UI
  `repopulate_secrets_from_state`, `current_secret_from_state`, riverctl). A
  record that does not open is skipped, never fatal.

## `post_apply_cleanup` encrypted_secrets exemption (issue #110)

A member for whom the owner has issued an
`AuthorizedEncryptedSecretForMember` blob **at the current secret version**
is exempt from inactivity-prune. The owner-issued blob is treated as proof
of membership-intent that pre-dates any authored join_event — without this,
an invitee's first state ingestion would prune them before they've authored
anything, surfacing as "newly-invited member silently dropped".

The exemption is SCOPED to `current_version` so cleanup still prunes members
whose blobs only exist at older versions (a member who never got re-issued
at the latest rotation is "stale" by the same definition as one who never
authored). Banned members are NOT exempted even if they hold a blob — the
`members_by_id.contains_key(recipient_id)` guard at the cleanup site
short-circuits before the exemption can fire (the ban delta runs through
the member-prune path first).

A v2 blob at the current version counts as a v1 blob does. A member who
has published no post-quantum key gets no blob at a new version
(freenet/river#43), so at the first rotation after the re-key a member on an
old client with no recent messages is pruned like any stale member. For a
room whose owner uses the web UI or the desktop app, that rotation comes as
soon as the owner first loads the updated client (see "What the
post-quantum layer protects" below), when few other members have updated,
so in practice every quiet member not yet updated is pruned then. A pruned
member cannot rejoin by posting in the room (posting needs the current
secret, which they no longer receive). Once their client is updated they
can rejoin by sending a direct message, which carries their member entry
and, when they have a record of their own to re-sign or hold any secret of
the room to seal their nickname under, their post-quantum key
(`build_rejoin_delta`; without either it carries no `member_info`, and they
are pruned again at the next rotation). The owner's next back-fill (the web
UI or the desktop app on load, or the delegate; a riverctl-only owner seals
only at a ban or a manual rotation) then gives them every version. Otherwise
they need a new invitation. Accepted (Ian, 2026-12-06): private rooms are barely used, and
an exemption that kept such members until their app published its key was
built, weighed and dropped so the contract carries no transition rule.
There is deliberately no grace exemption for keyless members. (The
2026-12-03 note said they could rejoin by posting; that was wrong.)

Pinned by `test_member_with_encrypted_secret_survives_cleanup`,
`test_banned_member_with_encrypted_secret_is_still_pruned`,
`test_stale_secret_recipient_is_pruned_after_rotation`, and
`test_ban_race_with_encrypted_secret_converges_to_pruned` in
`common/src/room_state.rs`, and the switch case by
`a_quiet_member_without_a_key_is_removed_at_the_first_rotation` in
`common/tests/pq_room_secrets_test.rs`.

## `member_info` must accompany every membership change

Whenever a member is added to `room_state.members` on a path that goes to
the network, their `AuthorizedMemberInfo` MUST be written to
`room_state.member_info` in the same wire payload. A member present in
`members` but absent from `member_info` is valid contract state
(member_info entries are optional per `MemberInfoV1::verify`) but renders
as **"Unknown"** to every other peer.

`build_state_for_put` (invitation-accept PUT) is the canonical example: it
must inject the invitee's `member_info` byte-identically to the deferred
local-state copy — the same build-once-reuse discipline the synthesised
join_event follows.

The remediation for already-stranded members is
`RoomData::build_member_info_heal`: it detects "self in `members`, absent
from `member_info`" and re-publishes a self-signed `member_info` (folded
into the PUT for imported rooms, sent as a standalone UPDATE for
already-subscribed rooms). A non-owner's `member_info` is only valid when
self-signed by that member's own key, so this heal can ONLY run
client-side, by the affected member, never owner-side. For a private room
the heal never publishes a plaintext nickname: with no secret at all it
defers.

Every update runs `post_apply_cleanup`, which prunes a member nothing anchors
(for a listed member: a recent message or join event, an active DM, or a
current-version secret). So a repair of a non-owner's record is published only
for someone in the room (a member or an open one) who survives that cleanup,
or it would remove them: the UI's heal and the desktop app's
`outbox::own_record_fix` check it on a copy of the state, whatever the repair
(first record, key upgrade or reseal).
A nickname edit in the UI goes through `RoomData::publish_own_record`, which
adds a join event when the room would otherwise prune the member and drop the
new name; the desktop app asks a pruned member to send a message first.

### An invitation older than the room's latest rotation

An invitee whose invitation carries only secrets older than the room's
current version must still publish a record at once: the record carries the
post-quantum key the owner seals the current secret to, so deferring it
strands the invitee for good. Members banned at that rotation still hold the
older secrets, so the record carries `member_info::PLACEHOLDER_NICKNAME`
(`"Member"`) sealed under the newest older version, never the chosen
nickname. Every client seals that one string, so whichever client the member
uses next can finish the job. Once the current secret arrives the client
re-signs the record one version up with the chosen nickname sealed under it
(`MemberInfoV1::placeholder_nickname_reseal`: UI and riverctl
`build_member_info_heal`, the desktop app's background record fix). It fires
only while the record is the first one (version 0, as every placeholder
writer signs it; a later record holding "Member" is a name the member chose)
and, sealed under an older version, opens to exactly the placeholder, and it
never signs a name over the room's `max_nickname_size`. A
member whose published name is `"Member"` under an older version while this
device holds a different chosen name gets that name; any other name is
never touched.

The heal fires from TWO trigger sites, because the secret a private-room
invitee needs to seal their nickname can arrive on either path:
- **GET path** (`get_response.rs`): every GET of an existing room.
- **UPDATE path** (`room_synchronizer.rs`, issue #295): after
  `repopulate_secrets_from_state` decrypts a newly-arrived secret
  (`new_secrets > 0`) in either `apply_delta_inner` (delta) or
  `update_room_state_inner` (full state). The room secret normally arrives
  via a subscription UPDATE, not a GET, so without this trigger a new
  private-room invitee stayed "Unknown" to every other peer for the rest of
  their session (until the next full GET, i.e. an app reload). On a device
  holding the owner's key the heal also runs on every update, so the owner's
  key record is re-sent until it lands (see "Shared distribution builder").
  Both UPDATE call sites are pinned by `member_info_heal_update_path_wiring_pinned`; the
  fire-on-secret-arrival behaviour by
  `member_info_heal_fires_when_secret_arrives_via_update` (both in
  `ui/src/room_data.rs`).

## In-memory secret repopulation (issue #251)

`room_data.secrets: HashMap<u32, [u8; 32]>` is `#[serde(skip)]` and must
be rebuilt from `room_state.secrets.encrypted_secrets` after EVERY network
state ingestion — initial GET, refresh/suspension GET, delegate-load merge,
`apply_delta`, and full-state `update_room_state`. The helper
`RoomData::repopulate_secrets_from_state` is the single source of truth;
any new ingestion path MUST call it (the
`repopulate_secrets_call_sites_pinned` test pins the existing call sites
by source-grep so dropping one fails CI). Skipping the helper causes the
bug from #251: newly-joined private-room members render
`[Encrypted message - secret vN not available]` until they hard-refresh,
because the back-filled blob arrives in a *subsequent* state update that
the in-memory map never sees.

`recent_messages.actions_state` (edits, deletions, reactions) is not
serialized either, and every merge or `apply_delta` rebuilds it from PUBLIC
actions only. So after the secrets, call `RoomData::rebuild_actions_state`, or
a private room shows deleted messages again and loses its edits and reactions.
`RoomData::adopt_network_state`, `RoomData::replace_room_state` and
`Rooms::rebuild_unserialized` do this; use them for a new path.

`repopulate_secrets_from_state` also folds in `room_data.invitation_secrets`
(secrets carried in the `Invitation` artifact) for versions the contract
has not yet provided an owner-signed blob for; the owner-signed blob is
authoritative and overwrites an invitation-carried value at the same
version (and prunes it from `invitation_secrets`).

## CLI (riverctl) parity surface (issue #302)

riverctl carries the same `Invitation::room_secrets` wire shape as the UI,
with `cli::private_room::{collect_secrets_for_room, collect_invitation_secrets,
seal_invitee_nickname, current_secret_from_state, build_message_body,
build_action_body, build_reply_body}` as the byte-identical CLI counterparts.
`StoredRoomInfo::invitation_secrets` (a `HashMap<u32, [u8; 32]>` in
`rooms.json`) persists the invitation-carried secrets across CLI invocations.

**Sending (issues #350, #351).** `cli::private_room::build_message_body`
(text), `build_action_body` (edit / delete / reaction / remove_reaction), and
`build_reply_body` (reply) are the CLI analogs of the UI's send paths in
`ui/src/components/conversation.rs`: for a private room each CBOR-encodes its
content and seals it under the current-version secret with
`encrypt_with_symmetric_key`, emitting `RoomMessageBody::private_text` /
`private_action` / `private` (with `CONTENT_TYPE_REPLY`) respectively. The text
helper is wired into both `ApiClient::send_message` (storage identity) and
`send_message_with_key` (explicit `--signing-key`, the stateless CI-runner
path); the action/reply helpers are wired into `ApiClient::{edit_message,
delete_message, add_reaction, remove_reaction, send_reply}` — so `riverctl
message {send,reply,edit,delete}` and reactions all work in a private room.

All three helpers share `resolve_current_secret` (one secret-resolution
decision for every message kind, so no kind leaks as an unsealed public body)
and `guard_message_size`. When no secret is available for the current version
the CLI helpers **error** — never sending a public body into a private room
(which the room does not admit), and never sealing under a stale (non-current)
version. The UI does not offer a composer in that state
(`RoomData::missing_room_secret`) and its send path refuses as a backstop. They also error on an
over-`max_message_size` body, which the contract would otherwise silently
drop. For a private reply, the target author name and content preview are
sealed alongside the reply text (they are fields of `ReplyContentV1`), so the
reply context is not leaked in the clear.

**Critical**: `collect_secrets_for_room` does NOT derive owner secrets via
`derive_room_secret` — the initial random v0 from `generate_room_secret()`
cannot be re-derived, so the owner-as-inviter path always decrypts the
owner-addressed contract blob from `state.secrets.encrypted_secrets` like
any other member.

The CLI has a `build_member_info_heal` counterpart (issue freenet/river#304),
in `cli/src/private_room.rs`, mirroring the UI's `RoomData::build_member_info_heal`:
it detects "self in `members`, absent from `member_info`" and returns a
self-signed `AuthorizedMemberInfo` to re-publish. A private-room heal seals
the nickname under the current secret; holding only an older one it seals
the placeholder (see "An invitation older than the room's latest rotation"
above), and holding none it **defers** (returns `None`), so it never leaks a
plaintext nickname.
`ApiClient::heal_member_info` drives it from the central GET path
(`get_room`) — every read/send command re-attempts the heal once a secret
arrives — and emits a standalone `member_info`-only UPDATE delta. The heal is
skipped under a `--signing-key` override that selects an identity other than
the room's stored one (the persisted nickname/secrets are not that identity's).
A non-owner heals only while in the room and only if they survive the cleanup
that every update triggers, whatever the repair (first record, key upgrade or
reseal): otherwise the update would remove them, or touch a record kept only as
ban evidence. For the same reason `set_nickname` and a present member's
`update_own_deputies` go through `own_record_update`, which adds a join event
when the room would otherwise prune the member and drop the change.
Wiring is pinned by `member_info_heal_wiring_pinned` in `cli/src/storage.rs`;
behaviour by the `heal_*` tests in `cli/src/private_room.rs`.

The CLI still does NOT prune superseded `invitation_secrets` entries the way
the UI does — storage waste only.

### Rejoin nickname restoration (`StoredRoomInfo.self_nickname`)

The CLI persists the member's own nickname in
`StoredRoomInfo.self_nickname` (set on `accept_invitation`,
`set_nickname`, and public-room `import_identity`). It belongs to the
stored identity: under a signing-key override for another key it is neither
used nor written, and the stored membership credentials are not used. When
a member is pruned for inactivity and later reposts, `ApiClient::build_rejoin_delta`
re-adds them AND restores this nickname via the free helper
`rejoin_preferred_nickname` instead of the generic `"Member"`
placeholder. The helper routes the nickname through
`seal_invitee_nickname` (public bytes for a public room, sealed for a
private room) and falls back to public `"Member"` when no nickname is
stored, a private room has no secret (so the plaintext is never leaked),
OR the stored nickname exceeds the room's current `max_nickname_size`
(a client rule: riverctl and the UI do not sign a nickname over it; the
room itself holds nicknames only to a fixed 1000-byte ceiling).

That applies when the room holds no record for the member. A record it kept
(a stored ban not signed by the owner was issued by, or targets, the member or
someone below them in the invite tree) wins over the stored nickname:
`rejoin_member_info` republishes it unchanged, or re-signs it one version up,
deputies included, when it lacks the post-quantum key or its nickname cannot be
used. Never sign a different record at the kept version: the signature digest
would pick the winner, and bans by the member's deputies would be dropped half
the time.

The CLI's rejoin is a PARTIAL analog of the UI's `build_member_info_heal`, NOT the
full #304 heal: it only restores the nickname on the rejoin/send path,
and it diverges from the UI in the private-room-no-secret case — the UI
*defers* `member_info` (member shows "Unknown"), whereas the CLI
publishes a public `"Member"` placeholder (pre-existing CLI behavior;
safe — no plaintext leak). The call site is pinned by
`rejoin_nickname_wiring_pinned` in `cli/src/storage.rs` and the
selection matrix by `rejoin_nickname_tests` in `cli/src/api.rs`.

The web UI (`RoomData::rejoin_member_info`) and the desktop app
(`outbox::own_record`) keep a pruned member's record by the same rule, starting
from the newer of the one the room kept and the one they cache. They re-sign
only to add the key or to seal a public nickname in a room that is now private;
riverctl also replaces a placeholder, an over-long nickname and a sealed one in
a public room.

## What the post-quantum layer protects (freenet/river#43)

- It protects against harvest-now-decrypt-later: someone recording the room
  today and breaking X25519 later reads neither room secrets nor DMs sealed
  after the re-key. Records sealed before it stay as exposed as they were;
  dropping a v1 blob once a v2 blob covers it stops carrying the bytes and
  does not undo that.
- An existing room's current secret was distributed X25519-only, so its
  new messages are protected only from its first rotation after the
  re-key. That rotation happens on its own for an owner on the web UI or
  the desktop app: both register the room with the chat delegate, the
  delegate's member-set cache (`room_members:`) is not carried across the
  delegate re-key, and with no cached set the first notification once the
  owner's record carries its key rotates (the owner's key publish is itself
  such a notification). Keep it that way: carrying that cache forward would
  remove the rotation. A room whose owner uses only riverctl, or never
  updates, rotates only on a ban or a manual rotation.
- The cache also holds the version the delegate rotated to. Until the room
  shows it, each notification sends that rotation again. So after a lost
  UPDATE a removed member can read on only until the rotation sent at a later
  change of the room lands; the message that triggers it is still readable.
- Signatures are still Ed25519 only (hybrid signatures are a separate, later
  piece of work, Ian 2026-12-03). A member's KEM key is authenticated by its
  Ed25519-signed `MemberInfo`, so an attacker who can forge Ed25519 at the
  time of sending can substitute a key. That is an active attack, not one
  recorded traffic enables.
- A member's KEM key is derived from its Ed25519 seed (`pq_kem.rs`). An
  invitation link carries the invitee's signing key, so whoever can read
  the link can derive the KEM key: protect links as before. An invitation
  sent as a DM in the old X25519-only format exposes that seed to the same
  later attacker, and with it every room secret later sealed to that member,
  so the room's later messages as well, for as long as the member keeps that
  identity. Changing it means a new identity (a new invitation).
- A `MemberId` is a non-cryptographic hash. The contract checks each
  `member_info` against the key it holds for the id, so the published KEM
  key belongs to that key; which key an id maps to across peers is
  freenet/river#991.
- A key change (a new device seed, a restored identity) drops that member's
  wraps and v2 blobs on every peer (`normalize_pq`), and the owner's next
  back-fill (UI or delegate) reseals them. A record that arrives before the
  `member_info` it was sealed for is dropped the same way and resent by the
  next back-fill. So a member's access to past secrets now depends on their
  `member_info` being held: v1 blobs never did, and `normalize_pq` drops the
  v1 blobs a v2 blob covers. If that record is missing on every peer, their
  client republishes it (the own-record fix) and the owner reseals.
- Nothing proves a member holds the private half of the KEM key they
  publish. A member can publish another person's key (a banned member's,
  say) so that person can open what is sealed to the publishing member. That
  is the same as the member forwarding the secrets, which a member can always
  do, so it grants nothing new.

## Key files

- `common/src/room_state/privacy.rs`, `secret.rs`, `configuration.rs`
- `common/src/pq_kem.rs` (key derivation), `pq_secrets.rs` (owner
  distribution and the reader), `pq_dm.rs` (v2 DM envelope), `pq_wire.rs`
- `common/src/key_derivation.rs`
- `ui/src/util/ecies.rs`, `ui/src/room_data.rs`
- `cli/src/private_room.rs`, `cli/src/storage.rs::StoredRoomInfo`
- `delegates/chat-delegate/src/subscription.rs`
- `common/tests/private_room_test.rs`
