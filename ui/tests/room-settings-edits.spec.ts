import { test, expect, Page } from "@playwright/test";
import { waitForApp, selectListedRoom, panicsOf } from "./example-room";
import { callRiverTest } from "./river-test";

// Edits made in the room-details dialog: they go to the room the dialog
// shows, are signed one at a time in order, are re-made on top of a change that
// arrives while one is being signed, and survive the dialog closing mid-edit.
// The signing hold, the race and the config reads are test hooks
// (ui/src/test_hooks.rs): the example build has no delegate to be slow.

test.describe("Room settings edits", { tag: "@chromium-only" }, () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  async function start(page: Page) {
    await page.goto("/");
    await waitForApp(page);
    await page.waitForFunction(() => typeof (window as any).__riverTest?.roomConfigValue === "function");
  }

  async function createRoom(page: Page, name: string) {
    await page.getByTestId("create-room-button").click();
    await expect(page.getByTestId("create-room-modal")).toBeVisible({ timeout: 10_000 });
    await page.getByTestId("create-room-name-input").fill(name);
    await page.getByTestId("create-room-nickname-input").fill("Owner");
    await page.getByTestId("create-room-submit-button").click();
    await expect(page.getByTestId("create-room-modal")).toHaveCount(0);
    await expect(page.getByRole("heading", { name })).toBeVisible({ timeout: 10_000 });
  }

  async function openEdit(page: Page) {
    await page.getByTestId("room-title-button").click();
    await expect(page.getByTestId("edit-room-modal")).toBeVisible({ timeout: 5_000 });
  }

  const field = (page: Page, label: string) =>
    page.getByTestId("edit-room-modal").locator("div.mb-4", { hasText: label }).locator("input");

  const value = (page: Page, room: string, name: string) =>
    callRiverTest(page, "roomConfigValue", room, name);

  async function commit(page: Page, label: string, v: string) {
    await field(page, label).fill(v);
    await field(page, label).press("Tab");
  }

  // Lets work queued in the page run, so "nothing more happened" is a real check.
  const settle = (page: Page) => page.evaluate(() => new Promise((r) => setTimeout(r, 300)));

  test("a change goes to the room the dialog shows, not the current room", async ({ page }) => {
    await start(page);
    await createRoom(page, "Room Shown");
    await createRoom(page, "Room Current");
    await selectListedRoom(page, "Room Shown");
    await openEdit(page);
    // The current room moves to the other one while the dialog stays open.
    await callRiverTest(page, "switchRoom", "Room Current");
    await expect.poll(async () => await callRiverTest(page, "currentRoomShownName")).toBe("Room Current");
    await commit(page, "Max Recent Messages", "140");
    await expect.poll(async () => await value(page, "Room Shown", "max_recent_messages")).toBe(140);
    expect(await value(page, "Room Current", "max_recent_messages")).toBe(100);
  });

  test("edits made while one is being signed are signed one at a time, in order", async ({ page }) => {
    await start(page);
    await createRoom(page, "Overlap");
    await openEdit(page);
    await callRiverTest(page, "holdConfigSigning");
    await commit(page, "Max Recent Messages", "130");
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    await commit(page, "Max Nickname Size", "77");
    await settle(page);
    // The second waits for the first: one signing in flight, nothing applied.
    expect(await callRiverTest(page, "heldConfigSignings")).toBe(1);
    expect(await value(page, "Overlap", "max_recent_messages")).toBe(100);
    expect(await value(page, "Overlap", "max_nickname_size")).not.toBe(77);
    await callRiverTest(page, "releaseConfigSigning");
    await expect.poll(async () => await value(page, "Overlap", "max_recent_messages")).toBe(130);
    await expect.poll(async () => await value(page, "Overlap", "max_nickname_size")).toBe(77);
  });

  test("an edit signed while the configuration changes elsewhere is made again on top of it", async ({ page }) => {
    await start(page);
    await createRoom(page, "Raced");
    await openEdit(page);
    const nick = await value(page, "Raced", "max_nickname_size");
    await callRiverTest(page, "raceConfigSignings", 1);
    await commit(page, "Max Recent Messages", "160");
    await expect.poll(async () => await value(page, "Raced", "max_recent_messages")).toBe(160);
    // The other device's change survived: the edit was made again on top of it.
    expect(await value(page, "Raced", "max_nickname_size")).toBe(nick + 1);
    await expect(page.getByTestId("edit-room-modal").getByTestId("config-error")).toHaveCount(0);
  });

  test("an edit that keeps losing the race is reported as changed elsewhere", async ({ page }) => {
    await start(page);
    await createRoom(page, "Always Raced");
    await openEdit(page);
    const nick = await value(page, "Always Raced", "max_nickname_size");
    await callRiverTest(page, "raceConfigSignings", 3); // the first signing and both retries
    await commit(page, "Max Recent Messages", "170");
    const error = page.getByTestId("edit-room-modal").getByTestId("config-error");
    await expect(error).toContainText("changed elsewhere");
    expect(await value(page, "Always Raced", "max_recent_messages")).toBe(100);
    expect(await value(page, "Always Raced", "max_nickname_size")).toBe(nick + 3);
  });

  test("closing the dialog while an edit is being signed neither crashes nor loses the edit", async ({ page }) => {
    const panics = panicsOf(page);
    await start(page);
    await createRoom(page, "Closed Midway");
    await openEdit(page);
    await callRiverTest(page, "holdConfigSigning");
    await commit(page, "Max Recent Messages", "150");
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    await page.mouse.click(5, 5); // the backdrop closes the dialog; its fields are gone
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);
    await callRiverTest(page, "releaseConfigSigning");
    await expect.poll(async () => await value(page, "Closed Midway", "max_recent_messages")).toBe(150);
    await expect(page.getByRole("heading", { name: "Closed Midway" })).toBeVisible();
    expect(panics).toEqual([]);
  });

  test("a late refusal after the dialog closed is shown in a toast", async ({ page }) => {
    const panics = panicsOf(page);
    await start(page);
    await createRoom(page, "Toast Room");
    await openEdit(page);
    await callRiverTest(page, "holdConfigSigning");
    await callRiverTest(page, "raceConfigSignings", 3);
    await commit(page, "Max Recent Messages", "180");
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    await page.mouse.click(5, 5);
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);
    await callRiverTest(page, "releaseConfigSigning");
    await expect(page.getByTestId("toast-message")).toContainText("changed elsewhere");
    expect(panics).toEqual([]);
  });

  test("a rename closes the dialog on Enter at once; the edit finishes after", async ({ page }) => {
    const panics = panicsOf(page);
    await start(page);
    await createRoom(page, "Before Rename");
    await openEdit(page);
    await callRiverTest(page, "holdConfigSigning");
    const name = page.getByTestId("room-name-input");
    await name.fill("After Rename");
    await name.press("Enter");
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);
    expect(await callRiverTest(page, "heldConfigSignings")).toBe(1); // still being signed
    await callRiverTest(page, "releaseConfigSigning");
    await expect(page.getByRole("heading", { name: "After Rename" })).toBeVisible();
    expect(panics).toEqual([]);
  });

  test("a refused edit shows why and leaves the room's configuration as it was", async ({ page }) => {
    await start(page);
    await createRoom(page, "Refusal Room");
    await openEdit(page);
    const before = await value(page, "Refusal Room", "max_nickname_size");
    await commit(page, "Max Nickname Size", "1001");
    await expect(page.getByTestId("edit-room-modal").getByTestId("config-error")).toBeVisible();
    expect(await value(page, "Refusal Room", "max_nickname_size")).toBe(before);
  });
});
