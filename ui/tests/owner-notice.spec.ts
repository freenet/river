import { test, expect, Page } from "@playwright/test";
import { waitForApp, panicsOf, nextFrames } from "./example-room";
import { callRiverTest } from "./river-test";

// Launch gate 2: the owner (and an owner deputy who can ban newcomers) of an open
// room is told in the UI when the newcomer slots are full or newcomer bans spike
// (3 in 10 minutes). The notice is above the conversation, not a room message; it
// is dismissible per condition until the condition clears and recurs; it opens the
// room settings, where "Make joining harder" and "New puzzle round" are. Members,
// and closed rooms, see nothing.
//
// The example build has no network: the "open" fixture room admits a visitor at
// once, and a hook then makes the visitor the room's owner (or a member). Two
// hooks set the newcomer limits and add provisional bans to the held room.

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

// The owner reading a room that holds one newcomer.
async function asOwner(page: Page) {
  await joinOpenRoom(page, "Hello from a newcomer");
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
}

const notice = (page: Page) => page.getByTestId("owner-newcomer-notice");
const poolFull = (page: Page) => page.getByTestId("owner-notice-pool-full");
const quotaUsed = (page: Page) => page.getByTestId("owner-notice-quota-used");
const spike = (page: Page) => page.getByTestId("owner-notice-ban-spike");
const limits = (page: Page, slots: number, messages: number) =>
  callRiverTest(page, "setCurrentRoomNewcomerLimits", slots, messages);
const bans = (page: Page, count: number, agoSecs: number) =>
  callRiverTest(page, "addProvisionalBans", count, agoSecs);

test("the owner is told when the newcomer slots are full, and it links to the settings", async ({ page }) => {
  const panics = panicsOf(page);
  await asOwner(page);
  // One newcomer in a room that takes more: nothing to say yet.
  expect(await limits(page, 4, 20)).toBe(true);
  expect(await limits(page, 1, 20)).toBe(true); // now the one newcomer fills the pool
  await expect(poolFull(page)).toBeVisible();
  await expect(poolFull(page)).toContainText("1 of 1");
  await expect(quotaUsed(page)).toHaveCount(0); // the message quota (20) is not used
  // It is a notice above the conversation, not a message in it.
  await expect(page.getByTestId("conversation-history").getByTestId("owner-newcomer-notice")).toHaveCount(0);

  await page.getByTestId("owner-notice-settings-link").click();
  await expect(page.getByTestId("edit-room-modal")).toBeVisible();
  // The raid controls are there to use.
  await expect(page.getByTestId("edit-room-make-harder-button")).toBeVisible();
  await expect(page.getByTestId("edit-room-new-round-button")).toBeVisible();
  expect(panics).toEqual([]);
});

test("the owner is told when newcomer messages use up the quota", async ({ page }) => {
  await asOwner(page);
  expect(await limits(page, 10, 1)).toBe(true); // room for 10 newcomers, one message slot
  await expect(quotaUsed(page)).toBeVisible();
  await expect(poolFull(page)).toHaveCount(0); // 1 of 10 newcomers: the pool is not full
});

test("dismissing a condition hides it until it clears and comes back", async ({ page }) => {
  await asOwner(page);
  expect(await limits(page, 1, 20)).toBe(true);
  await expect(poolFull(page)).toBeVisible();
  await page.getByTestId("owner-notice-dismiss").click();
  await expect(notice(page)).toHaveCount(0);
  // The condition still holds after another change to the room: still dismissed.
  expect(await limits(page, 1, 30)).toBe(true);
  await nextFrames(page);
  await expect(notice(page)).toHaveCount(0);
  // It clears (room for more newcomers) ...
  expect(await limits(page, 5, 20)).toBe(true);
  await nextFrames(page);
  await expect(notice(page)).toHaveCount(0);
  // ... and when it recurs the notice is back.
  expect(await limits(page, 1, 20)).toBe(true);
  await expect(poolFull(page)).toBeVisible();
});

test("a member of the room sees no notice", async ({ page }) => {
  await asOwner(page);
  expect(await limits(page, 1, 20)).toBe(true);
  await expect(poolFull(page)).toBeVisible(); // the owner sees it ...
  expect(await callRiverTest(page, "actAsInvitedMember")).toBe(true);
  await expect(notice(page)).toHaveCount(0); // ... a member, in the same room, does not
});

test("a room that is not open to anyone shows no notice", async ({ page }) => {
  await asOwner(page);
  expect(await limits(page, 1, 20)).toBe(true);
  await expect(poolFull(page)).toBeVisible(); // while open
  expect(await callRiverTest(page, "editCurrentRoomPolicyElsewhere", 0, 0, true)).toBe(true);
  await expect.poll(async () => JSON.parse(await callRiverTest(page, "currentRoomAdmission"))).toBeNull();
  await expect(notice(page)).toHaveCount(0);
});

test("a ban spike is three newcomer bans in ten minutes", async ({ page }) => {
  await asOwner(page);
  // A control that the notice is rendering: the pool is full, no bans yet.
  expect(await limits(page, 1, 20)).toBe(true);
  await expect(poolFull(page)).toBeVisible();
  await expect(spike(page)).toHaveCount(0);
  // Two bans: one short.
  expect(await bans(page, 2, 0)).toBe(true);
  await nextFrames(page);
  await expect(poolFull(page)).toBeVisible();
  await expect(spike(page)).toHaveCount(0);
  // The third, within the window: a spike.
  expect(await bans(page, 1, 0)).toBe(true);
  await expect(spike(page)).toBeVisible();
  await expect(spike(page)).toContainText("banned in the last 10 minutes");
});

test("bans older than ten minutes are not a spike", async ({ page }) => {
  await asOwner(page);
  expect(await limits(page, 1, 20)).toBe(true);
  await expect(poolFull(page)).toBeVisible(); // the notice is rendering
  expect(await bans(page, 3, 11 * 60)).toBe(true);
  await nextFrames(page);
  await expect(poolFull(page)).toBeVisible();
  await expect(spike(page)).toHaveCount(0);
});
