import { test, expect, Page, Locator } from "@playwright/test";
import { waitForApp, panicsOf, nextFrames } from "./example-room";
import { callRiverTest } from "./river-test";

// Launch gate 2: the owner (and an owner deputy who can ban newcomers) of an open
// room is told in the UI when the room is turning newcomers away as "room full"
// (the slots are held by messages newer than a new newcomer's) or newcomer bans
// spike (3 newcomers in 10 minutes). The notice is above the conversation, not a room message; it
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
const probe = (page: Page) => page.getByTestId("owner-notice-probe");
const poolFull = (page: Page) => page.getByTestId("owner-notice-pool-full");
const quotaUsed = (page: Page) => page.getByTestId("owner-notice-quota-used");
const spike = (page: Page) => page.getByTestId("owner-notice-ban-spike");
const limits = (page: Page, slots: number, messages: number) =>
  callRiverTest(page, "setCurrentRoomNewcomerLimits", slots, messages);
const bans = (page: Page, count: number, agoSecs: number) =>
  callRiverTest(page, "addProvisionalBans", count, agoSecs);
const ahead = (page: Page, count: number, secs: number) =>
  callRiverTest(page, "addFutureNewcomers", count, secs);
// The row of one condition, to dismiss that one.
const dismissOf = (locator: Locator) => locator.locator("xpath=..").getByTestId("owner-notice-dismiss");

// A room whose one newcomer slot is held by a message dated an hour ahead: the
// room cannot take another newcomer.
async function asOwnerOfFullRoom(page: Page) {
  await asOwner(page);
  expect(await ahead(page, 1, 3600)).toBe(true);
  expect(await limits(page, 1, 20)).toBe(true);
}

test("a pool in ordinary use shows nothing; one the room cannot add to is told", async ({ page }) => {
  await asOwner(page);
  // One newcomer, one slot, an ordinary message: a new newcomer would displace it.
  expect(await limits(page, 1, 20)).toBe(true);
  // The notice has rendered the new limits (1 of 1 newcomers, 1 of 20 messages) ...
  await expect(probe(page)).toHaveAttribute("data-slots", "1/1 1/20");
  // ... and nothing holds.
  await expect(probe(page)).toHaveAttribute("data-active", "");
  await expect(notice(page)).toHaveCount(0);
  // The slot held by a message dated ahead: the room would refuse the next newcomer.
  expect(await ahead(page, 1, 3600)).toBe(true);
  await expect(poolFull(page)).toBeVisible();
  await expect(poolFull(page)).toContainText("turned away");
  await expect(probe(page)).toHaveAttribute("data-active", /owner-notice-pool-full/);
});

test("the notice is above the conversation and links to THIS room's settings", async ({ page }) => {
  const panics = panicsOf(page);
  await asOwnerOfFullRoom(page);
  await expect(poolFull(page)).toBeVisible();
  await expect(page.getByTestId("conversation-history").getByTestId("owner-newcomer-notice")).toHaveCount(0);
  const name = await callRiverTest(page, "currentRoomShownName");
  await page.getByTestId("owner-notice-settings-link").click();
  await expect(page.getByTestId("edit-room-modal")).toBeVisible();
  await expect(page.getByTestId("room-name-input")).toHaveValue(name); // the room the notice is for
  // The raid controls are there to use.
  await expect(page.getByTestId("edit-room-make-harder-button")).toBeVisible();
  await expect(page.getByTestId("edit-room-new-round-button")).toBeVisible();
  expect(panics).toEqual([]);
});

test("the owner is told when the newcomer message quota is held by newer messages", async ({ page }) => {
  await asOwner(page);
  expect(await ahead(page, 1, 3600)).toBe(true);
  expect(await limits(page, 10, 1)).toBe(true); // room for 10 newcomers, one message slot
  await expect(quotaUsed(page)).toBeVisible();
  await expect(poolFull(page)).toHaveCount(0); // 2 of 10 newcomers: the pool has room
});

