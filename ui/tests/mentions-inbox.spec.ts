import { test, expect, Locator, Page } from "@playwright/test";
import { committedRow, openSheetFromRow, panicsOf, roomUnreadBadge, selectListedRoom, selectRoom, setTabVisibility, settle, waitForApp } from "./example-room";
import {
  expectParkedAwayFromEnd,
  inHistoryView,
  readerScrollsWithoutGesture,
  scrollMetrics,
  withheld,
} from "./history-geometry";
import { callRiverTest } from "./river-test";

// The Mentions & Replies inbox (`mentions_log.rs`, `mentions_inbox.rs`), the
// room row's @ badge and the in-room jump bar (`conversation/mention_jump.rs`).
// This build has no chat delegate, so what is stored is covered by the unit
// tests in `mentions_log_tests.rs`.

const ROOM = "Team Chat Room";
const OTHER = "Public Discussion Room";

/// The example rooms may hold mentions of their own; start from none unread.
async function openWithNothingUnread(page: Page, path = "/") {
  await page.addInitScript(() => {
    const log: string[] = ((window as any).highlightLog = []);
    const animate = Element.prototype.animate;
    Element.prototype.animate = function (frames, options) {
      if (typeof options === "object" && options?.id === "reply-highlight") log.push(this.id);
      return animate.call(this, frames, options);
    };
  });
  await page.goto(path);
  await waitForApp(page);
  await settle(page);
  await openInbox(page);
  const markAll = page.getByTestId("mentions-mark-all-read");
  if (await markAll.isVisible()) await markAll.click();
  await page.getByTestId("mentions-inbox-close").click();
  await expect(page.getByTestId("mentions-inbox")).toHaveCount(0);
  await expect(inboxBadge(page)).toHaveCount(0);
}

function inboxButton(page: Page): Locator {
  return page
    .locator(
      '[data-testid="rail-mentions-button"], [data-testid="rail-mentions-button-mobile"], [data-testid="header-mentions-button"]',
    )
    .filter({ visible: true });
}

function inboxBadge(page: Page): Locator {
  return inboxButton(page).getByTestId("mentions-unread-badge");
}

async function openInbox(page: Page) {
  await inboxButton(page).click();
  await expect(page.getByTestId("mentions-inbox")).toBeVisible();
}

function entry(page: Page, text: string): Locator {
  return page.locator('[data-testid^="mention-item-"]').filter({ hasText: text });
}

/// Every row highlighted so far, logged as it happens: a highlight lasts two
/// seconds, which a poll on a loaded machine can miss.
function highlighted(page: Page): Promise<string[]> {
  return page.evaluate(() => (window as any).highlightLog);
}

async function expectJumpedTo(page: Page, text: string) {
  const row = committedRow(page, text);
  await expect.poll(() => highlighted(page), { timeout: 15_000 }).toHaveLength(1);
  expect(await highlighted(page)).toEqual([await row.getAttribute("id")]);
  // And it stays: nothing puts the view back where it was.
  await settle(page);
  expect(await inHistoryView(row), `"${text}" is in view`).toBe(true);
}

