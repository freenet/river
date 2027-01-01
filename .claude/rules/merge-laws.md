---
description: Merge-law rules for the room contract — required reading for any change under common/src/room_state/ or contracts/room-contract/
globs:
  - common/src/room_state/**/*.rs
  - common/src/room_state.rs
  - contracts/room-contract/src/**/*.rs
paths:
  - "common/src/room_state/**/*.rs"
  - "common/src/room_state.rs"
  - "contracts/room-contract/src/**/*.rs"
---

# Room-contract merge laws (freenet/river#703)

freenet-core checks contracts against merge laws (state commutativity,
associativity, idempotence, delta idempotence). A room merge that breaks one
forks rooms between peers. These rules hold the room contract to them.

## A validly signed record never fails a merge

`apply_delta` returns `Err` only for a forgery (a record whose signature no
key it could be checked against verifies) or a work bound exceeded. A record
that is validly signed but that the room does not admit (over a cap, at an
unknown secret version, a public message in a private room, a second record
for a member id this peer already holds) is SKIPPED on arrival and dropped
where held, by the same rule in both places. So is a ban whose known
issuer's key does not verify it: another peer may not know that issuer. A
ban whose issuer is known nowhere is kept on arrival and swept by the same
cleanup; neither kind counts toward `max_user_bans` (they are dropped before
the cap counts, so they cannot evict a stored ban). An `Err` for such a
record fails every merge with a peer holding it, in one direction only, and
nothing but its author can repair it.

A `MemberId` is a non-cryptographic hash, so two keys can share one. A peer
keeps the record for an id that it took first, as a member or as ban
evidence: a member or evidence record under another key for a held id is
skipped. Everything the id signed (`member_info`, messages, DMs, purge
records, bans, the records of members it invited) is checked against the held
record's key and skipped when it does not verify; only an owner-signed record
that fails is an error. So the key a peer holds for an id never changes while
content checked against it is held, and no merge leaves content that fails
`verify`.

What this leaves open, stated plainly: the members summary carries ids only,
so two peers holding different keys for one id never offer each other the
member record, and each keeps its own. Such a record survives cleanup while
something keeps the id required (a DM addressed to it, a current secret blob,
a ban that keeps it as evidence), and nothing signed by the key it displaced
can end that. If the real member has been pruned on every peer, a member can
place a record under another key for that id with such a reference and every
peer takes it, so that member's later records, messages, `member_info`,
invitees and their subtree are skipped everywhere: a member silencing another
member. The remedy is the owner removing the inviter of the displacing record.
Deciding one key per id across peers is freenet/river#991. Two peers holding
different keys for one id also keep re-offering each other the content the
other skips, and the split is not confined to that id: the side missing the
member's messages keeps an older message window (and the members it needs),
and bans the member issued take effect on one side only. The fork fuzz
requires such a pair to settle (one more exchange changes neither side) and
reports what still differs under `FORK_CONTESTED_REPORT`. Three-way merges
(`(a+b)+c` against `(a+c)+b`) also differ on the first exchange in rooms with
no shared id at all; that gap is freenet/river#985, not the member-id rule.

A configuration that fails the value checks is the one record that is never
dropped: an owner-signed one ranks below every valid configuration, so a
held one is replaced by any valid configuration, or by an invalid one of
higher rank, and an arriving one that does not outrank the held one is
skipped. A configuration the owner did not sign is never offered.

## Use the room's own merge

`ChatRoomStateV1::merge` (and `merge_from`) is an inherent method that
SHADOWS `ComposableState::merge`. Never call `ComposableState::merge` on a
room: the trait default reads retention horizons against the receiver's
pre-merge configuration, holds a whole state to the per-delta work bounds,
and is not commutative for rooms. The contract's `update_state` is pinned to
`merge_from` by a native test in `contracts/room-contract`. A receiver that
merges through its own summary (the UI) uses `merge_through_summary`, which
follows the same rules.

## Whole states are held to their own caps; deltas to the work bounds

A whole-state merge refuses an incoming state holding more bans, members,
ban evidence, provisional entries or provisional bans than its own
owner-signed configuration allows (verify's own bounds, compared before any
signature is checked), then applies EVERY
incoming record and lets the merged room's caps decide.

It also refuses, before any signature is checked, an incoming state whose
configuration does not outrank the receiver's (the merge ends in the
receiver's room) when it holds more bans, members, ban evidence, provisional
entries or provisional bans than one delta may carry in the receiver's room
(each cap at least its per-delta floor). A work-bound refusal: without it a replayed older owner-signed
configuration with a high cap would admit that many records, each checked
by the receiver. The honest case it also refuses is a peer still on an
older, higher cap after the owner lowered it: that peer takes the new
configuration from its own merge of the receiver's state and trims, and the
next exchange goes through (one extra round; the merge verifier treats a
refused merge as inconclusive). Do not trim what a
whole-state merge applies: a trim chooses before the merged room's own
removals run (a lowered `max_members`, a ban that removes an issuer), so the
two directions of one exchange differ.

