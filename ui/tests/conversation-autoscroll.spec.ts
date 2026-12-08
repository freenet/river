import { test, expect, Page } from "@playwright/test";
import { callRiverTest } from "./river-test";
import { hiddenTitleCount, roomUnreadBadge, selectListedRoom, setTabVisibility } from "./example-room";
import {
  AT_BOTTOM_EPSILON_PX,
  BAND_EDGES,
  FOLLOW_BAND_PX,
  HISTORY_ROWS,
  READING_ROW_BUDGET_PX,
  WELL_AWAY_FROM_END_PX,
  deliver,
  deliverOffscreen,
  distanceFromBottom,
  expectFollowed,
  expectMessageInView,
  expectParkedAwayFromEnd,
  expectReadingRow,
  expectRowHeld,
  expectSettledAtBottom,
  expectSettleWithheld,
  expectStaysPut,
  fillHistory,
  holdSettleEvents,
  addTestImageToRow,
  holdTestImage,
  newestRowFromViewBottom,
  nextFrames,
  openRoomAtBottom,
  readerLeavesTheEnd,
  readerReturnsToEnd,
  readerParksNewestBelow,
  readerScrollsTo,
  readerScrollsWithoutGesture,
  readingRow,
  releaseSettleEvents,
  rowOffset,
  scrollMetrics,
  settle,
  withheld,
} from "./history-geometry";
import { DM_PEER, closeThread, newestHistoryDm, openThread } from "./dm-thread";

/// A draft long enough to take more than WELL_AWAY_FROM_END_PX off the history.
const LONG_DRAFT = Array.from({ length: 12 }, (_, i) => `draft line ${i}`).join("\n");

// An arrival follows a reader at the end: the newest message's bottom within
// FOLLOW_BAND_PX of the view's bottom edge before the patch, whether or not
// the tab is visible. Anywhere else it keeps the reader's place, and the Latest button
// is how a reader reaches what arrived below them.
// Rationale: .claude/rules/history-scrolling.md.
//
// These began as the freenet/river#486 tests. #486 was the view NOT following
// new messages: the follow was gated on a 1px sentinel with a 100px
// `rootMargin`, and once the gap passed 100px nothing re-armed it. On the live
// Freenet room that meant 54 arrivals with the view frozen while the gap
// ratcheted from 147px to 2725px. Following is now stateless (measured on each
// arrival), so each test keeps #486's events (the composer taking the bottom
// off screen, a mid-list insert, the reader leaving and coming back,
// layout-only growth) and asserts that a reader at the end is followed and a
// parked one is not.
//
// "The view did not move" is measured on the row the reader is looking at
// (`expectRowHeld`, within READING_ROW_BUDGET_PX), never on the distance from
// the end, which grows with every arrival whether or not the view moved. When
// the chat area itself changes height (the composer) under a reader held at
// the end, the view keeps the end, so those steps measure the newest message
// against the bottom of the view (`expectRowHeld` with `fromBottom`).
//
// Assumes the example-data build, which exposes `window.__riverTest` for
// delivering INBOUND messages. Sending through the composer is an explicit
// request to go to the newest message, so it proves nothing about arrivals; A06
// below covers it.

test.describe("Arrivals follow a reader at the end (#486)", () => {
  test.use({ viewport: { width: 1280, height: 900 } });

  test("a burst of arrivals follows a reader at the end while the composer takes the bottom off screen", async ({
    page,
  }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    const roomyViewport = (await scrollMetrics(page)).client;
    const newest = await newestRowFromViewBottom(page);

    // Typing a long message grows the composer, which takes more than 100px off
    // the history in one step. That latched #486 with no network activity at
    // all, which is why #468 (the composer auto-resize) was one of its causes.
    await page.getByTestId("message-input").fill(LONG_DRAFT);

    // The premise, asserted rather than assumed: the window over the history
    // has to shrink by more than the old margin.
    await expect
      .poll(async () => (await scrollMetrics(page)).client, {
        timeout: 5_000,
        message:
          "premise: the composer did not grow by more than the old 100px " +
          "margin, so this test is not exercising #486's latch",
      })
      .toBeLessThan(roomyViewport - WELL_AWAY_FROM_END_PX);

    // The window shrinks from the bottom and the opening's end hold keeps the
    // end, so the newest message stays where it was above the composer.
    await expectRowHeld(page, newest.key, newest.gap, "the composer grew and the newest message moved", {
      fromBottom: "bottom",
    });

    // #486's recorded failure was a run of arrivals; a loop catches a follow
    // that works for one arrival and latches off for a later one.
    for (let i = 1; i <= 6; i++) {
      await deliver(page, `draft-open arrival ${i}`);
      await expectFollowed(page, `draft-open arrival ${i}`, `arrival ${i} landed while a draft was open and was not followed`);
    }

    // Clearing the draft gives the height back; the end still holds, so the
    // reader is still at the end and the next arrival follows too.
    await page.getByTestId("message-input").fill("");
    await expect
      .poll(async () => (await scrollMetrics(page)).client, { timeout: 5_000 })
      .toBeGreaterThan(roomyViewport - WELL_AWAY_FROM_END_PX);
    await expectSettledAtBottom(page, "the composer collapsed and the view lost its bottom edge");
    await deliver(page, "arrived after the draft was cleared");
    await expectFollowed(page, "arrived after the draft was cleared", "the draft was cleared and an arrival was not followed");
    await expect(page.getByTestId("scroll-to-bottom"), "nothing is below a followed reader").toHaveCount(0);
  });

  test("a mid-list insert that does not remount the last row does not move a reader near the end", async ({
    page,
  }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    // Out of the end hold, which an insert above the newest keeps.
    await readerLeavesTheEnd(page);
    const row = await expectReadingRow(page);
    const heightBefore = (await scrollMetrics(page)).height;

    // Tag the last row so we can prove afterwards that it was diffed, not
    // remounted. A remount is the old `onmounted` path; a diff is the content
    // change this test is about.
    //
    // It holds because of how the fixture ends, not by luck: "Team Chat Room"
    // finishes with messages from different authors, so its last group is a
    // single message whose key (its first message's id) cannot change when
    // something is inserted before it. `insertMessageBeforeLast` also signs
    // with its own key, so it can never merge into that group.
    await page.locator(HISTORY_ROWS).last().evaluate((row) => {
      (row as any).__riverProbe = "last-row";
    });

    await callRiverTest(
      page,
      "insertMessageBeforeLast",
      "inserted above the last row: " + "x".repeat(400)
    );
    await expect(
      page.getByText("inserted above the last row", { exact: false }),
      "premise: the insert should land",
    ).toHaveCount(1, { timeout: 5_000 });
    expect(
      (await scrollMetrics(page)).height,
      "premise: the insert should make the history taller",
    ).toBeGreaterThan(heightBefore);

    await expectRowHeld(page, row.key, row.top, "content grew above the last row and the view moved");

    const lastRowSurvived = await page
      .locator(HISTORY_ROWS)
      .last()
      .evaluate((row) => (row as any).__riverProbe === "last-row");
    expect(
      lastRowSurvived,
      "the last row remounted, so this exercised a remount rather than the " +
        "in-place content change it is meant to pin"
    ).toBe(true);
  });

  test("an arrival follows a reader who came back to the end, or was brought there by Latest", async ({ page }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    await fillHistory(page);

    // The reader scrolls back to the end THEMSELVES. Under the old pin, this
    // settle had to re-arm following; now the next arrival measures afresh.
    await readerScrollsTo(page, 0);
    await readerScrollsWithoutGesture(page, (await scrollMetrics(page)).height);
    await expectSettledAtBottom(page, "the reader's own scroll should reach the bottom");
    await deliver(page, "arrived after the reader scrolled back down");
    await expectFollowed(page, "arrived after the reader scrolled back down", "the reader returned to the end and an arrival was not followed");

    // Latest is a second, independent way back.
    await readerScrollsTo(page, 0);
    await expect(page.getByTestId("scroll-to-bottom")).toBeVisible({
      timeout: 5_000,
    });
    await page.getByTestId("scroll-to-bottom").click();
    await expectSettledAtBottom(page, "the scroll-to-latest button should reach the bottom");
    await deliver(page, "arrived after the button was used");
    await expectFollowed(page, "arrived after the button was used", "an arrival after Latest was not followed");
  });
});

test.describe("Layout-only growth does not move the view (#486)", () => {
  test.use({ viewport: { width: 1280, height: 900 } });

  test("a resize that reflows the history does not take a reader near the end to the newest message", async ({
    page,
  }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    // Near the end but out of the end hold, which keeps the end through
    // height changes (covered below).
    await readerLeavesTheEnd(page);

    const { height: before, top: topBefore } = await scrollMetrics(page);

    // Narrowing the window makes every message wrap onto more lines, so the
    // history gets taller and its end drops below the fold. No state changed,
    // so the grouped-message memo does not re-run; only a ResizeObserver sees
    // this. It is the same class as a late-loading image or a font swapping in.
    await page.setViewportSize({ width: 380, height: 900 });

    // The premise, asserted rather than assumed. How much a reflow grows the
    // history depends entirely on where the text happens to wrap: measured on
    // this fixture, 1280 -> 700 grows it by *zero* pixels, so a test written at
    // that width passes without the view ever having been pushed off the
    // bottom — it pins nothing. 1280 -> 380 grows it by ~340px. If a fixture or
    // layout change ever flattens that again, this fails loudly instead of
    // going quietly vacuous.
    await expect
      .poll(async () => (await scrollMetrics(page)).height, {
        timeout: 5_000,
        message:
          "narrowing the window did not make the history taller, so this test " +
          "is not exercising a reflow at all",
      })
      .toBeGreaterThan(before + WELL_AWAY_FROM_END_PX);

    // A reflow rewraps every row, so no row keeps its offset. What must hold
    // is the scroll position (the view stays anchored at its top), rather than
    // a jump to the newest message. Outside the end hold no resize gets a
    // correction, even where the narrower layout also changes the chat area's
    // height (mobile-safari: 762px -> 754px).
    await nextFrames(page);
    await page.waitForTimeout(600);
    expect(
      Math.abs((await scrollMetrics(page)).top - topBefore),
      "the history reflowed taller and the view was moved",
    ).toBeLessThanOrEqual(READING_ROW_BUDGET_PX);
  });

  test("does not drag a parked reader down when a resize reflows the history", async ({
    page,
  }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    await fillHistory(page);

    await readerScrollsTo(page, 0);
    await expect
      .poll(() => distanceFromBottom(page), { timeout: 5_000 })
      .toBeGreaterThan(WELL_AWAY_FROM_END_PX);

    // Exercise the same reflow with the reader parked: layout corrections
    // must not take a reader who scrolled up back to the end.
    await page.setViewportSize({ width: 380, height: 900 });
    await expect
      .poll(() => distanceFromBottom(page), { timeout: 5_000 })
      .toBeGreaterThan(WELL_AWAY_FROM_END_PX);
  });
});