test.describe("Mentions inbox", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("collects a mention from a closed room, jumps to it, and keeps it", async ({ page }) => {
    const panics = panicsOf(page);
    await openWithNothingUnread(page);
    await selectListedRoom(page, OTHER);
    await callRiverTest(page, "deliverMention", ROOM, "are you there");
    await expect(inboxBadge(page)).toHaveText("1");

    await openInbox(page);
    const item = entry(page, "are you there");
    await expect(item).toContainText("Test Sender A");
    await expect(item).toContainText(ROOM);
    await expect(item).toContainText("@You are you there");
    await item.getByTestId("mention-open").click();

    await expect(page.getByTestId("mentions-inbox")).toHaveCount(0);
    await expect(page.getByRole("heading", { name: ROOM })).toBeVisible();
    await expectJumpedTo(page, "are you there");
    await expect(inboxBadge(page)).toHaveCount(0);

    // Read, so not under Unread, and still under All recent.
    await openInbox(page);
    await page.getByTestId("mentions-tab-unread").click();
    await expect(entry(page, "are you there")).toHaveCount(0);
    await page.getByTestId("mentions-tab-all").click();
    await expect(entry(page, "are you there")).toHaveCount(1);
    await page.keyboard.press("Escape");
    await expect(page.getByTestId("mentions-inbox")).toHaveCount(0);
    expect(panics).toEqual([]);
  });

  test("a message the room no longer holds keeps its text and offers no jump", async ({ page }) => {
    await openWithNothingUnread(page);
    await selectListedRoom(page, ROOM);
    await callRiverTest(page, "deliverMention", ROOM, "gone soon");
    await expect(committedRow(page, "gone soon")).toHaveCount(1);
    await callRiverTest(page, "removeMessages", "gone soon");
    await expect(committedRow(page, "gone soon")).toHaveCount(0);

    await openInbox(page);
    await page.getByTestId("mentions-tab-all").click();
    const item = entry(page, "gone soon");
    await expect(item.getByTestId("mention-gone-note")).toContainText("No longer in this room's history");
    await expect(item.getByTestId("mention-open")).toHaveCount(0);
  });

  for (const [where, room, path, below] of [
    ["rendered", ROOM, "/", 12],
    ["not rendered", "Deep History Room", "/?deep-history-room", 90],
  ] as const) {
    test(`jumping to a ${where} mention in another room does not read the messages below it`, async ({ page }) => {
      await openWithNothingUnread(page, path);
      await selectListedRoom(page, OTHER);
      await deliverBuriedMention(page, "not the end", room, below);
      const unread = roomUnreadBadge(page, room);
      await expect(unread).toBeVisible();
      const before = (await unread.textContent())!;
      await openInbox(page);
      await entry(page, "not the end").getByTestId("mention-open").click();
      await expectJumpedTo(page, "not the end");
      await selectListedRoom(page, OTHER);
      await settle(page);
      await expect(unread).toHaveText(before);
    });
  }

  // The conversation is not mounted behind a public room being viewed, so the
  // jump lands on its first render.
  test("jumping from a viewed public room does not read the messages below the mention", async ({ page }) => {
    await page.goto("/");
    await waitForApp(page);
    const key = await callRiverTest(page, "viewableRoomKey", "hard");
    await openWithNothingUnread(page, `/?room=${key}`);
    await deliverBuriedMention(page, "not the end");
    const unread = roomUnreadBadge(page, ROOM);
    const before = (await unread.textContent())!;
    await openInbox(page);
    await entry(page, "not the end").getByTestId("mention-open").click();
    await expectJumpedTo(page, "not the end");
    await selectListedRoom(page, OTHER);
    await settle(page);
    await expect(unread).toHaveText(before);
  });

  // The Latest observer reports changes only, and it last reported the end out
  // of view, so it has nothing new to say about the room jumped into.
  test("a jump from a room scrolled up offers the way down to the latest", async ({ page }) => {
    await openWithNothingUnread(page, "/?deep-history-room");
    await selectListedRoom(page, "Deep History Room");
    await settle(page);
    await readerScrollsWithoutGesture(page, (await scrollMetrics(page)).max / 2);
    await expect(page.getByTestId("scroll-to-bottom"), "premise: scrolled up").toBeVisible({ timeout: 15_000 });
    await deliverBuriedMention(page, "way down");
    await openInbox(page);
    await entry(page, "way down").getByTestId("mention-open").click();
    await expectJumpedTo(page, "way down");
    await expect(page.getByTestId("scroll-to-bottom")).toBeVisible();
  });

  test("a jump to the newest message from a room scrolled up offers no way down", async ({ page }) => {
    await openWithNothingUnread(page, "/?deep-history-room");
    await selectListedRoom(page, "Deep History Room");
    await settle(page);
    await readerScrollsWithoutGesture(page, (await scrollMetrics(page)).max / 2);
    await expect(page.getByTestId("scroll-to-bottom"), "premise: scrolled up").toBeVisible({ timeout: 15_000 });
    await callRiverTest(page, "deliverMention", ROOM, "at the end");
    await expect(inboxBadge(page)).toHaveText("1");
    await openInbox(page);
    await entry(page, "at the end").getByTestId("mention-open").click();
    await expectJumpedTo(page, "at the end");
    await expect(page.getByTestId("scroll-to-bottom")).toHaveCount(0);
  });

  // Leaving a room changes the open room too, and hides the history's end.
  test("a jump after leaving a room scrolled up offers the way down to the latest", async ({ page }) => {
    await openWithNothingUnread(page, "/?deep-history-room");
    await selectListedRoom(page, "Deep History Room");
    await settle(page);
    await readerScrollsWithoutGesture(page, (await scrollMetrics(page)).max / 2);
    await expect(page.getByTestId("scroll-to-bottom"), "premise: scrolled up").toBeVisible({ timeout: 15_000 });
    await deliverBuriedMention(page, "way down");
    await page.getByTestId("room-info-button").click();
    await page.getByTestId("edit-room-leave-button").click();
    await page.getByRole("button", { name: "Confirm Leave" }).click();
    await expect(page.getByRole("heading", { name: "Deep History Room" })).toHaveCount(0);
    await settle(page);
    await openInbox(page);
    await entry(page, "way down").getByTestId("mention-open").click();
    await expectJumpedTo(page, "way down");
    await expect(page.getByTestId("scroll-to-bottom")).toBeVisible();
  });

  test("jumps to a message further back than the rendered history", async ({ page }) => {
    await openWithNothingUnread(page, "/?deep-history-room");
    const deep = "Deep History Room";
    await selectListedRoom(page, OTHER);
    await callRiverTest(page, "deliverMention", deep, "far back");
    await expect(inboxBadge(page)).toHaveText("1");
    // Read the room at its end in between, so the mention is well above.
    await selectListedRoom(page, deep);
    await settle(page);
    for (let i = 0; i < 3; i++) await callRiverTest(page, "appendMessages", 40);
    await settle(page);
    await selectListedRoom(page, OTHER);
    await selectListedRoom(page, deep);
    await settle(page);
    await expect(committedRow(page, "far back"), "premise: not rendered").toHaveCount(0);

    await openInbox(page);
    await page.getByTestId("mentions-tab-all").click();
    await entry(page, "far back").getByTestId("mention-open").click();
    await expectJumpedTo(page, "far back");
  });

  test("jumps to a message newer than a held range", async ({ page }) => {
    await openWithNothingUnread(page, "/?deep-history-room&deep-history-retention");
    const deep = "Deep History Room";
    await selectListedRoom(page, deep);
    await settle(page);
    // Parked above the end, so arrivals past the ceiling stay unrendered.
    await readerScrollsWithoutGesture(page, (await scrollMetrics(page)).max / 2);
    await expectParkedAwayFromEnd(page);
    for (let i = 0; i < 7; i++) await callRiverTest(page, "appendMessages", 40);
    await callRiverTest(page, "deliverMention", deep, "past the range");
    // Seven renders of a long history: slow on a loaded machine.
    await expect(inboxBadge(page)).toHaveText("1", { timeout: 20_000 });
    await expect(page.getByTestId("mention-jump-bar"), "it is below, not above").toHaveCount(0);
    await expect.poll(() => withheld(page), { message: "premise: newer items are held back" }).toBeGreaterThan(0);
    await expect(committedRow(page, "past the range")).toHaveCount(0);

    await openInbox(page);
    await entry(page, "past the range").getByTestId("mention-open").click();
    await expectJumpedTo(page, "past the range");
  });
});

