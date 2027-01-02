import { test, expect, Page, Locator } from "@playwright/test";
import { waitForApp, memberRows, panicsOf, committedRow, keyboardFocus, hasTouch, narrowLayout, clickFooter } from "./example-room";
import { callRiverTest } from "./river-test";
import { readerScrollsWithoutGesture, withheld } from "./history-geometry";

// freenet/river#1222: anyone who can sponsor a newcomer (the owner or a full
// member) does it with one click on the newcomer's "new" marker, on their row in
// the members panel, in the "newcomers waiting" prompt at its top, or on their
// messages. No dialog. A newcomer sees a plain marker and no prompt; a room at
// 90% of its member limit shows the marker inert with the reason.
//
// The example build has no network: the visitor joins the "open" fixture room and
// becomes its newcomer, then a hook makes the reader the room's owner or an
// invited member. Network replies are delivered by hooks too.
//
// A click signs and sends the sponsorship at once: there is no Undo.

async function joinOpenRoom(page: Page, firstMessage: string) {
  await page.goto("/");
  await waitForApp(page);
  await page.waitForFunction(() => typeof (window as any).__riverTest?.viewableRoomKey === "function");
  const key = await callRiverTest(page, "viewableRoomKey", "open");
  await page.goto(`/?room=${key}`);
  await waitForApp(page);
  await page.getByTestId("viewed-room-composer").fill(firstMessage);
  await page.getByTestId("viewed-room-send").click();
  await page.getByTestId("viewed-room-nickname-continue").click();
  await expect(page.getByTestId("viewed-room")).toHaveCount(0, { timeout: 30_000 });
  await expect(page.getByTestId("send-message-button")).toBeVisible();
}

async function openMembers(page: Page) {
  const rail = page.getByTestId("members-rail");
  const button = page.getByTestId("header-members-button");
  await expect(rail.or(button).filter({ visible: true }).first()).toBeVisible();
  if (!(await rail.isVisible())) await button.click();
  await expect(rail).toBeVisible();
  await expect(memberRows(page).first()).toBeVisible();
}

/// Back to the conversation: on a phone the members panel covers it.
async function showConversation(page: Page) {
  const back = page.getByTestId("members-back-to-chat-button");
  if (await back.isVisible()) await back.click();
  await expect(page.getByTestId("conversation-history")).toBeVisible();
}

/// The newcomer's marker in the members panel, then on their message, each checked
/// while it is on screen.
async function forEachMarker(page: Page, text: string, check: (marker: Locator) => Promise<void>) {
  await openMembers(page);
  await check(rowMarker(page));
  await showConversation(page);
  await check(committedRow(page, text).getByTestId("message-newcomer-badge"));
}

const prompt = (page: Page) => page.getByTestId("newcomers-waiting");
const newcomerRows = (page: Page) => page.locator('[data-testid^="newcomer-item-"]');
const rowMarker = (page: Page) => newcomerRows(page).first().getByTestId("newcomer-badge");

/// The newcomer's member id, from their row's test id.
async function newcomerId(page: Page): Promise<string> {
  const testid = await newcomerRows(page).first().getAttribute("data-testid");
  return testid!.replace("newcomer-item-", "");
}

async function expectSponsorControl(marker: Locator) {
  await expect(marker).toHaveAttribute("data-sponsor-state", "sponsor");
  await expect(marker).toHaveJSProperty("tagName", "BUTTON");
  await expect(marker).toHaveAttribute("title", "New member: joined without an invitation, so they're limited until a member sponsors them. Click this tag to sponsor them.");
  await expect(marker).toHaveAccessibleName(/^Sponsor .+ as a full member$/);
  await expect(marker).toHaveCSS("cursor", "pointer");
}

async function expectWaitingSponsorButton(button: Locator) {
  await expect(button).toHaveAttribute("data-sponsor-state", "sponsor");
  await expect(button).toHaveJSProperty("tagName", "BUTTON");
  await expect(button).toHaveText("Sponsor");
  await expect(button).toHaveAttribute("title", "New member: joined without an invitation, so they're limited until a member sponsors them. Click to sponsor them.");
  await expect(button).toHaveAccessibleName(/^Sponsor .+ as a full member$/);
  await expect(button).toHaveCSS("cursor", "pointer");
}