// Regression tests for freenet/river#501: the #498 windowed tail slid its
// start index forward on every arrival, removing the oldest rendered rows in
// the same patch that appended the new message. Browser scroll anchoring
// rewrote scrollTop to hold the visible content still, `reader_moved_up_since`
// attributed the browser's adjustment to the reader, and both follow paths
// stood down — so a room deeper than the render window stopped following
// arrivals entirely, while every room the old suite seeded (~15-20 items vs a
// 60-item window) kept passing on the pre-window code path. With following
// gone, the window must still grow rather than slide, so the reader's rows
// stay where they are.
//
// Every test here therefore asserts its PREMISE first — the backfill sentinel
// is attached and the rendered row count is a windowed tail, not the whole
// fixture — so a fixture change that shrinks the room below the window makes
// these fail loudly instead of quietly regressing into small-room tests.
//
// The fixture: `?deep-history-room=1` adds a room of 188 alternating-author
// messages (alternation makes messages == display items, so >60 items is a
// guarantee) plus the 16 standard fixture messages, 204 in all. The default
// fixture is untouched; the describes above still exercise the small-room path.
test.describe("Windowed history keeps the reader's place through arrivals (#501)", () => {
  test.use({ viewport: { width: 1280, height: 900 } });

  const DEEP_ROOM = "Deep History Room";
  /// Seeded exactly at its max_recent_messages cap: every delivered arrival
  /// drains the oldest message, shifting every item index (#505 blocker 1).
  const CAPPED_ROOM = "Capped History Room";
  const DEEP_ROOM_PATH = "/?deep-history-room=1";

  /// A windowed tail is ~60 items + a separator or two; the whole fixture is
  /// ~200 items.
  function renderedRowCount(page: Page): Promise<number> {
    return page.locator(HISTORY_ROWS).count();
  }

  /// The premise all three tests stand on: the windowed render path is
  /// actually active. Without this, a fixture or window-size change could
  /// turn every test below into a duplicate of the small-room suite — the
  /// exact coverage gap that let #501 ship green.
  async function expectWindowedRenderActive(page: Page) {
    await expect(
      page.locator("#top-backfill-sentinel"),
      "premise: the backfill sentinel must be attached — if the room fits in " +
        "the window, nothing here exercises #501's code path"
    ).toHaveCount(1);
    const rows = await renderedRowCount(page);
    expect(
      rows,
      "premise: the deep room must render a windowed TAIL (~60 items plus " +
        "separators), not the whole fixture — a full render means the window " +
        "backfilled behind the reader's back or the fixture shrank"
    ).toBeLessThan(75);
    expect(
      rows,
      "premise: the windowed tail itself should be on the page"
    ).toBeGreaterThan(40);
  }

  /// Tag the first history row fully inside the container's viewport and
  /// return its viewport-relative top. scrollTop alone cannot see a window
  /// slide: with scroll anchoring disabled, dropping rows above the viewport
  /// leaves scrollTop untouched and shifts the CONTENT under it — the reader
  /// watches their message jump away while every offset reads steady. The
  /// probed row's rect is what catches that.
  async function tagVisibleRow(page: Page, flag: string): Promise<number | null> {
    return page.evaluate(([f, rowsSelector]) => {
      const container = document.getElementById("chat-scroll-container")!;
      const cRect = container.getBoundingClientRect();
      const rows = container.querySelectorAll(rowsSelector);
      for (const row of rows) {
        const r = row.getBoundingClientRect();
        if (r.top >= cRect.top && r.bottom <= cRect.bottom) {
          (row as any)[f] = true;
          return r.top;
        }
      }
      return null;
    }, [flag, HISTORY_ROWS]);
  }

  /// The tagged row's current viewport-relative top, or null if it left the
  /// DOM (i.e. the window slid out from under it).
  async function taggedRowTop(page: Page, flag: string): Promise<number | null> {
    return page.evaluate(([f, rowsSelector]) => {
      const rows = document.querySelectorAll(rowsSelector);
      for (const row of rows) {
        if ((row as any)[f]) {
          return row.getBoundingClientRect().top;
        }
      }
      return null;
    }, [flag, HISTORY_ROWS]);
  }

  test("a burst of arrivals in a windowed room follows a reader at the end", async ({
    page,
  }) => {
    await openRoomAtBottom(page, DEEP_ROOM, DEEP_ROOM_PATH);
    await expectWindowedRenderActive(page);
    const items = page.locator("[data-item-key]");
    const itemsBefore = await items.count();

    // The loop catches a follow that works for one arrival and not a later
    // one. Delivered arrivals alternate authors (see `test_author` in
    // test_hooks.rs), so each one is its own display item; six arrivals
    // folding into one group would exercise the windowing arithmetic zero
    // times.
    for (let i = 1; i <= 6; i++) {
      await deliver(page, `windowed arrival ${i}`);
      await expectFollowed(page, `windowed arrival ${i}`, `arrival ${i} in a windowed room was not followed`);
    }

    // Each followed arrival settles at the exact end, and that settle trims the window back to its opening size.
    await expect.poll(() => items.count(), { message: "the bottom-settle trim did not return the window to its opening size" }).toBeLessThanOrEqual(itemsBefore);
  });

  test("arrivals do not move a reader parked in a windowed room's history", async ({
    page,
  }) => {
    await openRoomAtBottom(page, DEEP_ROOM, DEEP_ROOM_PATH);
    await expectWindowedRenderActive(page);

    // Park mid-history: away from the end and far enough from the top not
    // to trigger a backfill.
    const mid = Math.floor((await scrollMetrics(page)).height / 2);
    await readerScrollsTo(page, mid);
    await expect
      .poll(() => distanceFromBottom(page), { timeout: 5_000 })
      .toBeGreaterThan(WELL_AWAY_FROM_END_PX);

    const probe = await tagVisibleRow(page, "__riverProbe501");
    expect(
      probe,
      "premise: a rendered row should be visible mid-history"
    ).not.toBeNull();

    for (let i = 1; i <= 3; i++) {
      await deliver(page, `parked windowed arrival ${i}`);
    }
    await expectStaysPut(
      page,
      "arrivals in a windowed room moved a parked reader's scroll offset"
    );

    const after = await taggedRowTop(page, "__riverProbe501");
    expect(
      after,
      "the probed row left the DOM — the window slid out from under a parked reader"
    ).not.toBeNull();
    expect(
      Math.abs(after! - probe!),
      "content shifted under a parked reader when arrivals landed"
    ).toBeLessThanOrEqual(2);
  });

  test("arrivals do not crawl a parked reader in an at-cap room", async ({
    page,
  }) => {
    // The at-cap room sits EXACTLY at max_recent_messages, so every arrival
    // drains the oldest message and shifts every item index down — the
    // steady state of every busy production room. A positional window anchor
    // then swaps the head's IDENTITY one item per arrival: the top rendered
    // row is removed in the same patch that appends the new one, and the
    // parked reader crawls upward one row height each time (#505 blocker 1).
    // The identity anchor must hold the head fixed instead.
    await openRoomAtBottom(page, CAPPED_ROOM, DEEP_ROOM_PATH);
    await expectWindowedRenderActive(page);

    const mid = Math.floor((await scrollMetrics(page)).height / 2);
    await readerScrollsTo(page, mid);
    await expect
      .poll(() => distanceFromBottom(page), { timeout: 5_000 })
      .toBeGreaterThan(WELL_AWAY_FROM_END_PX);

    const probe = await tagVisibleRow(page, "__riverProbeAtCap");
    expect(
      probe,
      "premise: a rendered row should be visible mid-history"
    ).not.toBeNull();

    for (let i = 1; i <= 4; i++) {
      await deliver(page, `at-cap arrival ${i}`);
    }
    await expectStaysPut(
      page,
      "at-cap arrivals moved a parked reader's scroll offset"
    );

    const after = await taggedRowTop(page, "__riverProbeAtCap");
    expect(
      after,
      "the probed row left the DOM — the at-cap window slid in content space"
    ).not.toBeNull();
    expect(
      Math.abs(after! - probe!),
      "content crawled under a parked reader as at-cap arrivals pruned the history"
    ).toBeLessThanOrEqual(2);
  });

  test("a batched at-cap drain does not crawl a parked reader (re-keyed head group)", async ({
    page,
  }) => {
    // The capped room's fillers come in same-author PAIRS, so its display
    // groups hold two messages — the dominant production shape. A batch of
    // 61 arrivals drains 61 messages: ~30 whole pairs past the window head,
    // plus one half-pair that RE-KEYS the group at the drain boundary (a
    // group's key is its first message's id — the new key exists in no
    // pre-patch row). The window must re-anchor on the surviving neighbors
    // (spare keys) and the reposition must measure through a surviving row
    // (probe walk), or the parked reader's view is torn away (#505
    // re-review blocker).
    //
    // No scrollTop-stability assertion here, deliberately: the compensation
    // MOVES scrollTop to hold the CONTENT still. The probed row's rect is
    // the thing that must not move.
    await openRoomAtBottom(page, CAPPED_ROOM, DEEP_ROOM_PATH);
    await expectWindowedRenderActive(page);

    // Park just far enough up to leave the end, NOT mid-history: the 61-message
    // batch drains ~30 display items off the FRONT of a 74-item room, so a
    // row tagged mid-history is inside the pruned range and legitimately
    // leaves the DOM — which row exactly depends on per-engine row heights,
    // so tagging there is flaky by construction rather than by timing. The
    // rows just above the fold are the newest ones; they survive the drain,
    // and holding THEM still is the property under test.
    //
    // Deliberately NO settle wait before delivering: the batch lands while
    // the reader's `scrollend` is still in flight, so the reposition has to
    // hold the rows without a settle having recorded where the reader is.
    const parkedAt = Math.max(0, (await scrollMetrics(page)).max - 400);
    await readerScrollsTo(page, parkedAt);
    await expect
      .poll(() => distanceFromBottom(page), { timeout: 5_000 })
      .toBeGreaterThan(WELL_AWAY_FROM_END_PX);

    const probe = await tagVisibleRow(page, "__riverProbeBatch");
    expect(
      probe,
      "premise: a rendered row should be visible above the fold"
    ).not.toBeNull();

    const beforeBatch = await renderedRowCount(page);
    await callRiverTest(page, "appendMessages", 61);
    // The batch landed and the SURVIVING remainder of the old window is still
    // rendered (the arrivals alone add 61 rows; losing the survivors would
    // shrink the count back toward the window size).
    await expect
      .poll(() => renderedRowCount(page), {
        timeout: 5_000,
        message:
          "premise: the batch should land with the surviving window rows kept",
      })
      .toBeGreaterThan(beforeBatch + 30);
    // Let scroll events from the reposition settle before measuring.
    await page.waitForTimeout(300);

    const after = await taggedRowTop(page, "__riverProbeBatch");
    expect(
      after,
      "the probed row left the DOM — the window lost the surviving rows " +
        "under a parked reader"
    ).not.toBeNull();
    expect(
      Math.abs(after! - probe!),
      "content moved under a parked reader across a batched at-cap drain"
    ).toBeLessThanOrEqual(3);
  });

  test("backfill paging reveals older history and keeps the reader's place", async ({
    page,
  }) => {
    await openRoomAtBottom(page, DEEP_ROOM, DEEP_ROOM_PATH);
    await expectWindowedRenderActive(page);
    const initialRows = await renderedRowCount(page);

    // Scroll to the very top and tag the current head ITEM row IN THE SAME
    // browser task — the sentinel's IntersectionObserver fires in a later
    // task, so the tag always lands before the backfill. The head's date
    // SEPARATOR is not a valid probe: when older rows land above it, the day
    // no longer starts at the old head, so that row legitimately leaves the
    // DOM. The item row itself survives — item identity is exactly what the
    // window anchors on.
    const probeTop = await page.evaluate(() => {
      const c = document.getElementById("chat-scroll-container")!;
      c.scrollTop = 0;
      const row = c.querySelector('[data-testid="conversation-history"] > [data-item-key]') as HTMLElement;
      (row as any).__riverPagingProbe = true;
      return row.getBoundingClientRect().top;
    });

    // The first growth step reveals a full page of older rows...
    await expect
      .poll(() => renderedRowCount(page), {
        timeout: 5_000,
        message: "reaching the top should backfill a page of older rows",
      })
      .toBeGreaterThan(initialRows + 40);

    // ...and the restore keeps the row the reader was looking at where it
    // was: the revealed rows land ABOVE, the offset is re-anchored by the
    // container's measured growth.
    const probeAfter = await taggedRowTop(page, "__riverPagingProbe");
    expect(
      probeAfter,
      "the pre-backfill head row must survive a backfill"
    ).not.toBeNull();
    expect(
      Math.abs(probeAfter! - probeTop),
      "a backfill must not move the reader's view"
    ).toBeLessThanOrEqual(3);

    // Repeated paging must reach the very oldest history — a growth step
    // that reveals nothing dead-ends here and the loop times out.
    const oldestFiller = page.getByText("history filler 00", { exact: false });
    for (let i = 0; i < 6 && (await oldestFiller.count()) === 0; i++) {
      const before = await renderedRowCount(page);
      await page.evaluate(() => {
        document.getElementById("chat-scroll-container")!.scrollTop = 0;
      });
      await expect
        .poll(() => renderedRowCount(page), {
          timeout: 5_000,
          message: `paging step ${i} revealed no further rows`,
        })
        .toBeGreaterThan(before);
    }
    expect(
      await oldestFiller.count(),
      "paging back through the whole room must reach the oldest filler"
    ).toBe(1);
  });

  test("backfill still reveals older rows after arrivals grew the window", async ({
    page,
  }) => {
    // #505 blocker 2: arrivals grow an anchored window past its REQUESTED
    // size. A growth step computed from the stale request then resolves to a
    // start the window already renders — zero new rows, no DOM change, the
    // sentinel's IntersectionObserver never re-fires, and paging dead-ends.
    // The growth step must come from the RENDERED size.
    await openRoomAtBottom(page, DEEP_ROOM, DEEP_ROOM_PATH);
    await expectWindowedRenderActive(page);

    // Park mid-history so the batch below grows the window (a settle at the
    // end would trim the divergence away before paging).
    const mid = Math.floor((await scrollMetrics(page)).height / 2);
    await readerScrollsTo(page, mid);
    await expect
      .poll(() => distanceFromBottom(page), { timeout: 5_000 })
      .toBeGreaterThan(WELL_AWAY_FROM_END_PX);

    const beforeBatch = await renderedRowCount(page);
    // One batched delivery of more than a whole growth step, in a single
    // state mutation — as a network delta carrying many messages does.
    await callRiverTest(page, "appendMessages", 61);
    await expect
      .poll(() => renderedRowCount(page), {
        timeout: 5_000,
        message:
          "premise: the batch should grow the anchored window past one whole " +
          "growth step — without that divergence this test exercises nothing",
      })
      .toBeGreaterThan(beforeBatch + 55);

    // Now page up. The FIRST sentinel fire must reveal older rows.
    const beforePaging = await renderedRowCount(page);
    await page.evaluate(() => {
      document.getElementById("chat-scroll-container")!.scrollTop = 0;
    });
    await expect
      .poll(() => renderedRowCount(page), {
        timeout: 5_000,
        message:
          "the first backfill after an arrival burst revealed no older rows — " +
          "the growth step dead-ended (#505 blocker 2)",
      })
      .toBeGreaterThan(beforePaging + 40);
  });

  test("opening a deep room lands settled at the bottom with the initial window", async ({
    page,
  }) => {
    // `openRoomAtBottom` itself asserts the settle; the premise check is what
    // rules out the H2 failure shape, where the backfill sentinel fires from
    // scrollTop 0 before the opening snap and cascades the window over the
    // whole room (the row count would be ~200, not ~62). Note the H2 race is
    // timing-dependent in a live browser — this test catches it when it
    // fires, but the deterministic guard is the source pin on the sentinel's
    // `opening_snap_done` mount gate in conversation.rs.
    await openRoomAtBottom(page, DEEP_ROOM, DEEP_ROOM_PATH);
    await expectWindowedRenderActive(page);

    // And it STAYS settled: a late backfill restore racing the opening snap
    // (H3) would park the view at the restore anchor moments later.
    await expectStaysPut(page, "the view moved after the room-open snap settled");
    await expectSettledAtBottom(
      page,
      "the room should still be at its newest message after settling"
    );
  });
});