test.describe("Reading a mention", () => {
  test("one that arrives in the open room behind a hidden tab stays unread until it is back", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 800 });
    await openWithNothingUnread(page);
    await selectListedRoom(page, ROOM);
    await settle(page);
    await setTabVisibility(page, "hidden");
    await callRiverTest(page, "deliverMention", ROOM, "while hidden");
    await expect(inboxBadge(page)).toHaveText("1");
    await settle(page);
    await expect(inboxBadge(page)).toHaveText("1");
    await setTabVisibility(page, "visible");
    await expect(inboxBadge(page)).toHaveCount(0);
  });

  const COVERS: [string, (page: Page) => Promise<void>][] = [
    ["the inbox", openInbox],
    [
      "another dialog",
      async (page) => {
        await page.getByTestId("create-room-button").click();
        await expect(page.getByRole("heading", { name: "Create New Room" })).toBeVisible();
      },
    ],
  ];
  for (const [cover, open] of COVERS) {
    test(`one that arrives under ${cover} stays unread until it is on screen`, async ({ page }) => {
      await page.setViewportSize({ width: 1280, height: 800 });
      await openWithNothingUnread(page);
      await selectListedRoom(page, ROOM);
      await settle(page);
      await open(page);
      await callRiverTest(page, "deliverMention", ROOM, "under a dialog");
      await expect(committedRow(page, "under a dialog")).toHaveCount(1);
      await settle(page);
      await expect(inboxBadge(page)).toHaveText("1");
      // On screen once the dialog closes, with no scroll or resize to notice.
      await page.keyboard.press("Escape");
      await expect(inboxBadge(page)).toHaveCount(0);

      // Pushed above the view before the dialog closes, it is offered.
      await open(page);
      await callRiverTest(page, "deliverMention", ROOM, "gone by");
      await callRiverTest(page, "deliverToRoom", ROOM, 12, "y".repeat(600));
      await settle(page);
      await page.keyboard.press("Escape");
      await expect(page.getByTestId("mention-jump-bar")).toContainText("1 unread mention above");
      await expect(inboxBadge(page)).toHaveText("1");
    });
  }

  test("one that arrives under the phone's message sheet stays unread until it closes", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await openWithNothingUnread(page);
    await selectRoom(page, ROOM);
    await callRiverTest(page, "deliverToRoom", ROOM, 1, "tap me");
    await settle(page);
    await openSheetFromRow(page, committedRow(page, "tap me 00"));
    await callRiverTest(page, "deliverMention", ROOM, "under the sheet");
    await expect(committedRow(page, "under the sheet")).toHaveCount(1);
    await settle(page);
    await expect(inboxBadge(page)).toHaveText("1");
    await page.keyboard.press("Escape");
    await expect(inboxBadge(page)).toHaveCount(0);
  });

  // Nothing scrolls on this reveal, so only the reveal itself can notice.
  test("one revealed with the chat panel, with no scroll, is read", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 6000 });
    await openWithNothingUnread(page);
    await selectRoom(page, ROOM);
    await settle(page);
    await page.getByTestId("hamburger-rooms-button").filter({ visible: true }).click();
    await callRiverTest(page, "deliverMention", ROOM, "behind the panel");
    await expect(inboxBadge(page)).toHaveText("1");
    await selectListedRoom(page, ROOM);
    expect((await scrollMetrics(page)).max, "premise: the room fits the view").toBe(0);
    await expect(inboxBadge(page)).toHaveCount(0);
  });
});