/// The newcomer became a full member: their newcomer row is gone and a member row
/// for the same id is there.
async function expectSponsored(page: Page, id: string) {
  await expect(page.getByTestId(`newcomer-item-${id}`)).toHaveCount(0);
  await expect(page.getByTestId(`member-item-${id}`)).toBeVisible();
}

test("the owner sees the newcomers waiting and sponsors one with one click", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "Please sponsor me");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  await expect(prompt(page)).toBeVisible();
  await expect(page.getByTestId("newcomers-waiting-heading")).toHaveText("1 newcomer waiting for a sponsor");
  // The prompt is at the top: above the member list.
  const promptBox = await prompt(page).boundingBox();
  const listBox = await page.getByTestId("member-list").boundingBox();
  expect(promptBox!.y).toBeLessThan(listBox!.y);
  const id = await newcomerId(page);
  const marker = rowMarker(page);
  await expectSponsorControl(marker);
  await expectWaitingSponsorButton(prompt(page).getByTestId("newcomer-waiting-sponsor"));
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(0);

  await marker.click();
  // No dialog. Signed at once with no Undo offered, then "sponsoring" until the
  // network answers.
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsoring .+…$/);
  await expect(page.getByTestId("toast-action")).toHaveCount(0);
  // The attempt runs in a deferred task after the click, so poll for it.
  await expect.poll(() => callRiverTest(page, "sponsorAttempts")).toBe(1);
  await expect(page.locator('[role="dialog"]')).toHaveCount(0);
  await expectSponsored(page, id);
  const pending = prompt(page).getByTestId("newcomer-waiting-sponsor");
  await expect(pending).toHaveAttribute("data-sponsor-state", "pending");
  await expect(pending).toHaveAttribute("aria-busy", "true");
  // aria-disabled, not disabled: a keyboard user's focus stays on it.
  await expect(pending).toHaveAttribute("aria-disabled", "true");
  await expect(pending).not.toHaveAttribute("disabled");
  // Short, and on one line, so the name beside it keeps its width.
  await expect(pending).toHaveText("Sponsoring…");
  // Whether it would wrap depends on the generated name's length, so check
  // the rule as well as this run's height.
  await expect(pending).toHaveCSS("white-space", "nowrap");
  expect((await pending.boundingBox())!.height).toBeLessThan(22);
  await expect(page.getByTestId("newcomers-waiting-heading")).toHaveText("Sponsoring");
  // The newcomer's message shows the same pending state.
  const msgMarker = committedRow(page, "Please sponsor me").getByTestId("message-newcomer-badge");
  await expect(msgMarker).toHaveAttribute("data-sponsor-state", "pending");
  await expect(msgMarker).toHaveText("new · sending…");

  // A reply to an UPDATE that went out before the record says nothing about it.
  await callRiverTest(page, "deliverUpdateResponse");
  await expect(pending).toHaveAttribute("data-sponsor-state", "pending");
  await expect(page.getByTestId("toast-message")).not.toHaveText(/^Sponsored /);
  // The record goes out; the next reply ends it.
  await callRiverTest(page, "deliverUpdateSent");
  await callRiverTest(page, "deliverUpdateResponse");
  // The outcome is announced: the toast host is a polite live region.
  await expect(page.getByTestId("toast-host")).toHaveAttribute("aria-live", "polite");
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsored .+\.$/);
  await expect(prompt(page)).toHaveCount(0);
  await expect(page.getByTestId("message-newcomer-badge")).toHaveCount(0);
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(1);
  expect(panics).toEqual([]);
});

test("a full member sponsors from the newcomer's message, with the keyboard", async ({ page }) => {
  await joinOpenRoom(page, "Hello from a newcomer");
  expect(await callRiverTest(page, "actAsInvitedMember")).toBe(true);
  const marker = committedRow(page, "Hello from a newcomer").getByTestId("message-newcomer-badge");
  await expectSponsorControl(marker);
  await keyboardFocus(page, marker);
  await page.keyboard.press("Enter");
  await expect(marker).toHaveAttribute("data-sponsor-state", "pending");
  // The same element, so focus stays on it while it sends.
  await expect(marker).toBeFocused();
  // Enter again does nothing while it sends.
  await page.keyboard.press("Enter");
  await callRiverTest(page, "deliverUpdateSent");
  await callRiverTest(page, "deliverUpdateResponse");
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsored .+\.$/);
  await expect(page.getByTestId("message-newcomer-badge")).toHaveCount(0);
  await openMembers(page);
  await expect(newcomerRows(page)).toHaveCount(0);
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(1);
});

