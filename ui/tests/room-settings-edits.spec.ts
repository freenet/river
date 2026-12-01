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
    await callRiverTest(page, "raceConfigSignings", 1, true);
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
    await callRiverTest(page, "raceConfigSignings", 3, true); // the first signing and both retries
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
    await callRiverTest(page, "raceConfigSignings", 3, true);
    await commit(page, "Max Recent Messages", "180");
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    await page.mouse.click(5, 5);
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);
    await callRiverTest(page, "releaseConfigSigning");
    await expect(page.getByTestId("toast-message")).toContainText("changed elsewhere");
    expect(panics).toEqual([]);
  });

  test("typing in a field while its earlier edit is saved is not wiped by the save", async ({ page }) => {
    await start(page);
    await createRoom(page, "Typing Survives");
    await openEdit(page);
    await callRiverTest(page, "holdConfigSigning");
    await commit(page, "Max User Bans", "50");
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    await field(page, "Max User Bans").fill("7"); // typing, not yet committed
    await callRiverTest(page, "releaseConfigSigning");
    await expect.poll(async () => await value(page, "Typing Survives", "max_user_bans")).toBe(50);
    await settle(page); // the clear after a save, if it were to happen, has landed
    await expect(field(page, "Max User Bans")).toHaveValue("7");
  });

  test("changing a value back while an earlier change is being saved is not dropped", async ({ page }) => {
    await start(page);
    await createRoom(page, "Back Again");
    await openEdit(page);
    await callRiverTest(page, "holdConfigSigning");
    await commit(page, "Max Recent Messages", "50");
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    await commit(page, "Max Recent Messages", "100"); // what the dialog showed all along
    await callRiverTest(page, "releaseConfigSigning");
    await expect.poll(async () => await value(page, "Back Again", "configuration_version")).toBeGreaterThanOrEqual(2);
    await expect.poll(async () => await value(page, "Back Again", "max_recent_messages")).toBe(100);
    await expect(field(page, "Max Recent Messages")).toHaveValue("100");
  });

  test("an edit that changes nothing is submitted but signs no new version", async ({ page }) => {
    await start(page);
    await createRoom(page, "No Change");
    await openEdit(page);
    const version = await value(page, "No Change", "configuration_version");
    await callRiverTest(page, "holdConfigSigning");
    const submitted = await callRiverTest(page, "configEditsSubmitted");
    // The value already shown, committed with a real change event.
    const input = field(page, "Max Recent Messages");
    await input.fill("100");
    await input.evaluate((el) => el.dispatchEvent(new Event("change", { bubbles: true })));
    await expect.poll(async () => await callRiverTest(page, "configEditsSubmitted")).toBe(submitted + 1);
    await settle(page);
    expect(await callRiverTest(page, "heldConfigSignings")).toBe(0); // nothing to sign
    expect(await value(page, "No Change", "configuration_version")).toBe(version);
    await callRiverTest(page, "releaseConfigSigning");
  });

  test("a content change at the same version is not overwritten", async ({ page }) => {
    await start(page);
    await createRoom(page, "Same Version");
    await openEdit(page);
    const nick = await value(page, "Same Version", "max_nickname_size");
    const version = await value(page, "Same Version", "configuration_version");
    await callRiverTest(page, "raceConfigSignings", 1, false);
    await commit(page, "Max Recent Messages", "160");
    await expect.poll(async () => await value(page, "Same Version", "max_recent_messages")).toBe(160);
    expect(await value(page, "Same Version", "max_nickname_size")).toBe(nick + 1);
    expect(await value(page, "Same Version", "configuration_version")).toBe(version + 1);
  });

  test("a setting changed elsewhere is not overwritten by the same setting here", async ({ page }) => {
    await start(page);
    await createRoom(page, "Same Setting");
    await openEdit(page);
    const nick = await value(page, "Same Setting", "max_nickname_size");
    await callRiverTest(page, "raceConfigSignings", 1, true);
    await commit(page, "Max Nickname Size", "77");
    await expect(page.getByTestId("edit-room-modal").getByTestId("config-error")).toContainText("changed elsewhere");
    expect(await value(page, "Same Setting", "max_nickname_size")).toBe(nick + 1);
  });

  test("an edit queued behind a refused one still applies", async ({ page }) => {
    await start(page);
    await createRoom(page, "Behind Refused");
    await openEdit(page);
    await callRiverTest(page, "holdConfigSigning");
    await commit(page, "Max Recent Messages", "130");
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    await commit(page, "Max Nickname Size", "1001"); // queued; refused when its turn comes
    await commit(page, "Max User Bans", "20"); // queued behind that
    await callRiverTest(page, "releaseConfigSigning");
    await expect.poll(async () => await value(page, "Behind Refused", "max_recent_messages")).toBe(130);
    await expect(
      page.getByTestId("edit-room-modal").locator("div.mb-4", { hasText: "Max Nickname Size" }).getByTestId("config-error"),
    ).toBeVisible();
    await expect.poll(async () => await value(page, "Behind Refused", "max_user_bans")).toBe(20);
  });

  test("an edit queued behind one that ran out of retries still applies", async ({ page }) => {
    await start(page);
    await createRoom(page, "Behind Exhausted");
    await openEdit(page);
    await callRiverTest(page, "holdConfigSigning");
    await callRiverTest(page, "raceConfigSignings", 3, true);
    await commit(page, "Max Recent Messages", "170");
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    await commit(page, "Max User Bans", "21"); // queued behind it
    await callRiverTest(page, "releaseConfigSigning");
    await expect(
      page.getByTestId("edit-room-modal").locator("div.mb-4", { hasText: "Max Recent Messages" }).getByTestId("config-error"),
    ).toContainText("changed elsewhere");
    await expect.poll(async () => await value(page, "Behind Exhausted", "max_user_bans")).toBe(21);
    expect(await value(page, "Behind Exhausted", "max_recent_messages")).toBe(100);
  });

  for (const [title, edit, name, expected] of [
    ["description", async (page: Page) => {
      await page.getByTestId("room-description-input").fill("hello");
      await page.getByTestId("room-description-input").press("Tab");
    }, "description_len", 5],
    ["member limit", async (page: Page) => {
      await page.getByTestId("max-members-input").fill("55");
      await page.getByTestId("max-members-input").press("Tab");
    }, "max_members", 55],
  ] as const) {
    test(`closing the dialog while the ${title} is being signed neither crashes nor loses it`, async ({ page }) => {
      const panics = panicsOf(page);
      await start(page);
      await createRoom(page, `Closed ${title}`);
      await openEdit(page);
      await callRiverTest(page, "holdConfigSigning");
      await edit(page);
      await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
      await page.mouse.click(5, 5);
      await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);
      await callRiverTest(page, "releaseConfigSigning");
      await expect.poll(async () => await value(page, `Closed ${title}`, name)).toBe(expected);
      expect(panics).toEqual([]);
    });
  }

  test("a rename that keeps losing the race tells the owner after the dialog closed", async ({ page }) => {
    const panics = panicsOf(page);
    await start(page);
    await createRoom(page, "Rename Toast");
    await openEdit(page);
    await callRiverTest(page, "holdConfigSigning");
    await callRiverTest(page, "raceConfigSignings", 3, true);
    const name = page.getByTestId("room-name-input");
    await name.fill("Renamed Late");
    await name.press("Enter");
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    await callRiverTest(page, "releaseConfigSigning");
    await expect(page.getByTestId("toast-message")).toContainText("changed elsewhere");
    expect(panics).toEqual([]);
  });

  test("Enter on a rename refused for a missing room secret keeps the dialog open", async ({ page }) => {
    await start(page);
    await createRoom(page, "Secret Missing");
    await callRiverTest(page, "makeRoomPrivateWithoutSecret");
    await openEdit(page);
    const name = page.getByTestId("room-name-input");
    await name.fill("Wanted Name");
    await name.press("Enter");
    await expect(page.getByTestId("edit-room-modal")).toBeVisible();
    await expect(page.getByTestId("edit-room-modal").getByTestId("config-error")).toContainText("secret");
    await expect(name).toHaveValue("Wanted Name"); // what was typed is kept for a retry
  });

  const shownName = (page: Page) => callRiverTest(page, "currentRoomShownName");

  test("an unedited name field submits nothing: the placeholder for an unreadable name is not saved, even if its secret arrives while an edit waits", async ({ page }) => {
    const panics = panicsOf(page);
    await start(page);
    await createRoom(page, "Hidden Name");
    await callRiverTest(page, "hideRoomSecret");
    await expect.poll(async () => await shownName(page)).toMatch(/^\[Encrypted/);
    await openEdit(page);
    const name = page.getByTestId("room-name-input");
    await expect(name).toHaveValue(/^\[Encrypted/);
    await callRiverTest(page, "holdConfigSigning");
    await commit(page, "Max Recent Messages", "130"); // being signed, held
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    const submitted = await callRiverTest(page, "configEditsSubmitted");
    await name.press("Enter"); // the field was never typed in: nothing to submit
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);
    await callRiverTest(page, "deliverRoomSecret");
    await expect.poll(async () => await shownName(page)).toBe("Hidden Name");
    await callRiverTest(page, "releaseConfigSigning");
    await expect.poll(async () => await value(page, "Hidden Name", "max_recent_messages")).toBe(130);
    await settle(page);
    // The guard at the UI layer (the edit itself also refuses the placeholder):
    // an untouched field must not even reach the queue.
    expect(await callRiverTest(page, "configEditsSubmitted")).toBe(submitted);
    expect(await shownName(page)).toBe("Hidden Name");
    expect(panics).toEqual([]);
  });

  test("an unedited description field submits nothing either", async ({ page }) => {
    await start(page);
    await createRoom(page, "Hidden Desc");
    await callRiverTest(page, "hideRoomSecret");
    await expect.poll(async () => await shownName(page)).toMatch(/^\[Encrypted/);
    await openEdit(page);
    const description = page.getByTestId("room-description-input");
    await expect(description).toHaveValue(/^\[Encrypted/);
    await callRiverTest(page, "holdConfigSigning");
    await commit(page, "Max Recent Messages", "130");
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    const submitted = await callRiverTest(page, "configEditsSubmitted");
    // A change event without typing (what a browser or an extension can send).
    await description.evaluate((el) => el.dispatchEvent(new Event("change", { bubbles: true })));
    await settle(page);
    await callRiverTest(page, "deliverRoomSecret");
    await expect.poll(async () => await shownName(page)).toBe("Hidden Desc");
    await callRiverTest(page, "releaseConfigSigning");
    await expect.poll(async () => await value(page, "Hidden Desc", "max_recent_messages")).toBe(130);
    await settle(page);
    expect(await callRiverTest(page, "configEditsSubmitted")).toBe(submitted);
    expect(await value(page, "Hidden Desc", "description_len")).toBe("Some description".length);
    // Positive control: a description the owner really types is submitted, once.
    await description.fill("Typed description");
    await description.press("Tab");
    await expect.poll(async () => await value(page, "Hidden Desc", "description_len")).toBe("Typed description".length);
    expect(await callRiverTest(page, "configEditsSubmitted")).toBe(submitted + 1);
  });

  test("a change event carrying a different value is an edit even with no input event before it", async ({ page }) => {
    await start(page);
    await createRoom(page, "Change Rule");
    await openEdit(page);
    const submitted = await callRiverTest(page, "configEditsSubmitted");
    await page.getByTestId("room-name-input").evaluate((el) => {
      const input = el as HTMLInputElement;
      input.value = "Renamed By Change";
      input.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await expect.poll(async () => await shownName(page)).toBe("Renamed By Change");
    expect(await callRiverTest(page, "configEditsSubmitted")).toBe(submitted + 1);
    await page.getByTestId("room-description-input").evaluate((el) => {
      const area = el as HTMLTextAreaElement;
      area.value = "Described";
      area.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await expect.poll(async () => await value(page, "Renamed By Change", "description_len")).toBe("Described".length);
    expect(await callRiverTest(page, "configEditsSubmitted")).toBe(submitted + 2);
  });

  test("typing a name over an unreadable one saves it once the secret has arrived", async ({ page }) => {
    await start(page);
    await createRoom(page, "Hidden Typed");
    await callRiverTest(page, "hideRoomSecret");
    await expect.poll(async () => await shownName(page)).toMatch(/^\[Encrypted/);
    await openEdit(page);
    await callRiverTest(page, "deliverRoomSecret");
    await expect.poll(async () => await shownName(page)).toBe("Hidden Typed");
    const name = page.getByTestId("room-name-input");
    await name.fill("New Name");
    await name.press("Tab");
    await expect.poll(async () => await shownName(page)).toBe("New Name");
  });

  test("Enter on a name field nobody typed in does not undo a rename made on another device", async ({ page }) => {
    await start(page);
    await createRoom(page, "Original Name");
    await openEdit(page);
    await callRiverTest(page, "renameRoomElsewhere", "Renamed Elsewhere");
    await expect.poll(async () => await shownName(page)).toBe("Renamed Elsewhere");
    const submitted = await callRiverTest(page, "configEditsSubmitted");
    await page.getByTestId("room-name-input").press("Enter");
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);
    await settle(page);
    expect(await callRiverTest(page, "configEditsSubmitted")).toBe(submitted);
    expect(await shownName(page)).toBe("Renamed Elsewhere");
  });

  test("edits still waiting for a room the owner leaves are dropped without a message", async ({ page }) => {
    const panics = panicsOf(page);
    await start(page);
    await createRoom(page, "Leaving Room");
    await openEdit(page);
    await callRiverTest(page, "holdConfigSigning");
    await commit(page, "Max Recent Messages", "130");
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1);
    await commit(page, "Max User Bans", "20"); // queued
    await page.getByTestId("edit-room-leave-button").click();
    await page.getByRole("button", { name: "Confirm Leave" }).click();
    await expect(page.getByTestId("edit-room-modal")).toHaveCount(0);
    await callRiverTest(page, "releaseConfigSigning");
    await settle(page);
    await settle(page); // the edits have run by now; a message would be showing
    // Not `toHaveCount(0)`: that retries until a short-lived toast has gone.
    expect(await page.getByTestId("toast-message").count()).toBe(0);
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
    await expect.poll(async () => await callRiverTest(page, "heldConfigSignings")).toBe(1); // still being signed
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