A network delta is sent against a summary, without the receiver's state, so
it is trimmed (`trim_network_delta`, which calls `trim_to_work_bounds`) to
the work bounds of the receiver's room, for bans, members, ban evidence,
provisional entries and provisional bans: the sender's caps when the receiver will end with the sender's
configuration, otherwise the least bounds any room has. The rest follows in
later rounds. The trim keeps first the authors of the messages it keeps,
newest message first, each with its WHOLE missing invite chain while the
chains fit the receiver's member bound; an author whose chain does not fit
is left out with its messages. So every trimmed delta delivers messages
with members the receiver keeps, and the exchange always makes progress.
Anything that adds records to a network delta runs before the trim.

## The provisional field

The `provisional` field (entries and provisional bans of a Public room) is
unsigned as a whole; each record carries its own signature.

- Arrival only adds. An incoming entry that fails the room's current policy
  is skipped. A forged self-signature on an entry is an `Err`. With no active
  policy, nothing in the field is processed.
- Cleanup re-decides the provisional set on every pass.
- A provisional author's message or `member_info` is accepted on arrival under
  any key that a held record, or a held entry that passes the room's current
  policy, carries. Cleanup (C1, C2, C3) then decides which survive, so
  "skipped on arrival" never reads a record that cleanup drops.
- P2 (banned ids): only a ban by the owner or an owner deputy blocks a
  provisional entry for the banned id, whatever record holds it. A ban by the
  member's inviter (or another ancestor) removes the membership but does not
  block the entry, so a plain member cannot keep a newcomer out by inviting its
  key and banning it. An id removed only because its inviter was banned is
  blocked only where no record holds it. The deciding set is computed from the
  ban resolution and the deputies in `post_apply_cleanup`, never from one
  peer's arrival order.

## Caps are decided in cleanup, after removals

The field applies never remove a banned member or apply the
`max_members`, `max_recent_messages` or direct-message caps: they add,
dedup and sort. `post_apply_cleanup` caps bans first, removes banned
members, then repeats the inactivity prune and the member cap (deepest
invite chain first, then highest id) until a pass removes no member, and
only then truncates messages and direct messages to their caps. A member
cleanup removes therefore never takes a member, message or DM slot. A
member set may exceed `max_members` between the field applies and cleanup;
nothing reads it there.

## Events have a window of their own

`max_recent_messages` counts only messages that are not events. Beside them a
room keeps the newest `max_recent_events` events (joins): half as many, rounded
up. In one shared window a burst of joins in a busy room pushed the
conversation out of history.

- What decides the window is the message's own signed content
  (`RoomMessageBody::is_event`), never who the author is or what else the state
  holds. A sender and a receiver must agree on it, or the sender offers what
  the receiver drops, for ever.
- Each window has its own retention horizon in `MessagesSummary` (`horizon`,
  `event_horizon`), and `merge_may_have_withheld_a_survivor` checks each.
- The rule is applied in three places that must agree: the member loop's window
  scan, cleanup step 5b, and the test-only reference `prune_and_cap_members`.
- A provisional author's event is never kept: it would make which provisional
  messages the scan takes depend on the members.
- The event window is also how long a member who has never spoken stays in a
  busy room, since nothing else of theirs holds their place. Making it much
  smaller drops silent joiners sooner.
- The windows do not shield a room from `max_members`: the authors of both can
  together outnumber it, and that cap goes by invite depth, not by who spoke.

## The ban cap keeps bans in a fixed order

Over `max_user_bans`, `BansV1::enforce_user_ban_cap` keeps bans greedily in
one order: owner bans first (up to half the cap), then the other bans by
how high in the invite tree each ban's authority sits (a ban on a known
target at the target's depth minus one, a ban on an id known nowhere at its
issuer's depth), newest first within a level. Each ban is judged over the
bans kept before it, so the kept set does not depend on a ban the cap
drops. A ban that takes no effect given the kept bans, or repeats a kept
(issuer, target) pair, only fills the slots left at the end. Under the cap
it keeps every ban, sorted and once each. The cap, cleanup step 0-sig and step 4 read
the records known at the start of the pass within the ban evidence depth
cap (`BansV1::stable_known`). A ban whose issuer sits deeper, present or
not, takes no effect: step 0-sig drops it on every pass, before the cap or
ban resolution sees it, so no delivery order lets it remove anyone. This
applies to bans carried across a re-key too, and lowering `max_members`
below 4 lowers the cap with it, so existing bans by issuers deeper than the
new cap stop counting and are dropped (raising it again does not restore
them). The UI's Ban gate and `riverctl ban` refuse to sign such a ban
(`BansV1::issuer_within_depth_cap`).

Within one merge or cleanup each ban signature is verified at most once
(`ban::signature_memo`): the cap re-judges bans many times, and an
unmemoized cap at 200 bans costs tens of thousands of checks.

## Ban evidence keeps the record nearest the owner