// Scroll regression coverage. Cases A01 and A04–A06 live below: settle timing
// (A01), the render ceiling and uneven-row trim (A04, A05), and own send (A06).
// The others are in other specifications: content above a parked reader and a
// deleted reading row (A02) and a hidden panel (A03) in
// conversation-history-position.spec.ts, unseen arrivals, Latest and read state
// (A07) in room-unread-badge.spec.ts, and edit-form reachability (A08) in
// message-layout.spec.ts. They encode explicit navigation: the view moves
// only when the reader asks (opening a room, sending, Latest).

// Fixture assumptions from ui/src/example_data.rs, named where they are consumed.
/// Rows the history renders when a room opens, and trims back to.
const INITIAL_RENDERED_ITEMS = 60;
/// How far arrivals alone may grow the rendered range from an opening window
/// (WINDOW_ITEMS_CEILING in conversation/history_window.rs).
const ARRIVAL_CEILING_ITEMS = INITIAL_RENDERED_ITEMS * 4;
/// How far above the end the newer-history trigger reaches (BACKFILL_LEAD_PX).
const NEWER_TRIGGER_REACH_PX = 800;
/// The trim above the reader must be far larger than the view, or a broken
/// correction could hide inside it: at least this many view heights. Derived
/// from the view rather than fixed in pixels, so a row-height change does not
/// need the number re-tuned (it was ~6,000px in #747's last review round and
/// 4,205px once rows got shorter, against a 593px view).
const NEWER_PAGE_SHIFT_FLOOR_VIEWS = 3;
/// Tall rows at the head of "Tall Head Room" (at its message cap).
const TALL_HEAD_TALL_ROWS = 8;
/// Tall rows at the head of "Uneven Tail Room", numbered 00 up.
const UNEVEN_TAIL_TALL_ROWS = 40;

test.describe("Arrival before the reader's settle (A01)", () => {
  test.use({ viewport: { width: 1280, height: 900 } });

  // freenet/river#723: an arrival patched between "back at the end" and the
  // reader's settle must be followed. The follow measures the pre-patch DOM,
  // not a pin a settle has to re-arm, so the missing settle cannot stop it.
  test("an arrival patched before the reader's return-to-bottom settles follows them", async ({
    page,
  }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    await fillHistory(page);
    await readerScrollsWithoutGesture(page, 0);
    await expectParkedAwayFromEnd(page);

    await holdSettleEvents(page);
    await page.evaluate(() => {
      const el = document.getElementById("chat-scroll-container")!;
      el.scrollTop = el.scrollHeight;
    });
    await expectSettleWithheld(page);
    expect(await distanceFromBottom(page), "premise: the reader is back at the end").toBeLessThanOrEqual(
      AT_BOTTOM_EPSILON_PX,
    );
    await deliverOffscreen(page, "arrived before the reader's settle");
    await nextFrames(page);
    await releaseSettleEvents(page);

    await expectFollowed(
      page,
      "arrived before the reader's settle",
      "the reader returned to the end, a message landed before their settle, and it was not followed",
    );
  });

  // freenet/river#508. The reader scrolls up and, before their settle, a burst
  // drains TALL rows from the head of an at-cap room, so the history shrinks
  // under them and the browser clamps their offset. The follow pin, still
  // stale-true, used to read that clamp as "not moved" and take the view to
  // the end. Invariant: the row they scrolled to stays where it is.
  test("a shrinking at-cap burst before the reader's settle keeps their row", async ({ page }) => {
    await openRoomAtBottom(page, "Tall Head Room", "/?uneven-history=1");
    await expect(
      page.locator("[data-item-key]").first(),
      "premise: the room's oldest rows are the tall ones",
    ).toContainText("tall filler");

    await holdSettleEvents(page);
    await readerScrollsTo(page, (await scrollMetrics(page)).top - 300);
    await expectSettleWithheld(page);
    const row = await readingRow(page);
    expect(row, "premise: a row is fully in view after scrolling up").not.toBeNull();
    const heightBefore = (await scrollMetrics(page)).height;

    // One arrival per tall row: the at-cap prune drains exactly those.
    await callRiverTest(page, "appendMessages", TALL_HEAD_TALL_ROWS);
    await expect(page.getByText("tall filler", { exact: false })).toHaveCount(0, { timeout: 5_000 });
    expect(
      heightBefore - (await scrollMetrics(page)).height,
      "premise: the burst should shrink the history by more than the reader scrolled",
    ).toBeGreaterThan(300);
    await nextFrames(page);
    await releaseSettleEvents(page);

    await expectRowHeld(page, row!.key, row!.top, "the reader's row moved when a burst shrank the history before their settle");
  });
});

/// Scroll the history to its top and wait for backfill to add rows.
async function backfillOnce(page: Page, why: string) {
  const before = await page.locator("[data-item-key]").count();
  await page.evaluate(() => {
    document.getElementById("chat-scroll-container")!.scrollTop = 0;
  });
  await expect.poll(() => page.locator("[data-item-key]").count(), { message: why }).toBeGreaterThan(before);
}

