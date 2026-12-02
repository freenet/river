import { test, expect, Page } from "@playwright/test";
import { waitForApp, panicsOf, selectRoom, memberRows, committedRow } from "./example-room";
import { callRiverTest } from "./river-test";

// "Make joining harder" (launch gate 1): in the room settings of a room that is
// open to anyone, the key-holding owner can raise the proof-of-work difficulty one
// step in one action. The step also starts a new epoch, so every newcomer in the
// room goes and an earlier proof stops working; the confirmation says so. It is
// shown for an open room only, to its owner only, and asks before it writes.
// "Harder" stops at 24 bits (past that a phone cannot join); "New puzzle round"
// (a new epoch at the same bits) works at any difficulty, up to riverctl's 32.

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

const submitted = (page: Page) => callRiverTest(page, "configEditsSubmitted") as Promise<number>;

const pow = async (page: Page) => {
  const policy = JSON.parse(await callRiverTest(page, "currentRoomAdmission"));
  return { bits: policy.pow.difficulty_bits as number, epoch: policy.pow.epoch as number };
};

const harder = (page: Page) => page.getByTestId("edit-room-make-harder-button");
const confirm = (page: Page) => page.getByTestId("edit-room-raid-confirm");
const confirmButton = (page: Page) => page.getByTestId("edit-room-raid-confirm-button");
const newRound = (page: Page) => page.getByTestId("edit-room-new-round-button");
const easier = (page: Page) => page.getByTestId("edit-room-make-easier-button");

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
  await expect(confirm(page)).toContainText("on a phone"); // what the wait will be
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
  const edits = await submitted(page);
  await harder(page).click();
  await expect(confirm(page)).toBeVisible();
  await page.getByTestId("edit-room-raid-cancel-button").click();
  await expect(confirm(page)).toHaveCount(0);
  // No edit was handed to the queue, so nothing can be signed later either.
  expect(await submitted(page)).toBe(edits);
  expect(await pow(page)).toEqual(before);
  await expect(harder(page)).toBeVisible(); // still offered
});

test("it can be made easier again, to the default, and harder stops at 24", async ({ page }) => {
  await start(page);
  await createRoom(page, "Up And Down", true);
  await openEdit(page);
  const start20 = await pow(page);
  // No "easier" at the default.
  await expect(harder(page)).toBeVisible();
  await expect(easier(page)).toHaveCount(0);
  for (const bits of [22, 24]) {
    await harder(page).click();
    await confirmButton(page).click();
    await expect.poll(async () => (await pow(page)).bits).toBe(bits);
  }
  // At the ceiling the step is gone, and the room says why; a new round is still there.
  await expect(harder(page)).toHaveCount(0);
  await expect(page.getByTestId("edit-room-join-at-top")).toContainText("24 bits");
  await expect(newRound(page)).toBeVisible();
  // Back to the default, after confirming; nobody is removed, so the epoch stays.
  const top = await pow(page);
  await easier(page).click();
  await expect(confirm(page)).toContainText("from 24 back to 20 bits");
  await expect(confirm(page)).toContainText("Nobody is removed");
  await confirmButton(page).click();
  await expect.poll(async () => (await pow(page)).bits).toBe(20);
  expect((await pow(page)).epoch).toBe(top.epoch);
  expect(top.epoch).not.toBe(start20.epoch);
});

test("a double click on the confirmation applies the step once", async ({ page }) => {
  const panics = panicsOf(page);
  await start(page);
  await createRoom(page, "Double Click", true);
  await openEdit(page);
  const edits = await submitted(page);
  await harder(page).click();
  await expect(confirmButton(page)).toBeVisible();
  // Two clicks in the same task, as a fast double click delivers them.
  await confirmButton(page).evaluate((el: HTMLElement) => {
    el.click();
    el.click();
  });
  await expect.poll(async () => (await pow(page)).bits).toBe(22);
  await expect(confirm(page)).toHaveCount(0);
  expect(await submitted(page)).toBe(edits + 1);
  // Nothing steps it on again afterwards.
  await page.evaluate(() => new Promise((r) => setTimeout(r, 300)));
  expect((await pow(page)).bits).toBe(22);
  expect(panics).toEqual([]);
});