test("dismissing a condition hides it until it clears and comes back", async ({ page }) => {
  await asOwnerOfFullRoom(page);
  await expect(poolFull(page)).toBeVisible();
  await page.getByTestId("owner-notice-dismiss").click();
  await expect(notice(page)).toHaveCount(0);
  await expect(probe(page)).toHaveAttribute("data-active", /owner-notice-pool-full/); // still holds, dismissed
  // It clears (room for more newcomers): the probe says so.
  expect(await limits(page, 5, 20)).toBe(true);
  await expect(probe(page)).toHaveAttribute("data-slots", /^\d+\/5 /); // rendered with room for 5
  await expect(probe(page)).toHaveAttribute("data-active", "");
  await expect(notice(page)).toHaveCount(0);
  // ... and when it recurs the notice is back.
  expect(await limits(page, 1, 20)).toBe(true);
  await expect(poolFull(page)).toBeVisible();
});

test("a dismissed spike shows again when a new wave of bans arrives, with no clearing between", async ({ page }) => {
  await asOwner(page);
  expect(await bans(page, 3, 0)).toBe(true);
  await expect(spike(page)).toBeVisible();
  await page.getByTestId("owner-notice-dismiss").click();
  await expect(notice(page)).toHaveCount(0);
  await expect(probe(page)).toHaveAttribute("data-active", /owner-notice-ban-spike/); // held, dismissed
  expect(await bans(page, 1, 0)).toBe(true); // another newcomer banned: a new instance
  await expect(spike(page)).toBeVisible();
});

test("a dismissal is for one condition only", async ({ page }) => {
  await asOwnerOfFullRoom(page);
  expect(await bans(page, 3, 0)).toBe(true);
  await expect(poolFull(page)).toBeVisible();
  await expect(spike(page)).toBeVisible();
  await dismissOf(poolFull(page)).click();
  await expect(poolFull(page)).toHaveCount(0);
  await expect(spike(page)).toBeVisible(); // the other is still said
});

test("a deputy sees the notice but no settings link", async ({ page }) => {
  await asOwnerOfFullRoom(page);
  await expect(page.getByTestId("owner-notice-settings-link")).toBeVisible(); // the owner has the link
  expect(await callRiverTest(page, "actAsFixtureDeputy")).toBe(true);
  // Only the deputy's view says this, so it is the positive signal the link is meant to be absent from.
  await expect(notice(page)).toContainText("The room owner can make joining harder");
  await expect(poolFull(page)).toBeVisible(); // a deputy is told ...
  await expect(page.getByTestId("owner-notice-settings-link")).toHaveCount(0); // ... but cannot change the settings
});

test("a member of the room sees no notice", async ({ page }) => {
  await asOwnerOfFullRoom(page);
  await expect(poolFull(page)).toBeVisible(); // the owner sees it ...
  expect(await callRiverTest(page, "actAsInvitedMember")).toBe(true);
  await expect(notice(page)).toHaveCount(0); // ... a member, in the same room, does not
  await expect(probe(page)).toHaveCount(0);
});

test("a room that is not open to anyone shows no notice", async ({ page }) => {
  await asOwnerOfFullRoom(page);
  await expect(poolFull(page)).toBeVisible(); // while open
  expect(await callRiverTest(page, "editCurrentRoomPolicyElsewhere", 0, 0, true)).toBe(true);
  await expect.poll(async () => JSON.parse(await callRiverTest(page, "currentRoomAdmission"))).toBeNull();
  await expect(notice(page)).toHaveCount(0);
  await expect(probe(page)).toHaveCount(0);
});

test("a ban spike is three newcomers banned in ten minutes", async ({ page }) => {
  await asOwner(page);
  // Two bans: one short. The probe shows the notice rendered with nothing holding.
  expect(await bans(page, 2, 0)).toBe(true);
  await expect(probe(page)).toHaveAttribute("data-bans", "2/2"); // both rendered
  await expect(probe(page)).toHaveAttribute("data-active", "");
  await expect(spike(page)).toHaveCount(0);
  // The third, within the window: a spike.
  expect(await bans(page, 1, 0)).toBe(true);
  await expect(spike(page)).toBeVisible();
  await expect(spike(page)).toContainText("banned in the last 10 minutes");
});