/// Backfill until the tall rows render, then return to the end. Returns the
/// rendered row counts the history went through after the return.
async function backfillThenReturn(page: Page): Promise<number[]> {
  const tallest = page.getByText(`tall filler ${UNEVEN_TAIL_TALL_ROWS - 1} line 00`, { exact: false });
  for (let i = 0; i < 5 && (await tallest.count()) === 0; i++) {
    await backfillOnce(page, "backfill revealed no more rows on the way to the tall rows");
  }
  await expect(tallest, "premise: backfill should reach the tall rows").toHaveCount(1);
  return observeRowCounts(page, { returnToEnd: true });
}

/// The rendered row counts the history goes through over two seconds, each
/// recorded only when it changes. With `returnToEnd`, the jump to the end is
/// made after the observer is installed, so its first patch is not missed.
function observeRowCounts(page: Page, { returnToEnd = false } = {}): Promise<number[]> {
  return page.evaluate(async (returnToEnd) => {
    const hist = document.querySelector('[data-testid="conversation-history"]')!;
    const counts: number[] = [];
    let last = hist.querySelectorAll("[data-item-key]").length;
    const observer = new MutationObserver(() => {
      const n = hist.querySelectorAll("[data-item-key]").length;
      if (n !== last) counts.push((last = n));
    });
    observer.observe(hist, { childList: true });
    try {
      if (returnToEnd) {
        const c = document.getElementById("chat-scroll-container")!;
        c.scrollTop = c.scrollHeight;
      }
      await new Promise((r) => setTimeout(r, 2_000));
    } finally {
      observer.disconnect();
    }
    return counts;
  }, returnToEnd);
}

/// The Deep History Room fixture: 188 fillers + 16 standard messages, capped
/// at DEEP_ROOM_MAX_RECENT_MESSAGES.
const DEEP_ROOM_SEEDED = 204;
const DEEP_ROOM_CAP = 300;
/// A burst that passes the render ceiling from the room's opening window: its
/// prune (204 + 200 - 300 = 104 messages) stays above that window's start.
const CEILING_BURST = 200;

/// Park in the Deep History Room, then send a 200-message burst that passes
/// the ceiling and prunes the oldest messages, but not the reader's.
async function parkPastTheCeiling(page: Page) {
  await openRoomAtBottom(page, "Deep History Room", "/?deep-history-room=1");
  // Below the backfill strip (top 800px), near the head of the window.
  await readerScrollsWithoutGesture(page, 1_000);
  const row = await readingRow(page, "history filler");
  expect(row, "premise: a filler row is fully in view").not.toBeNull();
  const fillerIndex = Number(/history filler (\d+)/.exec(row!.text)![1]);

  const pruned = DEEP_ROOM_SEEDED + CEILING_BURST - DEEP_ROOM_CAP;
  expect(
    fillerIndex,
    "premise: the reader's message survives the prune, so it is still in the room",
  ).toBeGreaterThanOrEqual(pruned);
  await callRiverTest(page, "appendMessages", CEILING_BURST);
  // The newest arrivals are withheld, so check the oldest one instead.
  await expect(page.getByText("batched arrival 00", { exact: false })).toHaveCount(1, {
    timeout: 10_000,
  });
  await expect.poll(() => withheld(page), { message: "premise: the burst should pass the ceiling" }).toBeGreaterThan(0);
  await expect(page.getByTestId("scroll-to-bottom"), "premise: the burst should have landed").toBeVisible();
  await expect(
    page.getByText(`history filler ${String(pruned - 1).padStart(2, "0")}:`, { exact: false }),
    "premise: the prune should have landed",
  ).toHaveCount(0);
  await expectRowHeld(page, row!.key, row!.top, "a burst past the render ceiling took the reader off a message the room still holds");
  return row!;
}

/// The view is at the end of the history with `text`'s message entirely
/// above the composer.
async function expectAtEndShowing(page: Page, text: string, why: string) {
  await expectSettledAtBottom(page, why);
  await expectMessageInView(page, text, why);
}

async function expectNewestRow(page: Page, text: string) {
  await expect(page.locator("[data-item-key]").last(), "the expected message is not the newest row").toContainText(text);
}

test.describe("Render ceiling and trimming (A04, A05)", () => {
  test.use({ viewport: { width: 1280, height: 900 } });

  // Reading down a held range pages withheld messages in until it reaches the
  // newest one.
  test("reading down a held range pages the withheld messages in", async ({ page }) => {
    await parkPastTheCeiling(page);
    await callRiverTest(page, "appendMessage", "newest after the burst");
    await expect.poll(() => withheld(page)).toBeGreaterThan(0);

    // Already at the end means no scroll and no settle to wait for.
    const readToEnd = async () => {
      if ((await distanceFromBottom(page)) > AT_BOTTOM_EPSILON_PX) {
        await readerScrollsWithoutGesture(page, (await scrollMetrics(page)).height);
      }
    };
    for (let i = 0; i < 10 && (await withheld(page)) > 0; i++) {
      const before = await withheld(page);
      await readToEnd();
      await expect.poll(() => withheld(page), { message: "reading down revealed no newer messages" }).toBeLessThan(before);
    }
    expect(await withheld(page), "the newer messages never all paged in").toBe(0);
    await readToEnd();
    await expect(page.locator("[data-item-key]").last()).toContainText("newest after the burst");
    await expectSettledAtBottom(page, "the end of the paged range is not the newest message");
    await expect(page.getByTestId("scroll-to-bottom"), "the catch-up button is still shown at the newest message").toBeHidden();

    // Reaching the newest page must not leave later arrivals withheld, and a
    // reader at the end follows them.
    await deliver(page, "arrival after paging to the newest");
    await expectFollowed(page, "arrival after paging to the newest", "an arrival after paging to the newest was not followed");
  });

  // Latest from a held range takes the latest range, lands at the end once, and the next arrival follows.
  test("Latest from a held range selects the latest range and goes to the end", async ({ page }) => {
    await parkPastTheCeiling(page);
    await callRiverTest(page, "appendMessage", "newest before Latest");
    await expect.poll(() => withheld(page), { message: "premise: newer messages are held back" }).toBeGreaterThan(0);
    await expect(
      page.getByText("newest before Latest", { exact: false }),
      "premise: the newest message is outside the held range",
    ).toHaveCount(0);

    await page.getByTestId("scroll-to-bottom").click();

    await expectNewestRow(page, "newest before Latest");
    await expectAtEndShowing(page, "newest before Latest", "Latest from a held range did not go to the end");
    expect(await withheld(page), "the range after Latest still withholds newer items").toBe(0);
    await expect(page.getByTestId("scroll-to-bottom"), "Latest stayed shown at the newest message").toHaveCount(0);
    await deliver(page, "arrival after Latest from a held range");
    await expectFollowed(
      page,
      "arrival after Latest from a held range",
      "the arrival after Latest from a held range was not followed",
    );
  });

  // A newer page trims ~6,000px above the reader (#747's last review round)
  // as it slides the range's start past the ceiling. The reader's row stays
  // put through that page and the next arrival.
  test("a newer page keeps the reader's row", async ({ page }) => {
    await openRoomAtBottom(page, "Deep History Room", "/?deep-history-room=1&deep-history-retention=1");
    await readerScrollsWithoutGesture(page, 1_000);
    await callRiverTest(page, "appendMessages", 450);
    await expect
      .poll(() => withheld(page), { message: "premise: the burst should hold more than one page" })
      .toBeGreaterThan(INITIAL_RENDERED_ITEMS);
    const before = await withheld(page);

    // One task: move into the trigger's reach and note the row in view, with
    // its offset in the content, before the page lands.
    const row = await page.evaluate(() => {
      const c = document.getElementById("chat-scroll-container")!;
      c.scrollTop = c.scrollHeight - c.clientHeight - 400;
      const cTop = c.getBoundingClientRect().top;
      for (const r of Array.from(c.querySelectorAll<HTMLElement>("[data-item-key]"))) {
        const rect = r.getBoundingClientRect();
        if (rect.height > 0 && rect.top >= cTop && rect.bottom <= cTop + c.clientHeight) {
          const top = rect.top - cTop;
          return { key: r.getAttribute("data-item-key")!, top, contentTop: top + c.scrollTop, view: c.clientHeight };
        }
      }
      return null;
    });
    expect(row, "premise: a row is fully in view").not.toBeNull();
    await expect.poll(() => withheld(page), { message: "premise: a newer page should land" }).toBeLessThan(before);
    // The row's content offset drops by exactly the height trimmed above it.
    const contentTopAfter = await page.evaluate((k) => {
      const c = document.getElementById("chat-scroll-container")!;
      const r = c.querySelector(`[data-item-key="${CSS.escape(k)}"]`);
      return r ? r.getBoundingClientRect().top - c.getBoundingClientRect().top + c.scrollTop : null;
    }, row!.key);
    expect(contentTopAfter, "premise: the reader's row is still rendered").not.toBeNull();
    expect(
      row!.contentTop - contentTopAfter!,
      `premise: the newer page should trim at least ${NEWER_PAGE_SHIFT_FLOOR_VIEWS} views (${row!.view}px each) above the reader`,
    ).toBeGreaterThanOrEqual(NEWER_PAGE_SHIFT_FLOOR_VIEWS * row!.view);
    await expectRowHeld(page, row!.key, row!.top, "a newer page moved the reader's row");

    const paged = await withheld(page);
    await callRiverTest(page, "appendMessage", "arrival after a newer page");
    await expect.poll(() => withheld(page), { message: "premise: the arrival should land" }).toBe(paged + 1);
    await expectRowHeld(page, row!.key, row!.top, "the arrival after a newer page moved the reader's row");
  });

  /// Fill the opening range to the render ceiling below a parked reader, then
  /// deliver `text`. Past the ceiling a parked reader's range holds its end
  /// (`HistoryWindow::resolve_held`), so exactly that message is withheld.
  async function holdOneNewerItem(page: Page, text: string) {
    // The retention variant keeps the burst from pruning under the range.
    await openRoomAtBottom(page, "Deep History Room", "/?deep-history-room=1&deep-history-retention=1");
    // Below the backfill strip (top 800px), as in `parkPastTheCeiling`.
    await readerScrollsWithoutGesture(page, 1_000);
    const rendered = await page.locator("[data-item-key]").count();
    await callRiverTest(page, "appendMessages", ARRIVAL_CEILING_ITEMS - rendered);
    await expect
      .poll(() => page.locator("[data-item-key]").count(), { message: "premise: the burst should fill the range to the ceiling" })
      .toBe(ARRIVAL_CEILING_ITEMS);
    expect(await withheld(page), "premise: nothing is held at the ceiling").toBe(0);
    await callRiverTest(page, "appendMessage", text);
    await expect.poll(() => withheld(page), { message: "premise: one more arrival should hold the end" }).toBe(1);
    expect(
      await distanceFromBottom(page),
      "premise: the reader is out of the newer-history trigger's reach until they jump",
    ).toBeGreaterThan(NEWER_TRIGGER_REACH_PX);
  }

  /// Jump to the held range's end and settle there in ONE task, so the settle
  /// runs while newer items are still withheld, before the newer-history
  /// trigger pages the last item in.
  async function settleAtHeldEnd(page: Page) {
    await page.evaluate(() => {
      const c = document.getElementById("chat-scroll-container")!;
      c.scrollTop = c.scrollHeight;
      c.dispatchEvent(new Event("scrollend"));
    });
  }

  // The reader settles while the final item is still withheld, then it pages
  // in without another reader scroll. The next arrival must render, and a
  // reader the page left near the end follows it (#747).
  test("an arrival after the final newer page renders and follows a reader near the end", async ({ page }) => {
    await holdOneNewerItem(page, "short newest");
    await settleAtHeldEnd(page);
    await expect.poll(() => withheld(page), { message: "premise: the final newer page should land" }).toBe(0);
    await expect(
      page.locator("[data-item-key]").last(),
      "premise: the last item paged in rather than jumping to latest",
    ).toContainText("short newest");
    expect(await distanceFromBottom(page), "premise: the page-in left the reader near the end").toBeLessThanOrEqual(
      WELL_AWAY_FROM_END_PX,
    );

    // The page-in left them within the band, so a tall arrival renders and
    // is followed rather than withheld (#747).
    await callRiverTest(page, "appendMessage", `arrival after the final page ${"y".repeat(1_000)}`);
    await expect(
      page.locator("[data-item-key]").last(),
      "the arrival after the final newer page was not rendered",
    ).toContainText("arrival after the final page", { timeout: 5_000 });
    await expectSettledAtBottom(page, "an arrival after the final newer page was not followed");
  });

  // A tall final page leaves the reader away from the end. A subsequent
  // arrival must render without taking them to the newest message.
  test("a final newer page that lands outside the band does not resume following", async ({ page }) => {
    await holdOneNewerItem(page, `tall newest ${"y".repeat(1_500)}`);
    await settleAtHeldEnd(page);
    await expect.poll(() => withheld(page), { message: "premise: the final newer page should land" }).toBe(0);
    await nextFrames(page);
    expect(
      await distanceFromBottom(page),
      "a page-in from outside the band took the reader to the bottom",
    ).toBeGreaterThan(WELL_AWAY_FROM_END_PX);

    await deliverOffscreen(page, "arrival below the band");
    await nextFrames(page);
    expect(
      await distanceFromBottom(page),
      "an arrival after a page-in from outside the band was followed",
    ).toBeGreaterThan(WELL_AWAY_FROM_END_PX);
  });

  // A reader idle at the exact end follows a burst past the ceiling: the
  // follow request takes the latest range instead of holding the end, and the
  // DOM stays bounded by that range.
  test("bursts past the ceiling follow an idle reader at the exact end with a bounded DOM", async ({ page }) => {
    await openRoomAtBottom(page, "Deep History Room", "/?deep-history-room=1");
    expect(await distanceFromBottom(page), "premise: the reader is at the exact end").toBeLessThanOrEqual(
      AT_BOTTOM_EPSILON_PX,
    );

    await callRiverTest(page, "appendMessages", CEILING_BURST);
    await expect(
      page.locator("[data-item-key]").last(),
      "a burst past the ceiling was withheld from a reader at the end",
    ).toContainText(`batched arrival ${CEILING_BURST - 1}`, { timeout: 10_000 });
    await expectSettledAtBottom(page, "a burst past the ceiling was not followed");
    expect(await withheld(page), "the followed range withholds newer items").toBe(0);
    expect(await page.locator("[data-item-key]").count(), "a followed burst grew the DOM past the ceiling").toBeLessThanOrEqual(
      ARRIVAL_CEILING_ITEMS,
    );

    await callRiverTest(page, "appendMessage", "newest after the idle bursts");
    await expectFollowed(page, "newest after the idle bursts", "an arrival after the burst was not followed");
  });

  // A settle at the bottom schedules the trim for the next task. A reader who
  // moves in between must keep their rows. The 5px case is just outside the
  // 2px rounding slack and rejects a widened near-bottom trim allowance.
  for (const distance of [5, 1_500]) {
    test(`a trim scheduled at the bottom stands down when the reader moves ${distance}px before it runs`, async ({ page }) => {
      await openRoomAtBottom(page, "Deep History Room", "/?deep-history-room=1");
      // Backfill grows the window and leaves the reader near the top.
      await backfillOnce(page, "premise: backfill should grow the window past its initial size");
      const rows = await page.locator("[data-item-key]").count();
      expect(rows, "premise: the window is grown").toBeGreaterThan(INITIAL_RENDERED_ITEMS);

      // One task: land at the end, settle (schedules the trim), move up.
      const row = await page.evaluate((distance) => {
        const c = document.getElementById("chat-scroll-container")!;
        c.scrollTop = c.scrollHeight;
        c.dispatchEvent(new Event("scrollend"));
        c.scrollTop = c.scrollHeight - c.clientHeight - distance;
        const cTop = c.getBoundingClientRect().top;
        for (const r of Array.from(c.querySelectorAll<HTMLElement>("[data-item-key]"))) {
          const rect = r.getBoundingClientRect();
          if (rect.height > 0 && rect.top >= cTop && rect.bottom <= cTop + c.clientHeight) {
            return {
              key: r.getAttribute("data-item-key")!,
              top: rect.top - cTop,
              distance: c.scrollHeight - c.scrollTop - c.clientHeight,
            };
          }
        }
        return null;
      }, distance);
      expect(row, "premise: a row is fully in view after moving up").not.toBeNull();
      expect(row!.distance, "premise: the reader moved the intended distance from the end").toBeCloseTo(distance, 0);

      await expectRowHeld(page, row!.key, row!.top, "a trim scheduled before the reader moved shifted their row");
      expect(await page.locator("[data-item-key]").count(), "the stale trim removed rows").toBe(rows);

      // Prove the grown window is eligible to trim once the reader returns.
      await readerScrollsWithoutGesture(page, (await scrollMetrics(page)).height);
      await expect.poll(() => page.locator("[data-item-key]").count(), {
        message: "returning to the exact bottom should trim the grown window",
      }).toBe(INITIAL_RENDERED_ITEMS);
      await expectSettledAtBottom(page, "the trim left the view off the end");
    });
  }

  // Tall older rows and a short retained tail. At an ordinary height the
  // measured tail clears the backfill strip, so the window trims once and stays
  // trimmed, and paging back still works.
  test("returning to the end after paging into tall rows trims once and stays bounded", async ({
    page,
  }) => {
    await openRoomAtBottom(page, "Uneven Tail Room", "/?uneven-history=1");
    const counts = await backfillThenReturn(page);
    expect(counts, "the window should trim back to its initial size exactly once").toEqual([INITIAL_RENDERED_ITEMS]);
    await expectSettledAtBottom(page, "the trim left the view off the end");

    await backfillOnce(page, "paging back after the trim revealed nothing");
  });
});

