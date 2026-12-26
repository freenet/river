import { test, expect, Locator, Page } from "@playwright/test";
import { waitForApp, panicsOf } from "./example-room";
import { callRiverTest } from "./river-test";

// freenet/river#1218: a newcomer (joined an "Anyone can join" room, not yet
// sponsored into the members) has no membership record a token can carry, so
// Back up identity has nothing to export. It used to say "Try sending a message
// first" and still offer Copy, which copied that sentence; pasting it into
// Import ID then gave a Base58 decode error.

const NEWCOMER_TEXT =
  "You joined this room without an invitation, so you are a newcomer here. " +
  "You can back up your identity once a member sponsors you.";
// Every room at once is a copy of the node's data folder, not a token (freenet/river#1247).
async function expectAllRoomsBackupLink(dialog: Locator) {
  await expect(dialog.getByTestId("export-identity-all-rooms")).toHaveText(
    "To back up every room at once, copy your Freenet node's data folder. How to back up everything",
  );
  const link = dialog.getByRole("link", { name: "How to back up everything" });
  await expect(link).toHaveAttribute("href", "https://freenet.org/configuration/#back-up-and-restore");
  await expect(link).toHaveAttribute("target", "_blank");
  await expect(link).toHaveAttribute("rel", "noopener noreferrer");
}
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

// Desktop width, where the members rail (and its Back up identity button) is on screen.
test.describe("newcomer Back up identity and Import ID", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("the control says what it does, per room, and that it does not sign you out", async ({ page }) => {
    const panics = panicsOf(page);
    await joinOpenRoom(page);
    const button = page.getByTestId("export-id-button");
    await expect(button).toHaveText("Back up identity");
    await expect(button).not.toContainText("Export ID");
    await expect(button).toHaveAttribute(
      "title",
      "Save a backup of your identity for this room. It contains your private key, so keep it safe.",
    );
    // A newcomer cannot back up yet, and the hint says when they can.
    await expect(page.getByTestId("backup-identity-hint")).toHaveText(
      "You can back up your identity once a member sponsors you.",
    );
    await callRiverTest(page, "sponsorSelf");
    await expect(page.getByTestId("backup-identity-hint")).toHaveText(
      "Your identity for this room is kept in your Freenet node. Back it up to keep posting as yourself on a new device.",
    );
    await button.click();
    const dialog = page.locator("#export-identity-modal");
    await expect(dialog.getByTestId("export-identity-explainer")).toHaveText(
      "This backup is for this room only. Copy the token and import it in another River client (UI or riverctl) " +
        "to keep posting as the same member, on a new device or if your node's data is lost. " +
        "Without it you would join again as a new member, and your earlier messages may show under your old identity, as a different member. " +
        "Making a backup does not sign you out.",
    );
    await expect(dialog).toContainText("This token contains your private key.");
    await expectAllRoomsBackupLink(dialog);
    await expect(dialog).not.toContainText("reinstall");
    expect(panics).toEqual([]);
  });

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
    // A newcomer has no token yet, but the folder copy keeps their rooms too.
    await expectAllRoomsBackupLink(dialog);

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

  // A user's notes app lost the token's line breaks, and Import ID called the
  // whole token "Empty identity token".
  test("Import takes a real exported token whose line breaks were lost", async ({ page }) => {
    const panics = panicsOf(page);
    await joinOpenRoom(page);
    await callRiverTest(page, "sponsorSelf");
    await page.getByTestId("export-id-button").click();
    const exported = page.locator("#export-identity-modal");
    const field = exported.getByTestId("export-identity-token");
    await expect(field).toHaveValue(/^-----BEGIN RIVER IDENTITY-----\n[^]+\n-----END RIVER IDENTITY-----$/);
    const token = await field.inputValue();
    await exported.getByRole("button", { name: "Close" }).click();
    await expect(exported).toHaveCount(0);

    await callRiverTest(page, "completeMigrationJournal");
    await callRiverTest(page, "setRoomsLoadStateKeepingRooms", "loaded");
    await page.getByTestId("import-id-button").click();
    const dialog = page.locator("#import-identity-modal");
    const box = dialog.getByRole("textbox", { name: "Identity token" });
    const submit = dialog.getByTestId("import-identity-submit");
    const error = dialog.getByTestId("import-identity-error");
    await expect(submit).toBeEnabled();

    // Nothing to import: say what to do.
    await submit.click();
    await expect(error).toHaveText("Paste an identity token.");
    await box.fill("-----BEGIN RIVER IDENTITY----- -----END RIVER IDENTITY-----");
    await submit.click();
    await expect(error).toHaveText(
      "There is nothing between the BEGIN and END lines. Copy the whole token and paste it again.",
    );

    // The room is already here, so a token that was read asks before replacing.
    const readToken = dialog.getByTestId("import-identity-replace-warning");
    const lines = token.split("\n");
    for (const text of [lines.join(" "), lines.join(""), lines.slice(1, -1).join(" ")]) {
      await box.fill(text);
      await expect(readToken).toHaveCount(0);
      await submit.click();
      await expect(readToken).toBeVisible();
      await expect(error).toHaveCount(0);
    }
    expect(panics).toEqual([]);
  });
});
