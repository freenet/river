import { test, expect, Page, Locator } from "@playwright/test";
import { waitForApp, memberRows, panicsOf, committedRow, keyboardFocus, hasTouch, narrowLayout } from "./example-room";
import { callRiverTest } from "./river-test";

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
// A click is held for an Undo window (SPONSOR_UNDO_WINDOW_MS) before anything is
// signed. Most tests set it to 0, which sends at once; the Undo tests use it.

async function joinOpenRoom(page: Page, firstMessage: string, undoWindowMs = 0) {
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
  // A negative value keeps the shared window.
  await callRiverTest(page, "setSponsorUndoWindow", undoWindowMs);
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
  await expectSponsorControl(prompt(page).getByTestId("newcomer-waiting-sponsor"));
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(0);

  await marker.click();
  // No dialog. With no Undo window, signed at once (no Undo offered), then
  // "sponsoring" until the network answers.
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
  await expect(pending).toHaveText("new · sending…");
  // Whether it would wrap depends on the generated name's length, so check
  // the rule as well as this run's height.
  await expect(pending).toHaveCSS("white-space", "nowrap");
  expect((await pending.boundingBox())!.height).toBeLessThan(22);
  await expect(page.getByTestId("newcomers-waiting-heading")).toHaveText("Sponsoring");
  // The newcomer's message shows the same pending state.
  const msgMarker = committedRow(page, "Please sponsor me").getByTestId("message-newcomer-badge");
  await expect(msgMarker).toHaveAttribute("data-sponsor-state", "pending");

  // A reply to an UPDATE that went out before the record says nothing about it.
  await callRiverTest(page, "deliverUpdateResponse");
  await expect(pending).toHaveAttribute("data-sponsor-state", "pending");
  await expect(page.getByTestId("toast-message")).toHaveCount(0);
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
  await expect(page.getByTestId("toast-message")).toHaveCount(0);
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
  await expect(marker).toHaveText("new · retry");
  await expect(marker).toHaveAccessibleName(/^Retry sponsoring .+$/);
  await expect(page.getByTestId("toast-message")).toHaveCount(0, { timeout: 8_000 });
  await expect(marker).toHaveAttribute("data-sponsor-state", "retry");
  // The message's marker says the same.
  await showConversation(page);
  const msgMarker = committedRow(page, "Error path").getByTestId("message-newcomer-badge");
  await expect(msgMarker).toHaveAttribute("data-sponsor-state", "retry");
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

test("Undo in the window takes the sponsorship back, with nothing signed", async ({ page }) => {
  await joinOpenRoom(page, "Undo me", 3_000);
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  const id = await newcomerId(page);
  await rowMarker(page).click();
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsoring .+…$/);
  // The marker is the Undo control while the click is held.
  const held = prompt(page).getByTestId("newcomer-waiting-sponsor");
  await expect(held).toHaveAttribute("data-sponsor-state", "undo");
  await expect(held).toHaveText("new · undo");
  await expect(held).toHaveAccessibleName(/^Undo sponsoring .+$/);
  await page.getByTestId("toast-action").click();
  await expect(page.getByTestId("toast-message")).toHaveText(/^Not sponsored: .+\.$/);
  // Still a newcomer, and the control is back.
  await expect(page.getByTestId(`newcomer-item-${id}`)).toBeVisible();
  await expectSponsorControl(rowMarker(page));
  // Past the window: still nothing signed.
  await page.waitForTimeout(3_500);
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(0);
  await expect(page.getByTestId(`newcomer-item-${id}`)).toBeVisible();
});

test("the shared Undo window ends and the sponsorship is signed once, double click or not", async ({
  page,
}) => {
  // -1: the shared SPONSOR_UNDO_WINDOW_MS (5 s), not a test value.
  await joinOpenRoom(page, "Wait for it", -1);
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  const id = await newcomerId(page);
  await rowMarker(page).dblclick();
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsoring .+…$/);
  // The second click of the double click did not undo the first.
  await expect(prompt(page).getByTestId("newcomer-waiting-sponsor")).toHaveAttribute("data-sponsor-state", "undo");
  // Held: nothing signed, still a newcomer.
  await page.waitForTimeout(1_000);
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(0);
  await expect(page.getByTestId(`newcomer-item-${id}`)).toBeVisible();
  await expect(page.getByTestId(`member-item-${id}`)).toBeVisible({ timeout: 10_000 });
  await expectSponsored(page, id);
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(1);
  await page.waitForTimeout(1_000);
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(1);
});