test.describe("Trimming on a very tall viewport (A05)", () => {
  // A zoomed-out window or tall portrait monitor: a trimmed window sits inside
  // the backfill strip's reach, so the measured tail skips the trim. The old
  // average-height estimate, inflated by the tall rows, trimmed anyway, and
  // trim and backfill looped on room open.
  test.use({ viewport: { width: 1280, height: 5_800 } });

  test("an uneven-height room settles instead of trimming and refilling", async ({ page }) => {
    await openRoomAtBottom(page, "Uneven Tail Room", "/?uneven-history=1");
    // Measured, not estimated: the height of the newest INITIAL_RENDERED_ITEMS rows.
    const tail = await page.evaluate((n) => {
      const c = document.getElementById("chat-scroll-container")!;
      const rows = c.querySelectorAll<HTMLElement>("[data-item-key]");
      return c.scrollHeight - rows[rows.length - n].offsetTop;
    }, INITIAL_RENDERED_ITEMS);
    expect(
      tail,
      "premise: a trimmed (initial-size, short) window must sit within the backfill strip's reach of the viewport",
    ).toBeLessThan((await scrollMetrics(page)).client + 800);

    const counts = await observeRowCounts(page);
    expect(
      counts.length,
      `the window kept trimming and refilling with no reader input (row counts: ${counts.slice(0, 8).join(" → ")}…)`,
    ).toBeLessThanOrEqual(1);
  });
});