test("a double click sends one sponsorship", async ({ page }) => {
  await joinOpenRoom(page, "Click me twice");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  const id = await newcomerId(page);
  await rowMarker(page).dblclick();
  await expectSponsored(page, id);
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(1);
  // The second click did not run into "already a member".
  await expect(page.getByTestId("toast-message")).not.toContainText("Could not sponsor");
});

test("an UPDATE error is reported, ends the pending state, and Retry sends again", async ({ page }) => {
  await joinOpenRoom(page, "Error path");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  await rowMarker(page).click();
  const marker = prompt(page).getByTestId("newcomer-waiting-sponsor");
  await expect(marker).toHaveAttribute("data-sponsor-state", "pending");
  await callRiverTest(page, "deliverUpdateSent");
  await callRiverTest(page, "deliverUpdateError", "keyed");
  await expect(page.getByTestId("toast-message")).toContainText("Freenet reported an error");
  // The marker stays a Retry control after the toast is gone, so a later toast
  // cannot hide the failure.
  await expect(marker).toHaveAttribute("data-sponsor-state", "retry");
  await expect(marker).toHaveText("Retry");
  await expect(marker).toHaveAccessibleName(/^Retry sponsoring .+$/);
  await expect(page.getByTestId("toast-message")).toHaveCount(0, { timeout: 8_000 });
  await expect(marker).toHaveAttribute("data-sponsor-state", "retry");
  // The message's marker says the same.
  await showConversation(page);
  const msgMarker = committedRow(page, "Error path").getByTestId("message-newcomer-badge");
  await expect(msgMarker).toHaveAttribute("data-sponsor-state", "retry");
  await expect(msgMarker).toHaveText("new · retry");
  await openMembers(page);
  // Retry from the marker: the record is sent again, and the marker is pending again.
  await marker.click();
  await expect(marker).toHaveAttribute("data-sponsor-state", "pending");
  await callRiverTest(page, "deliverUpdateSent");
  await callRiverTest(page, "deliverUpdateResponse");
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsored .+\.$/);
  await expect(prompt(page)).toHaveCount(0);
  // Signed once: Retry re-sends the record the room holds.
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(1);
});

test("on a touch screen a tap on the marker, or just above it, sponsors and opens nothing else", async ({ page }) => {
  test.skip(!hasTouch(), "a touch project");
  await joinOpenRoom(page, "Tap me");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  // The phone's Members button says newcomers are waiting.
  const badge = page.getByTestId("header-newcomers-badge");
  if (await page.getByTestId("header-members-button").isVisible()) {
    await expect(badge).toHaveText("1 new");
    await expect(page.getByTestId("header-members-button")).toHaveAccessibleName(
      /1 newcomer waiting for a sponsor$/,
    );
  }
  const marker = committedRow(page, "Tap me").getByTestId("message-newcomer-badge");
  await expectSponsorControl(marker);
  const box = (await marker.boundingBox())!;
  // The chip itself stays small; its hit area is 44 px tall.
  expect(box.height).toBeLessThan(22);
  const hit = await marker.evaluate((el) => {
    const s = getComputedStyle(el, "::before");
    return { position: s.position, height: parseFloat(s.height) };
  });
  expect(hit.position).toBe("absolute");
  expect(hit.height).toBeGreaterThanOrEqual(44);
  // A tap 10 px above the chip, inside the hit area.
  await page.touchscreen.tap(box.x + box.width / 2, box.y - 10);
  await expect(marker).toHaveAttribute("data-sponsor-state", "pending");
  await expect(page.getByTestId("mobile-message-sheet")).toBeHidden();
  await expect(page.locator('[role="dialog"]:visible')).toHaveCount(0);
  await expect.poll(() => callRiverTest(page, "sponsorAttempts")).toBe(1);
  await expect(badge).toHaveCount(0);
});