test.describe("Mentions in the room list", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("an All room's row marks an unread mention among its unread messages", async ({ page }) => {
    await openWithNothingUnread(page);
    await selectListedRoom(page, OTHER);
    const row = page.getByTestId("room-list").getByRole("button", { name: ROOM });
    await expect(row.getByTestId("room-unread-badge"), "premise: other unread messages").toBeVisible();
    await expect(row.getByTestId("room-mention-badge")).toHaveCount(0);

    await callRiverTest(page, "deliverMention", ROOM, "for you");
    await expect(row.getByTestId("room-mention-badge")).toHaveText("@");
    await expect(row.getByTestId("room-mention-badge")).toHaveAttribute("title", "1 unread mention or reply");

    await selectListedRoom(page, ROOM);
    await expect(row.getByTestId("room-mention-badge")).toHaveCount(0);
  });
});

test.describe("The mention jump bar", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("offers an unread mention above the view and jumps to it", async ({ page }) => {
    await openWithNothingUnread(page);
    await selectListedRoom(page, OTHER);
    await deliverBuriedMention(page, "buried one");
    await selectListedRoom(page, ROOM);
    const bar = page.getByTestId("mention-jump-bar");
    await expect(bar).toContainText("1 unread mention above");
    // Opening the room at its end did not read it.
    await expect(inboxBadge(page)).toHaveText("1");
    await page.getByTestId("mention-jump-button").click();
    await expectJumpedTo(page, "buried one");
    await expect(bar).toHaveCount(0);
    await expect(inboxBadge(page)).toHaveCount(0);
  });

  test("dismissing it reads the mention and leaves the view alone", async ({ page }) => {
    await openWithNothingUnread(page);
    await selectListedRoom(page, OTHER);
    await deliverBuriedMention(page, "buried two");
    await selectListedRoom(page, ROOM);
    await expect(page.getByTestId("mention-jump-bar")).toBeVisible();
    const before = await page.getByTestId("chat-scroll-container").evaluate((el) => el.scrollTop);
    await page.getByTestId("mention-jump-dismiss").click();
    await expect(page.getByTestId("mention-jump-bar")).toHaveCount(0);
    await expect(inboxBadge(page)).toHaveCount(0);
    expect(await page.getByTestId("chat-scroll-container").evaluate((el) => el.scrollTop)).toBe(before);
    await openInbox(page);
    await page.getByTestId("mentions-tab-all").click();
    await expect(entry(page, "buried two")).toHaveCount(1);
  });
});