// Your own message takes the view to the end of the history once, from
// wherever you were reading, after the send applies locally.
// It leaves no pin behind, and a send that fails to apply goes nowhere.
test.describe("Own send goes to the newest message once (A06)", () => {
  test.use({ viewport: { width: 1280, height: 900 } });

  /// Send `text` with Enter, the way a reader does.
  async function sendWithEnter(page: Page, text: string) {
    const input = page.getByTestId("message-input");
    await input.fill(text);
    await input.press("Enter");
    await expect(input, "the draft was not cleared").toHaveValue("");
  }

  test("sending from the top of the history submits, clears the draft and goes to the latest message once", async ({
    page,
  }) => {
    await openRoomAtBottom(page, "Your Private Room");
    await fillHistory(page);
    await readerScrollsWithoutGesture(page, 0);
    await expectParkedAwayFromEnd(page, "premise: reading older messages");

    await sendWithEnter(page, "own send while reading history");

    await expectNewestRow(page, "own send while reading history");
    await expectAtEndShowing(page, "own send while reading history", "a send from the top did not go to the latest message");

    // The send left the reader at the end, so the next arrival follows by the
    // ordinary rule; once they scroll away, the send has left nothing behind.
    await deliver(page, "arrived after the send");
    await expectFollowed(page, "arrived after the send", "an arrival after a send was not followed from the end");
    await readerScrollsWithoutGesture(page, 0);
    await deliver(page, "arrived after the reader left");
    await expectStaysPut(page, "an arrival moved a reader who left the end after sending: the send started a pin");
  });

  test("sending from a held range selects the latest range and goes to the end", async ({ page }) => {
    await parkPastTheCeiling(page);
    await callRiverTest(page, "appendMessage", "newest before the send");
    await expect.poll(() => withheld(page), { message: "premise: newer messages are held back" }).toBeGreaterThan(0);
    await expect(
      page.getByText("newest before the send", { exact: false }),
      "premise: the newest message is outside the held range",
    ).toHaveCount(0);

    await sendWithEnter(page, "own send from a held range");

    await expectNewestRow(page, "own send from a held range");
    await expectAtEndShowing(page, "own send from a held range", "a send from a held range did not go to the end");
    expect(await withheld(page), "the range after the send still withholds newer items").toBe(0);
    await expect(
      page.getByText("newest before the send", { exact: false }),
      "the messages that were held back are not in the latest range",
    ).toHaveCount(1);
  });

  test("a slow send from a held range takes the latest range when the room admits it", { tag: "@chromium-only" }, async ({
    page,
  }) => {
    await parkPastTheCeiling(page);
    await callRiverTest(page, "appendMessage", "newest before the slow send");
    await expect.poll(() => withheld(page), { message: "premise: newer messages are held back" }).toBeGreaterThan(0);

    await callRiverTest(page, "holdMessageSigning");
    const input = page.getByTestId("message-input");
    await input.fill("slow send from a held range");
    await input.press("Enter");
    // Being signed, it is the composer's alone: nothing moves yet.
    await expect(page.getByTestId("message-composer-box")).toHaveAttribute("data-sending", "true");
    expect(await withheld(page), "nothing in the history to go to yet").toBeGreaterThan(0);
    await callRiverTest(page, "releaseMessageSigning");
    await expectAtEndShowing(page, "slow send from a held range", "the committed send is not at the end");
    expect(await withheld(page), "the send took the latest range").toBe(0);
    await expect(input).toHaveValue("");
  });

  // A send's scroll belongs to the room it was sent in. A switch that lands
  // after the keypress but before the send applies leaves the new room to its
  // own opening, and a later arrival there must not finish the old room's send.
  test("a room switch between the send and its render cancels the send's scroll", { tag: "@chromium-only" }, async ({ page }) => {
    await openRoomAtBottom(page, "Your Private Room");
    await fillHistory(page, "other room");
    await selectListedRoom(page, "Team Chat Room");
    await expectSettledAtBottom(page, "premise: the room opens at its newest message");
    await page.getByTestId("message-input").fill("own send before a room switch");

    // One task: the keypress starts the send, and the switch is queued ahead
    // of the send's local apply, which runs two task hops later.
    await page.evaluate(() => {
      document
        .getElementById("message-input")!
        .dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
      (window as any).__riverTest.switchRoom("Your Private Room");
    });
    await expect(page.getByRole("heading", { name: "Your Private Room" })).toBeVisible();
    await expectSettledAtBottom(page, "the room switched to did not open at its newest message");

    await readerScrollsWithoutGesture(page, 0);
    await expectParkedAwayFromEnd(page, "premise: reading older messages in the room switched to");
    const row = await expectReadingRow(page);
    await deliverOffscreen(page, "arrival after the room switch");
    await expectRowHeld(page, row.key, row.top, "an arrival in the new room finished the old room's send");

    // Checked last, so it cannot disturb the scenario: the send did apply.
    await selectListedRoom(page, "Team Chat Room");
    await expect(
      page.getByText("own send before a room switch", { exact: false }),
      "premise: the send should have applied in the room it was sent from",
    ).toHaveCount(1);
  });

  test("a send while its signature is slow leaves the reader in place, then goes to the end once admitted", { tag: "@chromium-only" }, async ({
    page,
  }) => {
    await openRoomAtBottom(page, "Your Private Room");
    await fillHistory(page);
    await readerScrollsWithoutGesture(page, 0);
    await expectParkedAwayFromEnd(page, "premise: reading older messages");
    const reading = await expectReadingRow(page);

    // The delegate has not answered: nothing reaches the room, and the
    // composer keeps the text, so nothing moves the reader.
    await callRiverTest(page, "holdMessageSigning");
    const input = page.getByTestId("message-input");
    await input.fill("own send while signing is slow");
    await input.press("Enter");
    await expect(page.getByTestId("message-composer-box")).toHaveAttribute("data-sending", "true");
    await expectRowHeld(page, reading.key, reading.top, "a send still being signed moved the reader");
    await callRiverTest(page, "releaseMessageSigning");
    await expectAtEndShowing(page, "own send while signing is slow", "the admitted send is not at the end");
    await expect(
      page.getByTestId("conversation-history").getByText("own send while signing is slow", { exact: false }),
    ).toHaveCount(1);
  });

  test("a send the room does not admit goes back to the composer with the reason, and the reader stays put", { tag: "@chromium-only" }, async ({
    page,
  }) => {
    const applyFailures: string[] = [];
    page.on("console", (msg) => {
      if (msg.text().includes("Failed to apply message delta")) applyFailures.push(msg.text());
    });
    await openRoomAtBottom(page, "Your Private Room");
    await fillHistory(page);
    await readerScrollsWithoutGesture(page, 0);
    await expectParkedAwayFromEnd(page, "premise: reading older messages");
    const reading = await expectReadingRow(page);

    // A message the room does not admit (its signature is corrupted), so the
    // send fails at the local apply. The typed text is never dropped: the
    // composer takes it back, with the reason, and nothing moves.
    await callRiverTest(page, "forgeNextSendSignature");
    const input = page.getByTestId("message-input");
    await input.fill("own send that fails to apply");
    await input.press("Enter");
    await expect
      .poll(() => applyFailures.length, {
        message: "premise: the send should reach the local apply and not be admitted there",
      })
      .toBeGreaterThan(0);

    await expect(page.getByTestId("composer-send-error")).toContainText("did not admit");
    await expect(input, "the draft is back").toHaveValue("own send that fails to apply");
    await expectRowHeld(page, reading.key, reading.top, "a refused send moved the reader");
    await expect(
      page.getByTestId("conversation-history").getByText("own send that fails to apply", { exact: false }),
      "the room holds no copy of a message it did not admit",
    ).toHaveCount(0);
  });
});

