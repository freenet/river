# Moving River to its post-quantum web address

River moves once, from `raAqMhMG7KUpXBU2SxgCQ3Vh4PYjttxdSWd9ftV7RLv` to
`GG5tGcBPGmRpGhNsyyo961pwxzjch4TmFBFkPtpvQacF` (freenet/freenet-core#6568). The
new address is the hash of the shared web container and of River's first key set.
Nothing is published there yet, and publishing needs Ian's approval.

## Why the order matters

The chat delegate files everything under the address of the calling app. From the
generation after V44 on, it gives both addresses the same storage
(`delegates/chat-delegate/src/app_address.rs`). V44 and older answer the new
address as if they held nothing, and always will.

- **The old address must keep serving River.** Only a page there can read V44 and
  older, so only it can copy the rooms of someone who skipped a release. Never run
  `fdev website forward` on it: that replaces the page with one that only forwards,
  and with `--final` it can never be changed back.
- **The new address never asks V44 or older.** It reads the migration journal to
  see whether their data was copied. If not, it links to the old address
  (`ui/src/components/app/app_move.rs`).
- **The desktop app keeps the old address's identity.** It can therefore read every
  generation, and shares storage with the web app at either address. It opens links
  to both. riverctl does not use the delegate; it only writes the address into links.

## Steps

1. Publish the delegate that knows both addresses, at the old address, and release
   a desktop app with the same delegate. Give people time to open it.
2. Check that the released `fdev` still has the container the address was made
   from: `fdev website address --key ~/.config/river/web-container-keys-pq.toml`
   must print the new address. The container was merged after Freenet 1.0.3, so this
   needs a later release. If the address differs, the delegate needs the new one,
   which is another re-key.
3. If another delegate was published after V44 and before step 1's, set
   `LAST_GENERATION_BEFORE_MOVE` to it.
4. Set `MOVED` in `app_move.rs` and point new links at the new address
   (`published-contract/contract-id.txt`, `WEB_APP_ID` in `cli/src/shortkey.rs`).
   Publish that build at the new address first, then at the old one. The old page
   then copies, saves, reads back, and goes to the new address by itself. If some
   generation has not answered, it offers the new address instead.
5. Publish later releases that change the delegate at both addresses.

Anything else that is copied between generations outside the migration journal (the
local message history, backlog #1550) must also be finished before the old page
leaves: add it to `app_move::Settled`.

## Proposal: stop the old address reading keys (not built)

After the move, whoever can forge the old Ed25519 key can still publish a page at
the old address that reads every room key. Closing that needs two things, in this
order, on each of the user's nodes:

1. The River page at the old address overwrites the rooms and signing keys in V44
   and older. Only that address can reach them. It does so only after the new
   address has read the data back and recorded that it did.
2. The delegate refuses the old address from then on. The page at the new address
   asks for this once, and the delegate remembers it.

What it costs:

- It cannot be undone. A room that was not copied, or a fault found later, can no
  longer be recovered from the older copies.
- The desktop app must first switch to the new address's identity, which each user
  approves once. Older desktop releases stop seeing rooms.
- It adds a delegate request, so it is another re-key.
- It protects only nodes where River was opened after the move, and nothing that
  was read before.

Until it is built, the old address keeps the access it has today.