test("Enter held down on the Undo marker does not undo", async ({ page }) => {
  await joinOpenRoom(page, "Held key", 4_000);
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  const marker = prompt(page).getByTestId("newcomer-waiting-sponsor");
  await keyboardFocus(page, marker);
  await page.keyboard.down("Enter");
  await expect(marker).toHaveAttribute("data-sponsor-state", "undo");
  await expect(marker).toBeFocused();
  // Key repeat: more keydown events with the key still down.
  await page.keyboard.down("Enter");
  await page.keyboard.down("Enter");
  await page.keyboard.up("Enter");
  await page.waitForTimeout(300);
  await expect(marker).toHaveAttribute("data-sponsor-state", "undo");
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsoring .+…$/);
  // A fresh press undoes.
  await page.keyboard.press("Enter");
  await expect(marker).toHaveAttribute("data-sponsor-state", "sponsor");
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(0);
});

test("the second click of a double click on the Undo marker does not undo", async ({ page }) => {
  await joinOpenRoom(page, "Second click", 4_000);
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  const marker = prompt(page).getByTestId("newcomer-waiting-sponsor");
  // A double click on Sponsor: the first click (detail 1) sponsors and turns
  // the marker into Undo; the second (detail 2) lands on Undo and is ignored.
  await marker.dblclick();
  await page.waitForTimeout(300);
  await expect(marker).toHaveAttribute("data-sponsor-state", "undo");
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsoring .+…$/);
  // A single click, at once, undoes.
  await marker.click();
  await expect(marker).toHaveAttribute("data-sponsor-state", "sponsor");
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

test("each held sponsorship has its own Undo, and a later toast does not remove it", async ({ page }) => {
  await joinOpenRoom(page, "First newcomer", 4_000);
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  expect(await callRiverTest(page, "addCurrentNewcomer")).toBe(true);
  await openMembers(page);
  const markers = prompt(page).getByTestId("newcomer-waiting-sponsor");
  await expect(markers).toHaveCount(2);
  await markers.nth(0).click();
  await markers.nth(1).click();
  // The toast slot holds one toast: the second click's. Both markers still offer Undo.
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsoring .+…$/);
  await expect(markers.nth(0)).toHaveAttribute("data-sponsor-state", "undo");
  await expect(markers.nth(1)).toHaveAttribute("data-sponsor-state", "undo");
  await expect(markers.nth(0)).toHaveAccessibleName(/^Undo sponsoring .+$/);
  await expect(markers.nth(1)).toHaveAccessibleName(/^Undo sponsoring .+$/);
  // A deliberate quick Undo works at once: no clock guards it.
  await page.waitForTimeout(100);
  await markers.nth(0).click();
  await expect(page.getByTestId("toast-message")).toHaveText(/^Not sponsored: .+\.$/);
  await expect(markers.nth(0)).toHaveAttribute("data-sponsor-state", "sponsor");
  // The other is still held, with its Undo, after that toast.
  await expect(markers.nth(1)).toHaveAttribute("data-sponsor-state", "undo");
  await markers.nth(1).click();
  await expect(markers.nth(1)).toHaveAttribute("data-sponsor-state", "sponsor");
  await page.waitForTimeout(4_500);
  expect(await callRiverTest(page, "sponsorAttempts")).toBe(0);
  await expect(newcomerRows(page)).toHaveCount(2);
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
  await expect(page.getByTestId("toast-message")).toHaveCount(0);
  // The next UPDATE carries it; a reply after that ends the wait.
  await callRiverTest(page, "deliverUpdateSent");
  await callRiverTest(page, "deliverUpdateResponse");
  await expect(page.getByTestId("toast-message")).toHaveText(/^Sponsored .+\.$/);
});