// Once an explicit request (opening a room, an own send,
// Latest) has put the reader at the end, the end stays in view while rows
// change height (a private room's placeholders decrypting, an image added by a test, font
// swaps), until the reader first scrolls away. An arrival ends the hold; a
// followed one lands a new request, which holds again.
//
// The growing row holds an image, added by the test, whose request is held until the test
// lets it load, two short messages above the end.
test.describe("The end holds after an explicit request", () => {
  test.use({ viewport: { width: 1280, height: 900 } });

  const imageRow = (page: Page) => page.locator("[data-item-key]", { hasText: "image fixture" });

  /// A growing row, its image still loading, two short messages above the end of the
  /// open room. All three arrive while the reader is parked at the top, so
  /// nothing follows them and the room is unread.
  async function addLoadingImageAboveTheEnd(page: Page, image: { requested: () => number }) {
    await readerScrollsWithoutGesture(page, 0);
    await callRiverTest(page, "appendMessage", "image fixture above the end");
    await expect(imageRow(page)).toHaveCount(1, { timeout: 5_000 });
    await deliverOffscreen(page, "below the image 1");
    await deliverOffscreen(page, "below the image 2");
    await addTestImageToRow(page, "image fixture");
    await expect.poll(image.requested, { message: "premise: the image is requested and held" }).toBeGreaterThan(0);
  }

  /// Let the image load, and wait for its row to grow.
  async function loadImage(page: Page, image: { release: () => Promise<void> }) {
    const height = () => imageRow(page).evaluate((r) => r.getBoundingClientRect().height);
    const before = await height();
    await image.release();
    await expect
      .poll(height, { message: "premise: the row should grow when the image lays out" })
      .toBeGreaterThan(before + 50);
  }

  const teamChatBadge = (page: Page) => roomUnreadBadge(page, "Team Chat Room");

  /// Leave Team Chat and open it again: an opening request, with the image
  /// still loading in view above the end.
  async function reopenTeamChat(page: Page) {
    await selectListedRoom(page, "Public Discussion Room");
    await expect(teamChatBadge(page), "premise: the messages below the reader left Team Chat unread").toBeVisible();
    await selectListedRoom(page, "Team Chat Room");
    await page.mouse.move(0, 0);
    await expectSettledAtBottom(page, "premise: the room opens at its newest message");
    const imageTop = await rowOffset(page, (await imageRow(page).getAttribute("data-item-key"))!);
    expect(imageTop, "premise: the growing row is in view").toBeGreaterThan(0);
  }

  test("a row growing above the end after the room opens keeps the newest message in view, and the room read", async ({
    page,
  }) => {
    const image = await holdTestImage(page);
    await openRoomAtBottom(page, "Team Chat Room");
    await addLoadingImageAboveTheEnd(page, image);
    await reopenTeamChat(page);

    await loadImage(page, image);

    await expectSettledAtBottom(page, "a row grew above the end after the room opened and left the newest message off screen");
    await expect(page.getByTestId("scroll-to-bottom"), "Latest offered at the end").toHaveCount(0);
    await selectListedRoom(page, "Public Discussion Room");
    await expect(teamChatBadge(page), "the room opened at its newest message and still counts it unread").toHaveCount(0);
  });

  test("once the reader scrolls away, the same growth does not move them", async ({ page }) => {
    const image = await holdTestImage(page);
    await openRoomAtBottom(page, "Team Chat Room");
    await addLoadingImageAboveTheEnd(page, image);
    await reopenTeamChat(page);
    await readerScrollsWithoutGesture(page, (await scrollMetrics(page)).top - 150);
    await expectParkedAwayFromEnd(page, "premise: the reader scrolled away from the end");
    const row = await expectReadingRow(page);
    expect(
      (await rowOffset(page, (await imageRow(page).getAttribute("data-item-key"))!))!,
      "premise: the growing row is below the reading row",
    ).toBeGreaterThan(row.top);

    await loadImage(page, image);

    await expectRowHeld(page, row.key, row.top, "a row grew after the reader scrolled away and the view moved");
  });

  // Each request that puts the reader at the end, then the same growth.
  const requests: [string, (page: Page) => Promise<void>][] = [
    [
      "a followed arrival",
      async (page) => {
        await reopenTeamChat(page);
        await deliver(page, "arrived after the opening");
        await expectFollowed(page, "arrived after the opening", "an arrival after the opening was not followed");
      },
    ],
    [
      "Latest",
      async (page) => {
        await readerScrollsWithoutGesture(page, 0);
        await page.getByTestId("scroll-to-bottom").click();
        await expectSettledAtBottom(page, "premise: Latest reaches the end");
      },
    ],
    [
      "an own send",
      async (page) => {
        await readerScrollsWithoutGesture(page, 0);
        const input = page.getByTestId("message-input");
        await input.fill("own send before the image loads");
        await input.press("Enter");
        await expect(input, "the draft was not cleared").toHaveValue("");
        await expect(page.locator("[data-item-key]").last()).toContainText("own send before the image loads");
        await expectSettledAtBottom(page, "premise: the send goes to the end");
      },
    ],
  ];
  for (const [request, reachEnd] of requests) {
    test(`${request} holds the end while a row above it grows`, async ({ page }) => {
      const image = await holdTestImage(page);
      await openRoomAtBottom(page, "Team Chat Room");
      await addLoadingImageAboveTheEnd(page, image);
      await reachEnd(page);

      await loadImage(page, image);

      await expectSettledAtBottom(page, `a row grew above the end after ${request} and left the newest message off screen`);
      await expect(page.getByTestId("scroll-to-bottom"), "Latest offered at the end").toHaveCount(0);
    });
  }

  // The opening's end hold keeps the end when a narrower window rewraps every row (removed in #753 as a follow test).
  test("the opening's end hold keeps the end through a resize that reflows the history", async ({ page }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    const before = (await scrollMetrics(page)).height;

    // Every row wraps onto more lines, so the history grows taller with no
    // state change: only the ResizeObserver sees it. 1280 -> 380 also crosses
    // the 768px breakpoint; a history that went zero-size on the way would
    // drop the hold, and that is a defect, not a reason to pick another width.
    await page.setViewportSize({ width: 380, height: 900 });

    // How much a reflow grows the history depends on where the text wraps
    // (1280 -> 700 grows this fixture by zero), so a flat reflow would leave
    // the test passing without the end ever moving.
    await expect
      .poll(async () => (await scrollMetrics(page)).height, {
        timeout: 5_000,
        message:
          "premise: narrowing the window did not make the history taller, so this test " +
          "is not exercising a reflow at all",
      })
      .toBeGreaterThan(before + WELL_AWAY_FROM_END_PX);

    await expectSettledAtBottom(page, "the history reflowed taller and the held end was lost");
  });

  // Clearing the draft clamps scrollTop up while the newest row grows in the same frame; the view's bottom edge stays put, so the hold does too.
  test("the end hold keeps the end when the newest row grows in the same frame the composer collapses", async ({
    page,
  }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    const roomyViewport = (await scrollMetrics(page)).client;
    const newest = await newestRowFromViewBottom(page);
    await page.evaluate(() => {
      const c = document.getElementById("chat-scroll-container")!;
      for (const type of ["scroll", "scrollend"]) {
        c.addEventListener(type, () => {
          (window as any).__riverLastScrollEvent = type;
        });
      }
    });
    await page.getByTestId("message-input").fill(LONG_DRAFT);
    await expect
      .poll(async () => (await scrollMetrics(page)).client, {
        timeout: 5_000,
        message:
          "premise: the composer did not grow enough that clearing it would clamp the " +
          "view, so this test is not exercising the same-frame race",
      })
      .toBeLessThan(roomyViewport - WELL_AWAY_FROM_END_PX);
    await expectRowHeld(page, newest.key, newest.gap, "the composer grew and the newest message moved", {
      fromBottom: "bottom",
    });
    // A hold_end still settling would re-record the held top after the clamp
    // and hide the race.
    await page.waitForFunction(
      () => (window as any).__riverLastScrollEvent === "scrollend",
      undefined,
      { timeout: 5_000 },
    );

    // On `document`, so it runs after the app's own input handler has
    // collapsed the composer, before any frame.
    const GROWTH_PX = 80;
    await page.evaluate(
      ({ grow, collapsedAbove }) => {
        const c = document.getElementById("chat-scroll-container")!;
        const rows = c.querySelectorAll("[data-item-key]");
        const newestRow = rows[rows.length - 1] as HTMLElement;
        const onInput = () => {
          // Reading clientHeight forces the collapse (and the scrollTop clamp) now.
          const collapsed = c.clientHeight > collapsedAbove;
          const before = c.scrollHeight;
          newestRow.style.paddingBottom = `${grow}px`;
          (window as any).__riverSameFrame = {
            collapsed,
            grew: c.scrollHeight - before,
          };
        };
        document.addEventListener("input", onInput, { once: true });
      },
      { grow: GROWTH_PX, collapsedAbove: roomyViewport - WELL_AWAY_FROM_END_PX },
    );
    await page.getByTestId("message-input").fill("");

    const premise = await page.evaluate(() => (window as any).__riverSameFrame);
    expect(premise.collapsed, "premise: the composer should collapse inside the input handler").toBe(true);
    expect(premise.grew, "premise: the newest row should have grown").toBeGreaterThan(AT_BOTTOM_EPSILON_PX);
    await expectSettledAtBottom(
      page,
      "the newest row grew in the same frame the composer collapsed and the held end was lost",
    );
  });

  // 3px up stays inside the release margin and keeps the hold; 6px up releases it.
  for (const [up, held] of [
    [3, true],
    [6, false],
  ] as const) {
    test(`a reader ${up}px up from the end ${held ? "keeps" : "releases"} the end hold`, async ({ page }) => {
      await openRoomAtBottom(page, "Team Chat Room");
      const { height, client } = await scrollMetrics(page);
      await readerScrollsWithoutGesture(page, height - client - up);
      // The settle leaves the reader where they scrolled. A hold released
      // inside the margin would re-arm at the settle and take them to the end.
      const distance = await distanceFromBottom(page);
      expect(Math.abs(distance - up), `the settle undid the reader's ${up}px scroll`).toBeLessThanOrEqual(1);

      const GROWTH_PX = 30;
      await page.evaluate((grow) => {
        const rows = document.getElementById("chat-scroll-container")!.querySelectorAll("[data-item-key]");
        (rows[rows.length - 1] as HTMLElement).style.paddingBottom = `${grow}px`;
      }, GROWTH_PX);

      if (held) {
        await expectSettledAtBottom(page, `a ${up}px scroll released the end hold`);
      } else {
        // Long enough for a late re-land to show.
        await page.waitForTimeout(1_000);
        expect(await distanceFromBottom(page), `a ${up}px scroll kept the end hold`).toBeGreaterThanOrEqual(
          up + GROWTH_PX - AT_BOTTOM_EPSILON_PX,
        );
      }
    });
  }

  // The release margin counts the reader's whole way up from the end, not
  // each scroll event: twenty 1px events take the reader 20px up and release
  // the hold, as one 20px scroll would. Then the newest row grows, and the
  // reader stays where they are rather than being taken back to the end.
  const INCREMENTAL_STEPS = 20;
  const INCREMENTAL_GROWTH_PX = 80;
  // A first growth the hold must absorb, so the steps start from a held end.
  const HOLD_PROBE_PX = 10;
  const growNewestRow = (page: Page, paddingBottom: number) =>
    page.evaluate((padding) => {
      const c = document.getElementById("chat-scroll-container")!;
      const rows = c.querySelectorAll("[data-item-key]");
      const before = c.scrollHeight;
      (rows[rows.length - 1] as HTMLElement).style.paddingBottom = `${padding}px`;
      return c.scrollHeight - before;
    }, paddingBottom);
  async function leaveTheEndIncrementally(page: Page, scrollUpOnePixel: (page: Page) => Promise<void>) {
    await openRoomAtBottom(page, "Team Chat Room");
    const start = await scrollMetrics(page);
    expect(start.max, "premise: the history overflows").toBeGreaterThan(INCREMENTAL_STEPS + INCREMENTAL_GROWTH_PX);
    const probed = await growNewestRow(page, HOLD_PROBE_PX);
    expect(Math.abs(probed - HOLD_PROBE_PX), `premise: the newest row grew ${probed}px`).toBeLessThanOrEqual(1);
    await expect
      .poll(() => distanceFromBottom(page), { message: "premise: the opening holds the end through a growth" })
      .toBeLessThanOrEqual(1);
    // Every scroll event the container sees from here, with where it put the view.
    await page.evaluate(() => {
      const c = document.getElementById("chat-scroll-container")!;
      const tops: number[] = [];
      (window as any).__riverScrollTops = tops;
      c.addEventListener("scroll", () => tops.push(c.scrollTop));
    });

    for (let i = 0; i < INCREMENTAL_STEPS; i++) {
      await scrollUpOnePixel(page);
    }

    const tops: number[] = await page.evaluate(() => (window as any).__riverScrollTops);
    expect(
      new Set(tops.map(Math.round)).size,
      `premise: each 1px step was its own scroll event (saw ${JSON.stringify(tops)})`,
    ).toBeGreaterThanOrEqual(INCREMENTAL_STEPS);
    const distance = await distanceFromBottom(page);
    expect(
      Math.abs(distance - INCREMENTAL_STEPS),
      `premise: the steps took the reader ${INCREMENTAL_STEPS}px up (now ${distance}px)`,
    ).toBeLessThanOrEqual(1);
    await settle(page);
    const top = (await scrollMetrics(page)).top;
    const row = await expectReadingRow(page);

    const grew = await growNewestRow(page, HOLD_PROBE_PX + INCREMENTAL_GROWTH_PX);
    expect(Math.abs(grew - INCREMENTAL_GROWTH_PX), `premise: the newest row grew ${grew}px`).toBeLessThanOrEqual(1);

    // Long enough for a late re-land to show.
    await page.waitForTimeout(1_000);
    expect(
      (await scrollMetrics(page)).top,
      "the newest row grew after the reader scrolled up in 1px steps and the view moved",
    ).toBeCloseTo(top, 0);
    await expectRowHeld(page, row.key, row.top, "the newest row grew and the reader's row moved");
  }

  test("a reader who leaves the end in 1px scroll events releases the end hold", async ({ page }) => {
    await leaveTheEndIncrementally(page, (page) =>
      // One step per frame, no gesture: each step is its own scroll event.
      page.evaluate(
        () =>
          new Promise<void>((resolve) =>
            requestAnimationFrame(() => {
              const c = document.getElementById("chat-scroll-container")!;
              c.scrollTop -= 1;
              requestAnimationFrame(() => resolve());
            }),
          ),
      ),
    );
  });

  test("a reader who leaves the end in 1px wheel steps releases the end hold", { tag: "@chromium-only" }, async ({
    page,
  }) => {
    await leaveTheEndIncrementally(page, async (page) => {
      const box = (await page.locator("#chat-scroll-container").boundingBox())!;
      await page.mouse.move(box.x + 4, box.y + box.height / 2);
      await page.mouse.wheel(0, -1);
      await nextFrames(page);
    });
  });

  // The newest row growing in the same frame as a scroll inside the margin
  // adds to the distance from the end but is not the reader's move, so a
  // reader inside the margin stays held and is taken back to the end.
  for (const { what, stepsUp, then } of [
    { what: "4px up, then 1px down", stepsUp: 4, then: 1 },
    { what: "3px up, then 1px up", stepsUp: 3, then: -1 },
  ]) {
    test(`a reader ${what} while the newest row grows 80px in the same frame keeps the end hold`, async ({
      page,
    }) => {
      await openRoomAtBottom(page, "Team Chat Room");
      for (let i = 0; i < stepsUp; i++) {
        await page.evaluate(
          () =>
            new Promise<void>((resolve) =>
              requestAnimationFrame(() => {
                document.getElementById("chat-scroll-container")!.scrollTop -= 1;
                requestAnimationFrame(() => resolve());
              }),
            ),
        );
      }
      await settle(page);
      expect(
        Math.abs((await distanceFromBottom(page)) - stepsUp),
        `premise: the reader is ${stepsUp}px up`,
      ).toBeLessThanOrEqual(1);

      // One task: the scroll and the growth land before the next frame's
      // scroll event, which sees both.
      const grew = await page.evaluate(
        ({ by, grow }) => {
          const c = document.getElementById("chat-scroll-container")!;
          const rows = c.querySelectorAll("[data-item-key]");
          const before = c.scrollHeight;
          c.scrollTop += by;
          (rows[rows.length - 1] as HTMLElement).style.paddingBottom = `${grow}px`;
          return c.scrollHeight - before;
        },
        { by: then, grow: INCREMENTAL_GROWTH_PX },
      );
      expect(Math.abs(grew - INCREMENTAL_GROWTH_PX), `premise: the newest row grew ${grew}px`).toBeLessThanOrEqual(1);

      await expect
        .poll(() => distanceFromBottom(page), {
          message: "a growth in the same frame as a move inside the margin released the end hold",
        })
        .toBeLessThanOrEqual(1);
      await page.waitForTimeout(500);
      expect(await distanceFromBottom(page), "the view left the end after the growth").toBeLessThanOrEqual(1);
    });
  }

  // Tall enough that the opening's tail sits inside the backfill lead, so the
  // opening backfills: same newest message, more rows.
  test.describe("with an opening backfill", () => {
    test.use({ viewport: { width: 1280, height: 5_600 } });

    test("a backfill on opening keeps the end hold for a row that grows later", async ({ page }) => {
      const image = await holdTestImage(page);
      await openRoomAtBottom(page, "Team Chat Room");
      await callRiverTest(page, "appendMessages", 80);
      await expect(page.getByText("batched arrival 79")).toHaveCount(1, { timeout: 5_000 });
      await addLoadingImageAboveTheEnd(page, image);
      await reopenTeamChat(page);
      // The opening alone renders a few rows over the window; the
      // backfill lands later and adds most of another window's worth.
      await expect
        .poll(() => page.locator("[data-item-key]").count(), { message: "premise: the opening backfilled" })
        .toBeGreaterThan(INITIAL_RENDERED_ITEMS + 20);
      await expect
        .poll(async () => (await scrollMetrics(page)).max, { message: "premise: the history overflows" })
        .toBeGreaterThan(0);
      await expectSettledAtBottom(page, "premise: the backfill kept the reader at the end");

      await loadImage(page, image);

      await expectSettledAtBottom(page, "a row grew after the opening backfilled and left the newest message off screen");
      await expect(page.getByTestId("scroll-to-bottom"), "Latest offered at the end").toHaveCount(0);
    });
  });
});

