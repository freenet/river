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
- **The new address stays closed until the old rooms are there.** A room joined there
  first would win over the older copy, and its signing key with it. So the page looks
  for one record in the shared storage, `__river_address_move__`, which the old page
  writes when its copying has ended with nothing left behind. Without it, the page
  offers only the way to the old address, or to start without the older rooms.
- **Newcomers skip the detour.** If the node says that none of V44 and older is
  installed, the new page writes the record itself and opens. On a hosted node that
  asks about the whole node, not the user: once anyone there has used V44 or older,
  every newcomer is offered the detour. Decide before step 4 whether that is
  acceptable.
- **When in doubt, no record.** The old page does not write it while a generation is
  unread, silent or given up on, while a copy failed or was refused, or while an older
  identity is on offer. The next load tries again, except for a generation given up
  on: only "Look for rooms from older versions" asks that one again.
- **The old page writes the record already today**, so most people will not notice
  the move. Someone whose rooms came from V41 or older needs a second load of the old
  page after this release. A later re-key copies the record from the generation before it.
- **The way back stays.** At the new address, "Look for rooms from older versions"
  opens the old page, which searches and does not forward by itself.
- **The desktop app keeps the old address's identity.** It can therefore read every
  generation, and shares storage with the web app at either address. It opens links
  to both. riverctl does not use the delegate; it only writes the address into links.

## Steps

1. Publish the delegate that knows both addresses, at the old address, and release
   a desktop app with the same delegate. Give people time to open it.
   An older desktop app keeps writing to V44, where only the old address looks: rooms
   joined in it after the copy show up at the new one only after "Look for rooms from
   older versions".
2. Check that the released `fdev` still has the container the address was made
   from: `fdev website address --key ~/.config/river/web-container-keys-pq.toml`
   must print the new address. The container was merged after Freenet 1.0.3, so this
   needs a later release. If the address differs, the delegate needs the new one,
   which is another re-key.
3. If another delegate was published after V44 and before step 1's, set
   `LAST_GENERATION_BEFORE_MOVE` to it.
4. Set `MOVED` in `app_move.rs` and point new links at the new address
   (`published-contract/contract-id.txt`, `WEB_APP_ID` in `cli/src/shortkey.rs`).
   Other files name the address too: search for it in `Makefile.toml` and `scripts/`.
   Publish that build at the new address first, then at the old one. The old page
   then copies, records it, and goes to the new address by itself. If something may
   be left behind, it says so and lets the user choose. Going on without it has a
   price the page names: whoever then joins a room they had before is a new member
   there, and a key from V42 to V44 is not offered again later.
5. Publish later releases that change the delegate at both addresses.

Anything else that is copied between generations outside the migration journal (the
local message history, backlog #1550) must also be finished before the record is
written: add it to `app_move::PageLoad`.

## Proposal: stop the old address reading keys (not built)

After the move, whoever can forge the old Ed25519 key can still publish a page at
the old address that reads every room key. Closing that needs two things, in this
order, on each of the user's nodes:

1. The River page at the old address overwrites the rooms and signing keys in V44
   and older. Only that address can reach them. It does so only after the new
   address has read the data back and recorded that it did, which today's record
   does not say.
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