test("on a touch screen a tap on the prompt's marker sponsors", async ({ page }) => {
  test.skip(!hasTouch(), "a touch project");
  await joinOpenRoom(page, "Tap the prompt");
  expect(await callRiverTest(page, "actAsInvitedMember")).toBe(true);
  await openMembers(page);
  const row = prompt(page).locator('[data-testid^="newcomer-waiting-"]').first();
  expect((await row.boundingBox())!.height).toBeGreaterThanOrEqual(44);
  const marker = prompt(page).getByTestId("newcomer-waiting-sponsor");
  await marker.tap();
  await expect(marker).toHaveAttribute("data-sponsor-state", "pending");
  await expect(page.getByTestId("mobile-message-sheet")).toBeHidden();
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(1);
});

test("one click sends one sponsorship at once, with no Undo offered", async ({ page }) => {
  await joinOpenRoom(page, "Sponsor me now");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  const id = await newcomerId(page);
  await rowMarker(page).click();
  // Signed straight away, not after a countdown.
  await expect.poll(() => callRiverTest(page, "sponsorAttempts"), { timeout: 2_000 }).toBe(1);
  await expectSponsored(page, id);
  const marker = prompt(page).getByTestId("newcomer-waiting-sponsor");
  await expect(marker).toHaveAttribute("data-sponsor-state", "pending");
  await expect(marker).not.toHaveText(/\bundo\b/i);
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsoring .+…$/);
  // No Undo action on the toast, and no control named Undo anywhere.
  await expect(page.getByTestId("toast-action")).toHaveCount(0);
  await expect(page.getByRole("button", { name: /\bundo\b/i })).toHaveCount(0);
  await page.waitForTimeout(1_000);
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(1);
});

test("a newcomer sees a plain marker and no prompt", async ({ page }) => {
  await joinOpenRoom(page, "Just me");
  // No newcomers-waiting badge for a reader who cannot sponsor.
  await expect(page.getByTestId("header-newcomers-badge")).toHaveCount(0);
  await openMembers(page);
  // Positive control: the newcomer's own row is there.
  await expect(newcomerRows(page)).toHaveCount(1);
  await expect(prompt(page)).toHaveCount(0);
  await forEachMarker(page, "Just me", async (marker) => {
    await expect(marker).toHaveAttribute("data-sponsor-state", "inert");
    await expect(marker).toHaveText("new");
    await expect(marker).toHaveAttribute("role", "img");
    await expect(marker).not.toHaveAttribute("tabindex", /.*/);
    await expect(marker).toHaveJSProperty("tagName", "SPAN");
    await expect(marker).toHaveCSS("cursor", "default");
    await marker.click();
  });
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(0);
  await expect(page.locator('[data-testid="newcomer-badge"][data-sponsor-state="sponsor"]')).toHaveCount(0);
});

