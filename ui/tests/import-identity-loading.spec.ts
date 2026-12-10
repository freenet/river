import { expect, test } from "@playwright/test";
import { waitForApp } from "./example-room";
import { callRiverTest } from "./river-test";

// freenet/river#1219: the Import ID dialog could say "Loading your rooms. The
// import will be available in a moment." for the rest of the session, with
// Import disabled and nothing to press. That happens when the room load never
// becomes authoritative and no fetch failure is recorded (a recovery pass that
// left the load unresolved, or the 60 s backstop writing a failed state with
// no failure behind it). After a while the dialog must offer Retry, and Retry
// must start a new load.
test.describe("Import ID while the room load is stuck", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("offers Retry after waiting, and Retry starts a new load", async ({ page }) => {
    await page.goto("/");
    await waitForApp(page);
    await expect(page.getByTestId("room-list").locator('[data-testid^="room-item-"]').first()).toBeVisible();

    // A load that ended without becoming authoritative and recorded no
    // failure, with the rooms still showing in the rail.
    await callRiverTest(page, "setImportLoadStallMs", 1_500);
    await callRiverTest(page, "setRoomsLoadStateKeepingRooms", "failed");

    await page.getByTestId("import-id-button").click();
    const dialog = page.locator("#import-identity-modal");
    await expect(dialog).toBeVisible();
    const submit = dialog.getByTestId("import-identity-submit");
    const retry = dialog.getByTestId("import-identity-retry-load");

    // First the plain wait: no action yet, Import disabled.
    await expect(dialog.getByTestId("import-identity-loading-rooms")).toBeVisible();
    await expect(retry).toHaveCount(0);
    await expect(submit).toBeDisabled();

    // Then the way out.
    await expect(dialog.getByTestId("import-identity-load-stalled")).toBeVisible({ timeout: 10_000 });
    await expect(dialog.getByTestId("import-identity-loading-rooms")).toHaveCount(0);
    await expect(retry).toBeVisible();
    await expect(submit).toBeDisabled();

    // Retry begins a new load attempt. This build has no node, so the new
    // attempt's delegate registration fails at once and the dialog then shows
    // the recorded failure (with its own Retry) rather than the stall.
    const before = await callRiverTest(page, "loadAttempt");
    await retry.click();
    await expect.poll(() => callRiverTest(page, "loadAttempt")).toBeGreaterThan(before);
    await expect(dialog.getByTestId("import-identity-load-stalled")).toHaveCount(0);
    await expect(dialog.getByTestId("import-identity-load-failed")).toBeVisible();
    await expect(retry).toBeVisible();
  });

  test("closing and reopening the dialog restarts the wait", async ({ page }) => {
    await page.goto("/");
    await waitForApp(page);
    await callRiverTest(page, "setImportLoadStallMs", 1_500);
    await callRiverTest(page, "setRoomsLoadStateKeepingRooms", "failed");

    await page.getByTestId("import-id-button").click();
    const dialog = page.locator("#import-identity-modal");
    await expect(dialog.getByTestId("import-identity-load-stalled")).toBeVisible({ timeout: 10_000 });

    await dialog.getByRole("button", { name: "Cancel" }).click();
    await expect(dialog).toHaveCount(0);
    await page.getByTestId("import-id-button").click();
    await expect(dialog.getByTestId("import-identity-loading-rooms")).toBeVisible();
    await expect(dialog.getByTestId("import-identity-retry-load")).toHaveCount(0);
    await expect(dialog.getByTestId("import-identity-load-stalled")).toBeVisible({ timeout: 10_000 });
  });
});