test("a confirmation left open while another device made it harder is withdrawn", async ({ page }) => {
  await start(page);
  await createRoom(page, "Stale Confirm", true);
  await openEdit(page);
  await harder(page).click(); // asks for 22
  await expect(confirm(page)).toContainText("from 20 to 22 bits");
  const edits = await submitted(page);
  // Another device of the owner takes it to 24 (a new epoch) meanwhile.
  expect(await callRiverTest(page, "editCurrentRoomPolicyElsewhere", 24, 4242, false)).toBe(true);
  // The question no longer applies: the box is gone rather than stating a false action.
  await expect(confirm(page)).toHaveCount(0);
  await expect(page.getByTestId("edit-room-raid-note")).toContainText("now 24 bits");
  await expect(page.getByTestId("config-error")).toHaveCount(0);
  expect(await submitted(page)).toBe(edits);
  expect(await pow(page)).toEqual({ bits: 24, epoch: 4242 });
});

test("another device making it harder while the edit is being signed settles to success", async ({ page }) => {
  await start(page);
  await createRoom(page, "Raced Harder", true);
  await openEdit(page);
  await callRiverTest(page, "holdConfigSigning");
  await harder(page).click(); // asks for 22
  await confirmButton(page).click();
  await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
  expect(await callRiverTest(page, "editCurrentRoomPolicyElsewhere", 24, 4242, false)).toBe(true);
  await callRiverTest(page, "releaseConfigSigning");
  // The room is already at least that hard: told so, not an error, not stepped again.
  await expect(page.getByTestId("edit-room-raid-note")).toContainText("already at least that hard");
  await expect(page.getByTestId("config-error")).toHaveCount(0);
  expect(await pow(page)).toEqual({ bits: 24, epoch: 4242 });
});

test("a new puzzle round keeps the difficulty, including at the top and above it", async ({ page }) => {
  await start(page);
  await createRoom(page, "New Round", true);
  await openEdit(page);
  // Below the top: bits unchanged, epoch replaced.
  const before = await pow(page);
  await newRound(page).click();
  await expect(confirm(page)).toContainText("starts over at 20 bits");
  await expect(confirm(page)).toContainText("removed from the room now");
  await confirmButton(page).click();
  await expect.poll(async () => (await pow(page)).epoch).not.toBe(before.epoch);
  expect((await pow(page)).bits).toBe(20);
  // A room riverctl set to 32 bits: no "harder", the heading is true, and the round still works.
  expect(await callRiverTest(page, "editCurrentRoomPolicyElsewhere", 32, 777, false)).toBe(true);
  await expect.poll(async () => (await pow(page)).bits).toBe(32);
  await expect(harder(page)).toHaveCount(0);
  await expect(page.getByTestId("edit-room-join-at-top")).toContainText("32 bits");
  await expect(page.getByTestId("edit-room-join-at-top")).toContainText("above the 24 this app sets");
  await expect(page.getByTestId("edit-room-join-difficulty")).toContainText("32 bits");
  await newRound(page).click();
  await expect(confirm(page)).toContainText("starts over at 32 bits");
  await expect(confirm(page)).toContainText("can take a long time on phones"); // no figure past the ceiling
  await expect(confirm(page)).not.toContainText("minutes");
  await confirmButton(page).click();
  await expect.poll(async () => (await pow(page)).epoch).not.toBe(777);
  expect((await pow(page)).bits).toBe(32);
});

test("a room closed while the edit is being signed is not changed or reopened", async ({ page }) => {
  const panics = panicsOf(page);
  await start(page);
  await createRoom(page, "Closed Meanwhile", true);
  await openEdit(page);
  await callRiverTest(page, "holdConfigSigning");
  await harder(page).click();
  await confirmButton(page).click();
  await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
  // The owner closes the room on another device while this edit is held.
  expect(await callRiverTest(page, "editCurrentRoomPolicyElsewhere", 0, 0, true)).toBe(true);
  await callRiverTest(page, "releaseConfigSigning");
  // The edit's own setting (the policy) changed elsewhere too: refused, and the
  // room stays closed. The field is gone with the policy, so the refusal is a toast.
  await expect(page.getByTestId("toast-message")).toContainText("changed elsewhere");
  expect(JSON.parse(await callRiverTest(page, "currentRoomAdmission"))).toBeNull();
  expect(panics).toEqual([]);
});