test("a room at 90% of its member limit shows the marker inert, with the reason", async ({ page }) => {
  await joinOpenRoom(page, "Room is full");
  expect(await callRiverTest(page, "actAsInvitedMember")).toBe(true);
  expect(await callRiverTest(page, "setCurrentRoomMaxMembers", 3)).toBe(true);
  await openMembers(page);
  await expect(prompt(page)).toBeVisible();
  await expect(page.getByTestId("newcomers-waiting-full")).toContainText("nearly full");
  await expect(page.getByTestId("newcomers-waiting-full")).toContainText("can't be sponsored");
  await expect(prompt(page).getByTestId("newcomer-waiting-sponsor")).toHaveCount(0);
  await forEachMarker(page, "Room is full", async (marker) => {
    await expect(marker).toHaveAttribute("data-sponsor-state", "full");
    await expect(marker).toHaveJSProperty("tagName", "SPAN");
    await expect(marker).toHaveAttribute("title", /nearly full .* can't be sponsored/);
    await expect(marker).toHaveAccessibleName(/nearly full .* can't be sponsored/);
    await marker.click();
  });
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(0);
  // Below 48rem a tap on the plain marker is a tap on the message: it opens the
  // message's options, as anywhere else on the row. Wait for them, then close
  // them (checking once, at once, raced the sheet opening).
  const sheet = page.getByTestId("mobile-message-sheet");
  if (await narrowLayout(page)) {
    await expect(sheet).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(sheet).toBeHidden();
  }
  await openMembers(page);
  await expect(newcomerRows(page)).toHaveCount(1);
  // Below the threshold the control comes back.
  expect(await callRiverTest(page, "setCurrentRoomMaxMembers", 50)).toBe(true);
  await expectSponsorControl(rowMarker(page));
});

test("several outcomes close together are all shown", async ({ page }) => {
  await joinOpenRoom(page, "First newcomer");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  expect(await callRiverTest(page, "addCurrentNewcomer")).toBe(true);
  await openMembers(page);
  const ids = (await newcomerRows(page).evaluateAll((els) => els.map((e) => e.getAttribute("data-testid")!))).map(
    (t) => t.replace("newcomer-item-", ""),
  );
  expect(ids).toHaveLength(2);
  for (const id of ids) {
    await prompt(page).getByTestId(`newcomer-waiting-${id}`).getByTestId("newcomer-waiting-sponsor").click();
  }
  // Both are applied before the UPDATE goes out.
  await expect(prompt(page).locator('[data-sponsor-state="pending"]')).toHaveCount(2);
  await callRiverTest(page, "deliverUpdateSent");
  await callRiverTest(page, "deliverUpdateResponse");
  // One toast naming both, not the last one only.
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsored .+ and .+\.$/);
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(2);
});

test("a reply to an UPDATE sent before the record does not end the sponsorship", async ({ page }) => {
  await joinOpenRoom(page, "Late reply");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  // An UPDATE goes out first, without the record.
  await callRiverTest(page, "deliverUpdateSent");
  await rowMarker(page).click();
  const pending = prompt(page).getByTestId("newcomer-waiting-sponsor");
  await expect(pending).toHaveAttribute("data-sponsor-state", "pending");
  // A reply before the record went out is not an answer to it.
  await callRiverTest(page, "deliverUpdateResponse");
  await page.waitForTimeout(500);
  await expect(pending).toHaveAttribute("data-sponsor-state", "pending");
  await expect(page.getByTestId("toast-message")).not.toHaveText(/^Sponsored /);
  // The next UPDATE carries it; a reply after that ends the wait.
  await callRiverTest(page, "deliverUpdateSent");
  await callRiverTest(page, "deliverUpdateResponse");
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsored .+\.$/);
});

/// Click `jump`, keeping every highlight it starts. A highlight lasts two seconds and
/// a busy machine can take longer than that to look for it, so it is recorded in
/// the page, from before the click, for `expectTargetInViewAndHighlighted`.
async function clickJump(page: Page, jump: Locator) {
  await page.evaluate(() => {
    const started: { row: Element; animation: Animation }[] = [];
    (window as any).__startedHighlights = started;
    const animate = Element.prototype.animate;
    Element.prototype.animate = function (keyframes, options) {
      const animation = animate.call(this, keyframes, options);
      if (animation.id === "reply-highlight") started.push({ row: this, animation });
      return animation;
    };
  });
  await jump.click();
}

/// After `clickJump`: `target` is in view and was highlighted.
async function expectTargetInViewAndHighlighted(page: Page, target: Locator) {
  await expect(target).toBeVisible();
  const inView = async () => {
    const scroller = await page.getByTestId("chat-scroll-container").boundingBox();
    const row = await target.boundingBox();
    if (!scroller || !row) return false;
    return row.y + row.height > scroller.y + 2 && row.y < scroller.y + scroller.height - 2;
  };
  await expect.poll(inView).toBe(true);
  await expect.poll(() =>
    // "idle" is a cancelled highlight; one that ran to its end is "finished".
    target.evaluate((el) =>
      (window as any).__startedHighlights.some(
        (h: { row: Element; animation: Animation }) => h.row === el && h.animation.playState !== "idle",
      ),
    ),
  ).toBe(true);
  // Guard against a delayed restore_reading_anchor moving the view back after reveal.
  await page.waitForTimeout(250);
  expect(await inView(), "target stays in view after reveal/resize settle").toBe(true);
}