test.describe("The end holds for a reader who scrolls back to it", () => {
  test.use({ viewport: { width: 1280, height: 900 } });

  test("a reader who scrolls back to the end by hand keeps the newest message when the composer grows", async ({
    page,
  }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    await fillHistory(page);
    await readerScrollsWithoutGesture(page, 0);
    await expectParkedAwayFromEnd(page, "premise: the reader parked up the history");
    await readerReturnsToEnd(page);
    await expectSettledAtBottom(page, "premise: the reader scrolled back to the end");
    const roomyViewport = (await scrollMetrics(page)).client;
    const newest = await newestRowFromViewBottom(page);

    await page.getByTestId("message-input").fill(LONG_DRAFT);
    await expect
      .poll(async () => (await scrollMetrics(page)).client, {
        timeout: 5_000,
        message: "premise: the multi-line draft grew the composer",
      })
      .toBeLessThan(roomyViewport - WELL_AWAY_FROM_END_PX);

    await expectRowHeld(page, newest.key, newest.gap, "the composer grew and covered the newest message", {
      fromBottom: "bottom",
    });
    await expect(page.getByTestId("scroll-to-bottom"), "Latest offered at the end").toHaveCount(0);
  });
});

// The history's own corrections (the backfill restore, the head reposition,
// the reveal restore, the end hold) are the only ones: the scroller opts out
// of browser scroll anchoring, so the engines that anchor cannot correct the
// same move twice, nor hide from these specs what an engine without
// anchoring would show. history_scroll.rs pins the inline style in the
// source; this checks what the browser actually computes, so a stylesheet
// rule overriding it fails here.
test.describe("Browser scroll anchoring is off on the history", () => {
  test.use({ viewport: { width: 1280, height: 900 } });

  test("the history scroller computes overflow-anchor: none", async ({ page }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    expect((await scrollMetrics(page)).max, "premise: the history overflows").toBeGreaterThan(0);

    const anchoring = await page.getByTestId("chat-scroll-container").evaluate((el) => ({
      supported: CSS.supports("overflow-anchor", "none"),
      computed: getComputedStyle(el).overflowAnchor,
    }));
    // Every engine these projects drive supports the property, Playwright's
    // WebKit included (playwright.config.ts). Safari before 27 has neither
    // scroll anchoring nor the property, and no project runs it. An engine
    // without it fails here rather than passing on an unset style.
    expect(anchoring.supported, "premise: the engine supports overflow-anchor").toBe(true);
    expect(anchoring.computed, "browser scroll anchoring is on for the history").toBe("none");
  });
});

// An arrival follows a reader at the end, measured before the patch: the
// newest message's bottom within FOLLOW_BAND_PX of the view's bottom
// edge, in a visible tab or a hidden one, with or without a DM thread over
// the history. Nothing else follows, and nothing scrolls when the tab comes
// back or the thread closes.
// Rationale: .claude/rules/history-scrolling.md.
test.describe("An arrival follows a reader at the end", () => {
  test.use({ viewport: { width: 1280, height: 900 } });

  for (const [offset, follows] of BAND_EDGES) {
    const below = FOLLOW_BAND_PX + offset;
    test(`an arrival ${follows ? "follows" : "does not follow"} a reader whose newest message sits ${below}px below the view`, async ({
      page,
    }) => {
      await openRoomAtBottom(page, "Team Chat Room");
      await fillHistory(page);
      await readerParksNewestBelow(page, below);
      const row = await expectReadingRow(page);

      await deliverOffscreen(page, `arrival ${below}px from the end`);
      if (follows) {
        await expectFollowed(page, `arrival ${below}px from the end`, "an arrival inside the band did not follow");
      } else {
        await expectRowHeld(page, row.key, row.top, "an arrival outside the band moved the view");
        await expect(page.getByTestId("scroll-to-bottom")).toBeVisible();
      }
    });
  }

  test("an arrival taller than the band follows a reader at the end", async ({ page }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    await fillHistory(page);
    const tall = `tall arrival ${"word ".repeat(400)}`;

    await deliverOffscreen(page, "tall arrival");
    await expectSettledAtBottom(page, "premise: the first arrival followed");
    await callRiverTest(page, "appendMessage", tall);
    await expect(page.locator("[data-anchor-key]", { hasText: "tall arrival word" })).toHaveCount(1);
    const height = await page
      .locator("[data-anchor-key]", { hasText: "tall arrival word" })
      .evaluate((el) => el.getBoundingClientRect().height);
    expect(height, "premise: the arrival is taller than the band").toBeGreaterThan(FOLLOW_BAND_PX);
    await expectSettledAtBottom(page, "a tall arrival did not follow a reader at the end");
  });

  // A reader who left the end in view and switched away (a background tab, an
  // occluded window, a phone screen turned off) comes back to the end. Parked
  // above every arrival instead, they were soon past the band, so no later
  // arrival followed either.
  test("arrivals in a hidden tab follow a reader at the end, and stay unread until the tab is visible", { tag: "@chromium-only" }, async ({ page }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    await fillHistory(page);

    await setTabVisibility(page, "hidden");
    const before = await hiddenTitleCount(page);
    for (let i = 1; i <= 6; i++) {
      await deliverOffscreen(page, `arrival ${i} in a hidden tab`);
      await expectSettledAtBottom(page, `arrival ${i} in a hidden tab left a reader at the end parked above it`);
    }
    expect(await hiddenTitleCount(page), "arrivals followed in a hidden tab were marked read").toBe(before + 6);
    await setTabVisibility(page, "visible");
    await expectSettledAtBottom(page, "the tab coming back moved the view");
    await expect(page.getByTestId("scroll-to-bottom")).toHaveCount(0);
    // Read on return alone, before any later arrival could read the room.
    await settle(page);
    expect(
      await hiddenTitleCount(page),
      "the tab came back on the newest message and the room still counts the arrivals unread",
    ).toBe(before);
    await setTabVisibility(page, "visible");
    await deliverOffscreen(page, "arrival after the tab came back");
    await expectFollowed(page, "arrival after the tab came back", "an arrival after the tab came back did not follow");
  });

  test("an arrival in a hidden tab does not move a parked reader, nor does the tab coming back", { tag: "@chromium-only" }, async ({ page }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    await fillHistory(page);
    await readerParksNewestBelow(page, FOLLOW_BAND_PX + 20);
    const row = await expectReadingRow(page);

    await setTabVisibility(page, "hidden");
    await deliverOffscreen(page, "arrival in a hidden tab");
    await expectRowHeld(page, row.key, row.top, "an arrival in a hidden tab moved a parked reader");
    await setTabVisibility(page, "visible");
    await expectRowHeld(page, row.key, row.top, "the tab coming back moved the view");
    await expect(page.getByTestId("scroll-to-bottom")).toBeVisible();
  });
});

// Only an open DM thread covers the room; other dialogs and popovers do not.
// Desktop-only (the DM rail), engine-agnostic.
test.describe("An arrival under a DM thread", { tag: "@chromium-only" }, () => {
  test.use({ viewport: { width: 1280, height: 900 } });

  // That such an arrival stays unread while the thread is open is
  // room-unread-badge.spec.ts's "an arrival on screen under a DM thread stays
  // unread".
  test("an arrival under a DM thread follows a reader at the end, and closing it keeps the end", async ({ page }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    await fillHistory(page);
    await callRiverTest(page, "appendDmsForPeer", DM_PEER.index, 1);
    await openThread(page, DM_PEER, newestHistoryDm(DM_PEER, 1));

    for (let i = 1; i <= 6; i++) {
      await deliverOffscreen(page, `arrival ${i} under a DM thread`);
      await expectSettledAtBottom(page, `arrival ${i} under a DM thread left a reader at the end parked above it`);
    }
    await closeThread(page);
    await expectSettledAtBottom(page, "closing the DM thread moved the history");
    await expect(page.getByTestId("scroll-to-bottom")).toHaveCount(0);
  });

  test("an arrival under a DM thread does not move a parked reader, nor does closing it, and stays unread", async ({ page }) => {
    await openRoomAtBottom(page, "Team Chat Room");
    await fillHistory(page);
    await callRiverTest(page, "appendDmsForPeer", DM_PEER.index, 1);
    await readerParksNewestBelow(page, FOLLOW_BAND_PX + 20);
    const row = await expectReadingRow(page);
    await openThread(page, DM_PEER, newestHistoryDm(DM_PEER, 1));

    await deliverOffscreen(page, "arrival under a DM thread");
    await expectRowHeld(page, row.key, row.top, "an arrival under a DM thread moved a parked reader");
    await closeThread(page);
    await expectRowHeld(page, row.key, row.top, "closing the DM thread moved the history");
    await expect(page.getByTestId("scroll-to-bottom")).toBeVisible();
    await selectListedRoom(page, "Public Discussion Room");
    await expect(
      roomUnreadBadge(page, "Team Chat Room"),
      "an arrival under a DM thread was marked read",
    ).toBeVisible();
  });
});
