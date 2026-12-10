import { test, expect, Page, Locator } from "@playwright/test";
import { waitForApp, memberRows, panicsOf, committedRow, keyboardFocus } from "./example-room";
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
  await expect(marker).toHaveAttribute("title", "New: click to sponsor them as a full member");
  await expect(marker).toHaveAccessibleName(/^Sponsor .+\. New: joined without an invitation/);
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
  // No dialog: sponsored at once, then "sponsoring" until the network answers.
  await expect(page.locator('[role="dialog"]')).toHaveCount(0);
  await expectSponsored(page, id);
  const pending = prompt(page).getByTestId("newcomer-waiting-sponsor");
  await expect(pending).toHaveAttribute("data-sponsor-state", "pending");
  await expect(pending).toHaveAttribute("aria-busy", "true");
  await expect(pending).toBeDisabled();
  await expect(page.getByTestId("newcomers-waiting-heading")).toHaveText("Sponsoring");
  // The newcomer's message shows the same pending state.
  const msgMarker = committedRow(page, "Please sponsor me").getByTestId("message-newcomer-badge");
  await expect(msgMarker).toHaveAttribute("data-sponsor-state", "pending");

  await callRiverTest(page, "deliverUpdateResponse");
  await expect(page.getByTestId("toast-message")).toContainText("They are now a member.");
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
  await callRiverTest(page, "deliverUpdateResponse");
  await expect(page.getByTestId("toast-message")).toContainText("They are now a member.");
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

test("an UPDATE error is reported and ends the pending state", async ({ page }) => {
  await joinOpenRoom(page, "Error path");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await openMembers(page);
  await rowMarker(page).click();
  await expect(prompt(page).getByTestId("newcomer-waiting-sponsor")).toHaveAttribute("data-sponsor-state", "pending");
  await callRiverTest(page, "deliverUpdateError", "keyed");
  await expect(page.getByTestId("toast-message")).toContainText("Freenet reported an error");
  await expect(prompt(page)).toHaveCount(0);
});

test("a newcomer sees a plain marker and no prompt", async ({ page }) => {
  await joinOpenRoom(page, "Just me");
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
  // On a phone a tap on the plain marker is a tap on the message: it opens the
  // message's options, as anywhere else on the row. Close them.
  const sheet = page.getByTestId("mobile-message-sheet");
  if (await sheet.isVisible()) {
    await page.keyboard.press("Escape");
    await expect(sheet).toBeHidden();
  }
  await openMembers(page);
  await expect(newcomerRows(page)).toHaveCount(1);
  // Below the threshold the control comes back.
  expect(await callRiverTest(page, "setCurrentRoomMaxMembers", 50)).toBe(true);
  await expectSponsorControl(rowMarker(page));
});