test("a room closed while the edit waits in the queue is not changed or reopened", async ({ page }) => {
  const panics = panicsOf(page);
  await start(page);
  await createRoom(page, "Closed In Queue", true);
  await openEdit(page);
  // An unrelated edit holds the signing; the raid edit queues behind it.
  await callRiverTest(page, "holdConfigSigning");
  await page.getByTestId("max-members-input").fill("77");
  await page.getByTestId("max-members-input").press("Tab");
  await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
  const edits = await submitted(page);
  await newRound(page).click();
  await confirmButton(page).click();
  await expect.poll(async () => await submitted(page)).toBe(edits + 1); // queued, not signing
  expect(await callRiverTest(page, "heldConfigSignings")).toBe(1);
  expect(await callRiverTest(page, "editCurrentRoomPolicyElsewhere", 0, 0, true)).toBe(true);
  await callRiverTest(page, "releaseConfigSigning");
  // Run against the room as it is by then: closed, so there is nothing to change.
  await expect(page.getByTestId("toast-message")).toContainText("no longer open to anyone");
  expect(JSON.parse(await callRiverTest(page, "currentRoomAdmission"))).toBeNull();
  expect(panics).toEqual([]);
});

// The members panel is beside the chat on a wide screen and a view of its own on a phone.
async function openMembers(page: Page) {
  const rail = page.getByTestId("members-rail");
  const button = page.getByTestId("header-members-button");
  await expect(rail.or(button).filter({ visible: true }).first()).toBeVisible();
  if (!(await rail.isVisible())) await button.click();
  await expect(rail).toBeVisible();
  await expect(memberRows(page).first()).toBeVisible();
}

test("harder removes a real newcomer and their messages; easier leaves them", async ({ page }) => {
  const panics = panicsOf(page);
  await page.goto("/");
  await waitForApp(page);
  await page.waitForFunction(() => typeof (window as any).__riverTest?.viewableRoomKey === "function");
  const key = await callRiverTest(page, "viewableRoomKey", "open");
  await page.goto(`/?room=${key}`);
  await waitForApp(page);
  // The room asks 21 bits (so that "easier" has somewhere to go), in epoch 9.
  expect(await callRiverTest(page, "retargetPolicy", "open", 21, 9)).toBe(true);
  await page.getByTestId("viewed-room-composer").fill("Newcomer words");
  await page.getByTestId("viewed-room-send").click();
  await page.getByTestId("viewed-room-nickname-continue").click();
  await expect(page.getByTestId("viewed-room")).toHaveCount(0, { timeout: 60_000 });
  await expect(page.getByTestId("send-message-button")).toBeVisible();
  expect(await callRiverTest(page, "actAsFixtureOwner")).toBe(true);
  await expect(committedRow(page, "Newcomer words")).toBeVisible();

  const newcomers = page.locator('[data-testid^="newcomer-item-"]');
  const closeModal = async () => {
    await page.mouse.click(5, 5);
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);
  };

  // Easier (21 to 20): nobody is removed, the proof they made still counts.
  await openEdit(page);
  await expect(page.getByTestId("edit-room-join-difficulty")).toContainText("21 bits");
  const before = await pow(page);
  await easier(page).click();
  await confirmButton(page).click();
  await expect.poll(async () => (await pow(page)).bits).toBe(20);
  expect((await pow(page)).epoch).toBe(before.epoch);
  await closeModal();
  await openMembers(page);
  await expect(newcomers).toHaveCount(1);
  expect(await callRiverTest(page, "roomMessageCount", "Newcomer words")).toBe(1); // read from the room, not the (phone-hidden) chat
  // On a phone the members panel is a view of its own: back to the chat, where the title is.
  const back = page.getByTestId("members-back-to-chat-button");
  if (await back.isVisible()) await back.click();

  // Harder (20 to 22, new epoch): the newcomer and their message go.
  await openEdit(page);
  await harder(page).click();
  await confirmButton(page).click();
  await expect.poll(async () => (await pow(page)).bits).toBe(22);
  await closeModal();
  await openMembers(page);
  await expect(newcomers).toHaveCount(0);
  await expect.poll(() => callRiverTest(page, "roomMessageCount", "Newcomer words")).toBe(0);
  expect(panics).toEqual([]);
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