test("bans older than ten minutes, or dated far ahead, are not a spike", async ({ page }) => {
  await asOwnerOfFullRoom(page);
  await expect(poolFull(page)).toBeVisible(); // the notice is rendering
  expect(await bans(page, 3, 11 * 60)).toBe(true);
  await expect(probe(page)).toHaveAttribute("data-bans", "0/3"); // held, none in the window
  await expect(spike(page)).toHaveCount(0);
  // Two recent bans and one dated an hour ahead: not three newcomers in the window.
  expect(await bans(page, 2, 0)).toBe(true);
  expect(await bans(page, 1, -3600)).toBe(true);
  await expect(probe(page)).toHaveAttribute("data-bans", "2/6"); // six held, two count
  await expect(spike(page)).toHaveCount(0);
});

test("a spike that ages out of the window goes away by itself", async ({ page }) => {
  test.setTimeout(90_000);
  await asOwner(page);
  expect(await bans(page, 3, 585)).toBe(true); // fifteen seconds from leaving the window
  await expect(spike(page)).toBeVisible();
  // The notice looks again every 15 s; nothing else changes in the room.
  await expect(probe(page)).toHaveAttribute("data-active", "", { timeout: 40_000 });
  await expect(notice(page)).toHaveCount(0);
});

// Newcomer turnover: newcomers whose messages are dated now are never refused;
// each one pushes the oldest newcomer out. The "open" fixture room holds 4
// newcomers (4 slots, 4 message slots), so the limit is 8 (twice 4) and the
// notice needs 9 pushed out within 10 minutes. The owner's visitor entry is the
// first of the 4, so the first 3 joins push nobody out.
const turnover = (page: Page) => page.getByTestId("owner-notice-turnover");

// Newcomers join one at a time until `n` have been pushed out in all, waiting
// after each for the notice to have counted it (the client counts what it sees
// between room updates). Start from a fresh `asOwner` room.
function flooder(page: Page) {
  let joined = 0;
  return async (n: number) => {
    while (Math.max(0, joined - 3) < n) {
      expect(await callRiverTest(page, "addCurrentNewcomer")).toBe(true);
      joined += 1;
      await expect(probe(page)).toHaveAttribute("data-turnover", `${Math.max(0, joined - 3)}/8`);
    }
  };
}

test("newcomer turnover is told when more than twice the slots are pushed out", async ({ page }) => {
  const panics = panicsOf(page);
  await asOwner(page);
  const pushOut = flooder(page);
  await expect(probe(page)).toHaveAttribute("data-turnover", "0/8");
  await pushOut(8); // the limit itself: not yet
  await expect(probe(page)).toHaveAttribute("data-active", "");
  await expect(notice(page)).toHaveCount(0);
  await pushOut(9);
  await expect(turnover(page)).toBeVisible();
  await expect(turnover(page)).toContainText("At least 9 different newcomers were pushed out of the room's 4 newcomer slots");
  await expect(page.getByTestId("owner-notice-settings-link")).toBeVisible();
  expect(panics).toEqual([]);
});

test("a dismissed turnover notice stays hidden while the same flood goes on", async ({ page }) => {
  await asOwner(page);
  const pushOut = flooder(page);
  await pushOut(9);
  await expect(turnover(page)).toBeVisible();
  await dismissOf(turnover(page)).click();
  await expect(notice(page)).toHaveCount(0);
  await pushOut(13); // the flood goes on
  await expect(probe(page)).toHaveAttribute("data-active", /owner-notice-turnover/); // still holds, dismissed
  await expect(notice(page)).toHaveCount(0);
});

test("a deputy is told of newcomer turnover, without the settings link", async ({ page }) => {
  await asOwner(page);
  const pushOut = flooder(page);
  await pushOut(9);
  await expect(turnover(page)).toBeVisible();
  expect(await callRiverTest(page, "actAsFixtureDeputy")).toBe(true);
  await expect(notice(page)).toContainText("The room owner can make joining harder");
  await expect(turnover(page)).toBeVisible();
  await expect(page.getByTestId("owner-notice-settings-link")).toHaveCount(0);
});

test("a member is not told of newcomer turnover", async ({ page }) => {
  await asOwner(page);
  const pushOut = flooder(page);
  await pushOut(9);
  await expect(turnover(page)).toBeVisible(); // the owner sees it ...
  expect(await callRiverTest(page, "actAsInvitedMember")).toBe(true);
  await expect(notice(page)).toHaveCount(0); // ... a member, in the same room, does not
  await expect(probe(page)).toHaveCount(0);
});