test("waiting list shows Jump to message when a newcomer has a visible message off-screen in-window", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "In-window newcomer message");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  // Push the target off-screen within the initial 60-item window (exercises the
  // mobile reveal path on narrow viewports without expanding window_items).
  await callRiverTest(page, "appendMessages", 25);
  const target = committedRow(page, "In-window newcomer message");
  await expect(target).toBeAttached();
  const inViewBefore = () =>
    target.evaluate((el) => {
      const scroller = el.closest('[data-testid="chat-scroll-container"]');
      if (!scroller) return false;
      const s = scroller.getBoundingClientRect();
      const r = el.getBoundingClientRect();
      return r.bottom > s.top + 2 && r.top < s.bottom - 2;
    });
  await expect.poll(inViewBefore, { message: "premise: target starts off-screen before Jump" }).toBe(false);

  await openMembers(page);
  const jump = prompt(page).getByTestId("newcomer-waiting-jump");
  await expect(jump).toHaveText("Jump to message");
  await expect(prompt(page).getByTestId("newcomer-waiting-no-messages")).toHaveCount(0);
  await clickJump(page, jump);
  await expect(page.getByTestId("conversation-history")).toBeVisible();
  await expectTargetInViewAndHighlighted(page, committedRow(page, "In-window newcomer message"));
  expect(panics).toEqual([]);
});

test("waiting list shows Jump to message when a newcomer has a visible message, even off-window or from Discover", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "Visible newcomer message");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  // Push the newcomer's message above the initial 60-item window and off-screen.
  await callRiverTest(page, "appendMessages", 62);
  const target = committedRow(page, "Visible newcomer message");
  await expect(target).toHaveCount(0);

  if (!(await narrowLayout(page))) {
    await callRiverTest(page, "setDiscoverFixture", "ready");
    await page.getByTestId("discover-rooms-button").click();
    await page.getByTestId("discover-search").fill("software");
  }
  await openMembers(page);
  const jump = prompt(page).getByTestId("newcomer-waiting-jump");
  await expect(jump).toHaveText("Jump to message");
  await expect(prompt(page).getByTestId("newcomer-waiting-no-messages")).toHaveCount(0);
  await clickJump(page, jump);
  await expect(page.getByTestId("discover")).toHaveCount(0);
  await expect(page.getByTestId("conversation-history")).toBeVisible();
  await expectTargetInViewAndHighlighted(page, target);
  if (!(await narrowLayout(page))) {
    // The jump closed Discover, so it starts over.
    await page.getByTestId("discover-rooms-button").click();
    await expect(page.getByTestId("discover-search")).toHaveValue("");
  }
  expect(panics).toEqual([]);
});

test("waiting list explains when a newcomer has no visible messages after deleting their message", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "Soon deleted");
  const row = committedRow(page, "Soon deleted");
  await clickFooter(page, row, "message-delete-button");
  const modal = page.locator("#delete-message-modal");
  await expect(modal).toBeVisible();
  const signs = await callRiverTest(page, "messageSignsRecorded");
  await modal.getByRole("button", { name: "Delete" }).click();
  await expect(row).toHaveCount(0);
  // The row goes at once, while the delete is still being signed. A room whose
  // identity changes drops what the old one had not finished signing (and says so),
  // so switch only once the delete is in the room.
  await expect.poll(() => callRiverTest(page, "messageSignsRecorded"), { message: "the delete is signed" }).toBe(signs + 1);

  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  await expect(prompt(page).getByTestId("newcomer-waiting-jump")).toHaveCount(0);
  await expect(prompt(page).getByTestId("newcomer-waiting-no-messages")).toHaveText(
    "No visible messages",
  );
  expect(panics).toEqual([]);
});

