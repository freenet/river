# Changelog

All notable changes to riverctl will be documented in this file.

## [Unreleased]

### Fixed
- Sending again after being removed for inactivity no longer risks losing your
  deputies, and with them the bans they made, or your nickname. This could
  happen when the room still held your record because of a ban in your part of
  the invite tree.
- Signing with a key other than the room's stored one (`--signing-key`,
  `--signing-key-file`) no longer mixes up the two identities: the stored
  membership and nickname are not used for the other key, including by
  `identity export`, and `member set-nickname` does not replace the stored
  nickname.
- `member set-nickname` saves the new nickname only after the node accepts it,
  and refuses a key that is not in the room instead of reporting success.
- `member set-nickname` by someone removed for inactivity now takes effect at
  once and puts them back in the room, which shows them joining. It used to
  report success while the room dropped the change. Likewise, a change to your
  deputies no longer removes you from a room you have been quiet in; the room
  shows you joining instead.
- Reading a room no longer sends an update that removes you from it, or one
  that only touches the record of a member who is no longer there.
- `room join --pow` checks the nickname and message against the room's limits
  before it solves the proof of work, and says which one is too long. A message
  that was too long used to fail only after the work, with the wrong reason,
  and a nickname over the limit was published or silently dropped.
- `member ban --require-no-descendants` also counts people the member invited
  who were removed for inactivity but whose record the room keeps because of a
  ban: the ban would keep them out too. People who are already banned do not
  count. The refusal says how many of those it counts are not in the room now.

## [0.2.39] - 2026-12-31

### Fixed
- Where someone had been invited twice, two people syncing the same bans in a
  different order could end with different ban lists, and a ban could be lost.
  Both now keep the same bans.
- Smaller fixes to how a room merges: a room state that lists a member twice no
  longer costs that member their place, a private room's key version always
  matches its key records, and an up-to-date peer is no longer sent empty
  updates after a key change. This changes the room contract, so every room
  moves to a new contract key: riverctl carries a room over the first time it
  uses it. Older riverctl versions keep using the old key and do not see what
  is written after the move, so update.

## [0.2.38] - 2026-12-27

### Changed
- The room contract keeps join events in a window of their own, half the size of
  `max_recent_messages`, so a burst of joins no longer pushes messages out of a
  room's history. `max_recent_messages` now counts only messages. This changes
  the room contract, so every room moves to a new contract key: riverctl carries
  a room over the first time it uses it. A room holding more join events than
  the new window keeps the newest. Older riverctl versions keep using the old
  key and do not see what is written after the move, so update.

### Fixed
- `identity import` takes a token that lost its line breaks, for example in a
  notes app, instead of calling it empty. `--token` accepts a token that starts
  with its BEGIN line, and an empty token gets a clearer message.

## [0.2.37] - 2026-12-25

