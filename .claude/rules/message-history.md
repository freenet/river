---
description: The message history saved on the user's own node, what it keeps and removes, and how it gives way to rooms and keys
globs:
  - common/src/history.rs
  - common/src/history/**
  - ui/src/message_history.rs
  - ui/src/components/message_history_view.rs
  - apps/river-app/src/rooms/history.rs
  - apps/river-app/src/chat/message_history.rs
paths:
  - "common/src/history.rs"
  - "common/src/history/**"
  - "ui/src/message_history.rs"
  - "ui/src/components/message_history_view.rs"
  - "apps/river-app/src/rooms/history.rs"
  - "apps/river-app/src/chat/message_history.rs"
---

# Message history

A room holds only its newest messages. Each client saves the ones it sees to the chat delegate's key-value store, for the user's own scrollback and search. The format, the writer and the reader are `river_core::history` (feature `history`); its module comment has the layout and the rules for concurrent writers. The web UI (`ui/src/message_history.rs`) and the desktop app (`apps/river-app/src/rooms/history.rs`) only decide when to save and how to reach the node.

- **Client only.** No contract or delegate crate may enable the `history` feature. Nothing here may change their WASM.
- **Not proof.** Records have no signatures. Never send one to another client or into a room.
- **Only what arrives while River is open is saved.** Both dialogs say so. The delegate does not record in the background. Join notices are not saved.
- **Ids are opaque bytes of any length.** Message, member and room ids change with post-quantum rooms. When a room moves to a new owner key, call `Archive::link(new, old)`, so that both histories read as one.
- **Rooms and keys come first.** History shares the delegate's quota with them. Before history adds anything, a trial write proves that the store takes it and keeps some space spare; never add a `history:` key without that, because a delegate that cannot write its list of keys answers nothing any more. When another write is refused, `make_room` drops history and the write goes again. In the web UI every request to the current delegate does this (`send_before_history`), so send through `send_delegate_request` or `NodeDelegateChannel`. In the desktop app the room work (`work.rs`) and the signing keys (`keys.rs`) ask for it; a new kind of write there must too.
- **Limits.** 32 MiB on the user's own node and 512 KiB on a node that may be hosted, which is any the web UI does not reach over a local or private address (`Limits`, `own_node`), dropped from the room that holds most, its oldest first, so that a flood in one room does not push out the others. A client does not save what it dropped again, although the room may still hold it. A node counts old versions of an overwritten value toward the quota, so rewrite a sealed chunk only for an edit or a deletion.

## What is removed

| Event | In the history |
|---|---|
| The author edits or deletes a message | The same, if a client sees the edit or deletion while the room holds it |
| The author is removed by a ban in force, their own or that of someone who had invited them | Their messages are hidden (the 1000 newest bans per room are remembered, and a member's never pushes out the owner's), if the issuer had authority over the author by the inviters saved with the messages. Shown again once the banned member is back in the room, or once the author has written there after a new invitation from someone else |
| The user leaves the room | Deleted, by the client that left or by the next one to start |

## Delegate migration

The walks that carry rooms skip `history:` keys (`candidate_keys`; the desktop's carry asks only for the keys it knows), so a large history never delays or fails them. Afterwards `Archive::carry_from` copies the newest history that fits the cap from the earlier generations. `GENERATIONS_WITHOUT_HISTORY` is how many of the oldest rows of `legacy_delegates.toml` are never asked; do not raise it for a generation that a build with history has used. It covers every generation from before River's address move (`app_move::LAST_GENERATION_BEFORE_MOVE`), so the move record need not wait for the carry-over; a test keeps it so.

Builds from before history list the keys and ignore them: their walk answers `RecoveredItem::Unrecognized`, which never fails a walk.