test("waiting list Jump works from a held older range and leaves arrival-following intact", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "Held range newcomer");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);

  // Raise max_recent_messages past WINDOW_ITEMS_CEILING (240) so a parked burst
  // creates a withheld newer tail without pruning the newcomer's message.
  const roomName = await callRiverTest(page, "currentRoomShownName");
  await page.getByTestId("room-title-button").filter({ visible: true }).click();
  const editModal = page.getByTestId("edit-room-modal");
  await expect(editModal).toBeVisible();
  const maxMsgs = editModal.getByLabel("Max Recent Messages", { exact: true });
  await maxMsgs.fill("350");
  await maxMsgs.press("Tab");
  await expect.poll(() => callRiverTest(page, "roomConfigValue", roomName, "max_recent_messages")).toBe(350);
  await page.keyboard.press("Escape");
  await expect(editModal).toHaveCount(0);

  // Seed enough messages to scroll, park off the end, then burst past the ceiling.
  await callRiverTest(page, "appendMessages", 70);
  await expect(committedRow(page, "batched arrival 69")).toBeVisible({ timeout: 10_000 });
  await readerScrollsWithoutGesture(page, 1_000);
  await callRiverTest(page, "appendMessages", 250);
  await expect.poll(() => withheld(page), { message: "premise: burst passed ceiling and withheld newer items" }).toBeGreaterThan(0);
  await expect(page.getByTestId("scroll-to-bottom")).toBeVisible();

  await openMembers(page);
  const jump = prompt(page).getByTestId("newcomer-waiting-jump");
  await expect(jump).toHaveText("Jump to message");
  await clickJump(page, jump);
  await expect(page.getByTestId("conversation-history")).toBeVisible();
  await expect.poll(() => withheld(page)).toBe(0);
  await expectTargetInViewAndHighlighted(page, committedRow(page, "Held range newcomer"));

  // Scroll back to the end manually (NOT via Latest, which calls request_end and would
  // overwrite a stuck ScrollTarget::Row) and verify arrival-following resumed.
  const scroller = page.getByTestId("chat-scroll-container");
  await scroller.evaluate((el) => {
    el.scrollTop = el.scrollHeight;
  });
  await expect(page.getByTestId("scroll-to-bottom")).toHaveCount(0);
  await callRiverTest(page, "appendMessage", "Arrival after jump");
  await expect(committedRow(page, "Arrival after jump")).toBeVisible();
  await expect.poll(async () => {
    return await scroller.evaluate((el) => Math.abs(el.scrollHeight - el.clientHeight - el.scrollTop));
  }).toBeLessThan(20);
  expect(panics).toEqual([]);
});

test("waiting list Jump to bottommost message while at the end keeps end hold active", async ({ page }) => {
  const panics = panicsOf(page);
  await joinOpenRoom(page, "Initial newcomer msg");
  await callRiverTest(page, "appendMessages", 30);
  await expect(committedRow(page, "batched arrival 29")).toBeVisible({ timeout: 10_000 });

  // Send the newcomer's newest message so it sits at the very bottom of a scrollable history.
  await page.getByTestId("message-input").fill("Bottommost newcomer msg");
  await page.getByTestId("send-message-button").click();
  const target = committedRow(page, "Bottommost newcomer msg");
  await expect(target).toBeVisible();

  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  const scroller = page.getByTestId("chat-scroll-container");
  await expect.poll(async () =>
    await scroller.evaluate((el) => el.scrollHeight > el.clientHeight + 50),
  ).toBe(true);
  await expect.poll(async () =>
    await scroller.evaluate((el) => Math.abs(el.scrollHeight - el.clientHeight - el.scrollTop)),
  ).toBeLessThanOrEqual(2);
  const beforeJumpScrollTop = await scroller.evaluate((el) => el.scrollTop);
  expect(beforeJumpScrollTop).toBeGreaterThan(50);

  await openMembers(page);
  const jump = prompt(page).getByTestId("newcomer-waiting-jump");
  await expect(jump).toHaveText("Jump to message");
  await clickJump(page, jump);
  await expect(page.getByTestId("conversation-history")).toBeVisible();
  await expectTargetInViewAndHighlighted(page, target);
  const afterJumpScrollTop = await scroller.evaluate((el) => el.scrollTop);
  expect(Math.abs(afterJumpScrollTop - beforeJumpScrollTop)).toBeLessThanOrEqual(2);

  // Grow the composer: if end_hold was dropped on the zero-scroll Jump, shrinking
  // the history container's clientHeight leaves the view off the end.
  const beforeClient = await scroller.evaluate((el) => el.clientHeight);
  await page.getByTestId("message-input").fill("line 1\nline 2\nline 3\nline 4\nline 5\nline 6");
  await expect.poll(async () => await scroller.evaluate((el) => el.clientHeight)).toBeLessThan(beforeClient - 30);
  await expect.poll(async () =>
    await scroller.evaluate((el) => Math.abs(el.scrollHeight - el.clientHeight - el.scrollTop)),
  ).toBeLessThanOrEqual(4);
  await expect(page.getByTestId("scroll-to-bottom")).toHaveCount(0);
  expect(panics).toEqual([]);
});