### Fixed
- Sending a message stamps it after the newest visible message when clocks skew
  slightly, without letting a far-future message (more than 30 seconds ahead of
  the local clock) pull later sends into the future (freenet/river#1255, #1290).

## [0.2.36] - 2026-12-11

### Fixed
- A re-key migration no longer forgets the previous room-contract key until it has
  read that key's state and carried it forward (freenet/river#1231). Before, one
  failed or timed-out read could make riverctl drop the key, and could fall back
  to an older generation, leaving messages that existed only on the previous key
  behind. A key that stays unreadable is given up after 3 misses on runs at least
  10 minutes apart; runs inside that window do not probe it.

### Changed
- Sponsoring a newcomer follows the same rule as the web UI and desktop app,
  including its refusals (freenet/river#1224).
- `identity export` explains why a newcomer cannot back up their identity yet,
  and `identity import` recognises input that is not a token
  (freenet/river#1223, #1227).

## [0.2.35] - 2026-12-07

### Changed
- Private-room secrets and direct messages use hybrid X25519 + ML-KEM-1024 key
  exchange (freenet/river#43). riverctl publishes the member's post-quantum key in
  its `member_info` record (adding it to an existing record in the background),
  reads and writes the new secret records, and sends DMs in the new envelope.
  A member who has not published a key receives no new room secrets and no DMs
  until their client does; older secrets and DMs still open.
- The room contract changes (this also stores signatures as CBOR byte strings,
  freenet/river#575), so rooms move to a new contract key. riverctl carries a room
  over on first use. Once River's pointer records name the new contract, an older
  riverctl that reads them still reads rooms (without the new records, so new
  private-room messages and DMs do not open) and refuses every write until it is
  updated; one older than pointer records keeps using the previous key, where
  nobody else reads its writes. Update it, and update any bot that runs it.

## [0.2.34] - 2026-12-07

### Added
- `message stream --events <kinds>` chooses which event kinds are printed, from
  `messages`, `reactions`, `deletes`, `config`, `bans`, `members`, `nicknames` and `all`.
  The new kinds emit `member_added` (with `how`: `invited`, `proof_of_work` or
  `sponsored`), `member_removed`, `ban_added`, `ban_removed`, `nickname_changed` and
  `config_changed`, each with full verifying keys beside the 8-character member IDs; bans
  say whether they take `effective`. The room as it is when the stream starts is not
  reported, and a read that returns an older state (a lagging replica, or the fallback to
  an older contract generation) reports nothing. Without `--events` the output is
  unchanged (`messages,reactions,deletes`) (freenet/river#1178).
- `room events <room>`: the same command as `message stream`, under a name that fits
  non-message events. Every event type and its fields are documented under
  "Stream events" in the README.

## [0.2.33] - 2026-12-06

### Added
- `room short-link` and `room resolve-handle`: short room handles resolved through the
  freenet-shortkey contract. The full link stays the canonical share link; the short link
  is optional and its resolver entry is published only by `room short-link --publish`
  (freenet/river#973). The published River UI resolves short links (#1054).

### Changed
- Opening a room to anyone ("Anyone can join", from the River UI or with the default
  open-admission policy) raises its `max_user_bans` to at least 100, because the owner
  moderates newcomers by banning them. It is never lowered.

## [0.2.32] - 2026-12-02

### Added
- `message list --format json` and `message stream` events carry a `mentions`
  array: for each mention in `content`, `{start, end, member_id, verifying_key,
  name_source}`. `start`/`end` are byte offsets into the rendered `content`
  string (the `@` and the name); `verifying_key` is `null` when the member is
  not known; `name_source` is `"nickname"` for the member's current public
  nickname and `"snapshot"` for the name the message's author wrote into the
  mention. Additive; existing fields are unchanged.
- `member list --format json` reports `invited_by` (the inviter's member ID) and
  `invited_by_verifying_key` (the inviter's full key) for each member. Both are
  `null` for the owner and for provisional rows. Decide trust by the key, not the
  8-character ID.

## [0.2.31] - 2026-11-25

Built against river-core 0.6.0 and the new room contract. Rooms migrate to the
new contract automatically. (This file has no entries between 0.2.23 and this
one.)

### Changed
- Times that a room signs (messages, bans) keep their exact signed value
  (`SignedTime`) through encoding and decoding, instead of being rounded
  (freenet/river#1018).
- The room contract validates a delta incrementally rather than re-checking the
  whole room state (freenet/river#1031), and opts in to `update_validates`, so
  a host that supports it does not validate an update's result a second time.
- Open (public) rooms: the provisional-member ceilings are raised, each author
  has a cap on provisional messages, and when a room is over its provisional
  ban cap the newest bans are kept (freenet/river#982, #1037, #1041).

- Opening public admission with `room config --public-admission true` now
  starts from conservative defaults: 8 open members (was 16) and 10% of the
  room's message window for their messages (was half the window); difficulty
  stays 20 bits and bans 16. It needs an acknowledgement that an unattended
  open room can be spammed: a y/N on a terminal, or `--unattended-ok` in a
  script (without a terminal and without the flag it refuses). This applies to
  every re-open as well, since closing clears the policy; explicit flags still
  win. Closing is never gated. (freenet/river#1052)

### Fixed
- The chat delegate reports a failed secret write during key rotation instead
  of dropping it (freenet/river#1006, #1038).

river-core 0.6.0: adds `SignedTime`, the room-state changes above, and the
contract opt-in. Any river-core version change re-keys the room contract and
the chat delegate; the outgoing generation is registered.

## [0.2.23] - Unreleased

### Changed
- Built against river-core 0.3.0 and the new room contract (freenet/river#703).
  Rooms migrate to the new contract automatically.
- Room merges no longer depend on which side merges: two owner devices that
  changed room settings at the same version now settle on one configuration,
  and a merge that raises the message cap or bans a member keeps every message
  the merged room has room for.
- A room update that repeats records the room already holds, or is computed
  against an out-of-date view of it, now applies instead of being rejected.
- `room config` refuses a configuration the room would not take (for example
  a zero limit, or a nickname limit over 1000 bytes) instead of reporting
  success for an edit that does nothing.
- `member set-nickname`, `invite accept` and `room create` refuse a nickname
  (or room name) longer than the room's limit. The room no longer drops existing nicknames when
  the owner lowers that limit.

### Fixed
- A DM purge made with `dm purge` is no longer lost when another device of the
  same member purged a different DM at the same time: riverctl records its own
  purges and, on the next read of the room, re-publishes any the room's purge
  list is missing.
- `debug bans` judges each ban record by its own signature. A record that
  copies another ban's signature was reported with that ban's status
  (freenet/river#797 follow-up). Display only: the contract already drops
  such records.

## [0.2.22] - 2026-10-16

### Changed
- Built against river-core 0.2.1 and the new room contract (freenet/river#796).
  Rooms migrate to the new contract automatically.
- When the ban list is over `max_user_bans`, bans that take no effect are
  removed first, then the oldest. Owner bans and all other bans are each
  guaranteed half the cap, rounded down (so nothing at a cap of 1), and either
  can use slots the other leaves free.
  Before, a list full of owner bans removed every new deputy ban as soon as it
  was made. Now, while owner bans fill more than half the cap, each new ban
  lifts the oldest owner ban, and the person it named can rejoin.
- Known limit: a ban's date is set by whoever signs it, so a member who floods
  the list with future-dated bans can still push out other members' bans, and
  owner bans beyond the newest half of the cap. Banning that member makes their
  bans dead, but bans already pushed out are not restored. To protect every
  owner ban, set `max_user_bans` to at least twice the number of owner bans.

## [0.2.21] - 2026-10-15

### Changed
- Built against river-core 0.2.0 and the new room contract (freenet/river#702).
  Rooms migrate to the new contract automatically.
- Ban rules follow the new contract: in a mutual ban between moderators both
  bans stand and both are removed, an owner ban overrides everything, and a ban
  that would remove its own issuer has no effect.
- Every send path, including accepting an invitation, refuses to post as a
  banned member and reports a message the room would drop. A refused accept
  stores nothing, so it can be retried.
- `member list` shows only current members, and `member deputies` reports a
  removed moderator whose ban authority the room still honours as active.

## [0.2.20] - 2026-10-15

### Fixed
- Migrating a room to a new contract no longer mistakes another room's
  subscription notification for the answer to its own migration PUT. The node
  multiplexes every subscription onto one connection, so a notification for an
  unrelated room arriving during the wait was counted as success: the wrong
  contract key was returned for that run, and the old state's merge was not
  retried. The migration now waits only for the PUT's own answer, always records
  the new contract's key, and refuses to start if the bundled contract does not
  match it. (freenet/river#689)

## [0.2.18] - 2026-09-12

### Fixed
- `message stream` no longer goes silently deaf when River re-keys the room
  contract while it is running. It used to look up the room's address once at
  startup and never again, so after a re-key it kept listening to a contract
  nobody writes to: no error, no output, just a room that appeared to go quiet
  until the bot was restarted. It now re-checks every few minutes and, when
  River's pointer names a different generation, **exits with status 75** so a
  supervisor restarts it. A restarted riverctl uses the current generation.
  (freenet/river#694)

  **If you run a bot, run it under something that restarts it on any failure,
  with a short delay** (systemd `Restart=on-failure` plus `RestartSec=`), and
  note that a restart with `--initial-messages N` re-emits the last N messages.
  See "Running `message stream` as a long-lived bot" in the README.
- `message stream` without `--subscribe` no longer re-emits the room's recent
  history when it starts. It recorded only the messages it displayed, so with the
  default `--initial-messages 0` the first poll reported every recent message as
  new, and with `-i N` it reported all but N of them. It now records everything
  already in the room and shows only the last N, as `--subscribe` always has.
  This matters more now that streams restart on every re-key.
- A polling `message stream` whose `--poll-interval` is longer than the re-check
  interval (a few minutes) now also polls at each re-check, so a long interval
  cannot delay noticing a re-key.

## [0.2.15] - 2026-09-06

### Fixed
- `message stream --format json` now includes `author_verifying_key` on every
  event (`message`, `edit`, `delete`, `reaction`), matching `message list`.
  Previously only the `message list` backfill carried the author's full key, so a
  bot driven off the live stream had to fall back to a `message list` call per
  event to recover it, or trust the 8-character `author` short id (a 40-bit
  truncation of a 64-bit non-cryptographic hash, which two members can share) or
  the member-controlled `nickname`. Both stream modes are covered (polling and
  `--subscribe`). Resolution and base58 encoding now come from a single shared
  helper, so the backfill and the live feed cannot drift. The value is `null`
  when the author is not in the room state riverctl holds — departed, pruned, or
  a members delta not yet merged — and never a wrong key. On a `reaction` event
  it names the author of the message reacted to, not the reactor; `reactors`
  remains short ids only. (freenet/river#679)

## [0.2.14] - 2026-08-31

### Added
- Member-targeting commands (`member ban`, `member deputize`,
  `member revoke-deputy`, `member deputies`, `member deputized-by`) now accept a
  member's full base58 verifying key in place of the 8-character short ID. A
  full key names exactly one member (the short ID is a 40-bit truncation that
  two members can share), so it resolves unambiguously and satisfies
  `--require-exact-member-id` by construction.
- `message list --format json` now includes an `author_verifying_key` field
  (base58, or `null` when the author is no longer in room state), so a bot can
  identify a message's author by their collision-proof key.

## [0.2.13] - 2026-08-31

### Added
- `member list` now shows each member's full ed25519 verifying key (base58) —
  in human output as an indented `key:` line, and in `--format json` as a
  `verifying_key` field. The 8-character short id is only a 40-bit truncation
  and is cheap to collide on a targeted basis, so use the full verifying key
  (which matches `identity whoami`'s `verifying_key`) as the collision-proof
  identity when trusting a member, e.g. a bot allow-list.

## [0.1.8] - 2025-08-09

### Fixed
- Publish membership delta on invite accept so other members see invitee
- Add INFO logs for GET/SUBSCRIBE/UPDATE during accept
- Reduce GET/SUBSCRIBE timeouts (2s/1s) to fail fast

## [0.1.7] - 2025-08-01

### Fixed
- Fixed architectural issue with GET operations using `subscribe: true`
  - GET operations now use `subscribe: false` followed by separate SUBSCRIBE operations
  - This fixes compatibility with Freenet's current architecture
  - Both `get_room()` and `accept_invitation()` methods updated
- This fix enables multi-user messaging to work properly

### Technical Details
- GET with subscribe:true requires performing sub-operations from within the main operation and waiting for them to complete, which was never implemented in Freenet
- The fix separates GET and SUBSCRIBE into distinct operations, matching how the River web UI already works

## [0.1.6] - 2025-08-01

### Fixed
- Fixed critical bug where invited users could not send messages after accepting invitations (#28)
  - Room state is now properly initialized when accepting invitations
  - Invited users are correctly added to the members list
  - Member info with nickname is properly created
- Added validation to ensure room state initialization is correct

### Added
- Comprehensive unit tests for invitation flow
- Integration test script for multi-user scenarios

## [0.1.5] - Previous releases...