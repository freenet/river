import { test, expect, Page } from "@playwright/test";
import { waitForApp, panicsOf } from "./example-room";
import { callRiverTest } from "./river-test";

// freenet/river#1218: a newcomer (joined an "Anyone can join" room, not yet
// sponsored into the members) has no membership record a token can carry, so
// Export ID has nothing to export. It used to say "Try sending a message
// first" and still offer Copy, which copied that sentence; pasting it into
// Import ID then gave a Base58 decode error.

const NEWCOMER_TEXT =
  "You joined this room without an invitation, so you are a newcomer here. " +
  "You can export your identity once a member sponsors you.";
const NOT_A_TOKEN_TEXT =
  "This is not a River identity token. A token starts with the line -----BEGIN RIVER IDENTITY-----.";

// The example build has no network: the "open" fixture room admits at once,
// and joining makes the visitor a provisional member of it.
async function joinOpenRoom(page: Page) {
  await page.goto("/");
  await waitForApp(page);
  await page.waitForFunction(() => typeof (window as any).__riverTest?.viewableRoomKey === "function");
  const key = await callRiverTest(page, "viewableRoomKey", "open");
  await page.goto(`/?room=${key}`);
  await waitForApp(page);
  await page.getByTestId("viewed-room-composer").fill("Hello from a newcomer");
  await page.getByTestId("viewed-room-send").click();
  await page.getByTestId("viewed-room-nickname-continue").click();
  await expect(page.getByTestId("viewed-room")).toHaveCount(0, { timeout: 30_000 });
  await expect(page.getByTestId("send-message-button")).toBeVisible();
}

// Desktop width, where the members rail (and its Export ID button) is on screen.
test.describe("newcomer Export ID and Import ID", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("a newcomer's Export says a sponsor is needed and offers nothing to copy", async ({ page }) => {
    const panics = panicsOf(page);
    await joinOpenRoom(page);
    await page.getByTestId("export-id-button").click();
    const dialog = page.locator("#export-identity-modal");
    await expect(dialog).toBeVisible();
    await expect(dialog.getByTestId("export-identity-newcomer")).toHaveText(NEWCOMER_TEXT);
    await expect(dialog).not.toContainText("Try sending a message");
    await expect(dialog.getByRole("button", { name: "Copy to Clipboard" })).toHaveCount(0);
    await expect(dialog.getByTestId("export-identity-copy")).toHaveCount(0);
    await expect(dialog.getByTestId("export-identity-token")).toHaveCount(0);
    await expect(dialog.getByRole("textbox")).toHaveCount(0);
    await expect(dialog).not.toContainText("private key");

    // Once sponsored, the same dialog has a token and Copy.
    await dialog.getByRole("button", { name: "Close" }).click();
    await expect(dialog).toHaveCount(0);
    await callRiverTest(page, "sponsorSelf");
    await page.getByTestId("export-id-button").click();
    await expect(dialog.getByTestId("export-identity-token")).toHaveValue(/^-----BEGIN RIVER IDENTITY-----/);
    await expect(dialog.getByTestId("export-identity-copy")).toBeVisible();
    await expect(dialog.getByTestId("export-identity-newcomer")).toHaveCount(0);
    expect(panics).toEqual([]);
  });

  test("Import says plainly that a pasted sentence is not a token", async ({ page }) => {
    const panics = panicsOf(page);
    await page.goto("/");
    await waitForApp(page);
    // This build never talks to a delegate, so mark the example rooms as a
    // finished load and the migration journal as done: Import is enabled
    // only after both.
    await expect(page.getByTestId("room-list").locator('[data-testid^="room-item-"]').first()).toBeVisible();
    await callRiverTest(page, "completeMigrationJournal");
    await callRiverTest(page, "setRoomsLoadStateKeepingRooms", "loaded");
    await page.getByTestId("import-id-button").click();
    const dialog = page.locator("#import-identity-modal");
    await expect(dialog).toBeVisible();
    await dialog
      .getByRole("textbox", { name: "Identity token" })
      .fill("Cannot export: membership data not available. Try sending a message first.");
    const submit = dialog.getByTestId("import-identity-submit");
    await expect(submit).toBeEnabled();
    await submit.click();
    const error = dialog.getByTestId("import-identity-error");
    await expect(error).toHaveText(NOT_A_TOKEN_TEXT);
    await expect(dialog).not.toContainText("Base58");
    await expect(dialog).not.toContainText("Invalid token");
    expect(panics).toEqual([]);
  });
});
