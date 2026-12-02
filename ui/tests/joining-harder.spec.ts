import { test, expect, Page } from "@playwright/test";
import { waitForApp, panicsOf, selectRoom } from "./example-room";
import { callRiverTest } from "./river-test";

// "Make joining harder" (launch gate 1): in the room settings of a room that is
// open to anyone, the key-holding owner can raise the proof-of-work difficulty one
// step in one action. The step also starts a new epoch, so every newcomer in the
// room goes and an earlier proof stops working; the confirmation says so. It is
// shown for an open room only, to its owner only, and asks before it writes.

async function start(page: Page) {
  await page.goto("/");
  await waitForApp(page);
  await page.waitForFunction(() => typeof (window as any).__riverTest?.currentRoomAdmission === "function");
}

async function openCreate(page: Page) {
  const create = page.getByTestId("create-room-button");
  // On a phone the room list is behind the hamburger.
  if (!(await create.isVisible())) await page.getByTestId("hamburger-rooms-button").filter({ visible: true }).click();
  await create.click();
  await expect(page.getByTestId("create-room-modal")).toBeVisible({ timeout: 10_000 });
}

async function createRoom(page: Page, name: string, open: boolean) {
  await openCreate(page);
  await page.getByTestId("create-room-name-input").fill(name);
  await page.getByTestId("create-room-nickname-input").fill("Owner");
  if (open) await page.getByTestId("create-room-anyone-can-join-checkbox").check();
  await page.getByTestId("create-room-submit-button").click();
  if (open) await page.getByTestId("create-room-anyone-can-join-confirm-button").click();
  await expect(page.getByTestId("create-room-modal")).toHaveCount(0);
  // The new room is the current one (on a phone its heading may not be on screen yet).
  await expect.poll(() => callRiverTest(page, "currentRoomShownName")).toBe(name);
  await selectRoom(page, name); // on a phone: out of the room list and into the room
}

async function openEdit(page: Page) {
  await page.getByTestId("room-title-button").filter({ visible: true }).click();
  await expect(page.getByTestId("edit-room-modal")).toBeVisible({ timeout: 5_000 });
}

// Lets work queued in the page run, so "nothing was written" is a real check.
const settle = (page: Page) => page.evaluate(() => new Promise((r) => setTimeout(r, 400)));

const pow = async (page: Page) => {
  const policy = JSON.parse(await callRiverTest(page, "currentRoomAdmission"));
  return { bits: policy.pow.difficulty_bits as number, epoch: policy.pow.epoch as number };
};

const harder = (page: Page) => page.getByTestId("edit-room-make-harder-button");
const confirm = (page: Page) => page.getByTestId("edit-room-raid-confirm");

test("the owner of an open room raises the difficulty one step, after confirming", async ({ page }) => {
  const panics = panicsOf(page);
  await start(page);
  await createRoom(page, "Raid Target", true);
  await openEdit(page);
  await expect(page.getByTestId("edit-room-join-difficulty")).toContainText("20 bits");
  const before = await pow(page);
  expect(before.bits).toBe(20);

  await harder(page).click();
  // The confirmation says what it does, plainly.
  await expect(confirm(page)).toContainText("from 20 to 22 bits");
  await expect(confirm(page)).toContainText("removed from the room now");
  await expect(confirm(page)).toContainText("together with their messages");
  await expect(confirm(page)).toContainText("no longer works");
  await page.getByTestId("edit-room-raid-confirm-button").click();

  await expect.poll(async () => (await pow(page)).bits).toBe(22);
  const after = await pow(page);
  expect(after.epoch, "a new epoch, so earlier proofs stop working").not.toBe(before.epoch);
  await expect(page.getByTestId("edit-room-join-difficulty")).toContainText("22 bits");
  expect(panics).toEqual([]);
});

test("cancelling writes nothing", async ({ page }) => {
  await start(page);
  await createRoom(page, "Cancel Raid", true);
  await openEdit(page);
  const before = await pow(page);
  await harder(page).click();
  await expect(confirm(page)).toBeVisible();
  await page.getByTestId("edit-room-raid-cancel-button").click();
  await expect(confirm(page)).toHaveCount(0);
  await settle(page);
  expect(await pow(page)).toEqual(before);
  await expect(harder(page)).toBeVisible(); // still offered
});

test("it can be made easier again, to the default, and stops at the top", async ({ page }) => {
  await start(page);
  await createRoom(page, "Up And Down", true);
  await openEdit(page);
  const start20 = await pow(page);
  // No "easier" at the default.
  await expect(harder(page)).toBeVisible();
  await expect(page.getByTestId("edit-room-make-easier-button")).toHaveCount(0);
  for (const bits of [22, 24, 26, 28]) {
    await harder(page).click();
    await page.getByTestId("edit-room-raid-confirm-button").click();
    await expect.poll(async () => (await pow(page)).bits).toBe(bits);
  }
  // At the ceiling the step is gone, and the room says why.
  await expect(harder(page)).toHaveCount(0);
  await expect(page.getByTestId("edit-room-modal")).toContainText("hardest setting");
  // Back to the default, after confirming; nobody is removed, so the epoch stays.
  const top = await pow(page);
  await page.getByTestId("edit-room-make-easier-button").click();
  await expect(confirm(page)).toContainText("Nobody is removed");
  await page.getByTestId("edit-room-raid-confirm-button").click();
  await expect.poll(async () => (await pow(page)).bits).toBe(20);
  expect((await pow(page)).epoch).toBe(top.epoch);
  expect(top.epoch).not.toBe(start20.epoch);
});

test("someone who is not the owner sees no such control", async ({ page }) => {
  await start(page);
  await page.goto("/");
  await waitForApp(page);
  const key = await callRiverTest(page, "viewableRoomKey", "open");
  await page.goto(`/?room=${key}`);
  await waitForApp(page);
  await page.getByTestId("viewed-room-composer").fill("Just visiting");
  await page.getByTestId("viewed-room-send").click();
  await page.getByTestId("viewed-room-nickname-continue").click();
  await expect(page.getByTestId("viewed-room")).toHaveCount(0, { timeout: 30_000 });
  // A newcomer in a room that IS open reads its settings.
  await openEdit(page);
  expect(JSON.parse(await callRiverTest(page, "currentRoomAdmission"))).not.toBeNull(); // open
  await expect(page.getByTestId("room-public-key-input")).toBeVisible(); // the modal rendered
  await expect(harder(page)).toHaveCount(0);
  await expect(page.getByTestId("edit-room-join-difficulty")).toHaveCount(0);
});

test("a room that is not open to anyone shows no such control", async ({ page }) => {
  await start(page);
  await createRoom(page, "Closed Room", false);
  await openEdit(page);
  expect(JSON.parse(await callRiverTest(page, "currentRoomAdmission"))).toBeNull(); // closed
  // The modal rendered, and offers to open the room: the control is a decision.
  await expect(page.getByTestId("room-public-key-input")).toBeVisible();
  await expect(page.getByTestId("edit-room-anyone-can-join-checkbox")).toBeVisible();
  await expect(harder(page)).toHaveCount(0);
  await expect(page.getByTestId("edit-room-join-difficulty")).toHaveCount(0);
});