/// A mention, then enough long messages after it to push it above the view, all
/// in ROOM while another room is open.
async function deliverBuriedMention(page: Page, text: string, room = ROOM, below = 12) {
  await callRiverTest(page, "deliverMention", room, text);
  await callRiverTest(page, "deliverToRoom", room, below, "y".repeat(600));
  await expect(inboxBadge(page)).toHaveText("1");
  // The badge can count the mention before the messages after it have landed.
  await settle(page);
}

test.describe("Mentions inbox on a phone", () => {
  test.use({ viewport: { width: 390, height: 844 } });

  test("opens from the room header and jumps from another panel", async ({ page }) => {
    await openWithNothingUnread(page);
    await selectRoom(page, OTHER);
    await callRiverTest(page, "deliverMention", ROOM, "phone ping");
    await expect(page.getByTestId("header-mentions-button").getByTestId("mentions-unread-badge")).toHaveText("1");
    // From the rooms panel, where the chat has no layout.
    await page.getByTestId("hamburger-rooms-button").filter({ visible: true }).click();
    await page.getByTestId("rail-mentions-button-mobile").click();
    await entry(page, "phone ping").getByTestId("mention-open").click();
    await expect(page.getByRole("heading", { name: ROOM })).toBeVisible();
    await expectJumpedTo(page, "phone ping");
  });

  test("a jump from the rooms panel offers the way down to the latest", async ({ page }) => {
    await openWithNothingUnread(page);
    await selectRoom(page, OTHER);
    await deliverBuriedMention(page, "way down");
    await page.getByTestId("hamburger-rooms-button").filter({ visible: true }).click();
    await page.getByTestId("rail-mentions-button-mobile").click();
    await entry(page, "way down").getByTestId("mention-open").click();
    await expectJumpedTo(page, "way down");
    await expect(page.getByTestId("scroll-to-bottom")).toBeVisible();
  });

  // At startup the last room is restored when storage answers, which can be
  // after the reader has opened the rooms panel over the chat.
  for (const restored of [ROOM, OTHER]) {
    test(`a jump after ${restored} was restored behind the rooms panel offers the way down`, async ({ page }) => {
      await openWithNothingUnread(page);
      await deliverBuriedMention(page, "way down");
      await page.getByTestId("hamburger-rooms-button").filter({ visible: true }).click();
      await settle(page);
      await callRiverTest(page, "switchRoom", restored);
      await settle(page);
      await page.getByTestId("rail-mentions-button-mobile").click();
      await entry(page, "way down").getByTestId("mention-open").click();
      await expectJumpedTo(page, "way down");
      await expect(page.getByTestId("scroll-to-bottom")).toBeVisible();
    });
  }
});
