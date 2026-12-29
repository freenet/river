---
description: Reader-position policy for room history and DM threads
globs:
  - ui/src/components/conversation.rs
  - ui/src/components/conversation/history_scroll.rs
  - ui/src/components/conversation/history_window.rs
  - ui/src/components/scroll_to_latest.rs
  - ui/src/components/foreground.rs
  - ui/src/components/app/document_title.rs
  - ui/src/components/direct_messages/dm_thread_modal.rs
  - ui/src/components/conversation/reply_highlight.rs
  - ui/src/components/members/newcomer_prompt.rs
  - ui/tests/*scroll*.spec.ts
  - ui/tests/conversation-history-position.spec.ts
  - ui/tests/room-unread-badge.spec.ts
  - ui/tests/sponsor-newcomer.spec.ts
paths:
  - "ui/src/components/conversation.rs"
  - "ui/src/components/conversation/history_scroll.rs"
  - "ui/src/components/conversation/history_window.rs"
  - "ui/src/components/scroll_to_latest.rs"
  - "ui/src/components/foreground.rs"
  - "ui/src/components/app/document_title.rs"
  - "ui/src/components/direct_messages/dm_thread_modal.rs"
  - "ui/src/components/conversation/reply_highlight.rs"
  - "ui/src/components/members/newcomer_prompt.rs"
  - "ui/tests/*scroll*.spec.ts"
  - "ui/tests/conversation-history-position.spec.ts"
  - "ui/tests/room-unread-badge.spec.ts"
  - "ui/tests/sponsor-newcomer.spec.ts"
---

# History scrolling

## Following a reader at the end

An arrival scrolls a room or a DM thread to its newest message only when
both of these hold at the moment it arrives:

1. **The history has layout** (on mobile, the chat panel is the one
   showing). The tab need not be visible, and a DM thread open over the room
   does not stop the room following: a reader who left the end in view (a
   background tab, an occluded or minimized window, a phone with its screen
   off, a DM thread) comes back to the end. Gated on the foreground, such a
   reader would stay parked above every arrival, and once the newest message
   sat past the band no later arrival would follow either.
2. **The reader is at the end or near it:** before the patch, the newest
   item's bottom (`bottom-sentinel` / `dm-bottom-sentinel`, the same edge as
   Latest and the read rule, not the scroller's absolute end) sits at most
   `FOLLOW_BAND_PX` (100) below the view's bottom edge, in a room and in a DM
   thread alike.

Following does not get around the read rule, which still requires the
foreground (`foreground::in_foreground`: the tab visible, the history with
layout, and for the room no DM thread open). Arrivals followed while away stay
unread until the reader is back. Then the newest is on screen, and the read
rule marks everything up to it read, including arrivals that scrolled above
the view while the reader was away, as it does for a burst in a visible tab.
An unread divider ([#459](https://github.com/freenet/river/issues/459)) is
what would show the reader where they left off.

**Only an arrival follows.** A tab becoming visible, a DM thread closing, or a
mobile panel revealing the chat never scrolls. Messages that arrived while a
mobile panel hid the chat stay below, Latest appears, and they stay unread
until the reader reaches them.

While another mobile panel replaces the chat, Latest is hidden with it, so
the open room's unread count, under its notification mode, shows in one place
per panel. Neither marks anything read, and both count as the room's row
badge does (`room_badge` in `document_title.rs`): every unread message, so
Muted shows nothing, and a Mentions & replies room's badge is quiet until an
arrival mentions or replies to the reader (freenet/river#1254).

- **Rooms:** the open room's row in the room list shows its count as every
  other row does (`room_list.rs`, while `MOBILE_VIEW` is not `Chat`;
  `md:hidden`, since on desktop the chat always shows). That panel's back
  arrow has no badge.
- **Members:** the room list is hidden too, so the panel's back arrow shows
  the count (`members-current-room-unread-badge`, opted into through
  `BackToChatButton`'s `current_room_badge`), and its accessible label and
  tooltip word it as the room's row does ("Back to chat, 2 unread messages",
  plus ", 1 mention or reply" in a Mentions & replies room).

While the chat shows, the open room's row has no badge, and the hamburger,
which shows only with the chat, always leaves the open room out.

The check is **stateless and measured before the patch.** It reads the DOM in
the render that brings the arrival, while the DOM still shows the previous
render (`follow_arrival_at_end`, `HistoryDom::arrival_follows`). Nothing is remembered
between arrivals, so no flag can latch:

- [#486](https://github.com/freenet/river/issues/486): the old follow gate
  latched closed after the composer grew or the gap passed 100px;
- [#508](https://github.com/freenet/river/issues/508): a stale pin plus the
  max-scroll clamp yanked a reader;
- [#723](https://github.com/freenet/river/issues/723): an arrival before the
  reader's settle never re-armed the pin.

Measuring after the patch would count the arrival's own height against the
band, so a tall arrival would never follow.

An arrival is a strictly newer newest message: `NewestKey` (the sender's
unclamped time, then id: display order) in the room, `DmKey` (timestamp, then
purge token) in a thread. An edit, a deletion of the newest, a message
inserted above it, and a join folding into the trailing event summary (which
raises the key) are told apart by it. The 60s clock-skew clamp only affects
grouping and the timestamp shown.

Current behavior:

- A reader dragging within the band when an arrival lands is taken to the
  end. There is no gesture guard: remembering that the reader had moved up
  (`reader_moved_up_since`) is the latch that caused #508.
- The history follows under every dialog and popover, a DM thread over the
  room included, and is read under all of them except that DM thread: member
  info, room settings, invite and ban dialogs, a reactor list, the
  reaction picker, and below 48rem the mobile message sheet
  (`conversation/mobile_surface.rs`). The reader is at the end anyway when the dialog
  closes, but those arrivals count as read without having been on screen
  unobstructed.
- While the reaction picker is open the reader's own wheel and one-finger
  touch scrolling are held off wherever they land, over the picker too (it
  has no scrollport, so a wheel let through there scrolls the history), as
  its old full-screen backdrop did, but only those input events: arrivals,
  following, the end hold and reads go on, and programmatic scrolling is
  untouched (`conversation/reaction_picker.rs`). A zoom is not held: a wheel
  with Ctrl down (Ctrl+wheel, or a touchpad pinch, which reaches the page as
  one), a touch with a second finger down (a pinch, until every finger has
  lifted) and keyboard zoom still reach the browser, and the layout change a
  zoom makes is not a scroll the hold prevents. Closing the picker, however
  it closes, releases the hold at once, along with any finger it captured
  mid-drag. A picker whose React is no longer inside the history's view
  (arrivals followed past it, or the conversation was hidden) holds nothing:
  the next wheel or one-finger drag closes it and scrolls as usual.
- Below 48rem a row tap, the + or the row's keyboard entry opens the one
  mobile message sheet, a native modal `<dialog>`
  (`conversation/mobile_message_sheet.rs`; its state and input hold are in
  `conversation/mobile_surface.rs`). A reaction chip opens nothing: a
  press on it reacts with its emoji, at every width. At every width a
  finger held on a chip, or Shift+Enter, opens its reactor list. A chip
  that moves in the standing order while it, or its open list, holds focus
  keeps that focus without scrolling (`conversation/reaction_focus.rs`);
  focus the reader has put elsewhere stays there, and none is taken while
  the reader is outside River's document. While the
  sheet is open the reader's wheel
  and one-finger touch scrolling outside its panel are held off, as the
  picker holds them, and the emoji row in its panel still scrolls sideways;
  a zoom (Ctrl+wheel, a pinch) is not held, nothing outside the dialog is captured, and every close path
  removes the listeners. It can be dragged down from anywhere on the screen
  to dismiss it (`conversation/mobile_sheet_drag.rs`): its backdrop and panel
  take no one-finger pan (`touch-action: pinch-zoom`), so the drag never
  scrolls the history, and a second finger cancels it. For 350 ms after a
  tap or click opens it, a pointer's click in it does nothing (a double
  tap's second tap); a key's does. Unlike the picker,
  a modal keeps holding while its message is still rendered, even after
  arrivals carried that row out of the history's view: only the message
  leaving the history closes it. Arrivals, following, the end hold and reads
  go on underneath as under the other dialogs, and opening or closing it
  never scrolls the history (focus returns to the row's control with
  `preventScroll`).

Known limitations:

- A same-millisecond (room) or same-second (DM) arrival whose id or token
  sorts lower than the previous newest is not followed
  ([#764](https://github.com/freenet/river/issues/764)).
- A room message stamped far ahead stays the last row until real time passes
  it, and messages posted meanwhile land above it and are not followed
  ([#70](https://github.com/freenet/river/issues/70), appending inbound messages regardless of timestamp).

## Room history

- Opening a room, an own send (in the render that shows it, once the room
  admits it: the composer holds it until then, `message_input.rs`), Latest,
  and a followed arrival request one instant move to the end (a waiting-list Jump
  requests a row instead; see below). A pending request carries its room so a room
  change cannot apply it to the next room. It waits for rows and visible
  layout when necessary. A request whose render would hold the range's end at
  the ceiling takes the latest range instead.
- After that request lands, an end hold keeps the end visible while the
  history or the chat area changes height: images loading, private messages
  decrypting, the composer growing, the phone keyboard opening. A scroll that
  settles within 4px of the scroller's absolute end, with the range reaching
  the latest message, arms the same hold, so a reader who scrolls back to the
  end by hand is held too. A change of newest message ends the hold,
  including deleting the newest, so an arrival follows only by the rule
  above; a followed arrival lands a new request, which holds again. A
  backfill, a message inserted above the newest, a trim and rows changing
  height keep it. Hiding the panel, changing rooms and an empty range release
  it, and so does a scroll the reader makes upward: one that raises both of
  the view's edges, the top edge more than 4px above where the view sits at
  the end, and ends more than 4px from the scroller's absolute end. Where the view
  sits at the end is taken afresh on every scroll event that keeps the hold
  (`end_hold_after_scroll`), so a reader leaving in steps of a pixel or two
  releases it as one larger scroll would, and a clamp or trim counts from the
  new end. The top edge is the reader's own move: content growing below the
  view, or the chat area shrinking, in the same frame as a scroll adds to the
  distance from the end but releases nobody inside the margin. A clamp from
  the chat area growing (the composer collapsing, the keyboard closing)
  raises only the top edge and keeps it, even when a row grows in the same
  frame. Known limitations: padding below the newest message
  lets a small upward scroll release the hold while the message is still
  visible and Latest stays hidden ([#765](https://github.com/freenet/river/issues/765)); a reader who scrolls up in
  the same frame the chat area grows by at least as much keeps the hold for
  that frame and is taken back to the end once, and their next scroll
  releases it ([#766](https://github.com/freenet/river/issues/766)).
- Outside that hold, a size change gets no correction: when the composer
  grows or the phone keyboard opens, the browser keeps the view's top edge,
  so the bottom of the view is covered. Paging and panel reveals retain their
  reading-position corrections, and so does the desktop member panel's
  toggle: opening or closing it changes the chat column's width and rewraps
  every row, so a reader at the end keeps the end hold (the resize takes the
  view back to the end), and anyone else has their reading row measured at
  the click and put back by an effect after each toggle's render, once the
  column has its new width (`capture_before_reflow`, `after_panel_render`).
  Two clicks before the first renders are two deferred writes, each
  rendered on its own: the first render's effect restores and measures
  again for the second. Once every toggle clicked has rendered, the capture
  is dropped, so it can never move the view at some later resize. A window
  resize gets no such correction. A hide is noticed from the container's size
  or from a patch landing while it has no layout (`note_patch_while_hidden`,
  which also re-observes the container), so a reveal restores the reader even
  when the ResizeObserver never reported the hide: a hide and reveal with no
  rendering update between them look like no change to it
  ([#799](https://github.com/freenet/river/issues/799)). Deleting the
  reading row uses the row above
  as the preferred fallback. The reading row is the first row whose top lies
  inside the view, else the row the view's top cuts through (a message
  taller than the view, not the row starting below the fold).
- A reply strip's jump (`conversation/reply_highlight.rs`) is not a
  request: it sets the history's `scrollTop` once, centring the quoted row
  (or putting the top of one taller than the view 12px below the view's
  top), and then counts as a reader's own scroll. Away from the end it
  releases the end hold, and its settle records the reading position;
  arrivals follow only by the rule above. It scrolls nothing outside the
  history, and a quoted message that is not rendered is left alone (no
  paging). The highlight is a two-second Web Animations API animation on the
  whole row; it changes no height.
- A waiting-list Jump to message, and a jump to a mention (`PENDING_MESSAGE_JUMP` /
  `ScrollTarget::Row`) IS a `ReaderPosition` request: it closes Discover,
  switches from the mobile Members view to Chat if needed, tries
  `complete_scroll_request` against already-mounted rows first when the
  history is visible and on the latest range, else expands `window_items`
  if the newcomer's newest visible message is outside the rendered tail (or
  releases held newer items), and suppresses `restore_reading_anchor` and
  `hold_end` on reveal/resize while `Row` is pending until
  `complete_scroll_request` sees the target row mounted, drops pending
  corrections, clears `end_hold`, delegates to `jump_to_reply_target`,
  re-arms `end_hold` via `hold_end` right away if `!has_newer` and the view
  sits within `NEWEST_IN_VIEW_SLACK_PX` of the end (no scroll event fires when
  `scrollTop` stays clamped), and marks `opening_snap_done` so backfill strips
  can mount mid-history. A `Row` request is cleared (preserving any existing
  `end_hold`) if its target disappears from `message_groups`, if a visible
  laid-out render (or post-render reveal) still fails to mount it, or on room
  switch, own send, or Latest.
- While wait dots for an edit, delete, or pending room join show over the
  history's bottom edge, a decorative spacer after `bottom-sentinel`
  (`user_wait_dots.rs`) adds a dot row and a gap below the newest message,
  snapping open after the dots' delay and shut once they have faded. It is
  content changing height below the view: a held end stays held, a parked
  reader is not moved, and Latest, the read rule and following still measure
  the message's edge, never the spacer. It carries no row or anchor key.
- Latest appears when the newest message's bottom is more than 4px below
  the visible area, or a held range withholds newer messages. The margin is
  measured against the message, not the padding below it. Its observer reports
  changes only, so whatever sets `newest_in_view` by hand (a room change) must
  also call `SentinelObserver::report_again`.
- A room's read marker advances when the history is in the foreground (not
  required for following), has completed its reveal restore, the rendered
  range reaches the room's latest message, and that message's bottom is on
  screen within the same 4px margin. It re-checks when the tab becomes
  visible (`DOCUMENT_VISIBLE`) or a DM thread closes (`OPEN_DM_THREAD`),
  without scrolling. Scrolling
  through a partial range does not advance it. Every mark-read path is
  bounded by the messages published in `NEWEST_SEEN`.
- The marker never rests on a message or join event dated more than 60 s ahead
  of this device's clock (`send_time::is_ahead`). Such a row stays last until
  its claimed time, and every arrival sorts above it, so a marker there would
  hide them all. `NEWEST_SEEN` therefore names the newest row that is not
  dated ahead (`settled`, where the marker goes) and the rows after it
  (`ahead`), which `RoomData::read_ahead` keeps out of the unread count one by
  one. That set lasts for the session: after a reload a seen message dated
  ahead counts again until the room is opened.
- A marker already stored on one (by an older build, or by a device with a
  fast clock) places nothing, as one that left the buffer does: the whole room
  counts as unread until its end is seen, which moves the marker back to a
  message it can rest on. Ask `read_marker_position` (`room_data.rs`) where a
  marker stands; do not look its id up. The desktop app follows the same rule
  (`apps/river-app/src/rooms/read.rs`). Known limits: if the room is not
  opened before the claimed time comes, that marker counts again and covers
  what arrived until then; an arrival stamped earlier than a marker inside the
  60 s tolerance is not counted; and "ahead" is by each device's own clock, so
  one with a wrong clock can disagree about a marker and store its own.

## Mentions

A message that @mentions the reader or replies to them is read on its own rule,
not the room's marker (`mentions_log.rs`, `conversation/mention_jump.rs`): once
at least half its row has been on screen in the foreground, or it was
dismissed or marked read. Unlike the room's marker, it stays unread under any
dialog (`modal_a11y::any_dialog_open`, the inbox included) and the mobile
message sheet, and is checked again when they close; the small popovers (the
reaction picker, a reactor list) do not count. The room's marker only supplies
a guess (`ReadMark::BehindMarker`) for messages found on the first look at a
room in a session, or that came together with the marker. One that lands behind the marker later, or that an edit
turns into a mention, is unread. So opening a room at its end leaves a
mention further up unread, and the jump bar at the top of the history offers
it. The check runs after renders, settles, resizes, log changes and the
foreground re-check, never while a request is pending or a reveal is not restored, and
scrolls nothing.

The bar's jump and the inbox's are the waiting-list Jump's row request (above),
through the same `PENDING_MESSAGE_JUMP`. The inbox sets it with the room
switch, and the room then opens at the message without passing through its end
(`ReaderPosition::open_for_jump`), so the messages below it stay unread. A target the room no longer
holds shows a toast.

The app root's width is the viewport's (`.app-root { width: 100vw }` in
`tailwind.css`), not just `position: fixed; inset: 0`. Narrowing the window,
Chromium lays the page out once with the new media queries and `vw` units but
the old width for the fixed root's `inset: 0`, so the chat column is briefly
wider. Full-width rows rewrap to it, the history gets shorter for that one
layout, the max-scroll clamp lowers `scrollTop` by 20-80px, and the end hold
reads that as the reader scrolling up and releases (#791; it reproduces with
a real window resize, not only in Playwright). `100vw` equals the viewport
only because nothing outside the root scrolls, which is why `html, body` are
`overflow: hidden`: a page scrollbar would make `100vw` wider than the root's
box. Do not drop either rule in a layout edit.

The conversation column (`.conversation-column` in `main.css`: the
history's content, Latest's frame and the composer, and the same parts of the
read-only view of a public room, `viewed_room.rs`) is capped at what a row
needs and centred on a wide window. That is horizontal only: every line in a
row is already bounded by the body's measure, so no row's height changes
with the panel's width beyond the cap (`message-rows.spec.ts`, "centring
changes no row's height"), and the scroller itself stays panel-wide.

Browser scroll anchoring is disabled on the room scroller, and a browser test
asserts the computed `overflow-anchor: none`. Custom position corrections
remain in place. Known limitation: late images and bulk removal above a parked
reader are not corrected ([#507](https://github.com/freenet/river/issues/507)).
Nor is a row's first reaction or its last reaction's removal: on a
desktop-width window with a mouse, a row with no reactions keeps no footer
line (`main.css`, "Controls at the end of the last line"), so either changes
the row's height by that line, as every reaction line did before #862. On
touch/hybrid pointers (`@media (hover: none), (any-pointer: coarse)`), the
newcomer reaction-chip eviction warning (`.msg-chip-eviction-warning`) also
adds or removes a line under reacted rows when the newcomer's own-record
threshold changes (hidden on fine-pointer mouse devices). A reader at the end
is held there; one parked below that row is moved.

## DM threads

DM threads share the policy: opening, own send and Latest jump instantly,
an own send being one to this thread (a send completing in another thread,
counted per `(room, peer)`, never moves it), and an inbound DM follows a reader at the end by the rule above, with the
same band. A thread opened empty has no opening to place, so its first DMs
follow by the same rule, in a hidden tab too. Latest
uses the same 4px message-bottom margin. The thread updates its read cutoff
to the newest rendered inbound DM timestamp only when it is in the foreground
and the newest DM's bottom is on screen, and re-checks when the tab becomes
visible.

A thread's opening, own send and followed arrival each set a pending request
to go to the end, in render, and that render queues an effect
(`queue_effect`) that completes it with an instant jump once the render is in
the DOM, like the room's `complete_scroll_request`. Dioxus drops a removed
scope's queued effects, so no placement can outlive its thread. An own send's
plaintext is cached in the same `defer` block that adds it to `ROOMS`
(`save_outbound_dm_now`), so the jump lands on the sent row's final
height. The placement and the read witness find the thread through the
global `dm-scroll-container` and `dm-bottom-sentinel` ids, and every caller
of the witness runs while its thread is mounted: its effects (whose queued
runs Dioxus drops with the thread), the Latest click, and the sentinel
observer, which is disconnected with the thread. A read the witness already
granted may still commit after a close.

This shared policy does not imply identical position correction machinery.
Known limitations: DM threads do not have the room history's end hold, so a
composer or keyboard resize gets no correction there at all
([#767](https://github.com/freenet/river/issues/767)); and the read cutoff is a whole second, so DMs from one peer
in the same second are read together, even if one arrived later or is still
below the fold ([#764](https://github.com/freenet/river/issues/764)). The thread's read rule is described in
[direct-messages.md](direct-messages.md).