A member who left can have two valid invite records. `BanEvidenceV1` keeps the
one at the least invite depth, then the lower digest, chosen by one walk from
the owner over the members, the held records and the arriving ones
(`choose_records`). Depth comes first because the depth cap judges it: a record
taken only brings members nearer the owner, so choosing among evidence records
never costs a member their last record within the cap, or the bans they issued. The earlier rule (lowest digest) could
push others past the cap, and which bans were lost depended on who merged
first. Peers with the same members and the same `max_members` choose the same
records. A PRESENT member's own record always wins over evidence for them, even
when it is deeper: members below them can then pass the cap, and their bans go,
on every peer alike. Peers that each keep a different record for a present
member can still choose differently below that member. Taking a shallower record also changes
the target's ancestors: a ban whose only authority was an inviter on the
deeper path stops taking effect.

## Summaries carry a rank, with a digest tie-break

A field that resolves two records by version carries the version AND a
signature or record digest in its summary (`(version, SigDigest)` and
similar), so two DIFFERENT records at one version are told apart and both
peers keep the higher one. A summary that carries only the version leaves two
peers holding different records unreconciled for good. See
`contract-summary-determinism.md` for the encoding rules.

## Post-quantum secret records follow the member's published key

A member key wrap and a v2 secret blob (freenet/river#43) are owner-signed
and sealed to the KEM key in the recipient's canonical `member_info`. Every
apply and cleanup runs `RoomSecretsV1::normalize_pq`, which keeps a wrap or
blob only while its key digest matches that record's key (then one per
member, or per (version, member), by the greater signature digest), and drops
a v1 blob once a kept v2 blob covers its (version, member). So a member who
publishes a new key loses the old records on every peer by the same rule,
and the owner's next back-fill seals new ones. This works because
`member_info` applies before `secrets` in a delta (field declaration order),
and because `normalize_pq` reads the `parent_state` the apply was given; a
record is checked against the key the merged room ends with, never one a
peer held earlier. As everywhere here, a record that fails is dropped, never
an error.

## Held state is normalized on every apply

`verify` accepts states no apply produces (a full-state PUT runs only
`verify`): duplicate records, records over a cap, blobs for members who left.
Every apply (an empty delta included) normalizes what is held by the same
rules arrivals meet, and `post_apply_cleanup` (which first reduces two records
for one member to one) leaves nothing a later apply would drop, so every state an apply or merge produces is a fixpoint of
`merge(S, S)`. Cleanup checks that itself: it runs its pass again on the
result, up to two extra passes, and stops at the first pass that changes
nothing (a pass can change what the next decides, for example when the
member cap removes a ban's issuer). If the third pass still changes the
state, that result is returned without a confirming pass: the bound is a
safety net, not a guarantee. No measured input has needed it. `verify` itself stays as it is:
tightening it would make the migration PUT reject states rooms hold today.

The contract's `validate_state` (not `verify`, which also runs on partial
states during a field apply) additionally requires a whole state to be a
cleanup fixpoint, compared as encoded bytes
(`ChatRoomStateV1::validate_whole_state`, which runs `verify` and the cleanup
under one ban-signature memo scope; struct `==` is wrong because
`MessagesV1::actions_state` is `#[serde(skip)]`).
So every state a peer holds is canonical, and clients send
`ChatRoomStateV1::normalized` in every whole-state PUT and full-state UPDATE:
freenet-core validates every incoming whole state before it merges it (UPDATE
as well as PUT), so a non-canonical whole state is refused on every path. That
holds for a host whose core does not honour the room contract's
`update_validates` marker. A core that honours it (none yet) skips that
pre-validation on hosts already holding the key, and the contract's own
`update_state` merges the valid part of a partly invalid whole state instead.
Deltas are not affected: the receiver applies them and then runs cleanup.

Two refusal modes follow from comparing against cleanup's output, and both
must stay unreachable for honest states:
- **Cleanup that has not converged.** Cleanup runs at most
  `MAX_CLEANUP_PASSES` passes. A state whose last pass still changed it is
  returned unconfirmed; it is a merge OUTPUT that validate then refuses
  (before this check, the next merge finished the job). The fork fuzz records
  the largest pass count it sees and CI asserts the bound is never reached
  (`fork_merge_closure_test.rs`).
- **An encoding change.** The comparison is on ciborium's bytes, so a ciborium
  (or serde attribute) change that re-encodes an existing state differently
  would refuse every state stored before it. Treat any change to the encoding
  of `ChatRoomStateV1` or its parts as a re-key that needs every stored state
  re-encoded, and check the captured-state fixtures still pass.

One limit, which predates #703: the contract does not apply an empty delta,
so a state stored by a full-state PUT that holds records the rules drop (for
example a member an owner ban removes) stays as stored until a non-empty
delta or a whole-state merge reaches it. Delta gossip between two peers that
hold nothing new for each other does not normalize it.

## The real check is FORK_SEEDS=1000

`common/tests/fork_merge_closure_test.rs` grows pairs of forks (honest,
adversarial, extended ban shapes, colliding configurations, and the rich mode:
secrets, private rooms, DMs, purges, pointers; and most of them again with join
events among the messages) and requires convergence, a
commutative first exchange, and cleanup and `merge(S, S)` fixpoints after
every apply and merge. The default seed count is a smoke test. Run
`FORK_SEEDS=1000` (with `CARGO_PROFILE_TEST_OPT_LEVEL=3`) before merging any
change to `common/src/room_state/`: one fix in #703 was found only at that
count.
